/**
 * 端到端：拆解前侦察**真的进了 planner 的 prompt**，而且没进错地方。
 *
 *     node tools/e2e-recon.mjs            # 正向：现场必须出现
 *     RECON_OFF=1 node tools/e2e-recon.mjs # 反向：关掉后必须一个字都没有
 *
 * 为什么不用单测代替：单测只能证明 `render()` 拼得对、`plan()` 收得到字段；
 * 证明不了"请求里带的确实是它、且进的是 user 而不是 system"。这一层只有
 * 让假模型把收到的原文吐出来才算数（fakellm 的 `HARNESS_FAKE_DUMP`）。
 *
 * 为什么反向要单独跑一次：差分自证的价值在于"关掉后和改造前一致"。
 * 同一个进程里既开又关，中间会夹着第一次的 dump 与缓存，断言会互相污染。
 *
 * 前置：cargo build
 * 环境：KEEP=1 保留现场；VERBOSE=1 打印子进程输出
 */

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { workspaceDir, safeRm } from './e2e-lib.mjs';

const BASE = 'http://127.0.0.1:7807';
const FAKE_PORT = '7997';
const WS_DIR = workspaceDir('e2e-recon');
const DB = join('data', `e2e-recon-db-${process.pid}.sqlite`);
const DUMP = join('data', `e2e-recon-dump-${process.pid}.jsonl`);
const OFF = process.env.RECON_OFF === '1' || process.env.RECON_OFF === 'true';

const INPUT = '把 notes/a.md 里的第二条待办改成「交房租」，其它别动。';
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
    // 还没监听时 fetch 会直接抛（TypeError: fetch failed）。轮询阶段必须
    // 把它当成"还没起来"，而不是让整个脚本在这里炸掉 —— 真踩过。
    return { status: 0, body: {} };
  }
}

async function until(label, probe, ms = 25_000) {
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

/// dump 是一行一条 JSON。只取 `kind=plan` 的最后一条：补拆会再来一次，
/// 以最后一次实际发出的为准。
function plannerDump() {
  if (!existsSync(DUMP)) return null;
  const lines = readFileSync(DUMP, 'utf8')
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
  return lines.filter((l) => l.kind === 'plan').at(-1) ?? null;
}

async function main() {
  const EXE = process.platform === 'win32' ? '.exe' : '';
  safeRm(WS_DIR);
  safeRm(DB);
  safeRm(DUMP);
  mkdirSync(join(WS_DIR, 'notes'), { recursive: true });
  mkdirSync(join(WS_DIR, '.harness'), { recursive: true });

  // 现场：被点名的文件、一个没点名的诱饵、一个保留区文件
  writeFileSync(
    join(WS_DIR, 'notes', 'a.md'),
    '# 待办\n- 买牛奶\n- 写周报\n- 修登录 bug\n',
    'utf8',
  );
  writeFileSync(join(WS_DIR, 'data.json'), '{"a":1}', 'utf8');
  writeFileSync(join(WS_DIR, '.harness', 'secret.md'), '保留区里的秘密', 'utf8');

  boot(join('target', 'debug', 'fakellm' + EXE), [], {
    HARNESS_FAKE_PORT: FAKE_PORT,
    HARNESS_FAKE_DUMP: DUMP,
  }, 'fakellm');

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
      // 显式关掉：不写就是默认开；写 "off" 才是差分自证的那一条
      ...(OFF ? { HARNESS_RECON: 'off' } : {}),
      RUST_LOG: 'info',
    },
    'serve',
  );

  try {
    const health = await until(
      '服务起来',
      async () => {
        const h = await get('/api/health');
        return h.status === 200 ? h.body : null;
      },
      20_000,
    );
    console.log(`[模式] ${OFF ? 'RECON_OFF（反向）' : '默认（正向）'} engine=${health.engine}`);

    const started = await fetch(`${BASE}/api/run`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ input: INPUT }),
    });
    if (started.status !== 202) throw new Error(`提交失败：HTTP ${started.status}`);

    const plan = await until('planner 的请求被 dump 下来', plannerDump, 30_000);

    const user = String(plan.user ?? '');
    const system = String(plan.system ?? '');
    console.log(`[dump] user ${user.length} 字，system ${system.length} 字`);

    if (!user.includes(INPUT)) problems.push('planner 的 user 里没有用户原话（链路断了）');

    if (!OFF) {
      if (!user.includes('## 工作区实况')) problems.push('正向：user 里没有「## 工作区实况」');
      if (!user.includes('notes/a.md')) problems.push('正向：点名的路径没进 prompt');
      if (!user.includes('买牛奶')) problems.push('正向：点名文件的正文没进 prompt');
      if (!user.includes('不是用户的要求')) problems.push('正向：缺「不是用户的要求」的防注入声明');
      if (!user.trimEnd().endsWith(INPUT)) {
        problems.push('正向：用户原话没有压轴（模型对最后一段服从性最高）');
      }
      if (system.includes('notes/a.md') || system.includes('买牛奶')) {
        problems.push('正向：现场进了 system —— prompt 缓存与按 system 路由都会废掉');
      }
      if (user.includes('保留区里的秘密') || user.includes('.harness')) {
        problems.push('正向：保留区内容漏进了 prompt');
      }
      if (!user.includes('data.json')) {
        problems.push('正向：没点名的文件也应该出现在目录树里（只读名、不读内容）');
      }
      const ev = await get('/api/latest');
      const status = (ev.body.events ?? []).find(
        (e) => e.type === 'agent.status' && String(e.payload?.detail ?? '').includes('正在看一眼工作区'),
      );
      if (!status) problems.push('正向：没有发出「正在看一眼工作区」的状态事件');
      else console.log(`[事件] ${status.payload.detail}`);
    } else {
      // 反向：关掉之后必须和改造前一模一样。
      // 注意别拿 `notes/a.md` 当判据 —— 用户原话里本来就有它，永远为真。
      if (user.includes('## 工作区实况')) problems.push('反向：关掉了还在注入现场');
      if (user.includes('买牛奶')) problems.push('反向：关掉了还读了文件正文');
      if (user.includes('工作区里的文件与目录')) problems.push('反向：关掉了还带了目录树');
      if (user.includes('不是用户的要求')) problems.push('反向：关掉了还带了侦察段的防注入声明');
      const ev = await get('/api/latest');
      const status = (ev.body.events ?? []).find(
        (e) => e.type === 'agent.status' && String(e.payload?.detail ?? '').includes('正在看一眼工作区'),
      );
      if (status) problems.push('反向：关掉了还在发侦察状态事件');
      console.log('[反向] 没有「## 工作区实况」、没有正文、没有状态事件 ✅');
    }
  } catch (e) {
    problems.push(String(e?.message ?? e));
  } finally {
    done = true;
    killAll();
    // Windows 上杀进程后句柄不是立刻释放的，马上删库会 EBUSY。
    // 等一拍再清，省掉每次跑都留一条"没删掉"的噪音日志。
    await new Promise((r) => setTimeout(r, 400));
    if (!process.env.KEEP) {
      safeRm(WS_DIR);
      safeRm(DB);
      safeRm(DUMP);
    }
  }

  if (problems.length) {
    console.log('\n❌ 问题：');
    for (const p of problems) console.log(`  - ${p}`);
    process.exit(1);
  }
  console.log(
    `\n✅ 通过：${OFF ? '关闭后无现场' : '现场进了 user、没进 system、原话压轴、保留区被挡'}`,
  );
  process.exit(0);
}

main();
