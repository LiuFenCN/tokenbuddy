/**
 * 端到端：**主助理主动追问**。
 *
 *     node tools/e2e-clarify.mjs
 *
 * 它要回答三个问题，每一个都不能靠"界面上看着有"来回答：
 *
 *  1. 用户答的那句话，**真的进了第二次拆解**吗？（查假模型收到的 prompt 原文）
 *  2. 没人回答时，这一轮**还会不会跑完**？（这是最难查的一种故障：等超时后
 *     任务悄悄消失，而所有界面都显示"正常"）
 *  3. 超时之后再提交答案，服务端会不会**明确拒绝**而不是假装收下？
 *
 * 前置：cargo build
 * 环境：KEEP=1 保留现场；VERBOSE=1 打印子进程输出
 */

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync} from 'node:fs';
import { workspaceDir, safeRm } from './e2e-lib.mjs';
import { join } from 'node:path';

const BASE = 'http://127.0.0.1:7803';
const FAKE_PORT = '7993';
const WS_DIR = workspaceDir('e2e-clarify');
const DUMP = join(WS_DIR, 'prompts.jsonl');

/** 带 `[[ask]]` 标记 → fakellm 的拆解剧本会先反问一句 */
const TURN_ANSWERED = '[[ask]] 把资料整理成一份简报';
const TURN_SILENT = '[[ask]] 再整理另一个季度的';
const ANSWER = '2026 Q2';

const problems = [];
const children = [];
/** 每个子进程最近若干行 stderr。等超时时把服务端的真实报错带出来，
 *  否则一次"跑不完"的故障只能得到一句"等不到跑完"，然后靠猜 */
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

async function waitReady(url, ms = 20_000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    try {
      const r = await fetch(url);
      if (r.ok) return await r.json();
    } catch {
      /* 还没起来 */
    }
    await new Promise((r) => setTimeout(r, 250));
  }
  throw new Error(`等不到 ${url} 就绪`);
}

const EXE = process.platform === 'win32' ? '.exe' : '';

async function main() {
  for (const bin of ['fakellm', 'tokenbuddy']) {
    if (!existsSync(join('target', 'debug', bin + EXE))) {
      console.error(`❌ 找不到 target/debug/${bin}${EXE}，先跑 cargo build`);
      process.exit(2);
    }
  }

  safeRm(WS_DIR);
  mkdirSync(WS_DIR, { recursive: true });

  boot(
    join('target', 'debug', 'fakellm' + EXE),
    [],
    { HARNESS_FAKE_PORT: FAKE_PORT, HARNESS_FAKE_DUMP: DUMP },
    'fakellm',
  );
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
      HARNESS_APPROVAL: 'auto',
      // 关键：追问走 UI 通道，超时调到 4 秒 —— "没人回答"这条路不能真等 120 秒
      HARNESS_CLARIFY: 'ui',
      HARNESS_ASK_TIMEOUT_SECS: '4',
      HARNESS_ADDR: '127.0.0.1:7803',
      RUST_LOG: 'warn',
    },
    'serve',
  );

  try {
    await flow();
  } catch (e) {
    problems.push(String(e?.message ?? e));
  } finally {
    finish();
  }
}

/* ------------------------------------------------------------------ */

async function flow() {
  const health = await waitReady(`${BASE}/api/health`);
  console.log(`[health] engine=${health.engine} model=${health.model ?? '(无)'}`);
  if (health.engine !== 'llm') problems.push(`引擎不是 llm（是 ${health.engine}），测不到 prompt`);

  /* =============== 场景一：问了，也有人答 =============== */
  console.log('\n—— 场景一：主助理问一句，人答了 ——');
  await submit(TURN_ANSWERED);
  const asked1 = await waitClarify(TURN_ANSWERED);
  if (!asked1) return;

  console.log(`[追问] ${asked1.payload.question}`);
  if (!asked1.payload.question.includes('季度')) {
    problems.push(`追问内容不是剧本里那句：${asked1.payload.question}`);
  }
  if ((asked1.payload.options ?? []).length !== 2) {
    problems.push('追问没带预置选项 —— 前端就只剩自由输入这一条路');
  }

  // 空答案必须先被拦下：如果服务端收下 ""，planner 会以为"用户说了但什么都没说"
  const blank = await fetch(`${BASE}/api/clarify`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ clarifyId: asked1.payload.clarifyId, answer: '   ' }),
  });
  if (blank.status !== 400) problems.push(`空答案返回 ${blank.status}，应为 400`);

  const answered = await fetch(`${BASE}/api/clarify`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ clarifyId: asked1.payload.clarifyId, answer: ANSWER }),
  });
  console.log(`[作答] HTTP ${answered.status}`);
  if (answered.status !== 200) problems.push(`提交答案返回 ${answered.status}`);

  const run1 = await waitRunDone(TURN_ANSWERED);
  if (!run1) return;
  const ev1 = run1.events;
  const res1 = ev1.find((e) => e.type === 'clarify.resolved');
  if (!res1) {
    problems.push('事件流里没有 clarify.resolved —— 只有提问没有结果，回放会永远挂着一张问号卡');
  } else {
    if (res1.payload.answer !== ANSWER) {
      problems.push(`clarify.resolved 里的答案是 ${JSON.stringify(res1.payload.answer)}`);
    }
    if (res1.payload.timedOut) problems.push('有人作答却标成了 timedOut');
    const iReq = ev1.findIndex((e) => e.type === 'clarify.requested');
    const iRes = ev1.findIndex((e) => e.type === 'clarify.resolved');
    const iTask = ev1.findIndex((e) => e.type === 'task.created');
    if (!(iReq < iRes)) problems.push('requested 应该早于 resolved');
    // 追问必须在派活之前：先派了活再回头问，用户答的东西赶不上这一轮
    if (!(iRes < iTask)) problems.push('追问结果应该早于第一个 task.created');
  }
  console.log(`[收工] summary=${JSON.stringify(run1.summary.slice(0, 60))}`);
  if (!run1.summary.includes(ANSWER)) {
    problems.push(`交付汇报里没提用户补的那句（找不到「${ANSWER}」）`);
  }

  /* ---- 关键校验：答案真的进了第二次拆解 ---- */
  const p1 = planPromptsOf(TURN_ANSWERED);
  console.log(`[prompt] 这个场景里拆解被调了 ${p1.length} 次`);
  if (p1.length !== 2) {
    problems.push(`拆解调了 ${p1.length} 次，应为 2（问之前一次 + 拿到答案后一次）`);
  } else {
    if (!p1[1].user.includes(ANSWER)) {
      problems.push('第二次拆解的 prompt 里没有用户的答案 —— 追问等于白问');
    }
    if (!p1[1].user.includes('不要再追问')) {
      problems.push('第二次拆解没被明确要求"不要再问"，它随时可能再问一次');
    }
    if (p1[0].user.includes('不要再追问')) {
      problems.push('第一次拆解就被封了口，模型根本没机会提问');
    }
  }

  /* ---- 超时之后再答，必须 409 而不是静默 200 ---- */
  const stale = await fetch(`${BASE}/api/clarify`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ clarifyId: asked1.payload.clarifyId, answer: '迟到的答案' }),
  });
  if (stale.status !== 409) {
    problems.push(`对已结束的追问再作答返回 ${stale.status}，应为 409`);
  } else {
    console.log('[迟到] 已拒绝（409），不会把一段没人听的话塞回已结束的 await');
  }

  /* =============== 场景二：问了，但没人答 =============== */
  console.log('\n—— 场景二：主助理问一句，没人答 ——');
  await submit(TURN_SILENT);
  const asked2 = await waitClarify(TURN_SILENT, asked1.runId);
  if (!asked2) return;
  console.log(`[追问] ${asked2.payload.question}（这次故意不答，等它超时）`);

  // 不提交任何答案。Broker 超时（4s）后必须按假设继续，把活干完
  const run2 = await waitRunDone(TURN_SILENT, 40_000);
  if (!run2) return;

  const res2 = run2.events.find((e) => e.type === 'clarify.resolved');
  if (!res2) {
    problems.push('没人回答时连 resolved 事件都没发 —— 回放时看不出它到底等没等');
  } else {
    if (res2.payload.answer != null) {
      problems.push(`没人回答，却记下了答案 ${JSON.stringify(res2.payload.answer)}`);
    }
    if (!res2.payload.timedOut) problems.push('没人回答却没标 timedOut');
  }
  const tasks2 = run2.events.filter((e) => e.type === 'task.created').length;
  console.log(`[收工] ${tasks2} 个任务，summary=${JSON.stringify(run2.summary.slice(0, 50))}`);
  if (tasks2 === 0) problems.push('没人回答就让整轮空转：一个任务都没建');
  if (!run2.summary) problems.push('没人回答时这一轮没跑完（没有 summary）');
  if (!run2.summary.includes('没等到')) {
    problems.push('交付里没说清"这是按假设做的"——用户会以为这份东西是按他的意思做的');
  }

  const p2 = planPromptsOf(TURN_SILENT);
  if (p2.length < 2) {
    problems.push(`没人回答时拆解只调了 ${p2.length} 次，应为 2（问 + 按假设再拆）`);
  } else if (!p2[1].user.includes('最合理的默认假设')) {
    problems.push('没人回答时，第二次拆解没被要求"按假设直接拆"');
  }
}

/* ------------------------------------------------------------------ */

async function submit(input) {
  const r = await fetch(`${BASE}/api/run`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ input }),
  });
  const d = await r.json().catch(() => ({}));
  console.log(`[提交] HTTP ${r.status} sessionId=${d.sessionId ?? '(无)'}`);
  if (r.status !== 202) problems.push(`提交返回 ${r.status} ${d.error ?? ''}`);
  return d;
}

/**
 * 等到最新一轮出现 clarify.requested。
 *
 * `exclude` 是上一轮的 runId：run 是一条一条串行跑的，但"最新一轮"的切换
 * 有一个瞬间的窗口 —— 不排除的话，场景二可能拿到场景一那条早已答过的追问，
 * 于是"没人回答"这条路看似通过了，其实一次都没走到。
 */
async function waitClarify(input, exclude, ms = 30_000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    const latest = await latestOf();
    if (latest && latest.runId !== exclude) {
      const ev = (latest.events ?? []).find((e) => e.type === 'clarify.requested');
      if (ev) return { ...ev, runId: latest.runId };
    }
    await new Promise((r) => setTimeout(r, 200));
  }
  problems.push(`等不到「${input}」那一轮的追问事件`);
  return null;
}

/** 等到最新一轮跑完（出现 agent.message 的最终汇报 / run 落库） */
async function waitRunDone(input, ms = 60_000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    const latest = await latestOf();
    const err = (latest?.events ?? []).find((e) => e.type === 'error');
    if (err) {
      // 编排器把追问硬上限当成 BadPlan 抛出去时，run 会失败、不会写 summary。
      // 不提前截住的话，就得白等一整轮超时，还只得到一句"等不到跑完"。
      problems.push(`这一轮报了 error：${JSON.stringify(err.payload).slice(0, 200)}`);
      return null;
    }
    if (latest?.sessionId) {
      try {
        const d = await (
          await fetch(`${BASE}/api/sessions/${encodeURIComponent(latest.sessionId)}`)
        ).json();
        const turn = (d.turns ?? []).find((t) => t.input === input);
        if (turn?.summary) return { events: latest.events ?? [], summary: turn.summary };
      } catch {
        /* 还没落库 */
      }
    }
    await new Promise((r) => setTimeout(r, 300));
  }
  const tail = (logs.serve ?? []).slice(-6).join(' | ');
  problems.push(`等不到「${input}」跑完（超时 ${ms}ms）${tail ? `\n  服务日志：${tail}` : ''}`);
  return null;
}

async function latestOf() {
  try {
    const d = await (await fetch(`${BASE}/api/latest`)).json();
    return d?.runId ? d : null;
  } catch {
    return null;
  }
}

function planPromptsOf(marker) {
  return readDump().filter((x) => x.kind === 'plan' && x.user.includes(marker));
}

function readDump() {
  if (!existsSync(DUMP)) return [];
  return readFileSync(DUMP, 'utf8')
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
}

function finish() {
  if (done) return;
  done = true;

  console.log('\n================ 追问结果 ================');
  if (problems.length) {
    console.log('❌ 问题：');
    for (const p of problems) console.log(`  - ${p}`);
  }

  try {
    killAll();
  } catch {
    /* ignore */
  }
  if (!process.env.KEEP) safeRm(WS_DIR);
  else console.log(`（现场保留在 ${WS_DIR}）`);

  if (problems.length) process.exit(1);
  console.log('✅ 通过：答案进了第二次拆解；没人回答也能跑完并注明假设；迟到的答案被拒绝');
  process.exit(0);
}

main();
