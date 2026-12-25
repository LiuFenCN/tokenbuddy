/**
 * 端到端：**叫停本轮**。
 *
 *     node tools/e2e-cancel.mjs
 *
 * 故意把任务卡在「等待审批」上再点停止 —— 这是以前最糟的一种状态：
 * 串行锁拿着、审批单挂着、用户既不能改主意也不能发下一句，只能等满 180s。
 *
 * 它要回答的不是「按钮返回了 200」，而是四件更硬的事：
 *  1. 事件流里有没有一条说得清的终态（否则回放里那轮像凭空消失）；
 *  2. 挂着的审批单有没有被作废（否则下一句话会被一张死单挡住）；
 *  3. 会话里这一轮有没有 summary（否则下一轮取历史时会当成"没给结论"）；
 *  4. **串行锁有没有释放**（能不能立刻提交下一句）。
 *
 * 另外单独验证空闲时点停止返回 409，不会去取消一个早已结束的轮次。
 *
 * 前置：cargo build
 * 环境：KEEP=1 保留现场；VERBOSE=1 打印子进程输出
 */

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync} from 'node:fs';
import { workspaceDir, safeRm } from './e2e-lib.mjs';
import { join } from 'node:path';

const BASE = 'http://127.0.0.1:7804';
const FAKE_PORT = '7994';
const WS_DIR = workspaceDir('e2e-cancel');

const problems = [];
const children = [];
const logs = {};
let done = false;

function boot(cmd, args, env, tag) {
  const p = spawn(cmd, args, {
    env: { ...process.env, ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
    shell: false,
  });
  logs[tag] = [];
  const keep = (b) => {
    const lines = String(b).split('\n').filter(Boolean);
    logs[tag].push(...lines);
    if (logs[tag].length > 30) logs[tag].splice(0, logs[tag].length - 30);
  };
  p.stdout.on('data', (b) => {
    keep(b);
    if (process.env.VERBOSE) process.stdout.write(`[${tag}] ${b}`);
  });
  p.stderr.on('data', (b) => {
    keep(b);
    process.stdout.write(`[${tag}] ${b}`);
  });
  p.on('exit', (code) => {
    if (!done && code !== 0) problems.push(`${tag} 提前退出（code ${code}）`);
  });
  children.push(p);
  return p;
}

function killAll() {
  for (const c of children) {
    try {
      c.kill();
    } catch {
      /* ignore */
    }
  }
}

async function get(path) {
  const r = await fetch(`${BASE}${path}`);
  return { status: r.status, body: await r.json().catch(() => ({})) };
}

async function post(path, body) {
  const r = await fetch(`${BASE}${path}`, {
    method: 'POST',
    headers: body === undefined ? {} : { 'content-type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  return { status: r.status, body: await r.json().catch(() => ({})) };
}

async function waitReady(ms = 20_000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    try {
      const h = await get('/api/health');
      if (h.status === 200) return h.body;
    } catch {
      /* 还没起来 */
    }
    await new Promise((r) => setTimeout(r, 150));
  }
  throw new Error('服务没起来');
}

/** 轮询一个条件。超时把服务端最近几行日志带出来，别只说"等不到"。 */
async function until(label, probe, ms = 20_000) {
  const t0 = Date.now();
  let last;
  while (Date.now() - t0 < ms) {
    last = await probe();
    if (last) return last;
    await new Promise((r) => setTimeout(r, 150));
  }
  const tail = (logs.serve ?? []).slice(-6).join(' | ');
  throw new Error(`等不到「${label}」（${ms}ms）。服务端：${tail}`);
}

function kinds(events) {
  return (events ?? []).map((e) => e.type);
}

async function main() {
  const EXE = process.platform === 'win32' ? '.exe' : '';
  safeRm(WS_DIR);
  mkdirSync(WS_DIR, { recursive: true });

  boot(join('target', 'debug', 'fakellm' + EXE), [], { HARNESS_FAKE_PORT: FAKE_PORT }, 'fakellm');
  boot(
    join('target', 'debug', 'tokenbuddy' + EXE),
    ['--serve'],
    {
      HARNESS_LLM_MODEL: 'fake',
      HARNESS_LLM_BASE_URL: `http://127.0.0.1:${FAKE_PORT}/v1`,
      HARNESS_WORKSPACE: WS_DIR,
      // 各脚本用各自的事件库：共用 data/harness.db 会把别的脚本写进去的
      // 会话/经验混进这一轮，差分断言（'第一轮没有历史'）会随机失败
      HARNESS_DB: join(WS_DIR, 'harness.db'),
      HARNESS_APPROVAL: 'ui',
      HARNESS_ADDR: '127.0.0.1:7804',
      RUST_LOG: 'info',
    },
    'serve',
  );

  let sessionId = null;
  let cancelledRunId = null;
  let reSubmit = null;
  let idleCancel = null;

  try {
    const health = await waitReady();
    console.log(`[health] engine=${health.engine} running=${health.running}`);
    if (health.engine !== 'llm') problems.push(`引擎不是 llm（是 ${health.engine}），测不到审批等待`);

    const started = await post('/api/run', { input: '整理一份 AI Agent 赛道简报' });
    if (started.status !== 202) throw new Error(`提交失败：HTTP ${started.status} ${JSON.stringify(started.body)}`);
    sessionId = started.body.sessionId;
    if (!sessionId) problems.push('/api/run 没回 sessionId');

    // 挂在审批上，且确认锁确实被这一轮拿着
    const pending = await until(
      '审批单挂起',
      async () => {
        const h = await get('/api/health');
        return h.body.running && h.body.pendingApprovals > 0 ? h.body : null;
      },
      25_000,
    );
    console.log(`[挂起] running=${pending.running} pendingApprovals=${pending.pendingApprovals}`);

    const cancel = await post('/api/cancel');
    if (cancel.status !== 202) problems.push(`停止接口应回 202，实际 ${cancel.status}`);
    console.log(
      `[停止] 作废 ${cancel.body.cancelledApprovals} 张审批单 / ${cancel.body.cancelledClarifications} 张追问单`,
    );
    if (cancel.body.cancelledApprovals < 1) {
      problems.push('叫停时没有作废任何审批单 —— 那条链还得等满 180s 才收尾');
    }

    const latest = await until(
      'run.cancelled 终态',
      async () => {
        const l = await get('/api/latest');
        return kinds(l.body.events).includes('run.cancelled') ? l.body : null;
      },
      20_000,
    );
    cancelledRunId = latest.runId;
    const ks = kinds(latest.events);
    console.log(`[终态] run=${cancelledRunId} 事件 ${ks.length} 条`);

    // 1) 终态与说明
    if (!ks.includes('agent.message')) problems.push('取消轮缺一句人话说明，界面会静默得像崩了');
    const cancelEvent = latest.events.find((e) => e.type === 'run.cancelled');
    console.log(
      `[终态] 已完成 ${cancelEvent?.payload?.tasksDone} / 没继续 ${cancelEvent?.payload?.tasksAborted}`,
    );
    // 取消轮也要留下一份交付文档，并且明确标成"被中止"。
    // 少了它，用户事后只能从一串半截事件里猜当时做到哪一步。
    const dl = (latest.events ?? []).find((e) => e.type === 'deliverable.saved');
    if (!dl) problems.push('被中止的这一轮没留下交付文档');
    else {
      const abs = join(WS_DIR, dl.payload.path);
      if (!existsSync(abs)) problems.push(`终止文档没落盘：${abs}`);
      else {
        const text = readFileSync(abs, 'utf8');
        console.log(`[交付] ${dl.payload.path}（${text.length} 字符）`);
        if (!text.includes('被用户中止')) problems.push('取消轮的交付文档没标「被用户中止」');
        if (!text.includes('没有**自动撤销') && !text.includes('不会自动撤销')) {
          problems.push('取消轮的交付文档没提醒"写下的文件不会自动撤销"');
        }
      }
      if (dl.payload.cancelled !== true) problems.push('deliverable.saved 没标 cancelled=true');
      const readBack = await get(`/api/deliverables/${encodeURIComponent(cancelledRunId)}`);
      if (readBack.status !== 200) problems.push(`读取消轮交付物应回 200，实际 ${readBack.status}`);
    }

    const resolved = (latest.events ?? []).find((e) => e.type === 'approval.resolved');
    if (!resolved) problems.push('挂着的审批单没有补 resolved 事件，回放里那张卡会永远挂着');
    else if (resolved.payload?.decision !== 'cancelled') {
      problems.push(`审批单应记成 cancelled，实际 ${resolved.payload?.decision}`);
    }

    // 2) 挂单清空 + 锁释放
    const after = await until(
      '服务回到空闲',
      async () => {
        const h = await get('/api/health');
        return !h.body.running && h.body.pendingApprovals === 0 ? h.body : null;
      },
      10_000,
    );
    console.log(`[空闲] running=${after.running} pendingApprovals=${after.pendingApprovals}`);

    // 3) 会话里这一轮必须有 summary —— 否则下一轮会把它当"没给结论"
    const detail = await get(`/api/sessions/${encodeURIComponent(sessionId)}`);
    const turn = (detail.body.turns ?? []).find((t) => t.runId === cancelledRunId);
    if (!turn) problems.push(`会话里找不到被中止的这一轮 ${cancelledRunId}`);
    else {
      console.log(`[会话] summary = ${String(turn.summary).slice(0, 60)}…`);
      if (!String(turn.summary).includes('中止')) {
        problems.push(`这一轮的 summary 没说明被中止：${turn.summary}`);
      }
      if (!String(turn.summary).includes('撤销')) {
        problems.push('summary 没说明"写下的文件不会自动撤销" —— 取消和回滚会被混为一谈');
      }
    }

    // 4) 最硬的一条：串行锁真的放了，下一句能立刻提交
    reSubmit = await post(`/api/sessions/${encodeURIComponent(sessionId)}/messages`, {
      input: '换个角度再来一份',
    });
    if (reSubmit.status !== 202) {
      problems.push(`取消后提交下一句应回 202，实际 ${reSubmit.status} —— 锁没释放`);
    } else {
      console.log('[锁] 取消后立刻提交下一句：202 ✅');
    }

    // 收掉第二轮（它也会卡在审批），再验空闲时点停止要给 409
    await post('/api/cancel');
    await until(
      '第二轮也收尾',
      async () => {
        const h = await get('/api/health');
        return !h.body.running ? h.body : null;
      },
      20_000,
    );
    idleCancel = await post('/api/cancel');
    if (idleCancel.status !== 409) {
      problems.push(`空闲时点停止应回 409，实际 ${idleCancel.status}`);
    } else {
      console.log('[空闲] 再点停止：409 ✅');
    }
  } catch (e) {
    problems.push(String(e?.message ?? e));
  } finally {
    done = true;
    killAll();
    if (!process.env.KEEP) safeRm(WS_DIR);
  }

  if (problems.length) {
    console.log('\n❌ 问题：');
    for (const p of problems) console.log(`  - ${p}`);
    process.exit(1);
  }
  console.log('\n✅ 通过：有终态、挂单作废、会话有结论、锁释放、空闲不误停');
  process.exit(0);
}

main();
