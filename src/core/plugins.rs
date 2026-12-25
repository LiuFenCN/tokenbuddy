//! 插件 = 本地扩展包清单。
//!
//! 按上一轮拍板的边界：连接器（GitHub/飞书/邮箱这类）走 MCP，不再做第二套
//! 长得一样的“插件连接器”。这里只负责**扩展包**：一份可启停的清单，声明它
//! 会用到工具目录里的哪些工具、哪些技能。工具本身仍由进程内的 ToolRegistry
//! 提供，插件不凭空执行任意代码 —— 先保证“启停是真的、声明是真的”，
//! 再谈第三方脚本加载。

use serde::{Deserialize, Serialize};
use std::path::Path;

pub const PLUGIN_PATH: &str = "data/plugins.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginRow {
    pub id: String,
    pub name: String,
    #[serde(default = "one")]
    pub version: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub skills: Vec<String>,
}

fn one() -> String {
    "1.0".into()
}

fn enabled_default() -> bool {
    true
}

pub fn load() -> Vec<PluginRow> {
    std::fs::read_to_string(PLUGIN_PATH)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<PluginRow>>(&s).ok())
        .unwrap_or_default()
}

pub fn save(rows: &[PluginRow]) -> Result<(), String> {
    if let Some(dir) = Path::new(PLUGIN_PATH).parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败：{e}"))?;
    }
    let txt = serde_json::to_string_pretty(rows).map_err(|e| format!("{e}"))?;
    std::fs::write(PLUGIN_PATH, txt).map_err(|e| format!("写插件清单失败：{e}"))
}
