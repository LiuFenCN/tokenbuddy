/**
 * 端到端：**L3 错误模式有没有真的闭环**。
 *
 *     node tools/e2e-patterns.mjs
 *
 * 错误模式链路有四段，每段都可能"看着有代码、实际没跑通"：
 *
 *  1. **打回真的发生**：fakellm 用 `HARNESS_FAKE_REJECT=6` 把前 6 次软评审
 *     打回（同型不同措辞的「成稿缺进度百分比」），task.rejected 事件必须落流；
 *  2. **聚类沉淀**：第 3 条同型打回到位后，`kind='pattern'` 的记忆被沉淀
 *     （/api/patterns 恰好 1 条，正文带【错误模式】与全部打回原文）；
 *  3. **门槛真的拦人**：只有 2 条打回时（第 1 轮结束）patterns 必须为空
 *     —— 没有这条阴性对照，"沉淀了"可能只是门槛形同虚设；
 *  4. **注入避坑**：下一轮做相关任务（又是周报），错误模式要真的进
 *     **模型收到的用户消息**（查 prompt 原文里的【错误模式】），召回日志
 *     留下 `reason=pattern` + `injected=true` 的账，且 hits +1；
 *  5. **负反馈闭环**（第十七批）：注入 pattern 的这一轮吃 2 次打回
 *     （每轮 2 任务各 1 次），多任务轮任务级归因靠 pattern 正文与坏任务
 *     title 的字面重叠（MSG 措辞刻意含"成稿"）进归因名单 ——
 *     salience 0.5 → 命中 0.625 → ×0.75 = 0.46875，
 *     数字是编排器单测锚定的，e2e 只做端到端复核。
 *
 * 差分自证：第 1 轮的拆解 prompt 里必须**没有**【错误模式】。
 *
 * 前置：cargo build
 * 环境：KEEP=1 保留现场；VERBOSE=1 打印子进程输出
 */

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync} from 'node:fs';
import { workspaceDir, safeRm } from './e2e-lib.mjs';
import { join } from 'node:path';

const BASE = 'http://127.0.0.1:7807';
const FAKE_PORT = '7997';
const WS_DIR = workspaceDir('e2e-patterns');
const DUMP = join(WS_DIR, 'prompts.jsonl');
const DB = join(WS_DIR, 'harness.db');

const TURN1 = '第一轮：整理一份项目周报';
const TURN2 = '第二轮：再补一份周报的汇报版';
const TURN3 = '第三轮：这轮写周报，要注意进度百分比';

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
  try {
    const r = await fetch(`${BASE}${path}`);
    return { status: r.status, body: await r.json().catch(() => ({})) };
  } catch {
    return { status: 0, body: {} };
  }
}

async function post(path, body) {
  try {
    const r = await fetch(`${BASE}${path}`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body),
    });
    return { status: r.status, body: await r.json().catch(() => ({})) };
  } catch (e) {
    return { status: 0, body: { error: String(e) } };
  }
}

async function until(label, probe, ms = 30_000) {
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

/** 会话里第 n 轮写完 summary 才算这一轮真收尾了 */
async function waitTurn(sid, n) {
  return until(`会话 ${sid.slice(0, 12)} 的第 ${n} 轮`, async () => {
    const d = await get(`/api/sessions/${encodeURIComponent(sid)}`);
    const turns = d.body.turns ?? [];
    return turns.length >= n && turns[n - 1]?.summary ? turns[n - 1] : null;
  });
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
        return {};
      }
    });
}

async function main() {
  const EXE = process.platform === 'win32' ? '.exe' : '';
  safeRm(WS_DIR);
  mkdirSync(WS_DIR, { recursive: true });

  boot(
    join('target', 'debug', 'fakellm' + EXE),
    [],
    { HARNESS_FAKE_PORT: FAKE_PORT, HARNESS_FAKE_DUMP: DUMP, HARNESS_FAKE_REJECT: '6' },
    'fakellm',
  );
  boot(
    join('target', 'debug', 'tokenbuddy' + EXE),
    ['--serve'],
    {
      HARNESS_LLM_MODEL: 'fake',
      HARNESS_LLM_BASE_URL: `http://127.0.0.1:${FAKE_PORT}/v1`,
      HARNESS_WORKSPACE: WS_DIR,
      HARNESS_DB: DB,
      HARNESS_APPROVAL: 'auto',
      HARNESS_CLARIFY: 'off',
      HARNESS_ADDR: '127.0.0.1:7807',
      RUST_LOG: 'info',
    },
    'serve',
  );

  try {
    const health = await until('服务起来', async () => {
      const h = await get('/api/health');
      return h.status === 200 ? h.body : null;
    });
    console.log(`[health] engine=${health.engine}`);

    /* ---- 第 1 轮：两次打回（research + draft 各一次），门槛必须拦住 ---- */
    const r1 = await post('/api/run', { input: TURN1 });
    if (r1.status !== 202 || !r1.body.sessionId) throw new Error(`第 1 轮提交失败：${r1.status}`);
    const sid = r1.body.sessionId;
    const t1 = await waitTurn(sid, 1);
    console.log(`[第 1 轮] summary=${String(t1.summary).slice(0, 40)}…`);

    const p1 = await get('/api/patterns');
    if (p1.status !== 200) problems.push(`/api/patterns HTTP ${p1.status}`);
    if ((p1.body.patterns ?? []).length !== 0) {
      problems.push(
        `第 1 轮只有 2 次打回就沉淀了 ${p1.body.patterns.length} 条 —— ≥3 门槛形同虚设`,
      );
    } else {
      console.log('[门槛] 2 次打回未沉淀 ✅');
    }
    // 差分自证：第一轮 prompt 里不该有错误模式段
    const plans1 = readDump().filter((x) => x.kind === 'plan');
    if (plans1.length === 0) problems.push('第 1 轮没有拆解请求落盘');
    if (plans1[0]?.user?.includes('【错误模式】')) {
      problems.push('第 1 轮的拆解 prompt 里就有【错误模式】—— 后续"注入了"无从证明');
    }
    // 打回真的发生了：事件流里要有 task.rejected
    const l1 = await get('/api/latest');
    const rejected1 = (l1.body.events ?? []).filter((e) => e.type === 'task.rejected');
    if (rejected1.length === 0) problems.push('第 1 轮没有 task.rejected 事件 —— 打回剧本没生效');
    else console.log(`[打回] 第 1 轮 ${rejected1.length} 次打回落流 ✅`);

    /* ---- 第 2 轮：第 3 次打回到位 → 沉淀恰好一条错误模式 ---- */
    const r2 = await post(`/api/sessions/${encodeURIComponent(sid)}/messages`, { input: TURN2 });
    if (r2.status !== 202) problems.push(`第 2 轮提交返回 ${r2.status}`);
    await waitTurn(sid, 2);

    const pat = await until('错误模式沉淀', async () => {
      const d = await get('/api/patterns');
      return (d.body.patterns ?? []).length >= 1 ? d.body.patterns : null;
    });
    if (pat.length !== 1) {
      problems.push(`错误模式应恰好沉淀 1 条，实际 ${pat.length} 条：${JSON.stringify(pat).slice(0, 200)}`);
    }
    const row = pat[0];
    console.log(`[模式] ${String(row.title).slice(0, 40)}（hits=${row.hits}）`);
    if (!String(row.body).includes('【错误模式】')) {
      problems.push(`错误模式正文没有【错误模式】标记：${String(row.body).slice(0, 120)}`);
    }
    // 三条打回原文都必须在正文里 —— "避坑清单"不是打回记录的摘要
    for (const m of ['成稿里没写进度百分比', '成稿缺少进度百分比数据', '没有列出来']) {
      if (!String(row.body).includes(m)) {
        problems.push(`错误模式正文缺打回原文「${m}」：${String(row.body).slice(0, 160)}`);
      }
    }
    // 沉淀事件落在第 2 轮的 run 上（kind=pattern 的 memory.saved）
    const l2 = await get('/api/latest');
    const patEvents = (l2.body.events ?? []).filter(
      (e) => e.type === 'memory.saved' && e.payload?.kind === 'pattern',
    );
    if (patEvents.length !== 1) {
      problems.push(`第 2 轮应发恰好 1 条 kind=pattern 的 memory.saved，实际 ${patEvents.length}`);
    } else {
      console.log('[事件] 沉淀时刻发了 1 条 kind=pattern 的 memory.saved ✅');
    }

    /* ---- 第 3 轮：新会话做相关任务 → 错误模式必须真被注入 ---- */
    const r3 = await post('/api/run', { input: TURN3 });
    if (r3.status !== 202 || !r3.body.sessionId) throw new Error(`第 3 轮提交失败：${r3.status}`);
    const sid3 = r3.body.sessionId;
    if (sid3 === sid) problems.push('第 3 轮没开出新会话，跨会话注入无从验证');
    await waitTurn(sid3, 1);

    const plans = readDump().filter((x) => x.kind === 'plan');
    const p3 = plans[plans.length - 1];
    if (!p3?.user?.includes(TURN3)) problems.push('第 3 轮 prompt 里没有本轮用户说的话');
    if (!p3?.user?.includes('【错误模式】')) {
      problems.push('第 3 轮（相关任务）的拆解 prompt 里没有【错误模式】—— 注入避坑链路断了');
    } else {
      console.log('[注入] 第 3 轮 prompt 里带上了【错误模式】避坑清单 ✅');
    }

    // 召回日志对账：第 3 轮要有 reason=pattern 且 injected=true 的行
    const l3 = await get('/api/latest');
    const rec = await get('/api/lessons/recalls');
    if (rec.status !== 200) {
      problems.push(`/api/lessons/recalls HTTP ${rec.status}`);
    } else {
      const rows = rec.body.recalls ?? [];
      const patRows = rows.filter(
        (x) => x.reason === 'pattern' && x.injected && x.runId === l3.body.runId,
      );
      if (patRows.length === 0) {
        const anyPat = rows.find((x) => x.reason === 'pattern');
        problems.push(
          `第 3 轮召回日志里没有 reason=pattern 且 injected=true 的行 —— 注入了但没落账：${JSON.stringify(anyPat ?? {}).slice(0, 160)}`,
        );
      } else {
        console.log(`[对账] 第 3 轮 reason=pattern 的注入行 ${patRows.length} 条 ✅`);
      }
      const bad = rows.find(
        (x) => !['ranked', 'fallback', 'skill', 'pattern', 'superseded'].includes(x.reason),
      );
      if (bad) problems.push(`reason 字段异常：${JSON.stringify(bad).slice(0, 120)}`);
    }

    // 注入过就要留命中痕迹：hits 从 0 涨到 >=1
    const patAfter = await get('/api/patterns');
    const after = (patAfter.body.patterns ?? []).find((x) => x.id === row.id);
    if (!after || after.hits < 1) {
      problems.push(`错误模式注入后 hits 仍是 ${after?.hits ?? '不存在'} —— mark_lessons_hit 没覆盖 pattern`);
    } else {
      console.log(`[置信度] 错误模式 hits=${after.hits} ✅`);
    }

    /* ---- 第 3 轮的另一半：负反馈闭环 ----
       每轮固定 2 个任务、各吃 1 次打回（REJECT=6：第 1/2 轮各耗 2 次，
       第 3 轮吃第 5、6 次）。≥2 次打回 → 重罚 ×0.75。多任务轮走任务级归因：
       pattern 正文与坏任务 title「成稿：把结论落盘」共享「成稿」bigram
       （MSG 措辞刻意含"成稿"）→ 进归因名单。
       数学：0.5 --命中 +25% 剩余--> 0.625 --打回 ×0.75--> 0.46875。
       （单任务轮全跌、×0.85 软罚档的形态由编排器单测
       an_injected_pattern_gets_demoted_like_a_lesson 锚定，这里测的是
       HTTP 侧真库 + 多任务归因路径。） */
    const rejected3 = (l3.body.events ?? []).filter((e) => e.type === 'task.rejected');
    if (rejected3.length !== 2) {
      problems.push(`第 3 轮应恰好 2 次打回（REJECT=6 的最后两次），实际 ${rejected3.length}`);
    }
    const demoted = await until('pattern 负反馈落账（命中且 salience 跌破 0.5）', async () => {
      const d = await get('/api/patterns');
      const p = (d.body.patterns ?? []).find((x) => x.id === row.id);
      return p && p.hits >= 1 && p.salience < 0.5 ? p : null;
    }, 20_000);
    if (Math.abs(demoted.salience - 0.46875) > 1e-6) {
      problems.push(
        `pattern salience 应为 0.46875（0.5→0.625→×0.75），实际 ${demoted.salience} —— 负反馈数学漂了`,
      );
    } else {
      console.log('[负反馈] 注入轮打回后 pattern salience=0.46875（0.5→0.625→×0.75）✅');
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
  console.log('\n✅ 通过：打回落流、门槛拦人、同型三次沉淀、相关轮真注入、对账与命中留痕');
  process.exit(0);
}

main();
