/**
 * 端到端：**命令改的盘，也能通过 /api/rollback 撤回来**。
 *
 *     node tools/e2e-shell-rollback.mjs
 *
 * 单元/集成测试已经覆盖 `Workspace::shell_snapshot_*`，但它们都在同一个进程里调
 * `rollback_run()`。这里补的是中间最容易断的那几段：真 HTTP 服务 → 真工具调用 →
 * 真审批 → 事件流里的 `workspace.snapshot` → `POST /api/rollback` → **磁盘**。
 *
 * 场景故意把三类改动混在一次命令里，还让同一轮里再叠一次 `fs.write`：
 *   - 改坏一个已有文件 → 撤销要还原内容
 *   - 新建一个文件       → 撤销要删掉
 *   - 删掉一个已有文件   → 撤销要恢复
 *   - 之后的 fs.write    → 逆序回滚时它必须先撤，不能把 shell 的底片覆盖掉
 *
 * 前置：cargo build
 * 环境：KEEP=1 保留现场；VERBOSE=1 打印子进程输出
 */

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { workspaceDir, safeRm } from './e2e-lib.mjs';
import { join } from 'node:path';

const BASE = 'http://127.0.0.1:7804';
const FAKE_PORT = '7994';
const WS_DIR = workspaceDir('e2e-shell');
const TARGET = join(WS_DIR, 'target.txt');
const MADE = join(WS_DIR, 'made.txt');
const VICTIM = join(WS_DIR, 'victim.txt');
const OUT = join(WS_DIR, 'out.md');
const ORIGINAL = 'ORIGINAL-CONTENT';

const win = process.platform === 'win32';
/** 一条命令同时做三件事。cmd /C 与 sh -c 都能识别 `&` / `;` */
const COMMAND = win
  ? 'echo CHANGED> target.txt & echo NEW> made.txt & del victim.txt'
  : "printf CHANGED > target.txt; printf NEW > made.txt; rm -f victim.txt";

const problems = [];
const children = [];
const logs = {};
const toolsSeen = [];
let runId = null;
let asked = 0;
let resolved = 0;
let snapshotEvents = 0;
let revertibleSnapshots = 0;
let beforeRollback = null;
let report = null;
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

const EXE = win ? '.exe' : '';

async function main() {
  for (const bin of ['fakellm', 'tokenbuddy']) {
    if (!existsSync(join('target', 'debug', bin + EXE))) {
      console.error(`❌ 找不到 target/debug/${bin}${EXE}，先跑 cargo build`);
      process.exit(2);
    }
  }

  safeRm(WS_DIR);
  mkdirSync(WS_DIR, { recursive: true });
  // 预先放两个文件：一个会被改坏，一个会被删掉
  writeFileSync(TARGET, ORIGINAL);
  writeFileSync(VICTIM, '还在');

  boot(
    join('target', 'debug', 'fakellm' + EXE),
    [],
    { HARNESS_FAKE_PORT: FAKE_PORT, HARNESS_FAKE_SHELL_CMD: COMMAND },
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
      HARNESS_APPROVAL: 'ui',
      // 关键：不给 all 的话研究员手上根本没有 shell.exec
      HARNESS_TOOLS: 'all',
      HARNESS_CLARIFY: 'off',
      HARNESS_ADDR: '127.0.0.1:7804',
      RUST_LOG: 'warn',
    },
    'serve',
  );

  try {
    const health = await waitReady(`${BASE}/api/health`);
    console.log(`[health] engine=${health.engine} model=${health.model ?? '(无)'}`);
    await flow();

    beforeRollback = {
      target: existsSync(TARGET) ? readFileSync(TARGET, 'utf8') : null,
      made: existsSync(MADE),
      victim: existsSync(VICTIM),
      out: existsSync(OUT),
    };
    console.log('[改盘]', beforeRollback);
    checkChanged();
    await verifyRollback();
  } catch (e) {
    problems.push(String(e?.message ?? e));
  } finally {
    finish();
  }
}

function checkChanged() {
  if (!beforeRollback.target?.includes('CHANGED')) {
    problems.push(`命令没改坏已有文件：${JSON.stringify(beforeRollback.target)}`);
  }
  if (!beforeRollback.made) problems.push('命令没新建文件');
  if (beforeRollback.victim) problems.push('命令没删掉文件');
  if (snapshotEvents === 0) problems.push('整轮没发 workspace.snapshot 事件');
  if (revertibleSnapshots === 0) {
    problems.push('没有任何一张快照被标成可撤销 —— 撤销按钮会显示"撤不回"');
  }
  if (!toolsSeen.some((t) => t.startsWith('shell.exec:start'))) {
    problems.push(`研究员没真的调 shell.exec：${toolsSeen.join(' → ')}`);
  }
}

function flow() {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(BASE.replace(/^http/, 'ws') + '/ws');
    const timer = setTimeout(
      () => reject(new Error(`超时（60s 内没走完）\n服务日志：${(logs.serve ?? []).slice(-5).join(' | ')}`)),
      60_000,
    );
    ws.onerror = () => reject(new Error('WS 连接失败'));

    ws.onmessage = async (m) => {
      let d;
      try {
        d = JSON.parse(m.data);
      } catch {
        return;
      }
      if (d.type === 'hello') {
        const r = await fetch(`${BASE}/api/run`, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ input: '用命令整理一下工作区，然后写一份结论' }),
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
      if (d.correlation && !runId) runId = d.correlation;

      switch (d.type) {
        case 'tool.call':
          toolsSeen.push(`${d.payload.tool}:${d.payload.phase}`);
          if (d.payload.phase === 'end') {
            console.log(`[工具] ${d.payload.tool} ${d.payload.ok ? '完成' : '未成功'}`);
          }
          break;
        case 'approval.requested':
          asked += 1;
          ws.send(
            JSON.stringify({
              type: 'approval',
              approvalId: d.payload.approvalId,
              decision: 'approved',
            }),
          );
          break;
        case 'approval.resolved':
          resolved += 1;
          break;
        case 'workspace.snapshot':
          snapshotEvents += 1;
          if (d.payload.revertible) revertibleSnapshots += 1;
          console.log(
            `[快照] ${d.payload.reason} · ${d.payload.paths.length} 个文件 · revertible=${d.payload.revertible}`,
          );
          break;
        case 'error':
          problems.push(`error 事件：${JSON.stringify(d.payload).slice(0, 160)}`);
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
  report = data;
  console.log(
    `[撤销] 还原 ${data.restored?.length ?? 0} / 删除 ${data.dropped?.length ?? 0} / 撤不回 ${data.skipped?.length ?? 0}`,
  );

  const target = existsSync(TARGET) ? readFileSync(TARGET, 'utf8') : null;
  if (target !== ORIGINAL) {
    problems.push(`撤销后 target.txt 没回到原始内容：${JSON.stringify(target)}`);
  }
  if (existsSync(MADE)) problems.push('撤销后命令新建的 made.txt 还在');
  if (!existsSync(VICTIM)) problems.push('撤销后被删的 victim.txt 没恢复');
  if (existsSync(OUT)) problems.push('同一轮的 fs.write 没被逆序撤掉：out.md 还在');
  if ((data.skipped?.length ?? 0) > 0) {
    problems.push(`本该全能撤回来，却报了 skipped：${JSON.stringify(data.skipped)}`);
  }
}

function finish() {
  if (done) return;
  done = true;
  if (asked !== resolved) problems.push(`审批请求 ${asked} 次 / 结果 ${resolved} 次 —— 不成对`);
  if (asked === 0) problems.push('整轮没触发审批：命令居然没过闸门');

  console.log('\n================ shell 撤销结果 ================');
  console.log(`工具事件：${toolsSeen.join(' → ') || '(无)'}`);
  console.log(`快照事件 ${snapshotEvents} 张，其中可撤销 ${revertibleSnapshots} 张`);
  console.log(`撤销前：${JSON.stringify(beforeRollback)}`);
  console.log(
    `撤销后：target=${JSON.stringify(existsSync(TARGET) ? readFileSync(TARGET, 'utf8') : null)} made=${existsSync(MADE)} victim=${existsSync(VICTIM)} out=${existsSync(OUT)}`,
  );

  try {
    killAll();
  } catch {
    /* ignore */
  }
  if (!process.env.KEEP) safeRm(WS_DIR);
  else console.log(`（现场保留在 ${WS_DIR}）`);

  if (problems.length) {
    console.log('❌ 问题：');
    for (const p of problems) console.log(`  - ${p}`);
    process.exit(1);
  }
  console.log('✅ 通过：命令改坏/新建/删除的文件全部还原，且没盖掉同一轮 fs.write 的逆序');
  process.exit(0);
}

main();
