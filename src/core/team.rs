//! 子 Agent 团队：有哪几位、各管什么、手上有什么工具。
//!
//! 在此之前这张岗位表是两个写死的函数（`serve.rs` 的 `build_agents()` 与
//! `tools_for()`），于是「研究员 / 助理研究员 / 写手 / 审校」变成了产品的一部分：
//! 谁能干活、谁配什么工具，只能靠改代码。
//!
//! 但真正值得丢出去并行的活，不是"再做一份研究"，而是**翻文件**和**查网页** ——
//! 这两件事天然可切分、彼此不依赖，反复出现，最该被分走，好让主助理腾出手来做
//! 判断与验收。而这类活的边界因人和项目而异（有人要跑构建、有人只读文件），
//! 所以岗位表必须是**数据**，不是常量。
//!
//! 三条约束：
//!
//! 1. **岗位说明书直接进 prompt**（`role` 原样给拆解器与执行器看）。写得含糊，
//!    拆解器就会把"写稿"派给"翻文件"的 —— 所以字段是给模型读的，不是注释。
//! 2. **工具按岗位发，不统一发全套**。工具列表越长模型选错概率越高，选错一轮就
//!    白烧 token，还可能弹一次没必要的审批。这里只管"发什么"，不判断"该不该发"。
//! 3. **改完立刻生效**。装配（planner + runtime + 工具登记表）在保存时重建，
//!    下一轮就走新分工 —— 不让用户为了改一句话重启进程。

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::core::memory::AgentMemory;
use crate::domain::entity::{Agent, RiskLevel};

/// 最多几位。不是技术限制，是"人还看得过来"的限制 ——
/// 侧栏那列超过八行就要滚动，而岗位一多，拆解器也会开始乱派。
pub const MAX_AGENTS: usize = 8;
pub const MAX_NAME: usize = 16;
pub const MAX_ROLE: usize = 220;
/// 部门名上限。中文四个字以内足够（"研究""工程""文书""运营"）。
pub const MAX_DEPT: usize = 12;

/// 工具目录。**唯一**的事实来源：发工具、算风险、给界面画勾选框，都读这张表。
///
/// `note` 是给人看的（设置面板里每个勾选框下面那句），
/// `label` 是短名（气泡里的"拿到 fs.write"）。
pub struct ToolInfo {
    pub name: &'static str,
    pub label: &'static str,
    pub risk: RiskLevel,
    pub note: &'static str,
    /// 记忆星图用的别名。技能正文写到"天气/气温"时，也能连到 weather.today，
    /// 不必要求每份历史技能都补一遍 `[[tool:...]]`。
    pub aliases: &'static [&'static str],
}

pub const TOOL_CATALOG: &[ToolInfo] = &[
    ToolInfo {
        name: "fs.list",
        label: "列目录",
        risk: RiskLevel::Read,
        note: "看工作区里有什么",
        aliases: &["列目录", "文件列表", "目录"],
    },
    ToolInfo {
        name: "fs.read",
        label: "读文件",
        risk: RiskLevel::Read,
        note: "读工作区里的文件正文",
        aliases: &["读文件", "文件正文", "读取"],
    },
    ToolInfo {
        name: "fs.write",
        label: "写文件",
        risk: RiskLevel::LocalWrite,
        note: "新建或改写工作区里的文件（每次都要你点批准）",
        aliases: &["写文件", "新建文件", "改写"],
    },
    ToolInfo {
        name: "fs.edit",
        label: "改文件",
        risk: RiskLevel::LocalWrite,
        note: "对文件做精确局部替换，比整份覆盖更安全（每次都要你点批准）",
        aliases: &["改文件", "编辑文件", "替换文本", "局部修改"],
    },
    ToolInfo {
        name: "fs.patch",
        label: "多处改文件",
        risk: RiskLevel::LocalWrite,
        note: "一次提交多处局部改动，任何一块对不上就整份不落盘（每次都要你点批准）",
        aliases: &["批量修改", "多处替换", "补丁"],
    },
    ToolInfo {
        name: "fs.undo",
        label: "撤回写入",
        risk: RiskLevel::LocalWrite,
        note: "把某个文件恢复到最近一次写入之前的状态（每次都要你点批准）",
        aliases: &["撤回", "撤销写入", "恢复文件"],
    },
    ToolInfo {
        name: "web.search",
        label: "搜网页",
        risk: RiskLevel::Read,
        note: "公网搜索，只返回摘要",
        aliases: &["搜索", "搜网页", "网页搜索"],
    },
    ToolInfo {
        name: "http.get",
        label: "抓网页",
        risk: RiskLevel::Read,
        note: "按 URL 抓正文；抓不了内网与回环地址",
        aliases: &["抓网页", "网页正文", "打开链接"],
    },
    ToolInfo {
        name: "http.download",
        label: "下载文件",
        risk: RiskLevel::LocalWrite,
        note: "把图片/PDF/压缩包等二进制素材下载到工作区（每次都要你点批准）",
        aliases: &["下载", "下载文件", "保存素材", "图片下载"],
    },
    ToolInfo {
        name: "browser.open",
        label: "无头浏览器",
        risk: RiskLevel::Read,
        note: "用无头 Edge/Chrome 打开动态网页，等 JS 渲染后取正文",
        aliases: &["无头浏览器", "浏览器", "动态网页"],
    },
    ToolInfo {
        name: "browser.act",
        label: "浏览器操作",
        risk: RiskLevel::ExternalSideEffect,
        note: "在无头浏览器里点击/输入/按键/截图；可能提交表单，每次都要你点批准",
        aliases: &["浏览器操作", "点击", "填表", "网页截图", "无头浏览器"],
    },
    ToolInfo {
        name: "desktop.windows",
        label: "看桌面窗口",
        risk: RiskLevel::Read,
        note: "列出 Windows 桌面上的可见原生窗口（标识/进程/标题/位置），只读",
        aliases: &["桌面窗口", "窗口列表", "Windows 窗口", "原生应用"],
    },
    ToolInfo {
        name: "desktop.observe",
        label: "看窗口内容",
        risk: RiskLevel::Read,
        note: "只读观察一个原生窗口的 UIA 语义树，按需保存 PNG 截图；不读输入框/文档正文",
        aliases: &["桌面观察", "窗口截图", "界面元素", "桌面界面"],
    },
    ToolInfo {
        name: "desktop.act",
        label: "操作原生窗口",
        risk: RiskLevel::ExternalSideEffect,
        note: "在原生窗口点击/输入/按键/滚轮/拖动；每次都在运行本机弹独立确认窗，远程与托管模式不能代批",
        aliases: &["桌面操作", "鼠标点击", "键盘输入", "操作电脑", "桌面自动化"],
    },
    ToolInfo {
        name: "weather.today",
        label: "查天气",
        risk: RiskLevel::Read,
        note: "按网络出口自动定位，查今天温度、天气与降水概率",
        aliases: &["天气", "气温", "降雨", "降水"],
    },
    ToolInfo {
        name: "shell.exec",
        label: "跑命令",
        risk: RiskLevel::ExternalSideEffect,
        note: "执行命令（每次都要你点批准，能改什么没有上界）",
        aliases: &["跑命令", "执行命令", "shell"],
    },
    ToolInfo {
        name: "update_plan",
        label: "登记计划",
        risk: RiskLevel::Read,
        note: "把这一轮要做哪几步写进待办，边做边勾（只动它自己写的那几条）",
        aliases: &["计划", "步骤", "进度"],
    },
    ToolInfo {
        name: "record.update",
        label: "记一笔",
        risk: RiskLevel::LocalWrite,
        note: "把用户明说的资产/爱好/项目记进台账（只追加事件，不删旧记录）",
        aliases: &["记账", "记录", "台账"],
    },
    ToolInfo {
        name: "entity.query",
        label: "查台账",
        risk: RiskLevel::Read,
        note: "查资产/爱好/项目的当前状态与最近一次更新",
        aliases: &["查账", "资产", "查询"],
    },
    ToolInfo {
        name: "kb.add",
        label: "存资料",
        risk: RiskLevel::LocalWrite,
        note: "把长文/资料存进知识库（切段建索引，不改原文）",
        aliases: &["知识库", "存资料", "入库"],
    },
    ToolInfo {
        name: "kb.search",
        label: "查资料",
        risk: RiskLevel::Read,
        note: "在知识库里检索段落，回答要带出处",
        aliases: &["查资料", "检索", "引用"],
    },
    ToolInfo {
        name: "work.add",
        label: "登记工单",
        risk: RiskLevel::LocalWrite,
        note: "把跨轮次要做的事登记成工作项",
        aliases: &["工单", "待办", "登记"],
    },
    ToolInfo {
        name: "work.done",
        label: "收工",
        risk: RiskLevel::LocalWrite,
        note: "把工作项标记完成（按 id 或唯一标题）",
        aliases: &["完成", "收工", "做完"],
    },
    ToolInfo {
        name: "work.list",
        label: "看工单",
        risk: RiskLevel::Read,
        note: "列出工作项：还剩哪些、谁在做、到期没到期",
        aliases: &["工单", "剩什么", "卡在哪"],
    },
];

pub fn tool_info(name: &str) -> Option<&'static ToolInfo> {
    TOOL_CATALOG.iter().find(|t| t.name == name)
}

/// 风险按目录查；目录里没有的名字一律当"外部副作用"，
/// 万一以后加了工具忘了登记，也是往严的方向错。
pub fn risk_of(name: &str) -> RiskLevel {
    tool_info(name)
        .map(|t| t.risk)
        .unwrap_or(RiskLevel::ExternalSideEffect)
}

/// 一位子 Agent 的岗位画像（落盘形状）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSpec {
    /// 拆解器填 assignee 用的那个 id。小写英文，界面里不显示。
    pub id: String,
    /// 显示名。也进 prompt（`你是「写手」`），所以改名字会改它的自我认知。
    pub name: String,
    /// 岗位说明书。**原样进 prompt**，写给模型看。
    #[serde(default)]
    pub role: String,
    /// 所属部门（自由文本，空 = 不归部门）。派活时可以把 assignee 直接写部门名，
    /// 拆解器不必知道具体是谁 —— 部门内谁先谁上，组长/部门长留给以后的 dispatch。
    #[serde(default)]
    pub dept: String,
    /// 头像里那个字。空 = 取名字首字。
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub tools: Vec<String>,
    /// 关掉 = 本轮不派活给它（保留配置，不用删了再重写）
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 权力级别。主助理是唯一 `lead`；子岗位只能是 `specialist`。
    /// 缺省 = 主助理按 id 推断，其他一律专家。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority: Option<AgentAuthority>,
    /// 记忆读取边界。缺省 = 全局/项目/自己私有，不看同行私有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<AgentMemory>,
}

/// 一个 Agent 在治理平面里的权力级别。
///
/// 这不是"能力"：`lead` 的工具未必比 `specialist` 多，但它对用户、
/// 目标和最终交付负责。子 Agent 拿到同样多的资源，也拿不到这个身份。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AgentAuthority {
    /// 唯一对用户发言、创建目标、决定拆不拆、收口最终答案
    Lead,
    /// 可以拆下级任务，但仍不对用户直接交付（预留给未来的组长岗位）
    Dispatch,
    /// 只接结构化任务，按合同回报，不创建新目标、不派生 Agent
    #[default]
    Specialist,
}

impl AgentAuthority {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentAuthority::Lead => "lead",
            AgentAuthority::Dispatch => "dispatch",
            AgentAuthority::Specialist => "specialist",
        }
    }
}

impl AgentSpec {
    /// 有效权力级别。存量 JSON 没这个字段时，按 id 推断：
    /// `main`/`planner` 是主 Agent，其他都是专家。
    pub fn authority(&self) -> AgentAuthority {
        if is_main_id(&self.id) {
            return AgentAuthority::Lead;
        }
        self.authority.unwrap_or(AgentAuthority::Specialist)
    }

    /// 有效记忆边界。主助理默认多一项：能看其他岗位的私有事实。
    pub fn memory_policy(&self) -> AgentMemory {
        let mut m = self.memory.clone().unwrap_or_default();
        if is_main_id(&self.id) {
            m.read_peer_private = true;
        }
        m
    }
}

fn is_main_id(id: &str) -> bool {
    id == "main" || id == "planner"
}

/// 老岗位的默认部门。只是"先分个类"，改名字/换部门都在设置里。
fn default_dept_for(id: &str) -> &'static str {
    match id {
        "main" | "planner" => "中枢",
        "files" | "writer" => "文书",
        "browser" | "explorer" | "check" => "研究",
        "runner" => "工程",
        _ => "",
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamConfig {
    /// 主助理的岗位说明。名字/性格在助手档案（`persona.json`）里，
    /// 这里只放"职责"—— 拆解器与执行器的 system prompt 都会带上这段。
    #[serde(default)]
    pub main: MainSpec,
    #[serde(default)]
    pub agents: Vec<AgentSpec>,
    /// 组织架构：部门本身是一等数据（有部门长、有职责），不再是岗位上的一个字符串。
    /// 留空 = 由岗位的 dept 字段反推，兼容旧 `team.json`。
    #[serde(default)]
    pub departments: Vec<DeptSpec>,
}

/// 一个部门。
///
/// `lead` 是部门长的 agent id：派活时"部门名"落到他头上，而不是随便找第一个人。
/// 一个部门可以只有一个人（那个人既是成员也是部门长）；将来接账号系统时，
/// 部门长也可以是"人"，`lead_human` 先留字段，不在这一版做绑定。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeptSpec {
    pub id: String,
    pub name: String,
    /// 部门长（agent id）。空 = 该部门没有负责人，按成员顺序找人。
    #[serde(default)]
    pub lead: String,
    /// 这个部门管什么。进拆解器 prompt，决定它把哪类活派进来。
    #[serde(default)]
    pub role: String,
    /// 预留：将来账号系统里的"人"。现在恒为空。
    #[serde(default)]
    pub lead_human: String,
    /// 这个部门的人能看到什么、能干什么。缺省全开 —— 不希望因为忘了填字段，
    /// 就把一个部门悄悄降成"什么也看不见"。
    #[serde(default)]
    pub scope: DeptScope,
}

/// 部门级权限天花板。**只收紧，不发放**：成员自己的设置可以更严，但不能穿过部门；
/// 主助理不受部门约束（它要对整个企业收口）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeptScope {
    /// 读全局环境事实
    #[serde(default = "default_true")]
    pub memory_global: bool,
    /// 读当前项目事实
    #[serde(default = "default_true")]
    pub memory_project: bool,
    /// 台账：`record.update` 记账 + `entity.query` 查实体
    #[serde(default = "default_true")]
    pub ledger: bool,
    /// 知识库：`kb.add` 入库 + `kb.search` 检索
    #[serde(default = "default_true")]
    pub kb: bool,
    /// 这个部门能接的项目（工作区相对路径）。空 = 不限定。
    #[serde(default)]
    pub projects: Vec<String>,
}

impl Default for DeptScope {
    fn default() -> Self {
        DeptScope {
            memory_global: true,
            memory_project: true,
            ledger: true,
            kb: true,
            projects: Vec::new(),
        }
    }
}

impl DeptScope {
    /// 这台部门不允许的工具。返回名字而不是布尔，装配时直接过滤。
    fn denied_tools(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.ledger {
            out.push("record.update");
            out.push("entity.query");
        }
        if !self.kb {
            out.push("kb.add");
            out.push("kb.search");
        }
        out
    }
}

/// 主助理（默认助手）的职责：**先自己执行，再谈派活**。
/// 它是用户唯一直接对话的人，也是默认执行者；子 Agent 只是在并行/专长场景补位。
/// 工具目录里没有"主助理专用"配置位，它的工具在默认团队的 `main` 岗位里。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MainSpec {
    #[serde(default = "default_main_role")]
    pub role: String,
}

fn default_main_role() -> String {
    "用户唯一直接对话的全职助手：先自己理解并执行，能自己答/查/读/写/跑的直接做完；\
     只有在需要多人并行、长文/多文件、跨步骤依赖时才把子任务交给团队。\
     子 Agent 只向你汇报，你负责验收并把结论说清楚。"
        .into()
}

impl Default for MainSpec {
    fn default() -> Self {
        MainSpec {
            role: default_main_role(),
        }
    }
}

impl Default for TeamConfig {
    fn default() -> Self {
        defaults()
    }
}

/// 默认团队：**主助理先自己干，团队按"活的性质"补位**。
///
/// 再上一版是 研究员 / 助理研究员 / 写手 / 审校 —— 一个"做研究"的项目模板，
/// 四个人围着同一件事转。后来改成文件 / 浏览器 / 执行三位。真机暴露的新问题是
/// **主助理只会派活、不会自己回答**：一句「今天会下雨吗」被拆出去，主助理
/// 既不知道原话，也没有工具，用户拿到的是二手的转述。所以默认名单第一位是
/// `main`，它带全套工具；只有需要多人并行/多文件时才拆给后三位。
pub fn defaults() -> TeamConfig {
    TeamConfig {
        departments: vec![
            DeptSpec {
                id: "hub".into(),
                name: "中枢".into(),
                lead: "main".into(),
                role: "总协调：接用户的话、判断该不该拆、拆给谁、最后验收并对外说清楚。".into(),
                lead_human: String::new(),
                scope: DeptScope::default(),
            },
            DeptSpec {
                id: "docs".into(),
                name: "文书".into(),
                lead: "files".into(),
                role: "文件与成稿：找、读、写、整理，交付落盘。".into(),
                lead_human: String::new(),
                scope: DeptScope::default(),
            },
            DeptSpec {
                id: "research".into(),
                name: "研究".into(),
                lead: "browser".into(),
                role: "上网查证：搜索、抓正文、核对来源，只交带出处的事实。".into(),
                lead_human: String::new(),
                scope: DeptScope::default(),
            },
            DeptSpec {
                id: "engineering".into(),
                name: "工程".into(),
                lead: "runner".into(),
                role: "跑命令：构建、测试、批处理，动文件前先说清范围。".into(),
                lead_human: String::new(),
                scope: DeptScope::default(),
            },
        ],
        main: MainSpec {
            role: "用户唯一直接对话的全职助手，也是默认执行者：能自己答、自己查、自己读/写、\
                   自己跑的直接做完；只有需要多人并行、长文/多文件交付、或跨步骤依赖时才拆给团队。\
                   子 Agent 只向你汇报，你负责验收并把结论对用户说清楚。"
                .into(),
        },
        agents: vec![
            AgentSpec {
                dept: "中枢".into(),
                id: "main".into(),
                name: "主助理".into(),
                role: "用户唯一直接对话的全职助手，默认执行者：先自己理解问题并动手。\
                       你会查天气、搜网页、用无头浏览器打开动态页、抓网页、读文件、写文件、跑命令，\
                       也能看 Windows 原生窗口并在本机确认后操作（desktop.windows / observe / act）。\
                       原生应用用 desktop.*，网页仍用 browser.*，两者不要混。\
                       简单问题不要转手，直接查完/读完再回答；拿到工具结果后用自己的话把结论说清楚，\
                       不要只复述字段。`web.search` 结果顶部若给了「可直接写进结论的原文」，\
                       写结论时必须逐字使用里面的日期/数字，不能换成别的条目里「本月底」「即将」这类模糊说法，\
                       也不能凭印象补一个日期。用户点名要看目录/文件名时，回答里必须逐个写出名字，\
                       不能只报数量。只有真的需要多人分工时才把子任务拆给团队。"
                    .into(),
                avatar: "主".into(),
                tools: vec![
                    "weather.today".into(),
                    "web.search".into(),
                    "http.get".into(),
                    "http.download".into(),
                    "browser.open".into(),
                    "browser.act".into(),
                    "desktop.windows".into(),
                    "desktop.observe".into(),
                    "desktop.act".into(),
                    "fs.list".into(),
                    "fs.read".into(),
                    "fs.write".into(),
                    "fs.edit".into(),
                    "fs.patch".into(),
                    "fs.undo".into(),
                    "shell.exec".into(),
                    "record.update".into(),
                    "entity.query".into(),
                    "kb.add".into(),
                    "kb.search".into(),
                    "work.add".into(),
                    "work.done".into(),
                    "work.list".into(),
                ],
                enabled: true,
                authority: Some(AgentAuthority::Lead),
                memory: Some(AgentMemory::lead()),
            },
            AgentSpec {
                dept: "文书".into(),
                id: "files".into(),
                name: "文件助手".into(),
                role: "在工作区里找文件、读文件、写文件、整理目录；需要成稿的活也归你落盘：\
                       结构清楚、语言克制，不添加材料里没有的判断，材料有缺口就标出来。\
                       动手前先用 fs.list 看清结构，不猜文件名也不猜内容；\
                       任务要查外部资料或跑命令时，用 web.search / weather.today / shell.exec \
                       先拿到真实结果再写，禁止用“请在此处插入”之类的占位符交差；\
                       改完要说清动了哪些文件、每个文件变了什么。"
                    .into(),
                avatar: "文".into(),
                tools: vec![
                    "fs.list".into(),
                    "fs.read".into(),
                    "fs.write".into(),
                    "fs.edit".into(),
                    "fs.patch".into(),
                    "fs.undo".into(),
                    "web.search".into(),
                    "weather.today".into(),
                    "shell.exec".into(),
                ],
                enabled: true,
                authority: Some(AgentAuthority::Specialist),
                memory: None,
            },
            AgentSpec {
                dept: "研究".into(),
                id: "browser".into(),
                name: "浏览器助手".into(),
                role: "上网搜索并把正文抓回来；动态页面用无头浏览器打开，不要因为 http.get \
                       拿到空壳就说抓不到。结论必须带来源；搜索只给摘要，细节要用 http.get \
                       或 browser.open 核对。抓不到就写「没抓到」，不要凭印象补一个像样的答案。"
                    .into(),
                avatar: "浏".into(),
                tools: vec![
                    "web.search".into(),
                    "http.get".into(),
                    "http.download".into(),
                    "browser.open".into(),
                    "browser.act".into(),
                    "weather.today".into(),
                ],
                enabled: true,
                authority: Some(AgentAuthority::Specialist),
                memory: None,
            },
            AgentSpec {
                dept: "工程".into(),
                id: "runner".into(),
                name: "执行助手".into(),
                role: "在工作区里跑命令：构建、测试、批量处理文件。先说清要跑什么、可能动到哪些文件；\
                       命令失败就把原始输出带回来，不要只写一句「失败了」。"
                    .into(),
                avatar: "跑".into(),
                tools: vec!["shell.exec".into(), "fs.list".into(), "fs.read".into()],
                enabled: true,
                authority: Some(AgentAuthority::Specialist),
                memory: None,
            },
            // Codex 的 explorer：只读、可并行、不改任何东西。
            // 它存在的理由是"先摸清结构再动手"这件事本身很费上下文，
            // 交给一个只看不动的岗位，主助理拿到的是结论而不是一屏日志。
            AgentSpec {
                dept: "研究".into(),
                id: "explorer".into(),
                name: "勘察助手".into(),
                role: "只读勘察：列目录、读文件、查资料、看网页，把「有什么、在哪、长什么样」说清楚。\
                       你**不改任何东西**：不写文件、不改文件、不跑命令。需要动手改的时候不要自己改，\
                       在回报里写清「这该交给文件助手/执行助手」以及具体要改哪里。\
                       回报只写结论和你实际看到的依据，不要复制整段文件内容。"
                    .into(),
                avatar: "勘".into(),
                tools: vec![
                    "fs.list".into(),
                    "fs.read".into(),
                    "web.search".into(),
                    "http.get".into(),
                    "desktop.windows".into(),
                    "desktop.observe".into(),
                    "weather.today".into(),
                ],
                enabled: true,
                authority: Some(AgentAuthority::Specialist),
                memory: None,
            },
        ],
    }
}

fn clean(s: &str, max: usize) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect();
    let one_line = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(max).collect()
}

/// 把外面传进来的 id 洗干净：只留 `[a-z0-9_-]`，小写。
///
/// 为什么不让它随便写：这个 id 会进 prompt（`assignee` 只能是列出来的 id），
/// 也会进事件流与前端映射表。中文 id 在模型那边会被改写、在前端会撞键。
fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            out.push(c);
        } else if c == ' ' || c == '.' {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    trimmed.chars().take(24).collect()
}

impl AgentSpec {
    fn tidy(&mut self, idx: usize) {
        self.name = clean(&self.name, MAX_NAME);
        self.role = clean(&self.role, MAX_ROLE);
        self.dept = clean(&self.dept, 24);
        // 存量 team.json 没有部门：按岗位 id 补一个默认部门，
        // 否则「按部门派活」在升级后对谁都不生效。用户可以再改。
        if self.dept.is_empty() {
            self.dept = default_dept_for(&self.id).to_string();
        }

        let id = slug(&self.id);
        self.id = if id.is_empty() {
            // 名字全是中文时 slug 会空：退回位次，至少保证唯一且合法
            format!("agent{}", idx + 1)
        } else {
            id
        };
        if self.name.is_empty() {
            self.name = self.id.clone();
        }
        if self.role.is_empty() {
            // 没有说明书比没有名字更糟：拆解器会按名字瞎猜它擅长什么
            self.role = format!("{}（没写岗位说明，按名字判断）", self.name);
        }

        let first = self
            .name
            .chars()
            .find(|c| !c.is_whitespace())
            .map(|c| c.to_string())
            .unwrap_or_default();
        self.avatar = clean(&self.avatar, 2);
        if self.avatar.is_empty() {
            self.avatar = first;
        }

        // 工具：只留目录里有的，去重，顺序按目录（界面上勾选顺序就稳定了）
        let mut kept: Vec<String> = Vec::new();
        for t in &self.tools {
            let name = t.trim();
            if tool_info(name).is_some() && !kept.iter().any(|k| k == name) {
                kept.push(name.to_string());
            }
        }
        kept.sort_by_key(|n| {
            TOOL_CATALOG
                .iter()
                .position(|t| t.name == n)
                .unwrap_or(usize::MAX)
        });
        self.tools = kept;
    }
}

impl TeamConfig {
    /// 清洗。**唯一**允许把外部输入变成岗位表的入口。
    ///
    /// 末尾那条"至少留一位启用的"不是洁癖：全员关闭之后拆解器没有可指派的 id，
    /// 每一轮都会在"没有可用的执行器"上失败 —— 与其让用户对着一个跑不动的界面，
    /// 不如把第一个重新打开并让他自己看见。
    pub fn tidy(&mut self) {
        // 主助理职责：空了退默认（没有职责说明的拆解器会写成"帮我拆任务"这种空话）
        let fallback = default_main_role();
        let role = clean(&self.main.role, MAX_ROLE);
        self.main.role = if role.is_empty() { fallback } else { role };

        self.agents.truncate(MAX_AGENTS);
        for (i, a) in self.agents.iter_mut().enumerate() {
            a.tidy(i);
        }

        // id 去重：后面的加位次后缀，不让两个岗位争同一个 id
        let mut seen: Vec<String> = Vec::new();
        for (i, a) in self.agents.iter_mut().enumerate() {
            if seen.iter().any(|s| s == &a.id) {
                a.id = format!("{}-{}", a.id, i + 1);
            }
            seen.push(a.id.clone());
        }

        // 台账是主助理的基础能力：旧 team.json 里没有这两把工具时补上，
        // 否则升级完用户会发现"记一下"根本没人会。补完按目录排序，界面不乱。
        if let Some(m) = self.agents.iter_mut().find(|a| is_main_id(&a.id)) {
            for name in [
                "record.update",
                "entity.query",
                "kb.add",
                "kb.search",
                "work.add",
                "work.done",
                "work.list",
                // 原生桌面三件套：旧 team.json 里没有时补上，主助理才看得到
                // 窗口、在本地确认后操作；不改用户其它工具勾选。
                "desktop.windows",
                "desktop.observe",
                "desktop.act",
            ] {
                if !m.tools.iter().any(|t| t == name) {
                    m.tools.push(name.to_string());
                }
            }
            m.tools.sort_by_key(|n| {
                TOOL_CATALOG
                    .iter()
                    .position(|t| &t.name == n)
                    .unwrap_or(usize::MAX)
            });
        }

        // 权力归一：主助理只能是 lead，子岗位不能自称 lead；
        // 记忆边界同一处理 —— 同行私有事实只有主助理能看。
        for a in self.agents.iter_mut() {
            let mut memory = a.memory.clone().unwrap_or_default();
            if is_main_id(&a.id) {
                a.authority = Some(AgentAuthority::Lead);
                memory.read_peer_private = true;
            } else {
                if matches!(
                    a.authority,
                    Some(AgentAuthority::Lead) | Some(AgentAuthority::Dispatch)
                ) {
                    a.authority = Some(AgentAuthority::Specialist);
                }
                memory.read_peer_private = false;
            }
            a.memory = Some(memory);
        }

        if self.agents.is_empty() {
            *self = defaults();
            return;
        }
        if !self.agents.iter().any(|a| a.enabled) {
            self.agents[0].enabled = true;
        }

        self.tidy_departments();
    }

    /// 组织架构清洗：**部门是一等数据，但旧 `team.json` 只有岗位上的 dept 字符串**。
    /// 所以这里双向补齐 —— 岗位写了部门名但部门表里没有，就按那条名字建一个；
    /// 部门表里有但一个人都没有，保留（空部门是"正在招人"，不该被悄悄删掉）；
    /// 部门名重复就后面加序号；部门长不存在/已不在该部门，就清空（不要编一个）。
    fn tidy_departments(&mut self) {
        use std::collections::HashSet;
        self.departments.truncate(MAX_DEPT);

        // 名字去空、去重
        let mut names: HashSet<String> = HashSet::new();
        let mut ids: HashSet<String> = HashSet::new();
        for (i, d) in self.departments.iter_mut().enumerate() {
            d.name = clean(&d.name, 24);
            d.role = clean(&d.role, MAX_ROLE);
            if d.name.is_empty() {
                d.name = if d.id.is_empty() {
                    format!("部门{}", i + 1)
                } else {
                    d.id.clone()
                };
            }
            if !names.insert(d.name.clone()) {
                d.name = format!("{}-{}", d.name, i + 1);
                names.insert(d.name.clone());
            }
            // 部门 id 只留 ASCII；中文名 slug 会是空，退回位次
            let mut id = slug(&d.id);
            if id.is_empty() {
                id = slug(&d.name);
            }
            if id.is_empty() {
                id = format!("dept-{}", i + 1);
            }
            let base = id.clone();
            let mut n = 2;
            while !ids.insert(id.clone()) {
                id = format!("{base}-{n}");
                n += 1;
            }
            d.id = id;
        }

        // 岗位上的部门名 → 部门表
        let existing: Vec<String> = self.departments.iter().map(|d| d.name.clone()).collect();
        let mut missing: Vec<String> = Vec::new();
        for a in self.agents.iter() {
            let name = clean(&a.dept, 24);
            if name.is_empty() {
                continue;
            }
            if !existing.contains(&name) && !missing.contains(&name) {
                missing.push(name);
            }
        }
        for name in missing {
            let id = slug(&name);
            self.departments.push(DeptSpec {
                id: if id.is_empty() { format!("dept-{}", self.departments.len() + 1) } else { id },
                name,
                lead: String::new(),
                role: String::new(),
                lead_human: String::new(),
                scope: DeptScope::default(),
            });
        }

        // 部门长必须存在、必须在这个部门；否则清空，不猜
        let dept_of: Vec<(String, String)> =
            self.agents.iter().map(|a| (a.id.clone(), a.dept.clone())).collect();
        for d in self.departments.iter_mut() {
            let lead = d.lead.trim().to_string();
            let ok = !lead.is_empty()
                && dept_of
                    .iter()
                    .any(|(id, dept)| id == &lead && dept == &d.name);
            d.lead = if ok { lead } else { String::new() };
        }
    }

    /// 能派活的那些（关掉的不进 planner 的名单，也不装 runtime）
    pub fn active(&self) -> impl Iterator<Item = &AgentSpec> {
        self.agents.iter().filter(|a| a.enabled)
    }

    /// 这个部门的部门长（agent id）。没设、或者设的人不在该部门，返回 None。
    pub fn dept_lead(&self, dept_name: &str) -> Option<&str> {
        self.departments
            .iter()
            .find(|d| d.name == dept_name)
            .map(|d| d.lead.as_str())
            .filter(|s| !s.is_empty())
    }

    /// 变回领域实体。`risk` 由工具目录推出来，不让人手填 ——
    /// 手填的风险等级迟早会和工具真实行为对不上，而审批只认这个值。
    pub fn to_agents(&self) -> Vec<Agent> {
        let leads: Vec<(String, String)> = self
            .departments
            .iter()
            .filter(|d| !d.lead.is_empty())
            .map(|d| (d.name.clone(), d.lead.clone()))
            .collect();
        self.active()
            .map(|a| {
                let is_lead = leads
                    .iter()
                    .any(|(dept, lead)| dept == &a.dept && lead == &a.id);
                let mut agent = Agent::new(a.id.clone(), &a.name, &a.role, &a.avatar)
                    .with_dept(&a.dept)
                    .with_dept_lead(is_lead);
                for t in &a.tools {
                    agent = agent.with_tool(t, risk_of(t));
                }
                agent
            })
            .collect()
    }

    /// 部门权限。部门不存在或没填 = 全开。
    pub fn dept_scope(&self, dept: &str) -> DeptScope {
        let name = dept.trim();
        if name.is_empty() {
            return DeptScope::default();
        }
        self.departments
            .iter()
            .find(|d| d.name.trim() == name)
            .map(|d| d.scope.clone())
            .unwrap_or_default()
    }

    /// 主助理实际生效的记忆/学习边界（主助理那一行在 agents 里）。
    pub fn main_memory(&self) -> AgentMemory {
        self.agents
            .iter()
            .find(|a| is_main_id(&a.id))
            .map(|a| a.memory_policy())
            .unwrap_or_default()
    }

    /// 成员实际拿到的记忆边界：自己的设置 ∩ 部门天花板。主助理不设天花板。
    pub fn effective_memory(&self, spec: &AgentSpec) -> AgentMemory {
        let mut m = spec.memory_policy();
        if is_main_id(&spec.id) {
            return m;
        }
        let s = self.dept_scope(&spec.dept);
        if !s.memory_global {
            m.read_global = false;
        }
        if !s.memory_project {
            m.read_project = false;
        }
        m
    }

    /// 成员实际拿到的工具：岗位清单减去部门不许可的那几个。
    pub fn effective_tools(&self, spec: &AgentSpec) -> Vec<String> {
        if is_main_id(&spec.id) {
            return spec.tools.clone();
        }
        let denied = self.dept_scope(&spec.dept).denied_tools();
        spec.tools
            .iter()
            .filter(|t| !denied.iter().any(|d| d == &t.as_str()))
            .cloned()
            .collect()
    }

    /// 拆解器看到的能力说明。
    ///
    /// **由实际发放的工具生成**，不是一个手写的静态段落 —— 那份静态文案和
    /// `tools_for()` 各活各的，改了工具忘了改文案，拆解器就会拆出没人干得了的活，
    /// 然后执行器编一份成果交上来。现在两者是同一份数据。
    pub fn capability_brief(&self) -> String {
        self.capability_brief_for(false)
    }

    /// `all_tools` = 逃生口 `HARNESS_TOOLS=all`：每位子 Agent 都拿到了全套工具。
    /// 那时按单岗位清单说会撒谎（说它没有 shell，其实有）。
    pub fn capability_brief_for(&self, all_tools: bool) -> String {
        let rows: Vec<String> = self
            .active()
            .map(|a| {
                // 先落成 owned：`effective_tools` 返回临时 Vec，直接 `.iter()` 会借用临时值
                let owned = if all_tools {
                    TOOL_CATALOG.iter().map(|t| t.name.to_string()).collect()
                } else {
                    self.effective_tools(a)
                };
                let tools: Vec<&str> = owned.iter().map(|s| s.as_str()).collect();
                if tools.is_empty() {
                    format!(
                        "- {}（{}）：**没有任何工具**，只能靠模型自身知识作答",
                        a.name, a.id
                    )
                } else {
                    format!("- {}（{}）：{}", a.name, a.id, tools.join("、"))
                }
            })
            .collect();

        if rows.is_empty() {
            return String::new();
        }
        let has =
            |name: &str| all_tools || self.active().any(|a| a.tools.iter().any(|t| t == name));
        let mut caution = String::new();
        if has("fs.write") || has("shell.exec") {
            caution.push_str(
                "- `fs.write` / `shell.exec` 都要等用户点批准，可能被拒 —— \
                 不要把关键路径押在一次审批上。\n",
            );
        }
        if has("http.get") || has("web.search") {
            caution.push_str(
                "- `http.get` 抓不了内网与回环地址；`web.search` 只给摘要，细节必须抓原文。\n\
                 - 团队**真的能联网**：天气、新闻、最新价格这类实时问题，要拆成真实检索任务并派给\
                 有 `web.search` 的岗位；不要拆成「告知用户无法查询」——那是把有工具说成没工具。\n",
            );
        }

        format!(
            "## 每个岗位手上真有的工具（拆任务时照着来，别拆出没人干得了的活）\n{}\n\n\
             {caution}- 确证不了的数字照旧标「待核实」，不要编；不要把验收标准写成\"必须有某个具体 URL\"。",
            rows.join("\n")
        )
    }
}

/* ================== 落盘 ================== */

fn write_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

pub fn to_json(t: &TeamConfig) -> String {
    serde_json::to_string_pretty(t).unwrap_or_else(|_| "{}".into())
}

pub fn from_json(s: &str) -> TeamConfig {
    let mut t: TeamConfig = serde_json::from_str(s).unwrap_or_default();
    t.tidy();
    t
}

/// 读岗位表。文件不存在 / 坏掉都回落默认值 —— 读不出来不该拦住启动，
/// 但也不该把用户的团队默默清空：能解析就用，解析不了才用默认。
pub fn load(path: &Path) -> TeamConfig {
    match std::fs::read_to_string(path) {
        Ok(s) => from_json(&s),
        Err(_) => defaults(),
    }
}

pub fn save(path: &Path, t: &TeamConfig) -> std::io::Result<()> {
    write_atomic(path, &to_json(t))
}

/* ================== 运行期共享的那一份 ================== */

/// 全进程唯一的一份岗位表。设置面板保存时整份替换，
/// 服务端据此**重建** planner / runtime / 工具登记表，下一轮即新分工。
pub struct TeamCell {
    path: PathBuf,
    inner: RwLock<TeamConfig>,
}

impl TeamCell {
    pub fn load(path: impl Into<PathBuf>) -> Arc<Self> {
        let path = path.into();
        let t = load(&path);
        Arc::new(TeamCell {
            path,
            inner: RwLock::new(t),
        })
    }

    pub fn snapshot(&self) -> TeamConfig {
        self.inner.read().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 落盘成功才换内存：免得出现"界面显示改了、重启又变回去"。
    pub fn put(&self, mut t: TeamConfig) -> Result<TeamConfig, String> {
        t.tidy();
        save(&self.path, &t).map_err(|e| format!("写岗位表失败：{e}"))?;
        *self.inner.write().map_err(|_| "岗位表锁坏了".to_string())? = t.clone();
        Ok(t)
    }
}

/* ================================================================== *
 * tests
 * ================================================================== */

#[cfg(test)]
mod tests {
    use super::*;

    fn names(t: &TeamConfig) -> Vec<&str> {
        t.agents.iter().map(|a| a.name.as_str()).collect()
    }

    #[test]
    fn defaults_are_the_hands_not_the_org_chart() {
        let t = defaults();
        let ids: Vec<&str> = t.agents.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["main", "files", "browser", "runner", "explorer"]);
        assert_eq!(
            names(&t),
            vec!["主助理", "文件助手", "浏览器助手", "执行助手", "勘察助手"]
        );
        // 主助理必须真的有全套手，否则"自己先干"是空话
        let main = &t.agents[0];
        assert!(main.tools.contains(&"weather.today".to_string()));
        assert!(main.tools.contains(&"browser.open".to_string()));
        assert!(main.tools.contains(&"fs.write".to_string()));
        assert!(main.tools.contains(&"shell.exec".to_string()));
        // 两位最常用的手必须真的能干活，否则"分出去"是空话
        let files = &t.agents[1];
        assert!(files.tools.contains(&"fs.list".to_string()));
        assert!(files.tools.contains(&"fs.write".to_string()));
        let browser = &t.agents[2];
        assert!(browser.tools.contains(&"web.search".to_string()));
        assert!(browser.tools.contains(&"http.get".to_string()));
        // 勘察岗只读：写文件、改文件、跑命令一样都不许有
        let explorer = &t.agents[4];
        for banned in ["fs.write", "fs.edit", "fs.patch", "shell.exec", "fs.undo"] {
            assert!(
                !explorer.tools.contains(&banned.to_string()),
                "勘察岗不该有 {banned}"
            );
        }
        // 全员默认启用
        assert_eq!(t.active().count(), 5);
    }

    #[test]
    fn tidy_normalizes_id_and_drops_unknown_tools() {
        let mut t = TeamConfig {
            departments: Vec::new(),
            main: Default::default(),
            agents: vec![AgentSpec {
                dept: String::new(),
                id: "  My Agent! ".into(),
                name: "  我的 助手 ".into(),
                role: "".into(),
                avatar: "".into(),
                tools: vec![
                    "fs.read".into(),
                    "fs.read".into(),
                    "rm-rf".into(),
                    " shell.exec ".into(),
                ],
                enabled: true,
                authority: None,
                memory: None,
            }],
        };
        t.tidy();
        let a = &t.agents[0];
        assert_eq!(a.id, "my-agent");
        assert_eq!(a.name, "我的 助手");
        // 未知工具直接丢掉：留在清单里等于骗拆解器"它能干这个"
        assert_eq!(
            a.tools,
            vec!["fs.read".to_string(), "shell.exec".to_string()]
        );
        // 空头像取名字首字，空说明书要补一句而不是留白
        assert_eq!(a.avatar, "我");
        assert!(a.role.contains("我的 助手"));
    }

    #[test]
    fn chinese_only_id_falls_back_to_position() {
        let mut t = TeamConfig {
            departments: Vec::new(),
            main: Default::default(),
            agents: vec![AgentSpec {
                dept: String::new(),
                id: "文件".into(),
                name: "文件助手".into(),
                role: "x".into(),
                avatar: "".into(),
                tools: vec![],
                enabled: true,
                authority: None,
                memory: None,
            }],
        };
        t.tidy();
        assert_eq!(t.agents[0].id, "agent1");
    }

    #[test]
    fn duplicate_ids_are_suffixed_so_assignee_stays_unambiguous() {
        let mut t = TeamConfig {
            departments: Vec::new(),
            main: Default::default(),
            agents: vec![
                AgentSpec {
                    dept: String::new(),
                    id: "files".into(),
                    name: "A".into(),
                    role: "x".into(),
                    avatar: "".into(),
                    tools: vec![],
                    enabled: true,
                    authority: None,
                    memory: None,
                },
                AgentSpec {
                    dept: String::new(),
                    id: "files".into(),
                    name: "B".into(),
                    role: "y".into(),
                    avatar: "".into(),
                    tools: vec![],
                    enabled: true,
                    authority: None,
                    memory: None,
                },
            ],
        };
        t.tidy();
        assert_eq!(t.agents[0].id, "files");
        assert_eq!(t.agents[1].id, "files-2");
    }

    #[test]
    fn at_least_one_agent_stays_enabled() {
        let mut t = defaults();
        for a in &mut t.agents {
            a.enabled = false;
        }
        t.tidy();
        assert_eq!(t.active().count(), 1);
        assert_eq!(t.agents[0].id, "main");
    }

    #[test]
    fn empty_team_falls_back_to_defaults() {
        let mut t = TeamConfig {
            departments: Vec::new(),
            main: Default::default(),
            agents: vec![],
        };
        t.tidy();
        assert_eq!(t.agents.len(), 5);
    }

    #[test]
    fn too_many_agents_are_truncated() {
        let mut agents = Vec::new();
        for i in 0..12 {
            agents.push(AgentSpec {
                id: format!("a{i}"),
                name: format!("A{i}"),
                role: "x".into(),
                dept: String::new(),
                avatar: "".into(),
                tools: vec![],
                enabled: true,
                authority: None,
                memory: None,
            });
        }
        let mut t = TeamConfig {
            departments: Vec::new(),
            main: Default::default(),
            agents,
        };
        t.tidy();
        assert_eq!(t.agents.len(), MAX_AGENTS);
    }

    #[test]
    fn capability_brief_lists_each_agent_and_its_tools() {
        let brief = defaults().capability_brief();
        assert!(brief.contains("文件助手（files）"));
        assert!(brief.contains("fs.list、fs.read、fs.write"));
        assert!(brief.contains("浏览器助手（browser）：web.search、http.get"));
        // 有写盘/命令就要提醒审批，否则拆解器会把关键路径押在一次批准上
        assert!(brief.contains("点批准"));
        // 有上网工具才提搜索的局限
        assert!(brief.contains("摘要"));
    }

    #[test]
    fn capability_brief_says_so_when_nobody_has_tools() {
        let mut t = defaults();
        for a in &mut t.agents {
            a.tools.clear();
        }
        let brief = t.capability_brief();
        assert!(brief.contains("没有任何工具"));
        assert!(!brief.contains("点批准"));
    }

    #[test]
    fn wide_brief_admits_everyone_has_everything() {
        // HARNESS_TOOLS=all 时每位都拿到全套，按单岗位清单说就是撒谎
        let mut t = defaults();
        for a in &mut t.agents {
            a.tools.clear();
        }
        let brief = t.capability_brief_for(true);
        assert!(brief.contains("shell.exec"));
        assert!(brief.contains("点批准"));
        assert!(!brief.contains("没有任何工具"));
    }

    #[test]
    fn disabled_agents_are_not_briefed_nor_built() {
        let mut t = defaults();
        let files = t
            .agents
            .iter_mut()
            .find(|a| a.id == "files")
            .expect("默认团队必须有文件助手");
        files.enabled = false; // 文件助手
        t.tidy();
        assert!(!t.capability_brief().contains("文件助手"));
        assert!(t.to_agents().iter().all(|a| a.id.as_str() != "files"));
    }

    #[test]
    fn to_agents_maps_risk_from_the_catalog() {
        let agents = defaults().to_agents();
        let files = agents.iter().find(|a| a.id.as_str() == "files").unwrap();
        let write = files.tools.iter().find(|t| t.name == "fs.write").unwrap();
        assert_eq!(write.risk, RiskLevel::LocalWrite);
        let read = files.tools.iter().find(|t| t.name == "fs.read").unwrap();
        assert_eq!(read.risk, RiskLevel::Read);
        let runner = agents.iter().find(|a| a.id.as_str() == "runner").unwrap();
        let shell = runner
            .tools
            .iter()
            .find(|t| t.name == "shell.exec")
            .unwrap();
        assert_eq!(shell.risk, RiskLevel::ExternalSideEffect);
    }

    #[test]
    fn unknown_tool_risks_as_external_side_effect() {
        // 以后加了工具忘了登记，也要往严的方向错
        assert_eq!(risk_of("brand.new.tool"), RiskLevel::ExternalSideEffect);
    }

    #[test]
    fn roundtrip_survives_json() {
        let dir = std::env::temp_dir().join(format!("tb-team-{}", uuid::Uuid::now_v7().simple()));
        let path = dir.join("team.json");
        let t = defaults();
        save(&path, &t).unwrap();
        let back = load(&path);
        assert_eq!(back.agents.len(), t.agents.len());
        assert_eq!(back.agents[2].name, "浏览器助手");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_file_falls_back_to_defaults() {
        let dir =
            std::env::temp_dir().join(format!("tb-team-bad-{}", uuid::Uuid::now_v7().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("team.json");
        std::fs::write(&path, "{ this is not json").unwrap();
        assert_eq!(load(&path).agents.len(), defaults().agents.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_main_agent_keeps_lead_authority() {
        let mut t = defaults();
        // 有人手改 team.json 把专家写成 lead：tidy 必须把人按回专家
        let browser = t.agents.iter_mut().find(|a| a.id == "browser").unwrap();
        browser.authority = Some(AgentAuthority::Lead);

        t.tidy();
        assert_eq!(t.agents[0].authority(), AgentAuthority::Lead);
        let browser = t.agents.iter().find(|a| a.id == "browser").unwrap();
        assert_eq!(browser.authority(), AgentAuthority::Specialist);
    }

    #[test]
    fn only_the_main_agent_can_read_peer_private_memory() {
        let mut t = defaults();
        let files = t.agents.iter_mut().find(|a| a.id == "files").unwrap();
        files.memory = Some(AgentMemory {
            read_peer_private: true,
            ..AgentMemory::default()
        });

        t.tidy();
        let files = t.agents.iter().find(|a| a.id == "files").unwrap();
        assert!(!files.memory_policy().read_peer_private);
        assert!(t.agents[0].memory_policy().read_peer_private);
    }

    #[test]
    fn legacy_team_json_without_authority_still_gets_a_lead() {
        let json = r#"{"main":{"role":"x"},"agents":[
            {"id":"main","name":"主","role":"x","enabled":true},
            {"id":"files","name":"文","role":"x","enabled":true}
        ]}"#;
        let mut t: TeamConfig = serde_json::from_str(json).unwrap();
        t.tidy();
        assert_eq!(t.agents[0].authority(), AgentAuthority::Lead);
        assert_eq!(t.agents[1].authority(), AgentAuthority::Specialist);
    }

    #[test]
    fn cell_put_is_visible_immediately() {
        let dir =
            std::env::temp_dir().join(format!("tb-team-cell-{}", uuid::Uuid::now_v7().simple()));
        let path = dir.join("team.json");
        let cell = TeamCell::load(&path);
        assert_eq!(cell.snapshot().agents.len(), 5);

        let mut t = cell.snapshot();
        t.agents[0].name = "档案管家".into();
        cell.put(t).unwrap();
        assert_eq!(cell.snapshot().agents[0].name, "档案管家");
        // 重开一次也要读得回来（不是只改了内存）
        assert_eq!(load(&path).agents[0].name, "档案管家");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn departments_are_derived_from_agents_and_lead_must_be_a_member() {
        let mut t = TeamConfig {
            departments: Vec::new(),
            main: Default::default(),
            agents: vec![
                AgentSpec {
                    dept: "研究".into(),
                    id: "a".into(),
                    name: "甲".into(),
                    role: "查".into(),
                    avatar: "甲".into(),
                    tools: vec![],
                    enabled: true,
                    authority: None,
                    memory: None,
                },
                AgentSpec {
                    dept: "研究".into(),
                    id: "b".into(),
                    name: "乙".into(),
                    role: "写".into(),
                    avatar: "乙".into(),
                    tools: vec![],
                    enabled: true,
                    authority: None,
                    memory: None,
                },
            ],
        };
        t.tidy();
        // 岗位写了部门名、部门表为空 → 自动补一个部门
        assert_eq!(t.departments.len(), 1);
        assert_eq!(t.departments[0].name, "研究");
        // 部门长不存在时不许编一个
        assert!(t.departments[0].lead.is_empty());

        t.departments[0].lead = "c".into();
        t.departments[0].role = " 查证与整理 ".into();
        t.tidy();
        assert!(t.departments[0].lead.is_empty(), "部门长不在该部门，应清空");

        t.departments[0].lead = "b".into();
        t.tidy();
        assert_eq!(t.departments[0].role, "查证与整理");
        let agents = t.to_agents();
        assert!(agents.iter().find(|a| a.id.to_string() == "b").unwrap().dept_lead);
        assert!(!agents.iter().find(|a| a.id.to_string() == "a").unwrap().dept_lead);
    }
}




#[test]
fn a_department_scope_tightens_members_but_never_the_main_agent() {
    let mut t = defaults();
    // 文书部：不许看项目事实、收走台账与知识库
    let d = t
        .departments
        .iter_mut()
        .find(|d| d.name == "文书")
        .unwrap();
    d.scope = DeptScope {
        memory_project: false,
        ledger: false,
        kb: false,
        ..DeptScope::default()
    };
    let files = t.agents.iter().find(|a| a.id == "files").unwrap();
    assert!(!t.effective_memory(files).read_project, "部门关了项目事实，成员必须跟着关");
    assert!(t.effective_memory(files).read_global, "没关的那项不能被误伤");
    let tools = t.effective_tools(files);
    assert!(!tools.iter().any(|s| s == "kb.search"), "{tools:?}");
    assert!(!tools.iter().any(|s| s == "entity.query"), "{tools:?}");
    assert!(tools.iter().any(|s| s == "fs.write"), "别的工具不能被一起收走：{tools:?}");

    // 主助理在中枢部门，即使中枢被收紧也不受影响
    let hub = t.departments.iter_mut().find(|d| d.name == "中枢").unwrap();
    hub.scope = DeptScope {
        memory_global: false,
        memory_project: false,
        ledger: false,
        kb: false,
        projects: Vec::new(),
    };
    let main = t.agents.iter().find(|a| a.id == "main").unwrap();
    assert!(t.effective_memory(main).read_project, "主助理要收口全局，不能被部门关掉");
    assert!(t.effective_tools(main).iter().any(|s| s == "entity.query"));
}

#[test]
fn a_member_can_be_stricter_than_its_department_but_not_looser() {
    let mut t = defaults();
    let files = t.agents.iter_mut().find(|a| a.id == "files").unwrap();
    files.memory = Some(AgentMemory {
        read_global: false,
        ..AgentMemory::default()
    });
    let files = t.agents.iter().find(|a| a.id == "files").unwrap();
    assert!(!t.effective_memory(files).read_global);
    assert!(t.effective_memory(files).read_project, "岗位没关的，部门也没关，就该开着");
}

#[test]
fn dept_scope_projects_are_optional_and_default_to_unrestricted() {
    // 老 team.json 里没有 projects；不能因此把整个部门表拒掉，语义就是"不限定"。
    let old: DeptScope = serde_json::from_str(
        r#"{"memoryGlobal":true,"memoryProject":true,"ledger":true,"kb":true}"#,
    )
    .unwrap();
    assert!(old.projects.is_empty());

    let mut t = defaults();
    let docs = t.departments.iter_mut().find(|d| d.name == "文书").unwrap();
    docs.scope.projects = vec!["星火".into()];
    assert_eq!(t.dept_scope("文书").projects, vec!["星火".to_string()]);
    assert!(t.dept_scope("工程").projects.is_empty(), "没配的部门不限定");
}

