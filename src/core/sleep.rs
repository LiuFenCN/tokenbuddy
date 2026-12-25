//! 睡眠整理（sleep-time consolidation）。
//!
//! 别的 Agent 叫它 sleep-time compute / dreaming / 空闲复盘，说的是同一件事：
//! 用户不在的时候，把今天发生过的对话与任务再过一遍，提炼成三样能留下来的东西 ——
//! **一页日记**、**几条长期事实**、**几条可迁移经验**。
//!
//! 为什么不在回答时就做：那会挤在用户等待的那几秒里，而且刚跑完一轮的上下文
//! 太窄（只有这一轮），看不到"今天一共干了什么"。空闲窗口里做，输入是一天的
//! 轮次聚合，产出的日记才像日记，而不是某一条回答的摘要。
//!
//! 边界（诚实）：
//! - 整理**上次睡眠之后**的轮次；没睡过则从今天零点起。跨天的间隔不再丢。
//! - 事实/经验都要再过一次 `memory::vet` 与写库判重，模型说的不算数。
//! - 没模型（mock 引擎）时不假装睡过：如实记一条"没有可用模型"。
//! - 只写日记文件，不自动改档案、不动技能池。

use serde::{Deserialize, Serialize};

use super::memory_patch;

/// 空闲多久才睡。20 分钟是"人离开座位"的典型尺度：太短会在思考间隙乱跑，
/// 太长则一天只睡一两次，日记里会漏掉上午的事。
pub const DEFAULT_IDLE_MINUTES: u64 = 20;

/// 一次睡眠最多回多少字：日记本来就该短，写成长文没人看。
pub const DIARY_MAX_CHARS: usize = 900;
/// 一次最多固化几条事实 / 经验。宁可少而稳，也别把池子灌满噪音。
pub const MAX_FACTS: usize = 3;
pub const MAX_LESSONS: usize = 2;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SleepConfig {
    pub enabled: bool,
    pub idle_minutes: u64,
}

impl Default for SleepConfig {
    fn default() -> Self {
        SleepConfig {
            enabled: true,
            idle_minutes: DEFAULT_IDLE_MINUTES,
        }
    }
}

impl SleepConfig {
    /// 把外部传进来的数字夹回可用区间：0 分钟会让它一直睡，24 小时等于没开。
    pub fn sanitized(mut self) -> Self {
        self.idle_minutes = self.idle_minutes.clamp(3, 720);
        self
    }
}

/// 判断"现在该不该睡"。
///
/// 三个条件缺一不可：
/// 1. 开关打开，且当前没有在跑的轮次（`busy`）；
/// 2. 离开时间够长（`now - last_activity >= idle`）；
/// 3. **上次睡之后又有新动静**（`last_activity > last_sleep`），或者从没睡过。
///
/// 第 3 条是防"睡完继续睡"的：睡完不写任何会话，`last_activity` 不会变，
/// 只看空闲时长的话每 20 分钟就会醒一次、烧一次模型。
/// 两次睡眠之间至少隔这么久。不然用户每聊一句、二十分钟没动静就复盘一次，
/// 日记会被切成一段段碎片，模型调用也白烧。
pub const MIN_GAP_MINUTES: i64 = 45;

pub fn eligible(
    cfg: &SleepConfig,
    now_ms: i64,
    last_activity_ms: i64,
    last_sleep_ms: i64,
    busy: bool,
) -> bool {
    if !cfg.enabled || busy {
        return false;
    }
    if now_ms.saturating_sub(last_activity_ms) < (cfg.idle_minutes as i64) * 60_000 {
        return false;
    }
    // 睡过的，至少隔 45 分钟才允许再睡一次。
    if last_sleep_ms != 0 && now_ms.saturating_sub(last_sleep_ms) < MIN_GAP_MINUTES * 60_000 {
        return false;
    }
    last_sleep_ms == 0 || last_activity_ms > last_sleep_ms
}

/// 喂给模型的一天材料。字段是拼好的文本，方便直接进 prompt 也方便测试。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Material {
    /// `2026-11-25`
    pub date: String,
    /// `星期三`（本次整理结束的这一天，用于日记文件名）
    pub weekday: String,
    /// `2026-11-27 22:10 → 2026-12-03 03:43`。空 = 兼容旧调用，按"今天"说。
    pub window_label: String,
    pub turns: usize,
    pub failed: usize,
    /// 每行形如 `- 14:20 用户：… / 你：…`
    pub lines: Vec<String>,
}

impl Material {
    pub fn is_empty(&self) -> bool {
        self.turns == 0
    }

    pub fn prompt_block(&self) -> String {
        let when = if self.window_label.trim().is_empty() {
            format!("日期：{}（{}）", self.date, self.weekday)
        } else {
            format!("整理窗口：{}（日记归档日 {}）", self.window_label, self.date)
        };
        let mut out = format!(
            "{when}\n本次窗口一共 {} 轮对话，其中 {} 轮没交付成功。\n\n",
            self.turns, self.failed
        );
        if self.lines.is_empty() {
            out.push_str("（没有可用的轮次记录）\n");
        } else {
            out.push_str("轮次记录：\n");
            for l in &self.lines {
                out.push_str(l);
                out.push('\n');
            }
        }
        out
    }
}

pub fn system_prompt() -> &'static str {
    "你是 TokenBuddy 的睡眠整理器。用户不在的时候，你把这段窗口发生过的事整理成三样东西。\n\
     \n\
     只依据给你的材料，不补脑、不猜没发生的细节。\n\
     \n\
     输出严格 JSON（不要代码块、不要解释）：\n\
     {\"diary\":\"…\",\"patch\":[{\"op\":\"add\",\"text\":\"…\"}],\"lessons\":[\"…\"]}\n\
     \n\
     要求：\n\
     - diary：第一人称、口语、200-500 字。写这段时间用户让你做了什么、做成了什么、\n\
       哪里卡住了、你观察到的用户习惯。像日记，不像周报；不要复述 token 数、耗时。\n\
     - patch：最多 3 行，只写**长期有用**的事实变化（用户偏好、项目约定、环境信息）。\n\
       一次性的任务内容不要写进来。三种动作：\n\
       · {\"op\":\"add\",\"text\":\"新的、之前没有的事\"}\n\
       · {\"op\":\"update\",\"id\":\"已有条目的 id\",\"text\":\"改成什么\"}\n\
         （材料里给了 id 就用 id；实在记不住 id 就把旧原话写在 \"target\" 字段）\n\
       · {\"op\":\"delete\",\"id\":\"已经不再成立的那条的 id\"}\n\
       同一件事只出现一次：材料里已经有就别 add，有变化就 update。\n\
       不确定是不是同一条时，宁可 add，不要猜着 update。没有变化就给空数组。\n\
     - lessons：最多 2 条，只写可迁移的做法或踩过的坑（下次遇到类似任务该怎么做）。\n\
       没有就给空数组。"
}

pub fn user_prompt(m: &Material) -> String {
    m.prompt_block()
}

/// 模型回的那一份整理结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    pub diary: String,
    /// 事实/经验的正交表达：新增、修正、作废三种动作混在一个列表里。
    pub patch: Vec<memory_patch::PatchLine>,
    /// 老格式的 `facts` 数组。新提示词不再要它，但旧模型/旧缓存还会回，
    /// 统一折成 `add` —— 两条路都走同一个合并器，判重规则只有一份。
    pub facts: Vec<String>,
    pub lessons: Vec<String>,
}

#[derive(Deserialize)]
struct RawOutcome {
    #[serde(default)]
    diary: String,
    #[serde(default)]
    facts: Vec<String>,
    #[serde(default)]
    patch: Vec<memory_patch::PatchLine>,
    #[serde(default)]
    lessons: Vec<String>,
}

/// 解析模型输出。
///
/// 小模型经常把 JSON 包在 ```json 里，或者在前后加一句"好的"。先试严格解析，
/// 再用 `extract_json` 抠出来。**整段不是 JSON 时不丢内容**：就把整段当日记
/// （至少用户还能读到一点东西），但事实/经验留空 —— 没有结构就不能乱写库。
pub fn parse_reply(raw: &str) -> Outcome {
    let trimmed = raw.trim();
    let parsed = serde_json::from_str::<RawOutcome>(trimmed).ok().or_else(|| {
        crate::core::llm::extract_json(trimmed)
            .and_then(|j| serde_json::from_str::<RawOutcome>(&j).ok())
    });
    match parsed {
        Some(v) => {
            let facts = clean_list(v.facts, MAX_FACTS);
            let mut patch: Vec<memory_patch::PatchLine> = v
                .patch
                .into_iter()
                .take(memory_patch::MAX_PATCH_LINES)
                .collect();
            // 老格式折成 add：合并器只有一套，判重和上限都在那里。
            patch.extend(facts.iter().map(|t| memory_patch::PatchLine::add(t)));
            Outcome {
                diary: clip_chars(v.diary.trim(), DIARY_MAX_CHARS),
                patch,
                facts,
                lessons: clean_list(v.lessons, MAX_LESSONS),
            }
        }
        None => Outcome {
            // 模型今天不听话：至少把话留下，但别把它当"事实"存进库。
            diary: clip_chars(trimmed, DIARY_MAX_CHARS),
            ..Default::default()
        },
    }
}

fn clean_list(items: Vec<String>, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    for s in items {
        let t = s.trim().trim_start_matches(['-', '•', '*', ' ']).trim();
        if t.is_empty() || t.chars().count() > 200 {
            continue;
        }
        if out.iter().any(|x: &String| x == t) {
            continue;
        }
        out.push(t.to_string());
        if out.len() >= max {
            break;
        }
    }
    out
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    s.chars().take(max).collect::<String>() + "…"
}

/// 日记文件的相对路径（工作区下 `main` 项目里的 `diary/`）。
pub fn diary_rel(date: &str) -> String {
    format!("main/diary/{date}.md")
}

/// 把一次睡眠的产物渲染成一段 Markdown。
///
/// `time_label` 形如 `22:40`。同一天睡两次不覆盖前一次：后面追加一段分隔。
pub fn render_diary(m: &Material, o: &Outcome, time_label: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {} {} · 睡眠复盘\n\n", m.date, m.weekday));
    let when = if m.window_label.trim().is_empty() {
        "今天".to_string()
    } else {
        m.window_label.clone()
    };
    out.push_str(&format!(
        "> {} 自动整理 · {} {} 轮对话 / {} 轮没完成\n\n",
        time_label, when, m.turns, m.failed
    ));
    out.push_str(o.diary.trim());
    out.push('\n');
    if !o.facts.is_empty() {
        out.push_str("\n## 本次记住的事\n\n");
        for f in &o.facts {
            out.push_str(&format!("- {f}\n"));
        }
    }
    if !o.lessons.is_empty() {
        out.push_str("\n## 本次学到的\n\n");
        for l in &o.lessons {
            out.push_str(&format!("- {l}\n"));
        }
    }
    out.trim_end().to_string() + "\n"
}

/// 同一天第二次睡：追加，不覆盖。
pub fn append_diary(existing: &str, m: &Material, o: &Outcome, time_label: &str) -> String {
    let mut body = format!(
        "## {} 又整理了一次\n\n{}\n",
        time_label,
        o.diary.trim()
    );
    if !o.facts.is_empty() {
        body.push_str("\n本次记住的事：\n");
        for f in &o.facts {
            body.push_str(&format!("- {f}\n"));
        }
    }
    if !o.lessons.is_empty() {
        body.push_str("\n本次学到的：\n");
        for l in &o.lessons {
            body.push_str(&format!("- {l}\n"));
        }
    }
    let _ = m;
    format!("{}\n---\n\n{}", existing.trim_end(), body.trim_end()) + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(idle: u64) -> SleepConfig {
        SleepConfig {
            enabled: true,
            idle_minutes: idle,
        }
    }

    #[test]
    fn sleeps_only_after_real_idle_with_new_material() {
        let now = 1_760_000_000_000i64;
        let min = 60_000i64;
        // 刚走开 5 分钟 → 不睡
        assert!(!eligible(&cfg(20), now, now - 5 * min, 0, false));
        // 20 分钟没动静 → 睡
        assert!(eligible(&cfg(20), now, now - 21 * min, 0, false));
        // 正在跑 → 不睡
        assert!(!eligible(&cfg(20), now, now - 21 * min, 0, true));
        // 睡过之后没有新动静 → 不再睡（否则每 20 分钟烧一次模型）：
        // 上次睡在 90 分钟前，此后一直安静（最近动静是 100 分钟前）
        let last_sleep = now - 90 * min;
        assert!(!eligible(&cfg(20), now, now - 100 * min, last_sleep, false));
        // 睡后又聊过一轮（22 分钟前），现在又空闲 22 分钟 → 可以睡
        assert!(eligible(&cfg(20), now, now - 22 * min, last_sleep, false));
        // 刚睡完 10 分钟，哪怕又有一轮新对话，也不立刻再睡（最小间隔 45 分钟）
        let just_slept = now - 10 * min;
        assert!(!eligible(&cfg(20), now, now - 5 * min, just_slept, false));
        // 关掉开关 → 永远不睡
        let off = SleepConfig {
            enabled: false,
            idle_minutes: 20,
        };
        assert!(!eligible(&off, now, now - 60 * min, 0, false));
    }

    #[test]
    fn idle_minutes_are_clamped() {
        assert_eq!(cfg(0).sanitized().idle_minutes, 3);
        assert_eq!(cfg(99999).sanitized().idle_minutes, 720);
        assert_eq!(cfg(20).sanitized().idle_minutes, 20);
    }

    #[test]
    fn parses_plain_json_and_fenced_json() {
        let a = parse_reply(r#"{"diary":"今天聊了天气","facts":["用户在上海"],"lessons":["查天气先看城市"]}"#);
        assert_eq!(a.diary, "今天聊了天气");
        assert_eq!(a.facts, vec!["用户在上海"]);
        assert_eq!(a.lessons, vec!["查天气先看城市"]);

        let b = parse_reply(
            "好的，这是整理结果：\n```json\n{\"diary\":\"写了日记\",\"facts\":[],\"lessons\":[]}\n```\n",
        );
        assert_eq!(b.diary, "写了日记");
        assert!(b.facts.is_empty());
    }

    #[test]
    fn non_json_reply_keeps_text_but_saves_nothing() {
        let o = parse_reply("今天用户让我读了一个文件，我读到了 hello2。");
        assert!(o.diary.contains("hello2"));
        assert!(o.facts.is_empty(), "没有结构就不能往库里写事实");
        assert!(o.lessons.is_empty());
    }

    #[test]
    fn facts_are_trimmed_deduped_and_capped() {
        let o = parse_reply(
            r#"{"diary":"d","facts":["  - 用户在上海 ","用户在上海","a","b","c","d"],"lessons":[]}"#,
        );
        assert_eq!(o.facts.len(), MAX_FACTS);
        assert_eq!(o.facts[0], "用户在上海");
        assert_eq!(o.facts[1], "a");
    }

    #[test]
    fn prompt_names_the_actual_window() {
        let m = Material {
            window_label: "11-26 22:00 → 12-03 03:43".into(),
            turns: 12,
            ..Default::default()
        };
        let block = m.prompt_block();
        assert!(block.contains("整理窗口：11-26 22:00 → 12-03 03:43"), "{block}");
        assert!(block.contains("本次窗口一共 12 轮"), "{block}");
        assert!(!block.contains("今天一共"), "跨天窗口不能写成今天：{block}");
    }

    #[test]
    fn diary_is_rendered_with_sections_and_appended() {
        let m = Material {
            date: "2026-11-25".into(),
            weekday: "星期二".into(),
            window_label: "2026-11-25 20:00 → 22:40".into(),
            turns: 3,
            failed: 1,
            lines: vec!["- 10:00 用户：你好 / 你：你好".into()],
        };
        let o = Outcome {
            diary: "今天很安静。".into(),
            patch: vec![memory_patch::PatchLine::add("用户在上海")],
            facts: vec!["用户在上海".into()],
            lessons: vec!["读文件先 fs.read".into()],
        };
        let d = render_diary(&m, &o, "22:40");
        assert!(d.starts_with("# 2026-11-25 星期二 · 睡眠复盘"), "{d}");
        assert!(d.contains("今天很安静。"));
        assert!(d.contains("2026-11-25 20:00 → 22:40"), "日记要写清整理窗口");
        assert!(d.contains("## 本次记住的事"));
        assert!(d.contains("- 读文件先 fs.read"));

        let again = append_diary(&d, &m, &o, "23:30");
        assert!(again.contains("22:40 自动整理"), "第一次的内容要留着");
        assert!(again.contains("## 23:30 又整理了一次"));
        assert!(again.contains("今天很安静。"));
    }
}
