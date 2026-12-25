/**
 * 演示用运行时：不调任何模型，按角色产出固定套路的"作业"。
 *
 * 它存在的意义不是冒充智能，而是把**状态机跑通**：
 *   - 第一次故意交出不合格的东西（少产出 / 内容太薄），逼出打回与返工
 *   - 第二次带着 feedback 交合格版本
 *   - 途中会发 agent.message / tool.call / 审批请求，把事件流铺满
 *
 * 换成真模型时，这个类整个删掉，Orchestrator 一行不用改。
 */
import { asToolCallId, type AgentId, type Artifact, type RiskLevel, type TaskResult } from '../shared/entities.ts';
import { newId } from '../shared/events.ts';
import type { AgentRuntime, RunCtx } from '../core/runtime.ts';

export type MockProfile = 'research' | 'write' | 'check';

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

export class MockRuntime implements AgentRuntime {
  readonly id: string;
  private readonly profile: MockProfile;
  private readonly delayMs: number;

  constructor(id: string, profile: MockProfile, delayMs = 40) {
    this.id = id;
    this.profile = profile;
    this.delayMs = delayMs;
  }

  async run(ctx: RunCtx): Promise<TaskResult> {
    const { task, attempt, emit, feedback } = ctx;
    const agentId = task.assignee ?? ('unknown' as AgentId);

    emit('agent.message', {
      agentId,
      taskId: task.id,
      text:
        feedback.length > 0
          ? `收到 ${feedback.length} 条意见，按「${feedback[0].suggestion ?? feedback[0].message}」改。`
          : this.opening(),
      final: true,
      speakable: false,
    });

    const callId = asToolCallId(newId('tc'));
    const tool = this.profile === 'research' ? 'web.search' : this.profile === 'write' ? 'file.write' : 'db.query';
    const risk: RiskLevel = this.profile === 'write' ? 'local_write' : 'read';

    emit('tool.call', { toolCallId: callId, agentId, taskId: task.id, tool, risk, phase: 'start', argsDigest: `q=${task.title}` });
    await sleep(this.delayMs);
    emit('tool.call', { toolCallId: callId, agentId, taskId: task.id, tool, risk, phase: 'end', ok: true, durationMs: this.delayMs });

    // 写盘这类动作必须过审批；被拒就降级交出纯文本
    let approved = true;
    if (this.profile === 'write') {
      approved = await ctx.requestApproval({
        kind: 'tool',
        risk: 'local_write',
        title: '写入文件 briefing.md',
        detail: `任务「${task.title}」要把正文落到工作区，覆盖已有同名文件。`,
        expiresAt: Date.now() + 60_000,
      });
    }

    emit('agent.status', { agentId, state: 'working', taskId: task.id, progress: 0.7, detail: '整理结论' });
    await sleep(this.delayMs);

    const result = this.produce(attempt, approved);
    emit('agent.status', { agentId, state: 'working', taskId: task.id, progress: 0.95, detail: '自检' });
    return result;
  }

  private opening(): string {
    switch (this.profile) {
      case 'research':
        return '先查一手来源，再补横向对比，避免只拿二手转述。';
      case 'write':
        return '按现状 / 案例 / 判断三段来写，先不追求辞藻。';
      case 'check':
        return '逐条回源核对数字，能对上的标来源，对不上的直接标出。';
    }
  }

  private produce(attempt: number, approved: boolean): TaskResult {
    switch (this.profile) {
      case 'research': {
        // 第一次故意只给 2 条，撞硬校验 minItems:3
        const links: Artifact[] =
          attempt === 1
            ? [
                { kind: 'url', label: '来源A', value: 'https://example.com/a' },
                { kind: 'url', label: '来源B', value: 'https://example.com/b' },
              ]
            : [
                { kind: 'url', label: '来源A', value: 'https://example.com/a' },
                { kind: 'url', label: '来源B', value: 'https://example.com/b' },
                { kind: 'url', label: '来源C', value: 'https://example.com/c' },
                { kind: 'url', label: '来源D', value: 'https://example.com/d' },
              ];
        return {
          summary:
            attempt === 1
              ? '找到两组数据，先交上来。'
              : '2026 年一级市场融资额同比 +38%，二级市场估值中位数回落；口径为已披露交易，统计截至 10 月底。',
          artifacts: links,
          tokensIn: 1200,
          tokensOut: attempt === 1 ? 90 : 420,
          costUsd: 0.004,
          toolCallCount: 1,
        };
      }

      case 'write': {
        if (attempt === 1) {
          // 故意写薄，逼出软校验打回
          return {
            summary: '现状：市场在涨。案例：两家公司都做得不错。判断：未来还会涨。',
            artifacts: [],
            tokensIn: 1500,
            tokensOut: 60,
            costUsd: 0.005,
            toolCallCount: 1,
          };
        }
        const body = [
          '现状：2026 年一级市场融资额同比 +38%，但单笔均值下降，说明钱更分散；二级市场估值中位数回落约一成。',
          '案例：头部两家分别在数据层与应用层切入，收入结构差异明显——一家靠订阅，一家靠项目制。',
          '判断：短期看现金流质量而非增速；如果下一轮融资环境收紧，项目制公司承压更早。',
          '口径说明：仅统计已披露交易，未披露的未计入，因此增速可能高估。',
        ].join('\n');
        return {
          summary: body,
          artifacts: approved
            ? [{ kind: 'file', label: 'briefing.md', value: 'work/briefing.md', mime: 'text/markdown' }]
            : [],
          tokensIn: 1800,
          tokensOut: 520,
          costUsd: 0.008,
          toolCallCount: 1,
        };
      }

      case 'check':
        return {
          summary:
            '核对 4 处数字：3 处能对上来源与口径，1 处（单笔均值）只有二手转述，标为不确定，建议补一手数据后再对外。',
          artifacts: [{ kind: 'text', label: '核对清单', value: '3 项已核实 / 1 项存疑（单笔均值）' }],
          tokensIn: 900,
          tokensOut: 240,
          costUsd: 0.003,
          toolCallCount: 1,
        };
    }
  }
}
