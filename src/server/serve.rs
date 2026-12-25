//! HTTP + WebSocket 服务。
//!
//! 职责边界很清楚：**它不产生任何业务事件**，只是把总线上的事件接到网上，
//! 把网上的命令接回编排层。所以换传输（WebSocket → SSE / IPC / Tauri command）
//! 只需要改这个文件，编排层一行不动。
//!
//! 端点：
//!   GET  /ws                        实时事件流（JSON，一条一行）；也是审批回传通道
//!   POST /api/run                   提交一句话，异步启动一次任务链（顺带建会话）
//!   GET  /api/replay/:run_id        回放某个 run 的全部事件（刷新页面用）
//!   GET  /api/latest                最近一次 run 的 id、所属会话与事件
//!   GET  /api/health                存活检查（含当前引擎与模型名）
//!   GET  /api/model/health          **真去敲一次**当前生效的模型端点
//!   POST /api/model/probe           用请求体里的端点配置敲一次（设置页的"测试连接"）
//!   POST /api/rollback              把某个 run 的写盘撤回
//!   GET  /api/snapshots/:run_id     某个 run 留下了哪些快照
//!   GET  /api/sessions              会话列表（最近 30 个）
//!   POST /api/sessions              新建空会话
//!   GET  /api/sessions/:id          会话详情（轮次 + run 列表）
//!   POST /api/sessions/:id/messages 在已有会话里接着说一句
//!   POST /api/sessions/:id/branch   从某一轮之后另开一条会话线（不复制历史）
//!   POST /api/clarify              回答主助理的追问
//!   POST /api/cancel               叫停当前这一轮（协作式，见 core::cancel）
//!   GET  /api/deliverables/:run_id  读这一轮落盘的交付文档（只读，按 ID 取）
//!   GET  /api/lessons              最近的 L1 经验（旧 → 新，调试/展示用）
//!   GET  /api/memories              看它知道什么（?q= 走全文检索）
//!   POST /api/memories/export      事实+偏好投影到 vault 的 MEMORY.md
//!   POST /api/sessions/:id/archive 会话收尾 → vault 归档包（人读版）
//!   POST /api/sessions/:id/restore 还原已归档的会话，继续对话（归档文件保留）
//!   POST /api/skills/export|import 技能正文导出到 vault / 改完导回
//!   GET  /api/lessons/recalls      召回日志（得分、注入、adopted 三态）
//!
//! 两套引擎，靠环境变量切换，**同一个二进制**：
//!   默认               → llm（真拆解 + 真执行 + 真打分，本地 LM Studio，免配置）
//!   HARNESS_ENGINE=mock → mock（写死的拆解 + 脚本执行器，离线可跑，测试/演示显式 opt-in）
//!
//! 为什么演示要显式选择而不是"没配模型就自动退回演示"：
//! 探测失败≠调用失败（模型可能正在加载），自动降级会让"没配好模型"和"在用演示"
//! 被混为一谈 —— 而搞不清当前处于哪种模式是排障时最贵的一种成本。

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Multipart, Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use futures::{sink::SinkExt, stream::StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast;
use tower_http::set_header::SetResponseHeaderLayer;

use chrono::{Datelike, Local, TimeZone, Timelike};
use harness::bus::EventBus;
use harness::core::cancel::{self, CancelHandle};
use harness::core::capabilities::{self, CapabilityRoute};
use harness::core::lessons::SkillCandidate;
use harness::core::llm::{
    extract_json, ChatBackend, ChatMessage, ChatRequest, LlmClient, LlmConfig, WindowInfo,
    DEFAULT_MODEL,
};
use harness::core::llm_planner::{AgentBrief, LlmPlanner};
use harness::core::llm_review::LlmSoftReviewer;
use harness::core::memory::{self, FactCell};
use futures::future::BoxFuture;
use std::collections::VecDeque;
use harness::core::orchestrator::{Orchestrator, RunTurn};
use harness::core::planner::{MockPlanner, Planner, PriorTurn};
use harness::core::review::{MockSoftReviewer, SoftReviewer};
use harness::core::team::{self, AgentSpec, DeptSpec, MainSpec, TeamCell, TeamConfig, TOOL_CATALOG};
use harness::core::vault;
use harness::domain::entity::{AgentId, RiskLevel};
use harness::domain::event::ApprovalDecision;
use harness::runtime::{
    ApprovalBroker, ApprovalRequest, AssumeBroker, AutoApproveBroker, ClarifyBroker, LlmRuntime,
    MockRuntime, Profile, UiApprovalBroker, UiClarifyBroker,
};
use harness::store::{ApprovalRuleRow, CronFiringRow, CronRow, RecallLogEntry, SqliteStore, Store};
use harness::tools::deliverables::{valid_read_key, valid_run_id, WorkspaceDeliverables};

const DB_PATH: &str = "data/harness.db";

/// 事件库路径。`HARNESS_DB` 让端到端脚本能各用各的库 ——
/// 否则几条脚本串着跑时，A 脚本写进去的会话和经验会混进 B 脚本的上下文里，
/// 于是"第一轮没有历史"这类差分断言会随机失败，而且失败得毫无规律。
fn db_path() -> String {
    std::env::var("HARNESS_DB")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DB_PATH.to_string())
}
const ADDR: &str = "127.0.0.1:7717";
const PERSONA_PATH: &str = "data/persona.json";

/// 实际监听到的地址。`HARNESS_ADDR` 或系统保留端口会让它不等于默认 ADDR。
/// 桌面壳据此把 WebView2 指到真端口，不能让窗口还去连 7717。
static BOUND_ADDR: std::sync::OnceLock<SocketAddr> = std::sync::OnceLock::new();

/// 服务已经绑定的地址；供同进程的桌面壳和内部自调用读取。
pub fn bound_addr() -> Option<SocketAddr> {
    BOUND_ADDR.get().copied()
}

/// WSAEACCES(10013)：端口被系统保留或防火墙策略拦住，重试没有意义。
/// 同时认 ErrorKind 和原始错误码，避免不同 Rust/tokio 版本映射不一致。
fn forbidden_port(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(10013)
}

/// 原生窗口句柄。桌面壳建好窗外后写进来，前端标题栏按钮通过 HTTP 调它。
/// 用 AtomicIsize 而不是 Arc<Window>：Window 不保证 Send，跨线程只传句柄最稳。
#[cfg(windows)]
static HOST_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

#[cfg(windows)]
pub fn set_host_hwnd(hwnd: isize) {
    HOST_HWND.store(hwnd, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(windows)]
fn host_hwnd() -> Option<windows_sys::Win32::Foundation::HWND> {
    let h = HOST_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if h == 0 {
        None
    } else {
        Some(h as windows_sys::Win32::Foundation::HWND)
    }
}

/// 助手档案路径。`HARNESS_PERSONA` 让验证脚本各用各的档案 ——
/// 否则跑一次 e2e 就把人真实的姓名/称呼/记忆改掉了。
fn persona_path() -> String {
    std::env::var("HARNESS_PERSONA")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| PERSONA_PATH.to_string())
}

/// 睡眠整理的状态文件路径。和 `settings.json` 分开：睡眠有自己的开关与
/// 上次复盘时间，混进模型设置会让"换模型"顺手改掉复盘节奏。
const SLEEP_PATH: &str = "data/sleep.json";

/// 睡眠整理的状态：配置 + 上次复盘记录。
///
/// 用 `Arc<Mutex<..>>` 而不是每次读文件：后台调度每分钟看一次，
/// 读写磁盘太吵；但每次改动都会立刻落盘，进程被杀也不丢。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SleepState {
    config: harness::core::sleep::SleepConfig,
    /// 上次真正整理完的时刻
    last_at: i64,
    /// `2026-11-25`
    last_day: String,
    /// 那次写出来的日记（相对工作区的路径）
    last_diary: String,
    last_facts: usize,
    last_lessons: usize,
    /// 上次失败的原因（成功时清空）
    last_error: Option<String>,
}

#[derive(Clone)]
struct SleepCell {
    inner: Arc<Mutex<SleepState>>,
    running: Arc<std::sync::atomic::AtomicBool>,
}

impl SleepCell {
    fn load() -> Self {
        let state = std::fs::read_to_string(SLEEP_PATH)
            .ok()
            .and_then(|s| serde_json::from_str::<SleepState>(&s).ok())
            .unwrap_or_default();
        SleepCell {
            inner: Arc::new(Mutex::new(state)),
            running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn snapshot(&self) -> SleepState {
        self.inner.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn save(&self) {
        let state = self.snapshot();
        if let Some(dir) = std::path::Path::new(SLEEP_PATH).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match serde_json::to_string_pretty(&state) {
            Ok(text) => {
                if let Err(e) = std::fs::write(SLEEP_PATH, text) {
                    tracing::warn!("睡眠状态写入失败：{e}");
                }
            }
            Err(e) => tracing::warn!("睡眠状态序列化失败：{e}"),
        }
    }

    fn update<F: FnOnce(&mut SleepState)>(&self, f: F) {
        if let Ok(mut s) = self.inner.lock() {
            f(&mut s);
        }
        self.save();
    }

    fn is_running(&self) -> bool {
        self.running.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 抢占"正在睡"的标记；已经在睡就返回 false。
    fn try_start(&self) -> bool {
        !self
            .running
            .swap(true, std::sync::atomic::Ordering::SeqCst)
    }

    fn finish(&self) {
        self.running
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct AppState {
    bus: Arc<EventBus>,
    /// 当前装配好的团队（拆解器 + 每位执行器 + 各自的工具表）。
    ///
    /// 是一层 `RwLock<Arc<..>>` 而不是直接一个 Arc：改岗位分工时要**整份换掉**。
    /// 正在跑的那一轮手里还拿着旧的 Arc，会按旧分工跑完 —— 不会跑到一半换将；
    /// 下一轮从槽里取，拿到的就是新的。
    orch: Arc<RwLock<Arc<Orchestrator>>>,
    /// 岗位表（有哪几位、各管什么、配什么工具）。接口读写这一份。
    team: Arc<TeamCell>,
    /// 重建团队需要的材料。装配只有一处实现（[`TeamParts::build`]），
    /// 启动与保存岗位表走同一条路 —— 否则两处装配迟早会漂移。
    team_parts: Arc<TeamParts>,
    tx: broadcast::Sender<String>,
    run_lock: Arc<tokio::sync::Mutex<()>>,
    /// 当前这一轮的停止开关。`run_lock` 保证同时只有一轮，所以一个槽就够。
    /// 用 std Mutex：这里只在"放进去 / 取出来 / 清空"时持锁，永远不跨 await。
    cancel_slot: Arc<Mutex<Option<CancelHandle>>>,
    /// 审批回传通道。mock + auto 模式下没人会用到它，但留着能让 UI 看到
    /// "有一张单在等"这件事本身 —— 这比"界面上什么都没有"诚实
    broker: Arc<UiApprovalBroker>,
    /// 当前审批档位（ui / auto / steward），与 `TeamParts` 共用同一份。
    mode: Arc<Mutex<String>>,
    /// 追问回传通道。和审批分开是刻意的：一个要"点一下"，一个要"打一段话"，
    /// 合成一个通道后前端就没法判断该渲染按钮还是输入框。
    clarifier: Arc<UiClarifyBroker>,
    /// 工具工作区。回滚接口要按它找回快照 —— 没有工作区就没有"可撤"这回事
    ws: Option<Arc<harness::tools::Workspace>>,
    /// 交付文档的读写出口。与 `ws` 同源，分开存是为了让只读接口不必现场拼路径
    deliverables: Option<Arc<WorkspaceDeliverables>>,
    engine: &'static str,
    model: Option<String>,
    /// 当前生效的模型客户端（mock 引擎时为 None）。
    /// 存**客户端**而不是配置的拷贝：设置一保存就 `set_config` 换掉里面的配置，
    /// 下一次请求立刻走新端点 —— 这样「设置自动保存」才是真的自动生效，
    /// 而不是"存了但要重启"。
    llm: Option<Arc<harness::core::llm::LlmClient>>,
    /// 助手档案。拆解器/执行器共用这一份，改完立刻影响下一轮；
    /// HTTP 侧也读写它（首启向导、设置面板、每轮结束的自动记忆）。
    persona: Arc<harness::core::persona::PersonaCell>,
    /// 长期事实（环境与项目）。与档案同构的热更新单元格 ——
    /// 写完立刻对下一轮生效，不用重启。
    facts: Arc<harness::core::memory::FactCell>,
    /// 睡眠整理：空闲复盘今天、写日记、固化事实与经验。
    sleep: SleepCell,
    /// 排队等下一轮的任务。运行中再提交不报错，按提交顺序跑。
    /// 用 std Mutex：只在入队/出队时持锁，从不跨 await。
    queue: Arc<Mutex<VecDeque<QueuedRun>>>,
    /// 端点对函数调用的支持情况（缓存的探测结果）。
    ///
    /// 缓存在这里而不是每次现问：`/health` 会被前端高频轮询，而这是要发
    /// HTTP 的。启动、热切换、手动点「测端点」时各刷一次就够。
    tools_support: Arc<Mutex<Option<harness::core::llm::ToolSupport>>>,
}

/// 一条排队中的提交。会话在入队时就建好 —— 前端拿到 id 才能订阅这一轮的流水。
#[derive(Clone, Debug)]
struct QueuedRun {
    input: String,
    session_id: String,
    queued_at: i64,
}

/// 队列上限。再多就该让用户自己决定先跑哪个，而不是无限堆着。
const QUEUE_MAX: usize = 5;

impl AppState {
    /// 当前真正在用的模型（设置热切换后立刻反映出来，不会报旧名字）
    fn live_model(&self) -> Option<String> {
        self.llm
            .as_ref()
            .map(|c| c.config().describe())
            .or_else(|| self.model.clone())
    }

    /// 取本轮要用的那份装配。取不到锁时退回一个"什么都不会"的编排器没有意义，
    /// 所以这里用 expect：这把锁只在整份替换时被写，持有时间以微秒计。
    fn orch(&self) -> Arc<Orchestrator> {
        self.orch.read().expect("团队锁坏了").clone()
    }

    /// 按当前岗位表重新装配一次。保存岗位表后调用，**下一轮**即新分工。
    fn rebuild_team(&self, cfg: &TeamConfig) {
        let orch = self.team_parts.build(cfg);
        *self.orch.write().expect("团队锁坏了") = orch;
    }

    /// 本轮专用装配：拿当前岗位表做一份**一次性**裁剪，不写回 `team.json`。
    ///
    /// 这一步是"按会话需求选工具"的落点：问候零工具、天气只发 weather.today、
    /// 文件活才发 fs.*、需要跑命令才发 shell.exec；对应岗位也只在命中时启用。
    /// 装配成本很低（只是建 runtime + 工具表），每轮重来一次比把全套工具一直
    /// 塞在 prompt 里便宜得多。
    fn orch_for(&self, caps: &CapabilityRoute) -> Arc<Orchestrator> {
        self.orch_for_with(caps, None)
    }

    /// 同 `orch_for`，但允许本轮用一份临时模型客户端（会话级模型档位）。
    fn orch_for_with(
        &self,
        caps: &CapabilityRoute,
        override_client: Option<Arc<LlmClient>>,
    ) -> Arc<Orchestrator> {
        let mut cfg = self.team.snapshot();
        for a in cfg.agents.iter_mut() {
            if a.id == "main" {
                a.tools = caps.tools.clone();
                a.enabled = true;
            } else {
                a.enabled = caps.roles.iter().any(|r| r == &a.id);
            }
        }
        // 没有任何岗位命中时，至少主助理在；`tidy` 也会兜底。
        cfg.tidy();
        tracing::info!(
            "本轮能力裁剪：工具 [{}]，岗位 [{}]，命中 [{}]",
            caps.tools.join("、"),
            caps.roles.join("、"),
            caps.matched.join("、")
        );
        self.team_parts.build_with_client(&cfg, override_client)
    }
}

/// 装配团队需要的全部材料。
///
/// 为什么要单独拎出来：装配这件事以前在 `main()` 里写了一遍，而"改完分工要生效"
/// 意味着它得能被**再执行一次**。复制一遍到保存接口里必然漂移（一边加了 persona
/// 注入、另一边忘了），所以只留一份实现，启动和保存都调它。
struct TeamParts {
    bus: Arc<EventBus>,
    reviewer: Arc<dyn SoftReviewer>,
    approval: Arc<dyn ApprovalBroker>,
    clarifier: Arc<dyn ClarifyBroker>,
    /// 执行器专用的追问通道（可被 `HARNESS_CLARIFY=off` 换成 AssumeBroker）
    exec_clarifier: Arc<dyn ClarifyBroker>,
    deliverables: Option<Arc<WorkspaceDeliverables>>,
    workspace: Option<Arc<harness::tools::Workspace>>,
    client: Option<Arc<LlmClient>>,
    persona: Arc<harness::core::persona::PersonaCell>,
    facts: Arc<harness::core::memory::FactCell>,
    mock_delay: u64,
    tools_on: bool,
    /// `HARNESS_TOOLS=all`：逃生口，每位都拿全套（端到端脚本靠它验 shell 回滚）
    tools_wide: bool,
    /// 当前审批档位（ui / auto / steward）。保存设置后这里被改写，
    /// 下一次装配与下一次审批立刻按新档位走 —— 不用重启。
    mode: Arc<Mutex<String>>,
}

/// 全套工具名（`HARNESS_TOOLS=all` 用）。从工具目录生成，不再手抄一份 ——
/// 手抄那份迟早会和 `ToolRegistry::default_set()` 对不上。
/// 审批通道的"换挡器"：档位是热切换的，broker 却是在装配时钉死的。
/// 所以这里不钉死具体实现，只在每次审批时看一眼当前档位（ui 走人工，
/// auto / steward 直接放行）。这样用户在底栏改档位，下一轮就生效。
struct SwitchBroker {
    mode: Arc<Mutex<String>>,
    ui: Arc<dyn ApprovalBroker>,
    auto: Arc<dyn ApprovalBroker>,
}

impl ApprovalBroker for SwitchBroker {
    fn by(&self) -> String {
        let auto = self.mode.lock().map(|m| m.as_str() != "ui").unwrap_or(false);
        if auto {
            self.auto.by()
        } else {
            self.ui.by()
        }
    }

    fn decide<'a>(&'a self, req: ApprovalRequest) -> BoxFuture<'a, ApprovalDecision> {
        let auto = self.mode.lock().map(|m| m.as_str() != "ui").unwrap_or(false);
        let target = if auto { self.auto.clone() } else { self.ui.clone() };
        Box::pin(async move { target.decide(req).await })
    }
}

fn all_tool_names() -> Vec<&'static str> {
    TOOL_CATALOG.iter().map(|t| t.name).collect()
}

impl TeamParts {
    /// 现在是不是托管档位。每次装配都重新读，设置一存就生效。
    fn steward_now(&self) -> bool {
        self.mode
            .lock()
            .map(|m| m.as_str() == "steward")
            .unwrap_or(false)
    }

    /// 按岗位表装配出可用的编排器。**唯一**的装配实现。
    fn build(&self, cfg: &TeamConfig) -> Arc<Orchestrator> {
        self.build_with_client(cfg, None)
    }

    /// 同 `build`，但允许本轮临时换一份模型客户端（会话级模型档位）。
    /// 只影响这一次装配：不改全局配置、不改其它会话；历史上下文由调用方照常带入。
    fn build_with_client(
        &self,
        cfg: &TeamConfig,
        override_client: Option<Arc<LlmClient>>,
    ) -> Arc<Orchestrator> {
        let client_opt: Option<Arc<LlmClient>> = override_client.or_else(|| self.client.clone());
        let agents = cfg.to_agents();
        let wide = all_tool_names();

        // 账号 → 岗位：绑定在这个 Agent 上的人，连同他的习惯一起带进执行器。
        // 托管模式下执行器照这套习惯决策；没绑人的岗位保持原样。
        let bound: std::collections::HashMap<String, (String, String)> = self
            .bus
            .with_store(|s| s.accounts())
            .unwrap_or_else(|_| Vec::new())
            .into_iter()
            .filter(|a| !a.agent_id.trim().is_empty())
            .map(|a| {
                (
                    a.agent_id.trim().to_string(),
                    (a.name.trim().to_string(), a.habits.trim().to_string()),
                )
            })
            .collect();

        let (planner, runtimes): (
            Arc<dyn Planner>,
            Vec<(AgentId, Arc<dyn harness::runtime::AgentRuntime>)>,
        ) = match &client_opt {
            Some(client) => {
                let briefs: Vec<AgentBrief> = agents
                    .iter()
                    .map(|a| {
                        // 项目白名单跟着部门走：拆解器按它决定"这个项目该不该派给这个部门"
                        let mut b = AgentBrief::from(a);
                        b.projects = cfg.dept_scope(&a.dept).projects;
                        b
                    })
                    .collect();
                let mut planner = LlmPlanner::new(client.clone(), briefs);
                if self.tools_on {
                    planner = planner.with_capabilities(cfg.capability_brief_for(self.tools_wide));
                }
                planner = planner
                    .with_main_role(cfg.main.role.clone())
                    .with_persona(self.persona.clone())
                    .with_facts(self.facts.clone())
                    .with_steward(self.steward_now())
                    .with_learn_policy(cfg.main_memory());

                // 岗位 → 工具：按表发，不统一发全套。`tools_wide` 是逃生口。
                let runtimes = agents
                    .iter()
                    .zip(cfg.active())
                    .map(|(a, spec)| {
                        let mut rt = LlmRuntime::new(a, client.clone())
                            .with_persona(self.persona.clone())
                            .with_facts(self.facts.clone())
                            .with_authority(spec.authority())
                            .with_memory_policy(cfg.effective_memory(spec))
                            .with_dept(&spec.dept);
                        if let Some((person, habits)) = bound.get(a.id.as_str()) {
                            rt = rt.with_bound_person(person, habits);
                        }
                        if self.tools_on {
                            // 高风险工具执行前先过同一模型的独立预审。预审不注入
                            // 任何工具，也不共享主对话历史 —— 它只看任务与本次调用。
                            // 工具调用独立选模型：高风险工具预审走 `tool_model_profile`（若配置了且可用），
                    // 否则跟主模型。工具预审最吃"能不能一眼看出危险"，换更快/更稳的模型很值。
                    let reviewer_client = tool_model_client().unwrap_or_else(|| client.clone());
                            rt = rt.with_tool_reviewer(Arc::new(
                                harness::core::tool_review::LlmToolReviewer::new(reviewer_client),
                            ));
                            // 先落成 owned：`effective_tools` 返回临时 Vec，直接 `.iter()`
                            // 会借用临时值；部门权限正是在这一步被真正执行的。
                            let owned: Vec<String> = if self.tools_wide {
                                wide.iter().map(|s| s.to_string()).collect()
                            } else {
                                cfg.effective_tools(spec)
                            };
                            let names: Vec<&str> = owned.iter().map(|s| s.as_str()).collect();
                            let mut reg = harness::tools::ToolRegistry::scoped(
                                self.workspace.clone().expect("tools_on 必然有工作区"),
                                &names,
                            );
                            // MCP 工具不是静态目录里的名字：项目说启用哪台服务器，
                            // 这里才把它变成 `mcp.call.<server>` 入口。
                            reg.register_mcp_calls(&names);
                            // ask_user 不进岗位清单：它是"逃向人"的通道，不是岗位技能 ——
                            // 每个执行器都该有，但不该出现在"这个岗位会什么"里混淆边界。
                            reg.register(Arc::new(harness::tools::ask_user::AskUserTool::new(
                                self.exec_clarifier.clone(),
                            )));
                            tracing::info!("执行器 {} 拿到工具：{}", a.id, reg.names().join("、"));
                            rt = rt.with_tools(Arc::new(reg));
                        }
                        (
                            a.id.clone(),
                            Arc::new(rt) as Arc<dyn harness::runtime::AgentRuntime>,
                        )
                    })
                    .collect();
                (Arc::new(planner), runtimes)
            }
            None => {
                // mock 引擎按**位次**套四段写死的剧本（研究→对比→成稿→核对）。
                // 位次而不是名字：岗位表是用户可改的，写死名字会在改完分工后全落空。
                let planner: Arc<dyn Planner> = Arc::new(MockPlanner::new(
                    agents.iter().map(|a| a.id.clone()).collect(),
                ));
                let runtimes = agents
                    .iter()
                    .enumerate()
                    .map(|(i, a)| {
                        let profile = match i {
                            0 => Profile::Research,
                            1 => Profile::Scout,
                            2 => Profile::Write,
                            _ => Profile::Check,
                        };
                        (
                            a.id.clone(),
                            Arc::new(
                                MockRuntime::new(a.id.as_str(), profile)
                                    .with_delay(self.mock_delay),
                            )
                                as Arc<dyn harness::runtime::AgentRuntime>,
                        )
                    })
                    .collect();
                (planner, runtimes)
            }
        };

        // 一波里同时跑几个任务。Codex 的 `max_threads` 是同一个东西，
        // 但它的默认 6 是按强模型给的：我们免费档 6 个请求同时出去就是 429。
        let max_parallel = std::env::var("HARNESS_MAX_PARALLEL")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(3)
            .max(1);
        let steward = self.steward_now();
        // 托管档位不等人：拆解遇到缺信息时按最合理假设继续，而不是挂起一轮
        // 等人回答。普通档位保持原样（问一次比猜错便宜）。
        let clarifier: Arc<dyn ClarifyBroker> = if steward {
            Arc::new(AssumeBroker)
        } else {
            self.clarifier.clone()
        };
        let mut orch = Orchestrator::new(self.bus.clone(), planner, self.reviewer.clone())
            .with_broker(self.approval.clone())
            .with_clarifier(clarifier)
            .with_max_parallel(max_parallel);
        // 托管模式：返工预算从 3 提到 6。业界目标模式能"自己磨到过"，
        // 靠的不是无限循环，而是比普通模式多几轮"改了再验"。上限仍在，
        // 超过就升级给人 —— 这是不烧钱的硬闸门。
        if steward {
            orch = orch.with_max_attempts(6).with_steward(true);
        }
        // 拆解前侦察。`HARNESS_RECON=off` 用来做差分自证（关掉后行为与改造前一致）。
        // 只给真模型挂：MockPlanner 不读现场，挂了只会多一条没人看的状态事件，
        // 反而打乱 demo 的事件计数。
        let recon_on = std::env::var("HARNESS_RECON")
            .map(|v| {
                let v = v.trim().to_ascii_lowercase();
                !(v == "off" || v == "0" || v == "false")
            })
            .unwrap_or(true);
        if recon_on && self.tools_on && client_opt.is_some() {
            if let Some(ws) = &self.workspace {
                orch = orch.with_recon(Arc::new(harness::tools::recon::WorkspaceRecon::new(
                    ws.clone(),
                )));
            }
        }
        // 项目说明：工作区里的 `AGENTS.md`。不依赖模型、不依赖侦察开关 ——
        // 它只是一段静态约定，有工作区就挂，读不到就是空串。
        // `HARNESS_AGENTS_MD=off` 可关（差分自证用）。
        let notes_on = std::env::var("HARNESS_AGENTS_MD")
            .map(|v| {
                let v = v.trim().to_ascii_lowercase();
                !(v == "off" || v == "0" || v == "false")
            })
            .unwrap_or(true);
        if notes_on {
            if let Some(ws) = &self.workspace {
                let notes = Arc::new(harness::tools::notes::WorkspaceNotes::new(ws.clone()));
                // 自检：装配时读一次，日志里能看到"到底读到没有"。
                // 用户报"写了 AGENTS.md 却没生效"时，先看这一行，再看是不是没重启。
                tracing::info!(
                    "项目说明自检：{} 字（工作区 {}）",
                    harness::core::notes::ProjectNotes::block(notes.as_ref(), None)
                        .chars()
                        .count(),
                    ws.root_display()
                );
                orch = orch.with_project_notes(notes);
            }
        }
        // 计划板：让 Agent 用 `update_plan` 把步骤登记进会话待办。
        // 不依赖模型/工作区，永远挂上；没有会话时工具会自己说登记不了。
        orch = orch.with_plan_board(Arc::new(ServePlanBoard));
        // 意图级验收：每轮跑完多问一句"用户那句话被解决了吗"。
        // `HARNESS_INTENT=off` 可关（差分自证与省一次模型往返都用它）。
        let intent_on = std::env::var("HARNESS_INTENT")
            .map(|v| {
                let v = v.trim().to_ascii_lowercase();
                !(v == "off" || v == "0" || v == "false")
            })
            .unwrap_or(true);
        if intent_on {
            if let Some(client) = &client_opt {
                orch = orch.with_intent_reviewer(Arc::new(
                    harness::core::llm_intent::LlmIntentReviewer::new(client.clone()),
                ));
            }
        }
        for a in &agents {
            orch = orch.with_agent(a.clone());
        }
        for (id, rt) in runtimes {
            orch = orch.with_runtime(id, rt);
        }
        if let Some(d) = &self.deliverables {
            orch = orch.with_deliverables(d.clone());
        }
        // 事实层：plan 里带回来的 remember[] 要能落库并立刻对下一轮可见
        orch = orch.with_facts(self.facts.clone());
        // 自检：这个闸门调错了（例如被写成 1）会让"并行派活"退化成串行，
        // 而界面上只会显示"任务一个个慢慢做完"，没人会想到是配置。
        tracing::info!(
            "一波最多并行 {max_parallel} 个任务（HARNESS_MAX_PARALLEL 可调；默认 3）"
        );
        Arc::new(orch)
    }
}

/// 事实"被用了"落到库：注入一次 `hits + 1`。
///
/// 计数失败只记 warn：它决定的是下次的排序，不该让这一轮的回答跟着失败。
struct StoreFactUse {
    bus: Arc<EventBus>,
}

impl harness::core::memory::FactUseSink for StoreFactUse {
    fn used(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        if let Err(e) = self.bus.with_store(|s| s.bump_fact_hits(ids)) {
            tracing::warn!("事实使用计数写入失败（不影响本轮）：{e}");
        }
    }
}

/// `pub(crate)` 是给 app.exe（桌面壳）用的：它在本进程的独立线程里直接调这个函数，
/// 服务和窗口就是同一个软件了。直接跑 `serve.exe` 的行为不变。
#[tokio::main]
pub(crate) async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    // 设置面板落点：data/settings.json 里的值在 env 未设时生效（env 优先）。
    // 必须在任何组件读 env 之前完成。
    apply_settings();
    remote_init_token();

    /* ---------- 内核 ---------- */
    let mut store = SqliteStore::open(db_path())?;
    // 上一进程若在任务中途退出，库里会留下 status=running。启动时先收口，
    // 否则界面会一直显示「正在跑」，用户以为它还在干。
    store.recover_orphan_runs(harness::bus::now_ms())?;
    let bus = Arc::new(EventBus::new(Box::new(store)));

    // 总线 → 广播通道。WS 每个连接各订阅一份，互不阻塞。
    // 容量 4096：一个 run 大约 80~200 条，够放好几个 run 的积压
    let (tx, _) = broadcast::channel::<String>(4096);
    {
        let tx = tx.clone();
        bus.subscribe(Arc::new(move |e| {
            if let Ok(s) = serde_json::to_string(e) {
                // 没人订阅时 send 会失败，这不是错误 —— 直接把事件丢掉即可
                let _ = tx.send(s);
            }
        }));
    }

    /* ---------- 岗位表：谁能干活、各管什么、配什么工具 ---------- */
    // 这张表现在是**数据**（`data/team.json`），不是写死的常量：
    // 从"研究员/写手"改成"翻文件的/查网页的"，是因为前者是项目模板，
    // 后者才是每天都要重复、且天然能并行的活。
    let team = TeamCell::load(team_path());
    let team_cfg = team.snapshot();
    tracing::info!(
        "岗位表：{}（{} 位启用；改完在「设置 → 团队」里编辑，存到 {}）",
        team_cfg
            .active()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join("、"),
        team_cfg.active().count(),
        team.path().display()
    );

    /* ---------- 助手档案：它叫什么、怎么说话、怎么叫你、记住你什么 ---------- */
    // 单独一个文件，不塞进 settings.json：那份是模型接入参数，改错一个字整轮
    // 就跑不起来；档案是可随时改的人设，两者出事的后果完全不同。
    let persona = harness::core::persona::PersonaCell::load(persona_path());
    {
        let p = persona.snapshot();
        tracing::info!(
            "助手档案：{}（称呼「{}」，记忆 {} 条，{}）",
            p.assistant_name,
            p.user_name,
            p.memories.len(),
            if p.onboarded_at.is_some() {
                "已引导"
            } else {
                "未引导 → 首次打开会弹向导"
            }
        );
    }

    /* ---------- 长期事实：环境与项目 ---------- */
    // 从库里现读一次。库是唯一真相源，缓存只是"拼 prompt 时不用每次都查库"。
    // 读失败不拦启动：没有事实比起不来好。
    // 带计数回调：每次真被拼进 prompt，回去把 hits +1（排序与"有没有用"
    // 都看这个数，不记就等于每次都从零开始猜）。
    let facts = FactCell::new_tracked(
        bus.with_store(|s| s.list_facts(memory::FACT_KEEP_ROWS))
            .unwrap_or_else(|e| {
                tracing::warn!("长期事实读取失败（按空表继续）：{e}");
                Vec::new()
            }),
        Arc::new(StoreFactUse { bus: bus.clone() }),
    );
    tracing::info!(
        "长期事实：{} 条（环境/项目）；写入走 POST /api/memories 或拆解器的 remember[]",
        facts.count()
    );

    /* ---------- 外部只读授权通道 ---------- */
    // 和 ask_user 共用 UI broker：同一张待答卡片队列，回答走同一个 /api/clarify。
    // 必须先于工作区构造 —— 工作区拿到它才能在读到外部绝对路径时弹窗。
    let ui_clarifier = Arc::new(
        UiClarifyBroker::new().with_timeout(std::time::Duration::from_secs(
            std::env::var("HARNESS_ASK_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(60),
        )),
    );
    let persisted_grants = bus
        .with_store(|s| s.external_read_grants())
        .unwrap_or_else(|e| {
            tracing::warn!("外部只读授权读取失败（按空表继续）：{e}");
            Vec::new()
        });
    let mut external_read_roots = configured_external_read_roots();
    let mut persisted_denied: Vec<std::path::PathBuf> = Vec::new();
    for grant in persisted_grants {
        let path = std::path::PathBuf::from(grant.path);
        match grant.decision.as_str() {
            "allow_root" => external_read_roots.push(path),
            "deny_path" => persisted_denied.push(path),
            _ => {}
        }
    }
    // 独立开关，不受 HARNESS_CLARIFY=off 影响：授权是权限，不是"要不要多问一句"。
    // 关掉后仍可用设置里的白名单，只是不再弹窗申请。
    let external_read_guard: Option<Arc<dyn harness::tools::sandbox::ExternalReadGuard>> =
        if std::env::var("HARNESS_EXTERNAL_READ")
            .ok()
            .map(|v| v.trim().eq_ignore_ascii_case("off"))
            .unwrap_or(false)
        {
            None
        } else {
            Some(Arc::new(
                harness::tools::external_read::UiExternalReadGuard::new(
                    ui_clarifier.clone(),
                ),
            ))
        };
    tracing::info!(
        "外部只读目录 {} 个；弹窗授权 = {}",
        external_read_roots.len(),
        if external_read_guard.is_some() { "开" } else { "关" }
    );

    /* ---------- 工作区：执行器能碰的那一小块磁盘 ---------- */
    // 沙箱根。工作区内的相对路径照常解析；工作区外的绝对路径只走
    // 上面的只读白名单/授权通道，写操作永远只有一个根。
    let ws_dir = std::env::var("HARNESS_WORKSPACE").unwrap_or_else(|_| "data/workspace".into());
    let workspace: Option<Arc<harness::tools::Workspace>> =
        match harness::tools::Workspace::open(&ws_dir) {
            Ok(w) => {
                // 主会话的固定项目目录。不是每次临时建：主 Agent 和用户的长期
                // 对话/产物都该落在这一处，换会话也不会散到 work 根下。
                let _ = std::fs::create_dir_all(w.root().join("main"));
                tracing::info!(
                    "工具工作区 = {}（写操作只在这个目录内；外部文件需白名单或用户只读授权）",
                    w.root_display()
                );
                Some(Arc::new(w.with_external_read_policy(
                    external_read_roots,
                    persisted_denied,
                    external_read_guard,
                )))
            }
            Err(e) => {
                tracing::warn!("工具工作区 `{ws_dir}` 打不开（{e}）→ 本轮不给执行器配工具");
                None
            }
        };
    // `HARNESS_NO_TOOLS=1` 用来复现"只能靠自身知识"的旧行为（也方便对比两套 prompt）
    let tools_on = workspace.is_some() && std::env::var("HARNESS_NO_TOOLS").is_err();
    let tools_wide = std::env::var("HARNESS_TOOLS")
        .map(|v| v.trim().eq_ignore_ascii_case("all"))
        .unwrap_or(false);

    // 执行器的 ask_user 与拆解追问共用同一个 ui_clarifier 实例
    //（pending 队列必须只有一份，AppState 也在用它）。这里先算出来，
    // 因为团队装配（TeamParts）要用它，而装配在引擎确定之后才能做。
    let exec_clarifier: Arc<dyn ClarifyBroker> = if std::env::var("HARNESS_CLARIFY")
        .ok()
        .map(|v| v.trim().to_lowercase())
        .as_deref()
        == Some("off")
    {
        Arc::new(AssumeBroker)
    } else {
        ui_clarifier.clone()
    };

    /* ---------- 选引擎 ---------- */
    // 默认真模型（本地 LM Studio，零配置）；演示是显式 opt-in：HARNESS_ENGINE=mock。
    let engine_cfg = if std::env::var("HARNESS_ENGINE")
        .ok()
        .map(|v| v.trim().eq_ignore_ascii_case("mock"))
        .unwrap_or(false)
    {
        None
    } else {
        // 用生效配置（env > settings.json > 默认）而不是裸 from_env：
        // 端口、协议、模型名都可能是设置面板里存的，from_env 只认 env。
        Some(effective_llm_config())
    };
    let mock_delay: u64 = std::env::var("HARNESS_MOCK_DELAY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    // 探测用的一份拷贝：顶栏/设置面板问「模型到底连上没」时要用真实配置去敲端点
    let (reviewer, engine, model, llm_slot): (
        Arc<dyn SoftReviewer>,
        &'static str,
        Option<String>,
        Option<Arc<LlmClient>>,
    ) = match engine_cfg.clone() {
        Some(cfg) => {
            let client = Arc::new(LlmClient::new(cfg.clone())?);
            client.set_fallbacks(fallback_configs());
            {
                let audit_bus = bus.clone();
                client.set_fallback_listener(Arc::new(
                    move |event: &harness::core::llm::FallbackAuditEvent| {
                        let _ = audit_bus.with_store(|s| {
                            let mut patch = serde_json::Map::new();
                            patch.insert(
                                "fromLabel".into(),
                                serde_json::Value::String(event.from_label.clone()),
                            );
                            patch.insert(
                                "toIdentity".into(),
                                serde_json::Value::String(event.to_identity.clone()),
                            );
                            patch.insert("ok".into(), serde_json::Value::Bool(event.ok));
                            if let Some(err) = &event.error {
                                patch.insert("error".into(), serde_json::Value::String(err.clone()));
                            }
                            let body = if event.ok {
                                format!("主端点故障后旁路成功：{}", event.to_label)
                            } else {
                                format!("备用端点尝试失败：{}", event.to_label)
                            };
                            let status = if event.ok { "ok" } else { "failed" };
                            harness::core::ledger::apply_change(
                                s,
                                "模型旁路",
                                &event.to_label,
                                &body,
                                &patch,
                                Some(status),
                                "run",
                                "模型旁路",
                                "",
                                None,
                                event.at,
                            )
                        });
                    },
                ));
            }
            // 只打日志，不参与决策。连不上也照样启动 —— 让人能打开 UI 看到错误事件，
            // 比"进程起不来、界面上只有一行终端红字"好排查得多。
            // 超时给 5s：启动不该被一个不回包的端口吊住 120s。
            let mut probe_cfg = cfg.clone();
            probe_cfg.timeout = std::time::Duration::from_secs(5);
            let probe_result = match LlmClient::new(probe_cfg) {
                Ok(c) => c.probe().await,
                Err(e) => Err(e),
            };
            match probe_result {
                Ok(models) => tracing::info!(
                    "模型端点就绪：{}；可用模型 {} 个{}",
                    cfg.describe(),
                    models.len(),
                    if models.is_empty() {
                        String::new()
                    } else {
                        format!("（{}）", models.join(", "))
                    }
                ),
                Err(e) => tracing::warn!(
                    "模型端点探测失败：{e}\n  → 服务照常启动，但第一轮任务会在 error 事件里报出来"
                ),
            }
            // 顺手问一句窗口多大。启动时模型往往还没加载（LM Studio 是 JIT），
            // 这时只能拿到「模型上限」；真正的「已加载窗口」要等派活时才有 ——
            // 所以每轮开跑前还会再问一次（见 `launch`）。问不到就退默认值，
            // 不影响启动，也不影响这一轮能不能跑。
            let win = client.detect_window().await;
            tracing::info!("上下文窗口：{} token（{}）", win.tokens, win.source);
            (
                Arc::new(LlmSoftReviewer::new(client.clone())),
                "llm",
                Some(cfg.describe()),
                Some(client),
            )
        }
        None => {
            tracing::info!(
                "显式 HARNESS_ENGINE=mock，使用演示引擎（离线可跑，拆解与产出都是写死的）"
            );
            (Arc::new(MockSoftReviewer), "mock", None, None)
        }
    };

    let clarify_mode = std::env::var("HARNESS_CLARIFY")
        .ok()
        .map(|v| v.trim().to_lowercase())
        .unwrap_or_else(|| {
            if engine == "llm" {
                "ui".into()
            } else {
                "off".into()
            }
        });
    let clarifier: Arc<dyn ClarifyBroker> = if clarify_mode == "ui" {
        tracing::info!("追问通道 = UI（超时 60s 后按最合理假设继续，不会卡住整轮）");
        ui_clarifier.clone()
    } else {
        tracing::info!("追问通道 = 关（拆解器只拆不问）");
        Arc::new(AssumeBroker)
    };

    /* ---------- 审批：默认拒绝 vs 自动同意 ---------- */
    // 默认策略刻意分两种：
    //   llm 引擎 → 必须人来点（真花钱真产出，不能自动放行）
    //   mock 引擎 → 自动同意（演示要能一口气跑完，否则演示脚本会卡在半路）
    // 用 HARNESS_APPROVAL 可以强行覆盖，方便用 mock 单独测审批 UI。
    let approval_mode = std::env::var("HARNESS_APPROVAL")
        .ok()
        .map(|v| v.trim().to_lowercase())
        .unwrap_or_else(|| {
            if engine == "llm" {
                "ui".into()
            } else {
                "auto".into()
            }
        });

    let ui_broker = Arc::new(UiApprovalBroker::new());
    // 档位存进共享单元格：底栏/设置里改完，审批与装配都立刻按新档位走。
    let mode_cell = Arc::new(Mutex::new(approval_mode.clone()));
    if approval_mode == "steward" {
        tracing::warn!("审批通道 = 托管（自动放行 + 目标闭环）");
    } else if approval_mode == "auto" {
        tracing::warn!("审批通道 = 自动同意（HARNESS_APPROVAL=auto）。真实场景务必用 ui");
    } else {
        tracing::info!("审批通道 = UI（超时 180s 自动过期，不会默认放行）");
    }
    let broker: Arc<dyn ApprovalBroker> = Arc::new(SwitchBroker {
        mode: mode_cell.clone(),
        ui: ui_broker.clone(),
        auto: Arc::new(AutoApproveBroker),
    });

    /* ---------- 追问：默认问 vs 默认不问 ---------- */
    // 和审批一样的开关思路，但默认值方向不同：
    //   llm 引擎 → 真的停下来问（真任务才值得多问一句）
    //   mock 引擎 → 不问（演示、e2e 都不该在半路等一个人打字）

    let deliverables = workspace
        .as_ref()
        .map(|w| Arc::new(WorkspaceDeliverables::new(w.clone())));

    // 装配材料收一份，之后"保存岗位表 → 重建"走的是同一个入口
    let team_parts = Arc::new(TeamParts {
        bus: bus.clone(),
        reviewer,
        approval: broker,
        clarifier,
        exec_clarifier,
        deliverables: deliverables.clone(),
        workspace: workspace.clone(),
        client: llm_slot.clone(),
        persona: persona.clone(),
        facts: facts.clone(),
        mock_delay,
        tools_on,
        tools_wide,
        
        mode: mode_cell.clone(),
    });
    let orch = Arc::new(RwLock::new(team_parts.build(&team_cfg)));

    let state = AppState {
        bus,
        orch,
        team,
        team_parts,
        tx,
        run_lock: Arc::new(tokio::sync::Mutex::new(())),
        cancel_slot: Arc::new(Mutex::new(None)),
        broker: ui_broker,
        mode: mode_cell,
        clarifier: ui_clarifier,
        ws: workspace.clone(),
        deliverables,
        engine,
        model,
        llm: llm_slot,
        persona,
        facts,
        sleep: SleepCell::load(),
        queue: Arc::new(Mutex::new(VecDeque::new())),
        tools_support: Arc::new(Mutex::new(None)),
    };

    // 上次进程在续跑中途退出时，清单里会留着"执行中"的假状态：
    // 那一条既不会自动重跑，界面上又永远转圈。启动时统一退回待做。
    todos_recover();
    // 问一句"这个端点会不会真的发工具调用"，结论缓存给 /health 和每轮开跑用。
    // 后台跑：探测本身要发 HTTP，不能拖慢启动。
    refresh_tool_support(&state);
    /* ---------- 路由 ---------- */
    // 主会话是长期入口：哪怕用户从没在这个会话里说过话，列表里也该有一条
    // 「主会话」落在 main/ 目录，而不是每次开机都从空白开始。
    let main_row = state
        .bus
        .with_store(|s| s.sessions(50))
        .unwrap_or_default()
        .into_iter()
        .find(|r| r.title == "主会话");
    match main_row {
        Some(row) => {
            // 老库的主会话没有 project 列，开机补成 main。
            if row.project != "main" {
                let _ = state.bus.with_store(|s| {
                    s.ensure_session_in(&row.id, "主会话", "main", harness::bus::now_ms())
                });
            }
        }
        None => {
            if let Err(code) = ensure_session(&state, "主会话", Some("main")) {
                tracing::warn!("主会话创建失败：{code}");
            }
        }
    }

    // 会话归属的工作区目录已经不在（被删、被归档、或从没建过）时，
    // 别再让它在左侧长出一个「工作区」条目：直接脱离到主工作区，
    // 数据保留，但不会出现点开就报「工作区不存在」的幽灵目录。
    if let Some(ws) = state.ws.clone() {
        let live: Vec<String> = std::fs::read_dir(ws.root())
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().is_dir())
                    .filter_map(|e| e.file_name().to_str().map(str::to_string))
                    .filter(|n| !n.starts_with('.'))
                    .collect()
            })
            .unwrap_or_default();
        let rows = state
            .bus
            .with_store(|s| s.sessions(500))
            .unwrap_or_default();
        let mut orphans: Vec<String> = rows
            .iter()
            .map(|r| r.project.trim().to_string())
            .filter(|p| !p.is_empty() && p != "main")
            .filter(|p| !live.iter().any(|n| n == p))
            .collect();
        orphans.sort();
        orphans.dedup();
        for name in orphans {
            let _ = state
                .bus
                .with_store(|s| s.rename_session_project(&name, ""));
            tracing::info!("工作区「{name}」已不存在，会话已脱离到主工作区");
        }
    }

    tokio::spawn(cron_scheduler(state.clone()));
    tokio::spawn(sleep_scheduler(state.clone()));

    let api = Router::new()
        .route("/ws", get(ws_upgrade))
        .route("/api/run", post(start_run))
        .route("/api/replay/{run_id}", get(replay))
        .route("/api/latest", get(latest))
        .route("/api/health", get(health))
        .route("/api/inbox", get(inbox))
        .route("/api/mute", post(set_mute))
        .route("/api/remote/status", get(remote_status))
        .route("/api/remote/enable", post(remote_enable))
        .route("/api/remote/disable", post(remote_disable))
        .route("/api/remote/pair", post(remote_pair))
        .route("/api/remote/claim", post(remote_claim))
        .route("/api/remote/revoke", post(remote_revoke))
        .route("/api/remote/discover", get(remote_discover))
        .route("/api/model/health", get(model_health))
        .route(
            "/api/model/profiles",
            get(model_profiles).post(mutate_model_profiles),
        )
        .route("/api/model/probe", post(model_probe))
        .route("/api/rollback", post(rollback))
        .route("/api/snapshots/{run_id}", get(snapshots))
        .route("/api/clarify", post(answer_clarify))
        .route("/api/cancel", post(cancel_run))
        .route("/api/runs/{run_id}/hide", post(hide_run))
        .route("/api/sessions/{session}/truncate", post(truncate_session))
        .route("/api/deliverables/{run_id}", get(deliverable))
        .route("/api/workspace/tree", get(workspace_tree))
        .route("/api/workspace/file", get(workspace_file))
        // 原样字节：HTML 要在沙箱 iframe 里跑，图片要直接显示，
        // 走 JSON 的 /file 只能拿文本。
        .route("/api/workspace/file/raw", get(workspace_file_raw))
        .route("/api/workspace/file/write", post(workspace_file_write))
        .route("/api/workspace/file/delete", post(workspace_file_delete))
        .route("/api/workspace/reveal", post(workspace_reveal))
        .route("/api/todos", get(todos_list))
        .route("/api/todos/add", post(todos_add))
        .route("/api/todos/delete", post(todos_delete))
        .route("/api/todos/reorder", post(todos_reorder))
        .route("/api/todos/status", post(todos_set_status))
        .route("/api/sessions/{id}/todos/continue", post(todos_continue))
        // 会话滚动摘要：调试/前端展示用（只读）。写入时机在每轮开跑前。
        .route("/api/digest", get(digest_get))
        // 手动重建：换模型/改历史后不用等下一轮，也不必重跑整轮。
        .route("/api/digest/rebuild", post(digest_rebuild))
        .route("/api/sleep", get(sleep_status))
        .route("/api/sleep/config", post(sleep_config))
        .route("/api/sleep/run", post(sleep_now))
        .route("/api/projects/new", post(project_new))
        .route("/api/projects/open", post(project_open))
        .route("/api/projects/rename", post(project_rename))
        .route("/api/projects/reveal", post(project_reveal))
        .route("/api/projects/archive", post(project_archive))
        .route("/api/projects/delete", post(project_delete))
        // 底栏附件：落到工作区 uploads/ 下，主助理下一步就能用 fs.read 读到。
        // 默认 body 上限 2MB，附件单独放宽到 30MB。
        .route(
            "/api/uploads",
            post(upload_files).layer(DefaultBodyLimit::max(30 * 1024 * 1024)),
        )
        .route("/api/deliverables/{run_id}/speech", get(deliverable_speech))
        .route(
            "/api/deliverables/{run_id}/versions",
            get(deliverable_versions),
        )
        .route("/api/lessons", get(lessons_list))
        .route("/api/lessons/recalls", get(lessons_recalls_list))
        .route("/api/skills", get(skills_list))
        .route("/api/skills/{id}/promote", post(promote_skill))
        .route("/api/skills/{id}/demote", post(demote_skill))
        // 启停：暂停只是不参与召回/不进注入位，正文、状态、历史都不动（settings 里记 id）。
        .route("/api/skills/{id}/pause", post(pause_skill))
        // 项目作用域：global = 全项目可用；<项目名> = 只在该项目召回。
        .route("/api/skills/{id}/scope", post(set_skill_scope))
        // 软删除 + 正文编辑：删除走 archived，不物理抹行；
        // 编辑只改正文/摘要，状态与历史照样留。
        .route("/api/skills/{id}/archive", post(archive_skill))
        // 手动整理：和到期自动整理走同一个函数，方便立刻看合并结果
        .route("/api/skills/tidy", post(tidy_skills_now))
        .route("/api/skills/{id}", axum::routing::patch(edit_skill))
        // 技能状态迁移流水：谁在什么时候把它上线/退回草稿
        .route("/api/skills/{id}/history", get(skill_history))
        .route("/api/patterns", get(patterns_list))
        .route("/api/memories", get(memories_list).post(add_fact))
        .route("/api/memories/clear", post(clear_facts))
        .route("/api/memories/{id}", axum::routing::delete(delete_fact))
        .route("/api/memories/{id}/edits", get(fact_edits))
        .route("/api/memories/{id}/rollback", post(fact_rollback))
        .route("/api/memories/{id}/pin", post(pin_fact))
        .route("/api/memories/{id}/share", post(share_fact))
        // 整理轮：规则出候选 + 一次 keep/replace/drop 裁决（不是每轮四操作）
        .route("/api/memories/tidy", post(tidy_memories))
        // 手写补丁：{patch:[{op,id?,target?,text?}]}。睡眠整理走的是同一套合并器，
        // 这条路由是给人修的入口，也是"补丁到底怎么落地"的现场验证口。
        .route("/api/memories/patch", post(apply_patch_route))
        // 补丁审计：最近几批改了什么、跳过了什么（只读）
        .route("/api/memories/patches", get(patch_list))
        .route("/api/memories/patches/{name}", get(patch_detail))
        // 可能过期的记忆：只给建议，不自动删
        .route("/api/memories/stale", get(stale_facts))
        // 排队：运行中提交不报错，按顺序接着跑
        .route("/api/queue", get(queue_list).delete(queue_clear))
        // Obsidian 只读投影：把当前事实层快照写成 vault 里的一份 Markdown
        .route("/api/memories/export", post(export_vault))
        .route("/api/memories/sync", post(sync_vault))
        // 会话收尾归档包：<vault>/TokenBuddy/记忆/归档/<会话名>-<日期>.md
        .route("/api/sessions/{id}/archive", post(archive_session))
        // 还原归档：清掉归档戳，会话回到可继续对话的状态（归档文件留着当记录）
        .route("/api/sessions/{id}/restore", post(restore_session))
        // 技能正文：导出到 `<vault>/TokenBuddy/技能/*.md`，改完再手动导回
        .route("/api/skills/export", post(export_skills_api))
        .route("/api/skills/import", post(import_skills_api))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route("/api/workbench", get(workbench))
        .route("/api/workbench/all", get(workbench_all))
        .route("/api/import/sources", get(import_sources))
        .route("/api/import/memories", post(import_memories))
        .route("/api/dev/progress", get(dev_progress))
        .route("/api/dev/commits", get(dev_commits))
        .route("/api/dev/commit", get(dev_commit))
        .route(
            "/api/sessions/{id}",
            get(session_detail)
                .patch(rename_session)
                .delete(delete_session),
        )
        .route("/api/sessions/{id}/messages", post(session_message))
        .route("/api/sessions/{id}/model", post(set_session_model_handler))
        .route("/api/sessions/{id}/branch", post(branch_session))
        .route("/api/settings", get(get_settings).post(save_settings))
        // 定时任务：列表/新建/启停/删除。到点由后台 scheduler 提交一句话。
        .route("/api/cron", get(cron_list).post(cron_create))
        .route("/api/cron/firings", get(cron_firings))
        .route("/api/cron/{id}/run", post(cron_run_now))
        .route(
            "/api/cron/{id}",
            axum::routing::patch(cron_toggle).delete(cron_delete),
        )
        // MCP：本地 stdio 服务器的配置列表 + 一次真实握手测试
        .route("/api/mcp", get(mcp_list).post(mcp_create))
        .route(
            "/api/mcp/{name}",
            axum::routing::patch(mcp_toggle).delete(mcp_delete),
        )
        .route("/api/mcp/{name}/test", post(mcp_test))
        .route("/api/mcp/{name}/tools", get(mcp_tools))
        // 插件 = 本地扩展包清单（连接器仍走 MCP）
        .route("/api/plugins", get(plugins_list).post(plugin_save))
        .route(
            "/api/plugins/{id}",
            axum::routing::patch(plugin_toggle).delete(plugin_delete),
        )
        .route("/api/persona", get(get_persona).post(save_persona))
        // 头像：一份在服务端（跨缓存/换机不丢），界面启动时按版本号同步
        .route("/api/avatar/manifest", get(avatar_manifest))
        .route(
            "/api/avatar/{role}",
            get(get_avatar).put(put_avatar),
        )
        // 台账：待确认候选 + 已记实体
        .route("/api/ledger/candidates", get(ledger_candidates))
        .route(
            "/api/ledger/candidates/{id}",
            post(decide_candidate),
        )
        .route("/api/ledger/entities", get(ledger_entities))
        .route("/api/ledger/flow", get(ledger_flow))
        // 账号（人）与用量
        .route("/api/accounts", get(accounts_list).post(account_save))
        .route("/api/accounts/{id}", axum::routing::delete(account_remove))
        .route("/api/usage", get(usage))
        // 工作项（工单）
        .route("/api/work", get(work_list).post(work_add))
        .route("/api/work/{id}/done", axum::routing::post(work_done))
        .route("/api/work/{id}/decision", axum::routing::post(work_decision))
        .route("/api/work/{id}/decisions", axum::routing::get(work_decisions))
        .route("/api/work/{id}/changes", axum::routing::get(work_changes))
        .route("/api/approval-rules", get(approval_rules).delete(approval_rule_remove))
        // 知识库：入库 / 列表 / 检索 / 删除
        .route("/api/kb", get(kb_docs_list).post(kb_add))
        .route("/api/kb/search", get(kb_search))
        .route("/api/kb/{id}", axum::routing::delete(kb_remove))
        .route("/api/persona/memories", post(add_memory))
        // 钩子：在固定的四个生命点上跑本机脚本（提交消息 / 工具前 / 工具后 / 一轮结束）
        .route("/api/hooks", get(hooks_list).post(hook_save))
        .route("/api/hooks/test", post(hook_probe))
        .route(
            "/api/persona/memories/{id}",
            axum::routing::patch(edit_memory).delete(delete_memory),
        )
        .route("/api/agents", get(get_agents).post(save_agents))
        .route("/api/agents/suggest", post(suggest_agent_tools))
        .route("/api/agents/reset", post(reset_agents))
        // 工具目录：星图把工具当成一等节点，技能正文里写 [[tool:weather.today]]
        // 就能真的连上，而不是靠"天气"两个字碰巧共现。
        .route("/api/tools", get(tools_catalog))
        // 自绘标题栏：拖动 / 最小化 / 最大化 / 关闭。桌面壳把 HWND 注册进来。
        .route("/api/window/drag", post(window_drag))
        .route("/api/window/minimize", post(window_minimize))
        .route("/api/window/maximize", post(window_maximize))
        .route("/api/window/close", post(window_close))
        .route("/api/window/quit", post(window_quit))
        .route("/api/open_url", post(open_url))
        .with_state(state.clone());

    // 切片 D：远程看屏（共享窗口）+ 停止桌面会话。仅 Windows 有原生窗口可共享。
    #[cfg(windows)]
    let api = api
        .route("/api/desktop/share/status", get(desktop_share_status))
        .route("/api/desktop/share/candidates", get(desktop_share_candidates))
        .route("/api/desktop/share/start", post(desktop_share_start))
        .route("/api/desktop/share/stop", post(desktop_share_stop))
        .route("/api/remote/desktop/frame", get(remote_desktop_frame))
        .route("/api/remote/desktop/stop", post(remote_desktop_stop));

    // 开发期：前端由 vite 跑在 5173，这里只提供 API。
    // 生产期：cargo build --release 后把 web/dist 挂到 /，一个进程搞定。
    let app = if std::path::Path::new("web/dist").exists() {
        let static_site = tower_http::services::ServeDir::new("web/dist")
            .fallback(tower_http::services::ServeFile::new("web/dist/index.html"));
        // 静态资源单独包一层，不套在 api 路由上。
        let static_router =
            Router::new()
                .fallback_service(static_site)
                .layer(SetResponseHeaderLayer::overriding(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("no-cache"),
                ));
        Router::new()
            .merge(api)
            // index.html 必须每次回源校验。WebView2 会按 Last-Modified 猜一个
            // 启发式新鲜期把 html 缓存下来，而 vite 每次构建都换 bundle 文件名 ——
            // 一旦命中旧 html，它引用的 js 早被删了，界面就是白屏（这个坑踩过）。
            // 带 hash 的静态资源本来就有唯一文件名，回源校验只是一次 304，代价可忽略。
            .fallback_service(static_router)
            .layer(tower_http::cors::CorsLayer::permissive())
    } else {
        Router::new()
            .merge(api)
            .layer(tower_http::cors::CorsLayer::permissive())
    };
    // 远程访问闸门：没设远程令牌时完全放行（本机默认）；设了之后除健康检查与配对兑换外都要令牌。
    let app = app.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        remote_guard,
    ));

    // 端口固定是有意的（前端不用配置），但要能用环境变量挪开 ——
    // 端到端脚本需要和服务并存，不能撞上开发时手动起的那个
    let addr: SocketAddr = std::env::var("HARNESS_ADDR")
        .unwrap_or_else(|_| ADDR.to_string())
        .parse()?;
    tracing::info!("harness 已启动 → http://{addr}  (WS: ws://{addr}/ws)");
    if !std::path::Path::new("web/dist").exists() {
        tracing::info!("未发现 web/dist，仅提供 API；前端请另开一个终端跑 npm run dev");
    }

    // bind 失败不立即放弃：最常见的失败是"上一个实例还占着端口"（保存并重启时
    // 新进程起得比旧进程退得快、或用户连点两次图标）。重试 10 秒，等旧实例让位。
    //
    // 但 `PermissionDenied`（Windows 10013）不是"等一等就好"：Hyper-V/WSL 会把
    // 一段动态端口列为系统保留，7717 落在里面时永远绑不上。这种情况下直接换
    // 临时端口，把实际地址写进 BOUND_ADDR，让桌面壳跟着走，别再弹启动失败框。
    let listener = {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match tokio::net::TcpListener::bind(addr).await {
                Ok(l) => break l,
                Err(e) if forbidden_port(&e) => {
                    tracing::warn!("绑定 {addr} 被系统拒绝（保留端口或防火墙策略），改用临时端口：{e}");
                    match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
                        Ok(l) => break l,
                        Err(fallback_err) => {
                            tracing::error!("临时端口也绑不上：{fallback_err}");
                            return Err(fallback_err.into());
                        }
                    }
                }
                Err(e) => {
                    if std::time::Instant::now() >= deadline {
                        tracing::error!("绑定 {addr} 失败（重试 10 秒后放弃）：{e}");
                        return Err(e.into());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
    };
    let actual = listener.local_addr()?;
    let _ = BOUND_ADDR.set(actual);
    if actual != addr {
        tracing::warn!("内核实际监听 http://{actual}（原配置 {addr} 不可用）");
    }
    spawn_remote_beacon();
    // 带 ConnectInfo：本机专用接口（开始共享窗口）据此判断请求是否来自回环地址，
    // 远程令牌持有者只能看帧和停止，不能把主机画面共享出去。
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// 岗位表落点。`HARNESS_TEAM` 只给测试与端到端脚本用 ——
/// 它们需要一个自己的团队文件，不能把用户配置好的分工改掉。
fn team_path() -> std::path::PathBuf {
    std::env::var("HARNESS_TEAM")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("data/team.json"))
}

/* ================================================================== *
 * handlers
 * ================================================================== */

async fn health(State(st): State<AppState>) -> impl IntoResponse {
    // 窗口只在读到缓存时给出，这里不发起网络请求 —— 这是个会被频繁轮询的接口。
    let win = st.llm.as_ref().map(|c| c.window_state());
    let tools = st
        .tools_support
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .map(|t| json!({ "supported": t.supported, "source": t.source }));
    Json(json!({
        "ok": true,
        "service": "tokenbuddy-harness",
        "protocol": 1,
        "engine": st.engine,
        "model": st.live_model(),
        "pendingApprovals": st.broker.pending_ids().len(),
        "pendingClarifications": st.clarifier.pending_ids().len(),
        "running": st.cancel_slot.lock().unwrap().is_some(),
        "queued": st.queue.lock().map(|q| q.len()).unwrap_or(0),
        "workspace": st.ws.as_ref().map(|w| w.root_display()),
        "contextWindow": win.as_ref().map(window_json),
        // 最近一次真发出去的 prompt 有多大 —— 界面那枚环用它，不拿多轮累计算占用。
        "contextUsed": st.llm.as_ref().map(|c| c.last_prompt_tokens()).unwrap_or(0),
        // true / false / null（没探到）。null 不是"不支持"，别把两者混成一样。
        "modelTools": tools,
    }))
}

/// GET /api/inbox —— 只读聚合当前事项，按三态分组：需要输入 / 工作中 / 已完成。
///
/// - 需要输入：审批、追问、提案待接受 / 阻塞 / 等人、最近失败的定时触发；
/// - 工作中：正在跑的轮次；
/// - 已完成：最近结束的轮次（done / failed）。
/// 被静音的项目/会话过滤在工作/完成/工单/定时里不出现，也不计入角标。
async fn inbox(State(st): State<AppState>) -> impl IntoResponse {
    let approvals = st.broker.pending_ids();
    let clarifications = st.clarifier.pending_ids();
    // 工作台需要摘要，而不只是 id：审批/追问的请求快照在 broker 里本来就有。
    let approval_items: Vec<serde_json::Value> = st
        .broker
        .pending_requests()
        .into_iter()
        .map(|req| {
            json!({
                "id": req.approval_id.to_string(),
                "kind": serde_json::to_value(req.kind).unwrap_or_else(|_| json!("tool")),
                "risk": serde_json::to_value(req.risk).unwrap_or_else(|_| json!("read")),
                "title": req.title,
                "detail": req.detail,
                "taskId": req.task_id.to_string(),
                "agentId": req.agent_id.to_string(),
                "toolName": req.tool_name,
            })
        })
        .collect();
    let clarify_items: Vec<serde_json::Value> = st
        .clarifier
        .pending_requests()
        .into_iter()
        .map(|req| {
            json!({
                "id": req.clarify_id.to_string(),
                "question": req.question,
                "hint": req.hint,
                "options": req.options,
                "taskId": req.task_id.as_ref().map(|x| x.to_string()),
                "agentId": req.agent_id.to_string(),
            })
        })
        .collect();
    let settings = read_settings_json();
    let muted_projects: std::collections::HashSet<String> = settings
        .get("muted_projects")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).map(str::to_string).collect())
        .unwrap_or_default();
    let muted_sessions: std::collections::HashSet<String> = settings
        .get("muted_sessions")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).map(str::to_string).collect())
        .unwrap_or_default();
    let is_muted = |project: &str, session: &str| -> bool {
        (!project.is_empty() && muted_projects.contains(project))
            || (!session.is_empty() && muted_sessions.contains(session))
    };

    let work_items: Vec<serde_json::Value> = st
        .bus
        .with_store(|s| s.work_items(None, None, 200))
        .unwrap_or_default()
        .into_iter()
        .filter(|w| matches!(w.state.as_str(), "suggested" | "blocked" | "waiting_human" | "review"))
        .filter(|w| !is_muted(&w.project, ""))
        .map(|w| {
            json!({
                "id": w.id,
                "title": w.title,
                "state": w.state,
                "ownerAgent": w.owner_agent,
                "project": w.project,
                "openAsk": w.open_ask,
                "reviewNote": w.review_note,
                "description": w.description,
                "dueAt": w.due_at,
                "createdFromRun": w.created_from_run,
                "evidenceCount": w.evidence.len(),
                "updatedAt": w.updated_at,
            })
        })
        .collect();

    let cron_project: std::collections::HashMap<String, String> = st
        .bus
        .with_store(|s| s.cron_tasks())
        .unwrap_or_default()
        .into_iter()
        .map(|t| (t.id, t.project))
        .collect();
    let cron_failures: Vec<serde_json::Value> = st
        .bus
        .with_store(|s| s.cron_firings(None, 20))
        .unwrap_or_default()
        .into_iter()
        .filter(|f| f.state == "failed")
        .filter(|f| {
            let project = cron_project.get(&f.cron_id).map(|s| s.as_str()).unwrap_or("");
            !is_muted(project, f.session_id.as_deref().unwrap_or(""))
        })
        .map(|f| {
            let project = cron_project.get(&f.cron_id).cloned().unwrap_or_default();
            json!({
                "id": f.id,
                "cronId": f.cron_id,
                "plannedAt": f.planned_at,
                "firedAt": f.fired_at,
                "note": f.note,
                "sessionId": f.session_id,
                "project": project,
            })
        })
        .collect();

    let run_rows = st.bus.with_store(|s| s.inbox_runs(40)).unwrap_or_default();
    let run_json = |r: &harness::store::InboxRunRow| {
        json!({
            "runId": r.run_id,
            "sessionId": r.session_id,
            "sessionTitle": r.session_title,
            "project": r.project,
            "status": r.status,
            "summary": r.summary.chars().take(200).collect::<String>(),
            "startedAt": r.started_at,
            "endedAt": r.ended_at,
        })
    };
    let working: Vec<serde_json::Value> = run_rows
        .iter()
        .filter(|r| r.status == "running")
        .filter(|r| !is_muted(&r.project, &r.session_id))
        .map(run_json)
        .collect();
    let done: Vec<serde_json::Value> = run_rows
        .iter()
        .filter(|r| r.status == "done" || r.status == "failed")
        .filter(|r| !is_muted(&r.project, &r.session_id))
        .take(8)
        .map(run_json)
        .collect();

    let total = approvals.len() + clarifications.len() + work_items.len() + cron_failures.len();
    Json(json!({
        "total": total,
        "approvals": approvals,
        "clarifications": clarifications,
        "approvalItems": approval_items,
        "clarifyItems": clarify_items,
        "work": work_items,
        "cronFailures": cron_failures,
        "working": working,
        "done": done,
        "mutedProjects": muted_projects,
        "mutedSessions": muted_sessions,
    }))
}

/* ---------- 远程访问（配对码 + 令牌闸门；默认关闭） ---------- */

static REMOTE_TOKEN: std::sync::OnceLock<std::sync::RwLock<String>> =
    std::sync::OnceLock::new();

fn remote_token_cell() -> &'static std::sync::RwLock<String> {
    REMOTE_TOKEN.get_or_init(|| std::sync::RwLock::new(String::new()))
}

fn remote_token() -> String {
    remote_token_cell()
        .read()
        .map(|g| g.clone())
        .unwrap_or_default()
}

fn set_remote_token(v: &str) {
    if let Ok(mut g) = remote_token_cell().write() {
        *g = v.trim().to_string();
    }
}

/// 启动时取令牌：env `TOKENBUDDY_REMOTE_TOKEN` 优先，其次 settings.json 的 `remote_token`。
/// 空 = 不启用远程闸门，只服务本机。
fn remote_init_token() {
    let from_env = std::env::var("TOKENBUDDY_REMOTE_TOKEN").unwrap_or_default();
    let tok = if !from_env.trim().is_empty() {
        from_env
    } else {
        let m = read_settings_json().as_object().cloned().unwrap_or_default();
        json_text(m.get("remote_token"))
    };
    set_remote_token(&tok);
    if !tok.trim().is_empty() {
        tracing::info!("远程访问已启用：除 /api/health 与 /api/remote/claim 外均需令牌");
    }
}

fn cookie_value(req: &axum::extract::Request, name: &str) -> Option<String> {
    let raw = req.headers().get(axum::http::header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let p = part.trim();
        if let Some(rest) = p.strip_prefix(&format!("{name}=")) {
            return Some(rest.trim().to_string());
        }
    }
    None
}

fn query_value(req: &axum::extract::Request, name: &str) -> Option<String> {
    let q = req.uri().query()?;
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == name {
            return Some(v.to_string());
        }
    }
    None
}

fn request_token(req: &axum::extract::Request) -> String {
    if let Some(h) = req.headers().get(axum::http::header::AUTHORIZATION) {
        if let Ok(s) = h.to_str() {
            if let Some(rest) = s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")) {
                return rest.trim().to_string();
            }
        }
    }
    if let Some(h) = req.headers().get("x-tokenbuddy-token") {
        if let Ok(s) = h.to_str() {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    if let Some(t) = query_value(req, "token") {
        if !t.is_empty() {
            return t;
        }
    }
    cookie_value(req, "tb_remote").unwrap_or_default()
}

/// 远程闸门中间件。令牌为空时直接放行（默认本机用法零变化）。
async fn remote_guard(
    State(_st): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let token = remote_token();
    if token.is_empty() {
        return next.run(req).await;
    }
    let path = req.uri().path().to_string();
    if path == "/api/health" || path == "/api/remote/claim" {
        return next.run(req).await;
    }
    let via_query = query_value(&req, "token").as_deref() == Some(token.as_str());
    if request_token(&req) == token {
        let mut resp = next.run(req).await;
        // 带 ?token= 访问页面时顺手种 cookie，后续静态资源/WS 请求就不用再带参数。
        if via_query {
            if let Ok(v) = axum::http::HeaderValue::from_str(&format!(
                "tb_remote={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000"
            )) {
                resp.headers_mut()
                    .append(axum::http::header::SET_COOKIE, v);
            }
        }
        return resp;
    }
    // 浏览器直接打开远程页面时，给一张能输配对码的小页；API 调用仍回 JSON。
    let wants_html = req
        .headers()
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.contains("text/html"))
        .unwrap_or(false);
    if wants_html && !path.starts_with("/api/") {
        return (StatusCode::UNAUTHORIZED, axum::response::Html(REMOTE_PAIR_PAGE)).into_response();
    }
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"ok": false, "error": "需要远程访问令牌（配对码兑换或 Authorization: Bearer）"})),
    )
        .into_response()
}

/// 远设备首次打开时看到的配对页：输入 6 位配对码 → 换令牌种 cookie → 刷新进入。
const REMOTE_PAIR_PAGE: &str = r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>TokenBuddy · 远程配对</title>
<style>
:root{color-scheme:dark}
body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#15171a;color:#e6e8eb;font:15px/1.6 -apple-system,"Segoe UI","Microsoft YaHei",sans-serif}
.card{width:min(92vw,360px);background:#1d2024;border:1px solid #2c3036;border-radius:14px;padding:26px 24px;box-shadow:0 18px 50px rgba(0,0,0,.45)}
h1{margin:0 0 6px;font-size:18px;font-weight:600}
p{margin:0 0 16px;color:#9aa3ad;font-size:13px}
input{width:100%;box-sizing:border-box;padding:11px 12px;border-radius:9px;border:1px solid #353a42;background:#131519;color:#e6e8eb;font-size:20px;letter-spacing:6px;text-align:center;outline:none}
input:focus{border-color:#3b82f6}
button{margin-top:12px;width:100%;padding:11px;border:0;border-radius:9px;background:#3b82f6;color:#fff;font-size:15px;cursor:pointer}
button:disabled{opacity:.55;cursor:default}
.err{margin-top:10px;color:#f87171;font-size:13px;min-height:18px}
</style>
<div class="card">
<h1>连接到 TokenBuddy</h1>
<p>在主机「设置 → 运行 → 远程访问」生成 6 位配对码，输入后即可进入。</p>
<input id="c" maxlength="6" inputmode="numeric" autocomplete="one-time-code" placeholder="配对码" autofocus>
<button id="b">连接</button>
<div class="err" id="e"></div>
</div>
<script>
var b=document.getElementById('b'),c=document.getElementById('c'),e=document.getElementById('e');
b.onclick=async function(){var code=c.value.trim();if(!code){e.textContent='请输入配对码';return}
b.disabled=true;e.textContent='';
try{var r=await fetch('/api/remote/claim',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({code:code})});
var j=await r.json().catch(function(){return {}});
if(!r.ok)throw new Error(j.error||('HTTP '+r.status));
location.href='/';}catch(x){e.textContent=x.message||'配对失败';b.disabled=false}};
c.addEventListener('keydown',function(ev){if(ev.key==='Enter')b.click()});
</script></html>"#;

/// 远程状态用的本机地址：优先取主网卡出口 IP（UDP connect 不发包）。
fn lan_ipv4() -> Option<std::net::Ipv4Addr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    match s.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// 当前绑定是否允许局域网访问（绑定 0.0.0.0 / :: 或非回环地址）。
fn remote_lan_bound() -> bool {
    let addr = BOUND_ADDR
        .get()
        .map(|a| a.ip())
        .or_else(|| {
            std::env::var("HARNESS_ADDR")
                .ok()
                .and_then(|s| s.parse::<SocketAddr>().ok())
                .map(|a| a.ip())
        })
        .unwrap_or_else(|| ADDR.parse::<SocketAddr>().map(|a| a.ip()).unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)));
    !addr.is_loopback()
}

fn remote_lan_url() -> Option<String> {
    if !remote_lan_bound() {
        return None;
    }
    let port = BOUND_ADDR
        .get()
        .map(|a| a.port())
        .unwrap_or(7717);
    lan_ipv4().map(|ip| format!("http://{ip}:{port}"))
}

#[derive(Deserialize)]
struct RemoteClaimBody {
    code: String,
}

/// 请求对端地址（通过 `into_make_service_with_connect_info` 注入）。
/// 用自定义提取器而不是 `Option<ConnectInfo<..>>`：axum 0.8 不为 ConnectInfo 提供 Optional 实现；
/// 拿不到 ConnectInfo（例如单测直接调用）时按 None 处理，本机专用接口会保守地拒绝。
struct PeerAddr(Option<SocketAddr>);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for PeerAddr {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(PeerAddr(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(addr)| *addr),
        ))
    }
}

/// GET /api/remote/status —— 远程状态与本机地址。
async fn remote_status(State(st): State<AppState>, peer: PeerAddr) -> impl IntoResponse {
    let local_peer = peer.0.map(|a| a.ip().is_loopback()).unwrap_or(false);
    let addr = BOUND_ADDR
        .get()
        .map(|a| a.to_string())
        .unwrap_or_else(|| std::env::var("HARNESS_ADDR").unwrap_or_else(|_| ADDR.to_string()));
    let m = read_settings_json().as_object().cloned().unwrap_or_default();
    let expires = json_text(m.get("remote_pair_expires")).parse::<i64>().unwrap_or(0);
    let now = harness::bus::now_ms();
    let code = json_text(m.get("remote_pair_code"));
    let _ = &st;
    let lan_url = remote_lan_url();
    let local_url = format!(
        "http://127.0.0.1:{}",
        BOUND_ADDR
            .get()
            .map(|a| a.port())
            .unwrap_or(7717)
    );
    Json(json!({
        "ok": true,
        "enabled": !remote_token().is_empty(),
        "localPeer": local_peer,
        "addr": addr,
        "localUrl": local_url,
        "lanBound": remote_lan_bound(),
        "lanUrl": lan_url,
        "discoverPort": REMOTE_DISCOVER_PORT,
        "tokenSet": !remote_token().is_empty(),
        "pairActive": !code.is_empty() && expires > now,
        "pairCode": if !code.is_empty() && expires > now { Some(code.clone()) } else { None },
        "pairExpiresAt": if !code.is_empty() && expires > now { Some(expires) } else { None },
    }))
}

fn gen_remote_token() -> String {
    let now = harness::bus::now_ms() as u128;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seed = now ^ (nanos << 17) ^ ((std::process::id() as u128) << 48);
    let mut out = String::from("tb_");
    let mut x = seed | 1;
    for _ in 0..4 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push_str(&format!("{:016x}", (x & ((1u128 << 64) - 1)) as u64));
    }
    out
}

/// POST /api/remote/enable —— 首次启用远程访问：生成令牌、写盘，并给当前浏览器种 cookie
/// （否则本机界面自己会被闸门挡在外面）。只在尚未启用时可用。
async fn remote_enable() -> axum::response::Response {
    use axum::response::IntoResponse as _;
    if !remote_token().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "远程访问已经启用；要换令牌请用「吊销并换新」"})),
        )
            .into_response();
    }
    let tok = gen_remote_token();
    let mut merged = read_settings_json().as_object().cloned().unwrap_or_default();
    merged.insert("remote_token".into(), json!(tok.clone()));
    match persist_settings_file(&merged) {
        Ok(()) => {
            set_remote_token(&tok);
            tracing::info!("远程访问已启用（配对码 + 令牌闸门生效）");
            let mut resp = (
                StatusCode::OK,
                Json(json!({"ok": true, "token": tok})),
            )
                .into_response();
            if let Ok(v) = axum::http::HeaderValue::from_str(&format!(
                "tb_remote={tok}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000"
            )) {
                resp.headers_mut()
                    .append(axum::http::header::SET_COOKIE, v);
            }
            resp
        }
        Err((code, msg)) => (code, Json(json!({"ok": false, "error": msg}))).into_response(),
    }
}

/// POST /api/remote/disable —— 关闭远程访问：清掉令牌与配对码，闸门恢复放行。
async fn remote_disable() -> impl IntoResponse {
    let mut merged = read_settings_json().as_object().cloned().unwrap_or_default();
    merged.remove("remote_token");
    merged.remove("remote_pair_code");
    merged.remove("remote_pair_expires");
    match persist_settings_file(&merged) {
        Ok(()) => {
            set_remote_token("");
            #[cfg(windows)]
            {
                harness::tools::desktop::share::clear();
            }
            tracing::info!("远程访问已关闭");
            (StatusCode::OK, Json(json!({"ok": true})))
        }
        Err((code, msg)) => (code, Json(json!({"ok": false, "error": msg}))),
    }
}

const REMOTE_DISCOVER_PORT: u16 = 7718;

fn remote_beacon_reply(port: u16) -> String {
    let name = read_settings_json()
        .get("remote_host_name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "TokenBuddy".to_string());
    json!({
        "app": "tokenbuddy",
        "version": 1,
        "name": name,
        "port": port,
    })
    .to_string()
}

/// 局域网发现信标：只在远程访问已启用时回应 `TOKENBUDDY_DISCOVER_V1`。
/// 只回应用名与端口，不带令牌；没启用远程访问时完全静默。
fn spawn_remote_beacon() {
    tokio::spawn(async move {
        let sock = match tokio::net::UdpSocket::bind(("0.0.0.0", REMOTE_DISCOVER_PORT)).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("局域网发现端口 {REMOTE_DISCOVER_PORT} 不可用：{e}");
                return;
            }
        };
        let mut buf = [0u8; 64];
        loop {
            match sock.recv_from(&mut buf).await {
                Ok((n, peer)) => {
                    if remote_token().is_empty() {
                        continue;
                    }
                    if &buf[..n] != b"TOKENBUDDY_DISCOVER_V1" {
                        continue;
                    }
                    let port = BOUND_ADDR.get().map(|a| a.port()).unwrap_or(7717);
                    let reply = remote_beacon_reply(port);
                    let _ = sock.send_to(reply.as_bytes(), peer).await;
                }
                Err(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                }
            }
        }
    });
}

/// GET /api/remote/discover —— 向局域网广播发现请求，收集 1.2 秒内回应的 TokenBuddy 主机。
async fn remote_discover() -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let sock = match tokio::net::UdpSocket::bind(("0.0.0.0", 0)).await {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": format!("无法创建发现套接字：{e}")})),
            )
                .into_response();
        }
    };
    let _ = sock.set_broadcast(true);
    let probe = b"TOKENBUDDY_DISCOVER_V1";
    let _ = sock.send_to(probe, ("255.255.255.255", REMOTE_DISCOVER_PORT)).await;
    let _ = sock.send_to(probe, ("127.0.0.1", REMOTE_DISCOVER_PORT)).await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(1200);
    let mut seen = std::collections::HashSet::new();
    let mut hosts = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, peer))) => {
                let Ok(v) = serde_json::from_slice::<serde_json::Value>(&buf[..n]) else {
                    continue;
                };
                if v.get("app").and_then(|x| x.as_str()) != Some("tokenbuddy") {
                    continue;
                }
                let port = v.get("port").and_then(|x| x.as_u64()).unwrap_or(7717) as u16;
                let host = peer.ip().to_string();
                if !seen.insert(format!("{host}:{port}")) {
                    continue;
                }
                hosts.push(json!({
                    "host": host,
                    "port": port,
                    "name": v.get("name").and_then(|x| x.as_str()).unwrap_or("TokenBuddy"),
                    "url": format!("http://{host}:{port}"),
                    "self": remote_lan_bound() && Some(peer.ip()) == lan_ipv4().map(std::net::IpAddr::V4),
                }));
            }
            Ok(Err(_)) => break,
            Err(_) => break,
        }
    }
    Json(json!({"ok": true, "hosts": hosts})).into_response()
}

/// POST /api/remote/pair —— 生成一次性配对码（10 分钟有效）。需要已有令牌或本机直接访问。
async fn remote_pair() -> impl IntoResponse {
    if remote_token().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": "远程访问未启用：请到「设置 → 运行 → 远程访问」点启用，或用环境变量 TOKENBUDDY_REMOTE_TOKEN 后重启"
            })),
        );
    }
    let now = harness::bus::now_ms();
    let seed = now as u64
        ^ (std::process::id() as u64).wrapping_mul(2654435761)
        ^ remote_token().bytes().fold(0u64, |a, b| a.wrapping_mul(131).wrapping_add(b as u64));
    let code = format!("{:06}", (seed ^ (seed >> 17) ^ (seed << 13)) % 1_000_000);
    let expires = now + 10 * 60 * 1000;
    let mut merged = read_settings_json().as_object().cloned().unwrap_or_default();
    merged.insert("remote_pair_code".into(), json!(code));
    merged.insert("remote_pair_expires".into(), json!(expires.to_string()));
    match persist_settings_file(&merged) {
        Ok(()) => (StatusCode::OK, Json(json!({"ok": true, "code": code, "expiresAt": expires}))),
        Err((code, msg)) => (code, Json(json!({"ok": false, "error": msg}))),
    }
}

/// POST /api/remote/claim —— 用配对码换令牌（并种 cookie）。不需要先持有令牌。
async fn remote_claim(Json(body): Json<RemoteClaimBody>) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let token = remote_token();
    if token.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "远程访问未启用"})),
        )
            .into_response();
    }
    let m = read_settings_json().as_object().cloned().unwrap_or_default();
    let code = json_text(m.get("remote_pair_code"));
    let expires = json_text(m.get("remote_pair_expires")).parse::<i64>().unwrap_or(0);
    let now = harness::bus::now_ms();
    if code.is_empty() || expires <= now || body.code.trim() != code {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "配对码无效或已过期"})),
        )
            .into_response();
    }
    let mut merged = m;
    merged.remove("remote_pair_code");
    merged.remove("remote_pair_expires");
    let _ = persist_settings_file(&merged);
    let mut resp = (
        StatusCode::OK,
        Json(json!({"ok": true, "token": token})),
    )
        .into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(&format!(
        "tb_remote={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000"
    )) {
        resp.headers_mut()
            .append(axum::http::header::SET_COOKIE, v);
    }
    resp
}

/// POST /api/remote/revoke —— 吊销旧令牌，换一枚新令牌并写盘（需已认证）。
async fn remote_revoke() -> impl IntoResponse {
    let old = remote_token();
    if old.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "远程访问未启用"})),
        );
    }
    let now = harness::bus::now_ms() as u128;
    let seed = now
        ^ ((std::process::id() as u128) << 32)
        ^ old.bytes().fold(0u128, |a, b| a.wrapping_mul(131).wrapping_add(b as u128));
    let new_tok = format!("tb_{:032x}", (seed ^ (seed >> 29) ^ (seed << 17)) & ((1u128 << 128) - 1));
    let mut merged = read_settings_json().as_object().cloned().unwrap_or_default();
    merged.insert("remote_token".into(), json!(new_tok));
    merged.remove("remote_pair_code");
    merged.remove("remote_pair_expires");
    match persist_settings_file(&merged) {
        Ok(()) => {
            set_remote_token(&new_tok);
            #[cfg(windows)]
            {
                harness::tools::desktop::share::clear();
            }
            (
                StatusCode::OK,
                Json(json!({"ok": true, "token": new_tok, "note": "旧令牌与旧 cookie 立即失效，请用新令牌重新配对/登录"})),
            )
        }
        Err((code, msg)) => (code, Json(json!({"ok": false, "error": msg}))),
    }
}

/* ================================================================== *
 * 切片 D：远程看屏（共享窗口）+ 停止桌面会话
 *
 * 边界（见 docs/skydive-desktop-control-borrow.md）：
 * - 开始共享只能在主机本机（回环对端）操作；远程令牌持有者不能把主机画面共享出去；
 * - 远程只能查看已共享的单个窗口、停止共享/停止当前桌面会话；
 * - 远程输入与远程确认继续禁止（桌面输入仍只走本机 MessageBox 确认）。
 * ================================================================== */

#[cfg(windows)]
fn is_loopback_peer(peer: &PeerAddr) -> bool {
    peer.0.map(|a| a.ip().is_loopback()).unwrap_or(false)
}

#[cfg(windows)]
fn desktop_share_status_json(local_peer: bool) -> serde_json::Value {
    use harness::tools::desktop::share as dshare;
    let s = dshare::status();
    json!({
        "ok": true,
        "localPeer": local_peer,
        "enabled": !remote_token().is_empty(),
        "sharing": s.is_some(),
        "window": s.as_ref().map(|x| x.window.clone()),
        "title": s.as_ref().map(|x| x.title.clone()),
        "process": s.as_ref().map(|x| x.process.clone()),
        "startedAt": s.as_ref().map(|x| x.started_at),
        "expiresAt": s.as_ref().map(|x| x.expires_at),
        "now": harness::bus::now_ms(),
        "ttlDefaultSecs": dshare::DEFAULT_TTL_SECS,
        "ttlMaxSecs": dshare::MAX_TTL_SECS,
    })
}

/// GET /api/desktop/share/status —— 共享窗口状态（本机/远程都可见）。
#[cfg(windows)]
async fn desktop_share_status(peer: PeerAddr) -> impl IntoResponse {
    let local_peer = is_loopback_peer(&peer);
    Json(desktop_share_status_json(local_peer))
}

/// GET /api/desktop/share/candidates —— 可共享窗口列表（仅本机回环请求）。
#[cfg(windows)]
async fn desktop_share_candidates(peer: PeerAddr) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    if !is_loopback_peer(&peer) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "只能在主机本机选择共享窗口"})),
        )
            .into_response();
    }
    let res =
        tokio::task::spawn_blocking(harness::tools::desktop::share::candidates).await;
    match res {
        Ok(list) => {
            let rows: Vec<serde_json::Value> = list
                .into_iter()
                .map(|w| {
                    json!({
                        "window": w.id(),
                        "title": w.title,
                        "process": w.process,
                        "foreground": w.foreground,
                    })
                })
                .collect();
            Json(json!({"ok": true, "windows": rows})).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("读取窗口列表失败：{e}")})),
        )
            .into_response(),
    }
}

#[cfg(windows)]
#[derive(Deserialize)]
struct DesktopShareStartBody {
    window: String,
    #[serde(default)]
    ttl_secs: Option<u64>,
}

/// POST /api/desktop/share/start —— 本机开始共享一个窗口（需先启用远程访问）。
#[cfg(windows)]
async fn desktop_share_start(
    peer: PeerAddr,
    Json(body): Json<DesktopShareStartBody>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    if !is_loopback_peer(&peer) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "远程不能开始共享；请在主机本机的设置页操作"})),
        )
            .into_response();
    }
    if remote_token().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "请先启用远程访问，再共享窗口"})),
        )
            .into_response();
    }
    let window = body.window;
    let ttl = body
        .ttl_secs
        .unwrap_or(harness::tools::desktop::share::DEFAULT_TTL_SECS);
    let res = tokio::task::spawn_blocking(move || {
        harness::tools::desktop::share::start(&window, ttl)
    })
    .await;
    match res {
        Ok(Ok(target)) => {
            let secs = (target.expires_at - target.started_at) / 1000;
            tracing::info!(
                "本机开始共享窗口：{}（{}），{secs} 秒后自动停止",
                target.title,
                target.window
            );
            (StatusCode::OK, Json(desktop_share_status_json(true))).into_response()
        }
        Ok(Err(e)) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("共享任务失败：{e}")})),
        )
            .into_response(),
    }
}

/// POST /api/desktop/share/stop —— 停止共享，并向当前桌面会话发停止信号。
/// 本机回环可直接调用；远程必须在已启用远程访问（令牌闸门生效）时调用。
#[cfg(windows)]
async fn desktop_share_stop(peer: PeerAddr) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    if !is_loopback_peer(&peer) && remote_token().is_empty() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "远程访问未启用"})),
        )
            .into_response();
    }
    let had = harness::tools::desktop::share::stop();
    let _ = harness::tools::desktop::win::request_stop();
    (
        StatusCode::OK,
        Json(json!({"ok": true, "shareStopped": had, "inputStopped": true})),
    )
        .into_response()
}

/// GET /api/remote/desktop/frame —— 远程看屏：返回当前共享窗口的一帧 PNG。
/// 必须已启用远程访问（持有有效令牌由 remote_guard 保证）；没在共享时返回 404。
#[cfg(windows)]
async fn remote_desktop_frame() -> axum::response::Response {
    use axum::response::IntoResponse as _;
    if remote_token().is_empty() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "远程访问未启用"})),
        )
            .into_response();
    }
    let res = tokio::task::spawn_blocking(harness::tools::desktop::share::capture_frame).await;
    match res {
        Ok(Ok((bytes, _target))) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Ok(Err(e)) => {
            let code = if e.contains("没有正在共享") {
                StatusCode::NOT_FOUND
            } else if e.contains("已关闭") {
                StatusCode::GONE
            } else if e.contains("最小化") {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (code, Json(json!({"ok": false, "error": e}))).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("抓帧任务失败：{e}")})),
        )
            .into_response(),
    }
}

/// POST /api/remote/desktop/stop —— 远程停止当前桌面会话：停止共享 + 作废进行中的确认/输入。
#[cfg(windows)]
async fn remote_desktop_stop() -> axum::response::Response {
    use axum::response::IntoResponse as _;
    if remote_token().is_empty() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": "远程访问未启用"})),
        )
            .into_response();
    }
    let had = harness::tools::desktop::share::stop();
    let _ = harness::tools::desktop::win::request_stop();
    tracing::info!(
        "远程停止桌面会话：共享窗口{}；已通知正在进行的本机确认/桌面输入停止",
        if had { "已关闭" } else { "本来未共享" }
    );
    (
        StatusCode::OK,
        Json(json!({"ok": true, "shareStopped": had, "inputStopped": true})),
    )
        .into_response()
}

#[derive(Deserialize)]
struct MuteBody {
    #[serde(default)]
    project: String,
    #[serde(default, rename = "sessionId")]
    session_id: String,
    muted: bool,
}

/// POST /api/mute —— 静音 / 取消静音（按项目或会话）。存在 settings.json 数组里。
async fn set_mute(Json(body): Json<MuteBody>) -> impl IntoResponse {
    let key = if !body.session_id.trim().is_empty() {
        "muted_sessions"
    } else if !body.project.trim().is_empty() {
        "muted_projects"
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "需要 project 或 sessionId"})),
        );
    };
    let id = if key == "muted_sessions" {
        body.session_id.trim().to_string()
    } else {
        body.project.trim().to_string()
    };
    let mut merged = read_settings_json().as_object().cloned().unwrap_or_default();
    let mut list: Vec<String> = merged
        .get(key)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).map(str::to_string).collect())
        .unwrap_or_default();
    if body.muted {
        if !list.iter().any(|x| x == &id) {
            list.push(id);
        }
    } else {
        list.retain(|x| x != &id);
    }
    merged.insert(key.into(), json!(list));
    match persist_settings_file(&merged) {
        Ok(()) => (StatusCode::OK, Json(json!({"ok": true, "muted": body.muted}))),
        Err((code, msg)) => (code, Json(json!({"error": msg}))),
    }
}

/* ================== 头像：服务端一份，界面启动时同步 ================== */

/// 头像之前只存 WebView2 的 localStorage：清缓存、换机器、换个 WebView2 用户目录，
/// 头像就没了，而且没法从外部换一张（只能人在界面上点上传）。
/// 现在服务端留一份 `data/avatar/<role>.<ext>`，界面按版本号拉一次就够。
const AVATAR_EXTS: [(&str, &str); 5] = [
    ("webp", "image/webp"),
    ("gif", "image/gif"),
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("svg", "image/svg+xml"),
];

fn avatar_path(role: &str, ext: &str) -> String {
    format!("data/avatar/{role}.{ext}")
}

/// 版本 = 体积 + 修改时间的毫秒数。不做哈希：头像最大 8MB，
/// 每次启动都算一遍 sha256 不划算，体积+时间戳已经够判"换没换"。
fn avatar_version(role: &str) -> Option<String> {
    for (ext, _) in AVATAR_EXTS {
        let p = avatar_path(role, ext);
        if let Ok(md) = std::fs::metadata(&p) {
            let ms = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            return Some(format!("{ext}-{}-{ms}", md.len()));
        }
    }
    None
}

async fn avatar_manifest() -> impl IntoResponse {
    Json(json!({
        "assistant": avatar_version("assistant"),
        "user": avatar_version("user"),
    }))
}

async fn get_avatar(Path(role): Path<String>) -> impl IntoResponse {
    if role != "user" && role != "assistant" {
        return (StatusCode::BAD_REQUEST, "role 只有 user / assistant").into_response();
    }
    for (ext, ct) in AVATAR_EXTS {
        let p = avatar_path(&role, ext);
        if let Ok(bytes) = std::fs::read(&p) {
            return (
                [
                    (header::CONTENT_TYPE, HeaderValue::from_static(ct)),
                    (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
                ],
                bytes,
            )
                .into_response();
        }
    }
    StatusCode::NOT_FOUND.into_response()
}

/* ================== 台账：候选队列 + 已记实体 ================== */

#[derive(Deserialize)]
struct CandidateQuery {
    status: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct LedgerQuery {
    kind: Option<String>,
    q: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct DecideBody {
    decision: String,
}

async fn ledger_candidates(
    State(st): State<AppState>,
    Query(q): Query<CandidateQuery>,
) -> impl IntoResponse {
    let status = q.status.unwrap_or_else(|| "pending".into());
    let limit = q.limit.unwrap_or(30).clamp(1, 200);
    match st
        .bus
        .with_store(|s| s.fact_candidates(Some(status.as_str()), limit))
    {
        Ok(rows) => Json(json!({ "candidates": rows })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

async fn decide_candidate(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<DecideBody>,
) -> impl IntoResponse {
    let accept = body.decision == "accept";
    let now = harness::bus::now_ms();
    let status = if accept { "accepted" } else { "rejected" };
    match st.bus.with_store(|s| s.decide_candidate(&id, status, now)) {
        Ok(Some(row)) if accept => {
            let applied = st.bus.with_store(|s| {
                let patch = serde_json::from_str::<serde_json::Value>(&row.attrs)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                harness::core::ledger::apply_change(
                    s,
                    &row.kind,
                    &row.name,
                    &row.body,
                    &patch,
                    None,
                    "manual",
                    "人（台账页确认）",
                    // 人工确认来自界面，没有部门上下文：沿用实体原有的归属
                    "",
                    row.run_id.as_deref(),
                    now,
                )
            });
            match applied {
                Ok(entity) => Json(json!({ "ok": true, "entity": entity })).into_response(),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("采纳了但没写进台账：{e}"),
                )
                    .into_response(),
            }
        }
        Ok(Some(_)) => Json(json!({ "ok": true })).into_response(),
        Ok(None) => (StatusCode::CONFLICT, "这条已经处理过了").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

async fn ledger_entities(
    State(st): State<AppState>,
    Query(q): Query<LedgerQuery>,
) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(40).clamp(1, 200);
    match st.bus.with_store(|s| {
        let rows = s.entities(q.kind.as_deref(), q.q.as_deref(), limit)?;
        let mut out = Vec::new();
        for e in rows {
            let last = s.entity_events(&e.id, 1)?.into_iter().next();
            out.push((e, last));
        }
        Ok(out)
    }) {
        Ok(rows) => Json(json!({
            "entities": rows
                .into_iter()
                .map(|(e, last)| json!({ "entity": e, "last": last }))
                .collect::<Vec<_>>()
        }))
        .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

async fn ledger_flow(State(st): State<AppState>, Query(q): Query<LedgerQuery>) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(80).clamp(1, 400);
    // 事件里存的是 agent id；界面要显示"谁记的"，得把人名补上（没绑人就用岗位 id）
    let people: std::collections::HashMap<String, String> = st
        .bus
        .with_store(|s| s.accounts())
        .unwrap_or_default()
        .into_iter()
        .filter(|a| !a.agent_id.is_empty())
        .map(|a| (a.agent_id, a.name))
        .collect();
    match st.bus.with_store(|s| s.entity_flow(limit)) {
        Ok(rows) => Json(json!({
            "flow": rows
                .into_iter()
                .map(|(e, ev)| {
                    let by = people.get(&ev.actor).cloned().unwrap_or_else(|| ev.actor.clone());
                    json!({ "entity": e, "event": ev, "by": by })
                })
                .collect::<Vec<_>>()
        }))
        .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}


/* ================== 账号（人）与用量 ================== */

#[derive(Deserialize)]
struct UsageQuery {
    days: Option<usize>,
}

/// GET /api/accounts —— 人 ↔ Agent ↔ 部门的绑定关系。
async fn accounts_list(State(st): State<AppState>) -> impl IntoResponse {
    match st.bus.with_store(|s| s.accounts()) {
        Ok(rows) => Json(json!({ "accounts": rows })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

/// POST /api/accounts —— 新建或改名/改绑定。一个 Agent 同时只能绑一个账号。
async fn account_save(
    State(st): State<AppState>,
    Json(row): Json<harness::store::AccountRow>,
) -> impl IntoResponse {
    let row = match st.bus.with_store(|s| s.upsert_account(&row)) {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_REQUEST, format!("{e}")).into_response(),
    };
    // 账号绑了 Agent 时，部门以 Agent 的岗位部门为准（人坐在这个岗位上）
    if !row.agent_id.is_empty() {
        let cfg = st.team.snapshot();
        if let Some(a) = cfg.agents.iter().find(|a| a.id == row.agent_id) {
            if !a.dept.is_empty() && a.dept != row.department {
                let fixed = harness::store::AccountRow {
                    department: a.dept.clone(),
                    ..row.clone()
                };
                let _ = st.bus.with_store(|s| s.upsert_account(&fixed));
                return Json(json!({ "account": fixed })).into_response();
            }
        }
    }
    Json(json!({ "account": row })).into_response()
}

/// DELETE /api/accounts/{id}
async fn account_remove(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match st.bus.with_store(|s| s.delete_account(&id)) {
        Ok(gone) => Json(json!({ "ok": gone })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

/// GET /api/usage?days=30 —— 按天 + 按项目的用量（token / 轮次 / 成本）。
async fn usage(State(st): State<AppState>, Query(q): Query<UsageQuery>) -> impl IntoResponse {
    let days = q.days.unwrap_or(30).clamp(1, 365);
    match st.bus.with_store(|s| s.usage_summary(days)) {
        Ok(sum) => {
            // agent → 账号 → 人：用量页按人看，才谈得上"谁在花公司额度"。
            let accounts = st.bus.with_store(|s| s.accounts()).unwrap_or_default();
            let by_account: Vec<serde_json::Value> = sum
                .by_agent
                .iter()
                .map(|a| {
                    let hit = accounts.iter().find(|c| c.agent_id == a.agent);
                    let name = match hit {
                        Some(c) => c.name.clone(),
                        None if a.agent == "owner" => "董事长".to_string(),
                        None if a.agent == "main" => "主助理".to_string(),
                        None => a.agent.clone(),
                    };
                    json!({
                        "agent": a.agent,
                        "name": name,
                        "department": hit.map(|c| c.department.clone()).unwrap_or_default(),
                        "tasks": a.tasks,
                        "tokensIn": a.tokens_in,
                        "tokensOut": a.tokens_out,
                        "account": hit.map(|c| c.id.clone()).unwrap_or_default(),
                    })
                })
                .collect();
            let by_work: Vec<serde_json::Value> = sum
                .by_work
                .iter()
                .map(|w| {
                    let hit = accounts.iter().find(|c| c.agent_id == w.owner_agent);
                    let owner_name = match hit {
                        Some(c) => c.name.clone(),
                        None if w.owner_agent == "owner" => "董事长".to_string(),
                        None if w.owner_agent == "main" => "主助理".to_string(),
                        None => w.owner_agent.clone(),
                    };
                    json!({
                        "id": w.id,
                        "title": w.title,
                        "state": w.state,
                        "project": w.project,
                        "ownerAgent": w.owner_agent,
                        "ownerName": owner_name,
                        "runs": w.runs,
                        "tasks": w.tasks,
                        "tokensIn": w.tokens_in,
                        "tokensOut": w.tokens_out,
                        "costUsd": w.cost_usd,
                    })
                })
                .collect();
            Json(json!({
                "days": sum.days,
                "projects": sum.projects,
                "byAccount": by_account,
                "byWork": by_work,
                "unattributed": sum.unattributed,
            }))
            .into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}
/* ================== 工作项（工单） ================== */

#[derive(Deserialize)]
struct WorkQuery {
    project: Option<String>,
    state: Option<String>,
    limit: Option<usize>,
}

/// GET /api/work —— 工作项列表（在做 > 待办 > 已结束）。
async fn work_list(State(st): State<AppState>, Query(q): Query<WorkQuery>) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(60).clamp(1, 200);
    match st.bus.with_store(|s| {
        s.work_items(q.project.as_deref(), q.state.as_deref(), limit)
    }) {
        Ok(items) => Json(json!({ "items": items })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

/// POST /api/work —— 新建/更新一条工作项。界面建的和 Agent 建的是同一张表。
async fn work_add(
    State(st): State<AppState>,
    Json(mut row): Json<harness::store::WorkItemRow>,
) -> impl IntoResponse {
    // 界面上登记的就是董事长本人（还没有多用户登录），审计里要能和人对应上。
    if row.opened_by.trim().is_empty() {
        row.opened_by = "owner".to_string();
    }
    match st.bus.with_store(|s| s.upsert_work_item(&row)) {
        Ok(item) => Json(json!({ "item": item })).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("{e}")).into_response(),
    }
}

/// POST /api/work/{id}/done —— 收工。
async fn work_done(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let now = harness::store::now_ms();
    match st.bus.with_store(|s| s.finish_work_item(&id, now, "owner")) {
        Ok(Some(item)) => Json(json!({ "item": item })).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "没有这件工作项（或者它已经完成了）").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

#[derive(Deserialize)]
struct WorkDecisionBody {
    state: String,
    #[serde(default)]
    by: Option<String>,
    #[serde(default)]
    open_ask: Option<String>,
}

/// POST /api/work/{id}/decision —— 接受、拒绝、阻塞、等人或归档提议工单。
async fn work_decision(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<WorkDecisionBody>,
) -> impl IntoResponse {
    let by = body.by.unwrap_or_else(|| "owner".to_string());
    let open_ask = body.open_ask.unwrap_or_default();
    match st
        .bus
        .with_store(|s| s.decide_work_item(&id, &body.state, &by, &open_ask))
    {
        Ok(Some(item)) => Json(json!({ "item": item })).into_response(),
        Ok(None) => (StatusCode::NOT_FOUND, "没有这件工作项，或者它已经是终态").into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("{e}")).into_response(),
    }
}

async fn work_decisions(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let rows = st
        .bus
        .with_store(|s| s.work_decisions(Some(&id), 100))
        .unwrap_or_default();
    Json(json!({ "decisions": rows }))
}

/// GET /api/work/{id}/changes —— 待验收工单对应的那一轮改了什么文件。
///
/// 复用已有的写盘快照生成净 Diff（改前内容 → 当前工作区），不另建一套版本库。
async fn work_changes(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let (item, decisions) = match st.bus.with_store(|s| {
        let items = s.work_items(None, None, 200)?;
        let decisions = s.work_decisions(Some(&id), 100)?;
        Ok::<_, harness::store::StoreError>((items.into_iter().find(|w| w.id == id), decisions))
    }) {
        Ok(v) => v,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    };
    let Some(item) = item else {
        return (StatusCode::NOT_FOUND, "没有这件工作项").into_response();
    };
    if let Some(ws) = st.ws.clone() {
        // 优先取最近一次「提交验收」所在的运行；老数据/手工登记再退回最近带 run_id 的决策或登记轮。
        let run_id = decisions
            .iter()
            .find(|d| d.to_state == "review" && !d.run_id.trim().is_empty())
            .map(|d| d.run_id.trim().to_string())
            .or_else(|| {
                decisions
                    .iter()
                    .find(|d| !d.run_id.trim().is_empty())
                    .map(|d| d.run_id.trim().to_string())
            })
            .or_else(|| {
                item.created_from_run
                    .clone()
                    .map(|r| r.trim().to_string())
                    .filter(|r| !r.is_empty())
            });
        let Some(run_id) = run_id else {
            return Json(json!({
                "workId": id,
                "runId": "",
                "snapshotCount": 0,
                "files": [],
                "additions": 0,
                "deletions": 0,
                "truncated": false,
                "revertible": false,
                "notes": ["这件工单还没有关联到具体运行，无法展示改动。"],
            }))
            .into_response();
        };
        let rid = run_id.clone();
        let changes = match tokio::task::spawn_blocking(move || ws.changes_of_run(&rid)).await {
            Ok(c) => c,
            Err(e) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("读取本轮改动失败：{e}"),
                )
                    .into_response()
            }
        };
        let mut body = serde_json::to_value(&changes).unwrap_or_else(|_| json!({}));
        if let Some(obj) = body.as_object_mut() {
            obj.insert("workId".into(), json!(id));
        }
        return Json(body).into_response();
    }
    Json(json!({
        "workId": id,
        "runId": "",
        "snapshotCount": 0,
        "files": [],
        "additions": 0,
        "deletions": 0,
        "truncated": false,
        "revertible": false,
        "notes": ["当前没有工作区（工具未启用），无法读取改动。"],
    }))
    .into_response()
}

/// GET /api/approval-rules —— 已落库的精确批准 / 拒绝规则（只读审计）。
async fn approval_rules(State(st): State<AppState>) -> impl IntoResponse {
    let rows = st.bus.with_store(|s| s.approval_rules()).unwrap_or_default();
    Json(json!({ "rules": rows }))
}

/// 规则变更同时写台账事件：当前规则列表是物化视图，流水页保留谁在什么时候放行 / 拒绝 / 撤销。
fn audit_approval_rule(
    bus: &EventBus,
    rule_key: &str,
    tool_name: &str,
    identity: &str,
    action: &str,
    body: &str,
    source: &str,
    actor: &str,
) {
    let now = harness::bus::now_ms();
    let patch = harness::core::ledger::approval_rule_patch(rule_key, tool_name, identity, action);
    let _ = bus.with_store(|s| {
        harness::core::ledger::apply_change(
            s,
            "审批规则",
            &harness::core::ledger::approval_rule_entity_name(tool_name, identity),
            body,
            &patch,
            Some(action),
            source,
            actor,
            "",
            None,
            now,
        )
    });
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalRuleDeleteBody {
    rule_key: String,
}

/// DELETE /api/approval-rules —— 撤销一条长期批准 / 拒绝规则。
///
/// 当前规则行删除后，台账仍保留一条撤销事件；下次同类动作会重新走审批或拒绝判断。
async fn approval_rule_remove(
    State(st): State<AppState>,
    Json(body): Json<ApprovalRuleDeleteBody>,
) -> impl IntoResponse {
    let rule_key = body.rule_key.trim().to_string();
    if rule_key.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "ruleKey 不能为空"}))).into_response();
    }
    let old = st
        .bus
        .with_store(|s| s.approval_rule(&rule_key))
        .unwrap_or_default();
    match st.bus.with_store(|s| s.delete_approval_rule(&rule_key)) {
        Ok(true) => {
            if let Some(row) = &old {
                audit_approval_rule(
                    &st.bus,
                    &row.rule_key,
                    &row.tool_name,
                    &row.identity,
                    "revoked",
                    "撤销长期规则",
                    "manual",
                    "用户（流水页撤销）",
                );
            }
            (StatusCode::OK, Json(json!({"ok": true, "ruleKey": rule_key}))).into_response()
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "没有这条规则（可能已经撤销）"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("撤销规则失败：{e}")})),
        )
            .into_response(),
    }
}

/* ================== 知识库 ================== */

#[derive(Deserialize)]
struct KbAddBody {
    title: String,
    text: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    project: String,
}

#[derive(Deserialize)]
struct KbQuery {
    q: Option<String>,
    limit: Option<usize>,
}

async fn kb_docs_list(State(st): State<AppState>, Query(q): Query<KbQuery>) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    match st.bus.with_store(|s| s.kb_docs(limit)) {
        Ok(docs) => Json(json!({ "docs": docs })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

async fn kb_add(State(st): State<AppState>, Json(body): Json<KbAddBody>) -> impl IntoResponse {
    let title = body.title.trim().to_string();
    if title.is_empty() || body.text.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, "title 与 text 不能为空").into_response();
    }
    if body.text.chars().count() > 200_000 {
        return (StatusCode::PAYLOAD_TOO_LARGE, "单份文档超过 20 万字").into_response();
    }
    let now = harness::bus::now_ms();
    let (doc, chunks) = harness::tools::kb::build_doc(
        &title,
        &body.text,
        body.source.trim(),
        body.project.trim(),
        now,
    );
    match st.bus.with_store(|s| s.kb_put_doc(&doc, &chunks)) {
        Ok(n) => Json(json!({ "ok": true, "doc": doc, "chunks": n })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

async fn kb_remove(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match st.bus.with_store(|s| s.kb_delete(&id)) {
        Ok(true) => Json(json!({ "ok": true })).into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "没有这份文档").into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

async fn kb_search(State(st): State<AppState>, Query(q): Query<KbQuery>) -> impl IntoResponse {
    let query = q.q.unwrap_or_default();
    let limit = q.limit.unwrap_or(6).clamp(1, 20);
    if query.trim().is_empty() {
        return Json(json!({ "hits": [] })).into_response();
    }
    match st.bus.with_store(|s| s.kb_search(query.trim(), limit)) {
        Ok(hits) => Json(json!({ "hits": hits })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")).into_response(),
    }
}

#[derive(serde::Deserialize)]
struct AvatarBody {
    data_url: String,
}

/// 上传头像（data URL）。空串 = 删掉这张、回内置默认。
async fn put_avatar(Path(role): Path<String>, Json(body): Json<AvatarBody>) -> impl IntoResponse {
    if role != "user" && role != "assistant" {
        return (StatusCode::BAD_REQUEST, "role 只有 user / assistant").into_response();
    }
    // 先清旧格式：同一角色只留一份，不然 webp 传了、旧 png 还在，读到的会是旧图。
    for (ext, _) in AVATAR_EXTS {
        let _ = std::fs::remove_file(avatar_path(&role, ext));
    }
    let data_url = body.data_url.trim();
    if data_url.is_empty() {
        return Json(json!({ "ok": true, "version": null })).into_response();
    }
    let Some((meta, b64)) = data_url.split_once(',') else {
        return (StatusCode::BAD_REQUEST, "不是 data URL").into_response();
    };
    if !meta.starts_with("data:image/") {
        return (StatusCode::BAD_REQUEST, "视频头像已停用，只收图片（GIF / WebP 动图）")
            .into_response();
    }
    let ext = match meta {
        m if m.contains("image/webp") => "webp",
        m if m.contains("image/gif") => "gif",
        m if m.contains("image/png") => "png",
        m if m.contains("svg") => "svg",
        _ => "jpg",
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
        return (StatusCode::BAD_REQUEST, "base64 解不开").into_response();
    };
    if bytes.len() > 8 * 1024 * 1024 {
        return (StatusCode::PAYLOAD_TOO_LARGE, "头像请选 8MB 以内").into_response();
    }
    if let Err(e) = std::fs::create_dir_all("data/avatar") {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("建目录失败：{e}")).into_response();
    }
    if let Err(e) = std::fs::write(avatar_path(&role, ext), &bytes) {
        return (StatusCode::INTERNAL_SERVER_ERROR, format!("写文件失败：{e}")).into_response();
    }
    Json(json!({ "ok": true, "version": avatar_version(&role) })).into_response()
}

/// 窗口信息转 JSON。三个字段缺一不可：只给数字等于把"这是猜的"藏起来，
/// 而折叠算错窗口的代价是 400 或者白折掉信息。
fn window_json(w: &WindowInfo) -> serde_json::Value {
    json!({
        "tokens": w.tokens,
        "source": w.source,
        "probed": w.probed,
    })
}

/// GET /api/model/health —— **真的去敲一次模型端点**。
///
/// 为什么必须有这个接口：顶栏原来那个「已连接」标的是 WebSocket 通不通，
/// 和模型一点关系都没有。于是端点填错、LM Studio 没开、端口不是默认的 1234，
/// 界面照样一片绿 —— 用户看到的是「连上了」，实际第一次派活就报错。
/// 这个接口宁可说「没连上 + 为什么」，也不许猜。
///
/// 探测超时固定 4s（不跟 HARNESS_LLM_TIMEOUT_SECS 走）：人点一下要立刻有结论，
/// 挂在一个 120s 的请求超时上，界面就会一直转圈，比报错更难受。
async fn model_health(State(st): State<AppState>) -> impl IntoResponse {
    let Some(client) = st.llm.clone() else {
        return Json(json!({
            "engine": st.engine,
            "configured": false,
            "ok": false,
            "reason": "当前没有接任何模型端点",
            "baseUrl": null,
            "model": null,
            "protocol": null,
            "models": [],
            "latencyMs": null,
            "contextWindow": null,
            "profile": null,
            "fallbacks": [],
        }));
    };

    // 每次探测都重新读一遍配置：设置里换过端点，这里必须跟着变，
    // 否则徽章会一直报旧端点的状态（又是一次"假状态"）。
    let mut probe_cfg = client.config();
    probe_cfg.timeout = std::time::Duration::from_secs(4);
    let profile = client.profile();
    let base_url = probe_cfg.base_url.clone();
    let model = probe_cfg.model.clone();
    let protocol = probe_cfg.protocol.as_str();
    let fallbacks = fallback_chain_json(&client, &probe_cfg);

    let t0 = std::time::Instant::now();
    let ms = |t0: std::time::Instant| t0.elapsed().as_millis() as u64;

    // 顺手把窗口和"会不会发工具调用"一起问出来，**并行**：这个接口存在的意义
    // 就是让人点一下立刻有结论，三个请求串起来等会让"刷新"变成 7 秒。
    let (result, win, ts) = tokio::join!(
        async {
            match harness::core::llm::LlmClient::new(probe_cfg) {
                Ok(c) => c.probe().await,
                Err(e) => Err(e),
            }
        },
        client.detect_window(),
        client.detect_tool_support(),
    );
    let window = window_json(&win);
    let tools = json!({ "supported": ts.supported, "source": ts.source });

    match result {
        Ok(models) => Json(json!({
            "engine": st.engine,
            "configured": true,
            "ok": true,
            "reason": null,
            "baseUrl": base_url,
            "model": model,
            "protocol": protocol,
            // 端点报出来的模型清单。空数组 = 端点通了但没加载模型，
            // 这种情况下第一轮会失败，所以要如实带出去让界面提示
            "models": models,
            "latencyMs": ms(t0),
            "contextWindow": window,
            "contextUsed": client.last_prompt_tokens(),
            "modelTools": tools,
            "profile": profile,
            "fallbacks": fallbacks,
        })),
        Err(e) => Json(json!({
            "engine": st.engine,
            "configured": true,
            "ok": false,
            "reason": e.to_string(),
            "baseUrl": base_url,
            "model": model,
            "protocol": protocol,
            "models": [],
            "latencyMs": ms(t0),
            // 端点都不通时窗口多半也问不到，但那可能是另一个接口还活着
            //（比如 /v1 挂了而 /api/v0 正常），所以照样带出去，不吞掉。
            "contextWindow": window,
            "contextUsed": client.last_prompt_tokens(),
            "modelTools": tools,
            "profile": profile,
            "fallbacks": fallbacks,
        })),
    }
}

/// POST /api/model/probe —— 用**请求体里的配置**去敲一次端点。
///
/// 为什么不能复用 `/api/model/health`：那个接口测的是「正在生效」的配置。
/// 用户在设置里把端点改成自己的端口、点「测试连接」，如果测的还是老配置，
/// 界面上就会出现"明明填对了却说连不上"（或者更糟：填错了还说连上了）。
/// 一个探测按钮只要不测它旁边那个输入框，它就是在骗人。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProbeBody {
    base_url: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
    /// 协议（openai / anthropic）。不传就沿用当前生效的那个 ——
    /// 只测端点不测协议，等于漏测最容易出问题的一半。
    protocol: Option<String>,
}

async fn model_probe(State(st): State<AppState>, Json(body): Json<ProbeBody>) -> impl IntoResponse {
    // 以正在生效的配置为底，只覆盖表单里填了的项 —— 用户改了端点没改模型名时，
    // 模型名该沿用当前的，而不是被清成占位值
    let mut cfg = match st.llm.as_ref() {
        Some(c) => c.config(),
        None => LlmConfig::local(DEFAULT_MODEL),
    };
    if let Some(u) = body
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cfg.base_url = u.trim_end_matches('/').to_string();
    }
    if let Some(m) = body
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cfg.model = m.to_string();
    }
    if let Some(k) = body
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cfg.api_key = Some(k.to_string());
    }
    if let Some(p) = body
        .protocol
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cfg.protocol = harness::core::llm::Protocol::parse(p);
    }
    cfg.timeout = std::time::Duration::from_secs(6);

    let base_url = cfg.base_url.clone();
    let model = cfg.model.clone();
    let protocol = cfg.protocol.as_str();
    let profile = harness::core::llm::ModelProfile::for_model(&cfg.model, cfg.protocol);
    let t0 = std::time::Instant::now();
    // 「测端点」和「问窗口」一起做：人点这一下就是想知道"这条配置能用吗、
    // 能用多少上下文"，分两次点没有意义。顺带问一句工具调用 —— 设置面板里
    // 切到 gemma3 这种模板没有 tools 段的模型时，当场就该看见这句话，
    // 而不是等任务被打回三次才起疑。
    let (result, win, ts) = match LlmClient::new(cfg) {
        Ok(c) => {
            let (r, w, t) = tokio::join!(c.probe(), c.detect_window(), c.detect_tool_support());
            (r, w, t)
        }
        Err(e) => (
            Err(e),
            WindowInfo::fallback(),
            harness::core::llm::ToolSupport {
                supported: None,
                source: "端点没连上，没法判断".into(),
            },
        ),
    };
    let latency = t0.elapsed().as_millis() as u64;
    let window = window_json(&win);
    let tools = json!({ "supported": ts.supported, "source": ts.source });

    match result {
        Ok(models) => Json(json!({
            "ok": true,
            "reason": null,
            "baseUrl": base_url,
            "model": model,
            "protocol": protocol,
            "models": models,
            "latencyMs": latency,
            "contextWindow": window,
            "modelTools": tools,
            "profile": profile,
            "fallbacks": [],
        })),
        Err(e) => Json(json!({
            "ok": false,
            "reason": e.to_string(),
            "baseUrl": base_url,
            "model": model,
            "protocol": protocol,
            "models": [],
            "latencyMs": latency,
            "contextWindow": window,
            "modelTools": tools,
            "profile": profile,
            "fallbacks": [],
        })),
    }
}

/// 某个 run 在工作区里留下了哪些快照（能不能回滚、能撤哪几个文件）。
///
/// 单独给一个查询接口而不是塞进 `/api/latest`：回滚是**事后**动作，
/// 用户可能在刷新页面之后才决定撤销，那时候手上只有一个 runId。
async fn snapshots(State(st): State<AppState>, Path(run_id): Path<String>) -> impl IntoResponse {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error": "当前没有工作区（工具未启用），因此没有可回滚的改动"})),
        );
    };
    let list = tokio::task::spawn_blocking(move || ws.snapshots_of(&run_id))
        .await
        .unwrap_or_default();
    let items: Vec<serde_json::Value> = list
        .iter()
        .map(|m| {
            json!({
                "snapshotId": m.id,
                "reason": m.reason,
                "paths": m.paths(),
                "bytes": m.total_bytes(),
                "revertible": m.revertible,
                "atMs": m.at_ms,
            })
        })
        .collect();
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "snapshots": items })),
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RollbackBody {
    run_id: String,
}

/// 把一次 run 的写盘撤回来。
///
/// 几个刻意的选择：
/// - **逆序应用**（在 `Workspace::rollback_run` 里做）：同一个文件被改过两次时，
///   正序会把中间版本当成原始版本留下。
/// - **回滚事件挂到被回滚的 run 上**，而不是新开一个 run —— 时间线要能连起来看
///   "它当时改了什么、后来又撤了"。
/// - 没有可撤的东西时返回 200 + 空报告，不返回 404：对用户来说
///   "撤了个寂寞"和"没找到"是一回事，但前者更好解释。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClarifyBody {
    clarify_id: String,
    answer: String,
}

/// 回答一次追问。
///
/// 为什么除了 WS 还留一个 HTTP 口：**脚本没法"点输入框"**。
/// 端到端测试要证明"答案真的进了第二版拆解 prompt"，就只能走这条能脚本化的路；
/// 而 UI 走 WS（和审批一致，省一次请求）。
///
/// 不认识 / 已超时的单子返回 409 而不是静默 200：前端得知道"你打的这段没人收"，
/// 否则会出现"我明明答了，它却按假设做了"这种完全查不出原因的现象。
async fn answer_clarify(
    State(st): State<AppState>,
    Json(body): Json<ClarifyBody>,
) -> impl IntoResponse {
    let id = body.clarify_id.trim().to_string();
    if id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "clarifyId 不能为空"})),
        );
    }
    if body.answer.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(
                json!({"ok": false, "error": "答案不能为空（想跳过就别答，超时后会自动按假设继续）"}),
            ),
        );
    }
    let ok = st.clarifier.resolve(&id, &body.answer);
    if !ok {
        tracing::warn!("追问 {id} 已不在等待中（超时或重复提交），本次答案被丢弃");
        return (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "error": "这次追问已经结束（可能超时了），答案没有被采用"})),
        );
    }
    (StatusCode::OK, Json(json!({"ok": true, "clarifyId": id})))
}

/// 叫停当前这一轮。
///
/// 三件事必须**按顺序**一次做完，少一件"停止"就是坏的：
///  1. 发取消信号 —— 编排器在下一个检查点收尾，正常写 summary、释放串行锁；
///  2. 作废还挂着的审批单 —— 否则那条链要等满 180s 才肯往下走；
///  3. 清掉还挂着的追问单 —— 否则 `select!` 丢掉的 future 会留下永久残留。
///
/// 返回 202 而不是 200：此刻只是"已受理"，整轮还没真正收尾。
/// 前端要等 `run.cancelled` 事件才算结束。
async fn cancel_run(State(st): State<AppState>) -> impl IntoResponse {
    let handle = st.cancel_slot.lock().unwrap().clone();
    let Some(handle) = handle else {
        return (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "error": "当前没有在跑的任务"})),
        );
    };
    handle.cancel();
    let approvals = st.broker.cancel_all();
    let clarifies = st.clarifier.cancel_all();
    // 叫停 = 现在别跑了。队列里那些还没开始的也一起丢掉 ——
    // 否则用户点了停止，几秒后又自己跑起来了，比不听话更吓人。
    let dropped = {
        let mut q = match st.queue.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let n = q.len();
        q.clear();
        n
    };    tracing::info!(
        "用户叫停本轮：作废 {approvals} 张审批单 / {clarifies} 张追问单 / 清掉 {dropped} 条排队"
    );
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ok": true,
            "accepted": true,
            "cancelledApprovals": approvals,
            "cancelledClarifications": clarifies,
            "clearedQueue": dropped,
            "note": "已受理，正在收尾。已经写下的文件不会自动撤销。"
        })),
    )
}

/// 用户从对话里删除某一轮。
///
/// 软删除：只把 runs.hidden_at 打上时间戳，事件、任务、经验都保留。
/// 这样刷新/重启后 `turns_of` 不会再返回它，但审计和已经被学到的经验不会凭空消失。
async fn hide_run(State(st): State<AppState>, Path(run_id): Path<String>) -> impl IntoResponse {
    let run_id = run_id.trim().to_string();
    if run_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "runId 不能为空"})),
        );
    }
    match st.bus.with_store(|s| s.hide_run(&run_id)) {
        Ok(true) => (
            StatusCode::OK,
            Json(json!({"ok": true, "runId": run_id, "hidden": true})),
        ),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这一轮，或已经删过了"})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("删除失败：{e}")})),
        ),
    }
}

/// 用户从某一轮开始把后面的对话全部舍弃（编辑重发）。
///
/// 一次数据库更新里按 `started_at` 截断，避免前端逐条 hide 时漏掉几条，
/// 出现"这句之后还在"的残句。
async fn truncate_session(
    State(st): State<AppState>,
    Path(session): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    let run_id = body
        .get("runId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if run_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "runId 不能为空"})),
        );
    }
    match st.bus.with_store(|s| s.hide_runs_from(&session, &run_id)) {
        Ok(n) => (
            StatusCode::OK,
            Json(json!({"ok": true, "dropped": n, "runId": run_id})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("截断失败：{e}")})),
        ),
    }
}

/// 读某一轮的交付文档。
///
/// 只按 run_id 取，**不接路径**。文件在保留目录里，工具层看不见它，
/// 所以这个接口是它唯一的对外出口；一旦允许传路径，就等于给了一条读任意文件的旁路。
async fn deliverable(
    State(st): State<AppState>,
    Path(run_id): Path<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(d) = st.deliverables.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区，因此没有交付文档"})),
        );
    };
    if !valid_read_key(&run_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "runId 不合法"})),
        );
    }
    match d.read(&run_id) {
        Ok(content) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "runId": run_id,
                "path": d.rel_path(&run_id).unwrap_or_default(),
                "bytes": content.len(),
                "content": content,
            })),
        ),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

/// 某一轮交付物保留的历史版本（旧 → 新），形如 `["run_x:v1", "run_x:v2"]`。
///
/// 平时是空的：一轮只在收尾写一次。不为空说明这个 run 被重写过
/// （重跑 / 修订），旧版都归档在保留目录里，用 `GET /api/deliverables/run_x:vN` 读。
async fn deliverable_versions(
    State(st): State<AppState>,
    Path(run_id): Path<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(d) = st.deliverables.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区，因此没有交付文档"})),
        );
    };
    if !valid_run_id(&run_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "runId 不合法"})),
        );
    }
    match d.list_versions(&run_id) {
        Ok(versions) => (
            StatusCode::OK,
            Json(json!({"ok": true, "runId": run_id, "versions": versions})),
        ),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

/// 交付物的口播讲稿：同 [`deliverable`] 的取数路径（只按 run_id，不接路径），
/// 内容过一遍 [`harness::core::speech::spoken_text`] 去掉 markdown 符号噪音。
/// 前端拿它喂 speechSynthesis 朗读，或直接给人照着念。
async fn deliverable_speech(
    State(st): State<AppState>,
    Path(run_id): Path<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(d) = st.deliverables.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区，因此没有交付文档"})),
        );
    };
    if !valid_read_key(&run_id) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "runId 不合法"})),
        );
    }
    match d.read(&run_id) {
        Ok(content) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "runId": run_id,
                "bytes": content.len(),
                "speech": harness::core::speech::spoken_text(&content),
            })),
        ),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

/* ================================================================== *
 * 工作区文件树与预览
 *
 * 只读接口，路径一律过 `Workspace::resolve`：绝对路径、`..`、`.harness` 下的保留区
 * 都被沙箱挡住。前端拿到的是一份扁平清单（带 path），自己折成树 ——
 * 服务端不递归吐嵌套 JSON，是为了让"某个目录展开/收起"不必再请求一次。
 * ================================================================== */

const TREE_MAX_ENTRIES: usize = 500;
const TREE_MAX_DEPTH: usize = 4;
const PREVIEW_MAX_CHARS: usize = 60_000;

fn walk_tree(
    ws: &harness::tools::Workspace,
    rel: &str,
    depth: usize,
    out: &mut Vec<serde_json::Value>,
    truncated: &mut bool,
) {
    if depth > TREE_MAX_DEPTH || *truncated {
        return;
    }
    let abs = match ws.resolve(if rel.is_empty() { "." } else { rel }) {
        Ok(p) => p,
        Err(_) => return,
    };
    let Ok(rd) = std::fs::read_dir(&abs) else {
        return;
    };
    let mut rows: Vec<(String, bool, u64)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name.eq_ignore_ascii_case(".harness") {
                return None;
            }
            let meta = e.metadata().ok()?;
            Some((
                name,
                meta.is_dir(),
                if meta.is_dir() { 0 } else { meta.len() },
            ))
        })
        .collect();
    rows.sort_by(|a, b| (b.1, a.0.to_lowercase()).cmp(&(a.1, b.0.to_lowercase())));
    for (name, is_dir, size) in rows {
        if out.len() >= TREE_MAX_ENTRIES {
            *truncated = true;
            return;
        }
        let child = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        out.push(json!({
            "path": child,
            "name": name,
            "dir": is_dir,
            "size": size,
        }));
        if is_dir {
            walk_tree(ws, &child, depth + 1, out, truncated);
        }
    }
}

async fn workspace_tree(
    State(st): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区（工具未启用）"})),
        );
    };
    let rel = q
        .get("path")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let rel = rel.trim_matches('/').trim_matches('\\').to_string();
    tracing::debug!("工作区文件树请求：path={rel:?}");
    let dir = match ws.resolve(if rel.is_empty() { "." } else { &rel }) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": e.to_string()})),
            )
        }
    };
    if !dir.is_dir() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "这个路径不是目录"})),
        );
    }
    let mut entries = Vec::new();
    let mut truncated = false;
    walk_tree(&ws, &rel, 0, &mut entries, &mut truncated);
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "root": ws.root_display(),
            "path": rel,
            "entries": entries,
            "truncated": truncated,
        })),
    )
}

#[derive(Debug, Deserialize)]
struct ProjectNewBody {
    name: String,
}

/// POST /api/projects/new —— 在工作区根下新建一个项目目录。
///
/// 项目不是另一套工作区：它是工作区里的一个顶层目录。这样 fs.* 的沙箱根
/// 不用动，项目之间也不会互相看到对方的文件。
async fn project_new(
    State(st): State<AppState>,
    Json(body): Json<ProjectNewBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区（工具未启用）"})),
        );
    };
    let name = body.name.trim();
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "项目名不能为空"})),
        );
    }
    if name.chars().count() > 48 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "项目名最多 48 字"})),
        );
    }
    if name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains('*')
        || name.contains('?')
        || name.contains('"')
        || name.contains('<')
        || name.contains('>')
        || name.contains('|')
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "项目名不能含路径分隔符或 Windows 保留字符"})),
        );
    }
    let dir = ws.root().join(name);
    match std::fs::create_dir(&dir) {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({"ok": true, "name": name, "path": name})),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "error": format!("项目「{name}」已经存在")})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("新建项目失败：{e}")})),
        ),
    }
}

/// POST /api/projects/open —— 原生目录选择框。
///
/// 只接受工作区根内的目录：fs.* 的沙箱边界不因为"选了一个盘"就放宽。
/// 选到根外时明确报错，别让用户以为项目已经能读写。
async fn project_open(State(st): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区（工具未启用）"})),
        );
    };
    let root = ws.root().to_path_buf();
    let picked = tokio::task::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_title("选择一个项目目录")
            .set_directory(&root)
            .pick_folder()
    })
    .await
    .ok()
    .flatten();
    let Some(picked) = picked else {
        return (
            StatusCode::OK,
            Json(json!({"ok": false, "error": "已取消" })),
        );
    };
    let picked = match std::fs::canonicalize(&picked) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": format!("读不到这个目录：{e}")})),
            )
        }
    };
    if picked == ws.root() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "工作区根不能直接当项目；请选一个子文件夹"})),
        );
    }
    let Ok(rel) = picked.strip_prefix(ws.root()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "error": "这个目录在工作区根之外。先「新建项目」，或把文件夹放到工作区根里再打开。"
            })),
        );
    };
    let name = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    (
        StatusCode::OK,
        Json(json!({"ok": true, "name": name, "path": name, "root": ws.root_display()})),
    )
}

#[derive(Deserialize)]
struct ProjectPathBody {
    name: String,
}

#[derive(Deserialize)]
struct ProjectRenameBody {
    from: String,
    to: String,
}

/// 工作区目录名只能是工作区根下的一层目录：不给穿越、不给盘符。
fn clean_project_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("项目名不能为空".into());
    }
    if name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains("..")
        || name.chars().any(|c| c.is_control())
    {
        return Err("项目名不能含路径分隔符、.. 或控制字符".into());
    }
    Ok(name.to_string())
}

/// 把一个工作区目录移进隐藏目录。归档/删除都不物理抹掉文件。
fn move_project_dir(
    ws: &harness::tools::Workspace,
    name: &str,
    bucket: &str,
    stamp: i64,
) -> Result<String, String> {
    let src = ws.root().join(name);
    if !src.is_dir() {
        return Err(format!("工作区「{name}」不存在"));
    }
    let bucket_dir = ws.root().join(bucket);
    std::fs::create_dir_all(&bucket_dir).map_err(|e| format!("建 {bucket} 失败：{e}"))?;
    let target = bucket_dir.join(format!("{name}-{stamp}"));
    std::fs::rename(&src, &target).map_err(|e| format!("移动「{name}」失败：{e}"))?;
    Ok(target.to_string_lossy().to_string())
}

async fn project_rename(
    State(st): State<AppState>,
    Json(body): Json<ProjectRenameBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区"})),
        );
    };
    let (from, to) = match (clean_project_name(&body.from), clean_project_name(&body.to)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": e})),
            )
        }
    };
    if from == "main" || to == "main" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "main 是默认主工作区，不能改名"})),
        );
    }
    let src = ws.root().join(&from);
    let dst = ws.root().join(&to);
    if !src.is_dir() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": format!("工作区「{from}」不存在")})),
        );
    }
    if dst.exists() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "error": format!("「{to}」已经存在")})),
        );
    }
    if let Err(e) = std::fs::rename(&src, &dst) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("重命名失败：{e}")})),
        );
    }
    let moved = st
        .bus
        .with_store(|s| s.rename_session_project(&from, &to))
        .unwrap_or(0);
    (
        StatusCode::OK,
        Json(json!({"ok": true, "name": to, "sessions": moved})),
    )
}

async fn project_reveal(
    State(st): State<AppState>,
    Json(body): Json<ProjectPathBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区"})),
        );
    };
    let name = match clean_project_name(&body.name) {
        Ok(n) => n,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": e})),
            )
        }
    };
    let dir = ws.root().join(&name);
    if !dir.is_dir() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": format!("工作区「{name}」不存在")})),
        );
    }
    match std::process::Command::new("explorer.exe").arg(&dir).spawn() {
        Ok(_) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("打不开资源管理器：{e}")})),
        ),
    }
}

async fn project_archive(
    State(st): State<AppState>,
    Json(body): Json<ProjectPathBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区"})),
        );
    };
    let name = match clean_project_name(&body.name) {
        Ok(n) => n,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": e})),
            )
        }
    };
    if name == "main" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "main 是默认主工作区，不能归档"})),
        );
    }
    match move_project_dir(&ws, &name, ".archive", harness::bus::now_ms()) {
        Ok(path) => {
            // 目录走了，会话别再挂着这个已经不存在的项目名
            let _ = st.bus.with_store(|s| s.rename_session_project(&name, ""));
            (StatusCode::OK, Json(json!({"ok": true, "path": path})))
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn project_delete(
    State(st): State<AppState>,
    Json(body): Json<ProjectPathBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区"})),
        );
    };
    let name = match clean_project_name(&body.name) {
        Ok(n) => n,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": e})),
            )
        }
    };
    if name == "main" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "main 是默认主工作区，不能删除"})),
        );
    }
    match move_project_dir(&ws, &name, ".trash", harness::bus::now_ms()) {
        Ok(path) => {
            // 同归档：删了目录就把会话从项目名上摘下来
            let _ = st.bus.with_store(|s| s.rename_session_project(&name, ""));
            (StatusCode::OK, Json(json!({"ok": true, "path": path})))
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

#[derive(Deserialize)]
struct CronCreateBody {
    title: String,
    prompt: String,
    #[serde(default = "default_project")]
    project: String,
    cron: String,
    #[serde(default)]
    timezone: String,
    /// 单次运行超时上限（秒）。缺省/0 = 默认 600；范围 30–7200。
    #[serde(default)]
    timeout_secs: Option<u64>,
}

/// 定时任务默认单次超时：10 分钟（与 Alma 的默认一致）。
const CRON_DEFAULT_TIMEOUT_SECS: u64 = 600;

fn cron_timeout_of(id: &str) -> u64 {
    read_settings_json()
        .get("cron_timeouts")
        .and_then(|v| v.get(id))
        .and_then(|v| v.as_u64())
        .map(|s| s.clamp(30, 7200))
        .unwrap_or(CRON_DEFAULT_TIMEOUT_SECS)
}

fn set_cron_timeout(id: &str, secs: Option<u64>) -> Result<(), (StatusCode, String)> {
    let mut merged = read_settings_json().as_object().cloned().unwrap_or_default();
    let mut map = merged
        .get("cron_timeouts")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    match secs {
        Some(s) => {
            map.insert(id.to_string(), json!(s.clamp(30, 7200)));
        }
        None => {
            map.remove(id);
        }
    }
    merged.insert("cron_timeouts".into(), serde_json::Value::Object(map));
    persist_settings_file(&merged)
}

fn default_project() -> String {
    "main".to_string()
}

#[derive(Deserialize)]
struct ToggleBody {
    #[serde(default)]
    enabled: bool,
}

async fn cron_list(State(st): State<AppState>) -> impl IntoResponse {
    let rows = st.bus.with_store(|s| s.cron_tasks()).unwrap_or_default();
    let tasks: Vec<_> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.id, "title": r.title, "prompt": r.prompt, "project": r.project,
                "cron": r.cron, "enabled": r.enabled, "createdAt": r.created_at,
                "lastRunAt": r.last_run_at, "timezone": r.timezone, "locked": r.locked,
                "creator": r.creator, "sourceEventId": r.source_event_id,
                "timeoutSecs": cron_timeout_of(&r.id),
            })
        })
        .collect();
    Json(json!({ "tasks": tasks }))
}

#[derive(Deserialize)]
struct CronFiringQuery {
    #[serde(rename = "cronId")]
    cron_id: Option<String>,
    limit: Option<usize>,
}

/// GET /api/cron/firings —— 最近触发审计；`cronId` 为空时看全部任务。
async fn cron_firings(
    State(st): State<AppState>,
    Query(q): Query<CronFiringQuery>,
) -> impl IntoResponse {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let rows = st
        .bus
        .with_store(|s| s.cron_firings(q.cron_id.as_deref(), limit))
        .unwrap_or_default();
    let firings: Vec<_> = rows
        .into_iter()
        .map(|r| {
            json!({
                "id": r.id, "cronId": r.cron_id, "trigger": r.trigger,
                "plannedAt": r.planned_at, "firedAt": r.fired_at, "state": r.state,
                "sessionId": r.session_id, "runId": r.run_id, "note": r.note,
            })
        })
        .collect();
    Json(json!({ "firings": firings }))
}

async fn cron_create(
    State(st): State<AppState>,
    Json(body): Json<CronCreateBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let title = body.title.trim().to_string();
    let prompt = body.prompt.trim().to_string();
    let cron = body.cron.trim().to_string();
    if prompt.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "任务内容不能为空"})),
        );
    }
    if cron.split_whitespace().collect::<Vec<_>>().len() != 5 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "cron 需要 5 段：分 时 日 月 周"})),
        );
    }
    let id = harness::domain::ids::RunId::new()
        .as_str()
        .replace("run_", "cron_");
    let row = CronRow {
        id: id.clone(),
        title: if title.is_empty() {
            "定时任务".into()
        } else {
            title
        },
        prompt,
        project: body.project.trim().to_string(),
        cron,
        enabled: true,
        created_at: harness::bus::now_ms(),
        last_run_at: None,
        timezone: if body.timezone.trim().is_empty() {
            "local".to_string()
        } else {
            body.timezone.trim().to_string()
        },
        locked: false,
        creator: "owner".to_string(),
        source_event_id: None,
    };
    if let Err(e) = st.bus.with_store(|s| s.put_cron(&row)) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("保存失败：{e}")})),
        );
    }
    if let Some(secs) = body.timeout_secs {
        if let Err((code, msg)) = set_cron_timeout(&id, Some(secs)) {
            return (code, Json(json!({"ok": false, "error": format!("超时设置保存失败：{msg}")})));
        }
    }
    (StatusCode::OK, Json(json!({"ok": true, "id": id})))
}

/// POST /api/cron/{id}/run —— 立即运行一次（不等 cron 到点）。
///
/// 走与调度触发完全相同的提交与审计链路；会话记录照常落库，`trigger` 标 manual。
async fn cron_run_now(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    let task = match st.bus.with_store(|s| s.cron_tasks()) {
        Ok(rows) => rows.into_iter().find(|r| r.id == id),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": format!("读取任务失败：{e}")})),
            );
        }
    };
    let Some(task) = task else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这个定时任务"})),
        );
    };
    let at = harness::bus::now_ms();
    let claimed = st
        .bus
        .with_store(|s| s.claim_cron_lock(&task.id))
        .unwrap_or(false);
    if !claimed {
        return (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "error": "这个任务正在跑，等它结束再试"})),
        );
    }
    spawn_cron_submission(st, task, "manual", at);
    (StatusCode::ACCEPTED, Json(json!({"ok": true, "accepted": true})))
}

async fn cron_toggle(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ToggleBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    match st.bus.with_store(|s| s.set_cron_enabled(&id, body.enabled)) {
        Ok(_) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("{e}")})),
        ),
    }
}

async fn cron_delete(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    match st.bus.with_store(|s| s.delete_cron(&id)) {
        Ok(_) => {
            // 只删任务与它的超时设置；会话、触发历史都保留（删任务不删对话）。
            let _ = set_cron_timeout(&id, None);
            (StatusCode::OK, Json(json!({"ok": true})))
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("{e}")})),
        ),
    }
}

fn cron_field_matches(spec: &str, value: u32, _min: u32, max: u32) -> bool {
    for part in spec.split(',') {
        let p = part.trim();
        if p == "*" || p == "?" {
            return true;
        }
        let (range, step) = match p.split_once('/') {
            Some((r, s)) => (r, s.parse::<u32>().ok().filter(|n| *n > 0)),
            None => (p, None),
        };
        let (from, to) = match range.split_once('-') {
            Some((a, b)) => match (a.parse::<u32>(), b.parse::<u32>()) {
                (Ok(a), Ok(b)) => (a, b),
                _ => continue,
            },
            None => match range.parse::<u32>() {
                Ok(n) => (n, n),
                Err(_) => continue,
            },
        };
        let step = step.unwrap_or(1);
        if value <= max && value >= from && value <= to && (value - from) % step == 0 {
            return true;
        }
    }
    false
}

fn cron_matches(expr: &str, now: chrono::DateTime<Local>) -> bool {
    let f: Vec<&str> = expr.split_whitespace().collect();
    if f.len() != 5 {
        return false;
    }
    let dow = now.weekday().num_days_from_sunday();
    let cron_dow = if dow == 0 { 7 } else { dow };
    cron_field_matches(f[0], now.minute(), 0, 59)
        && cron_field_matches(f[1], now.hour(), 0, 23)
        && cron_field_matches(f[2], now.day(), 1, 31)
        && cron_field_matches(f[3], now.month(), 1, 12)
        && (cron_field_matches(f[4], dow, 0, 6) || cron_field_matches(f[4], cron_dow, 0, 7))
}

/// 每 20 秒看一次；同一分钟只触发一次。到点直接走本机 /api/run，
/// 和用户手打一句话是同一条链路（会话、轮次、记忆全都照常）。
async fn cron_scheduler(st: AppState) {
    let mut last_minute = String::new();
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        let now = Local::now();
        let key = now.format("%Y-%m-%d %H:%M").to_string();
        if key == last_minute {
            continue;
        }
        last_minute = key;
        let tasks = match st.bus.with_store(|s| s.cron_tasks()) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("定时任务读取失败：{e}");
                continue;
            }
        };
        for t in tasks {
            if !t.enabled || t.locked || !cron_matches(&t.cron, now) {
                continue;
            }
            let at = harness::bus::now_ms();
            if let Some(last) = t.last_run_at {
                if at.saturating_sub(last) < 50_000 {
                    continue;
                }
            }
            let project = if t.project.trim().is_empty() {
                "main".to_string()
            } else {
                t.project.trim().to_string()
            };
            let base = bound_addr()
                .map(|a| a.to_string())
                .unwrap_or_else(|| ADDR.to_string());
            let bus = st.bus.clone();
            let cron_id = t.id.clone();
            let planned_at = at;
            let claimed = match bus.with_store(|s| s.claim_cron_lock(&cron_id)) {
                Ok(claimed) => claimed,
                Err(e) => {
                    tracing::warn!("定时任务加锁失败 {cron_id}：{e}");
                    continue;
                }
            };
            if !claimed {
                continue;
            }
            let _ = (project, base);
            spawn_cron_submission(st.clone(), t.clone(), "scheduled", planned_at);
            tracing::info!("定时任务触发：{}", t.title);
        }
    }
}

/// 定时任务提交（调度触发与「立即运行」共用）。
///
/// 1. 走本机 `/api/run`，与用户手打一句话同一条链路（会话、轮次、记忆照常）；
/// 2. 记一条触发审计（handled / failed，带 sessionId，界面可跳到那次对话）；
/// 3. 若配置了单次超时：轮询取消槽，超过上限就调 `/api/cancel` 中止，并补记一条 failed 审计。
fn spawn_cron_submission(st: AppState, task: CronRow, trigger: &'static str, planned_at: i64) {
    let base = bound_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|| ADDR.to_string());
    let bus = st.bus.clone();
    let cron_id = task.id.clone();
    let timeout_secs = cron_timeout_of(&cron_id);
    let project = if task.project.trim().is_empty() {
        "main".to_string()
    } else {
        task.project.trim().to_string()
    };
    let input = format!("项目目录：{project}/\n{}", task.prompt);
    let cron_id_release = cron_id.clone();
    tokio::spawn(async move {
        let url = format!("http://{base}/api/run");
        let resp = reqwest::Client::new()
            .post(url)
            .json(&json!({ "input": input, "project": project }))
            .send()
            .await;
        match resp {
            Err(e) => {
                tracing::warn!("定时任务提交失败：{e}");
                let firing = CronFiringRow {
                    cron_id,
                    trigger: trigger.to_string(),
                    planned_at,
                    fired_at: Some(harness::bus::now_ms()),
                    state: "failed".to_string(),
                    note: e.to_string(),
                    ..Default::default()
                };
                let _ = bus.with_store(|s| s.record_cron_firing(&firing));
            }
            Ok(r) => {
                let status = r.status();
                let text = r.text().await.unwrap_or_default();
                let body: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                let session_id = body
                    .get("sessionId")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let ok = status.is_success();
                let firing = CronFiringRow {
                    cron_id: cron_id.clone(),
                    trigger: trigger.to_string(),
                    planned_at,
                    fired_at: Some(harness::bus::now_ms()),
                    state: if ok { "handled".to_string() } else { "failed".to_string() },
                    session_id,
                    run_id: None,
                    note: if ok {
                        String::new()
                    } else {
                        format!("HTTP {status}: {}", text.chars().take(300).collect::<String>())
                    },
                    ..Default::default()
                };
                let _ = bus.with_store(|s| s.record_cron_firing(&firing));
                if ok {
                    let _ = bus.with_store(|s| s.mark_cron_run(&firing.cron_id, planned_at));
                    // 单次超时上限：run 结束后取消槽会清空；超过上限就中止并补一条失败审计。
                    let started = std::time::Instant::now();
                    let limit = std::time::Duration::from_secs(timeout_secs);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        let still_running = st.cancel_slot.lock().map(|g| g.is_some()).unwrap_or(false);
                        if !still_running {
                            break;
                        }
                        if started.elapsed() >= limit {
                            let handle = st.cancel_slot.lock().ok().and_then(|g| g.clone());
                            if let Some(h) = handle {
                                h.cancel();
                            }
                            let _ = st.broker.cancel_all();
                            let _ = st.clarifier.cancel_all();
                            let timeout_firing = CronFiringRow {
                                cron_id: cron_id.clone(),
                                trigger: "timeout".to_string(),
                                planned_at,
                                fired_at: Some(harness::bus::now_ms()),
                                state: "failed".to_string(),
                                session_id: None,
                                run_id: None,
                                note: format!("超过单次运行时限 {timeout_secs} 秒，已中止"),
                                ..Default::default()
                            };
                            let _ = bus.with_store(|s| s.record_cron_firing(&timeout_firing));
                            break;
                        }
                    }
                }
            }
        }
        let _ = bus.with_store(|s| s.release_cron_lock(&cron_id_release));
    });
}

/* ---------------- 插件：本地扩展包清单 ---------------- */

#[derive(Deserialize)]
struct PluginBody {
    #[serde(default)]
    id: String,
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    skills: Vec<String>,
}

async fn plugins_list() -> impl IntoResponse {
    let rows = harness::core::plugins::load();
    Json(json!({ "plugins": rows }))
}

/* ============================ 钩子 ============================ */

#[derive(Deserialize)]
struct HookBody {
    #[serde(default)]
    id: String,
    #[serde(default)]
    event: String,
    #[serde(default)]
    matcher: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    timeout: Option<u64>,
    #[serde(default = "yes")]
    enabled: bool,
    /// 只删不改
    #[serde(default)]
    delete: bool,
}

fn yes() -> bool {
    true
}

const HOOK_EVENTS: [&str; 4] = ["user_prompt", "pre_tool", "post_tool", "stop"];

async fn hooks_list() -> impl IntoResponse {
    Json(json!({ "hooks": harness::core::hooks::load() }))
}

async fn hook_save(Json(body): Json<HookBody>) -> (StatusCode, Json<serde_json::Value>) {
    let mut rows = harness::core::hooks::load();
    if body.delete {
        if body.id.trim().is_empty() {
            return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "缺 id"})));
        }
        rows.retain(|r| r.id != body.id.trim());
        return match harness::core::hooks::save(&rows) {
            Ok(()) => (StatusCode::OK, Json(json!({"ok": true, "hooks": rows}))),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": e}))),
        };
    }
    if !HOOK_EVENTS.contains(&body.event.trim()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "事件只能是 user_prompt / pre_tool / post_tool / stop"})),
        );
    }
    if body.command.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "命令不能为空"})));
    }
    let id = if body.id.trim().is_empty() {
        harness::domain::ids::RunId::new().as_str().replace("run_", "hk_")
    } else {
        body.id.trim().to_string()
    };
    let row = harness::core::hooks::HookRow {
        id: id.clone(),
        event: body.event.trim().to_string(),
        matcher: {
            let m = body.matcher.trim();
            if m.is_empty() { "*".into() } else { m.to_string() }
        },
        command: body.command.trim().to_string(),
        timeout: body.timeout.unwrap_or(20).clamp(1, 300),
        enabled: body.enabled,
    };
    match rows.iter_mut().find(|r| r.id == id) {
        Some(slot) => *slot = row,
        None => rows.push(row),
    }
    match harness::core::hooks::save(&rows) {
        Ok(()) => (StatusCode::OK, Json(json!({"ok": true, "hooks": rows}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok": false, "error": e}))),
    }
}

/// 试跑：拿一份假事件跑一次，把 exit / stdout / stderr 原样给界面看。
/// 这是唯一能在没有模型的情况下验证"这条命令在我这台机器上到底跑不跑得起来"的入口。
async fn hook_probe(Json(body): Json<HookBody>) -> (StatusCode, Json<serde_json::Value>) {
    if body.command.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok": false, "error": "命令不能为空"})));
    }
    let row = harness::core::hooks::HookRow {
        id: if body.id.trim().is_empty() { "probe".into() } else { body.id.trim().to_string() },
        event: if body.event.trim().is_empty() { "pre_tool".into() } else { body.event.trim().to_string() },
        matcher: body.matcher.clone(),
        command: body.command.trim().to_string(),
        timeout: body.timeout.unwrap_or(20).clamp(1, 300),
        enabled: true,
    };
    let run = harness::core::hooks::probe(row).await;
    (
        StatusCode::OK,
        Json(json!({
            "ok": run.ok, "exit": run.exit, "stdout": run.stdout,
            "stderr": run.stderr, "ms": run.ms,
        })),
    )
}


async fn plugin_save(Json(body): Json<PluginBody>) -> (StatusCode, Json<serde_json::Value>) {
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "插件名不能为空"})),
        );
    }
    let mut tools: Vec<String> = Vec::new();
    for t in body.tools {
        let t = t.trim();
        if t.is_empty() || !TOOL_CATALOG.iter().any(|c| c.name == t) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": format!("工具不在目录里：{t}")})),
            );
        }
        if !tools.iter().any(|x| x == t) {
            tools.push(t.to_string());
        }
    }
    let mut rows = harness::core::plugins::load();
    let id = body.id.trim().to_string();
    let id = if id.is_empty() {
        harness::domain::ids::RunId::new()
            .as_str()
            .replace("run_", "pl_")
    } else {
        id
    };
    let row = harness::core::plugins::PluginRow {
        id: id.clone(),
        name,
        version: if body.version.trim().is_empty() {
            "1.0".into()
        } else {
            body.version.trim().to_string()
        },
        description: body.description.trim().to_string(),
        enabled: body.enabled.unwrap_or(true),
        tools,
        skills: body.skills,
    };
    if let Some(cur) = rows.iter_mut().find(|p| p.id == id) {
        *cur = row;
    } else {
        rows.push(row);
    }
    match harness::core::plugins::save(&rows) {
        Ok(_) => (StatusCode::OK, Json(json!({"ok": true, "id": id}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn plugin_toggle(
    Path(id): Path<String>,
    Json(body): Json<ToggleBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let mut rows = harness::core::plugins::load();
    if let Some(p) = rows.iter_mut().find(|p| p.id == id) {
        p.enabled = body.enabled;
    } else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这个插件"})),
        );
    }
    match harness::core::plugins::save(&rows) {
        Ok(_) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn plugin_delete(Path(id): Path<String>) -> (StatusCode, Json<serde_json::Value>) {
    let mut rows = harness::core::plugins::load();
    rows.retain(|p| p.id != id);
    match harness::core::plugins::save(&rows) {
        Ok(_) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

/* ---------------- MCP 目录 ---------------- */

async fn mcp_list() -> impl IntoResponse {
    let configs = harness::core::mcp::load_configs();
    let cache = harness::core::mcp::load_cache();
    let items: Vec<_> = configs
        .iter()
        .map(|r| {
            let tools = cache.servers.get(&r.name).map(|v| v.len()).unwrap_or(0);
            let status = if matches!(r.transport.as_str(), "internal" | "connector") {
                r.transport.clone()
            } else if let Some(st) = &r.status {
                st.clone()
            } else if !r.enabled {
                "disabled".to_string()
            } else {
                "configured".to_string()
            };
            json!({
                "name": r.name,
                "description": r.description,
                "transport": r.transport,
                "command": r.command,
                "args": r.args,
                "cwd": r.cwd,
                "url": r.url,
                "enabled": r.enabled,
                "status": status,
                "family": r.family,
                "source": r.source,
                "disabled_reason": r.disabled_reason,
                "toolsCount": tools,
                "envKeys": r.env.keys().collect::<Vec<_>>(),
                "headerKeys": r.headers.keys().collect::<Vec<_>>(),
            })
        })
        .collect();
    Json(json!({ "servers": items }))
}

async fn mcp_create(
    Json(mut body): Json<harness::core::mcp::McpServerConfig>,
) -> (StatusCode, Json<serde_json::Value>) {
    body.name = body.name.trim().to_string();
    if body.name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "名称不能为空"})),
        );
    }
    let transport = body.transport.trim().to_lowercase();
    body.transport = if transport.is_empty() {
        "stdio".into()
    } else {
        transport
    };
    match body.transport.as_str() {
        "stdio" if body.command.trim().is_empty() => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": "stdio 服务器需要 command"})),
            )
        }
        "http" | "streamable_http" | "sse"
            if body.url.as_deref().unwrap_or("").trim().is_empty() =>
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": "HTTP 服务器需要 url"})),
            )
        }
        "stdio" | "http" | "streamable_http" | "sse" | "internal" | "connector" => {}
        other => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": format!("不支持的 transport：{other}")})),
            )
        }
    }
    let mut rows = harness::core::mcp::load_configs();
    if rows.iter().any(|r| r.name == body.name) {
        return (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "error": "同名 MCP 已存在"})),
        );
    }
    rows.push(body);
    match harness::core::mcp::save_configs(&rows) {
        Ok(_) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn mcp_toggle(
    Path(name): Path<String>,
    Json(body): Json<ToggleBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let mut rows = harness::core::mcp::load_configs();
    if let Some(r) = rows.iter_mut().find(|r| r.name == name) {
        r.enabled = body.enabled;
    } else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这个 MCP"})),
        );
    }
    match harness::core::mcp::save_configs(&rows) {
        Ok(_) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn mcp_delete(Path(name): Path<String>) -> (StatusCode, Json<serde_json::Value>) {
    let mut rows = harness::core::mcp::load_configs();
    rows.retain(|r| r.name != name);
    let _ = harness::core::mcp::remove_cache(&name);
    match harness::core::mcp::save_configs(&rows) {
        Ok(_) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn mcp_tools(Path(name): Path<String>) -> (StatusCode, Json<serde_json::Value>) {
    let tools = harness::core::mcp::cached_tools(&name);
    if tools.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "还没有发现工具，先点一次测试/刷新"})),
        );
    }
    (StatusCode::OK, Json(json!({"ok": true, "tools": tools})))
}

async fn mcp_test(Path(name): Path<String>) -> (StatusCode, Json<serde_json::Value>) {
    let Some(cfg) = harness::core::mcp::find_config(&name) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这个 MCP"})),
        );
    };
    match harness::core::mcp::discover(&cfg).await {
        Ok(d) => {
            let _ = harness::core::mcp::cache_server(&name, &d.tools);
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "server": name,
                    "serverInfo": d.server_info,
                    "protocolVersion": d.protocol_version,
                    "tools": d.tools,
                })),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn workspace_file(
    State(st): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区（工具未启用）"})),
        );
    };
    let rel = q
        .get("path")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if rel.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "path 不能为空"})),
        );
    }
    let abs = match resolve_ui_file(&ws, &rel) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": e })),
            )
        }
    };
    if !abs.is_file() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "这个路径不是文件"})),
        );
    }
    let meta = match std::fs::metadata(&abs) {
        Ok(m) => m,
        Err(e) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "error": format!("读不到文件信息：{e}")})),
            )
        }
    };
    // 2MB 以上基本不是用来"预览"的。直接拒绝，免得把浏览器拖死。
    if meta.len() > 2 * 1024 * 1024 {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({
                "ok": false,
                "error": format!("文件 {} 字节，超过 2MB，不在这里预览", meta.len()),
            })),
        );
    }
    let bytes = match std::fs::read(&abs) {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "error": format!("读不到文件：{e}")})),
            )
        }
    };
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => {
            return (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                Json(json!({"ok": false, "error": "不是 UTF-8 文本，无法预览"})),
            )
        }
    };
    let total = text.chars().count();
    let (body, cut) = if total > PREVIEW_MAX_CHARS {
        (
            text.chars().take(PREVIEW_MAX_CHARS).collect::<String>(),
            true,
        )
    } else {
        (text, false)
    };
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "path": rel,
            "size": meta.len(),
            "chars": total,
            "truncated": cut,
            "content": body,
        })),
    )
}

/// 按扩展名给个 content-type。界面用它决定图片能不能直接显示、
/// HTML 要不要当页面渲染；不确定的一律当二进制流。
fn guess_mime(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "txt" | "log" | "rs" | "toml" | "yaml" | "yml" | "csv" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

/// 原样返回工作区文件。只给界面预览用：
///  - 最大 12MB，再大就不该塞进弹层；
///  - HTML 加了 CSP，且前端用 sandbox iframe 装，脚本碰不到主界面。
async fn workspace_file_raw(
    State(st): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "当前没有工作区（工具未启用）",
        )
            .into_response();
    };
    let rel = q
        .get("path")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if rel.is_empty() {
        return (StatusCode::BAD_REQUEST, "path 不能为空").into_response();
    }
    let abs = match resolve_ui_file(&ws, &rel) {
        Ok(p) => p,
        Err(e) => return (StatusCode::BAD_REQUEST, e).into_response(),
    };
    if !abs.is_file() {
        return (StatusCode::BAD_REQUEST, "这个路径不是文件").into_response();
    }
    let meta = match std::fs::metadata(&abs) {
        Ok(m) => m,
        Err(e) => {
            return (StatusCode::NOT_FOUND, format!("读不到文件信息：{e}")).into_response()
        }
    };
    if meta.len() > 12 * 1024 * 1024 {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("文件 {} 字节，超过 12MB，不在这里预览", meta.len()),
        )
            .into_response();
    }
    let bytes = match std::fs::read(&abs) {
        Ok(b) => b,
        Err(e) => return (StatusCode::NOT_FOUND, format!("读不到文件：{e}")).into_response(),
    };
    let mime = guess_mime(&abs);
    let mut resp = axum::body::Bytes::from(bytes).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // 预览用的 HTML 可能带脚本，但只允许它自己跑：不能回连本站接口。
    if mime.starts_with("text/html") {
        resp.headers_mut().insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'self' data: blob: 'unsafe-inline' 'unsafe-eval'; \
                 connect-src 'none'; frame-src 'none'; object-src 'none'",
            ),
        );
    }
    resp
}

/* ---------- 长任务待办 ---------- */

/// 一条待办 = 原任务图里的一项。会话级、跨轮次保留。
///
/// 为什么不直接复用 `tasks` 表：任务表是"某一次 run 的执行记录"，
/// 待办是"这件事还没完"——前者只读回放，后者要能勾、能续跑。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TodoItem {
    id: String,
    title: String,
    goal: String,
    #[serde(default)]
    agent: String,
    /// pending / done / failed / skipped
    #[serde(default = "todo_pending")]
    status: String,
    #[serde(default)]
    run_id: String,
    #[serde(default)]
    updated_at: i64,
    /// 谁写的这条：空/`user` = 用户手写，`agent` = Agent 用 `update_plan` 登记的。
    ///
    /// 这个字段是"能不能删"的唯一依据：Agent 只许整份替换自己那几条，
    /// 用户手写的哪怕同名也不许动。旧文件没有这个字段，反序列化后是空串，
    /// 即按用户条目对待 —— 宁可少给 Agent 权限，也不许它一上来就覆盖既有清单。
    #[serde(default)]
    origin: String,
}

fn todo_pending() -> String {
    "pending".into()
}

fn todos_path(session: &str) -> std::path::PathBuf {
    let safe: String = session
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    std::path::PathBuf::from(format!("data/todos/{safe}.json"))
}

fn todo_load(session: &str) -> Vec<TodoItem> {
    let p = todos_path(session);
    let Ok(text) = std::fs::read_to_string(&p) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<TodoItem>>(&text).unwrap_or_default()
}

fn todo_save(session: &str, items: &[TodoItem]) {
    let p = todos_path(session);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match serde_json::to_string_pretty(items) {
        Ok(text) => {
            if let Err(e) = std::fs::write(&p, text) {
                tracing::warn!("待办写入失败：{e}");
            }
        }
        Err(e) => tracing::warn!("待办序列化失败：{e}"),
    }
}

fn todo_status_of(state: harness::domain::entity::TaskState) -> &'static str {
    use harness::domain::entity::TaskState;
    match state {
        TaskState::Done => "done",
        TaskState::Failed => "failed",
        // 正在跑/正在验收/打回重做：都属于"这一条还没定论"，
        // 但要对人显示成"执行中"，而不是退回"待做"。
        TaskState::Running | TaskState::Review | TaskState::Redo => "in_progress",
        TaskState::Denied | TaskState::Blocked => "skipped",
        _ => "pending",
    }
}

/// `update_plan` 的落点：会话待办。
///
/// 和用户待办共用一份文件，但**分区**：只替换 `origin=agent` 的条目，
/// 用户手写的原样留原位。放同一个列表是因为人只该在一个地方看进度 ——
/// 分两个清单，两边都会没人看。
struct ServePlanBoard;

impl harness::core::plan::PlanBoard for ServePlanBoard {
    fn replace_agent_steps(
        &self,
        session: Option<&str>,
        steps: &[harness::core::plan::AgentStep],
    ) -> Result<usize, String> {
        let session = session
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "这一轮不属于任何会话，没有清单可写".to_string())?;
        let mut items = todo_load(session);
        let now = harness::bus::now_ms();
        let slots: Vec<usize> = items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.origin == "agent")
            .map(|(i, _)| i)
            .collect();
        // 先原地替换：列表顺序就是执行顺序，每次都重建会把用户看到的顺序打乱。
        for (k, &idx) in slots.iter().enumerate() {
            let Some(step) = steps.get(k) else { break };
            let it = &mut items[idx];
            it.title = step.step.clone();
            it.goal = step.step.clone();
            it.status = step.status.clone();
            it.updated_at = now;
        }
        // 这次步数变少：多出来的槽位删掉。从后往前删，下标才不会失效。
        for &idx in slots[steps.len().min(slots.len())..].iter().rev() {
            items.remove(idx);
        }
        // 这次步数变多：紧跟在上一条 Agent 条目后面插，不甩到列表尾巴 ——
        // 否则用户的条目会把同一份计划劈成两半。
        let at = slots.last().map(|i| i + 1).unwrap_or(items.len());
        for (k, step) in steps.iter().enumerate().skip(slots.len()) {
            items.insert(
                at + (k - slots.len()),
                TodoItem {
                    id: format!("plan:{now}:{k}"),
                    title: step.step.clone(),
                    goal: step.step.clone(),
                    agent: "main".into(),
                    status: step.status.clone(),
                    run_id: String::new(),
                    updated_at: now,
                    origin: "agent".into(),
                },
            );
        }
        todo_save(session, &items);
        Ok(steps.len())
    }
}

/// 这次 run 值不值得记进待办清单。
///
/// 待办是**计划表**：它记的是"按任务目标接下来要做的事"，不是执行记录。
/// 所以执行失败一律不进来 —— 失败已经写在这一轮的运行记录里，抄进待办只会
/// 让清单越滚越长，还混着做不成的事。只有多任务的计划本身值得留一份。
fn todo_should_track(r: &harness::core::orchestrator::RunReport) -> bool {
    r.tasks.len() >= 2
}

fn todo_sync_run(session: &str, r: &harness::core::orchestrator::RunReport) {
    if !todo_should_track(r) {
        return;
    }
    let mut items = todo_load(session);
    let now = harness::bus::now_ms();
    for t in &r.tasks {
        // 失败/被拒/堵住的任务不写进待办：那是执行结果，不是计划。
        // 已经在清单里的（比如 Agent 用 update_plan 登记过）只更新到"待做"，
        // 保留它的目标，下次还能接着做。
        if matches!(
            t.state,
            harness::domain::entity::TaskState::Failed
                | harness::domain::entity::TaskState::Denied
                | harness::domain::entity::TaskState::Blocked
        ) {
            continue;
        }
        let id = format!("{}:{}", r.run_id, t.id.as_str());
        let status = todo_status_of(t.state).to_string();
        match items.iter_mut().find(|i| i.id == id) {
            Some(old) => {
                old.title = t.title.clone();
                old.goal = t.goal.clone();
                old.status = status;
                old.updated_at = now;
            }
            None => items.push(TodoItem {
                id,
                title: t.title.clone(),
                goal: t.goal.clone(),
                agent: t.assignee.as_ref().map(|a| a.as_str().to_string()).unwrap_or_default(),
                status,
                run_id: r.run_id.as_str().to_string(),
                updated_at: now,
                origin: String::new(),
            }),
        }
    }
    if items.len() > 100 {
        let cut = items.len() - 100;
        items.drain(0..cut);
    }
    todo_save(session, &items);
}

/// 启动恢复：把 `data/todos/` 里所有 `in_progress` 退回 `pending`。
///
/// 只在进程启动时跑一次。运行中不能跑 —— 那时候"执行中"是真的在执行。
fn todos_recover() {
    let Ok(dir) = std::fs::read_dir("data/todos") else {
        return;
    };
    let mut fixed = 0usize;
    for entry in dir.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut items) = serde_json::from_str::<Vec<TodoItem>>(&text) else {
            continue;
        };
        let mut touched = false;
        for it in items.iter_mut() {
            if it.status == "in_progress" {
                it.status = "pending".to_string();
                touched = true;
                fixed += 1;
            }
        }
        if touched {
            if let Ok(out) = serde_json::to_string_pretty(&items) {
                let _ = std::fs::write(&path, out);
            }
        }
    }
    if fixed > 0 {
        tracing::info!("启动恢复：{fixed} 条待办从「执行中」退回「待做」");
    }
}

/// 续跑结束后，把"这次提交的那几条"按顺序对回任务结果。
///
/// 三条收尾规则，都是为了防止"看起来做了、其实没做"：
/// 1. 用户叫停 → 提交过的全部退回 `pending`，不留在"执行中"装样子；
/// 2. 这一轮没排到（任务数少于提交数）→ 同样退回 `pending`，下次还能接着做；
/// 3. 收工闸门 → 本会话里凡是 `in_progress` 的，一律退回 `pending`。
///    一轮结束之后不可能还有"正在做"的东西，留着就是假状态。
fn todo_mark_preset(
    session: &str,
    submitted: &[TodoItem],
    r: &harness::core::orchestrator::RunReport,
) {
    let mut items = todo_load(session);
    mark_submitted(&mut items, submitted, r);
    todo_save(session, &items);
}

/// 收尾规则本体（纯函数，好测）。
fn mark_submitted(
    items: &mut [TodoItem],
    submitted: &[TodoItem],
    r: &harness::core::orchestrator::RunReport,
) {
    let now = harness::bus::now_ms();
    if r.cancelled {
        for sub in submitted {
            if let Some(old) = items.iter_mut().find(|x| x.id == sub.id) {
                if old.status == "in_progress" {
                    old.status = "pending".to_string();
                    old.updated_at = now;
                }
            }
        }
        return;
    }
    for (i, sub) in submitted.iter().enumerate() {
        let Some(old) = items.iter_mut().find(|x| x.id == sub.id) else {
            continue;
        };
        match r.tasks.get(i) {
            Some(task) => {
                old.status = todo_status_of(task.state).to_string();
                old.run_id = r.run_id.as_str().to_string();
                old.updated_at = now;
            }
            None => {
                if old.status == "in_progress" {
                    old.status = "pending".to_string();
                    old.updated_at = now;
                }
            }
        }
    }
    // 收工闸门
    for old in items.iter_mut() {
        if old.status == "in_progress" {
            old.status = "pending".to_string();
            old.updated_at = now;
        }
    }
}

/// 读一个会话的滚动摘要。只读：写入口只有 `refresh_digest`，
/// 免得前端误存一份过期摘要把水位线搅乱。
async fn digest_get(
    State(_st): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let session = q.get("session").cloned().unwrap_or_default();
    if session.trim().is_empty() {
        return Json(json!({"ok": false, "error": "session 不能为空"}));
    }
    let d = digest_load(&session);
    Json(json!({
        "ok": true,
        "text": d.text,
        "chars": d.text.chars().count(),
        "covered_run": d.covered_run,
        "covered_at": d.covered_at,
        "updated_at": d.updated_at,
    }))
}

async fn digest_rebuild(
    State(st): State<AppState>,
    Json(body): Json<std::collections::HashMap<String, String>>,
) -> (StatusCode, Json<serde_json::Value>) {
    let session = body.get("session").cloned().unwrap_or_default();
    if session.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "session 不能为空"})),
        );
    }
    let Some(c) = st.llm.clone() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "当前是 mock 引擎，没有可用的模型"})),
        );
    };
    let status = refresh_digest(&st, c.as_ref(), &session).await;
    let d = digest_load(&session);
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "status": status,
            "text": d.text,
            "chars": d.text.chars().count(),
            "covered_run": d.covered_run,
            "updated_at": d.updated_at,
        })),
    )
}

async fn todos_list(
    State(_st): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Json<serde_json::Value> {    let session = q.get("session").cloned().unwrap_or_default();
    if session.trim().is_empty() {
        return Json(json!({"ok": false, "error": "session 不能为空", "items": []}));
    }
    let items = todo_load(&session);
    let pending = items
        .iter()
        .filter(|i| i.status != "done" && i.status != "skipped")
        .count();
    Json(json!({"ok": true, "items": items, "pending": pending}))
}

#[derive(Deserialize)]
struct TodoStatusBody {
    session: String,
    id: String,
    status: String,
}

async fn todos_set_status(
    State(_st): State<AppState>,
    Json(body): Json<TodoStatusBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    if body.session.trim().is_empty() || body.id.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "session / id 不能为空"})),
        );
    }
    if !["pending", "in_progress", "done", "failed", "skipped"].contains(&body.status.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "status 只能是 pending/in_progress/done/failed/skipped"})),
        );
    }
    let mut items = todo_load(&body.session);
    if !items.iter().any(|i| i.id == body.id) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这条待办"})),
        );
    }
    let now = harness::bus::now_ms();
    // 同时只有一条「执行中」：手动把某条点亮时，别的执行中退回待做。
    // 这和 Codex 的 update_plan 是同一条约束，只是落在这里由写入口守。
    if body.status == "in_progress" {
        for other in items.iter_mut().filter(|i| i.id != body.id && i.status == "in_progress") {
            other.status = "pending".to_string();
            other.updated_at = now;
        }
    }
    let item = items.iter_mut().find(|i| i.id == body.id).expect("上面刚查过");
    item.status = body.status.clone();
    item.updated_at = now;
    todo_save(&body.session, &items);
    (
        StatusCode::OK,
        Json(json!({"ok": true, "id": body.id, "status": body.status})),
    )
}

#[derive(Deserialize)]
struct TodoAddBody {
    session: String,
    title: String,
    #[serde(default)]
    goal: String,
}

/// 手动加一条：用户自己排的计划，不经过任何模型。
async fn todos_add(
    State(_st): State<AppState>,
    Json(body): Json<TodoAddBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    if body.session.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "session 不能为空"})),
        );
    }
    let title = body.title.trim();
    if title.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "标题不能为空"})),
        );
    }
    if title.chars().count() > 120 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "标题请控制在 120 字以内"})),
        );
    }
    let goal = body.goal.trim();
    if goal.chars().count() > 2000 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "目标请控制在 2000 字以内"})),
        );
    }
    let mut items = todo_load(&body.session);
    let now = harness::bus::now_ms();
    let id = format!("manual:{now}");
    items.push(TodoItem {
        id: id.clone(),
        title: title.to_string(),
        // 没写目标就拿标题当目标：续跑时至少不会是一张空单。
        goal: if goal.is_empty() {
            title.to_string()
        } else {
            goal.to_string()
        },
        agent: "main".into(),
        status: "pending".into(),
        run_id: String::new(),
        updated_at: now,
        origin: "user".into(),
    });
    todo_save(&body.session, &items);
    (
        StatusCode::OK,
        Json(json!({"ok": true, "id": id, "items": items})),
    )
}

#[derive(Deserialize)]
struct TodoDeleteBody {
    session: String,
    id: String,
}

async fn todos_delete(
    State(_st): State<AppState>,
    Json(body): Json<TodoDeleteBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    if body.session.trim().is_empty() || body.id.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "session / id 不能为空"})),
        );
    }
    let mut items = todo_load(&body.session);
    let before = items.len();
    items.retain(|i| i.id != body.id);
    if items.len() == before {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这条待办"})),
        );
    }
    todo_save(&body.session, &items);
    (
        StatusCode::OK,
        Json(json!({"ok": true, "items": items})),
    )
}

#[derive(Deserialize)]
struct TodoReorderBody {
    session: String,
    ids: Vec<String>,
}

/// 拖动排序：按传入的 id 顺序重排；没提到的（并发新增）接在后面，不丢。
async fn todos_reorder(
    State(_st): State<AppState>,
    Json(body): Json<TodoReorderBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    if body.session.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "session 不能为空"})),
        );
    }
    let items = todo_load(&body.session);
    let mut out: Vec<TodoItem> = Vec::with_capacity(items.len());
    for id in &body.ids {
        if let Some(it) = items.iter().find(|i| &i.id == id) {
            if !out.iter().any(|x| x.id == *id) {
                out.push(it.clone());
            }
        }
    }
    for it in items {
        if !out.iter().any(|x| x.id == it.id) {
            out.push(it);
        }
    }
    todo_save(&body.session, &out);
    (
        StatusCode::OK,
        Json(json!({"ok": true, "items": out})),
    )
}

/// 把还没做完的待办重新排成一条链，交给主助理按顺序做。
///
/// 刻意不走规划器：重新拆一遍图会把标题改写、还可能把已完成的项再排进来。
/// 清单本身就是计划，`run_turn_with_draft` 只负责执行。
async fn todos_continue(
    State(st): State<AppState>,
    Path(id): Path<String>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Ok(guard) = st.run_lock.clone().try_lock_owned() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "error": "已有任务在跑，等它结束"})),
        );
    };
    // 同上：判存在不要走会话列表（列表有上限，老会话会被误判成"没有"）。
    let exists = st.bus.with_store(|s| s.session_exists(&id)).unwrap_or(false);
    if !exists {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这个会话"})),
        );
    }
    let items = todo_load(&id);
    let todo: Vec<TodoItem> = items
        .into_iter()
        .filter(|i| i.status == "pending" || i.status == "failed")
        .take(8)
        .collect();
    if todo.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "没有未完成的待办"})),
        );
    }
    // 提交即"执行中"：这一轮承诺把它们都跑完，界面不该继续显示"待做"。
    // 跑完由 todo_mark_preset 按任务结果改写；没排到的、被叫停的会退回 pending。
    {
        let mut all = todo_load(&id);
        let now = harness::bus::now_ms();
        for t in &todo {
            if let Some(o) = all.iter_mut().find(|x| x.id == t.id) {
                o.status = "in_progress".to_string();
                o.updated_at = now;
            }
        }
        todo_save(&id, &all);
    }
    let project = st
        .bus
        .with_store(|s| s.session_row(&id))
        .unwrap_or(None)
        .map(|s| s.project.clone())
        .filter(|p| !p.trim().is_empty());
    let mut input = format!(
        "继续执行下面 {} 条未完成的待办，严格按顺序一项一项做，做完的不要再重做：\n",
        todo.len()
    );
    for (i, t) in todo.iter().enumerate() {
        input.push_str(&format!("{}. {}\n", i + 1, t.title));
    }
    if let Some(p) = &project {
        input.push_str(&format!("\n项目目录：{p}\n"));
    }
    let count = todo.len();
    launch(st, input, id, guard, Some(todo));
    (
        StatusCode::OK,
        Json(json!({"ok": true, "count": count})),
    )
}

/* ---------- 睡眠整理 ---------- */

/// 本地自然日的起点与标签（日期 / 星期）。
fn local_day(now_ms: i64) -> (i64, String, String) {
    let dt = Local
        .timestamp_millis_opt(now_ms)
        .single()
        .unwrap_or_else(Local::now);
    let start = dt
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|n| n.and_local_timezone(Local).single())
        .map(|d| d.timestamp_millis())
        .unwrap_or(0);
    let weekday = match dt.date_naive().weekday() {
        chrono::Weekday::Mon => "星期一",
        chrono::Weekday::Tue => "星期二",
        chrono::Weekday::Wed => "星期三",
        chrono::Weekday::Thu => "星期四",
        chrono::Weekday::Fri => "星期五",
        chrono::Weekday::Sat => "星期六",
        chrono::Weekday::Sun => "星期日",
    }
    .to_string();
    (start, dt.format("%Y-%m-%d").to_string(), weekday)
}

fn hhmm(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|d| d.format("%H:%M").to_string())
        .unwrap_or_else(|| "--:--".into())
}

/// 跨天整理时只写 HH:MM 会把 11-26 和 12-03 的轮次混成同一天。
fn day_time(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|d| d.format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "--:--".into())
}

fn clip_run(s: &str, n: usize) -> String {
    let one = s.replace(['\n', '\r'], " ");
    let t: String = one.trim().chars().take(n).collect();
    if one.trim().chars().count() > n {
        format!("{t}…")
    } else {
        t
    }
}

/// 人类可读的整理窗口。跨天时把两端日期都写出来，免得模型把间隔期的
/// 内容写成"今天"。
fn sleep_window_label(since: i64, now: i64) -> String {
    format!("{} → {}", day_time(since), day_time(now))
}

/// 上次睡眠之后的轮次材料。只读库，不动任何状态。
///
/// `since` 由调用方给：首次整理用今天零点，之后用 `sleep.json` 的 `last_at`。
/// 旧版在这里写死"今天零点"，于是隔了几天才手动复盘时，间隔期的对话
/// 永远不会被整理。
fn gather_material(st: &AppState, since: i64, now: i64) -> harness::core::sleep::Material {
    let (_, date, weekday) = local_day(now);
    let mut m = harness::core::sleep::Material {
        date,
        weekday,
        window_label: sleep_window_label(since, now),
        ..Default::default()
    };
    // 直接从 runs 按时间取，不再经过 sessions(200)/turns_of(40) 两道截断：
    // 上次整理可能是几天前，那一段里的轮次必须完整进入这次窗口。
    let rows = match st.bus.with_store(|s| s.runs_between(since, now, 400)) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("睡眠整理读轮次失败：{e}");
            return m;
        }
    };
    for t in rows {
        m.turns += 1;
        let answer = if t.answer.trim().is_empty() {
            t.summary.clone()
        } else {
            t.answer.clone()
        };
        if answer.trim().is_empty() {
            m.failed += 1;
        }
        m.lines.push(format!(
            "- {} [{}] 用户：{} / 你：{}",
            day_time(t.started_at),
            t.session_title,
            clip_run(&t.input, 90),
            clip_run(&answer, 150)
        ));
    }
    // 日记 prompt 不该被整段窗口的流水灌满：只留最后 40 条，前面的用一句话交代。
    if m.lines.len() > 40 {
        let cut = m.lines.len() - 40;
        m.lines.drain(..cut);
        m.lines
            .insert(0, format!("- （更早还有 {cut} 轮，已省略）"));
    }
    m
}

fn diary_abs(st: &AppState, date: &str) -> Option<std::path::PathBuf> {
    let ws = st.ws.clone()?;
    ws.resolve(&harness::core::sleep::diary_rel(date)).ok()
}

fn write_diary(
    st: &AppState,
    m: &harness::core::sleep::Material,
    o: &harness::core::sleep::Outcome,
    label: &str,
) -> Result<String, String> {
    let Some(abs) = diary_abs(st, &m.date) else {
        return Err("没有可用工作区，日记写不进去".into());
    };
    if let Some(dir) = abs.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建日记目录失败：{e}"))?;
    }
    // 同一天已经写过一份：追加，不覆盖 —— 上午那份也是当天的记录。
    let body = if abs.is_file() {
        let old = std::fs::read_to_string(&abs).unwrap_or_default();
        harness::core::sleep::append_diary(&old, m, o, label)
    } else {
        harness::core::sleep::render_diary(m, o, label)
    };
    std::fs::write(&abs, body.as_bytes()).map_err(|e| format!("日记写入失败：{e}"))?;
    Ok(harness::core::sleep::diary_rel(&m.date))
}

/// 应用一份记忆补丁，并把"打算改什么 / 实际改了什么"落成一份审计文件。
///
/// 为什么要有审计文件：`memory_edits` 里只留正文的新旧值，看不出"这一批
/// 是哪个补丁、哪几条被跳过了、为什么"。整理轮出问题时，先看这张单子。
fn apply_memory_patch(
    st: &AppState,
    lines: &[harness::core::memory_patch::PatchLine],
    run: &harness::domain::ids::RunId,
    actor: &str,
    now: i64,
) -> serde_json::Value {
    use harness::core::memory_patch::{self, Action};

    if lines.is_empty() {
        return json!({"add": 0, "update": 0, "delete": 0, "skipped": [], "file": null});
    }
    let planned = st
        .bus
        .with_store(|s| {
            let mut existing = s.list_facts(512).unwrap_or_default();
            if let Ok(p) = s.list_project_facts("main", 512) {
                existing.extend(p);
            }
            Ok(memory_patch::plan(lines, &existing))
        })
        .unwrap_or_default();

    let mut records = Vec::new();
    let applied = st.bus.with_store(|s| {
        let (mut add, mut upd, mut del) = (0usize, 0usize, 0usize);
        for p in &planned {
            match &p.action {
                Action::Add { text } => {
                    let id = format!("mem_{}", uuid::Uuid::now_v7().simple());
                    match s.put_fact(&id, "env", text, false, Some(run), now) {
                        Ok(v) if !v.duplicated => {
                            add += 1;
                            records.push(json!({"op": "add", "id": id, "text": text}));
                        }
                        Ok(_) => records.push(json!({"op": "add", "skipped": "判重命中，没落库"})),
                        Err(e) => {
                            tracing::warn!("补丁 add 落库失败：{e}");
                            records.push(json!({"op": "add", "skipped": format!("落库失败：{e}")}));
                        }
                    }
                }
                Action::Update { id, old, new } => {
                    match s.update_memory(id, new, "记忆补丁修正", actor, Some(run), now) {
                        Ok(true) => {
                            upd += 1;
                            records.push(json!({"op": "update", "id": id, "old": old, "new": new}));
                        }
                        Ok(false) => {
                            records.push(json!({"op": "update", "id": id, "skipped": "条目已不存在"}))
                        }
                        Err(e) => {
                            tracing::warn!("补丁 update 失败：{e}");
                            records.push(json!({"op": "update", "id": id, "skipped": format!("{e}")}));
                        }
                    }
                }
                Action::Delete { id, body } => {
                    match s.archive_memory(id, "记忆补丁作废", actor, now) {
                        Ok(true) => {
                            del += 1;
                            records.push(json!({"op": "delete", "id": id, "text": body}));
                        }
                        Ok(false) => {
                            records.push(json!({"op": "delete", "id": id, "skipped": "条目已不存在"}))
                        }
                        Err(e) => {
                            tracing::warn!("补丁 delete 失败：{e}");
                            records.push(json!({"op": "delete", "id": id, "skipped": format!("{e}")}));
                        }
                    }
                }
                Action::Skip { why } => {
                    tracing::info!("补丁跳过一行：{why}");
                    records.push(json!({
                        "op": p.line.op,
                        "target": p.line.target,
                        "skipped": why,
                    }));
                }
            }
        }
        Ok(json!({"add": add, "update": upd, "delete": del}))
    });

    let mut out = applied.unwrap_or_else(|e| {
        tracing::warn!("补丁落库整体失败：{e}");
        json!({"add": 0, "update": 0, "delete": 0})
    });
    out["records"] = json!(records);

    // 审计文件：补丁原文 + 每行结果，按时间命名，不覆盖。
    let dir = std::path::Path::new(&db_path())
        .parent()
        .unwrap_or_else(|| std::path::Path::new("data"))
        .join("memory")
        .join("patches");
    let file = dir.join(format!("{}-{}.json", run.as_str(), now));
    let body = json!({
        "at": now,
        "run": run.as_str(),
        "lines": lines,
        "result": out.clone(),
    });
    let mut written = None;
    if std::fs::create_dir_all(&dir).is_ok() {
        if std::fs::write(&file, body.to_string().as_bytes()).is_ok() {
            written = Some(file.to_string_lossy().to_string());
        }
    }
    out["file"] = json!(written);

    let changed = out["add"].as_u64().unwrap_or(0)
        + out["update"].as_u64().unwrap_or(0)
        + out["delete"].as_u64().unwrap_or(0);
    if changed > 0 {
        if let Ok(rows) = st.bus.with_store(|s| s.list_facts(memory::FACT_KEEP_ROWS)) {
            st.facts.replace(rows);
        }
    }
    out
}

/// 跑一次睡眠整理。`manual = true` 时忽略空闲门槛（但仍不许和正在跑的轮次抢）。
async fn sleep_once(st: AppState, manual: bool, lookback_days: Option<i64>) -> serde_json::Value {
    if !st.sleep.try_start() {
        return json!({"ok": false, "error": "已经在整理了"});
    }
    let result = sleep_once_inner(&st, manual, lookback_days).await;
    st.sleep.finish();
    result
}

async fn sleep_once_inner(
    st: &AppState,
    manual: bool,
    lookback_days: Option<i64>,
) -> serde_json::Value {
    let now = harness::bus::now_ms();
    // 取上次成功整理的时刻；没睡过就从今天零点开始。注意必须在更新
    // last_at **之前**读，否则本次窗口会变成 0，间隔期还是丢。
    let last = st.sleep.snapshot().last_at;
    let (day_start, _, _) = local_day(now);
    let mut since = if last > 0 && last < now { last } else { day_start };
    // 手动「补整最近 N 天」：用于升级前已经漏掉的间隔期。正常复盘不带这个参数。
    if let Some(days) = lookback_days.filter(|d| *d > 0) {
        since = since.min(now - days.saturating_mul(86_400_000));
    }
    let material = gather_material(st, since, now);
    if material.is_empty() {
        st.sleep.update(|s| {
            s.last_at = now;
            s.last_day = material.date.clone();
            s.last_error = None;
        });
        return json!({"ok": true, "skipped": "这段时间没有新对话，没什么可复盘的"});
    }
    let Some(llm) = st.llm.clone() else {
        // 失败不推进 last_at：等模型恢复后还能把这段窗口补整理。
        let err = "当前引擎没有可用模型，睡眠整理跳过".to_string();
        st.sleep.update(|s| {
            s.last_error = Some(err.clone());
        });
        return json!({"ok": false, "error": err});
    };

    let req = ChatRequest {
        system: harness::core::sleep::system_prompt().to_string(),
        messages: vec![ChatMessage::user(harness::core::sleep::user_prompt(
            &material,
        ))],
        json: true,
        // 和整理轮同一个坑：小推理模型会把小预算全用在思考上，正文空着回来。
        max_tokens: Some(2048),
        tools: Vec::new(),
        tool_choice: None,
    };
    let raw = match llm.complete(&req).await {
        Ok(o) => o,
        Err(e) => {
            let err = format!("睡眠整理调用模型失败：{e}");
            tracing::warn!("{err}");
            st.sleep.update(|s| {
                // 模型失败时窗口还没被整理过，last_at 必须留在原处。
                s.last_error = Some(err.clone());
            });
            return json!({"ok": false, "error": err});
        }
    };
    let outcome = harness::core::sleep::parse_reply(&raw.text);

    // 1) 日记：同一天第二次追加，不覆盖。
    let written = write_diary(st, &material, &outcome, &hhmm(now));
    let (diary_rel_out, diary_err) = match written {
        Ok(p) => (p, None),
        Err(e) => (harness::core::sleep::diary_rel(&material.date), Some(e)),
    };

    // 2) 事实：走补丁合并 —— add/update/delete 三态，定位不唯一就跳过并留原因。
    let run = harness::domain::ids::RunId::from_raw(format!("run_sleep_{}", material.date));
    let applied = apply_memory_patch(st, &outcome.patch, &run, "sleep", now);
    let saved_facts = applied["add"].as_u64().unwrap_or(0) as usize;

    // 3) 经验：同一条经验在项目桶里判重，重复只刷新鲜度。
    let mut saved_lessons = 0usize;
    for (i, body) in outcome.lessons.iter().enumerate() {
        let id = format!(
            "les_{}",
            uuid::Uuid::now_v7().simple()
        );
        match st.bus.with_store(|s| {
            s.save_lesson_in("main", &id, &run, body, now)
        }) {
            Ok(v) if !v.duplicated => {
                saved_lessons += 1;
                let _ = i;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("睡眠整理经验落库失败：{e}"),
        }
    }

    // 4) 让新事实立刻进入下一轮注入（不用重启）。
    if saved_facts > 0 {
        if let Ok(rows) = st.bus.with_store(|s| s.list_facts(memory::FACT_KEEP_ROWS)) {
            st.facts.replace(rows);
        }
    }

    st.sleep.update(|s| {
        s.last_at = now;
        s.last_day = material.date.clone();
        s.last_diary = diary_rel_out.clone();
        s.last_facts = saved_facts;
        s.last_lessons = saved_lessons;
        s.last_error = diary_err.clone();
    });
    if let Some(e) = &diary_err {
        tracing::warn!("睡眠整理日记写入失败：{e}");
    }
    tracing::info!(
        "睡眠整理完成：{} 轮 / 事实 {} 条 / 经验 {} 条 / 日记 {}{}",
        material.turns,
        saved_facts,
        saved_lessons,
        diary_rel_out,
        if manual { "（手动触发）" } else { "" }
    );
    json!({
        "ok": true,
        "window": material.window_label,
        "turns": material.turns,
        "facts": saved_facts,
        "lessons": saved_lessons,
        "diary": diary_rel_out,
        "error": diary_err,
    })
}

async fn sleep_scheduler(st: AppState) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        if st.sleep.is_running() {
            continue;
        }
        let cfg = st.sleep.snapshot().config;
        if !cfg.enabled {
            continue;
        }
        if st.ws.is_none() {
            continue;
        }
        // 有轮次在跑就不睡：整理会读同一张库，还会和用户抢模型。
        if st.run_lock.try_lock().is_err() {
            continue;
        }
        let last_activity = st
            .bus
            .with_store(|s| s.sessions(5))
            .unwrap_or_default()
            .iter()
            .map(|r| r.updated_at)
            .max()
            .unwrap_or(0);
        let last_sleep = st.sleep.snapshot().last_at;
        let now = harness::bus::now_ms();
        if !harness::core::sleep::eligible(&cfg, now, last_activity, last_sleep, false) {
            continue;
        }
        let st2 = st.clone();
        tokio::spawn(async move {
            let _ = sleep_once(st2, false, None).await;
        });
    }
}

fn diary_rows(st: &AppState) -> Vec<serde_json::Value> {
    let Some(root) = st.ws.as_ref().map(|w| w.root().join("main").join("diary")) else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut rows: Vec<serde_json::Value> = rd
        .flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("md"))
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let name = e.file_name().to_str()?.to_string();
            let date = name.trim_end_matches(".md").to_string();
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            Some(json!({
                "date": date,
                "path": format!("main/diary/{name}"),
                "bytes": meta.len(),
                "mtime": mtime,
            }))
        })
        .collect();
    rows.sort_by(|a, b| {
        b["date"]
            .as_str()
            .unwrap_or("")
            .cmp(a["date"].as_str().unwrap_or(""))
    });
    rows
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SleepStatusQuery {
    #[serde(default)]
    lookback_days: Option<i64>,
}

async fn sleep_status(
    State(st): State<AppState>,
    Query(q): Query<SleepStatusQuery>,
) -> (StatusCode, Json<serde_json::Value>) {
    let snap = st.sleep.snapshot();
    let now = harness::bus::now_ms();
    let (day_start, _, _) = local_day(now);
    let mut since = if snap.last_at > 0 && snap.last_at < now {
        snap.last_at
    } else {
        day_start
    };
    if let Some(days) = q.lookback_days.filter(|d| *d > 0) {
        since = since.min(now - days.saturating_mul(86_400_000));
    }
    let material = gather_material(&st, since, now);
    let last_activity = st
        .bus
        .with_store(|s| s.sessions(5))
        .unwrap_or_default()
        .iter()
        .map(|r| r.updated_at)
        .max()
        .unwrap_or(0);
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "enabled": snap.config.enabled,
            "idleMinutes": snap.config.idle_minutes,
            "running": st.sleep.is_running(),
            "idleMs": now.saturating_sub(last_activity),
            "lastAt": snap.last_at,
            "lastDay": snap.last_day,
            "lastDiary": snap.last_diary,
            "lastFacts": snap.last_facts,
            "lastLessons": snap.last_lessons,
            "lastError": snap.last_error,
            "today": {
                "date": material.date,
                "weekday": material.weekday,
                "window": material.window_label,
                "turns": material.turns,
                "failed": material.failed,
            },
            "diaries": diary_rows(&st),
        })),
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SleepConfigBody {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    idle_minutes: Option<u64>,
}

async fn sleep_config(
    State(st): State<AppState>,
    Json(body): Json<SleepConfigBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let mut cfg = st.sleep.snapshot().config;
    if let Some(v) = body.enabled {
        cfg.enabled = v;
    }
    if let Some(v) = body.idle_minutes {
        cfg.idle_minutes = v;
    }
    let cfg = cfg.sanitized();
    st.sleep.update(|s| s.config = cfg.clone());
    (
        StatusCode::OK,
        Json(json!({"ok": true, "enabled": cfg.enabled, "idleMinutes": cfg.idle_minutes})),
    )
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SleepRunBody {
    /// 手动补整最近 N 天。只用于把升级前漏掉的间隔期补回来，默认不传。
    #[serde(default)]
    lookback_days: Option<i64>,
}

async fn sleep_now(
    State(st): State<AppState>,
    Json(body): Json<SleepRunBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    if st.sleep.is_running() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "error": "正在整理，稍等"})),
        );
    }
    if st.run_lock.try_lock().is_err() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"ok": false, "error": "有轮次正在跑，等它跑完再整理"})),
        );
    }
    if st.ws.is_none() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "没有可用工作区，日记写不进去"})),
        );
    }
    let st2 = st.clone();
    tokio::spawn(async move {
        let _ = sleep_once(st2, true, body.lookback_days).await;
    });
    (StatusCode::OK, Json(json!({"ok": true, "accepted": true})))
}

/* ---------- 工作区文件：写 / 删 / 打开资源管理器 ---------- */

/// 交付物文档放在 `.harness/deliverables/` 下，`Workspace::resolve` 会把整个
/// `.harness` 挡掉（工具不能读写快照）。但交付物是**给用户看的文档**，
/// 在界面上必须能预览、能改——所以这里单独开一条只到 `deliverables/*.md`
/// 的路：快照、事件库仍然碰不到。
fn resolve_ui_file(
    ws: &harness::tools::sandbox::Workspace,
    rel: &str,
) -> Result<std::path::PathBuf, String> {
    let normalized = rel.replace('\\', "/");
    let is_deliverable = normalized.starts_with(".harness/deliverables/")
        && normalized.ends_with(".md")
        && !normalized.contains("..");
    if is_deliverable {
        return Ok(ws.root().join(&normalized));
    }
    // 老一轮快照记的是裸文件名（缺默认项目前缀 main/）。直接 resolve 找不到时，
    // 回退到 main/ 下同名文件，免得历史产物卡片点开 400。
    if let Ok(p) = ws.resolve(rel) {
        if p.is_file() {
            return Ok(p);
        }
    }
    let fallback = ws.root().join("main").join(&normalized);
    if !normalized.contains('/') && fallback.is_file() {
        return Ok(fallback);
    }
    ws.resolve(rel).map_err(|e| e.to_string())
}

#[derive(Deserialize)]
struct FileWriteBody {
    path: String,
    content: String,
}

async fn workspace_file_write(
    State(st): State<AppState>,
    Json(body): Json<FileWriteBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区"})),
        );
    };
    let rel = body.path.trim().trim_start_matches(['/', '\\']).to_string();
    if rel.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "path 不能为空"})),
        );
    }
    if body.content.len() > 4 * 1024 * 1024 {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"ok": false, "error": "内容超过 4MB，不在界面上直接写"})),
        );
    }
    let abs = match resolve_ui_file(&ws, &rel) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": e})),
            )
        }
    };
    if let Some(dir) = abs.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": format!("建目录失败：{e}")})),
            );
        }
    }
    match std::fs::write(&abs, body.content.as_bytes()) {
        Ok(_) => (
            StatusCode::OK,
            Json(json!({"ok": true, "path": rel, "bytes": body.content.len()})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("写入失败：{e}")})),
        ),
    }
}

#[derive(Deserialize)]
struct FilePathBody {
    path: String,
}

/// 删除不真删：移到工作区 `.trash/`，名字前加时间戳。
/// 用户点"删除"要的是"从我眼前消失"，不是"永久销毁证据"。
async fn workspace_file_delete(
    State(st): State<AppState>,
    Json(body): Json<FilePathBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区"})),
        );
    };
    let rel = body.path.trim().trim_start_matches(['/', '\\']).to_string();
    if rel.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "path 不能为空"})),
        );
    }
    let abs = match resolve_ui_file(&ws, &rel) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": e})),
            )
        }
    };
    if !abs.is_file() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "这个路径不是文件"})),
        );
    }
    let trash = ws.root().join(".trash");
    if let Err(e) = std::fs::create_dir_all(&trash) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("建回收站失败：{e}")})),
        );
    }
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let name = abs
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file")
        .to_string();
    let dest = trash.join(format!("{stamp}-{name}"));
    match std::fs::rename(&abs, &dest) {
        Ok(_) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "path": rel,
                "trashed": dest.file_name().and_then(|n| n.to_str()).unwrap_or(""),
            })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("移到回收站失败：{e}")})),
        ),
    }
}

async fn workspace_reveal(
    State(st): State<AppState>,
    Json(body): Json<FilePathBody>,
) -> (StatusCode, Json<serde_json::Value>) {
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区"})),
        );
    };
    let abs = match resolve_ui_file(&ws, body.path.trim()) {
        Ok(p) => p,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": e})),
            )
        }
    };
    let target = if abs.exists() {
        abs.clone()
    } else if let Some(dir) = abs.parent() {
        dir.to_path_buf()
    } else {
        ws.root().to_path_buf()
    };
    match std::process::Command::new("explorer.exe")
        .arg("/select,")
        .arg(&target)
        .spawn()
    {
        Ok(_) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("打不开资源管理器：{e}")})),
        ),
    }
}

/* ---------- 底栏附件上传 ---------- */

/// POST /api/uploads —— 把附件存到工作区 `uploads/`。
///
/// 为什么不走 data URL：大文件塞进消息体会直接吃光模型上下文；
/// 落盘后在消息里只写相对路径，主助理要读再读，上下文只花一行。
async fn upload_files(
    State(st): State<AppState>,
    mut mp: Multipart,
) -> (StatusCode, Json<serde_json::Value>) {
    const MAX_BYTES: usize = 30 * 1024 * 1024;
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区（工具未启用）"})),
        );
    };
    let dir = ws.root().join("uploads");
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("建上传目录失败：{e}")})),
        );
    }

    let mut saved = Vec::new();
    while let Some(field) = match mp.next_field().await {
        Ok(f) => f,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": format!("解析上传内容失败：{e}")})),
            )
        }
    } {
        let raw_name = field.file_name().unwrap_or("file").replace('\\', "/");
        let base = raw_name.rsplit('/').next().unwrap_or("file").trim();
        let safe: String = base
            .chars()
            .map(|c| {
                if c.is_alphanumeric()
                    || matches!(c, '.' | '-' | '_' | '(' | ')' | '（' | '）' | ' ')
                {
                    c
                } else {
                    '_'
                }
            })
            .take(120)
            .collect();
        let safe = if safe.is_empty() || safe == "." || safe == ".." {
            "file".to_string()
        } else {
            safe
        };

        let bytes = match field.bytes().await {
            Ok(b) => b,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"ok": false, "error": format!("读上传内容失败：{e}")})),
                )
            }
        };
        if bytes.len() > MAX_BYTES {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({
                    "ok": false,
                    "error": format!("{} 超过 30MB，未保存", safe),
                })),
            );
        }
        let stored = format!("{}-{}", harness::bus::now_ms(), safe);
        let rel = format!("uploads/{stored}");
        let abs = dir.join(&stored);
        if let Err(e) = tokio::fs::write(&abs, &bytes).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": format!("写 {rel} 失败：{e}")})),
            );
        }
        saved.push(json!({
            "name": base,
            "path": rel,
            "size": bytes.len(),
        }));
    }

    if saved.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "没有收到文件"})),
        );
    }
    (StatusCode::OK, Json(json!({"ok": true, "files": saved})))
}

/* ---------- 子 Agent 工具推荐 ---------- */

/// 按岗位说明书给一版工具建议。**不是模型推断**，是关键词规则：
/// 用户点一下就能看到"这岗位该配什么"，再自己勾掉不想要的。
///
/// 只建议工具，不碰记忆技能 —— 记忆技能按既有约定只注入主助理，
/// 子 Agent 拿到的是岗位说明 + 工具，而不是别人的记忆。
fn recommend_tools(role: &str, name: &str) -> Vec<&'static str> {
    let text = format!("{role}{name}");
    let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
    let mut out: Vec<&'static str> = Vec::new();
    if has(&[
        "文件", "目录", "读", "写", "整理", "落盘", "成稿", "文档", "稿",
    ]) {
        out.extend(["fs.list", "fs.read", "fs.write", "fs.edit", "fs.patch"]);
    }
    if has(&["网页", "搜索", "上网", "抓取", "来源", "联网", "链接"]) {
        out.extend([
            "web.search",
            "http.get",
            "http.download",
            "browser.open",
            "browser.act",
        ]);
    }
    if has(&[
        "命令", "构建", "测试", "运行", "脚本", "代码", "编译", "终端",
    ]) {
        out.extend(["shell.exec", "fs.list", "fs.read"]);
    }
    if has(&["审查", "验收", "审校", "核对", "检查"]) {
        out.extend(["fs.list", "fs.read"]);
    }
    if out.is_empty() {
        out.push("fs.read");
    }
    out.sort_by_key(|n| {
        TOOL_CATALOG
            .iter()
            .position(|t| t.name == *n)
            .unwrap_or(usize::MAX)
    });
    out.dedup();
    out
}

#[derive(Debug, Deserialize)]
struct SuggestBody {
    agents: Vec<AgentSpec>,
}

async fn suggest_agent_tools(Json(body): Json<SuggestBody>) -> impl IntoResponse {
    let agents: Vec<_> = body
        .agents
        .iter()
        .map(|a| {
            let tools = recommend_tools(&a.role, &a.name);
            json!({
                "id": a.id,
                "name": a.name,
                "tools": tools,
                "changed": tools.iter().any(|t| !a.tools.iter().any(|old| old == t))
                    || a.tools.iter().any(|old| !tools.iter().any(|t| t == old)),
            })
        })
        .collect();
    Json(json!({ "ok": true, "agents": agents }))
}

async fn rollback(State(st): State<AppState>, Json(body): Json<RollbackBody>) -> impl IntoResponse {
    let run_id = body.run_id.trim().to_string();
    if run_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "runId 不能为空"})),
        );
    }
    let Some(ws) = st.ws.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ok": false, "error": "当前没有工作区（工具未启用），没有可回滚的改动"})),
        );
    };

    // 磁盘操作放阻塞线程池：文件拷贝虽小，但不能占着 async 运行时
    let rid = run_id.clone();
    let report = match tokio::task::spawn_blocking(move || ws.rollback_run(&rid)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": format!("回滚失败：{e}")})),
            )
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": format!("回滚任务异常退出：{e}")})),
            )
        }
    };

    // 事件只有一个合法写入点：总线。这里也走它，不自己造一条塞给订阅者
    let run = harness::domain::ids::RunId::from_raw(run_id.clone());
    let body = harness::domain::event::WorkspaceRollbackPayload {
        target_run: run.clone(),
        snapshot_ids: report
            .applied
            .iter()
            .map(|s| harness::domain::ids::SnapshotId::from_raw(s.clone()))
            .collect(),
        restored: report.restored.clone(),
        dropped: report.dropped.clone(),
        skipped: report.skipped.clone(),
        by: harness::domain::ids::actor_user("me"),
    };
    let emitted = st.bus.emit(harness::bus::EventDraft::new(
        &run,
        harness::domain::ids::actor_user("me"),
        harness::domain::event::EventBody::WorkspaceRollback(body),
    ));
    if let Err(e) = emitted {
        tracing::warn!("回滚已完成，但回滚事件没写进总线：{e}");
    }

    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "applied": report.applied,
            "restored": report.restored,
            "dropped": report.dropped,
            "skipped": report.skipped,
        })),
    )
}

#[derive(Deserialize)]
struct RunBody {
    input: String,
    /// 新会话落在哪个工作区。显式传，不从 wire 文本里猜。
    #[serde(default)]
    project: Option<String>,
    /// 用户原话（只用来生成会话标题），免得「项目目录：x/」这类注释混进标题。
    #[serde(default)]
    title: Option<String>,
    /// `"no"` = 忙的时候直接 409，不排队。默认排队。
    #[serde(default)]
    queue: Option<String>,
}

/// 队列：看还有几条在等、分别是谁提交的。
async fn queue_list(State(st): State<AppState>) -> impl IntoResponse {
    let items: Vec<serde_json::Value> = {
        let q = match st.queue.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        q.iter()
            .map(|i| {
                json!({
                    "sessionId": i.session_id,
                    "input": i.input.chars().take(120).collect::<String>(),
                    "queuedAt": i.queued_at,
                })
            })
            .collect()
    };
    (
        StatusCode::OK,
        Json(json!({"ok": true, "count": items.len(), "items": items})),
    )
}

/// 清空队列（不影响正在跑的那一轮）。
async fn queue_clear(State(st): State<AppState>) -> impl IntoResponse {
    let n = {
        let mut q = match st.queue.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let n = q.len();
        q.clear();
        n
    };
    tracing::info!("清空队列：丢掉 {n} 条");
    (StatusCode::OK, Json(json!({"ok": true, "cleared": n})))
}

/// 提交一句话。
///
/// 立刻返回 202 —— 任务链是长过程（真实模型要几十秒到几分钟），
/// 让 HTTP 请求等它跑完是错的做法：前端根本不需要这个响应，它订阅 WS 就够。
async fn start_run(State(st): State<AppState>, Json(body): Json<RunBody>) -> impl IntoResponse {
    let input = body.input.trim().to_string();
    if input.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "input 不能为空"})),
        );
    }
    // 一次性提交也归到一个（新的）会话里。
    // 不这么做的话，"单次任务"就永远无法接着说 —— 而它恰恰是最常被接着说的那种
    // 归属以前端传来的 project 为准（在哪个工作区点的新会话就落在哪），
    // 只有前端没传时才退回从 wire 的「项目目录：」行里读。
    let project = body
        .project
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .or_else(|| harness::core::orchestrator::project_from_input(&input));
    let sid = match ensure_session_titled(&st, &input, project.as_deref(), body.title.as_deref()) {
        Ok(id) => id,
        Err(code) => return (code, Json(json!({"error": "建会话失败"}))),
    };
    // 同一时刻只允许一条任务链：两条并发跑会让看板上的 Agent 状态互相覆盖
    // 用 try_lock_owned：guard 必须活得比这个 handler 长（它被 move 进 spawn 的任务里），
    // 借用 `st` 的普通 guard 会在函数返回时到期，编译器会直接拦下
    let guard = st.run_lock.clone().try_lock_owned();
    let created = sid.clone();

    if let Err(_busy) = guard {
        // 忙的时候不丢这句话：排到队尾，这一轮结束后自动接着跑。
        // 会话已经建好了，前端照样能订阅它 —— 只是那个会话的流水会晚一点开始。
        if body.queue.as_deref() == Some("no") {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": "已有任务在跑，等它结束"})),
            );
        }
        let item = QueuedRun {
            input,
            session_id: sid,
            queued_at: harness::bus::now_ms(),
        };
        return match enqueue_run(&st, item) {
            Ok(position) => {
                tracing::info!("已有任务在跑，这条排到第 {position} 位");
                (
                    StatusCode::ACCEPTED,
                    Json(json!({
                        "accepted": true,
                        "queued": true,
                        "position": position,
                        "sessionId": created,
                    })),
                )
            }
            Err(e) => (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error": e, "queued": queued_count(&st)})),
            ),
        };
    }

    // 把新会话 id 回给前端：它得知道"刚才这句进了哪个会话"，
    // 否则下一句话只能再新建一个会话，多轮对话从第二句就断了
    launch(st, input, sid, guard.expect("上面已确认拿到锁"), None);

    (
        StatusCode::ACCEPTED,
        Json(json!({"accepted": true, "sessionId": created})),
    )
}

/// 入队。满了就拒绝 —— 队列不是垃圾桶，堆到看不完就等于丢了。
fn enqueue_run(st: &AppState, item: QueuedRun) -> Result<usize, String> {
    let mut q = match st.queue.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if q.len() >= QUEUE_MAX {
        return Err(format!("队列已满（{QUEUE_MAX} 条），等几条跑完再提交"));
    }
    q.push_back(item);
    Ok(q.len())
}

fn take_queued(st: &AppState) -> Option<QueuedRun> {
    let mut q = match st.queue.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    q.pop_front()
}

fn queued_count(st: &AppState) -> usize {
    st.queue.lock().map(|q| q.len()).unwrap_or(0)
}

/// 队列消费者：有排队的就取一条接着跑，直到队列空或锁被别人拿走。
///
/// 只在"上一轮已经释放锁"之后调用一次；`launch` 会在它自己结束处再调一次，
/// 形成接力。这样不需要常驻循环，也不会有两个消费者同时 try_lock 都成功。
fn kick_queue(st: &AppState) {
    let Ok(guard) = st.run_lock.clone().try_lock_owned() else {
        // 有新的一轮已经起跑了（例如用户手动提交），轮到它去接力。
        return;
    };
    let Some(item) = take_queued(st) else {
        return; // guard 在这里 drop，锁还给别人
    };
    tracing::info!(
        "队列接力：开跑排队 {}ms 的那条（{}）",
        harness::bus::now_ms().saturating_sub(item.queued_at),
        item.session_id
    );
    // guard 被 move 进新一轮；它的结束处会再调一次 kick_queue，形成接力。
    launch(st.clone(), item.input, item.session_id, guard, None);
}

/// 真正把一轮跑起来：取历史 → 交给编排器 → 挂到后台。
fn launch(
    st: AppState,
    input: String,
    session_id: String,
    guard: tokio::sync::OwnedMutexGuard<()>,
    preset: Option<Vec<TodoItem>>,
) {
    // 取**这一轮开始时**的那份装配。中途改分工不会把这一轮换掉 ——
    // 换将只会让同一轮里前后两半按不同分工跑，交付物自相矛盾。
    // 装配前先按本轮需求裁剪能力：问候不挂工具，天气只挂 weather.today，
    // 文件活才挂 fs.*，需要跑命令才挂 shell.exec。
    // 项目名优先看这句话里显式写的“项目目录：xxx/”，没有就用会话自己所属的
    // 工作区。以前只取前者，导致项目会话里的普通一句话会退回 main 的能力配置，
    // 项目级白名单/技能永远命不中。
    let from_input = harness::core::orchestrator::project_from_input(&input);
    let from_session = st
        .bus
        .with_store(|s| s.sessions(500))
        .unwrap_or_default()
        .into_iter()
        .find(|s| s.id == session_id)
        .map(|s| s.project)
        .filter(|p| !p.trim().is_empty());
    let project = from_input.or(from_session);
    // 能力路由只能看用户真正说的话。「项目目录：main/」里的"目录"两个字
    // 会把问候误判成文件活，挂上 fs.*，快路永远进不去。
    let input = harness::core::orchestrator::conversation_input(&input);
    let caps = capabilities::route(&input, project.as_deref());
    // 没有工具的闲聊不拆图：本地小模型上，planner + 执行 + 验收三次调用
    // 会把一句「下午好」拖到 7–14 秒。带"记住/记一下"的仍走完整链路，
    // 因为那需要落事实，不是快路能代替的。
    let chat_fast = preset.is_none()
        && caps.tools.is_empty()
        && !["记住", "记一下", "记下来", "帮我记", "别忘"]
            .iter()
            .any(|k| input.contains(k));
    // 会话级模型档位：只覆盖本会话的模型客户端，上下文照常带入、不改全局。
    let session_client = st
        .bus
        .with_store(|s| s.session_model(&session_id))
        .unwrap_or(None)
        .and_then(|pid| client_for_profile_id(&pid));
    if let Some(c) = &session_client {
        tracing::info!("本会话使用专用模型：{}", c.config().describe());
    }
    let orch = st.orch_for_with(&caps, session_client);
    // 每轮开跑前做一次"常住地"提升：攒够 IP 观测的城市写进事实层，
    // 这一轮的 planner 就能当默认地点用（问"今天冷吗"不必再报一次城市）。
    promote_resident_place(&st);
    // 没有命中任何能力的闲聊不注入经验/技能：默认会话不该被一堆旧经验污染。
    let (lessons, recalls) = if caps.tools.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let bucket = project.clone().unwrap_or_else(|| "main".to_string());
        lessons_of(&st, &input, &bucket, caps.skills.as_deref())
    };
    let (handle, token) = cancel::pair();
    *st.cancel_slot.lock().unwrap() = Some(handle);
    let slot = st.cancel_slot.clone();
    let llm = st.llm.clone();
    let persona = st.persona.clone();
    // 跑完之后要做两件与记忆有关的事（自动投影 / 整理轮），都需要完整的
    // AppState；单独 clone 一份，不借用 `st`（它已经被前面的调用用过）
    let st_mem = st.clone();
    // 提炼用原话，不能把 input 本身留到 run 之后（它已经被 move 进 RunTurn）
    let said = input.clone();
    // 历史要在 spawn 里算：压缩前的抢救是异步的（要调一次模型），
    // 而派活这一刻已经是 async 上下文了。
    let sid_for_history = session_id.clone();
    // 自动记忆按“会话窗口周期”批量整理，需要知道本轮是第几轮
    let sid_for_memory = session_id.clone();
    // 待办续跑：清单本身当计划用，顺序锁死；跑完按提交顺序回写状态。
    let sid_for_todo = session_id.clone();
    let preset_for_mark = preset.clone();
    let preset_draft = preset.map(|items| {
        let tasks = items
            .iter()
            .enumerate()
            .map(|(i, it)| harness::core::planner::TaskDraft {
                key: format!("todo{i}"),
                title: it.title.clone(),
                goal: it.goal.clone(),
                assignee: harness::domain::entity::AgentId::from_raw(if it.agent.trim().is_empty() {
                    "main"
                } else {
                    it.agent.as_str()
                }),
                acceptance: vec![harness::domain::entity::AcceptanceCriterion::soft(
                    "t1",
                    "交付内容直接回应这一项待办的目标",
                    1.0,
                )],
                deps: if i == 0 {
                    Vec::new()
                } else {
                    vec![format!("todo{}", i - 1)]
                },
            })
            .collect();
        harness::core::planner::PlanDraft {
            rationale: "按待办清单顺序续跑".into(),
            tasks,
            remember: Vec::new(),
        }
    });

    tokio::spawn(async move {
        let _hold = guard;
        // 本地 LM Studio 是 JIT 加载：冷加载真机量到 254s，超过普通请求超时，
        // 第一轮会直接报"连不上端点"。跑之前先确保模型在内存里；加载中
        // 人会看到这一轮还在跑（不是静默失败），加载失败的 warning 也进日志。
        if let Some(c) = &llm {
            match c.ensure_model_ready().await {
                Ok(Some(d)) => tracing::info!(
                    "模型冷加载完成，用时 {:.1}s；这一轮现在才真正开始",
                    d.as_secs_f64()
                ),
                Ok(None) => {}
                Err(e) => tracing::warn!(
                    "模型预热失败：{e}\n  → 这一轮大概率会在拆解处报连不上端点；检查 LM Studio / llama.cpp 里模型是否能手动加载"
                ),
            }
        }
        // 这个模型明确不会发工具调用的话，开跑前就说清楚：不然人要等到
        // 三次打回、看到"没有实际写入文件"才反应过来问题不在提示词。
        if let Ok(g) = st_mem.tools_support.lock() {
            if let Some(ts) = g.as_ref().filter(|t| t.known_unsupported()) {
                tracing::warn!("本轮模型不支持工具调用（{}）；读写类任务注定会被打回", ts.source);
            }
        }
        let history = rescue_and_history(&st_mem, &sid_for_history).await;
        // 会话 id 要留给收尾钩子：下面它被 move 进 RunTurn。
        let sid_for_hook = session_id.clone();
        let turn = RunTurn {
            input,
            session_id: Some(session_id),
            history,
            lessons,
            recalls,
            cancel: token,
        };
        let run = async {
            if let Some(d) = preset_draft {
                orch.run_turn_with_draft(turn, d).await
            } else if chat_fast {
                orch.chat_turn(turn).await
            } else {
                orch.run_turn(turn).await
            }
        };
        // 问一次窗口，和这一轮**并行**。派活这一刻模型通常还没加载（LM Studio 是
        // JIT，第一次请求才加载），所以这时只能拿到「模型上限」；真正的「已加载
        // 窗口」要等跑完才问得到，见下面那段补探。
        //
        // 为什么并行而不是串在跑之前：串行会让"点了没反应"，而第一轮几乎不会被
        // 这个数影响 —— 首轮消息还短，折叠根本不会触发。
        let probe = async {
            if let Some(c) = &llm {
                let w = c.detect_window().await;
                tracing::info!("派活时上下文窗口 {} token（{}）", w.tokens, w.source);
            }
        };
        let (result, ()) = tokio::join!(run, probe);
        // 一轮结束的钩子：成功、失败、被叫停都通知。
        // 收尾脚本（桌面通知、归档、跑测试）挂在这里，且是后台跑 ——
        // 它慢不该把"这一轮还在跑"的状态拖住。
        {
            let (ok, cancelled, run_id, summary, done, total) = match &result {
                Ok(r) => (
                    true,
                    r.cancelled,
                    r.run_id.to_string(),
                    r.summary.chars().take(2000).collect::<String>(),
                    r.tasks
                        .iter()
                        .filter(|t| t.state == harness::domain::entity::TaskState::Done)
                        .count(),
                    r.tasks.len(),
                ),
                Err(e) => (false, false, String::new(), e.to_string(), 0, 0),
            };
            harness::core::hooks::stop_bg(json!({
                "event": "stop",
                "ok": ok,
                "cancelled": cancelled,
                "session": sid_for_hook,
                "run": run_id,
                "summary": summary,
                "tasks_done": done,
                "tasks_total": total,
            }));
        }
        // 无论成功、失败还是被叫停，都要把槽清空：留着的话 /api/health 会一直说
        // "有任务在跑"，而 /api/cancel 会去取消一个早已结束的轮次。
        *slot.lock().unwrap() = None;
        // 按引用 match：`result` 后面提炼记忆还要用（跑失败/被叫停就没有这步）
        match &result {
            Ok(r) => tracing::info!(
                "run {} {}：{}/{} 任务，打回 {} 次，{}ms，${:.4}",
                r.run_id,
                if r.cancelled { "被中止" } else { "完成" },
                r.tasks
                    .iter()
                    .filter(|t| t.state == harness::domain::entity::TaskState::Done)
                    .count(),
                r.tasks.len(),
                r.rejections,
                r.duration_ms,
                r.cost_usd
            ),
            Err(e) => tracing::error!("run 失败：{e}"),
        }

        // 模型根本不会发工具调用，而这一轮有活没干成 —— 把原因写在时间线上。
        //
        // 不写会怎样：人看到的是"重做过 3 次、0 个交付"，于是去改提示词、去怀疑
        // 工具坏了，唯独不会想到"这个模型没有工具这一维"。这句提示只解释，
        // 不改变任何执行结果。
        if let Ok(r) = &result {
            let unsupported = st_mem
                .tools_support
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .filter(|t| t.known_unsupported());
            let all_done = r
                .tasks
                .iter()
                .all(|t| t.state == harness::domain::entity::TaskState::Done);
            if let Some(ts) = unsupported.filter(|_| !r.cancelled && !all_done) {
                let body = harness::domain::event::AgentMessagePayload {
                    agent_id: harness::domain::entity::AgentId::from_raw("planner"),
                    task_id: None,
                    text: format!(
                        "（这条不是任务结果，是环境提示）当前模型不会发工具调用：{}。\n\
                         所以「动手」的活它做不了 —— 它只会把该做什么写成文字。\n\
                         要真读写文件、跑命令，换一个声明了工具调用的模型再发一次。",
                        ts.source
                    ),
                    stream_id: None,
                    chunk_index: None,
                    is_final: Some(false),
                    speakable: Some(false),
                };
                if let Err(e) = st_mem.bus.emit(harness::bus::EventDraft::new(
                    &r.run_id,
                    harness::domain::ids::actor_user("system"),
                    harness::domain::event::EventBody::AgentMessage(body),
                )) {
                    tracing::warn!("环境提示没写进总线：{e}");
                }
            }
        }

        // 这一轮已经结束，先把运行锁让出去：探测再慢也不该挡住下一次派活。
        drop(_hold);

        // 锁一让出来，排队的那条就接着跑。放在这里而不是 handler 里：
        // 队列的消费者只有一个 —— 谁结束谁接力，永远不会出现两个人抢同一条。
        kick_queue(&st_mem);

        // 跑完补问一次：这会儿模型已经加载了，`loaded_context_length` 才有值 ——
        // 那是 LM Studio 真正在用的窗口，而不是模型的能力上限。问到的数写进缓存，
        // 下一轮派活就直接按它折叠。
        if let Some(c) = &llm {
            let w = c.detect_window().await;
            tracing::info!("跑完后上下文窗口 {} token（{}）", w.tokens, w.source);
        }

        // 跑完再问一次模型：这句话里有没有**关于委托人**、以后还用得上的事？
        //
        // 放在 run 结束之后、且绝不阻塞派活：提炼失败就当没记到（记忆是锦上添花，
        // 不该让一轮跑完的任务报错），提炼慢也不该让"下一句话点了没反应"。
        // 只有真模型才跑：mock 引擎没有 `llm`，也就不会凭空编出"委托人喜欢什么"。
        if let (Some(c), Ok(r)) = (&llm, &result) {
            // 现读设置（不是启动时快照的 env）：关掉自动记忆不用重启，
            // 这一轮的开关状态和面板上看到的一致。
            let team_cfg = st_mem.team.snapshot();
            let learn = team_cfg.main_memory();
            if !r.cancelled
                && learn.can_learn
                && effective("auto_memory", "HARNESS_AUTO_MEMORY").as_deref() != Some("0")
            {
                let turn_no = st_mem
                    .bus
                    .with_store(|s| s.turns_of(&sid_for_memory, 4000))
                    .map(|t| t.len())
                    .unwrap_or(0);
                if harness::core::persona::should_distill_now(&said, turn_no) {
                    let known = persona.snapshot().memory_texts();
                    let fresh =
                        harness::core::persona::distill(c.as_ref(), &said, &r.summary, &known)
                            .await;
                    let fresh: Vec<_> = fresh
                        .iter()
                        .filter(|m| learn.may_learn(&m.text))
                        .collect();
                    if !fresh.is_empty() {
                        let items: Vec<(String, String)> = fresh
                            .iter()
                            .map(|m| (m.text.clone(), m.kind.clone()))
                            .collect();
                        match persona.remember_many_typed(&items, "learned", harness::bus::now_ms())
                        {
                            Ok(n) if n > 0 => tracing::info!(
                                "记住 {n} 条（第 {turn_no} 轮）：{}",
                                items
                                    .iter()
                                    .map(|(t, k)| format!("[{k}] {t}"))
                                    .collect::<Vec<_>>()
                                    .join(" / ")
                            ),
                            Ok(_) => {}
                            Err(e) => tracing::warn!("记忆落盘失败：{e}"),
                        }
                    }
                }
            }
        }

        // 回合后抽取（台账第二步）：这一轮里有没有"可长期成立的主体事实"？
        //
        // 和记忆提炼同一时机、同样**不阻塞**：普通档只攒进待确认队列（界面点一下才入账），
        // 托管档（approval=steward）才自动采纳 —— 用户已经明确说过"不用问我"。
        // 抽取失败就当没有，不写半条脏数据，也不让刚跑完的一轮报错。
        if let (Some(c), Ok(r)) = (&llm, &result) {
            if !r.cancelled
                && effective("auto_capture", "HARNESS_AUTO_CAPTURE").as_deref() != Some("0")
            {
                let known: Vec<String> = st_mem
                    .bus
                    .with_store(|s| s.entities(None, None, 200))
                    .map(|rows| rows.into_iter().map(|e| e.name).collect())
                    .unwrap_or_default();
                let facts =
                    harness::core::capture::capture(c.as_ref(), &said, &r.summary, &known).await;
                if !facts.is_empty() {
                    let steward =
                        effective("approval", "HARNESS_APPROVAL").as_deref() == Some("steward");
                    let now = harness::bus::now_ms();
                    let run_id = r.run_id.as_str().to_string();
                    for f in &facts {
                        let row = harness::store::FactCandidateRow {
                            id: format!("fc_{}", uuid::Uuid::now_v7().simple()),
                            kind: f.kind.clone(),
                            name: f.name.clone(),
                            body: f.body.clone(),
                            attrs: serde_json::to_string(&serde_json::Value::Object(f.attrs.clone()))
                                .unwrap_or_else(|_| "{}".into()),
                            confidence: f.confidence,
                            source: if steward { "steward".into() } else { "capture".into() },
                            run_id: Some(run_id.clone()),
                            status: "pending".into(),
                            created_at: now,
                            decided_at: None,
                        };
                        if let Err(e) = st_mem.bus.with_store(|s| s.add_candidate(&row)) {
                            tracing::warn!("候选事实没落库：{e}");
                            continue;
                        }
                        if !steward {
                            continue;
                        }
                        // 托管档：直接定成采纳，再写台账。写失败就退回 pending，别丢。
                        let decided = st_mem
                            .bus
                            .with_store(|s| s.decide_candidate(&row.id, "accepted", now));
                        match decided {
                            Ok(Some(d)) => {
                                let applied = st_mem.bus.with_store(|s| {
                                    let patch = serde_json::from_str::<serde_json::Value>(&d.attrs)
                                        .ok()
                                        .and_then(|v| v.as_object().cloned())
                                        .unwrap_or_default();
                                    harness::core::ledger::apply_change(
                                        s,
                                        &d.kind,
                                        &d.name,
                                        &d.body,
                                        &patch,
                                        None,
                                        "steward",
                                        "托管（自动采纳）",
                                        // 候选没有部门上下文：沿用实体原有归属
                                        "",
                                        d.run_id.as_deref(),
                                        now,
                                    )
                                });
                                if let Err(e) = applied {
                                    tracing::warn!("托管自动入账失败（{}）：{e}", d.name);
                                    let _ = st_mem
                                        .bus
                                        .with_store(|s| s.decide_candidate(&d.id, "pending", 0));
                                }
                            }
                            Ok(None) => {}
                            Err(e) => tracing::warn!("候选定生死失败：{e}"),
                        }
                    }
                    tracing::info!(
                        "台账候选 {} 条（{}）",
                        facts.len(),
                        if steward { "托管自动入账" } else { "待确认" }
                    );
                }
            }
        }

        // 跑完把事实层投影到 Obsidian（配了 vault_dir 才做）。失败只 warn。
        export_if_configured(&st_mem);
        // 每日日志：这一轮的流水追加到当天文件（同样是尽力而为）。
        if let Ok(r) = &result {
            daily_log_if_configured(&st_mem, r, &said);
            // 长任务（≥2 个任务）自动进待办清单；续跑只更新这次提交的那几条，
            // 避免把整张清单又复制一遍。
            match &preset_for_mark {
                Some(items) => todo_mark_preset(&sid_for_todo, items, r),
                None => todo_sync_run(&sid_for_todo, r),
            }
        }
        // 自动归档：只有显式开了 `auto_archive_days` 才扫（默认关）。
        auto_archive_if_enabled(&st_mem);
        // 技能池：先判成熟（成功率够了就别再重复学），再按周期整理重复/陈旧草稿。
        auto_mature_skills(&st_mem);
        auto_tidy_if_due(&st_mem);

        // nudge：这一轮打过回、或任务多到 3 个以上，说明"记忆里可能已经攒了
        // 该整理的东西"。整理轮不阻塞任何东西（run 已结束），失败也只记日志。
        // 不按"每 10 轮"这种机械节奏触发：没候选时 run_tidy 会直接返回 0 条。
        if let Ok(r) = &result {
            if !r.cancelled && (r.rejections > 0 || r.tasks.len() >= 3) {
                match run_tidy(&st_mem, false).await {
                    Ok(v) => {
                        if v["changed"].as_bool().unwrap_or(false) {
                            tracing::info!("整理轮：{}", v["applied"]);
                        }
                    }
                    Err((_, e)) => tracing::warn!("整理轮跳过：{e}"),
                }
            }
        }
    });
}

/// 同会话最近几轮。取 4 轮：再多也不会让拆解更准，
/// 只会在 prompt 里把当下这句话挤到角落。
/// 这一轮该注入哪几条经验（含 L2 技能，第十四批）。
///
/// 池子取最近 16 条（不是只取 3 条再注入）：先有一个能排序的池，
/// 相关性才有东西可挑 —— 只取 3 条的"召回"是在 3 条里挑 3 条，等于没挑。
/// 排序在 [`rank_mixed_scored`]：Ochiai 相似度 × 14 天半衰期 × 置信度，
/// 技能用 summary（簇首正文）参加同一场竞争，公式不变。
///
/// 技能入选时注入 body（成员合并视图），其**同主题经验回避**（记 superseded）
/// —— 技能已经代表它们，再各占一个注入位就是回到了"五条碎语录"的老问题。
///
/// 返回 (注入正文, 召回对账单)。对账单覆盖**整个池子**的每一条：得分多少、
/// 有没有真被注入 —— 由编排器在 run 开始时落 `memory_recalls` 表，
/// 调阈值 / 半衰期全靠它对账，否则永远是盲调。
fn lessons_of(
    st: &AppState,
    input: &str,
    project: &str,
    allowed_skills: Option<&[String]>,
) -> (Vec<String>, Vec<RecallLogEntry>) {
    let rows = st
        .bus
        .with_store(|s| s.recent_lesson_rows_in(project, 16))
        .unwrap_or_default();
    let skills = st
        .bus
        // 技能池必须整池参选：`recall_kind_rows` 按 created_at 升序取前 N，
        // 限 8 时永远是“最老的 8 条”在竞争，新上线的自进化技能永远进不来。
        .with_store(|s| s.recall_skills_in(project, 128))
        .unwrap_or_default();
    let patterns = st
        .bus
        .with_store(|s| s.recent_patterns(8))
        .unwrap_or_default();
    // 技能启停与项目作用域：都存在 settings.json，不改库里的技能正文/状态。
    // `skills_paused` = 全局暂停的 id 数组；`skill_scopes` = id → 项目名（缺省/global 为全项目可用）。
    let settings = read_settings_json();
    let paused: std::collections::HashSet<String> = settings
        .get("skills_paused")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).map(str::to_string).collect())
        .unwrap_or_default();
    let skill_scopes: std::collections::HashMap<String, String> = settings
        .get("skill_scopes")
        .and_then(|v| v.as_object())
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|p| (k.clone(), p.trim().to_string())))
                .collect()
        })
        .unwrap_or_default();
    let cands: Vec<SkillCandidate> = skills
        .into_iter()
        .filter(|s| {
            if paused.contains(&s.id) {
                return false;
            }
            if let Some(bound) = skill_scopes.get(&s.id) {
                if !bound.is_empty() && bound != "global" && bound != project {
                    return false;
                }
            }
            allowed_skills
                .map(|allow| allow.iter().any(|id| id == &s.id))
                .unwrap_or(true)
        })
        .map(|s| SkillCandidate {
            id: s.id,
            summary: s.summary,
            body: s.body,
            salience: s.salience,
            created_at: s.created_at,
            kind: "skill",
        })
        .chain(patterns.into_iter().map(|p| SkillCandidate {
            id: p.id,
            summary: p.summary,
            body: p.body,
            salience: p.salience,
            created_at: p.created_at,
            kind: "pattern",
        }))
        .collect();
    let adoption = st
        .bus
        .with_store(|s| s.adoption_stats())
        .unwrap_or_default();
    // 召回条数与最低分：设置页可调，默认 3 / 0（与旧常量一致）。
    let limit = effective("memory_recall_limit", "HARNESS_MEMORY_RECALL_LIMIT")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(harness::core::lessons::INJECT_LIMIT)
        .clamp(1, 20);
    let min_score = effective("memory_recall_threshold", "HARNESS_MEMORY_RECALL_THRESHOLD")
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    harness::core::lessons::select_injections_tuned(
        &rows,
        &cands,
        input,
        harness::bus::now_ms(),
        &adoption,
        harness::core::lessons::RecallTuning {
            limit,
            min_score,
        },
    )
}

/// 最近的经验，旧 → 新。`curl localhost:7717/api/lessons` 就能回答
/// "它到底记住了什么、有没有重复、哪条被反复验证有效" —— 这类问题
/// 不该逼人翻 SQLite。出参带 salience / hits：置信度机制（mark_lessons_hit）
/// 落地后，这两个数字就是"经验层有没有在动"的行为证据。
async fn lessons_list(State(st): State<AppState>) -> impl IntoResponse {
    let rows = st
        .bus
        .with_store(|s| s.recent_lesson_rows(20))
        .unwrap_or_default();
    let scopes = st
        .bus
        .with_store(|s| s.memory_scopes("lesson"))
        .unwrap_or_default();
    let lessons: Vec<_> = rows
        .iter()
        // 旧版本把“这一轮发生了什么/答案是什么”写成了经验。它们留在库里可追溯，
        // 但不该出现在界面和星图里：换个城市再问，这些句子只会把人带偏。
        .filter(|r| {
            !(r.body.contains("这一轮")
                || r.body.contains("拿到结果")
                || r.body.contains("一次通过")
                || r.body.contains("最后被采纳的是"))
        })
        .map(|r| {
            json!({
                "id": r.id,
                "body": r.body,
                "salience": r.salience,
                "hits": r.hits,
                "project": scopes
                    .get(&r.id)
                    .and_then(|s| s.strip_prefix("project:"))
                    .unwrap_or("main"),
                "created_at": r.created_at,
            })
        })
        .collect();
    Json(json!({ "count": lessons.len(), "lessons": lessons }))
}

/* ================================================================== *
 * 长期事实（L1b：环境与项目）
 *
 * 三个入口，语义各不相同：
 *   GET  /api/memories              看它到底知道什么（可选 ?q= 走全文检索）
 *   POST /api/memories              人手动记一条（或改一条：带 id 就是 update）
 *   POST /api/memories/:id/rollback 改错了回滚到上一版（git 管不到库里的行，流水才是退路）
 * ================================================================== */

/// 「这条是不是短命的」——天气、气温、湿度这类描述过一夜就错，
/// 它们混进长期记忆会让「长期」变成一锅当天快照。界面据此分到「短期」页，
/// 长期页只留真正跨会话成立的。
fn looks_volatile(kind: &str, body: &str) -> bool {
    if kind != "env" {
        return false;
    }
    const HINTS: [&str; 14] = [
        "天气", "气温", "温度", "湿度", "降水", "降雨", "晴", "多云", "阴天", "小雨", "大雨",
        "雷", "雾", "空气质量",
    ];
    HINTS.iter().any(|h| body.contains(h))
}

fn fact_json(r: &harness::store::FactRow) -> serde_json::Value {
    json!({
        "id": r.id,
        "kind": r.kind,
        "scopeRef": r.scope_ref,
        "text": r.body,
        "pinned": r.pinned,
        "salience": r.salience,
        "hits": r.hits,
        "createdAt": r.created_at,
        "volatile": looks_volatile(&r.kind, &r.body),
    })
}

/// 从库里重读事实并刷新缓存。**写完必须调** —— 只写库不刷缓存的话，
/// "面板上有了、下一轮 prompt 里没有"就是最难查的那种不一致。
fn reload_facts(st: &AppState) {
    match st.bus.with_store(|s| s.list_facts(memory::FACT_KEEP_ROWS)) {
        Ok(rows) => st.facts.replace(rows),
        Err(e) => tracing::warn!("事实层重读失败：{e}"),
    }
}

async fn memories_list(
    State(st): State<AppState>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let query = q.get("q").map(|s| s.trim().to_string()).unwrap_or_default();
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(32);
    let project = q.get("project").map(|s| s.trim()).filter(|s| !s.is_empty());
    let all = q.get("all").map(|v| v == "1").unwrap_or(false);
    let rows = if query.is_empty() && all {
        // 设置页的记忆星图要看全部项目，否则项目事实永远连不进图。
        let mut rows = st
            .bus
            .with_store(|s| s.list_note_facts(limit))
            .unwrap_or_default();
        rows.retain(|r| {
            matches!(
                r.kind.as_str(),
                "env" | "project" | "trap" | "experience" | "lesson" | "pattern"
            )
        });
        rows
    } else if query.is_empty() {
        let mut rows = st
            .bus
            .with_store(|s| s.list_facts(limit))
            .unwrap_or_default();
        if let Some(p) = project {
            let extra = st
                .bus
                .with_store(|s| s.list_project_facts(p, limit))
                .unwrap_or_default();
            rows.extend(extra);
        }
        rows
    } else {
        let rows = st
            .bus
            .with_store(|s| s.search_memories(&query, limit))
            .unwrap_or_default();
        // 搜到了别的项目的记忆也不能端出来：项目事实只在它自己的项目里可见；
        // 踩坑/经验属于共享长期记忆，不按项目隔离。
        let keep_project = project.map(|p| format!("project:{p}"));
        rows.into_iter()
            .filter(|r| {
                r.scope_ref == "user:owner"
                    || r.scope_ref.starts_with("agent:")
                    || keep_project.as_deref() == Some(r.scope_ref.as_str())
                    || matches!(
                        r.kind.as_str(),
                        "lesson" | "experience" | "trap" | "pattern"
                    )
            })
            .collect()
    };
    let items: Vec<_> = rows.iter().map(fact_json).collect();
    Json(json!({
        "count": items.len(),
        "query": query,
        "memories": items,
    }))
}

#[derive(Deserialize)]
struct FactWrite {
    /// env | project。传绕了会被 400 挡下 —— 事实层只认这两种。
    kind: String,
    text: String,
    /// 写项目记忆时传项目目录名；不传 = 全局事实。
    #[serde(default)]
    project: Option<String>,
    /// 写某个岗位的私有记忆时传岗位 id。与 `project` 互斥。
    #[serde(default, rename = "agentId")]
    agent_id: Option<String>,
    /// 不传 = 沿用默认（新增时 false、更新时不动）。
    #[serde(default)]
    pinned: Option<bool>,
    /// 有 id = 改这一条（补丁式更新 + 写流水）；没有 = 新增。
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize)]
struct FactPin {
    pinned: bool,
}

#[derive(serde::Deserialize)]
struct PatchBody {
    #[serde(default)]
    patch: Vec<harness::core::memory_patch::PatchLine>,
}

/// 补丁审计目录。跟着库走：`HARNESS_DB` 改了，审计文件也跟着搬家。
fn patch_dir() -> std::path::PathBuf {
    std::path::Path::new(&db_path())
        .parent()
        .unwrap_or_else(|| std::path::Path::new("data"))
        .join("memory")
        .join("patches")
}

/// `GET /api/memories/patches?limit=20` —— 最近几批补丁的一行摘要。
async fn patch_list(State(_st): State<AppState>) -> impl IntoResponse {
    let dir = patch_dir();
    let mut files: Vec<(std::time::SystemTime, String)> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .map(|e| {
                    let at = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::UNIX_EPOCH);
                    (at, e.file_name().to_string_lossy().to_string())
                })
                .collect()
        })
        .unwrap_or_default();
    // 文件名里带毫秒时间戳，按名字倒序就是按时间倒序；没有时间戳的老文件靠 mtime 兜底。
    files.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
    files.truncate(20);

    let items: Vec<serde_json::Value> = files
        .into_iter()
        .filter_map(|(_, name)| {
            let text = std::fs::read_to_string(dir.join(&name)).ok()?;
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            let res = &v["result"];
            let skipped: Vec<String> = res["records"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|r| r["skipped"].as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            Some(json!({
                "name": name,
                "at": v["at"],
                "run": v["run"],
                "add": res["add"],
                "update": res["update"],
                "delete": res["delete"],
                "skipped": skipped,
            }))
        })
        .collect();
    (
        StatusCode::OK,
        Json(json!({"ok": true, "count": items.len(), "items": items})),
    )
}

/// `GET /api/memories/patches/{name}` —— 一整份补丁（原始行 + 逐行结果）。
async fn patch_detail(Path(name): Path<String>) -> impl IntoResponse {
    // 只认纯文件名：`../` 之类一律 400，不让它变成任意文件读取口。
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "文件名不合法"})),
        );
    }
    match std::fs::read_to_string(patch_dir().join(&name)) {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(v) => (StatusCode::OK, Json(v)),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("补丁文件不是合法 JSON：{e}")})),
            ),
        },
        Err(_) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "没有这份补丁记录"})),
        ),
    }
}

/// `GET /api/memories/stale` —— 从没被展开过、又放了一个多月的记忆。
///
/// 只给建议不动数据：自动删记忆的风险远大于收益 —— 一条"从没进过 prompt"
/// 的事实，可能只是因为它排在第 9 位，而不是因为它没用。
async fn stale_facts(State(st): State<AppState>) -> impl IntoResponse {
    const STALE_DAYS: i64 = 30;
    let now = harness::bus::now_ms();
    let cutoff = now - STALE_DAYS * 86_400_000;
    let rows = st
        .bus
        .with_store(|s| s.list_facts(512))
        .unwrap_or_default();
    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .filter(|r| !r.pinned && r.hits <= 0 && r.created_at <= cutoff)
        .take(8)
        .map(|r| {
            json!({
                "id": r.id,
                "kind": r.kind,
                "text": r.body,
                "createdAt": r.created_at,
                "days": ((now - r.created_at) / 86_400_000).max(0),
            })
        })
        .collect();
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "days": STALE_DAYS,
            "count": items.len(),
            "items": items,
            "note": "从没被注入过、且超过 30 天。作废只会归档，不物理删除。",
        })),
    )
}

/// `POST /api/memories/patch` —— 手写记忆补丁。
///
/// 和睡眠整理共用 `apply_memory_patch`：同一套定位、判重、审计。
/// 一次最多 8 行；某行定位不唯一/内容不合法不会让整份失败，只会被跳过并
/// 在返回里写明原因 —— 半成功比全失败有用，而且结果有据可查。
async fn apply_patch_route(
    State(st): State<AppState>,
    Json(body): Json<PatchBody>,
) -> impl IntoResponse {
    if body.patch.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "patch 是空数组，没有可执行的动作"})),
        );
    }
    let run = harness::domain::ids::RunId::from_raw(format!("run_patch_{}", uuid_like()));
    let now = harness::bus::now_ms();
    let out = apply_memory_patch(&st, &body.patch, &run, "human", now);
    (StatusCode::OK, Json(out))
}

async fn add_fact(State(st): State<AppState>, Json(body): Json<FactWrite>) -> impl IntoResponse {
    let Some(kind) = memory::FactKind::parse(&body.kind) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "kind 只能是 env（环境）或 project（项目）"})),
        );
    };
    let text = match memory::vet(&body.text) {
        Ok(t) => t,
        Err(r) => return (StatusCode::BAD_REQUEST, Json(json!({"error": r.reason()}))),
    };

    // 改已有的：补丁式更新，旧值进 memory_edits
    if let Some(id) = body.id.as_deref() {
        let reason = body.reason.clone().unwrap_or_else(|| "人手动修改".into());
        let ok = st
            .bus
            .with_store(|s| s.update_memory(id, &text, &reason, "human", None, harness::bus::now_ms()))
            .unwrap_or(false);
        if !ok {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"error": "没有这条记忆（可能已归档或删掉了）"})),
            );
        }
        if let Some(p) = body.pinned {
            st.bus.with_store(|s| s.set_fact_pinned(id, p)).ok();
        }
        reload_facts(&st);
        return (StatusCode::OK, Json(json!({"ok": true, "updated": id})));
    }

    let id = format!("mem_{}", uuid_like());
    let at = harness::bus::now_ms();
    let project = body.project.as_deref().map(str::trim).filter(|p| {
        !p.is_empty()
            && !p.contains("..")
            && !p.contains('/')
            && !p.contains('\\')
            && !p.contains(':')
    });
    let agent = body
        .agent_id
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty());
    if agent.is_some() && project.is_some() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "项目事实和岗位私有事实不能同时写：一次只落一个 scope"})),
        );
    }
    // 岗位必须真实存在，否则会写出一个永远不会被任何 runtime 读到的孤儿 scope。
    if let Some(a) = agent {
        let exists = st.team.snapshot().agents.iter().any(|s| s.id == a);
        if !exists {
            return (
                StatusCode::BAD_REQUEST,
                Json(
                    json!({"error": format!("没有 id 为「{a}」的岗位；先建岗位再写它的私有记忆")}),
                ),
            );
        }
    }
    match st.bus.with_store(|s| {
        if let Some(a) = agent {
            return s.put_agent_fact(
                &id,
                a,
                kind.as_str(),
                &text,
                body.pinned.unwrap_or(false),
                None,
                at,
            );
        }
        if kind == memory::FactKind::Project {
            if let Some(p) = project {
                return s.put_project_fact(
                    &id,
                    p,
                    kind.as_str(),
                    &text,
                    body.pinned.unwrap_or(false),
                    None,
                    at,
                );
            }
        }
        s.put_fact(
            &id,
            kind.as_str(),
            &text,
            body.pinned.unwrap_or(false),
            None,
            at,
        )
    }) {
        Ok(v) => {
            reload_facts(&st);
            let saved_id = if v.duplicated {
                serde_json::Value::Null
            } else {
                json!(id)
            };
            (
                StatusCode::OK,
                Json(json!({"ok": true, "duplicated": v.duplicated, "id": saved_id})),
            )
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("落库失败：{e}")})),
        ),
    }
}

/// 生成一个记忆 id。不用 uuid crate 的直接理由：bin 这边只需要一个
/// "同一毫秒也不撞"的唯一串，时间和进程内计数就够了，不值得为此多引一个依赖入口。
fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    format!("{:x}{:04x}", harness::bus::now_ms(), n)
}

async fn fact_edits(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let rows = st
        .bus
        .with_store(|s| s.memory_edits(&id))
        .unwrap_or_default();
    let edits: Vec<_> = rows
        .iter()
        .map(|e| {
            json!({
                "id": e.id,
                "op": e.op,
                "oldBody": e.old_body,
                "newBody": e.new_body,
                "reason": e.reason,
                "actor": e.actor,
                "runId": e.run_id,
                "ts": e.ts,
            })
        })
        .collect();
    Json(json!({"count": edits.len(), "edits": edits}))
}

async fn fact_rollback(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let at = harness::bus::now_ms();
    match st.bus.with_store(|s| s.rollback_memory(&id, at)) {
        Ok(Some(row)) => {
            reload_facts(&st);
            (
                StatusCode::OK,
                Json(json!({"ok": true, "memory": fact_json(&row)})),
            )
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "没有可回滚的版本（或这条记忆已经不存在）"})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("回滚失败：{e}")})),
        ),
    }
}

/// 置顶 / 取消置顶。只动状态不动正文：置顶是"优先占注入预算"，
/// 不是一次内容修改，所以不写 update 流水（否则历史里全是正文没变的空记录）。
async fn pin_fact(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<FactPin>,
) -> impl IntoResponse {
    match st.bus.with_store(|s| s.set_fact_pinned(&id, body.pinned)) {
        Ok(true) => {
            reload_facts(&st);
            (
                StatusCode::OK,
                Json(json!({"ok": true, "pinned": body.pinned})),
            )
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "没有这条事实（可能已归档，或它不是 env/project）"})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("置顶失败：{e}")})),
        ),
    }
}

#[derive(Deserialize)]
struct FactShare {
    #[serde(default)]
    agents: Vec<String>,
    #[serde(default)]
    all: bool,
}

/// POST /api/memories/{id}/share —— 把一条岗位私有事实授权给其他岗位读取。
/// 归属（主人）不变，只扩读权限；其他岗位的事实不会被改写或合并。
async fn share_fact(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<FactShare>,
) -> impl IntoResponse {
    let row = st
        .bus
        .with_store(|s| s.list_facts(2000))
        .unwrap_or_default()
        .into_iter()
        .find(|r| r.id == id);
    let Some(row) = row else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这条事实"})),
        );
    };
    let Some((owner, _, _)) = harness::core::memory::parse_agent_scope(&row.scope_ref) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "只有岗位私有事实可以共享（全局/项目事实本来就所有岗位可读）"})),
        );
    };
    let known: Vec<String> = st
        .team
        .snapshot()
        .agents
        .iter()
        .map(|a| a.id.as_str().to_string())
        .collect();
    let extra: Vec<String> = body
        .agents
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|a| !a.is_empty() && known.iter().any(|k| k == a))
        .collect();
    let scope = harness::core::memory::compose_agent_scope(&owner, &extra, body.all);
    match st.bus.with_store(|s| s.set_memory_scope(&id, &scope)) {
        Ok(true) => {
            reload_facts(&st);
            (
                StatusCode::OK,
                Json(json!({"ok": true, "scopeRef": scope, "owner": owner, "agents": extra, "all": body.all})),
            )
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这条事实"})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("更新共享范围失败：{e}")})),
        ),
    }
}

/// 删除一条长期事实。产品语义是**软归档**而不是物理删除：
/// 整理轮/手滑误删都能在历史里找回，也符合"不丢已有记忆"。
async fn delete_fact(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let at = harness::bus::now_ms();
    match st
        .bus
        .with_store(|s| s.archive_memory(&id, "人手动删除", "human", at))
    {
        Ok(true) => {
            reload_facts(&st);
            (StatusCode::OK, Json(json!({"ok": true, "archived": id})))
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "没有这条事实（可能已经归档）"})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("归档失败：{e}")})),
        ),
    }
}

/// POST /api/memories/clear —— 清空长期事实（软归档，可恢复）。
/// 只处理 env/project 这两类事实；偏好、技能、经验不在此列，不会被顺手清掉。
async fn clear_facts(State(st): State<AppState>) -> impl IntoResponse {
    let at = harness::bus::now_ms();
    let rows = st
        .bus
        .with_store(|s| s.list_facts(1000))
        .unwrap_or_default();
    let cleared = st
        .bus
        .with_store(|s| {
            let mut n = 0usize;
            for r in &rows {
                if matches!(r.kind.as_str(), "env" | "project")
                    && s.archive_memory(&r.id, "用户手动清空事实记忆", "human", at)
                        .unwrap_or(false)
                {
                    n += 1;
                }
            }
            Ok(n)
        })
        .unwrap_or(0);
    reload_facts(&st);
    (
        StatusCode::OK,
        Json(json!({"ok": true, "cleared": cleared, "note": "已软归档；偏好、技能与经验不受影响"})),
    )
}

/* ================================================================== *
 * 整理轮（M2）：规则出候选 + 一次裁决
 * ================================================================== */

#[derive(Deserialize, Default)]
struct TidyBody {
    /// true = 只看候选与裁决，不落库。用于"先看看它会怎么整"。
    #[serde(default)]
    dry_run: bool,
}

async fn tidy_memories(
    State(st): State<AppState>,
    Json(body): Json<TidyBody>,
) -> impl IntoResponse {
    match run_tidy(&st, body.dry_run).await {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err((code, msg)) => (code, Json(json!({"error": msg}))),
    }
}

/// 整理一次。**候选由规则算**（纯函数、可复现），模型只回答每条候选
/// keep/replace/drop。解析失败 = NOOP —— 一条 JSON 格式问题不该删掉真记忆。
async fn run_tidy(st: &AppState, dry_run: bool) -> Result<serde_json::Value, (StatusCode, String)> {
    let now = harness::bus::now_ms();
    // 整理要看全量事实（94 条 active 早超过注入预算的 32 条）；只取 32 条
    // 会让排在后面的项目事实永远进不了整理轮。
    let rows = st
        .bus
        .with_store(|s| s.list_tidy_facts(512))
        .unwrap_or_default();
    let cands = harness::core::tidy::candidates(&rows, now);
    if cands.is_empty() {
        return Ok(json!({
            "candidates": 0,
            "decisions": 0,
            "applied": Vec::<String>::new(),
            "dryRun": dry_run,
            "note": "没有需要整理的候选（没有相似或陈旧的事实）",
        }));
    }

    // 没有真模型（mock 引擎）时不瞎猜：如实说"整理需要模型"
    let Some(llm) = st.llm.clone() else {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "当前引擎没有可用模型，整理轮只出候选不裁决".into(),
        ));
    };

    let req = ChatRequest {
        system: harness::core::tidy::system_prompt().to_string(),
        messages: vec![ChatMessage::user(harness::core::tidy::user_prompt(&cands))],
        json: true,
        // 800 不够：e4b 这类带 reasoning 的模型会把 800 全用在思考上，
        // content 返回空串（finish_reason=length），整理永远解析不出来。
        max_tokens: Some(2048),
        tools: Vec::new(),
        tool_choice: None,
    };
    let raw = llm
        .complete(&req)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("整理裁决调用失败：{e}")))?;
    let verdicts = harness::core::tidy::parse_verdicts(&raw.text, cands.len());
    if verdicts.is_empty() {
        tracing::warn!("整理裁决解析失败，按 NOOP 处理（候选 {} 条）", cands.len());
        return Ok(json!({
            "candidates": cands.len(),
            "decisions": 0,
            "applied": Vec::<String>::new(),
            "dryRun": dry_run,
            "note": "裁决输出无法解析，这次不整理（宁可不动，也不误删）",
        }));
    }

    let applied: Vec<String> = if dry_run {
        verdicts
            .iter()
            .map(|v| format!("#{} {} {}", v.idx, v.action.as_str(), v.reason))
            .collect()
    } else {
        let notes = st
            .bus
            .with_store(|s| Ok(harness::core::tidy::apply(s, &cands, &verdicts, now)))
            .unwrap_or_default();
        reload_facts(st);
        notes
    };
    let changed = !dry_run && !applied.is_empty();
    if changed {
        // 整理完立刻投影一次：vault 里看到的应该是整理后的样子
        export_if_configured(st);
    }
    Ok(json!({
        "candidates": cands.len(),
        "decisions": verdicts.len(),
        "applied": applied,
        "changed": changed,
        "dryRun": dry_run,
    }))
}

/* ================================================================== *
 * Obsidian 只读投影（M3）
 * ================================================================== */

/// 当前配置的 vault 目录（空 = 不投影）。
fn vault_dir() -> Option<std::path::PathBuf> {
    effective("vault_dir", "HARNESS_VAULT_DIR")
        .map(std::path::PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// 生成并写入 `MEMORY.md`。返回落地路径。
fn export_note(st: &AppState) -> Result<std::path::PathBuf, String> {
    let dir = vault_dir()
        .ok_or_else(|| "没有配置 vault_dir：先在「设置 → 助手」填 Obsidian 库的路径".to_string())?;
    let facts = st
        .bus
        .with_store(|s| s.list_note_facts(64))
        .map_err(|e| format!("读事实失败：{e}"))?;
    let prefs = st.persona.snapshot().memory_texts();
    let note = harness::core::vault::render_memory_note(&facts, &prefs, harness::bus::now_ms());
    harness::core::vault::write_note(&dir, &note)
        .map_err(|e| format!("写 {} 失败：{e}", dir.display()))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SyncFact {
    id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    pinned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SyncSnap {
    #[serde(default)]
    facts: Vec<SyncFact>,
}

/// 把 `MEMORY.md` 的改动回流到事实层，再把库里新的改动写回文件。
///
/// 冲突判定用**上一次同步的快照**做三方比较，而不是"文件永远赢"：
/// - 只有文件变了 → 文件写回库；
/// - 只有库变了 → 库写回文件；
/// - 两边都变了且不一样 → 文件赢，但在返回里点名，让人知道被覆盖过。
///
/// 删除也是同理：快照里有、文件里没、库里没再改动 → 软归档（不是物理删）。
/// 这样在 Obsidian 里删一条是真的生效，而不是下次导出又冒出来。
fn sync_note(st: &AppState) -> Result<serde_json::Value, String> {
    let dir = vault_dir()
        .ok_or_else(|| "没有配置 vault_dir：先在「设置 → 助手」填 Obsidian 库的路径".to_string())?;
    let note_path = dir
        .join(harness::core::vault::VAULT_SUBDIR)
        .join(harness::core::vault::NOTE_NAME);
    let side_path = dir
        .join(harness::core::vault::VAULT_SUBDIR)
        .join(".tokenbuddy-sync.json");
    let old_text = std::fs::read_to_string(&note_path).unwrap_or_default();
    let old_snap: SyncSnap = std::fs::read_to_string(&side_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let old_map: std::collections::HashMap<String, SyncFact> = old_snap
        .facts
        .iter()
        .map(|f| (f.id.clone(), f.clone()))
        .collect();

    let mut facts = st
        .bus
        .with_store(|s| s.list_note_facts(64))
        .map_err(|e| format!("读事实失败：{e}"))?;
    let parsed = harness::core::vault::parse_memory_note(&old_text);
    let parsed_ids: std::collections::HashSet<String> = parsed
        .iter()
        .filter(|p| !p.id.is_empty())
        .map(|p| p.id.clone())
        .collect();

    let normalize = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let now = harness::bus::now_ms();
    let mut updated = 0usize;
    let mut pinned = 0usize;
    let mut conflicts = 0usize;
    let mut created = 0usize;
    let mut archived = 0usize;

    // 1) 文件 → 库。
    for (i, p) in parsed.iter().enumerate() {
        if p.id.is_empty() {
            let id = format!("mem_{}_{}", now, i);
            let saved = if let Some(project) = p.scope_ref.strip_prefix("project:") {
                st.bus.with_store(|s| {
                    s.put_project_fact(&id, project, &p.kind, &p.body, p.pinned, None, now)
                })
            } else {
                st.bus
                    .with_store(|s| s.put_fact(&id, &p.kind, &p.body, p.pinned, None, now))
            }
            .map_err(|e| format!("写事实失败：{e}"))?;
            if saved.duplicated {
                continue;
            }
            created += 1;
            continue;
        }
        let Some(db) = facts.iter().find(|f| f.id == p.id) else {
            continue;
        };
        let db_body = db.body.clone();
        let db_pinned = db.pinned;
        let snap = old_map.get(&p.id);
        let file_changed = snap
            .map(|s| normalize(&s.body) != normalize(&p.body))
            .unwrap_or_else(|| normalize(&db_body) != normalize(&p.body));
        let db_changed = snap
            .map(|s| normalize(&s.body) != normalize(&db_body))
            .unwrap_or(false);
        if file_changed && normalize(&db_body) != normalize(&p.body) {
            if db_changed {
                conflicts += 1;
            }
            st.bus
                .with_store(|s| {
                    s.update_memory(&p.id, &p.body, "obsidian 双向同步", "obsidian", None, now)
                })
                .map_err(|e| format!("更新事实失败：{e}"))?;
            if let Some(db) = facts.iter_mut().find(|f| f.id == p.id) {
                db.body = p.body.clone();
            }
            updated += 1;
        }
        if p.pinned != db_pinned {
            st.bus
                .with_store(|s| s.set_fact_pinned(&p.id, p.pinned))
                .map_err(|e| format!("置顶失败：{e}"))?;
            if let Some(db) = facts.iter_mut().find(|f| f.id == p.id) {
                db.pinned = p.pinned;
            }
            pinned += 1;
        }
    }

    // 2) 文件里删掉的条目 → 软归档（只在"库里也没再改过"时执行）。
    for f in old_snap.facts.iter() {
        if parsed_ids.contains(&f.id) {
            continue;
        }
        let Some(db) = facts.iter().find(|r| r.id == f.id) else {
            continue;
        };
        if normalize(&db.body) != normalize(&f.body) {
            continue; // 库里后来又改过：以库为准，不因文件缺一行就删
        }
        if st
            .bus
            .with_store(|s| s.archive_memory(&f.id, "obsidian 文件里删除了这条", "obsidian", now))
            .map_err(|e| format!("归档失败：{e}"))?
        {
            archived += 1;
        }
    }
    if archived > 0 {
        facts = st
            .bus
            .with_store(|s| s.list_note_facts(64))
            .map_err(|e| format!("读事实失败：{e}"))?;
    }

    // 3) 库 → 文件，并留下这次的三方快照。
    let prefs = st.persona.snapshot().memory_texts();
    let note = harness::core::vault::render_memory_note(&facts, &prefs, now);
    let note_path = harness::core::vault::write_note(&dir, &note)
        .map_err(|e| format!("写 MEMORY.md 失败：{e}"))?;
    let snap = SyncSnap {
        facts: facts
            .iter()
            .map(|f| SyncFact {
                id: f.id.clone(),
                kind: f.kind.clone(),
                body: f.body.clone(),
                pinned: f.pinned,
            })
            .collect(),
    };
    if let Ok(s) = serde_json::to_string_pretty(&snap) {
        let _ = harness::core::vault::write_at(
            &dir,
            harness::core::vault::VAULT_SUBDIR,
            ".tokenbuddy-sync.json",
            &s,
        );
    }

    Ok(json!({
        "ok": true,
        "path": note_path.display().to_string(),
        "imported": created,
        "updated": updated,
        "pinned": pinned,
        "archived": archived,
        "conflicts": conflicts,
    }))
}

async fn sync_vault(State(st): State<AppState>) -> impl IntoResponse {
    match sync_note(&st) {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

/// 尽力而为的自动投影：失败只 warn，不影响任务。
fn export_if_configured(st: &AppState) {
    if vault_dir().is_none() {
        return;
    }
    match export_note(st) {
        Ok(p) => tracing::info!("记忆已投影到 Obsidian：{}", p.display()),
        Err(e) => tracing::warn!("Obsidian 投影失败（不影响本轮）：{e}"),
    }
}

/// 把这一轮追加进当天的日志（`记忆/日志/YYYY-MM-DD.md`）。
///
/// 为什么用"追加"而不是"每天重写一份"：日志是流水。重写要么得先读全量再拼
/// （等于每次写整份），要么会在某次崩溃里把前半天弄丢 —— 而人翻日志恰恰是想
/// 看"今天早些时候干了什么"。
fn daily_log_if_configured(st: &AppState, r: &harness::core::orchestrator::RunReport, input: &str) {
    let Some(dir) = vault_dir() else { return };
    let tasks: Vec<(String, String, u32)> = r
        .tasks
        .iter()
        .map(|t| (t.title.clone(), t.state.as_str().to_string(), t.attempts))
        .collect();
    // 交付路径只在**文件真的存在**时才写进日志。
    // rel_path 只是按 run_id 推出来的名字：一轮没有交付物时（比如"只记住"）它照样
    // 算得出路径，写进日志就等于日志里挂了一个打不开的文件链接 —— 翻日志的人
    // 会以为"这轮交付丢了"，而其实这轮本来就没产出。
    let deliverable = st.deliverables.as_ref().and_then(|d| {
        let rel = d.rel_path(r.run_id.as_str()).ok()?;
        let abs = st
            .ws
            .as_ref()?
            .root()
            .join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        abs.is_file().then_some(rel)
    });
    let digest = vault::TurnDigest {
        run_id: r.run_id.as_str(),
        input,
        summary: &r.summary,
        tasks: &tasks,
        rejections: r.rejections,
        duration_ms: r.duration_ms,
        cancelled: r.cancelled,
        deliverable: deliverable.as_deref(),
    };
    let at = harness::bus::now_ms();
    match vault::append_daily(&dir, at, &vault::render_daily_entry(&digest, at)) {
        Ok(p) => tracing::info!("今日日志已追加：{}", p.display()),
        Err(e) => tracing::warn!("每日日志写入失败（不影响本轮）：{e}"),
    }
}

/// 会话收尾 → 一份人读版归档包（`记忆/归档/<会话名>-<日期>.md`）。
///
/// 用"会话"当项目粒度：这套界面里一次连续对话就是一个项目过程，会话标题就是
/// 项目的名字。
///
/// **不默认自动归档**：那会让长期项目在某天悄悄多出一堆文件，而人根本没想收尾。
/// 自动归档默认 15 天没活动就收尾（`auto_archive_days = 0` 可关），
/// 同一会话归档过一次就打 `sessions.archived_at` 戳，不会一天多一份；
/// 想接着干就 `POST /api/sessions/:id/restore` 还原，归档文件保留。
async fn archive_session(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let (code, body) = match archive_to_vault(&st, &id) {
        Ok((path, turns)) => {
            // 手动归档也算归档过：自动扫描不该再为它生成第二份。
            if let Err(e) = st
                .bus
                .with_store(|s| s.mark_session_archived(&id, harness::bus::now_ms()))
            {
                tracing::warn!("归档戳写入失败（不影响归档本身）：{e}");
            }
            (
                StatusCode::OK,
                json!({"ok": true, "path": path.display().to_string(), "turns": turns}),
            )
        }
        Err((code, msg)) => (code, json!({"ok": false, "error": msg})),
    };
    (code, Json(body))
}

/// 归档的实际动作。手动接口与自动扫描共用这一份 —— 两处各写一遍，
/// 迟早出现"自动归档少了交付物、手动归档有"这种漂移。
fn archive_to_vault(
    st: &AppState,
    id: &str,
) -> Result<(std::path::PathBuf, usize), (StatusCode, String)> {
    let Some(dir) = vault_dir() else {
        return Err((
            StatusCode::BAD_REQUEST,
            "没有配置 vault_dir：先在「设置 → 助手」填 Obsidian 库的路径".to_string(),
        ));
    };
    let turns = st
        .bus
        .with_store(|s| s.turns_of(id, 500))
        .unwrap_or_default();
    if turns.is_empty() {
        return Err((
            StatusCode::NOT_FOUND,
            "这个会话还没有跑过任务，没有可归档的过程".to_string(),
        ));
    }
    let title = st
        .bus
        .with_store(|s| s.sessions(200))
        .unwrap_or_default()
        .into_iter()
        .find(|s| s.id == id)
        .map(|s| s.title)
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| {
            turns
                .first()
                .map(|t| t.input.lines().next().unwrap_or("").trim().to_string())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "未命名会话".to_string())
        });
    // 交付路径要 borrow 到 views 里，所以先落成 Vec 再取引用 ——
    // 直接在内层 map 里 `.as_deref()` 会借到一个临时 Option
    let deliverables: Vec<Option<String>> = turns
        .iter()
        .map(|t| {
            st.deliverables
                .as_ref()
                .and_then(|d| d.rel_path(t.run_id.as_str()).ok())
        })
        .collect();
    let views: Vec<vault::ArchiveTurn<'_>> = turns
        .iter()
        .zip(deliverables.iter())
        .map(|(t, d)| vault::ArchiveTurn {
            at: t.started_at,
            input: &t.input,
            summary: &t.summary,
            run_id: t.run_id.as_str(),
            deliverable: d.as_deref(),
        })
        .collect();

    let at = harness::bus::now_ms();
    let body = vault::render_archive(id, &title, &views, at);
    let name = archive_file_name(&dir, &title, &vault::date_of(at), id);
    match vault::write_at(&dir, vault::ARCHIVE_SUBDIR, &name, &body) {
        Ok(p) => Ok((p, views.len())),
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("写归档失败：{e}"),
        )),
    }
}

/// 自动归档的默认天数。设成 0 等于默认不归档；这里选 15 是产品默认：
/// 半个月没动过的会话基本就是收尾了，留在列表里只会让人翻不到当前项目。
const DEFAULT_ARCHIVE_DAYS: f64 = 15.0;

/// 自动归档：默认 15 天没活动就收尾（`auto_archive_days = 0` 可关）。
///
/// 触发点是每轮跑完之后，在后台尽力而为 —— 归档慢或失败不该让这一轮报错。
/// 一次最多扫 5 个，避免第一次打开开关时一口气把几十个旧会话写成文件。
/// 归档文件名：`<会话名>-<日期>.md`；同一天里两个**同名会话**撞上时，
/// 后一个带会话 id 尾缀。
///
/// 不做这件事的后果是真盖掉：真机库里就有两个会话都叫「今天天气如何」，
/// 同一天各归档一次，第二份把第一份整份覆盖 —— 而两次归档都"成功"，
/// 谁也不会发现少了一份过程。
///
/// 判据是文件正文里的 run_id：同一个会话再归档一次应该覆盖自己的旧文件
/// （内容更新了），只有"别人的文件"才让路。
fn archive_file_name(dir: &std::path::Path, title: &str, date: &str, id: &str) -> String {
    let base = format!("{}-{}.md", vault::sanitize_name(title), date);
    let target = dir
        .join(vault::ARCHIVE_SUBDIR.replace('/', std::path::MAIN_SEPARATOR_STR))
        .join(&base);
    if !target.exists() {
        return base;
    }
    let own = std::fs::read_to_string(&target)
        .map(|s| s.contains(&format!("session: {id}")))
        .unwrap_or(false);
    if own {
        return base; // 自己上次那份，覆盖更新
    }
    let tail: String = id
        .chars()
        .rev()
        .take(6)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{}-{}-{}.md", vault::sanitize_name(title), date, tail)
}

/// 还原：只清归档戳，**不删** vault 里那份归档。
///
/// 归档文件是"半年后还翻得到"的过程记录，还原是"这个项目又要接着干"——
/// 两件事互不冲突：戳决定自动扫描还扫不扫它，文件决定人还能不能翻到。
/// 还原之后这个会话回到正常列表，可以直接接着说话（历史都还在库里）。
async fn restore_session(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match st.bus.with_store(|s| s.clear_session_archived(&id)) {
        Ok(()) => (StatusCode::OK, Json(json!({"ok": true, "sessionId": id}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("清归档戳失败：{e}")})),
        ),
    }
}

fn auto_archive_if_enabled(st: &AppState) {
    // 默认 15 天：长期不动的项目自己收尾，别让会话列表一路长下去。
    // 显式填 0 = 关掉这个行为；填别的正数 = 用这个天数。
    let days = match effective("auto_archive_days", "HARNESS_AUTO_ARCHIVE_DAYS") {
        Some(s) if s.trim() == "0" => return,
        Some(s) => s.trim().parse::<f64>().unwrap_or(DEFAULT_ARCHIVE_DAYS),
        None => DEFAULT_ARCHIVE_DAYS,
    };
    if !(days > 0.0) {
        return;
    }
    if vault_dir().is_none() {
        return; // 没配 Obsidian 库就没地方落文件
    }
    let idle_before = harness::bus::now_ms() - (days * 86_400_000.0) as i64;
    let stale = st
        .bus
        .with_store(|s| s.stale_sessions(idle_before, 5))
        .unwrap_or_default();
    for s in stale {
        match archive_to_vault(st, &s.id) {
            Ok((p, turns)) => {
                if let Err(e) = st
                    .bus
                    .with_store(|x| x.mark_session_archived(&s.id, harness::bus::now_ms()))
                {
                    tracing::warn!("归档戳写入失败（下一轮可能重复归档）：{e}");
                }
                tracing::info!("自动归档会话 {}（{turns} 轮）→ {}", s.id, p.display());
            }
            Err((_, msg)) => tracing::warn!("自动归档跳过 {}：{msg}", s.id),
        }
    }
}

/// 技能池自动整理默认周期（天）。
const DEFAULT_TIDY_DAYS: f64 = 7.0;
/// 自动成熟门槛：至少观测 5 次、成功率 ≥ 80%。
const MATURE_MIN_OBSERVED: u32 = 5;
const MATURE_SUCCESS_RATE: f64 = 0.8;
/// 上次自动整理的落点。用文件 mtime 最省事：不需要再往库里加一列。
const AUTO_TIDY_MARKER: &str = "data/.last-auto-tidy";

/// 每轮跑完后做一次技能成熟判定。
///
/// 成功率高不等于"每次都要重新学"：一个已经稳定被采纳、用户也没提新需求的打法，
/// 再为它攒经验只会把同一句话换几种说法塞回 prompt。成熟后仍然参加召回，
/// 但编排器会跳过与它同主题的新经验沉淀。
fn auto_mature_skills(st: &AppState) {
    let rows = match st.bus.with_store(|s| s.recent_skills(64)) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("技能成熟判定读池失败（跳过）：{e}");
            return;
        }
    };
    let statuses = st
        .bus
        .with_store(|s| s.memory_statuses("skill"))
        .unwrap_or_default();
    let stats = st
        .bus
        .with_store(|s| s.adoption_stats())
        .unwrap_or_default();
    for r in rows {
        let status = statuses
            .get(&r.id)
            .cloned()
            .unwrap_or_else(|| "active".into());
        if status != "active" {
            continue;
        }
        let Some(stat) = stats.get(&r.id) else {
            continue;
        };
        let observed = stat.observed();
        if observed < MATURE_MIN_OBSERVED {
            continue;
        }
        let rate = f64::from(stat.used) / f64::from(observed);
        if rate < MATURE_SUCCESS_RATE {
            continue;
        }
        if let Ok(true) = st
            .bus
            .with_store(|s| s.set_memory_status("skill", &r.id, "mature"))
        {
            tracing::info!(
                "技能自动成熟：{}（{} / {} 次被采纳，{:.0}%）",
                r.title,
                stat.used,
                observed,
                rate * 100.0
            );
        }
    }
}

/// 按设置的天数跑一次技能池整理：合并同正文重复、归档长期没用的草稿。
/// 只碰技能，不碰事实/偏好；删除是 `archived` 软删除，行仍在库里。
fn auto_tidy_if_due(st: &AppState) {
    let days = match effective("auto_tidy_days", "HARNESS_AUTO_TIDY_DAYS") {
        Some(s) if s.trim() == "0" => return,
        Some(s) => s.trim().parse::<f64>().unwrap_or(DEFAULT_TIDY_DAYS),
        None => DEFAULT_TIDY_DAYS,
    };
    if !(days > 0.0) {
        return;
    }
    let now = harness::bus::now_ms();
    let marker = std::path::Path::new(AUTO_TIDY_MARKER);
    if let Ok(meta) = std::fs::metadata(marker) {
        if let Ok(modified) = meta.modified() {
            if let Ok(age) = modified.elapsed() {
                if age.as_millis() < (days * 86_400_000.0) as u128 {
                    return;
                }
            }
        }
    }
    let archived = tidy_skill_pool(st, days);
    if let Some(dir) = marker.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(marker, now.to_string());
    tracing::info!("自动整理技能池：归档 {archived} 条（周期 {days} 天）");
}

/// 返回归档了几条。判重看“同一主题”，不是逐字相等：旧技能标题是
/// 「簇首正文前 18 字…（N 条同主题经验）」，同一簇再攒一次只会改括号里的
/// 条数，正文也随条数变化。只认逐字相等等于永远清不掉这堆近重复。
///
/// 归组用标题的 bigram 共现（`covers_theme`），并保留一小段标题前缀兜底：
/// 「今天会下雨吗…」和「常用做法：「广州今天天气怎么样」…」虽然开头完全不同，
/// 但共享「今天 / 天气 / 这一轮」三个 bigram，应合成一条；只按标题前缀归组
/// 就会留下两条讲同一件事的技能。
fn tidy_skill_pool(st: &AppState, days: f64) -> usize {
    let rows = match st.bus.with_store(|s| s.recent_skills(500)) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("自动整理读技能失败（跳过）：{e}");
            return 0;
        }
    };
    let statuses = st
        .bus
        .with_store(|s| s.memory_statuses("skill"))
        .unwrap_or_default();
    let now = harness::bus::now_ms();

    struct Group {
        title: String,
        keep_id: String,
        keep_score: (i64, usize, i64),
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut archived = 0usize;

    for r in rows {
        let status = statuses
            .get(&r.id)
            .cloned()
            .unwrap_or_else(|| "active".into());
        if status == "archived" || status == "pinned" {
            continue;
        }
        let score = (r.hits, r.body.chars().count(), r.created_at);
        let head = title_head(&r.title);

        let hit = groups.iter_mut().find(|g| {
            let ghead = title_head(&g.title);
            if !head.is_empty() && !ghead.is_empty() && ghead == head {
                return true;
            }
            harness::core::skills::covers_theme(&g.title, &r.title)
        });
        if let Some(g) = hit {
            if score > g.keep_score {
                let old = std::mem::replace(&mut g.keep_id, r.id);
                g.keep_score = score;
                g.title = r.title;
                archive_skill_row(st, &old, &mut archived);
            } else {
                archive_skill_row(st, &r.id, &mut archived);
            }
            continue;
        }

        if status == "draft"
            && r.hits == 0
            && now - r.created_at > (days * 2.0 * 86_400_000.0) as i64
        {
            archive_skill_row(st, &r.id, &mut archived);
            continue;
        }
        groups.push(Group {
            title: r.title,
            keep_id: r.id,
            keep_score: score,
        });
    }
    archived
}

/// 归组用的标题骨架：去掉旧后缀和“常用做法：”这类包装词。
fn title_head(title: &str) -> String {
    let t = title
        .trim()
        .trim_start_matches("常用做法：")
        .trim_start_matches("【技能】");
    t.split("…（").next().unwrap_or(t).trim().to_string()
}

fn archive_skill_row(st: &AppState, id: &str, archived: &mut usize) {
    if let Ok(true) = st
        .bus
        .with_store(|s| s.set_memory_status("skill", id, "archived"))
    {
        *archived += 1;
    }
}

/// 把技能正文导出到 `技能/<技能名>.md`（可编辑区）。返回写了几份。
fn export_skills(st: &AppState) -> Result<(usize, Vec<String>), String> {
    let dir = vault_dir()
        .ok_or_else(|| "没有配置 vault_dir：先在「设置 → 助手」填 Obsidian 库的路径".to_string())?;
    let rows = st
        .bus
        .with_store(|s| s.recent_skills(200))
        .map_err(|e| format!("读技能失败：{e}"))?;
    let at = harness::bus::now_ms();
    let mut used: Vec<String> = Vec::new();
    let mut written = Vec::new();
    for r in &rows {
        let mut name = vault::sanitize_name(&r.title);
        // 标题重名时加 id 尾巴：vault 是文件系统，同名就是互相覆盖
        if used.iter().any(|u| u == &name) {
            name = format!("{name}-{}", &r.id[r.id.len().saturating_sub(6)..]);
        }
        used.push(name.clone());
        let note = vault::render_skill_note(&r.id, &r.title, &r.body, at);
        let file = format!("{name}.md");
        match vault::write_at(&dir, vault::SKILL_SUBDIR, &file, &note) {
            Ok(p) => written.push(p.display().to_string()),
            Err(e) => tracing::warn!("技能 {file} 写入失败：{e}"),
        }
    }
    Ok((written.len(), written))
}

/// 从 `技能/*.md` 导回：只接受带 `skill_id` 且正文有变化的文件。
///
/// 写回走 `update_memory` → 有 `memory_edits` 流水，改错能回滚；**不碰
/// 召回用的压缩摘要**（`summary` 仍是沉淀那一刻的簇首正文）—— 摘要要换，
/// 应该等下一次重新聚类，而不是让一次手改悄悄改掉注入用的文本。
fn import_skills(st: &AppState) -> Result<serde_json::Value, String> {
    let dir = vault_dir()
        .ok_or_else(|| "没有配置 vault_dir：先在「设置 → 助手」填 Obsidian 库的路径".to_string())?;
    let skill_dir = dir.join(vault::SKILL_SUBDIR.replace('/', std::path::MAIN_SEPARATOR_STR));
    let mut updated = Vec::new();
    let mut unchanged = 0usize;
    let mut skipped = 0usize;
    if skill_dir.is_dir() {
        let mut entries: Vec<std::path::PathBuf> = std::fs::read_dir(&skill_dir)
            .map_err(|e| format!("读技能目录失败：{e}"))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map(|x| x == "md").unwrap_or(false))
            .collect();
        entries.sort();
        for path in entries {
            let Ok(text) = std::fs::read_to_string(&path) else {
                skipped += 1;
                continue;
            };
            let Some((id, _title, body)) = vault::parse_skill_note(&text) else {
                skipped += 1;
                continue;
            };
            let current = st
                .bus
                .with_store(|s| {
                    s.recent_skills(200)
                        .map(|rows| rows.into_iter().find(|r| r.id == id).map(|r| r.body))
                })
                .map_err(|e| format!("读技能失败：{e}"))?;
            let Some(old) = current else {
                skipped += 1;
                continue;
            };
            if old.trim() == body.trim() {
                unchanged += 1;
                continue;
            }
            match st.bus.with_store(|s| {
                s.update_memory(
                    &id,
                    &body,
                    "从 Obsidian 技能正文导回",
                    "vault",
                    None,
                    harness::bus::now_ms(),
                )
            }) {
                Ok(true) => updated.push(id),
                Ok(false) => skipped += 1,
                Err(e) => tracing::warn!("技能 {id} 导回失败：{e}"),
            }
        }
    }
    Ok(json!({
        "ok": true,
        "updated": updated,
        "unchanged": unchanged,
        "skipped": skipped,
    }))
}

async fn export_skills_api(State(st): State<AppState>) -> impl IntoResponse {
    match export_skills(&st) {
        Ok((n, files)) => (
            StatusCode::OK,
            Json(json!({"ok": true, "count": n, "files": files})),
        ),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn import_skills_api(State(st): State<AppState>) -> impl IntoResponse {
    match import_skills(&st) {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": e})),
        ),
    }
}

async fn export_vault(State(st): State<AppState>) -> impl IntoResponse {
    match export_note(&st) {
        Ok(p) => (
            StatusCode::OK,
            Json(json!({"ok": true, "path": p.display().to_string()})),
        ),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))),
    }
}

/* ================================================================== *
 * 助手档案（名字 / 说话方式 / 称呼 / 关于你的记忆）
 * ================================================================== */
/// 档案对外的形状。
///
/// `onboarded` 用布尔而不是时间戳：界面只关心"要不要弹首次向导"，
/// 把内部字段原样吐出去只会让人猜"这个数字是什么单位"。
fn persona_json(p: &harness::core::persona::Persona) -> serde_json::Value {
    let memories: Vec<_> = p
        .memories
        .iter()
        .map(|m| {
            json!({
                "id": m.id,
                "text": m.text,
                "kind": m.kind,
                "pinned": m.pinned,
                "source": m.source,
                "createdAt": m.created_at,
            })
        })
        .collect();
    json!({
        "assistantName": p.assistant_name,
        "persona": p.persona,
        "userName": p.user_name,
        "onboarded": p.onboarded_at.is_some(),
        "memories": memories,
    })
}

async fn get_persona(State(st): State<AppState>) -> impl IntoResponse {
    Json(persona_json(&st.persona.snapshot()))
}

/// POST /api/persona
///
/// 字段全是可选的（只改称呼就不用把名字一起发过来），但**没有 `onboarded:true`
/// 就永远不算引导完成** —— 否则"点了一下保存"会让人以为向导走完了。
#[derive(Debug, Deserialize)]
struct PersonaBody {
    #[serde(default)]
    #[serde(rename = "assistantName")]
    assistant_name: Option<String>,
    #[serde(default)]
    persona: Option<String>,
    #[serde(default)]
    #[serde(rename = "userName")]
    user_name: Option<String>,
    #[serde(default)]
    onboarded: bool,
    /// 首次引导时一次性填的"关于我的记忆"，一行一条。走和手写记忆同一条去重逻辑。
    #[serde(default)]
    memories: Vec<String>,
}

async fn save_persona(
    State(st): State<AppState>,
    Json(body): Json<PersonaBody>,
) -> impl IntoResponse {
    let now = harness::bus::now_ms();
    let saved = st
        .persona
        .update_identity(
            body.assistant_name,
            body.persona,
            body.user_name,
            body.onboarded,
            now,
        )
        .and_then(|_| {
            if body.memories.is_empty() {
                Ok(())
            } else {
                st.persona
                    .remember_many(&body.memories, "manual", now)
                    .map(|_| ())
            }
        });
    match saved {
        Ok(()) => {
            let p = st.persona.snapshot();
            tracing::info!(
                "档案已更新：{}（称呼「{}」，记忆 {} 条）",
                p.assistant_name,
                p.user_name,
                p.memories.len()
            );
            (StatusCode::OK, Json(persona_json(&p)))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))),
    }
}

#[derive(Debug, Deserialize)]
struct MemoryBody {
    text: String,
}

/// POST /api/persona/memories —— 加一条。重复（相似）就当成功返回，
/// 但带 `added=false`：界面据此提示"这条已经记着了"，而不是假装新加了一条。
async fn add_memory(State(st): State<AppState>, Json(body): Json<MemoryBody>) -> impl IntoResponse {
    match st
        .persona
        .remember(&body.text, "manual", harness::bus::now_ms())
    {
        Ok(added) => {
            let mut out = persona_json(&st.persona.snapshot());
            out["added"] = json!(added.is_some());
            (StatusCode::OK, Json(out))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))),
    }
}

#[derive(Debug, Deserialize)]
struct MemoryPatch {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    pinned: Option<bool>,
}

async fn edit_memory(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(patch): Json<MemoryPatch>,
) -> impl IntoResponse {
    match st.persona.edit_memory(&id, patch.text, patch.pinned) {
        Ok(p) => (StatusCode::OK, Json(persona_json(&p))),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))),
    }
}

async fn delete_memory(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    match st.persona.remove_memory(&id) {
        Ok(p) => (StatusCode::OK, Json(persona_json(&p))),
        Err(e) => (StatusCode::NOT_FOUND, Json(json!({ "error": e }))),
    }
}

/* ---------- 岗位表：子 Agent 的分工 ---------- */

/// 风险等级给人看的说法。前端据此决定勾选框后面那句提醒的轻重。
fn risk_word(r: RiskLevel) -> &'static str {
    match r {
        RiskLevel::Read => "read",
        RiskLevel::LocalWrite => "write",
        RiskLevel::ExternalSideEffect => "danger",
    }
}

/// 对外形状：**目录一起返回**。工具清单只在 Rust 里维护一份，
/// 前端不该自己抄一份然后和真实的工具集对不上。
fn team_json(st: &AppState, cfg: &TeamConfig) -> serde_json::Value {
    let agents: Vec<_> = cfg
        .agents
        .iter()
        .map(|a| {
            json!({
                "id": a.id,
                "name": a.name,
                "role": a.role,
                "dept": a.dept,
                "avatar": a.avatar,
                "tools": a.tools,
                "enabled": a.enabled,
                "authority": a.authority().as_str(),
                "memory": a.memory_policy(),
            })
        })
        .collect();
    let catalog: Vec<_> = TOOL_CATALOG
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "label": t.label,
                "note": t.note,
                "risk": risk_word(t.risk),
                "approval": t.risk.requires_approval(),
            })
        })
        .collect();
    let departments: Vec<_> = cfg
        .departments
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "name": d.name,
                "lead": d.lead,
                "role": d.role,
                "leadHuman": d.lead_human,
                "scope": {
                    "memoryGlobal": d.scope.memory_global,
                    "memoryProject": d.scope.memory_project,
                    "ledger": d.scope.ledger,
                    "kb": d.scope.kb,
                    "projects": d.scope.projects,
                },
            })
        })
        .collect();
    json!({
        "main": { "role": cfg.main.role },
        "agents": agents,
        "departments": departments,
        "catalog": catalog,
        "active": cfg.active().count(),
        "engine": st.engine,
        // 逃生口开着时每位都拿全套，界面要如实说出来，别让人以为勾选还有效
        "toolsWide": std::env::var("HARNESS_TOOLS")
            .map(|v| v.trim().eq_ignore_ascii_case("all"))
            .unwrap_or(false),
    })
}

async fn get_agents(State(st): State<AppState>) -> impl IntoResponse {
    Json(team_json(&st, &st.team.snapshot()))
}

#[derive(Debug, Deserialize)]
struct TeamBody {
    /// 整份替换。**不是**增量补丁：删掉一位就是列表里没有它，
    /// 否则还要额外约定"怎么表达删除"。
    #[serde(default)]
    agents: Vec<AgentSpec>,
    /// 主助理职责。不传就沿用现有值 —— 团队页只改成员时不该把主助理的职责清掉。
    #[serde(default)]
    main: Option<MainSpec>,
    /// 组织架构。不传就沿用现有部门表，避免老客户端保存成员时把部门清空。
    #[serde(default)]
    departments: Option<Vec<DeptSpec>>,
}

/// GET /api/tools —— 工具目录，星图和技能内联共用的一份“工具文档”。
async fn tools_catalog() -> impl IntoResponse {
    let tools: Vec<_> = TOOL_CATALOG
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "label": t.label,
                "risk": t.risk,
                "note": t.note,
                "aliases": t.aliases,
            })
        })
        .collect();
    Json(json!({"tools": tools}))
}

/* ---------- 自绘标题栏 ---------- */

#[cfg(windows)]
fn send_window_cmd(cmd: impl FnOnce(windows_sys::Win32::Foundation::HWND) + Send + 'static) {
    if let Some(hwnd) = host_hwnd() {
        // HWND 是裸指针，不实现 Send；跨线程只传它的数值，回到线程内再还原。
        let raw = hwnd as isize;
        // SendMessageW(WM_NCLBUTTONDOWN) 会进入系统的拖动循环，同步等到鼠标松开。
        // 放到 blocking 线程，别把 tokio 的工作线程占住。
        std::thread::spawn(move || cmd(raw as windows_sys::Win32::Foundation::HWND));
    }
}

async fn window_drag() -> impl IntoResponse {
    #[cfg(windows)]
    {
        // 必须回到 UI 线程：ReleaseCapture 只释放调用线程的鼠标捕获。
        crate::request_window_drag();
    }
    Json(json!({"ok": true}))
}

async fn window_minimize() -> impl IntoResponse {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_MINIMIZE};
        send_window_cmd(|hwnd| unsafe {
            ShowWindow(hwnd, SW_MINIMIZE);
        });
    }
    Json(json!({"ok": true}))
}

async fn window_maximize() -> impl IntoResponse {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsZoomed, ShowWindow, SW_MAXIMIZE, SW_RESTORE,
        };
        send_window_cmd(|hwnd| unsafe {
            if IsZoomed(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else {
                ShowWindow(hwnd, SW_MAXIMIZE);
            }
        });
    }
    Json(json!({"ok": true}))
}

async fn window_close() -> impl IntoResponse {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        if let Some(hwnd) = host_hwnd() {
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }
    Json(json!({"ok": true}))
}

/// POST /api/open_url —— 用系统默认浏览器打开一个链接。
///
/// 为什么不让 WebView 自己开：气泡里的 `<a target="_blank">` 在 wry 里没有
/// 处理新窗口的回调，点了只会毫无反应（用户："链接无法直接点击跳转"）。
/// 这里交给 explorer.exe → 默认浏览器，同时挡住非 http(s)，别把它当任意命令入口。
async fn open_url(Json(body): Json<serde_json::Value>) -> impl IntoResponse {
    let url = body.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) || url.contains(char::is_whitespace) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "只接受 http/https 链接"})),
        );
    }
    match std::process::Command::new("explorer.exe").arg(url).spawn() {
        Ok(_) => (StatusCode::OK, Json(json!({"ok": true}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("打不开浏览器：{e}")})),
        ),
    }
}

/// POST /api/window/quit —— 真退出（关窗只是收进托盘，不能拿来退进程）。
async fn window_quit() -> impl IntoResponse {
    #[cfg(windows)]
    {
        crate::request_window_quit();
    }
    Json(json!({"ok": true}))
}

/// POST /api/agents —— 保存分工并**立刻重建**装配。
///
/// 「重建」而不是"重启生效"：岗位表只是一张名单，重建的代价是构造几个对象，
/// 没有任何网络请求。让用户为了改一句岗位说明重启进程，是把自己的实现难度
/// 转嫁给他。正在跑的那一轮不受影响（它手里还拿着旧的装配）。
async fn save_agents(State(st): State<AppState>, Json(body): Json<TeamBody>) -> impl IntoResponse {
    if body.agents.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "至少要留一位子 Agent —— 全删了就没有人能干活了" })),
        );
    }
    match st.team.put(TeamConfig {
        departments: body
            .departments
            .unwrap_or_else(|| st.team.snapshot().departments),
        main: body.main.unwrap_or_else(|| st.team.snapshot().main),
        agents: body.agents,
    }) {
        Ok(cfg) => {
            st.rebuild_team(&cfg);
            tracing::info!(
                "岗位表已更新并重新装配：{}",
                cfg.active()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join("、")
            );
            (StatusCode::OK, Json(team_json(&st, &cfg)))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))),
    }
}

/// POST /api/agents/reset —— 回到默认分工
/// （主助理 + 文件/浏览器/执行/勘察四位，勘察岗只有只读工具）。
async fn reset_agents(State(st): State<AppState>) -> impl IntoResponse {
    match st.team.put(team::defaults()) {
        Ok(cfg) => {
            st.rebuild_team(&cfg);
            tracing::info!("岗位表已恢复默认");
            (StatusCode::OK, Json(team_json(&st, &cfg)))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))),
    }
}

/// 已沉淀的 L2 技能（旧 → 新）。技能是"多条同主题经验的合并视图"，
/// 不参与 L1 注入 —— 这个端点是它的唯一对外出口。
async fn skills_list(State(st): State<AppState>) -> impl IntoResponse {
    let rows = st
        .bus
        .with_store(|s| s.recent_skills(500))
        .unwrap_or_default();
    // 草稿与已上线都在列表里（面板要能让人审阅/提升），但只有 active/pinned
    // 会进召回 —— 过滤在 `recall_skills` 那侧，这里只负责如实标状态。
    let statuses = st
        .bus
        .with_store(|s| s.memory_statuses("skill"))
        .unwrap_or_default();
    // 成功率来自 memory_recalls 的 adopted 三态；没有观测就显示 null，
    // 不能拿 0% 冒充"每次都失败"。
    let stats = st
        .bus
        .with_store(|s| s.adoption_stats())
        .unwrap_or_default();
    // 技能列表跨项目展示（管理面需要看全局），但每条必须标出属于哪个桶。
    let scopes = st
        .bus
        .with_store(|s| s.memory_scopes("skill"))
        .unwrap_or_default();
    let settings = read_settings_json();
    let paused_ids: std::collections::HashSet<String> = settings
        .get("skills_paused")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).map(str::to_string).collect())
        .unwrap_or_default();
    let bound_scopes: std::collections::HashMap<String, String> = settings
        .get("skill_scopes")
        .and_then(|v| v.as_object())
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|p| (k.clone(), p.trim().to_string())))
                .collect()
        })
        .unwrap_or_default();
    let skills: Vec<_> = rows
        .iter()
        .map(|r| {
            let stat = stats.get(&r.id);
            let used = stat.map(|s| s.used).unwrap_or(0);
            let unused = stat.map(|s| s.unused).unwrap_or(0);
            let observed = stat.map(|s| s.observed()).unwrap_or(0);
            let project = bound_scopes
                .get(&r.id)
                .filter(|p| !p.is_empty() && p.as_str() != "global")
                .cloned()
                .unwrap_or_else(|| {
                    scopes
                        .get(&r.id)
                        .map(|s| {
                            if s == "skill:global" {
                                "global".to_string()
                            } else {
                                s.strip_prefix("project:").unwrap_or(s.as_str()).to_string()
                            }
                        })
                        .unwrap_or_else(|| "global".to_string())
                });
            json!({
                "id": r.id,
                "title": r.title,
                "summary": r.summary,
                "body": r.body,
                "hits": r.hits,
                "project": project,
                "paused": paused_ids.contains(&r.id),
                "used": used,
                "unused": unused,
                "observed": observed,
                "successRate": if observed > 0 {
                    json!((f64::from(used) / f64::from(observed)) * 100.0)
                } else {
                    serde_json::Value::Null
                },
                "created_at": r.created_at,
                "status": statuses.get(&r.id).cloned().unwrap_or_else(|| "active".to_string()),
            })
        })
        .collect();
    Json(json!({ "count": skills.len(), "skills": skills }))
}

/// 技能上线：`draft → active`，从下一轮起参加召回竞争。
async fn promote_skill(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    skill_status(st, id, "active", "技能已上线").await
}

/// 技能退回草稿：`active → draft`，立刻停止进注入位（历史与流水都保留）。
async fn demote_skill(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    skill_status(st, id, "draft", "技能已转为草稿").await
}

/// POST /api/skills/{id}/pause —— 启停开关（轻量暂停，不动库里的状态/正文/历史）。
///
/// 暂停的 id 存在 settings.json 的 `skills_paused` 数组里：恢复时只需把它移出数组，
/// 不会因为“草稿/归档”改错原状态。召回侧 `lessons_of` 会跳过暂停项。
async fn pause_skill(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let exists = st
        .bus
        .with_store(|s| s.recent_skills(1000))
        .map(|rows| rows.iter().any(|r| r.id == id))
        .unwrap_or(false);
    if !exists {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": format!("没有这条技能：{id}")})),
        );
    }
    let mut merged = read_settings_json().as_object().cloned().unwrap_or_default();
    let mut paused: Vec<String> = merged
        .get("skills_paused")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let now_paused = if paused.iter().any(|x| x == &id) {
        paused.retain(|x| x != &id);
        false
    } else {
        paused.push(id);
        true
    };
    merged.insert("skills_paused".into(), json!(paused));
    match persist_settings_file(&merged) {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({"ok": true, "paused": now_paused})),
        ),
        Err((code, msg)) => (code, Json(json!({"error": msg}))),
    }
}

#[derive(Deserialize)]
struct SkillScopeBody {
    #[serde(default)]
    project: String,
}

/// POST /api/skills/{id}/scope —— 技能项目作用域。空串/global = 全项目可用。
async fn set_skill_scope(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SkillScopeBody>,
) -> impl IntoResponse {
    let exists = st
        .bus
        .with_store(|s| s.recent_skills(1000))
        .map(|rows| rows.iter().any(|r| r.id == id))
        .unwrap_or(false);
    if !exists {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": format!("没有这条技能：{id}")})),
        );
    }
    let project = body.project.trim().to_string();
    if !project.is_empty()
        && project != "global"
        && (project.contains("..")
            || project.contains('/')
            || project.contains('\\')
            || project.contains(':'))
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "项目名不合法"})),
        );
    }
    let mut merged = read_settings_json().as_object().cloned().unwrap_or_default();
    let mut scopes: serde_json::Map<String, serde_json::Value> = merged
        .get("skill_scopes")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    if project.is_empty() || project == "global" {
        scopes.remove(&id);
    } else {
        scopes.insert(id, json!(project));
    }
    merged.insert("skill_scopes".into(), serde_json::Value::Object(scopes));
    match persist_settings_file(&merged) {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({"ok": true, "project": if project.is_empty() { "global".to_string() } else { project }})),
        ),
        Err((code, msg)) => (code, Json(json!({"error": msg}))),
    }
}

/// POST /api/skills/tidy —— 立刻按“同主题”整理技能池（软删除，不抹历史）。
async fn tidy_skills_now(State(st): State<AppState>) -> impl IntoResponse {
    let archived = tidy_skill_pool(&st, DEFAULT_TIDY_DAYS.max(1.0));
    Json(json!({ "ok": true, "archived": archived }))
}

/// 软删除技能：归档后不再出现在面板、不参与召回，但行和历史都保留。
async fn archive_skill(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    skill_status(st, id, "archived", "技能已归档").await
}

#[derive(Debug, Deserialize)]
struct SkillEditBody {
    body: String,
    /// 可选：把自动生成的「簇首…」标题改成标准技能名。
    title: Option<String>,
}

/// 编辑技能正文。摘要按正文重新截取，标题保持不变（标题是簇的稳定标识，
/// 改标题会让下一次同主题沉淀重新长出一条重复技能）。
async fn edit_skill(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SkillEditBody>,
) -> impl IntoResponse {
    let text = body.body.trim();
    if text.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "技能正文不能为空"})),
        );
    }
    let owned = st
        .bus
        .with_store(|s| s.recent_skills(200))
        .map(|rows| rows.iter().any(|r| r.id == id))
        .unwrap_or(false);
    if !owned {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": format!("没有这条技能：{id}")})),
        );
    }
    match st.bus.with_store(|s| {
        s.update_memory_raw(&id, text, "面板编辑技能", "user", harness::bus::now_ms())
    }) {
        Ok(true) => {
            if let Some(title) = body
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                let _ = st.bus.with_store(|s| s.rename_memory(&id, title));
            }
            (
                StatusCode::OK,
                Json(json!({"ok": true, "id": id, "message": "技能正文已更新"})),
            )
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": format!("没有这条技能：{id}")})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("更新技能失败：{e}")})),
        ),
    }
}

async fn skill_status(
    st: AppState,
    id: String,
    status: &str,
    ok_msg: &str,
) -> (StatusCode, Json<serde_json::Value>) {
    match st
        .bus
        .with_store(|s| s.set_memory_status("skill", &id, status))
    {
        Ok(true) => (
            StatusCode::OK,
            Json(json!({"ok": true, "id": id, "status": status, "message": ok_msg})),
        ),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": format!("没有这条技能，或状态没改成：{id}")})),
        ),
        Err(e) => {
            tracing::error!("改技能状态失败：{e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"ok": false, "error": format!("改技能状态失败：{e}")})),
            )
        }
    }
}

/// 技能状态迁移流水。只读，不参与召回；用来回答"这条技能什么时候上线的、
/// 谁退回草稿的" —— 版本护栏必须能被人复核，不能只靠一条 UPDATE。
async fn skill_history(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let rows = st
        .bus
        .with_store(|s| s.memory_status_edits(&id))
        .unwrap_or_default();
    let edits: Vec<_> = rows
        .iter()
        .map(|e| {
            json!({
                "from": e.old_status,
                "to": e.new_status,
                "actor": e.actor,
                "reason": e.reason,
                "ts": e.ts,
            })
        })
        .collect();
    Json(json!({"id": id, "count": edits.len(), "edits": edits}))
}

/// 已沉淀的 L3 错误模式（旧 → 新）。同型打回聚出来的"别再犯"条目，
/// 与技能共用 SkillRow 形状；注入侧与经验同场竞争，对账 reason='pattern'。
async fn patterns_list(State(st): State<AppState>) -> impl IntoResponse {
    let rows = st
        .bus
        .with_store(|s| s.recent_patterns(20))
        .unwrap_or_default();
    let patterns: Vec<_> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "title": r.title,
                "body": r.body,
                "hits": r.hits,
                "salience": r.salience,
                "created_at": r.created_at,
            })
        })
        .collect();
    Json(json!({ "count": patterns.len(), "patterns": patterns }))
}

/// 最近的召回日志（新 → 旧，带经验正文）。调排序阈值 / 半衰期时的对账单：
/// 每一轮池子里每条经验得了多少分、有没有真被注入，一目了然。
async fn lessons_recalls_list(State(st): State<AppState>) -> impl IntoResponse {
    let list = st
        .bus
        .with_store(|s| s.recent_lesson_recalls(100))
        .unwrap_or_default();
    let injected = list.iter().filter(|r| r.injected).count();
    // 三态分开计数：没观测到 ≠ 没用上。对账时把 NULL 混进 0 会让权重一路跌。
    let adopted = list.iter().filter(|r| r.adopted == Some(true)).count();
    let not_adopted = list.iter().filter(|r| r.adopted == Some(false)).count();
    Json(json!({
        "count": list.len(),
        "injected": injected,
        "adopted": adopted,
        "notAdopted": not_adopted,
        "unobserved": list.len() - adopted - not_adopted,
        "recalls": list.iter().map(|r| json!({
            "runId": r.run_id,
            "lessonId": r.lesson_id,
            "body": r.body,
            "score": r.score,
            "injected": r.injected,
            "reason": r.reason,
            "recalledAt": r.recalled_at,
            // null = 没观测到（不是"没用上"）
            "adopted": r.adopted,
        })).collect::<Vec<_>>(),
    }))
}

/// 同一会话的历史，给拆解器看。
///
/// 分两段：**最近 4 轮给全**（用户原话 + 那轮结论），**更早的 8 轮压成一行**
/// （题目开头 + 结论开头）。
///
/// 之前只取 4 轮，第 5 轮之前发生的事在当前对话里等于不存在 —— 长会话里人回头问
/// "上上轮那个文件呢"，模型一脸茫然。但更早的轮次也不能全量放：一条结论几百字，
/// 12 轮全给会把窗口吃掉，而拆解器真正需要知道的是"这事做过没有、结论朝哪边"。
/* ---------- 会话滚动摘要 ---------- */

/// 摘要条目的固定前缀。渲染层靠它认出"这不是一次真实提问"，
/// 换成单独一节来展示，而不是编进"1. 用户：… 你答：…"的序号里。
const DIGEST_MARKER: &str = "【更早会话摘要】";
/// 摘要正文上限。它是**常驻**每轮上下文的，跟"最近 4 轮原文"抢窗口，
/// 1200 字（约 800 token）是本地小模型还能稳住指令的档位。
const DIGEST_MAX_CHARS: usize = 1200;
/// 攒够几条旧轮才折一次。折一条就调一次模型太贵，而最近 4 轮本来就逐字保留，
/// 晚折一轮不会丢信息。
const DIGEST_FOLD_MIN: usize = 2;
/// 折摘要时每轮喂进去的原文上限：要的是"定了什么"，不是复盘过程。
const DIGEST_TURN_INPUT: usize = 300;
const DIGEST_TURN_OUTCOME: usize = 700;

/// 摘要的落盘形态。`covered_*` 是"折到哪一轮为止"的水位线：
/// 没有它，每轮都会把同一批旧轮重新折一遍，摘要会越折越糊。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct DigestState {
    text: String,
    covered_run: String,
    /// 备用水位：万一 `covered_run` 已经被 200 轮窗口挤掉，
    /// 还能按时间找回边界，而不是从头重折。
    covered_at: i64,
    updated_at: i64,
}

fn digest_path(session: &str) -> std::path::PathBuf {
    let safe: String = session
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    std::path::PathBuf::from(format!("data/digest/{safe}.json"))
}

fn digest_load(session: &str) -> DigestState {
    let Ok(text) = std::fs::read_to_string(digest_path(session)) else {
        return DigestState::default();
    };
    serde_json::from_str::<DigestState>(&text).unwrap_or_default()
}

fn digest_save(session: &str, d: &DigestState) {
    let p = digest_path(session);
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match serde_json::to_string_pretty(d) {
        Ok(text) => {
            if let Err(e) = std::fs::write(&p, text) {
                tracing::warn!("会话摘要写入失败：{e}");
            }
        }
        Err(e) => tracing::warn!("会话摘要序列化失败：{e}"),
    }
}

/// 这一轮该把哪些旧轮折进摘要。
///
/// "旧轮"= 最近 [`HISTORY_RECENT`] 轮之前的全部（最近几轮要逐字留着）。
/// 水位线之后的部分才是新的；水位线找不到就按时间找，再找不到才从头折。
fn digest_pending<'a>(
    turns: &'a [harness::store::TurnRow],
    covered_run: &str,
    covered_at: i64,
) -> &'a [harness::store::TurnRow] {
    if turns.len() <= HISTORY_RECENT {
        return &[];
    }
    let old = &turns[..turns.len() - HISTORY_RECENT];
    let start = if covered_run.trim().is_empty() && covered_at <= 0 {
        0
    } else if let Some(i) = old.iter().position(|t| t.run_id == covered_run) {
        i + 1
    } else {
        old.iter().position(|t| t.started_at > covered_at).unwrap_or(old.len())
    };
    &old[start.min(old.len())..]
}

/// 摘要必须四节齐全才准落盘。抽成函数是为了能单测：
/// "半份摘要顶掉旧摘要"是这套机制里最贵的一种错。
fn digest_missing_sections(text: &str) -> Vec<&'static str> {
    ["进展", "约束", "未完成", "关键数据"]
        .into_iter()
        .filter(|k| !text.contains(k))
        .collect()
}

const DIGEST_SYSTEM: &str = "\
你在给一个长期会话做**滚动摘要**：把「已有摘要」和「新折叠进来的旧轮」合并成一份新摘要。\n\
这份摘要会常驻在后续每一轮的开头，所以只写**继续干活需要的东西**，不写过程、不写客套、不写模型自己的分析。\n\
必须保留：已经定下的方案与文件名/路径、用户明确说过的约束与偏好、还没做完的事项、下次接着做要知道的关键数据。\n\
新信息与旧摘要冲突时以新信息为准，并在该条后面加「（已更新）」。\n\
输出纯文本，四个固定小节，每节最多 4 条、总长不超过 600 字；写不下就压要点，不要写到一半停。\n\
## 进展与关键决策\n## 约束与偏好\n## 未完成\n## 继续所需的关键数据\n\
没有内容的小节写「无」。不要输出 JSON，不要解释你在做什么。";

/// 把积压的旧轮折进摘要。失败只记日志、不动水位线，下一轮会带着同一批旧轮重试。
///
/// 这是**副线**：摘要没折成不能挡住用户这一轮。
async fn refresh_digest(st: &AppState, backend: &dyn ChatBackend, session: &str) -> String {
    let turns = match st.bus.with_store(|s| s.turns_of(session, 200)) {
        Ok(t) => t,
        Err(e) => {
            tracing::debug!("折摘要前读历史失败（不影响本轮）：{e}");
            return format!("读历史失败：{e}");
        }
    };
    let mut d = digest_load(session);
    let pending = digest_pending(&turns, &d.covered_run, d.covered_at);
    if pending.len() < DIGEST_FOLD_MIN {
        return format!("不用折（待折 {} 轮，门槛 {}）", pending.len(), DIGEST_FOLD_MIN);
    }
    let mut material = String::new();
    for t in pending {
        let outcome = if t.answer.trim().is_empty() {
            t.summary.trim()
        } else {
            t.answer.trim()
        };
        material.push_str(&format!(
            "- 用户：{}\n  结果：{}\n",
            clip_prompt(t.input.trim(), DIGEST_TURN_INPUT),
            clip_prompt(outcome, DIGEST_TURN_OUTCOME)
        ));
    }
    let ask = format!(
        "## 已有摘要\n{}\n\n## 新折叠进来的 {} 轮（旧 → 新）\n{}\n请输出合并后的摘要。",
        if d.text.trim().is_empty() { "（还没有摘要）" } else { d.text.trim() },
        pending.len(),
        material
    );
    let mut req = ChatRequest::one_shot(DIGEST_SYSTEM, ask);
    // 摘要要的是纯文本四小节，不是 JSON。`one_shot` 默认开 JSON 模式，
    // 实测有的模型会直接回一句 `{"object":{"type":"object"}}` 交差。
    req.json = false;
    // 600 字摘要 + 思考余量。给小了会只输出半截：实测 1100 会在
    // 「约束与偏好」中间断掉，而那正是下一轮最需要的部分。
    req.max_tokens = Some(1800);
    // 摘要是副线，但免费档模型经常 429。给它一次短退避重试：
    // 成功就折成，失败也只是这一轮不折，水位线不动，下一轮还会再来。
    let mut out = None;
    let mut last_err = String::new();
    for attempt in 1..=2 {
        match backend.complete(&req).await {
            Ok(o) => {
                out = Some(o);
                break;
            }
            Err(e) => {
                last_err = format!("{e}");
                if attempt < 2 {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                }
            }
        }
    }
    let out = match out {
        Some(o) => o,
        None => {
            tracing::warn!("折会话摘要没跑成（不影响本轮）：{last_err}");
            return format!("模型调用失败：{last_err}");
        }
    };
    let text = out.text.trim();
    if text.starts_with('{') && text.ends_with('}') {
        // 哪怕关了 JSON 模式，个别模型仍会拿一个空 schema 交差。
        // 这种绝不能当摘要存下来 —— 存了之后每轮都往上下文里塞这段垃圾。
        tracing::warn!("折会话摘要：模型回了 JSON，保留旧摘要");
        return "模型回了 JSON，保留旧摘要".to_string();
    }
    if text.chars().count() < 20 {
        tracing::warn!(
            "折会话摘要：输出太短，保留旧摘要（{:?}）",
            text.chars().take(60).collect::<String>()
        );
        return format!("输出太短（{} 字），保留旧摘要", text.chars().count());
    }
    // 四节缺任何一节都说明这次没写完（常见是 max_tokens 掐断）。
    // 半份摘要比没有更糟：它会顶掉旧摘要，把已经记住的约束弄丢。
    let missing = digest_missing_sections(text);
    if !missing.is_empty() {
        tracing::warn!("折会话摘要：缺小节 {missing:?}，保留旧摘要");
        return format!("缺小节 {missing:?}，保留旧摘要");
    }
    let Some(last) = pending.last() else { return "没有可折的轮次".to_string() };
    let folded = pending.len();
    d.text = clip_prompt(text, DIGEST_MAX_CHARS);
    d.covered_run = last.run_id.clone();
    d.covered_at = last.started_at;
    d.updated_at = harness::bus::now_ms();
    digest_save(session, &d);
    tracing::info!("会话摘要已合并 {folded} 轮（水位 {}）", last.run_id);
    format!("已合并 {folded} 轮，水位 {}", last.run_id)
}

/* ---------- 压缩前抢救 ---------- */

/// 会话历史里"最近几轮给全"的窗口。和历史截断共用同一组数：
/// 抢救的就是**刚滑出这个窗口**的那一轮。
const HISTORY_RECENT: usize = 4;
const HISTORY_TOTAL: usize = 12;

/// 抢救一轮时喂给模型的字数上限。旧轮的原始输入还在库里（没被裁），
/// 但没必要整篇塞进去 —— 要的是"这一轮定下了什么"，不是复盘全文。
const RESCUE_INPUT_CHARS: usize = 600;
const RESCUE_OUTCOME_CHARS: usize = 1000;
/// 一轮最多抢救几条。旧轮的结论通常是"一件事 + 一个路径"，
/// 放宽了只会把过程重新记成事实。
const RESCUE_MAX: usize = 2;

const RESCUE_SYSTEM: &str = "\
你在帮一个助手做**压缩前的抢救**：这一轮马上要滑出上下文窗口，\
之后只会留下被截短的一句话。请挑出其中值得长期记住的**环境**或**项目**事实。\n\
只挑跨会话仍然成立的：路径、已装/已用的环境、项目约定、项目进展到哪一步。\n\
不挑：这一次的临时要求、任务过程、模型自己的分析结论、用户的情绪与客套。\n\
一条都没有就输出 {\"remember\":[]}。最多 2 条。\n\
输出 JSON：{\"remember\":[{\"kind\":\"env|project\",\"text\":\"一句话，不超过200字\",\"why\":\"为什么以后还用得着\"}]}";

/// 会话历史入口：把**刚变成旧轮**的那一轮先抢救一遍，再按老规矩截断。
///
/// 只抢救一条、且每条旧轮只会走到"刚变旧"这个位置一次 —— 不会每轮把
/// 同一段旧话反复喂给模型。没有真模型（mock 引擎）时直接返回老历史。
async fn rescue_and_history(st: &AppState, session: &str) -> Vec<PriorTurn> {
    if let Some(c) = &st.llm {
        // 先把旧轮折进滚动摘要，再做单轮抢救：摘要管"很久以前定过什么"，
        // 抢救管"刚滑出去那一轮里的长期事实"。两边都不该挡住本轮。
        refresh_digest(st, c.as_ref(), session).await;        rescue_clipped_turn(st, c.as_ref(), session).await;
    }
    history_of(st, session)
}

async fn rescue_clipped_turn(st: &AppState, backend: &dyn ChatBackend, session: &str) {
    let turns = match st.bus.with_store(|s| s.turns_of(session, HISTORY_TOTAL)) {
        Ok(t) => t,
        Err(e) => {
            tracing::debug!("抢救前读历史失败（不影响本轮）：{e}");
            return;
        }
    };
    if turns.len() <= HISTORY_RECENT {
        return;
    }
    // 历史里最近 4 轮给全，前面的是被裁的；最靠后的那条"被裁轮"
    // 就是这一轮刚刚滑出窗口的那一轮。
    let Some(idx) = clipped_index(turns.len()) else {
        return;
    };
    let Some(turn) = turns.get(idx) else {
        return;
    };
    let input = clip_prompt(&turn.input, RESCUE_INPUT_CHARS);
    let outcome = clip_prompt(&turn.summary, RESCUE_OUTCOME_CHARS);
    let ask = format!(
        "## 用户当时说的\n{input}\n\n## 这一轮的结论\n{}\n",
        if outcome.trim().is_empty() {
            "（这一轮没有留下结论）"
        } else {
            outcome.as_str()
        }
    );
    let mut req = ChatRequest::one_shot(RESCUE_SYSTEM, ask);
    // 抢救是副线，额度给小、也别把思考过程当正文：900 是 gemma 那一档
    // "思考 + 短 JSON"实测够用的额度（300 会全花在 reasoning 上）。
    req.max_tokens = Some(900);
    let out = match backend.complete(&req).await {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!("压缩前抢救没跑成（不影响本轮）：{e}");
            return;
        }
    };
    let Some(text) = extract_json(&out.text) else {
        tracing::warn!(
            "压缩前抢救：模型输出里找不到 JSON（{:?}）",
            out.text.chars().take(80).collect::<String>()
        );
        return;
    };
    let v: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("压缩前抢救：JSON 解析失败（{e}）");
            return;
        }
    };
    let mut drafts: Vec<memory::MemoryDraft> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for item in v["remember"].as_array().cloned().unwrap_or_default() {
        if drafts.len() >= RESCUE_MAX {
            break;
        }
        let Some(kind) = memory::FactKind::parse(item["kind"].as_str().unwrap_or("")) else {
            continue;
        };
        let raw = item["text"].as_str().unwrap_or("").trim();
        if raw.is_empty() {
            continue;
        }
        let text = match memory::vet(raw) {
            Ok(t) => t,
            Err(r) => {
                tracing::debug!("抢救丢弃一条（{}）：{raw}", r.reason());
                continue;
            }
        };
        if seen.contains(&text) {
            continue;
        }
        seen.push(text.clone());
        let why = item["why"]
            .as_str()
            .map(|s| s.trim().chars().take(80).collect::<String>())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "压缩前从旧轮里捞回来的长期事实".to_string());
        drafts.push(memory::MemoryDraft { kind, text, why });
    }
    if drafts.is_empty() {
        tracing::debug!("压缩前抢救：这一轮没有值得长期记住的东西");
        return;
    }
    st.orch()
        .save_facts(None, &drafts, harness::bus::now_ms(), None);
    tracing::info!(
        "压缩前抢救：从旧轮「{}」捞出 {} 条",
        clip_prompt(&turn.input, 30),
        drafts.len()
    );
}

/// 这一轮该抢救哪条旧轮：窗口刚滑出去的那条；还没滑出去就没有。
fn clipped_index(len: usize) -> Option<usize> {
    if len <= HISTORY_RECENT {
        None
    } else {
        Some(len - HISTORY_RECENT - 1)
    }
}

/// 网络出口定位攒到几次才算"常住地"。
///
/// 3 次是保守值：一次可能是 VPN、一次可能是运营商出口漂移；连着 3 次
/// 落在同一个城市，才值得写进事实层。写的是**带出处的事实**（IP 定位，
/// 不是 GPS、不是用户亲口说的），以后用户说了别的以用户为准。
const PLACE_HITS: u32 = 3;

/// 把攒够观测的城市提升成一条 env 事实。
///
/// 放在每轮开跑之前：这时 FactCell 还没装配进 planner，刚写的事实
/// 这一轮就能被看到（否则要等下一轮）。
fn promote_resident_place(st: &AppState) {
    let rows = match st.bus.with_store(|s| s.places_ready(PLACE_HITS, 3)) {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!("读取定位观测失败（不影响本轮）：{e}");
            return;
        }
    };
    if rows.is_empty() {
        return;
    }
    let mut drafts: Vec<memory::MemoryDraft> = Vec::new();
    for p in &rows {
        let region = [p.country.trim(), p.region.trim()]
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join("·");
        let text = if region.is_empty() {
            format!(
                "当前常住地：{}（依据 {} 次网络出口 IP 定位，不是 GPS；如与本人说法不同以本人为准）",
                p.city, p.hits
            )
        } else {
            format!(
                "当前常住地：{}（{}；依据 {} 次网络出口 IP 定位，不是 GPS；如与本人说法不同以本人为准）",
                p.city, region, p.hits
            )
        };
        drafts.push(memory::MemoryDraft {
            kind: memory::FactKind::Env,
            text,
            why: "多次网络出口定位落在同一城市，用于天气/路线/本地服务默认值".into(),
        });
    }
    st.orch()
        .save_facts(None, &drafts, harness::bus::now_ms(), None);
    for p in &rows {
        if let Err(e) = st.bus.with_store(|s| s.mark_place_promoted(&p.city)) {
            tracing::warn!("标记常住地已提升失败（{}）：{e}", p.city);
        }
    }
    tracing::info!(
        "常住地推断：{} 个城市攒够 {} 次观测，已写入事实层",
        rows.len(),
        PLACE_HITS
    );
}

/// 沿 `parent_session_id` 往上取历史，到每个分叉点截断，再把各段按旧到新拼起来。
///
/// 分支会话自己不复制父会话的 runs/events：这样父会话仍是 append-only，
/// 删掉分支也不会影响原来的时间线。唯一的代价是每次读历史要多跳几次表，
/// 但会话链通常只有两三层，递归上限也兜住了环。
fn lineage_turns(st: &AppState, session: &str, limit: usize) -> Vec<harness::store::TurnRow> {
    const MAX_DEPTH: usize = 32;
    let mut chains: Vec<Vec<harness::store::TurnRow>> = Vec::new();
    let mut cur = session.to_string();
    let mut seen: Vec<String> = Vec::new();
    // 当前节点自己的轮次要「全取」；只有祖先才需要在子会话的分叉点截断。
    // 一开始没有 cutoff，往上走时每一层用的是**子节点**记录的 branch_from_run_id。
    let mut cutoff: Option<String> = None;
    for _ in 0..MAX_DEPTH {
        if seen.contains(&cur) {
            tracing::warn!("会话分叉链出现环，停在 {cur}");
            break;
        }
        seen.push(cur.clone());
        let origin = st
            .bus
            .with_store(|s| s.session_origin(&cur))
            .unwrap_or(None);
        let turns = match cutoff.as_deref() {
            Some(run) => st.bus.with_store(|s| s.turns_until(&cur, run, limit)),
            None => st.bus.with_store(|s| s.turns_of(&cur, limit)),
        }
        .unwrap_or_default();
        chains.push(turns);
        cutoff = origin.as_ref().and_then(|o| o.branch_from_run_id.clone());
        match origin.and_then(|o| o.parent_session_id) {
            Some(p) if !p.trim().is_empty() => cur = p,
            _ => break,
        }
    }
    chains.reverse();
    let mut out: Vec<harness::store::TurnRow> = chains.into_iter().flatten().collect();
    // 整条链只保留最近 `limit` 轮，避免祖先太长把当前会话的上下文挤掉。
    if out.len() > limit {
        out = out.split_off(out.len() - limit);
    }
    out
}

fn history_of(st: &AppState, session: &str) -> Vec<PriorTurn> {
    /// 最近几轮给全
    const RECENT: usize = HISTORY_RECENT;
    /// 一共往回看几轮
    const TOTAL: usize = HISTORY_TOTAL;

    let turns = lineage_turns(st, session, TOTAL);
    let old_before = turns.len().saturating_sub(RECENT);
    let total = turns.len();
    let mut out: Vec<PriorTurn> = turns
        .into_iter()
        .enumerate()
        .map(|(i, t)| {
            // 上下文里只带**用户当时看到的回答**。
            // 运行汇报（「做完了：1/1」）不是聊天内容：拿它当上下文，下一轮
            // 主助理会以为上一轮什么都没说，于是重新查一遍；用户也会觉得
            // 每句话都被"总结"了一次。
            let outcome = if t.answer.trim().is_empty() {
                "（这一轮没有留下文字回答）".to_string()
            } else {
                t.answer.clone()
            };
            if i < old_before {
                PriorTurn {
                    input: clip_prompt(&t.input, 40),
                    outcome: clip_prompt(&outcome, 120),
                }
            } else if i + 1 == total {
                // 最近这一轮原样带：用户说"接着说"时，接的就是它。
                PriorTurn {
                    input: t.input,
                    outcome,
                }
            } else {
                // 其余"最近几轮"保开头：一条结论几百字，4 轮全给会把窗口
                // 吃掉一大截，而拆解器只需要知道"这事做过没有、结论朝哪边"。
                PriorTurn {
                    input: clip_prompt(&t.input, 80),
                    outcome: clip_prompt(&outcome, 400),
                }
            }
        })
        .collect();
    // 更早的轮次已经不在这 12 轮里了，只剩这份摘要。放在最前面：
    // 它是"背景"，不是"刚才那一句"，渲染层会单独成节。
    let digest = digest_load(session);
    if !digest.text.trim().is_empty() {
        out.insert(
            0,
            PriorTurn {
                input: format!("{DIGEST_MARKER}（系统压缩，不是用户原话）"),
                outcome: digest.text,
            },
        );
    }
    out
}

/// 按**字符**截断（不是字节）：中文按字节切会切出半个字，直接 panic 或变问号。
fn clip_prompt(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n).collect();
    out.push('…');
    out
}

/// 去掉 wire 开头那几段注释（「项目目录：x/」「附件（已保存到工作区…）」），
/// 只留用户自己说的话。否则会话标题会变成「项目目录：notes/ 晚上好…」。
fn strip_wire_notes(input: &str) -> String {
    let blocks: Vec<&str> = input.split("\n\n").collect();
    let mut skip = 0usize;
    while skip < blocks.len() {
        let b = blocks[skip].trim_start();
        if b.starts_with("项目目录：") || b.starts_with("项目目录:") || b.starts_with("附件（") {
            skip += 1;
            continue;
        }
        break;
    }
    if skip == 0 {
        return input.to_string();
    }
    blocks[skip..].join("\n\n").trim().to_string()
}

/// 会话标题：优先用前端给的用户原话，否则从 wire 里剥掉注释再取开头。
fn session_title(input: &str, hint: Option<&str>) -> String {
    let base = match hint {
        Some(h) if !h.trim().is_empty() => h.trim().to_string(),
        _ => strip_wire_notes(input),
    };
    let flat: String = base.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(30).collect()
}

/// 新建一个会话，标题取这句话的开头。
fn ensure_session(
    st: &AppState,
    first_input: &str,
    project: Option<&str>,
) -> Result<String, StatusCode> {
    ensure_session_titled(st, first_input, project, None)
}

/// 同上，但标题优先用 `title_hint`（用户原话，不含 wire 注释）。
fn ensure_session_titled(
    st: &AppState,
    first_input: &str,
    project: Option<&str>,
    title_hint: Option<&str>,
) -> Result<String, StatusCode> {
    let sid = harness::domain::ids::RunId::new()
        .as_str()
        .replace("run_", "ses_");
    let title = session_title(first_input, title_hint);
    st.bus
        .with_store(|s| {
            s.ensure_session_in(&sid, &title, project.unwrap_or(""), harness::bus::now_ms())
        })
        .map_err(|e| {
            tracing::error!("建会话失败：{e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    Ok(sid)
}

/* ---------- 会话 ---------- */

async fn list_sessions(State(st): State<AppState>) -> impl IntoResponse {
    // 200 而不是 30：主工作区的会话不进左侧会话区，但它们在库里仍然更“新”。
    // 只取 30 条会把工作区的会话挤掉，列表里看不到自己刚建的会话。
    let rows = st.bus.with_store(|s| s.sessions(200)).unwrap_or_default();
    let items: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "title": r.title,
                "project": r.project,
                "runs": r.runs,
                "archived": r.archived,
                "parentSessionId": r.parent_session_id,
                "branchFromRunId": r.branch_from_run_id,
                "modelProfile": st.bus.with_store(|s| s.session_model(&r.id)).unwrap_or(None),
                "createdAt": r.created_at,
                "updatedAt": r.updated_at,
            })
        })
        .collect();
    Json(json!({"ok": true, "sessions": items}))
}

#[derive(Deserialize)]
struct WorkbenchQuery {
    project: Option<String>,
}

/// GET /api/workbench?project=main —— 工作台统计。
///
/// 只读聚合 sessions / runs / events，不新增账单表：events 是唯一真相源。
/// 旧库也能立刻看到数据；token 来自 `task.completed` 事件里的 result。
async fn workbench(
    State(st): State<AppState>,
    Query(q): Query<WorkbenchQuery>,
) -> impl IntoResponse {
    let project = q.project.unwrap_or_else(|| "main".into());
    let snap = match st.bus.with_store(|s| s.workbench(&project)) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("工作台统计失败：{e}");
            return Json(json!({"ok": false, "error": e.to_string()}));
        }
    };
    let recent: Vec<serde_json::Value> = snap
        .recent
        .iter()
        .map(|r| {
            let duration_ms = r
                .ended_at
                .map(|end| (end - r.started_at).max(0))
                .unwrap_or(0);
            json!({
                "runId": r.run_id,
                "sessionId": r.session_id,
                "sessionTitle": r.session_title,
                "status": r.status,
                "startedAt": r.started_at,
                "endedAt": r.ended_at,
                "durationMs": duration_ms,
                "costUsd": r.cost_usd,
                "tokensIn": r.tokens_in,
                "tokensOut": r.tokens_out,
                "cacheHitTokens": r.cache_hit_tokens,
                "summary": r.summary,
            })
        })
        .collect();

    Json(json!({
        "ok": true,
        "project": snap.project,
        "sessions": {
            "total": snap.sessions_total,
            "active": snap.sessions_active,
            "archived": snap.sessions_archived,
        },
        "runs": {
            "total": snap.runs_total,
            "done": snap.runs_done,
            "running": snap.runs_running,
            "failed": snap.runs_failed,
        },
        "tasks": {
            "done": snap.tasks_done,
            "rejections": snap.task_rejections,
            "errors": snap.errors,
        },
        "usage": {
            "tokensIn": snap.tokens_in,
            "tokensOut": snap.tokens_out,
            "tokensTotal": snap.tokens_in + snap.tokens_out,
            "costUsd": snap.cost_usd,
            "cacheHitTokens": snap.cache_hit_tokens,
            "cacheAvailable": snap.cache_hit_tokens.is_some(),
            "cacheReportedTasks": snap.cache_reported_tasks,
        },
        "lastActivityAt": snap.last_activity_at,
        "recent": recent,
    }))
}

/// GET /api/workbench/all —— 所有工作区的开发进度。
///
/// 不给"项目和项目之间怎么加总"留想象空间：这里除了每行明细，还直接给一份
/// 加总后的总数，前端不做二次计算。
async fn workbench_all(State(st): State<AppState>) -> impl IntoResponse {
    let rows = match st.bus.with_store(|s| s.workbench_projects()) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("跨项目统计失败：{e}");
            return Json(json!({"ok": false, "error": e.to_string()}));
        }
    };
    let mut totals = json!({
        "projects": 0, "sessions": 0, "runs": 0, "runsDone": 0, "runsFailed": 0,
        "tasksDone": 0, "rejections": 0, "tokens": 0,
    });
    let (mut n, mut sess, mut runs, mut done, mut failed, mut tasks, mut rej, mut tok) =
        (0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 0u32, 0u64);
    let items: Vec<serde_json::Value> = rows
        .iter()
        .map(|p| {
            n += 1;
            sess += p.sessions;
            runs += p.runs;
            done += p.runs_done;
            failed += p.runs_failed;
            tasks += p.tasks_done;
            rej += p.task_rejections;
            tok += p.tokens;
            json!({
                "project": p.project,
                "sessions": p.sessions,
                "runs": p.runs,
                "runsDone": p.runs_done,
                "runsFailed": p.runs_failed,
                "tasksDone": p.tasks_done,
                "rejections": p.task_rejections,
                "tokens": p.tokens,
                "lastActivityAt": p.last_activity_at,
            })
        })
        .collect();
    totals["projects"] = json!(n);
    totals["sessions"] = json!(sess);
    totals["runs"] = json!(runs);
    totals["runsDone"] = json!(done);
    totals["runsFailed"] = json!(failed);
    totals["tasksDone"] = json!(tasks);
    totals["rejections"] = json!(rej);
    totals["tokens"] = json!(tok);
    Json(json!({"ok": true, "totals": totals, "projects": items}))
}

/// GET /api/import/sources —— 本机上能被导入的其他 agent 记忆档案。
///
/// 只报"存不存在、多大、能切出几条"，不返回正文：档案里可能有账号、路径、
/// 私人偏好，界面只需要让用户知道"要搬的是什么"，不需要把内容渲染出来。
async fn import_sources() -> impl IntoResponse {
    let list: Vec<serde_json::Value> = harness::core::memory_import::candidates()
        .into_iter()
        .map(|s| {
            let meta = std::fs::metadata(&s.path).ok();
            let text = std::fs::read_to_string(&s.path).ok();
            let entries = text
                .as_deref()
                .map(|t| harness::core::memory_import::entries(t).len())
                .unwrap_or(0);
            json!({
                "label": s.label,
                "tool": s.tool,
                "path": s.path.to_string_lossy(),
                "exists": meta.is_some(),
                "size": meta.map(|m| m.len()).unwrap_or(0),
                "entries": entries,
            })
        })
        .collect();
    Json(json!({"ok": true, "sources": list}))
}

#[derive(Deserialize, Default)]
struct ImportBody {
    /// 只导入这一份；留空 = 所有存在的源都导一遍。
    #[serde(default)]
    path: Option<String>,
}

/// POST /api/import/memories —— 把档案切条写进长期记忆。
///
/// 落点选 `env` / `project` 两类事实（`user:owner` 桶），也就是界面上「长期」页签
/// 里那一段「环境与项目」。**不碰人格档案里的那 60 条**：那边是每轮必带的，
/// 一次导入几十条进去会把用户自己写的偏好挤掉。
async fn import_memories(
    State(st): State<AppState>,
    body: Option<Json<ImportBody>>,
) -> impl IntoResponse {
    let only = body
        .as_ref()
        .and_then(|b| b.path.as_deref())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string);
    let now = harness::bus::now_ms();

    let cands = harness::core::memory_import::candidates();
    let mut picked: Vec<_> = match &only {
        Some(p) => cands
            .into_iter()
            .filter(|s| s.path.to_string_lossy() == p.as_str())
            .collect(),
        None => cands.into_iter().filter(|s| s.path.is_file()).collect(),
    };
    if only.is_some() && picked.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "这个路径不在可导入的记忆源里"})),
        );
    }

    let (mut added, mut skipped, mut scanned, mut prefs) = (0usize, 0usize, 0usize, 0usize);
    let mut detail: Vec<serde_json::Value> = Vec::new();
    for s in picked.drain(..) {
        let res = st.bus.with_store(|st2| {
            harness::core::memory_import::import_file(st2, &s.path, now)
        });
        match res {
            Ok(c) => {
                added += c.added;
                skipped += c.skipped;
                scanned += c.scanned;
                prefs += c.prefs;
                detail.push(json!({
                    "label": s.label,
                    "path": s.path.to_string_lossy(),
                    "added": c.added,
                    "skipped": c.skipped,
                    "scanned": c.scanned,
                    "prefs": c.prefs,
                }));
            }
            Err(e) => {
                detail.push(json!({
                    "label": s.label,
                    "path": s.path.to_string_lossy(),
                    "error": e.to_string(),
                }));
            }
        }
    }
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "scanned": scanned,
            "added": added,
            "skipped": skipped,
            "prefs": prefs,
            "sources": detail,
        })),
    )
}

/// GET /api/dev/progress —— 「开发进度」那一屏的数据。
///
/// 和 `/api/workbench` 是两回事：那边统计会话与轮次（AI 干了多少），
/// 这边读 git（项目走到哪了）。两者不混着算，否则"进度"会被闲聊也推高。
///
/// 跑 17 个 `git log` 要一两百毫秒，够快就不缓存；缓存反而会让刚提交完
/// 的项目看起来没动。
#[derive(serde::Deserialize, Default)]
struct RefreshQuery {
    refresh: Option<u8>,
}

/// 跑 17 个 `git log` 要一两百毫秒；每次打开工作台都重跑，界面就一直卡在
/// "正在读 git…"。所以这里带缓存（`.git` 关键文件一变就失效，见 devprogress），
/// `?refresh=1` 是用户手动点刷新时强制重读。
async fn dev_progress(Query(q): Query<RefreshQuery>) -> impl IntoResponse {
    let force = q.refresh.unwrap_or(0) == 1;
    let (stats, days) = tokio::task::spawn_blocking(move || {
        harness::core::devprogress::all_with(force)
    })
    .await
    .unwrap_or_default();

    let mut totals = serde_json::Map::new();
    let (mut repos, mut c7, mut c30, mut act7, mut dirty, mut ins, mut del) =
        (0u32, 0u32, 0u32, 0u32, 0u32, 0u64, 0u64);
    let items: Vec<serde_json::Value> = stats
        .iter()
        .map(|s| {
            if s.is_repo {
                repos += 1;
            }
            c7 += s.commits_7d;
            c30 += s.commits_30d;
            act7 += u32::from(s.commits_7d > 0);
            dirty += s.dirty;
            ins += s.insertions_30d;
            del += s.deletions_30d;
            // 每天的 0 不必发过去：17 个项目 ×182 天全是 0 的格子，
            // JSON 会比数据本身大十倍。
            let hot: serde_json::Map<String, serde_json::Value> = s
                .days
                .iter()
                .filter(|(_, n)| *n > 0)
                .map(|(d, n)| (d.clone(), json!(n)))
                .collect();
            json!({
                "name": s.name,
                "path": s.path,
                "isRepo": s.is_repo,
                "branch": s.branch,
                "commitsTotal": s.commits_total,
                "commits30d": s.commits_30d,
                "commits7d": s.commits_7d,
                "activeDays30d": s.active_days_30d,
                "streak": s.streak,
                "lastCommitAt": s.last_commit_at,
                "lastSubject": s.last_subject,
                "dirty": s.dirty,
                "insertions30d": s.insertions_30d,
                "deletions30d": s.deletions_30d,
                "days": hot,
            })
        })
        .collect();

    totals.insert("projects".into(), json!(items.len()));
    totals.insert("repos".into(), json!(repos));
    totals.insert("commits7".into(), json!(c7));
    totals.insert("commits30".into(), json!(c30));
    totals.insert("active7".into(), json!(act7));
    totals.insert("dirty".into(), json!(dirty));
    totals.insert("insertions30".into(), json!(ins));
    totals.insert("deletions30".into(), json!(del));

    let day_list: Vec<serde_json::Value> = days
        .iter()
        .map(|(d, n)| json!({"d": d, "n": n}))
        .collect();
    Json(json!({
        "ok": true,
        "totals": serde_json::Value::Object(totals),
        "days": day_list,
        "projects": items,
    }))
}

#[derive(serde::Deserialize, Default)]
struct DevCommitsQuery {
    project: Option<String>,
    limit: Option<usize>,
}

/// GET /api/dev/commits?project=tokenbuddy&limit=30 —— 某个项目的提交节点。
async fn dev_commits(Query(q): Query<DevCommitsQuery>) -> impl IntoResponse {
    let Some(project) = harness::core::devprogress::find_project(q.project.as_deref().unwrap_or(""))
    else {
        return (StatusCode::NOT_FOUND, "找不到这个项目").into_response();
    };
    let limit = q.limit.unwrap_or(30).clamp(1, 100);
    let name = project.name.clone();
    let path = project.path.to_string_lossy().to_string();
    let rows = tokio::task::spawn_blocking(move || {
        harness::core::devprogress::commits(&project, limit)
    })
    .await
    .unwrap_or_default();
    let commits: Vec<serde_json::Value> = rows
        .iter()
        .map(|c| {
            json!({
                "hash": c.hash,
                "shortHash": c.short_hash,
                "subject": c.subject,
                "author": c.author,
                "at": c.at,
                "refs": c.refs,
                "filesChanged": c.files_changed,
                "insertions": c.insertions,
                "deletions": c.deletions,
            })
        })
        .collect();
    Json(json!({
        "ok": true,
        "project": { "name": name, "path": path },
        "commits": commits,
    }))
    .into_response()
}

#[derive(serde::Deserialize, Default)]
struct DevCommitQuery {
    project: Option<String>,
    hash: Option<String>,
}

/// GET /api/dev/commit?project=tokenbuddy&hash=<sha> —— 单条提交的正文、文件与 diff。
async fn dev_commit(Query(q): Query<DevCommitQuery>) -> impl IntoResponse {
    let Some(project) = harness::core::devprogress::find_project(q.project.as_deref().unwrap_or(""))
    else {
        return (StatusCode::NOT_FOUND, "找不到这个项目").into_response();
    };
    let hash = q.hash.unwrap_or_default();
    let detail = tokio::task::spawn_blocking(move || {
        harness::core::devprogress::commit_detail(&project, &hash)
    })
    .await
    .ok()
    .flatten();
    let Some(c) = detail else {
        return (StatusCode::NOT_FOUND, "没有找到这条提交").into_response();
    };
    let files: Vec<serde_json::Value> = c
        .files
        .iter()
        .map(|f| {
            json!({
                "path": f.path,
                "status": f.status,
                "additions": f.additions,
                "deletions": f.deletions,
            })
        })
        .collect();
    Json(json!({
        "ok": true,
        "commit": {
            "hash": c.hash,
            "shortHash": c.short_hash,
            "subject": c.subject,
            "body": c.body,
            "author": c.author,
            "email": c.email,
            "at": c.at,
            "refs": c.refs,
            "files": files,
            "insertions": c.insertions,
            "deletions": c.deletions,
            "patch": c.patch,
            "patchTruncated": c.patch_truncated,
        }
    }))
    .into_response()
}

#[derive(Deserialize)]
struct NewSessionBody {
    #[serde(default)]
    title: String,
    /// 新建会话落在哪个工作区。
    #[serde(default)]
    project: Option<String>,
}

async fn create_session(
    State(st): State<AppState>,
    body: Option<Json<NewSessionBody>>,
) -> impl IntoResponse {
    let title = body
        .as_ref()
        .map(|b| b.title.trim().to_string())
        .unwrap_or_default();
    let project = body
        .as_ref()
        .and_then(|b| b.project.as_deref())
        .map(str::trim)
        .filter(|p| !p.is_empty());
    match ensure_session(&st, &title, project) {
        Ok(id) => (StatusCode::OK, Json(json!({"ok": true, "sessionId": id}))),
        Err(code) => (code, Json(json!({"ok": false, "error": "建会话失败"}))),
    }
}

#[derive(Deserialize)]
struct BranchSessionBody {
    /// 父会话里的分叉点。允许带一个已完成/进行中的 run。
    #[serde(rename = "runId")]
    run_id: String,
    #[serde(default)]
    title: String,
}

/// 编辑重发时，「上一轮」可能是分支会话里继承来的父会话轮次。
/// 这时分叉点要落回真正拥有这一轮的会话，不能硬挂在当前分支上 ——
/// 否则界面明明看得到那句，点「保存并重发」却报「runId 不属于这个会话」。
fn branch_anchor_of(
    current: &str,
    run_id: &str,
    owner_of_run: impl Fn(&str) -> Option<String>,
    origin_of: impl Fn(&str) -> Option<harness::store::SessionOrigin>,
) -> Option<String> {
    const MAX_DEPTH: usize = 32;
    let owner = owner_of_run(run_id)?;
    let mut cur = current.to_string();
    let mut seen: Vec<String> = Vec::new();
    for _ in 0..MAX_DEPTH {
        if cur == owner {
            return Some(owner);
        }
        if seen.contains(&cur) {
            return None;
        }
        seen.push(cur.clone());
        let parent = origin_of(&cur)
            .and_then(|o| o.parent_session_id)
            .filter(|p| !p.trim().is_empty())?;
        cur = parent;
    }
    None
}

/// POST /api/sessions/:id/branch —— 从某一轮之后另开一条会话线。
///
/// 只建新会话并记下「父会话 + 分叉点」，不复制父会话的 runs/events。
/// 新会话读历史时沿父链取到分叉点，因此聊天记录看起来是连续的；
/// 父会话本身完全不受影响，删掉分支也不会在父会话里留下空洞。
async fn branch_session(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<BranchSessionBody>,
) -> impl IntoResponse {
    let run_id = body.run_id.trim().to_string();
    if run_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "runId 不能为空"})),
        );
    }
    let sessions = st.bus.with_store(|s| s.sessions(500)).unwrap_or_default();
    let Some(parent) = sessions.iter().find(|s| s.id == id) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这个会话"})),
        );
    };
    let anchor = branch_anchor_of(
        &id,
        &run_id,
        |run| st.bus.with_store(|s| Ok(s.session_of_run(run))).unwrap_or(None),
        |session| st.bus.with_store(|s| s.session_origin(session)).unwrap_or(None),
    );
    let not_on_line = || {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"ok": false, "error": "这一轮不在当前会话线里，不能从这里重发"})),
        )
    };
    let Some(anchor) = anchor else {
        return not_on_line();
    };
    // 隐藏轮次虽然还留在库里，界面上看不到，也不能当分叉点。
    let runs = st.bus.with_store(|s| s.runs_of(&anchor)).unwrap_or_default();
    if !runs.iter().any(|r| r == &run_id) {
        return not_on_line();
    }
    // 标题跟着**真正的父会话**（分叉点所在的那条线）走，而不是当前这条：
    // 从分支里再分叉时，当前会话只是"经过点"，跟着它长会得到
    // 「主会话 · 分支 · 分支 · 分支…」这种无限叠加的名字。
    let anchor_row = st.bus.with_store(|s| s.session_row(&anchor)).unwrap_or(None);
    let sid = harness::domain::ids::RunId::new()
        .as_str()
        .replace("run_", "ses_");
    let title = {
        let t = body.title.trim();
        if t.is_empty() {
            let base = anchor_row
                .as_ref()
                .map(|r| r.title.clone())
                .unwrap_or_else(|| parent.title.clone());
            let base = base.trim_end_matches(" · 分支").trim();
            format!("{} · 分支", base)
        } else {
            t.chars().take(60).collect()
        }
    };
    let project = parent.project.clone();
    let at = harness::bus::now_ms();
    match st.bus.with_store(|s| {
        s.ensure_session_branch(&sid, &title, &project, at, &anchor, &run_id)
    }) {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({"ok": true, "sessionId": sid, "parentSessionId": anchor})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("建分支失败：{e}")})),
        ),
    }
}

#[derive(Debug, Deserialize)]
struct SessionEditBody {
    title: String,
}

/// 左侧项目列表的「编辑」：只改标题，历史不动。
async fn rename_session(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SessionEditBody>,
) -> impl IntoResponse {
    match st.bus.with_store(|s| s.rename_session(&id, &body.title)) {
        Ok(true) => (
            StatusCode::OK,
            Json(json!({"ok": true, "id": id, "title": body.title.trim()})),
        ),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这个会话，或标题为空"})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("改标题失败：{e}")})),
        ),
    }
}

/// 按 profile id 现造一份模型客户端（会话级模型覆盖 / 工具模型用）。
/// 只读设置，不写盘、不改全局热配置。
fn client_for_profile_id(id: &str) -> Option<Arc<LlmClient>> {
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    let m = read_settings_json().as_object().cloned().unwrap_or_default();
    for p in profiles_in(&m) {
        let Some(o) = p.as_object() else { continue };
        if json_text(o.get("id")) == id {
            let cfg = profile_to_config(o)?;
            return LlmClient::new(cfg).ok().map(Arc::new);
        }
    }
    None
}

/// 工具调用单独选配的模型（设置项 `tool_model_profile`）。空/无效则跟主模型。
fn tool_model_client() -> Option<Arc<LlmClient>> {
    let m = read_settings_json().as_object().cloned().unwrap_or_default();
    let id = json_text(m.get("tool_model_profile"));
    client_for_profile_id(&id)
}

#[derive(Deserialize)]
struct SessionModelBody {
    #[serde(default, rename = "profileId")]
    profile_id: String,
}

/// POST /api/sessions/{id}/model —— 会话级模型档位。空 profileId = 恢复跟全局默认。
/// 只改本会话指针，不动全局当前档位、也不丢已有上下文。
async fn set_session_model_handler(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SessionModelBody>,
) -> impl IntoResponse {
    let pid = body.profile_id.trim().to_string();
    if !pid.is_empty() {
        let m = read_settings_json().as_object().cloned().unwrap_or_default();
        let known = profiles_in(&m)
            .iter()
            .any(|p| p.as_object().is_some_and(|o| json_text(o.get("id")) == pid));
        if !known || client_for_profile_id(&pid).is_none() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"ok": false, "error": "没有这个模型档位，或档位配置不完整"})),
            );
        }
    }
    let val = if pid.is_empty() { None } else { Some(pid.as_str()) };
    match st.bus.with_store(|s| s.set_session_model(&id, val)) {
        Ok(true) => (
            StatusCode::OK,
            Json(json!({"ok": true, "sessionId": id, "modelProfile": val})),
        ),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这个会话"})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("保存会话模型失败：{e}")})),
        ),
    }
}

/// 「删除」是软删除：先尽量归档到 vault，再从列表隐藏；轮次/经验都保留。
async fn delete_session(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let archived = archive_to_vault(&st, &id).is_ok();
    match st.bus.with_store(|s| s.hide_session(&id)) {
        Ok(true) => (
            StatusCode::OK,
            Json(json!({"ok": true, "id": id, "archived": archived})),
        ),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这个会话"})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"ok": false, "error": format!("删除会话失败：{e}")})),
        ),
    }
}

async fn session_detail(State(st): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let turns = lineage_turns(&st, &id, 50);
    let runs = st.bus.with_store(|s| s.runs_of(&id)).unwrap_or_default();
    let origin = st
        .bus
        .with_store(|s| s.session_origin(&id))
        .unwrap_or(None)
        .unwrap_or(harness::store::SessionOrigin {
            parent_session_id: None,
            branch_from_run_id: None,
        });
    // 空会话是合法状态：刚建出来、还没说第一句话时，turns/runs 都是空的。
    // 以前这里靠“有没有轮次”判断会话存在，会把新会话误报成 404。
    if turns.is_empty() && runs.is_empty() {
        let known = st
            .bus
            .with_store(|s| s.sessions(500))
            .unwrap_or_default()
            .iter()
            .any(|s| s.id == id && !s.archived);
        if !known {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({"ok": false, "error": "没有这个会话"})),
            );
        }
    }
    let items: Vec<serde_json::Value> = turns
        .iter()
        .map(|t| {
            let ws = st.ws.clone();
            let attachments: Vec<serde_json::Value> = t
                .files
                .iter()
                .map(|f| {
                    // 快照兜底带的是备份字节数，可能和当前文件不一致；以工作区实际文件大小为准。
                    let bytes = ws
                        .as_ref()
                        .and_then(|w| resolve_ui_file(w, &f.path).ok())
                        .and_then(|p| std::fs::metadata(p).ok())
                        .map(|m| m.len())
                        .unwrap_or(f.bytes);
                    json!({
                        "label": f.label,
                        "path": f.path,
                        "bytes": bytes,
                    })
                })
                .collect();
            json!({
                "runId": t.run_id,
                "input": t.input,
                "summary": t.summary,
                "answer": t.answer,
                "startedAt": t.started_at,
                "durationMs": if t.ended_at > t.started_at { t.ended_at - t.started_at } else { 0 },
                // 这一轮执行器真正记账的 token：界面拿它算"多快、烧多少"，
                // 不用前端自己按字数估（估出来的数和账本永远对不上）。
                "tokensIn": t.tokens_in,
                "tokensOut": t.tokens_out,
                "attachments": attachments,
                // 分支会话里，分叉点之前的轮次来自父会话。界面可以用它显示
                // 一条浅色的「分支前」标记，而不是把两段历史混成一段。
                "inherited": !runs.iter().any(|r| r == &t.run_id),
            })
        })
        .collect();
    (
        StatusCode::OK,
        Json(json!({
            "ok": true,
            "sessionId": id,
            "parentSessionId": origin.parent_session_id,
            "branchFromRunId": origin.branch_from_run_id,
            "modelProfile": st
                .bus
                .with_store(|s| s.session_model(&id))
                .unwrap_or(None),
            "turns": items,
            "runs": runs,
        })),
    )
}

/// 在已有会话里接着说一句。
async fn session_message(
    State(st): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<RunBody>,
) -> impl IntoResponse {
    let input = body.input.trim().to_string();
    if input.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "input 不能为空"})),
        );
    }
    let Ok(guard) = st.run_lock.clone().try_lock_owned() else {
        return (
            StatusCode::CONFLICT,
            Json(json!({"error": "已有任务在跑，等它结束"})),
        );
    };
    // 会话必须已存在：允许"随手编个 id 就发"会让会话表长满孤儿行。
    // 用单行查询判存在，不拿会话列表（有上限，掉出前 N 条会被误判成不存在）。
    let exists = st.bus.with_store(|s| s.session_exists(&id)).unwrap_or(false);
    if !exists {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"ok": false, "error": "没有这个会话，先 POST /api/sessions"})),
        );
    }

    // UI 新建的空会话标题是空串；第一句话到了就补上，列表里不再显示「未命名」。
    // 已有标题不被覆盖，所以用户改过的名字和后续轮次都不会被冲掉。
    let blank_title = st
        .bus
        .with_store(|s| s.session_row(&id))
        .unwrap_or(None)
        .is_some_and(|s| s.title.trim().is_empty());
    if blank_title {
        let title = session_title(&input, body.title.as_deref());
        let _ = st
            .bus
            .with_store(|s| s.ensure_session_in(&id, &title, "", harness::bus::now_ms()));
    }

    // 提交消息的钩子：要么把这句话拦下（连同理由一起回给界面），
    // 要么往这句话后面补一段上下文再进拆解器。
    let hook = harness::core::hooks::user_prompt(&input, &id).await;
    if hook.block {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"ok": false, "error": format!("钩子拦下了这条消息：{}", hook.reason)})),
        );
    }
    let input = if hook.context.trim().is_empty() {
        input
    } else {
        format!("{input}\n\n（钩子补充的上下文：{}）", hook.context.trim())
    };

    launch(st, input, id.clone(), guard, None);
    (
        StatusCode::ACCEPTED,
        Json(json!({"accepted": true, "sessionId": id})),
    )
}

async fn replay(State(st): State<AppState>, Path(run_id): Path<String>) -> impl IntoResponse {
    let run = harness::domain::ids::RunId::from_raw(run_id);
    // 事件是按 run 存的，没有 sessionId。把它一起带出去，前端才能拒绝
    // 把别的会话的重放塞进当前看板（切菜单后"同一位置两个答案"的来源）。
    let session_id = st
        .bus
        .with_store(|s| Ok(s.session_of_run(run.as_str())))
        .ok()
        .flatten();
    match st.bus.events_of(&run) {
        Ok(events) => Json(json!({"runId": run, "sessionId": session_id, "events": events})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

async fn latest(State(st): State<AppState>) -> impl IntoResponse {
    // 另开一条连接查库，不碰运行时状态
    let probe = match SqliteStore::open(db_path()) {
        Ok(s) => s,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": e.to_string()})),
            )
                .into_response()
        }
    };
    // 连 session_id 一起带出来：前端刷新页面后要能回答"我现在在哪个会话里"。
    // 少了它，页面只能显示"最近一轮"，而提交按钮又必须知道往哪个会话追加，
    // 于是每次刷新都会被迫新开一个会话 —— 多轮对话就断在这里。
    let head: Option<(String, Option<String>)> = probe
        .query_one(
            // 用户删掉的轮次不能再当"最新"重放：否则刷新页面又把已隐藏的
            // 旧答案请回来，看起来像同一位置冒出另一个版本。
            "SELECT id, session_id FROM runs WHERE hidden_at IS NULL ORDER BY started_at DESC LIMIT 1",
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()
        .flatten();

    let Some((run_id, session_id)) = head else {
        return Json(json!({"runId": null, "sessionId": null, "events": []})).into_response();
    };
    let run = harness::domain::ids::RunId::from_raw(run_id);
    match st.bus.events_of(&run) {
        Ok(events) => {
            Json(json!({"runId": run, "sessionId": session_id, "events": events})).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": e.to_string()})),
        )
            .into_response(),
    }
}

/* ================================================================== *
 * WebSocket
 * ================================================================== */

async fn ws_upgrade(ws: WebSocketUpgrade, State(st): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| ws_loop(socket, st))
}

async fn ws_loop(socket: WebSocket, st: AppState) {
    let (mut sink, mut stream) = socket.split();
    let mut rx = st.tx.subscribe();

    // 先握手：把协议版本、引擎、还挂着几张审批单一起告诉前端。
    // 页面重连后如果错过了 approval.requested 事件，靠这里补出来 ——
    // 否则那张单会永远等在那里，而界面上什么都没有
    let team_now = st.team.snapshot();
    let roster: Vec<String> = team_now.active().map(|a| a.id.clone()).collect();
    let hello = json!({
        "type": "hello",
        "protocol": 1,
        "engine": st.engine,
        "model": st.live_model(),
        "agents": roster,
        "pendingApprovals": st.broker.pending_ids(),
        "pendingClarifications": st.clarifier.pending_ids(),
    });
    if sink
        .send(Message::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            // 总线来事件 → 推给前端
            ev = rx.recv() => match ev {
                Ok(text) => {
                    if sink.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    // 前端处理太慢，积压被丢弃。必须显式告诉它，否则它会以为事件就是断的
                    let warn = json!({"type": "lagged", "dropped": n});
                    if sink.send(Message::Text(warn.to_string().into())).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            },
            // 前端发来的命令：目前只有 ping 和审批回传
            msg = stream.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    if let Some(reply) = handle_client_message(&t, &st) {
                        if sink.send(Message::Text(reply.into())).await.is_err() {
                            break;
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(_)) => break,
                _ => {}
            },
        }
    }
}

/// 处理一条客户端消息，返回要回给它的帧（不回复则返回 None）。
///
/// 单独抽出来是为了让"审批回传"这条路能被一眼看懂：它是全系统唯一一条
/// 从 UI 流回编排层的指令，其余全是单向广播。
fn handle_client_message(text: &str, st: &AppState) -> Option<String> {
    if !text.trim_start().starts_with('{') {
        // 兼容最朴素的保活探测
        return text
            .contains("ping")
            .then(|| json!({"type": "pong"}).to_string());
    }
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    match v["type"].as_str()? {
        "ping" => Some(json!({"type": "pong"}).to_string()),

        "approval" => {
            let id = v["approvalId"].as_str()?.trim().to_string();
            let decision = match v["decision"].as_str()?.trim().to_lowercase().as_str() {
                "approved" | "approve" | "yes" => ApprovalDecision::Approved,
                "denied" | "deny" | "no" => ApprovalDecision::Denied,
                // 不认识的决定一律当拒绝：审批通道不能因为拼错一个词就放行
                _ => ApprovalDecision::Denied,
            };
            let remember = v["remember"].as_bool().unwrap_or(false);
            let snapshot = st.broker.resolve_with(&id, decision);
            let ok = snapshot.is_some();
            if !ok {
                tracing::warn!("审批单 {id} 已不在等待中（超时或重复点击），本次操作被忽略");
            }
            if let (Some(req), true) = (&snapshot, remember) {
                if decision == ApprovalDecision::Approved {
                    if let (Some(tool_name), Some(identity)) = (&req.tool_name, &req.identity) {
                        if !tool_name.trim().is_empty() && !identity.trim().is_empty() {
                            let now = harness::bus::now_ms();
                            let row = ApprovalRuleRow {
                                rule_key: harness::tools::approval_rule_key(tool_name, identity),
                                tool_name: tool_name.clone(),
                                identity: identity.clone(),
                                action: "allow_always".into(),
                                created_at: now,
                                updated_at: now,
                            };
                            let _ = st.bus.with_store(|s| s.put_approval_rule(&row));
                            audit_approval_rule(
                                &st.bus,
                                &row.rule_key,
                                &row.tool_name,
                                &row.identity,
                                row.action.as_str(),
                                "设置为始终允许",
                                "manual",
                                "用户（审批时记住）",
                            );
                        }
                    }
                }
            }
            Some(
                json!({
                    "type": "approval.ack",
                    "approvalId": id,
                    "decision": decision,
                    "ok": ok,
                })
                .to_string(),
            )
        }

        "clarify" => {
            let id = v["clarifyId"].as_str()?.trim().to_string();
            let answer = v["answer"].as_str().unwrap_or("").to_string();
            let ok = st.clarifier.resolve(&id, &answer);
            if !ok {
                tracing::warn!(
                    "追问 {id} 已不在等待中（超时 / 空答案 / 重复提交），本次答案被丢弃"
                );
            }
            Some(
                json!({
                    "type": "clarify.ack",
                    "clarifyId": id,
                    "ok": ok,
                })
                .to_string(),
            )
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winsock_10013_is_a_forbidden_port_not_a_busy_one() {
        assert!(forbidden_port(&std::io::Error::from_raw_os_error(10013)));
        // WSAEADDRINUSE 是"等一等旧实例"的信号，不能走临时端口回退。
        assert!(!forbidden_port(&std::io::Error::from_raw_os_error(10048)));
    }

    fn model_settings(base: &str, model: &str, key: &str) -> serde_json::Map<String, serde_json::Value> {
        serde_json::json!({
            "provider": "custom",
            "protocol": "openai",
            "base_url": base,
            "model": model,
            "api_key": key,
            "temperature": 0.2,
        })
        .as_object()
        .cloned()
        .unwrap()
    }

    #[test]
    fn profile_identity_ignores_key_but_separates_endpoints_and_models() {
        let a = model_settings("https://a.example/v1", "m1", "k1");
        let same = model_settings("https://a.example/v1", "m1", "k2");
        let other_model = model_settings("https://a.example/v1", "m2", "k1");
        let other_host = model_settings("https://b.example/v1", "m1", "k1");
        assert_eq!(profile_identity(&a), profile_identity(&same));
        assert_ne!(profile_identity(&a), profile_identity(&other_model));
        assert_ne!(profile_identity(&a), profile_identity(&other_host));
    }

    #[test]
    fn upsert_keeps_every_saved_model_and_updates_the_matching_one() {
        let mut first = model_settings("https://a.example/v1", "m1", "k1");
        let id_first = upsert_profile(&mut first).unwrap();
        assert_eq!(json_text(first.get(ACTIVE_PROFILE_KEY)), id_first);
        assert_eq!(profiles_in(&first).len(), 1);

        let mut second = model_settings("https://b.example/v1", "m2", "kb");
        second.insert(
            MODEL_PROFILES_KEY.into(),
            first.get(MODEL_PROFILES_KEY).unwrap().clone(),
        );
        upsert_profile(&mut second);
        assert_eq!(profiles_in(&second).len(), 2);

        let mut again = model_settings("https://a.example/v1", "m1", "k3");
        again.insert(
            MODEL_PROFILES_KEY.into(),
            second.get(MODEL_PROFILES_KEY).unwrap().clone(),
        );
        let id_again = upsert_profile(&mut again).unwrap();
        assert_eq!(id_again, id_first);
        let list = profiles_in(&again);
        assert_eq!(list.len(), 2, "换 key 不该凭空多出一条模型");
        let saved = list
            .iter()
            .find(|p| json_text(p.get("id")) == id_first)
            .unwrap();
        assert_eq!(json_text(saved.get("api_key")), "k3");
        assert_eq!(json_text(again.get(ACTIVE_PROFILE_KEY)), id_first);
    }

    #[test]
    fn profile_label_shows_model_and_host() {
        let p = model_settings("https://free.v36.cm/v1", "gpt-4.1-mini", "k");
        assert_eq!(profile_label(&p), "gpt-4.1-mini @ free.v36.cm");
    }

    #[test]
    fn rescue_targets_the_turn_that_just_slid_out_of_the_window() {
        // 还没滑出：不抢救
        assert_eq!(clipped_index(0), None);
        assert_eq!(clipped_index(HISTORY_RECENT), None);
        // 刚到第 5 轮：最老的那一轮（索引 0）刚滑出去
        assert_eq!(clipped_index(5), Some(0));
        assert_eq!(clipped_index(6), Some(1));
        // 到上限后每多一轮只多滑出去一轮，不会越界
        assert_eq!(
            clipped_index(HISTORY_TOTAL),
            Some(HISTORY_TOTAL - HISTORY_RECENT - 1)
        );
    }

    #[test]
    fn session_title_ignores_wire_notes() {
        // 真实 wire：项目目录 + 附件两段注释，然后是用户原话
        let wire = "项目目录：notes/\n\n附件（已保存到工作区，可直接读取）：\n- notes/a.png\n\n晚上好，帮我看看这张图";
        assert_eq!(strip_wire_notes(wire), "晚上好，帮我看看这张图");
        assert_eq!(session_title(wire, None), "晚上好，帮我看看这张图");
        // 前端给了原话就用原话，绝不把「项目目录：」塞进标题
        assert_eq!(session_title(wire, Some("晚上好")), "晚上好");
        // 没有任何注释时必须原样保留，包括用户自己的空行分段
        let plain = "第一段\n\n第二段";
        assert_eq!(strip_wire_notes(plain), plain);
        assert_eq!(session_title(plain, Some("  ")), "第一段 第二段");
    }

    #[test]
    fn branch_anchor_walks_back_to_the_session_that_owns_the_run() {
        let origin = |s: &str| match s {
            "ses_child" => Some(harness::store::SessionOrigin {
                parent_session_id: Some("ses_parent".into()),
                branch_from_run_id: Some("run_2".into()),
            }),
            "ses_parent" => Some(harness::store::SessionOrigin {
                parent_session_id: Some("ses_root".into()),
                branch_from_run_id: Some("run_1".into()),
            }),
            "ses_root" => Some(harness::store::SessionOrigin {
                parent_session_id: None,
                branch_from_run_id: None,
            }),
            _ => None,
        };
        let owner = |r: &str| match r {
            "run_1" => Some("ses_root".to_string()),
            "run_2" => Some("ses_parent".to_string()),
            "run_3" => Some("ses_child".to_string()),
            _ => None,
        };
        // 本会话自己的轮次：原地分叉
        assert_eq!(
            branch_anchor_of("ses_child", "run_3", &owner, &origin).as_deref(),
            Some("ses_child")
        );
        // 界面上继承来的「分支前」轮次：分叉点落回父会话/祖父会话
        assert_eq!(
            branch_anchor_of("ses_child", "run_2", &owner, &origin).as_deref(),
            Some("ses_parent")
        );
        assert_eq!(
            branch_anchor_of("ses_child", "run_1", &owner, &origin).as_deref(),
            Some("ses_root")
        );
        // 外会话的轮次不能借来当分叉点
        assert_eq!(branch_anchor_of("ses_child", "run_foreign", &owner, &origin), None);
    }

    #[test]
    fn branch_anchor_stops_on_a_parent_cycle() {
        let origin = |_: &str| {
            Some(harness::store::SessionOrigin {
                parent_session_id: Some("ses_child".into()),
                branch_from_run_id: None,
            })
        };
        let owner = |r: &str| (r == "run_orphan").then(|| "ses_elsewhere".to_string());
        assert_eq!(branch_anchor_of("ses_child", "run_orphan", owner, origin), None);
    }

    #[tokio::test]
    async fn branch_session_accepts_an_inherited_run_from_its_owner() {
        use harness::domain::ids::RunId;

        let st = state_with_store(Box::new(SqliteStore::open_memory().unwrap()));
        st.bus
            .with_store(|s| {
                s.ensure_session_in("ses_root", "主会话", "main", 1000)?;
                s.ensure_session_branch("ses_child", "分支", "main", 2000, "ses_root", "run_1")?;
                s.begin_run(&RunId::from_raw("run_1"), "第一句", 1000, Some("ses_root"))?;
                s.begin_run(&RunId::from_raw("run_2"), "分支第一句", 2000, Some("ses_child"))?;
                Ok::<(), harness::store::StoreError>(())
            })
            .unwrap();

        // 用户在分支里编辑了「第一句」之前的那一轮：拿父会话的 run_1 来分叉
        let resp = branch_session(
            State(st.clone()),
            Path("ses_child".to_string()),
            Json(BranchSessionBody {
                run_id: "run_1".into(),
                title: String::new(),
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let sid = v["sessionId"].as_str().expect("应返回新会话 id");
        let origin = st
            .bus
            .with_store(|s| s.session_origin(sid))
            .unwrap()
            .unwrap();
        assert_eq!(origin.parent_session_id.as_deref(), Some("ses_root"));
        assert_eq!(origin.branch_from_run_id.as_deref(), Some("run_1"));
    }

    #[tokio::test]
    async fn branch_session_still_rejects_a_foreign_run() {
        use harness::domain::ids::RunId;

        let st = state_with_store(Box::new(SqliteStore::open_memory().unwrap()));
        st.bus
            .with_store(|s| {
                s.ensure_session_in("ses_root", "主会话", "main", 1000)?;
                s.ensure_session_in("ses_other", "别人的会话", "main", 1000)?;
                s.begin_run(&RunId::from_raw("run_x"), "别人的一句", 1000, Some("ses_other"))?;
                Ok::<(), harness::store::StoreError>(())
            })
            .unwrap();

        let resp = branch_session(
            State(st),
            Path("ses_root".to_string()),
            Json(BranchSessionBody {
                run_id: "run_x".into(),
                title: String::new(),
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("不能从这里重发"));
    }

    fn state_with_store(store: Box<dyn Store>) -> AppState {
        let bus = Arc::new(EventBus::new(store));
        let (tx, _) = broadcast::channel(16);
        // 单测不碰真实档案/岗位表：都指到临时目录，跑坏了也只是自己的临时文件
        let persona = harness::core::persona::PersonaCell::load(std::env::temp_dir().join(
            format!("tb-serve-persona-{}.json", uuid::Uuid::now_v7().simple()),
        ));
        let team = TeamCell::load(std::env::temp_dir().join(format!(
            "tb-serve-team-{}.json",
            uuid::Uuid::now_v7().simple()
        )));
        let cfg = team.snapshot();
        let facts = FactCell::empty();
        let parts = Arc::new(TeamParts {
            bus: bus.clone(),
            reviewer: Arc::new(MockSoftReviewer),
            approval: Arc::new(UiApprovalBroker::new()),
            clarifier: Arc::new(UiClarifyBroker::new()),
            exec_clarifier: Arc::new(UiClarifyBroker::new()),
            deliverables: None,
            workspace: None,
            client: None,
            persona: persona.clone(),
            facts: facts.clone(),
            mock_delay: 0,
            tools_on: false,
            tools_wide: false,
            mode: Arc::new(Mutex::new("ui".into())),
        });
        let orch = Arc::new(RwLock::new(parts.build(&cfg)));
        AppState {
            bus: bus.clone(),
            orch,
            team,
            team_parts: parts,
            tx,
            run_lock: Arc::new(tokio::sync::Mutex::new(())),
            cancel_slot: Arc::new(Mutex::new(None)),
            broker: Arc::new(UiApprovalBroker::new()),
            mode: Arc::new(Mutex::new("ui".into())),
            clarifier: Arc::new(UiClarifyBroker::new()),
            ws: None,
            deliverables: None,
            engine: "mock",
            model: None,
            llm: None,
            persona,
            facts,
            sleep: SleepCell::load(),
            queue: Arc::new(Mutex::new(VecDeque::new())),
            tools_support: Arc::new(Mutex::new(None)),
        }
    }

    fn state() -> AppState {
        state_with_store(Box::new(harness::store::MemStore::new()))
    }

    #[test]
    fn patch_end_to_end_adds_updates_and_archives() {
        use harness::core::memory_patch::PatchLine;
        let st = state_with_store(Box::new(harness::store::MemStore::new()));
        // 审计文件落到临时目录：测试不许往仓库的 data/ 里写东西
        let tmp = std::env::temp_dir().join(format!(
            "tb-patch-{}/harness.db",
            uuid::Uuid::now_v7().simple()
        ));
        std::env::set_var("HARNESS_DB", &tmp);

        let at = 1_000i64;
        let run = harness::domain::ids::RunId::from_raw("run_patch_test");
        st.bus
            .with_store(|s| {
                s.put_fact("f_port", "env", "代理端口是 7890", false, Some(&run), at)?;
                s.put_fact("f_dead", "env", "旧的工作区在 D 盘", false, Some(&run), at)
            })
            .unwrap();

        let mut del = PatchLine {
            op: "delete".into(),
            ..Default::default()
        };
        del.id = "f_dead".into();
        let lines = vec![
            PatchLine::add("工作区根目录在 C:\\Program Files\\TokenBuddy"),
            PatchLine {
                op: "update".into(),
                target: "代理端口是 7890".into(),
                text: "代理端口是 10808".into(),
                ..Default::default()
            },
            // 同一件事再加一遍：必须被跳过，不能变成第二条
            PatchLine::add("工作区根目录在 C:\\Program Files\\TokenBuddy"),
            del,
        ];
        let out = apply_memory_patch(&st, &lines, &run, "sleep", 2_000);
        assert_eq!(out["add"], 1, "{out}");
        assert_eq!(out["update"], 1, "{out}");
        assert_eq!(out["delete"], 1, "{out}");
        assert!(out["file"].as_str().is_some(), "补丁要留审计文件：{out}");

        let rows = st.bus.with_store(|s| s.list_facts(10)).unwrap();
        assert!(rows.iter().any(|r| r.body.contains("10808")), "{rows:?}");
        // 作废是归档不是物理删：注入池里已经没了，行还在库里可查
        assert!(!rows.iter().any(|r| r.body.contains("7890")), "{rows:?}");
        assert!(!rows.iter().any(|r| r.body.contains("D 盘")), "{rows:?}");
        std::env::remove_var("HARNESS_DB");
    }

    #[test]
    fn queue_is_fifo_and_capped() {
        let st = state();
        for i in 0..QUEUE_MAX {
            let position = enqueue_run(
                &st,
                QueuedRun {
                    input: format!("第{i}条"),
                    session_id: format!("ses_{i}"),
                    queued_at: i as i64,
                },
            )
            .unwrap();
            assert_eq!(position, i + 1, "位置从 1 开始数");
        }
        let err = enqueue_run(
            &st,
            QueuedRun {
                input: "第 N 条".into(),
                session_id: "ses_x".into(),
                queued_at: 0,
            },
        )
        .unwrap_err();
        assert!(err.contains("队列已满"), "{err}");

        // 先来先跑：出队顺序必须和提交顺序一致
        let first = take_queued(&st).expect("队列里有东西");
        assert_eq!(first.input, "第0条");
        assert_eq!(queued_count(&st), QUEUE_MAX - 1);
    }

    #[tokio::test]
    async fn busy_submit_is_queued_not_rejected() {
        let st = state_with_store(Box::new(SqliteStore::open_memory().unwrap()));
        // 捏一个"正在跑"的假象：锁被占着，取消槽也放着东西
        let held = st.run_lock.clone().try_lock_owned().expect("空锁");
        st.queue.lock().unwrap().clear();

        let resp = start_run(
            State(st.clone()),
            Json(RunBody {
                input: "排队测试：这一条应该进队列".into(),
                project: Some("main".into()),
                title: Some("排队测试".into()),
                queue: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert_eq!(queued_count(&st), 1, "忙的时候必须入队而不是丢");

        // queue:"no" 保持旧行为：直接被拒
        let resp = start_run(
            State(st.clone()),
            Json(RunBody {
                input: "不排队的那条".into(),
                project: Some("main".into()),
                title: Some("不排队".into()),
                queue: Some("no".into()),
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(queued_count(&st), 1, "被拒的那条不许偷偷进队");

        // 队列满：第 2..QUEUE_MAX 条还能进，再往后 429
        for i in 1..QUEUE_MAX {
            enqueue_run(
                &st,
                QueuedRun {
                    input: format!("补{i}"),
                    session_id: format!("ses_q{i}"),
                    queued_at: 0,
                },
            )
            .unwrap();
        }
        let resp = start_run(
            State(st.clone()),
            Json(RunBody {
                input: "溢出的那条".into(),
                project: Some("main".into()),
                title: Some("溢出".into()),
                queue: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        drop(held);
    }

    #[tokio::test]
    async fn stale_facts_are_suggestions_not_deletions() {
        let st = state_with_store(Box::new(harness::store::MemStore::new()));
        let now = harness::bus::now_ms();
        let long_ago = now - 40 * 86_400_000;
        st.bus
            .with_store(|s| {
                s.put_fact("old", "env", "四十天前记的、从没进过提示词", false, None, long_ago)?;
                s.put_fact("fresh", "env", "今天刚记的", false, None, now)?;
                s.put_fact("pinned", "env", "很久以前但人置顶了", true, None, long_ago)
            })
            .unwrap();

        let resp = stale_facts(State(st.clone())).await.into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let ids: Vec<&str> = v["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["old"], "只报老且没被用过的：{v}");
        // 只是建议：一条都不许被删或归档
        let rows = st.bus.with_store(|s| s.list_facts(10)).unwrap();
        assert_eq!(rows.len(), 3);
    }

    #[test]
    fn ping_gets_a_pong() {
        let st = state();
        assert_eq!(
            handle_client_message("ping", &st).unwrap(),
            r#"{"type":"pong"}"#
        );
    }

    #[test]
    fn forged_approval_is_answered_with_ok_false() {
        // 前端不能凭空批准一张不存在的单，但也不能被静默吞掉 ——
        // 静默吞掉会让 UI 以为点成功了，人就会一直等下去
        let st = state();
        let out = handle_client_message(
            r#"{"type":"approval","approvalId":"apv_forged","decision":"approved"}"#,
            &st,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["ok"], false);
    }

    #[test]
    fn unknown_decision_word_means_denied() {
        let st = state();
        let out = handle_client_message(
            r#"{"type":"approval","approvalId":"apv_1","decision":"approve!!"}"#,
            &st,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["decision"], "denied");
    }

    #[test]
    fn garbage_message_is_ignored_not_panicking() {
        let st = state();
        assert!(handle_client_message("{not json", &st).is_none());
        assert!(handle_client_message(r#"{"type":"whatever"}"#, &st).is_none());
    }

    #[test]
    fn role_keywords_recommend_the_tools_that_role_actually_needs() {
        let files = recommend_tools("在工作区里读文件、写文件、整理目录", "文件助手");
        assert!(files.contains(&"fs.read"));
        assert!(files.contains(&"fs.write"));
        assert!(files.contains(&"fs.edit"));

        let runner = recommend_tools("跑构建和测试，命令失败要把原始输出带回来", "执行助手");
        assert!(runner.contains(&"shell.exec"));
        assert!(runner.contains(&"fs.read"));

        let browser = recommend_tools("上网搜索并把正文抓回来，结论必须带来源", "浏览器助手");
        assert!(browser.contains(&"web.search"));
        assert!(browser.contains(&"http.get"));
        assert!(browser.contains(&"browser.act"));
        assert!(!browser.contains(&"fs.write"));

        // 岗位说明什么都没写时，给最小可用的读权限，而不是塞一整套
        assert_eq!(recommend_tools("", "新助手"), vec!["fs.read"]);
    }

    #[test]
    fn tree_walk_lists_files_but_never_enters_the_reserved_dir() {
        let dir = std::env::temp_dir().join(format!("tb-tree-{}", uuid::Uuid::now_v7().simple()));
        std::fs::create_dir_all(dir.join("notes")).unwrap();
        std::fs::create_dir_all(dir.join(".harness").join("snapshots")).unwrap();
        std::fs::write(dir.join("notes").join("a.md"), "hi").unwrap();
        std::fs::write(dir.join(".harness").join("secret.txt"), "no").unwrap();
        let ws = harness::tools::Workspace::open(&dir).unwrap();
        let mut entries = Vec::new();
        let mut truncated = false;
        walk_tree(&ws, "", 0, &mut entries, &mut truncated);
        let paths: Vec<&str> = entries.iter().filter_map(|e| e["path"].as_str()).collect();
        assert!(paths.contains(&"notes"));
        assert!(paths.contains(&"notes/a.md"));
        // 保留目录整个不可见，而不是"列出来但点不开"
        assert!(!paths.iter().any(|p| p.starts_with(".harness")));
        assert!(!truncated);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/* ================================================================== *
 * 设置面板（data/settings.json）
 * ================================================================== */

/// 设置面板的落点。优先级：命令行 env > settings.json > 内置默认。
///
/// 两套读取路径共用同一套规则：
///  - 启动时 `apply_settings()` 把文件值注入 env（下游 std::env::var 一处不改）
///  - 保存时 `effective_llm_config()` 重新算一遍并**热切换**客户端（不重启进程）
const SETTINGS_PATH: &str = "data/settings.json";

/// (json 键, 对应 env)。加新设置项 = 这里加一行 + 前端表单加一格。
///
/// 曾经有一项 `engine`（真模型 / 演示）。它被删掉了：界面里给用户一个
/// "用演示"的开关，等于在正式工具里留了一条"假装在干活"的路。
/// 演示现在只能靠 `HARNESS_ENGINE=mock` 显式开启，测试脚本自己会设。
const SETTINGS_MAP: &[(&str, &str)] = &[
    ("provider", "HARNESS_LLM_PROVIDER"),
    ("protocol", "HARNESS_LLM_PROTOCOL"),
    ("base_url", "HARNESS_LLM_BASE_URL"),
    ("model", "HARNESS_LLM_MODEL"),
    ("api_key", "HARNESS_LLM_API_KEY"),
    ("temperature", "HARNESS_LLM_TEMPERATURE"),
    ("timeout_secs", "HARNESS_LLM_TIMEOUT_SECS"),
    ("price_in", "HARNESS_LLM_PRICE_IN"),
    ("price_out", "HARNESS_LLM_PRICE_OUT"),
    ("approval", "HARNESS_APPROVAL"),
    ("clarify", "HARNESS_CLARIFY"),
    ("auto_memory", "HARNESS_AUTO_MEMORY"),
    // Obsidian 只读投影的落点。空 = 不导出（默认）；配了才会在跑完后写
    // `<vault>/TokenBuddy/记忆/MEMORY.md`。写的是给人看的视图，不是真相源。
    ("vault_dir", "HARNESS_VAULT_DIR"),
    // 自动归档阈值（天）。不填 = 默认 15 天；填 0 = 关掉这个行为。
    // 归档文件在 vault 里，还原只清戳不删文件。
    ("auto_archive_days", "HARNESS_AUTO_ARCHIVE_DAYS"),
    // 技能池自动整理周期（天）。不填 = 默认 7 天；填 0 = 关。
    // 只处理技能：合并同正文重复、归档长期没被用过的草稿，不碰事实与偏好。
    ("auto_tidy_days", "HARNESS_AUTO_TIDY_DAYS"),
    // 有免费额度的搜索 API。provider 为空 = 继续用内置免 Key 后端；
    // 选了 serper/tavily/brave 但没填 key，web.search 会直接告诉用户缺 Key。
    ("search_provider", "HARNESS_SEARCH_PROVIDER"),
    ("search_api_key", "HARNESS_SEARCH_API_KEY"),
    // 记忆召回：注入条数（1–20）与最低分（0–1；0 = 只走相对下限）。
    ("memory_recall_limit", "HARNESS_MEMORY_RECALL_LIMIT"),
    ("memory_recall_threshold", "HARNESS_MEMORY_RECALL_THRESHOLD"),
    // 工具调用单独选配的模型档位 id（空 = 跟主模型共用）。预审 / 意图验收走这套。
    ("tool_model_profile", "HARNESS_TOOL_MODEL_PROFILE"),
];

/// 用户存过的几套模型配置。它们**不**映射环境变量：env 永远优先，
/// 档位只是"界面里留过的配置"，点切换时才把那一套写回顶层设置。
const MODEL_PROFILES_KEY: &str = "model_profiles";
const ACTIVE_PROFILE_KEY: &str = "active_profile";
/// 档位里跟着走的字段。和 SETTINGS_MAP 的模型段保持一致。
const PROFILE_FIELDS: &[&str] = &[
    "provider",
    "protocol",
    "base_url",
    "model",
    "api_key",
    "temperature",
    "timeout_secs",
    "price_in",
    "price_out",
];

fn json_text(v: Option<&serde_json::Value>) -> String {
    match v {
        Some(serde_json::Value::String(s)) => s.trim().to_string(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn profile_identity(p: &serde_json::Map<String, serde_json::Value>) -> String {
    let mut seed = String::new();
    // 密钥不参与身份：同一套端点换 key 不算新模型，否则重试一次就多一条。
    for k in ["provider", "protocol", "base_url", "model"] {
        seed.push_str(&json_text(p.get(k)));
        seed.push('|');
    }
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    seed.hash(&mut h);
    format!("p_{:016x}", h.finish())
}

fn profile_fallback_enabled(p: &serde_json::Map<String, serde_json::Value>) -> bool {
    match p.get("fallback_enabled") {
        Some(serde_json::Value::Bool(v)) => *v,
        Some(serde_json::Value::String(s)) => matches!(s.as_str(), "1" | "true" | "on"),
        _ => true,
    }
}

fn profile_label(p: &serde_json::Map<String, serde_json::Value>) -> String {
    let model = json_text(p.get("model"));
    let base = json_text(p.get("base_url"));
    let host = base
        .split("://")
        .nth(1)
        .unwrap_or(&base)
        .split('/')
        .next()
        .unwrap_or("");
    match (model.is_empty(), host.is_empty()) {
        (false, false) => format!("{model} @ {host}"),
        (false, true) => model,
        (true, false) => host.to_string(),
        (true, true) => "未命名配置".into(),
    }
}

fn profile_from_settings(m: &serde_json::Map<String, serde_json::Value>) -> Option<serde_json::Value> {
    if json_text(m.get("base_url")).is_empty() || json_text(m.get("model")).is_empty() {
        return None;
    }
    let mut p = serde_json::Map::new();
    for k in PROFILE_FIELDS {
        if let Some(v) = m.get(*k) {
            p.insert((*k).to_string(), v.clone());
        }
    }
    let id = profile_identity(&p);
    // 同一身份重新保存时，保留它是否参与故障旁路的显式标记；否则换一次模型名会把开关冲掉。
    if let Some(old) = profiles_in(m)
        .into_iter()
        .find(|item| json_text(item.get("id")) == id)
        .and_then(|item| item.as_object().cloned())
    {
        if let Some(v) = old.get("fallback_enabled") {
            p.insert("fallback_enabled".into(), v.clone());
        }
    }
    p.insert("id".into(), json!(id));
    p.insert("label".into(), json!(profile_label(&p)));
    Some(serde_json::Value::Object(p))
}

fn profiles_in(m: &serde_json::Map<String, serde_json::Value>) -> Vec<serde_json::Value> {
    match m.get(MODEL_PROFILES_KEY) {
        Some(serde_json::Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

/// 把当前顶层模型配置 upsert 进档位表，并把 active 指向它。
fn upsert_profile(m: &mut serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let profile = profile_from_settings(m)?;
    let id = json_text(profile.get("id"));
    let mut list = profiles_in(m);
    let mut replaced = false;
    for item in &mut list {
        if let Some(o) = item.as_object_mut() {
            if json_text(o.get("id")) == id {
                *o = profile.as_object().cloned().unwrap_or_default();
                replaced = true;
                break;
            }
        }
    }
    if !replaced {
        list.push(profile);
    }
    m.insert(MODEL_PROFILES_KEY.into(), json!(list));
    m.insert(ACTIVE_PROFILE_KEY.into(), json!(id));
    Some(id)
}

/// 统一落盘：档位切换和普通设置保存走同一条路，别让两处写出不同形状。
fn persist_settings_file(m: &serde_json::Map<String, serde_json::Value>) -> Result<(), (StatusCode, String)> {
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(m.clone()))
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if let Some(dir) = std::path::Path::new(SETTINGS_PATH).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(SETTINGS_PATH, &text).map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("写 {SETTINGS_PATH} 失败：{e}"),
        )
    })?;
    let provider = m.get("search_provider").and_then(|v| v.as_str()).unwrap_or("");
    let key = m.get("search_api_key").and_then(|v| v.as_str()).unwrap_or("");
    harness::tools::search::set_api_config(provider, key);
    Ok(())
}

/// 写盘之后把新配置热切换进去。返回是否真的换了模型（没换就不必重探窗口）。
fn apply_config_hot(st: &AppState, _m: &serde_json::Map<String, serde_json::Value>) -> bool {
    let mut applied = false;
    if let Some(client) = st.llm.as_ref() {
        let cur = client.config();
        let next = effective_llm_config();
        let changed = cur.describe() != next.describe()
            || cur.protocol != next.protocol
            || cur.api_key != next.api_key;
        client.set_config(next.clone());
        client.set_fallbacks(fallback_configs());
        applied = changed;
        if changed {
            tracing::info!("模型配置已热切换 → {}", next.describe());
            let c = client.clone();
            tokio::spawn(async move {
                let w = c.detect_window().await;
                tracing::info!("热切换后上下文窗口 {} token（{}）", w.tokens, w.source);
            });
            // 换了端点就得重问"这个模型会不会发工具调用"：上一份结论对新端点
            // 既可能过于乐观（gemma3 静默失败）也可能过于悲观（把正常模型判死）。
            // 先把旧结论**清掉**再探：清空期间健康检查看到的是 null（不知道），
            // 这比拿上一个端点的"不支持"去吓人要诚实得多。
            if let Ok(mut g) = st.tools_support.lock() {
                *g = None;
            }
            refresh_tool_support(st);
        }
    }
    applied
}

/// 后台探一次"端点会不会真的发工具调用"，把结论缓存进 `tools_support`。
///
/// 只缓存 + 打日志，**不做裁决**：探不到就当能用，探到不支持也只是把话说清楚，
/// 绝不去偷偷把工具摘掉 —— 真摘了，模型偶尔能发对一次的机会也没了。
fn refresh_tool_support(st: &AppState) {
    let Some(client) = st.llm.clone() else {
        return;
    };
    let slot = st.tools_support.clone();
    tokio::spawn(async move {
        let ts = client.detect_tool_support().await;
        if ts.known_unsupported() {
            tracing::warn!(
                "这个模型不会发工具调用：{}\n  → 只能聊天；要读写文件、跑命令的任务会在执行阶段被全部打回",
                ts.source
            );
        } else {
            tracing::info!("工具调用支持：{}", ts.source);
        }
        if let Ok(mut g) = slot.lock() {
            *g = Some(ts);
        }
    });
}

/// 启动时**本来就设了**的 env 名。之后保存设置时，这些键不许被面板覆盖 ——
/// 否则命令行说"用这个端点"、界面一保存就把它改了，排查时人会以为见鬼了。
static ENV_OWNED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

fn env_owned(env: &str) -> bool {
    ENV_OWNED
        .get()
        .map(|v| v.iter().any(|e| e == env))
        .unwrap_or(false)
}

/// 老版本只有一套配置。首次升级到多档位时，把当前这套自动收进档位表，
/// 让底栏模型下拉一上来就有东西，而不是逼用户先去设置里改一次才会留档。
fn ensure_profiles_at_startup() {
    let Ok(text) = std::fs::read_to_string(SETTINGS_PATH) else {
        return;
    };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return;
    };
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    if !profiles_in(obj).is_empty() || profile_from_settings(obj).is_none() {
        return;
    }
    upsert_profile(obj);
    if let Ok(out) = serde_json::to_string_pretty(&value) {
        let _ = std::fs::write(SETTINGS_PATH, out);
    }
}

fn apply_settings() {
    ensure_profiles_at_startup();
    let v = read_settings_json();
    let mut owned: Vec<String> = Vec::new();
    for (key, env) in SETTINGS_MAP {
        // env 已显式设置的优先 —— 命令行说了的比面板存的算
        if std::env::var(env).is_ok() {
            owned.push(env.to_string());
            continue;
        }
        let Some(s) = json_scalar(&v, key) else {
            continue;
        };
        // 此时还在 async 块最开头、没有任何并发任务在读 env，单线程语义成立。
        // set_var 在 2024 edition 后标 unsafe，这里的安全性由上面的调用时机保证。
        unsafe { std::env::set_var(env, s) };
    }
    let _ = ENV_OWNED.set(owned);
}

/// 保存设置 / 切换档位后，把文件里的配置同步进当前进程 env。
///
/// 启动时 env 占位的那几项会压住面板选择；不同步的话，界面看着切到了云端，
/// 进程里生效的还是旧端点，热切换和重启都不生效。
fn sync_env_from_settings(m: &serde_json::Map<String, serde_json::Value>) {
    for (key, env) in SETTINGS_MAP {
        let s = match m.get(*key) {
            Some(serde_json::Value::String(s)) => s.trim().to_string(),
            Some(n) => n.to_string(),
            None => String::new(),
        };
        unsafe {
            if s.is_empty() {
                std::env::remove_var(env);
            } else {
                std::env::set_var(env, s);
            }
        }
    }
}

/// 读 settings.json。文件不存在 / 坏了都当空对象 —— 设置坏掉不该拦住启动。
fn read_settings_json() -> serde_json::Value {
    let Ok(text) = std::fs::read_to_string(SETTINGS_PATH) else {
        return serde_json::json!({});
    };
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(v @ serde_json::Value::Object(_)) => v,
        Ok(_) => serde_json::json!({}),
        Err(_) => {
            tracing::warn!("settings.json 解析失败，按空设置处理（{SETTINGS_PATH}）");
            serde_json::json!({})
        }
    }
}

/// 允许只读访问的外部目录。显式配置优先；一项都没配时用 WorkBuddy 的
/// skills 目录兜底 —— 用户给本机绝对路径，十有八九就是让我们读技能文档。
fn configured_external_read_roots() -> Vec<std::path::PathBuf> {
    let j = read_settings_json();
    let configured: Vec<std::path::PathBuf> = j
        .get("external_read_roots")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    if !configured.is_empty() {
        return configured;
    }
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    if home.is_empty() {
        return Vec::new();
    }
    let skills = std::path::Path::new(&home).join(".workbuddy").join("skills");
    if skills.is_dir() {
        vec![skills]
    } else {
        Vec::new()
    }
}

/// 从 json 里取一个标量并转成字符串（数字也算）。空串按"没设"处理。
fn json_scalar(v: &serde_json::Value, key: &str) -> Option<String> {
    let s = match v.get(key)? {
        serde_json::Value::String(s) => s.trim().to_string(),
        n @ serde_json::Value::Number(_) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        _ => return None,
    };
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// 某个键的**有效值**：命令行显式给的 env > settings.json > None。
fn effective(key: &str, env: &str) -> Option<String> {
    if env_owned(env) {
        return std::env::var(env).ok().filter(|s| !s.trim().is_empty());
    }
    json_scalar(&read_settings_json(), key)
}

fn profile_to_config(
    o: &serde_json::Map<String, serde_json::Value>,
) -> Option<LlmConfig> {
    let base_url = json_text(o.get("base_url"));
    let model = json_text(o.get("model"));
    if base_url.is_empty() || model.is_empty() {
        return None;
    }
    let mut cfg = LlmConfig::local(model);
    cfg.base_url = base_url.trim_end_matches('/').to_string();
    if !json_text(o.get("protocol")).is_empty() {
        cfg.protocol = harness::core::llm::Protocol::parse(&json_text(o.get("protocol")));
    }
    if let Some(k) = o.get("api_key").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        cfg.api_key = Some(k.to_string());
    }
    if let Some(t) = json_text(o.get("temperature")).parse::<f64>().ok() {
        cfg.temperature = t.clamp(0.0, 2.0) as f32;
    }
    if let Some(t) = json_text(o.get("timeout_secs")).parse::<f64>().ok() {
        // 备用路不该为单条坏 profile 等满 300 秒：最多给 45 秒，快速落到下一条。
        cfg.timeout = std::time::Duration::from_secs(t.max(5.0).min(45.0) as u64);
    }
    if let Some(p) = json_text(o.get("price_in")).parse::<f64>().ok() {
        cfg.price_in_per_mtok = p;
    }
    if let Some(p) = json_text(o.get("price_out")).parse::<f64>().ok() {
        cfg.price_out_per_mtok = p;
    }
    Some(cfg)
}

/// 健康检查 / 设置面板用的备用链快照：只展示不含密钥的摘要和最近旁路状态。
fn fallback_chain_json(client: &LlmClient, current: &LlmConfig) -> Vec<serde_json::Value> {
    fallback_configs()
        .into_iter()
        .filter(|cfg| cfg.identity() != current.identity())
        .map(|cfg| {
            let status = client.fallback_status(&cfg.identity());
            json!({
                "label": cfg.describe(),
                "model": cfg.model,
                "baseUrl": cfg.base_url,
                "protocol": cfg.protocol.as_str(),
                "lastAttemptAt": status.as_ref().and_then(|s| s.last_attempt_at),
                "lastOk": status.as_ref().and_then(|s| s.last_ok),
                "lastError": status.as_ref().and_then(|s| s.last_error.clone()),
                "attempts": status.as_ref().map(|s| s.attempts).unwrap_or(0),
                "successes": status.as_ref().map(|s| s.successes).unwrap_or(0),
            })
        })
        .collect()
}

/// 从已保存 profile 列表生成旁路配置；当前主配置在客户端里自动排除。
fn fallback_configs() -> Vec<LlmConfig> {
    let j = read_settings_json();
    let m = j.as_object().cloned().unwrap_or_default();
    let mut seen_endpoint = std::collections::HashSet::new();
    let mut out = Vec::new();
    for p in profiles_in(&m) {
        let Some(o) = p.as_object() else { continue };
        if !profile_fallback_enabled(o) {
            continue;
        }
        let Some(cfg) = profile_to_config(o) else { continue };
        let endpoint_key = format!("{}|{}", cfg.base_url, cfg.protocol.as_str());
        if seen_endpoint.insert(endpoint_key) {
            out.push(cfg);
        }
    }
    out.truncate(3);
    out
}

/// 由「env > settings.json > 默认」算出一份完整配置。
///
/// 为什么不在保存时把新值写进 env 再 `from_env()`：`set_var` 在多线程服务里
/// 不安全（读 env 的组件随时可能在别的线程），而这里只需要给一个客户端换配置。
fn effective_llm_config() -> LlmConfig {
    let num = |key: &str, env: &str| -> Option<f64> {
        effective(key, env).and_then(|s| s.trim().parse::<f64>().ok())
    };
    let mut cfg = LlmConfig::local(harness::core::llm::DEFAULT_MODEL);
    if let Some(u) = effective("base_url", "HARNESS_LLM_BASE_URL") {
        cfg.base_url = u.trim_end_matches('/').to_string();
    }
    if let Some(m) = effective("model", "HARNESS_LLM_MODEL") {
        cfg.model = m;
    }
    if let Some(p) = effective("protocol", "HARNESS_LLM_PROTOCOL") {
        cfg.protocol = harness::core::llm::Protocol::parse(&p);
    }
    cfg.api_key = effective("api_key", "HARNESS_LLM_API_KEY");
    if let Some(t) = num("temperature", "HARNESS_LLM_TEMPERATURE") {
        cfg.temperature = t as f32;
    }
    if let Some(t) = num("timeout_secs", "HARNESS_LLM_TIMEOUT_SECS") {
        cfg.timeout = std::time::Duration::from_secs(t.max(5.0) as u64);
    }
    // 上下文窗口不放在设置面板里 —— 它由 `LlmClient::detect_window()` 直接问端点
    // （LM Studio 的 /api/v0/models、ollama 的 /api/show 都会报）。这里只留一个
    // 逃生口：万一某个实现两处都不报，可以用环境变量钉死。
    if let Some(w) = std::env::var("HARNESS_LLM_CONTEXT_WINDOW")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|w| *w >= 1024.0)
    {
        cfg.context_window = w as u32;
    }
    cfg.price_in_per_mtok = num("price_in", "HARNESS_LLM_PRICE_IN").unwrap_or(0.0);
    cfg.price_out_per_mtok = num("price_out", "HARNESS_LLM_PRICE_OUT").unwrap_or(0.0);
    cfg
}

/// 从端点猜一个接入方名字。只用于「没存过 provider 时把下拉框定位到对的那一项」——
/// 猜错只是下拉框选了别的项，不影响实际连接。
fn guess_provider(base_url: &str, protocol: &str) -> &'static str {
    let u = base_url.to_ascii_lowercase();
    if protocol == "anthropic" || u.contains("anthropic") {
        "anthropic"
    } else if u.contains(":1234") {
        "lmstudio"
    } else if u.contains(":11434") {
        "ollama"
    } else if u.contains(":47831") {
        "strata"
    } else if u.contains(":8080") || u.contains(":9931") {
        // llama-server 默认 8080；LM Studio 里的 llama.cpp router 常用 9931
        "llamacpp"
    } else if u.contains("api.openai.com") {
        "openai"
    } else if u.contains("deepseek") {
        "deepseek"
    } else {
        "custom"
    }
}

/// GET /api/settings —— **生效值**（不是文件原文）。
///
/// 返回生效值的理由：文件里没有的项，界面应该显示"现在真的在用哪条地址"，
/// 而不是一个空框等着人把默认值手打一遍。空框还会让人以为默认值是空的。
async fn get_settings() -> impl IntoResponse {
    let cfg = effective_llm_config();
    let j = read_settings_json();
    let protocol = cfg.protocol.as_str().to_string();
    let provider = json_scalar(&j, "provider")
        .unwrap_or_else(|| guess_provider(&cfg.base_url, &protocol).to_string());

    let mut out = serde_json::Map::new();
    out.insert("provider".into(), json!(provider));
    out.insert("protocol".into(), json!(protocol));
    out.insert("base_url".into(), json!(cfg.base_url));
    out.insert("model".into(), json!(cfg.model));
    out.insert(
        "api_key".into(),
        json!(cfg.api_key.clone().unwrap_or_default()),
    );
    // f32 转成 JSON 会带出 0.20000000298023224 这种尾数，界面上直接显示出来
    // 就像一个没做完的软件。两位小数够了。
    out.insert(
        "temperature".into(),
        json!((f64::from(cfg.temperature) * 100.0).round() / 100.0),
    );
    out.insert("timeout_secs".into(), json!(cfg.timeout.as_secs()));
    // 不输出 `context_window`：它不是设置项，是程序问端点要来的
    // （见 GET /api/model/health 的 `contextWindow`）。摆一个输入框在这儿，
    // 就是在让用户去 LM Studio 菜单里抄一个机器本来就能读到的数字。
    out.insert("price_in".into(), json!(cfg.price_in_per_mtok));
    out.insert("price_out".into(), json!(cfg.price_out_per_mtok));
    out.insert(
        "approval".into(),
        json!(effective("approval", "HARNESS_APPROVAL").unwrap_or_else(|| "ui".into())),
    );
    out.insert(
        "clarify".into(),
        json!(effective("clarify", "HARNESS_CLARIFY").unwrap_or_else(|| "ui".into())),
    );
    out.insert(
        "auto_memory".into(),
        json!(effective("auto_memory", "HARNESS_AUTO_MEMORY").unwrap_or_else(|| "1".into())),
    );
    out.insert(
        "vault_dir".into(),
        json!(effective("vault_dir", "HARNESS_VAULT_DIR").unwrap_or_default()),
    );
    // 面板上显示的就是"跑不跑自动归档"的真实值：0 = 关，空 = 用默认 15 天。
    out.insert(
        "auto_archive_days".into(),
        json!(effective("auto_archive_days", "HARNESS_AUTO_ARCHIVE_DAYS")
            .unwrap_or_else(|| "15".into())),
    );
    out.insert(
        "auto_tidy_days".into(),
        json!(effective("auto_tidy_days", "HARNESS_AUTO_TIDY_DAYS").unwrap_or_else(|| "7".into())),
    );
    out.insert(
        "search_provider".into(),
        json!(json_scalar(&j, "search_provider").unwrap_or_default()),
    );
    out.insert(
        "search_api_key".into(),
        json!(json_scalar(&j, "search_api_key").unwrap_or_default()),
    );
    out.insert(
        "memory_recall_limit".into(),
        json!(effective("memory_recall_limit", "HARNESS_MEMORY_RECALL_LIMIT")
            .unwrap_or_else(|| harness::core::lessons::INJECT_LIMIT.to_string())),
    );
    out.insert(
        "memory_recall_threshold".into(),
        json!(effective("memory_recall_threshold", "HARNESS_MEMORY_RECALL_THRESHOLD")
            .unwrap_or_else(|| "0".into())),
    );
    out.insert(
        "tool_model_profile".into(),
        json!(json_scalar(&j, "tool_model_profile").unwrap_or_default()),
    );
    // 外部只读白名单。界面按"每行一个目录"展示，所以给数组而不是拼好的字符串。
    out.insert(
        "external_read_roots".into(),
        json!(configured_external_read_roots()),
    );
    // 开发进度要扫的根目录。未配置时返回空数组，不替用户猜任何本机目录；
    // 这里回的是**生效值**，免得界面上留个空框让人以为是没配。
    let dev_roots: Vec<String> = j
        .get("dev_roots")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    out.insert("dev_roots".into(), json!(dev_roots));
    // 界面要列出"存过的全部模型"，不能只给当前端点报回来的那几个。
    out.insert(MODEL_PROFILES_KEY.into(), json!(profiles_in(
        &j.as_object().cloned().unwrap_or_default()
    )));
    out.insert(
        ACTIVE_PROFILE_KEY.into(),
        j.get(ACTIVE_PROFILE_KEY).cloned().unwrap_or(json!(null)),
    );
    Json(serde_json::Value::Object(out))
}

/// POST /api/settings —— 白名单校验后落盘，**并且立刻热切换模型客户端**。
///
/// 自动保存能成立的前提就是这一句：写完文件马上 `set_config`。
/// 存了却要重启才生效，那不叫自动保存，叫"自动填表"。
async fn save_settings(
    State(st): State<AppState>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let restart = body
        .get("restart")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let Some(obj) = body.as_object() else {
        return Err((StatusCode::BAD_REQUEST, "body 必须是 JSON 对象".into()));
    };

    // 白名单 + 枚举合法性：拼错/乱填的键直接丢，不进文件
    let enum_ok = |key: &str, v: &serde_json::Value| match key {
        "protocol" => matches!(v.as_str(), Some("openai") | Some("anthropic") | Some("gemini")),
        "provider" => matches!(
            v.as_str(),
            Some("lmstudio")
                | Some("llamacpp")
                | Some("ollama")
                | Some("strata")
                | Some("openai")
                | Some("deepseek")
                | Some("moonshot")
                | Some("anthropic")
                | Some("gemini")
                | Some("custom")
        ),
        "approval" => matches!(v.as_str(), Some("ui") | Some("auto") | Some("steward")),
        "clarify" => matches!(v.as_str(), Some("ui") | Some("off")),
        "auto_memory" => matches!(v.as_str(), Some("1") | Some("0")),
        "search_provider" => matches!(
            v.as_str(),
            Some("") | Some("serper") | Some("tavily") | Some("brave")
        ),
        _ => true,
    };
    // 合并写，而不是整文件覆盖：底栏只想改模型/授权时，不能把 vault_dir、
    // 自动归档天数这些没出现在请求体里的设置顺手抹掉。
    let mut merged = read_settings_json()
        .as_object()
        .cloned()
        .unwrap_or_default();
    // 只要动了模型相关的任一格，就把这份配置收进档位表 —— 用户不必点"保存模型"。
    let touches_model = PROFILE_FIELDS.iter().any(|k| obj.contains_key(*k));
    let mut n_saved = 0usize;
    for (key, _) in SETTINGS_MAP {
        if let Some(v) = obj.get(*key) {
            if !enum_ok(key, v) {
                return Err((StatusCode::BAD_REQUEST, format!("{key} 的值不合法：{v}")));
            }
            // 空串 = 清掉这项设置（回退到内置默认）
            let empty = match v {
                serde_json::Value::String(s) => s.trim().is_empty(),
                _ => false,
            };
            if empty {
                merged.remove(*key);
            } else {
                merged.insert(key.to_string(), v.clone());
            }
            n_saved += 1;
        }
    }

    // 外部只读目录是数组字段，不进标量白名单；空数组 = 回退默认 skills 目录。
    if let Some(v) = obj.get("external_read_roots") {
        let rows: Vec<String> = match v {
            serde_json::Value::Array(a) => a
                .iter()
                .filter_map(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            // 兼容手写的多行文本框值
            serde_json::Value::String(s) => s
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            _ => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "external_read_roots 必须是目录路径数组".into(),
                ))
            }
        };
        merged.insert("external_read_roots".into(), json!(rows));
    }

    // 开发项目根目录：同样是数组字段。空 = 回退内置默认。
    if let Some(v) = obj.get("dev_roots") {
        let rows: Vec<String> = match v {
            serde_json::Value::Array(a) => a
                .iter()
                .filter_map(|x| x.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            serde_json::Value::String(s) => s
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            _ => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "dev_roots 必须是目录路径数组".into(),
                ))
            }
        };
        if rows.is_empty() {
            merged.remove("dev_roots");
        } else {
            merged.insert("dev_roots".into(), json!(rows));
        }
    }

    let profile_id = if touches_model {
        upsert_profile(&mut merged)
    } else {
        None
    };

    persist_settings_file(&merged)?;
    sync_env_from_settings(&merged);
    // 热切换：下一次请求就走新配置，不需要重启。
    let applied = apply_config_hot(&st, &merged);
    // 审批档位同属"下一次就生效"的那一类：改的是共享单元格，然后按新档位
    // 重装一遍团队（拆解器的托管提示、返工预算都在装配时定）。
    if let Some(v) = obj.get("approval").and_then(|v| v.as_str()) {
        if let Ok(mut m) = st.mode.lock() {
            *m = v.to_string();
        }
        st.rebuild_team(&st.team.snapshot());
        tracing::info!("审批档位已热切换 → {v}");
    }
    // 只读白名单同样即时生效；运行时"允许此目录"加的项会被设置覆盖，
    // 这是对的：用户的显式配置比一次临时授权算数。
    if let Some(ws) = &st.ws {
        ws.set_external_roots(configured_external_read_roots());
    }
    tracing::info!("设置已保存 → {SETTINGS_PATH}（{n_saved} 项）");

    if restart {
        spawn_restart();
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "restart": restart,
        "applied": applied,
        "saved": n_saved,
        "profile": profile_id,
    })))
}

/// 存过的全部模型配置。底栏下拉要列这个，不能只列当前端点报回来的那几个 ——
/// 否则换一次自定义 API，之前用过的模型就从界面上消失了。
async fn model_profiles(State(_st): State<AppState>) -> impl IntoResponse {
    let j = read_settings_json();
    let m = j.as_object().cloned().unwrap_or_default();
    Json(json!({
        "profiles": profiles_in(&m),
        "active": m.get(ACTIVE_PROFILE_KEY).cloned().unwrap_or(json!(null)),
    }))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum ProfileAction {
    /// 把某一套配置整体写回顶层并热切换。
    Activate { id: String },
    /// 只删档位，不动当前正在用的配置。
    Remove { id: String },
    /// 标记这套配置是否参与主端点故障后的备用旁路。
    SetFallback { id: String, enabled: bool },
    /// 调整配置在备用旁路列表里的先后顺序。
    Move { id: String, direction: String },
}

/// POST /api/model/profiles —— 切换 / 删除存过的模型配置。
async fn mutate_model_profiles(
    State(st): State<AppState>,
    Json(body): Json<ProfileAction>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let mut merged = read_settings_json().as_object().cloned().unwrap_or_default();
    match body {
        ProfileAction::Activate { id } => {
            let list = profiles_in(&merged);
            let Some(p) = list.iter().find(|p| json_text(p.get("id")) == id) else {
                return Err((StatusCode::NOT_FOUND, format!("没有这条模型配置：{id}")));
            };
            let Some(o) = p.as_object() else {
                return Err((StatusCode::BAD_REQUEST, "模型配置格式不对".into()));
            };
            for k in PROFILE_FIELDS {
                if let Some(v) = o.get(*k) {
                    merged.insert((*k).to_string(), v.clone());
                }
            }
            merged.insert(ACTIVE_PROFILE_KEY.into(), json!(id));
        }
        ProfileAction::SetFallback { id, enabled } => {
            let mut list = profiles_in(&merged);
            let mut found = false;
            for item in &mut list {
                if let Some(o) = item.as_object_mut() {
                    if json_text(o.get("id")) == id {
                        o.insert("fallback_enabled".into(), json!(enabled));
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                return Err((StatusCode::NOT_FOUND, format!("没有这条模型配置：{id}")));
            }
            merged.insert(MODEL_PROFILES_KEY.into(), json!(list));
        }
        ProfileAction::Move { id, direction } => {
            let mut list = profiles_in(&merged);
            let idx = list.iter().position(|p| json_text(p.get("id")) == id);
            let Some(idx) = idx else {
                return Err((StatusCode::NOT_FOUND, format!("没有这条模型配置：{id}")));
            };
            let swap = match direction.as_str() {
                "up" if idx > 0 => Some(idx - 1),
                "down" if idx + 1 < list.len() => Some(idx + 1),
                "up" | "down" => None,
                other => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        format!("备用方向只能是 up 或 down：{other}"),
                    ));
                }
            };
            let Some(swap) = swap else {
                return Err((StatusCode::CONFLICT, "已经是列表最前 / 最后".into()));
            };
            list.swap(idx, swap);
            merged.insert(MODEL_PROFILES_KEY.into(), json!(list));
        }
        ProfileAction::Remove { id } => {
            let mut list = profiles_in(&merged);
            list.retain(|p| json_text(p.get("id")) != id);
            merged.insert(MODEL_PROFILES_KEY.into(), json!(list));
            if json_text(merged.get(ACTIVE_PROFILE_KEY)) == id {
                merged.remove(ACTIVE_PROFILE_KEY);
            }
        }
    }
    persist_settings_file(&merged)?;
    sync_env_from_settings(&merged);
    let applied = apply_config_hot(&st, &merged);
    Ok(Json(json!({
        "ok": true,
        "applied": applied,
        "profiles": profiles_in(&merged),
        "active": merged.get(ACTIVE_PROFILE_KEY).cloned().unwrap_or(json!(null)),
    })))
}

/// 保存并重启：先起新进程（独立窗口），延迟一点再退旧的 ——
/// 给 axum 响应留出发回浏览器/界面的时间。桌面壳的窗口随进程生灭，
/// 所以用户体验就是"窗口闪一下，回来就是新设置"。
fn spawn_restart() {
    if let Ok(exe) = std::env::current_exe() {
        // TOKENBUDDY_RESPAWN 是给新进程看的：它是"重启拉起来的"，所以
        // 单实例锁抢不到时必须等旧进程退场，而不是像普通双开那样把旧窗口
        // 拉前台然后自己退出 —— 否则用户点完「保存并重启」，程序直接消失。
        let mut cmd = std::process::Command::new(&exe);
        // 子进程默认继承父进程 env：旧调试会话塞进来的 HARNESS_LLM_* 会一路
        // 带下去，把 settings.json 里的活动档位压死。重启先清掉这套配置 env，
        // 让新进程按文件重新装配。
        for (_, env) in SETTINGS_MAP {
            cmd.env_remove(env);
        }
        cmd.env("TOKENBUDDY_RESPAWN", "1");
        match cmd.spawn() {
            Ok(child) => tracing::info!("重启中：新进程 pid={}", child.id()),
            Err(e) => tracing::error!("拉起新进程失败（{e}）—— 设置已保存，请手动重开"),
        }
    }
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(300));
        std::process::exit(0);
    });
}

#[cfg(test)]
mod todo_track_tests {
    use super::*;
    use harness::core::orchestrator::{RunReport, TaskSummary};
    use harness::domain::entity::TaskState;
    use harness::domain::ids::{RunId, TaskId};

    fn report(count: usize, state: TaskState, cancelled: bool) -> RunReport {
        let tasks = (0..count)
            .map(|i| TaskSummary {
                id: TaskId::from_raw(format!("t{i}")),
                title: format!("任务{i}"),
                goal: format!("目标{i}"),
                state: state.clone(),
                assignee: None,
                attempts: 0,
                score: None,
            })
            .collect();
        RunReport {
            run_id: RunId::from_raw("run_test"),
            tasks,
            events: 0,
            rejections: 0,
            approvals_asked: 0,
            approvals_resolved: 0,
            duration_ms: 0,
            cost_usd: 0.0,
            asked: 0,
            cancelled,
            summary: String::new(),
            intent: None,
        }
    }

    #[test]
    fn multi_task_always_tracked() {
        assert!(todo_should_track(&report(2, TaskState::Done, false)));
    }

    #[test]
    fn single_done_not_tracked() {
        assert!(!todo_should_track(&report(1, TaskState::Done, false)));
    }

    #[test]
    fn single_failed_tracked_unless_cancelled() {
        assert!(todo_should_track(&report(1, TaskState::Failed, false)));
        assert!(!todo_should_track(&report(1, TaskState::Failed, true)));
    }

    #[test]
    fn empty_run_not_tracked() {
        assert!(!todo_should_track(&report(0, TaskState::Done, false)));
    }
}

#[cfg(test)]
mod digest_tests {
    use super::*;
    use harness::store::TurnRow;

    fn turn(id: &str, at: i64) -> TurnRow {
        TurnRow {
            run_id: id.to_string(),
            input: format!("输入{id}"),
            summary: String::new(),
            answer: format!("回答{id}"),
            started_at: at,
            ended_at: at + 1,
            tokens_in: 0,
            tokens_out: 0,
            files: Vec::new(),
        }
    }

    fn turns(n: i64) -> Vec<TurnRow> {
        (1..=n).map(|i| turn(&format!("r{i}"), i * 10)).collect()
    }

    #[test]
    fn no_pending_while_everything_fits_the_recent_window() {
        let t = turns(HISTORY_RECENT as i64);
        assert!(digest_pending(&t, "", 0).is_empty());
    }

    #[test]
    fn pending_starts_at_the_first_turn_never_folded() {
        let t = turns(8);
        // 老轮 = 前 4 轮；水位在 r2，说明 r1/r2 已折过。
        let p = digest_pending(&t, "r2", 20);
        let ids: Vec<&str> = p.iter().map(|x| x.run_id.as_str()).collect();
        assert_eq!(ids, vec!["r3", "r4"]);
    }

    #[test]
    fn recent_window_is_never_folded() {
        let t = turns(10);
        let p = digest_pending(&t, "", 0);
        // 10 轮 - 最近 4 轮 = 只能折前 6 轮。
        assert_eq!(p.len(), 6);
        assert_eq!(p.last().map(|x| x.run_id.as_str()), Some("r6"));
    }

    #[test]
    fn lost_watermark_falls_back_to_time_instead_of_refolding_everything() {
        // 水位 run 已经被 200 轮窗口挤掉：按时间找边界，而不是从头发。
        let t = turns(12);
        let p = digest_pending(&t, "r_gone", 50);
        assert_eq!(p.first().map(|x| x.run_id.as_str()), Some("r6"));
    }

    #[test]
    fn watermark_on_the_last_old_turn_means_nothing_to_do() {
        let t = turns(6);
        assert!(digest_pending(&t, "r2", 20).is_empty());
    }

    #[test]
    fn digest_marker_is_distinctive_enough_for_renderers() {
        assert!(DIGEST_MARKER.starts_with("【"));
        assert!(DIGEST_MARKER.contains("摘要"));
    }
}

#[cfg(test)]
mod digest_section_tests {
    use super::*;

    #[test]
    fn complete_digest_passes() {
        let ok = "## 进展与关键决策\n- a\n## 约束与偏好\n- b\n## 未完成\n- c\n## 继续所需的关键数据\n- d";
        assert!(digest_missing_sections(ok).is_empty());
    }

    #[test]
    fn truncated_digest_is_rejected() {
        // 实测截断形态：写到「约束与偏好」中间就没了。
        let cut = "## 进展与关键决策\n- a\n## 约束与偏好\n- 文件内容按用户给";
        assert_eq!(
            digest_missing_sections(cut),
            vec!["未完成", "关键数据"]
        );
    }
}

#[cfg(test)]
mod plan_board_tests {
    use super::*;
    use harness::core::plan::{AgentStep, PlanBoard};

    fn step(text: &str, status: &str) -> AgentStep {
        AgentStep {
            step: text.into(),
            status: status.into(),
        }
    }

    fn rows(session: &str) -> Vec<(String, String, String)> {
        todo_load(session)
            .into_iter()
            .map(|t| (t.title, t.status, t.origin))
            .collect()
    }

    /// 每个用例一份独立会话，落盘文件互不干扰。
    fn session(tag: &str) -> String {
        format!("plan-test-{tag}-{}", std::process::id())
    }

    #[test]
    fn agent_plan_never_touches_user_rows() {
        let s = session("own");
        let mut items = vec![
            TodoItem {
                title: "用户的 A".into(),
                ..user_item("a")
            },
            TodoItem {
                title: "用户的 B".into(),
                ..user_item("b")
            },
        ];
        items.push(TodoItem {
            origin: "agent".into(),
            ..user_item("p")
        });
        todo_save(&s, &items);

        ServePlanBoard
            .replace_agent_steps(Some(&s), &[step("读文件", "in_progress"), step("写报告", "pending")])
            .unwrap();

        let got = rows(&s);
        assert_eq!(got[0], ("用户的 A".into(), "pending".into(), "user".into()));
        assert_eq!(got[1], ("用户的 B".into(), "pending".into(), "user".into()));
        // Agent 那条原位换掉，新多出来的一步紧跟它，不被用户条目劈开。
        assert_eq!(got[2], ("读文件".into(), "in_progress".into(), "agent".into()));
        assert_eq!(got[3], ("写报告".into(), "pending".into(), "agent".into()));
        assert_eq!(got.len(), 4);
    }

    #[test]
    fn shrinking_keeps_only_the_new_steps() {
        let s = session("shrink");
        let items = vec![
            TodoItem {
                title: "用户的 A".into(),
                ..user_item("a")
            },
            TodoItem {
                title: "旧一步".into(),
                origin: "agent".into(),
                ..user_item("p1")
            },
            TodoItem {
                title: "旧二步".into(),
                origin: "agent".into(),
                ..user_item("p2")
            },
            TodoItem {
                title: "旧三步".into(),
                origin: "agent".into(),
                ..user_item("p3")
            },
        ];
        todo_save(&s, &items);
        ServePlanBoard
            .replace_agent_steps(Some(&s), &[step("只剩一步", "done")])
            .unwrap();
        let got = rows(&s);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, "用户的 A");
        assert_eq!(got[1], ("只剩一步".into(), "done".into(), "agent".into()));
    }

    #[test]
    fn no_session_means_no_place_to_write() {
        let err = ServePlanBoard
            .replace_agent_steps(None, &[step("x", "pending")])
            .unwrap_err();
        assert!(err.contains("会话"), "{err}");
    }

    /// 整条链路：真工具 JSON → 真注册表 → 真计划板 → 真待办文件。
    /// 单测各段都有，但"模型给的参数长这样时到底会不会落盘"只有连起来跑才算数。
    #[tokio::test]
    async fn tool_call_end_to_end_writes_the_todo_file() {
        use harness::domain::entity::{AgentId, TaskId};
        use harness::runtime::{AutoApproveBroker, Emitter};

        let s = session("e2e");
        let ws = std::sync::Arc::new(
            harness::tools::Workspace::open(std::env::temp_dir().join("harness-plan-e2e")).unwrap(),
        );
        let emit = Emitter::new(
            std::sync::Arc::new(harness::bus::EventBus::new(Box::new(
                harness::store::MemStore::new(),
            ))),
            harness::domain::ids::RunId::from_raw("run_e2e"),
            AgentId::from_raw("main"),
            TaskId::from_raw("t_e2e"),
            std::sync::Arc::new(AutoApproveBroker),
        );
        let cx = harness::tools::ToolContext {
            ws,
            emit,
            project: None,
            task_goal: None,
            cancel: harness::core::cancel::CancelToken::never(),
            session: Some(s.clone()),
            plan: Some(std::sync::Arc::new(ServePlanBoard)),
            dept: String::new(),
            agent: String::new(),
        };
        let tool = harness::tools::plan::UpdatePlanTool;
        let out = harness::tools::Tool::call(
            &tool,
            serde_json::json!({"steps":[
                {"step":"读源码","status":"doing"},
                {"step":"写结论","status":"todo"}
            ]}),
            &cx,
        )
        .await;
        assert!(out.ok, "{}", out.content);

        let got = rows(&s);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0], ("读源码".into(), "in_progress".into(), "agent".into()));
        assert_eq!(got[1], ("写结论".into(), "pending".into(), "agent".into()));
        let _ = std::fs::remove_file(todos_path(&s));
    }

    fn user_item(id: &str) -> TodoItem {
        TodoItem {
            id: id.into(),
            title: id.into(),
            goal: id.into(),
            agent: "main".into(),
            status: "pending".into(),
            run_id: String::new(),
            updated_at: 0,
            origin: "user".into(),
        }
    }
}

#[cfg(test)]
mod todo_state_tests {
    use super::*;
    use harness::core::orchestrator::{RunReport, TaskSummary};
    use harness::domain::entity::TaskState;
    use harness::domain::ids::{RunId, TaskId};

    fn item(id: &str, status: &str) -> TodoItem {
        TodoItem {
            id: id.into(),
            title: id.into(),
            goal: id.into(),
            agent: "main".into(),
            status: status.into(),
            run_id: String::new(),
            updated_at: 0,
            origin: "user".into(),
        }
    }

    fn report(n: usize, state: TaskState, cancelled: bool) -> RunReport {
        let tasks = (0..n)
            .map(|i| TaskSummary {
                id: TaskId::from_raw(format!("t{i}")),
                title: format!("t{i}"),
                goal: format!("g{i}"),
                state: state.clone(),
                assignee: None,
                attempts: 0,
                score: None,
            })
            .collect();
        RunReport {
            run_id: RunId::from_raw("run_x"),
            tasks,
            events: 0,
            rejections: 0,
            approvals_asked: 0,
            approvals_resolved: 0,
            duration_ms: 0,
            cost_usd: 0.0,
            asked: 0,
            cancelled,
            summary: String::new(),
            intent: None,
        }
    }

    #[test]
    fn running_task_shows_as_in_progress_not_pending() {
        assert_eq!(todo_status_of(TaskState::Running), "in_progress");
        assert_eq!(todo_status_of(TaskState::Redo), "in_progress");
        assert_eq!(todo_status_of(TaskState::Done), "done");
    }

    #[test]
    fn cancelled_run_returns_submitted_to_pending() {
        let mut items = vec![item("a", "in_progress"), item("b", "in_progress")];
        let submitted = items.clone();
        mark_submitted(&mut items, &submitted, &report(2, TaskState::Running, true));
        assert_eq!(items[0].status, "pending");
        assert_eq!(items[1].status, "pending");
    }

    #[test]
    fn items_the_run_never_reached_go_back_to_pending() {
        // 提交 3 条，这一轮只拆出 2 个任务（规划器合并了）：
        // 第三条不能假装做完了，也不能卡在「执行中」。
        let mut items = vec![
            item("a", "in_progress"),
            item("b", "in_progress"),
            item("c", "in_progress"),
        ];
        let submitted = items.clone();
        mark_submitted(&mut items, &submitted, &report(2, TaskState::Done, false));
        assert_eq!(items[0].status, "done");
        assert_eq!(items[1].status, "done");
        assert_eq!(items[2].status, "pending");
    }

    #[test]
    fn finish_gate_never_leaves_in_progress_behind() {
        let mut items = vec![item("a", "in_progress")];
        mark_submitted(&mut items, &[], &report(1, TaskState::Failed, false));
        assert_eq!(items[0].status, "pending");
    }
}



