//! 事件契约 v1 —— 编排层与 3D 层之间**唯一**的接口。
//!
//! 三条铁律：
//!  1. Agent 只发事件，不碰渲染；前端只订阅，不反向指挥。
//!  2. 事件 append-only，任何状态都能由事件流重放得出。
//!  3. 新增事件类型时，`kind()` / `visual_effect()` / `correlation_subject()` 三处
//!     是 `match` 的穷尽分支 —— 漏一个编译不过。边界靠类型守，不靠人记。
//!
//! 时间戳统一 **epoch 毫秒**（原方案写的是秒）。一个 run 内同一秒可能产生数十条事件，
//! 秒级精度无法定序；排序永远按 `(correlation, seq)`，`ts` 只用于展示。

use serde::{Deserialize, Serialize};

use super::entity::{
    AcceptanceCriteria, AgentState, Artifact, MemoryKind, MemoryScope, ReviewIssue, RiskLevel,
    Task, TaskResult,
};
// 重新导出 ID：payload 与信封到处用到，调用方不必同时记 ids 和 event 两个入口
pub use super::ids::{
    ActorId, AgentId, ApprovalId, ClarifyId, EventId, MemoryId, RunId, SnapshotId, TaskId,
    ToolCallId,
};

pub const PROTOCOL_VERSION: u8 = 1;

/* ================================================================== *
 * 1. 各事件的 payload
 * ================================================================== */

/// 生命周期状态，3D 层可直接驱动 avatar 姿态
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentStatusPayload {
    pub agent_id: AgentId,
    pub state: AgentState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<AgentState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    /// 0..1，running 时才有效
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    /// 给字幕/悬浮提示的一句话，如「正在检索 12 个数据源」
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskCreatedPayload {
    pub task: Task,
    /// 拆分依据，便于复盘 planner 的思路
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rationale: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskDispatchedPayload {
    pub task_id: TaskId,
    pub to: AgentId,
    /// 第几次派活（从 1 开始）。
    ///
    /// 没有这个字段，看板只能数"被打回几次"，数不出"总共试了几次" ——
    /// 而这两个数在排障时含义完全不同。
    pub attempt: u32,
    pub summary: String,
    /// 验收标准必须随任务一起派出去，不允许事后补。
    /// 事后补 = 子 Agent 先干活后知道标准 = 必然返工。
    pub acceptance: AcceptanceCriteria,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_at: Option<i64>,
    /// 本次注入的上下文摘要（用于 token 账本与串台排查）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_digest: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskUpdatedPayload {
    pub task_id: TaskId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partial_artifacts: Vec<Artifact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eta_ms: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AgentMessagePayload {
    pub agent_id: AgentId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    pub text: String,
    /// 流式输出分包；UI 按 streamId 累加
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_index: Option<u32>,
    /// `final` 在 TS 侧是合法字段名，在 Rust 里加下划线会被 camelCase 规则改名，
    /// 所以显式 rename —— 这里差一个字符，前端就要多写一次 `?? false`
    #[serde(rename = "final", skip_serializing_if = "Option::is_none")]
    pub is_final: Option<bool>,
    /// 该消息是否会被播报到语音通道
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speakable: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskCompletedPayload {
    pub task_id: TaskId,
    pub result: TaskResult,
    pub duration_ms: u64,
    /// 验收得分。不带上它，看板会一直显示上一次被打回的分数。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskRejectedPayload {
    pub task_id: TaskId,
    /// 打回原因（人话）+ 结构化问题清单
    pub reason: String,
    pub issues: Vec<ReviewIssue>,
    /// 软校验得分 0..100
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    pub will_retry: bool,
}

/// 任务彻底失败（不再重试）。和 `task.rejected` 的区别：打回可能还会重做，
/// 失败是终态。没有这条事件时，执行器一挂（模型端点连不上、没执行器），
/// 看板会永远停在 `dispatched`，前端也等不到收尾信号。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskFailedPayload {
    pub task_id: TaskId,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskBlockedPayload {
    pub task_id: TaskId,
    pub dependency: TaskId,
    pub reason: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemorySavedPayload {
    pub kind: MemoryKind,
    pub scope: MemoryScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_ref: Option<String>,
    pub memory_id: MemoryId,
    pub summary: String,
    /// 0..1，3D 层可用于脑部高亮的亮度
    pub salience: f64,
}

/// 出错。`scope` 是字符串而不是枚举：错误来源会随着接入新工具不断变多，
/// 枚举会逼你每次都改契约，反而让人倾向于"塞进别的类型里"。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ErrorPayload {
    /// "planner" | "subagent" | "tool" | "transport" | "review"
    pub scope: String,
    pub code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<AgentId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<ToolCallId>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallPhase {
    Start,
    End,
    Denied,
    Failed,
}

/// 工具调用（补齐原表缺失的一环：Agent 到底动了什么手脚）
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallPayload {
    pub tool_call_id: ToolCallId,
    pub agent_id: AgentId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    pub tool: String,
    pub risk: RiskLevel,
    pub phase: ToolCallPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args_digest: Option<String>,
    /// 调用参数原文（截断）。排障时没有它就只剩"某工具失败了"，
    /// 到底是路径写错还是参数缺项，事后一点线索都没有。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
    /// 失败原因（工具原话，截断）。事件里没有它，界面和日志就只剩一个红点。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    Tool,
    Policy,
}

/// 需要人工点头的动作（高风险工具 / L4 策略上线）
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequestedPayload {
    pub approval_id: ApprovalId,
    pub kind: ApprovalKind,
    pub risk: RiskLevel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<AgentId>,
    pub title: String,
    pub detail: String,
    /// 超时自动拒绝
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// 只能在运行 TokenBuddy 的本机原生弹窗里确认：远程页面/MCP/托管模式
    /// 不能代批。前端看到为 true 时不展示「批准/拒绝」按钮。
    #[serde(default)]
    pub local_only: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approved,
    Denied,
    Expired,
    /// 本轮被用户叫停，挂着的审批单随之作废。
    ///
    /// 和 `Denied` 分开是必要的：拒绝是人对**这个动作**的判断，取消是人对**整轮**的判断。
    /// 混成一条的话，回放时会看到"用户拒绝了写入"，而事实上他只是不想等了 ——
    /// 下次还会误以为这个动作本身有问题。
    Cancelled,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalGrant {
    Once,
    Run,
    Session,
}

/// 审批结果。
///
/// 这条事件是**实现阶段才补出来的**：只有 requested 没有 resolved，
/// UI 的弹窗永远不知道什么时候该关，回放时也看不出"当时到底批了还是拒了"。
/// 有 request 无 resolve 的契约，等于没有契约。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalResolvedPayload {
    pub approval_id: ApprovalId,
    /// 带上 taskId，否则时间线里这条会被归到"无归属"，排障时又要多 join 一次
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    pub decision: ApprovalDecision,
    /// "user:me" / "system:no-handler"
    pub by: ActorId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grant: Option<ApprovalGrant>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 任务图就绪（planning 的产物），UI 可先画 DAG 再跑
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PlanReadyPayload {
    pub task_ids: Vec<TaskId>,
    /// [from, to]
    pub edges: Vec<(TaskId, TaskId)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
}

/// 写盘之前的快照。
///
/// 为什么这件事值得一条事件而不是一条日志：**"AI 改坏文件"是不可逆事故里最常发生的一种**，
/// 而它能被救回来的唯一前提是"当时存过一份"。存在日志里等于没有 ——
/// 日志会滚、界面不会显示、用户也无从知道"能不能撤"。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSnapshotPayload {
    pub snapshot_id: SnapshotId,
    pub agent_id: AgentId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    /// 为什么要拍：`fs.write:out.md` / `shell.exec` 前置
    pub reason: String,
    /// 这次覆盖了哪些相对路径（新建的空快照也记，方便判断"能不能撤"）
    pub paths: Vec<String>,
    /// 备份进快照的字节数（0 = 目标原本不存在，回滚就是删掉它）
    pub bytes: u64,
    /// `fs.write` 精确快照可撤；`shell.exec` 只能事后比对，撤不回内容
    pub revertible: bool,
}

/// 回滚一次 run 的写盘。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRollbackPayload {
    /// 回滚的是哪一次 run（事件本身挂在哪个 run 上由信封决定）
    pub target_run: RunId,
    pub snapshot_ids: Vec<SnapshotId>,
    /// 内容被还原的路径
    pub restored: Vec<String>,
    /// 原本不存在、被删掉的路径
    pub dropped: Vec<String>,
    /// 撤不回来的（被 shell 命令改过、或快照文件已丢失）
    pub skipped: Vec<String>,
    pub by: ActorId,
}

/// 追问发生在哪个阶段。拆解的问是"要不要这么干"，执行中的问是
/// "干到一半发现材料对不上" —— 用户在 UI 上看到的文案应当不同，
/// 回放里也能统计"拆解问了 1 次、执行问了 2 次"这种分布。
/// `#[serde(default)]` 兼容加字段前的旧事件：旧库回放按 Plan 算。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ClarifyScope {
    #[default]
    Plan,
    Execution,
}

/// 主助理反过来问用户一句。
///
/// 拆解阶段的追问是**唯一一类"没有 task_id"的交互事件** —— 它发生在拆图之前，
/// 那时任务还不存在。强行塞一个占位 task_id 会让看板长出一张不存在的卡片，
/// 所以这里干脆不带，前端把这类事件摆在看板顶部，不挂到任何卡片上。
/// 执行中的追问（`scope = execution`）由 `ask_user` 工具发起，带真实 task_id。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClarifyRequestedPayload {
    pub clarify_id: ClarifyId,
    pub agent_id: AgentId,
    pub question: String,
    /// 为什么要问（一句话）。没有它，用户看到的是一句没头没脑的提问
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// 预置选项。空 = 自由输入
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// 超时后按"最合理假设"继续，不会一直等
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub scope: ClarifyScope,
}

/// 追问的结果。
///
/// `answer: None` 是**一个必须存在的合法状态**：没人回答（超时 / 无人值守 / 用户关掉了页面）。
/// 把它记成空串，"他答了个空" 和 "他压根没理我" 就再也分不开了 ——
/// 而这两件事的责任归属完全不同，回放时看得出来才有意义。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClarifyResolvedPayload {
    pub clarify_id: ClarifyId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// 是不是等超时了。和 `answer.is_none()` 并不等价：
    /// 通道坏了也会是 None，但那是故障，不是超时，排障时得能区分
    pub timed_out: bool,
    pub by: ActorId,
    #[serde(default)]
    pub scope: ClarifyScope,
}

/// 一轮任务被用户叫停。
///
/// 这条终态**不能省**。没有它，被取消的那一轮在回放里既没有交付、也没有失败，
/// 只有一串半截的任务卡片，看起来像系统崩了而不是人主动停的。
/// 它同时也是前端收起"还挂着的审批卡 / 追问卡"的唯一凭据。
/// 一轮已建好 run、开始理解用户原话。
///
/// 为什么要在 planner 之前发一条：本地模型从提交到 `task.created` 常有
/// 5–30 秒空档，界面上除了“在跑”什么都没有。先把 run 的开头落成事件，
/// 前端就能立刻显示「正在理解任务」，而不是等第一张任务卡。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunStartedPayload {
    pub input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunCancelledPayload {
    /// 谁叫停的（正常是 `user:me`，将来也可能是超时守护）
    pub by: ActorId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 没来得及开工 / 正在跑的任务数。写清楚"停在了哪一步"，
    /// 否则用户没法判断要不要撤销这一轮的写盘
    pub tasks_aborted: u32,
    pub tasks_done: u32,
}

/// 交付文档已经落到磁盘。
///
/// 单独发一条事件，而不是塞进日志：用户要能从界面上找到"这一轮的东西在哪"，
/// 而界面只订阅事件流。**只有写盘成功才会发它** —— 事件说存了、文件却不存在，
/// 是最难被发现的一类假成功。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeliverableSavedPayload {
    pub run_id: RunId,
    /// 相对工作区（`.harness/deliverables/xxx.md`）
    pub path: String,
    pub bytes: u64,
    /// 写了几个任务段
    pub sections: u32,
    /// 这份文档描述的是不是一轮被中止的任务
    pub cancelled: bool,
}

/// 一轮跑完后，"用户那句话到底解决了没有"的结论。
///
/// 与任务级验收（硬校验/软评分）分开记：任务全绿但整体答非所问，是伤信任最深
/// 的一类失败，必须能按轮查询、回放。`ok` 三态，`None` 表示**没判**（含判定
/// 端点故障），绝不等于通过。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IntentVerdictPayload {
    pub run_id: RunId,
    /// `Some(true)` 已解决 / `Some(false)` 有缺口 / `None` 未判定
    pub ok: Option<bool>,
    /// `met` | `gap` | `unknown` | `skipped`
    pub verdict: String,
    pub reason: String,
    /// 具体缺什么。只有 gap 非空
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing: Vec<String>,
    /// 哪个判定器给的（"llm" / 测试桩名）。排障时先看这个
    pub verifier: String,
    pub duration_ms: u64,
    /// P0 阶段恒 `None`；将来"按缺口补做"要挂到这条事件下
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap_task_id: Option<TaskId>,
}

/* ================================================================== *
 * 2. 事件本体（判别联合）
 * ================================================================== */
/// 判别联合。序列化后形如 `{"type":"task.dispatched","payload":{...}}`，
/// 再被 [`Event`] flatten 进信封。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum EventBody {
    #[serde(rename = "agent.status")]
    AgentStatus(AgentStatusPayload),
    #[serde(rename = "run.started")]
    RunStarted(RunStartedPayload),
    #[serde(rename = "plan.ready")]
    PlanReady(PlanReadyPayload),
    #[serde(rename = "task.created")]
    TaskCreated(TaskCreatedPayload),
    #[serde(rename = "task.dispatched")]
    TaskDispatched(TaskDispatchedPayload),
    #[serde(rename = "task.updated")]
    TaskUpdated(TaskUpdatedPayload),
    #[serde(rename = "task.completed")]
    TaskCompleted(TaskCompletedPayload),
    #[serde(rename = "task.rejected")]
    TaskRejected(TaskRejectedPayload),
    #[serde(rename = "task.denied")]
    TaskDenied(TaskCompletedPayload),
    #[serde(rename = "task.blocked")]
    TaskBlocked(TaskBlockedPayload),
    #[serde(rename = "task.failed")]
    TaskFailed(TaskFailedPayload),
    #[serde(rename = "agent.message")]
    AgentMessage(AgentMessagePayload),
    #[serde(rename = "memory.saved")]
    MemorySaved(MemorySavedPayload),
    #[serde(rename = "tool.call")]
    ToolCall(ToolCallPayload),
    #[serde(rename = "approval.requested")]
    ApprovalRequested(ApprovalRequestedPayload),
    #[serde(rename = "approval.resolved")]
    ApprovalResolved(ApprovalResolvedPayload),
    #[serde(rename = "workspace.snapshot")]
    WorkspaceSnapshot(WorkspaceSnapshotPayload),
    #[serde(rename = "workspace.rollback")]
    WorkspaceRollback(WorkspaceRollbackPayload),
    #[serde(rename = "clarify.requested")]
    ClarifyRequested(ClarifyRequestedPayload),
    #[serde(rename = "clarify.resolved")]
    ClarifyResolved(ClarifyResolvedPayload),
    #[serde(rename = "run.cancelled")]
    RunCancelled(RunCancelledPayload),
    #[serde(rename = "deliverable.saved")]
    DeliverableSaved(DeliverableSavedPayload),
    #[serde(rename = "intent.verdict")]
    IntentVerdict(IntentVerdictPayload),
    #[serde(rename = "error")]
    Error(ErrorPayload),
}

/// 全部 22 种事件类型名。前端据此做穷尽映射，测试据此做完整性断言。
pub const ALL_EVENT_KINDS: [&str; 24] = [
    "agent.status",
    "run.started",
    "plan.ready",
    "task.created",
    "task.dispatched",
    "task.updated",
    "task.completed",
    "task.rejected",
    "task.failed",
    "task.denied",
    "task.blocked",
    "agent.message",
    "memory.saved",
    "tool.call",
    "approval.requested",
    "approval.resolved",
    "workspace.snapshot",
    "workspace.rollback",
    "clarify.requested",
    "clarify.resolved",
    "run.cancelled",
    "deliverable.saved",
    "intent.verdict",
    "error",
];

impl EventBody {
    pub fn kind(&self) -> &'static str {
        match self {
            EventBody::AgentStatus(_) => "agent.status",
            EventBody::RunStarted(_) => "run.started",
            EventBody::PlanReady(_) => "plan.ready",
            EventBody::TaskCreated(_) => "task.created",
            EventBody::TaskDispatched(_) => "task.dispatched",
            EventBody::TaskUpdated(_) => "task.updated",
            EventBody::TaskCompleted(_) => "task.completed",
            EventBody::TaskRejected(_) => "task.rejected",
            EventBody::TaskFailed(_) => "task.failed",
            EventBody::TaskDenied(_) => "task.denied",
            EventBody::TaskBlocked(_) => "task.blocked",
            EventBody::AgentMessage(_) => "agent.message",
            EventBody::MemorySaved(_) => "memory.saved",
            EventBody::ToolCall(_) => "tool.call",
            EventBody::ApprovalRequested(_) => "approval.requested",
            EventBody::ApprovalResolved(_) => "approval.resolved",
            EventBody::WorkspaceSnapshot(_) => "workspace.snapshot",
            EventBody::WorkspaceRollback(_) => "workspace.rollback",
            EventBody::ClarifyRequested(_) => "clarify.requested",
            EventBody::ClarifyResolved(_) => "clarify.resolved",
            EventBody::RunCancelled(_) => "run.cancelled",
            EventBody::DeliverableSaved(_) => "deliverable.saved",
            EventBody::IntentVerdict(_) => "intent.verdict",
            EventBody::Error(_) => "error",
        }
    }

    /// 这条事件该在画面上产生什么反应。**唯一真相源**，UI 不许自己另写一份映射，
    /// 否则加事件时两边会悄悄错开（一边有动画一边没有，排查起来毫无线索）。
    pub fn visual_effect(&self) -> VisualEffect {
        use AvatarReaction::*;
        match self {
            EventBody::AgentStatus(_) => {
                VisualEffect::new(&[PostureChange, Tint, HeadBadge], 20, true)
            }
            // 开跑先给一个轻提示，不抢第一张任务卡的戏
            EventBody::RunStarted(_) => VisualEffect::new(&[Bubble, HeadBadge], 10, true),
            EventBody::PlanReady(_) => VisualEffect::new(&[CardSpawn], 30, false),
            EventBody::TaskCreated(_) => VisualEffect::new(&[CardSpawn], 30, false),
            EventBody::TaskDispatched(_) => VisualEffect::new(&[CardFly], 40, false),
            EventBody::TaskUpdated(_) => VisualEffect::new(&[ProgressBar], 10, true),
            EventBody::TaskCompleted(_) => VisualEffect::new(&[Celebrate], 60, false),
            EventBody::TaskRejected(_) => VisualEffect::new(&[Rework], 60, false),
            // 失败是"红灯"：比打回更重，但不用 Celebrate 那套收工动画
            EventBody::TaskDenied(_) | EventBody::TaskBlocked(_) => VisualEffect::new(&[HeadBadge], 40, false),
            EventBody::TaskFailed(_) => VisualEffect::new(&[Alarm], 70, false),
            EventBody::AgentMessage(_) => VisualEffect::new(&[Bubble], 50, true),
            EventBody::MemorySaved(_) => VisualEffect::new(&[GlowBrain], 15, true),
            EventBody::ToolCall(_) => VisualEffect::new(&[HeadBadge], 5, true),
            EventBody::ApprovalRequested(_) => VisualEffect::new(&[Alarm, CardSpawn], 80, false),
            EventBody::ApprovalResolved(_) => VisualEffect::new(&[HeadBadge], 45, false),
            // 快照是"保险"，不该抢戏：卡片一闪 + 可合并，别让它在写盘那一刻盖住审批结果
            EventBody::WorkspaceSnapshot(_) => VisualEffect::new(&[CardSpawn], 15, true),
            // 回滚是人主动撤销的动作，值得一个明显的反馈
            EventBody::WorkspaceRollback(_) => VisualEffect::new(&[CardFly], 70, false),
            // 追问是在等人回话，必须抢眼但低于审批（审批挡着"危险操作"，更急）。
            // 优先级给 75：盖过一切普通动画，又不打断审批告警。
            EventBody::ClarifyRequested(_) => VisualEffect::new(&[Bubble, CardSpawn], 75, false),
            EventBody::ClarifyResolved(_) => VisualEffect::new(&[HeadBadge], 45, false),
            // 中止是终态，要给一次明显的收束反馈，但别用 Alarm —— 那代表"出错了"
            EventBody::RunCancelled(_) => VisualEffect::new(&[CardFly, Tint], 85, false),
            // 交付物落盘是"收工"的信号，低优先级、可合并，不抢最后一句汇报的戏
            EventBody::DeliverableSaved(_) => VisualEffect::new(&[GlowBrain], 15, true),
            // 判定是结论不是告警：低优先级、可合并，不抢最后一句汇报的戏
            EventBody::IntentVerdict(_) => VisualEffect::new(&[HeadBadge], 40, false),
            EventBody::Error(_) => VisualEffect::new(&[Alarm], 90, false),
        }
    }

    /// 这条事件归属哪个任务。落库时一并写出，时间线查询就不用每次 json_extract。
    pub fn task_ref(&self) -> Option<&TaskId> {
        match self {
            EventBody::TaskCreated(p) => Some(&p.task.id),
            EventBody::TaskDispatched(p) => Some(&p.task_id),
            EventBody::TaskUpdated(p) => Some(&p.task_id),
            EventBody::TaskCompleted(p) | EventBody::TaskDenied(p) => Some(&p.task_id),
            EventBody::TaskBlocked(p) => Some(&p.task_id),
            EventBody::TaskRejected(p) => Some(&p.task_id),
            EventBody::TaskFailed(p) => Some(&p.task_id),
            EventBody::AgentStatus(p) => p.task_id.as_ref(),
            EventBody::AgentMessage(p) => p.task_id.as_ref(),
            EventBody::ToolCall(p) => p.task_id.as_ref(),
            EventBody::ApprovalRequested(p) => p.task_id.as_ref(),
            EventBody::ApprovalResolved(p) => p.task_id.as_ref(),
            EventBody::WorkspaceSnapshot(p) => p.task_id.as_ref(),
            // 追问发生在拆图之前，那时还没有任务；回滚是人做的，不属于某个任务
            EventBody::ClarifyRequested(_) | EventBody::ClarifyResolved(_) => None,
            EventBody::WorkspaceRollback(_)
            | EventBody::RunCancelled(_)
            | EventBody::DeliverableSaved(_) => None,
            EventBody::Error(p) => p.task_id.as_ref(),
            EventBody::IntentVerdict(p) => p.gap_task_id.as_ref(),
            EventBody::PlanReady(_) | EventBody::MemorySaved(_) | EventBody::RunStarted(_) => None,
        }
    }

    /// 这条事件涉及哪个 Agent（时间线按人筛用）
    pub fn agent_ref(&self) -> Option<&AgentId> {
        match self {
            EventBody::AgentStatus(p) => Some(&p.agent_id),
            EventBody::AgentMessage(p) => Some(&p.agent_id),
            EventBody::ToolCall(p) => Some(&p.agent_id),
            EventBody::TaskDispatched(p) => Some(&p.to),
            EventBody::ApprovalRequested(p) => p.agent_id.as_ref(),
            EventBody::WorkspaceSnapshot(p) => Some(&p.agent_id),
            EventBody::ClarifyRequested(p) => Some(&p.agent_id),
            EventBody::Error(p) => p.agent_id.as_ref(),
            _ => None,
        }
    }
}

/* ================================================================== *
 * 3. 信封
 * ================================================================== */

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Event {
    pub id: EventId,
    /// run 内单调递增（从 1 开始），用于全序回放
    pub seq: u64,
    /// epoch ms
    pub ts: i64,
    /// "agent:planner" | "user:me" | "system:scheduler"
    pub origin: ActorId,
    /// 定向回投地址；广播事件省略
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<ActorId>,
    /// 一次「帮我做 X」全程共用；排障与回放的唯一切入点
    pub correlation: RunId,
    /// 因果链：哪条事件直接导致了这条
    #[serde(skip_serializing_if = "Option::is_none")]
    pub causation: Option<EventId>,
    pub v: u8,
    #[serde(flatten)]
    pub body: EventBody,
}

impl Event {
    pub fn kind(&self) -> &'static str {
        self.body.kind()
    }

    pub fn visual_effect(&self) -> VisualEffect {
        self.body.visual_effect()
    }
}

/* ================================================================== *
 * 4. 画面反应
 * ================================================================== */

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AvatarReaction {
    /// 换姿态
    PostureChange,
    /// 变色
    Tint,
    /// 头顶状态标记
    HeadBadge,
    /// 气泡/字幕
    Bubble,
    /// 欢呼
    Celebrate,
    /// 重做
    Rework,
    /// 脑部高亮
    GlowBrain,
    /// 红色告警
    Alarm,
    /// 卡片出现
    CardSpawn,
    /// 卡片飞行
    CardFly,
    /// 进度条
    ProgressBar,
}

#[derive(Debug, Clone, Copy)]
pub struct VisualEffect {
    pub reactions: &'static [AvatarReaction],
    /// 优先级高的效果可打断低优先级动画，避免动画打架
    pub priority: u8,
    /// 是否允许在 3D 层丢弃（高频事件降采样用）
    pub coalescable: bool,
}

impl VisualEffect {
    const fn new(reactions: &'static [AvatarReaction], priority: u8, coalescable: bool) -> Self {
        VisualEffect {
            reactions,
            priority,
            coalescable,
        }
    }
}

/* ================================================================== *
 * 5. 契约自检
 * ================================================================== */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entity::{AgentState, Severity, TaskState};

    fn sample_status() -> EventBody {
        EventBody::AgentStatus(AgentStatusPayload {
            agent_id: AgentId::from_raw("agent:researcher"),
            state: AgentState::Working,
            previous: Some(AgentState::Thinking),
            task_id: Some(TaskId::from_raw("t_1")),
            progress: Some(0.4),
            detail: Some("正在检索 12 个数据源".into()),
        })
    }

    #[test]
    fn envelope_flattens_type_and_payload_into_one_object() {
        let e = Event {
            id: EventId::from_raw("evt_1"),
            seq: 7,
            ts: 1763099633128,
            origin: "agent:planner".into(),
            target: Some("agent:researcher".into()),
            correlation: RunId::from_raw("run_1"),
            causation: None,
            v: PROTOCOL_VERSION,
            body: sample_status(),
        };
        let v: serde_json::Value = serde_json::to_value(&e).unwrap();

        // 关键形状：type/payload 与信封字段**平铺在同一层**
        assert_eq!(v["type"], "agent.status");
        assert_eq!(v["seq"], 7);
        assert_eq!(v["origin"], "agent:planner");
        assert_eq!(v["payload"]["state"], "working");
        assert_eq!(v["payload"]["progress"], 0.4);
        assert_eq!(v["payload"]["agentId"], "agent:researcher");
        assert!(v.get("causation").is_none(), "空可选字段不该出现在 JSON 里");

        // 再反序列化回来，必须一模一样（回放依赖这一点）
        let back: Event = serde_json::from_value(v).unwrap();
        assert_eq!(back, e);
    }

    #[test]
    fn every_kind_round_trips() {
        let cases: Vec<EventBody> = vec![
            sample_status(),
            EventBody::TaskUpdated(TaskUpdatedPayload {
                task_id: TaskId::from_raw("t_1"),
                progress: Some(0.5),
                note: None,
                partial_artifacts: vec![],
                eta_ms: None,
            }),
            EventBody::TaskRejected(TaskRejectedPayload {
                task_id: TaskId::from_raw("t_1"),
                reason: "内容单薄".into(),
                issues: vec![ReviewIssue {
                    criterion_id: Some("r2".into()),
                    severity: Severity::Major,
                    message: "缺口径".into(),
                    suggestion: Some("补数据来源".into()),
                }],
                score: Some(58.0),
                will_retry: true,
            }),
            EventBody::ApprovalResolved(ApprovalResolvedPayload {
                approval_id: ApprovalId::from_raw("apv_1"),
                task_id: Some(TaskId::from_raw("t_1")),
                decision: ApprovalDecision::Approved,
                by: "user:me".into(),
                grant: Some(ApprovalGrant::Once),
                note: None,
            }),
            EventBody::Error(ErrorPayload {
                scope: "tool".into(),
                code: "E_TIMEOUT".into(),
                message: "超时".into(),
                retryable: true,
                task_id: None,
                agent_id: None,
                tool_call_id: None,
            }),
            EventBody::IntentVerdict(IntentVerdictPayload {
                run_id: RunId::from_raw("r_1"),
                ok: Some(false),
                verdict: "gap".into(),
                reason: "少一条来源".into(),
                missing: vec!["没给出来源链接".into()],
                verifier: "llm".into(),
                duration_ms: 3200,
                gap_task_id: None,
            }),
        ];
        for body in cases {
            let json = serde_json::to_string(&body).unwrap();
            let back: EventBody = serde_json::from_str(&json).unwrap();
            assert_eq!(back, body, "round-trip 失败：{json}");
        }
    }

    #[test]
    fn kind_names_match_ts_contract_exactly() {
        // 类型名一旦漂移，前端的 switch 就会静默走进 default 分支 —— 极难排查
        assert_eq!(sample_status().kind(), "agent.status");
        let n = EventBody::TaskDispatched(TaskDispatchedPayload {
            task_id: TaskId::from_raw("t1"),
            to: AgentId::from_raw("a1"),
            attempt: 1,
            summary: "s".into(),
            acceptance: vec![],
            deadline_at: None,
            context_digest: None,
        });
        assert_eq!(n.kind(), "task.dispatched");
        assert!(ALL_EVENT_KINDS.contains(&"approval.resolved"));
        assert_eq!(
            EventBody::IntentVerdict(IntentVerdictPayload {
                run_id: RunId::from_raw("r1"),
                ok: None,
                verdict: "unknown".into(),
                reason: "端点故障".into(),
                missing: Vec::new(),
                verifier: "llm".into(),
                duration_ms: 0,
                gap_task_id: None,
            })
            .kind(),
            "intent.verdict"
        );
        assert_eq!(
            ALL_EVENT_KINDS.len(),
            24,
            "加事件必须同步 ALL_EVENT_KINDS，否则前端穷尽映射会静默漏一个"
        );
    }

    #[test]
    fn task_state_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&TaskState::Rejected).unwrap(),
            "\"rejected\""
        );
    }
}
