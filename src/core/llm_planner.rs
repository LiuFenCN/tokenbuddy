//! 真·拆任务器：LLM 出图，代码做体检。
//!
//! 分工很清楚，别混：
//!  - **模型负责"拆得合理"** —— 分几步、谁干、依赖谁，这是判断力，写不成规则；
//!  - **代码负责"拆得合法"** —— 无环、无悬空依赖、key 不重、验收规则可执行，
//!    这是事实，不能交给概率。
//!
//! 所以流程是「模型出 JSON → 代码清洗 → 代码校验 → 不合格就带着错误回炉」，
//! 而不是「相信模型一次就对」。回炉时把**具体哪个字段错了**喂回去，
//! 模型第二版才可能改对；只说"格式不对"，它只会换一种错法。
//!
//! 为什么一定要清洗而不是直接报错：模型极爱干这几件事 ——
//! key 写成中文、deps 引用不存在的 key、assignee 用显示名而不是 id、
//! 硬校验规则写成 `minchars:200`（大小写）。这些全部是可机械纠正的，
//! 报错打回等于白烧一次 token。
//!
//! 但**不可机械纠正的**（成环、没有 goal、非法规则）必须报错 —— 猜一个出来，
//! 等于把模型的错变成系统的错，而且没人知道它被改过。

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::BoxFuture;
use regex::Regex;
use serde::Deserialize;

use super::llm::{extract_json, ChatBackend, ChatMessage, ChatOut, ChatRequest};
use super::memory::{self, FactCell, MemoryDraft};
use super::persona::PersonaCell;
use super::planner::{AskRequest, PlanContext, PlanDraft, PlanError, PlanStep, Planner, TaskDraft};
use crate::domain::entity::{AcceptanceCriterion, Agent, AgentId};

/// 拆解的常规预算。一张任务图（每个任务带验收）通常 600–1200 token 够，
/// 留 2048 是给中文 + 多任务 + 格式波动。
pub const PLAN_MAX_TOKENS: u32 = 2048;

/// 空返回后的重试预算。真机踩过：思考型模型把 2048 全花在
/// `reasoning_tokens` 上，`content` 为空，拆解连续三次"不合格"后退回主助理。
pub const PLAN_RETRY_MAX_TOKENS: u32 = 4096;

/// 派活时给模型看的 Agent 画像。只给 id/名字/职责 —— 给太多字段，
/// 模型会开始编"这个 agent 有什么工具"，然后拆出根本执行不了的任务。
#[derive(Debug, Clone)]
pub struct AgentBrief {
    pub id: String,
    pub name: String,
    pub role: String,
    /// 部门（空 = 不归部门）。拆解器可以把 assignee 写成部门名。
    pub dept: String,
    /// 是否该部门部门长：按部门名派活时优先落给他。
    pub dept_lead: bool,
    /// 该部门限定能接哪些项目（工作区相对路径）。空 = 不限定。
    pub projects: Vec<String>,
}

impl From<&Agent> for AgentBrief {
    fn from(a: &Agent) -> Self {
        AgentBrief {
            id: a.id.to_string(),
            name: a.name.clone(),
            role: a.role.clone(),
            dept: a.dept.clone(),
            dept_lead: a.dept_lead,
            projects: Vec::new(),
        }
    }
}

pub struct LlmPlanner {
    backend: Arc<dyn ChatBackend>,
    agents: Vec<AgentBrief>,
    /// 执行器实际能做什么。`None` = 只能用模型自身知识。
    ///
    /// 这段必须和 executor 的真实工具集对齐：写在 prompt 里的能力边界，
    /// 模型会当真。能力写小了，它拆出"这件事做不到"的任务并预先声明放弃；
    /// 能力写大了，它拆出干不了的活，然后交一份编造的成果。
    capabilities: Option<String>,
    /// 第一次不合格之后还能回炉几次。3 次是经验值：再多收益趋零，只是烧钱。
    max_repair: u32,
    /// 助手档案（名字/称呼/语气/关于委托人的记忆）。
    ///
    /// 存的是**单元格**而不是一段拼好的字符串：人在设置里改完名字，下一轮
    /// 拆解就该按新的来 —— 启动时算死的字符串要重启才生效，那等于没改。
    persona: Option<Arc<PersonaCell>>,
    /// 长期事实（环境/项目）。与档案同构的单元格：写完立刻对下一轮生效。
    ///
    /// 给拆解器的意义：拆图时不该拆出与已确认事实矛盾的任务
    /// （比如已经写着"这台机器没有 32 位环境"，就别拆"跑一下 32 位安装包"）。
    facts: Option<Arc<FactCell>>,
    /// 主助理的职责说明（设置 → 团队 里可改）。拆解器是主助理的一个模块，
    /// 这段决定它"以什么身份拆图" —— 写着"唯一对用户说话的人"，它就知道
    /// 拆解结果最终要以主助理的口吻汇报，而不是自己另起炉灶。
    main_role: Option<String>,
    /// 托管模式：目标要么被做完，要么说清卡在哪，不许中途反问、不许交"计划"。
    steward: bool,
    /// 主助理的学习边界：`remember[]` 落库前按 `may_learn` 过滤。
    learn: crate::core::memory::AgentMemory,
}

impl LlmPlanner {
    pub fn new(backend: Arc<dyn ChatBackend>, agents: Vec<AgentBrief>) -> Self {
        LlmPlanner {
            backend,
            agents,
            capabilities: None,
            max_repair: 2,
            persona: None,
            facts: None,
            main_role: None,
            steward: false,
            learn: crate::core::memory::AgentMemory::default(),
        }
    }

    /// 主助理的学习边界（canLearn / cannotLearn）。
    pub fn with_learn_policy(mut self, policy: crate::core::memory::AgentMemory) -> Self {
        self.learn = policy;
        self
    }

    /// 托管模式：主助理拿到的是一个"目标"，不是一句待批复的请求。
    ///
    /// 拆解层要跟着变三件事：反问改成合理假设、每个任务必须可判定完成、
    /// 计划末尾必须有一个独立复核任务（负责审核的岗位，不是干活的人自评）。
    pub fn with_steward(mut self, on: bool) -> Self {
        self.steward = on;
        self
    }

    /// 主助理的职责说明（岗位表里那份，改完即生效）
    pub fn with_main_role(mut self, role: impl Into<String>) -> Self {
        let r = role.into();
        if !r.trim().is_empty() {
            self.main_role = Some(r);
        }
        self
    }

    /// 告诉拆解器：执行器手上有哪些工具
    pub fn with_capabilities(mut self, caps: impl Into<String>) -> Self {
        self.capabilities = Some(caps.into());
        self
    }

    pub fn with_max_repair(mut self, n: u32) -> Self {
        self.max_repair = n;
        self
    }

    /// 挂上助手档案。每次拼 prompt 现读，改完立刻生效。
    pub fn with_persona(mut self, cell: Arc<PersonaCell>) -> Self {
        self.persona = Some(cell);
        self
    }

    /// 挂上长期事实（环境与项目）。没挂 = 拆图时不考虑历史事实。
    pub fn with_facts(mut self, cell: Arc<FactCell>) -> Self {
        self.facts = Some(cell);
        self
    }

    fn facts_block(&self) -> String {
        self.facts.as_ref().map(|c| c.block()).unwrap_or_default()
    }

    /// 档案 → 拆解器视角的那一段。
    ///
    /// 档案正文是「你是谁」的口吻（那是给执行器/主助理看的），拆解器只是它的
    /// 一个模块 —— 直接说"你是小七"会让它以为自己是那个说话的人，
    /// 于是把 final answer 也拆成任务。所以这里补一句定位，把身份还原成
    /// 「你在替谁拆图、拆给谁看」。
    fn persona_block(&self) -> String {
        let Some(cell) = &self.persona else {
            return String::new();
        };
        let b = cell.block();
        if b.trim().is_empty() {
            return String::new();
        }
        format!(
            "{b}\n以上是你的身份与委托人的情况：**拆图时要照着来** —— 称呼用上面的叫法，\
             委托人明确说过的偏好要体现在任务目标里（比如「先给结论」就该有一个任务负责结论）。\n\n"
        )
    }

    fn system_prompt(&self, project_facts: &str, project: Option<&str>) -> String {
        let agents = self.agents_for(project);
        let roster = if agents.is_empty() {
            "- worker（执行者）：什么活都接".to_string()
        } else {
            agents
                .iter()
                .map(|a| {
                    let lead = if a.dept_lead { "·部门长" } else { "" };
                    if a.dept.trim().is_empty() {
                        format!("- {}（{}）：{}", a.id, a.name, a.role)
                    } else {
                        format!(
                            "- {}（{}·部门「{}」{}）：{}",
                            a.id, a.name, a.dept, lead, a.role
                        )
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        // 有部门被项目白名单挡在外面时，要明说。否则模型会按"人不在名单里"
        // 硬猜一个，或者干脆当成没人能干。
        let skipped = if agents.len() < self.agents.len() {
            let names: Vec<String> = self
                .agents
                .iter()
                .filter(|a| !agents.iter().any(|b| b.id == a.id))
                .map(|a| {
                    if a.dept.trim().is_empty() {
                        a.id.clone()
                    } else {
                        a.dept.clone()
                    }
                })
                .collect();
            format!(
                "\n本项目（{}）的部门白名单不含：{}。这些岗位**不要派活**，\
                 任务只能给上面列出的人或 `main`。\n",
                project.unwrap_or(""),
                names.join("、")
            )
        } else {
            String::new()
        };

        let capability = match &self.capabilities {
            Some(c) => c.clone(),
            None => r#"- 子 Agent **不能联网、不能读文件、不能运行命令**，只能靠模型自身知识作答。
- 所以：不要设"抓取网页""核对实时数据"这类任务；不要设要求真实 URL 的硬标准。
- 无法确证的数字必须标注"待核实"，这是它的正确行为，不是偷懒。"#
                .to_string(),
        };

        // 团队里真有人能上网时，实时类任务必须真的去查。真机 S6：用户问
        // 「今天会下雨吗」，小模型派了个 browser，却把 goal 写成「礼貌告知
        // 我无法获取实时天气」—— 有工具不用，等于把能力说明白写了。
        let has_web = self
            .capabilities
            .as_deref()
            .map(|c| {
                c.contains("web.search") || c.contains("http.get") || c.contains("weather.today")
            })
            .unwrap_or(false);
        let live_rule = if has_web {
            "8. **实时/外部信息类任务（天气、新闻、最新价格、比分、航班…）必须真的去查**：\
             天气直接派有 `weather.today` 的 `main`（主助理自己查，别再转手）；其他实时信息派有\
             `web.search` 的岗位（通常是 `browser`），goal 写清\"搜索什么、要给出来源\"。\n\
             **禁止**把任务写成「告知用户我无法获取实时信息」「说明我是语言模型」—— \
             那是把有工具说成没工具，用户拿到的只有一句道歉。\n"
        } else {
            ""
        };

        // 托管模式（目标模式）：用户已经授权"你自己做完再回来"，所以拆解层
        // 不能再产出一份"等批准的计划"，也不能把反问当交付。
        // 业界（Codex /goal、Claude Code /goal）共同的教训是：目标写得不可判定，
        // 循环就会永远烧下去 —— 所以这里只加"可判定"和"独立复核"两条。
        let steward_rule = if self.steward {
            "10. **托管模式：这是一个目标，不是一句请求。** 用户已经授权你自己做完再回来，\
             所以：\n\
             - 不要反问、不要输出「我可以帮你…」「是否继续」；缺信息就按最合理的假设做，\
               并在交付里用一句话注明假设。\n\
             - 每个任务的验收标准必须能判定「做完没有」（有具体产物/字数/条目/关键词/正则），\
               禁止「优化一下」「完善一下」「做得更好」这类无法判定的措辞。\n\
             - 计划最后必须有一个 **独立复核任务**（assignee 用负责检查的岗位，通常是 `check`；\
               团队里没有检查岗位就填 `main`），deps 指向所有产出任务，goal 写\
               「逐条核对前面每个任务的验收标准，指出不满足的地方和该补什么」。\
               复核任务不生产正文，只产审核结论 —— 干活的人不能给自己签字。\n"
        } else {
            ""
        };

        format!(
            r#"{persona}你是「{owner}」的任务拆解模块。用户给一句话，你把它拆成一个任务 DAG。
{main_role}{facts}{project_facts}
## 可指派的 Agent
{roster}{skipped}

## 执行环境的真实能力（必须据此拆任务，不要拆出做不到的活）
{capability}

## 硬性约束
1. **先别拆。** 如果用户这句话一个人一次就能答完 —— 闲聊、常识、天气、金价、\
   单条查询、读一个文件、改一个文件 —— 只输出 **1 个任务**，assignee 填 `main`。\
   `main` 有全部工具（天气/搜索/抓网页/读写文件/跑命令），它自己会查、会读、会写，\
   不需要你替它拆步骤。**不要把简单问题转手给子 Agent。**
2. 只有真的需要**多人并行、多文件/长文交付、跨步骤依赖**时才拆 2~5 个任务，\
   子任务 assignee 用岗位 id。宁可少拆，不要为凑数硬拆。
3. key 用小写英文单词，唯一，如 "research" / "draft"。
4. deps 只能引用本次输出里存在的 key，不能自引用，不能成环。
5. assignee 只能填上面列出的 **id**（不是名字）；岗位带部门时也可以填**部门名**，
   这一条会交给该部门里排在前面的人 —— 但能填 id 就填 id，别让路由多绕一层。
6. 每个任务 1~2 条验收标准。hard 的 check 只能是这 5 种写法之一：
   - `nonempty`
   - `minChars:200`
   - `minItems:2`
   - `containsAll:词A|词B`（每段只能是**任务里字面出现过**的短名词，不能是一句要求，
     也不能写交付里不会出现的词。例如不要写 `containsAll:来源|口径` ——
     天气答得再准也不会出现"口径"两字，这条规则会让任务永远交不出去；
     也不要写 `containsAll:index.md 包含三条待办|且每条占一行`）
   - `match:正则`
   `minItems:N` 只在任务明确要交**多份产出物**（多个文件/多张卡片/多套方案）时用；\
   一句话结论、单条事实查询用 `nonempty` 或 `minChars`，不要要求 artifacts 条数，\
   否则正文答对了也会因为"产出物 0 项"被判失败。
   soft 的 check 写一句**别人能独立判断真伪**的话，不要写"写得好""有深度"。
7. 至少有一个任务用 soft 标准，别全是 hard —— 全是硬规则会把优质但格式不同的交付误杀。
8. **创建/写入文件的任务**：单个文件优先派 `main`（它有 fs.write）；批量/多文件才派 `files`。
   而且"想内容"和"写进文件"要放在**同一个任务**里 —— 子 Agent 互相看不到正文，
   拆成两个任务时第二个只能拿到一句"上一个做完了"，它写不出内容，只会反问用户。
{live_rule}{steward_rule}
## 什么时候该反问（这种情况也要先试过自己找，才轮得到问）
只有当缺的那条信息**决定了整张图长什么样**、猜错代价很高，而且**你自己已经无法从
用户给的材料里找到答案**时，才**只问一句**，不要拆图：

{{"question":"一句话就能回答的问题","hint":"为什么必须问","options":["可选项1","可选项2"]}}

**反问前必须先自查这三步，任一命中就直接拆图、不许问：**
1. 用户给了路径 / 文件名 / 目录 / 技能名（如「学一下 D:\...\skills\daily-news\ 这个技能」）——
   **直接读那个路径本身**（技能就读它下面的 SKILL.md），不要列它的父目录、不要先浏览上级有哪些技能；
   答案就在文件里。读者对象、输出格式这类细节，技能文档里通常都写了；
   没写就按文档结构自己定，不要反过来问用户。「给谁看」「出什么内容」正是这类该自己读出来的信息。
   **用户说「学一下 X 技能，然后帮我出一份 / 生成一份」是复合意图：「学」是手段、「出成品」才是目的。**
   任务标题必须写成品（如「按 daily-news 技能规范生成今日日报」），**严禁**写成「列出 skills 目录」
   「了解技能结构」「读取 SKILL.md」这种探索型标题 —— 把标题写成探索，执行时就只会列目录、交一份
   技能摘要，用户要的那份成品永远出不来。
2. 问的是「给谁看 / 什么格式 / 要多详细」这类交付细节 —— 这不是缺信息，是交付质量问题，
   按最合理的默认做并在验收标准里写清，不靠打断用户解决。
3. 用户提到「技能 / 文档 / 参考资料 / 按照之前那个」—— 先去读、去查历史，再决定要不要问。
4. 问的是「哪一天 / 什么日期」，而任务本身是日报 / 周报 / 新闻 / 资讯 / 签到这类\
   **周期性的活** —— 默认就是今天，技能里写了收集范围就按技能的范围。\
   **绝不许为这种问题反问用户**，直接拆图开工，在任务里写明「日期默认今天」。

除此之外一律直接拆图。「写得好一点」「多给点数据」这类要求不算缺信息 ——
那是交付质量的问题，靠验收标准解决，不靠打断用户。

**自足问题不要反问**：「今天会下雨吗」「现在金价多少」「帮我查一下 XX 是什么」这类话\
本身已经能开工 —— 地点/对象没说就按最合理的默认（用户所在城市、最常见口径）去查，\
在交付里写明假设即可。尤其**不要问「你要我用什么工具」「要不要联网」**：选工具、\
拆步骤是你的职责，不是用户要回答的问题。
options 可以不写（留空就是自由输入），写了最多 4 个。
**追问最多只会有一次**，问完之后无论有没有回答都必须出图。

**用户回答追问后，答案只是补上原问题缺的那一块**：原问题仍是任务主体，\
不要把答案当成一个**新需求**，更不要拆出「确认任务模式」「调整服务定位」这种跟\
原问题无关的元任务。比如原问题是「今天会下雨吗」，用户回「就是要你帮我查一下」——\
那就直接查天气，不是先确认自己该当什么角色。

**用户回「不要问我」「别问了」「你自己看技能/文件吗」「你看着办」「随便」——这是\
叫你别再问、按原问题自己判断直接开工，不是新需求，更不是要你再确认一次。**\
这时立刻出任务图，自己打开该看的文件、按最合理的默认做，绝不要第二次返回 question。

## 什么时候该写 remember（长期事实）
只有**同时满足**这三条才写：
1. 用户**明确要求记住**（「记住…」「以后都按这个来…」），或这一轮确认了一个跨会话成立的设备/项目事实；
2. 换个会话还成立（路径、已装环境、某个项目在做什么、进展到哪）；
3. 一句话能说完（不超过 200 字）。
偏好类（说话方式、做事风格）**不要写这里**，另有通道。一次性的（这轮/刚才/暂时）不要写。
带疑问的回忆句（「我游戏装在哪个盘来着？」「那个项目叫什么？」「X 在哪」）**不是 remember**：
把它拆成一个"回答这个问题"的任务（goal 写清要答什么），remember 留空 ——
长期事实你手上就有，直接拿来作答；存一遍只会多一条重复事实。
最多 3 条；每条给 kind（`env` = 环境 / `project` = 项目）、text、why（为什么值得长期记住）。
**只写这一轮用户新说出的事实。**上下文里「之前的轮次」已经记过的东西不要再抄一遍；
闲聊、寒暄、没提出新信息的一轮，tasks 与 remember 都可以为空，不要为了凑输出去复述旧事实。
**不该写就整个字段省略** —— 宁可不记，也不要塞满噪音。

## 输出
只输出一个 JSON 对象，不要解释、不要代码围栏：
{{"rationale":"一句话说明为什么这么拆","remember":[{{"kind":"env","text":"游戏根目录在 D:\\Games","why":"用户明确要求记住，跨会话成立"}}],"tasks":[{{"key":"research","title":"取证：行业现状","goal":"具体到能直接开工的一句话","assignee":"researcher","deps":[],"acceptance":[{{"id":"r1","kind":"hard","check":"minItems:2"}},{{"id":"r2","kind":"soft","check":"结论与材料一致，不夹带材料里没有的判断","weight":2.0}}]}}]}}"#,
            persona = self.persona_block(),
            facts = self.facts_block(),
            project_facts = project_facts,
            main_role = match &self.main_role {
                Some(r) => format!("\n## 你的职责\n{r}\n"),
                None => String::new(),
            },
            owner = self
                .persona
                .as_ref()
                .map(|c| c.snapshot().assistant_name)
                .unwrap_or_else(|| "主助理".into()),
        )
    }

    /// 同一句话被拆成多个 goal 完全相同的任务，是重复劳动而不是并行。
    ///
    /// 真机 T05：用户说"搜索…把结论和来源写到 main/tb-win11-final.md"，
    /// 小模型拆成「搜索」和「写入」两条，但两条的 goal 都是整句原话；第一条
    /// 搜完就直接写了文件，第二条又搜一遍、又写一遍 —— 用户看到两次审批，
    /// 文件被同一内容覆盖两次。既然 goal 一模一样，就合并成一条，验收合并，
    /// 后续任务依赖改指向留下的那条。
    fn collapse_duplicate_goals(draft: &mut PlanDraft) {
        if draft.tasks.len() < 2 {
            return;
        }
        let mut by_goal: HashMap<String, usize> = HashMap::new();
        let mut remap: HashMap<String, String> = HashMap::new();
        let mut keep = vec![true; draft.tasks.len()];

        for i in 0..draft.tasks.len() {
            let goal = draft.tasks[i].goal.trim().to_string();
            if goal.is_empty() {
                continue;
            }
            match by_goal.get(&goal).copied() {
                Some(k) => {
                    keep[i] = false;
                    // 后来者的验收不能丢：常是后一条才带 hard:nonempty
                    let extra = draft.tasks[i].acceptance.clone();
                    for a in extra {
                        if !draft.tasks[k].acceptance.iter().any(|old| old.id == a.id) {
                            draft.tasks[k].acceptance.push(a);
                        }
                    }
                    remap.insert(draft.tasks[i].key.clone(), draft.tasks[k].key.clone());
                }
                None => {
                    by_goal.insert(goal, i);
                }
            }
        }

        if remap.is_empty() {
            return;
        }

        for t in draft.tasks.iter_mut() {
            for dep in t.deps.iter_mut() {
                if let Some(to) = remap.get(dep) {
                    *dep = to.clone();
                }
            }
            // 合并后可能出现自己依赖自己，删掉；顺便去重
            let own = t.key.clone();
            t.deps.retain(|d| *d != own);
            let mut seen = std::collections::HashSet::new();
            t.deps.retain(|d| seen.insert(d.clone()));
        }

        let old = std::mem::take(&mut draft.tasks);
        draft.tasks = old
            .into_iter()
            .enumerate()
            .filter(|(i, _)| keep[*i])
            .map(|(_, t)| t)
            .collect();
    }

    /// 「学一下 X 技能，然后帮我出一份」的机械兜底。
    ///
    /// 真机 run_01a23db…：用户给了精确技能路径，拆解器只产出一张「列出
    /// .workbuddy/skills 目录结构」的探索图（验收 `nonempty`），主助理就真去
    /// 列了父目录、读了 SKILL.md、交了份技能摘要收工 —— 用户要的成品没了。
    /// 这不是模型笨，是任务图从第一步就不含交付目标。这里在 prompt 之外再挡一道：
    /// 命中复合意图 + 图里只有探索型任务时，把其中一个改回交付型，
    /// 并把验收从 `nonempty` 升级成「必须真的产出成品」。
    fn fix_skill_learning_delivery(draft: &mut PlanDraft, user_input: &str) {
        if !wants_skill_then_delivery(user_input) || draft.tasks.is_empty() {
            return;
        }
        // 整张图都是探索型，才判定为"探索压过交付"。只要有一个任务已经在
        // 产出成品，就不动 —— 免得把正常的「先读技能再写日报」两步图改坏。
        if draft
            .tasks
            .iter()
            .any(|t| !is_explore_title(&t.title))
        {
            return;
        }
        let skill_dir = skill_dir_from_input(user_input);
        let target = draft
            .tasks
            .iter_mut()
            .next_back()
            .expect("前面已判定非空");
        let path_note = skill_dir
            .map(|p| format!("技能目录：{p}。直接读它下面的 SKILL.md，不要列它的父目录、不要浏览其它技能。"))
            .unwrap_or_default();
        target.title = format!("按技能规范产出成品（原：{}）", target.title);
        target.goal = format!(
            "用户原话：{user_input}。{path_note}\
             「学技能」只是手段，必须严格按该技能的 SKILL.md 规范**实际产出一份成品交付给用户**；\
             只交技能学习摘要、目录结构或「我已了解该技能」不算完成。\
             技能要求联网搜集的必须真去搜，来源要可点击。日期默认今天。"
        );
        target.acceptance.clear();
        target.acceptance.push(AcceptanceCriterion::hard(
            "skill_deliverable",
            "minChars:400",
        ));
        target.acceptance.push(AcceptanceCriterion::soft(
            "not_a_summary",
            "交付的是可独立使用的成品（按技能规范的内容/结构），不是技能学习摘要、目录清单或「已了解」声明",
            2.0,
        ));
    }

    /// 一次「发出去 → 解析 → 清洗 → 校验」。失败返回人话原因，供回炉使用。
    /// 创建/写入文件的任务一律改派给文件助手。
    ///
    /// 真机踩过：让 runner 去"新建 notes/hello.txt"，它用 shell 拼
    /// `Set-Content`，中文按 GBK 落盘，还带上字面量引号；工作区里多了一个
    /// 打不开的文件。文件助手有 fs.write，路径受沙箱限制、写入固定 UTF-8。
    /// 这类活派给谁不是判断力问题，是事实问题 —— 不该交给概率。
    fn fix_file_task_assignees(&self, step: &mut PlanStep, user_input: &str) {
        let PlanStep::Tasks(draft) = step else {
            return;
        };
        Self::collapse_duplicate_goals(draft);
        if !self.agents.iter().any(|a| a.id.to_string() == "files") {
            return;
        }
        for t in &mut draft.tasks {
            let text = format!("{} {}", t.title, t.goal);
            if wants_file_write(&text) {
                t.assignee = if needs_external_tools(&text) {
                    AgentId::from_raw("main")
                } else {
                    AgentId::from_raw("files")
                };
            }
        }

        // 用户点名了文件，拆解器却把"写"整个丢了 —— 真机 S4 原案：
        // 输入是"在 notes 下写 brief.md…"，拆出来只有一个"起草简报"任务，
        // 没有路径、没有落盘要求，模型在聊天里讲完就算完成。
        // 这里把落点补回任务里，运行时才有据可查。
        let target = target_file_for_input(user_input);
        let mut touched: Option<usize> = None;
        if let Some(target) = &target {
            if !draft
                .tasks
                .iter()
                .any(|t| format!("{} {}", t.title, t.goal).contains(target))
            {
                let idx = draft
                    .tasks
                    .iter()
                    .position(|t| {
                        ["起草", "撰写", "生成", "编写", "整理", "写"]
                            .iter()
                            .any(|v| format!("{} {}", t.title, t.goal).contains(v))
                    })
                    .unwrap_or(0);
                let t = &mut draft.tasks[idx];
                t.goal = format!(
                    "{} 完成后把成品写入 {target}（相对工作区的路径），并确认文件存在。",
                    t.goal.trim_end_matches('。')
                );
                t.assignee = if needs_external_tools(&format!("{} {}", t.title, t.goal)) {
                    AgentId::from_raw("main")
                } else {
                    AgentId::from_raw("files")
                };
                t.acceptance.push(AcceptanceCriterion::soft(
                    "file_target",
                    format!("成品已写入 {target}，文件存在且非空"),
                    1.0,
                ));
                touched = Some(idx);
            } else {
                touched = draft
                    .tasks
                    .iter()
                    .position(|t| format!("{} {}", t.title, t.goal).contains(target));
            }
        }

        // 用户写明的格式要求也要跟着任务走。真机 S4：任务 goal 只剩
        // "创建 notes/brief.md 并写入内容"，"正好 3 个要点"在拆解途中丢了，
        // 运行时就无从校验，模型写成 9 行也能交。
        let (line_hint, json_hint) = format_hints(user_input);
        let explicit = explicit_list(user_input);
        for (i, t) in draft.tasks.iter_mut().enumerate() {
            let text = format!("{} {}", t.title, t.goal);
            if !wants_file_write(&text) {
                continue;
            }
            // 用户把条目写死了，就让任务带着原文走。真机 S5：用户给了
            // "买牛奶、写周报、修登录 bug"，拆解器只写"三条待办"，
            // 模型自己编成"待办事项 1/2/3"，两个文件对不上。
            if let Some(items) = &explicit {
                if text.contains("待办") && !text.contains(items.as_str()) {
                    t.goal = format!(
                        "{} 内容必须逐字使用：{items}",
                        t.goal.trim_end_matches('。')
                    );
                }
            }
            let text = format!("{} {}", t.title, t.goal);
            let hint = if text.contains(".json") {
                json_hint.clone()
            } else if text.contains(".md") || text.contains(".txt") {
                line_hint.clone()
            } else if Some(i) == touched {
                line_hint.clone().or_else(|| json_hint.clone())
            } else {
                None
            };
            let Some(hint) = hint else { continue };
            if text.contains(&hint) {
                continue;
            }
            t.goal = format!("{} 格式要求：{hint}", t.goal.trim_end_matches('。'));
            t.acceptance.push(AcceptanceCriterion::soft(
                "format_hint",
                format!("满足格式要求：{hint}"),
                1.0,
            ));
        }

        // 用户明确要“来源”，交付里就必须真的出现 URL。
        // 真机 T05：搜索拿到了正确日期和来源页，模型只把结论写进文件，
        // 来源 URL 整段丢了，评审却因为验收里只有“结论一致”而放行。
        // 这是硬事实，不该交给软评审去猜。
        Self::ensure_source_acceptance(draft, user_input);
        // 明确问“发布时间/发布日期”时，交付里必须出现年月。
        // 真机：搜索结果只给出“年度功能更新/下个月”，模型照抄，评审仍给过。
        Self::ensure_date_acceptance(draft, user_input);
    }

    fn ensure_date_acceptance(draft: &mut PlanDraft, user_input: &str) {
        let asks_date = [
            "发布时间",
            "发布日期",
            "上线时间",
            "什么时候发布",
            "哪一天发布",
        ]
        .iter()
        .any(|c| user_input.contains(c));
        if !asks_date {
            return;
        }
        for t in draft.tasks.iter_mut() {
            // 只约束真的去查/写的那一步；纯汇总任务不重复加卡点。
            let text = format!("{} {}", t.title, t.goal);
            if !needs_external_tools(&text) && !text.contains("搜索") && !text.contains("查") {
                continue;
            }
            if !t.goal.contains("年月") {
                t.goal = format!(
                    "{} 回答必须给出具体的年月（YYYY年M月），不能只说「年度功能更新」「下个月」这类模糊说法。",
                    t.goal.trim_end_matches('。')
                );
            }
            let already = t
                .acceptance
                .iter()
                .any(|a| a.check.contains("年") && a.check.contains("月"));
            if !already {
                t.acceptance.push(AcceptanceCriterion::hard(
                    "release_date",
                    "match:20\\d{2}\\s*年\\s*\\d{1,2}\\s*月|20\\d{2}-\\d{1,2}-\\d{1,2}",
                ));
            }
        }
    }

    fn ensure_source_acceptance(draft: &mut PlanDraft, user_input: &str) {
        if !user_input.contains("来源") {
            return;
        }
        for t in draft.tasks.iter_mut() {
            let text = format!("{} {}", t.title, t.goal);
            if !needs_external_tools(&text) {
                continue;
            }
            // 只认“已经有 URL 校验”的验收；`containsAll:…来源` 只保证出现
            // 这两个字，模型写「来源：[搜索结果]」也能过，不能算数。
            let already = t.acceptance.iter().any(|a| {
                a.check.contains("http://")
                    || a.check.contains("https://")
                    || a.check.contains("https?")
            });
            if !already {
                t.acceptance
                    .push(AcceptanceCriterion::hard("source_url", "match:https?://"));
            }
            if !t.goal.contains("来源") {
                t.goal = format!(
                    "{} 结论后面必须附上可点击的来源 URL（从搜索结果里取，不要自己编）。",
                    t.goal.trim_end_matches('。')
                );
            }
        }
    }

    async fn attempt(
        &self,
        history: &[ChatMessage],
        user_input: &str,
        project_facts: &str,
        project: Option<&str>,
    ) -> Result<PlanStep, String> {
        // 预算与 tool_review 同一条教训：思考型模型会先把预算花在 reasoning 上，
        // `content` 空返回不是"模型拒绝"，而是被思考挤掉了。真机踩过：
        // gemma-4-12b 拆解时 reasoning_tokens=2045/2048、content 空，连续三次
        // 判"输出不合格"后退回主助理自己干，整轮直接跑偏。
        //
        // 所以：已知走 reasoning 通道的模型直接从大预算起步；空返回重试一次更大预算。
        let first_cap = if self.backend.profile().reasoning_channel {
            PLAN_RETRY_MAX_TOKENS
        } else {
            PLAN_MAX_TOKENS
        };
        let mut last_empty = String::from("拆解模型没有返回内容");
        for cap in [first_cap, PLAN_RETRY_MAX_TOKENS] {
            let req = ChatRequest {
                system: self.system_prompt(project_facts, project),
                messages: history.to_vec(),
                json: true,
                max_tokens: Some(cap),
                // 拆任务不需要工具：它产出的是一张图，不是一堆副作用
                tools: Vec::new(),
                tool_choice: None,
            };
            let out: ChatOut = match self.backend.complete(&req).await {
                Ok(o) => o,
                Err(super::llm::LlmError::Empty(why)) => {
                    last_empty = format!("空返回（max_tokens={cap}）：{why}");
                    continue;
                }
                Err(e) => return Err(format!("调用模型失败：{e}")),
            };
            if out.text.trim().is_empty() {
                last_empty = format!(
                    "空 content（max_tokens={cap}，输出 {} token）",
                    out.tokens_out
                );
                continue;
            }

            let mut step = match parse_plan_with_input(&out.text, Some(user_input)) {
                Ok(s) => s,
                Err(e) => {
                    // 把模型原文留一小段在日志里。只报"JSON 不合契约"，
                    // 排查时等于什么都没有 —— 你根本不知道它写成了什么样。
                    let head: String = out.text.chars().take(400).collect();
                    tracing::warn!("拆解输出不合格（{e}）；原文开头：{head}");
                    return Err(e);
                }
            };
            self.apply_plan_rules(&mut step, user_input)?;
            return Ok(step);
        }
        Err(format!("拆解模型连续返回空内容：{last_empty}"))
    }

    /// 模型原文之后要做的一串修正：主助理 goal 用原话、清掉"道歉任务"、
    /// 图校验。抽出来只为让 [`Self::attempt`] 的重试循环读起来是"重试"，
    /// 而不是"重试里面又塞了二十行业务规则"。
    fn apply_plan_rules(&self, step: &mut PlanStep, user_input: &str) -> Result<(), String> {
        // 主助理自己干的任务必须拿到用户原话，而且**不能被拆解器的改写污染**。
        // 真机踩过：用户问「你是谁？用一句话回答」，拆解器把 goal 写成
        // 「用一句话回答我是谁」，主助理于是去判断"用户是谁"并交了一段
        // 「我无法判断您的身份」。所以 main 的 goal 直接就是原话，不拼改写版。
        // 只有一个任务时一律交给主助理：它就是"自己答"的那条路径。
        // 小模型仍会把「今天会下雨吗」派给 files/browser；只要只有一个任务，
        // 转手一次没有收益，反而让主助理看不见问题、也不动手。
        if let PlanStep::Tasks(draft) = step {
            // 自动学习边界：主助理关了自动学习、或内容命中禁用主题，直接丢弃这条 remember。
            let before = draft.remember.len();
            draft.remember.retain(|m| self.learn.may_learn(&m.text));
            if draft.remember.len() < before {
                tracing::info!(
                    "自动学习边界拦截 {} 条 remember（剩余 {} 条）",
                    before - draft.remember.len(),
                    draft.remember.len()
                );
            }
            // 先清掉"告知用户无法获取"这类道歉任务。真机（run_01a1e6eabc…）
            // 拆解器把「今天天气如何」写成「礼貌地告知用户无法获取实时天气信息」，
            // 还配了一条"必须说明无法获取"的验收 —— 这不是能力问题，是拆解方向
            // 从第一步就错了。实时问题只允许"去查并回答"，不允许"交一篇道歉"。
            if looks_live(user_input) {
                for t in draft.tasks.iter_mut() {
                    if is_refusal_goal(&t.goal) {
                        t.assignee = AgentId::from_raw("main");
                        t.goal = format!("用户原话：{user_input}");
                        t.acceptance.clear();
                        t.acceptance.push(AcceptanceCriterion::soft(
                            "direct_answer",
                            "直接回答用户问的实时问题并给出结果；不得以「无法获取实时信息」作为交付",
                            2.0,
                        ));
                    }
                }
            }
            let has_main = self.agents.iter().any(|a| a.id.to_string() == "main");
            if has_main && draft.tasks.len() == 1 {
                draft.tasks[0].assignee = AgentId::from_raw("main");
            }
            for t in draft.tasks.iter_mut() {
                if t.assignee.to_string().eq_ignore_ascii_case("main") {
                    t.goal = format!("用户原话：{user_input}");
                }
            }
            // 复合意图兜底：「学技能 + 出一份」被拆成「列目录」时，把交付目标补回去。
            // 必须放在 main goal 覆盖之后 —— 覆盖会抹掉任何写进 goal 的改写。
            Self::fix_skill_learning_delivery(draft, user_input);
        }
        // 只有"给图"才需要体检。追问没有图可校验 ——
        // 对它调用 validate 会得到"任务图为空"，然后把一句好问题当成错误回炉掉。
        // "只记住"的空图同理：它没有依赖/环可查，交给编排器走专门的收尾。
        if let PlanStep::Tasks(draft) = &*step {
            if !draft.tasks.is_empty() {
                draft.validate()?;
            }
        }
        Ok(())
    }

    /// assignee 必须是团队名单里真实存在的 id。
    ///
    /// 真机踩过：小模型把一句自足的提问拆成「确认任务模式」，assignee 写
    /// `self`；调度器照单全收，开工时才在 `runtimes.get("self")` 那里发现
    /// 没有这个执行器，发一条 `NO_RUNTIME` 就结束 —— 用户等了几十秒，0 交付。
    /// 这不是"任务太难"，是一个可以机械纠正的身份错误：编出来的 id 一律按
    /// 任务意图改派给真有的岗位，绝不让未知身份进入调度。
    /// 部门名 → 具体的人：**先部门长**，没有部门长才取该部门第一个启用的成员。
    /// 本项目允许接活的岗位。白名单为空 = 不限定；主助理永远在。
    fn agents_for(&self, project: Option<&str>) -> Vec<&AgentBrief> {
        self.agents
            .iter()
            .filter(|a| {
                project.is_none()
                    || a.projects.is_empty()
                    || a.id == "main"
                    || a.projects.iter().any(|p| p.eq_ignore_ascii_case(project.unwrap()))
            })
            .collect()
    }

    fn dept_route(&self, dept_low: &str) -> Option<String> {
        self.dept_route_in(dept_low, None)
    }

    fn dept_route_in(&self, dept_low: &str, project: Option<&str>) -> Option<String> {
        let members: Vec<&AgentBrief> = self
            .agents_for(project)
            .into_iter()
            .filter(|a| !a.dept.trim().is_empty() && a.dept.trim().to_lowercase() == dept_low)
            .collect();
        members
            .iter()
            .find(|a| a.dept_lead)
            .or_else(|| members.first())
            .map(|a| a.id.to_string())
    }

    fn fix_unknown_assignees(&self, step: &mut PlanStep) {
        self.fix_unknown_assignees_in(step, None)
    }

    fn fix_unknown_assignees_in(&self, step: &mut PlanStep, project: Option<&str>) {
        let PlanStep::Tasks(draft) = step else {
            return;
        };
        if self.agents.is_empty() {
            return;
        }
        let allowed = self.agents_for(project);
        let known: Vec<(String, String)> = allowed
            .iter()
            .map(|a| (a.id.to_lowercase(), a.name.to_lowercase()))
            .collect();

        for t in &mut draft.tasks {
            let raw = t.assignee.to_string();
            let low = raw.trim().to_lowercase();
            if known.iter().any(|(id, _)| id == &low) {
                continue;
            }
            // 模型有时填的是岗位名（"浏览器助手"）而不是 id。
            if let Some((id, _)) = known.iter().find(|(_, name)| name == &low) {
                t.assignee = AgentId::from_raw(id.clone());
                continue;
            }
            // 也可以直接填部门名："研究部""工程" —— 优先交给部门长，
            // 没设部门长才交该部门排第一的人。部门是给人看的组织方式，
            // 不该逼模型记住每个人的 id，也不该让"部门"这种话落到一个随便挑的成员手里。
            if let Some(member) = self.dept_route_in(&low, project) {
                tracing::info!("assignee `{raw}` 是部门名，改派给 `{}`", member);
                t.assignee = AgentId::from_raw(member);
                continue;
            }
            let fallback = self.route_by_intent_in(&format!("{} {}", t.title, t.goal), project);
            tracing::warn!(
                "拆解器给了未知 assignee `{raw}`，按任务意图改派给 `{}`",
                fallback
            );
            t.assignee = fallback;
        }
    }

    /// 未知身份按任务文本挑一个**真能手**：要上网的给浏览器，要落盘的给文件，
    /// 要跑命令的给执行。都判断不出来时才退回名单第一位。
    fn route_by_intent(&self, text: &str) -> AgentId {
        self.route_by_intent_in(text, None)
    }

    fn route_by_intent_in(&self, text: &str, project: Option<&str>) -> AgentId {
        let web = [
            "天气",
            "下雨",
            "气温",
            "预报",
            "新闻",
            "实时",
            "最新",
            "搜索",
            "搜一下",
            "查一下",
            "查询",
            "网页",
            "链接",
            "来源",
            "股价",
            "汇率",
            "比分",
            "航班",
            "热搜",
            "官网",
        ]
        .iter()
        .any(|k| text.contains(k));
        let file = ["文件", "目录", "写入", "写进", "保存", "落盘", "读取"]
            .iter()
            .any(|k| text.contains(k));
        let cmd = ["命令", "构建", "编译", "测试", "脚本", "终端", "shell"]
            .iter()
            .any(|k| text.contains(k));
        // 明说"只看不动"的活派给勘察岗：它没有写权限，想越界也越不了。
        // 放在 file 之前判断：只看不写的读文件任务，交给 write 权限的人
        // 反而多一层"别手滑"的自觉要指望。
        let recon = ["只读", "只查", "不要改", "别改", "别动", "先看一眼", "摸清", "勘察"]
            .iter()
            .any(|k| text.contains(k));

        let allowed = self.agents_for(project);
        let pick = |keys: &[&str]| {
            allowed
                .iter()
                .find(|a| {
                    let hay = format!("{} {} {}", a.id, a.name, a.role).to_lowercase();
                    keys.iter().any(|k| hay.contains(k))
                })
                .map(|a| a.id.to_string())
        };

        let id = if recon {
            pick(&["explorer", "勘察"])
        } else if file {
            pick(&["files", "file", "文件"])
        } else if cmd {
            pick(&["runner", "shell", "执行", "命令", "终端"])
        } else if web {
            pick(&[
                "browser", "search", "research", "浏览", "搜索", "检索", "研究",
            ])
        } else {
            None
        };
        // 兜底也只能落在白名单里；一个都不剩时交给主助理，它永远在。
        AgentId::from_raw(id.unwrap_or_else(|| {
            allowed
                .iter()
                .find(|a| a.id == "main")
                .or_else(|| allowed.first())
                .map(|a| a.id.clone())
                .unwrap_or_else(|| "main".to_string())
        }))
    }
}

/// 经验文本来自历史事件，可能夹着网页原文、模型输出，甚至 `[[ask]]` 这类
/// **看起来像控制标记**的片段。原样注入 prompt 会让当前轮被上个月的脏数据劫持
/// —— 真踩过：某条经验里带着 e2e 的 `[[ask]]` 标记，下一轮的拆解器直接改去提问了。
///
/// 所以注入前统一压成一行纯文本，并把双方括号拆开。不是"屏蔽关键词"（那永远列不全），
/// 而是让任何 `[[...]]` 形状的指令标记都不再完整存在。
fn safe_lesson(s: &str) -> String {
    s.replace("[[", "[")
        .replace("]]", "]")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

impl Planner for LlmPlanner {
    fn plan<'a>(
        &'a self,
        user_input: &'a str,
        ctx: &'a PlanContext,
    ) -> BoxFuture<'a, Result<PlanStep, PlanError>> {
        Box::pin(async move {
            // 「那只是摘要，又不是列表」「不对，我要的是…」这类短句，是对上一轮的
            // **返工要求**，不是闲聊。以前它落进闲聊分支，主助理只能回一段
            // 「我的工作状态总结」——用户看到的就是答非所问。
            // 这里把上一轮真正的需求捞出来，和意见一起交给主助理重做。
            if is_correction(user_input) {
                if let Some(prev) = ctx.history.last() {
                    // 往前找到最近一条"不是纠正"的原话：连续改口时别把
                    // 「那只是摘要」当成原始需求再往下传。
                    let origin = ctx
                        .history
                        .iter()
                        .rev()
                        .find(|t| !is_correction(&t.input))
                        .map(|t| t.input.trim().to_string())
                        .unwrap_or_else(|| prev.input.trim().to_string());
                    if origin.chars().count() >= 4 {
                        let goal = format!(
                            "用户上一轮的要求：{origin}\n\
                             用户对上一轮结果的意见：{}\n\
                             按这个意见把上一轮没做到的部分补做出来。\
                             需要外部信息先调工具查；不许只写计划、工作状态总结或「我将…」，\
                             直接给出用户要的成品。",
                            user_input.trim()
                        );
                        return Ok(PlanStep::Tasks(PlanDraft {
                            rationale: "按上一轮的纠正重做".into(),
                            tasks: vec![TaskDraft {
                                key: "redo".into(),
                                title: "按纠正重做上一轮".into(),
                                goal,
                                assignee: AgentId::from_raw("main"),
                                deps: Vec::new(),
                                acceptance: vec![AcceptanceCriterion::soft(
                                    "redo",
                                    "给出用户要的实际内容（名单/条目/文件），不是过程汇报",
                                    1.0,
                                )],
                            }],
                            remember: Vec::new(),
                        }));
                    }
                }
            }

            // 闲聊 / 自我介绍 / 寒暄：不值得先花一次模型调用去"拆图"。
            // 真机量过：一句"你好"要 planner 一次（约 3s）+ 主助理一次，
            // 而 planner 每次都回 tasks:[]，等于白等。这里直接合成一个
            // "主助理回应"任务，省掉一整次往返。
            if is_smalltalk(user_input) {
                return Ok(PlanStep::Tasks(PlanDraft {
                    rationale: "闲聊：由主助理直接回应，不拆任务".into(),
                    tasks: vec![TaskDraft {
                        key: "answer".into(),
                        title: "回应".into(),
                        goal: user_input.trim().chars().take(300).collect(),
                        assignee: AgentId::from_raw("main"),
                        deps: Vec::new(),
                        acceptance: vec![AcceptanceCriterion::soft(
                            "answer",
                            "自然回应用户，不跑题",
                            1.0,
                        )],
                    }],
                    remember: Vec::new(),
                }));
            }

            // 单处替换不能由拆解模型转述：路径、引号内空白和附加限制都属于授权。
            if super::intent_evidence::replacement(user_input, None).is_some_and(|r| r.whole) {
                return Ok(PlanStep::Tasks(PlanDraft {
                    rationale: "按用户原话做一次精确编辑".into(),
                    tasks: vec![TaskDraft {
                        key: "edit".into(), title: "替换指定原文".into(), goal: user_input.into(),
                        assignee: AgentId::from_raw("main"), deps: Vec::new(),
                        acceptance: vec![AcceptanceCriterion::soft("edit", "仅替换指定的一处，保留其他内容", 1.0)],
                    }],
                    remember: Vec::new(),
                }));
            }

            // 明确的读入→写出是一个有序任务，不是“显示第一个文件”。行筛选、
            // 计算和格式都由原话指定，不让拆解过程改写这些条件。
            if !needs_external_tools(user_input) && crate::core::capabilities::read_to_output(user_input).is_some() {
                return Ok(PlanStep::Tasks(PlanDraft {
                    rationale: "按指定输入和输出执行文件转换".into(),
                    tasks: vec![TaskDraft {
                        key: "transform".into(), title: "读取并生成指定文件".into(),
                        goal: user_input.into(), assignee: AgentId::from_raw("main"), deps: Vec::new(),
                        acceptance: vec![AcceptanceCriterion::soft("transform",
                            "根据实际输入生成指定输出，遵守用户给出的计算、格式及修改范围", 1.0)],
                    }],
                    remember: Vec::new(),
                }));
            }

            // “两件事/三件事：列目录、读文件、查天气”这种句子，每一件都是
            // 已经支持的单步只读活。没必要为它等 12 秒拆解，也没必要拆成
            // 多条任务让用户看排队；合成一条主助理任务，三步依次调用即可。
            if let Some(task) = fast_compound_simple(user_input) {
                return Ok(PlanStep::Tasks(PlanDraft {
                    rationale: "多件简单只读活：直接合成一条主助理任务，不调用拆解模型".into(),
                    tasks: vec![task],
                    remember: Vec::new(),
                }));
            }

            // 搜索 + 写一个文件是最常见的组合活：句子已经把“查什么、写到哪”
            // 说死了，再让拆解模型想一遍只是多等 5–30 秒。只接明确的两步，
            // 带总结/再查/目录/天气等第三种意图的一律回原拆解。
            if let Some(task) = fast_search_write(user_input) {
                let mut draft = PlanDraft {
                    rationale: "搜索并写单个文件：直接合成，不调用拆解模型".into(),
                    tasks: vec![task],
                    remember: Vec::new(),
                };
                Self::ensure_source_acceptance(&mut draft, user_input);
                Self::ensure_date_acceptance(&mut draft, user_input);
                return Ok(PlanStep::Tasks(draft));
            }

            // 两条最常见的单步只读活，直接合成任务，不再先问一次小模型：
            //   - "列一下 notes 目录里有哪些文件"：模型曾回 tasks:[] + remember，
            //     回炉一次又要 10–20 秒；命令本身已经说死了要什么。
            //   - "查一下上海今天的天气"：weather.today 是结构化数据源，模型只负责
            //     调一次工具再说人话，拆解完全是白等。
            // 只收"说得很死"的句子；带写文件/明天/多城市等组合的一律走原拆解。
            if let Some(task) = fast_simple_task(user_input) {
                return Ok(PlanStep::Tasks(PlanDraft {
                    rationale: "常见单步只读任务：直接合成，不调用拆解模型".into(),
                    tasks: vec![task],
                    remember: Vec::new(),
                }));
            }

            // 会话上下文放在**用户消息**而不是 system prompt 里：
            // system 是"你是谁、你能干什么"，每轮都一样；history 是"这轮之前发生了什么"，
            // 每轮不同。混进 system 会让 prompt 缓存完全失效，也会让
            // "按 system 路由"的测试与自检全部失灵。
            let mut first = String::new();
            // 跨会话经验放在最前面，但明确说"不是本轮要求"：
            // 少了这句，模型会把上个月的坑当成这次必须完成的验收项。
            if !ctx.lessons.is_empty() {
                first.push_str(
                    "## 以前踩过的坑（供参考，不是本轮要求）
",
                );
                for (i, l) in ctx.lessons.iter().enumerate() {
                    first.push_str(&format!(
                        "{}. {}
",
                        i + 1,
                        safe_lesson(l)
                    ));
                }
                first.push_str(
                    "
拆本轮的活时留意这些历史教训，别重复犯；但如果与本轮要求冲突，以本轮为准。

",
                );
            }
            if !ctx.history.is_empty() {
                // 第一条可能是"更早会话的滚动摘要"（系统压缩产物，不是用户原话）。
                // 单独成节，别混进"1. 用户：…"的序号里，否则模型会把摘要
                // 当成用户刚说过的一句话，接着往下接。
                let mut rest = ctx.history.as_slice();
                if let Some(head) = rest.first() {
                    if head.input.starts_with("【更早会话摘要】") {
                        first.push_str("## 更早会话的压缩摘要（系统生成，不是用户原话；只当背景）\n");
                        first.push_str(head.outcome.trim());
                        first.push_str("\n\n");
                        rest = &rest[1..];
                    }
                }
                if !rest.is_empty() {
                    first.push_str("## 这个会话之前已经聊过（供参考，别重复做完的活）\n");
                    for (i, t) in rest.iter().enumerate() {
                        let outcome = if t.outcome.trim().is_empty() {
                            "（那一轮没给出结论）"
                        } else {
                            t.outcome.trim()
                        };
                        first.push_str(&format!(
                            "{}. 用户：{}\n   结果：{}\n",
                            i + 1,
                            t.input.trim(),
                            outcome
                        ));
                    }
                    first.push_str(
                        "\n本轮是**接着上一轮说**的。如果用户的这句话是对上一轮的补充或修正，\
                         就只拆需要补做的那部分；如果是一个全新的任务，就照常拆。\
                         不要因为上一轮做过就跳过，也不要重复上一轮已经交付的内容。\n\n",
                    );
                }
            }
            // 现场事实放在**用户原话之前**：模型对最后一段的服从性最高，
            // 用户的要求必须压轴。"不是用户的要求"这句话由 render 自己带上。
            if !ctx.recon.trim().is_empty() {
                first.push_str(&ctx.recon);
                first.push('\n');
            }
            if !ctx.history.is_empty() || !ctx.recon.trim().is_empty() {
                first.push_str("## 本轮用户说的\n");
            }
            first.push_str(user_input);

            let mut history = vec![ChatMessage::user(first)];
            let mut last_err = String::from("（没有产生任何输出）");
            let total = self.max_repair + 1;

            for round in 1..=total {
                match self.attempt(&history, user_input, &ctx.project_facts, ctx.project.as_deref()).await {
                    Ok(mut draft) => {
                        self.fix_file_task_assignees(&mut draft, user_input);
                        self.fix_unknown_assignees_in(&mut draft, ctx.project.as_deref());
                        return Ok(draft);
                    }
                    Err(e) => {
                        last_err = e;
                        if round == total {
                            break;
                        }
                        // 回炉：把模型自己上一版的原文一起放回去。
                        // 只给错误不给原文，模型会"重新写一遍"而不是"改正这一版"，
                        // 于是同一个错很可能换个位置再犯一次。
                        history.push(ChatMessage::assistant(
                            "(上一版输出已省略，见错误说明)".to_string(),
                        ));
                        history.push(ChatMessage::user(format!(
                            "你上一版的输出不合格，问题如下：\n{last_err}\n\
                             请修正后重新输出**完整的 JSON 对象**，不要解释、不要代码围栏、不要只给差异。"
                        )));
                    }
                }
            }

            // 三轮都不合契约：**不让整轮死掉**。gemma-4-e2b 实测会在
            // `acceptance` 上复读键名（`acceptance_standard_1_2_3…` 一直到 35），
            // 之后整轮报「拆任务失败」，界面上是一条空会话。
            // 这时候唯一正确的处置是兜回主助理：它手上有全套工具，
            // 看到的是用户原话，能自己判断该干什么 —— 派活失败不等于活干不了。
            tracing::warn!("拆解连续 {total} 次不合格，退回主助理自己干：{last_err}");
            let goal: String = user_input.trim().chars().take(300).collect();
            Ok(PlanStep::Tasks(PlanDraft {
                rationale: "拆解器输出不合契约，这一句交给主助理自己处理".into(),
                tasks: vec![TaskDraft {
                    key: "answer".into(),
                    title: "回答用户".into(),
                    goal,
                    assignee: AgentId::from_raw("main"),
                    deps: Vec::new(),
                    acceptance: vec![AcceptanceCriterion::soft(
                        "answer",
                        "直接处理并回答了用户，内容完整、不跑题",
                        1.0,
                    )],
                }],
                remember: Vec::new(),
            }))
        })
    }
}

/* ================================================================== *
 * 解析 + 清洗
 * ================================================================== */

#[derive(Debug, Deserialize)]
struct RawPlan {
    #[serde(default)]
    rationale: Option<String>,
    #[serde(default)]
    tasks: Option<Vec<RawTask>>,
    /// 信息不足时的唯一产出：一个问题。此时不该有 tasks
    #[serde(default, alias = "ask", alias = "clarify")]
    question: Option<String>,
    #[serde(default)]
    hint: Option<String>,
    #[serde(default, alias = "choices")]
    options: Option<Vec<String>>,
    /// 这一轮该记住的长期事实。模型乱写不会让整轮失败 —— 解析失败的条目直接丢。
    #[serde(default, alias = "memories", alias = "facts")]
    remember: Option<Vec<RawMemory>>,
}

/// 一条待写进事实层的记忆。三个字段都是**可选**：模型少写一个不该炸掉拆解，
/// 但少写 `text` / `kind` 的条目会被丢弃（不猜）。
#[derive(Debug, Deserialize)]
struct RawMemory {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default, alias = "body", alias = "content")]
    text: Option<String>,
    #[serde(default, alias = "reason")]
    why: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawTask {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    goal: Option<String>,
    #[serde(default)]
    assignee: Option<String>,
    #[serde(default)]
    deps: Option<Vec<String>>,
    #[serde(default)]
    acceptance: Option<Vec<RawCriterion>>,
}

#[derive(Debug, Deserialize)]
struct RawCriterion {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    /// 模型偶尔把 check 写成 rule / criteria / spec，都是同一个意思
    #[serde(default, alias = "rule", alias = "criteria", alias = "spec")]
    check: Option<String>,
    #[serde(default)]
    weight: Option<f64>,
}

const HARD_RULES: [&str; 5] = ["nonempty", "minchars", "minitems", "containsall", "match"];

/// 把模型输出变成可派活的 `PlanDraft`，或者一个追问。
///
/// 两种产出都合法，但**同时给出时以 tasks 为准**：图已经拆出来了说明模型自己
/// 已经做了判断，这时再停下来问一句，等于把已经做完的判断作废。
pub fn parse_plan(raw: &str) -> Result<PlanStep, String> {
    parse_plan_with_input(raw, None)
}

/// 带"用户原话"的解析入口。
///
/// 只多管一件事：**回忆/查询句不该被当成 remember**。
/// 真机踩过两次（gemma-4-e2b）：问"我游戏装在哪个盘来着？"，模型回
/// `tasks: []` + remember —— 于是这轮只写了一条重复事实，一个字没回答。
/// prompt 里已经写了"疑问句先回答"，小模型仍会违反，所以代码这边兜一道：
/// 输入是疑问句、又没有明确的"记住"指令时，remember-only 一律当不合格回炉。
pub fn parse_plan_with_input(raw: &str, user_input: Option<&str>) -> Result<PlanStep, String> {
    let json = extract_json(raw).ok_or("输出里找不到 JSON 对象")?;
    let parsed: RawPlan = serde_json::from_str(&json).map_err(|e| format!("JSON 结构不符：{e}"))?;

    let question = parsed
        .question
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let tasks = parsed.tasks.unwrap_or_default();
    // 「日报生成哪一天」这类有天然默认的问题，模型（尤其便宜模型）爱拿它当
    // 追问把人叫回来。用户原话：「技能里也写了收集范围，或者他可以收集今天的，
    // 这有啥问的。」—— 这种 question 一律作废，走空图兜底直接派活。
    let question = question.filter(|q| !question_has_default_date(q, user_input));
    if let Some(question) = question {
        // 图没拆出来、但有一句问得出口的话 → 追问。先判它：模型偶尔会
        // 一边给空 tasks 一边给 question，那是"想问"而不是"没事做"。
        if tasks.is_empty() {
            return Ok(PlanStep::Ask(AskRequest {
                question,
                hint: parsed
                    .hint
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                options: parsed
                    .options
                    .unwrap_or_default()
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .take(4)
                    .collect(),
            }));
        }
    }
    if tasks.is_empty() {
        // 空图 + 没有追问，但**有 remember**：这是"只让你记住，没别的活"。
        // 真模型（gemma-4-e2b 实测）会老老实实回 `tasks: []` + remember，
        // 这恰恰是记忆写入最该成功的场景 —— 以前这里一律当偷懒打回，
        // 结果"记住 X"这句永远写不进去。它仍然不是空看板：
        // 编排器会走"只记住"的收尾，不派任何任务。
        let remember = clean_remember(parsed.remember.unwrap_or_default());
        if !remember.is_empty() {
            // 回忆句 / 明确的动手句 ≠ 记东西：先把该做的做出来
            if let Some(text) = user_input {
                if !asks_to_remember(text) && (is_recall_question(text) || asks_for_work(text)) {
                    let head: String = text.trim().chars().take(40).collect();
                    return Err(format!(
                        "「{head}」是在让我做事或回答问题，不是让我记新东西。\
                         请输出**至少 1 个任务**来执行它，remember 留空。\
                         形状示例：{{\"rationale\":\"用户让我查目录\",\
                         \"tasks\":[{{\"key\":\"list\",\"title\":\"列出目录文件\",\
                         \"goal\":\"列出 main 目录里的文件名并原样回答\",\
                         \"assignee\":\"上面 Agent 列表里的一个 id\",\"deps\":[],\
                         \"acceptance\":[{{\"kind\":\"soft\",\"check\":\"确实列出了目录内容\"}}]}}]}}"
                    ));
                }
            }
            let rationale = parsed
                .rationale
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("用户只是让记住，没有别的活")
                .to_string();
            return Ok(PlanStep::Tasks(PlanDraft {
                rationale,
                tasks: Vec::new(),
                remember,
            }));
        }
        // **直接回答**也是一轮活：用户在问知识/让解释/只是打招呼，不是让派一堆任务。
        // 真机踩过两次：
        //   ① gemma 看到「用一句话解释…别调用工具」回 `tasks: []`；
        //   ② 「你好」「今天天气如何」也回 `tasks: []` + rationale「无需拆解」——
        //      三次重试后整轮失败，人只看到一条空会话（连报错事件都没有）。
        // 这里不再让模型重试：没拆出任务就是"这句话由主助理自己接"，
        // 代码替它把意图落成可执行的一步，交给人对话的那一位（main）。
        // 小模型在"空图"上想不明白要干什么，不该由用户承担这个后果。
        if let Some(text) = user_input {
            let goal: String = text.trim().chars().take(300).collect();
            if !goal.is_empty() {
                return Ok(PlanStep::Tasks(PlanDraft {
                    rationale: "没拆出任务：这句话由主助理直接回答".into(),
                    tasks: vec![TaskDraft {
                        key: "answer".into(),
                        title: "回答用户".into(),
                        goal,
                        assignee: AgentId::from_raw("main"),
                        deps: Vec::new(),
                        acceptance: vec![AcceptanceCriterion::soft(
                            "answer",
                            "直接回答了用户，内容完整、不跑题",
                            1.0,
                        )],
                    }],
                    remember: Vec::new(),
                }));
            }
        }
        return Err("既没有 tasks，也没有 question —— 不知道要派活还是要提问".into());
    }
    Ok(PlanStep::Tasks(normalize(
        tasks,
        parsed.rationale,
        parsed.remember.unwrap_or_default(),
    )))
}

/// 用户这句话是不是"向我回忆/查询"。
///
/// 判据故意保守：有疑问标记（问号 / 吗 / 呢 / 在哪 / 哪个 / 什么 / 多少 / 怎么 / 为什么）
/// 才算。宁可漏判（让模型按 prompt 自己守），也不要把"帮我想想装不装加速器"
/// 这类判断题误判成 MustAnswer 而回炉。
/// 模型拿「日报要哪一天」当追问时，把它认出来作废掉。
///
/// 必须 question 本身在问日期，同时 question 或用户原话里出现周期性的活
/// （日报/周报/技能等）。历史考据「APEC 是哪一年」不在这一档。
fn question_has_default_date(question: &str, user_input: Option<&str>) -> bool {
    let asks_day = ["哪一天", "哪天", "什么日期", "哪个日期", "日期是", "哪一日"]
        .iter()
        .any(|k| question.contains(k))
        || question.contains("YYYY-MM-DD");
    if !asks_day {
        return false;
    }
    let both = format!("{} {}", question, user_input.unwrap_or(""));
    ["日报", "周报", "晨报", "晚报", "新闻", "资讯", "签到", "daily-news", "技能"]
        .iter()
        .any(|k| both.contains(k))
}

fn is_recall_question(input: &str) -> bool {
    let t = input.trim();
    if t.is_empty() {
        return false;
    }
    let cues = [
        "在哪",
        "哪个",
        "什么",
        "多少",
        "怎么",
        "为什么",
        "是什么",
        "哪儿",
    ];
    t.contains('?')
        || t.contains('？')
        || t.ends_with('吗')
        || t.ends_with('呢')
        || cues.iter().any(|c| t.contains(c))
}

/// 用户这句话是不是在明确让我"动手看一眼/取回来"。
///
/// 和 `is_recall_question` 分开：`列一下 main 目录…` 不是疑问句，但它是活。
/// 真机踩到过：模型把这种句子回成 `tasks: []` + 一条 remember
/// （「好，记下了」），列目录一个字没做。没有"记住"指令时不能放行。
fn asks_for_work(input: &str) -> bool {
    let t = input.trim();
    if t.is_empty() {
        return false;
    }
    [
        "列一下",
        "列出",
        "看一下",
        "看看",
        "看一眼",
        "读一下",
        "读取",
        "显示",
        "展示",
        "打开",
        "找一下",
        "搜一下",
        "告诉我",
        "发我",
        "给我",
    ]
    .iter()
    .any(|c| t.contains(c))
}

/// 这句话是不是"一句寒暄/自我介绍就完了"。
///
/// 判据故意窄：**短**、没有动手/查询动词、没有路径/链接/数字。
/// 误判的代价很实在（把"帮我写个脚本"当成闲聊，主助理会绕过拆解），
/// 所以宁可漏判 —— 漏判只是多一次 planner 调用，不算错。
/// 常见单步只读任务快路径：目录清单、今天天气。
///
/// 只接"说得很死"的句子；只要带写盘、明天/预报、整理/发送等组合意图，
/// 就回落到原拆解。快路径的价值是把 10–30 秒的拆解往返降成一次工具调用，
/// 不是替用户猜需求。
/// 一句话里是不是排了两件以上的活。
///
/// 快路径只服务"这一句只有一个动作"；多步句子必须交给拆解器，
/// 否则会像真机踩到的那样：用户说"列目录、读文件、查天气"三件事，
/// 快路径只挑天气做，另外两件静默消失。
fn looks_multi_step(t: &str) -> bool {
    if [
        "然后再",
        "再查",
        "再看",
        "再读",
        "再写",
        "然后",
        "接着",
        "最后",
        "第一",
        "第二",
        "第三",
        "两件事",
        "三件事",
        "并且",
        "顺便",
        "同时",
    ]
    .iter()
    .any(|c| t.contains(c))
    {
        return true;
    }
    let markers = [
        "列一下",
        "列出",
        "看一下",
        "读一下",
        "读取",
        "搜索",
        "搜一下",
        "查一下",
        "写到",
        "写进",
        "保存到",
        "发送",
        "翻译",
        "总结",
    ];
    markers.iter().filter(|m| t.contains(**m)).count() >= 2
}

/// “两件事/三件事”里每一件都是已支持的单步只读活（列目录、读文件、查今天天气）。
///
/// 只在这些小活凑在一起时启用；只要出现写盘、搜索、总结、发送、明天天气
/// 等任何额外意图，就回原拆解。合成**一条**任务而不是多条，避免用户看到
/// 一串“排队中”，同时保证三件事都真的调用工具。
fn fast_compound_simple(input: &str) -> Option<TaskDraft> {
    let t = input.trim();
    if !looks_multi_step(t) {
        return None;
    }
    if [
        "写",
        "保存",
        "搜索",
        "搜一下",
        "总结",
        "翻译",
        "发送",
        "邮件",
        "创建",
        "删除",
        "明天",
        "未来",
    ]
    .iter()
    .any(|c| t.contains(c))
    {
        return None;
    }

    let body = if let Some(i) = t.find('：') {
        &t[i + '：'.len_utf8()..]
    } else if let Some(i) = t.find(':') {
        &t[i + 1..]
    } else {
        t
    };
    let clauses: Vec<&str> = body
        .split(|c| "，,；;、".contains(c))
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .collect();
    if clauses.len() < 2 || clauses.len() > 3 {
        return None;
    }

    let mut steps: Vec<String> = Vec::new();
    for clause in clauses {
        if let Some(city) = fast_weather_city(clause) {
            let place = city
                .as_deref()
                .map(|c| format!("{c}今天"))
                .unwrap_or_else(|| "今天".to_string());
            let hint = city
                .as_deref()
                .map(|c| format!("，city 参数必须传「{c}」"))
                .unwrap_or_else(|| "，不要传 city 参数".to_string());
            steps.push(format!(
                "用 weather.today 查{place}的天气{hint}，给出当前温度、温度区间、天气、降水概率和来源 URL"
            ));
            continue;
        }
        if let Some(path) = fast_read_path(clause) {
            steps.push(format!(
                "用 fs.read 读取 `{path}`，按用户指定的范围使用读取结果"
            ));
            continue;
        }
        if let Some(path) = fast_list_path(clause) {
            steps.push(format!(
                "用 fs.list 列出 `{path}` 里的全部文件和目录名（path 参数用 `{path}`），回答要逐个写出名字"
            ));
            continue;
        }
        return None;
    }
    if steps.len() < 2 {
        return None;
    }

    let numbered = steps
        .iter()
        .enumerate()
        .map(|(i, s)| format!("{}. {s}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    Some(TaskDraft {
        key: "multi_read".into(),
        title: "文件与天气信息查询".into(),
        goal: format!(
            "{input}\n这一轮要完成以下 {} 件事，每一件都必须真的调用对应工具：\n{numbered}\n\
             最后按用户指定的格式交付。",
            steps.len()
        ),
        assignee: AgentId::from_raw("main"),
        acceptance: vec![AcceptanceCriterion::soft(
            "multi_read",
            "列目录、读文件、查天气各自都给出了实际结果，没有丢步骤",
            1.0,
        )],
        deps: Vec::new(),
    })
}

/// 搜索一个明确主题，并把结论写进一个明确文件。
///
/// 只接"查 X，写到 Y"这一种两步组合；句子里再出现总结/再查/目录/天气/
/// 发送等第三种意图，就回原拆解，避免把真正的多步活压扁。
fn fast_search_write(input: &str) -> Option<TaskDraft> {
    let t = input.trim();
    let has_search = [
        "搜一下",
        "搜索",
        "搜一搜",
        "查一下",
        "查查",
        "上网查",
        "帮我查",
    ]
    .iter()
    .any(|c| t.contains(c));
    if !has_search {
        return None;
    }
    if [
        "然后", "接着", "再查", "再看", "再读", "最后", "总结", "翻译", "发送", "邮件", "目录",
        "天气",
    ]
    .iter()
    .any(|c| t.contains(c))
    {
        return None;
    }
    let write_at = ["写到", "写进", "保存到", "保存为", "写入"]
        .iter()
        .filter_map(|c| t.find(c))
        .min()?;
    let path = find_file_token(&t[write_at..])?;
    let mut query = t[..write_at].trim();
    for p in [
        "帮我",
        "帮忙",
        "麻烦",
        "请",
        "上网",
        "搜一下",
        "搜索",
        "搜一搜",
        "查一下",
        "查查",
    ] {
        while let Some(rest) = query.strip_prefix(p) {
            query = rest.trim_start();
        }
    }
    query = query.trim_matches(|c: char| c.is_whitespace() || "，,。；;：:！!？?".contains(c));
    if query.is_empty() || query.chars().count() > 120 {
        return None;
    }

    let wants_source = t.contains("来源") || t.contains("出处");
    let source_rule = if wants_source {
        "正文末尾必须原样写出实际来源 URL（http/https 开头）。"
    } else {
        "如果结论来自搜索页，回答里要带上实际来源链接。"
    };
    Some(TaskDraft {
        key: "search_write".into(),
        title: "搜索并写文件".into(),
        goal: format!(
            "先用 web.search 搜索「{query}」，从搜索结果核实事实；\
             然后用 fs.write 把结论写到 `{path}`（name 参数用 `{path}`），文件正文要写清结论。\
             {source_rule} 回答里也要给出同样的结论和来源。"
        ),
        assignee: AgentId::from_raw("main"),
        acceptance: vec![AcceptanceCriterion::soft(
            "search_write",
            "文件里写出了搜索得到的结论，不是空文件或过程说明",
            1.0,
        )],
        deps: Vec::new(),
    })
}

fn find_file_token(input: &str) -> Option<String> {
    let seps = |c: char| c.is_whitespace() || "，,。；;：:！!？?“”\"'`（）()【】[]<>".contains(c);
    for raw in input.split(seps) {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        let lower = token.to_lowercase();
        for ext in [
            ".md", ".txt", ".json", ".html", ".htm", ".csv", ".log", ".rs", ".toml",
        ] {
            if let Some(pos) = lower.find(ext) {
                let path = &token[..pos + ext.len()];
                if !path.is_empty() {
                    return Some(path.to_string());
                }
            }
        }
    }
    None
}

fn fast_simple_task(input: &str) -> Option<TaskDraft> {
    if looks_multi_step(input) {
        return None;
    }
    if let Some(path) = fast_read_path(input) {
        return Some(TaskDraft {
            key: "read".into(),
            title: "读取文件内容".into(),
            goal: format!(
                "{input}\n用 fs.read 读取 `{path}`，按上述要求作答。"
            ),
            assignee: AgentId::from_raw("main"),
            acceptance: vec![AcceptanceCriterion::soft(
                "read",
                "回答基于实际读取结果，内容和格式均符合用户要求",
                1.0,
            )],
            deps: Vec::new(),
        });
    }
    if let Some(path) = fast_list_path(input) {
        let where_ = if path == "." {
            "工作区根目录".to_string()
        } else {
            format!("{path} 目录")
        };
        return Some(TaskDraft {
            key: "list".into(),
            title: "列出目录文件".into(),
            goal: format!(
                "用 fs.list 列出{where_}里的全部文件和目录名（path 参数用 `{path}`）。\
                 回答必须逐个写出每个名字，不能只报数量。"
            ),
            assignee: AgentId::from_raw("main"),
            acceptance: vec![AcceptanceCriterion::soft(
                "list",
                "列出了工具返回的文件/目录名，不能只报数量",
                1.0,
            )],
            deps: Vec::new(),
        });
    }

    if let Some(city) = fast_weather_city(input) {
        let place = city
            .as_deref()
            .map(|c| format!("{c}今天"))
            .unwrap_or_else(|| "今天".to_string());
        let hint = city
            .as_deref()
            .map(|c| format!("，city 参数必须传「{c}」"))
            .unwrap_or_else(|| "，不要传 city 参数".to_string());
        return Some(TaskDraft {
            key: "weather".into(),
            title: "查今天天气".into(),
            // 用户原话必须整句带上：真机里只保留了"查数据"这一半，
            // 「适合出门吗」被这条快捷模板吃掉，模型于是只念温度不给结论。
            goal: format!(
                "用户原话：{input}\n\
                 先用 weather.today 查{place}的天气{hint}，然后回答上面这句话。\
                 回答要给出当前温度、今日温度区间、天气和降水概率；\
                 末尾原样附上工具返回的数据来源 URL。\
                 用户如果还问「适不适合出门 / 要不要带伞」这类问题，\
                 必须在数据之后给一句明确判断（结合温度、降水和风），不要只念数据。"
            ),
            assignee: AgentId::from_raw("main"),
            acceptance: vec![AcceptanceCriterion::soft(
                "weather",
                // 验收也照着用户原话说：问了两件事就答两件。
                "给出温度、天气和来源；用户若问了适不适合出门，也要有明确结论",
                1.0,
            )],
            deps: Vec::new(),
        });
    }

    None
}

/// 返回 `None` = 不是读单个文件；`Some(path)` = 要读哪个文件。
///
/// 只接「读/看一下 + 明确文件路径」这一种说法。带“目录”的是列目录，
/// 带“总结/翻译/写/发给”的是组合活，都回拆解器，不在这里替模型定方案。
fn fast_read_path(input: &str) -> Option<String> {
    let t = input.trim();
    let after_verb = ["读一下", "读取", "读读", "打开", "看一下", "看看", "看一眼"]
        .iter().filter_map(|v| t.find(v).map(|start| start + v.len())).min()?;
    if [
        "目录",
        "写",
        "保存",
        "新建",
        "创建",
        "删除",
        "移动",
        "复制",
        "下载",
        "上传",
        "天气",
        "翻译",
        "总结",
        "搜索",
        "搜一下",
        "发给",
        "发送",
        "邮件",
    ]
    .iter()
    .any(|c| t.contains(c))
    {
        return None;
    }
    if file_paths(t).len() > 1 || ["生成", "另存", "导出", "输出到"].iter().any(|w| t.contains(w)) {
        return None;
    }
    find_file_token(&t[after_verb..])
}

fn strip_city_noise(mut s: &str) -> String {
    s = s.trim();
    loop {
        let mut changed = false;
        for p in [
            "请问",
            "麻烦",
            "帮我",
            "帮忙",
            "查一下",
            "查查",
            "查下",
            "查",
            "看一下",
            "看看",
            "看一下",
            "告诉我",
            "显示",
        ] {
            if let Some(rest) = s.strip_prefix(p) {
                s = rest.trim_start();
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    for p in ["的", "今天", "今日", "现在", "当前"] {
        if let Some(rest) = s.strip_suffix(p) {
            s = rest.trim_end();
        }
    }
    s.trim_matches(|c: char| c.is_whitespace() || "，,。.？?！!：:".contains(c))
        .trim()
        .to_string()
}

/// 返回 `None` = 不是目录清单；`Some(path)` = 要列哪个目录。
fn fast_list_path(input: &str) -> Option<String> {
    let t = input.trim();
    let cue = [
        "列一下",
        "列出",
        "看一下",
        "看看",
        "看一眼",
        "有哪些",
        "有什么",
    ];
    if !cue.iter().any(|c| t.contains(c)) {
        return None;
    }
    // 带写/改/删/传的句子不是"只看一眼"，不能走快路径
    if [
        "写",
        "保存",
        "新建",
        "创建",
        "删除",
        "改",
        "移动",
        "复制",
        "下载",
        "上传",
        "天气",
        "翻译",
        "总结",
        "读一下",
        "搜索",
        "搜一下",
    ]
    .iter()
    .any(|c| t.contains(c))
    {
        return None;
    }
    if !t.contains("目录") && !t.contains("工作区") && !t.contains('下') {
        return None;
    }

    let head = if let Some(i) = t.find("目录") {
        &t[..i]
    } else if let Some(i) = t.find("下有哪些") {
        &t[..i]
    } else if let Some(i) = t.find("下有什么") {
        &t[..i]
    } else if t.contains("工作区") || t.contains("根目录") || t.contains("当前目录") {
        ""
    } else {
        return None;
    };
    let cleaned = strip_city_noise(head);
    if cleaned.is_empty()
        || ["工作区", "工作", "当前", "根", "这里", "本目录"].contains(&cleaned.as_str())
    {
        return Some(".".into());
    }
    // 路径不能长成一句需求，也不该带命令词
    if cleaned.chars().count() > 40
        || ["帮", "请", "查", "看", "写", "改", "删"]
            .iter()
            .any(|c| cleaned.contains(c))
    {
        return None;
    }
    Some(cleaned)
}

/// 返回 `None` = 不是今天天气；`Some(None)` = 问今天但没点名城市；
/// `Some(Some(city))` = 点名了城市。
fn fast_weather_city(input: &str) -> Option<Option<String>> {
    let t = input.trim();
    let has_weather = ["天气", "下雨", "气温", "冷不冷", "穿什么"]
        .iter()
        .any(|c| t.contains(c));
    if !has_weather {
        return None;
    }
    // weather.today 只查今天；"明天/未来/预报"和多步组合留给原拆解。
    if [
        "明天",
        "后天",
        "未来",
        "下周",
        "这周",
        "预报",
        "写",
        "保存",
        "整理",
        "发送",
        "邮件",
        "目录",
        "文件",
        "读一下",
        "搜索",
        "搜一下",
    ]
    .iter()
    .any(|c| t.contains(c))
    {
        return None;
    }
    let cuts = ["天气", "下雨", "气温", "冷不冷", "穿什么"];
    let at = cuts.iter().filter_map(|c| t.find(c)).min()?;
    let cleaned = strip_city_noise(&t[..at]);
    if cleaned.is_empty()
        || ["今天", "今日", "现在", "当前", "会", "要", "会不会"].contains(&cleaned.as_str())
        || cleaned.contains('会')
        || cleaned.chars().count() > 8
    {
        return Some(None);
    }
    Some(Some(cleaned))
}

/// 用户是不是在**否定上一轮的结果**（返工要求，而不是一句闲聊）。
///
/// 只认短句 + 明确的否定/不足口吻。宁可不命中，也别把"谢谢你"这种
/// 误判成返工 —— 那会让每一句客套话都重新跑一遍工具。
fn is_correction(input: &str) -> bool {
    let t = input.trim();
    if t.is_empty() || t.chars().count() > 40 {
        return false;
    }
    const NEG: [&str; 14] = [
        "不是", "不对", "不行", "没有", "没给", "缺少", "不够", "太简单", "太简", "只是",
        "我要的是", "重做", "再来一次", "还是没",
    ];
    NEG.iter().any(|k| t.contains(k))
}

fn is_smalltalk(input: &str) -> bool {    let t = input.trim();
    if t.is_empty() || t.chars().count() > 20 {
        return false;
    }
    // 带活的口吻一律不算闲聊
    let work = [
        "帮我",
        "请帮",
        "查",
        "搜",
        "写",
        "改",
        "做",
        "生成",
        "整理",
        "安装",
        "下载",
        "运行",
        "执行",
        "打开",
        "翻译",
        "总结",
        "记住",
        "记一下",
    ];
    if work.iter().any(|k| t.contains(k)) {
        return false;
    }
    if t.contains('/')
        || t.contains('\\')
        || t.contains("http")
        || t.chars().any(|c| c.is_ascii_digit())
    {
        return false;
    }
    const SOCIAL: [&str; 18] = [
        "你好",
        "您好",
        "在吗",
        "嗨",
        "哈喽",
        "hello",
        "hi",
        "谢谢",
        "多谢",
        "再见",
        "晚安",
        "早安",
        "早上好",
        "晚上好",
        "你是谁",
        "你叫什么",
        "你的名字",
        "介绍一下你",
    ];
    SOCIAL.iter().any(|k| t.to_lowercase().contains(k))
}

/// 用户有没有**明确**让我记东西。
fn asks_to_remember(input: &str) -> bool {
    let t = input.trim();
    [
        "记住",
        "记一下",
        "记下来",
        "帮我记",
        "别忘了",
        "以后都",
        "以后按",
    ]
    .iter()
    .any(|c| t.contains(c))
}

/// 把模型给的 `remember[]` 洗干净。**任何一条不合格只丢这条，不丢整张图**。
///
/// 判定分三层：
/// 1. kind 认不出来 → 丢（不猜它是环境还是项目，猜错就是长期错误前提）；
/// 2. 正文过不了 `memory::vet`（空/超长/一次性语境）→ 丢；
/// 3. 超过一轮条数上限 → 截断，并在日志里留一句。
fn clean_remember(raws: Vec<RawMemory>) -> Vec<MemoryDraft> {
    let mut out: Vec<MemoryDraft> = Vec::new();
    for raw in raws {
        let Some(kind) = raw.kind.as_deref().and_then(memory::FactKind::parse) else {
            tracing::debug!("丢弃一条 remember：kind 缺失或认不出（{:?}）", raw.kind);
            continue;
        };
        let Some(text) = raw.text.as_deref() else {
            continue;
        };
        let text = match memory::vet(text) {
            Ok(t) => t,
            Err(r) => {
                tracing::debug!("丢弃一条 remember：{}（原文：{}）", r.reason(), text);
                continue;
            }
        };
        let why = raw
            .why
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(60).collect::<String>())
            .unwrap_or_else(|| "模型未给理由".into());
        out.push(MemoryDraft { kind, text, why });
    }
    if out.len() > memory::MAX_REMEMBER_PER_TURN {
        tracing::warn!(
            "一轮给了 {} 条 remember，按上限只收前 {} 条",
            out.len(),
            memory::MAX_REMEMBER_PER_TURN
        );
        out.truncate(memory::MAX_REMEMBER_PER_TURN);
    }
    out
}

/// 用户写明的、可机械校验的格式要求。拆解器经常把这类话吃掉，
/// 补回任务 goal 里，运行时才能据此校验/重排。
/// 用户直接列出来的条目，例如"三条待办：买牛奶、写周报、修登录 bug"。
/// 拆解器经常把它概括成"三条待办"，模型再编一套自己的，跨文件就对不上。
fn explicit_list(input: &str) -> Option<String> {
    let (start, plen) = if let Some(i) = input.find("待办：") {
        (i, "待办：".len())
    } else {
        (input.find("待办:")?, "待办:".len())
    };
    let rest = &input[start + plen..];
    let cut = rest
        .find(|c| matches!(c, '（' | '(' | '。' | '；' | ';'))
        .unwrap_or(rest.len());
    let items = rest[..cut].trim();
    if items.contains('、') || items.contains('，') || items.contains(',') {
        Some(items.trim_end_matches(['。', '；', ';']).to_string())
    } else {
        None
    }
}

fn format_hints(input: &str) -> (Option<String>, Option<String>) {
    let mut line = None;
    let exact = match Regex::new(r"正好\s*(?:\d+|[一二三四五六七八九十两])\s*个?要点")
    {
        Ok(r) => r,
        Err(_) => return (None, None),
    };
    if let Some(m) = exact.find(input) {
        line = Some(format!("{}，每个要点一行", m.as_str()));
    } else if let Ok(exact2) =
        Regex::new(r"(?:\d+|[一二三四五六七八九十两])\s*条(?:待办|事项|要点)")
    {
        if let Some(m) = exact2.find(input) {
            line = Some(format!("{}，每条一行", m.as_str()));
        }
    }
    let t = input.to_lowercase();
    if Regex::new(r"(?:用|以)\s*[\-*]\s*开头")
        .map(|re| re.is_match(input))
        .unwrap_or(false)
    {
        line = Some(match line {
            Some(s) if !s.contains("开头") => format!("{s}，用 - 开头"),
            Some(s) => s,
            None => "每条一行，用 - 开头".to_string(),
        });
    }
    let json =
        (t.contains("json") && (t.contains("数组") || t.contains("array")) && t.contains("字符串"))
            .then(|| "JSON 数组，每项一个字符串".to_string());
    (line, json)
}
fn file_paths(text: &str) -> Vec<String> {
    let re = Regex::new(r"[\p{Han}A-Za-z0-9_\-./\\]+\.(?:md|txt|json|csv|html|htm|toml|ya?ml|log)")
        .expect("文件路径正则写错了");
    let mut out: Vec<String> = re
        .find_iter(text)
        .map(|m| m.as_str().trim_start_matches("./").to_string())
        .collect();
    out.sort();
    out.dedup();
    out
}

fn has_file_path(text: &str) -> bool {
    !file_paths(text).is_empty()
}

/// 纯建目录的任务（没有文件落点）。这类任务没有 mkdir 工具，必然是空转；
/// 但"列出目录""读取目录"不是建目录，不能一起丢掉 —— 真机踩到过：
/// 一句"先列目录、再读文件、再查天气"，列目录那条因为带"目录"被静默删了。
fn wants_directory_creation(text: &str) -> bool {
    text.contains("目录")
        && !has_file_path(text)
        && ["创建", "新建", "建立", "建一个", "建个", "mkdir", "建好"]
            .iter()
            .any(|k| text.contains(k))
}

/// 用户这句话点名的落盘目标。裸文件名会结合"在 notes 下"这类方位词补全，
/// 因为任务目标里必须出现一个可解析的相对路径，运行时才能核对文件在不在。
fn target_file_for_input(input: &str) -> Option<String> {
    if !wants_file_write(input) { return None; }
    let paths = file_paths(input);
    if paths.len() != 1 {
        return None;
    }
    let p = paths[0].clone();
    if p.contains('/') || p.contains('\\') {
        return Some(p);
    }
    // “在 main 下新建 notes 目录，再在里面写 tb-hello.txt”这类两层目录：
    // 只抓第一个“在 main 下”会得到 main/tb-hello.txt，文件落点就错了。
    // 先把父目录 + 新建子目录拼起来，且只在文件名出现在子目录之后才算。
    let nested = Regex::new(
        r"在\s*([\p{Han}A-Za-z0-9_.\-]+)\s*下[^。；;]{0,20}(?:新建|创建)\s*([\p{Han}A-Za-z0-9_.\-]+)\s*目录",
    )
    .expect("嵌套目录正则写错了");
    if let Some(c) = nested.captures(input) {
        let parent = c.get(1)?.as_str().trim_matches('/').trim_matches('\\');
        let child = c.get(2)?.as_str().trim_matches('/').trim_matches('\\');
        return Some(format!("{parent}/{child}/{p}"));
    }
    let dir_re = Regex::new(r"在\s*([\p{Han}A-Za-z0-9_\-./\\]+)\s*下").expect("目录正则写错了");
    if let Some(c) = dir_re.captures(input) {
        let dir = c.get(1)?.as_str().trim_matches('/').trim_matches('\\');
        return Some(format!("{dir}/{p}"));
    }
    Some(p)
}

/// 用户这句话是否在要"此刻的外部事实"。只用于兜底，不做完整意图识别。
fn looks_live(input: &str) -> bool {
    [
        "天气", "下雨", "气温", "预报", "新闻", "实时", "最新", "股价", "汇率", "比分", "航班",
        "热搜",
    ]
    .iter()
    .any(|k| input.contains(k))
}

/// 用户这句话是不是「学一下 X 技能，然后帮我出一份」这种**复合意图**。
///
/// 真机（run_01a23db…）：用户给了精确技能路径 + 「学一下…然后帮我出一份」，
/// 拆解器只拆出「列出 .workbuddy/skills 目录结构」一个探索任务，"出一份"
/// 整个丢了。主助理照着这个标题列了 84 项目录、读了 SKILL.md，交了一份
/// 「技能学习摘要」就收工 —— 用户要的那份成品从来没被要求产出过。
///
/// 「学」是手段，「出成品」才是目的。这里只判定意图，改写交给
/// [`LlmPlanner::fix_skill_learning_delivery`] 做机械兜底，不指望小模型自觉。
fn wants_skill_then_delivery(input: &str) -> bool {
    let learns = [
        "学一下", "学学", "学下", "学习一下", "学一下这个", "照着技能", "按这个技能", "按该技能",
    ];
    let delivers = [
        "出一份", "帮我出", "生成一份", "写一份", "做一份", "来一份", "产出一份", "给我一份",
    ];
    let learns = learns.iter().any(|k| input.contains(k))
        || (input.contains("技能") && input.contains("学"));
    learns && delivers.iter().any(|k| input.contains(k))
}

/// 标题看起来是"探索/了解"，而不是"产出成品"。
/// 只用于复合意图的兜底：这类任务里探索是过程，不该占住任务标题。
fn is_explore_title(title: &str) -> bool {
    let produce = ["生成", "产出", "写出", "撰写", "做一份", "出一份", "交付", "制作"];
    if produce.iter().any(|k| title.contains(k)) {
        return false;
    }
    [
        "列出", "列一下", "查看", "浏览", "读取", "读一下", "了解", "结构", "目录", "学习", "阅读",
    ]
    .iter()
    .any(|k| title.contains(k))
}

/// 从用户输入里抠出技能目录的绝对路径（`...\skills\daily-news`），
/// 让执行器直接读它，而不是先列 skills 父目录。没有绝对路径就返回 None。
fn skill_dir_from_input(input: &str) -> Option<String> {
    let re = Regex::new(r"(?i)([A-Za-z]:[\\/][^\s,，。；;]*?[\\/]skills?[\\/]([^\s,，。；;]+))")
        .ok()?;
    re.captures(input).map(|c| {
        c.get(1)
            .unwrap()
            .as_str()
            .trim_end_matches(['.', '。', ',', '，'])
            .to_string()
    })
}

/// 任务目标是不是"告诉用户我查不到"。这类交付在实时任务里必须被改写：
/// 用户要的是结果，不是能力声明。
fn is_refusal_goal(goal: &str) -> bool {
    [
        "无法获取",
        "无法查询",
        "无法回答",
        "不能获取",
        "无法联网",
        "没有接入",
        "告知用户无法",
        "建议用户使用",
        "建议用户前往",
        "语言模型",
        "能力限制",
    ]
    .iter()
    .any(|k| goal.contains(k))
}

/// 任务文本是不是"要往工作区写一个文件"。只看有后缀的路径 + 写动作，
/// 避免把"写一段说明交给用户"也改派给文件助手。
fn wants_file_write(text: &str) -> bool {
    has_file_path(text) && !crate::core::capabilities::forbids_file_changes(text)
        && crate::core::capabilities::positive_action(text, &[
            "创建", "新建", "写入", "保存", "修改", "写到", "写进", "写一份", "写一个", "写 ", "生成", "导出", "另存为",
        ])
}

/// 这件事除了写文件，还要不要联网/跑命令。
///
/// 文件助手只有 `web.search`，没有 `http.get`；搜到摘要却无法打开原文核对，
/// 真机 T05 就卡在这里 —— 搜到了微软下载首页，写出来却是「没有明确日期」。
/// 主助理工具最全（搜索 + 抓网页 + shell + 写文件），组合任务应该给它。
fn needs_external_tools(text: &str) -> bool {
    [
        "搜索",
        "查询",
        "查一下",
        "查下",
        "最新",
        "新闻",
        "天气",
        "网页",
        "网址",
        "http://",
        "https://",
        "运行",
        "命令行",
        "shell",
        "python",
        "下载",
        "来源",
    ]
    .iter()
    .any(|k| text.contains(k))
}

fn normalize(
    raws: Vec<RawTask>,
    rationale: Option<String>,
    remembers: Vec<RawMemory>,
) -> PlanDraft {
    // 目录单独建一步是空转：`fs.write` 现在会自动创建父目录，也没有
    // mkdir 工具。真机 S5 里模型拆出"创建工作区目录"，三次都做不成，
    // 后面两个写文件的任务全被它的依赖卡死。纯建目录的任务直接丢掉，
    // 引用它的依赖在下面按"找不到 key"自然清掉。
    let raws: Vec<RawTask> = raws
        .into_iter()
        .filter(|r| {
            let text = format!(
                "{} {}",
                r.title.as_deref().unwrap_or(""),
                r.goal.as_deref().unwrap_or("")
            );
            !wants_directory_creation(&text)
        })
        .collect();
    // 第一轮：定 key（清洗 + 去重）。必须先把 key 定死，
    // 后面所有 deps 才能安全地按"原始 key → 新 key"重映射
    let mut seen: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut keys: Vec<String> = Vec::with_capacity(raws.len());
    for (i, r) in raws.iter().enumerate() {
        let base = sanitize_key(r.key.as_deref().unwrap_or(""));
        let base = if base.is_empty() {
            format!("t{}", i + 1)
        } else {
            base
        };
        let n = seen.entry(base.clone()).or_insert(0);
        keys.push(if *n == 0 {
            base.clone()
        } else {
            format!("{base}_{}", *n + 1)
        });
        *n += 1;
    }

    // 原始 key → 新 key，供 deps 重映射。大小写不敏感，模型常写 "Research" 引用 "research"
    let mut alias: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (i, r) in raws.iter().enumerate() {
        if let Some(k) = r.key.as_deref() {
            alias.insert(k.trim().to_lowercase(), keys[i].clone());
        }
        alias.insert(keys[i].clone(), keys[i].clone());
    }

    let tasks = raws
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let key = keys[i].clone();
            let goal = r.goal.as_deref().unwrap_or("").trim().to_string();
            let title = r
                .title
                .as_deref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if goal.is_empty() {
                        key.clone()
                    } else {
                        goal.chars().take(18).collect()
                    }
                });

            let mut deps: Vec<String> = Vec::new();
            for d in r.deps.as_deref().unwrap_or(&[]) {
                let d = d.trim().to_lowercase();
                if let Some(mapped) = alias.get(&d) {
                    if mapped != &key && !deps.contains(mapped) {
                        deps.push(mapped.clone());
                    }
                }
                // 引用了不存在的 key 就丢掉：这是可机械纠正的笔误，
                // 留着只会让 validate 报"悬空依赖"，白烧一轮
            }

            let assignee = r
                .assignee
                .as_deref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(|s| normalize_assignee(&s))
                .unwrap_or_else(|| format!("worker{}", i + 1));

            // 验收标准要能追溯到"这个任务到底要什么"，所以把标题+目标一起传下去：
            // 没有上下文的 `containsAll:remember` 这种口令词，模型编得出来，
            // 交付永远也满足不了，只能被反复打回到升级人工。
            let ctx = format!("{} {}", title, goal);
            TaskDraft {
                key,
                title,
                goal,
                assignee: AgentId::from_raw(assignee),
                deps,
                acceptance: clean_acceptance(r.acceptance.as_deref().unwrap_or(&[]), &ctx),
            }
        })
        .collect();

    PlanDraft {
        rationale: rationale
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "模型未给出拆解理由".into()),
        tasks,
        remember: clean_remember(remembers),
    }
}

/// `agent:researcher` / `Researcher` / ` researcher ` → `researcher`
fn normalize_assignee(s: &str) -> String {
    s.trim()
        .trim_start_matches("agent:")
        .trim()
        .to_lowercase()
        .replace(' ', "-")
}

fn sanitize_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else if ch.is_whitespace() {
            out.push('_');
        }
        // 中文等非 ASCII 字符直接丢弃：key 会进 JSON、进依赖表，
        // 保持 ASCII 才能保证各端比较时不会因为编码规范化差异对不上
    }
    out.trim_matches('_').to_string()
}

/// 清洗验收标准。
///
/// 判据只有一条：**这条规则如果交给 `evaluate_hard_rule` 会不会必然失败**。
/// 会必然失败的规则必须在这里剔除 —— 留下它 = 这个任务永远交不了活 =
/// 三次打回后升级人工，而人看到的原因会是"硬校验未过"，根本查不到源头。
///
/// `ctx` 是这个任务的标题 + 目标，用来判断硬规则**有没有事实依据**。
/// C1 真机踩过的原案：查"游戏装在哪个盘"，拆解器给了
/// `containsAll:remember` —— 模型把"你得像记住那样回答"误当成了交付要求。
/// 这类词在任务文本里根本不存在，交付永远写不出来，必须在落库前就丢掉。
fn clean_acceptance(raws: &[RawCriterion], ctx: &str) -> Vec<AcceptanceCriterion> {
    let mut out = Vec::new();
    // 同一条规则被写两遍不算两条闸门，反而会让同一个问题扣两次分
    let mut seen: Vec<String> = Vec::new();

    for (i, c) in raws.iter().enumerate() {
        let id =
            c.id.as_deref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("c{}", i + 1));
        let check = c.check.as_deref().unwrap_or("").trim().to_string();
        if check.is_empty() {
            continue;
        }
        let kind = c.kind.as_deref().unwrap_or("soft").trim().to_lowercase();

        if kind == "hard" {
            if let Some(fixed) = fix_hard_rule(&check) {
                if let Some(vetted) = vet_hard_rule(&fixed, ctx) {
                    if seen.contains(&vetted) {
                        continue;
                    }
                    seen.push(vetted.clone());
                    out.push(AcceptanceCriterion::hard(&id, vetted));
                }
            }
            // 修不好 / 没依据就丢掉，不猜
            continue;
        }

        let weight = c.weight.unwrap_or(1.0).clamp(0.1, 5.0);
        out.push(AcceptanceCriterion::soft(&id, check, weight));
    }

    // 一条都不剩 → 这个任务没有任何验收闸门，等于交什么收什么。
    // 补一条永远可判的 soft 兜底，比"无标准"强，也比编一条硬规则诚实。
    if out.is_empty() {
        out.push(AcceptanceCriterion::soft(
            "default",
            "交付内容直接回应任务目标，不含未标明的推断",
            1.0,
        ));
    }
    out
}

/// 硬规则的**语义**体检：格式对了，未必交付得出来。
///
/// 只处理两种"必然失败且一眼可查"的情况，不做过度修剪：
/// - `containsAll` 里的 ASCII 词在任务文本里根本没出现过（`remember` 那类口令词）；
/// - 阈值大到正常交付不可能满足（`minChars:9999`）。
fn vet_hard_rule(rule: &str, ctx: &str) -> Option<String> {
    let (head, arg) = rule.split_once(':').unwrap_or((rule, ""));
    let haystack = ctx.to_lowercase();
    match head {
        "minChars" | "minItems" => {
            let n: usize = arg.parse().ok()?;
            // `minItems` 数的是交付物/产出物条数，不是正文里的要点条数。
            // 真机 S4：用户要"正好 3 个要点"，模型生成了 `minItems:3`，
            // 任务只写一个 brief.md（1 个产出物），三次都被硬规则打回。
            // 这类要求交给运行时的格式校验，硬规则丢掉。
            if head == "minItems"
                && ["要点", "每条", "每行", "待办", "条"]
                    .iter()
                    .any(|k| haystack.contains(k))
            {
                tracing::debug!("丢弃硬规则 {rule}：minItems 不是正文条数");
                return None;
            }
            // 用户要"一句话结论 + 来源链接"时，交付就是一段正文，没有 artifacts。
            // 真机：单条事实查询被塞了 `minItems:2`，连续三轮判"产出物 0 项"，
            // 最后升级人工 —— 答案对不对根本没被看见。
            if head == "minItems"
                && [
                    "一句话",
                    "一条结论",
                    "单条",
                    "一个结论",
                    "只回答",
                    "只给出",
                    "只输出",
                    "只列",
                    "不要写文件",
                    "不要生成文件",
                ]
                .iter()
                .any(|k| haystack.contains(k))
                && !["多个文件", "多份", "清单", "列表", "表格"]
                    .iter()
                    .any(|k| haystack.contains(k))
            {
                tracing::debug!("丢弃硬规则 {rule}：单条结论/只回答不需要 artifacts 数量");
                return None;
            }
            if head == "minItems"
                && [
                    "列",
                    "回答",
                    "告诉",
                    "查一下",
                    "搜索",
                    "找",
                    "推荐",
                    "总结",
                    "说明",
                ]
                .iter()
                .any(|k| haystack.contains(k))
                && ![
                    "写",
                    "保存",
                    "生成",
                    "导出",
                    "文件",
                    "交付",
                    "产出",
                    "artifacts",
                    "附件",
                    "表格",
                ]
                .iter()
                .any(|k| haystack.contains(k))
            {
                // 没有落盘/产出物线索的“列三个/给我三条”，交付就是正文。
                // 拿 artifacts 数量当硬规则，会把一条正确答案连续打回三次。
                tracing::debug!("丢弃硬规则 {rule}：任务没有产出物，minItems 不适用");
                return None;
            }
            let cap = if head == "minChars" {
                MAX_MIN_CHARS
            } else {
                MAX_MIN_ITEMS
            };
            if n == 0 || n > cap {
                tracing::debug!("丢弃硬规则 {rule}：阈值超出可信区间（上限 {cap}）");
                return None;
            }
            Some(rule.to_string())
        }
        "match" => {
            // 验收正则是在**交付正文**上跑，不是在文件内容的第一行跑。
            // 拆解器常把"文件内容两行：第一行数量、第二行大小"写成
            // `match:^\d+\n\d+$`：文件确实写对了，summary 里也附了正文，
            // 但 `^...$` 只认整段开头结尾，于是必然判失败并反复审批。
            // 去掉首尾锚点，让它能在"文件内容：\n6\n12768"里命中。
            let mut pat = arg;
            if let Some(p) = pat.strip_prefix('^') {
                pat = p;
            }
            if let Some(p) = pat.strip_suffix('$') {
                pat = p;
            }
            if pat.is_empty() {
                tracing::debug!("丢弃硬规则 {rule}：去掉锚点后正则为空");
                return None;
            }
            if pat != arg {
                return Some(format!("match:{pat}"));
            }
            // 拆解器会照抄 JSON 片段：`"features":["files","search","shell"]`。
            // 在正则里 `[...]` 是字符组，不是字面量数组，整条规则必然匹配不上。
            // 真机 T02 就是这样连续三次判“合法 JSON 不合格”。
            let escaped = escape_json_array_brackets(pat);
            if escaped != pat {
                tracing::debug!("转义 match 里的 JSON 数组括号：{rule}");
                return Some(format!("match:{escaped}"));
            }
            // 拆解器有时把一句自然语言要求直接塞进 match：
            // “match:notes/tb-hello.txt 内容为 hello”。它是合法正则，
            // 但交付正文里永远不会出现这个整句，任务必然三次打回。
            // 带空格、带中文、又没有正则元字符的，降级成关键词校验。
            let has_space = pat.split_whitespace().count() > 1;
            let has_cjk = pat.chars().any(|c| !c.is_ascii());
            let has_meta = pat.chars().any(|c| {
                matches!(
                    c,
                    '\\' | '[' | ']' | '(' | ')' | '{' | '}' | '|' | '+' | '*' | '?' | '^' | '$'
                )
            });
            if has_space && has_cjk && !has_meta {
                let hay = ctx.to_lowercase();
                let words: Vec<String> = pat
                    .split_whitespace()
                    .map(str::trim)
                    .filter(|w| w.chars().count() >= 2 && hay.contains(&w.to_lowercase()))
                    .map(str::to_string)
                    .collect();
                if words.is_empty() {
                    tracing::debug!(
                        "丢弃硬规则 {rule}：这不是可命中的正则，任务文本里也没有可用关键词"
                    );
                    return None;
                }
                tracing::debug!("把自然语言 match 降级为 containsAll：{rule}");
                return Some(format!("containsAll:{}", words.join("|")));
            }
            Some(rule.to_string())
        }
        "containsAll" => {
            let words: Vec<String> = arg
                .split('|')
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .filter(|w| {
                    // **任何词都得真的出现在任务文本里**，中文也一样。
                    // 之前中文词一律放行，理由是"可能是对目标的概括"；真机代价是：
                    // 拆解器照抄 prompt 里的示例 `来源|口径`，而任务只是"查今天天气"，
                    // 交付里永远不会有"口径"两个字 → 三次硬校验打回，天气答对了也判 0 交付。
                    haystack.contains(&w.to_lowercase())
                })
                .filter(|w| {
                    // 真机踩过：模型把一整句要求塞进 containsAll ——
                    // "index.md 包含三条以 - 开头的待办事项|且每条占一行"。
                    // 交付里永远不会出现这句话，任务必然三次打回。
                    // 只收短词：无空格、无句读、不像一条指令。
                    let bad_punct = w.chars().any(|c| {
                        matches!(c, '，' | '。' | '；' | '、' | '！' | '？' | ',' | '.' | ';')
                    });
                    let instruction = [
                        "且",
                        "并",
                        "然后",
                        "要求",
                        "必须",
                        "包含",
                        "作为",
                        "其中",
                        "是一个",
                    ]
                    .iter()
                    .any(|k| w.contains(k));
                    let too_long = w.chars().count() > 20;
                    let has_space = w.split_whitespace().count() > 1;
                    !bad_punct && !instruction && !too_long && !has_space
                })
                .map(str::to_string)
                .collect();
            if words.is_empty() {
                tracing::debug!("丢弃硬规则 {rule}：词在任务文本里不存在（{ctx}）");
                return None;
            }
            Some(format!("containsAll:{}", words.join("|")))
        }
        _ => Some(rule.to_string()),
    }
}

/// 把正则里“看起来像 JSON 数组”的 `["a","b"]` 转成字面量 `\["a","b"\]`。
/// 只处理 `[` 紧跟 `"` 且自身未转义的片段，正常的字符组 `[a-z]` 不受影响。
fn escape_json_array_brackets(pat: &str) -> String {
    let chars: Vec<char> = pat.chars().collect();
    let mut out = String::with_capacity(pat.len());
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '['
            && i + 1 < chars.len()
            && chars[i + 1] == '"'
            && (i == 0 || chars[i - 1] != '\\')
        {
            out.push_str("\\[");
            i += 1;
            // 找到匹配的 `]`，把它也当字面量
            let mut j = i;
            while j < chars.len() && chars[j] != ']' {
                j += 1;
            }
            if j < chars.len() {
                let inner: String = chars[i..j].iter().collect();
                out.push_str(&inner);
                out.push_str("\\]");
                i = j + 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// `minChars` 上限：正常交付（报告/文档）几千字常见，但 3000 已覆盖真实场景；
/// 再大基本是模型把"要写多少"误读成了验收阈值。
const MAX_MIN_CHARS: usize = 3000;
/// `minItems` 上限：产出物 12 条已经很多，20 条以上只会逼模型凑数。
const MAX_MIN_ITEMS: usize = 12;

/// 尝试把模型的写法纠正成 `evaluate_hard_rule` 认识的形式；纠不了返回 None。
fn fix_hard_rule(check: &str) -> Option<String> {
    let (head, arg) = match check.find(':') {
        Some(i) => (
            check[..i].trim().to_lowercase(),
            check[i + 1..].trim().to_string(),
        ),
        None => (check.trim().to_lowercase(), String::new()),
    };
    if !HARD_RULES.contains(&head.as_str()) {
        return None;
    }
    match head.as_str() {
        "nonempty" => Some("nonempty".into()),
        "minchars" | "minitems" => {
            let n: usize = arg.parse().ok()?;
            if n == 0 {
                return None;
            }
            let canon = if head == "minchars" {
                "minChars"
            } else {
                "minItems"
            };
            Some(format!("{canon}:{n}"))
        }
        "containsall" => {
            let words = arg.replace('，', "|").replace(',', "|");
            let words: Vec<&str> = words
                .split('|')
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .collect();
            if words.is_empty() {
                return None;
            }
            Some(format!("containsAll:{}", words.join("|")))
        }
        "match" => {
            // 正则编译不过的话，这条规则会永远失败，必须在这里拦下
            Regex::new(&arg).ok()?;
            Some(format!("match:{arg}"))
        }
        _ => None,
    }
}

/* ================================================================== *
 * 测试
 * ================================================================== */

#[cfg(test)]
mod tests {
    use super::*;

    /// 只关心"图"的测试走这里：拿到的是追问就直接判失败，
    /// 免得一个本该出图的用例悄悄变成"哦它只是问了一句"却仍然通过
    fn plan_of(raw: &str) -> PlanDraft {
        match parse_plan(raw).expect("解析失败") {
            PlanStep::Tasks(d) => d,
            PlanStep::Ask(q) => panic!("期望任务图，实际是追问：{}", q.question),
        }
    }

    #[test]
    fn skill_learning_plus_delivery_restores_the_deliverable() {
        // 真机 run_01a23db… 的拆解结果：用户要「学技能 + 出一份」，
        // 图里只有一条「列出 .workbuddy/skills 目录结构」，验收只有 nonempty。
        let input = r"C:\Users\example\.workbuddy\skills\daily-news,你学一下这个技能.然后帮我出一份";
        let mut draft = PlanDraft {
            rationale: "先列出 skills 目录，然后阅读 daily-news".into(),
            tasks: vec![TaskDraft {
                key: "explore".into(),
                title: "列出 .workbuddy/skills 目录结构".into(),
                goal: format!("用户原话：{input}"),
                assignee: AgentId::from_raw("main"),
                deps: Vec::new(),
                acceptance: vec![AcceptanceCriterion::hard("r1", "nonempty")],
            }],
            remember: Vec::new(),
        };
        LlmPlanner::fix_skill_learning_delivery(&mut draft, input);
        let t = &draft.tasks[0];
        assert!(t.title.contains("产出成品"), "标题必须改成交付型：{}", t.title);
        assert!(t.goal.contains("SKILL.md"), "goal 要指向技能文档：{}", t.goal);
        assert!(
            t.goal.contains("实际产出一份成品"),
            "goal 必须要求出成品：{}",
            t.goal
        );
        assert!(
            t.goal.contains("不要列它的父目录"),
            "goal 必须明确禁止列父目录，否则模型又会去列 84 项：{}",
            t.goal
        );
        // 验收从 nonempty 升级成真的要产出成品
        assert!(
            t.acceptance.iter().any(|a| a.check == "minChars:400"),
            "验收应要求成品篇幅：{:?}",
            t.acceptance
        );
        assert!(
            !t.acceptance.iter().any(|a| a.check == "nonempty"),
            "nonempty 会让技能摘要蒙混过关"
        );
    }

    #[test]
    fn two_step_skill_graph_is_left_alone() {
        // 正常的两步图（读技能 → 写日报）不应被兜底改写。
        let input = "学一下 daily-news 技能，然后帮我出一份日报";
        let mut draft = PlanDraft {
            rationale: String::new(),
            tasks: vec![
                TaskDraft {
                    key: "read".into(),
                    title: "读取技能文档".into(),
                    goal: "读 SKILL.md".into(),
                    assignee: AgentId::from_raw("main"),
                    deps: Vec::new(),
                    acceptance: vec![AcceptanceCriterion::hard("r1", "nonempty")],
                },
                TaskDraft {
                    key: "write".into(),
                    title: "按技能规范生成今日日报".into(),
                    goal: "产出成品".into(),
                    assignee: AgentId::from_raw("main"),
                    deps: vec!["read".into()],
                    acceptance: vec![AcceptanceCriterion::hard("r2", "minChars:400")],
                },
            ],
            remember: Vec::new(),
        };
        LlmPlanner::fix_skill_learning_delivery(&mut draft, input);
        assert_eq!(draft.tasks[1].title, "按技能规范生成今日日报");
        assert_eq!(draft.tasks[0].acceptance[0].check, "nonempty");
    }

    #[test]
    fn identical_goals_are_one_task_not_two_duplicate_approvals() {
        // 真机 T05：搜索 + 写入被拆成两条，goal 都是整句原话，结果搜了两次、
        // 写了两次、弹了两次审批。相同 goal 没有并行的意义。
        let raw = r#"{"tasks":[
            {"key":"search","title":"搜索","goal":"搜索并写入文件","assignee":"files","deps":[]},
            {"key":"write","title":"写入","goal":"搜索并写入文件","assignee":"files","deps":["search"],
             "acceptance":[{"id":"w1","kind":"hard","check":"nonempty"}]},
            {"key":"report","title":"汇报","goal":"告诉用户结果","assignee":"main","deps":["write"]}
        ]}"#;
        let mut d = plan_of(raw);
        LlmPlanner::collapse_duplicate_goals(&mut d);
        assert_eq!(d.tasks.len(), 2, "重复 goal 应合并成一条");
        let first = &d.tasks[0];
        assert_eq!(first.key, "search");
        assert!(
            first.acceptance.iter().any(|a| a.id == "w1"),
            "后一条的硬验收不能丢，否则永远无法判断文件真的非空"
        );
        assert_eq!(
            d.tasks[1].deps,
            vec!["search".to_string()],
            "依赖被删任务的下游必须改指向留下的任务"
        );
    }

    #[test]
    fn anchored_content_regex_is_relaxed_to_match_the_delivery_body() {
        let out = vet_hard_rule(r"match:^\d+\n\d+$", "统计 main 目录文件数和总大小")
            .expect("规则不该被整条丢掉");
        assert_eq!(out, r"match:\d+\n\d+");
        assert!(regex::Regex::new(out.strip_prefix("match:").unwrap())
            .unwrap()
            .is_match("文件内容：\n6\n12768"));
    }

    /// 档案里的名字/称呼/偏好必须真的进 prompt —— 否则"设置里改了称呼，
    /// 交付里还是叫「用户」"这种半截功能没人能发现。
    #[test]
    fn persona_shows_up_in_planner_prompt() {
        let cell = crate::core::persona::PersonaCell::load(std::env::temp_dir().join(format!(
            "tb-plan-persona-{}.json",
            uuid::Uuid::now_v7().simple()
        )));
        cell.update_identity(
            Some("小七".into()),
            Some("直接给结论，不寒暄".into()),
            Some("老板".into()),
            true,
            1_763_200_000_000,
        )
        .unwrap();
        cell.remember("讨厌解释性废话", "manual", 1_763_200_000_000)
            .unwrap();

        let backend = Arc::new(crate::core::llm::ScriptedBackend::new(vec![]));
        let p = LlmPlanner::new(backend, vec![]).with_persona(cell);
        let sys = p.system_prompt("", None);
        assert!(sys.contains("小七"), "名字没进 prompt");
        assert!(sys.contains("老板"), "称呼没进 prompt");
        assert!(sys.contains("讨厌解释性废话"), "记忆没进 prompt");
        assert!(
            sys.contains("拆图时要照着来"),
            "缺定位说明（会被当成'你就是说话的人'）"
        );
        // 没挂档案时保持原样，不能凭空冒出「」空名字
        let bare = LlmPlanner::new(
            Arc::new(crate::core::llm::ScriptedBackend::new(vec![])),
            vec![],
        );
        assert!(bare
            .system_prompt("", None)
            .contains("你是「主助理」的任务拆解模块"));
    }

    const GOOD: &str = r#"{
      "rationale": "先取证再成稿",
      "tasks": [
        {"key":"research","title":"取证","goal":"查清市场规模","assignee":"researcher","deps":[],
         "acceptance":[{"id":"r1","kind":"hard","check":"minItems:2"}]},
        {"key":"draft","title":"成稿","goal":"合成三段式","assignee":"writer","deps":["research"],
         "acceptance":[{"id":"d1","kind":"soft","check":"结论有材料支撑","weight":2}]}
      ]
    }"#;

    #[test]
    fn good_plan_parses_and_validates() {
        let p = plan_of(GOOD);
        assert_eq!(p.tasks.len(), 2);
        assert_eq!(p.tasks[1].deps, vec!["research".to_string()]);
        p.validate().unwrap();
        assert_eq!(p.waves().unwrap().len(), 2);
    }

    #[test]
    fn chinese_key_degrades_to_a_generated_one_instead_of_colliding() {
        // key 里全是非 ASCII 时清洗结果为空。此时必须补一个合法 key，
        // 而不是留下空字符串 —— 空 key 会让 "deps 引用不存在" 这类校验全部失灵
        let raw = r#"{"tasks":[{"key":"取 证!","title":"t","goal":"g","assignee":"researcher",
                       "deps":[],"acceptance":[{"kind":"hard","check":"nonempty"}]}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[0].key, "t1");
        p.validate().unwrap();
    }

    #[test]
    fn spaces_in_key_become_underscores() {
        let raw = r#"{"tasks":[{"key":"Research 1","title":"t","goal":"g","assignee":"x"}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[0].key, "research_1");
    }

    #[test]
    fn duplicate_keys_are_disambiguated() {
        let raw = r#"{"tasks":[
            {"key":"a","title":"1","goal":"g","assignee":"x","deps":[]},
            {"key":"a","title":"2","goal":"g","assignee":"y","deps":[]}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[0].key, "a");
        assert_eq!(p.tasks[1].key, "a_2");
    }

    #[test]
    fn dangling_dep_is_dropped_so_it_does_not_burn_a_round() {
        let raw =
            r#"{"tasks":[{"key":"a","title":"t","goal":"g","assignee":"x","deps":["ghost"]}]}"#;
        let p = plan_of(raw);
        assert!(p.tasks[0].deps.is_empty());
        p.validate().unwrap();
    }

    #[test]
    fn self_dep_is_removed() {
        let raw = r#"{"tasks":[{"key":"a","title":"t","goal":"g","assignee":"x","deps":["a"]}]}"#;
        let p = plan_of(raw);
        assert!(p.tasks[0].deps.is_empty());
    }

    #[test]
    fn dep_reference_is_case_insensitive() {
        let raw = r#"{"tasks":[
            {"key":"research","title":"1","goal":"g","assignee":"x","deps":[]},
            {"key":"draft","title":"2","goal":"g","assignee":"y","deps":["Research"]}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[1].deps, vec!["research".to_string()]);
    }

    #[test]
    fn hard_rule_casing_is_normalized() {
        let raw = r#"{"tasks":[{"key":"a","title":"t","goal":"g","assignee":"x","deps":[],
            "acceptance":[{"kind":"hard","check":"minchars:200"},
                          {"kind":"hard","check":"MINITEMS:3"}]}]}"#;
        let p = plan_of(raw);
        let checks: Vec<&str> = p.tasks[0]
            .acceptance
            .iter()
            .map(|c| c.check.as_str())
            .collect();
        assert_eq!(checks, vec!["minChars:200", "minItems:3"]);
    }

    #[test]
    fn sentence_shaped_contains_all_is_dropped() {
        // 真机原案：模型把两条要求各写成一句话塞进 containsAll，
        // 交付里不可能出现这句话，任务每次都被硬校验打回。
        let raw = r#"{"tasks":[{"key":"a","title":"t","goal":"g","assignee":"x","deps":[],
            "acceptance":[{"kind":"hard","check":"containsAll:index.md 包含三条以 - 开头的待办事项|且每条占一行"}]}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[0].acceptance.len(), 1, "坏规则应被剔除后补兜底");
        assert_eq!(p.tasks[0].acceptance[0].id, "default");
    }

    #[test]
    fn listing_a_directory_is_not_mistaken_for_creating_one() {
        // 真机（快路径修复前）：三件事的一句里，"列 main 目录"这条带“目录”、
        // 没有文件路径，被当成"创建目录"静默删掉，用户只看到天气一条。
        let raw = r#"{"tasks":[
            {"key":"list","title":"列 main 目录","goal":"列出 main 目录里的文件名","assignee":"main","deps":[]}
        ]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks.len(), 1, "列目录不是建目录，不能删");
    }

    #[test]
    fn directory_only_task_is_dropped_and_dependents_unblocked() {
        // 真机 S5：模型拆出"创建工作区目录"，没有 mkdir 工具，三次失败，
        // 后面写文件的任务全被依赖卡死。fs.write 会自己建父目录。
        let raw = r#"{"tasks":[
            {"key":"mkdir","title":"创建工作区目录","goal":"在工作区内创建 notes/todo 目录","assignee":"files","deps":[]},
            {"key":"write","title":"写入 index.md","goal":"把三条待办写入 notes/todo/index.md","assignee":"files","deps":["mkdir"]}
        ]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks.len(), 1, "纯建目录任务应被丢掉");
        assert!(p.tasks[0].deps.is_empty(), "依赖已丢弃的任务应自然解开");
    }

    #[test]
    fn min_items_on_bullet_count_is_dropped() {
        // 真机 S4：要"3 个要点"，模型生成 minItems:3 去数产出物，
        // 一个 brief.md 永远凑不够，三次硬规则打回。
        let raw = r#"{"tasks":[{"key":"a","title":"创建 brief.md","goal":"写入三条要点","assignee":"files","deps":[],
            "acceptance":[{"kind":"hard","check":"minItems:3"}]}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[0].acceptance[0].id, "default");
    }

    #[test]
    fn min_items_on_answer_only_search_is_dropped() {
        // 真机：搜索发布日期，用户要“只回答日期和来源链接”，拆解器却加
        // minItems:2 去数产出物，答案正确也连续三轮打回。
        let raw = r#"{"tasks":[{"key":"a","title":"查询发布日期","goal":"查询 Rust 1.85 发布日期，只回答日期和来源链接","assignee":"main","deps":[],
            "acceptance":[{"kind":"hard","check":"minItems:2"}]}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[0].acceptance[0].id, "default");
    }

    #[test]
    fn min_items_on_answer_only_list_is_dropped() {
        // 评测表发现的真机问题：用户要“列三个 GitHub 热点项目”，任务没有
        // 任何落盘/产出物线索，模型却加了 minItems:3 去数 artifacts，答复里
        // 明明有三个项目，硬校验仍判“产出物 0 项”，整轮 failed。
        let raw = r#"{"tasks":[{"key":"a","title":"GitHub 热点","goal":"查一下本周的 github 热点项目，列三个","assignee":"main","deps":[],
            "acceptance":[{"kind":"hard","check":"minItems:3"}]}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[0].acceptance[0].id, "default");
    }

    #[test]
    fn min_items_survives_when_the_task_really_writes_files() {
        // 反向护栏：真要多份产出物时不能把 minItems 一起丢掉。
        let raw = r#"{"tasks":[{"key":"a","title":"生成三份报告","goal":"把三份结论分别写入 notes/a.md、notes/b.md、notes/c.md","assignee":"files","deps":[],
            "acceptance":[{"kind":"hard","check":"minItems:3"}]}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[0].acceptance[0].check, "minItems:3");
    }

    #[test]
    fn unknown_hard_rule_is_dropped_instead_of_dooming_the_task() {
        // 未知规则在硬校验里是"必然失败"。留着它，这个任务就永远交不出活，
        // 而三次之后报出来的原因是"硬校验未过"，没人能追到是拆解器的锅
        let raw = r#"{"tasks":[{"key":"a","title":"t","goal":"g","assignee":"x","deps":[],
            "acceptance":[{"kind":"hard","check":"checkVibes:good"}]}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[0].acceptance.len(), 1);
        assert_eq!(
            p.tasks[0].acceptance[0].kind,
            crate::domain::entity::CriterionKind::Soft
        );
        assert_eq!(p.tasks[0].acceptance[0].id, "default");
    }

    #[test]
    fn bad_regex_is_dropped() {
        let raw = r#"{"tasks":[{"key":"a","title":"t","goal":"g","assignee":"x","deps":[],
            "acceptance":[{"kind":"hard","check":"match:([unclosed"}]}]}"#;
        let p = plan_of(raw);
        assert!(p.tasks[0]
            .acceptance
            .iter()
            .all(|c| c.kind != crate::domain::entity::CriterionKind::Hard));
    }

    #[test]
    fn invented_keyword_rule_is_dropped_instead_of_dooming_the_task() {
        // C1 真机原案：问"游戏装在哪个盘"，拆解器给出 containsAll:remember。
        // 交付里永远不会出现 remember，这条规则必然失败 → 只能一路打回。
        let raw = r#"{"tasks":[{"key":"lookup","title":"查询游戏安装位置",
            "goal":"根据记忆找出游戏装在哪个盘","assignee":"x","deps":[],
            "acceptance":[{"kind":"hard","check":"containsAll:remember"}]}]}"#;
        let p = plan_of(raw);
        assert!(
            p.tasks[0]
                .acceptance
                .iter()
                .all(|c| c.kind != crate::domain::entity::CriterionKind::Hard),
            "编造的关键词硬规则必须丢：{:?}",
            p.tasks[0].acceptance
        );
    }

    #[test]
    fn copied_prompt_example_rule_is_dropped() {
        // 真机 2026-11-17：拆解器照抄 prompt 示例，给"查今天天气"挂了
        // hard containsAll:来源|口径。交付里没有"口径"，三次打回后天气答对了
        // 也判「1 个任务 0 个交付」。中文词同样必须出现在任务文本里。
        let raw = r#"{"tasks":[{"key":"weather","title":"查询当前天气",
            "goal":"获取当前所在地的实时天气信息","assignee":"main","deps":[],
            "acceptance":[{"kind":"hard","check":"containsAll:来源|口径"}]}]}"#;
        let p = plan_of(raw);
        assert!(
            p.tasks[0]
                .acceptance
                .iter()
                .all(|c| c.kind != crate::domain::entity::CriterionKind::Hard),
            "任务里没写到的中文关键词也必须丢：{:?}",
            p.tasks[0].acceptance
        );
    }

    #[test]
    fn json_array_in_match_rule_is_escaped_to_literal() {
        // 真机 T02：拆解器把 JSON 数组写成正则字符组，导致合法 JSON 永远判失败。
        let raw = r#"{"tasks":[{"key":"config","title":"创建配置文件",
            "goal":"写入 tb-config.json，包含 name、version、features",
            "assignee":"files","deps":[],
            "acceptance":[{"kind":"hard","check":"match:.*\"name\":\"tokenbuddy\".*\"features\":[\"files\",\"search\",\"shell\"]"}]}]}"#;
        let p = plan_of(raw);
        let hard: Vec<&str> = p.tasks[0]
            .acceptance
            .iter()
            .filter(|c| c.kind == crate::domain::entity::CriterionKind::Hard)
            .map(|c| c.check.as_str())
            .collect();
        assert_eq!(hard.len(), 1);
        assert!(
            hard[0].contains(r#"\["files","search","shell"\]"#),
            "JSON 数组必须转成字面量：{}",
            hard[0]
        );
    }

    #[test]
    fn natural_language_match_rule_is_downgraded_to_keywords() {
        // 真机 T09：拆解器把一句自然语言塞进 match：
        // "notes/tb-hello.txt 内容为 hello"，交付正文永远不会出现整句，
        // 文件写对了也连续三次判失败。
        let raw = r#"{"tasks":[{"key":"notes","title":"创建 notes 目录并写入 tb-hello.txt",
            "goal":"在 main 下新建 notes 目录，再在里面写 tb-hello.txt，内容 hello",
            "assignee":"files","deps":[],
            "acceptance":[{"kind":"hard","check":"nonempty"},
                          {"kind":"hard","check":"match:notes/tb-hello.txt 内容为 hello"}]}]}"#;
        let p = plan_of(raw);
        let checks: Vec<&str> = p.tasks[0]
            .acceptance
            .iter()
            .filter(|c| c.kind == crate::domain::entity::CriterionKind::Hard)
            .map(|c| c.check.as_str())
            .collect();
        assert_eq!(checks, vec!["nonempty", "containsAll:hello"]);
    }

    #[test]
    fn keyword_that_really_appears_in_the_task_is_kept() {
        // 反向用例：词确实来自任务文本时不能误杀
        let raw = r#"{"tasks":[{"key":"a","title":"写 remember 的说明","goal":"解释 remember 字段怎么用",
            "assignee":"x","deps":[],
            "acceptance":[{"kind":"hard","check":"containsAll:remember|字段"}]}]}"#;
        let p = plan_of(raw);
        let checks: Vec<&str> = p.tasks[0]
            .acceptance
            .iter()
            .map(|c| c.check.as_str())
            .collect();
        assert!(
            checks.iter().any(|c| c.starts_with("containsAll:")),
            "{checks:?}"
        );
    }

    #[test]
    fn absurd_thresholds_are_dropped() {
        let raw = r#"{"tasks":[{"key":"a","title":"t","goal":"g","assignee":"x","deps":[],
            "acceptance":[{"kind":"hard","check":"minChars:9999"},
                          {"kind":"hard","check":"minItems:50"}]}]}"#;
        let p = plan_of(raw);
        assert!(
            p.tasks[0]
                .acceptance
                .iter()
                .all(|c| c.kind != crate::domain::entity::CriterionKind::Hard),
            "{:?}",
            p.tasks[0].acceptance
        );
    }

    #[test]
    fn duplicate_hard_rules_collapse_to_one_gate() {
        let raw = r#"{"tasks":[{"key":"a","title":"t","goal":"g","assignee":"x","deps":[],
            "acceptance":[{"kind":"hard","check":"minItems:2"},
                          {"kind":"hard","check":"MINITEMS:2"}]}]}"#;
        let p = plan_of(raw);
        let hard: Vec<&str> = p.tasks[0]
            .acceptance
            .iter()
            .filter(|c| c.kind == crate::domain::entity::CriterionKind::Hard)
            .map(|c| c.check.as_str())
            .collect();
        assert_eq!(hard, vec!["minItems:2"], "同一条规则只该有一道闸门");
    }

    #[test]
    fn missing_acceptance_gets_a_fallback() {
        let raw = r#"{"tasks":[{"key":"a","title":"t","goal":"g","assignee":"x"}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[0].acceptance.len(), 1);
    }

    #[test]
    fn agent_prefix_in_assignee_is_stripped() {
        let raw = r#"{"tasks":[{"key":"a","title":"t","goal":"g","assignee":"agent:Writer"}]}"#;
        let p = plan_of(raw);
        assert_eq!(p.tasks[0].assignee, AgentId::from_raw("writer"));
    }

    #[test]
    fn empty_goal_is_rejected_by_validate_not_silently_accepted() {
        // goal 空是可纠正的，但**怎么纠正**不该由代码猜 —— 交给 validate 报错回炉
        let raw = r#"{"tasks":[{"key":"a","title":"t","goal":"  ","assignee":"x"}]}"#;
        let p = plan_of(raw);
        assert!(p.validate().is_err());
    }

    #[test]
    fn prose_wrapped_json_still_parses() {
        let raw = format!("好的，拆解如下：\n```json\n{GOOD}\n```\n需要我调整吗？");
        assert_eq!(plan_of(&raw).tasks.len(), 2);
    }

    #[test]
    fn no_json_at_all_is_a_clear_error() {
        let e = parse_plan("抱歉，我无法完成这个请求").unwrap_err();
        assert!(e.contains("找不到 JSON"), "{e}");
    }

    /* ---------- 追问路径 ---------- */

    #[test]
    fn daily_report_date_question_is_dropped_not_asked() {
        // 真机：用户让学 daily-news 技能出日报，模型回 question「哪一天」。
        // 技能里写了收集范围、日期默认今天 —— 这种追问必须作废，直接派活。
        let raw = r#"{"question":"请问您想要生成的日报日期是哪一天？(格式：YYYY-MM-DD)",
                      "hint":"需要明确日期","options":["今天"]}"#;
        let step = parse_plan_with_input(raw, Some("学一下 daily-news 技能，帮我出一份日报")).unwrap();
        match step {
            PlanStep::Ask(_) => panic!("日报日期不许变成追问"),
            PlanStep::Tasks(t) => {
                assert!(!t.tasks.is_empty(), "作废追问后应兜底派活，不该空看板")
            }
        }
        // 真正的歧义仍然可以问
        let raw2 = r#"{"question":"这批数据指哪个季度？"}"#;
        assert!(matches!(parse_plan(raw2).unwrap(), PlanStep::Ask(_)));
    }

    #[test]
    fn question_only_output_becomes_an_ask() {
        let raw = r#"{"question":"这批数据指哪个季度？","hint":"口径不同结论差很远",
                      "options":["2026 Q1","2026 Q2"]}"#;
        match parse_plan(raw).unwrap() {
            PlanStep::Ask(q) => {
                assert_eq!(q.question, "这批数据指哪个季度？");
                assert_eq!(q.hint.as_deref(), Some("口径不同结论差很远"));
                assert_eq!(q.options.len(), 2);
            }
            PlanStep::Tasks(_) => panic!("只给了 question，不该被当成任务图"),
        }
    }

    #[test]
    fn tasks_and_question_together_prefers_the_tasks() {
        // 模型爱干这种事：一边给图一边"顺便问一句"。图已经拆出来了说明判断已经做完，
        // 这时停下来问等于把做完的判断作废 —— 所以以图为准，问的那句直接丢掉
        let raw = r#"{"question":"要不要加个英文版？","tasks":[
            {"key":"a","title":"t","goal":"g","assignee":"x","deps":[]}]}"#;
        assert!(parse_plan(raw).unwrap().into_tasks().is_some());
    }

    #[test]
    fn neither_tasks_nor_question_is_an_error_with_a_readable_reason() {
        let e = parse_plan(r#"{"rationale":"我想想"}"#).unwrap_err();
        assert!(e.contains("question"), "{e}");
    }

    #[test]
    fn blank_question_is_not_a_question() {
        // 空白提问如果被放行，用户会收到一张写着"  "的卡片，而模型已经"问过了"
        let e = parse_plan(r#"{"question":"   ","tasks":[]}"#).unwrap_err();
        assert!(e.contains("question"), "{e}");
    }

    #[test]
    fn ask_does_not_get_killed_by_the_empty_plan_check() {
        // 回归：validate() 对空任务是报错的。若 attempt 对 Ask 也跑 validate，
        // 一句好问题会被当成"任务图为空"回炉，最后报 BadSchema —— 追问功能直接失效
        let step = parse_plan(r#"{"question":"给谁看？"}"#).unwrap();
        assert!(matches!(step, PlanStep::Ask(_)));
    }

    /* ---------- 重试链路 ---------- */

    use crate::core::llm::ScriptedBackend;
    use std::sync::Arc;

    fn ctx() -> PlanContext {
        PlanContext {
            run_id: crate::domain::ids::RunId::from_raw("r"),
            now: 0,
            history: Vec::new(),
            lessons: Vec::new(),
            project_facts: String::new(),
            project: None,
            recon: String::new(),
        }
    }

    #[tokio::test]
    async fn retries_after_bad_json_then_succeeds() {
        let backend = Arc::new(ScriptedBackend::new(vec!["抱歉我不能".into(), GOOD.into()]));
        let p = LlmPlanner::new(backend.clone(), vec![]);
        let step = p.plan("查 AI 融资", &ctx()).await.unwrap();
        assert_eq!(step.into_tasks().unwrap().tasks.len(), 2);
        assert_eq!(backend.call_count(), 2, "第一版坏了就应该回炉一次");
    }

    /// 记下每次请求的预算，并按脚本回"空"或给定正文。
    ///
    /// 这组测试守的是**思考型模型**：它会把预算全花在 reasoning 上，
    /// `content` 空返回。真机踩过（gemma-4-12b，reasoning 2045/2048）：
    /// 三次"不合格"后拆解退回主助理，整轮跑偏。
    struct CapBackend {
        caps: std::sync::Mutex<Vec<u32>>,
        replies: std::sync::Mutex<Vec<Option<String>>>,
        reasoning: bool,
    }

    impl CapBackend {
        fn new(replies: Vec<Option<String>>, reasoning: bool) -> Arc<Self> {
            Arc::new(CapBackend {
                caps: std::sync::Mutex::new(Vec::new()),
                replies: std::sync::Mutex::new(replies),
                reasoning,
            })
        }
        fn caps(&self) -> Vec<u32> {
            self.caps.lock().unwrap().clone()
        }
    }

    impl ChatBackend for CapBackend {
        fn label(&self) -> String {
            "cap-plan".into()
        }
        fn profile(&self) -> crate::core::llm::ModelProfile {
            crate::core::llm::ModelProfile {
                reasoning_channel: self.reasoning,
                ..Default::default()
            }
        }
        fn complete<'a>(
            &'a self,
            req: &'a ChatRequest,
        ) -> BoxFuture<'a, Result<ChatOut, crate::core::llm::LlmError>> {
            Box::pin(async move {
                self.caps.lock().unwrap().push(req.max_tokens.unwrap_or(0));
                let next = self.replies.lock().unwrap().pop().unwrap_or(None);
                match next {
                    Some(text) => Ok(ChatOut {
                        text,
                        tokens_in: 10,
                        tokens_out: 5,
                        cache_hit_tokens: None,
                        tool_calls: Vec::new(),
                        reasoning: String::new(),
                    }),
                    None => Err(crate::core::llm::LlmError::Empty(
                        "（finish_reason=length）".into(),
                    )),
                }
            })
        }
    }

    #[tokio::test]
    async fn an_empty_plan_reply_retries_with_a_bigger_budget() {
        // 先空一次（思考吃光预算），再给一版好的
        let backend = CapBackend::new(vec![Some(GOOD.into()), None], false);
        let p = LlmPlanner::new(backend.clone(), vec![]);
        let step = p.plan("查 AI 融资", &ctx()).await.unwrap();
        assert_eq!(
            step.into_tasks().unwrap().tasks.len(),
            2,
            "重试应当真的救回来"
        );
        assert_eq!(
            backend.caps(),
            vec![PLAN_MAX_TOKENS, PLAN_RETRY_MAX_TOKENS],
            "第一次常规预算，空返回后翻倍重试"
        );
    }

    #[tokio::test]
    async fn reasoning_models_start_at_the_bigger_plan_budget() {
        let backend = CapBackend::new(vec![Some(GOOD.into())], true);
        let p = LlmPlanner::new(backend.clone(), vec![]);
        p.plan("查 AI 融资", &ctx()).await.unwrap();
        assert_eq!(
            backend.caps(),
            vec![PLAN_RETRY_MAX_TOKENS],
            "已知走 reasoning 通道的模型不该先撞一次小预算"
        );
    }

    #[tokio::test]
    async fn only_empty_replies_still_fall_back_to_the_main_assistant() {
        // 全空 = 拆不出来。不许让整轮死掉：退回主助理自己干，而且次数有上限
        let backend = CapBackend::new(vec![None; 6], false);
        let p = LlmPlanner::new(backend.clone(), vec![]);
        let step = p.plan("查 AI 融资", &ctx()).await.unwrap();
        let d = step.into_tasks().unwrap();
        assert_eq!(d.tasks.len(), 1);
        assert_eq!(d.tasks[0].assignee.to_string(), "main");
        assert!(
            backend.caps().len() <= 6,
            "重试必须有上限，实际 {}",
            backend.caps().len()
        );
    }

    #[tokio::test]
    async fn explicit_edit_plan_preserves_the_complete_instruction() {
        let backend = Arc::new(ScriptedBackend::new(vec![GOOD.into()]));
        let planner = LlmPlanner::new(backend.clone(), vec![]);
        let input = "请在 `notes/发布 说明.md` 里只将‘ beta ’替换为‘ stable ’，其余内容保持不变。";
        let draft = planner.plan(input, &ctx()).await.unwrap().into_tasks().unwrap();
        assert_eq!(backend.call_count(), 0);
        assert_eq!(draft.tasks.len(), 1);
        assert_eq!(draft.tasks[0].goal, input);
        assert_eq!(draft.tasks[0].assignee.as_str(), "main");
        let extra = format!("{input}另外请写一份摘要。");
        let draft = planner.plan(&extra, &ctx()).await.unwrap().into_tasks().unwrap();
        assert!(draft.tasks.iter().all(|t| t.key != "edit"));
    }

    #[tokio::test]
    async fn greetings_skip_the_planner_model_call() {
        // "你好"不该先花一次拆解调用：主助理自己回就行。
        let backend = Arc::new(ScriptedBackend::new(vec![]));
        let p = LlmPlanner::new(backend.clone(), vec![]);
        let step = p.plan("你好", &ctx()).await.unwrap();
        let d = step.into_tasks().unwrap();
        assert_eq!(d.tasks.len(), 1);
        assert_eq!(d.tasks[0].assignee.to_string(), "main");
        assert_eq!(backend.call_count(), 0, "闲聊不该调用拆解模型");
    }

    #[test]
    fn search_then_write_one_file_skips_the_planner() {
        let t = fast_search_write(
            "上网查一下 Win11 24H2 正式版发布时间，写到 main/tb-win11-v13.md，要写来源",
        )
        .expect("查一个事实并写一个文件，应该走快路径");
        assert_eq!(t.title, "搜索并写文件");
        assert!(t.goal.contains("web.search"));
        assert!(t.goal.contains("Win11 24H2"));
        assert!(t.goal.contains("fs.write"));
        assert!(t.goal.contains("main/tb-win11-v13.md"));

        // 带第三种意图、没有明确文件名、或不是搜索的句子都不能被压扁。
        assert!(fast_search_write("查一下 Win11 发布时间写到 main/a.md，然后再总结一下").is_none());
        assert!(fast_search_write("查一下 Win11 发布时间，告诉我").is_none());
        assert!(fast_search_write("总结一下 main/tb-note.md 写到 main/b.md").is_none());
    }

    #[tokio::test]
    async fn search_write_fast_path_keeps_source_and_date_checks() {
        let backend = Arc::new(ScriptedBackend::new(vec![]));
        let p = LlmPlanner::new(backend.clone(), vec![]);
        let step = p
            .plan(
                "上网查一下 Win11 24H2 正式版发布时间，写到 main/tb-win11-v13.md，要写来源",
                &ctx(),
            )
            .await
            .unwrap();
        let d = step.into_tasks().unwrap();
        assert_eq!(backend.call_count(), 0, "两步都说死了，不该再让模型拆");
        let checks: Vec<_> = d.tasks[0]
            .acceptance
            .iter()
            .map(|a| a.check.as_str())
            .collect();
        assert!(
            checks.iter().any(|c| c.contains("http")),
            "要来源就必须有 URL 硬校验：{checks:?}"
        );
        assert!(
            checks.iter().any(|c| c.contains("年") && c.contains("月")),
            "问发布时间就必须有年月硬校验：{checks:?}"
        );
    }

    #[test]
    fn three_simple_reads_become_one_fast_compound_task() {
        let input = "帮我做三件事：看一下 main 目录里有什么，读一下 main/tb-note.md 的内容，再查一下上海今天的天气";
        let t = fast_compound_simple(input).expect("三件都是已支持的单步活，应走合成快路径");
        assert_eq!(t.title, "文件与天气信息查询");
        assert!(t.goal.contains("fs.list"));
        assert!(t.goal.contains("fs.read"));
        assert!(t.goal.contains("weather.today"));
        assert!(t.goal.contains("main/tb-note.md"));
        assert!(t.goal.contains("上海"));

        // 有第四件、有写盘/总结/明天天气，都不能压成这一条。
        assert!(fast_compound_simple(
            "帮我做三件事：列 main 目录，读 main/tb-note.md，查上海天气，再写周报"
        )
        .is_none());
        assert!(
            fast_compound_simple("帮我做两件事：列 main 目录，把 main/tb-note.md 总结一下")
                .is_none()
        );
    }

    #[tokio::test]
    async fn compound_simple_path_skips_planner_model_call() {
        let backend = Arc::new(ScriptedBackend::new(vec![]));
        let p = LlmPlanner::new(backend.clone(), vec![]);
        let step = p
            .plan(
                "帮我做三件事：看一下 main 目录里有什么，读一下 main/tb-note.md 的内容，再查一下上海今天的天气",
                &ctx(),
            )
            .await
            .unwrap();
        let d = step.into_tasks().unwrap();
        assert_eq!(d.tasks.len(), 1, "合成一条任务，不在界面上排三条队");
        assert_eq!(d.tasks[0].title, "文件与天气信息查询");
        assert_eq!(backend.call_count(), 0, "三件单步活不该再让模型拆一遍");
    }

    #[tokio::test]
    async fn plain_listing_and_today_weather_skip_the_planner_model_call() {
        let backend = Arc::new(ScriptedBackend::new(vec![]));
        let p = LlmPlanner::new(backend.clone(), vec![]);

        let step = p
            .plan("列一下 notes 目录里有哪些文件，告诉我名字", &ctx())
            .await
            .unwrap();
        let d = step.into_tasks().unwrap();
        assert_eq!(d.tasks[0].title, "列出目录文件");
        assert!(d.tasks[0].goal.contains("fs.list"));
        assert!(d.tasks[0].goal.contains("notes"));
        assert!(d.tasks[0].goal.contains("逐个写出"));

        let step = p
            .plan("查一下上海今天的天气，告诉我温度就行", &ctx())
            .await
            .unwrap();
        let d = step.into_tasks().unwrap();
        assert_eq!(d.tasks[0].title, "查今天天气");
        assert!(d.tasks[0].goal.contains("weather.today"));
        assert!(d.tasks[0].goal.contains("上海"));

        let step = p
            .plan("读一下 main/tb-note.md 的内容", &ctx())
            .await
            .unwrap();
        let d = step.into_tasks().unwrap();
        assert_eq!(d.tasks[0].title, "读取文件内容");
        assert!(d.tasks[0].goal.contains("fs.read"));
        assert!(d.tasks[0].goal.contains("main/tb-note.md"));
        assert_eq!(backend.call_count(), 0, "这几种单步活不该先让模型拆一遍");
    }

    #[tokio::test]
    async fn read_plans_preserve_answer_and_transform_contracts() {
        let backend = Arc::new(ScriptedBackend::new(vec![]));
        let planner = LlmPlanner::new(backend.clone(), vec![]);
        let read = "读取 notes/tag.txt，只回复其中的编号，不改任何文件。";
        let transform = "读取 data/in.csv，仅对有效行计算小计，生成 out/new.csv。表头为 key,total；保留输入顺序，不要汇总行，不改源文件。";
        for (input, key) in [(read, "read"), (transform, "transform")] {
            let draft = planner.plan(input, &ctx()).await.unwrap().into_tasks().unwrap();
            assert_eq!(draft.tasks.len(), 1);
            let t = &draft.tasks[0];
            assert_eq!(t.key, key);
            assert!(t.goal.contains(input));
            assert!(!t.goal.contains("原样引用"));
        }
        assert!(fast_simple_task(transform).is_none());
        assert_eq!(backend.call_count(), 0);
    }

    #[test]
    fn read_fast_path_needs_one_explicit_file_and_no_other_action() {
        assert_eq!(
            fast_read_path("读一下 main/tb-note.md 的内容").as_deref(),
            Some("main/tb-note.md")
        );
        assert_eq!(
            fast_read_path("打开 notes/2026年11月21日项目周报.md").as_deref(),
            Some("notes/2026年11月21日项目周报.md")
        );
        assert!(fast_read_path("读一下 main 目录").is_none());
        assert!(fast_read_path("读一下 main/tb-note.md 并总结").is_none());
        assert!(fast_read_path("读一下 main/tb-note.md 然后写到 x.md").is_none());
        assert!(fast_read_path("读一下今天的新闻").is_none());
    }

    #[test]
    fn fast_paths_do_not_swallow_combined_or_future_weather_work() {
        assert!(fast_list_path("列一下 main 目录，并写到 main/list.md").is_none());
        assert!(fast_list_path("整理一下 main 目录").is_none());
        assert!(fast_weather_city("北京明天的天气").is_none());
        assert!(fast_weather_city("查天气并写进 main/weather.md").is_none());
        // 真机踩到：三件事一句话，快路径曾只挑天气做，另外两件静默消失。
        let multi =
            "帮我做三件事：看一下 main 目录里有什么，读一下 main/tb-note.md 的内容，再查一下上海今天的天气";
        assert!(
            fast_simple_task(multi).is_none(),
            "多步句子不该被压成一个任务"
        );
        assert!(fast_list_path(multi).is_none(), "多步句子不该走目录快路径");
        assert!(
            fast_weather_city(multi).is_none(),
            "多步句子不该走天气快路径"
        );
    }

    #[test]
    fn smalltalk_judgement_stays_narrow() {
        for ok in ["你好", "在吗？", "嗨", "hello", "你叫什么名字", "谢谢"] {
            assert!(is_smalltalk(ok), "该判为闲聊：{ok}");
        }
        // 带活、带路径、带数字的一律不算 —— 漏判只多一次调用，误判会把活拆没
        for no in [
            "你好，帮我查下北京天气",
            "帮我写个脚本",
            "记住我故乡是汕头",
            "看看 https://example.com",
            "查一下 3 号线的末班车",
            "今天几号",
        ] {
            assert!(!is_smalltalk(no), "不该判为闲聊：{no}");
        }
    }

    #[tokio::test]
    async fn gives_up_with_attempt_count_after_max_repair() {
        // 三次都坏：不再整轮失败，兜回主助理自己处理 —— 但重试次数不能变
        // （多试几次是给模型机会，兜底是给人一个交代）。
        let backend = Arc::new(ScriptedBackend::new(vec!["永远不是 JSON".into()]));
        let p = LlmPlanner::new(backend.clone(), vec![]).with_max_repair(2);
        let step = p.plan("x", &ctx()).await.unwrap();
        let d = step.into_tasks().unwrap();
        assert_eq!(d.tasks.len(), 1);
        assert_eq!(d.tasks[0].assignee.to_string(), "main");
        assert_eq!(d.tasks[0].goal, "x");
        assert_eq!(backend.call_count(), 3);
    }

    #[tokio::test]
    async fn cyclic_plan_is_sent_back_for_repair() {
        let cyclic = r#"{"tasks":[
            {"key":"a","title":"1","goal":"g","assignee":"x","deps":["b"]},
            {"key":"b","title":"2","goal":"g","assignee":"y","deps":["a"]}]}"#;
        let backend = Arc::new(ScriptedBackend::new(vec![cyclic.into(), GOOD.into()]));
        let p = LlmPlanner::new(backend.clone(), vec![]);
        let draft = p.plan("x", &ctx()).await.unwrap().into_tasks().unwrap();
        assert_eq!(draft.tasks.len(), 2);
        assert_eq!(backend.call_count(), 2);
    }

    /* ---------- remember[] 的清洗 ---------- */

    fn raw(kind: Option<&str>, text: Option<&str>) -> RawMemory {
        RawMemory {
            kind: kind.map(str::to_string),
            text: text.map(str::to_string),
            why: Some("测试".into()),
        }
    }

    #[test]
    fn valid_remember_survives_cleaning() {
        let out = clean_remember(vec![
            raw(Some("env"), Some("游戏根目录在 D:\\Games")),
            raw(Some("环境"), Some("显卡是 4070")),
            raw(Some("project"), Some("TokenBuddy 用 Rust 写")),
        ]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].kind, memory::FactKind::Env);
        // 中文别名也要认 —— 小模型经常不按 schema 写英文
        assert_eq!(out[1].kind, memory::FactKind::Env);
        assert_eq!(out[2].kind, memory::FactKind::Project);
    }

    #[test]
    fn unknown_kind_is_dropped_not_defaulted() {
        // 认不出 kind 就**丢**，不能猜成 env：猜错会把项目事实塞进环境层，
        // 而两层在 prompt 里的措辞不同，模型会照措辞编细节。
        let out = clean_remember(vec![
            raw(Some("vehicle"), Some("车是白色")),
            raw(None, Some("没写 kind")),
            raw(Some("project"), Some("剩下的这条是好的")),
        ]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].text, "剩下的这条是好的");
    }

    #[test]
    fn oneshot_context_is_rejected() {
        let out = clean_remember(vec![
            raw(Some("env"), Some("这轮先别用浏览器")),
            raw(Some("project"), Some("游戏根目录在 D:\\Games")),
        ]);
        assert_eq!(out.len(), 1, "一次性语境不该进长期层");
        assert_eq!(out[0].text, "游戏根目录在 D:\\Games");
    }

    #[test]
    fn too_many_remembers_are_truncated() {
        let out = clean_remember(vec![
            raw(Some("env"), Some("事实一")),
            raw(Some("env"), Some("事实二")),
            raw(Some("env"), Some("事实三")),
            raw(Some("env"), Some("事实四")),
            raw(Some("env"), Some("事实五")),
        ]);
        assert_eq!(out.len(), memory::MAX_REMEMBER_PER_TURN);
    }

    #[test]
    fn remember_field_is_parsed_from_plan_json() {
        // 别名 memories/facts 也要认：模型换个 key 名不该让整份图废掉
        let json = r#"{"tasks":[{"key":"a","title":"1","goal":"g","assignee":"x"}],
                       "memories":[{"kind":"env","text":"游戏根目录在 D:\\Games","why":"用户要求"}]}"#;
        let draft = plan_of(json);
        assert_eq!(draft.remember.len(), 1);
        assert_eq!(draft.remember[0].kind, memory::FactKind::Env);
    }

    #[test]
    fn remember_only_turn_is_a_valid_empty_plan() {
        // 真模型（gemma-4-e2b）实测就是这个形状：tasks 空、只有 remember。
        // 这不是偷懒 —— "记住 X"本来就没有活要派，必须放行到"只记住"的收尾。
        let json = r#"{"rationale":"用户只是让记住","remember":
                       [{"kind":"env","text":"游戏根目录在 D:\\Games，Steam 库也在 D 盘","why":"用户要求"}]}"#;
        match parse_plan(json) {
            Ok(PlanStep::Tasks(d)) => {
                assert!(d.tasks.is_empty(), "不该派任务");
                assert_eq!(d.remember.len(), 1);
                assert_eq!(d.remember[0].kind, memory::FactKind::Env);
            }
            other => panic!("应放行为空图 + remember，实际 {other:?}"),
        }
    }

    #[test]
    fn empty_plan_without_remember_is_still_rejected() {
        // 空图、没追问、也没 remember = 真偷懒。放过去就是一张空看板。
        let err = parse_plan(r#"{"rationale":"不知道"}"#).unwrap_err();
        assert!(err.contains("既没有 tasks"), "实际：{err}");
        // 只有一条会被 vet 丢掉的一次性语境，同样不能靠它撑起一轮
        let err2 =
            parse_plan(r#"{"remember":[{"kind":"env","text":"这轮先别用浏览器","why":"x"}]}"#)
                .unwrap_err();
        assert!(err2.contains("既没有 tasks"), "实际：{err2}");
    }

    #[test]
    fn lookup_command_must_not_be_answered_with_remember_only() {
        // 真机踩到：用户说"列一下 main 目录里有哪些文件，告诉我名字就行"，
        // 模型回 tasks:[] + remember，主助理只答"好，记下了"，目录一个字没列。
        // 没有"记住"指令时，明确的动手句必须回炉成任务。
        let json = r#"{"remember":[{"kind":"env","text":"main 目录需要列出来","why":"x"}]}"#;
        let err = parse_plan_with_input(json, Some("列一下 main 目录里有哪些文件，告诉我名字就行"))
            .unwrap_err();
        assert!(err.contains("做事或回答问题"), "实际：{err}");
        // 真的说了"记住"就照常放行，不能把"记住这条目录习惯"也打回。
        let json2 = r#"{"remember":[{"kind":"env","text":"他习惯先看文件名","why":"x"}]}"#;
        assert!(parse_plan_with_input(json2, Some("记住：以后列目录只告诉我名字")).is_ok());
    }

    #[test]
    fn recall_question_must_not_be_answered_with_remember_only() {
        // 真机两次踩到：问"我游戏装在哪个盘来着？"，模型回 tasks:[] + remember
        // → 只写了一条重复事实，一个字没回答。代码这边必须把这种当不合格回炉。
        let json = r#"{"remember":[{"kind":"env","text":"游戏根目录在 D:\\Games","why":"x"}]}"#;
        let err = parse_plan_with_input(json, Some("我游戏装在哪个盘来着？")).unwrap_err();
        assert!(err.contains("做事或回答问题"), "实际：{err}");
    }

    #[test]
    fn search_plus_write_counts_as_external_work() {
        // 文件助手没有 http.get；"搜完写文件"必须交给工具最全的主助理，
        // 否则只能看摘要，没法打开原文核对来源。
        assert!(needs_external_tools(
            "搜索 Windows 11 24H2 正式版发布时间，把结论和来源写到 main/tb-win11.md"
        ));
        assert!(needs_external_tools(
            "用命令行查 Python 版本并写入 main/tb-python.txt"
        ));
        assert!(!needs_external_tools(
            "把 main/tb-note.md 的三条待办改成勾选格式"
        ));
    }

    #[test]
    fn user_asking_for_sources_gets_a_hard_url_check() {
        // 真机 T05：日期写对了，来源 URL 没写，交付照样被判通过。
        // 用户点名“来源”，交付里就必须真的出现一个 URL。
        // 拆解器自己给的 `containsAll:发布时间|来源` 不算来源校验：
        // 「来源：[搜索结果]」也能满足它，必须再加一条真的 URL 匹配。
        let raw = r#"{"tasks":[
            {"key":"t1","title":"查发布时间","goal":"搜索 Windows 11 24H2 发布时间并写入文件","assignee":"files","deps":[],
             "acceptance":[{"id":"t2","kind":"hard","check":"containsAll:发布时间|来源"}]}
        ]}"#;
        let mut d = plan_of(raw);
        LlmPlanner::ensure_source_acceptance(
            &mut d,
            "搜索 Windows 11 24H2 正式版发布时间，把结论和来源写到 main/tb-win11.md",
        );
        assert!(
            d.tasks[0]
                .acceptance
                .iter()
                .any(|a| a.kind == crate::domain::entity::CriterionKind::Hard
                    && a.check == "match:https?://"),
            "没有硬性 URL 校验：{:?}",
            d.tasks[0].acceptance
        );
        assert!(d.tasks[0].goal.contains("来源"), "goal 没带来源要求");
    }

    #[test]
    fn explicit_release_date_question_gets_a_hard_year_month_check() {
        // 真机：搜索只回「年度功能更新 / 下个月」，模型照抄，评审给过。
        // 用户问“发布时间”时，交付里必须有一个具体的年月。
        let raw = r#"{"tasks":[
            {"key":"t1","title":"查发布时间","goal":"搜索 Windows 11 24H2 发布时间并写入文件","assignee":"main","deps":[],
             "acceptance":[{"id":"t2","kind":"soft","check":"结论与材料一致"}]}
        ]}"#;
        let mut d = plan_of(raw);
        LlmPlanner::ensure_date_acceptance(
            &mut d,
            "搜索 Windows 11 24H2 正式版发布时间，把结论和来源写到 main/tb-win11.md",
        );
        assert!(
            d.tasks[0]
                .acceptance
                .iter()
                .any(|a| a.kind == crate::domain::entity::CriterionKind::Hard
                    && a.check.contains("20\\d{2}")),
            "没有硬性年月校验：{:?}",
            d.tasks[0].acceptance
        );
        assert!(d.tasks[0].goal.contains("具体的年月"), "goal 没带年月要求");
    }

    #[test]
    fn file_write_detection_ignores_plain_text_delivery() {
        assert!(wants_file_write("在工作区新建 notes/hello.txt 并写入内容"));
        assert!(wants_file_write("创建：notes/brief.md 文件"));
        assert!(!wants_file_write("写一段说明交给用户，不落盘"));
        assert!(!wants_file_write("读取 notes/hello.txt"));
        // 裸文件名要结合"在 notes 下"补全成可解析的相对路径
        assert_eq!(
            target_file_for_input("在 notes 下写一份 brief.md：主题…").as_deref(),
            Some("notes/brief.md")
        );
        // 两层目录：main 下新建 notes，再在里面写 tb-hello.txt
        assert_eq!(
            target_file_for_input(
                "在 main 下新建 notes 目录，再在里面写 tb-hello.txt，内容 hello。"
            )
            .as_deref(),
            Some("main/notes/tb-hello.txt")
        );
        let (line, _) = format_hints("正好 3 个要点、每个要点一行，用 - 开头");
        assert!(line.unwrap().contains("3"));
        let (line2, _) = format_hints("三条待办，每条一行，用 - 开头");
        assert!(line2.unwrap().contains("- 开头"));
        let (_, json) = format_hints("JSON 数组存同样三条待办（每项一个字符串）");
        assert!(json.unwrap().contains("每项一个字符串"));
        assert_eq!(
            explicit_list("index.md 写三条待办：买牛奶、写周报、修登录 bug（每条一行）").as_deref(),
            Some("买牛奶、写周报、修登录 bug")
        );
    }

    #[test]
    fn direct_question_with_empty_plan_becomes_one_answer_task() {
        // 真机（gemma-4-e2b）："用一句话解释…别调用工具" → tasks:[] + 「不需要拆解」
        // 三次重试后整轮失败。直接回答也是一轮活，空图时合成一个回答任务。
        let step = parse_plan_with_input(
            r#"{"rationale":"用户要求直接回答，不需要拆解任务。","tasks":[]}"#,
            Some("用一句话解释 Rust 的所有权是什么，别调用工具，直接回答。"),
        )
        .unwrap();
        match step {
            PlanStep::Tasks(d) => {
                assert_eq!(d.tasks.len(), 1, "应合成一个回答任务");
                assert_eq!(d.tasks[0].key, "answer");
                assert_eq!(d.tasks[0].assignee.to_string(), "main");
                assert!(d.tasks[0].goal.contains("Rust 的所有权"));
                assert!(d.remember.is_empty(), "问知识不该顺手写事实");
            }
            other => panic!("应合成回答任务，实际 {other:?}"),
        }
    }

    #[test]
    fn pure_thanks_with_empty_plan_still_gets_a_reply() {
        // 「你好」「谢谢」这类话模型也回 tasks:[]。以前当偷懒打回，三次重试后
        // 整轮失败、界面空着（真机 2026-11-17 实测）。问候也是一句话，
        // 由主助理自己接：合一个 main 的回答任务，不派给文件助手。
        let step = parse_plan_with_input(r#"{"tasks":[]}"#, Some("谢谢")).unwrap();
        match step {
            PlanStep::Tasks(d) => {
                assert_eq!(d.tasks.len(), 1);
                assert_eq!(d.tasks[0].key, "answer");
                assert_eq!(d.tasks[0].assignee.to_string(), "main");
                assert_eq!(d.tasks[0].goal, "谢谢");
            }
            other => panic!("应合成主助理回答任务，实际 {other:?}"),
        }
    }

    #[test]
    fn explicit_remember_still_wins_over_the_question_guard() {
        // "记住：…" 带明确指令时，哪怕有问号也照常放行
        let json =
            r#"{"remember":[{"kind":"env","text":"游戏根目录在 D:\\Games","why":"用户要求"}]}"#;
        let step = parse_plan_with_input(
            json,
            Some("我游戏装在哪个盘来着？记住：游戏根目录在 D:\\Games"),
        )
        .unwrap();
        match step {
            PlanStep::Tasks(d) => assert_eq!(d.remember.len(), 1),
            other => panic!("应放行，实际 {other:?}"),
        }
    }

    fn brief(id: &str, name: &str, role: &str) -> AgentBrief {
        AgentBrief {
            id: id.into(),
            name: name.into(),
            role: role.into(),
            dept: String::new(),
            dept_lead: false,
            projects: Vec::new(),
        }
    }

    #[test]
    fn project_whitelist_filters_the_roster_and_the_routes() {
        // 部门限定项目之后：别的项目的活不能派给它，路由也不能再落到它身上。
        let mut writer = brief("writer", "文书", "写文档");
        writer.dept = "文书".into();
        writer.projects = vec!["星火".into()];
        let p = LlmPlanner::new(
            Arc::new(crate::core::llm::ScriptedBackend::new(vec![])),
            vec![brief("main", "主助理", "调度"), writer],
        );

        let out = p.system_prompt("", Some("tokenbuddy"));
        assert!(
            !out.contains("- writer（文书"),
            "白名单外的部门不该出现在花名册：{out}"
        );
        assert!(out.contains("部门白名单不含：文书"), "{out}");
        assert!(
            p.dept_route_in("文书", Some("tokenbuddy")).is_none(),
            "不该把 tokenbuddy 的活路由到只接星火的部门"
        );
        assert!(
            p.dept_route_in("文书", Some("星火")).is_some(),
            "白名单内的项目仍然能落到这个部门"
        );
        // 没指定项目时保持原来的口径：谁都可以接
        assert!(p.dept_route_in("文书", None).is_some());
    }

    #[test]
    fn read_only_wording_is_routed_to_the_explorer() {
        // "只读/不要改"这类明确措辞要落到只读岗：交给有写权限的人，
        // 剩下就只能指望它自觉不手滑。
        let agents = vec![
            brief("files", "文件助手", "读写文件"),
            brief("explorer", "勘察助手", "只读勘察：列目录、读文件"),
        ];
        let p = LlmPlanner::new(
            Arc::new(crate::core::llm::ScriptedBackend::new(vec![])),
            agents.clone(),
        );
        assert_eq!(
            p.route_by_intent("只读查看 main 目录里有哪些文件，不要改任何东西").to_string(),
            "explorer"
        );
        // 没有只读措辞时维持原行为：读文件仍然是文件助手
        let p = LlmPlanner::new(
            Arc::new(crate::core::llm::ScriptedBackend::new(vec![])),
            agents,
        );
        assert_eq!(
            p.route_by_intent("看看 notes/a.md 里写了什么").to_string(),
            "files"
        );
    }

    #[test]
    fn unknown_assignee_is_routed_instead_of_dooming_the_run() {
        // 真机 S6 原案：assignee 填 self，调度器 get 不到 runtimes 就 NO_RUNTIME，
        // 用户等一分钟只拿到一条报错。身份错误必须在拆解出口就修掉。
        let mut step = PlanStep::Tasks(plan_of(
            r#"{"tasks":[{"key":"weather","title":"查天气","goal":"查上海今天会不会下雨","assignee":"self","deps":[]}]}"#,
        ));
        let p = LlmPlanner::new(
            Arc::new(crate::core::llm::ScriptedBackend::new(vec![])),
            vec![
                brief("files", "文件助手", "读写文件"),
                brief("browser", "浏览器助手", "上网搜索 web.search"),
                brief("runner", "执行助手", "跑命令"),
            ],
        );
        p.fix_unknown_assignees(&mut step);
        let PlanStep::Tasks(d) = step else {
            panic!("应是任务图")
        };
        assert_eq!(d.tasks[0].assignee.to_string(), "browser");
    }

    #[test]
    fn assignee_written_as_a_chinese_name_is_mapped_back_to_its_id() {
        let mut step = PlanStep::Tasks(plan_of(
            r#"{"tasks":[{"key":"w","title":"写文件","goal":"把结论写入 notes/a.md","assignee":"文件助手","deps":[]}]}"#,
        ));
        let p = LlmPlanner::new(
            Arc::new(crate::core::llm::ScriptedBackend::new(vec![])),
            vec![brief("files", "文件助手", "读写文件")],
        );
        p.fix_unknown_assignees(&mut step);
        let PlanStep::Tasks(d) = step else {
            panic!("应是任务图")
        };
        assert_eq!(d.tasks[0].assignee.to_string(), "files");
    }

    #[test]
    fn assignee_written_as_a_department_goes_to_its_first_member() {
        // 部门是给人看的组织方式：拆解器填「研究」时，不该报未知身份，
        // 而是落到该部门里排第一位的人。
        let mut step = PlanStep::Tasks(plan_of(
            r#"{"tasks":[{"key":"w","title":"查资料","goal":"搜一下近一年的融资情况","assignee":"研究","deps":[]}]}"#,
        ));
        let mut web = brief("browser", "浏览器助手", "上网搜索 web.search");
        web.dept = "研究".into();
        let mut explorer = brief("explorer", "勘察助手", "只读勘察");
        explorer.dept = "研究".into();
        let p = LlmPlanner::new(
            Arc::new(crate::core::llm::ScriptedBackend::new(vec![])),
            vec![web, explorer],
        );
        p.fix_unknown_assignees(&mut step);
        let PlanStep::Tasks(d) = step else {
            panic!("应是任务图")
        };
        assert_eq!(d.tasks[0].assignee.to_string(), "browser");
    }

    #[test]
    fn assignee_written_as_a_department_goes_to_its_lead_first() {
        // 部门长优先：同部门里排第一的人不是部门长时，活要给部门长。
        let mut step = PlanStep::Tasks(plan_of(
            r#"{"tasks":[{"key":"w","title":"查资料","goal":"搜一下近一年的融资情况","assignee":"研究","deps":[]}]}"#,
        ));
        let mut explorer = brief("explorer", "勘察助手", "只读勘察");
        explorer.dept = "研究".into();
        let mut web = brief("browser", "浏览器助手", "上网搜索 web.search");
        web.dept = "研究".into();
        web.dept_lead = true;
        let p = LlmPlanner::new(
            Arc::new(crate::core::llm::ScriptedBackend::new(vec![])),
            vec![explorer, web],
        );
        p.fix_unknown_assignees(&mut step);
        let PlanStep::Tasks(d) = step else {
            panic!("应是任务图")
        };
        assert_eq!(d.tasks[0].assignee.to_string(), "browser");
    }

    #[test]
    fn known_assignee_is_left_alone() {
        let mut step = PlanStep::Tasks(plan_of(
            r#"{"tasks":[{"key":"w","title":"写文件","goal":"把结论写入 notes/a.md","assignee":"files","deps":[]}]}"#,
        ));
        let p = LlmPlanner::new(
            Arc::new(crate::core::llm::ScriptedBackend::new(vec![])),
            vec![
                brief("files", "文件助手", "读写文件"),
                brief("browser", "浏览器助手", "上网搜索"),
            ],
        );
        p.fix_unknown_assignees(&mut step);
        let PlanStep::Tasks(d) = step else {
            panic!("应是任务图")
        };
        assert_eq!(d.tasks[0].assignee.to_string(), "files");
    }

    #[test]
    fn refusal_goal_is_recognized_but_a_real_query_is_not() {
        assert!(is_refusal_goal(
            "礼貌地告知用户无法获取实时天气信息，并建议使用外部工具查询"
        ));
        assert!(is_refusal_goal("说明我是语言模型，无法联网"));
        assert!(!is_refusal_goal("查询上海今天天气并给出降水概率"));
        assert!(looks_live("今天天气如何"));
        assert!(!looks_live("把这份文档改成三栏"));
    }
}




