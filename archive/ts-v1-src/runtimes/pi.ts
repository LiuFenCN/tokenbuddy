/**
 * pi-agent-core 适配器（叶子执行层）。
 *
 * 为什么用 pi 当叶子：它明确**不做**编排（官方设计上就没有 sub-agents / plan mode /
 * 权限弹窗 / MCP）。这块地由我们自己占，不会打架。
 *
 * ⚠️ 状态说明：这个文件是按 pi-agent-core 的公开接口形态写的适配层，**尚未对真实
 * 安装做过联调**（本机没装）。三个点接上真实包时需逐一确认：
 *   1. Agent 构造签名与 tools 注册方式
 *   2. beforeToolCall / afterToolCall 钩子的参数顺序与返回值语义
 *   3. 事件流是 AsyncIterable 还是回调，以及 token 用量字段名
 * 除这三点外，风险分级、审批闸门、事件翻译都是可直接复用的。
 *
 * 铁律：pi 的 JSONL session 是它的实现细节，不是我们的记录。
 * 每轮结束把关键结果落到自己的事件流，子进程崩了也不影响可回放。
 */
import { asToolCallId, type AgentId, type Artifact, type RiskLevel, type TaskResult } from '../shared/entities.ts';
import { newId } from '../shared/events.ts';
import type { AgentRuntime, RunCtx } from '../core/runtime.ts';

export interface PiRuntimeOptions {
  agentId: AgentId;
  model?: string;
  /** 包名，锁死版本时改这里（不同来源给的 scope 不一致，装之前先确认） */
  packageName?: string;
  systemPrompt?: string;
  /** 未登记的工具有多危险，默认按最保守处理 */
  defaultRisk?: RiskLevel;
}

/** 只声明我们真正用到的那几个形状，不 import 它的类型 —— 避免版本一升就编译不过 */
interface PiAgentLike {
  prompt(input: string): Promise<unknown> | AsyncIterable<unknown>;
}
interface PiModuleLike {
  Agent?: new (opts: unknown) => PiAgentLike;
  createAgent?: (opts: unknown) => PiAgentLike;
}

export class PiRuntime implements AgentRuntime {
  readonly id: string;
  private readonly agentId: AgentId;
  private readonly opts: PiRuntimeOptions;

  constructor(opts: PiRuntimeOptions) {
    this.id = opts.agentId;
    this.agentId = opts.agentId;
    this.opts = opts;
  }

  async run(ctx: RunCtx): Promise<TaskResult> {
    const mod = await this.loadModule();
    const AgentCtor = mod.Agent;
    const createAgent = mod.createAgent;
    const create: ((o: unknown) => PiAgentLike) | undefined = createAgent
      ? (o: unknown) => createAgent(o)
      : AgentCtor
        ? (o: unknown) => new AgentCtor(o)
        : undefined;
    if (!create) throw new Error('[pi] 模块里既没有 Agent 也没有 createAgent，接口形态变了，先核对版本');

    const toolCalls: Array<{ tool: string; ok: boolean }> = [];
    const artifacts: Artifact[] = [];
    let text = '';
    let denied = 0;

    const agent = create({
      model: this.opts.model,
      systemPrompt: this.opts.systemPrompt ?? SYSTEM_PROMPT,
      tools: ['read', 'write', 'edit', 'bash'],
      // 审批闸门：pi 自己没有权限弹窗，这道闸必须由我们守
      beforeToolCall: async (call: { name: string; args?: unknown }) => {
        const risk = classifyRisk(call.name, this.opts.defaultRisk ?? 'external_side_effect');
        const id = asToolCallId(newId('tc'));
        ctx.emit('tool.call', {
          toolCallId: id,
          agentId: this.agentId,
          taskId: ctx.task.id,
          tool: call.name,
          risk,
          phase: 'start',
          argsDigest: digest(call.args),
        });

        if (risk !== 'read') {
          const ok = await ctx.requestApproval({
            kind: 'tool',
            risk,
            title: `${call.name} 请求执行`,
            detail: `${digest(call.args)}`,
            expiresAt: Date.now() + 60_000,
          });
          if (!ok) {
            denied += 1;
            ctx.emit('tool.call', {
              toolCallId: id,
              agentId: this.agentId,
              taskId: ctx.task.id,
              tool: call.name,
              risk,
              phase: 'denied',
              ok: false,
            });
            return false; // 让 pi 跳过这次调用，而不是整个任务失败
          }
        }

        ctx.emit('tool.call', {
          toolCallId: id,
          agentId: this.agentId,
          taskId: ctx.task.id,
          tool: call.name,
          risk,
          phase: 'end',
          ok: true,
        });
        toolCalls.push({ tool: call.name, ok: true });
        return true;
      },
      afterToolCall: async (call: { name: string; result?: unknown }) => {
        if (call.name === 'write' || call.name === 'edit') {
          const path = extractPath(call.result);
          if (path) artifacts.push({ kind: 'file', label: path.split(/[\\/]/).pop() ?? path, value: path });
        }
      },
    });

    const stream = agent.prompt(buildPrompt(ctx));
    if (isAsyncIterable(stream)) {
      for await (const chunk of stream) {
        const piece = extractText(chunk);
        if (!piece) continue;
        text += piece;
        // 流式分包：UI 按 streamId 累加，不要每片都新建气泡
        ctx.emit('agent.message', {
          agentId: this.agentId,
          taskId: ctx.task.id,
          text: piece,
          streamId: newId('st'),
          final: false,
        });
      }
    } else {
      text = extractText(await stream) || '';
    }

    ctx.emit('agent.message', {
      agentId: this.agentId,
      taskId: ctx.task.id,
      text: text.trim() || '(无输出)',
      final: true,
    });

    if (text.trim().length === 0) {
      throw new Error('[pi] 模型返回空输出，按失败处理，不交给验收');
    }

    return {
      summary: text.trim(),
      artifacts,
      toolCallCount: toolCalls.length,
    };
  }

  private async loadModule(): Promise<PiModuleLike> {
    const name = this.opts.packageName ?? '@mariozechner/pi-agent-core';
    try {
      return (await import(/* @vite-ignore */ name)) as PiModuleLike;
    } catch {
      throw new Error(
        `[pi] 未安装 ${name}。先 npm i ${name}（装前确认 scope：@mariozechner 与 @earendil-works 都出现过），` +
          '或改用 MockRuntime 继续跑状态机。',
      );
    }
  }
}

const SYSTEM_PROMPT = [
  '你是一个只负责单件任务的工作者，不做任务拆分，不跟其他 Agent 商量。',
  '验收标准已随任务给出，逐条对照后再交。',
  '工具使用克制：读文件优先于猜，写文件前说明改了什么。',
  '不确定的地方直接标出，不要编造来源。',
].join('\n');

function buildPrompt(ctx: RunCtx): string {
  const { task, feedback, attempt } = ctx;
  const lines = [
    `# 任务：${task.title}`,
    task.goal,
    '',
    '## 验收标准',
    ...task.acceptance.map((c) => `- [${c.kind === 'hard' ? '硬' : '软'}] ${c.check}`),
  ];
  if (attempt > 1 && feedback.length) {
    lines.push('', `## 上一版被打回（第 ${attempt - 1} 次）`, ...feedback.map((f) => `- ${f.message}${f.suggestion ? `（建议：${f.suggestion}）` : ''}`));
    lines.push('只改这些问题，不要重写已经合格的部分。');
  }
  return lines.join('\n');
}

/** 默认分级：读安全，写要审批，bash 一律当外部副作用（它什么都能干） */
export function classifyRisk(tool: string, fallback: RiskLevel): RiskLevel {
  switch (tool) {
    case 'read':
      return 'read';
    case 'write':
    case 'edit':
      return 'local_write';
    case 'bash':
    case 'shell':
      return 'external_side_effect';
    default:
      return fallback;
  }
}

function digest(args: unknown): string {
  if (args === undefined) return '(无参数)';
  const s = typeof args === 'string' ? args : JSON.stringify(args);
  return s.length > 160 ? `${s.slice(0, 160)}…` : s;
}

function extractText(chunk: unknown): string {
  if (typeof chunk === 'string') return chunk;
  if (chunk && typeof chunk === 'object') {
    const c = chunk as Record<string, unknown>;
    for (const k of ['text', 'delta', 'content']) {
      if (typeof c[k] === 'string') return c[k] as string;
    }
  }
  return '';
}

function extractPath(result: unknown): string | undefined {
  if (result && typeof result === 'object') {
    const r = result as Record<string, unknown>;
    if (typeof r.path === 'string') return r.path;
  }
  return undefined;
}

function isAsyncIterable(x: unknown): x is AsyncIterable<unknown> {
  return !!x && typeof x === 'object' && Symbol.asyncIterator in (x as object);
}
