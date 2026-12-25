//! 拆任务。
//!
//! 契约：Planner **只负责出任务图**，不执行、不验收。
//! 产出必须是可序列化的纯数据 —— 这样任务图能落库、能在 3D 层画出来、
//! 也能在沙箱里回放（L4 护栏的前提）。
//!
//! 真实实现换成「LLM + JSON schema 强约束 + 校验失败重试」，接口不变。

use futures::future::BoxFuture;

use crate::core::memory::MemoryDraft;
use crate::domain::entity::{AcceptanceCriteria, AcceptanceCriterion, AgentId};
use crate::domain::ids::RunId;

#[derive(Debug, Clone, PartialEq)]
pub struct TaskDraft {
    /// 图内唯一键，只在 Planner 内部有效，落库前换成 `TaskId`
    pub key: String,
    pub title: String,
    pub goal: String,
    pub assignee: AgentId,
    pub acceptance: AcceptanceCriteria,
    /// 依赖哪些 draft 的 key；空 = 可立即开工
    pub deps: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanDraft {
    pub rationale: String,
    pub tasks: Vec<TaskDraft>,
    /// 这一轮该写进长期事实层的东西。
    ///
    /// **为什么挂在任务图上而不是给主助理配一个 `memory_write` 工具**：
    /// 主助理的产出是一张图（JSON），它没有工具循环。硬给它挂工具，等于
    /// 把"拆解"和"执行"揉成一个既不会拆也不会干的四不像。挂在 plan 上，
    /// 写入时机和任务派发是同一个检查点，失败也只影响记忆、不影响干活。
    pub remember: Vec<MemoryDraft>,
}

impl PlanDraft {
    /// 图本身是否合法：key 不重复、依赖都存在、**没有环**。
    ///
    /// 这三件事必须在派活之前查，不能等调度器转不出来才发现 ——
    /// 到那时候事件已经发出去一半，"半张图"是最难收拾的状态。
    pub fn validate(&self) -> Result<(), String> {
        if self.tasks.is_empty() {
            return Err("任务图为空".into());
        }
        let mut keys = std::collections::HashSet::new();
        for t in &self.tasks {
            if !keys.insert(t.key.as_str()) {
                return Err(format!("key 重复：{}", t.key));
            }
            if t.goal.trim().is_empty() {
                return Err(format!("任务 {} 没有目标", t.key));
            }
        }
        for t in &self.tasks {
            for d in &t.deps {
                if !keys.contains(d.as_str()) {
                    return Err(format!("任务 {} 依赖了不存在的 key：{d}", t.key));
                }
                if d == &t.key {
                    return Err(format!("任务 {} 依赖了自己", t.key));
                }
            }
        }
        // DFS 找环
        let mut state: std::collections::HashMap<&str, u8> = std::collections::HashMap::new();
        fn dfs<'a>(
            k: &'a str,
            map: &'a std::collections::HashMap<&'a str, &'a TaskDraft>,
            state: &mut std::collections::HashMap<&'a str, u8>,
        ) -> Result<(), String> {
            match state.get(k).copied().unwrap_or(0) {
                1 => return Err(format!("任务图有环，卡在 {k}")),
                2 => return Ok(()),
                _ => {}
            }
            state.insert(k, 1);
            if let Some(t) = map.get(k) {
                for d in &t.deps {
                    dfs(d, map, state)?;
                }
            }
            state.insert(k, 2);
            Ok(())
        }
        let map: std::collections::HashMap<&str, &TaskDraft> =
            self.tasks.iter().map(|t| (t.key.as_str(), t)).collect();
        for t in &self.tasks {
            dfs(&t.key, &map, &mut state)?;
        }
        Ok(())
    }

    /// 拓扑分层：每层内的任务互不依赖，可以并行；层与层之间严格串行。
    /// 调度器按层派活，不需要每轮重算依赖。
    pub fn waves(&self) -> Result<Vec<Vec<&TaskDraft>>, String> {
        self.validate()?;
        let map: std::collections::HashMap<&str, &TaskDraft> =
            self.tasks.iter().map(|t| (t.key.as_str(), t)).collect();
        let mut done: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut waves = Vec::new();
        while done.len() < map.len() {
            let layer: Vec<&TaskDraft> = self
                .tasks
                .iter()
                .filter(|t| !done.contains(t.key.as_str()))
                .filter(|t| t.deps.iter().all(|d| done.contains(d.as_str())))
                .collect();
            if layer.is_empty() {
                return Err("拓扑分层卡住：剩下的任务互相等待（图里有环）".into());
            }
            for t in &layer {
                done.insert(t.key.as_str());
            }
            waves.push(layer);
        }
        Ok(waves)
    }
}

/// 拆解器的产出只有两种：要么给一张图，要么先问一句。
///
/// 为什么用枚举而不是 `PlanDraft { question: Option<String>, tasks: Vec<TaskDraft> }`：
/// 后者的类型允许"既问又拆"和"既不问也不拆"这两个非法状态存在，而它们在运行时
/// 只能靠 `if tasks.is_empty()` 去猜。猜错的代价是——用户收到一张空看板，
/// 或者在一个已经被默默假设过的问题上被追问第二次。
#[derive(Debug, Clone, PartialEq)]
pub enum PlanStep {
    Ask(AskRequest),
    Tasks(PlanDraft),
}

impl PlanStep {
    pub fn into_tasks(self) -> Option<PlanDraft> {
        match self {
            PlanStep::Tasks(d) => Some(d),
            PlanStep::Ask(_) => None,
        }
    }
}

/// 一次追问。`question` 必须是**一个能一句话回答的问题**，
/// 而不是"请补充一下需求"这种把活又推回给人的话。
#[derive(Debug, Clone, PartialEq)]
pub struct AskRequest {
    pub question: String,
    /// 为什么要问。没有它，用户看到的就是一句没头没脑的提问
    pub hint: Option<String>,
    /// 预置选项，空 = 自由输入
    pub options: Vec<String>,
}

/// 同一会话里已经发生过的一轮。给拆解器看的是**结论**，不是过程。
#[derive(Debug, Clone, PartialEq)]
pub struct PriorTurn {
    pub input: String,
    /// 那一轮的最终汇报（攒不出来时是空串，planner 会照实标注"没给出结论"）
    pub outcome: String,
}

pub struct PlanContext {
    pub run_id: RunId,
    pub now: i64,
    /// 同会话的最近几轮（旧 → 新）。为空 = 这是一轮独立任务。
    pub history: Vec<PriorTurn>,
    /// 跨会话的经验（项目级，旧 → 新）。和 history 分开：
    /// history 是"我们刚才聊了什么"，lessons 是"以前踩过什么坑"。
    pub lessons: Vec<String>,
    /// 当前项目自己的长期事实（已渲染成 prompt 段落）。空 = 没选项目或没有项目事实。
    pub project_facts: String,
    /// 当前项目名（工作区相对路径）。空 = 没选项目，或用户就在根上干活。
    /// 部门白名单靠它判断"这个部门能不能接本项目"。
    pub project: Option<String>,
    /// 拆解前的只读侦察（已渲染成 prompt 段落）。空 = 没挂侦察 / 没采到。
    ///
    /// 它进**用户消息**而不是 system prompt：每轮的现场都不同，混进 system
    /// 会让 prompt 缓存失效，也会让"按 system 路由"的 fakellm 与自检失灵。
    pub recon: String,
}

pub trait Planner: Send + Sync {
    fn plan<'a>(
        &'a self,
        user_input: &'a str,
        ctx: &'a PlanContext,
    ) -> BoxFuture<'a, Result<PlanStep, PlanError>>;
}

#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("拆任务失败：{0}")]
    Failed(String),
    #[error("LLM 返回的 JSON 不合契约（已重试 {attempts} 次）：{detail}")]
    BadSchema { detail: String, attempts: u32 },
}

/* ================================================================== *
 * 演示用 Planner
 * ================================================================== */

/// 固定拆成 4 个任务，两个根节点并行 —— 用来验证"真并行"而不只是"顺序跑完"。
///
/// 故意让 research 的硬标准（≥3 个产出物）和 draft 的软标准都不容易一次过，
/// 这样打回链路在演示里一定会被走到，不会出现"看着跑通了其实没测过打回"。
///
/// **按位次派人，不按名字**：岗位表是用户可改的（`core::team`），
/// 写死 "researcher" 会在改完分工之后全部落空 —— 表现为"没有可用的执行器"，
/// 而真正的原因只是演示引擎还在找那个不存在的岗位。
pub struct MockPlanner {
    agents: Vec<AgentId>,
}

impl Default for MockPlanner {
    fn default() -> Self {
        MockPlanner { agents: Vec::new() }
    }
}

impl MockPlanner {
    pub fn new(agents: Vec<AgentId>) -> Self {
        MockPlanner { agents }
    }

    /// 第 i 位。人不够时不 panic —— 演示引擎不该在"团队只剩两位"时把界面炸掉。
    fn at(&self, i: usize) -> AgentId {
        self.agents
            .get(i)
            .cloned()
            .or_else(|| self.agents.last().cloned())
            .unwrap_or_else(|| AgentId::from_raw("worker"))
    }

    fn enough(&self, n: usize) -> bool {
        self.agents.len() >= n
    }
}

impl Planner for MockPlanner {
    fn plan<'a>(
        &'a self,
        user_input: &'a str,
        _ctx: &'a PlanContext,
    ) -> BoxFuture<'a, Result<PlanStep, PlanError>> {
        Box::pin(async move {
            let q: String = user_input.split_whitespace().collect::<Vec<_>>().join(" ");
            let q: String = q.chars().take(24).collect();

            let mut tasks = vec![TaskDraft {
                key: "research".into(),
                title: "取证：市场数据".into(),
                goal: format!("围绕「{q}」查证 2026 年市场规模与主要玩家，给出来源链接"),
                assignee: self.at(0),
                deps: vec![],
                acceptance: vec![
                    AcceptanceCriterion::hard("r1", "minItems:3"),
                    AcceptanceCriterion::soft(
                        "r2",
                        "区分一级/二级市场，标清数据口径与统计时点",
                        2.0,
                    ),
                ],
            }];

            // 人不够就少拆一段：演示引擎的剧本长度跟着团队规模走，
            // 而不是拆出一张谁都不认识的派工单。
            // 3 位起才值得多拆一路并行取证；2 位就只留「取证 → 成稿」。
            let has_benchmark = self.enough(3);
            if has_benchmark {
                tasks.push(TaskDraft {
                    key: "benchmark".into(),
                    title: "取证：横向对比".into(),
                    goal: format!("对比「{q}」相关的 2 个头部案例，给出可比较的维度"),
                    assignee: self.at(1),
                    deps: vec![],
                    acceptance: vec![
                        AcceptanceCriterion::hard("b1", "minItems:2"),
                        AcceptanceCriterion::soft("b2", "对比维度一致，不是各说各话", 1.0),
                    ],
                });
            }

            let mut draft_deps = vec!["research".to_string()];
            if has_benchmark {
                draft_deps.push("benchmark".into());
            }
            tasks.push(TaskDraft {
                key: "draft".into(),
                title: "成稿：简报正文".into(),
                goal: "把取证材料合成一份 3 段式简报：现状 / 案例 / 判断".into(),
                // 成稿落给第 0 位（默认团队里是文件助手）：写手已并进文件岗，
                // 成稿要写盘，派给手上有 fs.write 的人。
                assignee: self.at(0),
                deps: draft_deps,
                acceptance: vec![
                    AcceptanceCriterion::soft(
                        "d1",
                        "包含现状、案例、判断三部分，且结论有数据支撑",
                        2.0,
                    ),
                    AcceptanceCriterion::soft("d2", "语言克制，不用「颠覆」「革命性」这类词", 1.0),
                ],
            });

            if self.enough(4) {
                tasks.push(TaskDraft {
                    key: "factcheck".into(),
                    title: "事实核对".into(),
                    goal: "逐条核对正文中的数字与来源，标出无法核实项".into(),
                    assignee: self.at(3),
                    deps: vec!["draft".into()],
                    acceptance: vec![
                        AcceptanceCriterion::hard("f1", "containsAll:来源|口径"),
                        AcceptanceCriterion::soft(
                            "f2",
                            "至少指出一处不确定性，不要通篇「已核实」",
                            1.0,
                        ),
                    ],
                });
            }

            Ok(PlanStep::Tasks(PlanDraft {
                rationale: format!(
                    "先并行取证（{q}），再串稿，最后事实核对。\
                     取证与写作分离，避免一个人既找料又编故事。"
                ),
                tasks,
                remember: Vec::new(),
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(key: &str, deps: &[&str]) -> TaskDraft {
        TaskDraft {
            key: key.into(),
            title: key.into(),
            goal: "g".into(),
            assignee: AgentId::from_raw("a"),
            acceptance: vec![],
            deps: deps.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn plan(tasks: Vec<TaskDraft>) -> PlanDraft {
        PlanDraft {
            rationale: "r".into(),
            tasks,
            remember: Vec::new(),
        }
    }

    #[test]
    fn cycle_is_rejected_before_dispatch() {
        let p = plan(vec![draft("a", &["b"]), draft("b", &["a"])]);
        let err = p.validate().unwrap_err();
        assert!(err.contains("环"), "{err}");
    }

    #[test]
    fn dangling_dependency_is_rejected() {
        let p = plan(vec![draft("a", &["ghost"])]);
        assert!(p.validate().unwrap_err().contains("不存在"));
    }

    #[test]
    fn duplicate_key_is_rejected() {
        let p = plan(vec![draft("a", &[]), draft("a", &[])]);
        assert!(p.validate().unwrap_err().contains("重复"));
    }

    #[test]
    fn waves_group_parallel_tasks_together() {
        //  a   b
        //   \ /
        //    c
        let p = plan(vec![
            draft("a", &[]),
            draft("b", &[]),
            draft("c", &["a", "b"]),
        ]);
        let waves = p.waves().unwrap();
        assert_eq!(waves.len(), 2);
        assert_eq!(
            waves[0].len(),
            2,
            "两个根任务必须在同一波次，否则等于没并行"
        );
        assert_eq!(waves[1][0].key, "c");
    }

    #[test]
    fn mock_planner_produces_valid_graph() {
        let four: Vec<AgentId> = ["files", "browser", "writer", "runner"]
            .iter()
            .map(|s| AgentId::from_raw(*s))
            .collect();
        let p = futures::executor::block_on(MockPlanner::new(four).plan(
            "查 2026 年 AI 融资数据",
            &PlanContext {
                run_id: RunId::from_raw("r"),
                now: 0,
                history: Vec::new(),
                lessons: Vec::new(),
                project_facts: String::new(),
                project: None,
                recon: String::new(),
            },
        ))
        .unwrap();
        let p = p.into_tasks().expect("演示拆解器不该要求追问");
        assert!(p.validate().is_ok());
        assert_eq!(p.waves().unwrap().len(), 3);
        // 派人必须落在给它的名单里 —— 否则编排器找不到执行器，整轮直接失败
        assert_eq!(p.tasks[0].assignee.as_str(), "files");
        // 成稿派给第 0 位（写手并进了文件岗，成稿要写盘）
        assert_eq!(p.tasks[2].assignee.as_str(), "files");
    }

    #[test]
    fn mock_planner_shrinks_the_script_when_the_team_is_small() {
        // 只剩两位时不该拆出四个任务（其中两个没人接）
        let two: Vec<AgentId> = ["files", "writer"]
            .iter()
            .map(|s| AgentId::from_raw(*s))
            .collect();
        let p = futures::executor::block_on(MockPlanner::new(two).plan(
            "随便",
            &PlanContext {
                run_id: RunId::from_raw("r"),
                now: 0,
                history: Vec::new(),
                lessons: Vec::new(),
                project_facts: String::new(),
                project: None,
                recon: String::new(),
            },
        ))
        .unwrap();
        let p = p.into_tasks().unwrap();
        assert_eq!(p.tasks.len(), 2, "剩两位就只拆取证+成稿");
        assert!(p.validate().is_ok());
        assert_eq!(p.tasks[1].assignee.as_str(), "files");
    }
}


