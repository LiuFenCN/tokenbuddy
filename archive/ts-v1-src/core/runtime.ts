/**
 * 子 Agent 运行时契约。
 *
 * 编排层只认这个接口 —— pi、自研循环、测试用的 mock 都是它的实现。
 * 换实现不动编排层，这是"换模型不动 UI 逻辑"那条铁律在代码里的落点。
 */
import type { ReviewIssue, RiskLevel, RunId, Task, TaskResult } from '../shared/entities.ts';
import type { ScopedEmit } from './bus.ts';

export interface ApprovalRequest {
  kind: 'tool' | 'policy';
  risk: RiskLevel;
  title: string;
  detail: string;
  /** 超时自动拒绝，别让人不在的时候卡死 */
  expiresAt?: number;
}

export interface RunCtx {
  runId: RunId;
  task: Task;
  /** 第几次尝试，从 1 开始 */
  attempt: number;
  /** 已绑定 run/origin 的发射器，运行时自己发 agent.message / tool.call */
  emit: ScopedEmit;
  signal: AbortSignal;
  /** 打回意见（redo 时非空），必须回传给模型，不要重头来 */
  feedback: ReviewIssue[];
  /** 高风险动作走这里，返回 true 才放行 */
  requestApproval(req: ApprovalRequest): Promise<boolean>;
}

export interface AgentRuntime {
  readonly id: string;
  run(ctx: RunCtx): Promise<TaskResult>;
}
