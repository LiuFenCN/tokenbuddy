/**
 * 领域实体 —— 事件 payload 引用的对象。
 * 约束：全部可 JSON 序列化（跨 WebSocket 传输、可落库回放），不持有 class 实例 / 函数 / Date。
 */

/* ------------------------------------------------------------------ *
 * ID 品牌类型：防止把 taskId 当 agentId 传进去
 * ------------------------------------------------------------------ */
declare const brand: unique symbol;
type Brand<T, B extends string> = T & { readonly [brand]: B };

export type RunId = Brand<string, 'RunId'>;
export type EventId = Brand<string, 'EventId'>;
export type TaskId = Brand<string, 'TaskId'>;
export type AgentId = Brand<string, 'AgentId'>;
export type MemoryId = Brand<string, 'MemoryId'>;
export type ToolCallId = Brand<string, 'ToolCallId'>;

export const asRunId = (s: string) => s as RunId;
export const asTaskId = (s: string) => s as TaskId;
export const asAgentId = (s: string) => s as AgentId;
export const asMemoryId = (s: string) => s as MemoryId;
export const asToolCallId = (s: string) => s as ToolCallId;
export const asEventId = (s: string) => s as EventId;

/** 事件源/目标统一寻址：'agent:planner' / 'user:me' / 'system:scheduler' */
export type ActorId = string;

/* ------------------------------------------------------------------ *
 * Agent
 * ------------------------------------------------------------------ */
export type AgentState = 'idle' | 'thinking' | 'working' | 'done' | 'error';

export type RiskLevel =
  | 'read'                // 只读：自动放行
  | 'local_write'         // 本地写：审批
  | 'external_side_effect'; // 外部副作用：必须人工确认

export interface ToolRef {
  name: string;
  risk: RiskLevel;
}

export interface SkillRef {
  name: string;
  version: string;        // L2 技能包版本，便于回滚
}

export interface Agent {
  id: AgentId;
  name: string;           // "研究员" / "写手" / "审校"
  role: string;           // 职责描述，主助理据此路由
  tools: ToolRef[];
  skills: SkillRef[];
  state: AgentState;
  /** 3D 层用来选模型/材质，逻辑层不关心内容 */
  avatarKey: string;
  currentTaskId?: TaskId;
  /** 战力画像，由 L1 记忆层持续更新（0..1） */
  reliability: number;
}

/* ------------------------------------------------------------------ *
 * 任务
 * ------------------------------------------------------------------ */
export type TaskState =
  | 'created'
  | 'planning'
  | 'dispatched'
  | 'running'
  | 'review'
  | 'redo'
  | 'done'
  | 'rejected'
  | 'failed';

/** 硬校验 = 代码可判；软校验 = LLM 对照标准打分 */
export type CriterionKind = 'hard' | 'soft';

export interface AcceptanceCriterion {
  id: string;
  kind: CriterionKind;
  /** hard: 机器可执行的断言描述（交给 checker）；soft: 给人话评审的判据 */
  check: string;
  weight?: number;        // 软校验打分权重，默认 1
  required?: boolean;     // 硬校验失败是否直接 rejected
}

export type AcceptanceCriteria = AcceptanceCriterion[];

export interface ReviewIssue {
  criterionId?: string;
  severity: 'blocker' | 'major' | 'minor';
  message: string;
  suggestion?: string;    // 打回时把改法一起回传，不要让它重头来
}

export interface Artifact {
  kind: 'file' | 'url' | 'text' | 'table';
  label: string;
  value: string;          // 路径 / URL / 正文
  mime?: string;
  bytes?: number;
}

export interface Task {
  id: TaskId;
  runId: RunId;
  parentId?: TaskId;
  title: string;
  goal: string;
  acceptance: AcceptanceCriteria;
  assignee?: AgentId;
  state: TaskState;
  deps: TaskId[];         // task DAG 的入边
  attempts: number;       // 打回重做次数；>=3 触发人工介入
  deadlineAt?: number;    // epoch ms
  createdAt: number;
  updatedAt: number;
}

export interface TaskResult {
  summary: string;
  artifacts: Artifact[];
  tokensIn?: number;
  tokensOut?: number;
  costUsd?: number;
  toolCallCount?: number;
}

/* ------------------------------------------------------------------ *
 * 记忆（L1）
 * ------------------------------------------------------------------ */
export type MemoryKind = 'preference' | 'experience' | 'agent_profile' | 'skill' | 'lesson';
export type MemoryScope = 'global' | 'user' | 'agent' | 'project';

export interface MemoryRecord {
  id: MemoryId;
  kind: MemoryKind;
  scope: MemoryScope;
  scopeRef?: string;      // agent:<id> / project:<name>
  title?: string;
  body: string;
  summary?: string;       // 注入 prompt 用压缩版，控 token
  tags: string[];
  salience: number;       // 0..1 重要度，参与召回排序
  confidence: number;     // 0..1 可信度，冲突时用于仲裁
  hits: number;
  sourceRunId?: RunId;
  sourceTaskId?: TaskId;
  createdAt: number;
  lastUsedAt?: number;
  expiresAt?: number;
}

/* ------------------------------------------------------------------ *
 * 工具调用 / 审批
 * ------------------------------------------------------------------ */
export interface ToolCallRecord {
  id: ToolCallId;
  runId: RunId;
  taskId?: TaskId;
  agentId: AgentId;
  tool: string;
  risk: RiskLevel;
  args: unknown;
  ok: boolean;
  resultPreview?: string;
  error?: string;
  durationMs?: number;
  approvalId?: string;
}
