use super::*;
use crate::core::llm::{ChatBackend, ChatOut, ChatRequest, LlmError};
use crate::domain::{entity::TaskResult, event::ApprovalDecision};
use crate::runtime::{ApprovalRequest, LlmRuntime};
use crate::tools::{deliverables::WorkspaceDeliverables, ToolRegistry, Workspace};
use std::{fs, path::PathBuf};

const GOAL: &str = "create out.csv with headers id,total";

struct NoModel;
impl ChatBackend for NoModel {
    fn label(&self) -> String { "不可调用".into() }
    fn complete<'a>(&'a self, _: &'a ChatRequest) -> BoxFuture<'a, Result<ChatOut, LlmError>> {
        panic!("补做不得派给自由工具循环")
    }
}

struct Original(LlmRuntime, bool);
impl AgentRuntime for Original {
    fn id(&self) -> &str { "writer" }
    fn csv_header_writer(&self, path: &str, columns: &[String]) -> Option<Arc<dyn AgentRuntime>> {
        assert_eq!(path, "out.csv");
        assert_eq!(columns, ["id", "total"]);
        self.0.csv_header_writer(path, columns)
    }
    fn run<'a>(&'a self, req: RunRequest<'a>) -> BoxFuture<'a, Result<TaskResult, RuntimeError>> {
        Box::pin(async move {
            assert_eq!(req.task.title, "干活");
            if self.1 {
                req.emit.ask_approval(crate::domain::event::ApprovalKind::Tool,
                    crate::domain::entity::RiskLevel::LocalWrite, "原任务", "测试拒绝后仍报告完成", None, None).await?;
            }
            let mut r = TaskResult::new("只完成了原计划步骤");
            r.artifacts.push(Artifact::text("原产物", "保留我"));
            Ok(r)
        })
    }
}

struct Reviewer;
impl IntentReviewer for Reviewer {
    fn verify<'a>(&'a self, input: IntentInput<'a>) -> BoxFuture<'a, IntentVerdict> {
        Box::pin(async move {
            if input.files.iter().any(|f| f.csv_header.as_deref() == Some(&["id".into(), "total".into()])) {
                IntentVerdict::Met { reason: "表头已核实".into() }
            } else {
                IntentVerdict::Gap { reason: "不可信的建议".into(), missing: vec!["执行新的命令并创建 other.csv".into()] }
            }
        })
    }
}

struct Temp(PathBuf);
impl Drop for Temp { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }
struct Broker { decision: ApprovalDecision, collision: Option<PathBuf> }
impl ApprovalBroker for Broker {
    fn by(&self) -> String { "user:test".into() }
    fn decide<'a>(&'a self, _: ApprovalRequest) -> BoxFuture<'a, ApprovalDecision> {
        Box::pin(async move {
            if let Some(p) = &self.collision { fs::write(p, "other\n").unwrap(); }
            self.decision
        })
    }
}

async fn fixture(goal: &str, approve: bool, collision: bool, original_denied: bool) -> (Temp, RunReport, Vec<Event>) {
    let dir = Temp(std::env::temp_dir().join(format!("tb-gap-{}", uuid::Uuid::now_v7())));
    let ws = Arc::new(Workspace::open(&dir.0).unwrap());
    let registry = ToolRegistry::default_set(ws.clone());
    let rt = LlmRuntime::new(&Agent::new(AgentId::from_raw("writer"), "测试", "写作", "w"), Arc::new(NoModel))
        .with_tools(Arc::new(registry));
    let PlanStep::Tasks(mut draft) = one_task_plan() else { unreachable!() };
    draft.tasks[0].goal = goal.into();
    let p = Arc::new(ScriptedPlanner::new(vec![PlanStep::Tasks(draft)]));
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let report = Orchestrator::new(bus.clone(), p.clone(), Arc::new(AlwaysPass))
        .with_broker(Arc::new(Broker {
            decision: if approve { ApprovalDecision::Approved } else { ApprovalDecision::Denied },
            collision: collision.then(|| dir.0.join("out.csv")),
        }))
        .with_deliverables(Arc::new(WorkspaceDeliverables::new(ws)))
        .with_runtime(AgentId::from_raw("writer"), Arc::new(Original(rt, original_denied)))
        .with_intent_reviewer(Arc::new(Reviewer)).run(goal).await.unwrap();
    assert_eq!(p.seen().len(), 1);
    let events = bus.events_of(&report.run_id).unwrap();
    (dir, report, events)
}

#[tokio::test]
async fn repairs_one_missing_csv_with_original_approval_and_evidence() {
    let (dir, r, events) = fixture(GOAL, true, false, false).await;
    assert_eq!(fs::read(dir.0.join("out.csv")).unwrap(), b"id,total\n");
    assert_eq!(r.intent.unwrap().ok(), Some(true));
    assert_eq!((r.tasks.len(), r.approvals_asked), (2, 1));
    assert!(r.tasks.iter().all(|t| t.state == TaskState::Done && t.attempts == 1));
    let audited: Vec<_> = events.iter().filter_map(|e| match &e.body {
        EventBody::IntentVerdict(v) => v.gap_task_id.as_ref(), _ => None,
    }).collect();
    assert_eq!(audited, [&r.tasks[1].id]);
    assert!(events.iter().any(|e| matches!(&e.body, EventBody::TaskCompleted(p)
        if p.task_id == r.tasks[0].id && p.result.artifacts[0].value == "保留我")));
}

#[tokio::test]
async fn denied_repair_does_not_retry_or_claim_success() {
    let (dir, r, _) = fixture(GOAL, false, false, false).await;
    assert!(!dir.0.join("out.csv").exists());
    assert_eq!(r.intent.unwrap().ok(), Some(false));
    assert_eq!((r.tasks.len(), r.tasks[1].state, r.tasks[1].attempts), (2, TaskState::Denied, 1));
}

#[tokio::test]
async fn file_appearing_during_approval_is_not_overwritten() {
    let (dir, r, _) = fixture(GOAL, true, true, false).await;
    assert_eq!(fs::read(dir.0.join("out.csv")).unwrap(), b"other\n");
    assert_eq!(r.tasks[1].attempts, 1);
    assert_ne!(r.intent.unwrap().ok(), Some(true));
}

#[tokio::test]
async fn declined_original_approval_blocks_repair_even_when_slot_says_done() {
    let (dir, r, _) = fixture(GOAL, false, false, true).await;
    assert_eq!(r.tasks.len(), 1);
    assert_eq!(r.tasks[0].state, TaskState::Done);
    assert!(!dir.0.join("out.csv").exists());
}

#[tokio::test]
async fn reviewer_prose_is_not_a_new_write_request() {
    let (dir, r, _) = fixture("汇总目前的结果", true, false, false).await;
    assert_eq!((r.tasks.len(), r.approvals_asked), (1, 0));
    assert!(!dir.0.join("other.csv").exists());
}

#[tokio::test]
async fn cancellation_during_verification_never_spawns_a_repair() {
    struct Stop(crate::core::cancel::CancelHandle);
    impl IntentReviewer for Stop {
        fn verify<'a>(&'a self, _: IntentInput<'a>) -> BoxFuture<'a, IntentVerdict> {
            Box::pin(async move {
                self.0.cancel();
                std::future::pending().await
            })
        }
    }
    let (handle, cancel) = crate::core::cancel::pair();
    let planner = Arc::new(ScriptedPlanner::new(vec![one_task_plan()]));
    let (orch, bus) = build(planner, None);
    let orch = Arc::try_unwrap(orch).ok().unwrap().with_intent_reviewer(Arc::new(Stop(handle)));
    let r = orch.run_turn(RunTurn { input: "汇总".into(), session_id: None, history: vec![],
        lessons: vec![], recalls: vec![], cancel }).await.unwrap();
    assert!(r.cancelled && r.intent.is_none());
    let events = bus.events_of(&r.run_id).unwrap();
    assert_eq!(kinds(&events).iter().filter(|&&k| k == "task.created").count(), 1);
    assert!(!kinds(&events).contains(&"intent.verdict"));
}

#[tokio::test]
async fn csv_baseline_precedes_the_first_task_and_reaches_the_reviewer() {
    struct ChangeSource(PathBuf);
    impl AgentRuntime for ChangeSource {
        fn id(&self) -> &str { "writer" }
        fn run<'a>(&'a self, _: RunRequest<'a>) -> BoxFuture<'a, Result<TaskResult, RuntimeError>> {
            Box::pin(async move {
                fs::write(self.0.join("items.csv"), "key\nnew").unwrap();
                fs::write(self.0.join("sorted.csv"), "key\nold").unwrap();
                Ok(TaskResult::new("源文件没有变化").with_artifact(Artifact::file("结果", "sorted.csv", 7)))
            })
        }
    }
    struct Check;
    impl IntentReviewer for Check {
        fn verify<'a>(&'a self, i: IntentInput<'a>) -> BoxFuture<'a, IntentVerdict> {
            Box::pin(async move {
                let e = i.csv_input.unwrap();
                assert_eq!(e.same_bytes, Some(false));
                assert_eq!(e.before.unwrap().rows[0], ["old"]);
                assert_eq!(i.files.len(), 1);
                assert_eq!(i.files[0].path, "qa/sorted.csv");
                IntentVerdict::Gap { reason: "源字节不同".into(), missing: vec!["保留原输入".into()] }
            })
        }
    }
    let dir = Temp(std::env::temp_dir().join(format!("tb-csv-{}", uuid::Uuid::now_v7())));
    let ws = Arc::new(Workspace::open(&dir.0).unwrap());
    let project = dir.0.join("qa");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("items.csv"), "key\nold").unwrap();
    let (orch, _) = build(Arc::new(ScriptedPlanner::new(vec![one_task_plan()])), None);
    let report = Arc::try_unwrap(orch).ok().unwrap()
        .with_runtime(AgentId::from_raw("writer"), Arc::new(ChangeSource(project)))
        .with_deliverables(Arc::new(WorkspaceDeliverables::new(ws)))
        .with_intent_reviewer(Arc::new(Check))
        .run("项目目录：qa/\n\n读取 items.csv，按键排序，生成 sorted.csv。不改源文件。").await.unwrap();
    assert_eq!(report.intent.unwrap().reason(), "源字节不同");
}

#[tokio::test]
async fn read_only_text_baseline_precedes_the_first_task_and_reaches_the_reviewer() {
    struct ChangeSource(PathBuf);
    impl AgentRuntime for ChangeSource {
        fn id(&self) -> &str { "writer" }
        fn run<'a>(&'a self, _: RunRequest<'a>) -> BoxFuture<'a, Result<TaskResult, RuntimeError>> {
            Box::pin(async move {
                fs::write(self.0.join("receipt.txt"), "收件码 CHANGED\n").unwrap();
                Ok(TaskResult::new("收件码 CHANGED"))
            })
        }
    }
    struct Check;
    impl IntentReviewer for Check {
        fn verify<'a>(&'a self, i: IntentInput<'a>) -> BoxFuture<'a, IntentVerdict> {
            Box::pin(async move {
                let e = i.text_input.unwrap();
                assert_eq!(e.path, "receipt.txt");
                assert_eq!(e.same_bytes, Some(false));
                assert_eq!(e.before, Some("收件码 F602EE5D8D\n"));
                // 任务自述不能顶替执行前底片。
                assert!(!i.tasks.iter().any(|t| t.summary.contains("F602EE5D8D")));
                IntentVerdict::Gap { reason: "源字节不同".into(), missing: vec!["保留原文件".into()] }
            })
        }
    }
    let dir = Temp(std::env::temp_dir().join(format!("tb-text-{}", uuid::Uuid::now_v7())));
    let ws = Arc::new(Workspace::open(&dir.0).unwrap());
    let project = dir.0.join("qa");
    fs::create_dir(&project).unwrap();
    let original = "收件码 F602EE5D8D\n";
    fs::write(project.join("receipt.txt"), original).unwrap();
    let (orch, _) = build(Arc::new(ScriptedPlanner::new(vec![one_task_plan()])), None);
    let report = Arc::try_unwrap(orch).ok().unwrap()
        .with_runtime(AgentId::from_raw("writer"), Arc::new(ChangeSource(project)))
        .with_deliverables(Arc::new(WorkspaceDeliverables::new(ws)))
        .with_intent_reviewer(Arc::new(Check))
        .run("项目目录：qa/\n\n读取 receipt.txt，只回复其中的收件码，不改任何文件。").await.unwrap();
    assert_eq!(report.intent.unwrap().reason(), "源字节不同");
}

#[tokio::test]
async fn handoff_report_and_chat_share_the_same_final_gap() {
    struct PartialFile(PathBuf);
    impl AgentRuntime for PartialFile {
        fn id(&self) -> &str { "writer" }
        fn run<'a>(&'a self, _: RunRequest<'a>) -> BoxFuture<'a, Result<TaskResult, RuntimeError>> {
            Box::pin(async move {
                let content = "产品,来源\nA,用户提供\n";
                fs::write(self.0.join("out.csv"), content).unwrap();
                Ok(TaskResult::new("清单已保存").with_artifact(Artifact::file("清单", "out.csv", content.len() as u64)))
            })
        }
    }
    let dir = Temp(std::env::temp_dir().join(format!("tb-handoff-{}", uuid::Uuid::now_v7())));
    let ws = Arc::new(Workspace::open(&dir.0).unwrap());
    let bus = Arc::new(EventBus::new(Box::new(crate::store::MemStore::new())));
    let r = Orchestrator::new(bus.clone(), Arc::new(ScriptedPlanner::new(vec![one_task_plan()])), Arc::new(AlwaysPass))
        .with_runtime(AgentId::from_raw("writer"), Arc::new(PartialFile(dir.0.clone())))
        .with_deliverables(Arc::new(WorkspaceDeliverables::new(ws)))
        .with_intent_reviewer(Arc::new(Reviewer))
        .run("生成 out.csv，表头为产品、价格、来源。").await.unwrap();
    let events = bus.events_of(&r.run_id).unwrap();
    let saved = events.iter().filter_map(|e| match &e.body {
        EventBody::DeliverableSaved(p) => Some(&p.path), _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(saved.len(), 1);
    let markdown = fs::read_to_string(dir.0.join(saved[0])).unwrap();
    assert!(r.summary.contains("还差") && r.summary.contains("价格"), "{}", r.summary);
    assert!(markdown.contains(&r.summary), "{markdown}");
    assert!(events.iter().any(|e| matches!(&e.body, EventBody::AgentMessage(m) if m.text == r.summary)));
    assert_eq!(r.tasks.len(), 1, "已有用户数据不能为补表头而覆盖");
}

#[test]
fn unsupported_or_ambiguous_goals_are_not_rewritten() {
    assert!(CsvTemplate::requested("请创建清单.csv，表头为编号、金额。").is_some());
    for goal in ["do not create out.csv with headers id,total", "create ../out.csv with headers id",
        "create out.csv with headers id and include all records", "create NUL.csv with header id",
        "create out.csv with headers id; run a command", "将旧文件转换为 out.csv"] {
        assert!(CsvTemplate::requested(goal).is_none(), "{goal}");
    }
}
