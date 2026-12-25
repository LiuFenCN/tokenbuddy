//! 主体台账的两个入口：`record.update`（记一笔）与 `entity.query`（查账）。
//!
//! 设计的硬约束（来自用户场景，不是可选优化）：
//! - 事件只追加：一次变更 = 一条 `entity_events`，撤销写反向事件，不删行。
//! - 实体行只是物化视图：它由事件流重放而来，删了也能重建。
//! - 每一笔都带来源：`source=run` + 本轮 run_id，回答"这条是谁什么时候说的"。
//!
//! 这里不做"回合后自动抽取"：那条路会写脏数据，必须先去待确认队列。
//! 本工具只承接明确说出口的那一句"记一下"。

use futures::future::BoxFuture;
use serde_json::{json, Value};

use crate::core::ledger::apply_change;
use crate::domain::entity::RiskLevel;
use crate::tools::{Tool, ToolContext, ToolOutcome};

/// 这条台账主体当前执行器能不能查。
///
/// 规则与工单一致：空部门 = 公司级；有部门 = 该部门与主助理可见。
fn entity_visible(e: &crate::store::EntityRow, me: &str, my_dept: &str) -> bool {
    if me == "main" || me == "planner" {
        return true;
    }
    let dept = e.dept.trim();
    dept.is_empty() || dept == my_dept.trim()
}

fn now_ms() -> i64 {
    crate::bus::now_ms()
}

fn fmt_time(ms: i64) -> String {
    chrono::DateTime::<chrono::Local>::from(
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms.max(0) as u64),
    )
    .format("%Y-%m-%d %H:%M")
    .to_string()
}

fn attr_summary(attrs: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(attrs) else {
        return String::new();
    };
    let Some(obj) = v.as_object() else {
        return String::new();
    };
    obj.iter()
        .map(|(k, v)| match v {
            Value::String(s) => format!("{k}={s}"),
            other => format!("{k}={other}"),
        })
        .collect::<Vec<_>>()
        .join("；")
}

pub struct RecordUpdateTool;

impl Tool for RecordUpdateTool {
    fn name(&self) -> &str {
        "record.update"
    }

    fn description(&self) -> &str {
        "把用户明确说出的关于「资产 / 爱好 / 项目 / 人 / 账号」的事实记进主体台账。\
         用户说「记一下」「记住这个」「这台机器是…」时调用。一次只记一个主体、一句变更；\
         同名主体会合并（attrs 按键覆盖）。工具只承接明说的事实，不要替用户推断没说的内容。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "主体名，如「这台主机」「相机」「《星火》」"},
                "kind": {
                    "type": "string",
                    "enum": ["资产", "爱好", "项目", "人", "账号", "设备", "其他"],
                    "description": "主体类别"
                },
                "body": {"type": "string", "description": "这次变更或备注，一句话。用户怎么说就怎么记，不要润色成结论"},
                "attrs": {
                    "type": "object",
                    "description": "可选的键值补丁，如 {\"购入价\":\"1.2万\",\"购入时间\":\"2026-03\"}；同名键覆盖旧值，值写 null 表示删除该键"
                },
                "status": {"type": "string", "description": "可选状态，如 在用 / 闲置 / 已完成"}
            },
            "required": ["name", "kind", "body"]
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::LocalWrite
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let kind = args
                .get("kind")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("其他")
                .to_string();
            let body = args
                .get("body")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if name.is_empty() || body.is_empty() {
                return ToolOutcome::err("record.update 需要 name（主体名）与 body（这次记什么）");
            }
            let now = now_ms();
            let patch = args
                .get("attrs")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            let status = args
                .get("status")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            let saved = cx.emit.with_store(|s| {
                apply_change(
                    s,
                    &kind,
                    &name,
                    &body,
                    &patch,
                    status.as_deref(),
                    "run",
                    cx.emit.agent().as_str(),
                    // 归属部门由装配填；主助理记的一律算公司级
                    if cx.emit.agent().as_str() == "main" {
                        ""
                    } else {
                        cx.dept.as_str()
                    },
                    Some(cx.emit.run_id().as_str()),
                    now,
                )
            });

            match saved {
                Ok(row) => {
                    let attrs = attr_summary(&row.attrs);
                    ToolOutcome::ok(format!(
                        "已记账：{}（{}）· {}。当前属性{}{}。改口就说新的值，我会再记一笔，旧记录不删。",
                        row.name,
                        row.kind,
                        body,
                        if attrs.is_empty() { "：无" } else { "：" },
                        attrs
                    ))
                }
                Err(e) => ToolOutcome::err(format!("记账没落库：{e}")),
            }
        })
    }
}

pub struct EntityQueryTool;

impl Tool for EntityQueryTool {
    fn name(&self) -> &str {
        "entity.query"
    }

    fn description(&self) -> &str {
        "查主体台账：用户的资产、爱好、项目、账号、人。回答「我有多少资产」「XX 项目到哪了」\
         必须先查这里，不要凭记忆答。返回当前状态 + 最近一次更新（谁、什么时候、原话）。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "主体名或片段，不填 = 全量"},
                "kind": {
                    "type": "string",
                    "enum": ["资产", "爱好", "项目", "人", "账号", "设备", "其他"],
                    "description": "可选的类别过滤"
                },
                "limit": {"type": "integer", "description": "最多返回几条，默认 10，上限 50"}
            }
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let kind = args
                .get("kind")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let query = args
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(10)
                .clamp(1, 50) as usize;

            let got = cx.emit.with_store(|s| {
                let rows = s.entities(kind.as_deref(), query.as_deref(), limit)?;
                let mut out = Vec::new();
                for e in rows {
                    // 部门墙：空部门 = 公司级，谁都查得到；有部门只给本部门和主助理。
                    if !entity_visible(&e, cx.emit.agent().as_str(), &cx.dept) {
                        continue;
                    }
                    let ev = s.entity_events(&e.id, 1)?.into_iter().next();
                    out.push((e, ev));
                }
                Ok(out)
            });

            match got {
                Ok(rows) if rows.is_empty() => ToolOutcome::ok(
                    "台账里没有匹配的主体。不要编；如实说没有，并问用户要不要现在记一笔。",
                ),
                Ok(rows) => {
                    let mut lines = Vec::new();
                    for (e, ev) in rows {
                        let attrs = attr_summary(&e.attrs);
                        let last = ev
                            .map(|v| format!("{}（{}）：{}", fmt_time(v.at), v.source, v.body))
                            .unwrap_or_else(|| "（还没有变更记录）".into());
                        lines.push(format!(
                            "- {} · {}｜{}{}｜最近：{}",
                            e.name,
                            e.kind,
                            e.status,
                            if attrs.is_empty() {
                                String::new()
                            } else {
                                format!(" · {attrs}")
                            },
                            last
                        ));
                    }
                    ToolOutcome::ok(format!(
                        "台账（当前状态由事件流回放得到）：\n{}\n\n回答时带上「最近一次更新」的时间和原话。",
                        lines.join("\n")
                    ))
                }
                Err(e) => ToolOutcome::err(format!("台账查不了：{e}")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_id_is_readable() {
        assert_eq!(crate::core::ledger::entity_id("资产", "相机"), "资产:相机");
    }
}

#[cfg(test)]
mod ledger_dept_tests {
    use super::*;

    fn e(dept: &str) -> crate::store::EntityRow {
        crate::store::EntityRow {
            dept: dept.into(),
            ..Default::default()
        }
    }

    #[test]
    fn ledger_rows_follow_the_same_department_walls_as_work_items() {
        assert!(entity_visible(&e(""), "files", "文书"));
        assert!(entity_visible(&e("文书"), "files", "文书"));
        assert!(!entity_visible(&e("工程"), "files", "文书"));
        assert!(entity_visible(&e("工程"), "main", "中枢"));
    }
}

