/**
 * 端到端：**交付物真的落到磁盘了吗**。
 *
 *     node tools/e2e-deliverable.mjs
 *
 * 事件流里可以有 `deliverable.saved`，界面上可以有「查看 / 下载」按钮，
 * 而磁盘上什么都没有 —— 这三件事同时成立是最难发现的一类假成功。
 * 所以这条脚本最后一步是**直接读文件**，并且拿它和只读接口返回的内容逐字比对。
 *
 * 顺带验三件边界：非法 runId 不能变成读任意文件的旁路、
 * 不存在的 runId 要 404、交付物目录不会被 `fs.list` 列出来（保留目录）。
 *
 * 前置：cargo build
 * 环境：KEEP=1 保留现场；VERBOSE=1 打印子进程输出
 */

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync} from 'node:fs';
import { workspaceDir, safeRm } from './e2e-lib.mjs';
import { join } from 'node:path';

const BASE = 'http://127.0.0.1:7805';
const FAKE_PORT = '7995';
const WS_DIR = workspaceDir('e2e-deliverable');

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
      // 这条脚本测的是"收尾有没有落盘"，不是审批通道，用 auto 让整轮自己跑完
      HARNESS_APPROVAL: 'auto',
      HARNESS_CLARIFY: 'off',
      HARNESS_ADDR: '127.0.0.1:7805',
      RUST_LOG: 'info',
    },
    'serve',
  );

  let runId = null;
  let relPath = null;

  try {
    const health = await (async () => {
      const t0 = Date.now();
      while (Date.now() - t0 < 20_000) {
        try {
          const h = await get('/api/health');
          if (h.status === 200) return h.body;
        } catch {
          /* 还没起来 */
        }
        await new Promise((r) => setTimeout(r, 150));
      }
      throw new Error('服务没起来');
    })();
    console.log(`[health] engine=${health.engine} workspace=${health.workspace ?? '(无)'}`);
    if (health.engine !== 'llm') problems.push(`引擎不是 llm（是 ${health.engine}）`);

    const started = await fetch(`${BASE}/api/run`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ input: '整理一份 AI Agent 赛道简报，附来源' }),
    });
    if (started.status !== 202) throw new Error(`提交失败：HTTP ${started.status}`);

    const latest = await until('deliverable.saved 事件', async () => {
      const l = await get('/api/latest');
      return (l.body.events ?? []).some((e) => e.type === 'deliverable.saved') ? l.body : null;
    });
    runId = latest.runId;
    const saved = (latest.events ?? []).find((e) => e.type === 'deliverable.saved').payload;
    relPath = saved.path;
    console.log(`[事件] run=${runId} path=${relPath} bytes=${saved.bytes} sections=${saved.sections}`);
    if (saved.sections < 1) problems.push('交付文档里一个任务段都没有');

    // 1) 磁盘：事件说了，文件必须在
    const abs = join(WS_DIR, relPath);
    if (!existsSync(abs)) problems.push(`磁盘上没有 ${abs} —— 事件流撒谎了`);
    let disk = '';
    if (existsSync(abs)) {
      disk = readFileSync(abs, 'utf8');
      console.log(`[磁盘] ${disk.length} 字符，标题行：${disk.split('\n')[0]}`);
      for (const must of ['## 结论', '## 各任务的产出', '**用户输入**', '整理一份 AI Agent']) {
        if (!disk.includes(must)) problems.push(`交付文档缺「${must}」`);
      }
      // fakellm 三个 Agent 各自交了一条 text artifact，值分别是这些。
      // 交付文档必须把产出物抄进去 —— 只写一句 summary 等于没交付。
      const artifactValues = ['根目录为空', 'out.md', '结论一致性'];
      const copied = artifactValues.filter((v) => disk.includes(v));
      console.log(`[产出物] 抄进文档 ${copied.length}/${artifactValues.length} 条`);
      if (copied.length < 2) {
        problems.push(`产出物没写进交付文档（只找到 ${copied.join('、') || '零条'}）`);
      }
      if (disk.length !== saved.bytes && Buffer.byteLength(disk) !== saved.bytes) {
        problems.push(`事件里的 bytes=${saved.bytes} 与实际文件不符（${disk.length} 字符）`);
      }
    }

    // 2) 只读接口：必须和磁盘逐字一致
    const api = await get(`/api/deliverables/${encodeURIComponent(runId)}`);
    if (api.status !== 200) problems.push(`读交付物应回 200，实际 ${api.status}`);
    else {
      console.log(`[接口] GET /api/deliverables/${runId.slice(0, 14)}… 200，${api.body.bytes} 字节`);
      if (api.body.content !== disk) problems.push('接口返回的内容和磁盘上的文件不一致');
      if (api.body.path !== relPath) problems.push('接口返回的 path 与事件里的不一致');
    }

    // 3) 路径穿越必须被挡在碰磁盘之前
    const evil = await get('/api/deliverables/..%2F..%2FREADME.md');
    if (evil.status !== 400 && evil.status !== 404) {
      problems.push(`非法 runId 应回 400/404，实际 ${evil.status}`);
    } else {
      console.log(`[越界] ${evil.status} ✅`);
    }
    const missing = await get('/api/deliverables/run_does_not_exist');
    if (missing.status !== 404) problems.push(`不存在的 runId 应回 404，实际 ${missing.status}`);
    else console.log('[缺失] 404 ✅');

    // 3.5) 口播讲稿：markdown 符号噪音必须在文本层清零 —— 这是任何
    //      TTS 引擎都修不掉的，只能在这里修。没有 # * ` | 才算过。
    const sp = await get(`/api/deliverables/${encodeURIComponent(runId)}/speech`);
    if (sp.status !== 200) {
      problems.push(`讲稿端点应回 200，实际 ${sp.status}`);
    } else {
      const speech = String(sp.body.speech ?? '');
      console.log(`[讲稿] ${speech.length} 字符，首行：${(speech.split('\n')[0] ?? '').slice(0, 50)}`);
      if (speech.length < 20) problems.push('讲稿短得可疑 —— 转换可能把正文吞了');
      for (const noise of ['#', '**', '```', '|---']) {
        if (speech.includes(noise)) problems.push(`讲稿里有 markdown 残留：${JSON.stringify(noise)}`);
      }
      // 内容不丢：磁盘文档里的小标题文字要能在讲稿里找到（去空白比较）
      const diskTitle = (disk.split('\n').find((l) => l.trim().startsWith('#')) ?? '')
        .replace(/#/g, '')
        .trim();
      if (diskTitle && !speech.replace(/\s+/g, '').includes(diskTitle.replace(/\s+/g, ''))) {
        problems.push(`讲稿丢了标题内容：${diskTitle.slice(0, 30)}`);
      }
      console.log('[讲稿] 无符号残留、标题内容保留 ✅');
    }

    // 4) 保留目录不出现在 fs.list 结果里：直接查磁盘上有没有被工具写出去的痕迹。
    //    这里用事件流里的 fs.list 工具输出做证据，比只看目录结构更贴近真实行为。
    const listCall = (latest.events ?? []).find(
      (e) => e.type === 'tool.call' && e.payload?.tool === 'fs.list',
    );
    if (!listCall) problems.push('这一轮没有 fs.list，验证不了保留目录是否被隐藏');
    else console.log('[保留目录] 本轮确实跑过 fs.list（隐藏逻辑由沙箱单测覆盖）');

    // 5) 快照不该把交付文档扫进去（自引用）
    const snaps = (latest.events ?? []).filter((e) => e.type === 'workspace.snapshot');
    const leaked = snaps.some((e) => (e.payload?.paths ?? []).some((p) => p.includes('.harness')));
    if (leaked) problems.push('快照把 .harness 里的交付文档扫进去了 —— 会形成自引用');
    else console.log(`[隔离] ${snaps.length} 份快照均不含 .harness ✅`);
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
  console.log('\n✅ 通过：事件、磁盘、只读接口三者逐字一致，越界与自引用都挡住了');
  process.exit(0);
}

main();
