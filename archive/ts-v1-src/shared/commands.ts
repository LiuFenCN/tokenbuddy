/**
 * 命令通道 —— 你 → 主助理。
 *
 * 与事件通道**完全分离**：
 *   命令（Command）：请求式的，有 requestId 期待 ack，可以失败。
 *   事件（Event） ：播报式的，只追加、不回答、不可撤销。
 *
 * 为什么必须分开：事件是"事实"（已经发生的），命令是"意图"（可能被拒绝）。
 * 混在一个通道里，UI 一旦回写就会被 Agent 当成事实，状态立刻失真。
 */
import type { AcceptanceCriteria, RunId, TaskId } from './entities.ts';

export const COMMAND_VERSION = 1 as const;

export interface UserSayCommand {
  type: 'user.say';
  requestId: string;
  text: string;
  /** 语音输入时带上，便于把 STT 原文与修正文本分开存 */
  source?: 'text' | 'stt';
  attachments?: Array<{ label: string; value: string }>;
}

export interface UserCancelCommand {
  type: 'user.cancel';
  requestId: string;
  runId?: RunId;
  taskId?: TaskId;
  /** 默认 true：取消会连带终止子 Agent 的在途工具调用 */
  cascade?: boolean;
}

export interface UserApproveCommand {
  type: 'user.approve';
  requestId: string;
  approvalId: string;
  /** 可附条件："只批准这一次" / "本 run 内同类都放行" */
  grant?: 'once' | 'run' | 'session';
}

export interface UserRejectCommand {
  type: 'user.reject';
  requestId: string;
  approvalId: string;
  reason?: string;
}

export interface UserRetryCommand {
  type: 'user.retry';
  requestId: string;
  taskId: TaskId;
  /** 附加人工意见，随打回意见一起回传给子 Agent */
  hint?: string;
}

/** 显式验收（主助理自动验收之外的人工兜底） */
export interface UserReviewCommand {
  type: 'user.review';
  requestId: string;
  taskId: TaskId;
  verdict: 'pass' | 'fail';
  acceptance?: AcceptanceCriteria;
  issues?: string[];
}

export interface UserMemoryCommand {
  type: 'user.memory';
  requestId: string;
  op: 'save' | 'forget' | 'pin';
  memoryId?: string;
  text?: string;
}

/** 打断：让它停下手上的事听我说 */
export interface UserInterruptCommand {
  type: 'user.interrupt';
  requestId: string;
  runId?: RunId;
  reason?: string;
}

export type Command =
  | UserSayCommand
  | UserCancelCommand
  | UserApproveCommand
  | UserRejectCommand
  | UserRetryCommand
  | UserReviewCommand
  | UserMemoryCommand
  | UserInterruptCommand;

export type CommandType = Command['type'];

export interface CommandAck {
  requestId: string;
  ok: boolean;
  /** 失败原因：'rejected_by_policy' | 'unknown_task' | 'busy' ... */
  code?: string;
  message?: string;
  runId?: RunId;
}
