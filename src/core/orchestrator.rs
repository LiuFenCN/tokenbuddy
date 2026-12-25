//! 主助理 = planner + dispatcher + reviewer。
//!
//! 它做四件事，顺序固定：
//!  1. **拆图**：拿到任务 DAG，先校验（无环、无悬空依赖），再落库
//!  2. **派活**：按依赖波次调度，同一个人一次只领一件（`max_per_agent`）
//!  3. **验收**：硬校验 + 软校验，不过就打回，**带意见**重做
//!  4. **汇报**：聚合成人话，同时落一条 `memory.saved` 给 L1 记忆层
//!
//! 三条刻意写死的规则：
//!
//! - **打回不重头来**：`prior_issues` 会传回执行器，第二版只补缺口，不推倒重写。
//! - **`attempts` 以派活动作为准**，不在 rejected 里自增。把"重做次数"和
//!   "尝试次数"混成一个数，这两个概念就永远分不开了。
//! - **超过 `max_attempts` 就升级人工**，绝不无限重试。这是防烧钱的唯一硬闸门。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;

use crate::bus::{BusError, EventBus, EventDraft};
use crate::core::cancel::CancelToken;
use crate::core::deliverable::{
    DeliverableDoc, DeliverableSection, DeliverableSink, DeliverableStats,
};
use crate::core::intent::{IntentInput, IntentReviewer, IntentTaskBrief, IntentVerdict};
use crate::core::memory::{self, FactCell, MemoryDraft, FACT_KEEP_ROWS};
use crate::core::planner::{
    AskRequest, PlanContext, PlanDraft, PlanError, PlanStep, Planner, PriorTurn, TaskDraft,
};
use crate::core::recon::{render as render_recon, ReconRequest, ReconSource};
use crate::core::review::{run_hard_checks, SoftReviewInput, SoftReviewer};
use crate::domain::entity::{
    AcceptanceCriterion, Agent, AgentId, AgentState, Artifact, MemoryKind, MemoryScope,
    ReviewIssue, Task, TaskId, TaskState, MAX_ATTEMPTS,
};
use crate::domain::event::{
    AgentMessagePayload, AgentStatusPayload, ClarifyRequestedPayload, ClarifyResolvedPayload,
    ClarifyScope, DeliverableSavedPayload, Event, EventBody, IntentVerdictPayload,
    MemorySavedPayload, PlanReadyPayload, RunCancelledPayload, RunStartedPayload,
    TaskBlockedPayload, TaskCompletedPayload, TaskCreatedPayload, TaskDispatchedPayload, TaskFailedPayload,
    TaskRejectedPayload, TaskUpdatedPayload,
};
use crate::domain::ids::{actor_system, actor_user, ClarifyId, MemoryId, RunId};
use crate::domain::reducer::BoardState;
use crate::runtime::{
    AgentRuntime, ApprovalBroker, ClarifyBroker, ClarifyRequest, Emitter, RunRequest, RuntimeError,
    TeammateStatus,
};
use crate::store::RecallLogEntry;

/// 拆解前侦察的超时上限。
///
/// 300ms：本地两层目录 + 最多三个文件头，正常在 10ms 量级；给到 300ms 是
/// 为了兜住网络盘与杀软扫描。超时按"没采到"处理 —— 拆解不值得为现场等第二次。
const RECON_TIMEOUT: Duration = Duration::from_millis(300);

/// 意图验收的超时上限。
///
/// 20s：够一次本地大杯模型往返，又不至于让"判定"把已经跑完的轮次挂在汇报前。
/// 超时 = Unknown，汇报里不许出现"已解决"。
const INTENT_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, thiserror::Error)]
pub enum OrchestratorError {
    #[error("总线出错：{0}")]
    Bus(#[from] BusError),
    #[error("拆任务失败：{0}")]
    Plan(#[from] PlanError),
    #[error("任务图不合法（未派出一条事件）：{0}")]
    BadPlan(String),
    #[error("Agent {0} 没有可用的执行器")]
    NoRuntime(String),
}

#[derive(Debug, Clone)]
pub struct TaskSummary {
    pub id: TaskId,
    pub title: String,
    /// 原始目标。待办清单要靠它续跑：只有标题重跑会丢细节。
    pub goal: String,
    pub state: TaskState,
    pub assignee: Option<AgentId>,
    pub attempts: u32,
    pub score: Option<f64>,
}

/// 一轮的输入。用结构体而不是一串位置参数 ——
/// `run(input, None, vec![])` 这种调用会让人永远记不清第二个 `None` 是什么。
#[derive(Debug, Clone)]
pub struct RunTurn {
    pub input: String,
    /// 属于哪个会话。`None` = 一次性任务（老行为）
    pub session_id: Option<String>,
    pub history: Vec<PriorTurn>,
    /// 跨会话经验（项目级，旧 → 新）
    pub lessons: Vec<String>,
    /// 这一轮的召回对账单：池里每条经验的得分与是否真被注入。
    /// run 开始时落 `memory_recalls` 表 —— 调排序权重全靠它，缺了就是盲调。
    /// `Default`/demo/单测留空即可，不落任何行。
    pub recalls: Vec<RecallLogEntry>,
    /// 这一轮的停止信号。`Default` 是永不触发 —— demo / 单测 / `run()` 不用关心这件事
    pub cancel: CancelToken,
}

#[derive(Debug)]
pub struct RunReport {
    pub run_id: RunId,
    pub tasks: Vec<TaskSummary>,
    pub events: u64,
    pub rejections: u32,
    pub approvals_asked: u32,
    pub approvals_resolved: u32,
    pub duration_ms: u64,
    pub cost_usd: f64,
    /// 这一轮问了用户几次（0 或 1；上限见 [`Orchestrator::max_clarify`]）
    pub asked: u32,
    /// 被用户叫停了。和"跑失败"是两回事：这里任务没出错，是人不想等了
    pub cancelled: bool,
    pub summary: String,
    /// 这一轮有没有解决用户那句话。`None` = 没判（取消/闲聊/未接判定器）。
    /// `Some(Unknown)` 与 `None` 不同：前者是"判过但判不了"，汇报措辞不一样。
    pub intent: Option<IntentVerdict>,
}

impl RunReport {
    pub fn all_done(&self) -> bool {
        !self.tasks.is_empty() && self.tasks.iter().all(|t| t.state == TaskState::Done)
    }

    pub fn had_rework(&self) -> bool {
        self.rejections > 0
    }
}

struct Slot {
    task: Task,
    prior_issues: Vec<ReviewIssue>,
    score: Option<f64>,
    /// 已交付任务的结论。给下游看，不是给用户看 —— 少了它，拆成两步的活
    /// 第二步只能拿到一句"上一步做完了"，写文件时没有内容可写，只能反问。
    summary: Option<String>,
}

#[derive(Debug)]
struct CsvTemplate {
    path: String,
    columns: Vec<String>,
}

impl CsvTemplate {
    // 整句匹配：输入文件、例子、否定、附加数据要求或第二项动作都不能被截成写入授权。
    fn requested(input: &str) -> Option<Self> {
        static GOAL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"(?ix)\A(?:请\s*)?(?:创建|新建|生成|create\s+)\s*([\p{L}\p{N}_-]+\.csv)\s*[,，]?\s*(?:with\s+headers?\s+|(?:仅含|只含)?表头\s*(?:为|是|[:：])\s*)([\p{L}_][\p{L}\p{N}_]*(?:\s*[,，、]\s*[\p{L}_][\p{L}\p{N}_]*)*)[。.]?\z").unwrap()
        });
        if input.len() > 2048 { return None; }
        let c = GOAL.captures(input.trim())?;
        let path = c[1].to_owned();
        let stem = path.split('.').next()?.to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT")).is_some_and(|n| n.len() <= 3 && n.chars().all(char::is_numeric)) {
            return None;
        }
        let columns: Vec<_> = c[2].split([',', '，', '、']).map(|s| s.trim().to_owned()).collect();
        if path.len() > 128 || columns.len() > 32 || columns.iter().any(|s| s.len() > 120) { return None; }
        Some(Self { path, columns })
    }
}

fn repair_allowed(slots: &[Slot], events: &[Event]) -> bool {
    !slots.is_empty() && slots.iter().all(|s| s.task.state == TaskState::Done)
        && !events.iter().any(|e| match &e.body {
            EventBody::ApprovalResolved(p) => p.decision != crate::domain::event::ApprovalDecision::Approved,
            EventBody::TaskCompleted(p) => p.result.denied,
            EventBody::TaskDenied(_) | EventBody::TaskBlocked(_) | EventBody::TaskFailed(_) | EventBody::RunCancelled(_) => true,
            _ => false,
        })
}

/// 单个任务执行完的结果（内部用）
struct TaskExecution {
    state: TaskState,
    attempts: u32,
    score: Option<f64>,
    issues: Vec<ReviewIssue>,
    cost_usd: f64,
    summary: Option<String>,
}

pub struct Orchestrator {
    bus: Arc<EventBus>,
    planner: Arc<dyn Planner>,
    reviewer: Arc<dyn SoftReviewer>,
    broker: Arc<dyn ApprovalBroker>,
    clarifier: Arc<dyn ClarifyBroker>,
    runtimes: HashMap<AgentId, Arc<dyn AgentRuntime>>,
    agents: Vec<Agent>,
    pass_score: f64,
    max_per_agent: usize,
    max_attempts: u32,
    /// 托管模式（目标模式）：整轮跑完后由意图复核器判一次，缺口自动变成返工任务。
    /// 只多一层"复核→返工"，不改变单任务自身的验收重试。
    steward: bool,
    /// 一波里同时跑几个任务。默认 3。
    ///
    /// 为什么不等于岗位数：一波 6 个任务同时开跑，就是 6 个模型请求同时打出去
    /// —— 免费档直接 429，本地小模型则把显存挤爆。Codex 的 `max_threads`
    /// 是同一个考虑，只是它的默认值（6）是按更强模型给的。
    /// 串行不是安全选择：多任务本来就是"并行省时间"才拆的，1 就等于不拆。
    max_parallel: usize,
    /// 一轮里最多反问几次。**硬上限，不是可调参数** ——
    /// 没有它，一个含糊的需求能被"我还有个问题"拖成无限对话，
    /// 而每一次追问都是一次真实的人在等待。
    max_clarify: u32,
    /// 交付文档落盘适配器。`None` = 不落盘也不发对应事件（demo / 无工作区的场景）。
    /// 用 trait 而不是在这里直接 `std::fs::write`：core 层不该知道磁盘长什么样。
    deliverables: Option<Arc<dyn DeliverableSink>>,
    /// 长期事实单元格。`None` = 写完不刷新缓存（单测/demo 不关心"下一轮立刻可见"）。
    facts: Option<Arc<FactCell>>,
    /// 拆解前的只读侦察。`None` = 不侦察（demo / 单测 / `HARNESS_RECON=off`）。
    /// 和 `deliverables` 同一条分层理由：core 不认识磁盘，实现由 serve 注入。
    recon: Option<Arc<dyn ReconSource>>,
    /// 意图级验收。`None` = 不判（demo / 单测 / `HARNESS_INTENT=off`）。
    intent: Option<Arc<dyn IntentReviewer>>,
    /// 项目自己的工程约定（`AGENTS.md`）。`None` = 不注入。
    project_notes: Option<Arc<dyn crate::core::notes::ProjectNotes>>,
    /// Agent 的计划板（`update_plan` 往哪儿写）。`None` = 只能看见步骤，登记不了。
    plan: crate::core::plan::PlanSlot,
}

/// 分批并发：一次最多 `limit` 个 future 同时被 poll。
///
/// 不用信号量：这个位置只在"一波派活"里用一次，分批就够，也不用担心
/// 某个长任务一直占着名额把后面的饿死 —— 批与批之间是严格顺序的。
///
/// 顺序保证：返回值与传入时的下标一一对应，调用方按 `zip(batch)` 回填，
/// 不能因为分批而错位。
async fn bounded_join<F, T>(futs: Vec<F>, limit: usize) -> Vec<T>
where
    F: std::future::Future<Output = T>,
{
    let limit = limit.max(1);
    let mut rest = futs;
    let mut out = Vec::with_capacity(rest.len());
    while !rest.is_empty() {
        let take = limit.min(rest.len());
        let chunk: Vec<F> = rest.drain(..take).collect();
        out.extend(join_all(chunk).await);
    }
    out
}

/// 把未完成工作项渲染成一段 prompt。抽成自由函数是为了能单测：
/// 注入文本的措辞错了，模型就会把"接着上次"理解成别的事，而这条链上没有编译器帮忙。
fn render_open_work(items: &[crate::store::WorkItemRow]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = items
        .iter()
        .take(10)
        .map(|w| {
            let state = match w.state.as_str() {
                "doing" => "在做",
                "blocked" => "阻塞",
                "waiting_human" => "等人",
                _ => "待办",
            };
            let due = w
                .due_at
                .map(|d| {
                    format!(
                        "，到期 {}",
                        chrono::DateTime::<chrono::Local>::from(
                            std::time::UNIX_EPOCH
                                + std::time::Duration::from_millis(d.max(0) as u64),
                        )
                        .format("%Y-%m-%d")
                    )
                })
                .unwrap_or_default();
            let owner = if w.owner_agent.is_empty() {
                "未指定"
            } else {
                &w.owner_agent
            };
            format!("- [{state}] {}（id {}，负责人 {owner}{due}）", w.title, w.id)
        })
        .collect();
    format!(
        "\n## 这个项目还没做完的事（work_items）\n{}\n用户说「接着上次」「那个做完了吗」时，先按这段认事；\
         做完用 `work.done` 带 id 收工，不要重复登记同一件事。\n",
        lines.join("\n")
    )
}
impl Orchestrator {
    /// 会话所属项目。查不到就 `None`（一次性任务 / 旧数据）。
    fn project_of_session(&self, session_id: Option<&str>) -> Option<String> {
        let sid = session_id?;
        self.bus
            .with_store(|s| s.sessions(500))
            .unwrap_or_default()
            .into_iter()
            .find(|s| s.id == sid)
            .map(|s| s.project)
            .filter(|p| !p.trim().is_empty())
    }

    pub fn new(
        bus: Arc<EventBus>,
        planner: Arc<dyn Planner>,
        reviewer: Arc<dyn SoftReviewer>,
    ) -> Self {
        Orchestrator {
            bus,
            planner,
            reviewer,
            broker: Arc::new(crate::runtime::NoHandlerBroker),
            clarifier: Arc::new(crate::runtime::AssumeBroker),
            runtimes: HashMap::new(),
            agents: Vec::new(),
            pass_score: 75.0,
            max_per_agent: 1,
            max_attempts: MAX_ATTEMPTS,
            steward: false,
            max_parallel: 3,
            max_clarify: 1,
            deliverables: None,
            facts: None,
            recon: None,
            intent: None,
            project_notes: None,
            plan: None,
        }
    }

    /// 挂上计划板。挂上之后 `update_plan` 才能把步骤登记进会话待办；
    /// 不挂也不影响干活，工具会自己说明为什么没登记。
    pub fn with_plan_board(mut self, board: Arc<dyn crate::core::plan::PlanBoard>) -> Self {
        self.plan = Some(board);
        self
    }

    /// 项目事实 + 项目说明，合成一段注入文本。
    ///
    /// 为什么合成一个字符串：`RunTurn` 有 25 处字面量，加字段等于全仓改一遍；
    /// 而 `project_facts` 本来就同时喂给 planner 和执行器，接在它后面就两处都有了。
    fn project_block(&self, project: Option<&str>) -> String {
        let mut facts = project
            .map(|p| {
                let rows = self
                    .bus
                    .with_store(|s| s.list_project_facts(p, 12))
                    .unwrap_or_default();
                memory::project_fact_block(p, &rows)
            })
            .unwrap_or_default();
        // 项目自己的工程约定（`AGENTS.md`）。读不到就是空串，不拦这一轮。
        if let Some(notes) = &self.project_notes {
            let block = notes.block(project);
            if !block.trim().is_empty() {
                tracing::info!(
                    "项目说明注入：{} 字（项目 {}）",
                    block.chars().count(),
                    project.unwrap_or("根")
                );
                facts.push_str(&block);
            }
        }
        facts.push_str(&self.open_work_block(project));
        facts
    }

    /// 未完成工作项注入：用户说「接着上次那个」时，模型得先知道"那个"是什么。
    ///
    /// 只注入**标题 + id + 状态 + 到期**，不注入正文：正文长，且这里的作用是
    /// 让模型认得出是哪件事、能用 `work.done` 收工，不是让它重读一遍需求。
    /// `suggested` 是等待人决策的提案，不进执行上下文；没接受的事不能被当成已批准任务。
    /// 没有可执行项就返回空串，不占 prompt。
    fn open_work_block(&self, project: Option<&str>) -> String {
        let key = project.unwrap_or("");
        let mut items = self
            .bus
            .with_store(|s| s.work_items(Some(key), Some("doing"), 6))
            .unwrap_or_default();
        items.extend(
            self.bus
                .with_store(|s| s.work_items(Some(key), Some("todo"), 6))
                .unwrap_or_default(),
        );
        items.extend(
            self.bus
                .with_store(|s| s.work_items(Some(key), Some("blocked"), 6))
                .unwrap_or_default(),
        );
        items.extend(
            self.bus
                .with_store(|s| s.work_items(Some(key), Some("waiting_human"), 6))
                .unwrap_or_default(),
        );
        // 这段字符串会同时进主助理和子 Agent 的 prompt，所以只放**公司级**工作项
        // （dept 为空）。部门内部的单子留给他们自己的 `work.list` —— 那个入口按部门过滤。
        items.retain(|w| w.dept.trim().is_empty());
        let block = render_open_work(&items);
        if !block.is_empty() {
            tracing::info!("未完成工作项注入：{} 条（项目 {}）", items.len().min(10), key);
        }
        block
    }

    /// 挂上项目说明。挂上之后，每轮都会把 `AGENTS.md` 里的约定接在项目事实后面，
    /// 一起交给拆解器和执行器。
    ///
    /// 它**不是用户指令**：渲染时已写明"与用户本轮要求冲突以用户为准"。

    pub fn with_project_notes(
        mut self,
        notes: Arc<dyn crate::core::notes::ProjectNotes>,
    ) -> Self {
        self.project_notes = Some(notes);
        self
    }

    /// 挂上意图级验收。挂上之后，每轮跑完会在汇报前多一次判定：
    /// 用户那句话到底被解决了吗。
    ///
    /// **它不改变任务状态**：Gap 只让汇报多说一句实话，不改验收、不触发打回。
    pub fn with_intent_reviewer(mut self, reviewer: Arc<dyn IntentReviewer>) -> Self {
        self.intent = Some(reviewer);
        self
    }

    /// 挂上拆解前侦察。挂上之后，每一轮的 planner 都会先看到工作区的
    /// 一层半现场（目录 + 用户点名文件的头部）。
    ///
    /// **它只影响拆解质量，不影响验收**：采不到就是空段落，plan 照常拆。
    pub fn with_recon(mut self, src: Arc<dyn ReconSource>) -> Self {
        self.recon = Some(src);
        self
    }

    /// 跑一次侦察并渲染成段落。失败一律降级成空串。
    ///
    /// 不伪造 `tool.call`：侦察不是模型调用的工具，造一条等于审计说谎
    /// （README 踩坑 20：事件流是"发生了什么"，不是"看起来发生了什么"）。
    async fn recon_snapshot(&self, run: &RunId, user_input: &str) -> String {
        let Some(src) = &self.recon else {
            return String::new();
        };
        let snap =
            match tokio::time::timeout(RECON_TIMEOUT, src.snapshot(ReconRequest::new(user_input)))
                .await
            {
                Ok(s) => s,
                Err(_) => {
                    tracing::warn!(
                        "侦察超时（{}ms），本轮按「没有现场」拆解",
                        RECON_TIMEOUT.as_millis()
                    );
                    return String::new();
                }
            };
        if snap.tree.is_empty() && snap.files.is_empty() {
            // 采集失败时 note 里有人话，仍然交给 planner —— "现场未知"
            // 和"工作区是空的"是两件事，不能都表现成后者。
            return render_recon(&snap);
        }
        let detail = format!(
            "正在看一眼工作区：{} 项 / {} 个文件",
            snap.tree.len(),
            snap.files.len()
        );
        if let Err(e) = self.emit(
            run,
            EventBody::AgentStatus(AgentStatusPayload {
                agent_id: AgentId::from_raw("main"),
                state: AgentState::Thinking,
                previous: None,
                task_id: None,
                progress: None,
                detail: Some(detail),
            }),
        ) {
            tracing::warn!("侦察状态发不出去（不影响本轮）：{e}");
        }
        render_recon(&snap)
    }

    /// 挂上事实层缓存。挂上之后，plan 里带回来的 `remember[]` 会在"拆完图、
    /// 还没派活"那个检查点落库，并立刻刷新缓存（下一轮 prompt 就见得到）。
    pub fn with_facts(mut self, cell: Arc<FactCell>) -> Self {
        self.facts = Some(cell);
        self
    }

    /// 判"用户那句话被解决了吗"。永不失败：异常一律 `Unknown`。
    async fn verify_intent(
        &self,
        run: &RunId,
        user_input: &str,
        slots: &[Slot],
        tasks: &[TaskSummary],
        events: &[Event],
        asked: u32,
        project: Option<&str>,
        csv_baseline: Option<&super::intent_evidence::CsvBaseline<'_>>,
        text_baseline: Option<&super::intent_evidence::TextBaseline<'_>>,
    ) -> (IntentVerdict, &'static str) {
        let skip = |reason: &str| (IntentVerdict::Skipped { reason: reason.into() }, "intent");
        let Some(reviewer) = &self.intent else {
            return skip("本轮没有接意图验收器");
        };
        if tasks.is_empty() {
            return skip("没有任务可判");
        }
        if tasks.iter().any(|t| matches!(t.state, TaskState::Denied | TaskState::Blocked)) {
            let missing = tasks.iter()
                .filter(|t| matches!(t.state, TaskState::Denied | TaskState::Blocked))
                .map(|t| format!("{}：{}", t.title, state_label(t.state)))
                .collect();
            return (IntentVerdict::Gap { reason: "本轮有未执行的步骤，不计为交付".into(), missing }, "task-state");
        }
        if tasks.iter().all(|t| t.state == TaskState::Failed) {
            return skip("任务全部失败，汇报里已说明");
        }

        if let Some(verdict) = super::intent_evidence::verify_edit(
            self.deliverables.as_deref(), run, project, user_input, events,
            asked == 0 && tasks.iter().all(|t| t.state == TaskState::Done),
        ) {
            return (verdict, "edit-evidence");
        }
        let had_tool = events
            .iter()
            .any(|e| matches!(&e.body, EventBody::ToolCall(_)));
        // 登记与写前快照只用于定位，不是证据。运行报告、shell 全盘快照均不参与。
        let claims = events.iter().flat_map(|e| match &e.body {
            EventBody::TaskCompleted(p) => p.result.artifacts.iter()
                .filter(|a| a.kind == crate::domain::entity::ArtifactKind::File)
                .map(|a| a.value.as_str()).collect::<Vec<_>>(),
            EventBody::WorkspaceSnapshot(p) if p.reason.starts_with("fs.write:") || p.reason.starts_with("fs.edit:") =>
                p.paths.iter().map(String::as_str).collect(),
            _ => Vec::new(),
        });
        let evidence = super::intent_evidence::gather(self.deliverables.as_deref(), project, user_input, claims);
        if let Some(gap) = evidence.gap() {
            return (gap, "artifact-evidence");
        }
        let single_main = tasks.len() == 1
            && tasks[0]
                .assignee
                .as_ref()
                .map(|a| a.as_str() == "main")
                .unwrap_or(false);
        if single_main && !had_tool && evidence.files.is_empty() && evidence.unverified.is_empty() {
            // 闲聊/常识直答：判它属于仪式，还多花一次模型往返。
            return skip("主助理直答，没动手也没交付");
        }

        let briefs: Vec<IntentTaskBrief> = slots
            .iter()
            .map(|s| IntentTaskBrief {
                title: s.task.title.clone(),
                summary: s.summary.clone().unwrap_or_default(),
                state: state_label(s.task.state).to_string(),
            })
            .collect();
        let input = IntentInput {
            input: user_input,
            tasks: &briefs,
            files: &evidence.files,
            unverified: &evidence.unverified,
            csv_input: csv_baseline.zip(self.deliverables.as_deref()).map(|(b, s)| b.compare(s)),
            text_input: text_baseline.zip(self.deliverables.as_deref()).map(|(b, s)| b.compare(s)),
            asked,
        };
        let verdict = match tokio::time::timeout(INTENT_TIMEOUT, reviewer.verify(input)).await {
            Ok(v) => v,
            Err(_) => IntentVerdict::Unknown {
                reason: format!("判定超时（{}s）", INTENT_TIMEOUT.as_secs()),
            },
        };
        (verdict, reviewer.verifier())
    }

    /// 把 plan 里带回来的长期事实写进库。
    ///
    /// **失败只警告不炸轮**：记忆是锦上添花，记不住不该让这一轮干不成活。
    /// 但顺序不能反：写在派活之前，这一轮如果中途被叫停，至少"用户明确要求
    /// 记住的东西"已经落下来了。
    fn persist_facts(&self, run: &RunId, drafts: &[MemoryDraft], at: i64, project: Option<&str>) {
        self.save_facts(Some(run), drafts, at, project);
    }

    /// 把一组事实草案落库（公开版）。
    ///
    /// `run = None` 用于**会话压缩前的抢救**：那一轮的 run 早就结束了，
    /// 这些事实是从旧轮次里捞回来的，没有"属于哪个 run"可言。
    ///
    /// `project = Some(main)` 时，`kind=project` 的事实写成 **项目事实**
    /// （scope_ref = `project:main`），只在该项目里注入；环境类事实仍然全局。
    pub fn save_facts(
        &self,
        run: Option<&RunId>,
        drafts: &[MemoryDraft],
        at: i64,
        project: Option<&str>,
    ) {
        if drafts.is_empty() {
            return;
        }
        let mut saved: Vec<String> = Vec::new();
        if !drafts.is_empty() {
            tracing::info!("事实写入请求 {} 条（项目 {:?}）", drafts.len(), project);
        }
        let rows = match self.bus.with_store(|s| {
            // 判重要看全量事实，不能只看注入预算里的 32 条；否则老项目事实
            // 被挤出前 32 后，换个说法又能存第二份。
            let mut existing = s.list_facts(512).unwrap_or_default();
            // `list_facts` 为了跨项目注入安全，刻意排除了 `project:%`；
            // 但“本项目内判重”必须把本项目事实也带上，否则同一个口令
            // 换个说法就能在同一个桶里存两条。
            if let Some(p) = project {
                if let Ok(project_rows) = s.list_project_facts(p, 512) {
                    existing.extend(project_rows);
                }
            }
            let mut pool = crate::core::tidy::pool_chars(&existing);
            for d in drafts {
                // 拆解器那头已经 vet 过一次，这里再来一次：PlanDraft 可能是
                // 测试/别的 planner 造出来的，写库是最后一道闸，不该信任上游。
                let text = match memory::vet(&d.text) {
                    Ok(t) => t,
                    Err(r) => {
                        tracing::warn!("丢弃一条事实：{}（原文：{}）", r.reason(), d.text);
                        continue;
                    }
                };
                // 预算护栏：超过注入预算时**仍然落库**，只在日志里说明。
                // 以前这里直接 `continue`，真机上导入的几条超长项目事实把池子
                // 撑到 5169 字（上限 2800）后，任何新事实都被拒，用户却只看到
                // 「好，记下了」——数据丢了还骗人。注入侧本来就有
                // `FACT_BLOCK_CHARS` 裁剪，存储层不该替它丢数据。
                if pool + text.chars().count() > crate::core::tidy::FACT_POOL_CHARS {
                    tracing::warn!(
                        "事实池已超注入预算（{} 字 / 上限 {}），这条仍会落库，注入时按预算裁剪：{}",
                        pool,
                        crate::core::tidy::FACT_POOL_CHARS,
                        text
                    );
                }
                // 写入前再查一次"包含":小模型常把同一件事换个说法再存一遍
                // （「D:\Notes\Obsidian」与「Obsidian 库的路径是 D:\Notes\Obsidian。」），
                // `put_fact` 的判重是相似度，盖不住这种一边倒的包含关系。
                // 只挡"新的这条完全被旧的盖住"；旧条被新条盖住（新条信息更多）
                // 照存，留给整理轮合并。
                let covered = existing.iter().any(|r| {
                    let len = |s: &str| s.chars().filter(|c| !c.is_whitespace()).count();
                    // 只有"新条更短、且几乎整条被旧条盖住"才当重复；新条信息
                    // 更全时照存，留给整理轮合并（别把详版挡在门外）。
                    (len(&text) <= len(&r.body)
                        && crate::core::tidy::containment(&text, &r.body)
                            >= crate::core::tidy::CONTAIN_RATIO)
                        // 换个说法（“这个项目”→“本项目”、“是”→“为”）长度会变，
                        // 但 Dice 仍然很高：这种也是同一条，不该存两份。
                        || crate::core::tidy::near_duplicate(&text, &r.body)
                });
                if covered {
                    tracing::info!("这条已经记过（包含度足够），不重复存：{text}");
                    continue;
                }
                tracing::info!("事实待落库：kind={} text={}", d.kind.as_str(), text);
                let id = format!("mem_{}", uuid::Uuid::now_v7().simple());
                let saved_row = if d.kind == memory::FactKind::Project {
                    match project {
                        Some(p) => {
                            s.put_project_fact(&id, p, d.kind.as_str(), &text, false, run, at)
                        }
                        None => s.put_fact(&id, d.kind.as_str(), &text, false, run, at),
                    }
                } else {
                    s.put_fact(&id, d.kind.as_str(), &text, false, run, at)
                };
                match saved_row {
                    Ok(v) if !v.duplicated => {
                        tracing::info!("事实已落库：{id} / {text}");
                        pool += text.chars().count();
                        saved.push(text.clone());
                    }
                    Ok(_) => tracing::info!("事实被判重，没落库：{text}"),
                    Err(e) => tracing::warn!("事实落库失败（{id}）：{e}"),
                }
            }
            s.list_facts(FACT_KEEP_ROWS)
        }) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!("事实层重读失败（不影响本轮）：{e}");
                Vec::new()
            }
        };
        if !saved.is_empty() {
            tracing::info!("记住 {} 条事实：{}", saved.len(), saved.join(" / "));
        }
        if let Some(cell) = &self.facts {
            if !rows.is_empty() || !saved.is_empty() {
                cell.replace(rows);
            }
        }
    }

    /// 挂上交付物落盘。不挂就完全跳过这一环，事件流里也不会出现 `deliverable.saved`。
    pub fn with_deliverables(mut self, sink: Arc<dyn DeliverableSink>) -> Self {
        self.deliverables = Some(sink);
        self
    }

    pub fn with_agent(mut self, agent: Agent) -> Self {
        self.agents.push(agent);
        self
    }

    pub fn with_runtime(mut self, id: AgentId, rt: Arc<dyn AgentRuntime>) -> Self {
        self.runtimes.insert(id, rt);
        self
    }

    /// 默认是 [`crate::runtime::NoHandlerBroker`]（拒绝），必须显式换成有人处理才生效。
    pub fn with_broker(mut self, broker: Arc<dyn ApprovalBroker>) -> Self {
        self.broker = broker;
        self
    }

    /// 默认是 [`crate::runtime::AssumeBroker`]（不问，直接按假设干），
    /// 换成 [`crate::runtime::UiClarifyBroker`] 才会真的停下来等人回话。
    pub fn with_clarifier(mut self, c: Arc<dyn ClarifyBroker>) -> Self {
        self.clarifier = c;
        self
    }

    pub fn with_pass_score(mut self, s: f64) -> Self {
        self.pass_score = s;
        self
    }

    /// 同一个 Agent 同时最多接几件活，默认 1。
    ///
    /// 人不能一边写稿一边查资料 —— 真并行靠加人，不靠把活堆给同一个人。
    /// 这个约束必须在调度层写死：写在 prompt 里等于没写。
    pub fn with_max_per_agent(mut self, n: usize) -> Self {
        self.max_per_agent = n.max(1);
        self
    }

    pub fn with_max_attempts(mut self, n: u32) -> Self {
        self.max_attempts = n.max(1);
        self
    }

    pub fn with_max_parallel(mut self, n: usize) -> Self {
        self.max_parallel = n.max(1);
        self
    }

    /// 托管模式：整轮跑完后不把"复核有缺口"只写进汇报，而是把它变成一张
    /// 返工单再跑一轮。最多两轮 —— 目标模式的停止契约必须是个有限数。
    pub fn with_steward(mut self, on: bool) -> Self {
        self.steward = on;
        self
    }

    fn planner_actor() -> String {
        actor_system("planner")
    }

    fn emit(&self, run: &RunId, body: EventBody) -> Result<Event, OrchestratorError> {
        Ok(self
            .bus
            .emit(EventDraft::new(run, Self::planner_actor(), body))?)
    }

    /// 把这一轮写成一份能交出去的 Markdown。
    ///
    /// **写盘失败不把 run 变成失败**：汇报已经发出去了，收尾时磁盘满了不该让
    /// 整轮看起来像崩了。但也绝不发 `deliverable.saved` —— 那种"事件说存了、
    /// 文件其实不在"的假成功比干脆没有更坑人。日志里留一句，界面上不给入口。
    fn save_deliverable(
        &self,
        run: &RunId,
        user_input: &str,
        summary: &str,
        tasks: &[TaskSummary],
        events: &[Event],
        stats: DeliverableStats,
    ) {
        let Some(sink) = self.deliverables.as_ref() else {
            return;
        };
        let mut by_task: HashMap<String, (String, Vec<Artifact>)> = HashMap::new();
        for e in events {
            if let EventBody::TaskCompleted(p) = &e.body {
                by_task.insert(
                    p.task_id.as_str().to_string(),
                    (p.result.summary.clone(), p.result.artifacts.clone()),
                );
            }
        }
        // 只有真的落了**文件**，才值得给一份「本轮报告」。
        // text/url 类 artifact 是验收用的正文，不是交付物；纯问答
        //（"我叫什么""北京天气"）也生成 run_xxx.md，用户看到的就是
        // 每条消息都挂一张没用的交付卡片 —— 这不是交付，是噪音。
        let has_files = by_task.values().any(|(_, a)| {
            a.iter()
                .any(|x| matches!(x.kind, crate::domain::entity::ArtifactKind::File))
        });
        if !has_files {
            return;
        }
        let sections: Vec<DeliverableSection> = tasks
            .iter()
            .map(|t| {
                let (text, artifacts) = by_task.get(t.id.as_str()).cloned().unwrap_or_default();
                DeliverableSection {
                    title: t.title.clone(),
                    assignee: t.assignee.as_ref().map(|a| a.as_str().to_string()),
                    state: state_label(t.state).to_string(),
                    score: t.score,
                    summary: text,
                    artifacts,
                }
            })
            .collect();

        let doc = DeliverableDoc {
            run_id: run.clone(),
            at_ms: crate::bus::now_ms(),
            input: user_input.to_string(),
            summary: summary.to_string(),
            sections,
            stats,
        };
        match sink.save(&doc) {
            Ok(saved) => {
                if let Err(e) = self.emit(
                    run,
                    EventBody::DeliverableSaved(DeliverableSavedPayload {
                        run_id: run.clone(),
                        path: saved.path,
                        bytes: saved.bytes,
                        sections: saved.sections,
                        cancelled: doc.stats.cancelled,
                    }),
                ) {
                    tracing::warn!("交付物已落盘但事件没发出去：{e}");
                }
            }
            Err(e) => tracing::warn!("交付物没写下来（不影响本轮交付）：{e}"),
        }
    }

    /// 「只记住，没别的活」的收尾。
    ///
    /// 和 [`Self::finish_cancelled`] 是一对：中止是"人不想等了"，这里是
    /// "本来就没有活"。两者都必须走完整收尾（人话 + summary + board + finish_run），
    /// 否则会话里会留一行没有 summary 的孤儿轮次，下一轮取历史时被当成"没结论"。
    /// 不做经验沉淀：这一轮没有任何执行，沉淀出来的是噪音。
    fn finish_remembered(
        &self,
        run: &RunId,
        started: i64,
        _user_input: &str,
        _facts: &[MemoryDraft],
        asked: u32,
    ) -> Result<RunReport, OrchestratorError> {
        let duration_ms = (crate::bus::now_ms() - started).max(0) as u64;
        // 存下来的 summary 只给日志/审计看；用户只看到一句自然回应。
        // 把「已记下 N 条」当聊天回答发出去，就是用户说的"报告"。
        self.emit(
            run,
            EventBody::AgentMessage(AgentMessagePayload {
                agent_id: AgentId::from_raw("main"),
                task_id: None,
                text: "好，记下了。".into(),
                stream_id: None,
                chunk_index: None,
                is_final: Some(true),
                speakable: Some(true),
            }),
        )?;

        let events = self.bus.events_of(run)?;
        let board = crate::domain::replay(&events);
        self.bus.with_store(|s| s.save_board(&board))?;
        self.bus
            .with_store(|s| s.finish_run(run, "记住一条", 0.0))?;

        Ok(RunReport {
            run_id: run.clone(),
            tasks: Vec::new(),
            events: events.len() as u64,
            rejections: 0,
            approvals_asked: 0,
            approvals_resolved: 0,
            duration_ms,
            cost_usd: 0.0,
            asked,
            cancelled: false,
            summary: "好，记下了。".into(),
            intent: None,
        })
    }

    /// 被叫停之后的统一收尾。
    ///
    /// **不能简单 `return Err`**：那会让 `finish_run` 不执行，会话表里留下一个
    /// 没有 summary 的轮次，下一轮取历史时它被当成"这轮没给出结论"，
    /// 而前端看板也停在一串半截卡片上。中止是一个**正常终态**，得有完整交付记录。
    ///
    /// 另外必须明说"已经写下的文件没有自动撤销"——取消只停止后续动作，
    /// 不是回滚。把这两件事混在一起，是数据事故的经典开场。
    fn finish_cancelled(
        &self,
        run: &RunId,
        started: i64,
        user_input: &str,
        slots: &[Slot],
        cost_usd: f64,
        asked: u32,
    ) -> Result<RunReport, OrchestratorError> {
        let tasks: Vec<TaskSummary> = slots
            .iter()
            .map(|s| TaskSummary {
                id: s.task.id.clone(),
                title: s.task.title.clone(),
                goal: s.task.goal.clone(),
                state: s.task.state,
                assignee: s.task.assignee.clone(),
                attempts: s.task.attempts,
                score: s.score,
            })
            .collect();
        let done = tasks.iter().filter(|t| t.state == TaskState::Done).count() as u32;
        let aborted = tasks.iter().filter(|t| !t.state.is_terminal()).count() as u32;

        self.emit(
            run,
            EventBody::RunCancelled(RunCancelledPayload {
                by: actor_user("me"),
                reason: Some("用户点了「停止本轮」".into()),
                tasks_aborted: aborted,
                tasks_done: done,
            }),
        )?;

        let duration_ms = (crate::bus::now_ms() - started).max(0) as u64;
        let summary = format!(
            "「{}」被用户中止：{} 项已交付、{} 项没继续，用时 {:.1}s，花费 ${:.4}。\
             已经写下的文件**没有**自动撤销，需要的话点「撤销本轮写盘」。",
            truncate(user_input, 24),
            done,
            aborted,
            duration_ms as f64 / 1000.0,
            cost_usd
        );
        self.emit(
            run,
            EventBody::AgentMessage(AgentMessagePayload {
                agent_id: AgentId::from_raw("planner"),
                task_id: None,
                text: summary.clone(),
                stream_id: None,
                chunk_index: None,
                is_final: Some(true),
                speakable: Some(true),
            }),
        )?;

        let events = self.bus.events_of(run)?;
        let count = |k: &str| events.iter().filter(|e| e.kind() == k).count() as u32;
        self.save_deliverable(
            run,
            user_input,
            &summary,
            &tasks,
            &events,
            DeliverableStats {
                tasks: tasks.len(),
                done: tasks.iter().filter(|t| t.state == TaskState::Done).count(),
                rejections: count("task.rejected"),
                duration_ms,
                cost_usd,
                cancelled: true,
                events: events.len(),
            },
        );
        // 重新取一次：上面可能刚追加了 deliverable.saved，
        // 用旧的那份 events 存投影会让"事件流 == 看板"这条一致性校验凭空失败
        let board = crate::domain::replay(&self.bus.events_of(run)?);
        self.bus.with_store(|s| s.save_board(&board))?;
        self.bus
            .with_store(|s| s.finish_run(run, &summary, cost_usd))?;

        Ok(RunReport {
            run_id: run.clone(),
            tasks,
            events: events.len() as u64,
            rejections: count("task.rejected"),
            approvals_asked: count("approval.requested"),
            approvals_resolved: count("approval.resolved"),
            duration_ms,
            cost_usd,
            asked,
            cancelled: true,
            summary,
            intent: None,
        })
    }

    /// 问一句，并把「问了」和「答了什么」都落到事件流里。
    ///
    /// 两件事必须都发：只有 requested 没有 resolved，回放时会看到一张永远挂着的
    /// 问号卡片，而人根本判断不出当时到底有没有回答过。
    ///
    /// `expires_at` 故意留空：超时到底多长由 broker 决定（UI 用 120s，命令行可能不一样），
    /// 这里再写一个死数字，只会让界面上的倒计时和真实截止时间对不上。
    async fn ask_clarify(
        &self,
        run: &RunId,
        q: &AskRequest,
        cancel: &CancelToken,
    ) -> Result<Option<String>, OrchestratorError> {
        let clarify_id = ClarifyId::new();
        let agent_id = AgentId::from_raw("planner");
        self.emit(
            run,
            EventBody::ClarifyRequested(ClarifyRequestedPayload {
                clarify_id: clarify_id.clone(),
                agent_id: agent_id.clone(),
                question: q.question.clone(),
                hint: q.hint.clone(),
                options: q.options.clone(),
                expires_at: None,
                scope: ClarifyScope::Plan,
            }),
        )?;

        let ask = self.clarifier.ask(ClarifyRequest {
            clarify_id: clarify_id.clone(),
            question: q.question.clone(),
            hint: q.hint.clone(),
            options: q.options.clone(),
            // 追问发生在派活之前，还没有任务可归属
            task_id: None,
            agent_id,
        });

        // 等一个可能长达 120s 的回答时，不能让"停止"按钮干等超时。
        // 取消分支**不发** clarify.resolved：整轮的终态由 run.cancelled 统一表达，
        // 再补一条"没等到回答"会和它打架，回放时也分不清是先超时还是先被叫停。
        let answer = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            a = ask => a.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        };
        // ask 分支先赢、但事实上已经取消（cancel_all 把 sender 丢了）：
        // 同样不发 resolved，交给调用方的检查点收尾。
        if cancel.is_cancelled() {
            return Ok(None);
        }

        self.emit(
            run,
            EventBody::ClarifyResolved(ClarifyResolvedPayload {
                clarify_id,
                answer: answer.clone(),
                timed_out: answer.is_none(),
                scope: ClarifyScope::Plan,
                by: self.clarifier.by(),
            }),
        )?;

        Ok(answer)
    }

    /// 跑一次完整任务链。返回的 `RunReport` 与事件流是同一份事实的两种视图。
    pub async fn run(&self, user_input: &str) -> Result<RunReport, OrchestratorError> {
        self.run_turn(RunTurn {
            input: user_input.to_string(),
            session_id: None,
            history: Vec::new(),
            lessons: Vec::new(),
            recalls: Vec::new(),
            cancel: CancelToken::never(),
        })
        .await
    }

    /// 在会话里跑一轮。
    ///
    /// `history` 是**同会话的最近几轮**，只用来回答"上一轮咱们做到哪了"。
    /// 它不进事件流 —— 事件是这一轮的事实，把上一轮的结论写进这一轮的事件里，
    /// 闲聊快路：不拆图、不派活、不验收，一次模型调用直接回。
    ///
    /// 用户原话：「不要再用本轮强制计算对话了」。一句「下午好」先让 planner
    /// 拆一遍、再让 main 答一遍，本地小模型要 7–14 秒，还会把项目管理注记
    /// 误读成记忆指令。没有工具的闲聊不该付这笔编排税。
    pub async fn chat_turn(&self, turn: RunTurn) -> Result<RunReport, OrchestratorError> {
        let raw_input = turn.input.as_str();
        let project = project_from_input(raw_input)
            .or_else(|| self.project_of_session(turn.session_id.as_deref()));
        let cleaned = conversation_input(raw_input);
        let user_input = cleaned.as_str();
        let project_facts = self.project_block(project.as_deref());

        let run = RunId::new();
        let started = crate::bus::now_ms();
        self.bus
            .with_store(|s| s.begin_run(&run, user_input, started, turn.session_id.as_deref()))?;

        // run 一落库就告诉 UI “我开始理解了”。planner 调本地模型常有
        // 5–30 秒空档；没有这条，界面只能停在上一轮的样子等第一张任务卡。
        // 发失败不拦整轮：这是提示，不是事实源。
        if let Err(e) = self.emit(
            &run,
            EventBody::RunStarted(RunStartedPayload {
                input: user_input.to_string(),
                session_id: turn.session_id.clone(),
            }),
        ) {
            tracing::warn!("run.started 没发出去：{e}");
        }

        let mut task = Task::new(&run, "回应", &format!("用户原话：{user_input}"), started);
        task.assignee = Some(AgentId::from_raw("main"));
        // 不挂验收标准：main + 无硬标准本来就会跳过软验收，直接交付。
        task.acceptance = Vec::new();
        self.emit(
            &run,
            EventBody::TaskCreated(TaskCreatedPayload {
                task: task.clone(),
                rationale: Some("闲聊：不拆解，主助理直接回".into()),
            }),
        )?;
        self.emit(
            &run,
            EventBody::PlanReady(PlanReadyPayload {
                task_ids: vec![task.id.clone()],
                edges: Vec::new(),
                estimated_cost_usd: None,
            }),
        )?;

        let rt = AgentId::from_raw("main");
        let runtime = self.runtimes.get(&rt).cloned();
        let prior_chat: Vec<(String, String)> = turn
            .history
            .iter()
            .map(|t| (t.input.clone(), t.outcome.clone()))
            .collect();
        let exec = execute_one(
            self.bus.clone(),
            run.clone(),
            runtime,
            self.reviewer.clone(),
            self.broker.clone(),
            turn.cancel.clone(),
            task.clone(),
            Vec::new(),
            self.pass_score,
            1,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            project.clone(),
            project_facts,
            prior_chat,
            turn.session_id.clone(),
            self.plan.clone(),
        )
        .await?;
        let duration_ms = (crate::bus::now_ms() - started).max(0) as u64;
        task.attempts = exec.attempts;
        task.state = exec.state;
        if exec.state == TaskState::Failed {
            let msg = exec
                .issues
                .first()
                .map(|i| i.message.clone())
                .unwrap_or_else(|| "模型没有给出回答".into());
            self.emit(
                &run,
                EventBody::AgentMessage(AgentMessagePayload {
                    agent_id: AgentId::from_raw("main"),
                    task_id: Some(task.id.clone()),
                    text: format!("这一轮没跑完：{msg}\n\n先把模型或工具修好再重发。"),
                    stream_id: None,
                    chunk_index: None,
                    is_final: Some(true),
                    speakable: Some(true),
                }),
            )?;
        }

        let events = self.bus.events_of(&run)?;
        let board = crate::domain::replay(&events);
        self.bus.with_store(|s| s.save_board(&board))?;
        self.bus
            .with_store(|s| s.finish_run(&run, "", exec.cost_usd))?;

        Ok(RunReport {
            run_id: run,
            tasks: vec![TaskSummary {
                id: task.id,
                title: task.title,
                goal: task.goal,
                state: task.state,
                assignee: task.assignee,
                attempts: task.attempts,
                score: exec.score,
            }],
            events: events.len() as u64,
            rejections: 0,
            approvals_asked: 0,
            approvals_resolved: 0,
            duration_ms,
            cost_usd: exec.cost_usd,
            asked: 0,
            cancelled: false,
            summary: String::new(),
            intent: None,
        })
    }

    /// 回放时会看起来像"这一轮自己说了那些话"。
    pub async fn run_turn(&self, turn: RunTurn) -> Result<RunReport, OrchestratorError> {
        self.run_turn_inner(turn, None).await
    }

    /// 用现成的任务图开工，不经过规划器。
    ///
    /// 续跑待办必须走这条：重新拆一遍图，模型很可能改写标题、把已完成项再
    /// 排进来。这里让"清单就是计划"，顺序和内容都锁死。
    pub async fn run_turn_with_draft(
        &self,
        turn: RunTurn,
        draft: PlanDraft,
    ) -> Result<RunReport, OrchestratorError> {
        self.run_turn_inner(turn, Some(draft)).await
    }

    async fn run_turn_inner(
        &self,
        turn: RunTurn,
        preset: Option<PlanDraft>,
    ) -> Result<RunReport, OrchestratorError> {
        // 先抽项目注记（给 cwd / 记忆桶），再把注记从用户原话里剥掉。
        // 这两件事必须分开：`project_from_input` 要看到注记才能认出项目，
        // planner 与执行者却只该看到「下午好」，否则每一句都会被当成
        // "记住项目目录" 的指令。
        let raw_input = turn.input.as_str();
        let project = project_from_input(raw_input)
            .or_else(|| self.project_of_session(turn.session_id.as_deref()));
        // 项目事实必须有项目作用域。没有注记、也没绑项目时，按默认项目 `main`
        // 落库 —— 否则 kind=project 会退化成 `user:owner`，换个项目也能读到。
        let memory_project = project.clone().unwrap_or_else(|| "main".to_string());
        let cleaned = conversation_input(raw_input);
        let user_input = cleaned.as_str();
        // 项目记忆按项目注入：换个目录就换一套事实，不把上个项目的路径带进来。
        let project_facts = self.project_block(project.as_deref());
        let run = RunId::new();
        let started = crate::bus::now_ms();
        self.bus
            .with_store(|s| s.begin_run(&run, user_input, started, turn.session_id.as_deref()))?;

        // run 一落库就告诉 UI “我开始理解了”。planner 调本地模型常有
        // 5–30 秒空档；没有这条，界面只能停在上一轮的样子等第一张任务卡。
        // 发失败不拦整轮：这是提示，不是事实源。
        if let Err(e) = self.emit(
            &run,
            EventBody::RunStarted(RunStartedPayload {
                input: user_input.to_string(),
                session_id: turn.session_id.clone(),
            }),
        ) {
            tracing::warn!("run.started 没发出去：{e}");
        }

        // 召回对账单落库：这一轮池里每条经验的得分、有没有真被注入。
        // 日志写失败只警告 —— 缺一行账不该把整轮 run 变成失败。
        // 注入名单要留到轮结束：跑砸了要对这些经验做负反馈（见汇总处）。
        // 两个名单分开：正反馈（命中登记）认所有注入；负反馈认 **ranked、
        // skill 与 pattern** —— 三者都是"分数参与选择"的注入，轮砸了都可能是
        // 没帮上忙；fallback 是全不相关保底、分数没参与选择，不算它的锅。
        let injected_lesson_ids: Vec<String> = turn
            .recalls
            .iter()
            .filter(|e| e.injected)
            .map(|e| e.lesson_id.clone())
            .collect();
        let ranked_injected_ids: Vec<String> = turn
            .recalls
            .iter()
            .filter(|e| {
                e.injected && (e.reason == "ranked" || e.reason == "skill" || e.reason == "pattern")
            })
            .map(|e| e.lesson_id.clone())
            .collect();
        // (id, 注入正文) 配对 —— 任务级归因（第十四批）要用正文算"这条经验
        // 与砸掉的任务沾不沾边"。契约：lessons_of 的 injected recalls 与
        // lessons 同序（同一个循环里成对 push），所以 zip 就是对上的。
        // 必须在这里存 —— turn.lessons 马上要 move 进写手的 prompt 组装。
        //
        // `injected_texts` 认**所有注入**（含 fallback），给软校验判断"经验有没有
        // 被用上"用；`ranked_injected_texts` 只认分数参与选择的那三种，给任务级
        // 负反馈归因用。两份分开是因为语义不同，不是重复。
        let injected_texts: Vec<(String, String)> = turn
            .recalls
            .iter()
            .filter(|e| e.injected)
            .map(|e| e.lesson_id.clone())
            .zip(turn.lessons.iter().cloned())
            .collect();
        let ranked_injected_texts: Vec<(String, String)> = turn
            .recalls
            .iter()
            .filter(|e| {
                e.injected && (e.reason == "ranked" || e.reason == "skill" || e.reason == "pattern")
            })
            .map(|e| e.lesson_id.clone())
            .zip(turn.lessons.iter().cloned())
            .collect();
        if !turn.recalls.is_empty() {
            if let Err(e) = self
                .bus
                .with_store(|s| s.log_lesson_recalls(&run, &turn.recalls, started))
            {
                tracing::warn!("召回日志写失败（不影响本轮）：{e}");
            }

            // 被注入的经验登记一次命中：hits+1、salience 朝 1 走一步。
            // 这是正反馈唯一的信号源 —— "这条经验有没有用"看不到采纳结果，
            // 但"它反复进入竞争并赢得注入位"至少证明它一直活在高相关区。
            // 同样只警告不炸轮。
            if !injected_lesson_ids.is_empty() {
                let hit_ids: Vec<&str> = injected_lesson_ids.iter().map(String::as_str).collect();
                if let Err(e) = self
                    .bus
                    .with_store(|s| s.mark_lessons_hit(&hit_ids, started))
                {
                    tracing::warn!("经验命中登记失败（不影响本轮）：{e}");
                }
            }
        }

        // 检查点 0：还没开工就已经被叫停（人可能在提交后立刻反悔）。
        // 依然要走完整收尾，否则数据库里会留一行没有 summary 的孤儿轮次。
        if turn.cancel.is_cancelled() {
            return self.finish_cancelled(&run, started, user_input, &[], 0.0, 0);
        }

        // 一轮只取一次基线；补做后的验收也与首次派活前比较。
        // 只读文本任务同样在首任务派发前取底片，晚出现的文件不能补作执行前证据。
        let (csv_baseline, text_baseline) = self.intent.as_ref().and(self.deliverables.as_deref())
            .map(|sink| {
                (
                    super::intent_evidence::CsvBaseline::capture(sink, project.as_deref(), raw_input),
                    super::intent_evidence::TextBaseline::capture(sink, project.as_deref(), raw_input),
                )
            })
            .unwrap_or((None, None));

        /* ---------- 1. 拆图 ---------- */
        // 先让 planner 看一眼现场。只读、限时、失败即空 —— 它只影响拆解质量，
        // 绝不是"又一个必须先过的关卡"。
        let recon_text = self.recon_snapshot(&run, user_input).await;
        let ctx = PlanContext {
            run_id: run.clone(),
            now: started,
            history: turn.history.clone(),
            lessons: turn.lessons.clone(),
            project_facts: project_facts.clone(),
            project: project.clone(),
            recon: recon_text,
        };
        // 拆解 → （必要时）问一句 → 拿着答案再拆。最多问一次。
        let mut asked = 0u32;
        let mut clarify_note = String::new();
        let mut draft = if let Some(d) = preset {
            // 续跑待办：清单本身就是计划，顺序、标题、目标都不让模型重写。
            d
        } else {
            let mut plan_input = user_input.to_string();
            loop {
            // 拆解本身失败（小模型吐了不合契约的 JSON、端点连不上）也必须留痕：
            // 以前直接 `?` 返回，事件表里零条记录，界面上是一条空会话 ——
            // 人看到"发了没反应"，日志里也只有一行 error。
            let step = {
                let plan_fut = self.planner.plan(&plan_input, &ctx);
                tokio::pin!(plan_fut);
                tokio::select! {
                    biased;
                    // 拆解也要能被停止：大任务从提交到第一张卡可能空等几十秒，
                    // 用户点了停止却还在等模型返回，界面就是“停不下来”。
                    _ = turn.cancel.cancelled() => {
                        return self.finish_cancelled(&run, started, user_input, &[], 0.0, asked);
                    }
                    r = &mut plan_fut => r,
                }
            };
            let step = match step {
                Ok(s) => s,
                Err(e) => {
                    let _ = self.bus.emit(EventDraft::new(
                        &run,
                        Orchestrator::planner_actor(),
                        EventBody::Error(crate::domain::event::ErrorPayload {
                            scope: "planner".into(),
                            code: "PLAN_ERROR".into(),
                            message: e.to_string(),
                            retryable: false,
                            task_id: None,
                            agent_id: None,
                            tool_call_id: None,
                        }),
                    ));
                    return Err(OrchestratorError::Plan(e));
                }
            };
            match step {
                PlanStep::Tasks(d) => {
                    if turn.cancel.is_cancelled() {
                        return self.finish_cancelled(&run, started, user_input, &[], 0.0, asked);
                    }
                    break d;
                }
                PlanStep::Ask(q) => {
                    if turn.cancel.is_cancelled() {
                        return self.finish_cancelled(&run, started, user_input, &[], 0.0, asked);
                    }
                    if asked >= self.max_clarify {
                        // 已经问过一次还要问 = 它在用提问逃避判断。追问必须有硬上限，
                        // 但"不让它继续问"绝不等于"让整个任务消失"：以前这里直接
                        // Err(BadPlan)，既不发事件也不汇报，界面上就是"问完就没了"。
                        // 现在留一条 Error 事件说明原因，然后按用户原话兜底出一张
                        // 单任务图继续跑 —— 宁可交付粗糙，也不能吞掉用户的活。
                        let msg = format!(
                            "拆解器在被明确要求「不要再问」之后仍然要求追问：「{}」。\
                             已忽略这次追问，按你的原话直接开工。",
                            truncate(&q.question, 40)
                        );
                        let _ = self.bus.emit(EventDraft::new(
                            &run,
                            Orchestrator::planner_actor(),
                            EventBody::Error(crate::domain::event::ErrorPayload {
                                scope: "planner".into(),
                                code: "CLARIFY_LIMIT".into(),
                                message: msg.clone(),
                                retryable: false,
                                task_id: None,
                                agent_id: None,
                                tool_call_id: None,
                            }),
                        ));
                        clarify_note = "（它又想追问，已忽略，按你的原话直接做的）".to_string();
                        break fallback_plan(user_input, &msg);
                    }
                    asked += 1;
                    match self.ask_clarify(&run, &q, &turn.cancel).await? {
                        None if turn.cancel.is_cancelled() => {
                            return self.finish_cancelled(
                                &run,
                                started,
                                user_input,
                                &[],
                                0.0,
                                asked,
                            );
                        }
                        Some(answer) if is_stop_asking_reply(&answer) => {
                            // "不要问我 / 你自己看文件"不是在补信息，是叫停追问。
                            // 再把它塞进二次拆解只会让模型再问一次然后撞硬上限；
                            // 直接按原问题兜底派活，这才是用户要的"继续干活"。
                            clarify_note = format!(
                                "（开工前问了你一句，你说「{}」，已按你的原话直接开工）",
                                truncate(&answer, 24)
                            );
                            break fallback_plan(
                                user_input,
                                "用户明确要求不要再问，按原问题直接开工",
                            );
                        }
                        Some(answer) => {
                            clarify_note =
                                format!("（开工前问了你一句，你答：{}）", truncate(&answer, 30));
                            plan_input = format!(
                                "{user_input}\n\n## 你刚才问了，用户的回答是\n{answer}\n\n\
                                 信息已经够了，**不要再追问**，直接拆图。\n\
                                 **回答只是补上原问题缺的那一块**：原问题仍是任务主体，\
                                 不要把回答当成一个新需求，也不要拆出「确认任务模式」\
                                 「调整服务定位」这类跟原问题无关的元任务。"
                            );
                        }
                        None => {
                            // 没人回答不是错误 —— 但必须在交付里说清楚"这是假设"，
                            // 否则用户会以为那份东西是按他的意思做的
                            clarify_note =
                                "（开工前问了一句，没等到你的回答，按默认假设做的）".to_string();
                            plan_input = format!(
                                "{user_input}\n\n## 注意\n你刚才的追问没有得到任何回答。\
                                 **不要再问**，按最合理的默认假设直接拆图，\
                                 并把这条假设写进受影响任务的 goal 里。"
                            );
                        }
                    }
                }
            }
        }
        };
        // 拆解器把"看一下 main 目录里最大的 3 个文件"当成"只记住"，
        // 回了句"好，记下了"，一个工具都没调。真机原话里只是带了
        // "只读，不要修改任何文件"这条约束，不是让助理记偏好。
        // 有明确动作词却没有任务图时，按用户原话兜底派给主助理；
        // 纯"记住…"仍走下面的记忆收尾。
        if draft.tasks.is_empty() && looks_like_action_request(user_input) {
            draft.rationale = "拆解器误判为闲聊；按用户原话直接派给主助理执行，不写记忆".into();
            draft.tasks.push(TaskDraft {
                key: "main".into(),
                title: truncate(user_input, 20),
                goal: user_input.to_string(),
                assignee: AgentId::from_raw("main"),
                acceptance: vec![AcceptanceCriterion::soft(
                    "d1",
                    "交付内容直接回应任务目标，不含未标明的推断",
                    1.0,
                )],
                deps: Vec::new(),
            });
        }
        // 只让你记住、没别的活：不派任务，也不做"空看板"。
        // 真模型（gemma-4-e2b）会老老实实回 tasks: [] + remember，这正是
        // 记忆写入最该成功的场景，所以走一条明确的收尾而不是报错。
        tracing::debug!(
            "拆解结果：tasks={}，remember={} 条",
            draft.tasks.len(),
            draft.remember.len()
        );
        if draft.tasks.is_empty() {
            self.persist_facts(&run, &draft.remember, started, Some(&memory_project));
            return self.finish_remembered(&run, started, user_input, &draft.remember, asked);
        }

        // 先校验再发事件：半张图是最难收拾的状态 —— 事件已发一半，
        // 回放出来是一张缺边的 DAG，任凭你怎么看都像"编排器抽风"
        draft.validate().map_err(OrchestratorError::BadPlan)?;

        // 检查点 0.5：图合法之后、任何 task.created 之前 —— 把"用户明确要求
        // 记住的东西"先落库。放在这里的理由：此时拆解已经成功（不是半途而废的
        // 一句话），但还没开始花钱干活，写记忆的代价几乎为零。
        self.persist_facts(&run, &draft.remember, started, Some(&memory_project));

        // 检查点 1：拆完图、还没发出任何 task.created。这里停最干净 ——
        // 看板上不会出现"建了卡又没人做"的半截 DAG。
        if turn.cancel.is_cancelled() {
            return self.finish_cancelled(&run, started, user_input, &[], 0.0, asked);
        }

        let mut key2id: HashMap<String, TaskId> = HashMap::new();
        for d in &draft.tasks {
            key2id.insert(d.key.clone(), TaskId::new());
        }

        let mut slots: Vec<Slot> = Vec::with_capacity(draft.tasks.len());
        for d in &draft.tasks {
            let id = key2id[&d.key].clone();
            let mut t = Task::new(&run, &d.title, &d.goal, started);
            t.id = id.clone();
            t.acceptance = d.acceptance.clone();
            t.assignee = Some(d.assignee.clone());
            t.deps = d
                .deps
                .iter()
                .filter_map(|k| key2id.get(k).cloned())
                .collect();
            t.state = TaskState::Planning;

            self.emit(
                &run,
                EventBody::TaskCreated(TaskCreatedPayload {
                    task: t.clone(),
                    rationale: Some(draft.rationale.clone()),
                }),
            )?;
            slots.push(Slot {
                task: t,
                prior_issues: Vec::new(),
                score: None,
                summary: None,
            });
        }

        let edges: Vec<(TaskId, TaskId)> = draft
            .tasks
            .iter()
            .flat_map(|d| {
                let to = key2id[&d.key].clone();
                d.deps
                    .iter()
                    .filter_map(|k| key2id.get(k).cloned().map(|from| (from, to.clone())))
                    .collect::<Vec<_>>()
            })
            .collect();
        self.emit(
            &run,
            EventBody::PlanReady(PlanReadyPayload {
                task_ids: slots.iter().map(|s| s.task.id.clone()).collect(),
                edges,
                estimated_cost_usd: None,
            }),
        )?;

        /* ---------- 2. 调度循环 ---------- */
        let mut guard = 0;
        // 成本要按"实际跑了几次"累计，不是按"成功了几次" ——
        // 被打回的那两次也是真烧了 token，不算进去等于低报
        let mut total_cost = 0.0;
        let mut repair: Option<(TaskId, CsvTemplate, Arc<dyn AgentRuntime>)> = None;
        let mut intent_audit = ("intent", 0u64);
        // 托管模式最多"复核→返工"两轮：再多只是同一段文字反复重写，收益趋零。
        let mut steward_rounds = 0u32;
        let intent: Option<IntentVerdict> = loop {
            // 检查点 2：每一波派活之前。取消后不再启动新任务，
            // 已经在跑的那一波会跑完（协作式取消的边界，写进 README）。
            if turn.cancel.is_cancelled() {
                return self.finish_cancelled(&run, started, user_input, &slots, total_cost, asked);
            }
            guard += 1;
            if guard > 256 {
                // 理论上到不了。真到了说明调度器有 bug，宁可报出来也不要转死
                return Err(OrchestratorError::BadPlan(
                    "调度循环超过 256 轮，疑似依赖判定死循环".into(),
                ));
            }

            let done: HashSet<TaskId> = slots
                .iter()
                .filter(|s| s.task.state == TaskState::Done)
                .map(|s| s.task.id.clone())
                .collect();

            let eligible: Vec<usize> = slots
                .iter()
                .enumerate()
                .filter(|(_, s)| s.task.state == TaskState::Planning)
                .filter(|(_, s)| s.task.deps.iter().all(|d| done.contains(d)))
                .map(|(i, _)| i)
                .collect();

            if eligible.is_empty() {
                if self.intent.is_none() { break None; }
                let events = self.bus.events_of(&run)?;
                let tasks = slots.iter().map(|s| TaskSummary {
                    id: s.task.id.clone(), title: s.task.title.clone(), goal: s.task.goal.clone(),
                    state: s.task.state, assignee: s.task.assignee.clone(), attempts: s.task.attempts, score: s.score,
                }).collect::<Vec<_>>();
                let t0 = std::time::Instant::now();
                let (verdict, verifier) = tokio::select! {
                    biased;
                    _ = turn.cancel.cancelled() => return self.finish_cancelled(&run, started, user_input, &slots, total_cost, asked),
                    v = self.verify_intent(&run, user_input, &slots, &tasks, &events, asked, project.as_deref(), csv_baseline.as_ref(), text_baseline.as_ref()) => v,
                };
                if turn.cancel.is_cancelled() {
                    return self.finish_cancelled(&run, started, user_input, &slots, total_cost, asked);
                }
                intent_audit = (verifier, t0.elapsed().as_millis() as u64);
                // 托管模式：复核说"还差什么"时，不是写进汇报就完，而是把缺口
                // 变成一张返工单接着干。这是"审核 Agent 反馈 → 继续改"的落点。
                if self.steward && steward_rounds < 2 {
                    if let IntentVerdict::Gap { reason, missing } = &verdict {
                        if !missing.is_empty() {
                            steward_rounds += 1;
                            let gap_goal = format!(
                                "上一轮整体复核判定未达标（{reason}）。只补下面这些缺口，\
                                 不要重复已经做完的部分，也不要重新解释一遍计划：\n- {}",
                                missing.join("\n- ")
                            );
                            let mut task = Task::new(
                                &run,
                                &format!("返工：按复核意见补齐（第 {steward_rounds} 轮）"),
                                &gap_goal,
                                crate::bus::now_ms(),
                            );
                            task.assignee = Some(AgentId::from_raw("main"));
                            task.acceptance = vec![crate::domain::entity::AcceptanceCriterion::soft(
                                "gap",
                                "复核列出的每一条缺口都补齐了，且没有把已完成的正文再抄一遍",
                                1.0,
                            )];
                            task.state = TaskState::Planning;
                            self.emit(
                                &run,
                                EventBody::TaskCreated(TaskCreatedPayload {
                                    task: task.clone(),
                                    rationale: Some(
                                        "托管模式：整体复核有缺口，自动返工".into(),
                                    ),
                                }),
                            )?;
                            slots.push(Slot {
                                task,
                                prior_issues: Vec::new(),
                                score: None,
                                summary: None,
                            });
                            continue;
                        }
                    }
                }
                if let Some((_, spec, _)) = &repair {
                    if verdict.ok() == Some(true) && !(repair_allowed(&slots, &events)
                        && self.deliverables.as_ref().and_then(|d| d.observe(project.as_deref(), &spec.path).ok())
                            .is_some_and(|f| f.csv_header.as_ref() == Some(&spec.columns)
                                && f.bytes == (spec.columns.join(",").len() + 1) as u64)) {
                        intent_audit.0 = "artifact-evidence";
                        break Some(IntentVerdict::Unknown { reason: "补做未通过或缺少指定表头的实物证据".into() });
                    }
                    break Some(verdict);
                }
                if asked != 0 || verifier != "artifact-evidence" || !repair_allowed(&slots, &events) {
                    break Some(verdict);
                }
                let Some(spec) = CsvTemplate::requested(user_input) else { break Some(verdict) };
                // 证据适配器的其他错误（无权限、重定向、表头解析失败等）都不是文件不存在。
                if verdict.missing() != [format!("未核验 {}：指定位置没有文件", spec.path)]
                    || !matches!(self.deliverables.as_ref().map(|d| d.observe(project.as_deref(), &spec.path)),
                        Some(Err(why)) if why == "指定位置没有文件") {
                    break Some(verdict);
                }
                let mut owners = slots.iter().filter(|s| s.task.goal.contains(&spec.path));
                let Some(owner) = owners.next() else { break Some(verdict) };
                if owners.next().is_some() { break Some(verdict); }
                let Some(rt) = owner.task.assignee.as_ref().and_then(|a| self.runtimes.get(a))
                    .and_then(|r| r.csv_header_writer(&spec.path, &spec.columns)) else { break Some(verdict) };
                let mut task = Task::new(&run, &format!("补建 {}", spec.path), user_input, crate::bus::now_ms());
                task.assignee = owner.task.assignee.clone();
                task.deps.push(owner.task.id.clone());
                task.acceptance = owner.task.acceptance.clone();
                task.state = TaskState::Planning;
                self.emit(&run, EventBody::IntentVerdict(IntentVerdictPayload {
                    run_id: run.clone(), ok: verdict.ok(), verdict: verdict.label().into(),
                    reason: verdict.reason().into(), missing: verdict.missing().to_vec(),
                    verifier: verifier.into(), duration_ms: intent_audit.1, gap_task_id: Some(task.id.clone()),
                }))?;
                self.emit(&run, EventBody::TaskCreated(TaskCreatedPayload {
                    task: task.clone(), rationale: Some("指定的 CSV 不存在，只补建原请求的表头".into()),
                }))?;
                repair = Some((task.id.clone(), spec, rt));
                slots.push(Slot { task, prior_issues: Vec::new(), score: None, summary: None });
                continue;
            }

            let batch = self.limit_by_agent(&slots, &eligible);
            if batch.is_empty() {
                return Err(OrchestratorError::BadPlan("有待派任务却没有可执行的批次".into()));
            }

            // 群聊动态：这一波开工前，把看板事实抄一份给每个开工的人。
            // 只给状态不给内容 —— 互相看得到对方在干什么，看不到对方说了什么。
            let teammates: Vec<TeammateStatus> = slots
                .iter()
                .enumerate()
                .map(|(j, s)| {
                    let doer = s
                        .task
                        .assignee
                        .as_ref()
                        .and_then(|a| self.agents.iter().find(|g| &g.id == a))
                        .map(|g| g.name.clone())
                        .unwrap_or_else(|| "(未指派)".into());
                    let state = if s.task.state == TaskState::Done {
                        match &s.summary {
                            Some(m) if !m.trim().is_empty() => {
                                format!("已完成：{}", truncate(m.trim(), 220))
                            }
                            _ => "已完成".to_string(),
                        }
                    } else if s.task.state.is_terminal() {
                        state_label(s.task.state).to_string()
                    } else if batch.contains(&j) {
                        "进行中（与你并行）".to_string()
                    } else if s.task.deps.iter().all(|d| done.contains(d)) {
                        "排队中（下一波开工）".to_string()
                    } else {
                        "等待前置任务".to_string()
                    };
                    TeammateStatus {
                        title: s.task.title.clone(),
                        doer,
                        state,
                    }
                })
                .collect();

            // 主助理自己答话时要看得见"这个会话刚才聊过什么"。
            // 真机踩过：第二轮问「我刚才问了你什么」，它把**本轮这句话**
            // 复述了一遍 —— 因为执行 prompt 里只有任务 goal，没有上文。
            let prior_chat: Vec<(String, String)> = turn
                .history
                .iter()
                .map(|t| (t.input.clone(), t.outcome.clone()))
                .collect();

            let futs: Vec<_> = batch
                .iter()
                .map(|&i| {
                    let slot = &slots[i];
                    let scoped = repair.as_ref().filter(|(id, _, _)| *id == slot.task.id);
                    let rt = match scoped {
                        Some((_, _, rt)) => Some(rt.clone()),
                        None => slot.task.assignee.as_ref().and_then(|a| self.runtimes.get(a)).cloned(),
                    };
                    let mates: Vec<TeammateStatus> = teammates
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| slots[*j].task.id != slot.task.id)
                        .map(|(_, t)| TeammateStatus {
                            title: t.title.clone(),
                            doer: t.doer.clone(),
                            state: t.state.clone(),
                        })
                        .collect();
                    // A3：按 Agent 分发 —— 只把这个任务用得上的技能发给它。
                    let task_skills = skills_for_task(&injected_texts, &slot.task);
                    execute_one(
                        self.bus.clone(),
                        run.clone(),
                        rt,
                        self.reviewer.clone(),
                        self.broker.clone(),
                        turn.cancel.clone(),
                        slot.task.clone(),
                        slot.prior_issues.clone(),
                        self.pass_score,
                        if scoped.is_some() { 1 } else { self.max_attempts },
                        mates,
                        // 每轮注入的经验同一份，任务之间共享只读 —— 但验收是并发的，
                        // 每条任务都要能自己回答"有没有用上"，所以按任务 clone 一份
                        injected_texts.clone(),
                        task_skills,
                        project.clone(),
                        project_facts.clone(),
                        prior_chat.clone(),
                        turn.session_id.clone(),
                        self.plan.clone(),
                    )
                })
                .collect();

            let results = bounded_join(futs, self.max_parallel).await;
            // 检查点 3：这一波已经跑完，结果照实记下，但不再往下派。
            // 放在 `for` 之前而不是之后，是为了让 summary 里的"已完成 N 项"是准的。
            let stopping = turn.cancel.is_cancelled();
            for (i, res) in batch.iter().zip(results) {
                let ex = res?;
                total_cost += ex.cost_usd;
                let slot = &mut slots[*i];
                slot.task.state = ex.state;
                slot.task.attempts = ex.attempts;
                slot.score = ex.score;
                slot.prior_issues = ex.issues;
                slot.summary = ex.summary;
            }
            self.block_dependents(&run, &mut slots)?;
            if stopping {
                return self.finish_cancelled(&run, started, user_input, &slots, total_cost, asked);
            }
        };

        /* ---------- 3. 汇总 ---------- */
        let duration_ms = (crate::bus::now_ms() - started).max(0) as u64;
        let tasks: Vec<TaskSummary> = slots
            .iter()
            .map(|s| TaskSummary {
                id: s.task.id.clone(),
                title: s.task.title.clone(),
                goal: s.task.goal.clone(),
                state: s.task.state,
                assignee: s.task.assignee.clone(),
                attempts: s.task.attempts,
                score: s.score,
            })
            .collect();

        let events = self.bus.events_of(&run)?;
        let rejections = events
            .iter()
            .filter(|e| e.kind() == "task.rejected")
            .count() as u32;
        let approvals_asked = events
            .iter()
            .filter(|e| e.kind() == "approval.requested")
            .count() as u32;
        let approvals_resolved = events
            .iter()
            .filter(|e| e.kind() == "approval.resolved")
            .count() as u32;

        let cost_usd = total_cost;

        // 负反馈（第十二批落地；十三批分级；十四批任务级归因）：注入了经验但这轮
        // **跑砸了**（有打回或有失败任务）→ 按严重度跌：
        //   - 1 次打回（软校验擦线，可能只是运气差）× 0.85；
        //   - ≥2 次打回或出现失败任务（系统性没干好）× 0.75。
        // 跌比涨狠 —— 霸位但帮倒忙的经验净方向必须向下；渐近 0 永远不到 0。
        // 取消与报错路径不走这里 —— 用户叫停、拆解器摆烂都不是"经验没用"的证据。
        //
        // **归因到任务**：只跌与坏任务（打回过 / 收尾失败）**沾边**的注入经验
        // —— 多任务轮里 A 任务砸了，B 任务的经验不该连坐。"沾边" = 注入正文
        // 与坏任务的 **title 或打回文案** 有任意字面重叠（Ochiai > 0，最低门槛：
        // 宁可多罚一点，也不让该跌的逃掉）。打回文案是第十八批补的第二信号源：
        // title 只有 8 个字、与经验正文常常零交集（实测相关对过线率 1/4），
        // 而打回文案描述"哪里砸了"、经验正文记录"以前哪里砸过"，两者天然同型
        //（实测过线率 4/5，且不同任务的打回文案互相零重叠 —— 不引入新的过罚面）。
        // 坏任务一个都取不到（异常）→ 退回轮级全跌 —— 负反馈可以粗，不能静默失效。
        let has_failed = tasks.iter().any(|t| t.state == TaskState::Failed);
        let bad_turn = rejections > 0 || has_failed;
        if bad_turn && !ranked_injected_ids.is_empty() {
            let factor = if rejections >= 2 || has_failed {
                0.75
            } else {
                0.85
            };
            let bad_task_ids: Vec<&str> = events
                .iter()
                .filter_map(|e| match &e.body {
                    EventBody::TaskRejected(p) => Some(p.task_id.as_str()),
                    _ => None,
                })
                .chain(
                    tasks
                        .iter()
                        .filter(|t| t.state == TaskState::Failed)
                        .map(|t| t.id.as_str()),
                )
                .collect();
            let bad_titles: Vec<&str> = tasks
                .iter()
                .filter(|t| bad_task_ids.contains(&t.id.as_str()))
                .map(|t| t.title.as_str())
                .collect();
            // 坏任务的打回文案（issues 的 message/suggestion 优先、空才退
            // reason —— 与 compose_lesson / rejection_texts 同构，不养第三份逻辑）。
            let bad_id_set: std::collections::HashSet<&str> =
                bad_task_ids.iter().copied().collect();
            let bad_rejection_texts: Vec<&str> = events
                .iter()
                .filter_map(|e| match &e.body {
                    EventBody::TaskRejected(p) if bad_id_set.contains(p.task_id.as_str()) => {
                        Some(p)
                    }
                    _ => None,
                })
                .flat_map(|p| {
                    let mut texts: Vec<&str> = p
                        .issues
                        .iter()
                        .flat_map(|i| {
                            let mut v = vec![i.message.as_str()];
                            if let Some(s) = &i.suggestion {
                                v.push(s.as_str());
                            }
                            v
                        })
                        .collect();
                    if texts.is_empty() {
                        texts.push(p.reason.as_str());
                    }
                    texts
                })
                .collect();
            // 归因只在**多任务轮**生效：注入是轮级的（经验按整轮输入选出，
            // 没有任务级标签），事后只能靠字面猜"这条经验该为哪个任务负责"。
            // 单任务轮砸了 = 全轮语境砸了，全部 ranked 注入照跌 —— 字面归因
            // 在这里只会漏罚（任务标题"干活"跟任何经验都不沾边）。
            let ids: Vec<&str> = if tasks.len() <= 1
                || bad_titles.is_empty()
                // 配对数不足 = 调用方违约（recalls 与 lessons 没同序）——
                // 宁可退回轮级全跌，不能让负反馈因为缺正文而静默失效
                || ranked_injected_texts.len() < ranked_injected_ids.len()
            {
                ranked_injected_ids.iter().map(String::as_str).collect()
            } else {
                ranked_injected_texts
                    .iter()
                    .filter(|(_, body)| {
                        bad_titles
                            .iter()
                            .chain(bad_rejection_texts.iter())
                            .any(|t| crate::core::lessons::ochiai(body, t) > 0.0)
                    })
                    .map(|(id, _)| id.as_str())
                    .collect()
            };
            if !ids.is_empty() {
                if let Err(e) = self
                    .bus
                    .with_store(|s| s.demote_lessons(&ids, factor, crate::bus::now_ms()))
                {
                    tracing::warn!("经验负反馈登记失败（不影响本轮）：{e}");
                }
            }
        }

        // 任务产物已经核验。聊天与落盘报告共用最终摘要，报告本身不作为产物证据。

        let mut summary = {
            let mut s = compose_summary(user_input, &tasks, rejections, duration_ms, cost_usd);
            // 追问这件事必须出现在交付里。否则用户第二天看到一份"按假设做的"东西，
            // 会以为是按他的意思做的 —— 那比没回答危险得多。
            if asked > 0 && !clarify_note.is_empty() {
                s.push_str(&clarify_note);
            }
            s
        };

        if let Some(verdict) = &intent {
            let (verifier, duration_ms) = intent_audit;
            // 审计结论单独成事件：按轮可查、可回放，以后"按缺口补做"要挂在它下面。
            // 写事件失败只记 warning —— 汇报照发，不能因为审计没落库把这一轮作废。
            if let Err(e) = self.emit(
                &run,
                EventBody::IntentVerdict(IntentVerdictPayload {
                    run_id: run.clone(),
                    ok: verdict.ok(),
                    verdict: verdict.label().to_string(),
                    reason: verdict.reason().to_string(),
                    missing: verdict.missing().to_vec(),
                    verifier: verifier.to_string(),
                    duration_ms,
                    gap_task_id: None,
                }),
            ) {
                tracing::warn!("意图结论没发出去（不影响本轮交付）：{e}");
            }
            if let Some(line) = verdict.gap_line() {
                summary.push_str(&line);
            }
        }
        self.save_deliverable(
            &run, user_input, &summary, &tasks, &events,
            DeliverableStats {
                tasks: tasks.len(),
                done: tasks.iter().filter(|t| t.state == TaskState::Done).count(),
                rejections, duration_ms, cost_usd, cancelled: false, events: events.len(),
            },
        );

        // 汇报本身也是事件 —— 3D 层要让它以气泡形式说出来，语音通道也靠它。
        // 空摘要（主助理自答）不发：右侧没有"交付状态"可播报，上下文里也不该多一行。
        //
        // 主助理单任务跑挂时不能把「做完了：1 个任务里 0 个交付」当回答发出去：
        // 用户看到的是执行汇报，不是"哪里坏了、下一步怎么办"。这时用一条 main
        // 的正面消息把真实错误交出去，planner 的运行汇报一律不出现在左栏。
        let single_main_failed = tasks.len() == 1
            && tasks[0].state == TaskState::Failed
            && tasks[0]
                .assignee
                .as_ref()
                .map(|a| a.as_str() == "main")
                .unwrap_or(false);
        if single_main_failed {
            let task_id = tasks[0].id.clone();
            let failure = events.iter().rev().find_map(|e| match &e.body {
                EventBody::Error(p) if p.task_id.as_ref() == Some(&task_id) => {
                    Some(p.message.clone())
                }
                _ => None,
            });
            let text = match failure {
                Some(msg) => format!(
                    "这一轮没跑完：{}\n\n先把模型或工具修好再重发；右侧「子 Agent」里有完整错误。",
                    msg.trim()
                ),
                None => "这一轮没跑完：任务没有通过验收。右侧「子 Agent」里有完整错误。".into(),
            };
            self.emit(
                &run,
                EventBody::AgentMessage(AgentMessagePayload {
                    agent_id: AgentId::from_raw("main"),
                    task_id: Some(task_id),
                    text,
                    stream_id: None,
                    chunk_index: None,
                    is_final: Some(true),
                    speakable: Some(true),
                }),
            )?;
        } else if !summary.trim().is_empty() {
            self.emit(
                &run,
                EventBody::AgentMessage(AgentMessagePayload {
                    agent_id: AgentId::from_raw("planner"),
                    task_id: None,
                    // 收尾汇报常带着拼接留下的空行，开头的 "\n\n" 在气泡里
                    // 就是一块空白，别让它顶在最前面。
                    text: summary.trim().to_string(),
                    stream_id: None,
                    chunk_index: None,
                    is_final: Some(true),
                    speakable: Some(true),
                }),
            )?;
        }

        // 沉淀一条任务经验到 L1。表里那行和事件里那条用**同一个 id**：
        // 分两个的话，将来想从界面上的"脑子亮了一下"反查到具体经验就得靠猜。
        // 先写表再发事件：写入口会去重，重复的经验**不该再发事件** ——
        // 回放里"脑子亮了几次"必须等于"真正新增了几条经验"，否则是假信号。
        //
        // 没有可复用的做法就**不记**：纯问答存进去的"经验"只是这一轮的答案，
        // 下一轮问别的城市时它会把上一个答案带进来（真踩过）。
        // 这一轮学到的东西写进**这个项目自己的桶**；主桶（main）是跨项目公共层。
        // 事件里的 scope_ref 与存储用同一个名字，面板反查才不会对不上。
        let memory_project = project.clone().unwrap_or_else(|| "main".to_string());
        let memory_scope_ref = format!("project:{memory_project}");
        if let Some(lesson) = compose_lesson(user_input, &events) {
            let learned_enough = self
                .bus
                .with_store(|s| {
                    let skills =
                        s.recent_skills_in(&memory_project, crate::store::MAX_ACTIVE_LESSONS)?;
                    let statuses = s.memory_statuses("skill")?;
                    Ok(skills.iter().any(|r| {
                        statuses.get(&r.id).map(|x| x == "mature").unwrap_or(false)
                            && (crate::core::skills::covers_theme(&r.title, user_input)
                                || crate::core::skills::covers_theme(&r.summary, user_input)
                                || crate::core::skills::covers_theme(&r.body, user_input))
                    }))
                })
                .unwrap_or(false);
            if learned_enough {
                tracing::info!(
                    "技能已成熟，跳过本轮同类经验沉淀：{}",
                    truncate(user_input, 24)
                );
            } else {
                let memory_id = MemoryId::new();
                let saved = self.bus.with_store(|s| {
                    s.save_lesson_in(
                        &memory_project,
                        memory_id.as_str(),
                        &run,
                        &lesson,
                        crate::bus::now_ms(),
                    )
                })?;
                if !saved.duplicated {
                    self.emit(
                        &run,
                        EventBody::MemorySaved(MemorySavedPayload {
                            kind: MemoryKind::Experience,
                            scope: MemoryScope::Project,
                            scope_ref: Some(memory_scope_ref.clone()),
                            memory_id: memory_id.clone(),
                            summary: lesson.clone(),
                            salience: 0.6,
                        }),
                    )?;
                }
            }
        }

        // L2 技能层（最小版）：把反复命中的同主题经验聚成技能条目。
        // 技能**不参与** L1 注入（召回只吃 kind='lesson'），它是更高一层的
        // 合并视图 —— 攒够了才沉淀（≥3 条成员且合计命中 ≥5），同簇再扫到
        // 会被 store 判重拦下，"技能亮了几次"等于真实新增数。
        // 聚类读池失败 / 写库失败都只 warn：技能是锦上添花，不该炸掉整轮收尾。
        // 只读本项目桶 + 主桶：别的项目学到的经验不能变成这个项目的技能。
        match self.bus.with_store(|s| {
            s.recent_lesson_rows_in(&memory_project, crate::store::MAX_ACTIVE_LESSONS)
        }) {
            Ok(rows) => {
                // 已有技能先取出来：同主题经验不能再长出一条重复技能，
                // 否则一次召回会同时注入“导入的天气技能 + 自进化的天气技能”。
                // 判重必须看**全部未归档技能**，包括 `draft`：草稿不参加召回，
                // 但已经落库；只查 recall 会让下一轮把同一批经验再长一遍。
                let existing_skills = self
                    .bus
                    .with_store(|s| s.recent_skills_in(&memory_project, 512))
                    .unwrap_or_default();
                // 单人通道：同一条做法被反复命中 3 次，自己就长成技能草稿。
                // 不靠"三条长得像"的簇 —— 天气这种活每次记的都是同一句，
                // 去重后永远只有一条，按簇规则永远沉淀不出来。
                for row in &rows {
                    let Some((title, body, skill_summary)) =
                        crate::core::skills::promote_single_lesson(row)
                    else {
                        continue;
                    };
                    if existing_skills
                        .iter()
                        .any(|s| crate::core::skills::covers_theme(&body, &s.body))
                    {
                        tracing::debug!("跳过技能草稿：已有同主题技能「{}」", title);
                        continue;
                    }
                    let skill_id = MemoryId::new();
                    match self.bus.with_store(|s| {
                        s.save_skill_in(
                            &memory_project,
                            skill_id.as_str(),
                            &run,
                            &title,
                            &body,
                            &skill_summary,
                            crate::bus::now_ms(),
                        )
                    }) {
                        Ok(s) if !s.duplicated => {
                            self.emit(
                                &run,
                                EventBody::MemorySaved(MemorySavedPayload {
                                    kind: MemoryKind::Skill,
                                    scope: MemoryScope::Global,
                                    scope_ref: Some("skill:global".into()),
                                    memory_id: skill_id,
                                    summary: title,
                                    salience: 0.5,
                                }),
                            )?;
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!("单条经验升技能失败（不影响本轮）：{e}"),
                    }
                }
                for cluster in crate::core::skills::cluster_lessons(&rows) {
                    if !crate::core::skills::should_promote(&cluster) {
                        continue;
                    }
                    let (title, body, skill_summary) = crate::core::skills::render(&cluster);
                    let skill_id = MemoryId::new();
                    match self.bus.with_store(|s| {
                        s.save_skill_in(
                            &memory_project,
                            skill_id.as_str(),
                            &run,
                            &title,
                            &body,
                            &skill_summary,
                            crate::bus::now_ms(),
                        )
                    }) {
                        Ok(s) if !s.duplicated => {
                            self.emit(
                                &run,
                                EventBody::MemorySaved(MemorySavedPayload {
                                    kind: MemoryKind::Skill,
                                    scope: MemoryScope::Global,
                                    scope_ref: Some("skill:global".into()),
                                    memory_id: skill_id,
                                    summary: title,
                                    salience: 0.5,
                                }),
                            )?;
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!("技能沉淀写失败（不影响本轮）：{e}"),
                    }
                }
            }
            Err(e) => tracing::warn!("经验池读失败，技能沉淀跳过（不影响本轮）：{e}"),
        }

        // L3 反思层 · 另一半（第十五批）：错误模式聚类 —— 反复出现的同型打回
        // 沉淀成 kind='pattern' 的"别再犯"条目，下一轮与经验/技能同场竞争注入。
        // 数据源是跨 run 的打回文案：错误模式天然是跨轮现象。失败只 warn，
        // 与技能沉淀同规 —— 反思是锦上添花，不该炸掉整轮收尾。
        match self
            .bus
            .with_store(|s| s.rejection_texts(crate::store::MAX_ACTIVE_LESSONS))
        {
            Ok(reasons) => {
                for cluster in crate::core::patterns::cluster_rejections(&reasons) {
                    if !crate::core::patterns::should_promote(&cluster) {
                        continue;
                    }
                    let (title, body, summary) = crate::core::patterns::render(&cluster);
                    let pattern_id = MemoryId::new();
                    match self.bus.with_store(|s| {
                        s.save_pattern(
                            pattern_id.as_str(),
                            &run,
                            &title,
                            &body,
                            &summary,
                            crate::bus::now_ms(),
                        )
                    }) {
                        Ok(s) if !s.duplicated => {
                            self.emit(
                                &run,
                                EventBody::MemorySaved(MemorySavedPayload {
                                    kind: MemoryKind::Pattern,
                                    scope: MemoryScope::Project,
                                    scope_ref: Some("project:tokenbuddy".into()),
                                    memory_id: pattern_id,
                                    summary: title,
                                    salience: 0.5,
                                }),
                            )?;
                        }
                        Ok(_) => {}
                        Err(e) => tracing::warn!("错误模式沉淀写失败（不影响本轮）：{e}"),
                    }
                }
            }
            Err(e) => tracing::warn!("打回文案读失败，错误模式沉淀跳过（不影响本轮）：{e}"),
        }

        // L3 反思层（最小版）：池子治理 —— 休眠经验出池。30 天没被判重刷新
        // 也从未被注入（hits=0）的经验，没证明过有用还占扫描预算，归档出池
        // （SQLite 改 status，行保留可审计）。反思是静默治理：不发事件，
        // 可观测面是 /api/lessons 里条目消失 + 日志。失败只 warn 不炸收尾。
        match self.bus.with_store(|s| {
            s.recent_lesson_rows_in(&memory_project, crate::store::MAX_ACTIVE_LESSONS)
        }) {
            Ok(rows) => {
                let dormant = crate::core::reflect::dormant_lesson_ids(&rows, crate::bus::now_ms());
                if !dormant.is_empty() {
                    let refs: Vec<&str> = dormant.iter().map(String::as_str).collect();
                    match self.bus.with_store(|s| s.archive_lessons(&refs)) {
                        Ok(()) => tracing::info!(
                            "L3 反思：{} 条休眠经验归档出池（{}）",
                            dormant.len(),
                            dormant.join(", ")
                        ),
                        Err(e) => tracing::warn!("休眠归档写失败（不影响本轮）：{e}"),
                    }
                }
            }
            Err(e) => tracing::warn!("经验池读失败，反思跳过（不影响本轮）：{e}"),
        }

        // 交付物已在判意图之前落盘（见上），这里只补齐事件数：
        // 中间还追加过 intent.verdict，少算它 `RunReport.events` 会和库里对不上。
        let events = self.bus.events_of(&run)?;
        let board = crate::domain::replay(&events);
        self.bus.with_store(|s| s.save_board(&board))?;
        self.bus
            .with_store(|s| s.finish_run(&run, &summary, cost_usd))?;

        Ok(RunReport {
            run_id: run,
            tasks,
            events: events.len() as u64,
            rejections,
            approvals_asked,
            approvals_resolved,
            duration_ms,
            cost_usd,
            asked,
            cancelled: false,
            summary,
            intent,
        })
    }

    fn block_dependents(&self, run: &RunId, slots: &mut [Slot]) -> Result<(), OrchestratorError> {
        // 计划不保证拓扑顺序。每轮只传播已经确定的终态，不把暂未完成的依赖当成失败。
        loop {
            let unavailable: HashMap<_, _> = slots.iter()
                .filter(|s| matches!(s.task.state, TaskState::Denied | TaskState::Failed | TaskState::Blocked))
                .map(|s| (s.task.id.clone(), s.task.title.clone()))
                .collect();
            let mut changed = false;
            for s in slots.iter_mut().filter(|s| s.task.state == TaskState::Planning) {
                if let Some((dep, title)) = s.task.deps.iter().find_map(|d| unavailable.get_key_value(d)) {
                    self.emit(run, EventBody::TaskBlocked(TaskBlockedPayload {
                        task_id: s.task.id.clone(),
                        dependency: dep.clone(),
                        reason: format!("前置任务「{title}」未交付"),
                    }))?;
                    s.task.state = TaskState::Blocked;
                    changed = true;
                }
            }
            if !changed { return Ok(()); }
        }
    }

    /// 同一波次里，一个人只领一件活，剩下的下一轮再派。
    fn limit_by_agent(&self, slots: &[Slot], eligible: &[usize]) -> Vec<usize> {
        let mut count: HashMap<&AgentId, usize> = HashMap::new();
        let mut out = Vec::new();
        for &i in eligible {
            match slots[i].task.assignee.as_ref() {
                Some(who) => {
                    let n = *count.get(who).unwrap_or(&0);
                    if n >= self.max_per_agent {
                        continue;
                    }
                    *count.entry(who).or_insert(0) += 1;
                }
                None => {}
            }
            out.push(i);
        }
        out
    }

    /// 只读地算一遍看板（不落库），给调用方做一致性比对
    pub fn board_of(&self, run: &RunId) -> Result<BoardState, OrchestratorError> {
        let events = self.bus.events_of(run)?;
        Ok(crate::domain::replay(&events))
    }

    pub fn agents(&self) -> &[Agent] {
        &self.agents
    }
}

/* ================================================================== *
 * 单任务：派活 → 执行 → 验收 → 打回/收工
 * ================================================================== */

/// 按任务挑技能（A3：按 Agent 分发）。
///
/// 一轮注入的经验/技能原本是**一份**，发给所有执行器 —— 干研究的人拿到的
/// 可能是"写周报别用表格"，与他手上的活毫无关系，纯占 prompt。这里只把与
/// **本任务**字面沾边的最多两条发给执行它的人；不沾边就一条都不发。
///
/// 为什么用字面相似度而不是语义：池子里每轮只有 3 条注入，本来就按整轮输入
/// 选过一遍，这里做的是"二次分发"，不是重新召回 —— 字面就够，且可解释。
///
/// 阈值定得很低（0.02）：Ochiai 是 bigram 口径，一段 20 字的中文正文与任务
/// 只共享"搜索"一个词时得分也只有 0.05。这里要挡的是"完全不相干"，
/// 不是"相关性不够高" —— 相关性已经由上一层的召回打过分了。
fn skills_for_task(injected: &[(String, String)], task: &Task) -> Vec<String> {
    let text = format!("{} {}", task.title, task.goal);
    let mut hits: Vec<(f64, &String)> = injected
        .iter()
        .map(|(_, body)| (crate::core::lessons::ochiai(body, &text), body))
        .filter(|(score, _)| *score > 0.02)
        .collect();
    hits.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    hits.into_iter().take(2).map(|(_, b)| b.clone()).collect()
}

#[allow(clippy::too_many_arguments)]
async fn execute_one(
    bus: Arc<EventBus>,
    run: RunId,
    runtime: Option<Arc<dyn AgentRuntime>>,
    reviewer: Arc<dyn SoftReviewer>,
    broker: Arc<dyn ApprovalBroker>,
    cancel: CancelToken,
    task: Task,
    mut prior_issues: Vec<ReviewIssue>,
    pass_score: f64,
    max_attempts: u32,
    teammates: Vec<TeammateStatus>,
    // 本轮注入 prompt 的经验 `(id, 正文)`；空 = 这轮没用经验，不用问采纳。
    injected_lessons: Vec<(String, String)>,
    // **只发给这个任务执行者**的技能正文（A3：按 Agent 分发）。
    task_skills: Vec<String>,
    // 这一轮选中的项目目录；空 = 工作区根。只影响 shell 的 cwd。
    project: Option<String>,
    // 当前项目自己的长期事实（已渲染成 prompt 段落）。
    project_facts: String,
    // 这个会话之前的轮次 `(用户说了什么, 答了什么)`。子 Agent 不拿聊天记录：
    // 它们的任务 goal 已经由拆解器写成自足的说明，再塞聊天只会烧窗口。
    history: Vec<(String, String)>,
    // 这一轮属于哪个会话，以及往哪里登记 Agent 的计划（`update_plan`）。
    // 没有会话/没接计划板时工具会明确说"登记不了"，不会假装写成功。
    session: Option<String>,
    plan: crate::core::plan::PlanSlot,
) -> Result<TaskExecution, BusError> {
    let assignee = task.assignee.clone();
    let prior_chat: Vec<(String, String)> = if assignee
        .as_ref()
        .map(|a| a.as_str() == "main")
        .unwrap_or(false)
    {
        history
    } else {
        Vec::new()
    };

    let Some(rt) = runtime else {
        let who = assignee
            .as_ref()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "(未指派)".into());
        bus.emit(EventDraft::new(
            &run,
            Orchestrator::planner_actor(),
            EventBody::Error(crate::domain::event::ErrorPayload {
                scope: "dispatch".into(),
                code: "NO_RUNTIME".into(),
                message: format!("Agent {who} 没有可用执行器"),
                retryable: false,
                task_id: Some(task.id.clone()),
                agent_id: assignee.clone(),
                tool_call_id: None,
            }),
        ))?;
        bus.emit(EventDraft::new(
            &run,
            Orchestrator::planner_actor(),
            EventBody::TaskFailed(TaskFailedPayload {
                task_id: task.id.clone(),
                reason: format!("{who} 没有可用执行器"),
                score: None,
            }),
        ))?;
        return Ok(TaskExecution {
            state: TaskState::Failed,
            attempts: 0,
            score: None,
            issues: vec![ReviewIssue::blocker("runtime", format!("{who} 无执行器"))],
            cost_usd: 0.0,
            summary: None,
        });
    };

    let agent_id = assignee.unwrap_or_else(|| AgentId::from_raw("agent:unknown"));
    let mut attempt = 0u32;
    let mut cost = 0.0;
    let mut last_score = None;

    loop {
        attempt += 1;

        bus.emit(EventDraft::new(
            &run,
            Orchestrator::planner_actor(),
            EventBody::TaskDispatched(TaskDispatchedPayload {
                task_id: task.id.clone(),
                to: agent_id.clone(),
                attempt,
                summary: task.goal.clone(),
                // 验收标准必须随任务一起派出去，不许事后补
                acceptance: task.acceptance.clone(),
                deadline_at: task.deadline_at,
                context_digest: None,
            }),
        ))?;

        let emit = Emitter::new(
            bus.clone(),
            run.clone(),
            agent_id.clone(),
            task.id.clone(),
            broker.clone(),
        );
        let started = crate::bus::now_ms();
        let result = match rt
            .run(RunRequest {
                task: &task,
                attempt,
                emit: &emit,
                prior_issues: &prior_issues,
                teammates: &teammates,
                skills: &task_skills,
                history: &prior_chat,
                project: project.as_deref(),
                project_facts: &project_facts,
                cancel: &cancel,
                session: session.as_deref(),
                plan: plan.clone(),
            })
            .await
        {
            Ok(r) => r,
            Err(RuntimeError::Denied(reason)) => crate::domain::entity::TaskResult {
                denied: true,
                ..crate::domain::entity::TaskResult::new(reason)
            },
            Err(e) => {
                let retryable = matches!(
                    e,
                    RuntimeError::Failed {
                        retryable: true,
                        ..
                    }
                );
                // 中间失败只要还会重试，就别往时间线上打红叉 —— 用户看到
                // 一条“出错”紧接着一条正常答复，会以为这轮又炸了。改成一条
                // 普通的进度备注把原因留着；真正的终态失败下面照旧发 error。
                if retryable && attempt < max_attempts {
                    bus.emit(EventDraft::new(
                        &run,
                        Orchestrator::planner_actor(),
                        EventBody::TaskUpdated(TaskUpdatedPayload {
                            task_id: task.id.clone(),
                            note: Some(format!(
                                "第 {attempt} 次没过，正在自动重试：{}",
                                e.to_string().chars().take(60).collect::<String>()
                            )),
                            progress: None,
                            partial_artifacts: Vec::new(),
                            eta_ms: None,
                        }),
                    ))?;
                } else {
                    bus.emit(EventDraft::new(
                        &run,
                        Orchestrator::planner_actor(),
                        EventBody::Error(crate::domain::event::ErrorPayload {
                            scope: "subagent".into(),
                            code: "RUNTIME_ERROR".into(),
                            message: e.to_string(),
                            retryable,
                            task_id: Some(task.id.clone()),
                            agent_id: Some(agent_id.clone()),
                            tool_call_id: None,
                        }),
                    ))?;
                }
                if !retryable || attempt >= max_attempts {
                    // 必须发终态事件：只把结果 return 回去，事件流里最后一条还是
                    // task.dispatched，看板会一直显示"进行中"，前端也以为这轮没完。
                    bus.emit(EventDraft::new(
                        &run,
                        Orchestrator::planner_actor(),
                        EventBody::TaskFailed(TaskFailedPayload {
                            task_id: task.id.clone(),
                            reason: e.to_string(),
                            score: last_score,
                        }),
                    ))?;
                    return Ok(TaskExecution {
                        state: TaskState::Failed,
                        attempts: attempt,
                        score: last_score,
                        issues: vec![ReviewIssue::blocker("runtime", e.to_string())],
                        cost_usd: cost,
                        summary: None,
                    });
                }
                prior_issues = vec![ReviewIssue::major(
                    "runtime",
                    e.to_string(),
                    "按错误信息修复后重试",
                )];
                continue;
            }
        };
        cost += result.cost_usd.unwrap_or(0.0);
        let summary = result.summary.clone();
        let duration_ms = (crate::bus::now_ms() - started).max(0) as u64;

        /* ---- 用户拒绝：按用户意愿收尾，不再拿硬标准打回 ---- */
        // 用户点了“拒绝”之后，文件当然不符合"内容必须是 xxx"的硬校验。
        // 这不是交付不合格，是用户改主意了；再重试只会反复弹同一张审批。
        if result.denied {
            bus.emit(EventDraft::new(
                &run,
                Orchestrator::planner_actor(),
                EventBody::TaskDenied(TaskCompletedPayload {
                    task_id: task.id.clone(),
                    result,
                    duration_ms,
                    score: None,
                }),
            ))?;
            return Ok(TaskExecution {
                state: TaskState::Denied,
                attempts: attempt,
                score: None,
                issues: Vec::new(),
                cost_usd: cost,
                summary: Some(summary),
            });
        }

        /* ---- 两层验收 ---- */
        // 主助理自己的一句话回答不需要"验收"：用户已经看到回答了，
        // 再让另一个模型去打 58 分、再重做一遍，只会把 30 秒的问答拖成 76 秒，
        // 而且"内容单薄"这种评语对一句天气回答毫无意义。
        // 只有带硬标准的活（真的产出文件/必须含某字段）才继续走校验。
        let direct_answer = agent_id.as_str() == "main"
            && !task
                .acceptance
                .iter()
                .any(|a| a.kind == crate::domain::entity::CriterionKind::Hard);
        if direct_answer {
            bus.emit(EventDraft::new(
                &run,
                Orchestrator::planner_actor(),
                EventBody::TaskCompleted(TaskCompletedPayload {
                    task_id: task.id.clone(),
                    result,
                    duration_ms,
                    // 不给分：主助理自答没有"验收分数"这回事
                    score: None,
                }),
            ))?;
            return Ok(TaskExecution {
                state: TaskState::Done,
                attempts: attempt,
                score: None,
                issues: Vec::new(),
                cost_usd: cost,
                summary: Some(summary),
            });
        }
        // 注入的经验最多带前 4 条去问"有没有用上"：验收 prompt 已装了大段交付
        // 内容，再塞十几条经验会把 6000 字的截断线提前吃掉。没问到的保持 NULL
        // （= 没观测到），比逼模型硬答更诚实。
        let review_lessons: Vec<(String, String)> =
            injected_lessons.iter().take(4).cloned().collect();
        let hard = run_hard_checks(&task.acceptance, &result);
        let soft = reviewer
            .review(SoftReviewInput {
                task: &task,
                result: &result,
                attempt,
                prior_issues: &prior_issues,
                lessons: &review_lessons,
            })
            .await;
        last_score = Some(soft.score);

        // 经验采纳信号：验收这次顺手回答了"注入的经验有没有痕迹"，就落一笔。
        // 写库失败只 warn —— 对账缺一格不该炸掉正在跑的任务。
        // true / false 的覆盖语义在 store 里：true 直接写 1，false 只在 NULL 时写 0。
        if !soft.applied.is_empty() {
            let res = bus.with_store(|s| {
                for v in &soft.applied {
                    s.mark_recall_adopted(&run, &v.id, v.applied)?;
                }
                Ok(())
            });
            if let Err(e) = res {
                tracing::warn!("经验采纳信号写失败（不影响本轮）：{e}");
            }
        }

        if hard.ok && soft.score >= pass_score {
            bus.emit(EventDraft::new(
                &run,
                Orchestrator::planner_actor(),
                EventBody::TaskCompleted(TaskCompletedPayload {
                    task_id: task.id.clone(),
                    result,
                    duration_ms,
                    // 不带上分数，看板会一直显示上一次被打回的 58 分
                    score: Some(soft.score),
                }),
            ))?;
            return Ok(TaskExecution {
                state: TaskState::Done,
                attempts: attempt,
                score: Some(soft.score),
                issues: Vec::new(),
                cost_usd: cost,
                summary: Some(summary),
            });
        }

        let mut issues = hard.failures.clone();
        issues.extend(soft.issues.clone());
        let reason = if !hard.ok {
            // ReviewIssue 自带"硬校验未过："前缀，这里不要再加一遍 ——
            // 重复前缀会让日志里出现"硬校验未过：硬校验未过：..."
            let mut r = hard
                .failures
                .first()
                .map(|i| i.message.clone())
                .unwrap_or_else(|| "硬校验未过".into());
            if hard.failures.len() > 1 {
                r.push_str(&format!("（共 {} 项未过）", hard.failures.len()));
            }
            r
        } else {
            format!("验收得分 {:.0} 低于通过线 {:.0}", soft.score, pass_score)
        };

        let will_retry = attempt < max_attempts;
        bus.emit(EventDraft::new(
            &run,
            Orchestrator::planner_actor(),
            EventBody::TaskRejected(TaskRejectedPayload {
                task_id: task.id.clone(),
                reason: reason.clone(),
                issues: issues.clone(),
                score: Some(soft.score),
                will_retry,
            }),
        ))?;

        if !will_retry {
            bus.emit(EventDraft::new(
                &run,
                Orchestrator::planner_actor(),
                EventBody::Error(crate::domain::event::ErrorPayload {
                    scope: "review".into(),
                    code: "MAX_ATTEMPTS".into(),
                    message: format!("已重试 {attempt} 次仍未通过，升级人工处理：{reason}"),
                    retryable: false,
                    task_id: Some(task.id.clone()),
                    agent_id: Some(agent_id.clone()),
                    tool_call_id: None,
                }),
            ))?;
            // 打回只是过程，失败才是终态。缺这条，看板停在 rejected 上，
            // 但 summary 说"未通过"，两边对不上。
            bus.emit(EventDraft::new(
                &run,
                Orchestrator::planner_actor(),
                EventBody::TaskFailed(TaskFailedPayload {
                    task_id: task.id.clone(),
                    reason: reason.clone(),
                    score: Some(soft.score),
                }),
            ))?;
            return Ok(TaskExecution {
                state: TaskState::Failed,
                attempts: attempt,
                score: Some(soft.score),
                issues,
                cost_usd: cost,
                summary: Some(summary),
            });
        }

        // 把意见带回下一轮：让它只补缺口，不推倒重写
        prior_issues = issues;
    }
}

/// 把一轮里真正值得复用的东西压成一条经验。
///
/// 原来这里存的是「3 个任务、打回 2 次、通过线 75」这种统计 ——
/// 数字看着像记忆，下一轮模型读到了也不知道该改什么。后来改成存
/// 「最后被采纳的是：<这一轮的答案>」，仍然错：答案是一次性的（"北京 23℃"），
/// 下次问上海时它只会把北京的温度带进来。
///
/// **真正的经验是"这活怎么干"**：走哪个工具、哪里失败过、被打回卡在哪。
/// 所以这里只认 tool.call 与 task.rejected；纯问答（没工具、没打回）不记 ——
/// 一条没有复用价值的经验比没有更糟，它会占掉 prompt 里最贵的开头几行。
/// 从前端送进来的那句里抠出项目目录。
///
/// 只认 `项目目录：X/` 这一行，只取第一层目录名：项目是工作区里的顶层目录，
/// 允许 `../../` 或反斜杠会把 shell 的 cwd 带出沙箱。认不出就当没选项目。
pub fn conversation_input(input: &str) -> String {
    // 「项目目录：main/」是前端塞进来的上下文注记，不是用户说的话。
    // 不剥掉的话，planner 会把整句理解成"让我记住项目目录"，于是回一句
    // 「这轮只是记东西」而不回应用户真正的「下午好」——项目注记永远在，
    // 每一句闲聊都会被它带偏。附件注记先保留：写手要靠路径读文件。
    let mut lines = Vec::new();
    let mut skipped_project = false;
    for line in input.lines() {
        let t = line.trim();
        if !skipped_project && (t.starts_with("项目目录：") || t.starts_with("项目目录:"))
        {
            skipped_project = true;
            continue;
        }
        lines.push(line);
    }
    while lines.first().map(|l| l.trim().is_empty()).unwrap_or(false) {
        lines.remove(0);
    }
    while lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines.join("\n")
}

pub fn project_from_input(input: &str) -> Option<String> {
    let line = input
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("项目目录：") || l.starts_with("项目目录:"))?;
    let raw = line
        .split_once('：')
        .or_else(|| line.split_once(':'))
        .map(|(_, v)| v)?;
    let name = raw
        .trim()
        .trim_end_matches(['/', '\\'])
        .split(['/', '\\'])
        .next()?
        .trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(':')
        || name.contains("..")
        || name.chars().any(|c| c.is_control())
    {
        return None;
    }
    Some(name.to_string())
}

fn compose_lesson(user_input: &str, events: &[Event]) -> Option<String> {
    fn push(v: &mut Vec<String>, text: &str) {
        let t: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        // 一条 issue 常把「问题；要求；复述任务」拼在一起，写到经验里既重复
        // 又把本轮任务名带进去。经验只要第一句：问题是什么。
        let t = t.split(['；', ';']).next().unwrap_or(&t);
        let t: String = t.chars().take(70).collect();
        // 原文常自带句号，拼进「…的是：{}。」会变成"。。"
        let t = t
            .trim_end_matches(['。', '；', '.', ';', ',', '，'])
            .to_string();
        if !t.is_empty() && !v.contains(&t) {
            v.push(t);
        }
    }

    let mut pitfalls: Vec<String> = Vec::new();
    let mut tools: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for e in events {
        match &e.body {
            EventBody::TaskRejected(p) => {
                if p.issues.is_empty() {
                    push(&mut pitfalls, &p.reason);
                } else {
                    for i in &p.issues {
                        // 硬校验是这一轮任务自己带的验收（`match:...`/`minItems`），
                        // 换个任务就不成立；原样存成经验只会得到一串写死文件名的噪音。
                        if i.message.starts_with("硬校验未过") {
                            continue;
                        }
                        push(&mut pitfalls, &i.message);
                        if let Some(s) = &i.suggestion {
                            push(&mut pitfalls, s);
                        }
                    }
                }
            }
            EventBody::ToolCall(p) => match p.phase {
                crate::domain::event::ToolCallPhase::End => push(&mut tools, &p.tool),
                // 失败过的工具要留痕：下次先确认网络/参数，别一上来就重试三遍
                crate::domain::event::ToolCallPhase::Failed => push(&mut failed, &p.tool),
                _ => {}
            },
            _ => {}
        }
    }
    pitfalls.truncate(3);
    tools.truncate(3);
    failed.truncate(2);

    // 天气是高频、跨城市复用的任务：经验应该记“怎么查”，不是记
    // “今天会下雨吗”这一轮的答案或被打回的原话。否则下一轮问另一个城市时，
    // 注入的只会是上一轮的问题，既没用又占 prompt。
    let asks_weather = ["天气", "气温", "下雨", "下雪", "冷不冷", "热不热"]
        .iter()
        .any(|k| user_input.contains(k));
    if asks_weather && (!tools.is_empty() || !failed.is_empty()) {
        let mut s = String::from(
            "查天气：先确定城市（用户常住地 → IP 定位 → 用户点名的城市），再走实时数据源；回答必须附来源链接。",
        );
        if !failed.is_empty() {
            s.push_str(&format!(
                " {} 失败过，先核对参数与网络再重试。",
                failed.join("、")
            ));
        }
        return Some(s);
    }

    // **只有"工具调用成功"不算经验。** 真机里这条生成过几十条
    // 「走 fs.read 拿到结果。」：它没有可复用的做法，却会占掉注入位、
    // 还会被升成技能草稿。必须真踩过坑（打回）或真失败后恢复，才值得记。
    if pitfalls.is_empty() && failed.is_empty() {
        return None;
    }

    // 只带"做法"的经验不带本轮输入前缀：这类经验的价值就在于**跨任务复用**，
    // 每条都挂一句"「广州今天天气怎么样」"会让 16 条里 14 条是同一条，
    // 去重也拦不住，注入时又挤掉真正不同的经验。
    // 打回原因要带前缀 —— "哪一句被打回"是判断适用场景的关键信息。
    let mut s = if pitfalls.is_empty() {
        String::new()
    } else {
        format!("「{}」这一轮：", truncate(user_input, 20))
    };
    if !tools.is_empty() {
        s.push_str(&format!("走 {} 拿到结果。", tools.join("、")));
    }
    if !failed.is_empty() {
        s.push_str(&format!(
            "{} 失败过，先核对参数与网络再重试。",
            failed.join("、")
        ));
    }
    if !pitfalls.is_empty() {
        s.push_str(&format!("被打回时卡在：{}。", pitfalls.join("；")));
    }
    Some(s)
}

/// 交付文档里给人看的任务状态。事件里仍是 `TaskState` 的 snake_case 原值，
/// 这里只做展示层翻译 —— 把展示用语写进契约，改文案就得改协议，不值得。
fn state_label(s: TaskState) -> &'static str {
    match s {
        TaskState::Done => "已交付",
        TaskState::Failed => "未通过",
        TaskState::Denied => "已拒绝",
        TaskState::Blocked => "依赖阻塞",
        TaskState::Rejected | TaskState::Redo => "待重做",
        TaskState::Planning | TaskState::Created => "未开工",
        TaskState::Dispatched | TaskState::Running | TaskState::Review => "进行中",
    }
}

fn compose_summary(
    _user_input: &str,
    tasks: &[TaskSummary],
    rejections: u32,
    duration_ms: u64,
    cost_usd: f64,
) -> String {
    let done = tasks.iter().filter(|t| t.state == TaskState::Done).count();
    let failed: Vec<&TaskSummary> = tasks
        .iter()
        .filter(|t| t.state == TaskState::Failed)
        .collect();

    // 主助理自己接的单：没有"交付"这回事，成功失败都不该生成
    // 「做完了：1 个任务里 1 个交付」的运行汇报。成功时回答本身就是消息；
    // 失败时由上层发一条 main 的错误说明，别让汇报冒充回答。
    let one_shot = tasks.len() == 1
        && tasks[0]
            .assignee
            .as_ref()
            .map(|a| a.as_str() == "main")
            .unwrap_or(false);
    if one_shot {
        return String::new();
    }

    let mut s = format!(
        "本轮结束：{} 个任务里 {} 个交付，打回 {} 次，用时 {:.1}s，花费 ${:.4}。",
        tasks.len(),
        done,
        rejections,
        duration_ms as f64 / 1000.0,
        cost_usd
    );
    if !failed.is_empty() {
        s.push_str(&format!(
            "有 {} 个没过：{}。",
            failed.len(),
            failed
                .iter()
                .map(|t| t.title.as_str())
                .collect::<Vec<_>>()
                .join("、")
        ));
    }
    for state in [TaskState::Denied, TaskState::Blocked] {
        let count = tasks.iter().filter(|t| t.state == state).count();
        if count > 0 {
            s.push_str(&format!("{} {} 项。", state_label(state), count));
        }
    }
    let retried: Vec<String> = tasks
        .iter()
        .filter(|t| t.attempts > 1)
        .map(|t| format!("{}（{} 次）", t.title, t.attempts))
        .collect();
    if !retried.is_empty() {
        s.push_str(&format!("重做过：{}。", retried.join("、")));
    }
    s
}

/// 用户这句话里有没有"要动手做"的动作，而不是只在交代长期偏好。
///
/// 只用来救拆解器把任务误判成"只记住"的场景：宁可当任务跑一遍，
/// 也不要回一句"好，记下了"把真正的请求吞掉。
fn looks_like_action_request(text: &str) -> bool {
    const ACTIONS: [&str; 20] = [
        "看一下",
        "看看",
        "查一下",
        "查查",
        "搜一下",
        "找一下",
        "找出",
        "列出",
        "统计",
        "整理",
        "分析",
        "比较",
        "读取",
        "打开",
        "运行",
        "执行",
        "生成",
        "写一个",
        "写一份",
        "创建",
    ];
    if ACTIONS.iter().any(|a| text.contains(a)) {
        return true;
    }
    // "只读，不要修改任何文件"里也有"修改"，但它不是要求改文件。
    // 只有出现明确的"帮我改/请修改/修好/重写"才算动作。
    ["帮我改", "请修改", "修好", "修复", "重写", "改成", "改为"]
        .iter()
        .any(|a| text.contains(a))
}

/// 用户对追问的"元反馈"：不是在回答缺的那块信息，而是在拒绝继续被问。
///
/// 真人原话：「不要问我，你还没看技能文件吗干读」「别问了你自己看着办」。
/// 这种回答里没有可用于拆图的新信息，把它原样塞进二次拆解 prompt，
/// 小模型反而会把它当成"任务变了"或者再问一句，最后撞上追问硬上限、
/// 任务凭空消失。识别出这类话后直接按原问题兜底派活，并明确禁止再问。
fn is_stop_asking_reply(text: &str) -> bool {
    let t: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && !"，。、；：,.!?！？；：~".contains(*c))
        .collect();
    const MARKS: &[&str] = &[
        "不要问我",
        "别问我",
        "不用问我",
        "不需问我",
        "不要再问",
        "别再问",
        "不要问了",
        "别问了",
        "不用问了",
        "你自己看",
        "你自己看着办",
        "自己看着办",
        "你自己判断",
        "自己判断",
        "你看着办",
        "自己决定",
        "你决定",
        "随便",
        "都行",
        "你说了算",
        "按你的来",
        "先做",
        "直接做",
        "直接开工",
        "继续做",
    ];
    if MARKS.iter().any(|m| t.contains(*m)) {
        return true;
    }
    // 「你还没看文件吗」「你没读技能吗」——责问式反问，同样是拒绝回答。
    (t.contains("没看") || t.contains("没读") || t.contains("不看"))
        && (t.contains("文件") || t.contains("技能") || t.contains("文档"))
}

/// 追问走不下去时按用户原话造一张最小任务图。
///
/// 只在两种情况下用：用户明确拒绝再答（"不要问我"），或拆解器第二次追问
/// 撞上硬上限。共同点是用户原话本身已经足够开工，只是模型不肯下判断。
/// 复用主助理 + 软验收，和"拆解器误判为闲聊"那条兜底保持同一形状。
fn fallback_plan(user_input: &str, why: &str) -> PlanDraft {
    PlanDraft {
        rationale: format!("{why}；按用户原话直接派给主助理，不写记忆"),
        tasks: vec![TaskDraft {
            key: "main".into(),
            title: truncate(user_input, 20),
            goal: user_input.to_string(),
            assignee: AgentId::from_raw("main"),
            acceptance: vec![AcceptanceCriterion::soft(
                "d1",
                "交付内容直接回应任务目标，不含未标明的推断",
                1.0,
            )],
            deps: Vec::new(),
        }],
        remember: Vec::new(),
    }
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// 产物落盘占位：真实执行器写文件，这里只给出路径，避免演示脚本在仓库里造垃圾文件。
pub fn placeholder_artifact(path: &str) -> Artifact {
    Artifact::text("文件", path)
}

#[cfg(test)]
#[path = "orchestrator_tests.rs"]
mod tests;

