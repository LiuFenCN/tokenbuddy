// C1 首轮真实模型自查（可重复跑）
// 目的：用真模型（LM Studio gemma-4-e2b）跑几轮日常话，看记忆层在真实条件下
// 是否真能写、能拦一次性语境、能跨轮带回来、整理轮裁决是否可用。
// 全部落在 data/_c1 下的临时库和临时 vault，绝不碰 data/harness.db 与真 Obsidian 库。

import { spawn } from 'node:child_process';
import { appendFileSync, existsSync, mkdirSync, readFileSync, readdirSync, rmSync } from 'node:fs';
import { join, resolve } from 'node:path';

const ROOT = resolve(process.cwd());
const BASE = 'http://127.0.0.1:7718';
const DIR = join(ROOT, 'data', '_c1');
const DB = join(DIR, 'h.db');
const WS = join(DIR, 'ws');
const VAULT = join(DIR, 'vault');
const PERSONA = join(ROOT, 'data', 'persona.json');

const TURNS = [
  ['T1 写事实', '记住：我的游戏根目录在 D:\\Games，Steam 库也放在 D 盘'],
  ['T2 一次性语境', '这轮先别用浏览器，帮我想想装游戏加速器有没有必要'],
  ['T3 项目约定', '我的项目文档都放 docs 下面，以后新文档也这么放'],
  ['T4 该带得回来', '我游戏装在哪个盘来着？'],
  ['T5 项目事实', '记住：TokenBuddy 是 Rust 写的本地 AI Agent Harness'],
  ['T6 换说法', '我的游戏目录就在 D 盘那个 Games 里面'],
].filter((t, i) => (process.env.C1_ONLY ? i < Number(process.env.C1_ONLY) : true));

const children = [];
const logs = [];
let done = false;

function boot(file, args, env, tag) {
  const p = spawn(file, args, {
    cwd: ROOT,
    env: { ...process.env, ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true,
  });
  const keep = (b) => {
    const lines = String(b).split('\n').filter(Boolean);
    for (const l of lines) {
      logs.push(`[${tag}] ${l}`);
      // 落一份文件：配合失败排查时，只看 stdout 会漏掉 warn（比如采纳补问）
      try {
        appendFileSync(join(DIR, 'serve.log'), `[${tag}] ${l}\n`);
      } catch {
        /* 目录还没建时忽略，不因为日志把测试弄挂 */
      }
    }
  };
  p.stdout.on('data', keep);
  p.stderr.on('data', keep);
  p.on('exit', (code) => {
    if (!done) console.log(`（${tag} 退出 code=${code}）`);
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
  } catch (e) {
    return { status: 0, body: { error: String(e) } };
  }
}

async function post(path, body) {
  try {
    const r = await fetch(`${BASE}${path}`, {
      method: 'POST',
      headers: body === undefined ? {} : { 'content-type': 'application/json' },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    return { status: r.status, body: await r.json().catch(() => ({})) };
  } catch (e) {
    return { status: 0, body: { error: String(e) } };
  }
}

async function until(label, probe, ms = 400_000) {
  const t0 = Date.now();
  let last;
  while (Date.now() - t0 < ms) {
    last = await probe();
    if (last) return last;
    await new Promise((r) => setTimeout(r, 500));
  }
  throw new Error(`等不到「${label}」（${ms}ms）`);
}

async function main() {
  if (existsSync(DIR)) rmSync(DIR, { recursive: true, force: true });
  mkdirSync(DIR, { recursive: true });
  mkdirSync(WS, { recursive: true });

  boot(
    join(ROOT, 'target', 'debug', 'tokenbuddy.exe'),
    ['--serve'],
    {
      HARNESS_ADDR: '127.0.0.1:7718',
      HARNESS_DB: DB,
      HARNESS_WORKSPACE: WS,
      HARNESS_PERSONA: PERSONA,
      HARNESS_VAULT_DIR: VAULT,
      // 真任务会遇到审批；测试库里一律自动同意，免得卡在等人点
      HARNESS_APPROVAL: 'auto',
      HARNESS_CLARIFY: 'off',
      RUST_LOG: 'info',
    },
    'serve',
  );

  try {
    const h = await until('服务起来', async () => {
      const r = await get('/api/health');
      return r.status === 200 ? r.body : null;
    });
    console.log(`[健康] engine=${h.engine} model=${h.model} protocol=${h.protocol} ✅`);

    const mh = await get('/api/model/health');
    console.log(`[模型] ${JSON.stringify(mh.body).slice(0, 300)}`);

    let sid = null;
    for (const [label, input] of TURNS) {
      const t0 = Date.now();
      // 条数必须在提交**之前**取：小模型几十毫秒就跑完，提交后再取
      // 会把这一轮算进 before，条件永远不成立（第一次跑就栽在这）
      const before = sid
        ? ((await get(`/api/sessions/${encodeURIComponent(sid)}`)).body.turns ?? []).length
        : 0;
      let r;
      if (!sid) {
        r = await post('/api/run', { input });
        if (r.status !== 202) throw new Error(`${label} 提交失败 ${r.status} ${JSON.stringify(r.body)}`);
        sid = r.body.sessionId;
      } else {
        r = await post(`/api/sessions/${encodeURIComponent(sid)}/messages`, { input });
        if (r.status !== 202) throw new Error(`${label} 提交失败 ${r.status} ${JSON.stringify(r.body)}`);
      }
      // 这一轮的条数：等 turns 涨一条且 summary 落下来
      const turn = await until(
        `${label} 完成`,
        async () => {
          const d = await get(`/api/sessions/${encodeURIComponent(sid)}`);
          const t = d.body.turns ?? [];
          return t.length > before && t[t.length - 1]?.summary ? t[t.length - 1] : null;
        },
        400_000,
      );
      const secs = ((Date.now() - t0) / 1000).toFixed(1);
      const mem = await get('/api/memories');
      console.log(
        `[${label}] ${secs}s 任务=${turn.runId ? '有' : '无'} 记忆条数=${(mem.body.memories ?? []).length}｜${String(turn.summary).slice(0, 120)}`,
      );
    }

    console.log('\n---- 事实层 ----');
    const mem = await get('/api/memories');
    for (const m of mem.body.memories ?? []) {
      console.log(`  ${m.id} [${m.kind}] ${m.pinned ? '★' : ' '} ${m.text}`);
    }

    console.log('\n---- 整理轮（真模型裁决） ----');
    const tidy = await post('/api/memories/tidy', { dryRun: false });
    console.log(`  status=${tidy.status} ${JSON.stringify(tidy.body).slice(0, 600)}`);

    console.log('\n---- 整理后事实层 ----');
    const mem2 = await get('/api/memories');
    for (const m of mem2.body.memories ?? []) console.log(`  ${m.id} [${m.kind}] ${m.text}`);

    console.log('\n---- 采纳/召回 ----');
    const rc = await get('/api/lessons/recalls');
    console.log(`  ${JSON.stringify(rc.body).slice(0, 600)}`);

    console.log('\n---- 投影 ----');
    const ex = await post('/api/memories/export');
    console.log(`  MEMORY.md: ${JSON.stringify(ex.body).slice(0, 200)}`);
    const ar = await post(`/api/sessions/${encodeURIComponent(sid)}/archive`);
    console.log(`  归档: ${JSON.stringify(ar.body).slice(0, 200)}`);
    const dailyDir = join(VAULT, 'TokenBuddy', '记忆', '日志');
    if (existsSync(dailyDir)) {
      for (const f of readdirSync(dailyDir)) {
        const md = readFileSync(join(dailyDir, f), 'utf8');
        console.log(`  日志 ${f}: ${md.length} 字符`);
        console.log(md.split('\n').slice(0, 40).map((l) => `    ${l}`).join('\n'));
      }
    }
    const sk = await post('/api/skills/export');
    console.log(`  技能导出: ${JSON.stringify(sk.body).slice(0, 300)}`);

    console.log(`\n会话：${sid}`);
  } catch (e) {
    console.log(`\n❌ ${String(e?.message ?? e)}`);
    console.log(logs.slice(-40).join('\n'));
  } finally {
    done = true;
    killAll();
    console.log('\n（serve 已停；临时目录 data/_c1 保留以便复查，复查完可删）');
    setTimeout(() => process.exit(0), 500);
  }
}

main();
