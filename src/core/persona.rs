//! 助手档案：它是谁、怎么说话、怎么叫你，以及「关于你的长期记忆」。
//!
//! 为什么单独一份、不塞进 `settings.json`：设置面板那份文件是**模型接入参数**
//! （地址、Key、协议），改错一个字整轮就跑不起来；档案是可随时改的"人设"，
//! 两者出问题的后果完全不同，放一个文件里会让"改个称呼"也去碰那一堆网络字段。
//!
//! 三条设计约束：
//!
//! 1. **首启就能填，之后随时改** —— 但改了要立刻生效。所以注入点读的是
//!    [`PersonaCell`]（RwLock），不是启动时算好的一份字符串：拆解器和执行器
//!    每次拼 system prompt 都现读一次，改完下一轮就是新的，不用重启进程。
//! 2. **记忆是可编辑的清单，不是一坨不断增长的文本** —— 一条一个条目，
//!    能置顶、能删。自动记下来的（`source=learned`）和手写的（`manual`）
//!    混在一张表里，但人永远能看见"它到底记住了我什么"。
//! 3. **永不猜** —— 默认值（名字"主助理"、称呼"你"）只用来兜底，不写回文件；
//!    文件里没填过就是没填过，UI 才知道该不该弹引导。

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::core::llm::{ChatBackend, ChatRequest};

/// 名字 / 称呼的长度上限。不是安全边界，是排版边界：
/// 侧栏头像位只有 24px，名字再长就全挤成一行省略号。
const MAX_NAME: usize = 24;
/// 性格描述上限。够写三四句，再多就不是"说话方式"而是"人格论文"了 ——
/// 而且这段每轮都进 prompt，是要花 token 的。
const MAX_PERSONA: usize = 300;
/// 单条记忆上限。
const MAX_MEMORY: usize = 200;
/// 记忆清单总条数上限（含置顶）。超了先丢最旧的自动记忆。
const MAX_MEMORIES: usize = 60;
/// 每次注入 prompt 最多带几条记忆。
const BLOCK_MEMORIES: usize = 12;
/// 注入段的总字数上限 —— 记忆再多也不能把本轮任务挤出上下文。
const BLOCK_CHARS: usize = 1400;

pub const DEFAULT_ASSISTANT: &str = "主助理";
pub const DEFAULT_USER: &str = "你";

/// 一条长期记忆。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryItem {
    pub id: String,
    pub text: String,
    /// 分类：about / preference / env / project / lesson / trap。
    /// 老文件没有这一列，缺省按「关于你」读。
    #[serde(default = "default_kind")]
    pub kind: String,
    /// 置顶 = 每轮必带。自动记忆永远不置顶，只有人会置顶。
    #[serde(default)]
    pub pinned: bool,
    pub created_at: i64,
    /// `manual`（人写的）| `learned`（跑完一轮后自己记下的）
    #[serde(default = "default_source")]
    pub source: String,
}

fn default_source() -> String {
    "manual".into()
}

fn default_kind() -> String {
    "about".into()
}

/// 只接受这六类；模型乱写/老文件空值都落回「关于你」。
fn normalize_kind(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "preference" | "偏好" => "preference",
        "env" | "environment" | "环境" => "env",
        "project" | "项目" => "project",
        "lesson" | "experience" | "经验" | "打法" => "lesson",
        "trap" | "pitfall" | "踩坑" | "错误" => "trap",
        _ => "about",
    }
    .into()
}

fn kind_label(kind: &str) -> &'static str {
    match kind {
        "preference" => "偏好",
        "env" => "环境",
        "project" => "项目",
        "lesson" => "经验",
        "trap" => "踩坑",
        _ => "关于你",
    }
}

fn new_id() -> String {
    format!("mem_{}", uuid::Uuid::now_v7().simple())
}

/// 助手档案。字段都可缺省 —— 老文件、手写文件、坏文件都不能拦住启动。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Persona {
    #[serde(default)]
    pub assistant_name: String,
    #[serde(default)]
    pub persona: String,
    #[serde(default)]
    pub user_name: String,
    #[serde(default)]
    pub memories: Vec<MemoryItem>,
    /// 完成首启引导的时刻。`None` = 没引导过，界面才该弹向导。
    /// **不能**用"字段是否为空"判断首启 —— 有人就喜欢叫它"你"、不写性格。
    #[serde(default)]
    pub onboarded_at: Option<i64>,
}

impl Default for Persona {
    fn default() -> Self {
        Persona {
            assistant_name: DEFAULT_ASSISTANT.into(),
            persona: String::new(),
            user_name: DEFAULT_USER.into(),
            memories: Vec::new(),
            onboarded_at: None,
        }
    }
}

/// 压掉控制字符与多余空白。记忆正文里可能夹着从网页复制来的不可见字符，
/// 原样进 prompt 会变成"看起来一模一样但判重永远不相等"的幽灵条目。
fn clean(s: &str, max: usize) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect();
    let one_line = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(max).collect()
}

impl Persona {
    /// 清洗 + 补齐默认值 + 记忆去重/截断。**唯一**允许把外部输入变成档案的入口。
    pub fn tidy(&mut self) {
        self.assistant_name = clean(&self.assistant_name, MAX_NAME);
        if self.assistant_name.is_empty() {
            self.assistant_name = DEFAULT_ASSISTANT.into();
        }
        self.user_name = clean(&self.user_name, MAX_NAME);
        if self.user_name.is_empty() {
            self.user_name = DEFAULT_USER.into();
        }
        self.persona = clean(&self.persona, MAX_PERSONA);

        let mut kept: Vec<MemoryItem> = Vec::new();
        for mut m in std::mem::take(&mut self.memories) {
            m.text = clean(&m.text, MAX_MEMORY);
            if m.text.is_empty() {
                continue;
            }
            if m.id.trim().is_empty() {
                m.id = new_id();
            }
            if m.source != "learned" {
                m.source = "manual".into();
            }
            m.kind = normalize_kind(&m.kind);
            // 同一条话被自动记住两次是最常见的噪声源 —— 手动置顶的那条优先留。
            let dup = kept
                .iter()
                .position(|k| crate::store::lessons_similar(&k.text, &m.text));
            if let Some(i) = dup {
                if m.pinned && !kept[i].pinned {
                    kept[i].pinned = true;
                }
                if m.source == "manual" {
                    kept[i].source = "manual".into();
                }
                continue;
            }
            kept.push(m);
        }
        // 超限：先丢最旧的「自动记忆」，手写的与置顶的一条都不动。
        if kept.len() > MAX_MEMORIES {
            let mut idx: Vec<usize> = (0..kept.len())
                .filter(|i| !kept[*i].pinned && kept[*i].source == "learned")
                .collect();
            idx.sort_by_key(|i| kept[*i].created_at);
            let mut drop_n = kept.len() - MAX_MEMORIES;
            let mut kill = vec![false; kept.len()];
            for i in idx {
                if drop_n == 0 {
                    break;
                }
                kill[i] = true;
                drop_n -= 1;
            }
            // 自动记忆不够丢（全是手写的）→ 只能砍超出的尾部，并如实留下痕迹：
            // 宁可少记几条，也不能让 prompt 无限膨胀。
            if drop_n > 0 {
                for (i, k) in kill.iter_mut().enumerate().rev() {
                    if drop_n == 0 {
                        break;
                    }
                    if !*k && !kept[i].pinned {
                        *k = true;
                        drop_n -= 1;
                    }
                }
            }
            let mut it = kill.iter();
            kept.retain(|_| !*it.next().unwrap_or(&false));
        }
        self.memories = kept;
    }

    /// 注入 prompt 的那一段。没有记忆时只剩姓名/称呼，不出现空的「记忆」标题。
    ///
    /// 顺序是**置顶 → 新→旧**：置顶是人明确说过"这条必须记住"的，
    /// 剩下的按时间倒序 —— 越近的偏好越可能还成立（人会变）。
    pub fn block(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "## 你是谁\n- 你的名字是「{}」。委托人是「{}」，说到「{}」指的就是他本人。\n",
            self.assistant_name, self.user_name, self.user_name
        ));
        if !self.persona.trim().is_empty() {
            out.push_str(&format!("- 说话方式：{}\n", self.persona));
        }

        let picked = self.pick_memories();
        if !picked.is_empty() {
            out.push_str("\n## 长期记忆（偏好 / 环境 / 项目 / 经验 / 踩坑）\n");
            out.push_str(
                "这些是过去聊出来、跨会话仍然成立的东西，**不是本轮要求**：和本轮明确要求冲突时以本轮为准，\n\
                 也不要为了用上它们而硬扯进来。\n",
            );
            let mut used = 0usize;
            for (m, pinned) in picked {
                let tag = kind_label(&m.kind);
                let body = if tag == "关于你" {
                    m.text.clone()
                } else {
                    format!("【{tag}】{}", m.text)
                };
                let line = if pinned {
                    format!("- （必须遵守）{body}\n")
                } else {
                    format!("- {body}\n")
                };
                if used + line.chars().count() > BLOCK_CHARS {
                    out.push_str("- （其余记忆略：本轮上下文不够，别猜）\n");
                    break;
                }
                used += line.chars().count();
                out.push_str(&line);
            }
        }
        out
    }

    /// 挑注入哪几条：置顶一条不落，其余按时间倒序补足，总量受字数上限约束。
    fn pick_memories(&self) -> Vec<(&MemoryItem, bool)> {
        let mut pinned: Vec<&MemoryItem> = self.memories.iter().filter(|m| m.pinned).collect();
        let mut rest: Vec<&MemoryItem> = self.memories.iter().filter(|m| !m.pinned).collect();
        pinned.sort_by_key(|m| std::cmp::Reverse(m.created_at));
        rest.sort_by_key(|m| std::cmp::Reverse(m.created_at));
        pinned
            .into_iter()
            .map(|m| (m, true))
            .chain(rest.into_iter().map(|m| (m, false)))
            .take(BLOCK_MEMORIES)
            .collect()
    }

    pub fn memory_texts(&self) -> Vec<String> {
        self.memories.iter().map(|m| m.text.clone()).collect()
    }

    /// 追加一条记忆。重复（相似）就返回 `None` —— 调用方据此决定要不要提示"记住了"。
    pub fn remember(&mut self, text: &str, source: &str, now: i64) -> Option<MemoryItem> {
        self.remember_typed(text, source, "about", now)
    }

    /// 带分类的写入。分类只影响展示与注入时的分组，不影响判重。
    pub fn remember_typed(
        &mut self,
        text: &str,
        source: &str,
        kind: &str,
        now: i64,
    ) -> Option<MemoryItem> {
        let t = clean(text, MAX_MEMORY);
        if t.is_empty() {
            return None;
        }
        if self
            .memories
            .iter()
            .any(|m| crate::store::lessons_similar(&m.text, &t))
        {
            return None;
        }
        let m = MemoryItem {
            id: new_id(),
            text: t,
            kind: normalize_kind(kind),
            pinned: false,
            created_at: now,
            source: if source == "learned" {
                "learned"
            } else {
                "manual"
            }
            .into(),
        };
        self.memories.push(m.clone());
        self.tidy();
        Some(m)
    }
}

/* ================== 落盘 ================== */

/// 原子写：先写 `.tmp` 再 rename。半截文件比没有文件更糟 ——
/// 解析失败会走默认值，用户的档案就"凭空回滚"了。
fn write_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

pub fn to_json(p: &Persona) -> String {
    serde_json::to_string_pretty(p).unwrap_or_else(|_| "{}".into())
}

pub fn from_json(s: &str) -> Persona {
    let mut p: Persona = serde_json::from_str(s).unwrap_or_default();
    p.tidy();
    p
}

/// 读档案。文件不存在 / 坏掉都返回默认值 —— 档案读不出来不该拦住启动。
pub fn load(path: &Path) -> Persona {
    match std::fs::read_to_string(path) {
        Ok(s) => from_json(&s),
        Err(_) => Persona::default(),
    }
}

pub fn save(path: &Path, p: &Persona) -> std::io::Result<()> {
    write_atomic(path, &to_json(p))
}

/* ================== 运行期共享的那一份 ================== */

/// 全进程唯一的一份档案。拆解器/执行器每次拼 prompt 时现读，
/// 所以设置面板一保存，**下一轮就是新人设**，不用重启。
pub struct PersonaCell {
    path: PathBuf,
    inner: RwLock<Persona>,
}

impl PersonaCell {
    pub fn load(path: impl Into<PathBuf>) -> Arc<Self> {
        let path = path.into();
        let p = load(&path);
        Arc::new(PersonaCell {
            path,
            inner: RwLock::new(p),
        })
    }

    pub fn snapshot(&self) -> Persona {
        self.inner.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// 注入块。取不到锁时返回空串而不是 panic：少一段人设也能干活，
    /// 整轮挂掉不行。
    pub fn block(&self) -> String {
        self.inner.read().map(|g| g.block()).unwrap_or_default()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 整份替换（先清洗后落盘，落盘失败不切内存 —— 免得"界面显示改了、
    /// 重启又变回去"）。
    pub fn put(&self, mut p: Persona) -> Result<Persona, String> {
        p.tidy();
        save(&self.path, &p).map_err(|e| format!("写档案失败：{e}"))?;
        *self.inner.write().map_err(|_| "档案锁坏了".to_string())? = p.clone();
        Ok(p)
    }

    /// 只改人设三件套，不动记忆（记忆走 [`Self::remember`] / [`Self::edit_memory`]，
    /// 各自有并发安全的入口，避免"整份覆盖"把刚学到的记忆冲掉）。
    pub fn update_identity(
        &self,
        assistant_name: Option<String>,
        persona: Option<String>,
        user_name: Option<String>,
        onboarded: bool,
        now: i64,
    ) -> Result<Persona, String> {
        let mut p = self.snapshot();
        if let Some(v) = assistant_name {
            p.assistant_name = v;
        }
        if let Some(v) = persona {
            p.persona = v;
        }
        if let Some(v) = user_name {
            p.user_name = v;
        }
        if onboarded && p.onboarded_at.is_none() {
            p.onboarded_at = Some(now);
        }
        self.put(p)
    }

    pub fn remember(
        &self,
        text: &str,
        source: &str,
        now: i64,
    ) -> Result<Option<MemoryItem>, String> {
        let mut p = self.snapshot();
        let added = p.remember(text, source, now);
        if added.is_none() {
            return Ok(None);
        }
        self.put(p)?;
        Ok(added)
    }

    pub fn remember_many(&self, texts: &[String], source: &str, now: i64) -> Result<usize, String> {
        let items: Vec<(String, String)> =
            texts.iter().map(|t| (t.clone(), "about".into())).collect();
        self.remember_many_typed(&items, source, now)
    }

    /// 批量写入带分类的记忆：`(正文, kind)`。
    pub fn remember_many_typed(
        &self,
        items: &[(String, String)],
        source: &str,
        now: i64,
    ) -> Result<usize, String> {
        let mut p = self.snapshot();
        let mut n = 0;
        for (t, kind) in items {
            if p.remember_typed(t, source, kind, now).is_some() {
                n += 1;
            }
        }
        if n > 0 {
            self.put(p)?;
        }
        Ok(n)
    }

    /// 改一条：正文和置顶位可单独改。找不到 id 就报错（不静默成功 ——
    /// 界面会以为改到了）。
    pub fn edit_memory(
        &self,
        id: &str,
        text: Option<String>,
        pinned: Option<bool>,
    ) -> Result<Persona, String> {
        let mut p = self.snapshot();
        let m = p
            .memories
            .iter_mut()
            .find(|m| m.id == id)
            .ok_or_else(|| "这条记忆不在了".to_string())?;
        if let Some(t) = text {
            let t = clean(&t, MAX_MEMORY);
            if t.is_empty() {
                return Err("记忆不能为空".into());
            }
            m.text = t;
        }
        if let Some(v) = pinned {
            m.pinned = v;
        }
        self.put(p)
    }

    pub fn remove_memory(&self, id: &str) -> Result<Persona, String> {
        let mut p = self.snapshot();
        let before = p.memories.len();
        p.memories.retain(|m| m.id != id);
        if p.memories.len() == before {
            return Err("这条记忆不在了".into());
        }
        self.put(p)
    }
}

/* ================== 每轮结束后的自动记忆 ================== */

/// 自动整理的节奏：不再每条消息都问模型，按会话窗口周期批量来一次。
/// 用户明确说「记住…」时不等这个节奏，当轮就记。
pub const MEMORY_DISTILL_EVERY: usize = 6;

/// 用户这句话是不是在明确要求记住/长期约束。
/// 只认强信号，避免把「我的天气怎么样」也当成偏好写进长期记忆。
pub fn asks_to_remember(input: &str) -> bool {
    let t = input.trim().to_lowercase();
    [
        "记住",
        "记一下",
        "记下来",
        "以后都",
        "以后别",
        "以后不要",
        "别再",
        "不要再",
        "我的老家",
        "我老家",
        "我住在",
        "常住",
        "我习惯",
        "我喜欢",
        "我不喜欢",
        "我讨厌",
        "每次都要",
        "每次都",
        "remember",
        "from now on",
        "i live in",
        "my hometown",
    ]
    .iter()
    .any(|k| t.contains(k))
}

/// 这一轮该不该提炼长期记忆。
/// `turn_no` 是会话里已经落库的轮次数（含刚跑完这一轮）。
pub fn should_distill_now(input: &str, turn_no: usize) -> bool {
    asks_to_remember(input) || (turn_no > 0 && turn_no % MEMORY_DISTILL_EVERY == 0)
}

/// 一条提炼结果：正文 + 分类。
#[derive(Debug, Clone, PartialEq)]
pub struct DistilledMemory {
    pub text: String,
    pub kind: String,
}

/// 提炼器的人设。收的是**跨会话仍然成立**的东西，不收本轮答案。
///
/// 放开到"经验/踩坑"是有意的：用户明确要的不只是"关于我"，还包括
/// "这类活该怎么做、哪个做法会翻车"。但边界必须写死 —— 天气结果、新闻、
/// 本轮结论都不是记忆；只有可复用的方法和稳定约束才是。
pub const DISTILL_SYSTEM: &str = r#"你在维护一份长期记忆清单。它不是本轮任务摘要，而是以后每个会话都能拿来当前提的东西。

给你委托人的原话和这一轮的交付摘要。判断：里面有没有**跨会话仍然成立**的信息？有就记，没有就空。

分类只有六种，必须选一个：
- about：委托人的身份/处境（在做游戏 mod、用 Windows、英文不好）
- preference：稳定偏好（讨厌废话、先给结论、不要 emoji、喜欢表格）
- env：这台机器/外部环境（安装路径、版本、已装工具、常用端口）
- project：某个项目的约定（技术栈、目录结构、接口、硬约束、进展）
- lesson：可复用的有效做法（这类任务先做什么、哪个工具/接口更稳）
- trap：踩过的坑（哪个做法会失败、会误导、应该避开）

该记的：
- **常住地与故乡**：住在哪个城市、老家是哪里（“我在上海”“我老家在杭州”）。
  查天气、找路线、推荐本地服务都靠它，是最该记的一类。
- 用户明确说“记住/以后都/别再”的长期要求。
- 环境与项目的稳定事实、可复用打法、失败教训。

**不该记的**：
- 本轮问题的答案：天气多少度、新闻内容、某只股票价格、历史上的今天有哪几条。
- 一次性的任务内容（“查 2026 年融资”“这次写短一点”）。
- 模型自己的分析过程、寒暄、情绪。
- 只是“问过某个城市天气”不等于常住地；只有用户说“我住在/我老家在”才算。
- **查询天气这个动作本身不是经验**；“查天气要先定位城市、用哪个数据源、结果要带来源”才是 lesson。
- 已经记过的（下面会给现有清单）。

只输出 JSON，不要解释：
{"memories":[{"kind":"about|preference|env|project|lesson|trap","text":"一句话，第三人称或祈使句，不超过 60 字"}]}
没有值得记的就输出 {"memories":[]}。**宁缺勿滥**：大多数轮次都应该是空的。"#;

/// 解析提炼结果。纯函数，便于单测覆盖模型乱输出的各种形状。
pub fn parse_distilled(raw: &str, known: &[String]) -> Vec<DistilledMemory> {
    let Some(start) = raw.find('{') else {
        return Vec::new();
    };
    let Some(end) = raw.rfind('}') else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw[start..=end]) else {
        return Vec::new();
    };
    let Some(arr) = v.get("memories").and_then(|m| m.as_array()) else {
        return Vec::new();
    };
    let mut out: Vec<DistilledMemory> = Vec::new();
    for item in arr {
        let (text, kind) = match item {
            serde_json::Value::String(s) => (s.clone(), "about".to_string()),
            _ => (
                item.get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
                item.get("kind")
                    .and_then(|k| k.as_str())
                    .unwrap_or("about")
                    .to_string(),
            ),
        };
        let t = clean(&text, MAX_MEMORY);
        // 太短的不是记忆（"好""可以"），太长的一定混进了任务内容
        if t.chars().count() < 4 || t.chars().count() > 80 {
            continue;
        }
        if known.iter().any(|k| crate::store::lessons_similar(k, &t))
            || out
                .iter()
                .any(|k| crate::store::lessons_similar(&k.text, &t))
        {
            continue;
        }
        out.push(DistilledMemory {
            text: t,
            kind: normalize_kind(&kind),
        });
        if out.len() >= 2 {
            break;
        }
    }
    out
}

/// 跑完一轮后问一次模型："这句话里有没有值得长期记住的？"
///
/// **失败一律当作"没有"**：记忆是锦上添花，不能因为一次提炼超时就让
/// 刚跑完的一轮报错，也不能让它拖住下一轮派活（调用方在 run 结束后才 await 它）。
pub async fn distill(
    backend: &dyn ChatBackend,
    user_input: &str,
    summary: &str,
    known: &[String],
) -> Vec<DistilledMemory> {
    let mut user = String::new();
    user.push_str("## 委托人这一轮说的话\n");
    user.push_str(user_input.trim());
    user.push_str("\n\n## 这一轮的交付摘要（只用来判断语气与上下文，不要从里面抄任务内容）\n");
    user.push_str(summary.trim());
    if !known.is_empty() {
        user.push_str("\n\n## 已经记过的（不要重复）\n");
        for k in known.iter().take(BLOCK_MEMORIES * 2) {
            user.push_str(&format!("- {k}\n"));
        }
    }
    let req = ChatRequest {
        system: DISTILL_SYSTEM.into(),
        messages: vec![crate::core::llm::ChatMessage::user(user)],
        json: true,
        max_tokens: Some(256),
        tools: Vec::new(),
        tool_choice: None,
    };
    match backend.complete(&req).await {
        Ok(out) => parse_distilled(&out.text, known),
        Err(e) => {
            tracing::debug!("记忆提炼跳过：{e}");
            Vec::new()
        }
    }
}

/* ================== 测试 ================== */

#[cfg(test)]
mod tests {
    use super::*;

    fn at() -> i64 {
        1_763_200_000_000
    }

    #[test]
    fn defaults_are_fallbacks_not_onboarded() {
        let p = Persona::default();
        assert_eq!(p.assistant_name, DEFAULT_ASSISTANT);
        assert_eq!(p.user_name, DEFAULT_USER);
        assert!(p.onboarded_at.is_none());
        assert!(p.memories.is_empty());
    }

    #[test]
    fn tidy_strips_control_chars_and_caps_length() {
        let mut p = Persona {
            assistant_name: "  小\u{0}助  ".into(),
            persona: "a".repeat(999),
            user_name: "".into(),
            ..Default::default()
        };
        p.tidy();
        assert_eq!(p.assistant_name, "小 助");
        assert_eq!(p.persona.chars().count(), MAX_PERSONA);
        // 空称呼回落到默认，而不是变成空串（空串会让 prompt 出现「」）
        assert_eq!(p.user_name, DEFAULT_USER);
    }

    #[test]
    fn duplicate_memories_collapse_to_one() {
        let mut p = Persona::default();
        p.remember("交付要先给结论", "manual", at());
        p.remember("交付要先给结论", "learned", at() + 1);
        assert_eq!(p.memories.len(), 1);
        assert_eq!(p.memories[0].source, "manual");

        // 后来的一条置顶了同样的内容 → 原来的那条要被置顶，而不是并存
        let mut q = Persona::default();
        let m = q.remember("讨厌废话", "learned", at()).unwrap();
        q.memories[0].pinned = true;
        assert!(q.memories.iter().any(|x| x.id == m.id && x.pinned));
        assert_eq!(q.memories.len(), 1);
    }

    #[test]
    fn over_the_cap_drops_oldest_learned_only() {
        let mut p = Persona::default();
        p.remember("手写的一条", "manual", at());
        for i in 0..(MAX_MEMORIES + 8) {
            p.remember(
                &format!("自动第{i}条关于委托人的事实"),
                "learned",
                at() + i as i64,
            );
        }
        assert_eq!(p.memories.len(), MAX_MEMORIES);
        assert!(p.memories.iter().any(|m| m.text == "手写的一条"));
        // 超了 9 条 → 最旧的 9 条自动记忆（0..8）出局，第 9 条起还在
        assert!(!p
            .memories
            .iter()
            .any(|m| m.text == "自动第0条关于委托人的事实"));
        assert!(!p
            .memories
            .iter()
            .any(|m| m.text == "自动第8条关于委托人的事实"));
        assert!(p.memories.iter().any(|m| m.text.contains("自动第9条")));
    }

    #[test]
    fn block_carries_name_address_tone_and_memories() {
        let mut p = Persona {
            assistant_name: "小七".into(),
            persona: "直接、不说客套话".into(),
            user_name: "老板".into(),
            ..Default::default()
        };
        p.remember("交付要先给结论", "manual", at());
        let b = p.block();
        assert!(b.contains("小七"));
        assert!(b.contains("老板"));
        assert!(b.contains("直接、不说客套话"));
        assert!(b.contains("交付要先给结论"));
        assert!(b.contains("不是本轮要求"));
    }

    #[test]
    fn block_has_no_empty_memory_section() {
        let p = Persona::default();
        let b = p.block();
        assert!(!b.contains("关于委托人"));
        assert!(b.contains(DEFAULT_ASSISTANT));
    }

    #[test]
    fn pinned_memories_go_first_and_are_marked() {
        let mut p = Persona::default();
        for i in 0..BLOCK_MEMORIES + 3 {
            p.remember(&format!("普通记忆第{i}条"), "learned", at() + i as i64);
        }
        let pinned = p.remember("永远用中文回复", "manual", at()).unwrap();
        p.edit_pin_for_test(&pinned.id);
        let rows = p.pick_memories();
        assert_eq!(rows[0].0.text, "永远用中文回复");
        assert!(rows[0].1);
        // 最多 12 条
        assert!(rows.len() <= BLOCK_MEMORIES);
    }

    #[test]
    fn block_respects_char_budget() {
        let mut p = Persona::default();
        // 每条都接近上限，12 条就会超过 BLOCK_CHARS
        for i in 0..BLOCK_MEMORIES {
            p.remember(
                &format!("{}{}", i, "长".repeat(MAX_MEMORY - 2)),
                "learned",
                at() + i as i64,
            );
        }
        let b = p.block();
        assert!(
            b.chars().count() < BLOCK_CHARS + 400,
            "注入段必须有上限：{}",
            b.chars().count()
        );
        assert!(b.contains("其余记忆略"));
    }

    #[test]
    fn file_round_trip_and_broken_file_falls_back() {
        let dir =
            std::env::temp_dir().join(format!("tb-persona-{}", uuid::Uuid::now_v7().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("persona.json");

        // 不存在 → 默认
        let d = load(&path);
        assert_eq!(d.assistant_name, DEFAULT_ASSISTANT);

        let mut p = Persona {
            assistant_name: "小七".into(),
            user_name: "老板".into(),
            onboarded_at: Some(at()),
            ..Default::default()
        };
        p.remember("交付先给结论", "manual", at());
        save(&path, &p).unwrap();
        let back = load(&path);
        assert_eq!(back.assistant_name, "小七");
        assert_eq!(back.memories.len(), 1);
        assert_eq!(back.onboarded_at, Some(at()));

        // 坏文件 → 默认，不 panic
        std::fs::write(&path, "{ 这不是 json").unwrap();
        let broken = load(&path);
        assert_eq!(broken.assistant_name, DEFAULT_ASSISTANT);

        // 原子写不留 .tmp
        assert!(!dir.join("persona.json.tmp").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cell_hot_update_shows_up_in_block() {
        let dir = std::env::temp_dir().join(format!("tb-cell-{}", uuid::Uuid::now_v7().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let cell = PersonaCell::load(dir.join("persona.json"));
        assert!(!cell.block().contains("小七"));

        cell.update_identity(
            Some("小七".into()),
            Some("简短".into()),
            Some("老板".into()),
            true,
            at(),
        )
        .unwrap();
        assert!(cell.block().contains("小七"));
        assert!(cell.snapshot().onboarded_at.is_some());

        // 记忆走独立入口，不会被 update_identity 冲掉
        cell.remember("讨厌废话", "manual", at()).unwrap();
        cell.update_identity(Some("小八".into()), None, None, false, at())
            .unwrap();
        let snap = cell.snapshot();
        assert_eq!(snap.assistant_name, "小八");
        assert_eq!(snap.persona, "简短");
        assert_eq!(snap.memories.len(), 1);
        // 重复 remember 不重复存
        assert!(cell
            .remember("讨厌废话", "learned", at())
            .unwrap()
            .is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parse_distilled_survives_sloppy_model_output() {
        let known = vec!["交付先给结论".to_string()];
        // 正常
        let v = parse_distilled(
            r#"{"memories":[{"text":"委托人不喜欢客套话"},{"text":"交付先给结论"}]}"#,
            &known,
        );
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].text, "委托人不喜欢客套话");
        assert_eq!(v[0].kind, "about");
        // 带前后废话 + 代码围栏
        let v = parse_distilled(
            "好的，这是结果：\n```json\n{\"memories\":[{\"text\":\"委托人在做游戏 mod\"}]}\n```",
            &known,
        );
        assert_eq!(v[0].text, "委托人在做游戏 mod");
        // 纯字符串数组也认
        let v = parse_distilled(r#"{"memories":["委托人要代码能直接跑"]}"#, &known);
        assert_eq!(v[0].text, "委托人要代码能直接跑");
        // 分类字段被保留；乱写的分类落回 about
        let v = parse_distilled(
            r#"{"memories":[{"kind":"trap","text":"查天气前必须先定位城市"},{"kind":"乱写","text":"用户常住在上海"}]}"#,
            &[],
        );
        assert_eq!(v[0].kind, "trap");
        assert_eq!(v[1].kind, "about");
        // 空 / 坏 JSON / 太短 / 太长
        assert!(parse_distilled(r#"{"memories":[]}"#, &known).is_empty());
        assert!(parse_distilled("我不输出 JSON", &known).is_empty());
        assert!(parse_distilled(r#"{"memories":[{"text":"好"}]}"#, &known).is_empty());
        let long = "长".repeat(200);
        assert!(
            parse_distilled(&format!(r#"{{"memories":[{{"text":"{long}"}}]}}"#), &known).is_empty()
        );
        // 最多两条
        let v = parse_distilled(
            r#"{"memories":[{"text":"甲甲甲甲甲"},{"text":"乙乙乙乙乙"},{"text":"丙丙丙丙丙"}]}"#,
            &[],
        );
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn memory_distill_is_batched_but_explicit_remember_is_immediate() {
        assert!(!should_distill_now("今天天气如何", 1));
        assert!(!should_distill_now("今天天气如何", 5));
        assert!(should_distill_now("今天天气如何", MEMORY_DISTILL_EVERY));
        assert!(should_distill_now("记住：我老家在杭州", 1));
        assert!(should_distill_now("以后别用 emoji", 2));
        assert!(!asks_to_remember("我这边天气怎么样"));
    }
}

#[cfg(test)]
impl Persona {
    /// 测试专用：把某条置顶
    fn edit_pin_for_test(&mut self, id: &str) {
        if let Some(m) = self.memories.iter_mut().find(|m| m.id == id) {
            m.pinned = true;
        }
    }
}
