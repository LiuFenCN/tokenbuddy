//! 事实层（L1b）：环境与项目 —— 主助理该"知道"，但不需要每轮都重新推理的东西。
//!
//! 为什么单独一层，而不是全塞进助手档案（`persona.json`）：
//!
//! - 档案是**人**的偏好（"先给结论""别擅自起服务"），可手改、可置顶；
//! - 事实是**世界**的状态（"游戏根目录在 D:\Games""TokenBuddy 正在做记忆系统"），
//!   由对话里确认、由系统写入、会过期。
//!
//! 两类东西混一张清单，最后一定是"人写的规则被自动记忆挤掉"。
//! 共用的只有注入预算与"写到库才算记住"这条铁律。
//!
//! 三条硬约束：
//! 1. **代码先卡，prompt 后教**。长度、一次性词、空串这些是确定性判断，
//!    交给模型自觉就是判定漂移。
//! 2. **写入前算总长**。超了拒绝写入并让调用方先去整理 —— 静默截断是
//!    最坏的选项（被截掉的那 70% 你永远不知道存在过）。
//! 3. **没有事实就不出空标题**。空标题会诱导模型开始编。

use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::store::FactRow;

/// 注入几条：8 条够覆盖"一台机器的关键路径 + 两个在做的项目"，
/// 再多就该去检索而不是常驻。
pub const MAX_FACT_ITEMS: usize = 8;

/// 事实块的字数上限。与助手档案的 1400 字分账：两块合计仍要给会话、
/// 工具结果、群聊动态留出余量。
pub const FACT_BLOCK_CHARS: usize = 700;

/// 单条事实的上限。超过 200 字的不是"事实"，是一段说明 —— 那该写进经验或文档。
pub const MAX_FACT_CHARS: usize = 200;

/// 一轮最多记几条。模型偶尔会把整段对话都当"该记住的"，硬闸门在这里。
pub const MAX_REMEMBER_PER_TURN: usize = 3;

/// 读事实时最多拉多少行：注入只要 8 条，排序池子留一点余量即可。
pub const FACT_KEEP_ROWS: usize = 32;

/// 一次性语境词。**只拦长期层**：这些话换个会话就不成立，
/// 写进事实块会变成"永远成立的错误前提"。
const ONESHOT: [&str; 6] = ["这轮", "本轮", "刚才", "刚刚", "这次任务", "暂时"];

/// 运行噪音：模型偶尔把"这轮跑了几个任务/花了多少钱/它自己能不能联网"
/// 当成世界事实写进来。这些换个会话就不成立，而且会污染以后的判断
/// （比如"系统无法获取实时天气"会让它下次直接拒答）。
const NOISE: [&str; 13] = [
    "任务执行日志",
    "个任务中完成",
    "花费$",
    "系统无法直接获取实时",
    "系统在处理请求时需要注意",
    "模型调用失败",
    // 一次性执行状态：文件写成功/被拒/被改，都是这一轮的结果，不是项目事实。
    // 真机里这类句子把 project 记忆塞成了任务日志。
    "已成功创建并写入",
    "已成功创建",
    "曾被拒绝执行",
    "曾被修改为",
    // 用户对某个具体文件的一次性指令，不是“项目是干嘛的”。
    "用户希望将文件",
    "用户希望创建",
    "用户有三项待办事项",
];

/// 这条文本看起来像"本轮运行记录"而不是长期事实吗？
/// 给整理轮和写入闸门共用：同一条判断只写一份，避免两处口径漂移。
pub fn looks_like_run_noise(text: &str) -> bool {
    let t = text.trim();
    NOISE.iter().any(|m| t.contains(m))
}

/// 事实的三类：
/// - `env`：设备/路径/已装环境（不随时间变，但会被重装打脸）
/// - `project`：某个项目是干嘛的、进展到哪（会变，靠整理轮更新）
/// - `preference`：用户本人的长期偏好（说话方式、视觉口径、禁忌）。
///   跨会话、跨项目都成立，所以排在最前面 —— 预算紧的时候宁可少说环境，
///   也不能把「别擅自改字体」这类硬约束挤出去。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactKind {
    Env,
    Project,
    Preference,
}

impl FactKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FactKind::Env => "env",
            FactKind::Project => "project",
            FactKind::Preference => "preference",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FactKind::Env => "环境",
            FactKind::Project => "项目",
            FactKind::Preference => "偏好",
        }
    }

    /// 进 prompt 时的优先级：数字越小越靠前。
    pub fn rank(self) -> u8 {
        match self {
            FactKind::Preference => 0,
            FactKind::Project => 1,
            FactKind::Env => 2,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "env" | "environment" | "环境" => Some(FactKind::Env),
            "project" | "项目" => Some(FactKind::Project),
            "preference" | "pref" | "偏好" => Some(FactKind::Preference),
            _ => None,
        }
    }
}

/// 拆解器在 plan JSON 里能带回来的一条"该记住的事实"。
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryDraft {
    pub kind: FactKind,
    pub text: String,
    /// 为什么值得长期记住。**必填**：没有理由的记忆 = 模型随手塞的噪音。
    pub why: String,
}

/// 写入被拒的原因。给模型/日志看的都是人话，不暴露内部枚举名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    Empty,
    TooLong,
    Oneshot,
    RunNoise,
}

impl Reject {
    pub fn reason(self) -> &'static str {
        match self {
            Reject::Empty => "内容为空",
            Reject::TooLong => "超过 200 字，这该写进经验或文档，不是长期事实",
            Reject::Oneshot => "含一次性语境词（这轮/刚才/暂时…），换个会话就不成立了",
            Reject::RunNoise => "这是本轮运行记录（几个任务/花了多少钱/系统行不行），不是长期事实",
        }
    }
}

/// 压掉控制字符与多余空白。与 `persona::clean` 同一套口径：
/// 从网页复制来的不可见字符会让"看起来一模一样"的两条判重失败。
pub fn clean_text(s: &str, max: usize) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect();
    let one_line = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(max).collect()
}

/// 写入前的确定性校验。通过则返回清洗后的正文。
///
/// `why` 的校验不在这里：它是"模型给的解释"，格式差一点不影响数据正确性，
/// 只有"必须有"这一条由解析层守。
pub fn vet(text: &str) -> Result<String, Reject> {
    let t = clean_text(text, MAX_FACT_CHARS + 1);
    if t.is_empty() || matches!(t.as_str(), "无" | "暂无" | "没有" | "未知") {
        return Err(Reject::Empty);
    }
    // 先按原长度判超限，再截断 —— 顺序反了会把"刚好超一点"误判成正常
    if t.chars().count() > MAX_FACT_CHARS {
        return Err(Reject::TooLong);
    }
    if ONESHOT.iter().any(|m| t.contains(m)) {
        return Err(Reject::Oneshot);
    }
    if looks_like_run_noise(&t) {
        return Err(Reject::RunNoise);
    }
    Ok(t)
}

/// 一位 Agent 能读到哪些记忆。资源升级、权力不升级：
/// 子 Agent 可以有自己的事实，但默认看不到同行的私有事实。
///
/// 这是**装配边界**，不是 UI 偏好：读入口在 `fact_block_for` 里先卡，
/// 不靠岗位说明里的一句“别偷看”自觉。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMemory {
    /// 全局环境（`scope_ref = user:owner`）
    #[serde(default = "yes")]
    pub read_global: bool,
    /// 当前项目事实。项目事实另有任务级注入，这里管的是事实池里的项目条目
    #[serde(default = "yes")]
    pub read_project: bool,
    /// 自己名下的事实（`scope_ref = agent:<自己 id>`）
    #[serde(default = "yes")]
    pub read_private: bool,
    /// 其他 Agent 名下的事实。只给主 Agent 开，子 Agent 默认关
    #[serde(default)]
    pub read_peer_private: bool,
    /// 能否从对话里自动学习/沉淀记忆（默认允许）。关掉 = 只读不写：
    /// 自动提炼、拆解器 remember[] 跳过；手动在面板记的仍可写。
    #[serde(default = "yes")]
    pub can_learn: bool,
    /// 禁止自动学习的主题/关键词（命中这些词的提炼结果直接丢弃）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cannot_learn: Vec<String>,
}

fn yes() -> bool {
    true
}

impl Default for AgentMemory {
    fn default() -> Self {
        AgentMemory {
            read_global: true,
            read_project: true,
            read_private: true,
            read_peer_private: false,
            can_learn: true,
            cannot_learn: Vec::new(),
        }
    }
}

impl AgentMemory {
    /// 一条待沉淀的记忆文本是否允许写入：受 `can_learn` 与 `cannot_learn` 约束。
    /// 命中的关键词不区分大小写；空关键词忽略。手动写入不走这里。
    pub fn may_learn(&self, text: &str) -> bool {
        if !self.can_learn {
            return false;
        }
        let low = text.to_lowercase();
        !self.cannot_learn
            .iter()
            .map(|k| k.trim().to_lowercase())
            .filter(|k| !k.is_empty())
            .any(|k| low.contains(&k))
    }

    /// 主 Agent：要收口所有岗位的结果，必须能看见它们各自记住的领域事实。
    pub fn lead() -> Self {
        AgentMemory {
            read_peer_private: true,
            ..AgentMemory::default()
        }
    }

    /// 不绑定任何 Agent 时的公共视图：只看全局与项目，不进任何人的抽屉。
    pub fn public() -> Self {
        AgentMemory {
            read_private: false,
            read_peer_private: false,
            ..AgentMemory::default()
        }
    }
}

/// 一条事实被真正拼进 prompt 时，回去记一笔"用了"。
///
/// 为什么做成回调而不是让 `core` 直接拿 `Store`：这一层是纯内存视图，
/// 不该知道库长什么样（单测里也不用起库）。谁构造它，谁负责把 `hits +1`
/// 落到库里。
pub trait FactUseSink: Send + Sync {
    fn used(&self, ids: &[String]);
}

/// 事实单元格。与 `PersonaCell` 同构：每次拼 prompt 现读，
/// 写完立刻对下一轮生效，不用重启进程。
#[derive(Default)]
pub struct FactCell {
    inner: RwLock<Vec<FactRow>>,
    sink: Option<Arc<dyn FactUseSink>>,
}

impl FactCell {
    pub fn new(rows: Vec<FactRow>) -> Arc<Self> {
        Arc::new(FactCell {
            inner: RwLock::new(rows),
            sink: None,
        })
    }

    /// 带使用计数的版本：`block_for` 拼完就回调上报被展开的 id。
    pub fn new_tracked(rows: Vec<FactRow>, sink: Arc<dyn FactUseSink>) -> Arc<Self> {
        Arc::new(FactCell {
            inner: RwLock::new(rows),
            sink: Some(sink),
        })
    }

    pub fn empty() -> Arc<Self> {
        Self::new(Vec::new())
    }

    /// 整份替换（从库里重读后调用）。锁中毒不该炸掉一整轮 —— 退回空表比崩好。
    pub fn replace(&self, rows: Vec<FactRow>) {
        match self.inner.write() {
            Ok(mut g) => *g = rows,
            Err(p) => *p.into_inner() = rows,
        }
    }

    pub fn snapshot(&self) -> Vec<FactRow> {
        match self.inner.read() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    pub fn count(&self) -> usize {
        self.snapshot().len()
    }

    /// 注入 prompt 的那一段。没有事实时返回空串（不出空标题）。
    /// 默认公共视图：不绑定 Agent 时不读任何人的私有事实。
    pub fn block(&self) -> String {
        let (text, ids) = fact_block_for_tracked(&self.snapshot(), None, &AgentMemory::public());
        self.report(ids);
        text
    }

    /// 按 Agent 的读取权限装配事实块。
    pub fn block_for(&self, agent_id: &str, policy: &AgentMemory) -> String {
        let (text, ids) = fact_block_for_tracked(&self.snapshot(), Some(agent_id), policy);
        self.report(ids);
        text
    }

    fn report(&self, ids: Vec<String>) {
        if ids.is_empty() {
            return;
        }
        if let Some(sink) = &self.sink {
            sink.used(&ids);
        }
    }
}

/// 事实 → prompt 段落。纯函数，可单测。
///
/// 顺序：置顶 → 新 → 旧。置顶是人明确说"这条一直在用"的，剩下越近越可能
/// 还成立（电脑会重装、项目会收尾）。超预算就停，并在末尾如实说明还剩几条
/// —— 不许静默截断，也不许让模型以为"看到的就是全部"。
/// 项目事实 → prompt 段落。和全局事实分开放：项目里的路径、约定只对
/// 这个目录成立，换个项目读到就会互相污染。
pub fn project_fact_block(project: &str, rows: &[FactRow]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    out.push_str(&format!("## 本项目（{project}）已知的事\n"));
    out.push_str("这些只在这个项目里成立，别带到别的项目去；与本轮要求冲突时以本轮为准。\n");
    let mut used = 0usize;
    let mut shown = 0usize;
    for r in rows.iter().take(8) {
        let line = format!("- {}\n", r.body.trim());
        if used + line.chars().count() > FACT_BLOCK_CHARS {
            break;
        }
        used += line.chars().count();
        out.push_str(&line);
        shown += 1;
    }
    if shown < rows.len() {
        out.push_str(&format!(
            "（还有 {} 条本项目事实未展开）\n",
            rows.len() - shown
        ));
    }
    out.push('\n');
    out
}

/// 一条事实能不能进这位 Agent 的 prompt。
///
/// 认 `scope_ref` 前缀，不认 `scope` 列：存量行里 `scope` 曾按默认写成 `user`，
/// 但 `scope_ref` 才是实际归属。空值按 `user:owner`（与存储层回退一致）。
fn visible_to(row: &FactRow, agent_id: Option<&str>, policy: &AgentMemory) -> bool {
    let scope = row.scope_ref.trim();
    if let Some(owner) = scope.strip_prefix("agent:") {
        // 归属可以是单个岗位 `agent:writer`，也可以是共享清单 `agent:writer,*`
        // 或 `agent:writer,main,files`（第一个是主人，后面是被授权读取的岗位）。
        let mut list = owner.split(',').map(str::trim).filter(|s| !s.is_empty());
        let first = list.clone().next().unwrap_or("");
        return match agent_id {
            Some(me) if me == first => policy.read_private,
            Some(me) if list.any(|who| who == me || who == "*") => true,
            _ => policy.read_peer_private,
        };
    }
    if scope.starts_with("project:") {
        return policy.read_project;
    }
    // `user:owner` 以及历史上的空归属，都算全局环境
    policy.read_global
}

/// 组装岗位私有事实的归属串：第一个永远是主人，后面是额外被授权读取的岗位 id；
/// `all=true` 追加 `*` 表示全部岗位都能读。共享只扩读权限，不改归属。
pub fn compose_agent_scope(owner: &str, extra: &[String], all: bool) -> String {
    let owner = owner.trim();
    let mut ids: Vec<String> = vec![owner.to_string()];
    for t in extra {
        let t = t.trim();
        if t.is_empty() || t == "*" || t == owner {
            continue;
        }
        if !ids.iter().any(|x| x == t) {
            ids.push(t.to_string());
        }
    }
    let mut out = format!("agent:{}", ids.join(","));
    if all {
        out.push_str(",*");
    }
    out
}

/// 把 `agent:a,b,*` 拆成 (主人, 额外授权岗位列表, 是否全员可读)。
pub fn parse_agent_scope(scope: &str) -> Option<(String, Vec<String>, bool)> {
    let rest = scope.trim().strip_prefix("agent:")?;
    let mut parts = rest.split(',').map(str::trim).filter(|s| !s.is_empty());
    let owner = parts.next()?.to_string();
    let mut extra = Vec::new();
    let mut all = false;
    for p in parts {
        if p == "*" {
            all = true;
        } else if p != owner && !extra.iter().any(|x| x == p) {
            extra.push(p.to_string());
        }
    }
    Some((owner, extra, all))
}

pub fn fact_block(rows: &[FactRow]) -> String {
    fact_block_for(rows, None, &AgentMemory::public())
}

/// 事实 → prompt 段落，带 Agent 记忆边界。
///
/// `agent_id = None` 表示公共视图（主助理的拆解器）：只看全局/项目，
/// 不读任何岗位的私有事实。`read_peer_private` 只影响别人的抽屉。
pub fn fact_block_for(rows: &[FactRow], agent_id: Option<&str>, policy: &AgentMemory) -> String {
    fact_block_for_tracked(rows, agent_id, policy).0
}

/// 同 `fact_block_for`，但额外返回**真正展开的那几条 id**（按展示顺序）。
///
/// 使用计数要的是"进了 prompt 的"，不是"库里有的"：预算不够被省略、
/// 权限看不见、非 env/project 的，一条都不能算用过。
pub fn fact_block_for_tracked(
    rows: &[FactRow],
    agent_id: Option<&str>,
    policy: &AgentMemory,
) -> (String, Vec<String>) {
    if rows.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut picked: Vec<&FactRow> = rows
        .iter()
        .filter(|r| r.kind == "env" || r.kind == "project" || r.kind == "preference")
        .filter(|r| visible_to(r, agent_id, policy))
        .collect();
    if picked.is_empty() {
        return (String::new(), Vec::new());
    }
    let now = crate::bus::now_ms();
    picked.sort_by(|a, b| fact_order(a, b, now));

    let mut out = String::new();
    out.push_str("## 已知的偏好、环境与项目（长期事实）\n");
    out.push_str(
        "以下事实是过去确认过的，**不是本轮要求**：不要与之矛盾；\
         偏好优先于你的默认习惯，环境/项目事实不确定的地方先问，别自己补细节。\n",
    );

    let mut used = 0usize;
    let mut shown = 0usize;
    let mut used_ids: Vec<String> = Vec::new();
    for r in picked.iter().take(MAX_FACT_ITEMS) {
        let label = FactKind::parse(&r.kind)
            .map(|k| k.label())
            .unwrap_or("事实");
        let (prefix, suffix) = if r.pinned {
            ("- （已确认）", "")
        } else {
            ("- ", "")
        };
        let line = format!("{prefix}[{label}] {}{suffix}\n", r.body.trim());
        if used + line.chars().count() > FACT_BLOCK_CHARS {
            break;
        }
        used += line.chars().count();
        out.push_str(&line);
        shown += 1;
        used_ids.push(r.id.clone());
    }
    // 没展开的条数要算**总数**，不是"MAX_FACT_ITEMS 之后的那些"：
    // 预算不够和条数超限是两种不同的省略，对模型来说都是"你看不到全部"，
    // 合起来报一个数就好 —— 分别报只会让它去猜哪个数字更重要。
    let rest = picked.len().saturating_sub(shown);
    if rest > 0 {
        out.push_str(&format!(
            "- （另有 {rest} 条事实没展开：本轮预算不够，别猜）\n"
        ));
    }
    (out, used_ids)
}

/// 事实的展示顺序：置顶 → 刚写的 → 用得多的 → 新的。
///
/// 为什么要"刚写的"插在"用得多的"前面：只按 hits 排，新事实一次都没被
/// 展开过（hits=0），就会被老条目永久压在预算外面 —— 那正好是"没被用过"
/// 变成"永远用不上"的死循环。给最近 3 天写的留一个窗口，过了窗口再按
/// 使用频率排队。
fn fact_order(a: &FactRow, b: &FactRow, now: i64) -> std::cmp::Ordering {
    const FRESH_MS: i64 = 3 * 24 * 3600 * 1000;
    let fresh = |r: &FactRow| now.saturating_sub(r.created_at) <= FRESH_MS;
    let rank = |r: &FactRow| FactKind::parse(&r.kind).map(|k| k.rank()).unwrap_or(3);
    b.pinned
        .cmp(&a.pinned)
        // 偏好先于项目、项目先于环境：预算不够时先牺牲最不关键的
        .then(rank(a).cmp(&rank(b)))
        .then(fresh(b).cmp(&fresh(a)))
        .then(b.hits.cmp(&a.hits))
        .then(b.created_at.cmp(&a.created_at))
        .then(b.id.cmp(&a.id))
}

/// 一行账：让"记忆到底占了多少 prompt"在日志里可见。
/// 没有这行账，预算调大调小全靠感觉。
pub fn budget_line(persona_chars: usize, facts_chars: usize, facts: usize) -> String {
    format!(
        "L1 常驻 {} 字（偏好 {persona_chars} / 事实 {facts_chars}（{facts} 条）/ 上限 {}）",
        persona_chars + facts_chars,
        FACT_BLOCK_CHARS
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, kind: &str, body: &str, pinned: bool, at: i64) -> FactRow {
        FactRow {
            id: id.into(),
            kind: kind.into(),
            scope_ref: "user:owner".into(),
            body: body.into(),
            pinned,
            salience: 0.5,
            hits: 0,
            created_at: at,
        }
    }

    fn scoped(id: &str, scope: &str, body: &str) -> FactRow {
        FactRow {
            scope_ref: scope.into(),
            ..row(id, "env", body, false, 1)
        }
    }

    #[test]
    fn private_facts_are_only_visible_to_their_owner() {
        let rows = vec![
            scoped("g", "user:owner", "全局环境"),
            scoped("a", "agent:browser", "浏览器私有站点经验"),
            scoped("b", "agent:files", "文件私有工作区约定"),
        ];
        let browser = fact_block_for(
            &rows,
            Some("browser"),
            &AgentMemory {
                read_peer_private: false,
                ..AgentMemory::default()
            },
        );
        assert!(browser.contains("浏览器私有站点经验"));
        assert!(!browser.contains("文件私有工作区约定"));
        assert!(browser.contains("全局环境"));

        // 主助理能看所有人的抽屉：否则收口时不知道子 Agent 记住了什么
        let lead = fact_block_for(
            &rows,
            Some("main"),
            &AgentMemory {
                read_peer_private: true,
                ..AgentMemory::default()
            },
        );
        assert!(lead.contains("浏览器私有站点经验"));
        assert!(lead.contains("文件私有工作区约定"));

        // 公共视图（planner）一条私有事实都不读
        let public = fact_block(&rows);
        assert!(public.contains("全局环境"));
        assert!(!public.contains("浏览器私有站点经验"));
        assert!(!public.contains("文件私有工作区约定"));
    }

    #[test]
    fn may_learn_respects_switch_and_blocked_topics() {
        let mut m = AgentMemory::default();
        assert!(m.may_learn("用户喜欢喝美式"));
        m.cannot_learn = vec!["健康".into(), "  ".into(), "Salary".into()];
        assert!(m.may_learn("用户喜欢喝美式"));
        assert!(!m.may_learn("用户的健康状况"));
        assert!(!m.may_learn("his salary range"));
        m.can_learn = false;
        assert!(!m.may_learn("用户喜欢喝美式"));
        // 旧数据没有这两个字段时按默认（允许学习）反序列化
        let old: AgentMemory =
            serde_json::from_str(r#"{"readGlobal":true,"readProject":true,"readPrivate":true,"readPeerPrivate":false}"#)
                .unwrap();
        assert!(old.can_learn && old.cannot_learn.is_empty());
    }

    #[test]
    fn shared_private_fact_is_visible_only_to_granted_agents() {
        let scope = compose_agent_scope("writer", &["files".into(), "main".into()], false);
        assert_eq!(scope, "agent:writer,files,main");
        let (owner, extra, all) = parse_agent_scope(&scope).expect("可解析");
        assert_eq!(owner, "writer");
        assert_eq!(extra, vec!["files".to_string(), "main".to_string()]);
        assert!(!all);

        let rows = vec![
            scoped("w", &scope, "写手共享给文件和主助理的经验"),
            scoped("oauth", &compose_agent_scope("writer", &[], true), "写手全员可见"),
            scoped("plain", "agent:writer", "写手独享"),
        ];
        let files_policy = AgentMemory {
            read_peer_private: false,
            ..AgentMemory::default()
        };
        let files = fact_block_for(&rows, Some("files"), &files_policy);
        assert!(files.contains("写手共享给文件和主助理的经验"), "{files}");
        assert!(files.contains("写手全员可见"), "{files}");
        assert!(!files.contains("写手独享"), "未授权岗位不该看到：{files}");

        let browser = fact_block_for(&rows, Some("browser"), &files_policy);
        assert!(!browser.contains("写手共享给文件和主助理的经验"), "{browser}");
        assert!(browser.contains("写手全员可见"), "{browser}");

        // 主人自己的独享条目仍然看得到
        let writer = fact_block_for(&rows, Some("writer"), &files_policy);
        assert!(writer.contains("写手独享"), "{writer}");
    }

    #[test]
    fn agent_can_turn_off_global_or_project_facts() {
        let rows = vec![
            scoped("g", "user:owner", "全局环境"),
            scoped("p", "project:tokenbuddy", "项目约定"),
        ];
        let only_private = fact_block_for(
            &rows,
            Some("browser"),
            &AgentMemory {
                read_global: false,
                read_project: false,
                ..AgentMemory::default()
            },
        );
        assert_eq!(only_private, "");
    }

    #[test]
    fn one_shot_wording_is_rejected() {
        assert_eq!(vet("这轮先别用浏览器"), Err(Reject::Oneshot));
        assert_eq!(vet("   "), Err(Reject::Empty));
        assert!(vet("游戏根目录在 D:\\Games").is_ok());
    }

    #[test]
    fn run_log_is_not_a_long_term_fact() {
        // 真实踩到过的三条：任务日志、自我能力判断、会话限制。
        for junk in [
            "任务执行日志：1个任务中完成1个交付，耗时27.2s，花费$0.0000。",
            "系统无法直接获取实时的外部信息（如天气）。",
            "系统在处理请求时需要注意会话状态（如没有新建会话）的限制。",
            // 真机的 project/env 污染：一次性执行状态与具体文件指令
            "tb-u03b.md 已成功创建并写入。",
            "tb-u02b.md 曾被拒绝执行，需要用户重新批准。",
            "tb-stats.md 曾被修改为“这是错误版本二”",
            "用户希望将文件 main/notes/tb-hello.txt 全文重写成一行。",
        ] {
            assert_eq!(
                vet(junk),
                Err(Reject::RunNoise),
                "不该把运行记录当事实：{junk}"
            );
        }
        // 用户真的说出的环境事实仍然能写。
        assert!(vet("常住地是上海，依据是网络出口 IP").is_ok());
    }

    #[test]
    fn overlong_fact_is_rejected_not_truncated() {
        let long = "字".repeat(MAX_FACT_CHARS + 1);
        assert_eq!(vet(&long), Err(Reject::TooLong));
    }

    #[test]
    fn empty_facts_produce_no_heading() {
        assert_eq!(fact_block(&[]), "");
        // 只有经验（kind=lesson）时同样不出"事实"标题
        assert_eq!(fact_block(&[row("l", "lesson", "经验", false, 1)]), "");
    }

    #[test]
    fn pinned_facts_come_first_and_labels_are_honest() {
        let rows = vec![
            row("a", "project", "项目 A 进展到联调", false, 2),
            row("b", "env", "游戏根目录 D:\\Games", true, 1),
        ];
        let b = fact_block(&rows);
        let env = b.find("[环境]").expect("环境标签");
        let proj = b.find("[项目]").expect("项目标签");
        assert!(env < proj, "置顶事实必须排在前面：{b}");
        assert!(b.contains("（已确认）"), "置顶要有标记：{b}");
    }

    #[test]
    fn budget_overflow_is_declared_not_silent() {
        // 12 条各 ~60 字 → 肯定超 700 字，必须出现"另有 N 条"
        let rows: Vec<FactRow> = (0..12)
            .map(|i| {
                row(
                    &format!("f{i}"),
                    "env",
                    &format!(
                        "第{i}条：这是一条足够长的事实，用来把预算撑爆，确保截断逻辑被真正走到"
                    ),
                    false,
                    i as i64,
                )
            })
            .collect();
        let b = fact_block(&rows);
        assert!(b.contains("另有"), "超预算必须明说，不许静默截断：{b}");
        assert!(b.chars().count() < FACT_BLOCK_CHARS + 200);
    }

    fn with_hits(mut r: FactRow, hits: i64) -> FactRow {
        r.hits = hits;
        r
    }

    #[test]
    fn facts_that_get_used_rise_above_unused_ones() {
        // 两条都是老条目：用过的 99 次该排在没被展开过的前面。
        let rows = vec![
            with_hits(row("old-unused", "env", "从来没被展开过的一条", false, 2), 0),
            with_hits(row("old-used", "env", "被反复展开过的一条", false, 1), 99),
        ];
        let (text, ids) = fact_block_for_tracked(&rows, None, &AgentMemory::public());
        assert_eq!(ids, vec!["old-used", "old-unused"], "{text}");
    }

    #[test]
    fn fresh_facts_are_not_starved_by_high_hits() {
        // 刚写的必须能挤进预算：否则 hits=0 → 永远不展开 → hits 永远是 0。
        let now = crate::bus::now_ms();
        let rows = vec![
            with_hits(row("ancient", "env", "很多年前的老事实", false, 1), 999),
            row("fresh", "env", "刚刚确认的新事实", false, now - 1_000),
        ];
        let (text, ids) = fact_block_for_tracked(&rows, None, &AgentMemory::public());
        assert_eq!(ids.first().map(|s| s.as_str()), Some("fresh"), "{text}");
    }

    #[test]
    fn tracked_block_reports_only_what_was_shown() {
        // 12 条撑爆预算：上报的 id 必须和真正展开的条数一致，且不含被省略的。
        let rows: Vec<FactRow> = (0..12)
            .map(|i| {
                row(
                    &format!("f{i}"),
                    "env",
                    &format!("第{i}条：这是一条足够长的事实，用来把预算撑爆，确保截断逻辑被真正走到"),
                    false,
                    i as i64,
                )
            })
            .collect();
        let (text, ids) = fact_block_for_tracked(&rows, None, &AgentMemory::public());
        assert!(text.contains("另有"), "{text}");
        assert!(ids.len() < rows.len(), "没有截断就不该有省略提示");
        for id in &ids {
            assert!(text.contains(&format!("第{}条", id.trim_start_matches('f'))));
        }
    }

    #[test]
    fn fact_cell_reports_usage_on_every_injection() {
        use std::sync::Mutex;

        struct Recorder(Mutex<Vec<String>>);
        impl FactUseSink for Recorder {
            fn used(&self, ids: &[String]) {
                self.0.lock().unwrap().extend(ids.to_vec());
            }
        }

        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let cell = FactCell::new_tracked(
            vec![
                row("a", "env", "环境 A", false, 1),
                row("b", "project", "项目 B", false, 2),
            ],
            rec.clone(),
        );
        cell.block_for("main", &AgentMemory::public());
        cell.block_for("files", &AgentMemory::public());
        let seen = rec.0.lock().unwrap().clone();
        // 每一轮各上报一次，顺序按展示顺序（b 更新，排在前）
        assert_eq!(seen, vec!["b", "a", "b", "a"]);
    }
}
