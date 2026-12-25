/**
 * 端到端：**会话层**。两轮对话，同一会话。
 *
 *     node tools/e2e-session.mjs
 *
 * 它要回答的问题只有一个，但很硬：**第二轮的 planner 有没有真的收到第一轮**
 *
 * 为什么不能用"界面上显示了上一轮"来回答：
 * 会话表、事件流、前端时间线三者都能显示上一轮，而模型可能一个字都没拿到 ——
 * 那种情况下页面看起来完全正常，回复却答非所问，且事后无从复现。
 * 所以这里去看假模型端点收到的 **prompt 原文**（`HARNESS_FAKE_DUMP`），
 * 那是唯一能证明"上下文真的传下去了"的证据。
 *
 * 全程离线。前置：cargo build
 * 环境：KEEP=1 保留工作区与 dump 文件，便于失败后翻现场
 */

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync} from 'node:fs';
import { workspaceDir, safeRm } from './e2e-lib.mjs';
import { join } from 'node:path';

const BASE = 'http://127.0.0.1:7801';
const FAKE_PORT = '7991';
const WS_DIR = workspaceDir('e2e-session');
const DUMP = join(WS_DIR, 'prompts.jsonl');

/** 第一句。特意放一个不容易撞的标记串，好在 prompt 里精确搜到它 */
const TURN1 = '第一轮：看看工作区有什么，把结论写成 note.md';
const TURN2 = '第二轮：接着上一轮的结论，再补一句风险提示';

const problems = [];
const children = [];
let done = false;

function boot(cmd, args, env, tag) {
  const p = spawn(cmd, args, {
    env: { ...process.env, ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
    shell: false,
  });
  p.stdout.on('data', (b) => process.env.VERBOSE && process.stdout.write(`[${tag}] ${b}`));
  p.stderr.on('data', (b) => process.stdout.write(`[${tag}] ${b}`));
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
      // 这里没有人在点批准，必须自动同意；本脚本测的是会话，不是审批闸门
      HARNESS_APPROVAL: 'auto',
      HARNESS_ADDR: '127.0.0.1:7801',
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

async function flow() {
  const health = await waitReady(`${BASE}/api/health`);
  console.log(`[health] engine=${health.engine} model=${health.model ?? '(无)'}`);
  if (health.engine !== 'llm') problems.push(`引擎不是 llm（是 ${health.engine}），测不到 prompt`);

  /* ---- 第一轮：POST /api/run，服务端建会话 ---- */
  const r1 = await fetch(`${BASE}/api/run`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ input: TURN1 }),
  });
  const d1 = await r1.json().catch(() => ({}));
  console.log(`[第一轮] HTTP ${r1.status} sessionId=${d1.sessionId ?? '(无)'}`);
  if (r1.status !== 202) problems.push(`第一轮提交返回 ${r1.status}`);
  const sid = d1.sessionId;
  if (!sid) {
    problems.push('POST /api/run 没回 sessionId —— 前端无从知道这句进了哪个会话');
    return;
  }
  if (!sid.startsWith('ses_')) problems.push(`会话 id 形状不对：${sid}`);

  const turn1 = await waitTurnDone(sid, 1);
  if (!turn1) return;
  console.log(`[第一轮] 已收工，summary=${JSON.stringify(turn1.summary.slice(0, 40))}`);
  if (!turn1.summary) problems.push('第一轮没写 summary —— 下一轮拿到的历史会是空的');

  /* ---- 第二轮：往同一个会话里接着说 ---- */
  const r2 = await fetch(`${BASE}/api/sessions/${encodeURIComponent(sid)}/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ input: TURN2 }),
  });
  const d2 = await r2.json().catch(() => ({}));
  console.log(`[第二轮] HTTP ${r2.status} sessionId=${d2.sessionId ?? '(无)'}`);
  if (r2.status !== 202) problems.push(`第二轮提交返回 ${r2.status} ${d2.error ?? ''}`);
  if (d2.sessionId && d2.sessionId !== sid) problems.push('第二轮进了另一个会话');

  const turn2 = await waitTurnDone(sid, 2);
  if (!turn2) return;

  /* ---- 关键校验：去模型收到的原文里找历史 ---- */
  const planPrompts = readDump().filter((x) => x.kind === 'plan');
  console.log(`[prompt] 假模型共收到 ${readDump().length} 条请求，其中拆解 ${planPrompts.length} 次`);
  if (planPrompts.length < 2) {
    problems.push(`拆解只被调了 ${planPrompts.length} 次，两轮应有 2 次`);
    return;
  }
  const [p1, p2] = planPrompts;
  if (p1.user.includes('这个会话之前已经聊过')) {
    problems.push('第一轮的 prompt 里就有历史段落 —— 那第二轮的历史无从证明');
  }
  if (!p2.user.includes('这个会话之前已经聊过')) {
    problems.push('第二轮的拆解 prompt 缺少历史段落 —— 上下文没传下去');
  }
  if (!p2.user.includes(TURN1)) {
    problems.push('第二轮的 prompt 里找不到第一轮原话');
  }
  if (!p2.user.includes(TURN2)) {
    problems.push('第二轮的 prompt 里找不到本轮用户说的那句');
  }
  // 摘要也要进：只带原话不带结论，模型得自己把上一轮重新推一遍
  const probe = turn1.summary.replace(/\s+/g, '').slice(0, 12);
  const flat = p2.user.replace(/\s+/g, '');
  if (probe && !flat.includes(probe)) {
    problems.push(`第二轮 prompt 里没有上一轮的结论（找不到「${probe}」）`);
  }

  /* ---- 会话列表与详情 ---- */
  const ls = await (await fetch(`${BASE}/api/sessions`)).json().catch(() => ({}));
  const row = (ls.sessions ?? []).find((s) => s.id === sid);
  if (!row) problems.push('会话列表里没有这个会话');
  else {
    console.log(`[列表] ${row.title} · ${row.runs} 轮`);
    if (row.runs !== 2) problems.push(`会话列表显示 ${row.runs} 轮，应为 2`);
  }

  const detail = await (await fetch(`${BASE}/api/sessions/${encodeURIComponent(sid)}`)).json().catch(() => ({}));
  const turns = detail.turns ?? [];
  console.log(`[详情] ${turns.length} 轮：${turns.map((t) => t.input.slice(0, 8)).join(' / ')}`);
  if (turns.length !== 2) problems.push(`会话详情有 ${turns.length} 轮，应为 2`);
  if (turns.length === 2 && turns[0].input !== TURN1) {
    problems.push(`详情里第一轮的原话不对：${turns[0].input}`);
  }
  if (turns.length === 2 && turns[1].input !== TURN2) {
    problems.push(`详情里第二轮的原话不对：${turns[1].input}`);
  }

  /* ---- 刷新页面这一路：/api/latest 必须能说出"最新一轮属于哪个会话" ---- */
  const latest = await (await fetch(`${BASE}/api/latest`)).json().catch(() => ({}));
  console.log(`[latest] run=${latest.runId} session=${latest.sessionId}`);
  if (latest.sessionId !== sid) {
    problems.push(`/api/latest 的 sessionId 是 ${latest.sessionId}，应为 ${sid}`);
  }
  const seqs = (latest.events ?? []).map((e) => e.seq);
  if (seqs.length === 0) problems.push('/api/latest 没有回放事件');
  else if (seqs.some((s, i) => i > 0 && s < seqs[i - 1])) {
    problems.push('回放事件不是按 seq 升序 —— 前端 replay 会得出错误状态');
  }

  /* ---- 不存在的会话要拒绝，否则会话表会长满孤儿行 ---- */
  const r404 = await fetch(`${BASE}/api/sessions/ses_nonexistent/messages`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ input: 'x' }),
  });
  if (r404.status !== 404) problems.push(`往不存在的会话发消息返回 ${r404.status}，应为 404`);
}

/** 等到会话里的第 n 轮跑完（summary 落库即为完成标志） */
async function waitTurnDone(sid, n, ms = 60_000) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    try {
      const r = await fetch(`${BASE}/api/sessions/${encodeURIComponent(sid)}`);
      if (r.ok) {
        const d = await r.json();
        const turns = d.turns ?? [];
        if (turns.length >= n && turns[n - 1].summary) return turns[n - 1];
      }
    } catch {
      /* 还没起来或者还没写库 */
    }
    await new Promise((r) => setTimeout(r, 300));
  }
  problems.push(`等不到第 ${n} 轮跑完（超时 ${ms}ms）`);
  return null;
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

  console.log('\n================ 会话层结果 ================');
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
  console.log('✅ 通过：两轮进了同一个会话，第二轮的 planner 真拿到了第一轮的原话与结论');
  process.exit(0);
}

main();
