//! L3 反思层 · 最小版：池子治理 —— 休眠经验出池。
//!
//! L1 的活跃池有硬上限（32 条），超出按新旧 FIFO 归档。但"最旧的"不等于
//! "该走的"：一条高频复用的老经验，判重命中会不停刷新它的时间戳，FIFO 摸
//! 不到它；反过来，一条**从没被用过也不新**的经验才是池子真正的赘肉 ——
//! 它没证明过有用，却每次都被判重扫描、被聚类扫描、被召回排序扫一遍。
//!
//! 反思做的事（每轮沉淀经验后跑一次）：
//! - **休眠归档**：`hits == 0` 且 `created_at` 已是 30 天前 → 归档出池。
//!   双条件的含义：30 天里它既没被注入过（hits 是注入才记的账），
//!   也没被任何一轮的相似输入判重命中过（命中会刷新 created_at）——
//!   两种"有用"都没发生过，留着只是占扫描预算。
//!
//! 边界（诚实）：反思是**静默治理** —— 归档不发事件（不加 EventBody 变体，
//! 波及 reducer/前端），可观测面是 `/api/lessons` 里条目消失 + tracing 日志。
//! 「对打回原因做错误模式聚类」是 L3 的另一半，等真实打回语料攒够了再做。

use crate::store::LessonRow;

/// 休眠判定：30 天没被判重刷新、也从未被注入。
pub const DORMANT_DAYS: i64 = 30;

/// 找出该归档的休眠经验 id。
///
/// 入参约定与 `recent_lesson_rows` 一致（旧 → 新，只含 active）。
/// 技能不参与休眠：技能是沉淀产物，生命周期跟成员簇走，这里不动它。
pub fn dormant_lesson_ids(rows: &[LessonRow], now_ms: i64) -> Vec<String> {
    let cutoff = now_ms - DORMANT_DAYS * 24 * 3600 * 1000;
    rows.iter()
        .filter(|r| r.hits == 0 && r.created_at < cutoff)
        .map(|r| r.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_760_000_000_000;
    const DAY_MS: i64 = 24 * 3600 * 1000;

    fn row(id: &str, created_at: i64, hits: i64) -> LessonRow {
        LessonRow {
            id: id.into(),
            body: format!("经验{id}"),
            created_at,
            salience: 0.5,
            hits,
        }
    }

    #[test]
    fn old_and_unused_lessons_go_dormant() {
        let rows = vec![
            row("old_idle", NOW - 40 * DAY_MS, 0), // 40 天没动静 → 归档
            row("fresh", NOW - 3 * DAY_MS, 0),     // 新的 → 留
            row("old_used", NOW - 40 * DAY_MS, 3), // 老但被用过 → 留
            row("refreshed", NOW - 2 * DAY_MS, 0), // 老经验但判重刷新过 → 留
            row("boundary", NOW - 30 * DAY_MS, 0), // 恰好 30 天 → 还不算休眠
        ];
        let ids = dormant_lesson_ids(&rows, NOW);
        assert_eq!(ids, vec!["old_idle"], "{ids:?}");
    }

    #[test]
    fn empty_pool_is_a_no_op() {
        assert!(dormant_lesson_ids(&[], NOW).is_empty());
    }
}
