/**
 * 拆任务。
 *
 * 契约：Planner 只负责"出任务图"，不负责执行、不负责验收。
 * 产出必须是可序列化的纯数据 —— 这样任务图能直接落库、能在 3D 层画出来、
 * 也能在沙箱里回放（L4 护栏的前提）。
 *
 * 真实实现换成"LLM + JSON schema 强约束 + 校验失败重试"，接口不变。
 */
import { asAgentId, type AcceptanceCriteria, type AgentId, type RunId } from '../shared/entities.ts';

export interface TaskDraft {
  /** 图内唯一键，只在 Planner 内部有效，落库前换成 TaskId */
  key: string;
  title: string;
  goal: string;
  assignee: AgentId;
  acceptance: AcceptanceCriteria;
  /** 依赖哪些 draft 的 key；空数组 = 可立即开工 */
  deps: string[];
}

export interface PlanDraft {
  rationale: string;
  tasks: TaskDraft[];
}

export interface PlanContext {
  runId: RunId;
  now: number;
}

export interface Planner {
  plan(userInput: string, ctx: PlanContext): Promise<PlanDraft>;
}

/**
 * 演示用 Planner。固定拆成 4 个任务，两个根节点并行。
 * 故意让"研究员"的硬标准和"写手"的软标准都不容易一次过 —— 用来验证打回链路。
 */
export class MockPlanner implements Planner {
  async plan(userInput: string): Promise<PlanDraft> {
    const q = userInput.replace(/\s+/g, ' ').slice(0, 24);
    return {
      rationale: `先并行取证（${q}），再串稿，最后事实核对。取证与写作分离，避免一个人既找料又编故事。`,
      tasks: [
        {
          key: 'research',
          title: '取证：市场数据',
          goal: `围绕「${q}」查证 2026 年市场规模与主要玩家，给出来源链接`,
          assignee: asAgentId('researcher'),
          deps: [],
          acceptance: [
            { id: 'r1', kind: 'hard', check: 'minItems:3', required: true },
            { id: 'r2', kind: 'soft', check: '区分一级/二级市场，标清数据口径与统计时点', weight: 2 },
          ],
        },
        {
          key: 'benchmark',
          title: '取证：横向对比',
          goal: `对比「${q}」相关的 2 个头部案例，给出可比较的维度`,
          assignee: asAgentId('scout2'),
          deps: [],
          acceptance: [
            { id: 'b1', kind: 'hard', check: 'minItems:2', required: true },
            { id: 'b2', kind: 'soft', check: '对比维度一致，不是各说各话', weight: 1 },
          ],
        },
        {
          key: 'draft',
          title: '成稿：简报正文',
          goal: '把两组取证材料合成一份 3 段式简报：现状 / 案例 / 判断',
          assignee: asAgentId('writer'),
          deps: ['research', 'benchmark'],
          acceptance: [
            { id: 'd1', kind: 'soft', check: '包含现状、案例、判断三部分，且结论有数据支撑', weight: 2 },
            { id: 'd2', kind: 'soft', check: '语言克制，不用"颠覆""革命性"这类词', weight: 1 },
          ],
        },
        {
          key: 'factcheck',
          title: '事实核对',
          goal: '逐条核对正文中的数字与来源，标出无法核实项',
          assignee: asAgentId('checker'),
          deps: ['draft'],
          acceptance: [
            { id: 'f1', kind: 'hard', check: 'containsAll:来源|口径', required: true },
            { id: 'f2', kind: 'soft', check: '至少指出一处不确定性，不要通篇"已核实"', weight: 1 },
          ],
        },
      ],
    };
  }
}
