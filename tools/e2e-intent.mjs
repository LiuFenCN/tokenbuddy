/**
 * 端到端：意图验收三种结局都**真的落在了事件流和汇报上**。
 *
 *     node tools/e2e-intent.mjs
 *
 * 三跑（各自独立的库 + 工作区 + 端口）：
 *   met   → intent.verdict.ok = true，汇报里没有「还差」
 *   gap   → ok = false，汇报里带具体缺口，任务仍然全部交付
 *   error → ok = null（判定器坏了），整轮照样跑完，汇报不出现"已解决"
 *
 * 为什么必须端到端：单测证明编排器拿到 Verdict 会做对事，wire 测试证明请求
 * 发到了模型；只有这里能证明 **模型返回 → 判定 → 事件 → 汇报文案** 整条链
 * 在真服务里是通的，而且 error 时不会把一次故障写成"已完成"的背书。
 *
 * 前置：cargo build；cargo build --features devtools --bin fakellm
 * 环境：KEEP=1 保留现场；VERBOSE=1 打印子进程输出
 */

import { spawn } from 'node:child_process';
import { join } from 'node:path';
import { existsSync, mkdirSync, readFileSync } from 'node:fs';
import { workspaceDir, safeRm } from './e2e-lib.mjs';

const MODES = [
  { mode: 'met', app: 7811, fake: 7991 },
  { mode: 'gap', app: 7812, fake: 7992 },
  { mode: 'error', app: 7813, fake: 7993 },
];

const INPUT = '把 notes/a.md 里的第二条待办改成「交房租」，其它别动。';
const problems = [];

function boot(cmd, args, env, tag, logs) {
  const p = spawn(cmd, args, {
    env: { ...process.env, ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
    shell: false,
  });
  const keep = (b) => {
    const lines = String(b).split('\n').filter(Boolean);
    logs.push(...lines);
    if (logs.length > 40) logs.splice(0, logs.length - 40);
    if (process.env.VERBOSE) process.stdout.write(`[${tag}] ${b}`);
  };
  p.stdout.on('data', keep);
  p.stderr.on('data', keep);
  return p;
}

async function get(base, path) {
  try {
    const r = await fetch(`${base}${path}`);
    return { status: r.status, body: await r.json().catch(() => ({})) };
  } catch {
    return { status: 0, body: {} };
  }
}

async function until(label, probe, ms, tail) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    const v = await probe();
    if (v) return v;
    await new Promise((r) => setTimeout(r, 150));
  }
  throw new Error(`等不到「${label}」（${ms}ms）。服务端：${tail()}`);
}

function dumpOf(path) {
  if (!existsSync(path)) return null;
  const lines = readFileSync(path, 'utf8')
    .split('\n')
    .filter(Boolean)
    .map((l) => {
      try {
        return JSON.parse(l);
      } catch {
        return null;
      }
    })
    .filter(Boolean);
  return lines;
}

async function oneRun({ mode, app, fake }) {
  const EXE = process.platform === 'win32' ? '.exe' : '';
  const base = `http://127.0.0.1:${app}`;
  const WS = workspaceDir(`e2e-intent-${mode}`);
  const DB = join('data', `e2e-intent-${mode}-${process.pid}.sqlite`);
  const DUMP = join('data', `e2e-intent-${mode}-${process.pid}.jsonl`);
  const logs = [];

  safeRm(WS);
  safeRm(DB);
  safeRm(DUMP);
  mkdirSync(join(WS, 'notes'), { recursive: true });

  const kids = [];
  kids.push(
    boot(join('target', 'debug', `fakellm${EXE}`), [], {
      HARNESS_FAKE_PORT: String(fake),
      HARNESS_FAKE_DUMP: DUMP,
      HARNESS_FAKE_INTENT: mode,
    }, 'fakellm', logs),
  );

  kids.push(
    boot(join('target', 'debug', `tokenbuddy${EXE}`), ['--serve'], {
      HARNESS_LLM_MODEL: 'fake',
      HARNESS_LLM_BASE_URL: `http://127.0.0.1:${fake}/v1`,
      HARNESS_WORKSPACE: WS,
      HARNESS_DB: DB,
      HARNESS_APPROVAL: 'auto',
      HARNESS_CLARIFY: 'off',
      HARNESS_ADDR: `127.0.0.1:${app}`,
      RUST_LOG: 'info',
    }, 'serve', logs),
  );

  try {
    await until('服务起来', async () => {
      const h = await get(base, '/api/health');
      return h.status === 200 ? h.body : null;
    }, 25_000, () => logs.slice(-6).join(' | '));

    const started = await fetch(`${base}/api/run`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ input: INPUT }),
    });
    if (started.status !== 202) throw new Error(`提交失败：HTTP ${started.status}`);

    // 判定是整轮的最后一步：等到它，等于整轮跑完
    const ev = await until('intent.verdict 事件', async () => {
      const r = await get(base, '/api/latest');
      const list = r.body.events ?? [];
      return list.some((e) => e.type === 'intent.verdict') ? list : null;
    }, 90_000, () => logs.slice(-8).join(' | '));

    const verdict = ev.find((e) => e.type === 'intent.verdict').payload;
    const summary = ev
      .filter((e) => e.type === 'agent.message')
      .map((e) => String(e.payload?.text ?? ''))
      .join('\n');
    const completed = ev.filter((e) => e.type === 'task.completed').length;
    const failed = ev.filter((e) => e.type === 'task.failed').length;

    // 判定请求本身确实打在模型上，且带的是用户原话（不是 goal）
    const intents = (dumpOf(DUMP) ?? []).filter((d) => d.kind === 'intent');
    if (intents.length === 0) problems.push(`${mode}：模型侧没有收到意图判定请求`);
    else if (!String(intents.at(-1).user ?? '').includes(INPUT)) {
      problems.push(`${mode}：判定请求里没有用户原话`);
    }

    console.log(
      `[${mode}] ok=${verdict.ok} verdict=${verdict.verdict} ` +
        `completed=${completed} failed=${failed} 缺口=${JSON.stringify(verdict.missing ?? [])}`,
    );

    if (mode === 'met') {
      if (verdict.ok !== true) problems.push('met：事件 ok 不是 true');
      if (summary.includes('还差')) problems.push('met：汇报里多出了「还差」');
    }
    if (mode === 'gap') {
      if (verdict.ok !== false) problems.push('gap：事件 ok 不是 false');
      if (!(verdict.missing ?? []).length) problems.push('gap：事件里没有具体缺口');
      if (!summary.includes('还差')) problems.push('gap：汇报里没有「还差」');
      if (!summary.includes('没给出价格')) problems.push('gap：汇报里缺口不具体');
    }
    if (mode === 'error') {
      if (verdict.ok !== null) problems.push('error：判定失败却被写成了有结论');
      if (summary.includes('已解决')) problems.push('error：汇报里出现了「已解决」');
      // 判定故障不该把「有没有缺口」变成打回/失败；这里只要求整轮仍给出汇报，
      // 任务本身的成败由各自验收决定（fakellm 剧本里本来就会有一个任务被硬校验拦下）
      if (!summary.trim()) problems.push('error：判定故障把整轮的汇报吞掉了');
    }
    if (completed === 0) problems.push(`${mode}：没有任何任务交付（整轮没跑起来）`);
  } finally {
    for (const k of kids) {
      try {
        k.kill();
      } catch {
        /* ignore */
      }
    }
    await new Promise((r) => setTimeout(r, 400));
    if (!process.env.KEEP) {
      safeRm(WS);
      safeRm(DB);
      safeRm(DUMP);
    }
  }
}

async function main() {
  for (const m of MODES) {
    try {
      await oneRun(m);
    } catch (e) {
      problems.push(`${m.mode}：${String(e?.message ?? e)}`);
    }
  }

  if (problems.length) {
    console.log('\n❌ 问题：');
    for (const p of problems) console.log(`  - ${p}`);
    process.exit(1);
  }
  console.log('\n✅ 通过：met / gap / error 三种结局都正确落到事件与汇报，任务状态不受影响');
  process.exit(0);
}

main();
