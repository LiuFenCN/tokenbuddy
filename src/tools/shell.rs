//! 命令执行工具。
//!
//! 这是全系统风险最高的一格：`bash`/`cmd` 能做的事没有上界。
//! 所以它被五条限制围着：
//!
//! 1. **风险等级直接写死成 `ExternalSideEffect`** —— 永远要人批，没有"这次算安全"的路径。
//! 2. **工作目录锁死在工作区**，不接受 `cwd` 参数。能让它换目录，
//!    沙箱就只约束了"文件工具"，管不住 `cd .. && rm -rf`。
//! 3. **强制超时 + 输出截断**。没有超时的话，一个 `ping -t` 就能把整条任务链挂死，
//!    而挂死比报错更难被发现。
//! 4. **进程级沙箱**（Windows 作业对象）：内存/进程数上限，超时或服务退出时
//!    **整棵进程树**一起回收。这一条是后补的 —— 原来的 `kill_on_drop` 只能杀直接子进程，
//!    而 `cmd /C start x`、`npm run`、`make` 真正的活在孙进程里，
//!    于是"已终止"之后磁盘还在被写、端口还被占着。
//! 5. **执行前整盘快照**：命令能改什么无从预知，所以在执行前把工作区（限额内）
//!    拍成底片，执行完逐字节 diff，只留下真正变过的文件的"改前内容"。
//!    事后扫描拿不到改前内容，所以底片必须在执行前拍；超时路径也要收尾，
//!    因为被杀掉的命令往往已经写了一半。
//!
//! 边界必须说清楚：**这减少的是事故半径，不是权限范围**。命令仍以当前用户身份运行，
//! 仍能写工作区之外的地方。要真隔离得用容器/独立用户，那是另一个量级的事 ——
//! 所以审批闸门一点没松。
//!
//! 审批弹窗里会展示**完整命令行**。这不是为了好看：一个看不到要执行什么就点批准的
//! 审批，等于没有审批。

use std::process::Stdio;
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::Value;

use super::{object_schema, str_arg, Tool, ToolContext, ToolOutcome};
use crate::domain::entity::RiskLevel;

/// 超时。可以用 `HARNESS_SHELL_TIMEOUT_SECS` 调大（构建类的命令确实要更久）。
fn timeout_secs() -> u64 {
    std::env::var("HARNESS_SHELL_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30)
}

/// 输出上限。命令的输出经常是几十兆（比如 `ls -R`），全塞给模型
/// 既读不完也读不懂，还会把上下文顶掉。
const MAX_OUTPUT_CHARS: usize = 8_000;

pub struct ShellTool {
    timeout: Duration,
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::new()
    }
}

impl ShellTool {
    pub fn new() -> Self {
        ShellTool {
            timeout: Duration::from_secs(timeout_secs()),
        }
    }

    /// 只给测试用：把超时压短，好让"超时杀整棵树"这件事能被自动验证。
    /// 不给模型开这个口子 —— 能自己延长超时的工具，等于没有超时。
    pub fn with_timeout_secs(secs: u64) -> Self {
        ShellTool {
            timeout: Duration::from_secs(secs),
        }
    }
}

impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell.exec"
    }

    fn description(&self) -> &str {
        "在工作区目录下执行一条 shell 命令并返回输出（stdout 与 stderr 合并）。这是高风险操作，每次都需要用户批准。超时 30 秒。"
    }

    fn parameters(&self) -> Value {
        object_schema(
            &[(
                "command",
                "string",
                "要执行的完整命令行。工作目录固定为工作区根目录，不要用 cd 切到外面",
            )],
            &["command"],
        )
    }

    fn risk(&self) -> RiskLevel {
        // 故意不根据"命令看起来危险不危险"来降级。
        // 只要开始做关键词判断，就一定会有人用 `r""m`、`$(echo rm)` 绕过去，
        // 而那种判断给人的安全感是假的。
        RiskLevel::ExternalSideEffect
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let Some(command) = str_arg(&args, "command") else {
                return ToolOutcome::err("缺少 `command` 参数。");
            };

            // 底片必须在**执行前**拍。命令能改哪些文件无从预知，
            // 所以只能整盘拍、执行完再 diff。事后扫描拿不到"改前内容"。
            //
            // 与 `fs.write` 的方向不同：写文件是我们自己发起的，快照失败就不写；
            // 这里用户已经批过这条命令了，快照失败照样执行，但**明确告知不可撤销**。
            // 悄悄跑完再假装能撤，比一开始就说明白糟糕得多。
            let snap = if std::env::var("HARNESS_SHELL_NO_SNAPSHOT").is_ok() {
                Err(crate::tools::sandbox::SandboxError::Invalid(
                    "HARNESS_SHELL_NO_SNAPSHOT=1（反证实验用）".into(),
                ))
            } else {
                cx.ws.shell_snapshot_before(
                    cx.emit.run_id().as_str(),
                    cx.emit.task_id().as_str(),
                    &format!("shell.exec:{}", truncate(&command, 80)),
                )
            };

            let mut outcome = self.execute(&command, cx).await;

            // 所有返回路径（成功 / 非 0 / 超时 / spawn 失败）都经过这里收尾。
            // 超时那条尤其重要：被杀掉的命令往往已经写了一半文件。
            match snap {
                Ok(before) => match cx.ws.shell_snapshot_after(before) {
                    Ok(Some(m)) => {
                        let n = m.files.len();
                        let revertible = m.revertible;
                        let _ = cx.emit.workspace_snapshot(&m);
                        if revertible {
                            outcome.content.push_str(&format!(
                                "\n[快照] 命令改动了 {n} 个文件，已存下改前内容，可用「撤销本轮写盘」还原。\
                                 \n         注意：只覆盖工作区内的普通文件；命令在工作区外的改动、\
                                 新建的空目录、权限位变更都不在其中，撤销也碰不到。"
                            ));
                        } else {
                            outcome.content.push_str(
                                "\n[快照] ⚠️ 本次改动超出快照上限，无法撤销（详见工作区事件流）。",
                            );
                        }
                    }
                    // 什么都没改（比如 `ls`）：不留快照也不发事件。
                    // 一张"可撤销"的空卡片会让人下次无视真正的告警
                    Ok(None) => {}
                    Err(e) => outcome.content.push_str(&format!(
                        "\n[快照] ⚠️ 比对改动失败（{e}），本次改动可能撤不回来。"
                    )),
                },
                Err(e) => outcome.content.push_str(&format!(
                    "\n[快照] ⚠️ 执行前存档失败（{e}），本次命令的改动无法撤销。"
                )),
            }
            outcome
        })
    }
}

/// 命令行的展示截断：reason 里带一整条 `for` 循环会把事件流刷爆。
fn truncate(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

impl ShellTool {
    /// 真正跑命令。抽出来是为了让 `call` 能在**所有**返回路径之后统一收快照 ——
    /// 超时、spawn 失败、非 0 退出码都可能已经改过文件。
    async fn execute(&self, command: &str, cx: &ToolContext) -> ToolOutcome {
        let (program, flag) = if cfg!(windows) {
            ("cmd", "/C")
        } else {
            ("sh", "-c")
        };

        let started = std::time::Instant::now();

        // 先建容器再 spawn：容器建不出来就不执行（fail closed）。
        // 反过来"容器没建成也照跑"等于把沙箱变成安慰剂 ——
        // 而且它会在某次真的需要回收进程树的那天才暴露。
        #[cfg(windows)]
        let job = if std::env::var("HARNESS_SHELL_NO_JOB").is_ok() {
            None
        } else {
            match super::win_job::JobGuard::new(super::win_job::Limits::default()) {
                Ok(j) => Some(j),
                Err(e) => {
                    return ToolOutcome::err(format!(
                        "无法创建进程沙箱（{e}）。为了不让命令逃出回收范围，这次没有执行。\
                             如确认要放弃沙箱，请让用户设置 HARNESS_SHELL_NO_JOB=1。"
                    ))
                }
            }
        };

        let mut cmd = tokio::process::Command::new(program);
        // 选了项目就从项目目录动手；解析失败/项目不存在时退回工作区根。
        // 路径仍走 Workspace::resolve，项目名带 `..` 或绝对路径进不来。
        let cwd = cx
            .project
            .as_deref()
            .and_then(|p| cx.ws.resolve(p).ok())
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| cx.ws.root().to_path_buf());
        cmd.arg(flag)
            .arg(&command)
            // 工作目录锁在工作区内：换项目也换不出沙箱边界
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // 超时取消 future 时靠它把子进程一并杀掉，不然会留一堆僵尸进程。
            // 注意这**只杀直接子进程**，孙进程靠上面那个作业对象收。
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            // CREATE_NO_WINDOW：每条命令都在桌面上弹一个 cmd 窗口，
            // 既抢焦点又会被 Windows Terminal 的 ConPTY 管道错误弄成"启动失败"。
            // 无窗口 + piped stdio 才是后台执行命令的正确形态。
            cmd.creation_flags(0x0800_0000);
        }

        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return ToolOutcome::err(format!("无法启动命令：{e}")),
        };

        // spawn 之后立刻入容器（竞争窗口见 win_job 模块头注释）
        #[cfg(windows)]
        if let Some(job) = &job {
            if let Err(e) = job.assign(&child) {
                // 入不了容器就别跑了：一条"跑起来了但收不回"的命令，
                // 比一条没跑的命令危险得多
                drop(child);
                return ToolOutcome::err(format!(
                    "命令已启动但无法放进进程沙箱（{e}），已立即中止。"
                ));
            }
        }

        let limit = self.timeout;
        let output = match tokio::time::timeout(limit, child.wait_with_output()).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => return ToolOutcome::err(format!("命令执行出错：{e}")),
            Err(_) => {
                // 整棵树一起终止，然后等一小会儿让文件句柄释放 ——
                // 紧接着的下一条命令如果有文件锁冲突，人会以为是"上次改坏了"
                #[cfg(windows)]
                if let Some(job) = &job {
                    job.terminate();
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
                return ToolOutcome::err(format!(
                    "命令超过 {} 秒仍未结束，已终止整棵进程树（含它自己再开的子进程）。\
                         如果是长任务，请改成一小步一小步地做，或者换一个更直接的检查方式。",
                    limit.as_secs()
                ));
            }
        };

        let elapsed = started.elapsed().as_millis();
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "被信号终止".into());

        let combined = format!("{stdout}{stderr}");
        let mut out = format!("$ {command}\n退出码 {code}（{elapsed}ms）\n");
        if combined.trim().is_empty() {
            out.push_str("（没有任何输出）\n");
            if code != "0" {
                out.push_str("退出码非 0 但无输出 —— 命令可能不存在，或者参数不对。");
            }
        } else {
            // 别用裸分隔线：小模型会把「--- 输出 ---」当成正文抄进文件。
            out.push_str("命令输出如下（终端输出，不是文件内容）：\n");
            let body: String = combined.chars().take(MAX_OUTPUT_CHARS).collect();
            out.push_str(&body);
            if combined.chars().count() > MAX_OUTPUT_CHARS {
                out.push_str(&format!(
                    "\n…（已截断，完整输出 {} 字符）",
                    combined.chars().count()
                ));
            }
        }

        // 非 0 退出码**不算工具失败**：grep 没找到、diff 有差异都会返回 1，
        // 那是有用的信息，不是错误。真正的错误是"运行不起来"。
        ToolOutcome::ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::EventBus;
    use crate::domain::entity::{AgentId, TaskId};
    use crate::domain::ids::RunId;
    use crate::store::{MemStore, SqliteStore};
    use crate::tools::{ToolRegistry, Workspace};
    use std::sync::Arc;

    struct Harness {
        bus: Arc<EventBus>,
        run: RunId,
        agent: AgentId,
        task: TaskId,
    }

    async fn run_in(reg: &ToolRegistry, h: &Harness, command: &str, approve: bool) -> ToolOutcome {
        run_in_with(reg, h, command, approve, None).await
    }

    async fn run_in_project(
        reg: &ToolRegistry,
        h: &Harness,
        command: &str,
        approve: bool,
        project: &str,
    ) -> ToolOutcome {
        run_in_with(reg, h, command, approve, Some(project)).await
    }

    async fn run_in_with(
        reg: &ToolRegistry,
        h: &Harness,
        command: &str,
        approve: bool,
        project: Option<&str>,
    ) -> ToolOutcome {
        use crate::domain::event::ApprovalDecision;
        use crate::runtime::{ApprovalBroker, ApprovalRequest};
        use futures::future::BoxFuture;

        struct Fixed(bool);
        impl ApprovalBroker for Fixed {
            fn by(&self) -> String {
                "test".into()
            }
            fn decide<'a>(&'a self, _r: ApprovalRequest) -> BoxFuture<'a, ApprovalDecision> {
                Box::pin(async move {
                    if self.0 {
                        ApprovalDecision::Approved
                    } else {
                        ApprovalDecision::Denied
                    }
                })
            }
        }

        let emit = crate::runtime::Emitter::new(
            h.bus.clone(),
            h.run.clone(),
            h.agent.clone(),
            h.task.clone(),
            Arc::new(Fixed(approve)),
        );
        let cx = ToolContext {
            ws: reg.workspace_arc(),
            emit,
            project: project.map(|p| p.to_string()),
            task_goal: None,
            cancel: crate::core::cancel::CancelToken::never(),
             session: None,
             plan: None,
             dept: String::new(),
            agent: String::new(),
        };
        let req = crate::core::llm::ToolCallReq {
            id: "c".into(),
            name: "shell.exec".into(),
            arguments: serde_json::json!({"command": command}).to_string(),
        };
        // 必须用 tokio runtime：tokio::process 需要一个 reactor，
        // `futures::executor::block_on` 没有，会报 "no reactor running"
        reg.execute(&req, &cx).await
    }

    fn setup() -> (ToolRegistry, Harness) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            "harness-sh-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let ws = Arc::new(Workspace::open(&base).unwrap());
        (
            ToolRegistry::default_set(ws),
            Harness {
                bus: Arc::new(EventBus::new(Box::new(MemStore::new()))),
                run: RunId::from_raw("r"),
                agent: AgentId::from_raw("a"),
                task: TaskId::from_raw("t"),
            },
        )
    }

    #[tokio::test]
    async fn denied_approval_means_the_command_never_runs() {
        // 这条最重要：拒绝之后不能"还是执行了但告诉用户被拒绝"
        let (reg, h) = setup();
        let out = run_in(&reg, &h, "echo SHOULD_NOT_APPEAR", false).await;
        assert!(!out.ok);
        assert!(
            !out.content.contains("SHOULD_NOT_APPEAR"),
            "命令被执行了：{}",
            out.content
        );
        assert!(out.content.contains("没有批准"));
    }

    #[tokio::test]
    async fn denied_command_persists_and_skips_next_prompt() {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            "harness-sh-deny-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let ws = Arc::new(Workspace::open(&base).unwrap());
        let reg = ToolRegistry::default_set(ws);
        let h = Harness {
            bus: Arc::new(EventBus::new(Box::new(SqliteStore::open_memory().unwrap()))),
            run: RunId::from_raw("r"),
            agent: AgentId::from_raw("a"),
            task: TaskId::from_raw("t"),
        };

        let first = run_in(&reg, &h, "echo PERSIST_DENY", false).await;
        assert!(!first.ok);

        let second = run_in(&reg, &h, "echo PERSIST_DENY", true).await;
        assert!(!second.ok, "持久化拒绝后不应再执行");
        assert!(
            second.content.contains("此前已被明确拒绝"),
            "第二次没有走持久化拒绝链路：{}",
            second.content
        );

        let rules = h
            .bus
            .with_store(|s| s.approval_rules())
            .unwrap_or_default();
        assert!(rules.iter().any(|r| r.action == "deny" && r.tool_name == "shell.exec"));

        std::fs::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn cwd_follows_the_selected_project_directory() {
        let (reg, h) = setup();
        let project = reg.workspace().resolve("proj").unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let cmd = if cfg!(windows) { "cd" } else { "pwd" };
        let out = run_in_project(&reg, &h, cmd, true, "proj").await;
        assert!(out.ok, "{}", out.content);
        assert!(
            out.content.contains("proj"),
            "选了项目却没在项目目录里跑：{}",
            out.content
        );
    }

    #[tokio::test]
    async fn approved_command_runs_inside_the_workspace() {
        let (reg, h) = setup();
        let out = run_in(&reg, &h, "echo hello-harness", true).await;
        assert!(out.ok);
        assert!(out.content.contains("hello-harness"), "{}", out.content);
    }

    #[tokio::test]
    async fn cwd_is_the_workspace_root_not_the_process_cwd() {
        // 沙箱要真的生效，工作目录就不能跟着启动目录走
        let (reg, h) = setup();
        let cmd = if cfg!(windows) { "cd" } else { "pwd" };
        let out = run_in(&reg, &h, cmd, true).await;

        // 只比目录名（唯一），不比全路径。
        // Windows 的 canonicalize 会给 `\\?\` 前缀，而 `cd` 的输出没有 ——
        // 直接比全路径会永远失败，然后让人误以为"沙箱没生效"。
        // 断言真正要证的是「cwd == 工作区」，不是「字符串相等」。
        let name = reg
            .workspace()
            .root()
            .file_name()
            .expect("工作区应有个目录名")
            .to_string_lossy()
            .to_string();
        assert!(
            out.content.contains(&name),
            "工作目录不是工作区（期望包含 {name}）：{}",
            out.content
        );
    }

    #[tokio::test]
    async fn nonzero_exit_code_is_information_not_failure() {
        // grep 没找到会返回 1，这不该被当成"工具坏了"
        let (reg, h) = setup();
        let cmd = if cfg!(windows) { "exit 3" } else { "exit 3" };
        let out = run_in(&reg, &h, cmd, true).await;
        assert!(out.ok, "非 0 退出码不该判工具失败：{}", out.content);
        assert!(out.content.contains("退出码 3"));
    }

    /// 用自定义超时的注册表（只装 shell 一个工具）
    fn setup_with_timeout(secs: u64) -> (ToolRegistry, Harness, std::path::PathBuf) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            "harness-sh-to-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let ws = Arc::new(Workspace::open(&base).unwrap());
        let mut reg = ToolRegistry::new(ws);
        reg.register(Arc::new(ShellTool::with_timeout_secs(secs)));
        (
            reg,
            Harness {
                bus: Arc::new(EventBus::new(Box::new(MemStore::new()))),
                run: RunId::from_raw("r"),
                agent: AgentId::from_raw("a"),
                task: TaskId::from_raw("t"),
            },
            base,
        )
    }

    /* ---------- 整盘快照：命令改的盘也要撤得回来 ---------- */

    /// 这一组守的是 #24 的全部理由。上一版 `shell.exec` 的改动只能报 `skipped`，
    /// 用户点「撤销本轮写盘」时，命令改坏的文件纹丝不动。
    #[tokio::test]
    async fn command_changes_are_really_rolled_back() {
        let (reg, h) = setup();
        let root = reg.workspace().root().to_path_buf();
        std::fs::write(root.join("a.md"), "原始").unwrap();

        let cmd = if cfg!(windows) {
            "echo CHANGED> a.md & echo NEW> b.txt"
        } else {
            "printf CHANGED > a.md; printf NEW > b.txt"
        };
        let out = run_in(&reg, &h, cmd, true).await;
        assert!(out.ok, "命令本身该成功：{}", out.content);
        assert!(
            out.content.contains("[快照]"),
            "输出里没说明存档情况：{}",
            out.content
        );

        // 真的改了盘，不是"看起来改了"
        assert!(std::fs::read_to_string(root.join("a.md"))
            .unwrap()
            .contains("CHANGED"));
        assert!(root.join("b.txt").exists(), "新建文件没落地");

        let events = h.bus.events_of(&h.run).unwrap();
        let snap = events
            .iter()
            .find(|e| e.kind() == "workspace.snapshot")
            .expect("没发 workspace.snapshot 事件");
        assert!(
            format!("{:?}", snap.body).contains("revertible: true"),
            "快照被标成不可撤销：{:?}",
            snap.body
        );

        let rep = reg.workspace().rollback_run(h.run.as_str()).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("a.md")).unwrap(),
            "原始",
            "命令改的内容没被还原"
        );
        assert!(!root.join("b.txt").exists(), "命令新建的文件没被删掉");
        assert_eq!(rep.restored.len(), 1, "改坏的该还原：{rep:?}");
        assert_eq!(rep.dropped, vec!["b.txt".to_string()]);
        assert!(rep.skipped.is_empty(), "不该有撤不回的：{rep:?}");
    }

    #[tokio::test]
    async fn readonly_command_does_not_create_a_snapshot() {
        let (reg, h) = setup();
        let out = run_in(&reg, &h, "echo just-looking", true).await;
        assert!(out.ok, "{}", out.content);
        assert!(
            !out.content.contains("[快照] 命令改动了"),
            "只读命令不该报存档：{}",
            out.content
        );
        let events = h.bus.events_of(&h.run).unwrap();
        assert!(
            !events.iter().any(|e| e.kind() == "workspace.snapshot"),
            "只读命令发了一张空的可撤销卡片"
        );
        assert!(reg.workspace().snapshots_of(h.run.as_str()).is_empty());
    }

    #[tokio::test]
    async fn over_limit_runs_the_command_but_says_it_cannot_be_undone() {
        // 不设环境变量（进程全局，会踩到并行测试）：直接造 205 个文件触发默认上限
        let (reg, h) = setup();
        let root = reg.workspace().root().to_path_buf();
        for i in 0..205 {
            std::fs::write(root.join(format!("f{i}.txt")), "x").unwrap();
        }
        let out = run_in(&reg, &h, "echo TOUCHED> marker.txt", true).await;
        assert!(out.ok, "超限不该阻止用户批准的命令执行：{}", out.content);
        assert!(
            out.content.contains("无法撤销"),
            "没告诉用户这次撤不回来：{}",
            out.content
        );
        assert!(root.join("marker.txt").exists(), "命令没真的执行");

        let rep = reg.workspace().rollback_run(h.run.as_str()).unwrap();
        assert!(rep.restored.is_empty(), "超限快照不许假装还原任何东西");
        assert_eq!(rep.skipped.len(), 1, "要如实报一条：{rep:?}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn timeout_still_snapshots_the_partial_write() {
        // 被杀掉的命令往往已经写了一半。快照收尾必须在**所有**返回路径上跑，
        // 只放在正常出口等于把最容易改坏盘的那种情况漏掉。
        let (reg, h, dir) = setup_with_timeout(1);
        std::fs::write(dir.join("a.md"), "原始").unwrap();
        let out = run_in(
            &reg,
            &h,
            // 测试机的 PATH 可能没有 System32（CI 沙箱里就是这样），
            // 用 ping 会让这条超时用例在环境问题下误报；python 在 PATH 里。
            "echo PARTIAL> a.md & python -m http.server 0",
            true,
        )
        .await;
        assert!(!out.ok, "这条本该超时：{}", out.content);
        assert!(
            out.content.contains("[快照]"),
            "超时路径漏了快照：{}",
            out.content
        );
        assert!(std::fs::read_to_string(dir.join("a.md"))
            .unwrap()
            .contains("PARTIAL"));

        let rep = reg.workspace().rollback_run(h.run.as_str()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("a.md")).unwrap(),
            "原始",
            "超时命令的半成品没被还原"
        );
        assert_eq!(rep.restored.len(), 1, "{rep:?}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn timeout_kills_the_grandchildren_too() {
        // 本次改动的全部理由：超时必须连**它自己再开的进程**一起停。
        // 验证方式不看进程列表（会被别的 ping 干扰），只看行为：
        // 一个后台孙进程每秒往 beat.txt 追加一行，超时之后这个文件必须停止增长。
        let (reg, h, dir) = setup_with_timeout(2);

        // 批处理用文件而不是内联命令：`cmd /C "start /B cmd /C "..."` 的引号
        // 会被外层吃掉一层，写出来的循环是断的 —— 而它失败得毫无提示（start 报个错就完了）
        std::fs::write(
            dir.join("loop.cmd"),
            "@echo off\r\n:again\r\necho tick>>beat.txt\r\nping -n 2 127.0.0.1 > nul\r\ngoto again\r\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("beat.cmd"),
            "@echo off\r\nstart /B cmd /C loop.cmd\r\nping -n 60 127.0.0.1 > nul\r\n",
        )
        .unwrap();

        let out = run_in(&reg, &h, "beat.cmd", true).await;
        assert!(!out.ok, "这条命令本该超时：{}", out.content);
        assert!(out.content.contains("终止"), "{}", out.content);

        let beat = dir.join("beat.txt");
        // 等它有机会再写一轮，然后取两次样本比较
        tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
        let a = std::fs::metadata(&beat).map(|m| m.len()).unwrap_or(0);
        tokio::time::sleep(std::time::Duration::from_millis(2_500)).await;
        let b = std::fs::metadata(&beat).map(|m| m.len()).unwrap_or(0);

        assert!(
            a > 0,
            "孙进程根本没跑起来，这个用例什么都没验证到（beat 文件为空）。命令输出：{}",
            out.content
        );
        assert_eq!(
            a, b,
            "超时之后孙进程还在写（{a} → {b}）—— kill_on_drop 只杀了直接子进程，作业对象没生效"
        );
    }
}

