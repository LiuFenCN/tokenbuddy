//! 工作项（工单）：跨轮次"这件事还没完"。
//!
//! 和 `tasks` 不是一回事：tasks 是**一轮里**拆出来的执行单元，跑完就结束；
//! work_items 是留给人的承诺 —— "下周把安装包做完"这种跨轮次的事必须落在这里，
//! 否则下一轮谁都不记得还有这件事，工作台也无法回答"卡在哪"。

use futures::future::BoxFuture;
use serde_json::{json, Value};

use crate::domain::entity::RiskLevel;
use crate::store::WorkItemRow;
use crate::tools::{Tool, ToolContext, ToolOutcome};

fn now_ms() -> i64 {
    crate::bus::now_ms()
}

fn fmt_time(ms: i64) -> String {
    chrono::DateTime::<chrono::Local>::from(
        std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms.max(0) as u64),
    )
    .format("%Y-%m-%d")
    .to_string()
}

/// 一个工作项的人读形态：状态 · 进度 · 负责人 · 到期 · 上次动静。
fn line_of(w: &WorkItemRow) -> String {
    let state = match w.state.as_str() {
        "doing" => "在做",
        "done" => "已完成",
        "dropped" => "已放弃",
        "suggested" => "待接受",
        "blocked" => "阻塞",
        "waiting_human" => "等人",
        "archived" => "已归档",
        _ => "待办",
    };
    let owner = if w.owner_agent.trim().is_empty() {
        String::new()
    } else {
        format!("· {}", w.owner_agent)
    };
    let due = w
        .due_at
        .map(|d| format!("（到期 {}）", fmt_time(d)))
        .unwrap_or_default();
    format!(
        "{}｜{} {}%{}{}｜最近 {}",
        w.title,
        state,
        w.progress,
        owner,
        due,
        fmt_time(w.updated_at)
    )
}

/// 这件工作项当前执行器能不能看见。
///
/// 空部门 = 公司级，谁都看得见；有部门 = 该部门的人与主助理看得见。
/// **主助理例外**：它要回答"整个公司还剩什么没做完"，不能被部门墙挡住。
fn visible_to(w: &WorkItemRow, me: &str, my_dept: &str) -> bool {
    if me == "main" || me == "planner" {
        return true;
    }
    let dept = w.dept.trim();
    dept.is_empty() || dept == my_dept.trim()
}

/// 到期日只收 `YYYY-MM-DD`：模型很容易写成"下周"这种没发算进度的说法。
fn parse_due(s: &str) -> Option<i64> {
    chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|dt| dt.timestamp_millis())
}

pub struct WorkAddTool;

impl Tool for WorkAddTool {
    fn name(&self) -> &str {
        "work.add"
    }

    fn description(&self) -> &str {
        "登记一件跨轮次的工作项（工单），比如「这周把 X 做完」「等 Y 到货再装」。\
         只登记用户明确说要做的、不会在这一轮就结束的事；一次只登记一件。\
         已有的工作项要改状态用 work.done / work.update，不要重复登记同名工作项。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": {"type": "string", "description": "一句话说清要做什么，能当作验收标准"},
                "project": {"type": "string", "description": "归到哪个项目/工作区；不填跟随当前项目"},
                "owner": {"type": "string", "description": "负责人（Agent id 或人名）；不填就是主助理"},
                "due": {"type": "string", "description": "到期日，只收 YYYY-MM-DD；不填表示不限期"},
                "state": {"type": "string", "enum": ["todo", "doing", "blocked", "waiting_human", "suggested", "review"], "description": "初始状态；不确定是否该接手时用 suggested，等人接受后再执行"},
                "description": {"type": "string", "description": "背景、验收标准或卡住的原因"},
                "openAsk": {"type": "string", "description": "需要人回答/审批的具体问题；状态为 waiting_human 时填写"}
            },
            "required": ["title"]
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::LocalWrite
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let title = args
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if title.is_empty() {
                return ToolOutcome::err("work.add 需要 title：一句话说清要做什么");
            }
            let project = args
                .get("project")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| cx.project.clone())
                .unwrap_or_default();
            let due_raw = args.get("due").and_then(|v| v.as_str()).unwrap_or("");
            let due_at = if due_raw.is_empty() {
                None
            } else {
                match parse_due(due_raw) {
                    Some(d) => Some(d),
                    None => {
                        return ToolOutcome::err(format!(
                            "到期日只收 YYYY-MM-DD（比如 2026-12-20），收到的是「{due_raw}」"
                        ))
                    }
                }
            };
            let me = cx.emit.agent().as_str().to_string();
            let row = WorkItemRow {
                id: String::new(),
                project,
                title,
                state: args
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("todo")
                    .to_string(),
                owner_agent: args
                    .get("owner")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                // 归属部门由装配填，模型不填：它填错就等于把别的部门的事挂到自己部门头上。
                // 主助理登记的一律算公司级（空），否则"接着上次"那件事它自己反而看不见。
                dept: if me == "main" || me == "planner" {
                    String::new()
                } else {
                    cx.dept.trim().to_string()
                },
                progress: 0,
                due_at,
                deps: "[]".into(),
                created_from_run: Some(cx.emit.run_id().as_str().to_string()),
                // 登记人落 agent id，账号表再翻成人名 —— 这是审计链的第一环。
            opened_by: me,
                closed_by: String::new(),
                updated_at: now_ms(),
                description: args
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                source: "agent".to_string(),
                open_ask: args
                    .get("openAsk")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
                ..Default::default()
            };
            match cx.emit.with_store(|s| s.upsert_work_item(&row)) {
                Ok(w) => ToolOutcome::ok(format!(
                    "已登记工作项：{}（{}）。工作台「工单」页能看到它，做完用 work.done 提交验收。",
                    line_of(&w),
                    if w.project.is_empty() { "未归项目" } else { &w.project }
                )),
                Err(e) => ToolOutcome::err(format!("工作项没落库：{e}")),
            }
        })
    }
}

pub struct WorkDoneTool;

impl Tool for WorkDoneTool {
    fn name(&self) -> &str {
        "work.done"
    }

    fn description(&self) -> &str {
        "把一件工作项提交验收（进入待验收，等人工通过后才算完成）。id 或标题（可只给一部分）二选一；\
         标题匹配到多条时如实列出来让人挑，不要随便挑一条提交。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "工作项 id（work.list 能查到）"},
                "title": {"type": "string", "description": "标题或其中一段，用于匹配唯一一条"}
            }
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::LocalWrite
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
            let title = args.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
            if id.is_empty() && title.is_empty() {
                return ToolOutcome::err("work.done 需要 id 或 title，二选一");
            }
            let now = now_ms();
            let run_id = cx.emit.run_id().as_str().to_string();
            let done = cx.emit.with_store(|s| {
                if !id.is_empty() {
                    // 按 id 也要过归属：别的部门的工单不能替人收工
                    let all = s.work_items(None, None, 200)?;
                    return match all.into_iter().find(|w| w.id == id) {
                        None => Ok(None),
                        Some(w) if !visible_to(&w, cx.emit.agent().as_str(), &cx.dept) => Err(
                            crate::store::StoreError::Unsupported("这件工作项属于别的部门"),
                        ),
                        Some(_) => s.decide_work_item_from(id, "review", cx.agent.as_str(), "", &run_id),
                    };
                }
                let rows = s.work_items(None, Some("todo"), 200)?;
                let rows_doing = s.work_items(None, Some("doing"), 200)?;
                let hits: Vec<WorkItemRow> = rows
                    .into_iter()
                    .chain(rows_doing)
                    .filter(|w| w.title.contains(title) && visible_to(w, cx.emit.agent().as_str(), &cx.dept))
                    .collect();
                match hits.len() {
                    0 => Ok(None),
                    1 => {
                        let hit = hits[0].id.clone();
                        s.decide_work_item_from(&hit, "review", cx.agent.as_str(), "", &run_id)
                    }
                    _ => Err(crate::store::StoreError::Unsupported("多条命中")),
                }
            });
            let _ = now;
            match done {
                Ok(Some(w)) => ToolOutcome::ok(format!("已提交验收（等人通过）：{}", line_of(&w))),
                Ok(None) => ToolOutcome::ok("没找到可提交验收的工作项 —— 可能已提交或已完成，或者标题不对。"),
                Err(e) => ToolOutcome::err(format!(
                    "提交验收没落库：{e}。标题匹配到多条时，请先用 work.list 看 id，再用 id 提交。"
                )),
            }
        })
    }
}

pub struct WorkListTool;

impl Tool for WorkListTool {
    fn name(&self) -> &str {
        "work.list"
    }

    fn description(&self) -> &str {
        "列出工作项：还剩哪些、谁在做、到期没到期、多久没动。\
         用户问「还有什么事没做」「那个 X 卡在哪」时先查这里，别凭记忆回答。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "project": {"type": "string", "description": "只看某个项目/工作区；不填看全部"},
                "state": {"type": "string", "enum": ["todo", "doing", "review", "done", "dropped", "suggested", "blocked", "waiting_human", "archived"], "description": "只看某个状态"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50}
            }
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let project = args.get("project").and_then(|v| v.as_str());
            let state = args.get("state").and_then(|v| v.as_str());
            let limit = args
                .get("limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(30) as usize;
            let requested = state.map(str::trim).filter(|s| !s.is_empty());
            let rows = match requested {
                Some(state) => cx.emit.with_store(|s| s.work_items(project, Some(state), limit)),
                None => {
                    let mut accumulated = Vec::new();
                    for state in ["todo", "doing", "blocked", "waiting_human", "suggested"] {
                        if let Ok(mut part) = cx.emit.with_store(|s| s.work_items(project, Some(state), limit)) {
                            accumulated.append(&mut part);
                        }
                    }
                    accumulated.truncate(limit);
                    Ok(accumulated)
                }
            };
            match rows {
                Ok(rows) if rows.is_empty() => {
                    ToolOutcome::ok("没有符合条件的工作项。不要编一条出来。")
                }
                Ok(rows) => {
                    // 部门归属：空部门是公司级，谁都看得见；有部门的只给本部门和主助理看。
                    let rows: Vec<_> = rows.into_iter().filter(|w| visible_to(w, cx.emit.agent().as_str(), &cx.dept)).collect();
                    if rows.is_empty() {
                        return ToolOutcome::ok(
                            "没有符合条件的工作项（别的部门的事不在这份清单里）。不要编一条出来。",
                        );
                    }
                    let lines = rows
                        .iter()
                        .map(|w| format!("- {}（id {}）", line_of(w), w.id))
                        .collect::<Vec<_>>()
                        .join("\n");
                    ToolOutcome::ok(format!("工作项 {} 条：\n{}", rows.len(), lines))
                }
                Err(e) => ToolOutcome::err(format!("读不到工作项：{e}")),
            }
        })
    }
}


#[cfg(test)]
mod dept_visibility_tests {
    use super::*;

    fn item(dept: &str) -> WorkItemRow {
        WorkItemRow {
            title: "一件事".into(),
            dept: dept.into(),
            ..Default::default()
        }
    }

    #[test]
    fn department_walls_hide_other_peoples_work_but_never_the_main_agent() {
        // 公司级：谁都看得见
        assert!(visible_to(&item(""), "files", "文书"));
        // 本部门：看得见
        assert!(visible_to(&item("文书"), "files", "文书"));
        // 别的部门：看不见
        assert!(!visible_to(&item("工程"), "files", "文书"));
        // 主助理：部门墙对它无效
        assert!(visible_to(&item("工程"), "main", "中枢"));
    }
}


