//! 端到端演示 + 自校验。
//!
//! 这个脚本的重点不是"跑出结果"，而是**跑完之后能证明结果是对的**。
//! 最后那 8 项断言里，有几项专门用来抓手写代码时最容易犯、又最难肉眼发现的错：
//!
//! - `看板与主助理自述一致`：attempts / score 两边对不上，说明事件漏了字段
//! - `回放快照与实时一致`：说明归约不幂等，或者事件顺序有歧义
//! - `审批请求与结果成对`：说明有 request 没有 resolve，UI 弹窗会永久挂着

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use harness::bus::EventBus;
use harness::core::orchestrator::{Orchestrator, RunReport};
use harness::core::planner::MockPlanner;
use harness::core::review::MockSoftReviewer;
use harness::domain::entity::{Agent, AgentId, Severity, TaskState};
use harness::domain::event::{Event, EventBody};
use harness::domain::reducer::{replay, BoardState};
use harness::runtime::{AutoApproveBroker, MockRuntime, Profile};
use harness::store::SqliteStore;

const DB_PATH: &str = "data/harness.db";

/// 这些事件量太密，默认折叠成计数。它们一条不少地落了库，只是不刷屏。
const NOISY: [&str; 3] = ["agent.status", "task.updated", "tool.call"];

fn main() {
    if let Err(e) = run() {
        eprintln!("\n✘ 演示失败：{e}");
        std::process::exit(1);
    }
}

#[tokio::main]
async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let verbose = std::env::args().any(|a| a == "-v" || a == "--verbose");

    /* ---------- 组装 ---------- */
    let store = SqliteStore::open(DB_PATH)?;
    let bus = Arc::new(EventBus::new(Box::new(store)));

    // 实时投影：订阅端自己 reduce 一份，用来和"从库里重放出来的"对撞
    let live: Arc<Mutex<BoardState>> = Arc::new(Mutex::new(BoardState::default()));
    let live_count = Arc::new(AtomicU64::new(0));
    let noisy: Arc<Mutex<HashMap<&'static str, u32>>> = Arc::new(Mutex::new(HashMap::new()));
    {
        let live = live.clone();
        let count = live_count.clone();
        let noisy = noisy.clone();
        bus.subscribe(Arc::new(move |e: &Event| {
            count.fetch_add(1, Ordering::SeqCst);
            {
                let mut g = live.lock().unwrap_or_else(|p| p.into_inner());
                harness::domain::reduce(&mut g, e);
            }

            if !verbose && NOISY.contains(&e.kind()) {
                *noisy
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .entry(e.kind())
                    .or_insert(0) += 1;
                return;
            }
            println!("{}", render(e));
        }));
    }

    let roster = ["files", "browser", "writer", "runner"];
    let orchestrator = Orchestrator::new(
        bus.clone(),
        // 演示引擎按**位次**派人，所以这份名单的顺序就是下面四个 runtime 的顺序
        Arc::new(MockPlanner::new(
            roster.iter().map(|s| AgentId::from_raw(*s)).collect(),
        )),
        Arc::new(MockSoftReviewer),
    )
    .with_agent(Agent::new(
        "files",
        "文件助手",
        "翻文件、找材料、落盘",
        "文",
    ))
    .with_agent(Agent::new(
        "browser",
        "浏览器助手",
        "上网查证并给出处",
        "浏",
    ))
    .with_agent(Agent::new("writer", "写手", "把材料合成简报", "写"))
    .with_agent(Agent::new("runner", "执行助手", "跑命令做核对", "跑"))
    .with_runtime(
        AgentId::from_raw("files"),
        Arc::new(MockRuntime::new("files", Profile::Research)),
    )
    .with_runtime(
        AgentId::from_raw("browser"),
        Arc::new(MockRuntime::new("browser", Profile::Scout)),
    )
    .with_runtime(
        AgentId::from_raw("writer"),
        Arc::new(MockRuntime::new("writer", Profile::Write)),
    )
    .with_runtime(
        AgentId::from_raw("runner"),
        Arc::new(MockRuntime::new("runner", Profile::Check)),
    )
    // 演示里自动同意。真实环境必须换成有人处理的那一个 ——
    // 默认是 NoHandlerBroker（拒绝），而不是放行
    .with_broker(Arc::new(AutoApproveBroker));

    /* ---------- 跑 ---------- */
    let input = "帮我查一下 2026 年 AI Agent 赛道的融资情况，出一份简报";
    println!("\n┌─ 一句话交给主助理 ────────────────────────────────");
    println!("│ {input}");
    println!("└──────────────────────────────────────────────────\n");

    let report = orchestrator.run(input).await?;

    /* ---------- SQL 独立核验（另开一条连接，不经过运行时状态） ---------- */
    let probe = SqliteStore::open(DB_PATH)?;
    let (assertions, trail) = verify(&report, &bus, &live, &live_count, &probe, &noisy, verbose)?;

    /* ---------- 汇报 ---------- */
    println!("\n┌─ 主助理汇报 ──────────────────────────────────────");
    for line in wrap(&report.summary, 62) {
        println!("│ {line}");
    }
    println!("└──────────────────────────────────────────────────");

    println!("\n┌─ 一条 SQL 看链路（v_run_timeline） ───────────────");
    for (seq, ty, attempt, score) in &trail {
        let extra = match (attempt, score) {
            (Some(a), _) => format!("#{a}"),
            (None, Some(s)) => format!("{s:.0}分"),
            _ => String::new(),
        };
        println!("│ {seq:>3}  {ty:<18} {extra}");
    }
    println!("└──────────────────────────────────────────────────");

    println!("\n┌─ 自校验 ──────────────────────────────────────────");
    let mut passed = 0;
    for (name, ok, detail) in &assertions {
        println!("│ {} {:<24} {}", if *ok { "✔" } else { "✘" }, name, detail);
        if *ok {
            passed += 1;
        }
    }
    println!(
        "└─ {}/{} 通过 ─────────────────────────────────────",
        passed,
        assertions.len()
    );

    if passed != assertions.len() {
        return Err(format!("有 {} 项自校验未通过", assertions.len() - passed).into());
    }
    Ok(())
}

/* ================================================================== *
 * 断言
 * ================================================================== */

type Assertion = (&'static str, bool, String);

fn verify(
    report: &RunReport,
    bus: &EventBus,
    live: &Mutex<BoardState>,
    live_count: &AtomicU64,
    probe: &SqliteStore,
    noisy: &Mutex<HashMap<&'static str, u32>>,
    verbose: bool,
) -> Result<
    (Vec<Assertion>, Vec<(i64, String, Option<i64>, Option<f64>)>),
    Box<dyn std::error::Error>,
> {
    let events = bus.events_of(&report.run_id)?;
    let stored: i64 = probe
        .query_one(
            &format!(
                "SELECT COUNT(*) FROM events WHERE run_id = '{}'",
                report.run_id
            ),
            |r| r.get(0),
        )?
        .unwrap_or(0);

    let mut out: Vec<Assertion> = Vec::new();

    // 1. 事件已落库（另开连接数，不信自己的计数）
    out.push((
        "事件已落库",
        stored == events.len() as i64,
        format!("SQL 数出 {stored} 条，内存 {0} 条", events.len()),
    ));

    // 2. 订阅端收到的条数 == 落库条数
    let live_n = live_count.load(Ordering::SeqCst);
    out.push((
        "实时条数 == 落库条数",
        live_n == events.len() as u64,
        format!("{live_n} vs {}", events.len()),
    ));

    // 3. seq 连续无断档
    let gap = events
        .iter()
        .enumerate()
        .find(|(i, e)| e.seq != (*i as u64 + 1))
        .map(|(i, e)| format!("第 {} 条断档，实际 seq={}", i + 1, e.seq));
    out.push((
        "seq 连续无断档",
        gap.is_none(),
        gap.unwrap_or_else(|| format!("1..{}", events.len())),
    ));

    // 4. 回放 == 实时投影
    let rebuilt = replay(&events);
    let live_state = live.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let same = live_state.fingerprint() == rebuilt.fingerprint();
    out.push((
        "回放快照与实时一致",
        same,
        if same {
            "两条投影路径结果相同".into()
        } else {
            diff_hint(&live_state, &rebuilt)
        },
    ));

    // 5. 看板与主助理自述一致 —— 这一项专抓"事件漏字段"
    let (agree, detail) = board_agrees(report, &rebuilt);
    out.push(("看板与主助理自述一致", agree, detail));

    // 6. 全部交付
    let done = report
        .tasks
        .iter()
        .filter(|t| t.state == TaskState::Done)
        .count();
    out.push((
        "全部任务完成",
        report.all_done(),
        format!("{done}/{}", report.tasks.len()),
    ));

    // 7. 真的发生过打回并重做
    let redone = report.tasks.iter().filter(|t| t.attempts > 1).count();
    out.push((
        "发生过打回并重做",
        report.had_rework() && redone > 0,
        format!("打回 {} 次 / 重派 {redone} 个任务", report.rejections),
    ));

    // 8. 审批成对
    out.push((
        "审批请求与结果成对",
        report.approvals_asked == report.approvals_resolved && report.approvals_asked > 0,
        format!(
            "{} 请求 / {} 结果",
            report.approvals_asked, report.approvals_resolved
        ),
    ));

    // 附：被折叠的过程事件也要报出来，否则读者会以为它们根本没产生
    if !verbose {
        let n = noisy.lock().unwrap_or_else(|p| p.into_inner());
        if !n.is_empty() {
            let mut parts: Vec<String> = n.iter().map(|(k, v)| format!("{k}×{v}")).collect();
            parts.sort();
            println!("\n… 另有过程事件已折叠（-v 可展开）：{}", parts.join("  "));
        }
    }

    /* 附：用 SQL 取出链路，交给 main 在汇报之后打印（结论先看，证据后看） */
    let trail: Vec<(i64, String, Option<i64>, Option<f64>)> = probe.query_list(
        &format!(
            "SELECT seq, type, attempt, score FROM v_run_timeline
             WHERE run_id = '{}' AND type IN
               ('task.dispatched','task.rejected','task.completed')
             ORDER BY seq LIMIT 12",
            report.run_id
        ),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;

    Ok((out, trail))
}

fn board_agrees(report: &RunReport, board: &BoardState) -> (bool, String) {
    let mut bad = Vec::new();
    for t in &report.tasks {
        match board.tasks.get(&t.id) {
            None => bad.push(format!("{} 不在看板上", t.title)),
            Some(b) => {
                if b.state != t.state {
                    bad.push(format!(
                        "{} 状态 {}≠{}",
                        t.title,
                        b.state.as_str(),
                        t.state.as_str()
                    ));
                }
                if b.attempts != t.attempts {
                    bad.push(format!("{} 次数 {}≠{}", t.title, b.attempts, t.attempts));
                }
                let same_score = match (b.score, t.score) {
                    (Some(a), Some(b2)) => (a - b2).abs() < 1e-9,
                    (None, None) => true,
                    _ => false,
                };
                if !same_score {
                    bad.push(format!("{} 分数 {:?}≠{:?}", t.title, b.score, t.score));
                }
            }
        }
    }
    if bad.is_empty() {
        (true, format!("{} 个任务完全一致", report.tasks.len()))
    } else {
        (false, bad.join("；"))
    }
}

fn diff_hint(a: &BoardState, b: &BoardState) -> String {
    format!("实时 {} ≠ 回放 {}", a.fingerprint(), b.fingerprint())
}

/* ================================================================== *
 * 输出
 * ================================================================== */

fn render(e: &Event) -> String {
    let detail = match &e.body {
        EventBody::PlanReady(p) => format!("{} 个任务 / {} 条边", p.task_ids.len(), p.edges.len()),
        EventBody::TaskCreated(p) => format!(
            "「{}」→ {}",
            p.task.title,
            p.task
                .assignee
                .as_ref()
                .map(|a| a.as_str())
                .unwrap_or("待指派")
        ),
        EventBody::TaskDispatched(p) => format!("→ {} #{}", p.to.as_str(), p.attempt),
        EventBody::TaskRejected(p) => {
            // 硬校验没过时软校验分可能很高（86），直接显示分数会让人以为"86 分怎么还打回"
            let hard_blocked = p
                .issues
                .iter()
                .any(|i| i.severity == Severity::Blocker && i.message.contains("硬校验"));
            if hard_blocked {
                format!("⛔ {}", truncate(&p.reason, 52))
            } else {
                format!(
                    "得分 {:.0} ｜ {}",
                    p.score.unwrap_or(0.0),
                    truncate(&p.reason, 40)
                )
            }
        }
        EventBody::TaskCompleted(p) => {
            format!("得分 {:.0} ｜ {}ms", p.score.unwrap_or(0.0), p.duration_ms)
        }
        EventBody::ApprovalRequested(p) => format!("⏸ {}（{}）", p.title, snake(&p.risk)),
        EventBody::ApprovalResolved(p) => format!("{} by {}", snake(&p.decision), p.by),
        EventBody::AgentMessage(p) => {
            if p.text.chars().count() > 46 {
                format!("{}…", truncate(&p.text, 46))
            } else {
                p.text.clone()
            }
        }
        EventBody::MemorySaved(p) => p.summary.clone(),
        EventBody::Error(p) => format!("{}: {}", p.code, truncate(&p.message, 40)),
        EventBody::AgentStatus(p) => snake(&p.state),
        EventBody::TaskUpdated(p) => format!("{:.0}%", p.progress.unwrap_or(0.0) * 100.0),
        EventBody::ToolCall(p) => format!("{} {}", p.tool, snake(&p.phase)),
        EventBody::WorkspaceSnapshot(p) => {
            format!("{} ｜ {} 个路径", p.reason, p.paths.len())
        }
        EventBody::WorkspaceRollback(p) => format!(
            "还原 {} / 删除 {} / 撤不回 {}",
            p.restored.len(),
            p.dropped.len(),
            p.skipped.len()
        ),
        EventBody::ClarifyRequested(p) => format!("❓ {}", truncate(&p.question, 44)),
        EventBody::ClarifyResolved(p) => match &p.answer {
            Some(a) => format!("答：{}", truncate(a, 40)),
            // "没等到人"必须和"人答了空"在终端里也长得不一样
            None if p.timed_out => "（没等到回答，按假设继续）".into(),
            None => "（通道断了，按假设继续）".into(),
        },
        EventBody::RunCancelled(p) => format!(
            "⏹ 本轮中止：{} 项没开工，{} 项已完成",
            p.tasks_aborted, p.tasks_done
        ),
        EventBody::DeliverableSaved(p) => {
            format!("📄 {}（{} 字节 / {} 段）", p.path, p.bytes, p.sections)
        }
        EventBody::IntentVerdict(p) => {
            let verdict = match p.ok {
                Some(true) => "已解决",
                Some(false) => "有缺口",
                None => "未判定",
            };
            match p.missing.first() {
                Some(m) => format!("{verdict}：{} ｜还差 {}", p.verdict, truncate(m, 36)),
                None => format!("{verdict}：{} ｜{}", p.verdict, truncate(&p.reason, 36)),
            }
        }
        // 开跑在终端演示里没有可读细节；失败要给一行，否则演示看着像卡住了
        EventBody::RunStarted(_) => String::new(),
        EventBody::TaskDenied(p) => format!("已拒绝：{}", truncate(&p.result.summary, 44)),
        EventBody::TaskBlocked(p) => format!("依赖阻塞：{}", truncate(&p.reason, 44)),
        EventBody::TaskFailed(p) => format!("✗ {}", truncate(&p.reason, 44)),
    };
    format!("{:>3}  {:<19} {}", e.seq, e.kind(), detail)
}

/// 枚举转成契约里的 snake_case 串。不自己写映射表 —— 手写的映射一定会和 serde 漂开。
fn snake<T: serde::Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|j| j.as_str().map(str::to_string))
        .unwrap_or_default()
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// 按显示宽度折行（中文算 2 格）
fn wrap(s: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut w = 0;
    for ch in s.chars() {
        let cw = if (ch as u32) > 0x2E80 { 2 } else { 1 };
        if w + cw > width {
            out.push(std::mem::take(&mut cur));
            w = 0;
        }
        cur.push(ch);
        w += cw;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}
