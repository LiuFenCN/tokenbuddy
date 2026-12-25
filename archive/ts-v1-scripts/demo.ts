/**
 * 端到端演示：一句话 → 拆图 → 派活 → 验收 → 打回 → 返工 → 汇报 → 回放校验。
 *
 * 跑法（Node 22）：
 *   npm run demo
 * 等价于：
 *   node --experimental-sqlite --experimental-strip-types scripts/demo.ts
 *
 * 末尾会自动做一次"回放校验"：用 SQLite 里的事件流重放，和实时订阅得到的看板
 * 逐字段比对。不一致就说明事件流漏了东西 —— 这正是整套设计要守住的那条底线。
 */
import { mkdirSync } from 'node:fs';
import { join } from 'node:path';

import { asAgentId, type Agent } from '../src/shared/entities.ts';
import { emptyBoard, reduceBoard, replay, type BoardState } from '../src/shared/reducer.ts';
import type { AppEvent } from '../src/shared/events.ts';
import { EventBus } from '../src/core/bus.ts';
import { Orchestrator, type RunReport } from '../src/core/orchestrator.ts';
import { MockPlanner } from '../src/core/planner.ts';
import { MockSoftReviewer } from '../src/core/review.ts';
import { openStore } from '../src/core/store.ts';
import { MockRuntime } from '../src/runtimes/mock.ts';
import { classifyRisk } from '../src/runtimes/pi.ts';

const ROOT = join(import.meta.dirname, '..');
const DATA_DIR = join(ROOT, 'data');
const DB_PATH = join(DATA_DIR, 'harness.db');

const line = (s = '') => process.stdout.write(`${s}\n`);
const hr = (s: string) => line(`\n${'─'.repeat(4)} ${s} ${'─'.repeat(Math.max(0, 62 - s.length))}`);

const agents: Agent[] = [
  { id: asAgentId('researcher'), name: '研究员', role: '查证与横向对比', tools: [{ name: 'web.search', risk: 'read' }], skills: [], state: 'idle', avatarKey: 'scout', reliability: 0.72 },
  { id: asAgentId('scout2'), name: '助理研究员', role: '并行取证的第二个人', tools: [{ name: 'web.search', risk: 'read' }], skills: [], state: 'idle', avatarKey: 'scout2', reliability: 0.65 },
  { id: asAgentId('writer'), name: '写手', role: '把材料写成可读的简报', tools: [{ name: 'file.write', risk: 'local_write' }], skills: [], state: 'idle', avatarKey: 'quill', reliability: 0.81 },
  { id: asAgentId('checker'), name: '审校', role: '事实核对与不确定性标注', tools: [{ name: 'db.query', risk: 'read' }], skills: [], state: 'idle', avatarKey: 'lens', reliability: 0.88 },
];

const ICON: Record<string, string> = {
  'agent.status': '·',
  'plan.ready': '▦',
  'task.created': '＋',
  'task.dispatched': '→',
  'task.updated': '~',
  'task.completed': '✔',
  'task.rejected': '✘',
  'agent.message': '💬',
  'memory.saved': '◈',
  'tool.call': '⚙',
  'approval.requested': '⏸',
  'approval.resolved': '⏵',
  error: '⚠',
};

function describe(e: AppEvent): string {
  const p = e.payload as unknown as Record<string, unknown>;
  switch (e.type) {
    case 'agent.status':
      return `${p.agentId} → ${p.state}${p.detail ? `（${p.detail}）` : ''}`;
    case 'plan.ready':
      return `${(p.taskIds as string[]).length} 个任务 / ${(p.edges as unknown[]).length} 条依赖`;
    case 'task.created':
      return `${(p.task as { title: string }).title}`;
    case 'task.dispatched':
      return `${p.to} ← ${p.taskId}`;
    case 'task.completed':
      return `${p.taskId}（${Math.round(Number(p.durationMs))}ms）`;
    case 'task.rejected':
      return `score=${p.score ?? '-'} ${String(p.reason)}`;
    case 'agent.message':
      return `[${p.agentId}] ${String(p.text).split('\n')[0].slice(0, 46)}`;
    case 'tool.call':
      return `${p.tool} ${p.phase}${p.ok === false ? ' ✘' : ''}`;
    case 'approval.requested':
      return `${String(p.title)}（risk=${p.risk}）`;
    case 'approval.resolved':
      return `${p.decision} by ${p.by}`;
    case 'error':
      return `${p.code}: ${String(p.message).slice(0, 40)}`;
    default:
      return '';
  }
}

async function main(): Promise<void> {
  mkdirSync(DATA_DIR, { recursive: true });
  const store = await openStore(DB_PATH);
  const bus = new EventBus(store);

  hr('环境');
  line(`存储：${store.kind}${store.kind === 'sqlite' ? `（${DB_PATH}）` : '（降级，不落盘）'}`);
  line(`工具分级自检：read=${classifyRisk('read', 'read')} / write=${classifyRisk('write', 'read')} / bash=${classifyRisk('bash', 'read')}`);

  const live: BoardState = emptyBoard();
  let count = 0;
  bus.subscribe((e) => {
    count += 1;
    reduceBoard(live, e); // 与回放同一个 reducer，保证两边同源
    line(`  ${String(e.seq).padStart(2, '0')} ${ICON[e.type] ?? ' '} ${e.type.padEnd(19)} ${describe(e)}`);
  });

  const orchestrator = new Orchestrator({
    bus,
    store,
    planner: new MockPlanner(),
    reviewer: new MockSoftReviewer(),
    agents,
    runtimes: new Map(agents.map((a) => [a.id, new MockRuntime(a.id, profileOf(a.id))])),
    // 演示里替人点同意；真实系统这里等 WebSocket 的 user.approve 命令
    onApproval: async (req) => {
      const ok = req.risk !== 'external_side_effect';
      line(`     ⏸  审批：${req.title} → ${ok ? '同意' : '拒绝（外部副作用一律人工确认）'}`);
      return ok;
    },
    onLog: (s) => line(`  · ${s}`),
  });

  hr('用户说');
  const input = '帮我写一份 2026 年 AI 融资市场简报';
  line(`「${input}」`);

  hr('事件流');
  const report = await orchestrator.handle(input);

  hr('汇报');
  line(report.summary);
  line(`\n耗时 ${report.durationMs}ms · 成本 $${report.costUsd.toFixed(4)}`);

  /* ---------------- 回放校验 ---------------- */
  hr('回放校验（用落库事件重建看板，与实时比对）');
  const persisted = store.loadEvents(report.runId);
  const rebuilt = replay(persisted);

  const seqOk = persisted.every((e, i) => e.seq === i + 1);
  const approvedPairs = countPaired(persisted);
  const redoCount = persisted.filter((e) => e.type === 'task.dispatched').length - persisted.filter((e) => e.type === 'task.created').length;

  const checks: Array<[string, boolean, string]> = [
    ['事件已落库', persisted.length > 0, `${persisted.length} 条`],
    ['seq 连续无断档', seqOk, seqOk ? '1..N' : '有跳号'],
    ['实时条数 == 落库条数', count === persisted.length, `${count} vs ${persisted.length}`],
    ['回放快照与实时一致', JSON.stringify(snapshot(live)) === JSON.stringify(snapshot(rebuilt)), diffHint(live, rebuilt)],
    ['看板与主助理自述一致', boardAgrees(report, rebuilt), boardDiff(report, rebuilt)],
    ['全部任务完成', Object.values(rebuilt.tasks).every((t) => t.state === 'done'), `${Object.keys(rebuilt.tasks).length} 个`],
    ['发生过打回并重做', redoCount > 0, `重派 ${redoCount} 次`],
    ['审批请求与结果成对', approvedPairs.ok, approvedPairs.detail],
  ];

  for (const [name, ok, detail] of checks) {
    line(`  ${ok ? '✔' : '✘'} ${name}${detail ? ` —— ${detail}` : ''}`);
  }

  hr('看板快照');
  for (const t of Object.values(rebuilt.tasks)) {
    line(`  ${t.state === 'done' ? '✔' : '·'} ${t.title.padEnd(14, ' ')} ${t.state.padEnd(7)} 试 ${t.attempts} 次  ${t.score ?? '-'} 分`);
  }
  line(`  Agent：${Object.values(rebuilt.agents).map((a) => `${a.id}=${a.state}`).join('  ')}`);

  hr('排障入口（自己再验一遍）');
  line(`  sqlite3 data/harness.db "SELECT seq,type,origin FROM v_run_timeline WHERE run_id='${report.runId}' ORDER BY seq"`);

  store.close();
  const allOk = checks.every(([, ok]) => ok);
  line(`\n结论：${allOk ? '全部通过' : '有不通过项，别往下走'}`);
  if (!allOk) process.exitCode = 1;
}

/** 看板是给人和 3D 看的，它必须和主助理自己算出来的一致 —— 不一致就是事件漏字段 */
function boardAgrees(report: RunReport, board: BoardState): boolean {
  return report.tasks.every((t) => {
    const b = board.tasks[t.id];
    if (!b) return false;
    return b.state === t.state && b.attempts === t.attempts && (b.score ?? null) === (t.score ?? null);
  });
}

function boardDiff(report: RunReport, board: BoardState): string {
  const bad = report.tasks.filter((t) => {
    const b = board.tasks[t.id];
    return !b || b.state !== t.state || b.attempts !== t.attempts || (b.score ?? null) !== (t.score ?? null);
  });
  return bad.length ? `${bad.length} 个任务对不上` : `${report.tasks.length} 个任务一致`;
}

function profileOf(id: string): 'research' | 'write' | 'check' {
  if (id === 'researcher' || id === 'scout2') return 'research';
  if (id === 'writer') return 'write';
  return 'check';
}

function snapshot(b: BoardState) {
  return {
    agents: Object.fromEntries(Object.entries(b.agents).map(([k, a]) => [k, { state: a.state, task: a.currentTaskId ?? null }])),
    tasks: Object.fromEntries(Object.entries(b.tasks).map(([k, t]) => [k, { state: t.state, attempts: t.attempts, score: t.score ?? null }])),
    approvals: Object.values(b.approvals).map((a) => ({ id: a.id, decision: a.decision ?? null })).sort((x, y) => x.id.localeCompare(y.id)),
    errors: b.errors.length,
  };
}

function diffHint(a: BoardState, b: BoardState): string {
  const sa = JSON.stringify(snapshot(a));
  const sb = JSON.stringify(snapshot(b));
  if (sa === sb) return '';
  const ka = Object.keys(a.tasks);
  const lost = ka.filter((k) => !(k in b.tasks));
  return lost.length ? `回放少了 ${lost.length} 个任务` : '字段不一致';
}

function countPaired(events: AppEvent[]): { ok: boolean; detail: string } {
  const asked = new Set<string>();
  const done = new Set<string>();
  for (const e of events) {
    const p = e.payload as unknown as Record<string, unknown>;
    if (e.type === 'approval.requested') asked.add(String(p.approvalId));
    if (e.type === 'approval.resolved') done.add(String(p.approvalId));
  }
  const unpaired = [...asked].filter((id) => !done.has(id));
  return {
    ok: asked.size > 0 && unpaired.length === 0,
    detail: `${asked.size} 请求 / ${done.size} 结果${unpaired.length ? `，${unpaired.length} 条无结果` : ''}`,
  };
}

await main();
