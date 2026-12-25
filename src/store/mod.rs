//! 持久化抽象。
//!
//! 只认 [`Event`] 和 `BoardState`，**不知道"编排"是什么** —— 这样换存储
//! （SQLite / 内存 / 将来的 Postgres）不会碰到任何业务逻辑。
//!
//! `events` 是唯一真相源；`tasks` / `agents` / `approvals` 是可丢弃的投影表，
//! 它们存在的唯一理由是"让人能用 SQL 查"，删掉随时能由事件重建。

pub mod sqlite;

use std::collections::HashMap;

use crate::domain::event::{Event, RunId};
use crate::domain::reducer::BoardState;

pub use sqlite::SqliteStore;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("SQLite 出错：{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("文件 IO 出错：{0}")]
    Io(#[from] std::io::Error),
    #[error("事件编解码失败：{0}")]
    Codec(#[from] serde_json::Error),
    #[error("库里的事件 seq 有断档：期望 {expected}，实际 {actual}")]
    SeqGap { expected: u64, actual: u64 },
    #[error("当前存储不支持这个操作：{0}")]
    Unsupported(&'static str),
}

/// 主体台账的一行（当前状态）。`attrs` 是 JSON 文本，按需解析。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct EntityRow {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub attrs: String,
    pub status: String,
    /// 归属部门。空 = 公司级（哪个部门都能查），有值 = 该部门与主助理可见。
    pub dept: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 一条主体变更事件。只追加，撤销写反向事件，不删行。
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EntityEventRow {
    pub id: String,
    pub entity_id: String,
    pub kind: String,
    pub body: String,
    pub payload: Option<String>,
    pub source: String,
    /// 谁记的：Agent id 或账号名。空 = 老数据 / 系统自动，界面不显示。
    #[serde(default)]
    pub actor: String,
    pub run_id: Option<String>,
    pub at: i64,
}

/// 回合后抽取出来的一条候选事实。**不是**台账：采纳前只在这里躺着。
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FactCandidateRow {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub body: String,
    pub attrs: String,
    pub confidence: f32,
    pub source: String,
    pub run_id: Option<String>,
    pub status: String,
    pub created_at: i64,
    pub decided_at: Option<i64>,
}

/// 知识库里的一个文档（只存元信息，正文在 kb_chunks）。
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KbDocRow {
    pub id: String,
    pub title: String,
    pub source: String,
    pub project: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 文档切出来的一段。heading 是它所在的小节标题（没有就空）。
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KbChunkRow {
    pub id: String,
    pub doc_id: String,
    pub ord: i64,
    pub heading: String,
    pub text: String,
}

/// 检索命中：段 + 它属于哪个文档。回答里要能标到「哪份资料的哪一段」。
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KbHit {
    pub doc_id: String,
    pub title: String,
    pub source: String,
    pub heading: String,
    pub text: String,
    pub rank: f64,
}

/// 工具审批规则落库行。`deny` 表示同身份动作以后直接拒绝；`allow_always` 表示同身份动作以后免审批。
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRuleRow {
    pub rule_key: String,
    pub tool_name: String,
    pub identity: String,
    pub action: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 一次网络出口定位观测（只用于推断常住地，不是"用户说过"的事实）。
#[derive(Debug, Clone, PartialEq)]
pub struct PlaceRow {
    pub city: String,
    pub region: String,
    pub country: String,
    pub hits: u32,
    pub last_seen: i64,
}

/// 收件箱「工作中 / 已完成」用的一行：只取展示需要的字段。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InboxRunRow {
    pub run_id: String,
    pub session_id: String,
    pub session_title: String,
    pub project: String,
    pub status: String,
    pub summary: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

/// 一个会话的概览。
///
/// `runs` 是轮数，不是任务数 —— 用户问"我们聊到第几轮了"时想看的是轮数。
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRow {
    pub id: String,
    pub title: String,
    /// 这个会话属于哪个工作区（工作区里的顶层目录名）。空 = 旧数据/未归属。
    pub project: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub runs: u32,
    /// 归档过（自动或手动）。界面据此显示「已归档 · 可还原」。
    pub archived: bool,
    /// 从哪个会话分叉出来。None = 根会话。
    pub parent_session_id: Option<String>,
    /// 分叉点：父会话里的哪一轮之后另开。None = 根会话。
    pub branch_from_run_id: Option<String>,
}

/// 一个会话的分叉来源。
#[derive(Debug, Clone, PartialEq)]
pub struct SessionOrigin {
    pub parent_session_id: Option<String>,
    pub branch_from_run_id: Option<String>,
}

/// 工作台的一次项目快照。
///
/// 数据全部来自已有的 sessions / runs / events，不另建统计表：
/// 事件是唯一真相源，统计只是它的只读聚合。这样旧库也能立刻看到数据。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkbenchSnapshot {
    pub project: String,
    pub sessions_total: u32,
    pub sessions_active: u32,
    pub sessions_archived: u32,
    pub runs_total: u32,
    pub runs_done: u32,
    pub runs_running: u32,
    pub runs_failed: u32,
    /// 已完成任务数（`task.completed` 事件数）。
    pub tasks_done: u32,
    /// 打回次数（`task.rejected` 事件数）。一个任务可能被打回多次。
    pub task_rejections: u32,
    /// 运行错误事件数。
    pub errors: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// `cache_hit_tokens` 为 None 的轮次不计入；全部没上报时这里为 None。
    pub cache_hit_tokens: Option<u64>,
    /// 上报过缓存字段的已完成任务数。0 = 这家模型不给缓存指标。
    pub cache_reported_tasks: u32,
    pub cost_usd: f64,
    /// 最近一次会话活动（毫秒）。0 = 还没有数据。
    pub last_activity_at: i64,
    pub recent: Vec<WorkbenchRunRow>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkbenchRunRow {
    pub run_id: String,
    pub session_id: String,
    pub session_title: String,
    pub status: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub cost_usd: f64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_hit_tokens: Option<u64>,
    pub summary: String,
}

/// 一个工作区的开发进度。工作台「全部项目」那一屏就是它的一行。
///
/// 和 [`WorkbenchSnapshot`] 的分工：那个是**单个项目**的细账（含最近轮次），
/// 这个是**跨项目**的总览 —— 每行只留"进度、体量、最后一次动过"三件事，
/// 否则十个项目摊开就是一堵数字墙。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProjectProgress {
    pub project: String,
    pub sessions: u32,
    pub runs: u32,
    pub runs_done: u32,
    pub runs_failed: u32,
    pub tasks_done: u32,
    pub task_rejections: u32,
    pub tokens: u64,
    pub last_activity_at: i64,
}

/// 定时任务。`cron` 是标准 5 段表达式；到点由后台循环提交 `prompt`。
#[derive(Debug, Clone, PartialEq)]
pub struct CronRow {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub project: String,
    pub cron: String,
    pub enabled: bool,
    pub created_at: i64,
    pub last_run_at: Option<i64>,
    pub timezone: String,
    pub locked: bool,
    pub creator: String,
    pub source_event_id: Option<String>,
}

/// 一次定时任务触发记录。状态审计和任务定义分开：历史不能被后续编辑抹掉。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CronFiringRow {
    pub id: String,
    pub cron_id: String,
    pub trigger: String,
    pub planned_at: i64,
    pub fired_at: Option<i64>,
    pub state: String,
    pub session_id: Option<String>,
    pub run_id: Option<String>,
    pub note: String,
}

/// 外部只读授权落库行。`allow_root` 是目录长期只读；`deny_path` 是路径级拒绝。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExternalGrantRow {
    pub path: String,
    pub decision: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TurnFile {
    pub label: String,
    pub path: String,
    pub bytes: u64,
}

/// 同一会话里的一轮。**只取"用户说了什么"和"最后回答了什么"** ——
/// 把整轮几十个任务塞进 prompt，下一轮的主助理会被淹掉，
/// 然后开始重复上一轮已经做完的活。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnRow {
    pub run_id: String,
    pub input: String,
    pub summary: String,
    /// 用户在这一轮实际看到的回答。空 = 老数据，调用方回退到 `summary`。
    pub answer: String,
    pub started_at: i64,
    /// 这一轮结束的时刻。0 = 还在跑（或老库没有这个值）。
    pub ended_at: i64,
    /// 这一轮执行器真正记账的 token（task.completed 求和）。0 = 老数据。
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// 这一轮真的落进工作区的文件产物。聊天气泡里直接挂可点开的预览卡。
    pub files: Vec<TurnFile>,
}

/// 睡眠整理用的跨会话轮次摘要。它只用于选材，不进模型上下文。
#[derive(Debug, Clone, PartialEq)]
pub struct RunBrief {
    pub run_id: String,
    pub session_title: String,
    pub input: String,
    pub summary: String,
    pub answer: String,
    pub started_at: i64,
}

/// `save_lesson` 的结果。`duplicated = true` 表示这条经验已经存过
/// （规范化文本完全相同），没有写新行，只把旧的那条刷"新鲜"了。
///
/// 去重这件事必须发生在**写入口**，而不是读出口：读的时候再去重，
/// 注入条数会随历史波动，而且"存了 100 条其实 3 条"这件事没人看得见。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LessonSave {
    pub duplicated: bool,
}

/// 带主键的经验行：召回排序要记"注入的是哪一条"，只有正文对不上账。
///
/// `salience` 是经验的**置信度**（0..1，默认 0.5）：每被注入一次就往 1 走一步。
/// 它回答"这条经验到底有没有用"——schema 设计期就留了列，第十批落地召回日志后
/// 才有信号源把用起来（被反复注入的经验该在排序里吃到加分）。
#[derive(Debug, Clone, PartialEq)]
pub struct LessonRow {
    pub id: String,
    pub body: String,
    pub created_at: i64,
    pub salience: f64,
    /// 被注入的次数。salience 是平滑后的结果，hits 是原始计数 —— 对账时后者更直观。
    pub hits: i64,
}

/// 一条召回记录：某轮 run 里，某条经验拿了多少分、有没有真被注入。
/// 打进 `memory_recalls` 表 —— 调排序权重（Ochiai 阈值、半衰期）全靠它对账，
/// 没有它就永远看不到"哪条该被注入而没被注入"。
#[derive(Debug, Clone, PartialEq)]
pub struct RecallLogEntry {
    pub lesson_id: String,
    pub score: f64,
    pub injected: bool,
    /// ranked = 按分选中；fallback = 全不相关退回最近 N 条（分数没参与，记 0）
    pub reason: &'static str,
}

/// 召回日志的只读视图（带经验正文，给 `/api/lessons/recalls` 用 ——
/// 只有 id 的话，看一眼"它为什么没被注入"还得再查一次库）。
#[derive(Debug, Clone, PartialEq)]
pub struct RecallView {
    pub run_id: String,
    pub lesson_id: String,
    pub body: String,
    pub score: f64,
    pub injected: bool,
    pub reason: String,
    pub recalled_at: i64,
    /// 这条经验有没有被用上。**None = 没观测到**（不是"没用上"）——
    /// 对账面板必须把三态分开画，否则调权重时会把它当成负样本。
    pub adopted: Option<bool>,
}

/// 一条已沉淀的 L2 技能（`kind='skill'`）。技能不参与 L1 注入，
/// 它是"多条同主题经验的合并视图"，`hits` 是沉淀那一刻簇成员的合计命中数。
#[derive(Debug, Clone, PartialEq)]
pub struct SkillRow {
    pub id: String,
    pub title: String,
    pub body: String,
    /// 注入用压缩版（簇首正文）：召回侧拿它打分 —— 与成员同主题，字面分数可比。
    pub summary: String,
    pub created_at: i64,
    pub hits: i64,
    pub salience: f64,
}

/// 经验比较键：压掉首尾与内部多余空白后全文相等即视为同一条。
/// 不做大小写折叠 / 去标点 —— 那会把"两条差一个否定词的经验"并成一条，
/// 语义上差很远，宁可多存。
pub(crate) fn normalize_lesson(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 一条长期事实（`kind = env | project`）。
///
/// 与经验共用 `memories` 表，但读取侧按 kind 严格分开：事实不参加召回排序，
/// 经验也不许混进事实块。共用表是为了共用版本流水与全文索引，不是为了让
/// 两边互相看见。
#[derive(Debug, Clone, PartialEq)]
pub struct FactRow {
    pub id: String,
    pub kind: String,
    /// 归属：`user:owner` = 全局；`project:<目录名>` = 某一个项目。
    pub scope_ref: String,
    pub body: String,
    pub pinned: bool,
    pub salience: f64,
    pub hits: i64,
    pub created_at: i64,
}

/// 一条记忆修改流水（append-only）。`rollback` 就是拿最近一条 `old_body` 复原。
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryEditRow {
    pub id: i64,
    pub memory_id: String,
    /// add | update | delete | archive | restore
    pub op: String,
    pub old_body: Option<String>,
    pub new_body: Option<String>,
    pub reason: String,
    pub actor: String,
    pub run_id: Option<String>,
    pub ts: i64,
}

/// 一条技能状态迁移流水（draft/active/pinned/archived）。
///
/// 和 `MemoryEditRow` 分开：那张表的 `old_body` 会被 rollback 拿去复原正文，
/// 状态字符串混进去会让"退回草稿"在回滚时被误当成正文修改。
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryStatusEditRow {
    pub old_status: Option<String>,
    pub new_status: String,
    pub actor: String,
    pub reason: String,
    pub ts: i64,
}

/// 记忆全文索引的写入形态：字符 bigram 用空格连起来。
///
/// 为什么不用 SQLite 的 `trigram` 分词：它**匹配不到少于 3 字符的查询**，
/// 「周报」这种两字词直接失效。自己按 bigram 切开灌进去，查询侧同一套切法，
/// 2 字也能命中，而且和 `lessons::bigrams` 的直觉一致。
pub(crate) fn bigram_index(s: &str) -> String {
    let chars: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
    let mut tokens: Vec<String> = Vec::new();
    if chars.len() < 2 {
        if let Some(c) = chars.first() {
            tokens.push(c.to_string());
        }
    } else {
        for w in chars.windows(2) {
            let t = format!("{}{}", w[0], w[1]);
            if !tokens.contains(&t) {
                tokens.push(t);
            }
        }
    }
    tokens.join(" ")
}

/// 查询侧同样切 bigram。**默认拼 AND**：几个 bigram 都出现才算命中，
/// 否则 "游戏根目录" 会被拆成 `"游戏" OR "目录"`，把任何提到"目录"的
/// 交付摘要也捞进来（真发生过：一条精确查询回了 4 条不相干结果）。
///
/// 返回 `None` = 这个查询没法走全文索引（空串 / 单字）：调用方退化成 LIKE。
/// 每个 token 都用双引号包起来并转义内部引号 —— 否则用户输入里的 `"` 或
/// `-` 会被当成 FTS5 语法，轻则语法错，重则查出莫名其妙的结果。
pub(crate) fn fts_query(q: &str) -> Option<String> {
    bigram_tokens(q).map(|t| join_tokens(&t, " AND "))
}

/// 宽松版：任一 bigram 命中即可。只在前面的 AND 查询**零结果**时才用 ——
/// 一声不响回空比回几条弱相关更让人以为"没这条记忆"。
pub(crate) fn fts_query_any(q: &str) -> Option<String> {
    bigram_tokens(q).map(|t| join_tokens(&t, " OR "))
}

fn join_tokens(tokens: &[String], sep: &str) -> String {
    tokens
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(sep)
}

fn bigram_tokens(q: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = q.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.len() < 2 {
        return None;
    }
    let mut tokens: Vec<String> = Vec::new();
    for w in chars.windows(2) {
        let t: String = w.iter().collect();
        if !tokens.contains(&t) {
            tokens.push(t);
        }
    }
    tokens.sort();
    Some(tokens)
}

/// 活跃经验条数上限。超过就把最旧的归档（不删除）。
/// 32 是拍出来的：按一天十几轮、每轮约一条新经验的节奏够用一个工作周，
/// 而注入时还要过召回排序，池子太大只会拖慢判重的全量扫描。
/// L2 技能聚类扫同一个池子 —— 上限只定义一次，两处消费不会各扫各的。
pub const MAX_ACTIVE_LESSONS: usize = 32;

/// 判重相似度：**LCP ≥ 0.4 且 Dice ≥ 0.8**（两个条件同时满足）才算同一条。
///
/// 这个 AND 组合是两条单特征的路各翻一次车之后定下来的（端到端真踩过）：
///
/// - 只用 Dice 0.75：经验是「主题 + 骨架 + 内容」句式，两轮任务不同但产出
///   摘要雷同时，大段相同内容把 Dice 抬到 0.77+，三条不同经验被并成一条；
///   把阈值提到 0.8 还不够 —— tail 更长时雷同对能到 0.81。
///   **区间与改写对重叠，Dice 单独无解。**
/// - 只用 LCP：改写往往动在第一个差异点之后，LCP 由**最早分叉位置**决定，
///   中后段微调（删个冒号，LCP ≈ 0.71）贴着阈值走，全靠运气。
///
/// AND 的语义：**主题相同（开头 40% 一致）且内容大体重合（Dice ≥ 0.8）**。
/// 主题不同的两条，无论 tail 多雷同，开头早早分叉（LCP ≈ 0.1）必然拦下；
/// 同话重跑（LCP 1.0 / Dice 1.0）与同主题微调（0.71 / 0.83）双双通过。
///
/// **已知代价（写进 README 诚实边界）**：主题词表述几乎一致、只有后半段
/// 内容不同的两条（罕见）会误并；中段大改的会漏并。宁可在这两个角上错，
/// 也不引入向量模型。
pub(crate) fn lessons_similar(a: &str, b: &str) -> bool {
    const LCP_MIN: f64 = 0.4;
    const DICE_MIN: f64 = 0.8;

    let a = normalize_lesson(a);
    let b = normalize_lesson(b);
    if a.is_empty() || b.is_empty() {
        return a == b;
    }

    // 特征一：最长公共前缀 / 较短一方长度 —— 主题是否同一种说法
    let lcp = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
    let shorter = a.chars().count().min(b.chars().count());
    if shorter == 0 || lcp as f64 / (shorter as f64) < LCP_MIN {
        return false;
    }

    // 特征二：字符 bigram Dice 系数 —— 内容是否大体重合
    let bigrams = |s: &str| -> std::collections::HashSet<(char, char)> {
        let chars: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
        if chars.len() < 2 {
            return chars.iter().copied().map(|c| (c, c)).collect();
        }
        chars.windows(2).map(|w| (w[0], w[1])).collect()
    };
    let (ba, bb) = (bigrams(&a), bigrams(&b));
    if ba.is_empty() || bb.is_empty() {
        return ba == bb;
    }
    let inter = ba.intersection(&bb).count();
    2.0 * inter as f64 / (ba.len() + bb.len()) as f64 >= DICE_MIN
}

pub trait Store: Send {
    /// 追加事件。必须拒绝重复 seq —— 那是回放错乱的源头。
    fn append(&mut self, e: &Event) -> Result<(), StoreError>;

    fn events_of(&self, run: &RunId) -> Result<Vec<Event>, StoreError>;

    fn max_seq(&self, run: &RunId) -> Result<u64, StoreError>;

    /// 登记一次 run（写库实现用；内存实现忽略）
    ///
    /// `session_id` 为 `None` = 这一轮不属于任何会话（旧行为、单次 run）。
    fn begin_run(
        &mut self,
        _run: &RunId,
        _user_input: &str,
        _started_at: i64,
        _session_id: Option<&str>,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// 进程刚起来时，上一进程留下的 `running` 记录已经没有人推进了。
    /// 必须落一个明确的终态，不能让界面永远显示「正在跑」。
    fn recover_orphan_runs(&mut self, _now: i64) -> Result<(), StoreError> {
        Ok(())
    }

    /// 建会话（已存在则只刷新 updated_at）
    fn ensure_session(&mut self, _id: &str, _title: &str, _at: i64) -> Result<(), StoreError> {
        Ok(())
    }

    /// 建会话并写入所属工作区。默认忽略 project，退回 `ensure_session`。
    fn ensure_session_in(
        &mut self,
        id: &str,
        title: &str,
        _project: &str,
        at: i64,
    ) -> Result<(), StoreError> {
        self.ensure_session(id, title, at)
    }

    /// 建一个分叉会话：只记「从谁的哪一轮分出来」，不复制历史。
    fn ensure_session_branch(
        &mut self,
        id: &str,
        title: &str,
        project: &str,
        at: i64,
        parent_session_id: &str,
        branch_from_run_id: &str,
    ) -> Result<(), StoreError> {
        self.ensure_session_in(id, title, project, at)?;
        let _ = (parent_session_id, branch_from_run_id);
        Ok(())
    }

    /// 查一个会话的分叉来源。默认 None = 不支持的存储。
    fn session_origin(&self, _id: &str) -> Result<Option<SessionOrigin>, StoreError> {
        Ok(None)
    }

    /// 一轮属于哪个会话。回放/gap 回填时要校验归属，别把别的会话的事件
    /// 混进当前看板 —— 事件是按 run 存的，没有 sessionId，前端看不见这层。
    fn session_of_run(&self, _run_id: &str) -> Option<String> {
        None
    }

    /// 某会话在指定轮（含）之前的历史：分叉时用来截断父会话。
    fn turns_until(
        &self,
        _session: &str,
        _run_id: &str,
        _limit: usize,
    ) -> Result<Vec<TurnRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 工作区改名时，把该工作区里的所有会话一起改归属。
    fn rename_session_project(&mut self, _from: &str, _to: &str) -> Result<usize, StoreError> {
        Ok(0)
    }

    /// 会话列表，按最近活动倒序
    fn sessions(&self, _limit: usize) -> Result<Vec<SessionRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 会话是否存在。**不要**用 `sessions(N)` 判存在：列表有上限，
    /// 会话一旦掉出前 N 条，就会被误判成"没有这个会话"，人再也发不进去。
    fn session_exists(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self
            .sessions(usize::MAX)?
            .iter()
            .any(|s| s.id == id))
    }

    /// 按 id 取一行会话（带标题/工作区/父子指针）。
    fn session_row(&self, _id: &str) -> Result<Option<SessionRow>, StoreError> {
        Ok(None)
    }

    /// 会话级模型档位覆盖。None / 空 = 跟全局当前档位。
    fn session_model(&self, _id: &str) -> Result<Option<String>, StoreError> {
        Ok(None)
    }

    /// 设置（或清空）会话级模型档位。返回会话是否存在。
    fn set_session_model(&mut self, _id: &str, _profile: Option<&str>) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 某个项目的工作台统计。默认空实现 = 测试用内存 store 不需要统计。
    fn workbench(&self, _project: &str) -> Result<WorkbenchSnapshot, StoreError> {
        Ok(WorkbenchSnapshot::default())
    }

    fn workbench_projects(&self) -> Result<Vec<ProjectProgress>, StoreError> {
        Ok(Vec::new())
    }

    // ---- 定时任务 ----

    fn cron_tasks(&self) -> Result<Vec<CronRow>, StoreError> {
        Ok(Vec::new())
    }

    fn put_cron(&mut self, _row: &CronRow) -> Result<(), StoreError> {
        Ok(())
    }

    fn set_cron_enabled(&mut self, _id: &str, _enabled: bool) -> Result<(), StoreError> {
        Ok(())
    }

    fn delete_cron(&mut self, _id: &str) -> Result<(), StoreError> {
        Ok(())
    }

    fn mark_cron_run(&mut self, _id: &str, _at: i64) -> Result<(), StoreError> {
        Ok(())
    }

    /// 原子抢占定时任务运行锁。返回 `true` 表示抢到；已是锁定状态返回 `false`。
    fn claim_cron_lock(&mut self, _id: &str) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 释放定时任务运行锁。
    fn release_cron_lock(&mut self, _id: &str) -> Result<(), StoreError> {
        Ok(())
    }

    /// 启动收口：进程上次退出时可能留下未释放的锁，重启后先清掉。
    fn clear_cron_locks(&mut self) -> Result<(), StoreError> {
        Ok(())
    }

    /// 最近触发记录。`cron_id` 为空时返回最近若干条；`limit` 由实现侧夹紧。
    fn cron_firings(
        &self,
        _cron_id: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<CronFiringRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 写一条触发/跳过/失败审计。返回写入行的 id。
    fn record_cron_firing(&mut self, _row: &CronFiringRow) -> Result<String, StoreError> {
        Err(StoreError::Unsupported("定时任务触发记录"))
    }

    /// 读取外部只读授权与拒绝记录。
    fn external_read_grants(&self) -> Result<Vec<ExternalGrantRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 写入或更新一条外部只读授权；`allow_root` / `deny_path` 按路径覆盖。
    fn put_external_read_grant(&mut self, _row: &ExternalGrantRow) -> Result<(), StoreError> {
        Ok(())
    }

    /// 读取全部工具审批规则。
    fn approval_rules(&self) -> Result<Vec<ApprovalRuleRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 按规则键读取单条审批规则。
    fn approval_rule(&self, _rule_key: &str) -> Result<Option<ApprovalRuleRow>, StoreError> {
        Ok(None)
    }

    /// 写入或更新一条工具审批规则。
    fn put_approval_rule(&mut self, _row: &ApprovalRuleRow) -> Result<(), StoreError> {
        Ok(())
    }

    /// 删除一条工具审批规则；返回是否真的删到了旧行。
    fn delete_approval_rule(&mut self, _rule_key: &str) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 自动归档候选：`updated_at` 早于 `idle_before`、且**没归档过**的会话。
    ///
    /// 默认空实现 = 不支持自动归档。只有 SQLite 实现会真的扫描 ——
    /// 内存实现是测试用的，不该被后台归档悄悄改状态。
    fn stale_sessions(
        &self,
        _idle_before: i64,
        _limit: usize,
    ) -> Result<Vec<SessionRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 打上"已归档"时间戳，防止同一会话被反复归档。
    fn mark_session_archived(&mut self, _id: &str, _at: i64) -> Result<(), StoreError> {
        Ok(())
    }

    /// 还原：清掉归档戳，会话回到可继续对话的状态。
    fn clear_session_archived(&mut self, _id: &str) -> Result<(), StoreError> {
        Ok(())
    }

    /// 改会话标题（左侧项目列表的「编辑」）。
    fn rename_session(&mut self, _id: &str, _title: &str) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 软删除会话：只从列表隐藏，轮次、run 和 vault 归档都保留。
    fn hide_session(&mut self, _id: &str) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 记一次"按 IP 定位到某城市"的观测，返回累计次数。
    ///
    /// 为什么单独一张表：IP 定位是原始观测（会漂、会换城市），
    /// 而"当前常住地"是结论（只该有一条事实）。把观测直接写进 memories
    /// 会让十几条同义事实把事实池挤满。
    fn record_place(
        &mut self,
        _city: &str,
        _region: &str,
        _country: &str,
        _at: i64,
    ) -> Result<u32, StoreError> {
        Ok(0)
    }

    /// 已经攒够观测、还没提升成事实的城市（次数降序）。
    fn places_ready(
        &mut self,
        _threshold: u32,
        _limit: usize,
    ) -> Result<Vec<PlaceRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 标记某个城市"已经写成事实了"，避免每轮都重复提升。
    fn mark_place_promoted(&mut self, _city: &str) -> Result<(), StoreError> {
        Ok(())
    }

    /// 某会话的最近 N 轮（**旧 → 新**，直接可以喂给 planner）
    fn turns_of(&self, _session: &str, _limit: usize) -> Result<Vec<TurnRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 按时间范围跨会话取轮次。默认空 = 不支持的存储。
    fn runs_between(
        &self,
        _since_ms: i64,
        _until_ms: i64,
        _limit: usize,
    ) -> Result<Vec<RunBrief>, StoreError> {
        Ok(Vec::new())
    }

    /// 收件箱用：最近处于 running / done / failed 的轮次（带会话标题与项目）。
    fn inbox_runs(&self, _limit: usize) -> Result<Vec<InboxRunRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 某会话的全部 run（按开始时间正序）
    fn runs_of(&self, _session: &str) -> Result<Vec<String>, StoreError> {
        Ok(Vec::new())
    }

    /// 把一轮从界面上永久藏起来。软删除：事件/任务/经验都还在，
    /// 只是 `turns_of` / `runs_of` 不再返回它 —— 用户删了聊天记录，
    /// 重启后不该又长回来。
    fn hide_run(&mut self, _run: &str) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 从某一轮开始把它和它后面所有轮一起藏掉（编辑重发＝从这里分叉）。
    ///
    /// 按 `started_at` 排序截断，而不是靠前端传来的 id 列表：前端的 `turns`
    /// 可能是重排/合并过的，漏传一个就会留下"没被舍弃"的残句。
    fn hide_runs_from(&mut self, _session: &str, _run: &str) -> Result<usize, StoreError> {
        Ok(0)
    }

    /// 沉淀一条跨会话复用的经验（L1 记忆层）。
    ///
    /// 故意叫 `lesson` 而不是通用的 `save_memory`：现在只写"这一轮踩过什么坑、
    /// 最后什么被采纳了"这一类，别的记忆类型等真要用时再说。
    /// 表早在 schema 里留好了，缺的一直是写入与读取这两头。
    /// 同文本重复时**不写新行**，只刷新旧条的鲜度，返回 `duplicated: true`。
    fn save_lesson(
        &mut self,
        _id: &str,
        _run: &RunId,
        _body: &str,
        _at: i64,
    ) -> Result<LessonSave, StoreError> {
        Ok(LessonSave { duplicated: false })
    }

    /// 按项目桶沉淀经验。`project` 为空或 `main` 时写全局主桶。
    ///
    /// 兼容默认实现：只实现旧 `save_lesson` 的后端仍然可用。
    fn save_lesson_in(
        &mut self,
        _project: &str,
        id: &str,
        run: &RunId,
        body: &str,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        self.save_lesson(id, run, body, at)
    }

    /// 最近 N 条经验，**旧 → 新**。跨会话（项目级），不随某一段对话结束而消失。
    fn recent_lessons(&self, _limit: usize) -> Result<Vec<String>, StoreError> {
        Ok(Vec::new())
    }

    /// 带主键的版本：召回日志要记"注入的是哪一条"，只有正文对不上账。
    /// 出序同样是**旧 → 新**。
    fn recent_lesson_rows(&self, _limit: usize) -> Result<Vec<LessonRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 只取**某个项目桶 + 主桶**的经验。主桶是跨项目的公共记忆，
    /// 项目 A 自己学到的经验不会漏到项目 B。
    fn recent_lesson_rows_in(
        &self,
        _project: &str,
        limit: usize,
    ) -> Result<Vec<LessonRow>, StoreError> {
        self.recent_lesson_rows(limit)
    }

    /// 经验被**真正注入**后的命中登记：`hits + 1`、刷新 `last_hit_at`、
    /// `salience` 朝 1.0 走一步（增量递减，永远到不了 1 —— 不存在"满分经验"）。
    ///
    /// 为什么在这里而不是排序处更新：注入与否是编排器的决定（带 recalls 对账单），
    /// 存储只负责记账。失败由调用方容忍 —— 记账缺一笔不该炸掉整轮 run。
    fn mark_lessons_hit(&mut self, _ids: &[&str], _at: i64) -> Result<(), StoreError> {
        Ok(())
    }

    /// 负反馈：注入了经验但这轮**跑砸了** → salience 按严重度跌一步。
    ///
    /// `factor` 由调用方按打回严重度给（1 次打回 0.85，≥2 次或有失败任务 0.75）；
    /// 只对 **ranked 注入**调用 —— fallback 是全不相关保底、分数没参与选择，
    /// 轮跑砸了不能证明它没用。
    /// 涨是 `salience += (1-salience)*0.25`（渐近 1 永远到不了），跌是 `× factor`
    /// （渐近 0 永远不到 0 —— 存在感可以摊薄但不抹除）。
    /// 不动 `hits` / `last_hit_at`：命中次数是历史事实，跌的只是当前权重。
    fn demote_lessons(&mut self, _ids: &[&str], _factor: f64, _at: i64) -> Result<(), StoreError> {
        Ok(())
    }

    /// 沉淀一条 L2 技能（`kind='skill'`）。判重按 title：同簇再被扫到时
    /// title 不变（见 `skills::render`），第二次写入直接判重不落行。
    fn save_skill(
        &mut self,
        _id: &str,
        _run: &RunId,
        _title: &str,
        _body: &str,
        _summary: &str,
        _at: i64,
    ) -> Result<LessonSave, StoreError> {
        Ok(LessonSave { duplicated: false })
    }

    /// 沉淀一条**全局** L2 技能。技能不是项目私产：所有项目共享同一份目录，
    /// 由主 Agent 按项目需求决定本轮启用哪几条；`project` 只用于来源审计。
    fn save_skill_in(
        &mut self,
        _project: &str,
        id: &str,
        run: &RunId,
        title: &str,
        body: &str,
        summary: &str,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        self.save_skill(id, run, title, body, summary, at)
    }

    /// 已沉淀的技能（旧 → 新）。给 `GET /api/skills` 用。
    fn recent_skills(&self, _limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 某个项目可用的技能。技能目录全局，项目只是“本轮启用哪些”的选择者；
    /// 默认实现与 `recent_skills` 相同。
    fn recent_skills_in(&self, _project: &str, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        self.recent_skills(limit)
    }

    /// **参加召回**的技能（`active` / `pinned`）。默认与 `recent_skills` 相同，
    /// 只有会区分状态的后端才覆盖 —— 草稿不该抢注入位。
    fn recall_skills(&self, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        self.recent_skills(limit)
    }

    /// 某个项目可参加的召回技能。目录全局；真正的“用哪几条”由当轮召回器
    /// 按项目 + 当前输入决定，不做项目隔离。
    fn recall_skills_in(&self, _project: &str, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        self.recall_skills(limit)
    }

    /// 记忆的归属桶：id → scope_ref。面板要显示“这条属于哪个项目”。
    fn memory_scopes(
        &self,
        _kind: &str,
    ) -> Result<std::collections::HashMap<String, String>, StoreError> {
        Ok(std::collections::HashMap::new())
    }

    /// 改一条记忆的状态（`active` / `pinned` / `draft` / `mature` / `archived`）。
    ///
    /// 必须带 `kind`：技能端点只能动技能，不能拿一条经验的 id 把它改成草稿、
    /// 从召回里悄悄藏起来。返回"是否真的改到了"，id 不存在/类型不符/状态非法都 `false`。
    fn set_memory_status(
        &mut self,
        _kind: &str,
        _id: &str,
        _status: &str,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 改一条记忆的归属串（`scope_ref`）。只动这一列，不碰正文/历史。
    /// 返回是否真的命中了一行。
    fn set_memory_scope(&mut self, _id: &str, _scope_ref: &str) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 某类记忆的 `id → status` 映射（面板展示草稿/已上线用）。
    fn memory_statuses(&self, _kind: &str) -> Result<HashMap<String, String>, StoreError> {
        Ok(HashMap::new())
    }

    /// 某条记忆的状态迁移流水（旧 → 新）。技能面板用它回答
    /// "这条技能什么时候上线的、谁退回的"。
    fn memory_status_edits(&self, _id: &str) -> Result<Vec<MemoryStatusEditRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 按条目聚合"采用信号"：`lesson_id → (用上次数, 没用上次数)`。
    ///
    /// **只统计 `adopted` 非 NULL 的召回**：没观测不等于没用上，NULL 必须留在
    /// 统计之外；否则一条刚注入、模型还没答的经验会先背 0 分。
    /// 排序侧用 [`crate::core::lessons::MIN_ADOPTION_SAMPLES`] 兜住样本不足。
    fn adoption_stats(
        &self,
    ) -> Result<HashMap<String, crate::core::lessons::AdoptionStat>, StoreError> {
        Ok(HashMap::new())
    }

    /// 历史 `task.rejected` 的**问题文本**，**跨 run**、旧 → 新（L3 错误模式
    /// 聚类的数据源）。提取与 `compose_lesson` 同构：`issues` 的 message
    /// （与 suggestion）优先 —— 它们是 reviewer 的人话诊断；`issues` 为空
    /// 才退回 `reason`（reason 是模板文案「验收得分 X 低于通过线 Y」，纯
    /// 模板文案聚出来只会是拷贝堆）。错误模式天然是跨轮现象，单 run 读
    /// 不到"总在同一个地方栽跟头"。
    fn rejection_texts(&self, _limit: usize) -> Result<Vec<String>, StoreError> {
        Ok(Vec::new())
    }

    /// 沉淀一条 L3 错误模式（`kind='pattern'`）。判重按 title —— 与技能同规，
    /// title 不带成员计数（见 `patterns::render`）。
    fn save_pattern(
        &mut self,
        _id: &str,
        _run: &RunId,
        _title: &str,
        _body: &str,
        _summary: &str,
        _at: i64,
    ) -> Result<LessonSave, StoreError> {
        Ok(LessonSave { duplicated: false })
    }

    /// 已沉淀的错误模式（旧 → 新）。给 `GET /api/patterns` 与召回候补用。
    fn recent_patterns(&self, _limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        Ok(Vec::new())
    }

    /// L3 反思的执行动作：休眠经验归档出池。SQLite 改 status='archived'
    /// （行保留，回放/审计还在），内存实现直接移除（单测里两者对
    /// "不再出现在注入池"的可见性等价）。不存在的 id 静默跳过。
    fn archive_lessons(&mut self, _ids: &[&str]) -> Result<(), StoreError> {
        Ok(())
    }

    /* ============ 事实层（kind = env | project） ============ */

    /// 长期事实，**置顶优先、其余新 → 旧**。给定注入预算时顺序就是取舍顺序。
    fn list_facts(&self, _limit: usize) -> Result<Vec<FactRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 整理轮专用：连项目桶一起取。注入不能用它——那会把 A 项目的事实
    /// 串进 B 项目；整理只能在同一 `scope_ref` 内两两比较（见 `tidy::candidates`）。
    fn list_tidy_facts(&self, _limit: usize) -> Result<Vec<FactRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 给 Obsidian 笔记用的全量长期记忆：环境/项目 + 经验/踩坑。
    /// 注入 prompt 仍只走 `list_facts`（只放必须常驻的），这里只是投影。
    fn list_note_facts(&self, limit: usize) -> Result<Vec<FactRow>, StoreError> {
        self.list_facts(limit)
    }

    /// 某个项目自己的长期事实（scope_ref = `project:<目录名>`）。
    /// 和 `list_facts` 分开：项目事实不能跨项目注入。
    fn list_project_facts(
        &self,
        _project: &str,
        _limit: usize,
    ) -> Result<Vec<FactRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 使用计数：这些事实真的被拼进了 prompt，各 `hits + 1`。
    ///
    /// 只加不改、不加就不报错（默认空实现），因为它不该拦任何一轮：
    /// 计数失败最多让排序退化，没理由让用户看到失败。
    fn bump_fact_hits(&self, _ids: &[String]) -> Result<(), StoreError> {
        Ok(())
    }

    /// 写一条项目事实。默认实现落成全局事实，SQLite 会带 scope_ref。
    fn put_project_fact(
        &mut self,
        id: &str,
        project: &str,
        kind: &str,
        body: &str,
        pinned: bool,
        run: Option<&RunId>,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        let _ = project;
        self.put_fact(id, kind, body, pinned, run, at)
    }

    /// 写一条某个岗位的私有事实（scope_ref = `agent:<id>`）。
    /// 默认实现没有按 Agent 分区的存储，退化为全局事实；SQLite 走真实 scope。
    fn put_agent_fact(
        &mut self,
        id: &str,
        agent: &str,
        kind: &str,
        body: &str,
        pinned: bool,
        run: Option<&RunId>,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        let _ = agent;
        self.put_fact(id, kind, body, pinned, run, at)
    }

    /// 写一条事实。同 kind 下与已有条目相似（复用经验判重那套 LCP+Dice）
    /// 时**不写新行**，只刷新旧条目的时间戳，返回 `duplicated: true`。
    ///
    /// 判重必须在写入口做：读入口再去重，注入条数会随历史抖动，
    /// 而"存了 20 条其实 8 条"这件事没人看得见。
    fn put_fact(
        &mut self,
        _id: &str,
        _kind: &str,
        _body: &str,
        _pinned: bool,
        _run: Option<&RunId>,
        _at: i64,
    ) -> Result<LessonSave, StoreError> {
        Ok(LessonSave { duplicated: false })
    }

    /// 改一条记忆正文。**补丁式**：按 id 改 body，不重写整层；
    /// 旧值写进 `memory_edits`，改错能回滚。
    /// 返回 `false` = 这条记忆不存在（调用方据此决定报 404 还是当无事）。
    fn update_memory(
        &mut self,
        _id: &str,
        _body: &str,
        _reason: &str,
        _actor: &str,
        _run: Option<&RunId>,
        _at: i64,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    fn memory_edits(&self, _id: &str) -> Result<Vec<MemoryEditRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 改一条记忆/技能的标题。技能沉淀时标题是「簇首正文前若干字」，
    /// 人手动整理成标准 Skill 名称时需要一个补丁入口；只改 title，不碰正文。
    fn rename_memory(&mut self, _id: &str, _title: &str) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 原样改正文（保留换行/缩进）。技能是 Markdown，交给 `update_memory`
    /// 会被 `normalize_lesson` 压成一行，frontmatter 和章节结构就没了。
    fn update_memory_raw(
        &mut self,
        _id: &str,
        _body: &str,
        _reason: &str,
        _actor: &str,
        _at: i64,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 回滚：拿最近一条带 `old_body` 的流水复原。返回复原后的行（不存在 = None）。
    fn rollback_memory(&mut self, _id: &str, _at: i64) -> Result<Option<FactRow>, StoreError> {
        Ok(None)
    }

    /// 置顶 / 取消置顶一条事实。只动状态不动正文 —— 置顶是"让它优先占预算"，
    /// 不是一次内容修改，所以**不写 update 流水**（写成 update 会让历史里
    /// 全是"正文没变"的空记录，真正的内容变更反而被淹没）。
    fn set_fact_pinned(&mut self, _id: &str, _pinned: bool) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 把一条记忆推出池子（整理轮 drop 的落地动作）。
    ///
    /// **不是物理删除**：行还在库里、流水里记一条 `archive` 带旧正文，
    /// 想找回时还有据可查。物理删掉才是真正的"自编辑污染没退路"。
    fn archive_memory(
        &mut self,
        _id: &str,
        _reason: &str,
        _actor: &str,
        _at: i64,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// 全文检索（事实 + 经验 + 技能 + 模式都查，按 bm25 排序）。
    /// 中文走 bigram 预切分索引；单字/空串退化成 LIKE。
    fn search_memories(&self, _query: &str, _limit: usize) -> Result<Vec<FactRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 落一轮的召回日志（append-only）。失败由调用方决定要不要容忍 ——
    /// 日志缺一行不该炸掉整轮 run。
    fn log_lesson_recalls(
        &mut self,
        _run: &RunId,
        _entries: &[RecallLogEntry],
        _at: i64,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// 某一轮的召回日志（e2e / 排查用）。
    fn recalls_of_run(&self, _run: &RunId) -> Result<Vec<RecallLogEntry>, StoreError> {
        Ok(Vec::new())
    }

    /// 最近的召回日志（新 → 旧），带经验正文。只读接口的数据源。
    fn recent_lesson_recalls(&self, _limit: usize) -> Result<Vec<RecallView>, StoreError> {
        Ok(Vec::new())
    }

    /// 记一笔"这条经验被 / 没被用上"。
    ///
    /// 覆盖语义是刻意的：`true` 直接写 1（一次有痕迹就算数）；`false` 只在
    /// 该行还是 NULL 时写 0 —— 已经观测到"用上了"，就不让后一条任务的一句
    /// "没用上"把它抹掉。只影响**已经写进日志的行**；未知 id 悄悄更新 0 行。
    fn mark_recall_adopted(
        &mut self,
        _run: &RunId,
        _lesson_id: &str,
        _adopted: bool,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// 收尾：写汇总。失败不影响主流程 —— 汇报已经发出去了，不能让收尾把成功变成失败。
    fn finish_run(
        &mut self,
        _run: &RunId,
        _summary: &str,
        _cost_usd: f64,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// 落投影表（可丢弃，用于 SQL 查询）
    fn save_board(&mut self, _board: &BoardState) -> Result<(), StoreError> {
        Ok(())
    }

    /// 记一笔主体变更：实体状态与事件在**同一个事务**里落。
    /// 只追加事件，实体行只是它的物化视图；撤销靠写一条反向事件。
    fn upsert_entity(
        &mut self,
        _entity: &EntityRow,
        _event: &EntityEventRow,
    ) -> Result<(), StoreError> {
        Err(StoreError::Unsupported("主体台账"))
    }

    /// 按 kind / 名称片段查主体（名称与 id 都参与匹配）。
    fn entities(
        &self,
        _kind: Option<&str>,
        _query: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<EntityRow>, StoreError> {
        Err(StoreError::Unsupported("主体台账"))
    }

    /// 某个主体的变更流（最近的在前）。
    fn entity_events(
        &self,
        _entity_id: &str,
        _limit: usize,
    ) -> Result<Vec<EntityEventRow>, StoreError> {
        Err(StoreError::Unsupported("主体台账"))
    }

    /// 攒一条待确认的候选事实（回合后抽取的产物）。
    fn add_candidate(&mut self, _row: &FactCandidateRow) -> Result<(), StoreError> {
        Err(StoreError::Unsupported("候选事实"))
    }

    /// 按状态列候选。`status=None` = 全部。
    fn fact_candidates(
        &self,
        _status: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<FactCandidateRow>, StoreError> {
        Err(StoreError::Unsupported("候选事实"))
    }

    /// 定候选的生死。返回这一行（调用方据此写台账），行不存在返回 None。
    fn decide_candidate(
        &mut self,
        _id: &str,
        _status: &str,
        _at: i64,
    ) -> Result<Option<FactCandidateRow>, StoreError> {
        Err(StoreError::Unsupported("候选事实"))
    }

    /// 全台账的变更流水（最近在前），事件连同它属于哪个主体一起返回 ——
    /// 流水页要按"谁改了什么"排版，只给事件 id 还得再查一次主体。
    fn entity_flow(&self, _limit: usize) -> Result<Vec<(EntityRow, EntityEventRow)>, StoreError> {
        Err(StoreError::Unsupported("主体台账"))
    }

    /// 入库一份文档（同 id 覆盖：旧段与索引一起换掉）。返回入库的段数。
    fn kb_put_doc(
        &mut self,
        _doc: &KbDocRow,
        _chunks: &[KbChunkRow],
    ) -> Result<usize, StoreError> {
        Err(StoreError::Unsupported("知识库"))
    }

    /// 文档列表（最近在前）。
    fn kb_docs(&self, _limit: usize) -> Result<Vec<KbDocRow>, StoreError> {
        Err(StoreError::Unsupported("知识库"))
    }

    /// 删一份文档（连同它的段与索引）。
    fn kb_delete(&mut self, _id: &str) -> Result<bool, StoreError> {
        Err(StoreError::Unsupported("知识库"))
    }

    /// 全文检索。返回带所属文档的命中段。
    fn kb_search(&self, _query: &str, _limit: usize) -> Result<Vec<KbHit>, StoreError> {
        Err(StoreError::Unsupported("知识库"))
    }

    /* ---------- 账号（人） ---------- */

    /// 全部账号（最近更新在前）。
    fn accounts(&self) -> Result<Vec<AccountRow>, StoreError> {
        Err(StoreError::Unsupported("账号"))
    }

    /// 新建或更新一个账号。返回落库后的行（id 为空时由存储层生成）。
    fn upsert_account(&mut self, _row: &AccountRow) -> Result<AccountRow, StoreError> {
        Err(StoreError::Unsupported("账号"))
    }

    /// 删一个账号。返回是否真的删掉了。
    fn delete_account(&mut self, _id: &str) -> Result<bool, StoreError> {
        Err(StoreError::Unsupported("账号"))
    }

    /* ---------- 用量 ---------- */

    /// 近 N 天的用量：按天 + 按项目。数据来自 runs / events，不另建账单表。
    fn usage_summary(&self, _days: usize) -> Result<UsageSummary, StoreError> {
        Err(StoreError::Unsupported("用量统计"))
    }

    /* ---------- 工作项（工单） ---------- */

    /// 按项目/状态列出工作项，最近的在前。
    fn work_items(
        &self,
        _project: Option<&str>,
        _state: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<WorkItemRow>, StoreError> {
        Err(StoreError::Unsupported("工作项"))
    }

    /// 新建或更新一条工作项（id 为空时由存储层生成）。
    fn upsert_work_item(&mut self, _row: &WorkItemRow) -> Result<WorkItemRow, StoreError> {
        Err(StoreError::Unsupported("工作项"))
    }

    /// 追加工单证据（最近 20 条）；工单不存在返回 None。
    fn append_work_evidence(
        &mut self,
        _id: &str,
        _evidence: &WorkEvidence,
    ) -> Result<Option<WorkItemRow>, StoreError> {
        Err(StoreError::Unsupported("工单证据"))
    }

    /// 收工：只改状态与进度，不删行 —— 历史要留着回答"这件事当时做完了吗"。
    /// `by` 是收单人的 agent id，空 = 不知道是谁（老数据/系统收尾）。
    fn finish_work_item(&mut self, _id: &str, _at: i64, _by: &str) -> Result<Option<WorkItemRow>, StoreError> {
        Err(StoreError::Unsupported("工作项"))
    }

    /// 对提议/阻塞/等待人工的工单做决策：接受为待办、拒绝为放弃、重新阻塞、等人或归档。
    /// `accepted_at` 只在接受进入可执行状态时落；`decided_at` 每次决策都落。
    fn decide_work_item(
        &mut self,
        _id: &str,
        _state: &str,
        _by: &str,
        _open_ask: &str,
    ) -> Result<Option<WorkItemRow>, StoreError> {
        Err(StoreError::Unsupported("工作项"))
    }

    /// 读取工单决策审计流水；`work_id` 为空时返回最近全部。
    fn work_decisions(
        &self,
        _work_id: Option<&str>,
        _limit: usize,
    ) -> Result<Vec<WorkDecisionRow>, StoreError> {
        Ok(Vec::new())
    }

    /// 带上执行轮次的决策：Agent 在某轮里提交验收/更新工单时，把 run_id 记进
    /// 决策审计，成本归因才知道这一轮是为哪张工单花的钱。默认实现忽略 run_id。
    fn decide_work_item_from(
        &mut self,
        id: &str,
        state: &str,
        by: &str,
        open_ask: &str,
        _run_id: &str,
    ) -> Result<Option<WorkItemRow>, StoreError> {
        self.decide_work_item(id, state, by, open_ask)
    }
}

/* ================================================================== *
 * 内存实现：测试与"完全不落盘"的场景
 * ================================================================== */

#[derive(Default)]
pub struct MemStore {
    events: HashMap<RunId, Vec<Event>>,
    /// run 的首次出现序 —— `rejection_texts` 的确定性 tiebreaker。
    /// HashMap 遍历序随机，快速连续的轮次（测试里常见）打回事件 ts 会撞
    /// 同一毫秒，只按 ts 排序时簇首会随机漂移 → 错误模式 title 不稳定 →
    /// 判重失效、重复沉淀（真踩过，flaky 三连才抓到）。
    run_seen: Vec<RunId>,
    lessons: Vec<LessonRow>,
    skills: Vec<SkillRow>,
    patterns: Vec<SkillRow>,
    recalls: Vec<(RunId, RecallLogEntry)>,
    /// 采纳信号：`(run, lesson) -> adopted`。只存观测到的，缺失就是 NULL。
    recall_adopted: HashMap<(String, String), bool>,
    /// 事实层（env/project）。单测里只关心"写入→能读到→回滚复原"这条链，
    /// 不模拟 FTS —— 全文检索的行为由 SQLite 的测试钉。
    facts: Vec<FactRow>,
    edits: Vec<MemoryEditRow>,
}

impl MemStore {
    pub fn new() -> Self {
        MemStore::default()
    }

    /// 用已有事件流重建（模拟"进程重启后接到旧库"）
    pub fn with_events(all: Vec<Event>) -> Self {
        let mut m = MemStore::default();
        for e in all {
            m.record_run_seen(&e.correlation);
            m.events.entry(e.correlation.clone()).or_default().push(e);
        }
        m
    }

    /// 登记一个 run 的首次出现（`run_seen` 只增不减）。
    fn record_run_seen(&mut self, run: &RunId) {
        if !self.run_seen.contains(run) {
            self.run_seen.push(run.clone());
        }
    }

    pub fn total(&self) -> usize {
        self.events.values().map(|v| v.len()).sum()
    }
}

impl Store for MemStore {
    fn append(&mut self, e: &Event) -> Result<(), StoreError> {
        let expected = {
            let bucket = self.events.entry(e.correlation.clone()).or_default();
            bucket.last().map(|x| x.seq + 1).unwrap_or(1)
        };
        if e.seq != expected {
            return Err(StoreError::SeqGap {
                expected,
                actual: e.seq,
            });
        }
        self.record_run_seen(&e.correlation);
        self.events
            .entry(e.correlation.clone())
            .or_default()
            .push(e.clone());
        Ok(())
    }

    fn events_of(&self, run: &RunId) -> Result<Vec<Event>, StoreError> {
        Ok(self.events.get(run).cloned().unwrap_or_default())
    }

    fn max_seq(&self, run: &RunId) -> Result<u64, StoreError> {
        Ok(self
            .events
            .get(run)
            .and_then(|v| v.last())
            .map(|e| e.seq)
            .unwrap_or(0))
    }

    fn save_lesson(
        &mut self,
        id: &str,
        _run: &RunId,
        body: &str,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        let norm = normalize_lesson(body);
        if self.lessons.iter().any(|r| lessons_similar(&norm, &r.body)) {
            // 内存实现没有"刷新鲜度"这一说（没有 created_at 列可 UPDATE），
            // 跳过即可 —— 去重语义与 SQLite 实现一致
            return Ok(LessonSave { duplicated: true });
        }
        // 内存实现不给池子上限：单测都是小数据量，32 条上限永远摸不到，
        // 真要测上限行为去 sqlite 的测试（那边有 status 字段可归档）。
        self.lessons.push(LessonRow {
            id: id.to_string(),
            body: body.to_string(),
            created_at: at,
            salience: 0.5,
            hits: 0,
        });
        Ok(LessonSave { duplicated: false })
    }

    fn recent_lessons(&self, limit: usize) -> Result<Vec<String>, StoreError> {
        Ok(self
            .recent_lesson_rows(limit)?
            .into_iter()
            .map(|r| r.body)
            .collect())
    }

    fn recent_lesson_rows(&self, limit: usize) -> Result<Vec<LessonRow>, StoreError> {
        let n = limit.max(1);
        Ok(self.lessons[self.lessons.len().saturating_sub(n)..].to_vec())
    }

    fn mark_lessons_hit(&mut self, ids: &[&str], at: i64) -> Result<(), StoreError> {
        // 技能与经验对称吃正反馈（第十四批）：技能被注入一次同样涨 salience。
        for r in self.lessons.iter_mut() {
            if ids.contains(&r.id.as_str()) {
                r.salience = r.salience + (1.0 - r.salience) * 0.25;
                r.hits += 1;
                r.created_at = at.max(r.created_at);
            }
        }
        for s in self.skills.iter_mut() {
            if ids.contains(&s.id.as_str()) {
                s.salience = s.salience + (1.0 - s.salience) * 0.25;
                s.hits += 1;
            }
        }
        // 错误模式与技能同吃正反馈（第十五批）：注入了它 = 它被"派上用场"一次。
        for p in self.patterns.iter_mut() {
            if ids.contains(&p.id.as_str()) {
                p.salience = p.salience + (1.0 - p.salience) * 0.25;
                p.hits += 1;
            }
        }
        Ok(())
    }

    fn demote_lessons(&mut self, ids: &[&str], factor: f64, _at: i64) -> Result<(), StoreError> {
        let factor = factor.clamp(0.0, 1.0);
        for r in self.lessons.iter_mut() {
            if ids.contains(&r.id.as_str()) {
                r.salience = (r.salience * factor).max(0.0);
            }
        }
        for s in self.skills.iter_mut() {
            if ids.contains(&s.id.as_str()) {
                s.salience = (s.salience * factor).max(0.0);
            }
        }
        for p in self.patterns.iter_mut() {
            if ids.contains(&p.id.as_str()) {
                p.salience = (p.salience * factor).max(0.0);
            }
        }
        Ok(())
    }

    fn save_skill(
        &mut self,
        id: &str,
        _run: &RunId,
        title: &str,
        body: &str,
        _summary: &str,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        let title = normalize_lesson(title);
        if self
            .skills
            .iter()
            .any(|s| normalize_lesson(&s.title) == title)
        {
            return Ok(LessonSave { duplicated: true });
        }
        // hits 用 0 占位：真实的合计命中数已经写进 body 了，这里不再维护一份会失同步的副本
        self.skills.push(SkillRow {
            id: id.to_string(),
            title,
            body: body.to_string(),
            summary: _summary.to_string(),
            created_at: at,
            hits: 0,
            salience: 0.5,
        });
        Ok(LessonSave { duplicated: false })
    }

    fn recent_skills(&self, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        Ok(self.skills.iter().take(limit.max(1)).cloned().collect())
    }

    fn adoption_stats(
        &self,
    ) -> Result<HashMap<String, crate::core::lessons::AdoptionStat>, StoreError> {
        let mut out: HashMap<String, crate::core::lessons::AdoptionStat> = HashMap::new();
        for ((_, id), adopted) in self.recall_adopted.iter() {
            let e = out.entry(id.clone()).or_default();
            if *adopted {
                e.used = e.used.saturating_add(1);
            } else {
                e.unused = e.unused.saturating_add(1);
            }
        }
        Ok(out)
    }

    fn rejection_texts(&self, limit: usize) -> Result<Vec<String>, StoreError> {
        // 所有 run 的事件流按 (ts, run 首现序, seq) 排序 —— ts 在快速连续
        // 的轮次里会撞同一毫秒，只按 ts 排时 HashMap 的随机遍历序会让
        // 顺序抖动（错误模式簇首漂移 → title 不稳定 → 判重失效）。
        let run_index = |r: &RunId| {
            self.run_seen
                .iter()
                .position(|x| x == r)
                .unwrap_or(usize::MAX)
        };
        let mut rejected: Vec<(i64, usize, u64, Vec<String>)> = self
            .events
            .iter()
            .flat_map(|(run, evs)| {
                let order = run_index(run);
                evs.iter().filter_map(move |e| {
                    let mut texts = Vec::new();
                    if let crate::domain::EventBody::TaskRejected(p) = &e.body {
                        if p.issues.is_empty() {
                            texts.push(p.reason.clone());
                        } else {
                            for i in &p.issues {
                                texts.push(i.message.clone());
                                if let Some(s) = &i.suggestion {
                                    texts.push(s.clone());
                                }
                            }
                        }
                        Some((e.ts, order, e.seq, texts))
                    } else {
                        None
                    }
                })
            })
            .collect();
        rejected.sort_by_key(|(ts, order, seq, _)| (*ts, *order, *seq));
        Ok(rejected
            .into_iter()
            .flat_map(|(_, _, _, texts)| texts)
            .take(limit.max(1))
            .collect())
    }

    fn save_pattern(
        &mut self,
        id: &str,
        _run: &RunId,
        title: &str,
        body: &str,
        summary: &str,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        let title = normalize_lesson(title);
        if self
            .patterns
            .iter()
            .any(|p| normalize_lesson(&p.title) == title)
        {
            return Ok(LessonSave { duplicated: true });
        }
        self.patterns.push(SkillRow {
            id: id.to_string(),
            title,
            body: body.to_string(),
            summary: summary.to_string(),
            created_at: at,
            hits: 0,
            salience: 0.5,
        });
        Ok(LessonSave { duplicated: false })
    }

    fn recent_patterns(&self, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        Ok(self.patterns.iter().take(limit.max(1)).cloned().collect())
    }

    fn archive_lessons(&mut self, ids: &[&str]) -> Result<(), StoreError> {
        self.lessons.retain(|r| !ids.contains(&r.id.as_str()));
        Ok(())
    }

    fn list_facts(&self, limit: usize) -> Result<Vec<FactRow>, StoreError> {
        let mut out: Vec<FactRow> = self
            .facts
            .iter()
            .filter(|f| f.kind == "env" || f.kind == "project")
            .cloned()
            .collect();
        // 顺序契约与 SQLite 实现一致：置顶在前，其余新 → 旧
        out.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then(b.created_at.cmp(&a.created_at))
                .then(b.id.cmp(&a.id))
        });
        out.truncate(limit.max(1));
        Ok(out)
    }

    fn list_tidy_facts(&self, limit: usize) -> Result<Vec<FactRow>, StoreError> {
        self.list_facts(limit)
    }

    fn bump_fact_hits(&self, _ids: &[String]) -> Result<(), StoreError> {
        // 内存库的 facts 是 append-only 的单测替身，不在读路径里改它：
        // 计数只由 SQLite 那份实现钉，这里保持"不拦不炸"。
        Ok(())
    }

    fn put_fact(
        &mut self,
        id: &str,
        kind: &str,
        body: &str,
        pinned: bool,
        _run: Option<&RunId>,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        let body = normalize_lesson(body);
        if let Some(old) = self
            .facts
            .iter_mut()
            .find(|f| f.kind == kind && lessons_similar(&body, &f.body))
        {
            old.created_at = at.max(old.created_at);
            return Ok(LessonSave { duplicated: true });
        }
        self.facts.push(FactRow {
            id: id.to_string(),
            kind: kind.to_string(),
            scope_ref: "user:owner".to_string(),
            body: body.clone(),
            pinned,
            salience: 0.5,
            hits: 0,
            created_at: at,
        });
        let next_id = self.edits.last().map(|e| e.id + 1).unwrap_or(1);
        self.edits.push(MemoryEditRow {
            id: next_id,
            memory_id: id.to_string(),
            op: "add".into(),
            old_body: None,
            new_body: Some(body),
            reason: "新增".into(),
            actor: "agent".into(),
            run_id: _run.map(|r| r.as_str().to_string()),
            ts: at,
        });
        Ok(LessonSave { duplicated: false })
    }

    fn update_memory(
        &mut self,
        id: &str,
        body: &str,
        reason: &str,
        actor: &str,
        run: Option<&RunId>,
        at: i64,
    ) -> Result<bool, StoreError> {
        let Some(row) = self.facts.iter_mut().find(|f| f.id == id) else {
            return Ok(false);
        };
        let old = row.body.clone();
        let new = normalize_lesson(body);
        row.body = new.clone();
        let next_id = self.edits.last().map(|e| e.id + 1).unwrap_or(1);
        self.edits.push(MemoryEditRow {
            id: next_id,
            memory_id: id.to_string(),
            op: "update".into(),
            old_body: Some(old),
            new_body: Some(new),
            reason: reason.to_string(),
            actor: actor.to_string(),
            run_id: run.map(|r| r.as_str().to_string()),
            ts: at,
        });
        Ok(true)
    }

    fn memory_edits(&self, id: &str) -> Result<Vec<MemoryEditRow>, StoreError> {
        Ok(self
            .edits
            .iter()
            .filter(|e| e.memory_id == id)
            .cloned()
            .collect())
    }

    fn rollback_memory(&mut self, id: &str, at: i64) -> Result<Option<FactRow>, StoreError> {
        let Some(edit) = self
            .edits
            .iter()
            .rev()
            .find(|e| e.memory_id == id && e.old_body.is_some())
        else {
            return Ok(None);
        };
        let old = edit.old_body.clone().unwrap_or_default();
        let Some(row) = self.facts.iter_mut().find(|f| f.id == id) else {
            return Ok(None);
        };
        let current = row.body.clone();
        row.body = old.clone();
        let next_id = self.edits.last().map(|e| e.id + 1).unwrap_or(1);
        let row_snapshot = row.clone();
        self.edits.push(MemoryEditRow {
            id: next_id,
            memory_id: id.to_string(),
            op: "restore".into(),
            old_body: Some(current),
            new_body: Some(old),
            reason: "回滚".into(),
            actor: "human".into(),
            run_id: None,
            ts: at,
        });
        Ok(Some(row_snapshot))
    }

    fn set_fact_pinned(&mut self, id: &str, pinned: bool) -> Result<bool, StoreError> {
        let Some(row) = self.facts.iter_mut().find(|f| f.id == id) else {
            return Ok(false);
        };
        row.pinned = pinned;
        Ok(true)
    }

    fn archive_memory(
        &mut self,
        id: &str,
        reason: &str,
        actor: &str,
        at: i64,
    ) -> Result<bool, StoreError> {
        let Some(pos) = self.facts.iter().position(|f| f.id == id) else {
            return Ok(false);
        };
        let old = self.facts.remove(pos).body;
        let next_id = self.edits.last().map(|e| e.id + 1).unwrap_or(1);
        self.edits.push(MemoryEditRow {
            id: next_id,
            memory_id: id.to_string(),
            op: "archive".into(),
            old_body: Some(old),
            new_body: None,
            reason: reason.to_string(),
            actor: actor.to_string(),
            run_id: None,
            ts: at,
        });
        Ok(true)
    }

    fn search_memories(&self, query: &str, limit: usize) -> Result<Vec<FactRow>, StoreError> {
        // 内存实现用 bigram 交集计数粗排 —— 只为了单测能走通"检索→命中"，
        // 真正的 bm25 排序由 SQLite 实现负责。
        let Some(q) = fts_query(query) else {
            return Ok(Vec::new());
        };
        let tokens: Vec<&str> = q.split(" OR ").collect();
        let mut scored: Vec<(usize, FactRow)> = Vec::new();
        let mut pool: Vec<FactRow> = self.facts.clone();
        for l in &self.lessons {
            pool.push(FactRow {
                id: l.id.clone(),
                kind: "lesson".into(),
                scope_ref: "user:owner".into(),
                body: l.body.clone(),
                pinned: false,
                salience: l.salience,
                hits: l.hits,
                created_at: l.created_at,
            });
        }
        for f in pool {
            let idx = bigram_index(&f.body);
            let hits = tokens
                .iter()
                .filter(|t| idx.contains(t.trim_matches('"')))
                .count();
            if hits > 0 {
                scored.push((hits, f));
            }
        }
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.created_at.cmp(&a.1.created_at)));
        Ok(scored
            .into_iter()
            .take(limit.max(1))
            .map(|(_, f)| f)
            .collect())
    }

    fn log_lesson_recalls(
        &mut self,
        run: &RunId,
        entries: &[RecallLogEntry],
        _at: i64,
    ) -> Result<(), StoreError> {
        for e in entries {
            self.recalls.push((run.clone(), e.clone()));
        }
        Ok(())
    }

    fn recalls_of_run(&self, run: &RunId) -> Result<Vec<RecallLogEntry>, StoreError> {
        Ok(self
            .recalls
            .iter()
            .filter(|(r, _)| r == run)
            .map(|(_, e)| e.clone())
            .collect())
    }

    fn recent_lesson_recalls(&self, limit: usize) -> Result<Vec<RecallView>, StoreError> {
        Ok(self
            .recalls
            .iter()
            .rev()
            .take(limit.max(1))
            .map(|(run, e)| RecallView {
                run_id: run.as_str().to_string(),
                lesson_id: e.lesson_id.clone(),
                body: self
                    .lessons
                    .iter()
                    .find(|r| r.id == e.lesson_id)
                    .map(|r| r.body.clone())
                    .unwrap_or_default(),
                score: e.score,
                injected: e.injected,
                reason: e.reason.to_string(),
                recalled_at: 0,
                adopted: self
                    .recall_adopted
                    .get(&(run.as_str().to_string(), e.lesson_id.clone()))
                    .copied(),
            })
            .collect())
    }

    fn mark_recall_adopted(
        &mut self,
        run: &RunId,
        lesson_id: &str,
        adopted: bool,
    ) -> Result<(), StoreError> {
        let key = (run.as_str().to_string(), lesson_id.to_string());
        match self.recall_adopted.get(&key) {
            // 已有 true 不被后到的 false 覆盖
            Some(true) => {}
            _ => {
                self.recall_adopted.insert(key, adopted);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entity::{AgentId, AgentState};
    use crate::domain::event::{AgentStatusPayload, EventBody, EventId, PROTOCOL_VERSION};

    #[test]
    fn adoption_stats_counts_only_observed_recalls() {
        // 没观测的（没有 mark 调用）不进统计；true/false 分开计数。
        let mut s = MemStore::new();
        let run = |n: &str| RunId::from_raw(n);
        s.mark_recall_adopted(&run("run_a"), "l1", true).unwrap();
        s.mark_recall_adopted(&run("run_b"), "l1", false).unwrap();
        s.mark_recall_adopted(&run("run_c"), "l1", true).unwrap();
        s.mark_recall_adopted(&run("run_d"), "l2", false).unwrap();
        let stats = s.adoption_stats().unwrap();
        assert_eq!(
            stats["l1"],
            crate::core::lessons::AdoptionStat { used: 2, unused: 1 }
        );
        assert_eq!(
            stats["l2"],
            crate::core::lessons::AdoptionStat { used: 0, unused: 1 }
        );
        assert!(!stats.contains_key("l3"), "没观测过的条目不该出现");
    }

    #[test]
    fn mem_store_rejects_seq_gap() {
        let mut s = MemStore::new();
        let body = || {
            EventBody::AgentStatus(AgentStatusPayload {
                agent_id: AgentId::from_raw("a"),
                state: AgentState::Idle,
                previous: None,
                task_id: None,
                progress: None,
                detail: None,
            })
        };
        let mk = |seq: u64| Event {
            id: EventId::new(),
            seq,
            ts: 0,
            origin: "system:t".into(),
            target: None,
            correlation: RunId::from_raw("run_1"),
            causation: None,
            v: PROTOCOL_VERSION,
            body: body(),
        };
        assert!(s.append(&mk(1)).is_ok());
        assert!(s.append(&mk(3)).is_err(), "跳号必须被拦下");
        assert!(s.append(&mk(2)).is_ok());
        assert_eq!(s.total(), 2);
    }

    #[test]
    fn mem_store_dedups_lessons_by_normalized_text() {
        let mut s = MemStore::new();
        let first = s
            .save_lesson("m1", &RunId::from_raw("run_1"), "经验 A", 1)
            .unwrap();
        assert!(!first.duplicated);
        // 同一句话多几个空白：内存实现与 SQLite 实现的判重语义必须一致
        let second = s
            .save_lesson("m2", &RunId::from_raw("run_2"), "  经验   A  ", 2)
            .unwrap();
        assert!(second.duplicated);
        assert_eq!(s.recent_lessons(10).unwrap(), vec!["经验 A"]);
    }
}

/// 一个账号（人）。和 Agent 是两层：Agent 是岗位与执行者，账号是坐在岗位上的人。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AccountRow {
    pub id: String,
    pub name: String,
    pub department: String,
    /// 绑定的 Agent id（空 = 还没绑）。
    pub agent_id: String,
    /// 备注（这个人是谁、联系方式等）。
    pub note: String,
    /// 这个人的习惯/偏好。托管模式下，绑定的 Agent 按这套习惯做判断，
    /// 而不是按通用岗位人设猜。
    pub habits: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 某一天的用量。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDay {
    /// YYYY-MM-DD（本地时区）
    pub day: String,
    pub runs: u32,
    pub tasks: u32,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_usd: f64,
}

/// 某个项目（工作区）的累计用量。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageProject {
    pub project: String,
    pub runs: u32,
    pub tasks: u32,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_usd: f64,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    pub days: Vec<UsageDay>,
    pub projects: Vec<UsageProject>,
    /// 按执行者（agent id）的用量。账号名由接口层用 accounts 映射 ——
    /// 归属链是"账号 → Agent → 事件"，这里只留可 join 的那一段。
    pub by_agent: Vec<UsageAgent>,
    /// 按工单归因：只算通过 work.add / Agent 决策（如 work.done）关联到的轮次。
    pub by_work: Vec<UsageWork>,
    /// 没关联到任何工单的轮次/成本，避免"归因后总数对不上"。
    pub unattributed: UsageUnattributed,
}

/// 一张工单在这段时间里的用量。一轮同时关联多张工单时，成本与 token 均摊，
/// 这样各工单 + 未归因加起来与总量一致。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageWork {
    pub id: String,
    pub title: String,
    pub state: String,
    pub project: String,
    pub owner_agent: String,
    pub runs: u32,
    pub tasks: u32,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_usd: f64,
}

/// 没挂到工单上的轮次汇总。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageUnattributed {
    pub runs: u32,
    pub tasks: u32,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cost_usd: f64,
}

/// 一个执行者在这段时间里的用量。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageAgent {
    pub agent: String,
    pub tasks: u32,
    pub tokens_in: i64,
    pub tokens_out: i64,
}

/// 毫秒时间戳。存储层与接口层共用同一个来源。
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 一条工作项（工单）：项目里还没干完 / 已干完的事。
///
/// 挂到工单上的一条动作证据（例如桌面动作的本机确认 + 核验结论 + 截图）。
/// 证据是追加式的，不随工单状态变化回滚；GUI 外部副作用本身不可撤回。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkEvidence {
    /// 目前只有 "desktop_action"
    pub kind: String,
    pub at: i64,
    /// 执行者 agent id
    pub actor: String,
    /// 这次动作是什么（不含输入文本原文）
    pub action: String,
    /// 目标窗口（PID:0xHWND）与可读标签
    pub window: String,
    pub target: String,
    /// applied | contradicted | unknown
    pub verdict: String,
    /// 本地核验说明
    pub summary: String,
    /// 工作区相对路径；空 = 没有截到图
    pub screenshot: String,
    /// 本机确认来源（local:desktop-confirm 等）
    pub approved_by: String,
    pub run_id: String,
    /// GUI 外部副作用不可撤回，恒为 true
    pub irreversible: bool,
}

/// 和 tasks 的区别：tasks 是**一轮里**拆出来的执行单元，跑完就结束；
/// work_items 是跨轮次的"这件事还没完"，是工作台回答"卡在哪"的依据。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkItemRow {
    pub id: String,
    pub project: String,
    pub title: String,
    /// todo | doing | review | done | dropped | suggested | blocked | waiting_human | archived
    pub state: String,
    pub owner_agent: String,
    /// 归属部门。空 = 公司级（谁都能看），有值 = 该部门与主助理可见。
    pub dept: String,
    /// 0..100
    pub progress: i64,
    pub due_at: Option<i64>,
    pub deps: String,
    pub created_from_run: Option<String>,
    /// 登记人 / 收单人（agent id）。经账号表翻译成姓名，就是"谁办的这件事"。
    pub opened_by: String,
    pub closed_by: String,
    pub updated_at: i64,
    pub description: String,
    /// human | agent | suggestion
    pub source: String,
    pub task_key: String,
    pub continuity_key: String,
    pub open_ask: String,
    pub last_report: String,
    /// 最近一次验收打回的意见（提交新的验收时清空）。
    pub review_note: String,
    pub permission_snapshot: String,
    pub model_snapshot: String,
    pub accepted_at: Option<i64>,
    pub decided_at: Option<i64>,
    /// 追加式证据（桌面动作确认/核验/截图等）；不在工单状态流转时清空。
    pub evidence: Vec<WorkEvidence>,
}

/// 一次工单决策的 append-only 审计行。当前状态在 `work_items`，这里只留历史轨迹。
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkDecisionRow {
    pub id: i64,
    pub work_id: String,
    pub from_state: String,
    pub to_state: String,
    pub actor: String,
    pub open_ask: String,
    /// 做出这次决策时正在跑的那一轮（人为操作/老数据为空）。
    pub run_id: String,
    pub decided_at: i64,
}

impl WorkItemRow {
    pub fn is_state(s: &str) -> bool {
        matches!(
            s,
            "todo" | "doing" | "review" | "done" | "dropped" | "suggested" | "blocked" | "waiting_human" | "archived"
        )
    }
}

