/**
 * 两层验收。
 *
 * 硬校验 = 代码判，规则写成可序列化的字符串（进 DB / JSON 都不变形）：
 *   nonempty               正文非空
 *   minChars:200           正文字数下限
 *   match:/https?:\/\//    正则必须命中
 *   minItems:3             产出物（Artifact）数量下限
 *   containsAll:a|b|c      关键词必须全部出现
 *
 * 未知规则一律判失败 —— 宁可卡住，也不要静默放过。
 *
 * 软校验 = LLM 判，对着 acceptance 逐条打分。见 SoftReviewer。
 */
import type { AcceptanceCriteria, ReviewIssue, Task, TaskResult } from '../shared/entities.ts';

export interface HardCheckResult {
  ok: boolean;
  failures: ReviewIssue[];
}

function flatText(r: TaskResult): string {
  return [r.summary, ...r.artifacts.map((a) => `${a.label} ${a.value}`)].join('\n');
}

export function evaluateHardRule(spec: string, result: TaskResult): { ok: boolean; detail: string } {
  const idx = spec.indexOf(':');
  const head = (idx === -1 ? spec : spec.slice(0, idx)).trim();
  const arg = idx === -1 ? '' : spec.slice(idx + 1);
  const text = flatText(result);

  switch (head) {
    case 'nonempty':
      return { ok: text.trim().length > 0, detail: '输出非空' };

    case 'minChars': {
      const n = Number(arg);
      return { ok: text.length >= n, detail: `正文 ≥ ${n} 字（实际 ${text.length}）` };
    }

    case 'match': {
      try {
        return { ok: new RegExp(arg).test(text), detail: `命中 /${arg}/` };
      } catch {
        return { ok: false, detail: `正则非法：${arg}` };
      }
    }

    case 'minItems': {
      const n = Number(arg);
      return { ok: result.artifacts.length >= n, detail: `产出物 ≥ ${n} 项（实际 ${result.artifacts.length}）` };
    }

    case 'containsAll': {
      const words = arg.split('|').map((w) => w.trim()).filter(Boolean);
      const missing = words.filter((w) => !text.includes(w));
      return {
        ok: missing.length === 0,
        detail: missing.length ? `缺少关键词：${missing.join('、')}` : `包含全部 ${words.length} 个关键词`,
      };
    }

    default:
      return { ok: false, detail: `未知校验规则：${spec}（宁可卡住也不静默放过）` };
  }
}

export function runHardChecks(criteria: AcceptanceCriteria, result: TaskResult): HardCheckResult {
  const failures: ReviewIssue[] = [];
  for (const c of criteria) {
    if (c.kind !== 'hard') continue;
    const { ok, detail } = evaluateHardRule(c.check, result);
    if (!ok) {
      failures.push({
        criterionId: c.id,
        severity: c.required === false ? 'major' : 'blocker',
        message: `硬校验未过：${c.check} —— ${detail}`,
        suggestion: '按规则补齐后重新提交，不需要重写全部内容',
      });
    }
  }
  return { ok: failures.length === 0, failures };
}

/* ------------------------------------------------------------------ *
 * 软校验
 * ------------------------------------------------------------------ */
export interface SoftReviewInput {
  task: Task;
  result: TaskResult;
  attempt: number;
}

export interface SoftReviewOutput {
  score: number;
  issues: ReviewIssue[];
  rationale: string;
}

export interface SoftReviewer {
  review(input: SoftReviewInput): Promise<SoftReviewOutput>;
}

/**
 * 演示用软校验器：不打任何模型，纯启发式。
 * 真实实现换成 LLM + acceptance_criteria 打分，接口不变。
 */
export class MockSoftReviewer implements SoftReviewer {
  async review({ task, result, attempt }: SoftReviewInput): Promise<SoftReviewOutput> {
    const soft = task.acceptance.filter((c) => c.kind === 'soft');
    const text = flatText(result);

    // 模拟"第一版内容太薄，被评审打回"
    // 短但交了产出物（如核对清单）不算单薄；又短又空手才是提纲
    const thin = text.length < 220 && result.artifacts.length === 0;
    if (thin && attempt === 1) {
      return {
        score: 58,
        issues: soft.slice(0, 1).map((c) => ({
          criterionId: c.id,
          severity: 'major' as const,
          message: `内容单薄，未满足：${c.check}`,
          suggestion: '补充数据来源与口径说明，至少给出一级/二级市场的区分',
        })),
        rationale: '缺少论证细节，像提纲而非结论。',
      };
    }

    return {
      score: 86,
      issues: [],
      rationale: soft.length ? '逐条对照验收标准，均有覆盖。' : '无软性要求，形式合规。',
    };
  }
}
