/**
 * 看板状态 = 事件流的投影。
 *
 * 这份 reducer 与 Rust 侧 `src/domain/reducer.rs` **逻辑必须一致**：
 * 两边各自投影同一份事件流，结果应当相同。Rust 侧有断言比对，
 * 这里的一致性靠"同一套规则手写两遍"—— 这是刻意的重复，
 * 因为一旦两边共用同一份实现，就失去了互相校验的意义。
 *
 * 不变式：
 *  - `seq` 不大于已处理水位线的事件直接丢弃（重连重播、重复投递都靠它兜底）
 *  - `attempts` 只由 `task.dispatched` 写入，绝不在 `task.rejected` 里自增
 */
import { create } from 'zustand';
import { defaultAgentAvatar } from './AvatarPicker';
import type {
  AgentState,
  AppEvent,
  ApprovalDecision,
  ReviewIssue,
  TaskResult,
  TaskState,
} from './protocol';

export interface AgentView {
  id: string;
  state: AgentState;
  taskId?: string;
  progress: number;
  detail?: string;
  lastTs: number;
}

export interface TaskView {
  id: string;
  title: string;
  state: TaskState;
  assignee?: string;
  progress: number;
  attempts: number;
  score?: number;
  result?: TaskResult;
  issues?: ReviewIssue[];
  rejectReason?: string;
  createdAt: number;
  updatedAt: number;
}

export interface ApprovalSlot {
  id: string;
  title: string;
  /** 具体要做什么（写哪个文件、发到哪），没有它人没法判断该不该批 */
  detail: string;
  risk: string;
  kind: string;
  agentId?: string;
  taskId?: string;
  createdAt: number;
  decision?: ApprovalDecision;
  /** 只能在本机确认窗批准：远程页面不显示操作按钮 */
  localOnly?: boolean;
}

/** 一次"写之前先拍张照"的记录。有它 UI 才敢说"这一轮能撤" */
export interface SnapshotView {
  id: string;
  reason: string;
  paths: string[];
  bytes: number;
  revertible: boolean;
  ts: number;
}

/** 一次回滚的结果。三类分开列，因为后果完全不同 */
export interface RollbackView {
  targetRun: string;
  restored: number;
  dropped: number;
  skipped: number;
  ts: number;
}

/**
 * 主助理的一次追问。
 *
 * `answered` 和 `answer` 必须分开：`answered=true + answer=null` 是"等超时了，
 * 它按假设继续了"，`answered=false` 是"还在等你回话"。两者界面上都不能显示答案，
 * 但一个要收起输入框并提示"它已经开工了"，另一个要继续等你。
 */
export interface ClarifySlot {
  id: string;
  question: string;
  hint?: string;
  options: string[];
  answer?: string | null;
  answered: boolean;
  timedOut: boolean;
  /** plan = 拆解阶段的问；execution = 执行中 ask_user 的问 */
  scope: 'plan' | 'execution';
  createdAt: number;
}

export interface DeliverableView {
  runId: string;
  path: string;
  bytes: number;
  sections: number;
  cancelled: boolean;
}

export interface TurnAttachment {
  label: string;
  path: string;
  bytes?: number;
}

export interface MessageView {
  agentId: string;
  /** 挂在哪个子任务上；空 = 面向用户的话（主助理的最终回答），右侧不展示 */
  taskId?: string;
  text: string;
  ts: number;
  final?: boolean;
}

/** 一个会话（= 一串可以互相接话的 run） */
export interface SessionView {
  id: string;
  title: string;
  /** 归属的工作区目录名；空 = 旧数据，归到主工作区。 */
  project?: string;
  runs: number;
  /** 已归档（15 天没动过自动收尾，或手动归档）。还原后回到 false。 */
  archived?: boolean;
  /** 从哪个会话分出来；空 = 根会话。 */
  parentSessionId?: string | null;
  /** 分叉点：父会话里的哪一轮之后另开。 */
  branchFromRunId?: string | null;
  createdAt: number;
  updatedAt: number;
}

/** 会话里的一轮。`answer` 是用户当时看到的回答；`summary` 是运行汇报（内部用） */
export interface TurnView {
  runId: string;
  input: string;
  summary: string;
  answer?: string;
  startedAt: number;
  /** 这一轮从开始到收尾的毫秒数；0 = 还在跑或老数据 */
  durationMs?: number;
  /** 执行器记账的 token（本地模型也有数）。老数据是 0。 */
  tokensIn?: number;
  tokensOut?: number;
  /** 分支会话里，分叉点之前的轮次来自父会话。 */
  inherited?: boolean;
  /** 这一轮落进工作区的产物文件；气泡里直接挂可点开的预览卡。 */
  attachments?: TurnAttachment[];
}

const MAX_LOG = 240;
/** 会话级流水上限。跨轮累积，给右侧子 Agent 面板用；够看很久又不至于吃内存 */
const MAX_TEAM_LOG = 900;
/** 面板上最多显示几条经验。服务端池子上限 32，这里没必要跟它一样大 */
const MAX_LESSONS = 20;
const MAX_MESSAGES = 40;
const MAX_SNAPSHOTS = 32;
const MAX_ROLLBACKS = 8;
const MAX_CLARIFIES = 4;

export type ConnState = 'connecting' | 'open' | 'closed';

interface BoardStore {
  runId?: string;
  /** 当前正在看的会话。undefined = 还没落库的新会话，第一句话提交时由服务端建 */
  sessionId?: string;
  sessions: SessionView[];
  turns: TurnView[];
  /**
   * 是否跟随最新一轮。
   *
   * 看历史会话时必须关掉：事件流是**全局广播**的，不关的话，
   * 别人（或另一个标签页）起了一轮，你正在读的这页会被整块顶掉 ——
   * 而人往往是在复盘时才去看历史，那时被顶掉最恼人。
   */
  live: boolean;
  agents: Record<string, AgentView>;
  tasks: Record<string, TaskView>;
  approvals: Record<string, ApprovalSlot>;
  clarifies: ClarifySlot[];
  messages: MessageView[];
  snapshots: SnapshotView[];
  rollbacks: RollbackView[];
  deliverables: DeliverableView[];
  /** 已沉淀的经验（memory.saved 事件收集）。判重命中不发事件，所以这里只增不减 */
  lessons: LessonView[];
  log: AppEvent[];
  /** 会话级事件流水：新一轮不清空，右侧子 Agent 面板跨轮累积用 */
  teamLog: AppEvent[];
  lastSeq: number;
  /** 本轮已见过的 seq。判重用**集合**而不是单一水位线：
   *  补拉回放（WS 连上后的 backfill）和 live 事件会赛跑 —— 水位线下
   *  "没见过的事件"也会被误丢，任务面板就永远空白（真踩过）。 */
  seen: Set<number>;
  conn: ConnState;
  busy: boolean;
  /** 服务端是否还有一轮在跑。决定「停止本轮」按钮在不在 */
  running: boolean;
  /** 本轮被用户叫停（终态）。用于顶部的模式条 */
  cancelled: boolean;
  setRunning: (v: boolean) => void;
  toggleAgent: (id: string) => void;
  setConn: (c: ConnState) => void;
  setSessions: (list: SessionView[]) => void;
  setTurns: (list: TurnView[]) => void;
  /** 切到某个会话（同时清空看板）。id 为 undefined 即"新会话" */
  openSession: (id: string | undefined, turns: TurnView[]) => void;
  setLive: (v: boolean) => void;
  apply: (e: AppEvent) => void;
  reset: () => void;
}

export interface LessonView {
  memoryId: string;
  summary: string;
  ts: number;
}

export const useBoard = create<BoardStore>((set, get) => ({
  sessions: [],
  turns: [],
  live: true,
  agents: {},
  tasks: {},
  approvals: {},
  clarifies: [],
  messages: [],
  snapshots: [],
  rollbacks: [],
  deliverables: [],
  lessons: [],
  log: [],
  teamLog: [],
  lastSeq: 0,
  seen: new Set(),
  conn: 'connecting',
  busy: false,
  running: false,
  cancelled: false,

  setRunning: (running) => set({ running }),
  toggleAgent: () => {},
  setConn: (conn) => set({ conn }),

  setSessions: (sessions) => set({ sessions }),
  setTurns: (turns) => set({ turns }),
  setLive: (live) => set({ live }),

  openSession: (sessionId, turns) =>
    set({
      sessionId,
      turns,
      runId: undefined,
      agents: {},
      tasks: {},
      approvals: {},
      clarifies: [],
      messages: [],
      snapshots: [],
      rollbacks: [],
      deliverables: [],
      lessons: [],
      log: [],
      teamLog: [],
      lastSeq: 0,
      seen: new Set(),
      busy: false,
      running: false,
      cancelled: false,
    }),

  reset: () =>
    set({
      runId: undefined,
      agents: {},
      tasks: {},
      approvals: {},
      clarifies: [],
      messages: [],
      snapshots: [],
      rollbacks: [],
      deliverables: [],
      lessons: [],
      log: [],
      teamLog: [],
      lastSeq: 0,
      seen: new Set(),
      busy: false,
      running: false,
      cancelled: false,
    }),

  apply: (e) => {
    const s = get();
    // 新一轮 run 必须整块重置。
    // 这里踩过坑：seq 是 **per-run** 的，而 lastSeq 只有一个。
    // 上一个 run 跑到 77，新一轮从 seq=1 开始 —— 不重置的话每条都会被
    // "seq <= lastSeq" 挡掉，看板从此不再更新，而且一点报错都没有。
    const isNewRun = s.runId !== undefined && e.correlation !== s.runId;
    if (!isNewRun && e.seq > 0 && s.seen.has(e.seq)) return;

    const next = isNewRun
      ? {
          runId: e.correlation,
          agents: {} as Record<string, AgentView>,
          tasks: {} as Record<string, TaskView>,
          approvals: {} as Record<string, ApprovalSlot>,
          clarifies: [] as ClarifySlot[],
          messages: [] as MessageView[],
          snapshots: [] as SnapshotView[],
          rollbacks: [] as RollbackView[],
          deliverables: [] as DeliverableView[],
          lessons: [] as LessonView[],
          log: [] as AppEvent[],
          // 新一轮不清 teamLog：右侧子 Agent 面板是**这个会话**的工作流水，
          // 每问一句就把整列换成新的，看起来就像"又开了一个对话"（用户为此困惑过）。
          teamLog: s.teamLog,
          turns: s.turns,
          lastSeq: 0,
          seen: new Set([e.seq]),
          busy: false,
          running: true,
          cancelled: false,
        }
      : {
          // 踩过的坑：这里原本写的是 `runId: s.runId`，于是**第一条事件永远赋不上 runId**
          // （isNewRun 要求 s.runId 已存在，而它此刻还是 undefined）。
          // 连带后果：新一轮 run 永远不被识别成"新一轮"，看板从此卡在上一轮不再更新。
          runId: s.runId ?? e.correlation,
          agents: { ...s.agents },
          tasks: { ...s.tasks },
          approvals: { ...s.approvals },
          clarifies: s.clarifies,
          messages: s.messages,
          snapshots: s.snapshots,
          rollbacks: s.rollbacks,
          deliverables: s.deliverables,
          lessons: s.lessons,
          log: s.log.length >= MAX_LOG ? s.log.slice(-MAX_LOG + 1) : s.log.slice(),
          teamLog: s.teamLog,
          turns: s.turns,
          lastSeq: s.lastSeq,
          seen: new Set(s.seen),
          busy: s.busy,
          running: s.running,
          cancelled: s.cancelled,
        };

    next.lastSeq = Math.max(next.lastSeq, e.seq);
    if (e.seq > 0) next.seen.add(e.seq);
    next.log.push(e);
    // 会话级流水：同一 run 的重放去重（seq 是 per-run，跨 run 不能只比数字）
    const tk = `${e.correlation}#${e.seq}`;
    if (!next.teamLog.some((x) => `${x.correlation}#${x.seq}` === tk)) {
      next.teamLog = next.teamLog.concat(e).slice(-MAX_TEAM_LOG);
    }

    switch (e.type) {
      case 'agent.status': {
        const p = e.payload;
        const prev = next.agents[p.agentId];
        next.agents[p.agentId] = {
          id: p.agentId,
          state: p.state,
          taskId: p.taskId,
          // 回待命归零：progress 是驱动方块高度的，残留 1.0 会让人以为还在跑
          progress: p.state === 'idle' ? 0 : (p.progress ?? prev?.progress ?? 0),
          detail: p.detail,
          lastTs: e.ts,
        };
        break;
      }

      case 'plan.ready':
        break;

      case 'run.started':
        // 第一次见到这一轮：run 已建好，planner 还在理解。
        // 新 run 分支已把 running 置 true，这里只负责让“理解中”有据可依。
        next.busy = true;
        next.running = true;
        break;

      case 'task.created': {
        const t = e.payload.task;
        next.tasks[t.id] = {
          id: t.id,
          title: t.title,
          state: t.state,
          assignee: t.assignee,
          progress: 0,
          attempts: t.attempts,
          createdAt: t.createdAt ?? e.ts,
          updatedAt: e.ts,
        };
        break;
      }

      case 'task.dispatched': {
        const p = e.payload;
        const t = next.tasks[p.taskId];
        if (t) {
          // 次数以派活动作为准。在 rejected 里自增会把"重做次数"变成"尝试次数"
          next.tasks[p.taskId] = {
            ...t,
            state: 'dispatched',
            assignee: p.to,
            attempts: p.attempt,
            updatedAt: e.ts,
          };
        }
        break;
      }

      case 'task.updated': {
        const p = e.payload;
        const t = next.tasks[p.taskId];
        if (t) {
          next.tasks[p.taskId] = {
            ...t,
            progress: p.progress ?? t.progress,
            updatedAt: e.ts,
          };
        }
        break;
      }

      case 'task.completed':
      case 'task.denied': {
        const p = e.payload;
        const denied = e.type === 'task.denied' || p.result.denied;
        const t = next.tasks[p.taskId];
        if (t) {
          next.tasks[p.taskId] = {
            ...t,
            state: denied ? 'denied' : 'done',
            progress: 1,
            score: denied ? undefined : p.score ?? t.score,
            rejectReason: denied ? p.result.summary : undefined,
            result: p.result,
            updatedAt: e.ts,
          };
        }
        // 所有任务都到终态就是这一轮的终态。服务端没有单独的 run.completed
        // 事件，只靠 memory.saved 收尾会漏掉"这轮没有新经验"的正常轮次，
        // 于是输入框一直显示「本轮进行中」，用户再发就被前端挡住了。
        // 只认当前 run 的事件：回放旧轮次不能把新一轮的 running 抹掉。
        if (e.correlation === next.runId && allSettled(next.tasks)) {
          next.running = false;
          next.busy = false;
        }
        break;
      }

      case 'task.rejected': {
        const p = e.payload;
        const t = next.tasks[p.taskId];
        if (t) {
          next.tasks[p.taskId] = {
            ...t,
            state: 'rejected',
            score: p.score,
            issues: p.issues,
            rejectReason: p.reason,
            updatedAt: e.ts,
          };
        }
        break;
      }

      case 'task.blocked':
      case 'task.failed': {
        const p = e.payload;
        const t = next.tasks[p.taskId];
        if (t) {
          next.tasks[p.taskId] = {
            ...t,
            state: e.type === 'task.blocked' ? 'blocked' : 'failed',
            progress: e.type === 'task.blocked' ? 0 : 1,
            score: e.type === 'task.failed' ? e.payload.score : undefined,
            rejectReason: p.reason,
            updatedAt: e.ts,
          };
        }
        // 失败是终态：所有任务都收口后，输入框必须解锁
        if (e.correlation === next.runId && allSettled(next.tasks)) {
          next.running = false;
          next.busy = false;
        }
        break;
      }

      case 'agent.message': {
        const p = e.payload;
        const msgs = next.messages.slice();
        msgs.push({
          agentId: p.agentId,
          taskId: p.taskId,
          text: p.text,
          ts: e.ts,
          final: p.final,
        });
        if (msgs.length > MAX_MESSAGES) msgs.splice(0, msgs.length - MAX_MESSAGES);
        next.messages = msgs;
        // 主助理的最终回答一到就回填当前轮次，别等整轮 settled 后再 fetchTurns。
        // 以前 answer 只在库里落定后才出现，等待期左栏一片空白，像"发了没反应"。
        if (p.final && p.agentId === 'main' && e.correlation) {
          const idx = next.turns.findIndex(
            (t) => t.runId === e.correlation && !t.answer,
          );
          if (idx >= 0) {
            // 不要再往原对象上写：它是从 store 里借来的引用，改它会绕过 set，
            // 别处拿到的还是旧对象（表现为"这一轮的答案一会儿有一会儿没有"）。
            next.turns = next.turns.map((t, k) =>
              k === idx ? { ...t, answer: p.text } : t,
            );
          }
        }
        // planner 的 final 是这一轮的收尾信号（"只记东西"的轮次没有 task.completed，
        // 也没有 memory.saved，全靠它结束）。直接对话轮没有任务，收尾正文由 main 发，
        // 同样必须解锁，否则加了 run.started 之后输入框会一直停在「正在理解任务…」。
        const noTasks = Object.keys(next.tasks).length === 0;
        const endsRun =
          p.agentId === 'planner' || (p.agentId === 'main' && noTasks);
        if (p.final && endsRun && e.correlation === next.runId) {
          next.running = false;
          next.busy = false;
        }
        break;
      }

      case 'memory.saved': {
        // 正常收尾的信号。取消轮不发这条，它走 run.cancelled。
        next.running = false;
        // 判重命中时服务端不发这条事件 —— 面板上的经验只增不减，
        // "这一轮没亮"就是没有新经验，不是丢了。
        const mp = e.payload;
        next.lessons = [
          ...next.lessons,
          { memoryId: mp.memoryId, summary: mp.summary, ts: e.ts },
        ].slice(-MAX_LESSONS);
        break;
      }

      case 'tool.call':
        break;

      case 'approval.requested': {
        const p = e.payload;
        next.approvals[p.approvalId] = {
          id: p.approvalId,
          title: p.title,
          detail: p.detail,
          risk: p.risk,
          kind: p.kind,
          agentId: p.agentId,
          taskId: p.taskId,
          createdAt: e.ts,
          localOnly: p.localOnly,
        };
        break;
      }

      case 'approval.resolved': {
        const p = e.payload;
        const slot = next.approvals[p.approvalId];
        if (slot) {
          next.approvals[p.approvalId] = { ...slot, decision: p.decision };
        }
        break;
      }

      case 'clarify.requested': {
        const p = e.payload;
        const list = next.clarifies.slice();
        list.push({
          id: p.clarifyId,
          question: p.question,
          hint: p.hint,
          options: p.options ?? [],
          answered: false,
          timedOut: false,
          scope: p.scope ?? 'plan',
          createdAt: e.ts,
        });
        if (list.length > MAX_CLARIFIES) list.splice(0, list.length - MAX_CLARIFIES);
        next.clarifies = list;
        break;
      }

      case 'clarify.resolved': {
        const p = e.payload;
        next.clarifies = next.clarifies.map((c) =>
          c.id === p.clarifyId
            ? { ...c, answered: true, answer: p.answer ?? null, timedOut: p.timedOut }
            : c,
        );
        break;
      }

      case 'workspace.snapshot': {
        const p = e.payload;
        const list = next.snapshots.slice();
        list.push({
          id: p.snapshotId,
          reason: p.reason,
          paths: p.paths,
          bytes: p.bytes,
          revertible: p.revertible,
          ts: e.ts,
        });
        // 看板不是日志库：留太多会让"能不能撤"这个问题变得不可回答
        if (list.length > MAX_SNAPSHOTS) list.splice(0, list.length - MAX_SNAPSHOTS);
        next.snapshots = list;
        break;
      }

      case 'workspace.rollback': {
        const p = e.payload;
        const list = next.rollbacks.slice();
        list.push({
          targetRun: p.targetRun,
          restored: p.restored.length,
          dropped: p.dropped.length,
          skipped: p.skipped.length,
          ts: e.ts,
        });
        if (list.length > MAX_ROLLBACKS) list.splice(0, list.length - MAX_ROLLBACKS);
        next.rollbacks = list;
        break;
      }

      case 'deliverable.saved': {
        const p = e.payload;
        next.deliverables = [...next.deliverables, {
          runId: p.runId,
          path: p.path,
          bytes: p.bytes,
          sections: p.sections,
          cancelled: p.cancelled,
        }];
        break;
      }

      case 'run.cancelled': {
        next.running = false;
        next.busy = false;
        next.cancelled = true;
        // 终态一到，所有还挂着的卡片必须收起。
        // 否则回放里会看到一张永远点不动的审批单 / 追问框，
        // 而人根本不知道那一轮已经结束了。
        next.approvals = Object.fromEntries(
          Object.entries(next.approvals).map(([k, a]) => [
            k,
            a.decision ? a : { ...a, decision: 'cancelled' as const },
          ]),
        );
        next.clarifies = next.clarifies.map((c) =>
          c.answered ? c : { ...c, answered: true, timedOut: false },
        );
        break;
      }

      case 'error':
        // 编排器报错时同样没有正常终态，别让按钮一直亮着
        next.running = false;
        break;
    }

    set(next);
  },
}));

/** 每个任务是否已收工（用于判断"整轮跑完了没"） */
export function allSettled(tasks: Record<string, TaskView>): boolean {
  const list = Object.values(tasks);
  return list.length > 0 && list.every((t) => ['done', 'failed', 'denied', 'blocked'].includes(t.state));
}

/**
 * 岗位表的**前端镜像**。默认值只是首屏兜底 —— 真正的分工以 `/api/agents`
 * 返回为准（用户在设置里改过、或后端默认换了人，这里都必须跟）。
 * 用可变对象而不是 state：这些表在渲染函数里到处读，走 React 状态
 * 意味着每个引用点都要层层传 props，而它们本质是"配置"不是"画面"。
 */
export const AGENT_ORDER: string[] = ['files', 'browser', 'writer', 'runner'];

export const AGENT_LABEL: Record<string, string> = {
  files: '文件助手',
  browser: '浏览器助手',
  writer: '写手',
  runner: '执行助手',
  main: '主助理',
  planner: '主助理',
};

export const AGENT_AVATAR: Record<string, string> = {
  main: defaultAgentAvatar('main'),
  planner: defaultAgentAvatar('planner'),
};

/**
 * 默认岗位的"名字"。
 *
 * 岗位表里的名字是职责（文件助手 / 浏览助手…），直接拿来当人名念很别扭；
 * 设置里改过的名字优先，没改过的就用这里的默认昵称。
 */
const AGENT_ROLE_LABEL: Record<string, string> = {
  files: '文件助手',
  browser: '浏览器助手',
  runner: '执行助手',
  explorer: '勘察助手',
  writer: '写手',
};

export const AGENT_NICK: Record<string, string> = {
  files: '小文',
  browser: '小览',
  runner: '小跑',
  explorer: '小察',
  writer: '小笔',
};

/** 界面上怎么称呼这位：改过名就用改的，没改过用默认昵称。 */
export function agentName(id: string): string {
  const label = AGENT_LABEL[id] ?? id;
  if (label === AGENT_ROLE_LABEL[id] && AGENT_NICK[id]) return AGENT_NICK[id];
  return label;
}

/**
 * 主 Agent 的显示名只有一个来源：助手档案里的 assistantName。
 * 岗位表里也有一条 `main`（运行时装配套要用），但它是**主 Agent 本身**，
 * 不是子 Agent，不能进 AGENT_ORDER，也不能用团队表里的旧名字覆盖档案名。
 */
let MAIN_NAME = '主助理';
let MAIN_FACE = defaultAgentAvatar('main');

export function applyMainIdentity(name?: string): void {
  const n = name?.trim();
  if (!n) return;
  MAIN_NAME = n;
  AGENT_LABEL.main = n;
  AGENT_LABEL.planner = n;
}

/** 一位子 Agent 在设置里长什么样（/api/agents 的形状） */
export interface AgentMemoryView {
  readGlobal: boolean;
  readProject: boolean;
  readPrivate: boolean;
  readPeerPrivate: boolean;
  /** 自动学习：关闭后不提炼、不落 remember（旧后端缺省 true） */
  canLearn?: boolean;
  /** 禁止自动学习的话题/关键词（命中即丢弃） */
  cannotLearn?: string[];
}

export interface AgentSpecView {
  id: string;
  name: string;
  role: string;
  /** 所属部门；空 = 不归部门。拆解器可以直接按部门名派活。 */
  dept?: string;
  avatar: string;
  tools: string[];
  enabled: boolean;
  /** 旧后端可能不返回：界面按默认值展示 */
  authority?: 'lead' | 'dispatch' | 'specialist';
  memory?: AgentMemoryView;
}

export interface ToolInfoView {
  name: string;
  label: string;
  note: string;
  risk: string;
  approval: boolean;
}

export interface DeptView {
  id: string;
  name: string;
  /** 部门长（agent id）。空 = 没有负责人，按成员顺序找人。 */
  lead: string;
  /** 这个部门管什么，进拆解器 prompt。 */
  role: string;
  /** 预留：账号系统里的「人」。现在恒为空。 */
  leadHuman?: string;
  /** 部门权限天花板：只收紧不发放。缺省全开。 */
  scope?: DeptScopeView;
}

export interface DeptScopeView {
  memoryGlobal?: boolean;
  memoryProject?: boolean;
  ledger?: boolean;
  kb?: boolean;
  /** 限定能接的项目（工作区相对路径）。空数组 = 不限定。 */
  projects?: string[];
}

export interface TeamView {
  /** 主助理的职责说明（名字/性格在助手档案里，不在这里） */
  main: { role: string };
  agents: AgentSpecView[];
  /** 组织架构。旧后端可能不返回，界面按岗位的 dept 反推。 */
  departments?: DeptView[];
  catalog: ToolInfoView[];
  active: number;
}

/** 用岗位表整体覆盖前端镜像。`main/planner` 是主 Agent，不占子 Agent 名额。
 *  只需要 id/名字/头像三个字段 —— 调用方（挂载时拉取、设置保存回执）都拿得到。 */
export function applyTeam(agents: Pick<AgentSpecView, 'id' | 'name' | 'avatar'>[]): void {
  AGENT_ORDER.length = 0;
  for (const k of Object.keys(AGENT_LABEL)) {
    if (k !== 'main' && k !== 'planner') delete AGENT_LABEL[k];
  }
  for (const k of Object.keys(AGENT_AVATAR)) {
    if (k !== 'main' && k !== 'planner') delete AGENT_AVATAR[k];
  }
  // 名字以助手档案为准，岗位表里那条 main 只负责运行时装配。
  AGENT_LABEL.main = MAIN_NAME;
  AGENT_LABEL.planner = MAIN_NAME;
  AGENT_AVATAR.main = MAIN_FACE;
  AGENT_AVATAR.planner = MAIN_FACE;
  for (const a of agents) {
    if (a.id === 'main' || a.id === 'planner') {
      if (a.avatar) {
        MAIN_FACE = a.avatar;
        AGENT_AVATAR.main = a.avatar;
        AGENT_AVATAR.planner = a.avatar;
      }
      continue;
    }
    AGENT_ORDER.push(a.id);
    AGENT_LABEL[a.id] = a.name;
    AGENT_AVATAR[a.id] = a.avatar || defaultAgentAvatar(a.id);
  }
}

/* 无头实测的观察口：ui-verify 失败时靠它把看板内部状态抓出来，
   不用在"界面没画出来"和"事件根本没到"之间瞎猜。只读，不影响任何行为。 */
if (typeof window !== 'undefined') {
  (window as unknown as Record<string, unknown>).__tbBoard = useBoard;
}
