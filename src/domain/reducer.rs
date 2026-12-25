//! 事件 → 看板状态 的投影。
//!
//! **store 不是真相源，这里才是可重建的视图。** 任何时刻把事件流从头 reduce 一遍，
//! 都能得到同一个 `BoardState` —— 这条性质由 [`reduce`] 的幂等性保证：
//! `seq` 不大于已处理值时直接跳过，所以重复投递、断线重连重播都不会把状态翻倍。
//!
//! 之所以要一份 Rust 侧的投影（前端也有一份 TS 的）：两边各自投影同一份事件流，
//! 再比对快照是否一致 —— 这是唯一能自动抓到"看板显示与主助理自述不一致"的办法。
//! 纯肉眼看，`attempts=1 / score=58` 和 `attempts=2 / score=86` 的差别永远发现不了。

use std::collections::BTreeMap;

use super::entity::{AgentId, AgentState, ReviewIssue, RiskLevel, TaskId, TaskState};
use super::event::{ApprovalDecision, Event, EventBody};
use super::ids::{ApprovalId, ClarifyId, RunId, SnapshotId};

/// 单个 Agent 的看板视图
#[derive(Clone, Debug, PartialEq)]
pub struct AgentView {
    pub id: AgentId,
    pub state: AgentState,
    pub task_id: Option<TaskId>,
    pub progress: f64,
    pub detail: Option<String>,
    pub last_ts: i64,
}

/// 单个任务的看板视图
#[derive(Clone, Debug, PartialEq)]
pub struct TaskView {
    pub id: TaskId,
    pub title: String,
    pub state: TaskState,
    pub assignee: Option<AgentId>,
    pub progress: f64,
    /// 已派活次数（看板显示的"试了几次"）
    pub attempts: u32,
    /// 最近一次验收得分（看板显示的分数）
    pub score: Option<f64>,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalSlot {
    pub id: ApprovalId,
    pub title: String,
    pub risk: RiskLevel,
    pub task_id: Option<TaskId>,
    pub created_at: i64,
    /// 没被 resolve 就是 `None` —— 弹窗该不该继续挂着，看这个字段
    pub decision: Option<ApprovalDecision>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MessageView {
    pub agent_id: AgentId,
    pub task_id: Option<TaskId>,
    pub text: String,
    pub ts: i64,
}

/// 一次"写之前先拍张照"的记录。看板据此告诉用户「这一轮改了哪些文件、能不能撤」。
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotView {
    pub id: SnapshotId,
    /// `fs.write:out.md` 之类
    pub reason: String,
    pub paths: Vec<String>,
    pub bytes: u64,
    /// 精确快照可撤；`shell.exec` 的改动只能事后比对，撤不回
    pub revertible: bool,
    pub ts: i64,
}

/// 一次回滚的结果。
#[derive(Clone, Debug, PartialEq)]
pub struct RollbackView {
    pub target_run: RunId,
    pub restored: u32,
    pub dropped: u32,
    pub skipped: u32,
    pub ts: i64,
}

/// 主助理的一次追问，以及它有没有被回答。
///
/// `answer: None` + `answered: false` = 还挂着在等人；`answered: true` + `answer: None`
/// = 等超时了，系统按假设继续。这两者在 UI 上都表现为"没有回答"，但前者要弹卡片、
/// 后者要显示"没等到你，我按 X 做了"——所以必须分开。
#[derive(Clone, Debug, PartialEq)]
pub struct ClarifyView {
    pub id: ClarifyId,
    pub question: String,
    pub hint: Option<String>,
    pub options: Vec<String>,
    pub answer: Option<String>,
    pub answered: bool,
    pub timed_out: bool,
    /// 拆解的问 vs 执行中的问：UI 文案与回放统计都要区分
    pub scope: crate::domain::event::ClarifyScope,
    pub ts: i64,
}

/// 一轮的交付文档。有它 UI 才知道"东西存在哪儿、能不能下载"。
#[derive(Clone, Debug, PartialEq)]
pub struct DeliverableView {
    pub run_id: RunId,
    pub path: String,
    pub bytes: u64,
    pub sections: u32,
    pub cancelled: bool,
    pub ts: i64,
}

/// 一轮的意图验收结论。UI 只认 `ok` 三态，别自己再从字符串推。
#[derive(Clone, Debug, PartialEq)]
pub struct IntentView {
    pub run_id: RunId,
    pub ok: Option<bool>,
    pub verdict: String,
    pub reason: String,
    pub missing: Vec<String>,
    pub ts: i64,
}

/// 看板快照。字段顺序固定（用 BTreeMap），所以可以直接 JSON 字符串比对。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BoardState {
    pub run_id: Option<RunId>,
    pub agents: BTreeMap<AgentId, AgentView>,
    pub tasks: BTreeMap<TaskId, TaskView>,
    pub approvals: BTreeMap<ApprovalId, ApprovalSlot>,
    pub messages: Vec<MessageView>,
    /// 已处理到的最大 seq（幂等水位线）
    pub last_seq: u64,
    /// planner 给出的任务图顺序
    pub plan_order: Vec<TaskId>,
    pub memory_saved: u32,
    /// 写盘快照（最近的若干条）。有它 UI 才敢显示"可回滚"
    pub snapshots: Vec<SnapshotView>,
    pub rollbacks: Vec<RollbackView>,
    /// 追问记录。它是"这一轮为什么会这么拆"的直接证据，不能只留在日志里
    pub clarifications: Vec<ClarifyView>,
    /// 这一轮是否被用户叫停。终态：UI 据此收起还挂着的卡片、不再显示"正在干活"
    pub cancelled: bool,
    pub cancel_reason: Option<String>,
    /// 本轮落盘的交付文档（正常只有一份；重写会有多份，取最后一份展示）
    pub deliverables: Vec<DeliverableView>,
    /// 意图验收结论（只留最后一条：一轮只有一个结论，重判以最新为准）
    pub intent: Option<IntentView>,
    pub errors: Vec<ReviewIssue>,
    pub error_count: u32,
}

/// 消息只留最近 N 条。看板是看板，不是日志库 —— 留全量会让长时间运行的服务端内存线性上涨。
const MAX_MESSAGES: usize = 64;
const MAX_SNAPSHOTS: usize = 32;
const MAX_ROLLBACKS: usize = 8;
const MAX_CLARIFICATIONS: usize = 8;

/// 应用一条事件。幂等：`seq` 已处理过则原样返回。
pub fn reduce(state: &mut BoardState, e: &Event) {
    if e.seq <= state.last_seq && state.last_seq != 0 {
        return;
    }
    state.last_seq = state.last_seq.max(e.seq);
    if state.run_id.is_none() {
        state.run_id = Some(e.correlation.clone());
    }

    match &e.body {
        // run 已建好、planner 还没出图。前端只拿它把“正在理解任务”点亮，
        // 状态本身仍由后面的事件推进，reducer 这里不改任何任务。
        EventBody::RunStarted(_) => {}
        EventBody::AgentStatus(p) => {
            let entry = state.agents.entry(p.agent_id.clone()).or_insert(AgentView {
                id: p.agent_id.clone(),
                state: AgentState::Idle,
                task_id: None,
                progress: 0.0,
                detail: None,
                last_ts: e.ts,
            });
            entry.state = p.state;
            entry.task_id = p.task_id.clone();
            // 回到待命就把进度归零。
            // 不归零的话，干完活之后进度会一直停在 1.0 ——
            // 3D 层拿 progress 驱动高度，画面就会一直立着一根满高度的柱子，
            // 看起来像"还在跑"，其实早收工了。
            entry.progress = match p.state {
                AgentState::Idle => 0.0,
                _ => p.progress.unwrap_or(entry.progress),
            };
            entry.detail = p.detail.clone();
            entry.last_ts = e.ts;
        }

        EventBody::PlanReady(p) => {
            state.plan_order = p.task_ids.clone();
        }

        EventBody::TaskCreated(p) => {
            let t = &p.task;
            state.tasks.insert(
                t.id.clone(),
                TaskView {
                    id: t.id.clone(),
                    title: t.title.clone(),
                    state: t.state,
                    assignee: t.assignee.clone(),
                    progress: 0.0,
                    attempts: t.attempts,
                    score: None,
                    updated_at: e.ts,
                },
            );
        }

        EventBody::TaskDispatched(p) => {
            if let Some(t) = state.tasks.get_mut(&p.task_id) {
                t.state = TaskState::Dispatched;
                t.assignee = Some(p.to.clone());
                // 次数以派活动作为准，不在 rejected 里自增 ——
                // 自增会把"重做次数"当成"尝试次数"，两个概念混在一起就再也分不开
                t.attempts = p.attempt;
                t.updated_at = e.ts;
            }
        }

        EventBody::TaskUpdated(p) => {
            if let Some(t) = state.tasks.get_mut(&p.task_id) {
                if let Some(progress) = p.progress {
                    t.progress = progress;
                }
                t.updated_at = e.ts;
            }
        }

        EventBody::TaskCompleted(p) | EventBody::TaskDenied(p) => {
            if let Some(t) = state.tasks.get_mut(&p.task_id) {
                // 旧事件把拒绝写在 completed.result.denied 里。
                if p.result.denied || matches!(&e.body, EventBody::TaskDenied(_)) {
                    t.state = TaskState::Denied;
                    t.score = None;
                } else {
                    t.state = TaskState::Done;
                    t.score = p.score.or(t.score);
                }
                t.progress = 1.0;
                t.updated_at = e.ts;
            }
        }

        EventBody::TaskBlocked(p) => {
            if let Some(t) = state.tasks.get_mut(&p.task_id) {
                t.state = TaskState::Blocked;
                t.updated_at = e.ts;
            }
        }

        EventBody::TaskRejected(p) => {
            if let Some(t) = state.tasks.get_mut(&p.task_id) {
                t.state = TaskState::Rejected;
                t.score = p.score;
                t.updated_at = e.ts;
            }
        }

        EventBody::TaskFailed(p) => {
            if let Some(t) = state.tasks.get_mut(&p.task_id) {
                t.state = TaskState::Failed;
                // 失败也是"这件事结束了"：进度条不许停在 10% 上骗人
                t.progress = 1.0;
                if let Some(score) = p.score {
                    t.score = Some(score);
                }
                t.updated_at = e.ts;
            }
        }

        EventBody::AgentMessage(p) => {
            state.messages.push(MessageView {
                agent_id: p.agent_id.clone(),
                task_id: p.task_id.clone(),
                text: p.text.clone(),
                ts: e.ts,
            });
            if state.messages.len() > MAX_MESSAGES {
                let drop = state.messages.len() - MAX_MESSAGES;
                state.messages.drain(0..drop);
            }
        }

        EventBody::MemorySaved(_) => {
            state.memory_saved += 1;
        }

        EventBody::ToolCall(_) => {}

        EventBody::ApprovalRequested(p) => {
            state.approvals.insert(
                p.approval_id.clone(),
                ApprovalSlot {
                    id: p.approval_id.clone(),
                    title: p.title.clone(),
                    risk: p.risk,
                    task_id: p.task_id.clone(),
                    created_at: e.ts,
                    decision: None,
                },
            );
        }

        EventBody::ApprovalResolved(p) => {
            match state.approvals.get_mut(&p.approval_id) {
                Some(slot) => slot.decision = Some(p.decision),
                None => {
                    // resolve 出现在 request 之前 = 契约被破坏，别静默吞掉
                    state.errors.push(ReviewIssue::blocker(
                        "contract",
                        format!("approval.resolved 找不到对应请求：{}", p.approval_id),
                    ));
                }
            }
        }

        EventBody::WorkspaceSnapshot(p) => {
            state.snapshots.push(SnapshotView {
                id: p.snapshot_id.clone(),
                reason: p.reason.clone(),
                paths: p.paths.clone(),
                bytes: p.bytes,
                revertible: p.revertible,
                ts: e.ts,
            });
            if state.snapshots.len() > MAX_SNAPSHOTS {
                state.snapshots.remove(0);
            }
        }

        EventBody::WorkspaceRollback(p) => {
            state.rollbacks.push(RollbackView {
                target_run: p.target_run.clone(),
                restored: p.restored.len() as u32,
                dropped: p.dropped.len() as u32,
                skipped: p.skipped.len() as u32,
                ts: e.ts,
            });
            if state.rollbacks.len() > MAX_ROLLBACKS {
                state.rollbacks.remove(0);
            }
        }

        EventBody::ClarifyRequested(p) => {
            state.clarifications.push(ClarifyView {
                id: p.clarify_id.clone(),
                question: p.question.clone(),
                hint: p.hint.clone(),
                options: p.options.clone(),
                answer: None,
                answered: false,
                timed_out: false,
                scope: p.scope,
                ts: e.ts,
            });
            if state.clarifications.len() > MAX_CLARIFICATIONS {
                state.clarifications.remove(0);
            }
        }

        EventBody::ClarifyResolved(p) => {
            match state
                .clarifications
                .iter_mut()
                .find(|c| c.id == p.clarify_id)
            {
                Some(c) => {
                    c.answer = p.answer.clone();
                    c.answered = true;
                    c.timed_out = p.timed_out;
                }
                None => {
                    // 和审批一样：resolve 先到说明契约被破坏，别静默吞掉
                    state.errors.push(ReviewIssue::blocker(
                        "contract",
                        format!("clarify.resolved 找不到对应请求：{}", p.clarify_id),
                    ));
                }
            }
        }

        EventBody::RunCancelled(p) => {
            state.cancelled = true;
            state.cancel_reason = p.reason.clone();
            // 终态一到，还挂着的审批单和追问单都必须收起。
            // 不这么做的话，回放里会看到一张永远点不动的卡片，
            // 而人根本不知道那一轮已经结束了。
            for slot in state.approvals.values_mut() {
                if slot.decision.is_none() {
                    slot.decision = Some(ApprovalDecision::Cancelled);
                }
            }
            for c in state.clarifications.iter_mut() {
                if !c.answered {
                    c.answered = true;
                    c.timed_out = false;
                }
            }
        }

        EventBody::DeliverableSaved(p) => {
            state.deliverables.push(DeliverableView {
                run_id: p.run_id.clone(),
                path: p.path.clone(),
                bytes: p.bytes,
                sections: p.sections,
                cancelled: p.cancelled,
                ts: e.ts,
            });
        }

        EventBody::IntentVerdict(p) => {
            state.intent = Some(IntentView {
                run_id: p.run_id.clone(),
                ok: p.ok,
                verdict: p.verdict.clone(),
                reason: p.reason.clone(),
                missing: p.missing.clone(),
                ts: e.ts,
            });
        }

        EventBody::Error(p) => {
            state.error_count += 1;
            state.errors.push(ReviewIssue::blocker(
                &p.scope,
                format!("{}: {}", p.code, p.message),
            ));
        }
    }
}

/// 从头重放。用于「回放快照 == 实时快照」的一致性校验。
pub fn replay(events: &[Event]) -> BoardState {
    let mut state = BoardState::default();
    for e in events {
        reduce(&mut state, e);
    }
    state
}

impl BoardState {
    /// 稳定快照串（用于两边比对）。刻意只取逻辑字段，不含 `BTreeMap` 的容器噪声。
    pub fn fingerprint(&self) -> String {
        let tasks: Vec<String> = self
            .tasks
            .values()
            .map(|t| {
                format!(
                    "{}:{}:{:?}:{}:{:?}",
                    t.id,
                    t.state.as_str(),
                    t.assignee,
                    t.attempts,
                    t.score
                )
            })
            .collect();
        let agents: Vec<String> = self
            .agents
            .values()
            .map(|a| format!("{}:{}", a.id, a.state.as_str()))
            .collect();
        let approvals: Vec<String> = self
            .approvals
            .values()
            .map(|a| format!("{}:{:?}", a.id, a.decision))
            .collect();
        format!(
            "seq={}|tasks=[{}]|agents=[{}]|approvals=[{}]",
            self.last_seq,
            tasks.join(","),
            agents.join(","),
            approvals.join(",")
        )
    }

    pub fn all_tasks_done(&self) -> bool {
        !self.tasks.is_empty() && self.tasks.values().all(|t| t.state == TaskState::Done)
    }

    pub fn unfinished_approvals(&self) -> usize {
        self.approvals
            .values()
            .filter(|a| a.decision.is_none())
            .count()
    }

    /// 还挂着、在等人回答的追问数。UI 靠它决定要不要弹卡片。
    pub fn unanswered_clarifications(&self) -> usize {
        self.clarifications.iter().filter(|c| !c.answered).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entity::Task;
    use crate::domain::event::*;
    use crate::domain::ids::EventId;

    fn ev(seq: u64, body: EventBody) -> Event {
        Event {
            id: EventId::from_raw(format!("evt_{seq}")),
            seq,
            ts: 1000 + seq as i64,
            origin: "agent:planner".into(),
            target: None,
            correlation: RunId::from_raw("run_t"),
            causation: None,
            v: PROTOCOL_VERSION,
            body,
        }
    }

    fn task_created(seq: u64, id: &str) -> Event {
        let mut t = Task::new(&RunId::from_raw("run_t"), "标题", "目标", 1000);
        t.id = TaskId::from_raw(id);
        ev(
            seq,
            EventBody::TaskCreated(TaskCreatedPayload {
                task: t,
                rationale: None,
            }),
        )
    }

    fn dispatched(seq: u64, id: &str, attempt: u32) -> Event {
        ev(
            seq,
            EventBody::TaskDispatched(TaskDispatchedPayload {
                task_id: TaskId::from_raw(id),
                to: AgentId::from_raw("agent:researcher"),
                attempt,
                summary: "s".into(),
                acceptance: vec![],
                deadline_at: None,
                context_digest: None,
            }),
        )
    }

    #[test]
    fn attempts_come_from_dispatch_not_rejection() {
        let events = vec![
            task_created(1, "t1"),
            dispatched(2, "t1", 1),
            ev(
                3,
                EventBody::TaskRejected(TaskRejectedPayload {
                    task_id: TaskId::from_raw("t1"),
                    reason: "薄".into(),
                    issues: vec![],
                    score: Some(58.0),
                    will_retry: true,
                }),
            ),
        ];
        let b = replay(&events);
        let t = b.tasks.get(&TaskId::from_raw("t1")).expect("任务应已建档");
        assert_eq!(
            t.attempts, 1,
            "打回不该把 attempts 加一 —— 那会把尝试次数和重做次数混成一个数"
        );
        assert_eq!(t.state, TaskState::Rejected);
        assert_eq!(t.score, Some(58.0));
    }

    #[test]
    fn failed_event_is_terminal_and_clears_the_in_progress_state() {
        // 真机 R02：模型端点连不上，执行器只把错误 return 回去，事件流停在
        // dispatched，看板一直"进行中"、前端不收尾。task.failed 必须把状态落死。
        let events = vec![
            task_created(1, "t1"),
            dispatched(2, "t1", 1),
            ev(
                3,
                EventBody::TaskFailed(TaskFailedPayload {
                    task_id: TaskId::from_raw("t1"),
                    reason: "连不上模型端点".into(),
                    score: None,
                }),
            ),
        ];
        let b = replay(&events);
        let t = b.tasks.get(&TaskId::from_raw("t1")).expect("任务应已建档");
        assert_eq!(t.state, TaskState::Failed);
        assert_eq!(t.progress, 1.0);
        assert!(t.state.is_terminal());
    }

    #[test]
    fn reduce_is_idempotent_on_replay() {
        let events = vec![task_created(1, "t1"), dispatched(2, "t1", 1)];
        let once = replay(&events);
        let twice = replay(&[events.clone(), events.clone()].concat());
        assert_eq!(once.fingerprint(), twice.fingerprint());
        assert_eq!(twice.last_seq, 2);
    }

    #[test]
    fn unresolved_approval_is_visible() {
        let events = vec![ev(
            1,
            EventBody::ApprovalRequested(ApprovalRequestedPayload {
                approval_id: ApprovalId::from_raw("apv_1"),
                kind: ApprovalKind::Tool,
                risk: RiskLevel::ExternalSideEffect,
                task_id: None,
                agent_id: None,
                title: "执行 bash".into(),
                detail: "rm -rf /tmp/x".into(),
                expires_at: None,
                local_only: false,
            }),
        )];
        let b = replay(&events);
        assert_eq!(b.unfinished_approvals(), 1);
    }

    fn verdict(seq: u64, ok: Option<bool>, label: &str) -> Event {
        ev(
            seq,
            EventBody::IntentVerdict(IntentVerdictPayload {
                run_id: RunId::from_raw("run_t"),
                ok,
                verdict: label.into(),
                reason: "测".into(),
                missing: vec!["缺一样".into()],
                verifier: "llm".into(),
                duration_ms: 1200,
                gap_task_id: None,
            }),
        )
    }

    #[test]
    fn intent_keeps_the_latest_verdict_and_unknown_is_not_a_pass() {
        let unknown = replay(&[verdict(1, None, "unknown")]);
        let v = unknown.intent.expect("未判定也要留痕");
        assert_eq!(v.ok, None, "未判定不许当通过");
        assert_eq!(v.verdict, "unknown");

        // 重判以最新为准：一轮只有一个结论，别攒成列表让 UI 去猜用哪条
        let latest = replay(&[
            verdict(1, Some(false), "gap"),
            verdict(2, Some(true), "met"),
        ]);
        assert_eq!(latest.intent.unwrap().ok, Some(true));
    }
}
