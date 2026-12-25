/**
 * 事件契约 v1 —— 与 Rust 侧 `src/domain/event.rs` 一一对应。
 *
 * 这份文件是**手写的**，不是代码生成的。为什么不生成：
 * 生成器会引入一条构建链（cargo → ts），而这条链一旦坏了，前后端都动不了。
 * 手写的代价是"可能漂开"，所以 Rust 侧每个事件都有 round-trip 单测，
 * 前端侧靠 `reduce` 的穷尽 switch 兜底 —— 漏一个类型 TypeScript 直接报错。
 *
 * 改这里之前先改 Rust：Rust 是真相源。
 */

export type AgentState = 'idle' | 'thinking' | 'working' | 'done' | 'error';

export type TaskState =
  | 'created'
  | 'planning'
  | 'dispatched'
  | 'running'
  | 'review'
  | 'redo'
  | 'done'
  | 'rejected'
  | 'failed'
  | 'denied'
  | 'blocked';

export type RiskLevel = 'read' | 'local_write' | 'external_side_effect';
export type CriterionKind = 'hard' | 'soft';
export type Severity = 'blocker' | 'major' | 'minor';
export type ArtifactKind = 'file' | 'url' | 'text' | 'table';
export type MemoryKind = 'preference' | 'experience' | 'agent_profile' | 'skill' | 'lesson' | 'pattern';
export type MemoryScope = 'global' | 'user' | 'agent' | 'project';
export type ToolCallPhase = 'start' | 'end' | 'denied' | 'failed';
export type ApprovalKind = 'tool' | 'policy';
export type ApprovalDecision = 'approved' | 'denied' | 'expired' | 'cancelled';
export type ApprovalGrant = 'once' | 'run' | 'session';

/** 用户在设置里存过的一套模型配置（data/settings.json 的 model_profiles）。 */
export interface ModelProfile {
  id: string;
  label: string;
  provider: string;
  protocol: string;
  base_url: string;
  model: string;
  api_key: string;
  temperature?: number;
  timeout_secs?: number;
  price_in?: number;
  price_out?: number;
  /** false = 不参与主端点故障后的备用旁路；缺省按 true 处理。 */
  fallback_enabled?: boolean;
}

/* ------------------------------------------------------------------ *
 * 实体
 * ------------------------------------------------------------------ */

export interface AcceptanceCriterion {
  id: string;
  kind: CriterionKind;
  check: string;
  weight?: number;
  required?: boolean;
}

export interface ReviewIssue {
  criterionId?: string;
  severity: Severity;
  message: string;
  /** 打回必须带改法。只有 message 没有 suggestion，子 Agent 只能重头猜 */
  suggestion?: string;
}

export interface Artifact {
  kind: ArtifactKind;
  label: string;
  value: string;
  mime?: string;
  bytes?: number;
}

export interface TaskResult {
  summary: string;
  artifacts: Artifact[];
  tokensIn?: number;
  tokensOut?: number;
  costUsd?: number;
  toolCallCount?: number;
  denied?: boolean;
}

export interface Task {
  id: string;
  runId: string;
  parentId?: string;
  title: string;
  goal: string;
  acceptance: AcceptanceCriterion[];
  assignee?: string;
  state: TaskState;
  deps: string[];
  attempts: number;
  deadlineAt?: number;
  createdAt: number;
  updatedAt: number;
}

/* ------------------------------------------------------------------ *
 * payload
 * ------------------------------------------------------------------ */

export interface AgentStatusPayload {
  agentId: string;
  state: AgentState;
  previous?: AgentState;
  taskId?: string;
  progress?: number;
  detail?: string;
}

export interface PlanReadyPayload {
  taskIds: string[];
  /** [from, to] */
  edges: [string, string][];
  estimatedCostUsd?: number;
}

export interface TaskCreatedPayload {
  task: Task;
  rationale?: string;
}

export interface TaskDispatchedPayload {
  taskId: string;
  to: string;
  /** 第几次派活（从 1 开始）。看板显示"试了几次"靠它，不靠数 rejected */
  attempt: number;
  summary: string;
  acceptance: AcceptanceCriterion[];
  deadlineAt?: number;
  contextDigest?: string;
}

export interface TaskUpdatedPayload {
  taskId: string;
  progress?: number;
  note?: string;
  partialArtifacts: Artifact[];
  etaMs?: number;
}

export interface TaskCompletedPayload {
  taskId: string;
  result: TaskResult;
  durationMs: number;
  /** 不带它，看板会一直显示上一次被打回的分数 */
  score?: number;
}

export interface TaskRejectedPayload {
  taskId: string;
  reason: string;
  issues: ReviewIssue[];
  score?: number;
  willRetry: boolean;
}

/** 任务彻底失败（不再重试）。和 rejected 的区别：这条是终态 */
export interface TaskFailedPayload {
  taskId: string;
  reason: string;
  score?: number;
}

export interface AgentMessagePayload {
  agentId: string;
  taskId?: string;
  text: string;
  streamId?: string;
  chunkIndex?: number;
  final?: boolean;
  speakable?: boolean;
}

export interface MemorySavedPayload {
  kind: MemoryKind;
  scope: MemoryScope;
  scopeRef?: string;
  memoryId: string;
  summary: string;
  salience: number;
}

export interface ErrorPayload {
  scope: string;
  code: string;
  message: string;
  retryable: boolean;
  taskId?: string;
  agentId?: string;
  toolCallId?: string;
}

export interface ToolCallPayload {
  toolCallId: string;
  agentId: string;
  taskId?: string;
  tool: string;
  risk: RiskLevel;
  phase: ToolCallPhase;
  argsDigest?: string;
  ok?: boolean;
  durationMs?: number;
}

export interface ApprovalRequestedPayload {
  approvalId: string;
  kind: ApprovalKind;
  risk: RiskLevel;
  taskId?: string;
  agentId?: string;
  title: string;
  detail: string;
  expiresAt?: number;
  /** 只能在本机原生确认窗里批准；前端不展示批准/拒绝按钮 */
  localOnly?: boolean;
}

export interface WorkspaceSnapshotPayload {
  snapshotId: string;
  agentId: string;
  taskId?: string;
  /** `fs.write:out.md` 之类，说明这次为什么拍照 */
  reason: string;
  paths: string[];
  /** 备份进快照的字节数，0 = 目标原本不存在（回滚就是删掉它） */
  bytes: number;
  /** fs.write 的精确快照可撤；shell.exec 只能事后比对 */
  revertible: boolean;
}

export interface WorkspaceRollbackPayload {
  targetRun: string;
  snapshotIds: string[];
  restored: string[];
  dropped: string[];
  skipped: string[];
  by: string;
}

export interface ClarifyRequestedPayload {
  clarifyId: string;
  agentId: string;
  question: string;
  /** 为什么要问。没有它，用户看到的是一句没头没脑的提问 */
  hint?: string;
  /** 预置选项，空 = 自由输入 */
  options: string[];
  /** plan = 拆解阶段的"要不要这么干"；execution = 执行中 ask_user 的"材料对不上" */
  scope?: 'plan' | 'execution';
}

/** 一轮任务被用户叫停。终态：所有还挂着的卡片都要收起 */
/** 交付文档已落盘。只有写盘成功才会发，前端据此给"查看/下载"入口 */
export interface DeliverableSavedPayload {
  runId: string;
  path: string;
  bytes: number;
  sections: number;
  cancelled: boolean;
}

/** 意图验收结论：整轮跑完后"用户那句话解决了没有"。`ok` 三态，null = 未判定 */
export interface IntentVerdictPayload {
  runId: string;
  /** true 已解决 / false 有缺口 / null 未判定（端点故障也算未判定，绝不当通过） */
  ok: boolean | null;
  verdict: 'met' | 'gap' | 'unknown' | 'skipped';
  reason: string;
  /** 具体缺什么。只有 gap 非空 */
  missing?: string[];
  verifier: string;
  durationMs: number;
  gapTaskId?: string;
}

export interface RunCancelledPayload {
  by: string;
  reason?: string | null;
  /** 没来得及开工 / 正在跑的任务数 */
  tasksAborted: number;
  tasksDone: number;
}

export interface ClarifyResolvedPayload {
  clarifyId: string;
  /** 没人回答时是 null —— 这和"答了个空"是两回事，不能混淆 */
  answer?: string | null;
  timedOut: boolean;
  by: string;
  scope?: 'plan' | 'execution';
}

export interface ApprovalResolvedPayload {
  approvalId: string;
  taskId?: string;
  decision: ApprovalDecision;
  by: string;
  grant?: ApprovalGrant;
  note?: string;
}

export interface RunStartedPayload {
  input: string;
  sessionId?: string;
}

/* ------------------------------------------------------------------ *
 * 判别联合
 * ------------------------------------------------------------------ */

export type EventBody =
  | { type: 'agent.status'; payload: AgentStatusPayload }
  | { type: 'run.started'; payload: RunStartedPayload }
  | { type: 'plan.ready'; payload: PlanReadyPayload }
  | { type: 'task.created'; payload: TaskCreatedPayload }
  | { type: 'task.dispatched'; payload: TaskDispatchedPayload }
  | { type: 'task.updated'; payload: TaskUpdatedPayload }
  | { type: 'task.completed'; payload: TaskCompletedPayload }
  | { type: 'task.rejected'; payload: TaskRejectedPayload }
  | { type: 'task.failed'; payload: TaskFailedPayload }
  | { type: 'task.denied'; payload: TaskCompletedPayload }
  | { type: 'task.blocked'; payload: { taskId: string; dependency: string; reason: string } }
  | { type: 'agent.message'; payload: AgentMessagePayload }
  | { type: 'memory.saved'; payload: MemorySavedPayload }
  | { type: 'tool.call'; payload: ToolCallPayload }
  | { type: 'approval.requested'; payload: ApprovalRequestedPayload }
  | { type: 'approval.resolved'; payload: ApprovalResolvedPayload }
  | { type: 'workspace.snapshot'; payload: WorkspaceSnapshotPayload }
  | { type: 'workspace.rollback'; payload: WorkspaceRollbackPayload }
  | { type: 'clarify.requested'; payload: ClarifyRequestedPayload }
  | { type: 'clarify.resolved'; payload: ClarifyResolvedPayload }
  | { type: 'run.cancelled'; payload: RunCancelledPayload }
  | { type: 'deliverable.saved'; payload: DeliverableSavedPayload }
  | { type: 'intent.verdict'; payload: IntentVerdictPayload }
  | { type: 'error'; payload: ErrorPayload };

export type EventType = EventBody['type'];

/** 信封字段与 payload **平铺在同一层**（Rust 侧用 serde(flatten) 实现的） */
export type AppEvent = EventBody & {
  id: string;
  /** run 内单调递增，从 1 开始。排序永远按它，不按 ts */
  seq: number;
  /** epoch 毫秒 */
  ts: number;
  origin: string;
  target?: string;
  correlation: string;
  causation?: string;
  v: number;
};

/** WS 服务端可能发来的非事件消息 */
export type ServerFrame =
  | {
      type: 'hello';
      protocol: number;
      engine?: string;
      model?: string | null;
      agents: string[];
      /** 此刻还挂着的审批单 id。用于"重连后知道还有几张单没处理" */
      pendingApprovals?: string[];
      /** 此刻还挂着的追问 id。和审批分开：一个要点一下，一个要打一段话 */
      pendingClarifications?: string[];
      /** 此刻有没有任务在跑。刷新页面后靠它把「停止」按钮补回来 */
      running?: boolean;
    }
  | { type: 'lagged'; dropped: number }
  | { type: 'pong' }
  | {
      type: 'approval.ack';
      approvalId: string;
      decision: ApprovalDecision;
      /** false = 这张单已超时或已被处理过，本次点击无效 */
      ok: boolean;
    }
  | {
      type: 'clarify.ack';
      clarifyId: string;
      /** false = 已超时 / 空答案 / 重复提交，这段话没人收 */
      ok: boolean;
    };

/**
 * 客户端 → 服务端的命令。
 *
 * 反向指令只有审批与追问两类（取消走 HTTP，WS 上不加第三种）。其余消息都是服务端单向广播 ——
 * 这条边界含糊了，事件流就不再是唯一真相源，看板会开始"猜"状态。
 */
export type ClientCommand =
  | {
      type: 'approval';
      approvalId: string;
      decision: 'approved' | 'denied';
      /** 仅批准时有效：把完全相同的工具 + 参数身份写入 allow_always 规则。 */
      remember?: boolean;
    }
  | {
      type: 'clarify';
      clarifyId: string;
      answer: string;
    };

/**
 * 事件 → 画面反应。**唯一真相源**，与 Rust 侧 `EventBody::visual_effect` 相同。
 * UI 不许另写一份映射，否则加事件时两边会悄悄错开。
 */
export const VISUAL_EFFECTS: Record<EventType, { reactions: string[]; priority: number }> = {
  'agent.status': { reactions: ['posture', 'tint', 'badge'], priority: 20 },
  'run.started': { reactions: ['bubble', 'badge'], priority: 10 },
  'plan.ready': { reactions: ['card_spawn'], priority: 30 },
  'task.created': { reactions: ['card_spawn'], priority: 30 },
  'task.dispatched': { reactions: ['card_fly'], priority: 40 },
  'task.updated': { reactions: ['progress'], priority: 10 },
  'task.completed': { reactions: ['celebrate'], priority: 60 },
  'task.rejected': { reactions: ['rework'], priority: 60 },
  'task.failed': { reactions: ['alarm'], priority: 70 },
  'task.denied': { reactions: ['badge'], priority: 40 },
  'task.blocked': { reactions: ['badge'], priority: 40 },
  'agent.message': { reactions: ['bubble'], priority: 50 },
  'memory.saved': { reactions: ['glow'], priority: 15 },
  'tool.call': { reactions: ['badge'], priority: 5 },
  'approval.requested': { reactions: ['alarm'], priority: 80 },
  'approval.resolved': { reactions: ['badge'], priority: 45 },
  // 快照是"保险"，优先级压到最低：写盘那一刻更该被看见的是审批结果本身
  'workspace.snapshot': { reactions: ['card_spawn'], priority: 15 },
  'workspace.rollback': { reactions: ['card_fly'], priority: 70 },
  // 追问要抢眼但低于审批：审批挡的是危险动作，追问只是要一段文字
  'clarify.requested': { reactions: ['bubble', 'card_spawn'], priority: 75 },
  'clarify.resolved': { reactions: ['badge'], priority: 45 },
  // 中止是终态，要明显收束但不用 alarm（那代表"出错了"）
  'run.cancelled': { reactions: ['card_fly', 'tint'], priority: 85 },
  // 收工信号，可合并、不抢最后一句汇报
  'deliverable.saved': { reactions: ['glow'], priority: 15 },
  // 判定是结论不是告警：低优先级，不抢最后一句汇报
  'intent.verdict': { reactions: ['badge'], priority: 40 },
  error: { reactions: ['alarm'], priority: 90 },
};

export function isAppEvent(x: unknown): x is AppEvent {
  if (!x || typeof x !== 'object') return false;
  const e = x as Partial<AppEvent>;
  return (
    typeof e.id === 'string' &&
    typeof e.type === 'string' &&
    Object.hasOwn(VISUAL_EFFECTS, e.type as string) &&
    typeof e.seq === 'number' &&
    typeof e.ts === 'number'
  );
}
