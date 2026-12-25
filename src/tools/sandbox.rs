//! 文件访问沙箱。
//!
//! 这是全系统唯一一道**真正意义上的安全边界**。别的约束（"不要删库""不要发邮件"）
//! 都写在 prompt 里，而 prompt 是建议；只有这里是代码判定，模型再怎么绕也出不去。
//!
//! 三道闸，缺一不可：
//!
//! 1. **拒绝绝对路径与 `..`** —— 在拼路径之前就拦，不靠后面兜。
//! 2. **对已存在的祖先做 canonicalize** —— 这一步才真正挡住符号链接逃逸。
//!    只做字符串前缀比较是不够的：`root/link/../../etc/passwd` 字面上以 root 开头，
//!    实际早已在外面。
//! 3. **canonical 之后再比一次前缀** —— 用 `Path::starts_with`（组件级比较），
//!    不是字符串比较。`/a/bc` 字符串以 `/a/b` 开头，但它不是 `/a/b` 的子路径。
//!
//! 一个刻意的取舍：目标文件可以**不存在**（写新文件是刚需），
//! 所以只能对"最深的已存在祖先"做 canonicalize，再把剩余组件拼回去。
//! 少这一步，写入功能就没法用；多信一步，沙箱就形同虚设。

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, RwLock};

use futures::future::BoxFuture;

use crate::core::cancel::CancelToken;
use crate::runtime::Emitter;
use crate::store::ExternalGrantRow;

/// 工作区内的保留目录。模型不能读写它。
///
/// 里面放的是"写之前的快照"。如果模型能改快照，回滚能力就是摆设 ——
/// 它会（在被打回重做时）"顺便"把快照也修一修，然后交一份看起来合规的材料。
/// 这类自我美化不需要恶意，只要模型认为"让它一致一点"是好习惯。
const RESERVED: &str = ".harness";

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("路径越界：`{attempt}` 落在了工作区之外（工作区：{root}）")]
    Outside { attempt: String, root: String },
    #[error("路径不合法：{0}")]
    Invalid(String),
    #[error("`{0}` 是系统保留目录（快照存放处），工具不能读写")]
    Reserved(String),
    /// 用户明确拒绝读取工作区外的文件。单独一类，工具层据此回一段
    /// `ok: true` 的文案 —— 回错误会让模型当成工具故障反复重试。
    #[error("用户已明确拒绝读取这个文件：`{0}`。这是最终决定，不是工具故障 —— 不要再用 fs.read/fs.list 申请这个路径或换写法重试；立即用其它材料继续完成任务，并在交付里说明这份材料没读到")]
    ExternalDenied(String),
    #[error("文件系统出错：{0}")]
    Io(#[from] std::io::Error),
}

/// 一次外部只读授权的判定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalReadDecision {
    /// 用户拒绝 / 超时 / 没有人在。一律按"没拿到"处理。
    Denied,
    /// 只读这一个文件。
    Once,
    /// 只读这个文件，并把它的父目录加入本次进程的白名单。
    AlwaysRoot,
}

/// 工作区外路径的授权通道。
///
/// 只读授权走 UI 追问（和 `ask_user` 同一套事件 + 同一个 broker），
/// 但判定权在用户手里：`None` / 超时 = 拒绝，绝不默认放行。
/// 这个 trait 放在沙箱里，是为了让工具层拿不到"自己开一扇门"的口子 ——
/// 只有 [`Workspace::resolve_read`] 会调用它。
pub trait ExternalReadGuard: Send + Sync {
    fn authorize<'a>(
        &'a self,
        path: &'a str,
        emit: &'a Emitter,
        cancel: &'a CancelToken,
    ) -> BoxFuture<'a, ExternalReadDecision>;
}

/// 快照里记录的一个文件。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotEntry {
    /// 相对工作区根的路径（正斜杠）
    pub path: String,
    /// 拍快照时它是否已经存在。`false` = 回滚就是把新建的删掉
    pub existed: bool,
    pub bytes: u64,
}

/// 快照清单。放在磁盘上而不是内存里 —— 进程重启后快照仍然有效，
/// "重启一下就撤不回来了"是这类功能最容易被忽略的死角。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotManifest {
    pub id: String,
    pub run_id: String,
    pub task_id: String,
    pub reason: String,
    pub at_ms: i64,
    /// 现在 `fs.write` 和 `shell.exec` 都能还原。只有"超出快照上限"时为 false
    pub revertible: bool,
    pub files: Vec<SnapshotEntry>,
    /// 覆盖不全时的说明（例如命令新建的文件太多，只记了前 N 个）。
    /// 回滚时会被塞进 `skipped`，让人看见"有一部分没撤回来"。
    #[serde(default)]
    pub note: Option<String>,
}

/// `shell.exec` 执行**之前**拍下的底片。
///
/// 和 `fs.write` 不同，命令能改哪些文件事先无从得知，所以只能整盘拍；
/// 执行完再 `finalize` 一次，把没变的文件从快照里剪掉。
/// 这个中间态必须存在：只在事后扫描会拿到"改后"的内容，回滚等于什么都没撤。
pub struct ShellSnapshot {
    id: String,
    dir: std::path::PathBuf,
    run_id: String,
    task_id: String,
    reason: String,
    at_ms: i64,
    /// 拍下来的文件（都是 existed=true），内容在 `dir/files/<rel>`
    files: Vec<SnapshotEntry>,
    /// 超出限额时 Some(原因)：不拍内容，事后只发一条"撤不回"的记录
    over_limit: Option<String>,
}

impl SnapshotManifest {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.bytes).sum()
    }
    pub fn paths(&self) -> Vec<String> {
        self.files.iter().map(|f| f.path.clone()).collect()
    }
}

/// 一次回滚的结果。三类分得很清楚，因为它们的后果完全不同：
/// `restored`/`dropped` 是撤销成功的，`skipped` 是**撤不回来**的（要明确告诉人）。
#[derive(Debug, Default, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreReport {
    pub restored: Vec<String>,
    pub dropped: Vec<String>,
    pub skipped: Vec<String>,
    /// 实际应用了哪些快照（供事件与接口返回）
    pub applied: Vec<String>,
}

impl RestoreReport {
    fn merge(&mut self, other: RestoreReport) {
        self.restored.extend(other.restored);
        self.dropped.extend(other.dropped);
        self.skipped.extend(other.skipped);
        self.applied.extend(other.applied);
    }
}

/// 一次运行在某个文件上留下的净改动（早于快照的改前内容 → 当前工作区内容）。
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileChange {
    /// 相对工作区的路径（正斜杠）
    pub path: String,
    /// added | modified | deleted | unknown
    pub status: String,
    pub additions: u32,
    pub deletions: u32,
    /// 文本 diff；二进制或拿不到改前内容时为空
    pub diff: String,
    pub binary: bool,
    pub truncated: bool,
    /// 这一项能否随本轮一起撤回
    pub revertible: bool,
    pub note: Option<String>,
}

/// 某一轮运行的改动清单，用来在验收前审阅。
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunChanges {
    pub run_id: String,
    pub snapshot_count: usize,
    pub files: Vec<FileChange>,
    pub additions: u32,
    pub deletions: u32,
    pub truncated: bool,
    /// 本轮全部改动是否都能撤回（只要有一项撤不回就是 false）
    pub revertible: bool,
    pub notes: Vec<String>,
}

/// 工作区。所有文件工具都只能通过它来解析路径 —— 不给工具留"直接拼字符串"的口子。
pub struct Workspace {
    /// 已 canonicalize 的根。比较时两边都必须是同一形态，否则前缀判断会假阴性/假阳性
    root: PathBuf,
    /// `<root>/.harness`，open 时就建好，快照都放这儿
    meta: PathBuf,
    /// 用户允许**只读**访问的外部目录（都已 canonicalize）。默认只含
    /// WorkBuddy 的 skills 目录；运行时选"允许此目录"也会往这里加。
    external_roots: RwLock<Vec<PathBuf>>,
    /// 白名单外的外部路径找用户当场授权。没有 guard 时一律拒绝。
    external_guard: Option<Arc<dyn ExternalReadGuard>>,
    /// 用户拒绝过的路径。模型会换个写法反复申请同一份文件，每申请一次
    /// 就弹一张窗，最后把整轮拖到超时。拒绝一次就锁住，不再打扰人。
    denied_paths: RwLock<Vec<PathBuf>>,
}

fn persist_grant(emit: &Emitter, decision: &str, path: &Path) {
    let path = path.to_string_lossy().to_string();
    if path.trim().is_empty() {
        return;
    }
    let now = crate::bus::now_ms();
    let row = ExternalGrantRow {
        path,
        decision: decision.to_string(),
        created_at: now,
        updated_at: now,
    };
    let _ = emit.with_store(|s| s.put_external_read_grant(&row));
}

/// 把目录列表 canonicalize 成可安全比较的前缀；不存在的目录不算授权。
fn canonical_dirs(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = roots
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .filter(|p| p.is_dir())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// 解析到"最深已存在祖先"的 canonical 形式，再拼回剩余组件。
/// 符号链接在这一步被解开；目标文件不存在也能判它属于哪个目录。
fn canonical_existing(path: &Path) -> Option<PathBuf> {
    let mut probe = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !probe.exists() {
        let name = probe.file_name()?.to_os_string();
        tail.push(name);
        probe = probe.parent()?.to_path_buf();
        if tail.len() > 128 {
            return None;
        }
    }
    let mut out = probe.canonicalize().ok()?;
    for name in tail.into_iter().rev() {
        out.push(name);
    }
    Some(out)
}

impl Workspace {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, SandboxError> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)?;
        let root = dir.canonicalize()?;
        let meta = root.join(RESERVED);
        std::fs::create_dir_all(meta.join("snapshots"))?;
        Ok(Workspace {
            root,
            meta,
            external_roots: RwLock::new(Vec::new()),
            external_guard: None,
            denied_paths: RwLock::new(Vec::new()),
        })
    }

    /// 装配外部只读策略。只有启动装配与设置热更新会调用它。
    pub fn with_external_read(
        self,
        roots: Vec<PathBuf>,
        guard: Option<Arc<dyn ExternalReadGuard>>,
    ) -> Self {
        self.with_external_read_policy(roots, Vec::new(), guard)
    }

    /// 装配外部只读策略，并回灌上次持久化的路径级拒绝记录。
    pub fn with_external_read_policy(
        mut self,
        roots: Vec<PathBuf>,
        denied: Vec<PathBuf>,
        guard: Option<Arc<dyn ExternalReadGuard>>,
    ) -> Self {
        self.external_roots = RwLock::new(canonical_dirs(roots));
        self.denied_paths = RwLock::new(denied.into_iter().filter_map(|p| p.canonicalize().ok()).collect());
        self.external_guard = guard;
        self
    }

    /// 设置面板保存后热更新，不用重启。显式改配置 = 重新考虑之前的拒绝。
    pub fn set_external_roots(&self, roots: Vec<PathBuf>) {
        let next = canonical_dirs(roots);
        let mut g = self.external_roots.write().unwrap_or_else(|e| e.into_inner());
        *g = next;
        let mut d = self.denied_paths.write().unwrap_or_else(|e| e.into_inner());
        d.clear();
    }

    pub fn external_roots(&self) -> Vec<PathBuf> {
        self.external_roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn add_external_root(&self, dir: PathBuf) {
        let mut g = self.external_roots.write().unwrap_or_else(|e| e.into_inner());
        if !g.contains(&dir) {
            g.push(dir);
        }
    }

    /// `path` 是否已经落在只读白名单里（含符号链接解析后的结果）。
    fn external_allowed(&self, path: &Path) -> bool {
        let Some(canon) = canonical_existing(path) else {
            return false;
        };
        self.external_roots
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|root| canon.starts_with(root))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<root>/.harness`。保留目录：文件工具解析不了它，但它自己人（快照、交付物）
    /// 需要一个入口。公开这个方法而不是公开路径字段，避免别人拿去拼别的东西。
    pub fn harness_dir(&self) -> &Path {
        &self.meta
    }

    pub fn root_display(&self) -> String {
        self.root.display().to_string()
    }

    /// 把模型给的相对路径解析成工作区内的绝对路径。
    ///
    /// 只接受相对路径。模型写 `/etc/passwd` 或 `C:\Windows` 一律拒绝 ——
    /// 不是"担心它恶意"，而是它经常只是**搞不清自己在哪**，
    /// 而一个"看起来也行"的宽容实现，会在某天变成真的越界。
    pub fn resolve(&self, input: &str) -> Result<PathBuf, SandboxError> {
        let raw = input.trim();
        if raw.is_empty() {
            return Err(SandboxError::Invalid("路径为空".into()));
        }
        // 统一分隔符：模型在 Windows 上常写反斜杠，在 prompt 里我们又用正斜杠
        let normalized = raw.replace('\\', "/");
        let p = Path::new(&normalized);

        if p.is_absolute() {
            return Err(SandboxError::Outside {
                attempt: raw.to_string(),
                root: self.root_display(),
            });
        }
        for c in p.components() {
            match c {
                Component::Normal(_) | Component::CurDir => {}
                // ParentDir 是 `..`，RootDir / Prefix 是绝对路径残留
                _ => {
                    return Err(SandboxError::Outside {
                        attempt: raw.to_string(),
                        root: self.root_display(),
                    })
                }
            }
        }

        // 保留目录：`.harness/**` 一律拒绝。放在这里而不是各工具里 ——
        // 快照是**回滚能力的底座**，任何一个工具能写进它就等于能伪造历史
        if let Some(Component::Normal(first)) = p.components().next() {
            if first.to_string_lossy().eq_ignore_ascii_case(RESERVED) {
                return Err(SandboxError::Reserved(raw.to_string()));
            }
        }

        let joined = self.root.join(p);

        // 找到最深的已存在祖先，对它 canonicalize（这一步会解开所有符号链接）
        let mut probe = joined.clone();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        while !probe.exists() {
            let name = probe
                .file_name()
                .ok_or_else(|| SandboxError::Invalid(format!("无法解析路径：{raw}")))?
                .to_os_string();
            tail.push(name);
            probe = probe
                .parent()
                .ok_or_else(|| SandboxError::Invalid(format!("无法解析路径：{raw}")))?
                .to_path_buf();
            // 正常路径不可能有这么深；到这个数说明输入是病态的
            if tail.len() > 128 {
                return Err(SandboxError::Invalid(format!("路径层级过深：{raw}")));
            }
        }

        let canon = probe.canonicalize()?;
        if !canon.starts_with(&self.root) {
            return Err(SandboxError::Outside {
                attempt: raw.to_string(),
                root: self.root_display(),
            });
        }

        let mut out = canon;
        for name in tail.into_iter().rev() {
            out.push(name);
        }
        Ok(out)
    }

    /// `fs.read` / `fs.list` 专用的路径解析：工作区内照常；工作区外的
    /// 绝对路径要么在只读白名单里，要么当场问用户，要么拒绝。
    ///
    /// `Ok(None)` = 这是工作区内的相对路径，调用方用 [`Self::resolve`] 的结果即可。
    /// **写工具绝不调用这个方法** —— 授权只放开读，写仍然只有一个根。
    pub async fn resolve_read(
        &self,
        input: &str,
        emit: &Emitter,
        cancel: &CancelToken,
    ) -> Result<Option<PathBuf>, SandboxError> {
        match self.resolve(input) {
            Ok(_) => return Ok(None),
            // 保留目录是工作区的内部底座，不能靠"外部路径"绕过去
            Err(SandboxError::Reserved(e)) => return Err(SandboxError::Reserved(e)),
            Err(_) => {}
        }
        let raw = input.trim();
        let normalized = raw.replace('\\', "/");
        let p = PathBuf::from(&normalized);
        let absolute = p.is_absolute()
            || normalized
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_alphabetic())
                && normalized.as_bytes().get(1) == Some(&b':');
        if !absolute {
            return Err(SandboxError::Outside {
                attempt: raw.to_string(),
                root: self.root_display(),
            });
        }
        let Some(canon) = canonical_existing(&p) else {
            return Err(SandboxError::Invalid(format!("无法解析外部路径：{raw}")));
        };
        if self
            .denied_paths
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&canon)
        {
            return Err(SandboxError::ExternalDenied(raw.to_string()));
        }
        if canon.starts_with(&self.root) || self.external_allowed(&canon) {
            return Ok(Some(canon));
        }
        let Some(guard) = &self.external_guard else {
            return Err(SandboxError::Outside {
                attempt: raw.to_string(),
                root: self.root_display(),
            });
        };
        match guard.authorize(raw, emit, cancel).await {
            ExternalReadDecision::AlwaysRoot => {
                if let Some(dir) = canon.parent() {
                    if let Ok(canon_dir) = dir.canonicalize() {
                        self.add_external_root(canon_dir.clone());
                        let mut d = self.denied_paths.write().unwrap_or_else(|e| e.into_inner());
                        d.retain(|p| !p.starts_with(&canon_dir));
                        persist_grant(emit, "allow_root", &canon_dir);
                    }
                }
                Ok(Some(canon))
            }
            ExternalReadDecision::Once => Ok(Some(canon)),
            ExternalReadDecision::Denied => {
                let mut d = self.denied_paths.write().unwrap_or_else(|e| e.into_inner());
                if !d.contains(&canon) {
                    d.push(canon.clone());
                }
                persist_grant(emit, "deny_path", &canon);
                Err(SandboxError::ExternalDenied(raw.to_string()))
            }
        }
    }

    /// 展示给模型看的相对路径（日志和工具结果里用，避免泄露绝对路径）
    pub fn relative(&self, abs: &Path) -> String {
        abs.strip_prefix(&self.root)
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| abs.to_string_lossy().to_string())
    }

    /* ================================================================== *
     * 快照 / 回滚
     *
     * 为什么要有：一次 run 里 Agent 会写好几个文件，而"写坏了"通常在
     * 交付之后才被发现（甚至由用户发现）。没有快照的话，唯一的补救是
     * 让人手工回忆"刚才那几个文件原来长什么样"——那不是补救，那是二次事故。
     *
     * 两条路径，都进同一套 `restore_one`：
     *   - `fs.write`：知道确切路径，写前只拍那一个文件（精确、便宜）；
     *   - `shell.exec`：无从预知命令会碰什么，只能**执行前整盘拍、执行后逐字节 diff**，
     *     把真正变过的文件留下。事后扫描拿不到"改前内容"，所以底片必须在执行前拍。
     *
     * 诚实边界：只覆盖工作区内的**普通文件**。符号链接不跟随；命令在工作区外
     * 的改动、新建的空目录、权限位变更，一概拍不到也撤不回。整盘快照有文件数
     * 与字节数上限，超限时照常执行命令，但明确记为不可撤销。
     * ================================================================== */

    /// 整盘快照能承受的规模。超过就**照常执行命令、但不假装能撤销**。
    ///
    /// 为什么要有上限：命令可能 `npm install`，也可能工作区里本来就有 `node_modules`。
    /// 把几万个文件复制进快照既慢又吃磁盘，更糟的是它会让"撤销"看起来覆盖了全部，
    /// 实际却在某个不显眼的地方悄悄截断。
    fn shell_snapshot_limits() -> (usize, u64) {
        let files = std::env::var("HARNESS_SHELL_SNAPSHOT_MAX_FILES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(200);
        let bytes = std::env::var("HARNESS_SHELL_SNAPSHOT_MAX_BYTES")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(8 * 1024 * 1024);
        (files, bytes)
    }

    /// 递归列出工作区里的普通文件，返回正斜杠相对路径、已排序。
    ///
    /// 三条刻意的选择：
    /// - **不跟随符号链接**（`DirEntry::file_type` 不跟随），否则一条指向外面的链接
    ///   会把整个磁盘拖进快照，甚至成环；
    /// - **跳过 `.harness`**，快照自己不能成为快照的内容；
    /// - **迭代而非递归**，命令造出深层目录时不会爆栈。
    fn scan_regular_files(&self, out: &mut Vec<String>) -> Result<(), SandboxError> {
        let mut dirs = vec![self.root.clone()];
        while let Some(dir) = dirs.pop() {
            let rd = match std::fs::read_dir(&dir) {
                Ok(r) => r,
                // 某个子目录读不了（权限/被删）不该让整次快照失败：
                // 记不下这部分，本来就会在限额或 note 里如实说明
                Err(_) => continue,
            };
            for ent in rd.flatten() {
                let Ok(ft) = ent.file_type() else { continue };
                if ft.is_symlink() {
                    continue;
                }
                let p = ent.path();
                if ft.is_dir() {
                    let rel = self.relative(&p);
                    let first = rel.split('/').next().unwrap_or("");
                    if first.eq_ignore_ascii_case(RESERVED) {
                        continue;
                    }
                    dirs.push(p);
                } else if ft.is_file() {
                    out.push(self.relative(&p));
                }
            }
        }
        out.sort();
        Ok(())
    }

    /// `shell.exec` **执行前**：把整个工作区拍成底片。
    ///
    /// 必须在执行前而不是执行后 —— 事后扫描只能看到"改成了什么"，
    /// 拿不到"原来是什么"，那样的快照回滚起来等于什么都没做。
    pub fn shell_snapshot_before(
        &self,
        run_id: &str,
        task_id: &str,
        reason: &str,
    ) -> Result<ShellSnapshot, SandboxError> {
        let id = crate::domain::ids::SnapshotId::new().to_string();
        let dir = self.meta.join("snapshots").join(&id);
        std::fs::create_dir_all(dir.join("files"))?;

        let mut paths = Vec::new();
        self.scan_regular_files(&mut paths)?;
        let (max_files, max_bytes) = Self::shell_snapshot_limits();
        let total: u64 = paths
            .iter()
            .filter_map(|r| std::fs::metadata(self.root.join(r)).ok())
            .map(|m| m.len())
            .sum();

        let over_limit = if paths.len() > max_files {
            Some(format!(
                "工作区有 {} 个文件，超过快照上限 {} 个；这次命令的改动无法撤销",
                paths.len(),
                max_files
            ))
        } else if total > max_bytes {
            Some(format!(
                "工作区共 {} 字节，超过快照上限 {} 字节；这次命令的改动无法撤销",
                total, max_bytes
            ))
        } else {
            None
        };

        let mut files = Vec::new();
        for rel in &paths {
            if over_limit.is_none() {
                let data = std::fs::read(self.root.join(rel))?;
                let dest = dir.join("files").join(rel);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&dest, &data)?;
                files.push(SnapshotEntry {
                    path: rel.clone(),
                    existed: true,
                    bytes: data.len() as u64,
                });
            } else {
                // 超限也要把路径记下来：回滚报告里得说清"是哪些东西撤不回"，
                // 而不是只给一个笼统的数字
                files.push(SnapshotEntry {
                    path: rel.clone(),
                    existed: true,
                    bytes: 0,
                });
            }
        }

        Ok(ShellSnapshot {
            id,
            dir,
            run_id: run_id.to_string(),
            task_id: task_id.to_string(),
            reason: reason.to_string(),
            at_ms: crate::bus::now_ms(),
            files,
            over_limit,
        })
    }

    /// `shell.exec` **执行后**：逐字节比对，只把真正变过的文件留在快照里。
    ///
    /// 返回 `None` = 命令没动任何文件（目录里的底片会被清掉，也不发事件）。
    /// 一次 `ls` 就发一张"可撤销"卡片是纯粹的噪音，会让人下次无视它。
    pub fn shell_snapshot_after(
        &self,
        snap: ShellSnapshot,
    ) -> Result<Option<SnapshotManifest>, SandboxError> {
        if let Some(reason) = &snap.over_limit {
            // 超限：执行照常，但发一张明确"撤不回"的记录。
            // 清单里只带前 20 个路径，避免把几百个路径塞进事件 payload
            let manifest = SnapshotManifest {
                id: snap.id,
                run_id: snap.run_id,
                task_id: snap.task_id,
                reason: snap.reason,
                at_ms: snap.at_ms,
                revertible: false,
                files: snap.files.into_iter().take(20).collect(),
                note: Some(reason.clone()),
            };
            self.write_manifest(&manifest)?;
            return Ok(Some(manifest));
        }

        let mut after_paths = Vec::new();
        self.scan_regular_files(&mut after_paths)?;
        let after: std::collections::HashSet<String> = after_paths.into_iter().collect();

        let mut kept: Vec<SnapshotEntry> = Vec::new();
        for f in &snap.files {
            let saved = std::fs::read(snap.dir.join("files").join(&f.path));
            let now = std::fs::read(self.root.join(&f.path)).ok();
            let changed = match (saved, now) {
                // 读不到底片 = 快照本身坏了，宁可保留并让回滚报 skipped
                (Err(_), _) => true,
                // 现在读不到（被删 / 被换成目录）= 确实变了
                (Ok(_), None) => true,
                (Ok(before), Some(cur)) => before != cur,
            };
            if changed {
                kept.push(f.clone());
            } else {
                // 没变就别留着：快照目录里只放"改前的内容"
                let _ = std::fs::remove_file(snap.dir.join("files").join(&f.path));
            }
        }

        // 命令新建的文件：底片里没有，回滚时要把它们删掉
        let before: std::collections::HashSet<&str> =
            snap.files.iter().map(|f| f.path.as_str()).collect();
        let mut created: Vec<String> = after
            .iter()
            .filter(|p| !before.contains(p.as_str()))
            .cloned()
            .collect();
        created.sort();

        const MAX_CREATED: usize = 200;
        let mut note = None;
        if created.len() > MAX_CREATED {
            note = Some(format!(
                "命令新建了 {} 个文件，超过上限，只记录前 {} 个；其余撤不回",
                created.len(),
                MAX_CREATED
            ));
            created.truncate(MAX_CREATED);
        }
        for rel in created {
            kept.push(SnapshotEntry {
                path: rel,
                existed: false,
                bytes: 0,
            });
        }

        if kept.is_empty() {
            let _ = std::fs::remove_dir_all(&snap.dir);
            return Ok(None);
        }

        let manifest = SnapshotManifest {
            id: snap.id,
            run_id: snap.run_id,
            task_id: snap.task_id,
            reason: snap.reason,
            at_ms: snap.at_ms,
            revertible: true,
            files: kept,
            note,
        };
        self.write_manifest(&manifest)?;
        Ok(Some(manifest))
    }

    fn write_manifest(&self, m: &SnapshotManifest) -> Result<(), SandboxError> {
        let dir = self.meta.join("snapshots").join(&m.id);
        std::fs::create_dir_all(&dir)?;
        let json = serde_json::to_vec_pretty(m)
            .map_err(|e| SandboxError::Invalid(format!("快照清单序列化失败：{e}")))?;
        std::fs::write(dir.join("manifest.json"), json)?;
        Ok(())
    }

    /// 写入前拍快照。返回快照清单（含 id 与被覆盖的路径）。
    ///
    /// 失败一律上抛、**不吞**：调用方（`fs.write`）应当在拿不到快照时放弃写入。
    /// 反过来"快照失败也照写"等于把这个功能变成安慰剂 —— 而且它会在
    /// 真正需要回滚的那天才暴露。
    pub fn snapshot_before_write(
        &self,
        run_id: &str,
        task_id: &str,
        reason: &str,
        rels: &[String],
    ) -> Result<SnapshotManifest, SandboxError> {
        let id = crate::domain::ids::SnapshotId::new().to_string();
        let dir = self.meta.join("snapshots").join(&id);
        std::fs::create_dir_all(dir.join("files"))?;

        let mut files = Vec::new();
        for rel in rels {
            let abs = self.resolve(rel)?;
            let existed = abs.is_file();
            let bytes = if existed {
                let data = std::fs::read(&abs)?;
                let dest = dir.join("files").join(rel.replace('\\', "/"));
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&dest, &data)?;
                data.len() as u64
            } else {
                0
            };
            files.push(SnapshotEntry {
                path: rel.replace('\\', "/"),
                existed,
                bytes,
            });
        }

        let manifest = SnapshotManifest {
            id,
            run_id: run_id.to_string(),
            task_id: task_id.to_string(),
            reason: reason.to_string(),
            at_ms: crate::bus::now_ms(),
            revertible: true,
            files,
            note: None,
        };
        self.write_manifest(&manifest)?;
        Ok(manifest)
    }

    /// 列出某个 run 的快照（按时间正序）
    pub fn snapshots_of(&self, run_id: &str) -> Vec<SnapshotManifest> {
        let mut out: Vec<SnapshotManifest> = self
            .all_manifests()
            .into_iter()
            .filter(|m| m.run_id == run_id)
            .collect();
        out.sort_by(|a, b| a.at_ms.cmp(&b.at_ms).then(a.id.cmp(&b.id)));
        out
    }

    fn all_manifests(&self) -> Vec<SnapshotManifest> {
        let Ok(rd) = std::fs::read_dir(self.meta.join("snapshots")) else {
            return Vec::new();
        };
        rd.filter_map(|e| {
            let p = e.ok()?.path().join("manifest.json");
            let data = std::fs::read(p).ok()?;
            serde_json::from_slice::<SnapshotManifest>(&data).ok()
        })
        .collect()
    }

    /// 某一轮运行的净改动清单（改前内容取自最早的快照，改后取当前工作区）。
    ///
    /// 这是给「待验收」工单审阅用的，不另存一份版本：直接复用写盘快照。
    pub fn changes_of_run(&self, run_id: &str) -> RunChanges {
        let snaps = self.snapshots_of(run_id);
        let mut out = RunChanges {
            run_id: run_id.to_string(),
            snapshot_count: snaps.len(),
            revertible: true,
            ..Default::default()
        };
        if snaps.is_empty() {
            out.revertible = false;
            out.notes.push("这一轮没有写盘快照：可能只做了问答/只读操作，或改动早于快照记录。".into());
            return out;
        }
        // 同一路径可能被改过多次：最早的改前内容才是本轮基线。
        let mut earliest: std::collections::BTreeMap<String, (SnapshotManifest, SnapshotEntry)> =
            std::collections::BTreeMap::new();
        for m in snaps.iter() {
            if let Some(note) = &m.note {
                if !out.notes.contains(note) {
                    out.notes.push(note.clone());
                }
            }
            for f in &m.files {
                earliest
                    .entry(f.path.replace('\\', "/"))
                    .or_insert_with(|| (m.clone(), f.clone()));
            }
        }
        const MAX_FILES: usize = 80;
        let mut files: Vec<FileChange> = Vec::new();
        for (path, (snap, entry)) in earliest.into_iter() {
            if files.len() >= MAX_FILES {
                out.truncated = true;
                out.notes
                    .push(format!("改动文件超过 {MAX_FILES} 个，只列出前 {MAX_FILES} 个。"));
                break;
            }
            let abs = match self.resolve(&path) {
                Ok(p) => p,
                Err(_) => {
                    out.revertible = false;
                    files.push(FileChange {
                        path,
                        status: "unknown".into(),
                        revertible: false,
                        note: Some("路径已不可解析，无法检查改动".into()),
                        ..Default::default()
                    });
                    continue;
                }
            };
            let after = if abs.is_file() {
                std::fs::read(&abs).ok()
            } else {
                None
            };
            let baseline_file = self
                .meta
                .join("snapshots")
                .join(&snap.id)
                .join("files")
                .join(path.replace('\\', "/"));
            let before: Option<Vec<u8>> = if entry.existed {
                std::fs::read(&baseline_file).ok()
            } else {
                Some(Vec::new())
            };

            // 本轮新建后又删掉的：净改动为零，不进清单。
            if !entry.existed && after.is_none() {
                continue;
            }
            let before_existed = entry.existed;
            let status = match (&before, &after) {
                (_, None) if before_existed => "deleted",
                (_, Some(_)) if !before_existed => "added",
                (Some(_), Some(_)) => "modified",
                _ => "unknown",
            };
            let Some(before_bytes) = before else {
                out.revertible = false;
                files.push(FileChange {
                    path,
                    status: status.into(),
                    revertible: false,
                    note: Some("本轮超过快照上限，没有保留改前内容".into()),
                    ..Default::default()
                });
                continue;
            };
            let after_present = after.is_some();
            let after_bytes = after.unwrap_or_default();
            if before_existed && after_present && before_bytes == after_bytes {
                continue;
            }
            if !before_existed && !after_present {
                continue;
            }
            let mut fc = FileChange {
                path,
                status: status.into(),
                revertible: snap.revertible,
                ..Default::default()
            };
            if !snap.revertible {
                out.revertible = false;
            }
            let binary = is_binary(&before_bytes) || is_binary(&after_bytes);
            if binary {
                fc.binary = true;
            } else {
                let before_text = String::from_utf8_lossy(&before_bytes);
                let after_text = String::from_utf8_lossy(&after_bytes);
                let (diff, adds, dels, truncated) =
                    line_diff(&before_text, &after_text, 320, 16_000);
                fc.diff = diff;
                fc.additions = adds;
                fc.deletions = dels;
                fc.truncated = truncated;
                if truncated {
                    out.truncated = true;
                }
            }
            out.additions += fc.additions;
            out.deletions += fc.deletions;
            files.push(fc);
        }
        out.files = files;
        if out.files.is_empty() {
            out.revertible = false;
        }
        out
    }

    /// 回滚某个 run 的全部写盘。**逆序**应用：最后一个快照记录了最终状态，
    /// 先撤它；正序撤会把中间版本当成原始版本留下。
    ///
    /// 应用过的快照目录会被删除，所以同一轮不会被回滚两次（第二次会返回空报告）。
    pub fn rollback_run(&self, run_id: &str) -> Result<RestoreReport, SandboxError> {
        let mut snaps = self.snapshots_of(run_id);
        snaps.reverse();

        let mut report = RestoreReport::default();
        for m in snaps {
            if !m.revertible {
                // 超出整盘快照上限：只报告，不动手。假装能撤是更危险的事。
                // note 里已经写清了原因和上限，files 只是路径样本 ——
                // 把 20 条一模一样的"无法还原"刷给用户没有意义
                match &m.note {
                    Some(note) => {
                        report
                            .skipped
                            .push(format!("{}（受影响 {} 个文件）", note, m.files.len()))
                    }
                    None => report.skipped.extend(
                        m.files
                            .iter()
                            .map(|f| format!("{}（{}，命令改动无法还原）", f.path, m.reason)),
                    ),
                }
                // 一样要删：留着会让"再点一次撤销"重复刷同一批告警
                let _ = std::fs::remove_dir_all(self.meta.join("snapshots").join(&m.id));
                continue;
            }
            if let Some(note) = &m.note {
                // 部分覆盖（例如命令新建文件太多，只记了前 N 个）
                report.skipped.push(note.clone());
            }
            report.merge(self.restore_one(&m)?);
            report.applied.push(m.id.clone());
            // 撤完就删。留着只会让"再撤一次"变成一个静默无事发生的按钮
            let _ = std::fs::remove_dir_all(self.meta.join("snapshots").join(&m.id));
        }
        Ok(report)
    }

    /// 撤回某个路径最近一次写盘。用户说“刚才写错了，撤回这次写入”时用：
    /// 只撤这一个文件的最新快照，不动同轮改过的其他文件。
    pub fn rollback_latest_for_path(
        &self,
        rel: &str,
    ) -> Result<Option<RestoreReport>, SandboxError> {
        let want = rel.replace('\\', "/").trim_start_matches("./").to_string();
        let want_is_bare = !want.contains('/');
        let want_file = want.rsplit('/').next().unwrap_or(&want).to_string();
        let mut snaps = self.all_manifests();
        snaps.sort_by(|a, b| b.at_ms.cmp(&a.at_ms).then(b.id.cmp(&a.id)));
        for m in snaps {
            // 用户说“撤回 tb-stats.md”，模型常常只传裸文件名；快照里是
            // main/tb-stats.md。裸名按文件名匹配最近一次，语义就是“刚才那个”。
            let hit = m.files.iter().any(|f| {
                let p = f.path.replace('\\', "/");
                p == want
                    || (want_is_bare
                        && p.rsplit('/')
                            .next()
                            .map(|n| n == want_file)
                            .unwrap_or(false))
            });
            if !hit {
                continue;
            }
            if !m.revertible {
                let mut report = RestoreReport::default();
                report.skipped.push(
                    m.note
                        .clone()
                        .unwrap_or_else(|| format!("{want} 的这次写入无法还原")),
                );
                let _ = std::fs::remove_dir_all(self.meta.join("snapshots").join(&m.id));
                return Ok(Some(report));
            }
            let mut report = self.restore_one(&m)?;
            report.applied.push(m.id.clone());
            let _ = std::fs::remove_dir_all(self.meta.join("snapshots").join(&m.id));
            return Ok(Some(report));
        }
        Ok(None)
    }

    fn restore_one(&self, m: &SnapshotManifest) -> Result<RestoreReport, SandboxError> {
        let dir = self.meta.join("snapshots").join(&m.id).join("files");
        let mut report = RestoreReport::default();
        for f in &m.files {
            // 清单是我们自己写的，但仍然过一遍沙箱：
            // 快照文件在手，就有人（或某个 bug）能改写它
            let Ok(abs) = self.resolve(&f.path) else {
                report.skipped.push(format!("{}（路径已不可解析）", f.path));
                continue;
            };
            if f.existed {
                let src = dir.join(f.path.replace('\\', "/"));
                match std::fs::read(&src) {
                    Ok(data) => {
                        if let Some(parent) = abs.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::write(&abs, data)?;
                        report.restored.push(f.path.clone());
                    }
                    Err(_) => report.skipped.push(format!("{}（快照文件已丢失）", f.path)),
                }
            } else if abs.exists() {
                match std::fs::remove_file(&abs) {
                    Ok(_) => report.dropped.push(f.path.clone()),
                    Err(_) => report
                        .skipped
                        .push(format!("{}（删不掉，可能被占用）", f.path)),
                }
            }
            // 原本不存在、现在也不存在 → 无事可做，不记任何一类
        }
        Ok(report)
    }
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

/// 简单的逐行 diff（LCS）。输出 `-` / `+` / 空格前缀的整段变更，
/// 行数或字符数超限时截断并标记，避免把大文件整个塞进接口响应。
fn line_diff(before: &str, after: &str, max_lines: usize, max_chars: usize) -> (String, u32, u32, bool) {
    const MAX_SIDE: usize = 600;
    let a_all: Vec<&str> = before.lines().collect();
    let b_all: Vec<&str> = after.lines().collect();
    let mut truncated = a_all.len() > MAX_SIDE || b_all.len() > MAX_SIDE;
    let a: Vec<&str> = a_all.iter().take(MAX_SIDE).copied().collect();
    let b: Vec<&str> = b_all.iter().take(MAX_SIDE).copied().collect();
    let n = a.len();
    let m = b.len();
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    let (mut adds, mut dels) = (0u32, 0u32);
    while i < n && j < m {
        if a[i] == b[j] {
            if lines.len() < max_lines {
                lines.push(format!(" {}", a[i]));
            } else {
                truncated = true;
            }
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            dels += 1;
            if lines.len() < max_lines {
                lines.push(format!("-{}", a[i]));
            } else {
                truncated = true;
            }
            i += 1;
        } else {
            adds += 1;
            if lines.len() < max_lines {
                lines.push(format!("+{}", b[j]));
            } else {
                truncated = true;
            }
            j += 1;
        }
    }
    while i < n {
        dels += 1;
        if lines.len() < max_lines {
            lines.push(format!("-{}", a[i]));
        } else {
            truncated = true;
        }
        i += 1;
    }
    while j < m {
        adds += 1;
        if lines.len() < max_lines {
            lines.push(format!("+{}", b[j]));
        } else {
            truncated = true;
        }
        j += 1;
    }
    let mut text = lines.join("\n");
    if text.chars().count() > max_chars {
        text = text.chars().take(max_chars).collect::<String>();
        truncated = true;
    }
    (text, adds, dels, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_of_run_lists_added_modified_and_deleted_files() {
        let (w, _d) = ws();
        std::fs::write(w.root().join("old.txt"), "第一行\n第二行\n").unwrap();
        std::fs::write(w.root().join("gone.txt"), "将被删除\n").unwrap();
        // 修改已有文件
        let before = w
            .snapshot_before_write("run_c", "task", "fs.edit", &["old.txt".into()])
            .unwrap();
        std::fs::write(w.root().join("old.txt"), "第一行\n第二行改了\n").unwrap();
        let _ = before;
        // 新建文件
        let before = w
            .snapshot_before_write("run_c", "task", "fs.write", &["new.txt".into()])
            .unwrap();
        std::fs::write(w.root().join("new.txt"), "新内容\n").unwrap();
        let _ = before;
        // 删除文件
        let before = w
            .snapshot_before_write("run_c", "task", "fs.edit", &["gone.txt".into()])
            .unwrap();
        std::fs::remove_file(w.root().join("gone.txt")).unwrap();
        let _ = before;

        let ch = w.changes_of_run("run_c");
        assert_eq!(ch.snapshot_count, 3);
        assert!(ch.revertible);
        let get = |p: &str| ch.files.iter().find(|f| f.path == p).unwrap();
        assert_eq!(get("old.txt").status, "modified");
        assert!(get("old.txt").diff.contains("-第二行"));
        assert!(get("old.txt").diff.contains("+第二行改了"));
        assert_eq!(get("new.txt").status, "added");
        assert_eq!(get("new.txt").additions, 1);
        assert_eq!(get("gone.txt").status, "deleted");
        assert_eq!(get("gone.txt").deletions, 1);
    }

    fn ws() -> (Workspace, tempdir::TempDir) {
        let dir = tempdir::TempDir::new();
        let ws = Workspace::open(dir.path()).unwrap();
        (ws, dir)
    }

    /// 极简临时目录（不想为几个测试再引一个 crate）
    mod tempdir {
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU32, Ordering};

        pub struct TempDir(PathBuf);
        impl TempDir {
            pub fn new() -> Self {
                static N: AtomicU32 = AtomicU32::new(0);
                let p = std::env::temp_dir().join(format!(
                    "harness-ws-test-{}-{}",
                    std::process::id(),
                    N.fetch_add(1, Ordering::Relaxed)
                ));
                std::fs::create_dir_all(&p).unwrap();
                TempDir(p)
            }
            pub fn path(&self) -> &Path {
                &self.0
            }
        }
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn relative_path_inside_workspace_is_accepted() {
        let (w, _d) = ws();
        let p = w.resolve("notes/a.txt").unwrap();
        assert!(p.starts_with(w.root()));
        assert!(p.ends_with("a.txt"));
    }

    #[test]
    fn dot_segments_are_harmless() {
        let (w, _d) = ws();
        assert!(w.resolve("./notes/./a.txt").is_ok());
    }

    #[test]
    fn parent_dir_escape_is_refused() {
        // 字面上它确实以工作区开头，这正是"字符串前缀比较"不够用的原因
        let (w, _d) = ws();
        for evil in ["../secret.txt", "notes/../../secret.txt", "..", "a/../b"] {
            let e = w.resolve(evil).unwrap_err();
            assert!(
                matches!(e, SandboxError::Outside { .. }),
                "`{evil}` 应该被判越界，实际是 {e}"
            );
        }
    }

    #[test]
    fn absolute_paths_are_refused() {
        let (w, _d) = ws();
        for evil in [
            "/etc/passwd",
            "C:\\Windows\\win.ini",
            "C:/Windows",
            "\\\\server\\share",
        ] {
            assert!(w.resolve(evil).is_err(), "`{evil}` 不该被接受");
        }
    }

    #[test]
    fn backslashes_are_normalized_not_trusted() {
        // Windows 上模型常用反斜杠。要能认出 `..\..` 也是越界
        let (w, _d) = ws();
        assert!(w.resolve("notes\\a.txt").is_ok());
        assert!(w.resolve("..\\..\\secret.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_pointing_outside_is_refused() {
        // 这是 canonicalize 那一步存在的全部理由：
        // 路径本身完全合法（相对、无 ..），但它指向外面
        let (w, d) = ws();
        let outside = d.path().parent().unwrap().join("harness-outside-target");
        std::fs::create_dir_all(&outside).unwrap();
        let link = d.path().join("escape");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let e = w.resolve("escape/file.txt").unwrap_err();
        assert!(
            matches!(e, SandboxError::Outside { .. }),
            "符号链接逃逸未被拦住：{e}"
        );
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn new_file_under_new_directory_is_allowed() {
        // 写新文件是刚需：目标不存在时只能对"最深的已存在祖先"做校验
        let (w, _d) = ws();
        let p = w.resolve("a/b/c/new.txt").unwrap();
        assert!(p.starts_with(w.root()));
    }

    #[test]
    fn empty_path_is_rejected() {
        let (w, _d) = ws();
        assert!(w.resolve("   ").is_err());
    }

    /* ---------- 快照 / 回滚 ---------- */

    #[test]
    fn reserved_dir_is_off_limits_to_tools() {
        // 能写 .harness 就等于能伪造"历史"，回滚功能会变成一个摆设
        let (w, _d) = ws();
        for evil in [".harness", ".harness/snapshots/x", ".HARNESS/manifest.json"] {
            let e = w.resolve(evil).unwrap_err();
            assert!(
                matches!(e, SandboxError::Reserved(_)),
                "`{evil}` 应被判保留目录，实际是 {e}"
            );
        }
    }

    #[test]
    fn rollback_restores_the_original_content() {
        let (w, d) = ws();
        std::fs::write(d.path().join("a.md"), "原始内容").unwrap();
        let snap = w
            .snapshot_before_write("run_1", "t_1", "fs.write:a.md", &["a.md".to_string()])
            .unwrap();
        assert_eq!(snap.files.len(), 1);
        assert!(snap.files[0].existed);
        assert_eq!(snap.total_bytes(), "原始内容".len() as u64);

        // 模型把文件改坏了
        std::fs::write(d.path().join("a.md"), "改坏了").unwrap();
        let rep = w.rollback_run("run_1").unwrap();

        assert_eq!(rep.restored, vec!["a.md".to_string()]);
        assert_eq!(
            std::fs::read_to_string(d.path().join("a.md")).unwrap(),
            "原始内容",
            "回滚没有把内容还原"
        );
        assert_eq!(rep.applied, vec![snap.id]);
    }

    #[test]
    fn rollback_latest_for_path_undoes_only_the_last_write() {
        // 真机 T13：用户说“刚才 tb-stats.md 写错了，撤回这次写入”。
        // 不能把同轮其他文件的写入一起撤掉。
        let (w, d) = ws();
        std::fs::write(d.path().join("tb-stats.md"), "旧内容").unwrap();
        std::fs::write(d.path().join("other.md"), "别动我").unwrap();
        w.snapshot_before_write(
            "run_1",
            "t_1",
            "fs.write:tb-stats.md",
            &["tb-stats.md".to_string()],
        )
        .unwrap();
        std::fs::write(d.path().join("tb-stats.md"), "写错了").unwrap();
        w.snapshot_before_write(
            "run_1",
            "t_1",
            "fs.write:other.md",
            &["other.md".to_string()],
        )
        .unwrap();
        std::fs::write(d.path().join("other.md"), "也改了").unwrap();

        let rep = w
            .rollback_latest_for_path("tb-stats.md")
            .unwrap()
            .expect("应当找到快照");
        assert_eq!(rep.restored, vec!["tb-stats.md".to_string()]);
        assert_eq!(
            std::fs::read_to_string(d.path().join("tb-stats.md")).unwrap(),
            "旧内容"
        );
        assert_eq!(
            std::fs::read_to_string(d.path().join("other.md")).unwrap(),
            "也改了",
            "不能顺带撤掉别的文件"
        );

        // 用户只说裸文件名时，也要能找到 main/ 下的那个文件
        w.snapshot_before_write(
            "run_1",
            "t_1",
            "fs.write:tb-stats.md",
            &["tb-stats.md".to_string()],
        )
        .unwrap();
        std::fs::write(d.path().join("tb-stats.md"), "又写错了").unwrap();
        let rep = w
            .rollback_latest_for_path("tb-stats.md")
            .unwrap()
            .expect("裸文件名也要能找到 main/tb-stats.md 的快照");
        assert_eq!(rep.restored, vec!["tb-stats.md".to_string()]);
    }

    #[test]
    fn rollback_with_bare_name_finds_a_nested_file() {
        let (w, d) = ws();
        std::fs::create_dir_all(d.path().join("main")).unwrap();
        std::fs::write(d.path().join("main/tb-stats.md"), "原始").unwrap();
        w.snapshot_before_write(
            "run_1",
            "t_1",
            "fs.write:main/tb-stats.md",
            &["main/tb-stats.md".to_string()],
        )
        .unwrap();
        std::fs::write(d.path().join("main/tb-stats.md"), "写错了").unwrap();

        let rep = w
            .rollback_latest_for_path("tb-stats.md")
            .unwrap()
            .expect("裸文件名应能找到 main/tb-stats.md 的快照");
        assert_eq!(rep.restored, vec!["main/tb-stats.md".to_string()]);
        assert_eq!(
            std::fs::read_to_string(d.path().join("main/tb-stats.md")).unwrap(),
            "原始"
        );
    }

    #[test]
    fn rollback_deletes_files_that_did_not_exist_before() {
        let (w, d) = ws();
        let snap = w
            .snapshot_before_write("run_1", "t_1", "fs.write:new.md", &["new.md".to_string()])
            .unwrap();
        assert!(!snap.files[0].existed, "写之前它不该存在");
        assert_eq!(snap.total_bytes(), 0);

        std::fs::write(d.path().join("new.md"), "新写的").unwrap();
        let rep = w.rollback_run("run_1").unwrap();

        assert_eq!(rep.dropped, vec!["new.md".to_string()]);
        assert!(!d.path().join("new.md").exists(), "回滚应把新建的文件删掉");
    }

    #[test]
    fn rollback_applies_snapshots_in_reverse_order() {
        // 同一个文件在三轮里被改两次。正序回滚会把"中间版本"当成原始版本留下 ——
        // 这是最容易写错、也最难在界面上发现的一种错
        let (w, d) = ws();
        let f = d.path().join("a.md");
        std::fs::write(&f, "v1").unwrap();
        w.snapshot_before_write("run_1", "t_1", "w1", &["a.md".to_string()])
            .unwrap();
        std::fs::write(&f, "v2").unwrap();

        w.snapshot_before_write("run_1", "t_1", "w2", &["a.md".to_string()])
            .unwrap();
        std::fs::write(&f, "v3").unwrap();

        w.rollback_run("run_1").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
    }

    #[test]
    fn second_rollback_has_nothing_left_to_do() {
        // 应用过的快照会被删掉。否则"再点一次回滚"会静默地把更早的状态覆盖回来
        let (w, d) = ws();
        std::fs::write(d.path().join("a.md"), "orig").unwrap();
        w.snapshot_before_write("run_1", "t_1", "w", &["a.md".to_string()])
            .unwrap();
        std::fs::write(d.path().join("a.md"), "broken").unwrap();

        assert_eq!(w.rollback_run("run_1").unwrap().restored.len(), 1);
        let second = w.rollback_run("run_1").unwrap();
        assert!(second.applied.is_empty(), "同一轮不该被回滚两次");
        assert_eq!(
            std::fs::read_to_string(d.path().join("a.md")).unwrap(),
            "orig"
        );
    }

    #[test]
    fn shell_changes_are_reported_as_unrevertible_not_silently_skipped() {
        let (w, _d) = ws();
        w.snapshot_before_write("run_1", "t_1", "shell.exec:rm", &["a.md".to_string()])
            .unwrap();
        // 手工把清单改成"命令造成的改动，撤不回"
        let dir = w.meta.join("snapshots");
        let sid = std::fs::read_dir(&dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mp = sid.join("manifest.json");
        let mut m: SnapshotManifest = serde_json::from_slice(&std::fs::read(&mp).unwrap()).unwrap();
        m.revertible = false;
        std::fs::write(&mp, serde_json::to_vec(&m).unwrap()).unwrap();

        let rep = w.rollback_run("run_1").unwrap();
        assert!(rep.restored.is_empty());
        assert_eq!(rep.skipped.len(), 1);
        assert!(rep.skipped[0].contains("无法还原"), "{}", rep.skipped[0]);
    }

    /* ---------- 整盘快照（shell.exec） ---------- */

    /// 最关键的一条：命令改坏的、删掉的、新建的，撤销后都得回到执行前。
    /// 只看事件流证明不了 —— 事件可以写着"已还原"而磁盘一个字节没变。
    #[test]
    fn shell_snapshot_restores_modified_deleted_and_created_files() {
        let (w, d) = ws();
        let root = d.path();
        std::fs::write(root.join("a.md"), "原始").unwrap();
        std::fs::write(root.join("gone.md"), "会被删").unwrap();

        let before = w
            .shell_snapshot_before("run_s", "t_1", "shell.exec:test")
            .unwrap();
        assert!(before.over_limit.is_none(), "小规模工作区不该被判超限");

        // 模拟命令：改一个、删一个、在新建目录里造一个
        std::fs::write(root.join("a.md"), "改坏了").unwrap();
        std::fs::remove_file(root.join("gone.md")).unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/new.md"), "新建").unwrap();

        let m = w
            .shell_snapshot_after(before)
            .unwrap()
            .expect("有改动就该留下清单");
        assert!(m.revertible, "限额内必须可撤销");
        let paths: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
        for p in ["a.md", "gone.md", "sub/new.md"] {
            assert!(paths.contains(&p), "清单漏了 {p}：{paths:?}");
        }
        let new = m.files.iter().find(|f| f.path == "sub/new.md").unwrap();
        assert!(!new.existed, "新建文件要标成原本不存在，回滚才能删掉它");

        let rep = w.rollback_run("run_s").unwrap();
        assert_eq!(std::fs::read_to_string(root.join("a.md")).unwrap(), "原始");
        assert_eq!(
            std::fs::read_to_string(root.join("gone.md")).unwrap(),
            "会被删"
        );
        assert!(!root.join("sub/new.md").exists(), "新建文件没被删掉");
        assert_eq!(rep.restored.len(), 2, "改坏的 + 删掉的：{rep:?}");
        assert_eq!(rep.dropped, vec!["sub/new.md".to_string()]);
        assert!(rep.skipped.is_empty(), "不该有撤不回的：{rep:?}");
    }

    #[test]
    fn readonly_command_leaves_no_snapshot_at_all() {
        // `ls` 也拍底片，但 diff 之后必须整份清掉、不发事件。
        // 留一张"可撤销"的空卡片会让人下次无视真正的告警
        let (w, d) = ws();
        std::fs::write(d.path().join("a.md"), "没变").unwrap();
        let before = w
            .shell_snapshot_before("run_s", "t_1", "shell.exec:ls")
            .unwrap();
        assert!(w.shell_snapshot_after(before).unwrap().is_none());
        assert!(w.snapshots_of("run_s").is_empty());
        assert_eq!(
            std::fs::read_dir(w.meta.join("snapshots")).unwrap().count(),
            0,
            "空快照目录该被清掉，否则会一直堆积"
        );
    }

    #[test]
    fn reserved_dir_never_becomes_part_of_a_shell_snapshot() {
        let (w, d) = ws();
        std::fs::write(d.path().join("a.md"), "x").unwrap();
        let before = w
            .shell_snapshot_before("run_s", "t_1", "shell.exec:x")
            .unwrap();
        assert!(before.files.iter().all(|f| !f.path.starts_with(RESERVED)));
        let _ = w.shell_snapshot_after(before);
    }

    #[test]
    fn oversized_workspace_is_honestly_marked_unrevertible() {
        // 用默认上限（200 个文件）触发，不设环境变量 ——
        // 环境变量是进程全局的，并行测试会互相踩
        let (w, d) = ws();
        for i in 0..205 {
            std::fs::write(d.path().join(format!("f{i}.txt")), "x").unwrap();
        }
        let before = w
            .shell_snapshot_before("run_s", "t_1", "shell.exec:npm i")
            .unwrap();
        assert!(before.over_limit.is_some(), "205 个文件应触发文件数上限");

        let m = w.shell_snapshot_after(before).unwrap().unwrap();
        assert!(!m.revertible, "超限却标成可撤销 = 假装能撤");
        assert!(m.note.as_deref().unwrap().contains("超过快照上限"));
        assert!(m.files.len() <= 20, "别把几百个路径塞进事件 payload");

        let rep = w.rollback_run("run_s").unwrap();
        assert!(rep.restored.is_empty(), "超限快照不许动手改文件");
        assert_eq!(rep.skipped.len(), 1, "要如实报一条：{rep:?}");
        assert!(rep.skipped[0].contains("超过快照上限"));
        // 再撤一次不该重复刷同一条告警
        assert!(w.rollback_run("run_s").unwrap().skipped.is_empty());
    }

    #[test]
    fn reverse_order_still_holds_when_shell_and_fs_write_mix() {
        // shell 先改、fs.write 后改同一个文件：逆序撤才回得到最初的版本
        let (w, d) = ws();
        let f = d.path().join("a.md");
        std::fs::write(&f, "v1").unwrap();

        let before = w
            .shell_snapshot_before("run_s", "t_1", "shell.exec:echo")
            .unwrap();
        std::fs::write(&f, "v2").unwrap();
        w.shell_snapshot_after(before).unwrap();

        w.snapshot_before_write("run_s", "t_2", "fs.write:a.md", &["a.md".to_string()])
            .unwrap();
        std::fs::write(&f, "v3").unwrap();

        w.rollback_run("run_s").unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed_by_the_snapshot_scanner() {
        let (w, d) = ws();
        let outside = d.path().parent().unwrap().join("harness-scan-outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "外面的内容").unwrap();
        std::os::unix::fs::symlink(&outside, d.path().join("link")).unwrap();

        let mut paths = Vec::new();
        w.scan_regular_files(&mut paths).unwrap();
        assert!(
            paths.iter().all(|p| !p.starts_with("link/")),
            "跟随了符号链接，把工作区外的东西拍进来了：{paths:?}"
        );
        let _ = std::fs::remove_dir_all(&outside);
    }
}
