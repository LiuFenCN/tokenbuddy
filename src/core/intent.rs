//! 意图级验收：这一轮到底有没有解决用户那句话。
//!
//! 任务级验收（硬校验 + 软评分）回答的是"这一步交的东西对不对"；
//! 它回答不了"整轮跑完后，用户最初那句话被满足了吗"。最伤信任的失败
//! 恰恰是"每个子任务都过了、整体答非所问"——所以这里单独判一次。
//!
//! 三条边界：
//!
//! 1. **只判"有没有"，不评"好不好"**：质量是软评分的活。重复评会把同一套
//!    偏见放大两次，还会因为"写得不够漂亮"把一轮合格的活打成缺口。
//! 2. **Unknown 不等于 Met**：判定调用失败、超时、解析不出来，一律 Unknown。
//!    宁可写"本轮未做意图验收"，也不能让一次网络错误变成"已完成"的背书。
//! 3. **Gap 只影响措辞**：不改任务状态、不触发打回、不动经验权重。
//!    它是汇报里的一句实话，不是第三层验收。
//!

use futures::future::BoxFuture;

#[derive(Debug, Clone, PartialEq)]
pub struct IntentTaskBrief {
    pub title: String,
    /// 该任务交付时给下游看的结论（可能为空：模型只给了产物）
    pub summary: String,
    /// `done` / `failed` / `redo`
    pub state: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CsvInputEvidence<'a> {
    pub path: &'a str,
    pub before: Option<&'a super::deliverable::CsvTable>,
    pub same_bytes: Option<bool>,
}

/// 只读文本任务的执行前底片。`before` 为 None 表示没有可核对的完整文本，
/// 不是"文件不存在"；`same_bytes` 为 None 同理。证据不足时评审器必须留 Unknown。
#[derive(Debug, Clone, PartialEq)]
pub struct TextInputEvidence<'a> {
    pub path: &'a str,
    pub before: Option<&'a str>,
    pub same_bytes: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IntentInput<'a> {
    /// 用户原话，**逐字**。不能用 planner 改写后的 goal —— 判的是原意。
    pub input: &'a str,
    pub tasks: &'a [IntentTaskBrief],
    /// 当前在项目内逐个核实的普通文件；不包含运行报告，不证明由本轮创建。
    pub files: &'a [super::deliverable::ObservedFile],
    pub unverified: &'a [String],
    pub csv_input: Option<CsvInputEvidence<'a>>,
    /// 明确要求只读某个文本文件、只回答其内容且不改文件的任务，其执行前底片。
    pub text_input: Option<TextInputEvidence<'a>>,
    /// 本轮追问过几次。追问过的轮次，判定要按"用户已确认的假设"看。
    pub asked: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IntentVerdict {
    Met {
        reason: String,
    },
    Gap {
        reason: String,
        /// 具体缺什么。空 = 判定器没给出可执行缺口 → 降级成 Unknown
        missing: Vec<String>,
    },
    /// 判不了。汇报里不能出现"已解决"这种结论
    Unknown {
        reason: String,
    },
    /// 不值得判（闲聊、全部失败、没接判定器）
    Skipped {
        reason: String,
    },
}

impl IntentVerdict {
    /// `Some(true)` = 已解决；`Some(false)` = 有缺口；`None` = 没判。
    /// 事件与 UI 以后就靠这一个映射，别再各自 match 一遍。
    pub fn ok(&self) -> Option<bool> {
        match self {
            IntentVerdict::Met { .. } => Some(true),
            IntentVerdict::Gap { .. } => Some(false),
            IntentVerdict::Unknown { .. } | IntentVerdict::Skipped { .. } => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            IntentVerdict::Met { .. } => "met",
            IntentVerdict::Gap { .. } => "gap",
            IntentVerdict::Unknown { .. } => "unknown",
            IntentVerdict::Skipped { .. } => "skipped",
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            IntentVerdict::Met { reason }
            | IntentVerdict::Gap { reason, .. }
            | IntentVerdict::Unknown { reason }
            | IntentVerdict::Skipped { reason } => reason,
        }
    }

    pub fn missing(&self) -> &[String] {
        match self {
            IntentVerdict::Gap { missing, .. } => missing,
            _ => &[],
        }
    }

    /// 汇报里要追的那一句。只有 Gap 有 —— Met 不加噪音，
    /// Unknown/Skipped 也不许让用户以为"验过了没问题"。
    pub fn gap_line(&self) -> Option<String> {
        let IntentVerdict::Gap { missing, .. } = self else {
            return None;
        };
        let items: Vec<_> = missing.iter().map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
        (!items.is_empty()).then(|| format!("\n\n还差：{}。", items.join("；")))
    }
}

pub trait IntentReviewer: Send + Sync {
    /// 谁给的结论。写进事件，排障时第一眼要能分清"模型判的"和"测试桩判的"。
    fn verifier(&self) -> &'static str {
        "intent"
    }
    fn verify<'a>(&'a self, input: IntentInput<'a>) -> BoxFuture<'a, IntentVerdict>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_gap_gets_a_summary_line() {
        let met = IntentVerdict::Met {
            reason: "有文件、有内容".into(),
        };
        assert!(met.gap_line().is_none(), "通过不该往汇报里加噪声");
        assert_eq!(met.ok(), Some(true));

        let gap = IntentVerdict::Gap {
            reason: "少一条来源".into(),
            missing: vec!["没给出来源链接".into()],
        };
        let line = gap.gap_line().unwrap();
        assert!(line.contains("还差"), "{line}");
        assert!(line.contains("没给出来源链接"), "{line}");
        assert_eq!(gap.ok(), Some(false));
    }

    #[test]
    fn unknown_is_not_a_pass() {
        let u = IntentVerdict::Unknown {
            reason: "端点超时".into(),
        };
        assert_eq!(u.ok(), None, "判不了就不许给结论");
        assert!(u.gap_line().is_none());
        assert_eq!(u.label(), "unknown");
    }

    #[test]
    fn gap_without_missing_gets_no_line() {
        // 解析层会把这种降级成 Unknown；这里兜住"直接构造"的情形
        let g = IntentVerdict::Gap {
            reason: "感觉不太行".into(),
            missing: Vec::new(),
        };
        assert!(g.gap_line().is_none(), "没有具体缺口的 gap 是噪音");
    }
}
