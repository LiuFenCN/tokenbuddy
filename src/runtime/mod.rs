//! 子 Agent 执行器抽象。
//!
//! 编排层**只认这个 trait**，不认任何具体框架。这样换执行器（mock / pi / 自研 /
//! 将来的 LangGraph 叶子）时，编排层一行不动。
//!
//! 为什么要有 `Emitter` 而不是把 bus 直接丢给 runtime：
//!  - runtime 只能以「自己这个 agent、自己这个 task」的身份发事件，地址不可能写错；
//!  - 审批必须成对（requested + resolved），封装成 `ask_approval` 就没有漏掉 resolved 的写法；
//!  - 执行器不能构造任意事件类型，只能调这几个语义方法。

use std::sync::Arc;

use futures::future::BoxFuture;

use crate::bus::{BusError, EventBus, EventDraft};
use crate::domain::entity::{
    AgentId, AgentState, ReviewIssue, RiskLevel, Task, TaskId, TaskResult,
};
use crate::domain::event::{
    AgentMessagePayload, AgentStatusPayload, ApprovalDecision, ApprovalKind,
    ApprovalRequestedPayload, ApprovalResolvedPayload, Event, EventBody, TaskUpdatedPayload,
    ToolCallPayload, ToolCallPhase, WorkspaceSnapshotPayload,
};
use crate::domain::ids::{actor_agent, ApprovalId, ClarifyId, RunId, ToolCallId};

pub mod approval_ui;
pub mod clarify_ui;
pub mod format_repair;
pub mod llm;
pub mod mock;

pub use approval_ui::UiApprovalBroker;
pub use clarify_ui::UiClarifyBroker;
pub use llm::LlmRuntime;
pub use mock::{MockRuntime, Profile};

/// 事件里的长文本一律截断：事件表是长期留存的，一条工具报错不该撑爆它。
fn clip(s: &str, max: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= max {
        return t.to_string();
    }
    let head: String = t.chars().take(max).collect();
    format!("{head}…")
}

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("总线出错（真相源不可写，任务就地中止）：{0}")]
    Bus(#[from] BusError),
    // 这条文案会进聊天和右栏，不能带内部开关名（retryable）。是否重试
    // 由 orchestrator 读字段决定，跟文案无关。
    #[error("执行失败：{message}")]
    Failed { message: String, retryable: bool },
    #[error("已被取消")]
    Cancelled,
    #[error("高风险操作未获批准：{0}")]
    Denied(String),
}

/* ================================================================== *
 * 审批
 * ================================================================== */

#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub approval_id: ApprovalId,
    pub kind: ApprovalKind,
    pub risk: RiskLevel,
    pub title: String,
    pub detail: String,
    pub task_id: TaskId,
    pub agent_id: AgentId,
    /// 触发审批的工具名；只有工具审批规则需要它，托管/测试审批可留空。
    pub tool_name: Option<String>,
    /// 工具参数压缩出的稳定身份；用于「始终允许同一动作」精确落库。
    pub identity: Option<String>,
}

pub trait ApprovalBroker: Send + Sync {
    /// 审批者身份，写进 `approval.resolved.by`
    fn by(&self) -> String;
    fn decide<'a>(&'a self, req: ApprovalRequest) -> BoxFuture<'a, ApprovalDecision>;
}

/// 自动同意（演示 / 无人值守场景的替身）。
///
/// 注意：**它不该出现在真实环境**。它的存在只是为了让打回、重试、审批这三条链路
/// 在没接 UI 之前就能被自动测试覆盖 —— 但必须在日志里明确标出"这是替身"。
pub struct AutoApproveBroker;

impl ApprovalBroker for AutoApproveBroker {
    fn by(&self) -> String {
        "system:auto-approve".into()
    }
    fn decide<'a>(&'a self, _req: ApprovalRequest) -> BoxFuture<'a, ApprovalDecision> {
        Box::pin(async { ApprovalDecision::Approved })
    }
}

/// 没人处理时的默认行为：拒绝。
///
/// 默认拒绝而不是默认放行 —— 忘记装审批 UI 的后果应该是"卡住"，不是"悄悄执行了 bash"。
pub struct NoHandlerBroker;

impl ApprovalBroker for NoHandlerBroker {
    fn by(&self) -> String {
        "system:no-handler".into()
    }
    fn decide<'a>(&'a self, _req: ApprovalRequest) -> BoxFuture<'a, ApprovalDecision> {
        Box::pin(async { ApprovalDecision::Denied })
    }
}

/* ================================================================== *
 * 追问
 * ================================================================== */

/// 一次追问请求。和审批的区别：审批要"同意/拒绝"，追问要**一段话**。
///
/// 正因为要的是一段没人预写过的话，它不能塞进审批通道 ——
/// 把"自由文本"塞进一个只有两个按钮的通道，最后一定变成
/// "同意=用默认值、拒绝=放弃这轮"这种两头都不是人想要的结果。
#[derive(Debug, Clone)]
pub struct ClarifyRequest {
    pub clarify_id: ClarifyId,
    pub question: String,
    pub hint: Option<String>,
    pub options: Vec<String>,
    pub task_id: Option<TaskId>,
    pub agent_id: AgentId,
}

pub trait ClarifyBroker: Send + Sync {
    fn by(&self) -> String;
    /// `Some(答案)` = 人答了；`None` = 没人答（超时 / 无人值守 / 通道坏了）。
    ///
    /// **`None` 必须是可用的结果，不能是错误。** 追问是"锦上添花"，
    /// 拿不到答案就按最合理假设继续干活；把它做成错误，等于让"用户没看着屏幕"
    /// 变成一次任务失败。
    fn ask<'a>(&'a self, req: ClarifyRequest) -> BoxFuture<'a, Option<String>>;
}

/// 没人接追问时的默认行为：不等人，立刻返回 None。
///
/// 和审批的"默认拒绝"不同 —— 这里默认**继续干活**。审批挡的是危险动作（拿不准就别做），
/// 追问挡的是"更好的结果"（拿不准也要做，只是可能没那么贴）。两者的正确默认值相反。
pub struct AssumeBroker;

impl ClarifyBroker for AssumeBroker {
    fn by(&self) -> String {
        "system:no-answer".into()
    }
    fn ask<'a>(&'a self, _req: ClarifyRequest) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
}

/* ================================================================== *
 * Emitter
 * ================================================================== */

/// 执行器向总线发事件的唯一通道。身份（agent / task / run）在构造时绑定，改不了。
///
/// **不持有任何借用**：`Arc` 进来的东西都能直接塞进结构体。这看着只是省了两个
/// 生命周期参数，但它决定了工具层能不能把上下文放进 `async fn` 里跨 await 持有 ——
/// 带借用的话，一个需要等用户点审批的工具就写不出来（引用活不过 await 点）。
///
/// `Clone` 很便宜（内部全是 `Arc` 与 ID），所以工具层直接拷一份就行。
#[derive(Clone)]
pub struct Emitter {
    bus: Arc<EventBus>,
    run: RunId,
    agent: AgentId,
    task: TaskId,
    broker: Arc<dyn ApprovalBroker>,
}

impl Emitter {
    pub fn new(
        bus: Arc<EventBus>,
        run: RunId,
        agent: AgentId,
        task: TaskId,
        broker: Arc<dyn ApprovalBroker>,
    ) -> Self {
        Emitter {
            bus,
            run,
            agent,
            task,
            broker,
        }
    }

    /// 这一轮的身份。台账事件要记"是谁、哪一轮写的"，不靠猜。
    pub fn with_store<R>(
        &self,
        f: impl FnOnce(&mut dyn crate::store::Store) -> Result<R, crate::store::StoreError>,
    ) -> Result<R, String> {
        self.bus.with_store(f).map_err(|e| e.to_string())
    }

    /// 记一次"按网络出口定位到哪个城市"的观测，返回累计次数。
    ///
    /// 这里只做**原始观测**，不写事实：是不是"常住地"要攒够次数由上层判定
    /// （见 `serve::promote_resident_place`）。工具失败不该拖垮这一轮，
    /// 所以返回 Option，调用方 `let _ =` 即可。
    pub fn note_place(&self, city: &str, region: &str, country: &str) -> Option<u32> {
        // 同一轮里模型可能一口气发两个 weather.today 调用（实测 gemma 会），
        // 那不该算"来了两次"。按 (run, city) 去重：一次用户提问 = 一次观测。
        {
            use std::collections::HashSet;
            use std::sync::{Mutex, OnceLock};
            static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
            let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
            let key = format!("{}|{}", self.run.as_str(), city);
            if let Ok(mut g) = seen.lock() {
                if !g.insert(key) {
                    return None;
                }
                // 无上限的 HashSet 在长期进程里是缓慢泄漏；到量就清空，
                // 最坏后果只是一轮里多记一次，不影响判定。
                if g.len() > 512 {
                    g.clear();
                }
            }
        }
        let at = crate::bus::now_ms();
        self.bus
            .with_store(|s| s.record_place(city, region, country, at))
            .ok()
    }

    pub fn run_id(&self) -> &RunId {
        &self.run
    }

    /// 谁在做事：台账事件要记到具体岗位，界面才回答得了"这条是谁写的"。
    pub fn agent(&self) -> &AgentId {
        &self.agent
    }

    pub fn task_id(&self) -> &TaskId {
        &self.task
    }

    pub fn agent_id(&self) -> &AgentId {
        &self.agent
    }

    /// 发任意事件的内部通道。`pub(crate)`：工具层（tools/ask_user）也要发
    /// clarify 事件，没必要为每种事件再造一个 helper —— Emitter 的价值在
    /// 「身份绑定」（run/agent/task 不可变），不在方法数量。
    pub(crate) fn send(&self, body: EventBody) -> Result<Event, RuntimeError> {
        Ok(self
            .bus
            .emit(EventDraft::new(&self.run, actor_agent(&self.agent), body))?)
    }

    pub fn status(
        &self,
        state: AgentState,
        detail: Option<&str>,
        progress: Option<f64>,
    ) -> Result<Event, RuntimeError> {
        self.send(EventBody::AgentStatus(AgentStatusPayload {
            agent_id: self.agent.clone(),
            state,
            previous: None,
            task_id: Some(self.task.clone()),
            progress,
            detail: detail.map(str::to_string),
        }))
    }

    pub fn progress(&self, p: f64, note: Option<&str>) -> Result<Event, RuntimeError> {
        self.send(EventBody::TaskUpdated(TaskUpdatedPayload {
            task_id: self.task.clone(),
            progress: Some(p.clamp(0.0, 1.0)),
            note: note.map(str::to_string),
            partial_artifacts: Vec::new(),
            eta_ms: None,
        }))
    }

    pub fn message(&self, text: &str, is_final: bool) -> Result<Event, RuntimeError> {
        // 聊天里的编号列表经常被小模型写成 `1）… 2）…` 一整段；前端是
        // pre-wrap，不插换行就挤成一坨。只对最终答复做确定性换行，不动字。
        let text = if is_final {
            // 先剥掉模型照抄的内部 JSON 回显，再做可读性换行；首尾空白一并去掉，
            // 否则气泡顶上会先空一大块。
            format_repair::readable_markdown(&format_repair::strip_prompt_echo(text.trim()))
        } else {
            text.to_string()
        };
        self.send(EventBody::AgentMessage(AgentMessagePayload {
            agent_id: self.agent.clone(),
            task_id: Some(self.task.clone()),
            text,
            stream_id: None,
            chunk_index: None,
            is_final: Some(is_final),
            speakable: Some(is_final),
        }))
    }

    /// 工具调用开始。返回的 id 必须传给 [`Emitter::tool_end`] 配对，否则时间线会出现半条记录。
    pub fn tool_begin(&self, tool: &str, risk: RiskLevel) -> Result<ToolCallId, RuntimeError> {
        self.tool_begin_with(tool, risk, None)
    }

    /// 带参数的开始事件。参数进事件是为了事后能回答"它当时到底传了什么"。
    pub fn tool_begin_with(
        &self,
        tool: &str,
        risk: RiskLevel,
        args: Option<&str>,
    ) -> Result<ToolCallId, RuntimeError> {
        let id = ToolCallId::new();
        self.send(EventBody::ToolCall(ToolCallPayload {
            tool_call_id: id.clone(),
            agent_id: self.agent.clone(),
            task_id: Some(self.task.clone()),
            tool: tool.to_string(),
            risk,
            phase: ToolCallPhase::Start,
            args_digest: None,
            args: args.map(|a| clip(a, 400)),
            reason: None,
            ok: None,
            duration_ms: None,
        }))?;
        Ok(id)
    }

    pub fn tool_end(
        &self,
        id: &ToolCallId,
        tool: &str,
        risk: RiskLevel,
        phase: ToolCallPhase,
        ok: bool,
        duration_ms: u64,
    ) -> Result<Event, RuntimeError> {
        self.tool_end_with_reason(id, tool, risk, phase, ok, duration_ms, None)
    }

    /// 结束事件带失败原因：工具自己说清为什么失败，界面不用猜。
    pub fn tool_end_with_reason(
        &self,
        id: &ToolCallId,
        tool: &str,
        risk: RiskLevel,
        phase: ToolCallPhase,
        ok: bool,
        duration_ms: u64,
        reason: Option<&str>,
    ) -> Result<Event, RuntimeError> {
        self.send(EventBody::ToolCall(ToolCallPayload {
            tool_call_id: id.clone(),
            agent_id: self.agent.clone(),
            task_id: Some(self.task.clone()),
            tool: tool.to_string(),
            risk,
            phase,
            args_digest: None,
            args: None,
            reason: reason.map(|r| clip(r, 400)),
            ok: Some(ok),
            duration_ms: Some(duration_ms),
        }))
    }

    /// 写盘前的快照已生成。**在真正写之前发**：事件顺序即因果顺序，
    /// 反过来发会让回放看起来像"先改后存"，排障时会以为是快照漏了内容。
    pub fn workspace_snapshot(
        &self,
        manifest: &crate::tools::sandbox::SnapshotManifest,
    ) -> Result<Event, RuntimeError> {
        self.send(EventBody::WorkspaceSnapshot(WorkspaceSnapshotPayload {
            snapshot_id: crate::domain::ids::SnapshotId::from_raw(manifest.id.clone()),
            agent_id: self.agent.clone(),
            task_id: Some(self.task.clone()),
            reason: manifest.reason.clone(),
            paths: manifest.paths(),
            bytes: manifest.total_bytes(),
            revertible: manifest.revertible,
        }))
    }

    /// 请求审批。**requested 与 resolved 在同一个方法里发完**，所以不可能漏掉其中一个。
    pub async fn ask_approval(
        &self,
        kind: ApprovalKind,
        risk: RiskLevel,
        title: &str,
        detail: &str,
        tool_name: Option<&str>,
        identity: Option<&str>,
    ) -> Result<ApprovalDecision, RuntimeError> {
        let approval_id = ApprovalId::new();
        self.send(EventBody::ApprovalRequested(ApprovalRequestedPayload {
            approval_id: approval_id.clone(),
            kind,
            risk,
            task_id: Some(self.task.clone()),
            agent_id: Some(self.agent.clone()),
            title: title.to_string(),
            detail: detail.to_string(),
            expires_at: None,
            local_only: false,
        }))?;

        let decision = self
            .broker
            .decide(ApprovalRequest {
                approval_id: approval_id.clone(),
                kind,
                risk,
                title: title.to_string(),
                detail: detail.to_string(),
                task_id: self.task.clone(),
                agent_id: self.agent.clone(),
                tool_name: tool_name.map(|s| s.to_string()),
                identity: identity.map(|s| s.to_string()),
            })
            .await;

        self.send(EventBody::ApprovalResolved(ApprovalResolvedPayload {
            approval_id,
            task_id: Some(self.task.clone()),
            decision,
            by: self.broker.by(),
            grant: Some(crate::domain::event::ApprovalGrant::Once),
            note: None,
        }))?;

        Ok(decision)
    }

    /// 本机原生确认：事件流里仍然留 requested/resolved 审计，但等待的是
    /// 宿主桌面上的独立弹窗，**不经过 `UiApprovalBroker`**。所以远程页面
    /// 既收不到可批准的单（`approval` WS 回传找不到 id），`auto` / `steward`
    /// 也不会把 `confirm` future 跳过。
    pub async fn ask_local_approval<F>(
        &self,
        kind: ApprovalKind,
        risk: RiskLevel,
        title: &str,
        detail: &str,
        tool_name: Option<&str>,
        identity: Option<&str>,
        confirm: F,
    ) -> Result<ApprovalDecision, RuntimeError>
    where
        F: std::future::Future<Output = ApprovalDecision>,
    {
        let approval_id = ApprovalId::new();
        let _ = (tool_name, identity);
        self.send(EventBody::ApprovalRequested(ApprovalRequestedPayload {
            approval_id: approval_id.clone(),
            kind,
            risk,
            task_id: Some(self.task.clone()),
            agent_id: Some(self.agent.clone()),
            title: title.to_string(),
            detail: detail.to_string(),
            expires_at: Some(crate::bus::now_ms() + 15_000),
            local_only: true,
        }))?;

        let decision = confirm.await;

        self.send(EventBody::ApprovalResolved(ApprovalResolvedPayload {
            approval_id,
            task_id: Some(self.task.clone()),
            decision,
            by: "local:desktop-confirm".into(),
            grant: Some(crate::domain::event::ApprovalGrant::Once),
            note: Some("本机桌面确认窗".into()),
        }))?;

        Ok(decision)
    }
}

/* ================================================================== *
 * 执行器契约
 * ================================================================== */

/// 同一轮里**其他任务**的一行状态 —— 执行器之间的"群聊动态"。
///
/// 群聊语义刻意收得很窄：互相看得到的只有**任务进度**（谁在干什么、干完了没、
/// 我在等谁），看不到对方的对话与中间过程。每个 Agent 的上下文是自己的，
/// 协作走两条正路：依赖任务的结果随派工单一起到、产出文件在工作区里。
pub struct TeammateStatus {
    /// 任务标题（不是 goal 全文 —— 动态要一眼扫完）
    pub title: String,
    /// 干这活的人（岗位名，如「文件助手」）
    pub doer: String,
    /// 状态。已完成的任务带上结论（截断），下游照着做；
    /// 只写三个字"已完成"时，拆成两步的活第二步拿不到任何内容。
    pub state: String,
}

pub struct RunRequest<'a> {
    pub task: &'a Task,
    pub attempt: u32,
    pub emit: &'a Emitter,
    /// 上一次打回的意见。空 = 第一次做。
    pub prior_issues: &'a [ReviewIssue],
    /// 同轮其他任务的状态。空 = 没有同伴（单任务轮 / mock / 测试）。
    pub teammates: &'a [TeammateStatus],
    /// 这个会话之前的轮次 `(用户说了什么, 我答了什么)`，旧 → 新。
    /// 空 = 第一轮，或这个执行器不需要看聊天上下文。
    pub history: &'a [(String, String)],
    /// **只发给这个执行器的** L2 技能（按岗位与任务相关性挑出来的正文）。
    ///
    /// 以前经验/技能只在拆解阶段注入主助理，执行器一条都拿不到 ——
    /// 技能的正文写了"这类活该怎么做"，真正动手的人却看不见。
    /// 空 = 这轮没有与它相关的技能，不必解释。
    pub skills: &'a [String],
    /// 这一轮选中的项目目录（工作区内的相对路径）。空 = 工作区根。
    pub project: Option<&'a str>,
    /// 当前项目自己的长期事实（已渲染）。空 = 没选项目或没有项目事实。
    pub project_facts: &'a str,
    /// 这一轮的停止信号。工具等待（ask_user / 审批）必须能被它唤醒，
    /// 否则用户点了停止，界面还会继续转。
    pub cancel: &'a crate::core::cancel::CancelToken,
    /// 这一轮属于哪个会话。`update_plan` 靠它认领待办文件。
    pub session: Option<&'a str>,
    /// 计划板。`None` = 没接（demo / 单测），工具会明说登记不了。
    pub plan: crate::core::plan::PlanSlot,
}

pub trait AgentRuntime: Send + Sync {
    /// 只支持按原权限派发固定的、不可覆盖的 CSV 表头写入。不回退到自由工具循环。
    fn csv_header_writer(&self, _path: &str, _columns: &[String]) -> Option<Arc<dyn AgentRuntime>> {
        None
    }

    fn id(&self) -> &str;
    fn run<'a>(&'a self, req: RunRequest<'a>) -> BoxFuture<'a, Result<TaskResult, RuntimeError>>;
}
