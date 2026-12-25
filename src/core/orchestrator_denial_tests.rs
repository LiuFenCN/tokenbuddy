use super::*;
use crate::domain::entity::TaskResult;

struct DenyFirst { as_error: bool }

impl AgentRuntime for DenyFirst {
    fn id(&self) -> &str { "writer" }

    fn run<'a>(&'a self, req: RunRequest<'a>) -> BoxFuture<'a, Result<TaskResult, RuntimeError>> {
        Box::pin(async move {
            let mut result = TaskResult::new("测试结果");
            match req.task.title.as_str() {
                "root" if self.as_error => return Err(RuntimeError::Denied("审批未通过".into())),
                "root" => result.denied = true,
                "independent" => (),
                other => panic!("不应派发阻塞任务：{other}"),
            }
            result.cost_usd = Some(0.25);
            Ok(result)
        })
    }
}

#[tokio::test]
async fn denial_blocks_descendants_but_not_independent_work() {
    check_denied_graph(false).await;
}

#[tokio::test]
async fn runtime_denial_error_is_not_a_failure_or_retry() {
    check_denied_graph(true).await;
}

async fn check_denied_graph(as_error: bool) {
    let task = |key: &str, deps: &[&str]| TaskDraft {
        key: key.into(),
        title: key.into(),
        goal: key.into(),
        assignee: AgentId::from_raw("writer"),
        acceptance: vec![AcceptanceCriterion::soft("s1", "结论清楚", 1.0)],
        deps: deps.iter().map(|s| s.to_string()).collect(),
    };
    let plan = PlanStep::Tasks(PlanDraft {
        rationale: "验证拒绝后的调度".into(),
        remember: vec![],
        // 故意逆序；同一执行器每波只派一项，独立任务必须在拒绝后仍获派。
        tasks: vec![task("leaf", &["child", "independent"]), task("child", &["root"]),
                    task("root", &[]), task("independent", &[])],
    });
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let orch = Orchestrator::new(bus.clone(), Arc::new(ScriptedPlanner::new(vec![plan])), Arc::new(AlwaysPass))
        .with_runtime(AgentId::from_raw("writer"), Arc::new(DenyFirst { as_error }));
    let report = orch.run("执行计划").await.unwrap();
    let events = bus.events_of(&report.run_id).unwrap();
    let board = crate::domain::replay(&events);
    let ks = kinds(&events);
    for (kind, n) in [("task.denied", 1), ("task.blocked", 2), ("task.dispatched", 2),
                      ("task.completed", 1), ("task.rejected", 0)] {
        assert_eq!(ks.iter().filter(|&&k| k == kind).count(), n, "{kind}");
    }
    assert_eq!(report.cost_usd, if as_error { 0.25 } else { 0.5 });
    assert!(!ks.contains(&"task.failed"));
    assert_eq!(report.rejections, 0);
    assert!(!report.all_done());
    assert!(!board.all_tasks_done());
    assert_eq!(report.tasks.len(), 4);
    for (title, state, attempts) in [("root", TaskState::Denied, 1), ("child", TaskState::Blocked, 0),
                                     ("leaf", TaskState::Blocked, 0), ("independent", TaskState::Done, 1)] {
        let t = report.tasks.iter().find(|t| t.title == title).unwrap();
        assert_eq!((t.state, t.attempts), (state, attempts));
        let view = &board.tasks[&t.id];
        assert_eq!((view.state, view.attempts), (state, attempts));
        assert!(view.state.is_terminal());
    }
}
