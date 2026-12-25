/**
 * 端到端：真模型协议（fakellm 打剧本）+ 真执行器 + 真工具 + 真审批 + 真沙箱。
 *
 * 一条命令跑完，全程离线：
 *
 *     node tools/e2e-tools.mjs
 *
 * 它自己起两个进程（假模型端点 + serve），连 WS 提交任务，扮演人点批准，
 * 最后**去磁盘上查那份文件到底有没有写下来**。
 *
 * 为什么要查到磁盘这一步：工具层最容易出的错不是"报错"，而是一切都显示成功、
 * 文件却没落地（或者用户拒了却还是写下去了）。事件流撒谎的成本太低，
 * 磁盘不会撒谎。
 *
 * 前置：cargo build（脚本不会替你编译，编译失败该让人看见）
 * 环境：KEEP=1 保留工作区目录，便于失败后翻现场
 */

import { spawn } from 'node:child_process';
import {readFileSync, existsSync, mkdirSync } from 'node:fs';
import { workspaceDir, safeRm } from './e2e-lib.mjs';
import { join } from 'node:path';

const BASE = 'http://127.0.0.1:7799';
const FAKE_PORT = '7999';
const WS_DIR = workspaceDir('e2e');
const OUT_FILE = join(WS_DIR, 'out.md');

const counts = new Map();
const problems = [];
const toolsSeen = [];
let runId = null;
/** 回滚前磁盘上有没有那个文件（回滚后再查一次，两次都要对） */
let wroteBeforeRollback = false;
let contentBefore = '';
let rollbackReport = null;
let asked = 0;
let resolved = 0;
let done = false;
const children = [];

/* ---------------- 起进程 ---------------- */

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
    await new Promise((r) => setTimeout(r, 300));
  }
  throw new Error(`等不到 ${url} 就绪`);
}

/* ---------------- 流程 ---------------- */

const EXE = process.platform === 'win32' ? '.exe' : '';

async function main() {
  for (const bin of ['fakellm', 'tokenbuddy']) {
    if (!existsSync(join('target', 'debug', bin + EXE))) {
      console.error(`❌ 找不到 target/debug/${bin}${EXE}，先跑 cargo build`);
      process.exit(2);
    }
  }

  // 清场：上一轮的 out.md 会让人以为"这次写成功了"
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
      HARNESS_ADDR: '127.0.0.1:7799',
      RUST_LOG: 'info',
    },
    'serve',
  );

  try {
    const health = await waitReady(`${BASE}/api/health`);
    console.log(`[health] engine=${health.engine} model=${health.model ?? '(无)'}`);
    if (health.engine !== 'llm') problems.push(`引擎不是 llm（是 ${health.engine}），这轮测不到工具链`);

    await flow();
    // 断言分两步：先确认"真写下来了"，再确认"真撤回去了"。
    // 只查第一步会漏掉最危险的一种情况：文件写得进去，却撤不回来。
    wroteBeforeRollback = existsSync(OUT_FILE);
    if (wroteBeforeRollback) contentBefore = readFileSync(OUT_FILE, 'utf8');
    if (!wroteBeforeRollback) problems.push(`跑完没看到 ${OUT_FILE}，撤销步骤无从验证`);
    await verifyRollback();
  } catch (e) {
    problems.push(String(e?.message ?? e));
  } finally {
    finish(null);
  }
}

function flow() {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(BASE.replace(/^http/, 'ws') + '/ws');
    const timer = setTimeout(() => reject(new Error('超时（60s 内没走完）')), 60_000);

    ws.onerror = () => reject(new Error('WS 连接失败'));

    ws.onmessage = async (m) => {
      let d;
      try {
        d = JSON.parse(m.data);
      } catch {
        return;
      }

      if (d.seq && d.correlation && !runId) runId = d.correlation;
      if (d.type === 'hello') {
        console.log(`[hello] engine=${d.engine} model=${d.model ?? '(无)'}`);
        const r = await fetch(`${BASE}/api/run`, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ input: '看看工作区里有什么，然后把结论写成 out.md' }),
        });
        console.log(`[提交] HTTP ${r.status}`);
        if (r.status !== 202) problems.push(`/api/run 返回 ${r.status}`);
        return;
      }
      if (d.type === 'approval.ack') {
        if (!d.ok) problems.push(`服务端不认这张审批单：${d.approvalId}`);
        return;
      }
      if (!d.seq) return;

      counts.set(d.type, (counts.get(d.type) ?? 0) + 1);

      switch (d.type) {
        case 'tool.call':
          // 一始一终都要看见，否则时间线上这次调用是"悬空"的
          toolsSeen.push(`${d.payload.tool}:${d.payload.phase}`);
          if (d.payload.phase === 'start') console.log(`[工具] ${d.payload.tool} 开始（风险 ${d.payload.risk}）`);
          else
            console.log(
              `[工具] ${d.payload.tool} ${d.payload.ok ? '完成' : '未成功'} ${d.payload.durationMs ?? 0}ms`,
            );
          break;
        case 'approval.requested':
          asked += 1;
          console.log(`[审批] ${d.payload.title} | ${d.payload.detail.split('\n')[0]}`);
          ws.send(
            JSON.stringify({ type: 'approval', approvalId: d.payload.approvalId, decision: 'approved' }),
          );
          break;
        case 'approval.resolved':
          resolved += 1;
          console.log(`[审批结果] ${d.payload.decision}`);
          break;
        case 'task.completed':
          console.log(`[done] ${Math.round(d.payload.score ?? 0)} 分 · ${d.payload.result.artifacts.length} 个产出物`);
          break;
        case 'error':
          problems.push(`error 事件 ${d.payload.code}: ${d.payload.message}`);
          break;
        case 'memory.saved':
          clearTimeout(timer);
          ws.close();
          setTimeout(() => resolve(), 300);
          break;
      }
    };
  });
}

/* ---------------- 撤销 ---------------- */

async function verifyRollback() {
  if (!runId) {
    problems.push('没拿到 runId，无法请求撤销');
    return;
  }
  const r = await fetch(`${BASE}/api/rollback`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ runId }),
  });
  const data = await r.json().catch(() => ({}));
  if (!r.ok) {
    problems.push(`撤销失败：HTTP ${r.status} ${data.error ?? ''}`);
    return;
  }
  rollbackReport = data;
  console.log(
    `[撤销] 还原 ${data.restored?.length ?? 0} / 删除 ${data.dropped?.length ?? 0} / 撤不回 ${data.skipped?.length ?? 0}`,
  );
  if (existsSync(OUT_FILE)) {
    problems.push(`撤销之后 ${OUT_FILE} 还在磁盘上 —— 回滚没生效`);
  }
}

/* ---------------- 判定 ---------------- */

function finish(reason) {
  if (done) return;
  done = true;

  // 磁盘是唯一不会撒谎的证人
  const wroteAfter = existsSync(OUT_FILE);

  console.log('\n================ 端到端结果 ================');
  console.log(
    [...counts.entries()].sort((a, b) => b[1] - a[1]).map(([k, v]) => `  ${k.padEnd(20)} ${v}`).join('\n'),
  );
  console.log(`工具事件：${toolsSeen.join(' → ') || '(无)'}`);
  console.log(
    `out.md：写盘时 ${wroteBeforeRollback ? `已生成（${contentBefore.length} 字）` : '不存在'}；撤销后 ${
      wroteAfter ? '仍在' : '已删除'
    }`,
  );
  console.log(
    `撤销：${
      rollbackReport
        ? `还原 ${rollbackReport.restored?.length ?? 0} / 删除 ${rollbackReport.dropped?.length ?? 0} / 撤不回 ${rollbackReport.skipped?.length ?? 0}`
        : '(未执行)'
    }`,
  );

  if (reason) problems.push(reason);
  if (asked !== resolved) problems.push(`审批请求 ${asked} 次 / 结果 ${resolved} 次 —— 不成对`);
  if (asked === 0) problems.push('整轮没触发审批：写盘居然没过闸门');
  if (!toolsSeen.some((t) => t.startsWith('fs.list:start'))) problems.push('没看到 fs.list：读工具没被用上');
  if (!toolsSeen.some((t) => t.startsWith('fs.write:end'))) problems.push('没看到 fs.write:end：写工具没走完');
  if (!counts.get('task.completed')) problems.push('没有任何任务完成');
  if (!wroteBeforeRollback) {
    problems.push(`磁盘上没有 ${OUT_FILE} —— 事件说写成功了，但文件不存在`);
  } else if (!contentBefore.includes('谨慎乐观')) {
    problems.push(`out.md 内容不对：${contentBefore.slice(0, 60)}`);
  }
  if (!rollbackReport) problems.push('撤销步骤没跑（回滚能力等于没验证）');
  if (wroteAfter) problems.push(`撤销后 ${OUT_FILE} 还在 —— 回滚没生效`);

  try {
    killAll();
  } catch {
    /* ignore */
  }
  if (!process.env.KEEP) safeRm(WS_DIR);

  if (problems.length) {
    console.log('\n❌ 问题：');
    for (const p of problems) console.log(`  - ${p}`);
    process.exit(1);
  }
  console.log('\n✅ 通过：工具真跑了、审批真拦了、文件真写下来了');
  process.exit(0);
}

main();
