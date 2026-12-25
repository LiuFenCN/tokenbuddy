//! 经验召回：注入哪些经验，不该只由"哪条最新"决定。
//!
//! "最近 3 条"是 #28 落地时的最小闭环，但它有个明显盲区：经验池一长，
//! 和本轮毫无关系的经验也会挤进 prompt 最贵的开头几行 —— 模型读到
//! 「上上周做图表时踩的坑」，对"本周写一份周报"没有任何帮助，只剩噪音。
//!
//! 排序打分（第九批从"bigram 计数"升级而来）保持**零外部依赖**：不引分词器、
//! 不引向量模型，但修掉计数版的两个盲区：
//!
//! 1. **长经验霸榜**：计数版只看交集大小，一条 500 字的经验蹭到几个
//!    常用词（「这一轮」「的」）就能压过一条 20 字高度相关的。改成
//!    **Ochiai 系数**（交集 / sqrt(两边 bigram 数的乘积)）：集合版的
//!    余弦相似度，长文本想得高分必须"整条都相关"，蹭词没用了。
//! 2. **新旧无差别**：同样的相关度，上周沉淀的和上上周的应该有差别。
//!    乘一个**半衰期 14 天的指数衰减**——判重命中会刷新 created_at
//!    （"这条经验又被验证有效了"），所以常被复用的经验自然不老；
//!    真沉底的旧经验给新经验让路。
//!
//! 第十五批再加一维：**语料内 IDF 加权**（[`idf_table`]）。Ochiai 把所有
//! bigram 一视同仁，但在几十条经验的池子里，「这一轮」「最后被采纳的」
//! 这种套话 bigram 出现在大多数条目里，对区分"哪条经验与本轮相关"几乎
//! 没有贡献，却仍在蹭分。IDF 让每个 bigram 的权重 = 它的稀缺度，**语料
//! 就是经验池自己**，不需要任何外部词典或模型。交集为空仍是 0 分，
//! "全不相关 → 保底注入"的契约不变。
//!
//! 诚实边界：IDF 解决的是**套话蹭分**，不解决**同义改写**（「周报」vs
//! 「汇报」字面零交集，任何 n-gram 方法都救不了）。那需要向量召回 ——
//! 等真实使用证明 IDF 后区分度仍不够，再引嵌入模型；届时这层的
//! 输入输出形状也不用变。
//!
//! 退回规则不变：一条都不相关时**退回"最近 N 条"**，而不是注入空段。
//! 完全静音会让"经验到底注没注入"变成猜谜 —— 端到端验证（e2e-lessons）
//! 依赖"第三轮新会话也能看到经验"这条链路，保底注入 keeps it honest。
//! 等朴素排序真的不够用，再升级到向量召回，那时这层的输入输出形状也不用变。

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::store::LessonRow;

/// 经验鲜度的半衰期：14 天前的经验，相关度打半折。
/// 判重命中会刷新时间戳，所以"还在被复用"的经验不受这个惩罚。
const HALF_LIFE_MS: f64 = 14.0 * 24.0 * 3600.0 * 1000.0;

/// 字符 bigram 集合。长度不足 2 的串取自身（单字也能参与匹配）。
pub(crate) fn bigrams(s: &str) -> HashSet<(char, char)> {
    let chars: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.len() < 2 {
        return chars.iter().copied().map(|c| (c, c)).collect();
    }
    chars.windows(2).map(|w| (w[0], w[1])).collect()
}

/// 经验与本轮输入的相似度：Ochiai 系数 ∈ [0, 1]。
/// 交集 / sqrt(|A|·|B|) —— 分母带两边长度，长经验蹭词刷不了分。
/// **现在只用于归因（判非零）与判重侧**；召回打分走 [`ochiai_weighted`]。
pub(crate) fn ochiai(lesson: &str, input: &str) -> f64 {
    let a = bigrams(lesson);
    let b = bigrams(input);
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(&b).count() as f64;
    inter / ((a.len() * b.len()) as f64).sqrt()
}

/* ============ IDF 加权相似度（第十五批）============ */

/// 字符 bigram 的 IDF 权重表，语料 = 经验池 + 技能 summary + 本轮输入。
///
/// `idf(g) = ln((N+1)/(df+1)) + 1` —— 在很多条经验里都出现的 bigram
/// （「这一轮」「的」「最后」）权重低，只在个别经验里出现的实义词
/// （「进度百分比」「周报」）权重高。**语料自适应**：不需要外部词典，
/// 池子自己就是自己的语料 —— 打分函数还是纯函数，可测试性不变。
pub(crate) fn idf_table(docs: &[&str]) -> HashMap<(char, char), f64> {
    let n = docs.len() as f64;
    let mut df: HashMap<(char, char), usize> = HashMap::new();
    for d in docs {
        for g in bigrams(d) {
            *df.entry(g).or_insert(0) += 1;
        }
    }
    df.into_iter()
        .map(|(g, c)| (g, ((n + 1.0) / (c as f64 + 1.0)).ln() + 1.0))
        .collect()
}

/// 一段文本的加权 bigram 集合：不在表里的 ngram（理论上只可能是
/// 空串）取保底权重 1.0，行为与无 IDF 时等价。
///
/// **必须 BTreeMap**：float 求和不满足结合律，HashMap 的随机迭代顺序
/// 会让同一对文本的分数在 bit 级抖动 —— "平局技能排前"这类平局裁决
/// 会随机失效（真踩过）。
fn weighted_set(s: &str, idf: &HashMap<(char, char), f64>) -> BTreeMap<(char, char), f64> {
    bigrams(s)
        .into_iter()
        .map(|g| (g, idf.get(&g).copied().unwrap_or(1.0)))
        .collect()
}

/// IDF 加权 Ochiai ∈ [0, 1]：加权交集 / sqrt(加权|A| · 加权|B|)。
///
/// 交集为空仍返回 0 —— "无交集 = 不相关 → 保底注入"的行为契约不变，
/// IDF 只是在有交集的条目之间重新分配区分度，不制造无中生有的相关。
pub(crate) fn ochiai_weighted(a_text: &str, b_text: &str, idf: &HashMap<(char, char), f64>) -> f64 {
    let wa = weighted_set(a_text, idf);
    let wb = weighted_set(b_text, idf);
    if wa.is_empty() || wb.is_empty() {
        return 0.0;
    }
    let inter: f64 = wa
        .iter()
        .filter(|(g, _)| wb.contains_key(*g))
        .map(|(_, w)| *w)
        .sum();
    let na = wa.values().map(|w| w * w).sum::<f64>().sqrt();
    let nb = wb.values().map(|w| w * w).sum::<f64>().sqrt();
    if na <= 0.0 || nb <= 0.0 {
        return 0.0;
    }
    inter / (na * nb)
}

/// 时间衰减：半个 HALF_LIFE_MS 前的经验，权重乘 0.5。
/// 未来时间戳（时钟回拨等）按"刚刚"算，不放大权重。
fn decay(created_ms: i64, now_ms: i64) -> f64 {
    let age_ms = (now_ms - created_ms).max(0) as f64;
    0.5f64.powf(age_ms / HALF_LIFE_MS)
}

/// 置信度因子：salience ∈ [0,1] 映射到 [0.8, 1.2]，**默认 0.5 恰好 = 1.0**
/// —— 不认识 salience 的老经验/测试替身行为完全不变。
/// 被"验证有效"（反复被注入）的经验在同等相关度下排前；上限 1.2 而不是
/// 更大：置信度是排序的第三维微调，永远不该盖过"这条经验与本轮相不相关"。
fn salience_factor(salience: f64) -> f64 {
    0.8 + 0.4 * salience.clamp(0.0, 1.0)
}

/// 从经验池里挑出要注入的经验，至多 `limit` 条。
///
/// 行为细则见 [`rank_lessons_scored`] —— 本函数是它的截断包装，
/// 只保留前 `limit` 条正文，老调用方（与它的全部单测）语义不变。
///
/// 入参 `lessons` 约定为**旧 → 新**（`Store::recent_lesson_rows` 的出序）。
pub fn rank_lessons<'a>(
    lessons: &'a [LessonRow],
    input: &str,
    limit: usize,
    now_ms: i64,
) -> Vec<&'a str> {
    let limit = limit.max(1);
    let scored = rank_lessons_scored(lessons, input, limit, now_ms);
    if scored.is_empty() {
        // 小池（没得挑）或全不相关（不值得挑）：退回最近 N 条保底注入。
        // 两种情况在这里合流 —— 小池的"全部原样"和保底的"池末尾 N 条"是同一件事。
        let start = lessons.len().saturating_sub(limit);
        return lessons[start..].iter().map(|r| r.body.as_str()).collect();
    }
    scored
        .into_iter()
        .take(limit)
        .map(|(i, _)| lessons[i].body.as_str())
        .collect()
}

/// 一条经验/技能的历史采用统计（来自 `memory_recalls.adopted`，只算有观测的）。
///
/// 没有观测（NULL）不进这里 —— "没观察"不等于"没用上"，把 NULL 当 false
/// 会让新条目一出生就背着一个惩罚。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AdoptionStat {
    /// 主验收/补问明确答"用上了"的次数
    pub used: u32,
    /// 明确答"没用上"的次数
    pub unused: u32,
}

impl AdoptionStat {
    pub fn observed(&self) -> u32 {
        self.used.saturating_add(self.unused)
    }
}

/// 采用信号进排序所需的最少观测次数。
///
/// 3 次：低于它的比率只是噪声（1/1 和 0/1 不该决定一条经验的命运）。
/// 样本不够时因子恒为 1.0，排序与没接这个信号时**逐位相同**。
pub const MIN_ADOPTION_SAMPLES: u32 = 3;

/// 采用率 → 排序因子，区间 [0.9, 1.1]，默认（无观测）1.0。
///
/// 刻意比 `salience` 的 [0.8, 1.2] 窄：采用是"这条经验有没有帮上忙"的弱信号，
/// 它该在同等相关度下微调顺序，不该翻盘。真正决定召回的仍是字面相关度。
fn adoption_factor(stat: Option<&AdoptionStat>) -> f64 {
    let Some(s) = stat else {
        return 1.0;
    };
    if s.observed() < MIN_ADOPTION_SAMPLES {
        return 1.0;
    }
    let rate = f64::from(s.used) / f64::from(s.observed());
    0.9 + 0.2 * rate
}

/// [`rank_lessons`] 的带分版本：**返回全部相关条目** (池内下标, 分数)
/// （分数降序、平局回池序，不截断），全不相关时返回空
/// （调用方走"退回最近 N 条"）。池子没满时也返回空 —— 没有竞争就没有分数。
///
/// 分数 = **Ochiai 相似度 × 时间衰减 × 置信度因子**。前两维见模块注释；
/// 第三维来自 `salience`（被反复注入的经验加分，默认 0.5 时因子恰为 1.0）。
///
/// 为什么要把分数交出去：召回日志（memory_recalls）要对账——每条经验的
/// 得分、有没有真被注入，落了库才调得动阈值和半衰期，否则永远是盲调。
pub fn rank_lessons_scored(
    lessons: &[LessonRow],
    input: &str,
    limit: usize,
    now_ms: i64,
) -> Vec<(usize, f64)> {
    let mut docs: Vec<&str> = lessons.iter().map(|r| r.body.as_str()).collect();
    docs.push(input);
    let idf = idf_table(&docs);
    let empty: HashMap<String, AdoptionStat> = HashMap::new();
    rank_lessons_scored_with(lessons, input, limit, now_ms, &idf, &empty)
}

/// [`rank_lessons_scored`] 的表注入版：调用方自带 IDF 表时用这张表打分。
/// `rank_mixed_scored` 靠它保证经验与技能**用同一张表**——两张表会让
/// 经验分和技能分不可比，混合排序就成了驴唇对马嘴。
fn rank_lessons_scored_with(
    lessons: &[LessonRow],
    input: &str,
    limit: usize,
    now_ms: i64,
    idf: &HashMap<(char, char), f64>,
    adoption: &HashMap<String, AdoptionStat>,
) -> Vec<(usize, f64)> {
    let limit = limit.max(1);
    if lessons.len() <= limit {
        return Vec::new();
    }

    let scored: Vec<f64> = lessons
        .iter()
        .map(|r| {
            ochiai_weighted(&r.body, input, idf)
                * decay(r.created_at, now_ms)
                * salience_factor(r.salience)
                * adoption_factor(adoption.get(&r.id))
        })
        .collect();
    if scored.iter().all(|&s| s <= 0.0) {
        return Vec::new();
    }

    let mut idx: Vec<usize> = (0..lessons.len()).filter(|&i| scored[i] > 0.0).collect();
    // 分数降序、下标升序：Related-first，平局回到"旧 → 新"的稳定序
    idx.sort_by(|&x, &y| {
        scored[y]
            .partial_cmp(&scored[x])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(x.cmp(&y))
    });
    idx.into_iter().map(|i| (i, scored[i])).collect()
}

/// 混合召回的技能候补：L2 技能参加注入竞争（第十四批）。
///
/// - `summary`（簇首正文）用来打分 —— 技能与它的成员同主题，字面分数天然可比；
/// - `body`（成员合并视图）是注入文本 —— 技能入选时模型读到的是一条整合打法。
/// - `kind` 区分两种候补：`"skill"`（L2 技能）与 `"pattern"`（L3 错误模式，
///   第十五批）。两者打分/注入/回避逻辑完全同构，只有对账单上的 reason
///   不同 —— 排查"这条打回教训是怎么进 prompt 的"时一眼可查。
#[derive(Debug, Clone, PartialEq)]
pub struct SkillCandidate {
    pub id: String,
    pub summary: String,
    pub body: String,
    pub salience: f64,
    pub created_at: i64,
    /// "skill" | "pattern" —— 对账 reason，也是注入侧的来源标签。
    pub kind: &'static str,
}

/// 混合排序的一个入选项：经验按池内下标，技能按技能池下标。
#[derive(Debug, Clone, PartialEq)]
pub enum Pick {
    Lesson { idx: usize, score: f64 },
    Skill { idx: usize, score: f64 },
}

/// 技能与经验混合排序：全部 score > 0 的候补，分数降序。
///
/// 技能用 `summary` 打分（Ochiai × 衰减 × 置信度，与经验同一公式）；
/// 平局时技能排前 —— 一条技能代表一簇打法，同等相关度下信息密度更高。
/// 技能池为空时退化为 [`rank_lessons_scored`] 加 Pick 包装，行为不变。
pub fn rank_mixed_scored(
    lessons: &[LessonRow],
    skills: &[SkillCandidate],
    input: &str,
    now_ms: i64,
) -> Vec<Pick> {
    let empty: HashMap<String, AdoptionStat> = HashMap::new();
    rank_mixed_scored_with_adoption(lessons, skills, input, now_ms, &empty)
}

/// [`rank_mixed_scored`] 的带采用统计版。
///
/// `adoption` 里没有的条目（含全部 NULL 观测、样本不足 3 次的）因子恰为 1.0，
/// 所以旧调用方与旧单测拿到的是**逐位相同**的排序。
pub fn rank_mixed_scored_with_adoption(
    lessons: &[LessonRow],
    skills: &[SkillCandidate],
    input: &str,
    now_ms: i64,
    adoption: &HashMap<String, AdoptionStat>,
) -> Vec<Pick> {
    // 统一 IDF 表：经验正文 + 技能 summary + 本轮输入都算语料 ——
    // 技能是经验的合并视图，它的措辞也在池子的语言里。
    let mut docs: Vec<&str> = lessons.iter().map(|r| r.body.as_str()).collect();
    docs.extend(skills.iter().map(|s| s.summary.as_str()));
    docs.push(input);
    let idf = idf_table(&docs);

    // limit 在 scored 版里只用于"小池无竞争"判断（返回值从不按 limit 截断）。
    // 这里要给全部经验打分 —— 传 len-1 让小池检查失效；传 usize::MAX 的话
    // `len <= limit` 恒真，会把整池经验判成"没得挑"而静默清空（真踩过）。
    let lesson_picks = rank_lessons_scored_with(
        lessons,
        input,
        lessons.len().saturating_sub(1),
        now_ms,
        &idf,
        adoption,
    );
    let mut picks: Vec<Pick> = lesson_picks
        .into_iter()
        .map(|(idx, score)| Pick::Lesson { idx, score })
        .collect();
    for (idx, s) in skills.iter().enumerate() {
        let score = ochiai_weighted(&s.summary, input, &idf)
            * decay(s.created_at, now_ms)
            * salience_factor(s.salience)
            * adoption_factor(adoption.get(&s.id));
        if score > 0.0 {
            picks.push(Pick::Skill { idx, score });
        }
    }
    picks.sort_by(|a, b| {
        let (sa, sb) = (score_of(a), score_of(b));
        sb.partial_cmp(&sa)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(skill_first(a, b))
    });
    picks
}

fn score_of(p: &Pick) -> f64 {
    match p {
        Pick::Lesson { score, .. } | Pick::Skill { score, .. } => *score,
    }
}

/// 平局裁决：技能在前。
fn skill_first(a: &Pick, b: &Pick) -> std::cmp::Ordering {
    match (a, b) {
        (Pick::Skill { .. }, Pick::Lesson { .. }) => std::cmp::Ordering::Less,
        (Pick::Lesson { .. }, Pick::Skill { .. }) => std::cmp::Ordering::Greater,
        _ => std::cmp::Ordering::Equal,
    }
}

/// 注入位选择（含成员回避）：[`rank_mixed_scored`] 之上的完整决策。
///
/// - 至多 `INJECT_LIMIT` 个注入位；技能入选后其同主题经验不再占位
///   （技能已经代表它们 —— 否则就回到"五条碎语录"的老问题）；
/// - 小池（≤ limit）/ 全不相关 → 保底注入最近的经验，**保底位不送技能**；
///   但经验没占满的**剩余注入位**仍向候选开放（[`small_pool_candidates`]）
///   —— 错误模式是"别再犯"的高价值信号，不该因经验池还小而被静音；
/// - 对账单覆盖整个经验池与全部技能：ranked（竞争入选/落选）、skill（技能条目）、
///   superseded（被技能顶替 —— 不是不相关，是有人替它出场了）、fallback（保底）。
pub const INJECT_LIMIT: usize = 3;

/// 可调的召回参数：注入条数与最低分。
///
/// 默认值与旧常量一致（3 条、相对下限生效），所以不传 tuning 时行为逐位不变。
/// `min_score <= 0` 表示不额外过滤，只靠相对下限与覆盖率兜底。
#[derive(Clone, Copy, Debug)]
pub struct RecallTuning {
    pub limit: usize,
    pub min_score: f64,
}

impl Default for RecallTuning {
    fn default() -> Self {
        Self {
            limit: INJECT_LIMIT,
            min_score: 0.0,
        }
    }
}

/// 相对相关度下限：只在最高分的 30% 以内填注入位。
///
/// 真机日志里出现过 0.013 分也占一个注入位的情况 —— 池子大了以后，
/// “和输入共享一个双字”就能 >0，前三名几乎总能凑满，结果把弱相关记忆
/// 当成经验塞进 prompt。宁可空着注入位，也不拿噪音凑数。
const INJECT_RELATIVE_FLOOR: f64 = 0.30;

/// 输入侧覆盖率下限：注入的记忆至少要和本轮输入有 10% 的双字交集。
///
/// 真机复测「查 Rust 1.85 发布日期」时，TTS、SVG 动画两条技能因为共享
/// 一个“链接/来源”就被注入；小池只剩一条天气经验时，任何任务都会把它
/// 保底塞进去。相关性不能只看候选自己的分数，还要看它覆盖了本轮问题的多少。
const MIN_INPUT_COVERAGE: f64 = 0.10;

/// 覆盖率不看的套话：任务要求几乎每轮都有，拿它们做“相关”会把天气经验
/// 塞进搜索任务（两边都写“回答必须附来源链接”）。
const GENERIC_RELEVANCE_WORDS: [&str; 10] = [
    "回答", "来源", "链接", "必须", "要求", "提供", "结果", "内容", "任务", "用户",
];

fn relevance_text(s: &str) -> String {
    let mut t = s.to_string();
    for w in GENERIC_RELEVANCE_WORDS {
        t = t.replace(w, "");
    }
    t
}

fn input_coverage(body: &str, input: &str) -> f64 {
    let body = relevance_text(body);
    let input = relevance_text(input);
    let body = body.as_str();
    let input = input.as_str();
    // 中文输入只比中文双字。ASCII 双字（`us`/`st`/`se`）在长英文技能里几乎
    // 必然出现，会把“Rust 搜索”硬匹配到 TTS 技能上。
    let cjk_pairs = |s: &str| -> HashSet<(char, char)> {
        s.chars()
            .collect::<Vec<_>>()
            .windows(2)
            .filter(|w| is_cjk(w[0]) && is_cjk(w[1]))
            .map(|w| (w[0], w[1]))
            .collect()
    };
    let q_all = bigrams(input);
    let has_cjk = input.chars().filter(|&c| is_cjk(c)).count() >= 2;
    let q: HashSet<(char, char)> = if has_cjk { cjk_pairs(input) } else { q_all };
    if q.is_empty() {
        return 0.0;
    }
    let b: HashSet<(char, char)> = if has_cjk {
        cjk_pairs(body)
    } else {
        bigrams(body)
    };
    q.iter().filter(|g| b.contains(g)).count() as f64 / q.len() as f64
}

fn is_cjk(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

/// 小池/空池路径的候选补充：经验没占满注入位时，剩余位按与大盘**同一公式**
/// （IDF 加权 Ochiai × 衰减 × 置信度）向技能/错误模式开放，分数 > 0 才进。
///
/// e2e-patterns 真踩过的坑：第 3 轮开始时经验池只有 2 条（第三条要等本轮
/// 收尾才沉淀），小池早退让强相关的错误模式连对账行都没留下 —— 注入断了
/// 还无账可查。落选的候选也记账（分数 0），对账单才有完整语义。
fn small_pool_candidates(
    lessons: &mut Vec<String>,
    recalls: &mut Vec<crate::store::RecallLogEntry>,
    rows: &[LessonRow],
    cands: &[SkillCandidate],
    input: &str,
    now_ms: i64,
    tuning: RecallTuning,
) {
    use crate::store::RecallLogEntry;
    if cands.is_empty() {
        return;
    }
    let mut docs: Vec<&str> = rows.iter().map(|r| r.body.as_str()).collect();
    docs.extend(cands.iter().map(|c| c.summary.as_str()));
    docs.push(input);
    let idf = idf_table(&docs);

    let mut scored: Vec<(usize, f64)> = cands
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let s = ochiai_weighted(&c.summary, input, &idf)
                * decay(c.created_at, now_ms)
                * salience_factor(c.salience);
            (i, s)
        })
        .filter(|(i, s)| {
            *s > 0.0
                && *s >= tuning.min_score
                && input_coverage(&cands[*i].summary, input) >= MIN_INPUT_COVERAGE
        })
        .collect();
    // 分数降序、下标升序 —— 与大盘同一套平局裁决
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });

    let free = tuning.limit.max(1).saturating_sub(lessons.len());
    let mut taken: HashSet<usize> = HashSet::new();
    for (i, s) in scored.into_iter().take(free) {
        taken.insert(i);
        lessons.push(cands[i].body.clone());
        recalls.push(RecallLogEntry {
            lesson_id: cands[i].id.clone(),
            score: s,
            injected: true,
            reason: cands[i].kind,
        });
    }
    for (j, c) in cands.iter().enumerate() {
        if !taken.contains(&j) {
            recalls.push(RecallLogEntry {
                lesson_id: c.id.clone(),
                score: 0.0,
                injected: false,
                reason: c.kind,
            });
        }
    }
}

pub fn select_injections(
    rows: &[LessonRow],
    cands: &[SkillCandidate],
    input: &str,
    now_ms: i64,
) -> (Vec<String>, Vec<crate::store::RecallLogEntry>) {
    let empty: HashMap<String, AdoptionStat> = HashMap::new();
    select_injections_with_adoption(rows, cands, input, now_ms, &empty)
}

/// [`select_injections`] 的带采用统计版：排序时把"历史用上/没用上"算进去。
///
/// 没有统计的条目因子恰为 1.0，所以传空表时行为与旧版**逐位相同**。
pub fn select_injections_with_adoption(
    rows: &[LessonRow],
    cands: &[SkillCandidate],
    input: &str,
    now_ms: i64,
    adoption: &HashMap<String, AdoptionStat>,
) -> (Vec<String>, Vec<crate::store::RecallLogEntry>) {
    select_injections_tuned(rows, cands, input, now_ms, adoption, RecallTuning::default())
}

/// 带可调条数与最低分的召回：条数上限默认 3、最低分默认 0（只走相对下限）。
pub fn select_injections_tuned(
    rows: &[LessonRow],
    cands: &[SkillCandidate],
    input: &str,
    now_ms: i64,
    adoption: &HashMap<String, AdoptionStat>,
    tuning: RecallTuning,
) -> (Vec<String>, Vec<crate::store::RecallLogEntry>) {
    use crate::store::RecallLogEntry;
    let limit = tuning.limit.clamp(1, 20);
    let min_score = if tuning.min_score.is_finite() {
        tuning.min_score.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let entry = |id: String, score: f64, injected: bool, reason: &'static str| RecallLogEntry {
        lesson_id: id,
        score,
        injected,
        reason,
    };

    if rows.len() <= limit {
        let mut docs: Vec<&str> = rows.iter().map(|r| r.body.as_str()).collect();
        docs.extend(cands.iter().map(|s| s.summary.as_str()));
        docs.push(input);
        let idf = idf_table(&docs);
        let mut lessons: Vec<String> = Vec::new();
        let mut recalls: Vec<RecallLogEntry> = Vec::new();
        for r in rows {
            let score = ochiai_weighted(&r.body, input, &idf)
                * decay(r.created_at, now_ms)
                * salience_factor(r.salience);
            let relevant = input_coverage(&r.body, input) >= MIN_INPUT_COVERAGE;
            if score > 0.0 && score >= min_score && relevant && lessons.len() < limit {
                lessons.push(r.body.clone());
                recalls.push(entry(r.id.clone(), score, true, "fallback"));
            } else {
                recalls.push(entry(r.id.clone(), score, false, "fallback"));
            }
        }
        small_pool_candidates(
            &mut lessons,
            &mut recalls,
            rows,
            cands,
            input,
            now_ms,
            RecallTuning { limit, min_score },
        );
        return (lessons, recalls);
    }

    let picks = rank_mixed_scored_with_adoption(rows, cands, input, now_ms, adoption);
    if picks.is_empty() {
        let start = rows.len().saturating_sub(limit);
        let recalls = rows
            .iter()
            .enumerate()
            .map(|(i, r)| entry(r.id.clone(), 0.0, i >= start, "fallback"))
            .collect();
        let lessons = rows[start..].iter().map(|r| r.body.clone()).collect();
        return (lessons, recalls);
    }

    // 依次选入至多 limit 个注入位；技能入选后，它的同主题经验不再占位。
    // 只要最高分的 30% 以内：弱相关不填位，空着比塞噪音好；用户设了最低分再收紧一道。
    let floor = picks.first().map(score_of).unwrap_or(0.0) * INJECT_RELATIVE_FLOOR;
    let floor = floor.max(min_score);
    let mut chosen: Vec<&Pick> = Vec::new();
    let mut covered_by: Vec<(&str, &str)> = Vec::new(); // (summary, skill_id)
    for p in &picks {
        if chosen.len() >= limit || score_of(p) < floor {
            break;
        }
        // 候选自己的分高，不代表它覆盖了本轮问题：共享一个高频词就可能 >0。
        let body_ish = match p {
            Pick::Skill { idx, .. } => cands[*idx].summary.as_str(),
            Pick::Lesson { idx, .. } => rows[*idx].body.as_str(),
        };
        if input_coverage(body_ish, input) < MIN_INPUT_COVERAGE {
            continue;
        }
        match p {
            Pick::Skill { idx, .. } => {
                // 技能可能排在同主题成员后面：先把已经占位的成员撤掉，
                // 再让后面的候选补位。否则同一主题既注入整合技能，又保留碎语录。
                let summary = cands[*idx].summary.as_str();
                chosen.retain(|p| match p {
                    Pick::Lesson { idx, .. } => {
                        !crate::core::skills::covers_theme(summary, &rows[*idx].body)
                    }
                    Pick::Skill { .. } => true,
                });
                chosen.push(p);
                covered_by.push((&cands[*idx].summary, &cands[*idx].id));
            }
            Pick::Lesson { idx, .. } => {
                let body = rows[*idx].body.as_str();
                if covered_by
                    .iter()
                    .any(|(summary, _)| crate::core::skills::covers_theme(summary, body))
                {
                    continue; // 成员回避：技能已代表这个主题
                }
                chosen.push(p);
            }
        }
    }

    let mut lessons = Vec::new();
    let mut recalls = Vec::new();
    for p in &chosen {
        match p {
            Pick::Lesson { idx, score } => {
                lessons.push(rows[*idx].body.clone());
                recalls.push(entry(rows[*idx].id.clone(), *score, true, "ranked"));
            }
            Pick::Skill { idx, score } => {
                lessons.push(cands[*idx].body.clone());
                recalls.push(entry(
                    cands[*idx].id.clone(),
                    *score,
                    true,
                    cands[*idx].kind,
                ));
            }
        }
    }
    // 没选上的经验全部记账：被注入技能覆盖主题的是 superseded（技能顶替，
    // 不是它不相关）；沾边但落选的是 ranked；都没沾边是 fallback。
    for (i, r) in rows.iter().enumerate() {
        let in_chosen = chosen
            .iter()
            .any(|p| matches!(p, Pick::Lesson { idx, .. } if *idx == i));
        if in_chosen {
            continue;
        }
        let covered = covered_by
            .iter()
            .any(|(summary, _)| crate::core::skills::covers_theme(summary, &r.body));
        let (score, reason) = match picks
            .iter()
            .find(|p| matches!(p, Pick::Lesson { idx, .. } if *idx == i))
        {
            Some(Pick::Lesson { score, .. }) if covered => (*score, "superseded"),
            Some(Pick::Lesson { score, .. }) => (*score, "ranked"),
            _ => (0.0, "fallback"),
        };
        recalls.push(entry(r.id.clone(), score, false, reason));
    }
    // 没选上的候补也记账（reason 一眼可查"它输给了谁"）。
    for (j, c) in cands.iter().enumerate() {
        let in_chosen = chosen
            .iter()
            .any(|p| matches!(p, Pick::Skill { idx, .. } if *idx == j));
        if in_chosen {
            continue;
        }
        let score = picks
            .iter()
            .find_map(|p| match p {
                Pick::Skill { idx, score } if *idx == j => Some(*score),
                _ => None,
            })
            .unwrap_or(0.0);
        recalls.push(entry(c.id.clone(), score, false, c.kind));
    }
    (lessons, recalls)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 所有测试共用的"现在"。条目默认 created_at = NOW（零岁，无衰减），
    /// 只有专门测衰减的测试才给别的timestamp —— 老测试的语义不受影响。
    const NOW: i64 = 1_760_000_000_000;
    const DAY_MS: i64 = 24 * 3600 * 1000;

    fn v(items: &[&str]) -> Vec<LessonRow> {
        items
            .iter()
            .enumerate()
            .map(|(i, s)| LessonRow {
                id: format!("l{i}"),
                body: s.to_string(),
                created_at: NOW,
                salience: 0.5,
                hits: 0,
            })
            .collect()
    }

    #[test]
    fn related_lessons_rank_first() {
        let pool = v(&[
            "「做图表」这一轮：被打回时卡在：图表库版本不对。",
            "「写周报」这一轮：最后被采纳的是：按项目分组列要点。",
            "「查资料」这一轮：一次通过，没有留下需要特别避开的坑。",
        ]);
        let got = rank_lessons(&pool, "帮我写一份周报", 2, NOW);
        // 只有"写周报"那条真正相关 —— 宁少勿滥，不拿不相关的凑满 2 条
        assert_eq!(got, vec![pool[1].body.as_str()], "got={got:?}");
    }

    #[test]
    fn several_related_ones_fill_up_to_the_limit() {
        let pool = v(&[
            "「做图表」这一轮：被打回时卡在：图表库版本不对。",
            "「写周报」这一轮：最后被采纳的是：按项目分组列要点。",
            "「周报格式」这一轮：被打回时卡在：没写进度百分比。",
            "「查资料」这一轮：一次通过，没有留下需要特别避开的坑。",
        ]);
        // 两条相关且分值可分：重合占比更高的"周报格式"排前；"查资料"被挤掉
        let got = rank_lessons(&pool, "周报格式里没写进度", 2, NOW);
        assert_eq!(
            got,
            vec![pool[2].body.as_str(), pool[1].body.as_str()],
            "got={got:?}"
        );
    }

    #[test]
    fn ties_keep_pool_order() {
        let pool = v(&[
            "甲：风险提示要具体",
            "乙：风险提示要具体",
            "丙：完全不相干的内容",
        ]);
        let got = rank_lessons(&pool, "补充风险提示", 2, NOW);
        // 两条经验与输入的分值相同 → 保持池中"旧 → 新"的相对顺序
        assert_eq!(got, vec![pool[0].body.as_str(), pool[1].body.as_str()]);
    }

    #[test]
    fn adoption_signal_is_neutral_until_there_are_enough_samples() {
        // 没观测 / 只有 1 次观测 → 因子必须恰好 1.0，排序不受影响。
        assert_eq!(adoption_factor(None), 1.0);
        assert_eq!(
            adoption_factor(Some(&AdoptionStat { used: 1, unused: 0 })),
            1.0
        );
        assert_eq!(
            adoption_factor(Some(&AdoptionStat { used: 0, unused: 2 })),
            1.0
        );
        // 够样本才生效，区间 [0.9, 1.1]
        assert!((adoption_factor(Some(&AdoptionStat { used: 0, unused: 3 })) - 0.9).abs() < 1e-9);
        assert!((adoption_factor(Some(&AdoptionStat { used: 3, unused: 0 })) - 1.1).abs() < 1e-9);
        assert!((adoption_factor(Some(&AdoptionStat { used: 2, unused: 2 })) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn adoption_signal_breaks_a_tie_between_equally_relevant_lessons() {
        // 两条正文完全相同（相关度、衰减、置信度都一样），只有采用统计不同。
        let pool = v(&[
            "「写周报」这一轮：最后被采纳的是：按项目分组列要点。",
            "「写周报」这一轮：最后被采纳的是：按项目分组列要点。",
            "「做图表」这一轮：图表库版本不对。",
            "「查资料」这一轮：一次通过。",
        ]);
        let mut stats: HashMap<String, AdoptionStat> = HashMap::new();
        stats.insert("l0".into(), AdoptionStat { used: 0, unused: 3 });
        stats.insert("l1".into(), AdoptionStat { used: 3, unused: 0 });
        let picks = rank_mixed_scored_with_adoption(&pool, &[], "帮我写一份周报", NOW, &stats);
        match picks.first().expect("至少一条相关") {
            Pick::Lesson { idx, .. } => {
                assert_eq!(*idx, 1, "被反复证实用上的那条排前，got={picks:?}")
            }
            other => panic!("期望 Lesson，got {other:?}"),
        }
        // 空统计表 = 旧行为：平局回到池序
        let empty = HashMap::new();
        let picks = rank_mixed_scored_with_adoption(&pool, &[], "帮我写一份周报", NOW, &empty);
        match picks.first().expect("至少一条相关") {
            Pick::Lesson { idx, .. } => assert_eq!(*idx, 0),
            other => panic!("期望 Lesson，got {other:?}"),
        }
    }

    #[test]
    fn nothing_related_falls_back_to_latest() {
        let pool = v(&["经验一", "经验二", "经验三", "经验四"]);
        let got = rank_lessons(&pool, "zzz 完全不沾边的输入 qqq", 2, NOW);
        // 全零相关 → 退回最近 2 条，且顺序保持"旧 → 新"
        assert_eq!(got, vec!["经验三", "经验四"]);
    }

    #[test]
    fn small_pool_is_returned_as_is() {
        let pool = v(&["只有一条"]);
        assert_eq!(
            rank_lessons(&pool, "随便什么输入", 3, NOW),
            vec!["只有一条"]
        );
    }

    /// 计数版的老毛病：长经验蹭几个常用 bigram 就压过短而准的。
    /// Ochiai 带长度归一后，短而准的必须赢。
    #[test]
    fn long_lesson_cannot_win_by_padding() {
        let padded = "「整理清单」这一轮：做图表要检查图表库版本，还要整理清单、核对清单、\
                      导出清单，最后被采纳的是带进度百分比的周报格式，另外风险提示也别忘了写。";
        let precise = "周报格式没写进度百分比被打回。";
        let pool = v(&[padded, precise]);
        let got = rank_lessons(&pool, "周报格式里没写进度百分比", 1, NOW);
        assert_eq!(got, vec![precise], "got={got:?}");
    }

    /// 同样相关的两条，陈旧的那条该让位 —— 除非它相关得多。
    /// 这里旧条 Ochiai 更高（0.63 vs 0.44 量级），但 60 天衰减后仍输给新条。
    #[test]
    fn stale_lesson_yields_to_fresh_one() {
        let old = "「周报」这一轮：被打回时卡在：周报没写进度百分比，也没有写风险提示。";
        let fresh = "「周报格式」这一轮：最后被采纳的是按项目分组列要点。";
        let mut pool = v(&[old, fresh]);
        pool[0].created_at = NOW - 60 * DAY_MS;
        let got = rank_lessons(&pool, "写周报要写进度百分比", 1, NOW);
        assert_eq!(got, vec![fresh], "got={got:?}");
    }

    /// 衰减不能吃掉相关度：老但真相关的经验，要赢过新但不沾边的。
    /// （衰减只做同相关度时的排序微调，不是一刀切的"只看新的"。）
    #[test]
    fn decay_does_not_overpower_relevance() {
        let old_but_related = "「周报」这一轮：被打回时卡在：周报没写进度百分比。";
        let fresh_unrelated = "「闲聊」这一轮：一次通过。";
        let mut pool = v(&[old_but_related, fresh_unrelated]);
        pool[0].created_at = NOW - 30 * DAY_MS;
        let got = rank_lessons(&pool, "周报里要写进度百分比", 1, NOW);
        assert_eq!(got, vec![old_but_related], "got={got:?}");
    }

    /// 未来时间戳按"刚刚"算 —— 时钟回拨不该让某条经验权重爆表。
    #[test]
    fn future_timestamp_is_clamped_to_now() {
        let mut pool = v(&["甲：风险提示要具体", "乙：完全不相干的内容"]);
        pool[0].created_at = NOW + 365 * DAY_MS;
        let got = rank_lessons(&pool, "补充风险提示", 1, NOW);
        assert_eq!(got, vec!["甲：风险提示要具体"]);
    }

    /// scored 版：给出全部相关条目的下标与分数，降序；不相关的绝不混进来。
    #[test]
    fn scored_version_exposes_indices_and_scores() {
        let pool = v(&[
            "「做图表」这一轮：被打回时卡在：图表库版本不对。",
            "「周报格式」这一轮：被打回时卡在：没写进度百分比。",
            "「写周报」这一轮：最后被采纳的是：按项目分组列要点。",
        ]);
        let got = rank_lessons_scored(&pool, "周报格式里没写进度", 2, NOW);
        let idxs: Vec<usize> = got.iter().map(|(i, _)| *i).collect();
        assert_eq!(idxs, vec![1, 2], "got={got:?}");
        assert!(got[0].1 > got[1].1, "分数应降序：{got:?}");
    }

    /// scored 版：全不相关 → 空表（调用方据此走保底），小池 → 也是空（没竞争）。
    #[test]
    fn scored_version_empty_when_unranked() {
        let big = v(&["经验一", "经验二", "经验三", "经验四"]);
        assert!(rank_lessons_scored(&big, "zzz 不沾边 qqq", 2, NOW).is_empty());
        let small = v(&["只有一条"]);
        assert!(rank_lessons_scored(&small, "随便什么输入", 3, NOW).is_empty());
    }

    /// 同等相关度的两条，salience 高的（被反复注入过的）排前。
    /// 两条正文同构保证 Ochiai 相同，差异只能来自置信度因子。
    #[test]
    fn higher_salience_wins_at_equal_relevance() {
        let a = "甲：风险提示要写具体条目和数字";
        let b = "乙：风险提示要写具体条目和数字";
        let mut pool = v(&[a, b, "丙：完全不相干的内容", "丁：也是不相干的内容"]);
        pool[1].salience = 0.9;
        let got = rank_lessons(&pool, "风险提示要写具体条目和数字吗", 2, NOW);
        assert_eq!(got.first(), Some(&b), "salience 0.9 应排前：{got:?}");
    }

    /// 置信度永远不该盖过相关度：salience 拉满的弱相关，
    /// 仍要输给 salience 默认值的强相关。
    #[test]
    fn salience_never_overpowers_relevance() {
        let weak = "「闲聊」这一轮：周报这个词出现过一次，一次通过。";
        let strong = "「周报」这一轮：被打回时卡在：周报没写进度百分比。";
        let mut pool = v(&[weak, strong, "丙：不相干", "丁：不相干"]);
        pool[0].salience = 1.0;
        let got = rank_lessons(&pool, "周报里要写进度百分比", 1, NOW);
        assert_eq!(got, vec![strong], "弱相关不该靠 salience 翻盘：{got:?}");
    }

    /* ============ IDF 加权（第十五批）============ */

    /// IDF 表的基本性质：套话 bigram（几乎每条经验都有）权重低，
    /// 实义词 bigram（只有个别经验有）权重高。
    #[test]
    fn idf_weights_scarce_bigrams_above_cliche_ones() {
        let docs = [
            "写周报要列出进度百分比",
            "写周报要带上风险提示",
            "写周报要引用数据来源",
            "做图表要检查图表库版本",
        ];
        let idf = idf_table(&docs);
        let cliche = idf[&('周', '报')]; // 三条经验都有
        let scarce = idf[&('图', '表')]; // 只有一条有
        assert!(
            scarce > cliche,
            "稀缺 bigram（{scarce}）必须比套话 bigram（{cliche}）权重大"
        );
    }

    /// IDF 的本质性质：**同样规模的交集，共享稀缺实词要赢过共享套话**。
    /// 池子里满是「这一轮的最后被采纳的是…」模板条目（fakellm 真实形态），
    /// plain Ochiai 下蹭分者（8 个套话交集）压过实词者（4 个实词交集）——
    /// 这就是"蹭分"病灶本身；IDF 下套话权重被池内高 df 打到地板，实词翻盘。
    ///
    /// 数值是 Python 实测锚定的：病灶前提 plain 0.4451 > 0.2925，
    /// 加权后翻转为 0.1258 > 0.1075。**语料量是前提**：4 条 filler 的小池
    /// 实测不翻转（0.1526 vs 0.0988）—— IDF 是大池现象，经验池几十条时
    /// 区分度才拉开，这与"语料就是语料库"的定位一致，不是缺陷。
    #[test]
    fn idf_rewards_meaningful_overlap_over_cliche_overlap() {
        let template = |s: &str| format!("这一轮的最后被采纳的是{s}");
        let cliche = template("整理清单核对导出清单");
        let meaningful = "周报里必须写清进度百分比";
        let input = "这一轮的最后被采纳前：补上进度百分比";
        let fillers: Vec<String> = [
            "行业简报结论谨慎乐观",
            "风险提示与数据来源梳理",
            "工作区文件写入说明",
            "图表库版本检查",
            "会议纪要结构梳理",
            "验收标准对照检查",
            "依赖版本锁定说明",
            "回滚步骤演练一遍",
            "数据备份先行确认",
            "发布前冒烟测试清单",
        ]
        .iter()
        .map(|s| template(s))
        .collect();
        let mut pool = v(&[&cliche, meaningful]);
        pool.extend(fillers.iter().map(|f| LessonRow {
            id: format!("f{}", f.len()),
            body: f.clone(),
            created_at: NOW,
            salience: 0.5,
            hits: 0,
        }));

        // 病灶前提：plain Ochiai 下套话交集赢 —— 否则这个测试测的不是 IDF
        let plain_c = ochiai(&cliche, input);
        let plain_m = ochiai(meaningful, input);
        assert!(
            plain_c > plain_m,
            "病灶前提不成立：plain 下蹭分者({plain_c:.4})必须压过实词者({plain_m:.4})"
        );

        let mut docs: Vec<&str> = pool.iter().map(|r| r.body.as_str()).collect();
        docs.push(input);
        let idf = idf_table(&docs);
        let w_c = ochiai_weighted(&cliche, input, &idf);
        let w_m = ochiai_weighted(meaningful, input, &idf);
        assert!(
            w_m > w_c,
            "IDF 必须翻转：实词交集({w_m:.4})要赢过套话交集({w_c:.4})"
        );
    }

    /* ============ 向量召回评估（第十六批）：语义盲区的量化证据 ============ */

    /// **评估结论的锚**（2026-11-15，Python 实测）：同义改写对在字面打分下
    /// 不可见 —— bigram 交集为零或近零，IDF 也救不了（IDF 只重新分配
    /// **已有交集**的区分度，无交集无从加权）。这是"要上向量召回"的
    /// 唯一合法证据：真实语料里同义改写被对账面板观察到漏召回时，
    /// 这里就是出发点。三条实测对（语料 = 经验池形态 11 条）：
    ///
    /// - 「周报里…进度百分比」vs「汇报中…完成度数据」: plain 0.0000
    /// - 「被打回时卡在：没写进度百分比」vs「打回原因：完成度数据缺失」: plain 0.0836 / idf 0.0272
    /// - 「发布前必须跑一遍冒烟测试」vs「上线之前得先做一轮冒烟验证」: plain 0.0870 / idf 0.0268
    ///
    /// 同时钉住排序后果：同义对的分数必须**低于真相关对** —— 缺口的表现
    /// 形式不是"分数错"，是"排不上号"。若将来引入向量/分词方案使本测试
    /// 失败，说明语义盲区已被补上，届时同步更新 README 评估小节。
    #[test]
    fn eval_synonymous_rewrites_stay_invisible_to_literal_scoring() {
        let pairs: [(&str, &str); 3] = [
            (
                "周报里必须写清进度百分比，不能只列做了什么",
                "汇报中应当注明完成度数据，别只罗列事项",
            ),
            ("被打回时卡在：没写进度百分比", "打回原因：完成度数据缺失"),
            ("发布前必须跑一遍冒烟测试", "上线之前得先做一轮冒烟验证"),
        ];
        let related = "写周报要有进度百分比";
        let unrelated = "会议纪要结构化条目格式";

        let mut docs: Vec<&str> = pairs.iter().flat_map(|(a, b)| [*a, *b]).collect();
        docs.push(related);
        docs.push(unrelated);
        let idf = idf_table(&docs);

        // 真相关对照（输入 vs 周报条，共享「周报/进度/百分比」实词）只算一次；
        // 每条同义对都必须输给它 —— 缺口的表现形式不是"分数错"，是"排不上号"。
        let rel_pair = ochiai_weighted(related, pairs[0].0, &idf);
        for (a, b) in pairs {
            let p = ochiai(a, b);
            let w = ochiai_weighted(a, b, &idf);
            assert!(
                w.max(p) < 0.1,
                "同义对({a:.8}|{b:.8})不该被字面打分视为强相关"
            );
            assert!(
                rel_pair > w,
                "真相关对({rel_pair:.4})必须压过同义对({w:.4})——否则'语义盲区'不成立"
            );
        }

        // 无关对照：IDF 不制造无中生有的相关
        let u = ochiai_weighted(unrelated, related, &idf);
        assert!(u < 0.05, "无关对照({u:.4})必须近零");
    }

    /// 打分核心性质：**同样的字面重叠，重叠词在语料中越常见，分数越低**。
    /// 这是 IDF 对"蹭分"惩罚的最小构造 —— 不依赖池子规模，恒真。
    #[test]
    fn same_literal_overlap_scores_lower_when_overlap_is_common_in_corpus() {
        let a = "补充风险提示";
        let b = "风险提示要具体";
        let flood: Vec<String> = ["甲", "乙", "丙", "丁", "戊", "己", "庚", "辛"]
            .iter()
            .map(|s| format!("风险提示{s}"))
            .collect();
        let scarce = ochiai_weighted(a, b, &idf_table(&[a, b]));
        let mut docs: Vec<&str> = flood.iter().map(String::as_str).collect();
        docs.push(a);
        docs.push(b);
        let flooded = ochiai_weighted(a, b, &idf_table(&docs));
        assert!(
            flooded < scarce,
            "重叠词被语料刷屏后分数必须下降：scarce={scarce:.4} flooded={flooded:.4}"
        );
    }

    /// 交集为空时 IDF 加权版仍是 0 —— "无交集 = 不相关"的契约不因加权而破。
    #[test]
    fn weighted_ochiai_is_zero_with_no_overlap() {
        let idf = idf_table(&["经验一", "经验二"]);
        assert_eq!(ochiai_weighted("经验一", "zzz 完全不沾边 qqq", &idf), 0.0);
        assert_eq!(ochiai_weighted("", "随便什么", &idf), 0.0);
    }

    /* ============ 混合召回（第十四批）：技能参加注入竞争 ============ */

    fn skill(id: &str, summary: &str) -> SkillCandidate {
        SkillCandidate {
            id: id.into(),
            summary: summary.into(),
            body: format!("【技能】{summary}（成员合并视图）"),
            salience: 0.5,
            created_at: NOW,
            kind: "skill",
        }
    }

    /// 与输入相关的技能要进排序结果，且与它的经验成员同场竞争。
    /// 技能 summary 与输入逐字相同时必须拿到正分 —— 否则“已上线技能”
    /// 会在召回账上永远记 0，像个从没被考虑的幽灵条目。
    #[test]
    fn exact_wording_skill_is_scored_not_logged_as_zero() {
        let body = "导出 PDF 前先检查中文字体嵌入，缺字时换字体后重新导出。";
        let rows = v(&[body]);
        let skills = vec![skill("s_pdf", body)];
        let picks = rank_mixed_scored(&rows, &skills, body, NOW);
        assert!(
            picks.iter().any(|p| matches!(p, Pick::Skill { .. })),
            "exact-wording skill should be a positive pick: {picks:?}"
        );
    }

    #[test]
    fn related_skill_joins_the_ranking() {
        let pool = v(&[
            "「做图表」这一轮：被打回时卡在：图表库版本不对。",
            "「写周报」这一轮：被打回时卡在：没写进度百分比。",
            "「查资料」这一轮：一次通过。",
            "「闲聊」这一轮：无坑。",
        ]);
        let skills = vec![skill("s1", "写周报要先看上周的周报结构")];
        let picks = rank_mixed_scored(&pool, &skills, "帮我写周报", NOW);
        assert!(
            picks
                .iter()
                .any(|p| matches!(p, Pick::Skill { idx, .. } if *idx == 0)),
            "相关技能必须出现在排序结果里：{picks:?}"
        );
        // 技能的 summary 与"写周报"经验同主题，分数应当同一量级：
        // 技能平局排前，但绝不该把毫不相关的经验挤到前面去。
        let first_is_skill_or_weekly = matches!(
            picks.first(),
            Some(Pick::Skill { idx: 0, .. }) | Some(Pick::Lesson { idx: 1, .. })
        );
        assert!(
            first_is_skill_or_weekly,
            "榜首应是技能或周报经验：{picks:?}"
        );
    }

    /// 不相关的技能绝不混进排序结果 —— 宁缺勿滥与经验同规。
    #[test]
    fn unrelated_skill_stays_out() {
        let pool = v(&["经验一", "经验二", "经验三", "经验四"]);
        let skills = vec![skill("s1", "写周报要列出进度百分比")];
        let picks = rank_mixed_scored(&pool, &skills, "zzz 完全不沾边 qqq", NOW);
        assert!(picks.is_empty(), "全不相关就该是空的：{picks:?}");
    }

    /// 同等相关度时技能排前：一条技能代表一簇打法，信息密度更高。
    #[test]
    fn tie_prefers_skill_over_lesson() {
        let pool = v(&[
            "甲：风险提示要具体",
            "乙：完全不相干的内容",
            "丙：也是不相干的内容",
            "丁：还是不相干",
        ]);
        // 技能 summary 与经验甲完全同文 → Ochiai 相同 → 平局
        let skills = vec![skill("s1", "甲：风险提示要具体")];
        let picks = rank_mixed_scored(&pool, &skills, "补充风险提示", NOW);
        assert!(
            matches!(picks.first(), Some(Pick::Skill { idx: 0, .. })),
            "平局技能应排前：{picks:?}"
        );
    }

    /* ============ 注入位选择（select_injections）============ */

    /// 技能入选 → 注入技能 body、同主题成员回避记 superseded、
    /// 空出的注入位由后续 ranked 经验补齐 —— 这是"技能替代碎语录"的核心行为。
    #[test]
    fn skill_injection_supersedes_its_members_and_backfills() {
        let weekly_bodies = [
            "写周报前先看上周的周报结构，别自己另起炉灶",
            "写周报要列出本周的进度百分比，别只写做了什么",
            "写周报的结论部分必须有数据来源，不能只有判断",
        ];
        let mut rows: Vec<LessonRow> = weekly_bodies
            .iter()
            .enumerate()
            .map(|(i, b)| LessonRow {
                id: format!("l{i}"),
                body: b.to_string(),
                created_at: NOW,
                salience: 0.5,
                hits: 2,
            })
            .collect();
        // 一条与技能不同主题的无关经验，保证池子有竞争且补位有货
        rows.push(LessonRow {
            id: "l_other".into(),
            body: "「做图表」这一轮：被打回时卡在：图表库版本不对。".into(),
            created_at: NOW,
            salience: 0.5,
            hits: 2,
        });
        let skills = vec![skill("s_weekly", weekly_bodies[0])];

        let (lessons, recalls) = select_injections(&rows, &skills, "帮我写一份周报", NOW);

        // 技能正文进了注入（成员合并视图），而不是三条碎语录
        assert!(
            lessons.iter().any(|b| b.contains("【技能】")),
            "技能 body 必须被注入：{lessons:?}"
        );
        assert!(
            !lessons.iter().any(|b| b.contains("进度百分比")),
            "成员不该再占注入位：{lessons:?}"
        );

        // 对账单：技能 injected(reason=skill)；成员 superseded；无关经验 fallback/落选
        let sk = recalls.iter().find(|r| r.lesson_id == "s_weekly").unwrap();
        assert!(sk.injected && sk.reason == "skill", "{sk:?}");
        for (i, b) in weekly_bodies.iter().enumerate() {
            let r = recalls
                .iter()
                .find(|r| r.lesson_id == format!("l{i}"))
                .unwrap();
            assert!(
                !r.injected && r.reason == "superseded",
                "成员 {b} 应记 superseded：{r:?}"
            );
        }
        let other = recalls.iter().find(|r| r.lesson_id == "l_other").unwrap();
        assert!(!other.injected, "无关经验不该被注入：{other:?}");
        assert_eq!(
            other.reason, "fallback",
            "与输入无关也没被技能覆盖：{other:?}"
        );
        let _ = &mut rows;
    }

    /// 技能分数低于自己的成员时，成员会先被选进注入位；技能入选后必须把
    /// 已占位的成员撤回，并让后面的候选补上，不能同主题各占一份。
    #[test]
    fn later_skill_removes_a_member_that_was_chosen_first() {
        let member = "导出 PDF 前先检查中文字体嵌入，缺字时换字体后重新导出。";
        let rows = vec![
            LessonRow {
                id: "l_pdf".into(),
                body: member.into(),
                created_at: NOW,
                salience: 0.5,
                hits: 2,
            },
            LessonRow {
                id: "l_other1".into(),
                body: "整理旅行照片时按日期建文件夹，先备份再移动。".into(),
                created_at: NOW,
                salience: 0.5,
                hits: 0,
            },
            LessonRow {
                id: "l_other2".into(),
                body: "写 SQL 前先确认时区和日期边界。".into(),
                created_at: NOW,
                salience: 0.5,
                hits: 0,
            },
            LessonRow {
                id: "l_other3".into(),
                body: "批量重命名文件前先 dry-run 预览。".into(),
                created_at: NOW,
                salience: 0.5,
                hits: 0,
            },
        ];
        let skills = vec![skill(
            "s_pdf",
            "导出 PDF 要检查中文字体嵌入和缺字，换字体再导出。",
        )];
        let input = "导出 PDF 前先检查中文字体嵌入，缺字时换字体后重新导出，并检查页脚。";

        let (lessons, recalls) = select_injections(&rows, &skills, input, NOW);

        let sk = recalls.iter().find(|r| r.lesson_id == "s_pdf").unwrap();
        assert!(sk.injected && sk.reason == "skill", "{sk:?}");
        let mem = recalls.iter().find(|r| r.lesson_id == "l_pdf").unwrap();
        assert!(
            !mem.injected && mem.reason == "superseded",
            "成员分数更高也不能和技能同轮占两个位：{mem:?}"
        );
        assert!(
            !lessons.iter().any(|b| b == member),
            "成员正文不该再出现在注入列表：{lessons:?}"
        );
    }

    /// 池子变大后“共享一个字”也能 >0，若不加相对下限，弱相关会占满注入位。
    #[test]
    fn weak_matches_do_not_fill_injection_slots() {
        let rows = v(&[
            "写周报前先看上周的周报结构，别自己另起炉灶",
            "写周报要列出本周的进度百分比，别只写做了什么",
            "周报格式要统一，标题用黑体",
            "KSP2 的仿真 API 在 KSP.Sim 命名空间",
            "清理缓存前先确认接收目录没有被改过",
        ]);
        let (lessons, recalls) = select_injections(&rows, &[], "写周报要列进度百分比", NOW);
        assert!(
            lessons.iter().all(|b| !b.contains("KSP2")),
            "弱相关经验不能占位：{lessons:?}"
        );
        let ksp = recalls
            .iter()
            .find(|r| r.lesson_id == "l3")
            .expect("落选也要留账");
        assert!(!ksp.injected, "{ksp:?}");
    }

    /// 同样写“回答必须附来源链接”，不能把天气经验算成搜索任务的相关。
    #[test]
    fn generic_requirement_words_do_not_create_relevance() {
        let weather = "查天气：先确定城市（用户常住地 → IP 定位 → 用户点名的城市），再走实时数据源；回答必须附来源链接。";
        assert!(
            input_coverage(
                weather,
                "用 web.search 查询 Rust 1.85 的正式发布日期，只回答日期和来源链接"
            ) < MIN_INPUT_COVERAGE,
            "套话不能让天气经验混进搜索任务"
        );
        assert!(
            input_coverage(weather, "查一下上海今天的天气") >= MIN_INPUT_COVERAGE,
            "真问天气时必须过线"
        );
    }

    /// 保底注入不送技能：小池与全不相关都是"没有竞争"的退路，技能是竞争的产物。
    /// 对账语义（第十六批升级）：候选**不注入**但**必须留账**（injected=false）
    /// —— 小池早退把候选整条静音、连落选账都没有，e2e-patterns 真踩过。
    #[test]
    fn fallback_never_carries_a_skill() {
        let rows = v(&["经验一", "经验二", "经验三"]);
        let skills = vec![skill("s1", "经验一")];
        let (lessons, recalls) = select_injections(&rows, &skills, "随便什么", NOW);
        assert!(lessons.is_empty(), "小池也不能拿无关经验凑数：{lessons:?}");
        let s1 = recalls.iter().find(|r| r.lesson_id == "s1");
        match s1 {
            None => {}
            Some(r) => assert!(!r.injected, "保底路径不得注入技能：{recalls:?}"),
        }

        let big = v(&["经验一", "经验二", "经验三", "经验四"]);
        let (lessons, recalls) = select_injections(&big, &skills, "zzz 不沾边 qqq", NOW);
        assert_eq!(lessons, vec!["经验二", "经验三", "经验四"]);
        assert!(recalls.iter().all(|r| r.lesson_id != "s1" || !r.injected));
    }

    /// 小池的**剩余注入位**要向候选开放：错误模式是高价值"别再犯"信号，
    /// 经验池还小（≤ INJECT_LIMIT）不该把它静音 —— e2e-patterns 的真实病灶：
    /// 第 3 轮开始时池子只有 2 条经验，强相关的模式连注入带对账全被早退吞掉。
    #[test]
    fn small_pool_leftover_slot_goes_to_a_relevant_pattern() {
        let rows = v(&[
            "「查资料」这一轮：一次通过。",
            "「部署」这一轮：灰度发布顺利。",
        ]);
        let mut pat = skill("p1", "周报里没写进度百分比");
        pat.kind = "pattern";
        pat.body = "【错误模式】周报常缺进度百分比，先看再写".into();

        // 输入与模式强相关、与两条经验零交集 → 只注入模式，不拿无关经验凑保底
        let (lessons, recalls) = select_injections(
            &rows,
            vec![pat.clone()].as_slice(),
            "写周报注意进度百分比",
            NOW,
        );
        assert_eq!(lessons.len(), 1, "只剩模式：{lessons:?}");
        assert!(
            lessons[0].contains("【错误模式】"),
            "模式要占位：{lessons:?}"
        );
        let r = recalls.iter().find(|r| r.lesson_id == "p1").unwrap();
        assert!(r.injected && r.reason == "pattern", "{r:?}");

        // 无关候选不占位，但留落选账
        let mut stranger = skill("p2", "图表库版本检查");
        stranger.kind = "pattern";
        let (lessons2, recalls2) = select_injections(
            &rows,
            vec![stranger].as_slice(),
            "写周报注意进度百分比",
            NOW,
        );
        assert!(lessons2.is_empty(), "无关内容不得挤进注入位：{lessons2:?}");
        let r2 = recalls2.iter().find(|r| r.lesson_id == "p2").unwrap();
        assert!(!r2.injected, "落选要留账：{recalls2:?}");
    }
}
