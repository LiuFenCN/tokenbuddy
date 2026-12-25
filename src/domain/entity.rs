//! 领域实体 —— 事件 payload 引用的对象。
//!
//! 约束：
//!  - 全部可 JSON 序列化（跨 WebSocket 传输、可落库回放）
//!  - 不持有 `Instant` / 文件句柄 / 闭包，时间一律 epoch 毫秒
//!  - 字段名对外用 camelCase（与前端一致），Rust 侧保持 snake_case

use serde::{Deserialize, Serialize};

// 重新导出：payload 里到处是这些 ID，让调用方只用记 `entity::` 一个入口
pub use super::ids::{ActorId, AgentId, ApprovalId, EventId, MemoryId, RunId, TaskId, ToolCallId};

/* ================================================================== *
 * 枚举：状态与分类
 * ================================================================== */

/// 子 Agent 的生命周期状态。3D 层直接拿它驱动 avatar 姿态。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Idle,
    Thinking,
    Working,
    Done,
    Error,
}

impl AgentState {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentState::Idle => "idle",
            AgentState::Thinking => "thinking",
            AgentState::Working => "working",
            AgentState::Done => "done",
            AgentState::Error => "error",
        }
    }
}

/// 任务状态。转移规则见 [`can_transition_task`]。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Created,
    Planning,
    Dispatched,
    Running,
    Review,
    Redo,
    Done,
    Rejected,
    Failed,
    Denied,
    Blocked,
}

impl Default for TaskState {
    fn default() -> Self {
        TaskState::Created
    }
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskState::Created => "created",
            TaskState::Planning => "planning",
            TaskState::Dispatched => "dispatched",
            TaskState::Running => "running",
            TaskState::Review => "review",
            TaskState::Redo => "redo",
            TaskState::Done => "done",
            TaskState::Rejected => "rejected",
            TaskState::Failed => "failed",
            TaskState::Denied => "denied",
            TaskState::Blocked => "blocked",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Denied | Self::Blocked)
    }
}

/// 工具风险分级 —— 决定它要不要过人。
///
/// 分级不是"建议"，是硬闸门：`read` 自动放行，`local_write` 要审批，
/// `external_side_effect` 必须人工点头。**未知工具一律按 external_side_effect 处理**，
/// 宁可多问一句，也不要在没意识到的时候发了邮件。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    Read,
    LocalWrite,
    ExternalSideEffect,
}

impl RiskLevel {
    pub fn requires_approval(self) -> bool {
        !matches!(self, RiskLevel::Read)
    }

    /// 从工具名推断风险。收紧优先：`bash` 一律当外部副作用，
    /// 因为它能做的事没有上界。
    pub fn infer(tool: &str) -> Self {
        let t = tool.to_ascii_lowercase();
        if t == "bash" || t == "shell" || t.starts_with("exec") {
            return RiskLevel::ExternalSideEffect;
        }
        if t.contains("write") || t.contains("edit") || t.contains("delete") || t.contains("move") {
            return RiskLevel::LocalWrite;
        }
        if t.contains("send") || t.contains("post") || t.contains("publish") || t.contains("email")
        {
            return RiskLevel::ExternalSideEffect;
        }
        RiskLevel::Read
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CriterionKind {
    /// 代码可判
    Hard,
    /// LLM 对照标准打分
    Soft,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Blocker,
    Major,
    Minor,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    File,
    Url,
    Text,
    Table,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    Preference,
    Experience,
    AgentProfile,
    Skill,
    Lesson,
    /// L3 错误模式：同型打回聚出来的"别再犯"条目（第十五批）。
    Pattern,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Global,
    User,
    Agent,
    Project,
}

/* ================================================================== *
 * Agent
 * ================================================================== */

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolRef {
    pub name: String,
    pub risk: RiskLevel,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SkillRef {
    pub name: String,
    /// L2 技能包版本，便于回滚
    pub version: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Agent {
    pub id: AgentId,
    /// "研究员" / "写手" / "审校"
    pub name: String,
    /// 职责描述，主助理据此路由
    pub role: String,
    /// 所属部门（空 = 不归部门）。拆解器可以直接按部门派活。
    #[serde(default)]
    pub dept: String,
    /// 是否该部门的部门长。拆解器写部门名时，活落到他身上。
    #[serde(default)]
    pub dept_lead: bool,
    pub tools: Vec<ToolRef>,
    pub skills: Vec<SkillRef>,
    pub state: AgentState,
    /// 3D 层用来选模型/材质，逻辑层不关心内容
    pub avatar_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_task_id: Option<TaskId>,
    /// 战力画像，由 L1 记忆层持续更新（0..1）
    pub reliability: f64,
}

impl Agent {
    pub fn new(id: impl Into<AgentId>, name: &str, role: &str, avatar_key: &str) -> Self {
        let id = id.into();
        Agent {
            avatar_key: avatar_key.to_string(),
            id,
            name: name.to_string(),
            role: role.to_string(),
            dept: String::new(),
            dept_lead: false,
            tools: Vec::new(),
            skills: Vec::new(),
            state: AgentState::Idle,
            current_task_id: None,
            reliability: 0.7,
        }
    }

    /// 归到某个部门（空字符串 = 不归部门）。
    pub fn with_dept(mut self, dept: &str) -> Self {
        self.dept = dept.to_string();
        self
    }

    /// 标记为本部门部门长（派活按部门名时优先落给他）。
    pub fn with_dept_lead(mut self, lead: bool) -> Self {
        self.dept_lead = lead;
        self
    }

    pub fn with_tool(mut self, name: &str, risk: RiskLevel) -> Self {
        self.tools.push(ToolRef {
            name: name.to_string(),
            risk,
        });
        self
    }

    pub fn with_reliability(mut self, r: f64) -> Self {
        self.reliability = r;
        self
    }
}

/* ================================================================== *
 * 验收
 * ================================================================== */

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AcceptanceCriterion {
    pub id: String,
    pub kind: CriterionKind,
    /// hard: 机器可执行断言（见 `core::review`）；soft: 给人话评审的判据
    pub check: String,
    /// 软校验打分权重，默认 1
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight: Option<f64>,
    /// 硬校验失败是否直接 rejected（默认 true）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
}

impl AcceptanceCriterion {
    pub fn hard(id: &str, check: impl Into<String>) -> Self {
        AcceptanceCriterion {
            id: id.to_string(),
            kind: CriterionKind::Hard,
            check: check.into(),
            weight: None,
            required: None,
        }
    }

    pub fn soft(id: &str, check: impl Into<String>, weight: f64) -> Self {
        AcceptanceCriterion {
            id: id.to_string(),
            kind: CriterionKind::Soft,
            check: check.into(),
            weight: Some(weight),
            required: None,
        }
    }

    pub fn is_required(&self) -> bool {
        self.required.unwrap_or(true)
    }

    pub fn weight_or_one(&self) -> f64 {
        self.weight.unwrap_or(1.0)
    }
}

pub type AcceptanceCriteria = Vec<AcceptanceCriterion>;

/// 验收挑出来的毛病。打回时必须把 `suggestion` 一起回传 ——
/// 只说"不行"不说"怎么改"，子 Agent 只能重头猜，等于烧两遍钱。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReviewIssue {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub criterion_id: Option<String>,
    pub severity: Severity,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

impl ReviewIssue {
    pub fn blocker(criterion: &str, message: impl Into<String>) -> Self {
        ReviewIssue {
            criterion_id: Some(criterion.to_string()),
            severity: Severity::Blocker,
            message: message.into(),
            suggestion: None,
        }
    }

    pub fn major(criterion: &str, message: impl Into<String>, hint: impl Into<String>) -> Self {
        ReviewIssue {
            criterion_id: Some(criterion.to_string()),
            severity: Severity::Major,
            message: message.into(),
            suggestion: Some(hint.into()),
        }
    }
}

/* ================================================================== *
 * 任务
 * ================================================================== */

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub kind: ArtifactKind,
    pub label: String,
    /// 路径 / URL / 正文
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

impl Artifact {
    pub fn text(label: &str, value: impl Into<String>) -> Self {
        Artifact {
            kind: ArtifactKind::Text,
            label: label.to_string(),
            value: value.into(),
            mime: None,
            bytes: None,
        }
    }

    pub fn url(label: &str, value: impl Into<String>) -> Self {
        Artifact {
            kind: ArtifactKind::Url,
            label: label.to_string(),
            value: value.into(),
            mime: None,
            bytes: None,
        }
    }

    /// 真的落在工作区里的文件。交付卡片只认这一类，
    /// 纯正文 artifact 是给验收看的，不该被当成“本轮交付”。
    pub fn file(label: &str, value: impl Into<String>, bytes: u64) -> Self {
        Artifact {
            kind: ArtifactKind::File,
            label: label.to_string(),
            value: value.into(),
            mime: None,
            bytes: Some(bytes),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TaskResult {
    pub summary: String,
    #[serde(default)]
    pub artifacts: Vec<Artifact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<u64>,
    /// 模型服务端上报的「命中缓存」输入 token。
    ///
    /// `None` = 这家实现没给这个字段（不是 0）—— 工作台要能分清
    /// 「没命中」和「没上报」，否则会把未知当成 0，把缓存率做成假数。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_hit_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_count: Option<u32>,
    /// 用户拒绝了任务必需的操作。验收不能再拿"文件内容对不对"去打回：
    /// 用户已经明确说不要做，重试只会反复弹同一张审批。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub denied: bool,
}

impl TaskResult {
    pub fn new(summary: impl Into<String>) -> Self {
        TaskResult {
            summary: summary.into(),
            ..Default::default()
        }
    }

    pub fn with_artifact(mut self, a: Artifact) -> Self {
        self.artifacts.push(a);
        self
    }

    /// 硬校验看的"正文"：摘要 + 所有产出物的 label/value。
    /// 只看 summary 会漏掉"结论全在附件里"的交付。
    pub fn flat_text(&self) -> String {
        let mut parts = Vec::with_capacity(1 + self.artifacts.len());
        parts.push(self.summary.clone());
        for a in &self.artifacts {
            parts.push(format!("{} {}", a.label, a.value));
        }
        parts.join("\n")
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: TaskId,
    pub run_id: RunId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<TaskId>,
    pub title: String,
    pub goal: String,
    pub acceptance: AcceptanceCriteria,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignee: Option<AgentId>,
    pub state: TaskState,
    /// task DAG 的入边
    #[serde(default)]
    pub deps: Vec<TaskId>,
    /// 已派活次数（从 0 开始，派一次 +1）。>= [`MAX_ATTEMPTS`] 升级人工。
    #[serde(default)]
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Task {
    pub fn new(run_id: &RunId, title: &str, goal: &str, now: i64) -> Self {
        Task {
            id: TaskId::new(),
            run_id: run_id.clone(),
            parent_id: None,
            title: title.to_string(),
            goal: goal.to_string(),
            acceptance: Vec::new(),
            assignee: None,
            state: TaskState::Created,
            deps: Vec::new(),
            attempts: 0,
            deadline_at: None,
            created_at: now,
            updated_at: now,
        }
    }
}

/* ================================================================== *
 * 记忆（L1）
 * ================================================================== */

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRecord {
    pub id: MemoryId,
    pub kind: MemoryKind,
    pub scope: MemoryScope,
    /// `agent:<id>` / `project:<name>`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub body: String,
    /// 注入 prompt 用的压缩版，控 token
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// 0..1 重要度，参与召回排序
    pub salience: f64,
    /// 0..1 可信度，冲突时用于仲裁
    pub confidence: f64,
    #[serde(default)]
    pub hits: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_run_id: Option<RunId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_task_id: Option<TaskId>,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

/* ================================================================== *
 * 工具调用
 * ================================================================== */

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallRecord {
    pub id: ToolCallId,
    pub run_id: RunId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    pub agent_id: AgentId,
    pub tool: String,
    pub risk: RiskLevel,
    pub args: serde_json::Value,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
}

/* ================================================================== *
 * 状态机：把流转写成代码，避免"状态漂移"
 * ================================================================== */

/// 打回上限。超过就升级人工，防止死循环烧钱。
pub const MAX_ATTEMPTS: u32 = 3;

pub fn can_transition_task(from: TaskState, to: TaskState) -> bool {
    use TaskState::*;
    match from {
        Created => matches!(to, Planning | Dispatched | Failed | Blocked),
        Planning => matches!(to, Dispatched | Failed | Blocked),
        Dispatched => matches!(to, Running | Failed | Rejected | Denied),
        Running => matches!(to, Review | Failed | Rejected | Denied),
        Review => matches!(to, Done | Rejected | Redo),
        Redo => matches!(to, Running | Failed | Rejected),
        Rejected => matches!(to, Redo | Failed | Done),
        Done | Denied | Blocked => false,
        Failed => matches!(to, Redo),
    }
}

pub fn can_transition_agent(from: AgentState, to: AgentState) -> bool {
    use AgentState::*;
    match from {
        Idle => matches!(to, Thinking | Working | Error),
        Thinking => matches!(to, Working | Idle | Error),
        Working => matches!(to, Done | Idle | Error),
        Done => matches!(to, Idle | Thinking | Working),
        Error => matches!(to, Idle | Thinking),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_states_match_ts_contract() {
        assert_eq!(
            serde_json::to_string(&TaskState::Created).unwrap(),
            "\"created\""
        );
        assert_eq!(serde_json::to_string(&TaskState::Redo).unwrap(), "\"redo\"");
    }

    #[test]
    fn risk_inference_is_conservative() {
        assert_eq!(RiskLevel::infer("web.search"), RiskLevel::Read);
        assert_eq!(RiskLevel::infer("file.write"), RiskLevel::LocalWrite);
        assert_eq!(RiskLevel::infer("bash"), RiskLevel::ExternalSideEffect);
        assert_eq!(RiskLevel::infer("unknown_tool_xyz"), RiskLevel::Read);
        // 发消息类动作必须是外部副作用，不管名字长什么样
        assert_eq!(
            RiskLevel::infer("slack.send"),
            RiskLevel::ExternalSideEffect
        );
    }

    #[test]
    fn dead_end_transitions_are_rejected() {
        assert!(!can_transition_task(TaskState::Done, TaskState::Running));
        assert!(can_transition_task(TaskState::Review, TaskState::Rejected));
        assert!(!can_transition_agent(AgentState::Idle, AgentState::Done));
    }

    #[test]
    fn flat_text_includes_artifacts() {
        let r = TaskResult::new("短").with_artifact(Artifact::url("来源A", "https://a.example"));
        assert!(r.flat_text().contains("https://a.example"));
    }
}
