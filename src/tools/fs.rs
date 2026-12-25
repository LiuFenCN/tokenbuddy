//! 文件工具。
//!
//! 三个工具，风险分级刻意不同：
//!  - `fs.list` / `fs.read` 是 `Read`，自动放行（只读不会毁东西）
//!  - `fs.write` 是 `LocalWrite`，必须过人（写错文件是真实且常见的损失）
//!
//! 所有路径都经 [`crate::tools::Workspace`] 解析，工具本身拿不到"随便拼路径"的能力。

use futures::future::BoxFuture;
use serde_json::{json, Value};

use super::{object_schema, str_arg, truncate, Tool, ToolContext, ToolOutcome};
use crate::domain::entity::RiskLevel;

/// 解析工具看到的路径。
///
/// 选中项目后（`cx.project = Some("main")`），模型嘴里的 `清单.md`、
/// `docs/x.md` 这类相对路径都该落在**项目目录里**——用户选的就是"在哪干活"。
/// 之前一律按工作区根解析：模型写 `清单.md`，文件就跑到 `workspace/清单.md`，
/// 界面上的项目文件列表里看不到，用户以为没写成功。
///
/// 已经写了项目前缀（`main/...`）、绝对路径、或 `..` 的，原样交给沙箱判。
fn resolve_path(cx: &ToolContext, rel: &str) -> Result<std::path::PathBuf, String> {
    let trimmed = rel.trim();
    let normalized = trimmed.replace('\\', "/");
    if let Some(project) = cx
        .project
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        let prefixed = normalized.starts_with(&format!("{project}/")) || normalized == project;
        let escapes = normalized.starts_with('/')
            || normalized.starts_with("..")
            || normalized.contains(':')
            || prefixed;
        if !escapes {
            let inside = format!("{project}/{normalized}");
            return cx.ws.resolve(&inside).map_err(|e| e.to_string());
        }
    }
    cx.ws.resolve(trimmed).map_err(|e| e.to_string())
}

/// 读操作失败时，直接把"能用的那个文件"找出来。
///
/// 小模型最贵的一步是**改对参数**：只回一句"文件不存在"，它下一条大概率还是
/// 同一个名字（真机实测：给了推荐路径，它照样原样再撞一次）。所以这里自己扫
/// 一遍工作区，同名的直接返回绝对路径 —— 调用方读完再把"我改用了哪个路径"说清。
///
/// 只读、只扫已有目录，深度和条目都设上限 —— 工作区里可能躺着几万个文件。
fn suggest_same_name(
    cx: &ToolContext,
    rel: &str,
) -> Option<(std::path::PathBuf, String)> {
    let want = std::path::Path::new(&rel.trim().replace('\\', "/"))
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())?;
    let root = cx.ws.root().to_path_buf();
    let mut same: Vec<String> = Vec::new();
    let mut near: Vec<String> = Vec::new();
    let mut budget = 3000usize;
    scan(&root, &root, 0, &want, &mut same, &mut near, &mut budget);
    // 浅的优先：根目录的 todo.txt 比 main/old/todo.txt 更像用户说的那个
    same.sort_by_key(|p| p.matches('/').count());
    let shown = same.into_iter().next()?;
    let full = root.join(&shown);
    full.is_file().then_some((full, shown))
}

/// 没有同名文件时，给一条"名字接近/目录里现有"的提示，帮模型换对名字。
fn suggest_near(cx: &ToolContext, rel: &str) -> Option<String> {
    let want = std::path::Path::new(&rel.trim().replace('\\', "/"))
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())?;
    let root = cx.ws.root().to_path_buf();
    let mut same: Vec<String> = Vec::new();
    let mut near: Vec<String> = Vec::new();
    let mut budget = 1200usize;
    scan(&root, &root, 0, &want, &mut same, &mut near, &mut budget);
    if !near.is_empty() {
        return Some(format!(
            "工作区里名字接近的有：{}。",
            near.iter()
                .take(3)
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join("、")
        ));
    }
    // 连相近的都没有：至少把目标目录里现有的名字报出来，比让模型再猜一遍强。
    if let Some(parent) = std::path::Path::new(&rel.trim().replace('\\', "/")).parent() {
        let dir = if parent.as_os_str().is_empty() {
            root.clone()
        } else {
            root.join(parent)
        };
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let names = rd
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| !n.starts_with('.'))
                .take(12)
                .collect::<Vec<_>>();
            if !names.is_empty() {
                return Some(format!(
                    "这个目录里现有：{}。",
                    names
                        .iter()
                        .map(|n| format!("`{n}`"))
                        .collect::<Vec<_>>()
                        .join("、")
                ));
            }
        }
    }
    None
}

/// 扫工作区找同名/近名文件。跳过保留目录和明显的依赖目录。
fn scan(
    root: &std::path::Path,
    dir: &std::path::Path,
    depth: usize,
    want: &str,
    same: &mut Vec<String>,
    near: &mut Vec<String>,
    budget: &mut usize,
) {
    const SKIP: [&str; 7] = [
        ".harness", ".trash", ".archive", ".git", "node_modules", "target", "__pycache__",
    ];
    if depth > 3 || *budget == 0 || same.len() >= 3 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        if *budget == 0 || same.len() >= 3 {
            return;
        }
        *budget -= 1;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || SKIP.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            scan(root, &path, depth + 1, want, same, near, budget);
            continue;
        }
        let lower = name.to_lowercase();
        let rel = path
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| name.clone());
        if lower == want {
            same.push(rel);
        } else if near.len() < 3
            && (lower.contains(want.trim_end_matches(|c: char| !c.is_alphanumeric()))
                || want.contains(lower.trim_end_matches(|c: char| !c.is_alphanumeric())))
        {
            near.push(rel);
        }
    }
}

/// 读操作的解析：项目前缀是**首选**，不是铁律。
///
/// 真机上「读一下 todo.txt」的文件在工作区根，而项目根是 `main/`，
/// 前缀一加就变成 `main/todo.txt`（不存在），模型连拿三次「文件不存在」，
/// 最后被收尾核对判成"没读过文件"。读是安全的：两处都试，谁在就用谁；
/// 都不在才回项目路径的报错 —— 报错里的名字和用户说的一致，模型好改。
fn resolve_read_target(cx: &ToolContext, rel: &str) -> Result<std::path::PathBuf, String> {
    let first = resolve_path(cx, rel)?;
    if first.exists() {
        return Ok(first);
    }
    if let Ok(at_root) = cx.ws.resolve(rel.trim()) {
        if at_root.exists() {
            return Ok(at_root);
        }
    }
    Ok(first)
}

/// 只读路径的两类失败必须分开：用户拒绝时用 `ok: true` 回一句"别再试了"，
/// 否则模型会把拒绝当成工具故障，换个写法继续申请同一份文件。
enum ReadPathError {
    Normal(String),
    Denied(String),
}

/// `fs.read` / `fs.list` 专用：先按工作区规则解析；绝对路径再走
/// 白名单 + 用户授权。写工具一律不调用它。
async fn resolve_read_path(cx: &ToolContext, rel: &str) -> Result<std::path::PathBuf, ReadPathError> {
    match resolve_read_target(cx, rel) {
        Ok(p) => return Ok(p),
        Err(normal) => {
            let normalized = rel.trim().replace('\\', "/");
            let absolute = std::path::Path::new(&normalized).is_absolute()
                || normalized
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_alphabetic())
                    && normalized.as_bytes().get(1) == Some(&b':');
            if !absolute {
                return Err(ReadPathError::Normal(normal));
            }
        }
    }
    match cx.ws.resolve_read(rel, &cx.emit, &cx.cancel).await {
        Ok(Some(p)) => Ok(p),
        Ok(None) => Err(ReadPathError::Normal(
            "这个路径工作区内读不到，也没有外部只读授权。".into(),
        )),
        Err(super::SandboxError::ExternalDenied(msg)) => Err(ReadPathError::Denied(msg)),
        Err(e) => Err(ReadPathError::Normal(e.to_string())),
    }
}

/// 单次读取送给模型的上限。再大模型也读不完，只会挤掉别的上下文。
/// 单次 fs.read 返回给模型的上限（字符）。**不能小于常见单文件小游戏**：
/// 之前 12_000 字符，刚好把 12_193 字符的 snake.html 尾部 193 个字符截掉，
/// 模型拿到的是“有 <script> 没 </script>”的残篇，再 fs.write 回来必然
/// 被结构校验拦下，看起来像模型不会改。20k 能完整覆盖当前这类单文件 HTML。
const READ_MAX_CHARS: usize = 20_000;
/// 写文件上限。防模型一次性生成一个几十兆的文件把磁盘写满。
const WRITE_MAX_BYTES: usize = 512 * 1024;
/// 列目录上限。
const LIST_MAX_ENTRIES: usize = 200;

/// HTML 里 `<script>` 的粗粒度结构检查。不替代浏览器/编译器，
/// 但能挡住真机里最伤人的那种错误：模型多补或少补一个 `}`，
/// 页面加载直接白屏，却还在回答“已改好”。
fn html_structure_issue(rel: &str, content: &str) -> Option<String> {
    let lower = rel.to_ascii_lowercase();
    if !(lower.ends_with(".html") || lower.ends_with(".htm")) {
        return None;
    }
    let opens = content.matches("<script").count();
    let closes = content.matches("</script>").count();
    if opens != closes {
        return Some(format!(
            "<script> 标签不配对：{opens} 个开始、{closes} 个结束。页面会加载不完整。"
        ));
    }
    if opens == 0 {
        return None;
    }

    let start = content.find("<script")?;
    let body_start = content[start..].find('>')? + start + 1;
    let end = content.rfind("</script>")?;
    let body = &content[body_start..end];

    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Normal,
        Single,
        Double,
        Template,
        LineComment,
        BlockComment,
    }
    let mut state = State::Normal;
    let mut depth: i32 = 0;
    let mut escaped = false;
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match state {
            State::Normal => match c {
                '\'' => state = State::Single,
                '"' => state = State::Double,
                '`' => state = State::Template,
                '/' if chars.peek() == Some(&'/') => {
                    chars.next();
                    state = State::LineComment;
                }
                '/' if chars.peek() == Some(&'*') => {
                    chars.next();
                    state = State::BlockComment;
                }
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth < 0 {
                        return Some("脚本里多了一个 `}`：括号已经不配平。".into());
                    }
                }
                _ => {}
            },
            State::Single | State::Double => {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if (state == State::Single && c == '\'')
                    || (state == State::Double && c == '"')
                {
                    state = State::Normal;
                }
            }
            State::Template => {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '`' {
                    state = State::Normal;
                }
            }
            State::LineComment => {
                if c == '\n' {
                    state = State::Normal;
                }
            }
            State::BlockComment => {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    state = State::Normal;
                }
            }
        }
    }
    match state {
        State::Single | State::Double | State::Template => {
            return Some("脚本里有没闭合的字符串。".into())
        }
        State::BlockComment => return Some("脚本里有没闭合的块注释。".into()),
        _ => {}
    }
    if depth != 0 {
        return Some(format!(
            "脚本大括号不配平：还差 {} 个 `}}`。页面会直接报语法错误。",
            depth
        ));
    }
    None
}

/* ================================================================== *
 * fs.list
 * ================================================================== */

pub struct ListTool;

impl Tool for ListTool {
    fn name(&self) -> &str {
        "fs.list"
    }

    fn description(&self) -> &str {
        "列出目录条目（不递归）。默认看工作区，路径写 `.` 表示工作区根目录。\
         用户明确给出的本机绝对路径也可以填，界面会弹窗让用户决定是否允许只读访问；\
         用户拒绝就换别的材料，不要再试。"
    }

    fn parameters(&self) -> Value {
        object_schema(
            &[("path", "string", "工作区相对目录路径，或用户给出的绝对路径（需用户同意只读）")],
            &[],
        )
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }

    /// 只读、无共享状态：一轮里读几个目录可以并发。
    fn supports_parallel(&self) -> bool {
        true
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let rel = str_arg(&args, "path").unwrap_or_else(|| ".".into());
            let dir = match resolve_read_path(cx, &rel).await {
                Ok(p) => p,
                Err(ReadPathError::Normal(e)) => return ToolOutcome::err(e),
                Err(ReadPathError::Denied(msg)) => {
                    return ToolOutcome::ok(format!("用户的最终决定（不是工具故障，不要重试）：{msg}"))
                }
            };
            if !dir.exists() {
                return ToolOutcome::err(format!(
                    "目录不存在：{rel}。用 `fs.list` 配合 `.` 先看工作区根目录下有什么。"
                ));
            }
            if !dir.is_dir() {
                return ToolOutcome::err(format!("{rel} 不是目录。读文件用 `fs.read`。"));
            }

            let entries = match std::fs::read_dir(&dir) {
                Ok(e) => e,
                Err(e) => return ToolOutcome::err(format!("无法读取目录 {rel}：{e}")),
            };

            let mut rows: Vec<(String, bool, u64)> = Vec::new();
            for ent in entries.flatten() {
                let name = ent.file_name().to_string_lossy().to_string();
                // 系统保留目录对模型不可见：看见它就会想读、想"整理"，
                // 而它装的是快照 —— 让模型碰它等于让回滚失去意义
                if name.eq_ignore_ascii_case(".harness") {
                    continue;
                }
                let meta = match ent.metadata() {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                rows.push((
                    name,
                    meta.is_dir(),
                    if meta.is_dir() { 0 } else { meta.len() },
                ));
            }
            rows.sort_by(|a, b| (b.1, a.0.to_lowercase()).cmp(&(a.1, b.0.to_lowercase())));

            if rows.is_empty() {
                return ToolOutcome::ok(format!("目录 {rel} 是空的。"));
            }
            let total = rows.len();
            let file_count = rows.iter().filter(|r| !r.1).count();
            let total_bytes: u64 = rows.iter().filter(|r| !r.1).map(|r| r.2).sum();
            // 只给每个文件的人读大小，模型就会自己拿四舍五入后的 KB 相加：
            // 真机上 6 个文件实际 12,751 字节，它写成 12,751.6。
            // 直接给准确合计，别让模型做这种没必要的估算。
            let mut out = format!(
                "目录 {rel}（共 {total} 项，{file_count} 个文件，合计 {total_bytes} B / {}）：\n",
                human_size(total_bytes)
            );
            out.push_str("用户要文件名时，回复必须逐个写出下面的名字，不能只报数量。\n");
            for (name, is_dir, size) in rows.iter().take(LIST_MAX_ENTRIES) {
                if *is_dir {
                    out.push_str(&format!("  [目录] {name}/\n"));
                } else {
                    out.push_str(&format!("  [文件] {name}  {}\n", human_size(*size)));
                }
            }
            if total > LIST_MAX_ENTRIES {
                out.push_str(&format!(
                    "…（另有 {} 项未列出）\n",
                    total - LIST_MAX_ENTRIES
                ));
            }
            ToolOutcome::ok(out)
        })
    }
}

/* ================================================================== *
 * fs.read
 * ================================================================== */

pub struct ReadTool;

impl Tool for ReadTool {
    fn name(&self) -> &str {
        "fs.read"
    }

    fn description(&self) -> &str {
        "读取文本文件的内容。默认是工作区里的笔记、配置、草稿；\
         用户明确给出的本机绝对路径也可以填，界面会弹窗让用户决定是否允许只读访问，\
         同意后就能真正读到技能文档之类的材料。二进制文件会提示而不会硬读。"
    }

    fn parameters(&self) -> Value {
        object_schema(
            &[(
                "path",
                "string",
                "工作区相对文件路径（如 notes/a.md），或用户给出的绝对路径（需用户同意只读）",
            )],
            &["path"],
        )
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }

    /// 只读、无共享状态：一轮里读几个文件可以并发。
    fn supports_parallel(&self) -> bool {
        true
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let Some(rel) = str_arg(&args, "path") else {
                return ToolOutcome::err("缺少 `path` 参数。");
            };
            let path = match resolve_read_path(cx, &rel).await {
                Ok(p) => p,
                Err(ReadPathError::Normal(e)) => return ToolOutcome::err(e),
                Err(ReadPathError::Denied(msg)) => {
                    return ToolOutcome::ok(format!("用户的最终决定（不是工具故障，不要重试）：{msg}"))
                }
            };
            if !path.exists() {
                // 找不到就自己找：同名文件直接读掉（读是幂等的、安全的），
                // 把小模型"再猜一次路径"那一轮省下来。真机上它完全不理
                // "推荐路径"这类提示，只会拿同一个参数再撞一次。
                if let Some((found, shown)) = suggest_same_name(cx, &rel) {
                    return match read_text_out(&shown, &found) {
                        Ok(body) => ToolOutcome::ok(format!(
                            "（提示：你给的 `{rel}` 不存在；工作区里有同名文件，已按 `{shown}` 读取。）\n{body}"
                        )),
                        Err(e) => ToolOutcome::err(format!(
                            "文件不存在：{rel}。工作区里有同名文件 `{shown}`，但{e}"
                        )),
                    };
                }
                return ToolOutcome::err(format!(
                    "文件不存在：{rel}。{}先用 `fs.list` 看看目录里有什么，不要猜文件名。",
                    match suggest_near(cx, &rel) {
                        Some(h) => format!("{h}找不到就照上面的名字再试。"),
                        None => String::new(),
                    }
                ));
            }
            if path.is_dir() {
                return ToolOutcome::err(format!("{rel} 是目录。列目录用 `fs.list`。"));
            }

            match read_text_out(&rel, &path) {
                Ok(out) => ToolOutcome::ok(out),
                Err(e) => ToolOutcome::err(e),
            }
        })
    }
}

/// 按路径读文本并排版成给模型看的形状。错误一律是"给人改"的原话。
fn read_text_out(shown: &str, path: &std::path::Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读不了 {shown}：{e}"))?;
    if bytes.iter().take(8192).any(|b| *b == 0) {
        return Err(format!(
            "{shown} 看着是二进制文件（{}），不是文本，读出来没有意义。",
            human_size(bytes.len() as u64)
        ));
    }

    // 有损解码：Windows 上的老文件常是 GBK，严格 UTF-8 会整份失败。
    // 少量乱码比"完全读不到"有用得多。
    let text = String::from_utf8_lossy(&bytes);
    // 输出格式给**小模型**看：以前是「[[正文开始]] … --- … ---」，
    // 标记和 Markdown 分隔线长得太像正文，1.7B 会把它数成文件里的行、
    // 甚至整段抄回去。改成先声明、再逐行带行号，行号一眼就能区分。
    let total_lines = text.lines().count();
    let mut out = if text.is_empty() {
        format!("已读取 {shown}（空文件，0 字节）。文件里没有任何内容。")
    } else {
        let body = truncate(&text, READ_MAX_CHARS);
        let numbered: String = body
            .lines()
            .enumerate()
            .map(|(i, line)| format!("{}| {line}\n", i + 1))
            .collect();
        format!(
            "已读取 {shown}（{total_lines} 行，{} 字节 / {}）。\
             下面是文件正文；每行开头的「行号|」只用于定位，不属于文件内容：\n{numbered}",
            bytes.len(),
            human_size(bytes.len() as u64)
        )
    };
    if text.chars().count() > READ_MAX_CHARS {
        out.push_str(
            "\n[注意：上面只是文件的前半段，不是完整内容。\
             不要把这段残篇直接写回（会截断文件）；\
             要做整份改版，请重新用能读全的方式拿到完整文件，或用 fs.edit 按明确的一小段原文替换。]",
        );
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

/* ================================================================== *
 * fs.write
 * ================================================================== */

/// 有些模型会把工具参数拼成一句话写进正文：
/// `name:tb-u03b.md content:u03 preview ok`。
/// 只有当 `name:` 后面确实就是**当前目标文件名**时才剥掉外壳；
/// 正常正文里恰好出现 "name:" 不会被误伤。
fn strip_name_content_wrapper(rel: &str, content: &str) -> String {
    let base = rel.rsplit(['/', '\\']).next().unwrap_or(rel);
    let trimmed = content.trim_start();
    let Some(rest) = trimmed.strip_prefix("name:") else {
        return content.to_string();
    };
    let rest = rest.trim_start().trim_start_matches('`');
    let Some(after_name) = rest.strip_prefix(base) else {
        return content.to_string();
    };
    let after_name = after_name.trim_start_matches('`').trim_start();
    let Some(body) = after_name.strip_prefix("content:") else {
        return content.to_string();
    };
    let body = body.trim_start_matches('`').trim_start();
    if body.is_empty() {
        content.to_string()
    } else {
        body.to_string()
    }
}

pub struct WriteTool;

/// 写盘前的确定性校验：外壳剥离、体积上限、来源 URL。
///
/// 审批之前和真正执行之前都走这一份，避免"先让用户批准、再因为缺 URL 打回、
/// 下一轮又弹同一张审批"这种双重打扰。
/// `fs.read` 的正文现在带「行号|」前缀。小模型常把整段连行号一起抄回文件，
/// 于是文件里多出 `1| `。只有**每一非空行都按 1..n 顺序编号**时才剥掉前缀；
/// 只要有一个数字跳号/缺前缀，就原样保留（正常文件也可能长这样）。
fn strip_listing_numbers(content: &str) -> String {
    let mut lines = Vec::new();
    let mut expect = 1usize;
    for line in content.lines() {
        if line.trim().is_empty() {
            lines.push(String::new());
            continue;
        }
        let t = line.trim_start();
        let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
        let Ok(n) = t[..digits].parse::<usize>() else {
            return content.to_string();
        };
        if n != expect || !t[digits..].starts_with("| ") {
            return content.to_string();
        }
        lines.push(t[digits + 2..].to_string());
        expect += 1;
    }
    if expect == 1 {
        return content.to_string();
    }
    lines.join("\n")
}

fn prepare_write_content(
    rel: &str,
    raw_content: &str,
    goal: Option<&str>,
) -> Result<String, String> {
    // 真机 U03：模型把 `name:tb-u03b.md content:u03 preview ok`
    // 整串当正文写进去，文件“存在”但内容是错的。
    // 只在这串前缀确实指向当前文件时才剥掉，避免误伤正常正文。
    let content = strip_name_content_wrapper(rel, raw_content);
    let content = strip_listing_numbers(&content);
    if content.len() > WRITE_MAX_BYTES {
        return Err(format!(
            "内容太长（{}），超过上限 {}。请拆成几个文件，或只写要点。",
            human_size(content.len() as u64),
            human_size(WRITE_MAX_BYTES as u64)
        ));
    }
    // 用户说“把结论和来源写到这个文件”，来源就必须在**文件正文**里。
    // 真机 T05：模型把日期写进文件，却把 URL 只放在聊天总结里；
    // 任务级验收看的是整份交付，于是“文件其实没有来源”也能过。
    if goal.is_some_and(|g| g.contains("来源"))
        && !content.contains("http://")
        && !content.contains("https://")
    {
        return Err(
            "写入被挡住：用户要求把来源写进这个文件，但正文里一个 URL 都没有。\
             请把搜索结果里的来源链接（http/https 开头）写进正文再交。"
                .to_string(),
        );
    }
    Ok(content)
}

impl Tool for WriteTool {
    fn name(&self) -> &str {
        "fs.write"
    }

    fn description(&self) -> &str {
        "把内容写入工作区内的文件（覆盖写；父目录不存在会自动创建）。\
         整份重写、大范围改版、生成一个新版本时优先用它，`content` 必须是完整文件。\
         需要用户批准；写入前会自动存档，用户可撤销。"
    }

    fn parameters(&self) -> Value {
        object_schema(
            &[
                (
                    "path",
                    "string",
                    "相对工作区的文件路径，如 `drafts/brief.md`",
                ),
                ("content", "string", "要写入的完整文本内容"),
            ],
            &["path", "content"],
        )
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::LocalWrite
    }

    /// 审批前先挡掉"批准了也写不进去"的情况：缺参数、缺来源、超长。
    fn precheck(&self, args: &Value, cx: &ToolContext) -> Option<ToolOutcome> {
        let Some(rel) = str_arg(args, "path") else {
            return Some(ToolOutcome::err("缺少 `path` 参数。"));
        };
        let Some(raw_content) = args["content"].as_str() else {
            return Some(ToolOutcome::err("缺少 `content` 参数（要写入的文本）。"));
        };
        prepare_write_content(&rel, raw_content, cx.task_goal.as_deref())
            .err()
            .map(ToolOutcome::err)
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let Some(rel) = str_arg(&args, "path") else {
                return ToolOutcome::err("缺少 `path` 参数。");
            };
            let Some(raw_content) = args["content"].as_str() else {
                return ToolOutcome::err("缺少 `content` 参数（要写入的文本）。");
            };
            let content = match prepare_write_content(&rel, raw_content, cx.task_goal.as_deref()) {
                Ok(c) => c,
                Err(e) => return ToolOutcome::err(e),
            };

            let path = match resolve_path(cx, &rel) {
                Ok(p) => p,
                Err(e) => return ToolOutcome::err(e.to_string()),
            };

            let create_only = args["create_only"].as_bool() == Some(true);
            if create_only && (path.exists() || path != cx.ws.root().join(&rel)
                || !path.parent().is_some_and(|p| p.is_dir())) {
                return ToolOutcome::err("只允许在原目录中新建指定文件，不覆盖、不重定向、不新建目录。");
            }

            // 整份覆盖但内容和原文件一字不差，等于什么都没做。模型在长会话里
            // 很常见：读一遍旧文件，嘴上说“改好了”，然后把旧内容原样 fs.write。
            // 不拦就会返回 ok，验收时文件时间都没变。
            if !create_only && path.exists() {
                if let Ok(old) = std::fs::read(&path) {
                    if old == content.as_bytes() {
                        // 目标状态已经满足，这不是失败：重复执行同一条写入
                        // （例如重跑验收用例、恢复同一份配置）应当幂等成功。
                        // 真机 T02 第二次 fs.write 正因此被判失败，任务多跑一轮。
                        return ToolOutcome::ok(format!(
                            "{rel} 已经是目标内容，本次没有改动（内容一致，文件已存在）。"
                        ));
                    }
                }
            }

            if let Some(issue) = html_structure_issue(&rel, &content) {
                return ToolOutcome::err(format!(
                    "写入被挡住：{issue} 请先把脚本补完整再写，别把坏文件落盘。"
                ));
            }
            if let Some(hit) = placeholder_hit(&content) {
                return ToolOutcome::err(format!(
                    "写入被挡住：内容里还有占位符「{hit}」。这等于把“还没查/还没写”交给用户。\
                     请先用 web.search / weather.today / shell.exec / fs.read 拿到真实内容，\
                     查不到就明确写“没查到”，不要把占位符当成结果落盘。"
                ));
            }
            if looks_like_read_echo(&content) {
                return ToolOutcome::err(
                    "写入被挡住：这段内容看着是 `fs.read` 的工具输出（开头是“已读取…”，\
                     还带着 `---` 分隔线），不是文件原文。不要把工具结果整段抄回文件；\
                     要保留原内容就直接说明无需修改，要改写就只写真正的正文。"
                        .to_string(),
                );
            }

            // 父目录不存在就建。旧版坚持"必须已存在"，理由是怕模型层级搞错时
            // 文件散落；但真机台阶测试里这是硬伤：工作区没有 mkdir 工具，
            // 模型要写 notes/hello.txt 只能反复报"父目录不存在"，最后编一句
            // "已创建"糊弄验收。路径仍被 Workspace 限制在工作区内，审批弹窗
            // 也会显示完整路径 —— 比"根本写不进去"可控。
            let Some(parent) = path.parent() else {
                return ToolOutcome::err(format!("无法确定 {rel} 的父目录。"));
            };
            if !parent.exists() {
                if create_only { return ToolOutcome::err("补做目标目录不存在，未写入"); }
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return ToolOutcome::err(format!(
                        "父目录创建失败：{}（{e}）",
                        cx.ws.relative(parent)
                    ));
                }
            }

            // 写之前先拍张照。**这一步失败就不写** ——
            // "快照拿不到也照写"等于把回滚变成安慰剂，而它会在真正需要
            // 撤回来的那天才暴露（那时已经撤不回了）
            let manifest = match cx.ws.snapshot_before_write(
                cx.emit.run_id().as_str(),
                cx.emit.task_id().as_str(),
                &format!("fs.write:{rel}"),
                std::slice::from_ref(&rel),
            ) {
                Ok(m) => m,
                Err(e) => {
                    return ToolOutcome::err(format!(
                        "写入前的快照失败（{e}），为了不留下撤不回的改动，这次没有写。"
                    ))
                }
            };
            // 顺序很重要：快照事件先落库，回放时才是"先存后改"
            let _ = cx.emit.workspace_snapshot(&manifest);

            let existed = path.exists();
            let write = if create_only {
                use std::io::Write;
                if cx.cancel.is_cancelled() { return ToolOutcome::err("本轮已停止，未写入"); }
                std::fs::File::create_new(&path).and_then(|mut f| f.write_all(content.as_bytes()))
            } else {
                std::fs::write(&path, content.as_bytes())
            };
            match write {
                Ok(()) => ToolOutcome::ok(format!(
                    "{} {rel}（{}，{} 行）。写前已存档 {}，可回滚。",
                    if existed { "已覆盖" } else { "已新建" },
                    human_size(content.len() as u64),
                    content.lines().count(),
                    manifest.id
                )),
                Err(e) => ToolOutcome::err(format!("写入失败 {rel}：{e}")),
            }
        })
    }
}

/* ================================================================== *
 * fs.edit
 * ================================================================== */

pub struct EditTool;

impl Tool for EditTool {
    fn name(&self) -> &str {
        "fs.edit"
    }

    fn description(&self) -> &str {
        "对工作区内的文本文件做精确小范围替换：把 `old` 换成 
ew`。默认要求 old 唯一出现；\
         多处相同时要显式 replace_all=true。`old` 应控制在几十行内、逐字照抄；\
         整份重写、大段改写请改用 fs.write 写完整新文件，否则很容易因为 old 匹配不上而反复失败。"
    }

    fn parameters(&self) -> Value {
        object_schema(
            &[
                ("path", "string", "相对工作区的文件路径"),
                (
                    "old",
                    "string",
                    "要被替换的原文，必须精确匹配（含空格/换行）",
                ),
                ("new", "string", "替换后的文本"),
                ("replace_all", "boolean", "是否替换全部匹配，默认 false"),
            ],
            &["path", "old", "new"],
        )
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::LocalWrite
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let Some(rel) = str_arg(&args, "path") else {
                return ToolOutcome::err("缺少 `path` 参数。");
            };
            let Some(old) = args["old"].as_str() else {
                return ToolOutcome::err("缺少 `old` 参数（要替换的原文）。");
            };
            let Some(new) = args["new"].as_str() else {
                return ToolOutcome::err(
                    "缺少 
ew` 参数（替换后的文本）。",
                );
            };
            if old.is_empty() {
                return ToolOutcome::err("`old` 不能为空；空字符串会匹配任意位置，容易改坏文件。");
            }
            if old == new {
                return ToolOutcome::err(
                    "`old` 和 
ew` 完全相同，这次编辑不会产生任何变化。请检查是不是漏了要改的那一处。",
                );
            }
            let replace_all = args["replace_all"].as_bool().unwrap_or(false);

            // 参数、写前快照、最终核验都使用同一个工作区键。不能把项目外的同名文件拍成底片。
            let key = match crate::core::deliverable::project_file_key(cx.project.as_deref(), &rel) {
                Ok(k) => k,
                Err(e) => return ToolOutcome::err(e),
            };
            let path = match cx.ws.resolve(&key) {
                Ok(p) if p == cx.ws.root().join(&key) => p,
                Ok(_) => return ToolOutcome::err("目标路径发生重定向，未编辑"),
                Err(e) => return ToolOutcome::err(e.to_string()),
            };
            if !path.exists() {
                return ToolOutcome::err(format!(
                    "文件不存在：{rel}。先用 `fs.list` 确认路径，或用 `fs.write` 新建。"
                ));
            }
            if path.is_dir() {
                return ToolOutcome::err(format!("{rel} 是目录，不是文件。"));
            }
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => return ToolOutcome::err(format!("读不了 {rel}：{e}")),
            };
            if bytes.iter().take(8192).any(|b| *b == 0) {
                return ToolOutcome::err(format!("{rel} 看着是二进制文件，不能用文本替换。"));
            }
            let content = String::from_utf8_lossy(&bytes).to_string();
            let count = content.matches(old).count();
            if count == 0 {
                let old_chars = old.chars().count();
                if old_chars > 3_000 {
                    return ToolOutcome::err(format!(
                        "在 {rel} 里没找到这段原文（`old` 有 {old_chars} 字，太大了，\
                         整段精确匹配几乎不可能命中）。要整份重写或大段改，\
                         请改用 fs.write，把改完的完整新文件一次写进去。"
                    ));
                }
                return ToolOutcome::err(format!(
                    "在 {rel} 里没找到这段原文（`old` 有 {old_chars} 字）。\
                     检查是否多了/少了空格、换行或标点；不要用模糊猜测的旧文本。"
                ));
            }
            if count > 1 && !replace_all {
                return ToolOutcome::err(format!(
                    "{rel} 里这段原文出现了 {count} 次，无法确定改哪一处。\
                     请把 `old` 写得更长、更唯一，或显式传 replace_all=true。"
                ));
            }
            let mut next = if replace_all {
                content.replace(old, new)
            } else {
                content.replacen(old, new, 1)
            };
            // 把 old 换成“新内容里又包含 old”的做法，等于 old 还留在文件里。
            // 真机 R08：要求把第二行 two 改成 changed，模型交出的文件却是
            // one / changed / two，旧值根本没被替换掉。要保留旧值就整份改写，
            // 不能用一次 edit 假装替换。
            if !old.is_empty() && old != new && new.contains(old) {
                return ToolOutcome::err(format!(
                    "替换后的内容里还包含被替换的原文「{old}」，旧值没有真正消失。\
                     请把 
ew` 写成真正要留下的新内容；确实要保留旧值就改用 fs.write 整份改写并说明。"
                ));
            }
            // fs.read 的旧分隔线是 `---`，模型偶尔会把结尾那一行也抄进来。
            // 原文件本来不以 `---` 结尾时，去掉这次新引入的尾部 `---`。
            if !content.trim_end().ends_with("---") && next.trim_end().ends_with("---") {
                let t = next.trim_end();
                if let Some(i) = t.rfind("\n---") {
                    next = t[..i].to_string();
                }
            }
            if next.len() > WRITE_MAX_BYTES {
                return ToolOutcome::err(format!(
                    "改完会变成 {}，超过上限 {}。请拆文件或缩小改动。",
                    human_size(next.len() as u64),
                    human_size(WRITE_MAX_BYTES as u64)
                ));
            }
            if next == content {
                return ToolOutcome::err(format!("{rel} 替换前后完全一致，没有产生实际修改。"));
            }
            if let Some(issue) = html_structure_issue(&rel, &next) {
                return ToolOutcome::err(format!(
                    "修改被挡住：{issue} 这次改动没有落盘，请先补完整结构再重试。"
                ));
            }

            let manifest = match cx.ws.snapshot_before_write(
                cx.emit.run_id().as_str(),
                cx.emit.task_id().as_str(),
                &format!("fs.edit:{rel}"),
                std::slice::from_ref(&key),
            ) {
                Ok(m) => m,
                Err(e) => {
                    return ToolOutcome::err(format!(
                        "改动前的快照失败（{e}），为了不留下撤不回的改动，这次没有改。"
                    ))
                }
            };
            let _ = cx.emit.workspace_snapshot(&manifest);

            match std::fs::write(&path, next.as_bytes()) {
                Ok(()) => ToolOutcome::ok(format!(
                    "已修改 {rel}：替换 {} 处，{} -> {} 字节。改前已存档 {}，可回滚。",
                    if replace_all { count } else { 1 },
                    human_size(bytes.len() as u64),
                    human_size(next.len() as u64),
                    manifest.id
                )),
                Err(e) => ToolOutcome::err(format!("写入失败 {rel}：{e}")),
            }
        })
    }
}

/* ================================================================== *
 * fs.patch
 * ================================================================== */

/// 多处替换一次提交：一次给出"这几段旧文本 → 新文本"，要么全改，要么一处不动。
///
/// 为什么不把 `fs.edit` 的 `old` 写长一点凑合：改五处就是五次审批、五次快照、
/// 五次半途而废的机会，最后一次失败时前四次已经落盘了。Codex 用 V4A 表达的
/// 也是同一件事 —— 一次请求里说清多处改动，任何一块锚点对不上就整份拒绝。
///
/// 与 V4A 的差别：V4A 是自定义文本格式，本地小模型抄格式抄不齐（少一个 `@@`
/// 整份就废）。这里收结构化的 `edits`，锚点规则和 `fs.edit` 完全一致，
/// 模型已经会写它。
pub struct PatchTool;

/// 一次 patch 最多几块。再多就不该用 patch，而是整份重写。
const PATCH_MAX_BLOCKS: usize = 20;

impl Tool for PatchTool {
    fn name(&self) -> &str {
        "fs.patch"
    }

    fn description(&self) -> &str {
        "一次改文件里的多处地方：`edits` 里每块给 {find, replace}，按顺序应用。\
         要么全部命中并落盘，要么整份拒收、一处都不动。\
         每块 `find` 必须逐字照抄文件里的原文且只出现一次（确实要多处替换就对该块传 all=true）。\
         只改一两处用 fs.edit 更省事；整份重写用 fs.write。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "相对工作区的文件路径"},
                "edits": {
                    "type": "array",
                    "maxItems": PATCH_MAX_BLOCKS,
                    "description": "要应用的替换块，按顺序执行",
                    "items": {
                        "type": "object",
                        "properties": {
                            "find": {"type": "string", "description": "原文，必须精确匹配且唯一"},
                            "replace": {"type": "string", "description": "替换后的文本"},
                            "all": {"type": "boolean", "description": "这一块是否替换全部匹配，默认 false"}
                        },
                        "required": ["find", "replace"]
                    }
                }
            },
            "required": ["path", "edits"]
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::LocalWrite
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let Some(rel) = str_arg(&args, "path") else {
                return ToolOutcome::err("缺少 `path` 参数。");
            };
            let Some(edits) = args["edits"].as_array() else {
                return ToolOutcome::err(
                    "缺少 `edits` 数组。每块给 {find, replace}，找不到要改的原文就先 fs.read。",
                );
            };
            if edits.is_empty() {
                return ToolOutcome::err("`edits` 是空的，这次调用什么都不会改。");
            }
            if edits.len() > PATCH_MAX_BLOCKS {
                return ToolOutcome::err(format!(
                    "一次 {} 块太多（上限 {PATCH_MAX_BLOCKS}）。改动这么多请用 fs.write 整份重写。",
                    edits.len()
                ));
            }

            // 路径、快照、核验共用同一个工作区键，和 fs.edit 一条规矩。
            let key = match crate::core::deliverable::project_file_key(cx.project.as_deref(), &rel) {
                Ok(k) => k,
                Err(e) => return ToolOutcome::err(e),
            };
            let path = match cx.ws.resolve(&key) {
                Ok(p) if p == cx.ws.root().join(&key) => p,
                Ok(_) => return ToolOutcome::err("目标路径发生重定向，未编辑"),
                Err(e) => return ToolOutcome::err(e.to_string()),
            };
            if !path.exists() {
                return ToolOutcome::err(format!(
                    "文件不存在：{rel}。要新建请用 fs.write；先 fs.list 确认路径也可以。"
                ));
            }
            if path.is_dir() {
                return ToolOutcome::err(format!("{rel} 是目录，不是文件。"));
            }
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => return ToolOutcome::err(format!("读不了 {rel}：{e}")),
            };
            if bytes.iter().take(8192).any(|b| *b == 0) {
                return ToolOutcome::err(format!("{rel} 看着是二进制文件，不能用文本替换。"));
            }
            let content = String::from_utf8_lossy(&bytes).to_string();

            // 全在内存里算完再落盘：中途任何一块不成立就整份拒收，
            // 不会出现"前三块改了、第四块没改"的半成品文件。
            let mut next = content.clone();
            let total = edits.len();
            let mut applied = 0usize;
            for (i, edit) in edits.iter().enumerate() {
                let no = i + 1;
                let Some(find) = edit["find"].as_str() else {
                    return ToolOutcome::err(format!(
                        "第 {no}/{total} 块缺少 `find`（原文）。文件未改动。"
                    ));
                };
                let Some(replace) = edit["replace"].as_str() else {
                    return ToolOutcome::err(format!(
                        "第 {no}/{total} 块缺少 `replace`（替换后的文本）。文件未改动。"
                    ));
                };
                if find.is_empty() {
                    return ToolOutcome::err(format!(
                        "第 {no}/{total} 块的 `find` 是空的；空串会匹配任意位置。文件未改动。"
                    ));
                }
                let all = edit["all"].as_bool().unwrap_or(false);
                let hits = next.matches(find).count();
                if hits == 0 {
                    let lines = nearest_lines(&next, find);
                    let hint = if lines.is_empty() {
                        String::new()
                    } else {
                        format!("（文件里第 {} 行附近有相近的文本，先 fs.read 核对）", join_lines(&lines))
                    };
                    return ToolOutcome::err(format!(
                        "第 {no}/{total} 块没找到原文{hint}。`find` 要逐字照抄文件里的内容，\
                         包括空格和换行。文件未改动。"
                    ));
                }
                if hits > 1 && !all {
                    let lines = line_numbers_of(&next, find);
                    return ToolOutcome::err(format!(
                        "第 {no}/{total} 块的原文出现了 {hits} 次（第 {} 行），不知道改哪一处。\
                         把 `find` 写长一点让它唯一，或这一块传 all=true。文件未改动。",
                        join_lines(&lines)
                    ));
                }
                next = if all {
                    next.replace(find, replace)
                } else {
                    next.replacen(find, replace, 1)
                };
                applied += 1;
            }

            if next == content {
                return ToolOutcome::err(format!(
                    "改完和原文完全一致，没有产生实际修改：{rel}。检查 `replace` 是不是抄成了原文。"
                ));
            }
            if next.len() > WRITE_MAX_BYTES {
                return ToolOutcome::err(format!(
                    "改完会变成 {}，超过上限 {}。请拆文件或缩小改动。",
                    human_size(next.len() as u64),
                    human_size(WRITE_MAX_BYTES as u64)
                ));
            }
            if let Some(issue) = html_structure_issue(&rel, &next) {
                return ToolOutcome::err(format!(
                    "修改被挡住：{issue} 这次改动没有落盘，请先补完整结构再重试。"
                ));
            }

            let manifest = match cx.ws.snapshot_before_write(
                cx.emit.run_id().as_str(),
                cx.emit.task_id().as_str(),
                &format!("fs.patch:{rel}"),
                std::slice::from_ref(&key),
            ) {
                Ok(m) => m,
                Err(e) => {
                    return ToolOutcome::err(format!(
                        "改动前的快照失败（{e}），为了不留下撤不回的改动，这次没有改。"
                    ))
                }
            };
            let _ = cx.emit.workspace_snapshot(&manifest);

            match std::fs::write(&path, next.as_bytes()) {
                Ok(()) => ToolOutcome::ok(format!(
                    "已修改 {rel}：应用 {applied} 块替换，{} -> {} 字节。改前已存档 {}，可回滚。",
                    human_size(bytes.len() as u64),
                    human_size(next.len() as u64),
                    manifest.id
                )),
                Err(e) => ToolOutcome::err(format!("写入失败 {rel}：{e}")),
            }
        })
    }
}

/// 命中的行号（从 1 开始）。给"原文出现多次""找不到"这两种失败提供定位。
fn line_numbers_of(content: &str, needle: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start <= content.len() {
        let Some(i) = content[start..].find(needle) else {
            break;
        };
        let abs = start + i;
        out.push(content[..abs].matches('\n').count() + 1);
        start = abs + needle.len().max(1);
        if out.len() >= 8 {
            break;
        }
    }
    out
}

/// 找不到原文时，找一找"第一行还在"的位置 —— 通常就是模型抄错的那一段。
///
/// 只做提示，不做自动改写：猜出来改了，比没改更糟。
fn nearest_lines(content: &str, find: &str) -> Vec<usize> {
    let first = find.lines().find(|l| !l.trim().is_empty()).map(str::trim);
    let Some(first) = first else {
        return Vec::new();
    };
    if first.chars().count() < 4 {
        return Vec::new();
    }
    line_numbers_of(content, first)
}

fn join_lines(lines: &[usize]) -> String {
    lines
        .iter()
        .take(5)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join("、")
}

/* ================================================================== *
 * fs.undo
 * ================================================================== */

/// 撤回某个文件最近一次写盘。只撤这一个文件，不动同轮其他改动。
/// 用户说“刚才写错了，撤回这次写入”时，模型应当真的撤回，而不是反问。
pub struct UndoTool;

impl Tool for UndoTool {
    fn name(&self) -> &str {
        "fs.undo"
    }

    fn description(&self) -> &str {
        "撤回某个文件最近一次写入/修改，把它恢复到写之前的状态。\
         用户明确说“撤回/撤销刚才的写入”“刚才写错了”时用；\
         path 用任务里的相对工作区路径。只撤指定文件，不会顺手撤别的文件。"
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "要撤回最近一次写入的文件，相对工作区的路径，例如 main/tb-stats.md"
                }
            },
            "required": ["path"]
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::LocalWrite
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let Some(rel) = str_arg(&args, "path") else {
                return ToolOutcome::err("缺少 `path` 参数（要撤回哪个文件）。");
            };
            if rel.trim().is_empty() {
                return ToolOutcome::err("`path` 不能为空。");
            }
            match cx.ws.rollback_latest_for_path(&rel) {
                Ok(Some(rep)) => {
                    let mut lines = Vec::new();
                    if !rep.restored.is_empty() {
                        lines.push(format!("已恢复到写入前的内容：{}", rep.restored.join("、")));
                    }
                    if !rep.dropped.is_empty() {
                        lines.push(format!("已删除本次新建的文件：{}", rep.dropped.join("、")));
                    }
                    if !rep.skipped.is_empty() {
                        lines.push(format!("没能撤回：{}", rep.skipped.join("；")));
                    }
                    if lines.is_empty() {
                        lines.push(format!("{rel} 没有需要撤回的变化。"));
                    }
                    ToolOutcome::ok(lines.join("\n"))
                }
                Ok(None) => ToolOutcome::err(format!(
                    "没有找到 {rel} 可撤回的写入记录；可能已经撤过，或这个文件不是通过工具写入的。"
                )),
                Err(e) => ToolOutcome::err(format!("撤回 {rel} 失败：{e}")),
            }
        })
    }
}

/* ================================================================== *
 * 格式化
 * ================================================================== */

/// 交付正文里明显没做完的占位符。真机：搜索任务没有搜索工具，
/// 模型先写出“请在此处插入发布时间”，再把这句话当成交付。
fn placeholder_hit(content: &str) -> Option<&'static str> {
    const MARKS: &[&str] = &[
        "请在此处插入",
        "在此处插入",
        "在此处填写",
        "待填写",
        "待补充",
        "TODO:",
        "TODO：",
        "PLACEHOLDER",
        "placeholder",
        "[请插入",
        "来源：[请",
    ];
    MARKS.iter().copied().find(|m| content.contains(m))
}

/// 模型把 `fs.read` 的工具输出当正文写回：开头“已读取…”，或带着正文标记。
/// 旧版分隔线用的是 `---`，模型常常只把“正文 + 结尾 ---”抄进文件，
/// 真机 R08 改第二行后文件末尾多了一行 `---`。现在改用显式标记，
/// 既好识别，也不会和 Markdown 分隔线混淆。
fn looks_like_read_echo(content: &str) -> bool {
    let head = content.trim_start();
    head.starts_with("已读取 ")
        || content.contains("[[正文开始]]")
        || (head.starts_with("已读取 ") && content.contains("）：\n---\n"))
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::EventBus;
    use crate::domain::entity::{AgentId, TaskId};
    use crate::domain::ids::RunId;
    use crate::runtime::{AutoApproveBroker, Emitter};
    use crate::store::MemStore;
    use crate::tools::{ToolRegistry, Workspace};
    use serde_json::json;

    fn setup() -> (ToolRegistry, std::path::PathBuf) {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::sync::Arc;
        // 每个测试一个独立目录。共用目录会让并行跑的单测互相删对方的文件，
        // 然后以「AlreadyExists / NotFound」的错误形态出现 —— 看着像代码问题，
        // 其实是测试之间打架
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            "harness-fs-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("notes")).unwrap();
        let ws = Arc::new(Workspace::open(&base).unwrap());
        (ToolRegistry::default_set(ws), base)
    }

    fn call_with(registry: &ToolRegistry, name: &str, args: Value) -> ToolOutcome {
        call_with_goal(registry, name, args, None)
    }

    fn call_with_goal(
        registry: &ToolRegistry,
        name: &str,
        args: Value,
        goal: Option<&str>,
    ) -> ToolOutcome {
        let emit = Emitter::new(
            std::sync::Arc::new(EventBus::new(Box::new(MemStore::new()))),
            RunId::from_raw("r"),
            AgentId::from_raw("a"),
            TaskId::from_raw("t"),
            std::sync::Arc::new(AutoApproveBroker),
        );
        let cx = ToolContext {
            ws: registry.workspace_arc(),
            emit,
            project: None,
            task_goal: goal.map(str::to_string),
            cancel: crate::core::cancel::CancelToken::never(),
             session: None,
             plan: None,
            dept: String::new(),
            agent: String::new(),
        };
        let req = crate::core::llm::ToolCallReq {
            id: "c1".into(),
            name: name.into(),
            arguments: args.to_string(),
        };
        futures::executor::block_on(registry.execute(&req, &cx))
    }

    #[test]
    fn list_reports_exact_file_count_and_total_bytes() {
        let (reg, base) = setup();
        std::fs::write(base.join("a.txt"), "abc").unwrap();
        std::fs::write(base.join("b.txt"), "defgh").unwrap();
        let out = call_with(&reg, "fs.list", json!({"path": "."}));
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("2 个文件，合计 8 B"),
            "目录摘要得给准确合计，别让模型拿四舍五入的 KB 相加：{}",
            out.content
        );
    }

    #[test]
    fn read_tool_output_is_not_written_back_as_file_body() {
        // 真机：要求“改成和现在完全一样”，模型把 fs.read 的整段工具输出
        // 连“已读取…26 字节…---”一起写回，文件被二次污染。
        let (reg, base) = setup();
        let w = call_with(
            &reg,
            "fs.write",
            json!({
                "path":"notes/a.md",
                "content":"已读取 notes/a.md（26 字节 / 26 B，5 行）：\n---\n原内容\n---"
            }),
        );
        assert!(!w.ok, "{}", w.content);
        assert!(w.content.contains("工具输出"), "{}", w.content);
        assert!(!base.join("notes/a.md").exists(), "污染内容不能落盘");
    }

    #[test]
    fn listing_line_numbers_are_stripped_before_write() {
        // 模型把带行号的 read 输出抄回去时，行号不能进文件。
        let (reg, base) = setup();
        let w = call_with(
            &reg,
            "fs.write",
            json!({"path":"notes/n.txt","content":"1| hello2\n2| world"}),
        );
        assert!(w.ok, "{}", w.content);
        assert_eq!(
            std::fs::read_to_string(base.join("notes/n.txt")).unwrap(),
            "hello2\nworld"
        );
        // 不是 1..n 顺序的“像行号”的正文必须原样保留，不能误伤
        let w2 = call_with(
            &reg,
            "fs.write",
            json!({"path":"notes/m.txt","content":"3| a\n5| b"}),
        );
        assert!(w2.ok, "{}", w2.content);
        assert_eq!(
            std::fs::read_to_string(base.join("notes/m.txt")).unwrap(),
            "3| a\n5| b"
        );
    }

    #[test]
    fn read_output_uses_line_numbers_not_markers() {
        // 1.7B 真机：把「[[正文开始]]」和结尾的「---」当成文件里的行，
        // 回答“原文三行、工具却说是 1 行”。行号格式必须一眼区分正文与工具元信息。
        let (reg, base) = setup();
        std::fs::write(base.join("hello2.txt"), "hello2\n").unwrap();
        let out = call_with(&reg, "fs.read", json!({"path": "hello2.txt"}));
        assert!(out.ok, "{}", out.content);
        assert!(out.content.contains("1| hello2"), "{}", out.content);
        assert!(!out.content.contains("[[正文开始]]"), "{}", out.content);
        assert!(!out.content.trim_end().ends_with("---"), "{}", out.content);
        assert!(out.content.contains("1 行"), "{}", out.content);
    }

    #[test]
    fn name_content_wrapper_is_stripped_before_write() {
        // 真机 U03：模型把 `name:tb-u03b.md content:u03 preview ok` 整串当正文，
        // 文件存在但内容错。外壳必须剥掉，正文才是正文。
        let (reg, base) = setup();
        let w = call_with(
            &reg,
            "fs.write",
            json!({
                "path":"notes/tb-u03b.md",
                "content":"name:tb-u03b.md content:u03 preview ok"
            }),
        );
        assert!(w.ok, "{}", w.content);
        let body = std::fs::read_to_string(base.join("notes/tb-u03b.md")).unwrap();
        assert_eq!(body, "u03 preview ok");
    }

    #[test]
    fn a_normal_body_starting_with_name_is_not_stripped() {
        // 只有 name 后面就是目标文件名时才剥；普通正文不能被误改。
        let (reg, base) = setup();
        let w = call_with(
            &reg,
            "fs.write",
            json!({
                "path":"notes/fields.md",
                "content":"name: 字段名\ncontent: 这是正文"
            }),
        );
        assert!(w.ok, "{}", w.content);
        let body = std::fs::read_to_string(base.join("notes/fields.md")).unwrap();
        assert!(body.starts_with("name: 字段名"), "{body:?}");
    }

    #[test]
    fn write_precheck_blocks_missing_source_before_the_approval_page() {
        // 审批前就该挡住"批准了也写不进去"的正文，用户不会先批一次、
        // 再被同样的缺 URL 打回、下一轮又批第二次。
        let goal = Some("搜索发布时间，把结论和来源写到 main/tb-win11.md");
        let missing = prepare_write_content("main/tb-win11.md", "2024年10月1日发布", goal);
        assert!(missing.is_err(), "缺 URL 必须在审批前被挡");
        let good = prepare_write_content(
            "main/tb-win11.md",
            "2024年10月1日发布\n来源：https://example.com/a",
            goal,
        );
        assert!(good.is_ok(), "带 URL 的正文不该被挡：{good:?}");
    }

    #[test]
    fn source_url_must_be_inside_the_file_when_the_user_asks_for_it() {
        // 真机 T05：日期写进文件，URL 只放在聊天总结里，任务级验收照样过。
        // 用户要“写到这个文件”，来源就得在文件正文里。
        let (reg, base) = setup();
        let w = call_with_goal(
            &reg,
            "fs.write",
            json!({"path":"notes/win11.md","content":"Windows 11 24H2 发布时间：2024年10月1日。"}),
            Some("搜索发布时间，把结论和来源写到 main/tb-win11.md"),
        );
        assert!(!w.ok, "{}", w.content);
        assert!(w.content.contains("URL"), "{}", w.content);
        assert!(!base.join("notes/win11.md").exists());

        let ok = call_with_goal(
            &reg,
            "fs.write",
            json!({"path":"notes/win11.md","content":"Windows 11 24H2 发布时间：2024年10月1日。\n来源：https://example.com/a"}),
            Some("搜索发布时间，把结论和来源写到 main/tb-win11.md"),
        );
        assert!(ok.ok, "{}", ok.content);
    }

    #[test]
    fn placeholder_content_is_not_accepted_as_a_deliverable() {
        // 真机：没有搜索工具的执行者先写“请在此处插入发布时间”，
        // 再把这句话当交付，验收还给过。占位符不是结果。
        let (reg, base) = setup();
        let w = call_with(
            &reg,
            "fs.write",
            json!({"path":"notes/result.md","content":"发布时间：[请在此处插入实际时间]"}),
        );
        assert!(!w.ok, "{}", w.content);
        assert!(
            w.content.contains("占位符"),
            "要明确告诉模型为什么被挡：{}",
            w.content
        );
        assert!(!base.join("notes/result.md").exists(), "坏内容不能落盘");
    }

    #[test]
    fn write_then_read_round_trips() {
        let (reg, _base) = setup();
        let w = call_with(
            &reg,
            "fs.write",
            json!({"path":"notes/a.md","content":"第一行\n第二行"}),
        );
        assert!(w.ok, "{}", w.content);
        assert!(w.content.contains("已新建"));

        let r = call_with(&reg, "fs.read", json!({"path":"notes/a.md"}));
        assert!(r.ok);
        assert!(r.content.contains("第一行"));
        assert!(r.content.contains("2 行"));
        assert!(
            r.content.contains("19 字节"),
            "问字节数就得能看到准确字节，不能只给 4 位小数的 KB：{}",
            r.content
        );
    }

    #[test]
    fn overwrite_is_reported_as_overwrite_not_create() {
        // 覆盖和新建是两种完全不同的后果，报告里必须分开
        let (reg, _base) = setup();
        call_with(
            &reg,
            "fs.write",
            json!({"path":"notes/b.md","content":"v1"}),
        );
        let w = call_with(
            &reg,
            "fs.write",
            json!({"path":"notes/b.md","content":"v2"}),
        );
        assert!(w.content.contains("已覆盖"), "{}", w.content);
    }

    #[test]
    fn write_creates_missing_directories() {
        // 真机台阶踩过：没有 mkdir 工具时，写 notes/hello.txt 只能反复
        // "父目录不存在"，模型最后编一句"已创建"糊弄验收。
        let (reg, _base) = setup();
        let w = call_with(
            &reg,
            "fs.write",
            json!({"path":"deep/nested/x.md","content":"x"}),
        );
        assert!(w.ok, "{}", w.content);
        assert!(w.content.contains("已新建"), "{}", w.content);
    }

    #[test]
    fn read_missing_file_points_at_list() {
        let (reg, _base) = setup();
        let r = call_with(&reg, "fs.read", json!({"path":"notes/ghost.md"}));
        assert!(!r.ok);
        assert!(r.content.contains("不存在"));
        assert!(r.content.contains("fs.list"));
    }

    #[test]
    fn list_shows_dirs_before_files_and_marks_kind() {
        let (reg, base) = setup();
        std::fs::write(base.join("notes/a.md"), "x").unwrap();
        let r = call_with(&reg, "fs.list", json!({"path":"."}));
        assert!(r.ok);
        assert!(
            r.content.contains("[目录] notes/"),
            "根目录应列出子目录：{}",
            r.content
        );

        // 文件在 notes 里面，要列 notes 才看得到
        let r2 = call_with(&reg, "fs.list", json!({"path":"notes"}));
        assert!(r2.content.contains("[文件] a.md"), "{}", r2.content);
    }

    #[test]
    fn list_on_a_file_tells_you_to_use_read() {
        let (reg, base) = setup();
        std::fs::write(base.join("notes/a.md"), "x").unwrap();
        let r = call_with(&reg, "fs.list", json!({"path":"notes/a.md"}));
        assert!(!r.ok);
        assert!(r.content.contains("fs.read"));
    }

    #[test]
    fn escape_attempt_is_refused_by_the_tool_layer_too() {
        // 沙箱单测已经覆盖了 resolve；这里确认工具层没有绕过它
        let (reg, _base) = setup();
        for evil in ["../../../etc/passwd", "/etc/passwd"] {
            let r = call_with(&reg, "fs.read", json!({"path": evil}));
            assert!(!r.ok, "`{evil}` 不该被读到");
            assert!(r.content.contains("越界"), "{}", r.content);
        }
    }

    #[test]
    fn binary_file_is_detected_not_garbage_decoded() {
        let (reg, base) = setup();
        std::fs::write(base.join("notes/bin.dat"), [0u8, 1, 2, 0, 4]).unwrap();
        let r = call_with(&reg, "fs.read", json!({"path":"notes/bin.dat"}));
        assert!(!r.ok);
        assert!(r.content.contains("二进制"));
    }

    #[test]
    fn edit_replaces_unique_text_and_refuses_ambiguous() {
        let (reg, _base) = setup();
        call_with(
            &reg,
            "fs.write",
            json!({"path":"notes/c.md","content":"alpha\nbeta\nalpha"}),
        );
        let e = call_with(
            &reg,
            "fs.edit",
            json!({"path":"notes/c.md","old":"alpha","new":"gamma"}),
        );
        assert!(!e.ok);
        assert!(e.content.contains("出现了 2 次"), "{}", e.content);

        let e = call_with(
            &reg,
            "fs.edit",
            json!({"path":"notes/c.md","old":"alpha","new":"gamma","replace_all":true}),
        );
        assert!(e.ok, "{}", e.content);
        let r = call_with(&reg, "fs.read", json!({"path":"notes/c.md"}));
        assert!(r.content.contains("gamma"));
        assert!(!r.content.contains("alpha"));
    }

    #[test]
    fn edit_refuses_noop_replacement() {
        let (reg, _base) = setup();
        call_with(
            &reg,
            "fs.write",
            json!({"path":"notes/noop.txt","content":"same"}),
        );
        let e = call_with(
            &reg,
            "fs.edit",
            json!({"path":"notes/noop.txt","old":"same","new":"same"}),
        );
        assert!(!e.ok);
        assert!(e.content.contains("不会产生任何变化"), "{}", e.content);
    }

    #[test]
    fn edit_refuses_replacement_that_keeps_the_old_value() {
        // 真机 R08：要求第二行 two 改成 changed，模型交的文件却是
        // one / changed / two，旧值根本没被替换掉。
        let (reg, base) = setup();
        call_with(
            &reg,
            "fs.write",
            json!({"path":"notes/r08.md","content":"one\ntwo"}),
        );
        let e = call_with(
            &reg,
            "fs.edit",
            json!({"path":"notes/r08.md","old":"two","new":"changed\ntwo"}),
        );
        assert!(!e.ok, "{}", e.content);
        assert!(e.content.contains("旧值没有真正消失"), "{}", e.content);
        assert_eq!(
            std::fs::read_to_string(base.join("notes/r08.md")).unwrap(),
            "one\ntwo",
            "被拒绝的改写不能落盘"
        );
    }

    #[test]
    fn edit_strips_a_trailing_read_delimiter() {
        let (reg, base) = setup();
        call_with(
            &reg,
            "fs.write",
            json!({"path":"notes/r08b.md","content":"one\ntwo"}),
        );
        let e = call_with(
            &reg,
            "fs.edit",
            json!({"path":"notes/r08b.md","old":"two","new":"changed\n---"}),
        );
        assert!(e.ok, "{}", e.content);
        assert_eq!(
            std::fs::read_to_string(base.join("notes/r08b.md")).unwrap(),
            "one\nchanged"
        );
    }

    #[test]
    fn html_structure_catches_extra_brace() {
        let good = "<html><script>function f(){ return 1; }</script></html>";
        assert!(html_structure_issue("notes/good.html", good).is_none());
        let bad = "<html><script>function f(){ return 1; } }</script></html>";
        let issue = html_structure_issue("notes/bad.html", bad).expect("应当报错");
        assert!(issue.contains("多了一个"), "{issue}");
    }

    #[test]
    fn unknown_tool_lists_the_available_ones() {
        let (reg, _base) = setup();
        let out = call_with(&reg, "fs.delete_everything", json!({}));
        assert!(!out.ok);
        assert!(out.content.contains("fs.read"), "要告诉模型有哪些工具可用");
    }

    #[test]
    fn human_size_is_readable() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2.0 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn missing_file_points_at_the_same_name_elsewhere() {
        // 真机：项目根是 main/，文件在工作区根。只回一句"文件不存在"，
        // 模型会拿同一个名字连撞三次（给了推荐路径也不看）；现在 harness
        // 直接按同名文件读掉，并说清自己改用了哪个路径。
        let (reg, base) = setup();
        std::fs::write(base.join("todo.txt"), "买牛奶\n").unwrap();
        let out = call_with(&reg, "fs.read", json!({"path": "notes/todo.txt"}));
        assert!(out.ok, "同名文件要直接读到：{}", out.content);
        assert!(out.content.contains("`todo.txt`"), "要说清改用了哪个路径：{}", out.content);
        assert!(out.content.contains("买牛奶"), "要给出正文：{}", out.content);
    }

    #[test]
    fn missing_file_lists_the_directory_when_nothing_matches() {
        let (reg, base) = setup();
        std::fs::write(base.join("notes/alpha.md"), "a").unwrap();
        std::fs::write(base.join("notes/beta.md"), "b").unwrap();
        let out = call_with(&reg, "fs.read", json!({"path": "notes/missing.md"}));
        assert!(!out.ok);
        // 名字相近（都是 .md）或者目录清单，必有一个说得出来
        assert!(
            out.content.contains("alpha.md") || out.content.contains("beta.md"),
            "要给出目录里现有的文件名：{}",
            out.content
        );
    }

    #[test]
    fn bare_paths_land_inside_the_selected_project() {        // 真机：项目选 main，模型写 "清单.md"，文件跑到工作区根，
        // 项目文件列表里看不到，用户以为没写成功。
        let (reg, base) = setup();
        std::fs::create_dir_all(base.join("main")).unwrap();
        let emit = Emitter::new(
            std::sync::Arc::new(EventBus::new(Box::new(MemStore::new()))),
            RunId::from_raw("r"),
            AgentId::from_raw("a"),
            TaskId::from_raw("t"),
            std::sync::Arc::new(AutoApproveBroker),
        );
        let ctx = ToolContext {
            ws: reg.workspace_arc(),
            emit,
            project: Some("main".into()),
            task_goal: None,
            cancel: crate::core::cancel::CancelToken::never(),
             session: None,
             plan: None,
            dept: String::new(),
            agent: String::new(),
        };
        let norm = |p: std::path::PathBuf| p.to_string_lossy().replace('\\', "/");
        assert!(norm(resolve_path(&ctx, "清单.md").unwrap()).ends_with("main/清单.md"));
        assert!(norm(resolve_path(&ctx, "main/清单.md").unwrap()).ends_with("main/清单.md"));
        assert!(norm(resolve_path(&ctx, "docs/x.md").unwrap()).ends_with("main/docs/x.md"));
        // 绝对路径与越界路径不套项目前缀，交给沙箱判
        assert!(resolve_path(&ctx, "../escape.txt").is_err());
        assert!(resolve_path(&ctx, "C:/Windows/x.txt").is_err());
    }

    #[test]
    fn external_whitelist_allows_read_but_never_write() {
        use std::sync::Arc;
        let base = std::env::temp_dir().join(format!("harness-fs-ext-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let file = outside.join("skill.md");
        std::fs::write(&file, "技能正文").unwrap();

        let ws = Arc::new(
            Workspace::open(base.join("ws"))
                .unwrap()
                .with_external_read(vec![outside.clone()], None),
        );
        let reg = ToolRegistry::default_set(ws);
        let abs = file.to_string_lossy().replace('\\', "/");

        let out = call_with(&reg, "fs.read", json!({"path": abs}));
        assert!(out.ok && out.content.contains("技能正文"), "白名单内该读到：{}", out.content);
        let out = call_with(&reg, "fs.write", json!({"path": abs, "content": "改掉了"}));
        assert!(!out.ok, "写操作不能因为读白名单而放行：{}", out.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "技能正文");
        std::fs::remove_dir_all(&base).ok();
    }

    /* ---------- fs.patch ---------- */

    fn seed(reg: &ToolRegistry, base: &std::path::Path, body: &str) -> String {
        std::fs::write(base.join("notes/doc.md"), body).unwrap();
        let _ = reg;
        // 工作区相对路径：`fs.patch` 和 `fs.edit` 一样只接受项目内相对路径。
        "notes/doc.md".to_string()
    }

    #[test]
    fn patch_applies_every_block_in_one_write() {
        let (reg, base) = setup();
        let path = seed(&reg, &base, "# 标题\n\n旧第一段\n\n旧第二段\n");
        let out = call_with(
            &reg,
            "fs.patch",
            json!({"path": path, "edits":[
                {"find":"旧第一段","replace":"新第一段"},
                {"find":"旧第二段","replace":"新第二段"}
            ]}),
        );
        assert!(out.ok, "{}", out.content);
        let got = std::fs::read_to_string(base.join("notes/doc.md")).unwrap();
        assert_eq!(got, "# 标题\n\n新第一段\n\n新第二段\n");
        assert!(out.content.contains("2 块"), "{}", out.content);
        std::fs::remove_dir_all(&base).ok();
    }

    /// 第三块锚点错 → 前两块也不许落盘。半成品文件比没改更糟。
    #[test]
    fn one_bad_anchor_rejects_the_whole_patch() {
        let (reg, base) = setup();
        let before = "# 标题\n\n旧第一段\n\n旧第二段\n";
        let path = seed(&reg, &base, before);
        let out = call_with(
            &reg,
            "fs.patch",
            json!({"path": path, "edits":[
                {"find":"旧第一段","replace":"新第一段"},
                {"find":"根本不存在的一段","replace":"x"}
            ]}),
        );
        assert!(!out.ok);
        assert!(out.content.contains("第 2/2 块"), "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(base.join("notes/doc.md")).unwrap(),
            before,
            "整份拒收：一个字都不该变"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    /// 锚点不唯一时要说清出现几次、在第几行 —— 只说"匹配到多处"模型会反复瞎试。
    #[test]
    fn ambiguous_anchor_reports_lines() {
        let (reg, base) = setup();
        let path = seed(&reg, &base, "a\n重复行\nb\n重复行\nc\n");
        let out = call_with(
            &reg,
            "fs.patch",
            json!({"path": path, "edits":[{"find":"重复行","replace":"改掉"}]}),
        );
        assert!(!out.ok);
        assert!(out.content.contains("2 次"), "{}", out.content);
        assert!(
            out.content.contains("第 2、4 行"),
            "要给出命中的行号：{}",
            out.content
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn all_true_replaces_every_hit_of_that_block() {
        let (reg, base) = setup();
        let path = seed(&reg, &base, "x\n重复行\ny\n重复行\n");
        let out = call_with(
            &reg,
            "fs.patch",
            json!({"path": path, "edits":[{"find":"重复行","replace":"同一句","all":true}]}),
        );
        assert!(out.ok, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(base.join("notes/doc.md")).unwrap(),
            "x\n同一句\ny\n同一句\n"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn patch_that_changes_nothing_is_refused() {
        let (reg, base) = setup();
        let path = seed(&reg, &base, "保持不变\n");
        let out = call_with(
            &reg,
            "fs.patch",
            json!({"path": path, "edits":[{"find":"保持不变","replace":"保持不变"}]}),
        );
        assert!(!out.ok, "{}", out.content);
        assert!(out.content.contains("没有产生实际修改"), "{}", out.content);
        std::fs::remove_dir_all(&base).ok();
    }
}

