//! 工作区侦察的实现层。
//!
//! 只做三件事：列两层目录、读用户点名文件的头部、把失败写成一句人话。
//! **所有路径都过 [`Workspace::resolve`]** —— 侦察不是"后台偷偷读盘"的口子，
//! 它和 `fs.*` 受同一个沙箱约束。符号链接一律不跟（跟了就绕过了根目录检查）。

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use futures::future::BoxFuture;

use crate::core::recon::{ReconFile, ReconRequest, ReconSnapshot, ReconSource};
use crate::tools::sandbox::Workspace;

/// 不进树、更不读内容的目录。`.harness` 是保留区（快照与交付物），
/// 出现在 prompt 里只会让模型以为那是用户资料。
const SKIP_DIRS: &[&str] = &[
    ".git",
    ".harness",
    "node_modules",
    "target",
    "dist",
    "build",
    ".venv",
    "__pycache__",
    ".idea",
    ".vscode",
];

/// 能当文本读的扩展名。白名单而不是黑名单：认不出来的按二进制处理，
/// "猜一个编码试试"是隐私和乱码的双重风险。
const TEXT_EXT: &[&str] = &[
    "md", "txt", "json", "jsonl", "csv", "toml", "yaml", "yml", "ini", "log", "rs", "ts", "tsx",
    "js", "mjs", "py", "go", "java", "c", "h", "cpp", "html", "css", "sh", "ps1", "sql",
];

/// 名字命中这些的一律不读（树里可以出现，正文绝不带进 prompt）。
const SECRET_HINTS: &[&str] = &[
    ".env",
    "secret",
    "credential",
    "passwd",
    "password",
    "id_rsa",
    "id_ed25519",
    ".pem",
    ".key",
    ".pfx",
    ".p12",
];

pub struct WorkspaceRecon {
    ws: Arc<Workspace>,
}

impl WorkspaceRecon {
    pub fn new(ws: Arc<Workspace>) -> Self {
        WorkspaceRecon { ws }
    }
}

impl ReconSource for WorkspaceRecon {
    fn snapshot<'a>(&'a self, req: ReconRequest<'a>) -> BoxFuture<'a, ReconSnapshot> {
        Box::pin(async move {
            let ws = self.ws.clone();
            let input = req.input.to_string();
            let max_entries = req.max_entries;
            let max_depth = req.max_depth;
            let max_files = req.max_files;
            let max_chars = req.max_file_chars;
            let started = Instant::now();

            // 目录遍历是同步 IO，放进 blocking 池 —— 拆解前的那 300ms
            // 不该被文件系统的抖动吃掉一个 tokio worker。
            let mut snap = tokio::task::spawn_blocking(move || {
                collect(&ws, &input, max_entries, max_depth, max_files, max_chars)
            })
            .await
            .unwrap_or_else(|e| ReconSnapshot {
                note: Some(format!("采集线程失败：{e}")),
                ..Default::default()
            });
            snap.took_ms = started.elapsed().as_millis() as u64;
            snap
        })
    }
}

struct Budget {
    left_entries: usize,
    left_files: usize,
    truncated: bool,
}

fn collect(
    ws: &Workspace,
    input: &str,
    max_entries: usize,
    max_depth: usize,
    max_files: usize,
    max_chars: usize,
) -> ReconSnapshot {
    let mut snap = ReconSnapshot::default();
    let mut notes: Vec<String> = Vec::new();
    let mut budget = Budget {
        left_entries: max_entries,
        left_files: max_files,
        truncated: false,
    };

    let mut seen: HashSet<String> = HashSet::new();
    let mut tree: Vec<String> = Vec::new();
    walk(
        ws,
        ws.root(),
        "",
        0,
        max_depth,
        &mut tree,
        &mut seen,
        &mut budget,
    );

    // 用户点名的路径（相对路径 / 裸文件名）。只认真实存在的，猜错不算错。
    let mut named_files: HashSet<String> = HashSet::new();
    for token in candidates(input) {
        let Ok(abs) = ws.resolve(&token) else {
            continue;
        };
        if !abs.exists() {
            continue;
        }
        let rel = ws.relative(&abs);
        if abs.is_dir() {
            // 点名的目录：把直接子项补进树（用户说"notes 里的文件"时，
            // 深层目录靠这里兜住）。
            if budget.left_entries > 0 {
                list_once(ws, &abs, &rel, &mut tree, &mut seen, &mut budget);
            }
        } else if !named_files.insert(rel.clone()) {
            continue;
        } else if budget.left_files == 0 {
            notes.push(format!("文件过多，`{rel}` 未读"));
        } else if is_secret(&rel) {
            notes.push(format!("`{rel}` 像是密钥/配置，未读"));
        } else if !has_text_ext(&rel) {
            notes.push(format!("`{rel}` 不是文本类型，未读"));
        } else {
            match read_head(&abs, max_chars) {
                Ok((head, total, truncated)) => {
                    budget.left_files -= 1;
                    snap.files.push(ReconFile {
                        path: rel,
                        head,
                        total_chars: total,
                        truncated,
                    });
                }
                Err(e) => notes.push(format!("`{rel}` 未读：{e}")),
            }
        }
    }

    snap.tree = tree;
    snap.truncated = budget.truncated;
    if !notes.is_empty() {
        snap.note = Some(notes.join("；"));
    }
    snap
}

/// 递归列目录。`rel` 是当前目录的相对路径（根为空串）。
fn walk(
    ws: &Workspace,
    abs: &Path,
    rel: &str,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
    budget: &mut Budget,
) {
    if depth >= max_depth {
        return;
    }
    for (name, is_dir) in children(abs) {
        if budget.left_entries == 0 {
            budget.truncated = true;
            return;
        }
        let child_rel = join_rel(rel, &name);
        if !seen.insert(child_rel.clone()) {
            continue;
        }
        budget.left_entries -= 1;
        if is_dir {
            out.push(format!("{child_rel}/"));
            if let Ok(child_abs) = ws.resolve(&child_rel) {
                walk(
                    ws,
                    &child_abs,
                    &child_rel,
                    depth + 1,
                    max_depth,
                    out,
                    seen,
                    budget,
                );
            }
        } else {
            out.push(child_rel);
        }
    }
}

/// 把某个目录的直接子项列进 `out`（不递归）。
fn list_once(
    ws: &Workspace,
    abs: &Path,
    rel: &str,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
    budget: &mut Budget,
) {
    for (name, is_dir) in children(abs) {
        if budget.left_entries == 0 {
            budget.truncated = true;
            return;
        }
        let child_rel = join_rel(rel, &name);
        if !seen.insert(child_rel.clone()) {
            continue;
        }
        budget.left_entries -= 1;
        if is_dir {
            out.push(format!("{child_rel}/"));
        } else {
            out.push(child_rel);
        }
        // 目录本身不用 resolve：列名字不碰磁盘
        let _ = ws;
    }
}

/// 目录项：过滤点文件、保留区与符号链接，按"目录在前、字典序"排序。
/// 顺序和 `serve::walk_tree` 保持一致 —— 同一份工作区不许有两种顺序。
fn children(abs: &Path) -> Vec<(String, bool)> {
    let entries = match std::fs::read_dir(abs) {
        Ok(e) => e,
        Err(e) => {
            tracing::debug!("侦察列目录失败 {}：{e}", abs.display());
            return Vec::new();
        }
    };
    let mut items: Vec<(String, bool)> = Vec::new();
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if SKIP_DIRS.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
            continue;
        }
        // 符号链接不跟：跟了就等于绕开根目录检查
        let Ok(ft) = ent.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        items.push((name, ft.is_dir()));
    }
    items.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    items
}

fn join_rel(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_string()
    } else {
        format!("{rel}/{name}")
    }
}

/// 读文件头部。返回 `(头部正文, 全文字数或 0, 是否截断)`。
fn read_head(path: &Path, max_chars: usize) -> Result<(String, usize, bool), String> {
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("不是文件".into());
    }
    // 中文一个字 3 字节，按 4 字节/字估上限；再多留 4 字节给"截在半路"的分支
    let cap = (max_chars.saturating_mul(4) + 4).min(64 * 1024) as u64;
    let mut buf = Vec::new();
    std::fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(cap)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;

    let text = match std::str::from_utf8(&buf) {
        Ok(s) => s,
        // 读到的最后几个字节把一个多字节字符切断了 —— 这是"截断"，不是"二进制"
        Err(e) if e.error_len().is_none() => {
            std::str::from_utf8(&buf[..e.valid_up_to()]).map_err(|e| e.to_string())?
        }
        Err(_) => return Err("非 UTF-8（按二进制跳过）".into()),
    };
    if text.contains('\0') {
        return Err("含 NUL 字节（按二进制跳过）".into());
    }

    let truncated = meta.len() > buf.len() as u64;
    let head: String = text.chars().take(max_chars).collect();
    let total = if truncated { 0 } else { text.chars().count() };
    Ok((head, total, truncated))
}

fn has_text_ext(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    match lower.rsplit_once('.') {
        Some((_, ext)) => TEXT_EXT.contains(&ext),
        None => false,
    }
}

fn is_secret(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    name.starts_with(".env") || SECRET_HINTS.iter().any(|h| lower.contains(h))
}

/// 从用户原话里抽"可能是指路径"的 token。
///
/// 只做字面切分，不做语义猜测：模型看不见现场时爱把 `notes/brief.md`
/// 写成 `brief.md`，这两种都能命中；猜"最近改过的文件"则会把无关内容
/// 送进 prompt，属于隐私与噪音的双重风险。
fn candidates(input: &str) -> Vec<String> {
    const BREAK: &[char] = &[
        '，', '。', '、', '；', '：', '（', '）', '“', '”', '「', '」', '[', ']', '(', ')', ',',
        ';', '"', '\'', '!', '?', '！', '？', '\n', '\t', ' ', '|',
    ];
    let mut out: Vec<String> = Vec::new();
    for raw in input.split(BREAK) {
        let t = raw
            .trim()
            .trim_start_matches('@')
            .trim_start_matches('`')
            .trim_end_matches('`')
            .trim_end_matches('/');
        if t.is_empty() || t.len() > 200 {
            continue;
        }
        if t.contains("://") || t.contains('*') || t.contains('\0') {
            continue;
        }
        let t = t.replace('\\', "/");
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    fn tmp_ws() -> (PathBuf, Arc<Workspace>) {
        let dir = std::env::temp_dir().join(format!(
            "tb-recon-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        // 先开工作区（它会建 .harness），再往里写"不该被看到"的文件
        let ws = Arc::new(Workspace::open(&dir).unwrap());
        std::fs::write(dir.join("notes/a.md"), "# 待办\n- 买牛奶\n- 交电费\n").unwrap();
        std::fs::write(dir.join("data.json"), "{\"a\":1}").unwrap();
        std::fs::write(dir.join(".env"), "SECRET=1").unwrap();
        std::fs::write(dir.join(".harness/secret.md"), "不该出现").unwrap();
        (dir, ws)
    }

    fn collect_for(ws: &Workspace, input: &str, entries: usize) -> ReconSnapshot {
        collect(ws, input, entries, 2, 3, 2000)
    }

    #[test]
    fn tree_has_files_but_not_reserved_or_dotfiles() {
        let (dir, ws) = tmp_ws();
        let s = collect_for(&ws, "", 200);
        assert!(s.tree.iter().any(|p| p == "notes/a.md"), "{:?}", s.tree);
        assert!(s.tree.iter().any(|p| p == "notes/"));
        assert!(
            !s.tree.iter().any(|p| p.contains(".harness")),
            "{:?}",
            s.tree
        );
        assert!(!s.tree.iter().any(|p| p.contains(".env")), "{:?}", s.tree);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_named_files_are_read() {
        let (dir, ws) = tmp_ws();
        let s = collect_for(&ws, "把 notes/a.md 的第二条改掉", 200);
        assert_eq!(s.files.len(), 1, "{:?}", s.files);
        assert_eq!(s.files[0].path, "notes/a.md");
        assert!(s.files[0].head.contains("买牛奶"));
        assert!(
            !s.files.iter().any(|f| f.path == "data.json"),
            "没点名的不读"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bare_file_name_resolves_to_the_real_path() {
        // 用户只写 brief.md，侦察要能在树上对上是哪一个
        let (dir, ws) = tmp_ws();
        std::fs::write(dir.join("notes/brief.md"), "x").unwrap();
        let s = collect_for(&ws, "改一下 notes/brief.md", 200);
        assert!(
            s.files.iter().any(|f| f.path == "notes/brief.md"),
            "{:?}",
            s.files
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn secrets_and_binaries_are_skipped_with_a_note() {
        let (dir, ws) = tmp_ws();
        std::fs::write(dir.join("token.txt"), [0u8, 1, 2, 3]).unwrap();
        let s = collect_for(&ws, "读一下 .env 和 token.txt", 200);
        assert!(s.files.is_empty(), "{:?}", s.files);
        let note = s.note.unwrap_or_default();
        assert!(note.contains(".env"), "{note}");
        assert!(note.contains("token.txt"), "{note}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn entry_budget_truncates_and_flags() {
        let (dir, ws) = tmp_ws();
        for i in 0..30 {
            std::fs::write(dir.join(format!("f{i}.md")), "x").unwrap();
        }
        let s = collect_for(&ws, "", 5);
        assert!(s.tree.len() <= 5, "{:?}", s.tree);
        assert!(
            s.truncated,
            "被预算截断时必须标明，否则 planner 以为只有这几个文件"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn long_file_is_cut_and_says_so() {
        let (dir, ws) = tmp_ws();
        let long: String = "字".repeat(5000);
        std::fs::write(dir.join("notes/long.md"), &long).unwrap();
        let snap = collect(&ws, "看看 notes/long.md", 200, 2, 3, 100);
        let f = snap
            .files
            .iter()
            .find(|f| f.path == "notes/long.md")
            .unwrap();
        assert_eq!(f.head.chars().count(), 100);
        assert!(f.truncated);
        assert_eq!(f.total_chars, 0, "截断了就不知道全文字数，不许瞎报");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn candidates_ignore_urls_and_markup() {
        let c = candidates("看 https://example.com/a.md 和 `notes/a.md`，别碰 *.md");
        assert!(c.iter().any(|t| t == "notes/a.md"));
        assert!(!c.iter().any(|t| t.contains("://")));
        assert!(!c.iter().any(|t| t.contains('*')));
    }
}
