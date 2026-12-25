/**
 * 事件 → store 的唯一归约函数。
 *
 * 3D 层不许自己算状态：所有画面数据都来自这里产出的 BoardState。
 * 这样"换 UI 不动 Agent 逻辑"才成立——UI 换成 Godot 也只是换个消费者。
 */
import type { AgentId, AgentState, TaskId, TaskState } from './entities.ts';
import { MAX_ATTEMPTS, type AppEvent, type EventOf } from './events.ts';

export interface AgentSlot {
  id: AgentId;
  state: AgentState;
  currentTaskId?: TaskId;
  progress: number;
  detail?: string;
  /** 最近一次状态变化时间，用于动画冷却 */
  changedAt: number;
}

export interface TaskSlot {
  id: TaskId;
  title: string;
  state: TaskState;
  assignee?: AgentId;
  progress: number;
  attempts: number;
  score?: number;
  issues: string[];
  createdAt: number;
  updatedAt: number;
}

export interface ApprovalSlot {
  id: string;
  title: string;
  risk: string;
  createdAt: number;
  expiresAt?: number;
  decision?: 'approved' | 'denied' | 'expired';
}

export interface BoardState {
  runId?: string;
  agents: Record<string, AgentSlot>;
  tasks: Record<string, TaskSlot>;
  /** 拓扑顺序：planning 产出后固定，UI 直接按序摆位 */
  taskOrder: TaskId[];
  edges: Array<[TaskId, TaskId]>;
  approvals: Record<string, ApprovalSlot>;
  /** 最近 N 条消息，给字幕/日志面板 */
  feed: Array<{ id: string; agentId: string; text: string; ts: number }>;
  errors: Array<{ scope: string; message: string; ts: number }>;
  lastSeq: number;
  /** 需要人工介入（尝试次数超阈值）的任务 */
  needsHuman: TaskId[];
}

export const emptyBoard = (): BoardState => ({
  agents: {},
  tasks: {},
  taskOrder: [],
  edges: [],
  approvals: {},
  feed: [],
  errors: [],
  lastSeq: -1,
  needsHuman: [],
});

const FEED_LIMIT = 200;
const ERROR_LIMIT = 50;

function ensureAgent(s: BoardState, id: AgentId): AgentSlot {
  return (s.agents[id] ??= {
    id,
    state: 'idle',
    progress: 0,
    changedAt: 0,
  });
}

/**
 * 纯函数归约：返回同一对象（就地改）还是新对象由调用方决定。
 * 这里选择就地改 + Zustand 手动通知，避免每帧深拷贝拖垮 R3F。
 */
export function reduceBoard(state: BoardState, e: AppEvent): BoardState {
  // 幂等保护：回放/重连时重复事件不重复应用
  if (e.seq <= state.lastSeq) return state;

  // 当前 run 由事件自己带出来，不需要额外的 run.started 事件
  if (!state.runId) state.runId = e.correlation;

  switch (e.type) {
    case 'agent.status': {
      const p = (e as EventOf<'agent.status'>).payload;
      const a = ensureAgent(state, p.agentId);
      a.state = p.state;
      a.progress = p.progress ?? (p.state === 'done' ? 1 : a.progress);
      a.detail = p.detail;
      a.currentTaskId = p.taskId ?? a.currentTaskId;
      a.changedAt = e.ts;
      break;
    }

    case 'plan.ready': {
      const p = (e as EventOf<'plan.ready'>).payload;
      state.taskOrder = [...p.taskIds];
      state.edges = p.edges.map(([a, b]) => [a, b] as [TaskId, TaskId]);
      break;
    }

    case 'task.created': {
      const t = (e as EventOf<'task.created'>).payload.task;
      state.tasks[t.id] = {
        id: t.id,
        title: t.title,
        state: t.state,
        assignee: t.assignee,
        progress: 0,
        attempts: t.attempts,
        issues: [],
        createdAt: t.createdAt,
        updatedAt: t.updatedAt,
      };
      if (!state.taskOrder.includes(t.id)) state.taskOrder.push(t.id);
      break;
    }

    case 'task.dispatched': {
      const p = (e as EventOf<'task.dispatched'>).payload;
      const t = state.tasks[p.taskId];
      if (t) {
        t.state = 'dispatched';
        t.assignee = p.to;
        // 次数以派活动作为准，不在 rejected 里自增（自增会把"重做次数"当成"尝试次数"）
        t.attempts = p.attempt;
        t.updatedAt = e.ts;
      }
      const a = ensureAgent(state, p.to);
      a.currentTaskId = p.taskId;
      break;
    }

    case 'task.updated': {
      const p = (e as EventOf<'task.updated'>).payload;
      const t = state.tasks[p.taskId];
      if (t) {
        if (p.progress !== undefined) t.progress = p.progress;
        t.state = 'running';
        t.updatedAt = e.ts;
      }
      break;
    }

    case 'task.completed': {
      const p = (e as EventOf<'task.completed'>).payload;
      const t = state.tasks[p.taskId];
      if (t) {
        t.state = 'done';
        t.progress = 1;
        if (p.score !== undefined) t.score = p.score;
        t.updatedAt = e.ts;
      }
      break;
    }

    case 'task.rejected': {
      const p = (e as EventOf<'task.rejected'>).payload;
      const t = state.tasks[p.taskId];
      if (t) {
        t.state = 'rejected';
        t.score = p.score;
        t.issues = p.issues.map((i) => i.message);
        t.updatedAt = e.ts;
        if (t.attempts >= MAX_ATTEMPTS && !state.needsHuman.includes(t.id)) {
          state.needsHuman.push(t.id);
        }
      }
      break;
    }

    case 'agent.message': {
      const p = (e as EventOf<'agent.message'>).payload;
      if (p.final !== false) {
        state.feed.push({ id: e.id, agentId: p.agentId, text: p.text, ts: e.ts });
        if (state.feed.length > FEED_LIMIT) state.feed.splice(0, state.feed.length - FEED_LIMIT);
      }
      break;
    }

    case 'approval.requested': {
      const p = (e as EventOf<'approval.requested'>).payload;
      state.approvals[p.approvalId] = {
        id: p.approvalId,
        title: p.title,
        risk: p.risk,
        createdAt: e.ts,
        expiresAt: p.expiresAt,
      };
      break;
    }

    case 'approval.resolved': {
      const p = (e as EventOf<'approval.resolved'>).payload;
      const a = state.approvals[p.approvalId];
      if (a) {
        a.decision = p.decision;
      }
      break;
    }

    case 'memory.saved':
    case 'tool.call':
      // 不进入 BoardState：记忆进 L1 库，工具调用进审计日志
      break;

    case 'error': {
      const p = (e as EventOf<'error'>).payload;
      state.errors.push({ scope: p.scope, message: p.message, ts: e.ts });
      if (state.errors.length > ERROR_LIMIT) {
        state.errors.splice(0, state.errors.length - ERROR_LIMIT);
      }
      if (p.agentId) {
        const a = ensureAgent(state, p.agentId);
        a.state = 'error';
        a.changedAt = e.ts;
      }
      break;
    }
  }

  state.lastSeq = e.seq;
  return state;
}

/** 从事件流重建整个看板（断线重连 / 事后回放都走这条） */
export function replay(events: AppEvent[]): BoardState {
  const sorted = [...events].sort((a, b) => a.seq - b.seq);
  return sorted.reduce(reduceBoard, emptyBoard());
}
