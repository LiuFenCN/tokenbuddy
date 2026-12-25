//! 工具循环的真组件测试：真 LlmRuntime + 真 ToolRegistry + 真沙箱，只有模型端点被换成脚本。
//!
//! 这里要证的不是"工具能跑"，而是**闸门真的挡得住**。区别很大：
//! 一个"能跑"的工具层，在用户点了拒绝之后照样可能把文件写下去 ——
//! 那在演示里看不出来（演示都点批准），在真实场景里就是事故。
//!
//! 所以每个用例都同时查两件事：磁盘上发生了什么，以及**模型被喂回来的话**是什么。
//! 后者不是形式检查 —— 模型靠它决定下一轮怎么走，写一句 `denied` 它只会再试一次。

use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;

use harness::bus::EventBus;
use harness::core::llm::{ChatBackend, ChatOut, ChatRequest, LlmError, ToolCallReq};
use harness::domain::entity::{AcceptanceCriterion, Agent, AgentId, RiskLevel, Task, TaskId};
use harness::domain::event::{ApprovalDecision, EventBody, ToolCallPhase};
use harness::domain::ids::RunId;
use harness::runtime::{
    AgentRuntime, ApprovalBroker, ApprovalRequest, Emitter, LlmRuntime, RunRequest, RuntimeError,
};
use harness::store::MemStore;
use harness::tools::{ToolRegistry, Workspace};

/* ================================================================== *
 * 审批替身：一个永远拒绝，一个永远同意
 * ================================================================== */

struct FixedBroker(ApprovalDecision);

impl ApprovalBroker for FixedBroker {
    fn by(&self) -> String {
        match self.0 {
            ApprovalDecision::Approved => "test:approve".into(),
            _ => "test:deny".into(),
        }
    }
    fn decide<'a>(&'a self, _req: ApprovalRequest) -> BoxFuture<'a, ApprovalDecision> {
        Box::pin(async move { self.0 })
    }
}

/* ================================================================== *
 * 脚本后端：第 1 轮要调工具，第 2 轮交付
 * ================================================================== */

struct Scripted {
    /// (交付文本, 要调的工具)
    steps: Vec<(String, Vec<(String, String)>)>,
    log: Mutex<Vec<ChatRequest>>,
    hits: Mutex<usize>,
}

impl Scripted {
    fn new(steps: Vec<(&str, Vec<(&str, &str)>)>) -> Arc<Self> {
        Arc::new(Scripted {
            steps: steps
                .into_iter()
                .map(|(t, cs)| {
                    (
                        t.to_string(),
                        cs.into_iter()
                            .map(|(n, a)| (n.to_string(), a.to_string()))
                            .collect(),
                    )
                })
                .collect(),
            log: Mutex::new(Vec::new()),
            hits: Mutex::new(0),
        })
    }

    /// 最后一次请求里最后一条消息的内容 —— 也就是模型下一轮"看到"的东西
    fn last_fed_back(&self) -> String {
        self.log
            .lock()
            .unwrap()
            .last()
            .and_then(|r| r.messages.last().cloned())
            .map(|m| m.content)
            .unwrap_or_default()
    }

    fn calls(&self) -> usize {
        *self.hits.lock().unwrap()
    }
}

impl ChatBackend for Scripted {
    fn label(&self) -> String {
        "scripted-tools".into()
    }
    fn complete<'a>(&'a self, req: &'a ChatRequest) -> BoxFuture<'a, Result<ChatOut, LlmError>> {
        Box::pin(async move {
            self.log.lock().unwrap().push(req.clone());
            let mut h = self.hits.lock().unwrap();
            let idx = (*h).min(self.steps.len() - 1);
            *h += 1;
            let (text, calls) = &self.steps[idx];
            Ok(ChatOut {
                text: text.clone(),
                tokens_in: 100,
                tokens_out: 50,
                cache_hit_tokens: None,
                tool_calls: calls
                    .iter()
                    .enumerate()
                    .map(|(i, (name, args))| ToolCallReq {
                        id: format!("c{idx}_{i}"),
                        name: name.clone(),
                        arguments: args.clone(),
                    })
                    .collect(),
                reasoning: String::new(),
            })
        })
    }
}

/* ================================================================== *
 * 夹具
 * ================================================================== */

struct Fx {
    dir: std::path::PathBuf,
    reg: Arc<ToolRegistry>,
    bus: Arc<EventBus>,
    run: RunId,
}

fn fixture(tag: &str) -> Fx {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "harness-tooloop-{}-{}-{}",
        tag,
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ws = Arc::new(Workspace::open(&dir).unwrap());
    Fx {
        dir,
        reg: Arc::new(ToolRegistry::default_set(ws)),
        bus: Arc::new(EventBus::new(Box::new(MemStore::new()))),
        run: RunId::from_raw("run_tools"),
    }
}

fn agent() -> Agent {
    Agent::new("writer", "写手", "把材料合成简报", "writer")
        .with_tool("fs.write", RiskLevel::LocalWrite)
}

fn task() -> Task {
    let mut t = Task::new(
        &RunId::from_raw("run_tools"),
        "成稿",
        "把结论写进 out.md",
        0,
    );
    t.id = TaskId::from_raw("t_1");
    t.acceptance = vec![AcceptanceCriterion::soft("s1", "结论有材料支撑", 2.0)];
    t
}

/// 跑一次任务，返回（交付, 事件）
async fn run(
    fx: &Fx,
    backend: Arc<Scripted>,
    decision: ApprovalDecision,
) -> Result<
    (
        harness::domain::entity::TaskResult,
        Vec<harness::domain::event::Event>,
    ),
    RuntimeError,
> {
    let rt = LlmRuntime::new(&agent(), backend).with_tools(fx.reg.clone());
    let emit = Emitter::new(
        fx.bus.clone(),
        fx.run.clone(),
        AgentId::from_raw("writer"),
        TaskId::from_raw("t_1"),
        Arc::new(FixedBroker(decision)),
    );
    let t = task();
    let r = rt
        .run(RunRequest {
            task: &t,
            attempt: 1,
            emit: &emit,
            prior_issues: &[],
            teammates: &[],
            history: &[],
            skills: &[],
            project: None,
            project_facts: "",
            cancel: &harness::core::cancel::CancelToken::never(),
            session: None,
            plan: None,
        })
        .await?;
    Ok((r, fx.bus.events_of(&fx.run).unwrap()))
}


/* ================================================================== *
 * 测试
 * ================================================================== */

#[tokio::test]
async fn denied_write_leaves_the_disk_untouched() {
    // 这是整个工具层最要紧的一条：拒绝之后不能"还是写一下"
    let fx = fixture("deny");
    let backend = Scripted::new(vec![
        (
            "",
            vec![
                ("fs.write", r#"{"path":"out.md","content":"结论：谨慎乐观"}"#),
                ("fs.write", r#"{"path":"other.md","content":"同批后续操作"}"#),
            ],
        ),
    ]);

    let (r, events) = run(&fx, backend.clone(), ApprovalDecision::Denied)
        .await
        .expect("工具被拒不应让任务失败");

    assert!(
        !fx.dir.join("out.md").exists(),
        "用户拒绝了，文件却出现在磁盘上 —— 闸门形同虚设"
    );
    assert!(r.denied);
    assert_eq!(backend.calls(), 1, "被拒后不能再调模型重试");
    assert!(!fx.dir.join("other.md").exists());

    assert_eq!(r.tool_call_count, Some(1));
    assert!(
        r.summary.contains("拒绝"),
        "交付里应说明缺了什么：{}",
        r.summary
    );

    // 事件层面：审批一问一答；而工具调用**一条都不该有** ——
    // 工具根本没开始跑。时间线上"被拒"这个事实由审批那对事件承担，
    // 硬造一条 Start/Failed 反而会让人以为它执行了然后失败。
    let asked = events
        .iter()
        .filter(|e| matches!(e.body, EventBody::ApprovalRequested(_)))
        .count();
    assert_eq!(asked, 1, "高风险工具必须先弹审批");
    let resolved = events
        .iter()
        .filter(|e| {
            matches!(&e.body, EventBody::ApprovalResolved(p)
                if p.decision == ApprovalDecision::Denied)
        })
        .count();
    assert_eq!(resolved, 1, "拒绝这件事必须在时间线上留痕");
    let touched = events
        .iter()
        .filter(|e| matches!(e.body, EventBody::ToolCall(_)))
        .count();
    assert_eq!(touched, 0, "被拒的调用不该产生工具事件：它从未开始");
}

#[tokio::test]
async fn approved_write_actually_lands_on_disk() {
    // 反面：批准了却什么都没写，同样是坏的（而且更难发现）
    let fx = fixture("allow");
    let backend = Scripted::new(vec![
        (
            "",
            vec![(
                "fs.write",
                r#"{"path":"out.md","content":"结论：谨慎乐观"}"#,
            )],
        ),
        (r#"{"summary":"已写入 out.md","artifacts":[]}"#, vec![]),
    ]);

    let (_r, events) = run(&fx, backend, ApprovalDecision::Approved)
        .await
        .expect("文件写成功，任务不应失败");

    let written = std::fs::read_to_string(fx.dir.join("out.md")).expect("文件应已落盘");
    assert_eq!(written, "结论：谨慎乐观");

    let ends = events
        .iter()
        .filter(|e| {
            matches!(&e.body, EventBody::ToolCall(p)
                if p.phase == ToolCallPhase::End && p.ok == Some(true))
        })
        .count();
    assert_eq!(ends, 1, "成功的工具调用要有 End + ok");
}

#[tokio::test]
async fn invented_tool_name_comes_back_as_a_list_of_real_ones() {
    // 模型经常凭印象编工具名。回一句"没有这个工具 + 有哪些"能救回这一轮，
    // 回一句 500 或空结果则会让它换个方式继续瞎猜
    let fx = fixture("bogus");
    let backend = Scripted::new(vec![
        ("", vec![("web_search", r#"{"q":"市场规模"}"#)]),
        (
            r#"{"summary":"没有检索工具，改用工作区已有材料作答","artifacts":[]}"#,
            vec![],
        ),
    ]);

    let err = run(&fx, backend.clone(), ApprovalDecision::Approved)
        .await
        .expect_err("用户要求写 out.md，没有成功写盘时不能算完成");

    let fed = backend.last_fed_back();
    assert!(fed.contains("web_search"), "应指出它编的是哪个名字：{fed}");
    assert!(fed.contains("fs.read"), "应列出可用的工具：{fed}");
    match err {
        RuntimeError::Failed { message, retryable } => {
            assert!(retryable, "工具名写错应允许下一轮纠正");
            assert!(message.contains("没有实际写入文件"), "{message}");
        }
        other => panic!("应是可重试的执行失败：{other:?}"),
    }
    assert_eq!(backend.calls(), 2, "编错工具后应再把纠错结果喂给模型一次");
    assert!(!fx.dir.join("out.md").exists());
}

#[tokio::test]
async fn sandbox_escape_is_refused_before_touching_the_filesystem() {
    // 路径逃逸不是"工具报错"，是根本不该走到 fs 那一层
    let fx = fixture("escape");
    let backend = Scripted::new(vec![
        (
            "",
            vec![("fs.write", r#"{"path":"../../escaped.md","content":"x"}"#)],
        ),
        (
            r#"{"summary":"写不了工作区外面，改为在交付里给出内容","artifacts":[]}"#,
            vec![],
        ),
    ]);

    let err = run(&fx, backend.clone(), ApprovalDecision::Approved)
        .await
        .expect_err("越界写入失败且没有替代文件，不能算完成");

    let fed = backend.last_fed_back();
    assert!(
        fed.contains("工作区") || fed.contains("相对路径"),
        "拒绝理由要说人话，否则模型只会换个路径再试：{fed}"
    );
    match err {
        RuntimeError::Failed { message, retryable } => {
            assert!(retryable);
            assert!(message.contains("工作区") || message.contains("越界"), "{message}");
        }
        other => panic!("应是可重试的执行失败：{other:?}"),
    }
    assert!(!fx.dir.parent().unwrap().join("escaped.md").exists());
}

#[tokio::test]
async fn three_reads_in_one_message_all_land_in_order() {
    // 只读工具并发跑，但回填给模型的结果必须按**模型给出的顺序**。
    // 顺序错了模型会把 b 的内容当成 a 的，比不并发更糟。
    let fx = fixture("parallel-read");
    for (name, body) in [("a.md", "AAA"), ("b.md", "BBB"), ("c.md", "CCC")] {
        std::fs::write(fx.dir.join(name), body).unwrap();
    }
    let backend = Scripted::new(vec![
        (
            "",
            vec![
                ("fs.read", r#"{"path":"a.md"}"#),
                ("fs.read", r#"{"path":"b.md"}"#),
                ("fs.read", r#"{"path":"c.md"}"#),
            ],
        ),
        ("三个文件依次是 AAA、BBB、CCC", vec![]),
    ]);
    let ag = Agent::new("writer", "写手", "读材料", "writer")
        .with_tool("fs.read", RiskLevel::Read);
    let rt = LlmRuntime::new(&ag, backend.clone()).with_tools(fx.reg.clone());
    let emit = Emitter::new(
        fx.bus.clone(),
        fx.run.clone(),
        AgentId::from_raw("writer"),
        TaskId::from_raw("t_1"),
        Arc::new(FixedBroker(ApprovalDecision::Approved)),
    );
    let mut t = Task::new(
        &RunId::from_raw("run_tools"),
        "读材料",
        "把三个文件的内容读出来并汇报",
        0,
    );
    t.id = TaskId::from_raw("t_1");
    let r = rt
        .run(RunRequest {
            task: &t,
            attempt: 1,
            emit: &emit,
            prior_issues: &[],
            teammates: &[],
            history: &[],
            skills: &[],
            project: None,
            project_facts: "",
            cancel: &harness::core::cancel::CancelToken::never(),
            session: None,
            plan: None,
        })
        .await
        .unwrap();

    let log = backend.log.lock().unwrap();
    let last = log.last().expect("至少请求过一次模型");
    let tools: Vec<&harness::core::llm::ChatMessage> =
        last.messages.iter().filter(|m| m.role == "tool").collect();
    assert_eq!(tools.len(), 3, "三个读都要有结果");
    assert_eq!(tools[0].tool_call_id.as_deref(), Some("c0_0"));
    assert!(tools[0].content.contains("AAA"), "{}", tools[0].content);
    assert!(tools[1].content.contains("BBB"), "{}", tools[1].content);
    assert!(tools[2].content.contains("CCC"), "{}", tools[2].content);
    assert_eq!(r.tool_call_count, Some(3));
}
