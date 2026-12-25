/**
 * 主助理：planner + dispatcher + reviewer。
 *
 * 它只做四件事：
 *   1. 拆任务（交给 Planner，产出任务图）
 *   2. 按依赖分波次派活（同波次并发，跨波次串行）
 *   3. 两层验收（硬校验 → 软校验），不过就打回并回传意见
 *   4. 聚合人话汇报
 *
 * 它不碰渲染，也不碰模型 SDK —— 拿到的 runtimes 只是 AgentRuntime 接口。
 */
import type {
  Agent,
  AgentId,
  ReviewIssue,
  RunId,
  Task,
  TaskId,
  TaskResult,
} from '../shared/entities.ts';
import { asAgentId, asRunId, asTaskId } from '../shared/entities.ts';
import { newId } from '../shared/events.ts';
import type { EventBus, ScopedEmit } from './bus.ts';
import type { Planner, TaskDraft } from './planner.ts';
import { runHardChecks, type SoftReviewer } from './review.ts';
import type { AgentRuntime, ApprovalRequest } from './runtime.ts';
import type { Store } from './store.ts';

export interface OrchestratorOptions {
  bus: EventBus;
  store: Store;
  planner: Planner;
  reviewer: SoftReviewer;
  /** agentId → 运行时 */
  runtimes: Map<AgentId, AgentRuntime>;
  agents: Agent[];
  now?: () => number;
  /** 打回上限，默认 3；到了就转人工 */
  maxAttempts?: number;
  /** 软校验通过线，默认 75 */
  passScore?: number;
  /** 同一个 Agent 同时最多接几个任务，默认 1。
   *  人不能一边写稿一边查资料 —— 真并行靠加人，不靠把活堆给同一个人。 */
  maxPerAgent?: number;
  /** 没有 handler 时一律拒绝 —— 这是安全默认，不是偷懒 */
  onApproval?: (req: ApprovalRequest, task: Task) => Promise<boolean>;
  onLog?: (line: string) => void;
}

interface Slot {
  key: string;
  deps: string[];
  task: Task;
  attempts: number;
  score?: number;
  issues: ReviewIssue[];
  result?: TaskResult;
  outcome: 'pending' | 'done' | 'failed';
}

export interface RunReport {
  runId: RunId;
  status: 'done' | 'failed';
  summary: string;
  tasks: Array<{ id: TaskId; title: string; state: string; attempts: number; score?: number }>;
  durationMs: number;
  costUsd: number;
}

interface Verdict {
  ok: boolean;
  issues: ReviewIssue[];
  score?: number;
  reason: string;
}

export class Orchestrator {
  private readonly now: () => number;
  private readonly maxAttempts: number;
  private readonly passScore: number;
  private readonly maxPerAgent: number;

  private readonly opt: OrchestratorOptions;

  constructor(opt: OrchestratorOptions) {
    this.opt = opt;
    this.now = opt.now ?? Date.now;
    this.maxAttempts = opt.maxAttempts ?? 3;
    this.passScore = opt.passScore ?? 75;
    this.maxPerAgent = Math.max(1, opt.maxPerAgent ?? 1);
  }

  async handle(userInput: string): Promise<RunReport> {
    const startedAt = this.now();
    const runId = asRunId(newId('run'));
    this.opt.store.createRun({ id: runId, userInput, status: 'running', startedAt });

    const emit = this.opt.bus.scoped(runId, 'agent:planner');

    // 先把人摆进场景（3D 层需要知道有谁在岗），再开始拆活
    for (const a of this.opt.agents) {
      emit('agent.status', { agentId: a.id, state: 'idle', detail: '待命' });
    }

    const plan = await this.opt.planner.plan(userInput, { runId, now: startedAt });
    const slots = this.materialize(runId, plan.tasks, startedAt);
    const idOf = new Map(slots.map((s) => [s.key, s.task.id]));

    emit('plan.ready', {
      taskIds: slots.map((s) => s.task.id),
      edges: plan.tasks.flatMap((t) =>
        t.deps.map((d) => [idOf.get(d)!, idOf.get(t.key)!] as [TaskId, TaskId]),
      ),
      estimatedCostUsd: undefined,
    });
    for (const s of slots) emit('task.created', { task: s.task, rationale: plan.rationale });

    await this.schedule(slots, runId, emit);

    // 收尾：让在岗的人回到待命，否则画面里永远有人"在忙"
    for (const a of this.opt.agents) {
      emit('agent.status', { agentId: a.id, state: 'idle', detail: '待命' });
    }

    const report = this.compose(runId, slots, startedAt);
    emit('agent.message', {
      agentId: asAgentId('planner'),
      text: report.summary,
      final: true,
      speakable: true,
    });
    this.opt.store.finishRun(runId, {
      status: report.status,
      summary: report.summary,
      costUsd: report.costUsd,
      tokensIn: slots.reduce((n, s) => n + (s.result?.tokensIn ?? 0), 0),
      tokensOut: slots.reduce((n, s) => n + (s.result?.tokensOut ?? 0), 0),
      endedAt: this.now(),
    });

    return report;
  }

  /* ---------------------------------------------------------------- *
   * 调度：同波次并发，跨波次串行
   * ---------------------------------------------------------------- */
  private async schedule(slots: Slot[], runId: RunId, emit: ScopedEmit): Promise<void> {
    const byKey = new Map(slots.map((s) => [s.key, s]));
    let guard = 0;

    while (slots.some((s) => s.outcome === 'pending')) {
      if (++guard > 200) throw new Error('[orchestrator] 调度循环未收敛，检查任务图是否有环');

      const eligible = slots.filter(
        (s) => s.outcome === 'pending' && s.deps.every((d) => byKey.get(d)?.outcome === 'done'),
      );

      // 每个 Agent 限流：同一波次里一个人只领一件活，剩下的下一轮再派
      const ready: Slot[] = [];
      const busy = new Set<string>();
      for (const s of eligible) {
        const who = s.task.assignee ?? 'unassigned';
        if (busy.has(who)) continue;
        if (ready.filter((r) => (r.task.assignee ?? 'unassigned') === who).length >= this.maxPerAgent) continue;
        busy.add(who);
        ready.push(s);
      }

      if (ready.length === 0) {
        // 剩下的全被失败的上游堵死了：显式失败，别静默挂起
        for (const s of slots.filter((x) => x.outcome === 'pending')) {
          s.outcome = 'failed';
          emit('error', {
            scope: 'orchestrator',
            code: 'DEPENDENCY_FAILED',
            message: `上游任务失败，「${s.task.title}」不再执行`,
            retryable: false,
            taskId: s.task.id,
          });
        }
        return;
      }

      this.opt.onLog?.(`波次：并行 ${ready.length} 个任务 → ${ready.map((s) => s.key).join(', ')}`);
      await Promise.all(ready.map((s) => this.execute(s, runId, emit)));
    }
  }

  /* ---------------------------------------------------------------- *
   * 单个任务：派活 → 跑 → 验收 → 不过就打回重来
   * ---------------------------------------------------------------- */
  private async execute(slot: Slot, runId: RunId, emit: ScopedEmit): Promise<void> {
    const assignee = slot.task.assignee;
    if (!assignee) {
      slot.outcome = 'failed';
      emit('error', { scope: 'orchestrator', code: 'NO_ASSIGNEE', message: `「${slot.task.title}」未指派执行者`, retryable: false, taskId: slot.task.id });
      return;
    }
    const runtime = this.opt.runtimes.get(assignee);
    if (!runtime) {
      slot.outcome = 'failed';
      emit('error', { scope: 'orchestrator', code: 'NO_RUNTIME', message: `agent:${assignee} 没有可用运行时`, retryable: false, taskId: slot.task.id, agentId: assignee });
      return;
    }

    let feedback: ReviewIssue[] = [];
    for (;;) {
      slot.attempts += 1;
      const attempt = slot.attempts;

      emit('agent.status', {
        agentId: assignee,
        state: 'thinking',
        taskId: slot.task.id,
        progress: 0,
        detail: attempt === 1 ? '理解任务' : `第 ${attempt} 次返工`,
      });

      const dispatched = emit('task.dispatched', {
        taskId: slot.task.id,
        to: assignee,
        attempt,
        summary: slot.task.goal,
        acceptance: slot.task.acceptance,
        contextDigest: `goal=${slot.task.goal.length}字 deps=${slot.deps.join('+') || 'none'} feedback=${feedback.length}条`,
      });

      emit('agent.status', { agentId: assignee, state: 'working', taskId: slot.task.id, progress: 0.1, detail: '执行中' });

      const controller = new AbortController();
      const result = await runtime.run({
        runId,
        task: slot.task,
        attempt,
        emit,
        signal: controller.signal,
        feedback,
        requestApproval: (req) => this.askApproval(req, slot.task, emit),
      });

      const verdict = await this.judge(slot, result, attempt);

      if (verdict.ok) {
        slot.outcome = 'done';
        slot.result = result;
        slot.score = verdict.score;
        emit('task.completed', { taskId: slot.task.id, result, durationMs: this.now() - dispatched.ts, score: verdict.score });
        emit('agent.status', { agentId: assignee, state: 'done', taskId: slot.task.id, progress: 1, detail: '完工' });
        this.opt.onLog?.(`✔ ${slot.task.title} 通过（${verdict.score ?? '-'} 分，第 ${attempt} 次）`);
        return;
      }

      const willRetry = attempt < this.maxAttempts;
      emit('task.rejected', {
        taskId: slot.task.id,
        reason: verdict.reason,
        issues: verdict.issues,
        score: verdict.score,
        willRetry,
      });
      slot.issues = verdict.issues;
      slot.score = verdict.score;

      if (!willRetry) {
        slot.outcome = 'failed';
        emit('agent.status', { agentId: assignee, state: 'error', taskId: slot.task.id, detail: '达到重试上限' });
        emit('error', {
          scope: 'review',
          code: 'MAX_ATTEMPTS',
          message: `「${slot.task.title}」连续 ${attempt} 次未过验收，已转人工`,
          retryable: false,
          taskId: slot.task.id,
          agentId: assignee,
        });
        this.opt.onLog?.(`✘ ${slot.task.title} 转人工（${attempt} 次未过）`);
        return;
      }

      this.opt.onLog?.(`↻ ${slot.task.title} 打回（${verdict.reason}），带意见重做`);
      feedback = verdict.issues;
    }
  }

  private async judge(slot: Slot, result: TaskResult, attempt: number): Promise<Verdict> {
    const hard = runHardChecks(slot.task.acceptance, result);
    if (!hard.ok) {
      return {
        ok: false,
        issues: hard.failures,
        score: 0,
        reason: `硬校验 ${hard.failures.length} 项未过`,
      };
    }

    const hasSoft = slot.task.acceptance.some((c) => c.kind === 'soft');
    if (!hasSoft) return { ok: true, issues: [], score: 100, reason: '仅硬校验，通过' };

    const soft = await this.opt.reviewer.review({ task: slot.task, result, attempt });
    if (soft.score >= this.passScore) {
      return { ok: true, issues: [], score: soft.score, reason: soft.rationale };
    }
    return {
      ok: false,
      issues: soft.issues,
      score: soft.score,
      reason: `软校验 ${soft.score} 分 < 通过线 ${this.passScore}：${soft.rationale}`,
    };
  }

  /* ---------------------------------------------------------------- *
   * 审批：请求 → 等决定 → 记录结果（两个事件缺一不可）
   * ---------------------------------------------------------------- */
  private async askApproval(req: ApprovalRequest, task: Task, emit: ScopedEmit): Promise<boolean> {
    const approvalId = newId('apv');
    const asked = emit('approval.requested', {
      approvalId,
      kind: req.kind,
      risk: req.risk,
      taskId: task.id,
      agentId: task.assignee,
      title: req.title,
      detail: req.detail,
      expiresAt: req.expiresAt,
    });

    const handler = this.opt.onApproval;
    if (!handler) {
      emit('approval.resolved', { approvalId, taskId: task.id, decision: 'denied', by: 'system:no-handler', note: '未配置审批处理器，按拒绝处理' }, { causation: asked.id });
      return false;
    }

    const approved = await handler(req, task);
    emit(
      'approval.resolved',
      { approvalId, taskId: task.id, decision: approved ? 'approved' : 'denied', by: 'user:me', grant: 'once' },
      { causation: asked.id },
    );
    return approved;
  }

  /* ---------------------------------------------------------------- *
   * 构建与汇报
   * ---------------------------------------------------------------- */
  private materialize(runId: RunId, drafts: TaskDraft[], now: number): Slot[] {
    const idOf = new Map<string, TaskId>();
    for (const d of drafts) idOf.set(d.key, asTaskId(`t_${runId.slice(4, 10)}_${d.key}`));

    return drafts.map((d) => ({
      key: d.key,
      deps: d.deps,
      attempts: 0,
      issues: [],
      outcome: 'pending' as const,
      task: {
        id: idOf.get(d.key)!,
        runId,
        title: d.title,
        goal: d.goal,
        acceptance: d.acceptance,
        assignee: d.assignee,
        state: 'created',
        deps: d.deps.map((k) => idOf.get(k)!),
        attempts: 0,
        createdAt: now,
        updatedAt: now,
      },
    }));
  }

  private compose(runId: RunId, slots: Slot[], startedAt: number): RunReport {
    const failed = slots.filter((s) => s.outcome === 'failed');
    const costUsd = slots.reduce((n, s) => n + (s.result?.costUsd ?? 0), 0);

    const lines = [
      failed.length === 0 ? '做完了，全部验收通过。' : `做完 ${slots.length - failed.length}/${slots.length}，有 ${failed.length} 个没过。`,
      ...slots.map((s) => {
        const mark = s.outcome === 'done' ? '✔' : '✘';
        const extra = s.outcome === 'done' ? `${s.score ?? '-'} 分` : `打回 ${s.attempts} 次${s.issues.length ? '：' + s.issues[0].message : ''}`;
        return `${mark} ${s.task.title} —— ${extra}`;
      }),
    ];

    return {
      runId,
      status: failed.length === 0 ? 'done' : 'failed',
      summary: lines.join('\n'),
      tasks: slots.map((s) => ({
        id: s.task.id,
        title: s.task.title,
        state: s.outcome,
        attempts: s.attempts,
        score: s.score,
      })),
      durationMs: this.now() - startedAt,
      costUsd,
    };
  }
}

/** 给同波次并发用的空实现兜底，便于后续替换成真正的取消语义 */
export type { AgentRuntime };
