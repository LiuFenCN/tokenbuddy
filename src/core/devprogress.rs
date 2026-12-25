//! 从 git 读"开发进度"。
//!
//! 工作台原来统计的是**会话/轮次**：那说明的是"AI 帮你干了多少活"，
//! 不是"项目做到哪了"。项目做到哪了只有版本库知道 —— 提交了多少、
//! 哪几天在动、净增多少行、还有多少没提交。所以这一屏直接读 `git log`。
//!
//! 三条原则：
//! 1. **只读**。只跑 `git log` / `rev-parse` / `status --porcelain`，
//!    不 add、不 commit、不 fetch，目录里不会多出任何文件（status 也不写索引）。
//! 2. **不猜项目**。项目来自 settings.json 的 `dev_projects`；没配才扫
//!    用户显式配置的 `dev_roots` 下面带 `.git` 的目录。默认不扫描任何目录。
//! 3. **失败不致命**。不是仓库、没装 git、HEAD 还空 —— 都是"这一项没有数据"，
//!    不是整屏报错。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration as StdDuration, Instant};

use chrono::{Duration, Local, NaiveDate};

/// 热力图覆盖的天数（26 周，和 GitHub 贡献图一个观感）。
pub const WINDOW_DAYS: i64 = 182;

const SETTINGS: &str = "data/settings.json";

#[derive(Debug, Clone, PartialEq)]
pub struct DevProject {
    pub name: String,
    pub path: PathBuf,
}

/// 一个项目从 git 里读出来的进度。
#[derive(Debug, Clone, Default)]
pub struct ProjectStat {
    pub name: String,
    pub path: String,
    /// false = 这个目录不是 git 仓库（或者 git 不在 PATH 上）。
    pub is_repo: bool,
    pub branch: String,
    pub commits_total: u32,
    pub commits_30d: u32,
    pub commits_7d: u32,
    pub active_days_30d: u32,
    /// 从今天（或昨天）往回连续有提交的天数。
    pub streak: u32,
    pub last_commit_at: i64,
    pub last_subject: String,
    /// 未提交的改动条目数（status --porcelain 的行数）。
    pub dirty: u32,
    pub insertions_30d: u64,
    pub deletions_30d: u64,
    /// 窗口内逐日提交数，`(YYYY-MM-DD, n)`，按日期升序、含 0。
    pub days: Vec<(String, u32)>,
}

fn settings_json() -> serde_json::Value {
    std::fs::read_to_string(SETTINGS)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(serde_json::Value::Null)
}

/// 显式配置的项目 + 要扫描的根目录。
fn configured() -> (Vec<DevProject>, Vec<PathBuf>) {
    let j = settings_json();
    let mut list = Vec::new();
    if let Some(arr) = j.get("dev_projects").and_then(|v| v.as_array()) {
        for item in arr {
            let path = item.get("path").and_then(|v| v.as_str()).unwrap_or("").trim();
            if path.is_empty() {
                continue;
            }
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    Path::new(path)
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.to_string())
                });
            list.push(DevProject {
                name,
                path: PathBuf::from(path),
            });
        }
    }
    let roots: Vec<PathBuf> = j
        .get("dev_roots")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    (list, roots)
}

/// 这是不是 git 仓库。只看 `.git`（工作树）或 `.git` 文件（submodule/worktree），
/// 不去递归找上层仓库 —— 扫的是"项目目录"，不是"某个文件在哪一层仓库里"。
fn look_like_repo(dir: &Path) -> bool {
    dir.join(".git").exists()
}

/// 工作台要显示的项目清单。显式配置优先；没配就扫一遍 root 下一层的仓库。
pub fn projects() -> Vec<DevProject> {
    let (mut list, roots) = configured();
    if list.is_empty() {
        for root in roots {
            let Ok(rd) = std::fs::read_dir(&root) else {
                continue;
            };
            for e in rd.filter_map(|e| e.ok()) {
                let p = e.path();
                if !p.is_dir() || !look_like_repo(&p) {
                    continue;
                }
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if name.is_empty() || name.starts_with('.') {
                    continue;
                }
                list.push(DevProject { name, path: p });
            }
        }
        list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    }
    // 同名去重（同一个目录被配两次没有意义）
    list.dedup_by(|a, b| a.path == b.path);
    list
}

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let mut c = std::process::Command::new("git");
    c.arg("-C").arg(dir).arg("-c").arg("core.quotepath=false").args(args);
    c.stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // 0x08000000 = CREATE_NO_WINDOW：没人愿意看一屏黑框一闪而过。
        c.creation_flags(0x08000000);
    }
    let out = c.output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

/// 读一个项目的进度。目录不是仓库时返回 `is_repo=false` 的空壳，而不是 Err：
/// 界面上要能显示"这个目录还没 git init"，那也是一种进度。
pub fn stat(p: &DevProject) -> ProjectStat {
    let mut s = ProjectStat {
        name: p.name.clone(),
        path: p.path.to_string_lossy().to_string(),
        ..Default::default()
    };
    if !p.path.is_dir() || !look_like_repo(&p.path) {
        return s;
    }
    let Some(_head) = git(&p.path, &["rev-parse", "--verify", "HEAD"]) else {
        // 空仓库：init 过但一次没提交。
        s.is_repo = true;
        s.branch = git(&p.path, &["rev-parse", "--abbrev-ref", "HEAD"])
            .map(|b| b.trim().to_string())
            .unwrap_or_default();
        return s;
    };
    s.is_repo = true;
    // 分支名和未提交改动一次拿到：`status -sb` 的第一行是 `## main...origin/main`。
    // 原来是 rev-parse + porcelain 两条命令，17 个项目等于多 34 次进程创建。
    if let Some(raw) = git(&p.path, &["status", "--porcelain", "-sb", "-uno"]) {
        let mut branch = String::new();
        let mut dirty = 0u32;
        for line in raw.lines() {
            let t = line.trim_end();
            if let Some(rest) = t.strip_prefix("## ") {
                let name = rest.split("...").next().unwrap_or(rest);
                let name = name.split(" [").next().unwrap_or(name);
                branch = name.trim().to_string();
            } else if !t.trim().is_empty() {
                dirty += 1;
            }
        }
        if !branch.is_empty() {
            s.branch = branch;
        }
        s.dirty = dirty;
    }
    if s.branch.is_empty() {
        s.branch = "HEAD".into();
    }
    s.commits_total = git(&p.path, &["rev-list", "--count", "HEAD"])
        .and_then(|t| t.trim().parse::<u32>().ok())
        .unwrap_or(0);
    // 最近一次提交：秒级时间戳 + 标题。
    if let Some(raw) = git(&p.path, &["log", "-1", "--pretty=format:%ct%x1f%s"]) {
        let mut it = raw.split('\x1f');
        let sec = it.next().and_then(|t| t.trim().parse::<i64>().ok());
        let subject = it.next().unwrap_or("").trim().to_string();
        if let Some(sec) = sec {
            s.last_commit_at = sec * 1000;
        }
        s.last_subject = subject;
    }

    // 窗口内逐日提交数。`--date=short` 给的就是本地日历日，不用再转时区。
    let today = Local::now().date_naive();
    let since = today - Duration::days(WINDOW_DAYS - 1);
    let mut by_day: BTreeMap<NaiveDate, u32> = BTreeMap::new();
    if let Some(raw) = git(
        &p.path,
        &[
            "log",
            "--since=183 days ago",
            "--date=short",
            "--pretty=format:%ad",
        ],
    ) {
        for line in raw.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if let Ok(d) = NaiveDate::parse_from_str(t, "%Y-%m-%d") {
                *by_day.entry(d).or_insert(0) += 1;
            }
        }
    }
    let mut days: Vec<(String, u32)> = Vec::with_capacity(WINDOW_DAYS as usize);
    let mut d = since;
    while d <= today {
        let n = by_day.get(&d).copied().unwrap_or(0);
        days.push((d.format("%Y-%m-%d").to_string(), n));
        d += Duration::days(1);
    }
    let back30 = today - Duration::days(30);
    s.commits_30d = by_day.range(back30..).map(|(_, n)| *n).sum();
    s.active_days_30d = by_day.range(back30..).filter(|(_, n)| **n > 0).count() as u32;
    let back7 = today - Duration::days(7);
    s.commits_7d = by_day.range(back7..).map(|(_, n)| *n).sum();
    // 连续活跃：今天没提交也允许从昨天开始算 —— 一天没空写代码不等于断了。
    let mut cur = today;
    if by_day.get(&cur).copied().unwrap_or(0) == 0 {
        cur -= Duration::days(1);
    }
    while by_day.get(&cur).copied().unwrap_or(0) > 0 {
        s.streak += 1;
        cur -= Duration::days(1);
    }
    s.days = days;

    // 净增删行（近 30 天）。二进制文件 numstat 是 "-"，跳过。
    if let Some(raw) = git(
        &p.path,
        &[
            "log",
            "--since=30 days ago",
            "--numstat",
            "--pretty=format:",
        ],
    ) {
        for line in raw.lines() {
            let mut parts = line.split('\t');
            let add = parts.next().and_then(|v| v.trim().parse::<u64>().ok());
            let del = parts.next().and_then(|v| v.trim().parse::<u64>().ok());
            if let (Some(a), Some(d)) = (add, del) {
                s.insertions_30d += a;
                s.deletions_30d += d;
            }
        }
    }

    // 未提交改动已经在上面 `status -sb` 里数过了（-uno：不算未跟踪，
    // 一个 node_modules 就足以把"未提交 1482 项"写进 KPI，那不是信息）。

    s
}

/// 所有项目的进度 + 合并后的逐日提交数（给总览那张大热力图用）。
///
/// 带缓存：一个项目要跑 8~9 条 git 子进程，十七个项目就是一百多次；
/// 每点开一次工作台都重读一遍，界面就一直停在"正在读 git…"。
/// 缓存键是 `.git` 里几个关键文件的状态（HEAD/index/packed-refs/logs），
/// **提交、切换分支、暂存都会让签名变**，所以不会出现"刚提交完还显示旧数"；
/// 只有纯工作区编辑（不改 index）看不出来，那种情况由 45 秒 TTL 兜底。
const CACHE_TTL: StdDuration = StdDuration::from_secs(45);

struct Cached {
    sig: String,
    at: Instant,
    stat: ProjectStat,
}

static CACHE: OnceLock<Mutex<HashMap<String, Cached>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<String, Cached>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `.git` 的"变没变"指纹。不做 hash，直接拼时间戳 + HEAD 内容 —— 够用且不花时间。
fn repo_sig(dir: &Path) -> String {
    let mut s = String::new();
    for f in [".git/HEAD", ".git/index", ".git/packed-refs", ".git/logs/HEAD"] {
        if let Ok(md) = std::fs::metadata(dir.join(f)) {
            if let Ok(t) = md.modified() {
                if let Ok(d) = t.duration_since(std::time::UNIX_EPOCH) {
                    s.push_str(&format!("{f}#{};", d.as_secs()));
                }
            }
        }
    }
    if let Ok(h) = std::fs::read_to_string(dir.join(".git/HEAD")) {
        s.push_str(h.trim());
    }
    s
}

/// 带缓存读一个项目。`refresh=true` 是用户点了刷新，无条件重读。
pub fn stat_cached(p: &DevProject, refresh: bool) -> ProjectStat {
    let key = p.path.to_string_lossy().to_string();
    let sig = repo_sig(&p.path);
    if !refresh {
        if let Ok(c) = cache().lock() {
            if let Some(hit) = c.get(&key) {
                if hit.sig == sig && hit.at.elapsed() < CACHE_TTL {
                    return hit.stat.clone();
                }
            }
        }
    }
    let st = stat(p);
    if let Ok(mut c) = cache().lock() {
        c.insert(
            key,
            Cached {
                sig,
                at: Instant::now(),
                stat: st.clone(),
            },
        );
    }
    st
}

pub fn all() -> (Vec<ProjectStat>, Vec<(String, u32)>) {
    all_with(false)
}

pub fn all_with(refresh: bool) -> (Vec<ProjectStat>, Vec<(String, u32)>) {
    let projects = projects();
    // 并发读：每个仓库要跑 5 条 git 子进程，17 个项目串行就是一百多次进程创建，
    // 真机实测冷启动 15 秒（界面一直停在"正在读 git…"）。按项目分线程后，
    // 墙钟时间约等于最慢的那一个仓库。
    let mut stats: Vec<ProjectStat> = if projects.len() > 1 {
        std::thread::scope(|scope| {
            let handles: Vec<_> = projects
                .iter()
                .map(|p| scope.spawn(move || stat_cached(p, refresh)))
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .collect()
        })
    } else {
        projects.iter().map(|p| stat_cached(p, refresh)).collect()
    };
    // 最近动过的排前面：第一眼该看到的是"今天还在写的"，不是字母表。
    stats.sort_by(|a, b| b.last_commit_at.cmp(&a.last_commit_at).then(a.name.cmp(&b.name)));
    let today = Local::now().date_naive();
    let mut merged: BTreeMap<String, u32> = BTreeMap::new();
    let mut d = today - Duration::days(WINDOW_DAYS - 1);
    while d <= today {
        merged.insert(d.format("%Y-%m-%d").to_string(), 0);
        d += Duration::days(1);
    }
    for s in &stats {
        for (day, n) in &s.days {
            *merged.entry(day.clone()).or_insert(0) += n;
        }
    }
    let days = merged.into_iter().collect();
    (stats, days)
}

/// 一条提交节点（工作台的项目提交时间线用）。
#[derive(Debug, Clone, Default)]
pub struct CommitNode {
    pub hash: String,
    pub short_hash: String,
    pub subject: String,
    pub author: String,
    pub at: i64,
    pub refs: String,
    pub files_changed: u32,
    pub insertions: u64,
    pub deletions: u64,
}

/// 某条提交里改到的文件。
#[derive(Debug, Clone, Default)]
pub struct CommitFile {
    pub path: String,
    pub status: String,
    pub additions: u64,
    pub deletions: u64,
}

/// 单条提交详情：正文、文件清单、截断后的 patch。
#[derive(Debug, Clone, Default)]
pub struct CommitDetail {
    pub hash: String,
    pub short_hash: String,
    pub subject: String,
    pub body: String,
    pub author: String,
    pub email: String,
    pub at: i64,
    pub refs: String,
    pub files: Vec<CommitFile>,
    pub insertions: u64,
    pub deletions: u64,
    pub patch: String,
    pub patch_truncated: bool,
}

/// 只允许操作配置里认识的项目；界面传名字或路径都行，但不能凭空指一个目录。
pub fn find_project(selector: &str) -> Option<DevProject> {
    let want = selector.trim();
    if want.is_empty() {
        return None;
    }
    projects().into_iter().find(|p| {
        p.name == want || p.path.to_string_lossy().replace('\\', "/") == want.replace('\\', "/")
    })
}

/// 最近的提交节点。一次 `git log --numstat` 读完，避免每个节点再开一个进程。
pub fn commits(project: &DevProject, limit: usize) -> Vec<CommitNode> {
    if !project.path.is_dir() || !look_like_repo(&project.path) {
        return Vec::new();
    }
    let n = limit.clamp(1, 100);
    let n_arg = format!("-n{n}");
    let Some(raw) = git(
        &project.path,
        &[
            "log",
            &n_arg,
            "--date=unix",
            "--pretty=format:__TB_COMMIT__%x1f%H%x1f%h%x1f%ct%x1f%an%x1f%D%x1f%s",
            "--numstat",
        ],
    ) else {
        return Vec::new();
    };
    let mut out: Vec<CommitNode> = Vec::new();
    let mut cur: Option<CommitNode> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("__TB_COMMIT__\x1f") {
            if let Some(c) = cur.take() {
                out.push(c);
            }
            let mut parts = rest.split('\x1f');
            let hash = parts.next().unwrap_or("").trim().to_string();
            let short_hash = parts.next().unwrap_or("").trim().to_string();
            let sec = parts
                .next()
                .and_then(|x| x.trim().parse::<i64>().ok())
                .unwrap_or(0);
            let author = parts.next().unwrap_or("").trim().to_string();
            let refs = parts.next().unwrap_or("").trim().to_string();
            let subject = parts.next().unwrap_or("").trim().to_string();
            cur = Some(CommitNode {
                hash,
                short_hash,
                subject,
                author,
                at: sec * 1000,
                refs,
                ..Default::default()
            });
        } else if let Some(c) = cur.as_mut() {
            // numstat: "added\tdeleted\tpath"；二进制是 "-\t-\tpath"。
            let mut fields = line.split('\t');
            let add = fields.next().unwrap_or("");
            let del = fields.next().unwrap_or("");
            let path = fields.next().unwrap_or("");
            if !path.trim().is_empty() {
                c.files_changed += 1;
                if let Ok(v) = add.trim().parse::<u64>() {
                    c.insertions += v;
                }
                if let Ok(v) = del.trim().parse::<u64>() {
                    c.deletions += v;
                }
            }
        }
    }
    if let Some(c) = cur {
        out.push(c);
    }
    out
}

/// 单条提交详情。hash 只允许十六进制，避免把奇怪参数传给 git。
pub fn commit_detail(project: &DevProject, hash: &str) -> Option<CommitDetail> {
    if !project.path.is_dir() || !look_like_repo(&project.path) {
        return None;
    }
    let hash = hash.trim();
    if hash.len() < 4 || hash.len() > 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let raw = git(
        &project.path,
        &[
            "show",
            "-s",
            "--date=unix",
            "--pretty=format:%H%x1f%h%x1f%ct%x1f%an%x1f%ae%x1f%D%x1f%s%x1f%b",
            hash,
        ],
    )?;
    let mut parts = raw.splitn(8, '\x1f');
    let full = parts.next().unwrap_or("").trim().to_string();
    let short_hash = parts.next().unwrap_or("").trim().to_string();
    let sec = parts
        .next()
        .and_then(|x| x.trim().parse::<i64>().ok())
        .unwrap_or(0);
    let author = parts.next().unwrap_or("").trim().to_string();
    let email = parts.next().unwrap_or("").trim().to_string();
    let refs = parts.next().unwrap_or("").trim().to_string();
    let subject = parts.next().unwrap_or("").trim().to_string();
    let body = parts.next().unwrap_or("").trim().to_string();

    let mut files: Vec<CommitFile> = Vec::new();
    if let Some(raw) = git(
        &project.path,
        &[
            "show",
            "--numstat",
            "--format=",
            "--no-renames",
            hash,
        ],
    ) {
        for line in raw.lines() {
            let mut fields = line.split('\t');
            let add = fields.next().unwrap_or("");
            let del = fields.next().unwrap_or("");
            let path = fields.next().unwrap_or("").trim();
            if path.is_empty() {
                continue;
            }
            files.push(CommitFile {
                path: path.to_string(),
                status: "M".to_string(),
                additions: add.trim().parse::<u64>().unwrap_or(0),
                deletions: del.trim().parse::<u64>().unwrap_or(0),
            });
        }
    }
    let mut status_by_path: HashMap<String, String> = HashMap::new();
    if let Some(raw) = git(
        &project.path,
        &[
            "show",
            "--name-status",
            "--format=",
            "--no-renames",
            hash,
        ],
    ) {
        for line in raw.lines() {
            let mut fields = line.split('\t');
            let st = fields.next().unwrap_or("").trim();
            let path = fields.next().unwrap_or("").trim();
            if !st.is_empty() && !path.is_empty() {
                let status = match st.chars().next().unwrap_or('M') {
                    'A' => "A",
                    'D' => "D",
                    'M' => "M",
                    'T' => "T",
                    other => {
                        let _ = other;
                        "M"
                    }
                };
                status_by_path.insert(path.to_string(), status.to_string());
            }
        }
    }
    for f in &mut files {
        if let Some(st) = status_by_path.get(&f.path) {
            f.status = st.clone();
        }
    }
    let insertions = files.iter().map(|f| f.additions).sum();
    let deletions = files.iter().map(|f| f.deletions).sum();

    let mut patch = String::new();
    let mut patch_truncated = false;
    if let Some(raw) = git(
        &project.path,
        &[
            "show",
            "--format=",
            "--patch",
            "--no-color",
            "--unified=1",
            "--no-renames",
            hash,
        ],
    ) {
        let total = raw.chars().count();
        patch_truncated = total > 120_000;
        patch = raw.chars().take(120_000).collect();
    }

    Some(CommitDetail {
        hash: full,
        short_hash,
        subject,
        body,
        author,
        email,
        at: sec * 1000,
        refs,
        files,
        insertions,
        deletions,
        patch,
        patch_truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_repo_is_not_an_error() {
        let p = DevProject {
            name: "nope".into(),
            path: PathBuf::from("Z:\\definitely-not-here"),
        };
        let s = stat(&p);
        assert!(!s.is_repo);
        assert_eq!(s.commits_total, 0);
    }

    #[test]
    fn window_is_continuous() {
        let (_, days) = all();
        if days.is_empty() {
            return;
        }
        assert_eq!(days.len() as i64, WINDOW_DAYS);
        let mut prev = NaiveDate::parse_from_str(&days[0].0, "%Y-%m-%d").unwrap();
        for (d, _) in days.iter().skip(1) {
            let cur = NaiveDate::parse_from_str(d, "%Y-%m-%d").unwrap();
            assert_eq!((cur - prev).num_days(), 1);
            prev = cur;
        }
    }
}
