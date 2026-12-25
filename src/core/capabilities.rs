//! 每轮的能力裁剪：按“这句话要干什么 + 当前项目”只发需要的工具和岗位。
//!
//! 为什么放在这里：岗位表（`team.json`）是用户长期配置，不能因为一句「你好」
//! 就被改写；但每轮都把 8 个工具全塞给模型，既费 token 又让拆解器误以为
//! 什么都能派。这里做一份**一次性**的裁剪视图：只影响本轮装配，不落盘。
//!
//! 规则刻意是白盒、可解释的：
//! - 没命中任何能力关键词 → 主助理零工具，只靠模型自身回答；
//! - 天气/搜索/网页/文件/命令各按动词与名词分配；
//! - 子 Agent 只有在对应能力出现时才启用，避免“主助理正在拆分任务”成为默认动作；
//! - 项目可以在 `data/capabilities/<项目名>.json` 里写 `tools` / `roles` / `skills`
//!   白名单，覆盖自动判断。文件不存在就完全走自动规则。

use serde::Deserialize;
use std::path::PathBuf;

use crate::core::mcp;

#[derive(Debug, Clone, Default, Deserialize)]
struct ProjectCaps {
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default)]
    roles: Option<Vec<String>>,
    #[serde(default)]
    skills: Option<Vec<String>>,
    /// 这个项目启用的 MCP 服务器。目录本身全局共享，这里只决定启用哪些。
    #[serde(default)]
    mcp: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CapabilityRoute {
    pub tools: Vec<String>,
    pub roles: Vec<String>,
    /// `None` = 不按项目限制技能；`Some(vec![])` = 这个项目明确不要技能。
    pub skills: Option<Vec<String>>,
    /// `None` = 这个项目没有指定 MCP；`Some(vec![])` = 明确不启用 MCP。
    pub mcp: Option<Vec<String>>,
    /// 命中的能力标签，只用于日志/面板解释，不参与装配。
    pub matched: Vec<String>,
}

fn has_any(text: &str, words: &[&str]) -> bool {
    words.iter().any(|w| text.contains(w))
}

/// ASCII 命令名按“整词”匹配，避免 `github` 里的 `git` 把网页查询误判成 shell 活。
/// 中文直接当分隔符，所以「用git提交」里的 `git` 仍能命中。
fn mentions_command(text: &str, names: &[&str]) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| names.iter().any(|n| token.eq_ignore_ascii_case(n)))
}

fn add(tools: &mut Vec<String>, name: &str) {
    if !tools.iter().any(|t| t == name) {
        tools.push(name.to_string());
    }
}

fn add_role(roles: &mut Vec<String>, name: &str) {
    if !roles.iter().any(|r| r == name) {
        roles.push(name.to_string());
    }
}

/// 项目名只允许字母数字/中文/下划线/短横线，防止拼出目录穿越。
fn safe_project(project: &str) -> String {
    project
        .trim()
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

fn load_project(project: &str) -> ProjectCaps {
    let name = safe_project(project);
    if name.is_empty() {
        return ProjectCaps::default();
    }
    let path = PathBuf::from("data/capabilities").join(format!("{name}.json"));
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<ProjectCaps>(&s).ok())
        .unwrap_or_default()
}

/// 目录里真正能调用的搜索/抓取类 MCP：已启用、非内置连接器、已经发现过工具，
/// 而且名字/说明/工具列表看得出是查外部资料的。
///
/// 只用配置开关判断会骗人：`enabled: true` 只说明"配置存在"，页面上的
/// `configured` 也不是连通状态。`mcp.call.*` 的参数枚举来自 tools/list 缓存，
/// 没缓存时模型既看不到工具名也填不出参数，给了也是白给一次调用。
/// 也不能把所有 MCP 一股脑塞进来：本机装了文件系统/Office MCP，查天气时
/// 挂上它们只会多一次误调用。
fn search_mcp_servers() -> Vec<String> {
    // 不能认裸 `search`：文件系统 MCP 也有 `search_files`，那是本地文件搜索，
    // 不是联网查资料。只认明确的外部检索信号。
    const SEARCH_WORDS: &[&str] = &[
        "web", "browser", "browse", "crawl", "scrape", "fetch", "context7", "tavily", "serper",
        "brave", "bing", "google", "internet", "online", "web search", "search the web",
        "documentation", "docs search", "搜索", "网页", "联网", "检索", "抓取",
    ];
    let cache = mcp::load_cache();
    mcp::load_configs()
        .into_iter()
        .filter(|c| c.enabled)
        .filter(|c| !matches!(c.transport.as_str(), "internal" | "connector"))
        .filter_map(|c| {
            let tools = cache.servers.get(&c.name)?;
            if tools.is_empty() {
                return None;
            }
            let hint = format!(
                "{} {} {} {}",
                c.name,
                c.description,
                c.family.as_deref().unwrap_or(""),
                tools
                    .iter()
                    .map(|t| format!("{} {}", t.name, t.description))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
            .to_lowercase();
            SEARCH_WORDS.iter().any(|w| hint.contains(w)).then_some(c.name)
        })
        // 一台服务器只占一个工具槽，但也不能让目录把整张工具表淹没。
        .take(4)
        .collect()
}

/// 句子里有没有像文件名的东西（`snake.html`、`hello.txt`、`报告.docx`）。
///
/// 小模型经常把“写一个 hello.txt”说成“写一个”，如果只按“保存/文件”这类词
/// 判断，就会被误送进闲聊快路，最后模型只能凭空说“已经写好了”。
fn mentions_file(text: &str) -> bool {
    const EXTS: &[&str] = &[
        "txt", "md", "markdown", "html", "htm", "css", "js", "jsx", "ts", "tsx", "json", "jsonl",
        "csv", "xml", "yaml", "yml", "toml", "ini", "log", "sql", "py", "rs", "go", "java", "c",
        "h", "cpp", "cs", "sh", "bat", "ps1", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "pdf",
        "png", "jpg", "jpeg", "gif", "svg", "webp", "zip", "tar", "gz", "exe", "dll", "mp3", "mp4",
        "wav",
    ];
    text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '，' | '。'
                    | '！'
                    | '？'
                    | '；'
                    | '：'
                    | '、'
                    | '（'
                    | '）'
                    | '【'
                    | '】'
                    | '《'
                    | '》'
                    | '"'
                    | '\''
                    | '`'
                    | ','
                    | ';'
                    | ':'
                    | ')'
                    | '('
                    | ']'
                    | '['
                    | '}'
                    | '{'
            )
    })
    .any(|word| {
        let Some((stem, ext)) = word.rsplit_once('.') else {
            return false;
        };
        !stem.is_empty()
            && !ext.is_empty()
            && EXTS.contains(&ext.trim_end_matches('。').to_ascii_lowercase().as_str())
    })
}

/// 纯寒暄/寒暄式闲聊：短、没有活的口吻、也没有在问问题。
/// 兜底工具只给"明显不是寒暄"的句子，免得一句「今天心情不错」背上整套 fs.*。
fn looks_like_chitchat(text: &str) -> bool {
    let t = text.trim();
    if t.chars().count() > 24 {
        return false;
    }
    const WORK: [&str; 20] = [
        "帮", "查", "搜", "写", "改", "做", "生成", "整理", "安装", "下载", "运行", "执行",
        "打开", "翻译", "总结", "记住", "建", "删", "发", "找",
    ];
    if WORK.iter().any(|k| t.contains(k)) {
        return false;
    }
    // 在问事就得有工具（"这个东西多少钱"也可能要查）。
    const ASK: [&str; 9] = ["? ", "？", "怎么", "为什么", "吗", "呢", "什么", "哪", "如何"];
    if ASK.iter().any(|k| t.contains(k)) {
        return false;
    }
    true
}

fn is_negated(before: &str) -> bool {    ["不", "不要", "不能", "不许", "不必", "不需要", "别", "禁止", "无需", "不用"]
        .iter().any(|n| before.trim_end().ends_with(n))
}

pub(crate) fn positive_action(text: &str, verbs: &[&str]) -> bool {
    verbs.iter().any(|v| text.match_indices(*v).any(|(at, _)| !is_negated(&text[..at])))
}

pub(crate) fn forbids_file_changes(text: &str) -> bool {
    static NO_WRITES: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:不要|不许|禁止|不|别)(?:修改|改动|改写|改|写入)(?:任何|所有)?文件(?:$|[\s，,。.!！；;])").unwrap()
    });
    NO_WRITES.is_match(text)
}

/// 仅识别明确的「读 A … 生成 B」。保留路径原貌，不从裸文件名猜测写权限。
/// 路径或动作关系不明确时交回普通规划；不能截取一个较长路径的前半段。
pub(crate) fn read_to_output(text: &str) -> Option<(&str, &str)> {
    use regex::Regex;
    use std::sync::LazyLock;
    const PATH: &str = r"[\p{L}\p{N}_./\\-]+\.(?i:txt|md|json|csv|log|html?|toml|ya?ml)\b";
    static FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(PATH).unwrap());
    static ACTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(
        r#"(?:(读取|读一下|查看|打开)|(生成|另存为|保存为|保存到|写入|写到|导出为|导出|输出到))\s*[`"“]?({PATH})"#
    )).unwrap());
    if forbids_file_changes(text) || FILE.find_iter(text).count() != 2 {
        return None;
    }
    let mut actions = ACTION.captures_iter(text);
    let (read, write) = (actions.next()?, actions.next()?);
    read.get(1)?;
    write.get(2)?;
    for action in [&read, &write] {
        let path = action.get(3)?;
        if is_negated(&text[..action.get(0)?.start()]) || text[path.end()..].starts_with(['.', '/', '\\'])
            || path.as_str().starts_with(['/', '\\']) || path.as_str().split(['/', '\\']).any(|s| s == "..") {
            return None;
        }
    }
    Some((read.get(3)?.as_str(), write.get(3)?.as_str()))
}

/// 按一句话选工具。返回值里的顺序固定，方便日志与单测。
pub fn route(input: &str, project: Option<&str>) -> CapabilityRoute {
    let text = input.to_lowercase();
    let mut tools: Vec<String> = Vec::new();
    let mut roles: Vec<String> = Vec::new();
    let mut matched: Vec<String> = Vec::new();

    let weather = has_any(
        &text,
        &[
            "天气",
            "气温",
            "温度",
            "下雨",
            "降雨",
            "台风",
            "空气质量",
            "预报",
            "冷吗",
            "热吗",
            "风大",
            "湿度",
            "紫外线",
        ],
    );
    let search = has_any(
        &text,
        &[
            "搜索",
            "搜一下",
            "搜搜",
            "查一下",
            "查查",
            "查询",
            "找一下",
            "找找",
            "最新",
            "最近",
            "新闻",
            "资料",
            "百科",
            "历史",
            "哪年",
            "大事",
            "论文",
            "教程",
            "官网",
            "是谁",
            "是什么",
            "为什么",
            "怎么样",
            // 真机踩坑：「帮我找一下最近绝区零游戏的奖励兑换码」既没有
            // 「查」也没有「搜索」，旧表判成闲聊快路，主助理零工具回答
            // 「我没有联网能力」，而设置里的 Tavily key 根本没被用上。
            "兑换码",
            "礼包码",
            "激活码",
            "邀请码",
            "奖励码",
            "礼包",
            "活动码",
            "攻略",
            "新版本",
            "更新了",
            "哪里领",
            "哪里能",
            "在哪领",
            "怎么领",
            "怎么获得",
            // 日报/周报这类"给我一份东西"的活，必须联网找料，否则模型只能
            // 嘴上说"我将使用…技能生成"，一个工具都不调（真机 23:45 那一轮）。
            "周报",
            "日报",
            "月报",
            "简报",
        ],
    );
    let url = text.contains("http://") || text.contains("https://");
    let browser = url
        || has_any(
            &text,
            &[
                "打开网页",
                "打开链接",
                "浏览器",
                "动态页",
                "登录",
                "点击",
                "网页内容",
                "抓取",
            ],
        );
    let read_file = has_any(
        &text,
        &[
            "文件",
            "目录",
            "文件夹",
            "路径",
            "读取",
            "打开文件",
            "看看",
            "源码",
            "代码",
            "配置",
            "日志",
            "项目里",
            "工程",
            "工作区",
        ],
    ) || text.contains(":\\")
        || text.contains(":/")
        || mentions_file(&text);
    let named_read = mentions_file(&text) && has_any(&text, &["读取", "读一下", "打开", "查看", "看看", "只读"]);
    let write_verbs = [
            "保存",
            "保存到",
            "保存为",
            "写入",
            "写到",
            "写进",
            "写文件",
            "写一份",
            "写个文件",
            "写一个文件",
            "输出到",
            "生成",
            "生成到",
            "导出",
            "整理成",
            "落盘",
            "创建",
            "新建",
            "新建文件",
            "创建文件",
            "改一下",
            "修改文件",
            "替换",
            "存到",
            "存成",
            "做一个",
            "做一个文件",
    ];
    let write_file = !forbids_file_changes(&text) && (positive_action(&text, &write_verbs)
        || (mentions_file(&text) && positive_action(&text, &["写一个", "写个", "编写", "修改", "修复", "更新", "改成", "改为", "重写", "修好", "改一下", "另存", "write ", "create ", "save ", "edit "]))
        || (!named_read && has_any(&text, &["报告", "文档", "表格", "周报", "日报", "月报", "简报", "汇报", "总结"])));
    let shell = has_any(
        &text,
        &[
            "命令",
            "终端",
            "命令行",
            "脚本",
            "编译",
            "构建",
            "部署",
            "安装",
            "测试",
            "进程",
            "端口",
            "运行一下",
            "跑一下",
            "执行一下",
        ],
    ) || mentions_command(&text, &["shell", "git", "npm", "cargo", "python"]);

    let desktop_ui = has_any(
        &text,
        &[
            "桌面",
            "窗口",
            "鼠标",
            "键盘",
            "原生应用",
            "桌面应用",
            "电脑操作",
            "操作电脑",
            "屏幕操作",
            "屏幕",
            "截屏",
            "截图",
            "记事本",
            "notepad",
            "计算器",
            "文件管理器",
            "资源管理器",
            "任务管理器",
            "控制面板",
            "windows设置",
            "弹出窗口",
        ],
    );
    if desktop_ui {
        add(&mut tools, "desktop.windows");
        add(&mut tools, "desktop.observe");
        matched.push("desktop".into());
        if has_any(
            &text,
            &[
                "点击", "点一下", "双击", "右键", "输入", "打字", "按键", "键盘", "鼠标", "拖动",
                "滚轮", "操作", "帮我点", "帮我填", "切到", "打开窗口", "关闭窗口", "截图",
            ],
        ) && !has_any(&text, &["只读", "只看", "不要点", "别点", "不要操作", "别动", "别操作", "不要输入", "不要改"])
        {
            add(&mut tools, "desktop.act");
        }
    }

    if weather {
        add(&mut tools, "weather.today");
        matched.push("weather".into());
    }
    if search || (browser && !url) {
        add(&mut tools, "web.search");
        matched.push("search".into());
    }
    if url || browser {
        add(&mut tools, "http.get");
        add(&mut tools, "http.download");
        add(&mut tools, "browser.open");
        add(&mut tools, "browser.act");
        matched.push("browser".into());
        add_role(&mut roles, "browser");
    }
    if read_file {
        add(&mut tools, "fs.list");
        add(&mut tools, "fs.read");
        matched.push("files.read".into());
        add_role(&mut roles, "files");
    }
    if write_file {
        add(&mut tools, "fs.write");
        add(&mut tools, "fs.edit");
        add(&mut tools, "fs.patch");
        if !read_file {
            add(&mut tools, "fs.list");
        }
        matched.push("files.write".into());
        add_role(&mut roles, "files");
    }
    if shell {
        add(&mut tools, "shell.exec");
        matched.push("shell".into());
        add_role(&mut roles, "runner");
    }
    // 只搜网页不需要拆给子 Agent：主助理自己 search 就够了。
    // 只有“打开/抓取具体页面”才可能值得交给浏览器岗位。

    // 用户直接问“有哪些 MCP/连接器”时，给一个只读目录入口。
    let mcp_ask = has_any(&text, &["mcp", "连接器", "工具列表", "能力列表"]);
    if mcp_ask {
        add(&mut tools, "mcp.list");
        matched.push("mcp".into());
    }

    // 扩展包只在“本轮本来就要干同类事”时补工具，不会因为装了一个包
    // 就让每句问候都重新背上全套工具。比如天气包声明 weather.today + http.get：
    // 只有本轮已经命中天气，才把包里的其它工具一起放进来。
    for p in crate::core::plugins::load()
        .into_iter()
        .filter(|p| p.enabled)
    {
        if p.tools.iter().any(|t| tools.iter().any(|cur| cur == t)) {
            for t in &p.tools {
                add(&mut tools, t);
            }
            matched.push(format!("plugin:{}", p.id));
        }
    }

    if !write_file && (named_read || forbids_file_changes(&text)) {
        tools.retain(|t| !matches!(t.as_str(), "fs.write" | "fs.edit" | "fs.patch" | "fs.undo" | "http.download")
            && (t != "shell.exec" || (shell && !forbids_file_changes(&text))));
    } else if read_to_output(input).is_some() && !shell {
        tools.retain(|t| !matches!(t.as_str(), "fs.edit" | "fs.patch" | "fs.undo" | "shell.exec"));
    }
    // 只要这一轮有工具，就给一块计划板。闲聊（工具为空）不给：一句"下午好"
    // 配个三步计划和它的风格不符。查天气也带着它 —— 与 Codex 一致，
    // 计划板是执行器的常备能力，而不是"这一轮看起来复杂"才临时加；
    // 用不用由模型按"一句话就能答的活别用"这条描述自己判断。
    // 放在项目裁剪之前 —— 项目显式收窄工具时，"没列 update_plan"就是没允许。
    if !tools.is_empty() {
        add(&mut tools, "update_plan");
    }
    let project = project.unwrap_or("main");
    let caps = load_project(project);
    if let Some(allowed) = caps.tools.as_ref() {
        tools.retain(|t| allowed.iter().any(|a| a == t));
    }
    if let Some(allowed) = caps.roles {
        roles.retain(|r| allowed.iter().any(|a| a == r));
    }

    // MCP 目录全局共享，项目只决定启用哪些服务器。
    // `Some([])` = 这个项目明确不用 MCP；`None` = 没配置，按关键词只给目录入口。
    let mcp = caps.mcp;
    if let Some(servers) = &mcp {
        add(&mut tools, "mcp.list");
        for s in servers {
            // 连接器/平台内置只能展示与引用，不能生成本地进程调用入口。
            if let Some(cfg) = mcp::find_config(s) {
                if matches!(cfg.transport.as_str(), "internal" | "connector") {
                    continue;
                }
            }
            add(&mut tools, &format!("mcp.call.{s}"));
        }
        matched.push("mcp".into());
    }
    // 用户明确问目录时，即使项目没有 mcp 配置，也要保住只读目录入口。
    if mcp_ask {
        add(&mut tools, "mcp.list");
    }
    // 项目没写 MCP 白名单时，已配置且已发现工具的服务器也该跟着实际工作走。
    // 否则用户明明在设置里配了可搜索/可抓取的 MCP，遇到"找一下最近…"却
    // 因为只命中 web.search 而永远看不到它；纯寒暄（一句"晚上好"）不会被
    // 这里拽进工具链。
    if mcp.is_none() && (search || browser) {
        let auto = search_mcp_servers();
        if !auto.is_empty() {
            add(&mut tools, "mcp.list");
            for s in auto {
                add(&mut tools, &format!("mcp.call.{s}"));
            }
            matched.push("mcp:auto".into());
        }
    }

    // 兜底：这句话明显不是寒暄，但关键词一个都没命中（"周报吧，过去七天"这种
    // 短句最容易被漏掉）。这时不能让主助理两手空空——没工具的它只会复述
    // "我将使用…技能生成"，一个动作都不做。给一套最小工具，用不用由模型判断。
    if tools.is_empty() && !looks_like_chitchat(&text) {
        for t in ["web.search", "fs.list", "fs.read", "fs.write", "fs.edit", "update_plan"] {
            // 项目显式收窄过工具时照样尊重它：没列出来就是没允许。
            if caps
                .tools
                .as_ref()
                .is_some_and(|allowed| !allowed.iter().any(|a| a == t))
            {
                continue;
            }
            add(&mut tools, t);
        }
        matched.push("fallback:work".into());
        add_role(&mut roles, "files");
    }

    CapabilityRoute {
        tools,
        roles,
        skills: caps.skills,
        mcp,
        matched,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greeting_gets_no_tools() {
        let r = route("你好", Some("main"));
        assert!(r.tools.is_empty());
        assert!(r.roles.is_empty());
    }

    #[test]
    fn weather_only_gets_weather_tool() {
        let r = route("上海今天会下雨吗", Some("main"));
        // 计划板是常备的（有工具就给），这里只断言"没被塞进别的岗位工具"。
        assert_eq!(r.tools, vec!["weather.today", "update_plan"]);
        assert!(r.roles.is_empty());
    }

    #[test]
    fn desktop_readonly_does_not_get_act() {
        let r = route("看下当前桌面窗口，只读，不要点", Some("main"));
        assert!(r.tools.contains(&"desktop.windows".to_string()));
        assert!(r.tools.contains(&"desktop.observe".to_string()));
        assert!(!r.tools.contains(&"desktop.act".to_string()), "{:?}", r.tools);
    }

    #[test]
    fn desktop_action_gets_act() {
        let r = route("帮我点击桌面窗口里的确定按钮", Some("main"));
        assert!(r.tools.contains(&"desktop.act".to_string()), "{:?}", r.tools);
    }

    #[test]
    fn screenshot_gets_observe_but_not_act() {
        let r = route("帮我截屏看看当前屏幕", Some("main"));
        assert!(r.tools.contains(&"desktop.observe".to_string()), "{:?}", r.tools);
        assert!(!r.tools.contains(&"desktop.act".to_string()), "{:?}", r.tools);
    }

    #[test]
    fn web_search_not_shell() {
        let r = route("查一下历史上的今天有什么大事", Some("main"));
        assert_eq!(r.tools, vec!["web.search", "update_plan"]);
        assert!(r.roles.is_empty());
    }

    #[test]
    fn github_is_not_a_git_command() {
        // `github` 里包含 `git`：按整词匹配，网页查询不能被塞进 shell 工具。
        let r = route("帮我查一下本周的github热点项目", Some("main"));
        assert!(r.tools.contains(&"web.search".to_string()));
        assert!(
            !r.tools.contains(&"shell.exec".to_string()),
            "GitHub 热点是网页查询，不该发 shell：{:?}",
            r.tools
        );
    }

    #[test]
    fn real_git_command_still_gets_shell() {
        let r = route("用 git 看一下当前分支", Some("main"));
        assert!(r.tools.contains(&"shell.exec".to_string()), "{:?}", r.tools);
    }

    #[test]
    fn url_gets_browser_and_http() {
        let r = route("打开 https://example.com 看看内容", Some("main"));
        assert!(r.tools.contains(&"http.get".to_string()));
        assert!(r.tools.contains(&"http.download".to_string()));
        assert!(r.tools.contains(&"browser.open".to_string()));
        assert!(r.tools.contains(&"browser.act".to_string()));
        assert!(r.roles.contains(&"browser".to_string()));
    }

    #[test]
    fn file_write_gets_fs_tools() {
        let r = route("把这份报告保存成文件", Some("main"));
        assert!(r.tools.contains(&"fs.write".to_string()));
        assert!(r.tools.contains(&"fs.list".to_string()));
        assert!(r.roles.contains(&"files".to_string()));
    }

    #[test]
    fn named_read_does_not_grant_write_but_a_separate_output_can() {
        for input in ["读取 notes/tag.txt，只回复编号，不改任何文件。", "读取 notes/tag.txt"] {
            let r = route(input, Some(""));
            assert!(r.tools.iter().any(|t| t == "fs.read"));
            assert!(!r.tools.iter().any(|t| matches!(t.as_str(), "fs.write" | "fs.edit" | "shell.exec")));
        }
        let input = "读取 data/raw.csv，按行计算，生成 reports/new.csv。不改源文件。";
        let r = route(input, Some(""));
        assert!(r.tools.iter().any(|t| t == "fs.write"));
        assert!(!r.tools.iter().any(|t| t == "shell.exec"));
        assert_eq!(read_to_output(input), Some(("data/raw.csv", "reports/new.csv")));
        assert!(read_to_output("读取 a.csv，不要生成 b.csv").is_none());
    }

    #[test]
    fn bare_filename_write_is_not_chat() {
        // 不带“保存/文件”字样，只靠 hello.txt 这个文件名也必须认出是文件活。
        let r = route(
            "在 main 工作区写一个 hello.txt，内容就写 hello",
            Some("main"),
        );
        assert!(r.tools.contains(&"fs.write".to_string()));
        assert!(r.tools.contains(&"fs.list".to_string()));
        assert!(r.roles.contains(&"files".to_string()));
        assert!(!r.tools.is_empty());
    }

    #[test]
    fn snake_html_task_is_not_chat() {
        let r = route(
            "写一份可以直接双击打开的贪吃蛇 HTML，保存到 main/snake.html",
            Some("main"),
        );
        assert!(r.tools.contains(&"fs.write".to_string()));
        assert!(r.roles.contains(&"files".to_string()));
    }

    #[test]
    fn small_talk_still_gets_no_tools() {
        assert!(route("今天心情不错", Some("main")).tools.is_empty());
    }

    #[test]
    fn redeem_code_lookup_is_not_chat() {
        // 真机两轮都因为没命中关键词进了闲聊快路，主助理零工具回答
        // 「我没有联网能力」，设置里的 Tavily key 完全没机会用。
        for input in [
            "晚上好,帮我找一下最近绝区零游戏的奖励兑换码",
            "你知道游戏绝区零吗?新版本更新了,不知道有没有奖励兑换码",
        ] {
            let r = route(input, Some("main"));
            assert!(
                r.tools.contains(&"web.search".to_string()),
                "查兑换码必须给搜索工具：{input} → {:?}",
                r.tools
            );
        }
        // 寒暄本身仍然零工具，不能被"最近/新版本"的外围词带偏。
        assert!(route("晚上好", Some("main")).tools.is_empty());
    }

    #[test]
    fn shell_gets_runner() {
        let r = route("运行一下 cargo test", Some("main"));
        assert!(r.tools.contains(&"shell.exec".to_string()));
        assert!(r.roles.contains(&"runner".to_string()));
    }

    #[test]
    fn mcp_ask_gets_catalog_entry() {
        let r = route("看看现在有哪些 MCP 和连接器", Some("main"));
        assert!(r.tools.contains(&"mcp.list".to_string()));
    }
}
