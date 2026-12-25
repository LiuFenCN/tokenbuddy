//! L3 反思层 · 另一半：把反复出现的同型打回聚成「错误模式」。
//!
//! 经验（L1）回答"怎么做成了"，技能（L2）回答"这类活的一般打法"，
//! 但它们都不回答"**为什么总在同一个地方被打回**"。单次打回可能是噪音
//! （软校验擦线），可同一类打回出现三次 —— 那就是系统性盲区，值得一条
//! 独立记忆告诉执行器"这类活有个已知的坑，先看再写"。
//!
//! 这层做的事：
//! 1. **数据源**：事件流里全部 `task.rejected` 的**问题文本**（跨 run 读取）。
//!    提取与 `compose_lesson` 同构：`issues` 的 message/suggestion 优先，
//!    空才退 `reason` —— reason 是模板文案（「验收得分 X 低于通过线 Y」），
//!    纯模板聚出来只会是拷贝堆，语义在 reviewer 的人话诊断里。
//! 2. **聚类**：与簇首 `covers_theme`（共享 bigram ≥ 2）就并入，否则开新簇
//!    —— 与 L2 用**同一把尺子**，不养第二套阈值。
//! 3. **沉淀门槛**：≥ 3 条成员 且 非拷贝堆（Dice ≥ 0.8 的模板堆不沉淀，
//!    复用 L2 的 `is_copy_pile_bodies` —— 经验层踩过的拷贝堆坑不重踩）。
//! 4. **沉淀产物**：一条 `kind='pattern'` 的 memories 行 + `memory.saved`
//!    事件（面板紫卡自然显示）。**判重按 title**：title 由簇首决定、
//!    **不带成员计数** —— 打回会持续发生、簇会长大，title 里带计数的话
//!    每长大一次就重复沉淀一条（与技能不同：经验的判重拦着簇成员不变，
//!    打回没有这道闸）。
//!
//! 注入语义（为什么它跟技能走同一条召回管线）：错误模式的打分对象是
//! **本轮输入 vs 簇首打回文案** —— 用户又来做周报，而历史上做周报常因
//! "没写进度百分比"被打回，这条就该进 prompt。与经验同场竞争、同吃
//! salience 涨跌（注入了它这轮还是砸了 → 它也没用，该跌）。

use crate::store::SkillRow;

/// 沉淀门槛：同型打回至少 3 次。
///
/// 打回是稀缺高价值信号，门槛比经验的"≥3 成员且合计 hits≥5"低：
/// 它不需要命中史佐证 —— 被打回本身就是代价已经付过的证据。
pub const MIN_REJECTIONS: usize = 3;

/// 渲染时最多抄多少条打回原文 —— 错误模式是"避坑清单"，不是打回记录的备份。
const MAX_MEMBERS_IN_BODY: usize = 8;

/// 贪心聚类：按（旧 → 新）顺序扫打回记录，与已有簇的**簇首**够近就并入，
/// 否则开新簇；只留下够大的簇。与 [`crate::core::skills::cluster_lessons`]
/// 同构 —— 判据都是 `covers_theme`，只有门槛不同。
pub fn cluster_rejections(reasons: &[String]) -> Vec<Vec<String>> {
    let mut clusters: Vec<Vec<String>> = Vec::new();
    for r in reasons {
        match clusters
            .iter_mut()
            .find(|c| crate::core::skills::covers_theme(&c[0], r))
        {
            Some(c) => c.push(r.clone()),
            None => clusters.push(vec![r.clone()]),
        }
    }
    clusters
        .into_iter()
        .filter(|c| c.len() >= MIN_REJECTIONS)
        .collect()
}

/// 这个簇够不够格沉淀成错误模式：量（≥3 条）+ 质（非拷贝堆）。
pub fn should_promote(cluster: &[String]) -> bool {
    cluster.len() >= MIN_REJECTIONS
        && !crate::core::skills::is_copy_pile_bodies(
            &cluster.iter().map(String::as_str).collect::<Vec<_>>(),
        )
}

/// 渲染沉淀物：`(title, body, summary)`。
///
/// title 决定判重 —— **只由簇首决定、不带成员计数**：同型打回会持续发生，
/// 簇长大了 title 也不能变，否则每次都是一条"新"错误模式（真踩过的坑：
/// 技能侧的 title 带了条数，靠经验判重拦着才没炸 —— 打回没有那道闸）。
/// summary 存簇首原文：召回侧拿它打分（与技能同公式）。
pub fn render(cluster: &[String]) -> (String, String, String) {
    let first = &cluster[0];
    let head: String = first.chars().take(18).collect();
    let title = format!("{head}…（同类打回）");

    let mut body = format!(
        "【错误模式】以下 {} 次打回是同一类问题，合并沉淀，做相关任务前先看：\n",
        cluster.len()
    );
    for (i, m) in cluster.iter().take(MAX_MEMBERS_IN_BODY).enumerate() {
        body.push_str(&format!("{}. {}\n", i + 1, m));
    }
    let extra = cluster.len().saturating_sub(MAX_MEMBERS_IN_BODY);
    if extra > 0 {
        body.push_str(&format!("（另有 {extra} 次同类打回，见事件流）\n"));
    }

    (title, body, first.clone())
}

/// 聚类结果的沉淀视图（给编排器/测试构造 [`SkillRow`] 同款存储行）。
/// 错误模式与技能共用 `SkillRow` 结构 —— 存储不养第三种行形状。
pub fn to_row(id: &str, title: &str, body: &str, summary: &str, at: i64) -> SkillRow {
    SkillRow {
        id: id.to_string(),
        title: title.to_string(),
        body: body.to_string(),
        summary: summary.to_string(),
        created_at: at,
        hits: 0,
        salience: 0.5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 三条真同型的打回：周报进度这个坑的三次重复。
    const WEEKLY: [&str; 3] = [
        "周报被打回：没写进度百分比",
        "周报又被打回：缺少进度百分比",
        "这周的周报被打回：进度百分比没写",
    ];

    #[test]
    fn same_type_rejections_cluster_and_promote() {
        let rs: Vec<String> = WEEKLY.iter().map(|s| s.to_string()).collect();
        let clusters = cluster_rejections(&rs);
        assert_eq!(clusters.len(), 1, "三条同型打回聚成一簇：{clusters:?}");
        assert!(should_promote(&clusters[0]));
        let (title, body, summary) = render(&clusters[0]);
        assert!(title.contains("同类打回"), "{title}");
        assert!(body.contains("【错误模式】"), "{body}");
        for m in WEEKLY {
            assert!(body.contains(m), "打回原文必须在正文里：{body}");
        }
        assert_eq!(summary, WEEKLY[0], "summary 先填簇首原文");
        // 簇长大（第 4 次打回）后 title 不变 —— 判重靠它
        let bigger: Vec<String> = rs
            .iter()
            .cloned()
            .chain(std::iter::once("周报还是没写进度百分比".to_string()))
            .collect();
        let clusters2 = cluster_rejections(&bigger);
        let (title2, _, _) = render(&clusters2[0]);
        assert_eq!(title, title2, "title 不得随簇大小变化，否则重复沉淀");
    }

    #[test]
    fn two_rejections_never_promote() {
        let rs: Vec<String> = WEEKLY[..2].iter().map(|s| s.to_string()).collect();
        let clusters = cluster_rejections(&rs);
        assert!(
            clusters.is_empty(),
            "两次打回还够不上系统性门槛：{clusters:?}"
        );
    }

    #[test]
    fn unrelated_rejections_stay_apart() {
        let strangers = [
            "图表库版本不对，换个版本重试",
            "审批单没带任务号，流程卡死",
            "工作区文件路径越界，被沙箱拒绝",
        ];
        let rs: Vec<String> = strangers.iter().map(|s| s.to_string()).collect();
        let clusters = cluster_rejections(&rs);
        assert!(
            clusters.is_empty(),
            "风马牛不相及的打回不该聚上：{clusters:?}"
        );
    }

    #[test]
    fn a_template_copy_pile_never_promotes() {
        // 与经验层同源的坑：fake reviewer 按模板出 reason，三条只差开头一句。
        let template = "结论不够严谨，建议补充数据来源后重新提交。";
        let copies = [
            format!("任务甲：{template}"),
            format!("任务乙：{template}"),
            format!("任务丙：{template}"),
        ];
        let rs: Vec<String> = copies.to_vec();
        let clusters = cluster_rejections(&rs);
        assert_eq!(clusters.len(), 1, "拷贝堆照样聚成一簇");
        assert!(
            !should_promote(&clusters[0]),
            "模板拷贝堆必须被质的门槛拦下：{}",
            clusters[0][0]
        );
    }

    /// **第十八批评估锚定**：真实形态的「同主题换说法」打回，字面聚类**救不动**。
    ///
    /// LLM 每次打回都换措辞（「没写/缺少/没体现/漏了/看不到/缺一个」全是不同的字），
    /// Python 实测 21 对真同主题对里 11 对共享 bigram = 0、混合判据（bigram≥2 或
    /// 共享去停用词单字≥3）也只救回 3 对 —— 没有可用的切分面（无关对 0/60 误聚
    /// 是因为信号本来就趋零）。上面的 `same_type_rejections_cluster_and_promote`
    /// 之所以聚得上，是测试文案共享了「周报」「进度」「百分比」—— 人造相关。
    /// **结论：这是语义层问题，不是阈值调参问题**；升级路径与召回同义改写同根源
    /// （见 README「向量召回评估」节，等真实语料证据）。将来上语义聚类时本测试
    /// 会失败 —— 那是有意设计的提醒，届时同步更新 README 本节。
    #[test]
    fn varied_wording_rejections_stay_invisible_to_literal_clustering() {
        let varied = [
            "成稿里没写进度百分比",
            "交付物缺少完成度数据",
            "这一版没体现百分比",
            "进度数据漏了，补上再交",
            "报告里看不到做到哪一步了",
            "缺一个完成比例的说明",
        ];
        let rs: Vec<String> = varied.iter().map(|s| s.to_string()).collect();
        let clusters = cluster_rejections(&rs);
        assert!(
            clusters.is_empty(),
            "真换说法的 6 条同主题打回聚不成簇（字面无信号）：{clusters:?}"
        );
        // 安全边界仍在：换说法救不回召回，但也绝不误聚
        let strangers = [
            "文件路径要用正斜杠",
            "代码要先编译再提交",
            "图片导出用 BC7 压缩",
        ];
        let rs2: Vec<String> = strangers.iter().map(|s| s.to_string()).collect();
        assert!(cluster_rejections(&rs2).is_empty());
    }

    #[test]
    fn to_row_uses_skill_row_shape() {
        let rs: Vec<String> = WEEKLY.iter().map(|s| s.to_string()).collect();
        let (title, body, summary) = render(&cluster_rejections(&rs)[0]);
        let row = to_row("p1", &title, &body, &summary, 1234);
        assert_eq!(row.id, "p1");
        assert_eq!(row.salience, 0.5, "默认置信度与经验/技能一致");
        assert_eq!(row.hits, 0);
    }
}
