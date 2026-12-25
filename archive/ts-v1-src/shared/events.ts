/**
 * 事件契约 v1 —— 编排层与 3D 层之间**唯一**的接口。
 *
 * 铁律：
 *  1. Agent 只发事件，不碰渲染；前端只订阅，不反向指挥。
 *  2. 事件是 append-only 的，任何状态都能由事件流重放得出。
 *  3. 新增事件类型时，编译器会强制你同时补上 VISUAL_EFFECTS 映射（穷尽检查）。
 *
 * 时间戳统一用 **epoch 毫秒**（原方案写的是秒）。原因：一个 run 内同一秒
 * 可能产生数十条事件，秒级精度无法保证回放顺序；排序以 (runId, seq) 为准，
 * ts 只用于展示与跨 run 对齐。
 */
import type {
  ActorId,
  AgentId,
  AgentState,
  Artifact,
  AcceptanceCriteria,
  EventId,
  MemoryKind,
  MemoryScope,
  ReviewIssue,
  RiskLevel,
  RunId,
  Task,
  TaskId,
  TaskResult,
  TaskState,
  ToolCallId,
} from './entities.ts';

export const PROTOCOL_VERSION = 1 as const;

/* ================================================================== *
 * 1. 信封
 * ================================================================== */

export interface EventEnvelope<T extends EventType, P> {
  /** evt_<ulid> */
  id: EventId;
  type: T;
  /** epoch ms */
  ts: number;
  /** 'agent:planner' | 'user:me' | 'system:scheduler' */
  origin: ActorId;
  /** 定向回落地址；广播事件省略 */
  target?: ActorId;
  payload: P;
  /** 一次「帮我做 X」全程共用；排障与回放的唯一切入点 */
  correlation: RunId;
  /** 因果链：哪条事件直接导致了这条 */
  causation?: EventId;
  /** run 内单调递增，用于全序回放 */
  seq: number;
  v: typeof PROTOCOL_VERSION;
}

/* ================================================================== *
 * 2. 各事件的 payload
 * ================================================================== */

/** 生命周期状态，3D 层可直接驱动 avatar 姿态 */
export interface AgentStatusPayload {
  agentId: AgentId;
  state: AgentState;
  previous?: AgentState;
  taskId?: TaskId;
  /** 0..1，running 时才有效 */
  progress?: number;
  /** 给字幕/悬浮提示的一句话，如「正在检索 12 个数据源」 */
  detail?: string;
}

export interface TaskCreatedPayload {
  task: Task;
  /** 拆分依据，便于复盘 planner 的思路 */
  rationale?: string;
}

export interface TaskDispatchedPayload {
  taskId: TaskId;
  to: AgentId;
  /** 第几次派活（从 1 开始）。没有这个字段，看板只能数"被打回几次"，
   *  数不出"总共试了几次"—— 而这两个数在排障时含义完全不同 */
  attempt: number;
  summary: string;
  /** 验收标准必须随任务一起派出去，不允许事后补 */
  acceptance: AcceptanceCriteria;
  deadlineAt?: number;
  /** 本次注入的上下文摘要（用于 token 账本与串台排查） */
  contextDigest?: string;
}

export interface TaskUpdatedPayload {
  taskId: TaskId;
  progress?: number;
  note?: string;
  partialArtifacts?: Artifact[];
  etaMs?: number;
}

export interface AgentMessagePayload {
  agentId: AgentId;
  taskId?: TaskId;
  text: string;
  /** 流式输出分包；UI 按 streamId 累加 */
  streamId?: string;
  chunkIndex?: number;
  final?: boolean;
  /** 该消息是否会被播报到语音通道 */
  speakable?: boolean;
}

export interface TaskCompletedPayload {
  taskId: TaskId;
  result: TaskResult;
  durationMs: number;
  /** 验收得分。不带上它，看板会一直显示上一次被打回的分数 */
  score?: number;
}

export interface TaskRejectedPayload {
  taskId: TaskId;
  /** 打回原因（人话）+ 结构化问题清单 */
  reason: string;
  issues: ReviewIssue[];
  /** 软校验得分 0..100 */
  score?: number;
  willRetry: boolean;
}

export interface MemorySavedPayload {
  kind: MemoryKind;
  scope: MemoryScope;
  scopeRef?: string;
  memoryId: string;
  summary: string;
  /** 0..1，3D 层可用于脑部高亮的亮度 */
  salience: number;
}

export interface ErrorPayload {
  /** 出错环节：'planner' | 'subagent' | 'tool' | 'transport' | 'review' */
  scope: string;
  code: string;
  message: string;
  retryable: boolean;
  taskId?: TaskId;
  agentId?: AgentId;
  toolCallId?: ToolCallId;
}

/** 工具调用（补齐原表缺失的一环：Agent 到底动了什么手脚） */
export interface ToolCallPayload {
  toolCallId: ToolCallId;
  agentId: AgentId;
  taskId?: TaskId;
  tool: string;
  risk: RiskLevel;
  phase: 'start' | 'end' | 'denied' | 'failed';
  argsDigest?: string;
  ok?: boolean;
  durationMs?: number;
}

/** 需要人工点头的动作（高风险工具 / L4 策略上线） */
export interface ApprovalRequestedPayload {
  approvalId: string;
  kind: 'tool' | 'policy';
  risk: RiskLevel;
  taskId?: TaskId;
  agentId?: AgentId;
  title: string;
  detail: string;
  /** 超时自动拒绝 */
  expiresAt?: number;
}

/**
 * 审批结果。写在实现阶段才发现必须有这条：
 * 只有 requested 没有 resolved，UI 的弹窗永远不知道什么时候该关，
 * 回放时也看不出"当时到底是批了还是拒了"。
 */
export interface ApprovalResolvedPayload {
  approvalId: string;
  /** 带上 taskId，否则时间线里这条记录会被归到"无归属"，排障时又要多 join 一次 */
  taskId?: TaskId;
  decision: 'approved' | 'denied' | 'expired';
  /** 'user:me' / 'system:no-handler' */
  by: ActorId;
  /** 本次放行的范围 */
  grant?: 'once' | 'run' | 'session';
  note?: string;
}

/** 任务图就绪（planning 的产物），UI 可先画 DAG 再跑 */
export interface PlanReadyPayload {
  taskIds: TaskId[];
  edges: Array<[TaskId, TaskId]>; // [from, to]
  estimatedCostUsd?: number;
}

/* ================================================================== *
 * 3. 事件类型 → payload 映射表（新增事件只需动这一处 + VISUAL_EFFECTS）
 * ================================================================== */

export interface EventPayloadMap {
  'agent.status': AgentStatusPayload;
  'plan.ready': PlanReadyPayload;
  'task.created': TaskCreatedPayload;
  'task.dispatched': TaskDispatchedPayload;
  'task.updated': TaskUpdatedPayload;
  'task.completed': TaskCompletedPayload;
  'task.rejected': TaskRejectedPayload;
  'agent.message': AgentMessagePayload;
  'memory.saved': MemorySavedPayload;
  'tool.call': ToolCallPayload;
  'approval.requested': ApprovalRequestedPayload;
  'approval.resolved': ApprovalResolvedPayload;
  error: ErrorPayload;
}

export type EventType = keyof EventPayloadMap;

/** 判别联合：switch (e.type) 后 payload 自动收窄 */
export type AppEvent = {
  [K in EventType]: EventEnvelope<K, EventPayloadMap[K]>;
}[EventType];

export type EventOf<T extends EventType> = EventEnvelope<T, EventPayloadMap[T]>;

/* ================================================================== *
 * 4. 事件 → 画面反应（唯一真相源，UI 不许自己另写一份映射）
 * ================================================================== */

export type AvatarReaction =
  | 'posture_change'   // 换姿态
  | 'tint'             // 变色
  | 'head_badge'       // 头顶状态标记
  | 'bubble'           // 气泡/字幕
  | 'celebrate'        // 欢呼
  | 'rework'           // 重做
  | 'glow_brain'       // 脑部高亮
  | 'alarm'            // 红色告警
  | 'card_spawn'       // 卡片出现
  | 'card_fly'         // 卡片飞行
  | 'progress_bar';    // 进度条

export interface VisualEffect {
  reactions: AvatarReaction[];
  /** 优先级高的效果可打断低优先级动画，避免动画打架 */
  priority: number;
  /** 是否允许在 3D 层丢弃（高频事件降采样用） */
  coalescable: boolean;
}

export const VISUAL_EFFECTS: Record<EventType, VisualEffect> = {
  'agent.status':       { reactions: ['posture_change', 'tint', 'head_badge'], priority: 20, coalescable: true },
  'plan.ready':         { reactions: ['card_spawn'], priority: 30, coalescable: false },
  'task.created':       { reactions: ['card_spawn'], priority: 30, coalescable: false },
  'task.dispatched':    { reactions: ['card_fly'], priority: 40, coalescable: false },
  'task.updated':       { reactions: ['progress_bar'], priority: 10, coalescable: true },
  'task.completed':     { reactions: ['celebrate'], priority: 60, coalescable: false },
  'task.rejected':      { reactions: ['rework'], priority: 60, coalescable: false },
  'agent.message':      { reactions: ['bubble'], priority: 50, coalescable: true },
  'memory.saved':       { reactions: ['glow_brain'], priority: 15, coalescable: true },
  'tool.call':          { reactions: ['head_badge'], priority: 5, coalescable: true },
  'approval.requested': { reactions: ['alarm', 'card_spawn'], priority: 80, coalescable: false },
  'approval.resolved':  { reactions: ['head_badge'], priority: 45, coalescable: false },
  error:                { reactions: ['alarm'], priority: 90, coalescable: false },
};

/* ================================================================== *
 * 5. 工具函数
 * ================================================================== */

let seqFallback = 0;

/** 不依赖第三方库的 id 生成（浏览器/Node 18+ 均可） */
export function newId(prefix: string): string {
  const g = globalThis as { crypto?: { randomUUID?: () => string } };
  const uuid = g.crypto?.randomUUID?.();
  if (uuid) return `${prefix}_${uuid.replace(/-/g, '').slice(0, 20)}`;
  seqFallback += 1;
  return `${prefix}_${Date.now().toString(36)}${seqFallback.toString(36)}`;
}

export interface EmitContext {
  origin: ActorId;
  correlation: RunId;
  target?: ActorId;
  causation?: EventId;
  seq: number;
  /** 注入点，便于测试固定时间 */
  now?: () => number;
}

/**
 * 构造事件。返回 AnyEvent，泛型让 payload 与该 type 严格对齐。
 */
export function makeEvent<T extends EventType>(
  type: T,
  payload: EventPayloadMap[T],
  ctx: EmitContext,
): EventOf<T> {
  return {
    id: newId('evt') as EventId,
    type,
    ts: (ctx.now ?? Date.now)(),
    origin: ctx.origin,
    ...(ctx.target ? { target: ctx.target } : {}),
    payload,
    correlation: ctx.correlation,
    ...(ctx.causation ? { causation: ctx.causation } : {}),
    seq: ctx.seq,
    v: PROTOCOL_VERSION,
  };
}

export function isAppEvent(x: unknown): x is AppEvent {
  if (!x || typeof x !== 'object') return false;
  const e = x as Partial<AppEvent>;
  return (
    typeof e.id === 'string' &&
    typeof e.type === 'string' &&
    Object.hasOwn(VISUAL_EFFECTS, e.type as string) &&
    typeof e.ts === 'number' &&
    typeof e.seq === 'number' &&
    e.v === PROTOCOL_VERSION
  );
}

/** 编译期穷尽检查：给 switch 的 default 用，漏分支会编译失败 */
export function assertNever(x: never): never {
  throw new Error(`unhandled event: ${JSON.stringify(x)}`);
}

/* ================================================================== *
 * 6. 事件处理器表（订阅侧按 type 注册，天然穷尽）
 * ================================================================== */

export type EventHandlerMap = {
  [K in EventType]: (e: EventOf<K>) => void;
};

/* ================================================================== *
 * 7. 状态机：把 §5 的流转写成代码，避免"状态漂移"
 * ================================================================== */

export const TASK_TRANSITIONS: Record<TaskState, TaskState[]> = {
  created:    ['planning', 'dispatched', 'failed'],
  planning:   ['dispatched', 'failed'],
  dispatched: ['running', 'failed', 'rejected'],
  running:    ['review', 'failed', 'rejected'],
  review:     ['done', 'rejected', 'redo'],
  redo:       ['running', 'failed', 'rejected'],
  rejected:   ['redo', 'failed', 'done'],
  done:       [],
  failed:     ['redo'],
};

export const AGENT_TRANSITIONS: Record<AgentState, AgentState[]> = {
  idle:     ['thinking', 'working', 'error'],
  thinking: ['working', 'idle', 'error'],
  working:  ['done', 'idle', 'error'],
  done:     ['idle', 'thinking', 'working'],
  error:    ['idle', 'thinking'],
};

export function canTransitionTask(from: TaskState, to: TaskState): boolean {
  return TASK_TRANSITIONS[from]?.includes(to) ?? false;
}

export function canTransitionAgent(from: AgentState, to: AgentState): boolean {
  return AGENT_TRANSITIONS[from]?.includes(to) ?? false;
}

/** 打回阈值：超过则升级为人工介入，防止死循环烧钱 */
export const MAX_ATTEMPTS = 3;
