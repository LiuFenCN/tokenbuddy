//! 不调模型的执行器。存在的意义只有一个：**把状态机跑穿**。
//!
//! 在接真实模型之前，打回、重试、审批、汇总这四条链路全靠它被自动测试覆盖。
//! 如果等接上 LLM 才发现"打回后 attempts 算错了"，那时代码里已经混进了网络、
//! 超时、重试三种不确定性，定位成本是现在的十倍。
//!
//! 故意让第一版交不合格的活：research 少交一份产出物、draft 只有提纲。
//! 这不是偷懒，是因为**没被打回过的验收流程，等于没验证过**。

use std::time::Duration;

use futures::future::BoxFuture;

use crate::domain::entity::{AgentState, Artifact, RiskLevel, TaskResult};
use crate::domain::event::ApprovalKind;
use crate::domain::event::ToolCallPhase;
use crate::runtime::{AgentRuntime, RunRequest, RuntimeError};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    /// 查市场规模，第一版会少交一份来源
    Research,
    /// 横向对比，一次过
    Scout,
    /// 写正文，第一版只有提纲；第二版会落盘（触发审批）
    Write,
    /// 事实核对，一次过
    Check,
}

pub struct MockRuntime {
    id: String,
    profile: Profile,
    delay_ms: u64,
}

impl MockRuntime {
    pub fn new(id: &str, profile: Profile) -> Self {
        MockRuntime {
            id: id.to_string(),
            profile,
            delay_ms: 40,
        }
    }

    /// 调快/调慢，演示时用。设 0 会让"并行"在日志里看起来像串行，反而不直观。
    pub fn with_delay(mut self, ms: u64) -> Self {
        self.delay_ms = ms;
        self
    }

    async fn pause(&self) {
        if self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
    }
}

impl AgentRuntime for MockRuntime {
    fn id(&self) -> &str {
        &self.id
    }

    fn run<'a>(&'a self, req: RunRequest<'a>) -> BoxFuture<'a, Result<TaskResult, RuntimeError>> {
        Box::pin(async move {
            let emit = req.emit;
            let first_attempt = req.attempt == 1;
            // 剧本跟**任务**走，不跟岗位槽位：岗位表是用户可改的
            //（写手并进了文件助手），成稿落在谁头上就该演谁 ——
            // 否则默认三人团队里没人触发"写盘审批"，整条链路白测。
            let profile = if req.task.title.contains("成稿") {
                Profile::Write
            } else {
                self.profile
            };

            emit.status(AgentState::Thinking, Some("理解任务与验收标准"), None)?;
            self.pause().await;

            // 检索：只读工具，自动放行，不需要审批
            let tid = emit.tool_begin("web.search", RiskLevel::Read)?;
            emit.status(AgentState::Working, Some("正在检索数据源"), Some(0.3))?;
            self.pause().await;
            emit.tool_end(
                &tid,
                "web.search",
                RiskLevel::Read,
                ToolCallPhase::End,
                true,
                self.delay_ms,
            )?;
            emit.progress(0.6, Some("已取回 12 条候选"))?;

            // 只有「写正文 + 不是第一版」才落盘：这样第二次尝试才会触发审批，
            // 从而证明审批链路在重试之后依然成对
            if profile == Profile::Write && !first_attempt {
                let decision = emit
                    .ask_approval(
                        ApprovalKind::Tool,
                        RiskLevel::LocalWrite,
                        "写入简报草稿",
                        "即将写 data/drafts/brief.md（本地写）",
                        None,
                        None,
                    )
                    .await?;
                // 只有"批准"能往下走。原来写成 `== Denied` 时，Expired / Cancelled
                // 会一路落到真正的写盘上 —— 审批等于形同虚设。
                if decision != crate::domain::event::ApprovalDecision::Approved {
                    return Err(RuntimeError::Denied("写入草稿未获批准".into()));
                }
                let tid = emit.tool_begin("file.write", RiskLevel::LocalWrite)?;
                self.pause().await;
                emit.tool_end(
                    &tid,
                    "file.write",
                    RiskLevel::LocalWrite,
                    ToolCallPhase::End,
                    true,
                    self.delay_ms,
                )?;
            }

            emit.progress(0.9, Some("整理结论"))?;
            self.pause().await;

            let mut result = self.produce(req.attempt, &req.task.title);
            result.cost_usd = Some(0.0045);
            result.tokens_in = Some(1_200);
            result.tokens_out = Some(600);
            emit.message(&result.summary, true)?;
            emit.status(AgentState::Done, Some("交付"), Some(1.0))?;
            // 干完**不**回 idle。
            // 看板的职责是"把结果留在画面上"，不是"恢复原状"：一回 idle，
            // 整轮跑完的瞬间所有工位一起变灰，用户看到的是"场景挂了"而不是"活干完了"。
            // 下一次派活时 orchestrator 先发 thinking，状态会被自然顶掉。

            Ok(result)
        })
    }
}

impl MockRuntime {
    fn produce(&self, attempt: u32, title: &str) -> TaskResult {
        let long_para = |topic: &str| {
            format!(
                "{topic}：本段用于证明内容不是提纲。一级市场口径按季度成交额统计，\
                 二级市场按流通市值与换手率折算，两者不可直接相加。数据来自公开披露，\
                 统计时点为 2026 年 Q3 末。样本覆盖 12 家头部厂商，剔除并购口径不一致的部分。\
                 结论：增速较去年放缓，但集中度上升，头部三家的份额合计超过六成。"
            )
        };

        // 剧本按任务内容选（成稿 → Write），与 run 里的审批分支同一套规则
        let profile = if title.contains("成稿") {
            Profile::Write
        } else {
            self.profile
        };
        match profile {
            Profile::Research => {
                let mut r = TaskResult::new(format!("{title}：取得市场规模与主要玩家数据"));
                r = r.with_artifact(Artifact::url("来源A", "https://a.example/market-2026"));
                r = r.with_artifact(Artifact::url("来源B", "https://b.example/share"));
                if attempt >= 2 {
                    // 第一版只交 2 份，硬校验 minItems:3 会拦下它 —— 这是刻意的
                    r = r.with_artifact(Artifact::url("来源C", "https://c.example/players"));
                    r.summary = long_para("市场规模");
                }
                r
            }

            Profile::Scout => {
                let mut r = TaskResult::new(format!("{title}：两家头部案例对比"));
                r = r.with_artifact(Artifact::url("案例甲", "https://a.example/case-1"));
                r = r.with_artifact(Artifact::url("案例乙", "https://b.example/case-2"));
                r.summary = long_para("横向对比");
                r
            }

            Profile::Write => {
                if attempt == 1 {
                    // 又短又空手 → 软校验判"提纲"（58 分）
                    TaskResult::new("现状：增长。案例：两家。判断：谨慎乐观。")
                } else {
                    TaskResult::new(format!(
                        "{}\n\n{}\n\n{}",
                        long_para("现状"),
                        long_para("案例"),
                        long_para("判断")
                    ))
                    .with_artifact(Artifact::text("简报正文", "data/drafts/brief.md"))
                }
            }

            Profile::Check => {
                let mut r = TaskResult::new(
                    "逐条核对完成：数字与来源均已标注口径，其中一处第三方口径无法核实。",
                );
                r = r.with_artifact(Artifact::text(
                    "核对清单",
                    "已核对 9 项，1 项存疑（竞品份额口径不一致）",
                ));
                r
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::EventBus;
    use crate::domain::entity::{AgentId, Task, TaskId};
    use crate::domain::ids::RunId;
    use crate::runtime::{AutoApproveBroker, Emitter};
    use crate::store::MemStore;
    use std::sync::Arc;

    fn harness(profile: Profile, attempt: u32) -> (Vec<crate::domain::event::Event>, TaskResult) {
        let bus = Arc::new(EventBus::new(Box::new(MemStore::new())));
        let run = RunId::from_raw("run_1");
        let agent = AgentId::from_raw("agent:writer");
        // 标题用中性词：harness 要按传入的 profile 演戏，
        // 标题含「成稿」会触发任务感知剧本，盖掉 profile 参数
        let mut task = Task::new(&run, "取证", "查证材料", 0);
        task.id = TaskId::from_raw("t_1");

        let emit = Emitter::new(
            bus.clone(),
            run.clone(),
            agent.clone(),
            task.id.clone(),
            Arc::new(AutoApproveBroker),
        );
        let rt = MockRuntime::new("writer", profile).with_delay(0);
        let result = futures::executor::block_on(rt.run(RunRequest {
            task: &task,
            attempt,
            emit: &emit,
            prior_issues: &[],
            teammates: &[],
            skills: &[],
            history: &[],
            project: None,
            project_facts: "",
            cancel: &crate::core::cancel::CancelToken::never(),
            session: None,
            plan: None,
        }))
        .unwrap();
        (bus.events_of(&run).unwrap(), result)
    }

    #[test]
    fn research_first_attempt_misses_one_artifact() {
        let (_, r) = harness(Profile::Research, 1);
        assert_eq!(
            r.artifacts.len(),
            2,
            "第一版必须少交，否则演示走不到打回链路"
        );
        let (_, r2) = harness(Profile::Research, 2);
        assert_eq!(r2.artifacts.len(), 3);
    }

    #[test]
    fn write_second_attempt_asks_for_approval_exactly_once() {
        let (events, _) = harness(Profile::Write, 2);
        let asked = events
            .iter()
            .filter(|e| e.kind() == "approval.requested")
            .count();
        let resolved = events
            .iter()
            .filter(|e| e.kind() == "approval.resolved")
            .count();
        assert_eq!(asked, 1);
        assert_eq!(
            resolved, 1,
            "request 与 resolve 必须成对，否则 UI 弹窗永远关不掉"
        );
    }

    #[test]
    fn first_attempt_never_triggers_approval() {
        // 第一次就审批会让"重试才落盘"这条设计失效，演示也看不出差别
        let (events, _) = harness(Profile::Write, 1);
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind() == "approval.requested")
                .count(),
            0
        );
    }

    #[test]
    fn run_ends_on_done_not_idle() {
        // 停留在 Done 是刻意的：看板要把"这活干完了"留在画面上。
        // 回 idle 会让整轮结束时所有工位同时变灰，看起来像程序挂了。
        let (events, _) = harness(Profile::Check, 1);
        let last_status = events
            .iter()
            .filter(|e| e.kind() == "agent.status")
            .next_back()
            .expect("应有状态事件");
        match &last_status.body {
            crate::domain::event::EventBody::AgentStatus(p) => {
                assert_eq!(p.state, AgentState::Done, "跑完应停留在 Done");
            }
            _ => unreachable!(),
        }
    }
}
