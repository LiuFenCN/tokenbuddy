//! `update_plan`：Agent 自己登记/更新步骤清单。
//!
//! 为什么单独一个工具而不是塞进 fs.*：它是**声明**，不是写文件。让它走
//! `fs.write` 会把"我打算做几步"变成磁盘副作用，还要为每次勾选弹审批。
//!
//! 权限：`Read`。它不碰文件、不碰网络，只能改自己那份清单（见 `core::plan`），
//! 最坏情况是界面上的清单被写得难看一点。真写坏了用户删掉即可。

use futures::future::BoxFuture;
use serde_json::{json, Value};

use crate::core::plan::{normalize, IN_PROGRESS, MAX_STEPS};
use crate::domain::entity::RiskLevel;
use crate::tools::{Tool, ToolContext, ToolOutcome};

pub struct UpdatePlanTool;

impl Tool for UpdatePlanTool {
    fn name(&self) -> &str {
        "update_plan"
    }

    fn description(&self) -> &str {
        "登记这一轮要做哪几步、现在做到哪。整份替换（一次给全），状态用 pending/in_progress/done/failed/skipped。\
         长活（三步以上、要跑一阵）开工时调一次，之后每完成一步再调一次；\
         一句话就能答的活不要用它，也别拿它代替真正的执行。"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "steps": {
                    "type": "array",
                    "maxItems": MAX_STEPS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "step": {"type": "string", "description": "这一步做什么，一句话"},
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "done", "failed", "skipped"]
                            }
                        },
                        "required": ["step", "status"]
                    }
                }
            },
            "required": ["steps"]
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Read
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {        Box::pin(async move {
            let Some(items) = args.get("steps").and_then(|v| v.as_array()) else {
                return ToolOutcome::err("缺少 steps 数组。给出 1–8 步，每步 {step, status}。");
            };
            let raw: Vec<(String, String)> = items
                .iter()
                .map(|it| {
                    (
                        it.get("step").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        it.get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    )
                })
                .collect();
            let steps = match normalize(&raw) {
                Ok(s) => s,
                Err(e) => return ToolOutcome::err(e),
            };
            let Some(board) = &cx.plan else {
                return ToolOutcome::err(
                    "这一轮没有计划板（一次性任务或子岗位），计划登记不了。\
                     直接干活，在交付里说明进度即可。",
                );
            };
            match board.replace_agent_steps(cx.session.as_deref(), &steps) {
                Ok(n) => {
                    let live = steps.iter().filter(|s| s.status == IN_PROGRESS).count();
                    ToolOutcome::ok(format!(
                        "计划已登记：{n} 步{}。用户能在待办里看到这份清单；后续每完成一步就再调一次，整份替换。",
                        if live == 1 { "（1 步执行中）" } else { "" }
                    ))
                }
                Err(e) => ToolOutcome::err(format!("计划没登记上：{e}")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::cancel::CancelToken;
    use crate::core::plan::{AgentStep, PlanBoard, PlanSlot};
    use crate::domain::entity::{AgentId, TaskId};
    use crate::domain::ids::RunId;
    use crate::runtime::{AutoApproveBroker, Emitter};
    use crate::store::MemStore;
    use crate::tools::Workspace;
    use std::sync::Arc;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recorder {
        last: Mutex<Option<(Option<String>, Vec<AgentStep>)>>,
    }

    impl PlanBoard for Recorder {
        fn replace_agent_steps(
            &self,
            session: Option<&str>,
            steps: &[AgentStep],
        ) -> Result<usize, String> {
            *self.last.lock().unwrap() =
                Some((session.map(str::to_string), steps.to_vec()));
            Ok(steps.len())
        }
    }

    fn cx(plan: PlanSlot, session: Option<&str>) -> ToolContext {
        ToolContext {
            ws: Arc::new(Workspace::open(std::env::temp_dir().join("harness-plan")).unwrap()),
            emit: Emitter::new(
                Arc::new(crate::bus::EventBus::new(Box::new(MemStore::new()))),
                RunId::from_raw("run_plan"),
                AgentId::from_raw("main"),
                TaskId::from_raw("t_plan"),
                Arc::new(AutoApproveBroker),
            ),
            project: None,
            task_goal: None,
            cancel: CancelToken::never(),
            session: session.map(str::to_string),
            plan,
            dept: String::new(),
            agent: String::new(),
        }
    }

    #[test]
    fn description_states_full_replace() {
        assert!(UpdatePlanTool.description().contains("整份替换"));
        let p = UpdatePlanTool.parameters();
        assert_eq!(p["properties"]["steps"]["maxItems"], MAX_STEPS);
    }

    #[tokio::test]
    async fn steps_land_on_the_board_with_aliases_resolved() {
        let board = Arc::new(Recorder::default());
        let out = UpdatePlanTool
            .call(
                json!({"steps":[{"step":"读源码","status":"doing"},{"step":"写结论","status":"todo"}]}),
                &cx(Some(board.clone()), Some("ses_x")),
            )
            .await;
        assert!(out.ok, "{}", out.content);
        let (session, steps) = board.last.lock().unwrap().clone().unwrap();
        assert_eq!(session.as_deref(), Some("ses_x"));
        assert_eq!(steps[0].status, IN_PROGRESS);
        assert_eq!(steps[1].status, "pending");
        assert!(out.content.contains("2 步"), "{}", out.content);
    }

    #[tokio::test]
    async fn without_a_board_it_says_so_instead_of_pretending() {
        let out = UpdatePlanTool
            .call(json!({"steps":[{"step":"a","status":"pending"}]}), &cx(None, None))
            .await;
        assert!(!out.ok);
        assert!(out.content.contains("没有计划板"), "{}", out.content);
    }

    #[tokio::test]
    async fn bad_status_is_rejected_with_the_allowed_list() {
        let board = Arc::new(Recorder::default());
        let out = UpdatePlanTool
            .call(
                json!({"steps":[{"step":"a","status":"可能吧"}]}),
                &cx(Some(board), None),
            )
            .await;
        assert!(!out.ok);
        assert!(out.content.contains("skipped"), "{}", out.content);
    }
}


