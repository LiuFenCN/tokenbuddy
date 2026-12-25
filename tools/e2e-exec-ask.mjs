/**
 * 端到端：**执行途中追问（ask_user）**。
 *
 *     node tools/e2e-exec-ask.mjs
 *
 * #23 的追问只在拆解阶段。这一条要证明的是执行器**写到一半**也能把人拉回来：
 *
 *  1. 写手第一次工具循环调 `ask_user` → 界面通道收到追问（scope=execution）；
 *  2. 人答的那句话，作为**工具结果**回到写手的下一个 prompt（查 dump 原文）——
 *     这是"答案真进了模型"的唯一硬证据；
 *  3. 没人回答时：写手收到"没人回答，别重试"的结果，**照常继续**并交付
 *     （ask_user 的失败语义必须走"按假设继续"，不是报错）。
 *
 * 前置：cargo build
 * 环境：KEEP=1 保留现场；VERBOSE=1 打印子进程输出
 */

import { spawn } from 'node:child_process';
import { existsSync, readFileSync} from 'node:fs';
import { workspaceDir, safeRm } from './e2e-lib.mjs';
import { join } from 'node:path';

const BASE = 'http://127.0.0.1:7805';
const FAKE_PORT = '7995';
const WS_DIR = workspaceDir('e2e-exec-ask');
const DUMP = join(WS_DIR, 'prompts.jsonl');
const ANSWER = '以第二份材料为准，第一份作废';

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

async function get(path) {
  try {
    const r = await fetch(`${BASE}${path}`);
    return { status: r.status, body: await r.json().catch(() => null) };
  } catch {
    return { status: 0, body: null };
  }
}

async function until(name, fn, ms = 60_000) {
  const t0 = Date.now();
  let last;
  while (Date.now() - t0 < ms) {
    try {
      const v = await fn();
      if (v) return v;
      last = v;
    } catch {
      last = null;
    }
    await new Promise((r) => setTimeout(r, 250));
  }
  const tail = (logs.serve ?? []).slice(-5).join(' | ');
  problems.push(`等不到「${name}」（${ms}ms）${tail ? `\n  服务日志：${tail}` : ''}`);
  return null;
}

async function latestOf() {
  const d = await get('/api/latest');
  return d?.body?.runId ? d.body : null;
}

/** 等 scope=execution 的追问事件。exclude 排除上一轮 —— run 串行，
 *  但「最新一轮」切换有间隙，不排除会拿到上一轮的追问（真踩过） */
async function waitExecAsk(exclude, ms = 90_000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    const d = await latestOf();
    // latestOf 返回的已经是响应体（含 runId/sessionId/events），别再往下取 .body
    const ev = (d?.events ?? []).find(
      (e) => e.type === 'clarify.requested' && e.payload?.scope === 'execution',
    );
    if (ev && d.runId !== exclude) {
      return { ...ev, runId: d.runId, sessionId: d.sessionId };
    }
    await new Promise((r) => setTimeout(r, 250));
  }
  problems.push(`等不到 scope=execution 的追问事件（${ms}ms）`);
  return null;
}

/** 等某一轮跑完。**不能用 /api/latest 判断**：它只返回 {runId,sessionId,events}，
 *  从来没有 summary 字段（真踩过：0.3s 就跑完的 run 被空等了 120s）。
 *  完成标志和其他 e2e 一致：会话详情里这一轮的 turn.summary 落库。 */
async function waitRunDone(runId, sessionId, input, ms = 120_000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    const d = await get(`/api/sessions/${encodeURIComponent(sessionId)}`);
    const turn = (d?.body?.turns ?? []).find((t) => t.input === input);
    if (turn?.summary) {
      const rep = await get(`/api/replay/${encodeURIComponent(runId)}`);
      const err = (rep?.body?.events ?? []).find((e) => e.type === 'error');
      if (err) {
        problems.push(`这一轮报了 error：${JSON.stringify(err.payload).slice(0, 200)}`);
        return null;
      }
      return { events: rep?.body?.events ?? [], summary: turn.summary };
    }
    await new Promise((r) => setTimeout(r, 300));
  }
  problems.push(`等不到 run ${runId} 跑完（${ms}ms）`);
  return null;
}

async function main() {
  if (!process.env.KEEP && existsSync(WS_DIR)) {
    try {
      safeRm(WS_DIR);
    } catch {
      /* 上一次的现场删不动就换着用 */
    }
  }

  // 直接跑编译产物：node 跑不了 .rs（真踩过），也不用 cargo 壳，退出时好杀
  boot(join('target', 'debug', 'fakellm.exe'), [], {
    HARNESS_FAKE_PORT: FAKE_PORT,
    HARNESS_FAKE_WRITER_ASK: '1',
    HARNESS_FAKE_DUMP: DUMP,
  }, 'fake');
  await new Promise((r) => setTimeout(r, 1200));

  boot(join('target', 'debug', 'tokenbuddy.exe'), ['--serve'], {
    HARNESS_ADDR: '127.0.0.1:7805',
    HARNESS_LLM_MODEL: 'fake',
    HARNESS_LLM_BASE_URL: `http://127.0.0.1:${FAKE_PORT}/v1`,
    HARNESS_WORKSPACE: WS_DIR,
    HARNESS_APPROVAL: 'auto',
    HARNESS_CLARIFY: 'ui',
    HARNESS_ASK_TIMEOUT_SECS: '12',
    HARNESS_DB: join(WS_DIR, 'harness.db'),
  }, 'serve');
  await until('服务监听', async () => (await get('/api/health')).status === 200, 30_000);
  console.log('[health] 服务与假模型就绪');

  /* ---- 场景一：人答了，答案必须进写手的下一个 prompt ---- */
  const r = await fetch(`${BASE}/api/run`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ input: '把两份材料合成一份结论' }),
  });
  if (r.status !== 202) {
    problems.push(`提交失败：HTTP ${r.status}`);
    return finish();
  }
  const ask = await waitExecAsk(undefined);
  const run1 = ask?.runId;
  if (ask) {
    console.log(`[追问] ${ask.payload.question}`);
    const answered = await fetch(`${BASE}/api/clarify`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ clarifyId: ask.payload.clarifyId, answer: ANSWER }),
    });
    console.log(`[作答] HTTP ${answered.status}`);
  }
  const done1 = run1 ? await waitRunDone(run1, ask.sessionId, '把两份材料合成一份结论') : null;
  if (done1) console.log(`[收工] summary="${done1.summary.slice(0, 60)}…"`);

  // 硬证据：写手收到答案之后的某次请求里，tool 消息必须带着这句话原文。
  // 注意答案在 role=tool 的消息里，永远不在 user 字段 —— dump 的 tools 数组就是为此记录的
  if (existsSync(DUMP)) {
    const lines = readFileSync(DUMP, 'utf8').trim().split('\n').map((l) => JSON.parse(l));
    const toolHas = (x, s) => (x.tools ?? []).some((t) => t.content?.includes(s));
    const withAnswer = lines.filter((x) => toolHas(x, ANSWER));
    if (withAnswer.length === 0) {
      const lastWriter = [...lines].reverse().find((x) => x.kind === 'writer');
      const seen = JSON.stringify(lastWriter?.tools ?? []).slice(0, 300);
      problems.push(`没有任何一次模型请求的 tool 消息带着人给的答案 —— 工具结果没进模型。写手最后一次收到的 tool 消息：${seen}`);
    } else {
      console.log(`[证据] ${withAnswer.length} 次请求的 tool 消息含答案原文 ✅`);
    }
    // resolved 事件 scope 也是 execution
    const resolved = (done1?.events ?? []).find((e) => e.type === 'clarify.resolved');
    if (resolved && resolved.payload?.scope !== 'execution') {
      problems.push(`clarify.resolved 的 scope 不是 execution：${resolved.payload?.scope}`);
    } else if (resolved) {
      console.log('[事件] requested/resolved 成对且 scope=execution ✅');
    }
  } else {
    problems.push('没有 prompt dump 文件 —— fakellm 没收到任何请求');
  }

  /* ---- 场景二：没人答，写手照常继续 ---- */
  const r2 = await fetch(`${BASE}/api/run`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ input: '第二份：不需要回答也能出结论' }),
  });
  if (r2.status !== 202) {
    problems.push(`第二份提交失败：HTTP ${r2.status}`);
    return finish();
  }
  const ask2 = await waitExecAsk(run1);
  const run2 = ask2?.runId;
  console.log('[追问] 出现了（这次故意不答，等 ask_user 超时）');
  const done2 = run2
    ? await waitRunDone(run2, ask2.sessionId, '第二份：不需要回答也能出结论')
    : null;
  if (done2) {
    console.log(`[收工] 没人答也跑完了：${done2.summary.slice(0, 50)}…`);
    const lines = readFileSync(DUMP, 'utf8').trim().split('\n').map((l) => JSON.parse(l));
    const silent = lines.filter((x) => (x.tools ?? []).some((t) => t.content?.includes('没人回答')));
    if (silent.length === 0) {
      problems.push('没找到"没人回答"的工具结果进 prompt —— 超时文案没回给模型');
    } else {
      console.log('[证据] "没人回答，别重试"的结果进了模型 prompt ✅');
    }
  }

  return finish();
}

function finish() {
  done = true;
  for (const c of children) {
    try {
      c.kill();
    } catch { /* 已经死了 */ }
  }
  console.log('\n================ 执行途中追问结果 ================');
  if (problems.length === 0) {
    console.log('✅ 通过：ask_user 问到了人、答案进了模型 prompt、没人答也按假设继续');
  } else {
    console.log(`❌ ${problems.length} 个问题：`);
    for (const p of problems) console.log(`  - ${p}`);
    process.exitCode = 1;
  }
  process.exit(process.exitCode ?? 0);
}

main();
