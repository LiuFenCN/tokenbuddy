//! L2 技能层 · 最小版：把反复命中的同主题经验聚成「技能」。
//!
//! L1 池子一长就会出现另一种浪费：五条经验其实在说同一类做法
//! （「写周报要看上周结构」「周报要有进度百分比」「周报结论要带来源」…），
//! 它们各自参加召回竞争、各自占注入位，模型读到的是五条碎语录而不是一条打法。
//!
//! 这一层做的事：
//! 1. **聚类**：对经验池跑贪心聚类 —— 每条经验与已有簇的**簇首**算 Ochiai
//!    （复用 L1 的字面相似度，不引分词器、不引向量），够近就并入，不够就近开新簇。
//!    与簇首比而不是与全体成员比：O(n) 且簇内不会主题漂移到失控；漂移了说明
//!    阈值不对，改阈值而不是加算法。
//! 2. **沉淀门槛**：≥ 3 条成员 **且** 合计命中 ≥ 5 次。前者保证"同一类做法"
//!    不是巧合，后者保证它真的被反复用过 —— 两条冷门经验长得像就合并，
//!    沉淀出来的只会是噪音。
//! 3. **沉淀产物**：一条 `kind='skill'` 的 memories 行 + 一条 `memory.saved`
//!    事件（面板紫卡自然显示）。**判重**：同标题（= 同簇首）的技能不再沉淀。
//!
//! 边界（诚实）：技能目前**不参与 L1 注入**（召回只吃 `kind='lesson'`），
//! 它是"更高一层的视图 + 面板可见的沉淀"——什么时候让技能替代成员进 prompt、
//! 成员是否归档，等真实使用给出证据再决定。SkillRef 的版本化（draft/live）也没做。

use crate::core::lessons::bigrams;
use crate::core::team::TOOL_CATALOG;
use crate::store::LessonRow;

/// 两条经验算「同一主题」的门槛：**共享 bigram ≥ 2 个**（绝对计数）。
///
/// 为什么不用 Ochiai 率：拿真实中文短句实测过（单测锚定这两组数）——
/// 同主题不同措辞的对只有 0.10–0.20，主题无关的对也有 0.05 上下，
/// sqrt 长度惩罚把区分度压到同量级；而**共享计数**是同主题 2–4、无关 0–1，
/// 中间隔着整条缝。
///
/// 误聚风险（两条长句偶然共享两个常用 bigram）由**沉淀门槛**兜底：
/// 凑不齐 3 条成员、合计命中不足 5 次，就永远不会变成技能 —— 聚类可以宽，
/// 沉淀必须严。
pub const MIN_SHARED_BIGRAMS: usize = 2;

/// 沉淀门槛：簇成员至少 3 条。
pub const MIN_MEMBERS: usize = 3;

/// 沉淀门槛：簇合计命中至少 5 次。
pub const MIN_COMBINED_HITS: i64 = 5;

/// 技能正文最多抄多少条成员 —— 技能是给人扫一眼的打法，不是成员的全文备份。
const MAX_MEMBERS_IN_BODY: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub struct SkillCluster {
    /// 旧 → 新，`members[0]` 是簇首（最老的那条）。
    pub members: Vec<LessonRow>,
}

impl SkillCluster {
    pub fn combined_hits(&self) -> i64 {
        self.members.iter().map(|m| m.hits).sum()
    }
}

/// 贪心聚类：按（旧 → 新）顺序扫池子，与簇首共享 bigram 够多就并入，否则开新簇；
/// 最后只留下够大的簇。入参约定与 `recent_lesson_rows` 一致（旧 → 新）。
pub fn cluster_lessons(rows: &[LessonRow]) -> Vec<SkillCluster> {
    let mut clusters: Vec<SkillCluster> = Vec::new();
    for r in rows {
        match clusters
            .iter_mut()
            .find(|c| shared_theme(&c.members[0].body, &r.body))
        {
            Some(c) => c.members.push(r.clone()),
            None => clusters.push(SkillCluster {
                members: vec![r.clone()],
            }),
        }
    }
    clusters
        .into_iter()
        .filter(|c| c.members.len() >= MIN_MEMBERS)
        .collect()
}

/// 两条经验是否同一主题：共享 bigram 计数达标即算（判据的论证见常量注释）。
fn shared_theme(a: &str, b: &str) -> bool {
    covers_theme(a, b)
}

/// [`shared_theme`] 的公开版：召回侧的「成员回避」用同一把尺子 ——
/// 技能入选时，与本技能同主题的经验让位，不引入第二套阈值。
pub fn covers_theme(a: &str, b: &str) -> bool {
    bigrams(a).intersection(&bigrams(b)).count() >= MIN_SHARED_BIGRAMS
}

/// 这个簇够不够格沉淀成技能。
///
/// 两个门槛都要过：
/// - **量**：≥ 3 条成员且合计命中 ≥ 5 次 —— 冷门巧合不沉淀；
/// - **质**：簇内**没有**几乎全文雷同的成员对（Dice ≥ 0.8）。有 → 这不是
///   "同一类做法的不同侧面"，是**同模板刷出来的拷贝堆**，沉淀它等于把垃圾
///   抬进 L2。这类拷贝判重（LCP+Dice AND）故意不并 —— 开头差个身份标记、
///   其余 95% 雷同的情形，L1 宁可多存也不误并（见 `normalize_lesson` 的取舍）；
///   但 L2 不收：技能要的是信息增量，不是三份复印件。真同主题不同侧面的
///   经验对 pairwise Dice 只有 0.1 上下（单测锚定），离 0.8 有整条街。
pub fn should_promote(cluster: &SkillCluster) -> bool {
    cluster.members.len() >= MIN_MEMBERS
        && cluster.combined_hits() >= MIN_COMBINED_HITS
        && !is_copy_pile(&cluster.members)
        // 三句「走 fs.read 拿到结果」凑够条数也不算打法：至少要有一条
        // 不是纯工具流水账，才说明这里有可复用的判断。
        && cluster
            .members
            .iter()
            .any(|m| !is_tool_tautology(&m.body))
}

/// 一条经验里是否真有“踩过坑”的信息，而不只是工具调用流水账。
pub(crate) fn has_pitfall_or_failure(body: &str) -> bool {
    body.contains("被打回")
        || body.contains("失败过")
        || body.contains("卡在")
        || body.contains("未提供")
        || body.contains("未找到")
}

/// 「走 fs.read 拿到结果。」这类纯工具流水账：没有具体做法，也没有坑。
pub(crate) fn is_tool_tautology(body: &str) -> bool {
    let t = body.trim();
    t.contains("拿到结果") && !has_pitfall_or_failure(t)
}

/// 正文里有没有“做法”信号（先后顺序、硬约束、操作动词），
/// 而不是一句结论或天气结果。没有信号的经验升成技能也执行不了。
pub(crate) fn has_recipe_signal(body: &str) -> bool {
    ["先", "再", "必须", "不要", "别", "按", "步骤", "用 ", "走 "]
        .iter()
        .any(|m| body.contains(m))
}

/// 单条经验自己就够格沉淀成技能吗？
///
/// 天气这种活会反复问：经验正文每次都是同一句「走 weather.today 拿到结果」，
/// 去重后池里只剩一条 —— 永远凑不出 3 条成员，按簇沉淀的规则就永远长不成技能。
/// 所以补一条单人通道：**同一条经验被命中 ≥ 3 次，且正文写的是可复用的做法
/// （提到走过的工具或失败过的工具）**，就把它抬成一条技能草稿。
///
/// 只出草稿、不自动上线：草稿不参与召回，等人在面板上看过再点「上线」。
pub fn promote_single_lesson(row: &LessonRow) -> Option<(String, String, String)> {
    if row.hits < 3 {
        return None;
    }
    let body = row.body.trim();
    // 单纯“走 X 拿到结果”没有可复用价值；至少要是“怎么做/哪里卡”。
    if is_tool_tautology(body) || !has_recipe_signal(body) {
        return None;
    }
    let head: String = body.chars().take(24).collect();
    let title = format!("常用做法：{head}");
    Some((title, body.to_string(), body.to_string()))
}

/// 簇内是否存在几乎全文雷同的成员对（bigram Dice ≥ 0.8）。
/// L3 错误模式聚类（patterns.rs）复用同一把尺子 —— 打回 reason 与经验
/// 一样会被模板刷出拷贝堆，判据不养两套。
pub(crate) fn is_copy_pile_bodies(bodies: &[&str]) -> bool {
    let bg: Vec<_> = bodies.iter().map(|b| bigrams(b)).collect();
    for i in 0..bg.len() {
        for j in (i + 1)..bg.len() {
            let inter = bg[i].intersection(&bg[j]).count() as f64;
            let dice = 2.0 * inter / (bg[i].len() + bg[j].len()) as f64;
            if dice >= 0.8 {
                return true;
            }
        }
    }
    false
}

fn is_copy_pile(members: &[LessonRow]) -> bool {
    let bodies: Vec<&str> = members.iter().map(|m| m.body.as_str()).collect();
    is_copy_pile_bodies(&bodies)
}

/// 渲染沉淀物：`(title, body, summary)`。
///
/// title 决定判重 —— 必须由簇内容决定而不是时间戳：同一簇再被扫到时
/// title 不变，第二次沉淀会被 store 层拦下。
/// summary 按 schema 语义存"注入用压缩版"：虽然技能现在不注入，字段先填上
/// 有意义的内容（簇首正文），等注入侧放开时不欠账。
///
/// 正文按 Skill 的通用结构写，而不是把成员经验原样倒进去：
/// `name / description` 说明“什么时候用”，`适用场景 / 做法 / 验证 / 边界`
/// 让人和模型都能按同一份骨架执行。标题只取簇首前 24 字，**不再带成员条数**——
/// 条数会随每次沉淀变化，带进标题会让同一主题每次都长出一条“新技能”。
pub fn render(cluster: &SkillCluster) -> (String, String, String) {
    let first = &cluster.members[0].body;
    let head: String = first.chars().take(24).collect();
    let title = head.trim().to_string();

    let mut body = String::new();
    body.push_str("---\n");
    body.push_str(&format!("name: \"{}\"\n", yaml_escape(&title)));
    body.push_str(&format!(
        "description: \"{}\"\n",
        yaml_escape(&format!(
            "遇到「{}」这类任务时使用；由 {} 条同主题经验合并，累计命中 {} 次。",
            title,
            cluster.members.len(),
            cluster.combined_hits()
        ))
    ));
    body.push_str("---\n\n");
    body.push_str(&format!("# {}\n\n", title));
    body.push_str("## 适用场景\n\n");
    body.push_str(&format!("- 用户提出与「{}」同类的问题时。\n", title));
    body.push_str("- 先确认对象、范围和时效要求，再按下面的步骤做。\n\n");
    body.push_str("## 做法\n\n");
    for (i, m) in cluster.members.iter().take(MAX_MEMBERS_IN_BODY).enumerate() {
        body.push_str(&format!("{}. {}\n", i + 1, m.body.trim()));
    }
    let extra = cluster.members.len().saturating_sub(MAX_MEMBERS_IN_BODY);
    if extra > 0 {
        body.push_str(&format!("- 另有 {extra} 条同主题经验，见经验池。\n"));
    }

    // 关联：把"这一步要用哪个工具、要用哪条环境事实"写成显式引用。
    // 星图会把 [[tool:...]] 当最高权重的边，详情里直接内联工具文档；
    // 不写的话，技能和工具只能靠字面共现弱连，用户点开看不到做法。
    let mut related: Vec<&crate::core::team::ToolInfo> = Vec::new();
    for m in &cluster.members {
        for t in TOOL_CATALOG {
            if related.iter().any(|x| x.name == t.name) {
                continue;
            }
            let hit_name = m.body.contains(t.name);
            let hit_alias = t
                .aliases
                .iter()
                .any(|a| a.chars().count() >= 2 && m.body.contains(a));
            if hit_name || hit_alias {
                related.push(t);
            }
        }
    }
    let needs_location = cluster.members.iter().any(|m| {
        ["天气", "位置", "定位", "城市", "地点", "时区", "本地"]
            .iter()
            .any(|k| m.body.contains(k))
    });
    if !related.is_empty() || needs_location {
        body.push_str("\n## 关联\n\n");
        if needs_location {
            body.push_str(
                "- 我的位置：[[用户位置]]（常住地来自 IP 定位，不是 GPS；本人说法优先）\n",
            );
        }
        for t in related {
            body.push_str(&format!("- 工具：[[tool:{}]]（{}）\n", t.name, t.label));
        }
    }

    body.push_str("\n## 验证\n\n");
    body.push_str("- 回答前复核：对象是否对上、数据是否有时效、来源是否可点开。\n");
    body.push_str("- 交付后回看这一轮有没有被打回；被打回的原因写回经验池。\n\n");
    body.push_str("## 边界\n\n");
    body.push_str("- 这只是这一类任务的做法，不要套到不相干的问题上。\n");
    body.push_str("- 数据类结论必须带来源，不凭记忆猜。\n");

    (title, body, first.clone())
}

fn yaml_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', " ")
        .replace('\r', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, body: &str, hits: i64) -> LessonRow {
        LessonRow {
            id: id.into(),
            body: body.into(),
            created_at: 1000,
            salience: 0.5,
            hits,
        }
    }

    // 三条真同源的经验：写周报这件事的不同侧面。
    const WEEKLY: [&str; 3] = [
        "写周报前先看上周的周报结构，别自己另起炉灶",
        "写周报要列出本周的进度百分比，别只写做了什么",
        "写周报的结论部分必须有数据来源，不能只有判断",
    ];

    #[test]
    fn same_theme_lessons_reach_the_link_threshold() {
        // 阈值上下界都锚：真同源的三条必须两两过线（否则聚类整层是摆设），
        // 风马牛不相及的对必须不过线（否则池子里全是假簇）。
        // 这两组数是拿真实句子实测出来的，不是拍的 —— 阈值漂移立刻现形。
        for a in WEEKLY {
            for b in WEEKLY {
                if a == b {
                    continue;
                }
                assert!(
                    shared_theme(a, b),
                    "同主题经验「{a}」↔「{b}」没聚上（共享 bigram 不足）"
                );
            }
        }
        let strangers = [
            "给中文 Windows 写 bat 必须全程 ASCII，否则双击报错",
            "KSP2 的仿真 API 在 KSP.Sim 命名空间，Mono 运行时可反编译",
            "清理缓存前必须先确认接收文件目录没有被用户改成仓库",
            "朗读长文本要按行切段排队，一次喂会中途卡死",
        ];
        for s in strangers {
            for w in WEEKLY {
                assert!(!shared_theme(s, w), "无关经验「{s}」↔「{w}」不该聚上");
            }
        }
    }

    #[test]
    fn three_same_theme_lessons_form_one_cluster() {
        let pool = vec![
            row("a", WEEKLY[0], 2),
            row("x", "给中文 Windows 写 bat 必须全程 ASCII，否则双击报错", 1),
            row("b", WEEKLY[1], 2),
            row(
                "y",
                "KSP2 的仿真 API 在 KSP.Sim 命名空间，Mono 运行时可反编译",
                1,
            ),
            row("c", WEEKLY[2], 2),
        ];
        let clusters = cluster_lessons(&pool);
        assert_eq!(clusters.len(), 1, "只该聚出周报一簇：{clusters:?}");
        assert_eq!(
            clusters[0]
                .members
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
        assert_eq!(clusters[0].combined_hits(), 6);
    }

    #[test]
    fn two_same_theme_lessons_do_not_promote() {
        let pool = vec![row("a", WEEKLY[0], 9), row("b", WEEKLY[1], 9)];
        assert!(
            cluster_lessons(&pool).is_empty(),
            "两条不够格：纯属巧合的余地太大"
        );
    }

    #[test]
    fn promotion_needs_hits_not_just_similarity() {
        let mut pool = vec![
            row("a", WEEKLY[0], 0),
            row("b", WEEKLY[1], 0),
            row("c", WEEKLY[2], 0),
        ];
        let clusters = cluster_lessons(&pool);
        assert_eq!(clusters.len(), 1);
        assert!(
            !should_promote(&clusters[0]),
            "长得像但没人用过：不沉淀 —— 否则冷门巧合会刷出一堆假技能"
        );
        pool[0].hits = 5;
        let clusters = cluster_lessons(&pool);
        assert!(should_promote(&clusters[0]));
    }

    #[test]
    fn a_copy_pile_never_promotes_even_with_enough_hits() {
        // e2e 真实抓到的形态：fakellm 的产出是同一模板，三条"经验"只有
        // 开头一句不同（轮次输入不同），正文 95% 雷同 —— pairwise Dice ≈ 0.85。
        // 判重按设计不并它们（开头 40% 不同），但 L2 决不能把三份复印件当成技能。
        let template = "这一轮：最后被采纳的是：工作区没有可读材料，结论只能基于任务本身；结论已写入工作区文件 out.md：谨慎乐观（本轮主题见上）。";
        let copies = [
            format!("「第一轮：整理一份行业简报」{template}"),
            format!("「第二轮：换个角度再补一段风险提示」{template}"),
            format!("「另一个会话：完全不相干的清单」{template}"),
        ];
        let mut pool: Vec<LessonRow> = copies
            .iter()
            .enumerate()
            .map(|(i, b)| row(&format!("c{i}"), b, 2))
            .collect();
        // 合计 hits=6 过量的门槛 —— 只剩质的门槛在拦
        let clusters = cluster_lessons(&pool);
        assert_eq!(clusters.len(), 1, "拷贝堆照样聚成一簇（共享 bigram 很多）");
        assert!(
            !should_promote(&clusters[0]),
            "拷贝堆必须被质的门槛拦下：{}",
            clusters[0].members[0].body
        );
        // 对照组：真同主题不同侧面的三条，pairwise Dice 必须远低于 0.8
        let good = vec![
            row("g0", WEEKLY[0], 2),
            row("g1", WEEKLY[1], 2),
            row("g2", WEEKLY[2], 2),
        ];
        let clusters = cluster_lessons(&good);
        assert!(should_promote(&clusters[0]), "真技能被误杀");
        let _ = &mut pool;
    }

    #[test]
    fn render_carries_members_and_is_stable_for_dedup() {
        let pool = vec![
            row("a", WEEKLY[0], 2),
            row("b", WEEKLY[1], 2),
            row("c", WEEKLY[2], 2),
        ];
        let (title, body, summary) = render(&cluster_lessons(&pool)[0]);
        // 标题是稳定的主题名，不含条数 —— 否则每次沉淀都会长出一条“新技能”
        assert!(
            title.starts_with(WEEKLY[0].chars().next().unwrap()),
            "{title}"
        );
        assert!(!title.contains("条同主题经验"), "{title}");
        assert!(
            body.starts_with("---\nname:"),
            "技能要有 frontmatter：{body}"
        );
        for section in ["## 适用场景", "## 做法", "## 验证", "## 边界"] {
            assert!(body.contains(section), "缺 {section}：{body}");
        }
        for m in WEEKLY {
            assert!(body.contains(m), "成员正文必须在技能里：{body}");
        }
        assert_eq!(summary, WEEKLY[0], "summary 先填簇首正文，不欠注入侧的账");
        // 同一池子再渲染一次，title 一致 —— store 判重靠它
        let (title2, _, _) = render(&cluster_lessons(&pool)[0]);
        assert_eq!(title, title2);
    }

    #[test]
    fn one_repeated_tool_path_does_not_become_a_skill() {
        // 纯工具流水账，重复再多也不升：它没有“什么时候用/怎么做”的判断
        let tautology = row("w", "走 weather.today 拿到结果。", 9);
        assert!(promote_single_lesson(&tautology).is_none());

        // 同一件事写成可复用做法，才升草稿
        let weather = row(
            "w2",
            "查天气：先确定城市，再走实时数据源；回答必须附来源链接。",
            3,
        );
        let (title, body, summary) = promote_single_lesson(&weather).expect("该升成草稿");
        assert!(title.starts_with("常用做法："), "{title}");
        assert_eq!(body, weather.body);
        assert_eq!(summary, body);
        // 没被反复用过、或正文不是"怎么做"，都不升
        assert!(promote_single_lesson(&row("w3", "查天气：先确定城市。", 2)).is_none());
        assert!(promote_single_lesson(&row("q", "今天上海 27℃ 多云。", 9)).is_none());
    }
}
