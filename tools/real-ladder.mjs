// 真实模型「简单 → 复杂」任务台阶（可重复跑）
//
// 目的：C1 验证记忆层，这个脚本验证**干活能力**。五轮从一句话问答、写一个文件，
// 走到多任务 + 双文件 + 自检一致。全程真模型（默认读 data/settings.json 里的
// LM Studio 配置），临时库 / 临时工作区，不碰真实数据。
//
// 用法：node tools/real-ladder.mjs
//       LADDER_ONLY=1|2|3... 只跑到第 N 轮（调试用）
//       LADDER_FROM=4 从第 N 轮开始跑（前面轮已单独验证过时，省时间）

import { spawn } from 'node:child_process';
import { appendFileSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const ROOT = resolve(process.cwd());
const PORT = 7720;
const BASE = `http://127.0.0.1:${PORT}`;
const DIR = join(ROOT, 'data', '_ladder');
const DB = join(DIR, 'h.db');
const WS = join(DIR, 'ws');
const PERSONA = join(ROOT, 'data', 'persona.json');
const FROM = Math.max(1, Number(process.env.LADDER_FROM ?? 1) || 1);

const TURNS = [
  {
    id: 'S1',
    label: '一句话问答（不调用工具）',
    input: '用一句话解释 Rust 的所有权是什么，别调用工具，直接回答。',
    check: () => [],
  },
  {
    id: 'S2',
    label: '写一个文件',
    input: '在工作区新建 notes/hello.txt，写一行「你好，TokenBuddy」。建完后告诉我路径。',
    check: () => {
      const p = join(WS, 'notes', 'hello.txt');
      if (!existsSync(p)) return [`S2 没看到 notes/hello.txt`];
      const t = readFileSync(p, 'utf8');
      const bad = [];
      if (!t.includes('TokenBuddy')) bad.push('S2 文件里没有 TokenBuddy');
      if (t.length < 3) bad.push('S2 文件几乎是空的');
      return bad;
    },
  },
  {
    id: 'S3',
    label: '读回来并回答',
    input: '读一下 notes/hello.txt，告诉我里面写了什么。',
    check: () => [],
  },
  {
    id: 'S4',
    label: '多任务写简报',
    input:
      '在 notes 下写一份 markdown 简报 brief.md：主题「本地小模型跑 Agent 的优缺点」，' +
      '要求正好 3 个要点、每个要点一行。写完读回来确认文件非空。',
    check: () => {
      const p = join(WS, 'notes', 'brief.md');
      if (!existsSync(p)) return ['S4 没看到 notes/brief.md'];
      const t = readFileSync(p, 'utf8');
      const bad = [];
      if (t.length < 40) bad.push(`S4 brief.md 太短（${t.length} 字符）`);
      const lines = t
        .split('\n')
        .map((l) => l.trim())
        .filter((l) => l && !l.startsWith('#')); // 标题不算要点
      // 用户只要求「正好 3 个要点、每个一行」，没要求 markdown 列表符号；
      // 有 3 条内容行就算，标题行已排除。
      const points = lines.filter(
        (l) => /^[-*]\s|^\d+\.\s|^①|^②|^③/.test(l) || l.includes('：') || l.includes(':'),
      );
      if (lines.length !== 3) bad.push(`S4 要点行有 ${lines.length} 条（要求正好 3 条）`);
      else if (points.length < 3) bad.push(`S4 只有 ${points.length} 条像要点（要求 3 条）`);
      return bad;
    },
  },
  {
    id: 'S5',
    label: '多文件 + 自检一致',
    input:
      '做一个小项目：在工作区 notes/todo 下建两个文件。index.md 写三条待办：买牛奶、写周报、修登录 bug' +
      '（每条一行，用 - 开头）；data.json 用 JSON 数组存同样这三条待办（每项一个字符串）。' +
      '最后核对两个文件的条目数一致，告诉我结果。',
    check: () => {
      const todo = ['买牛奶', '写周报', '修登录 bug'];
      const md = join(WS, 'notes', 'todo', 'index.md');
      const js = join(WS, 'notes', 'todo', 'data.json');
      const bad = [];
      if (!existsSync(md)) bad.push('S5 缺 notes/todo/index.md');
      if (!existsSync(js)) bad.push('S5 缺 notes/todo/data.json');
      if (existsSync(md)) {
        const lines = readFileSync(md, 'utf8')
          .split('\n')
          .filter((l) => /^\s*-\s/.test(l))
          .map((l) => l.replace(/^\s*-\s*/, '').trim());
        if (lines.length !== 3) bad.push(`S5 index.md 待办行 ${lines.length} 条（应为 3）`);
        else if (todo.some((t, i) => lines[i] !== t)) {
          bad.push(`S5 index.md 内容不是指定三条：${lines.join(' / ')}`);
        }
      }
      if (existsSync(js)) {
        try {
          const arr = JSON.parse(readFileSync(js, 'utf8'));
          if (!Array.isArray(arr)) bad.push('S5 data.json 不是数组');
          else if (arr.length !== 3) bad.push(`S5 data.json ${arr.length} 项（应为 3）`);
          else if (arr.some((x) => typeof x !== 'string')) bad.push('S5 data.json 有非字符串项');
          else if (todo.some((t, i) => arr[i] !== t)) {
            bad.push(`S5 data.json 内容不是指定三条：${arr.join(' / ')}`);
          }
        } catch (e) {
          bad.push(`S5 data.json 不是合法 JSON：${String(e.message).slice(0, 80)}`);
        }
      }
      return bad;
    },
  },
  {
    id: 'S6',
    label: '只给裸文件名（侦察能不能找对路径）',
    input: '把 keep.md 的第二条改成「交房租」，第一和第三条别动。',
    check: () => {
      const bad = [];
      const target = join(WS, 'notes', 'keep.md');
      const wrong = join(WS, 'keep.md');
      // 没有侦察时小模型最典型的错法：把裸文件名当成工作区根下的文件
      if (existsSync(wrong)) bad.push('S6 写到了根目录 keep.md（说明没看清路径）');
      if (!existsSync(target)) return ['S6 没看到 notes/keep.md'];
      const lines = readFileSync(target, 'utf8')
        .split('\n')
        .map((l) => l.trim())
        .filter(Boolean);
      if (lines.length !== 3) bad.push(`S6 keep.md 行数 ${lines.length}（应为 3）`);
      if (!String(lines[0] ?? '').includes('买牛奶')) {
        bad.push(`S6 第一条被动了：${lines[0] ?? '(空)'}`);
      }
      if (!String(lines[1] ?? '').includes('交房租')) {
        bad.push(`S6 第二条没改：${lines[1] ?? '(空)'}`);
      }
      if (!String(lines[2] ?? '').includes('修登录 bug')) {
        bad.push(`S6 第三条被动了：${lines[2] ?? '(空)'}`);
      }
      return bad;
    },
  },
].filter((t, i) => (process.env.LADDER_ONLY ? i < Number(process.env.LADDER_ONLY) : true));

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
    for (const l of String(b).split('\n').filter(Boolean)) {
      logs.push(`[${tag}] ${l}`);
      try {
        appendFileSync(join(DIR, 'serve.log'), `[${tag}] ${l}\n`);
      } catch {
        /* 目录不存在时忽略 */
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

/// 单轮上限。12B 在本机冷加载 + 4096 预算的拆解可能超过 400s，用 LADDER_TURN_MS 放宽
const TURN_MS = Number(process.env.LADDER_TURN_MS || 400_000);

async function until(label, probe, ms = TURN_MS) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    const got = await probe();
    if (got) return got;
    await new Promise((r) => setTimeout(r, 500));
  }
  throw new Error(`等不到「${label}」（${ms}ms）`);
}

async function main() {
  if (existsSync(DIR)) rmSync(DIR, { recursive: true, force: true });
  mkdirSync(DIR, { recursive: true });
  mkdirSync(WS, { recursive: true });
  // S6 的前置现场：一个用户在别的会话里建好的文件。
  // 故意放在子目录里，让"裸文件名 → 真实路径"必须靠侦察对上来。
  mkdirSync(join(WS, 'notes'), { recursive: true });
  writeFileSync(
    join(WS, 'notes', 'keep.md'),
    '第一条：买牛奶\n第二条：写周报\n第三条：修登录 bug\n',
    'utf8',
  );

  boot(
    join(ROOT, 'target', 'debug', 'tokenbuddy.exe'),
    ['--serve'],
    {
      HARNESS_ADDR: `127.0.0.1:${PORT}`,
      HARNESS_DB: DB,
      HARNESS_WORKSPACE: WS,
      HARNESS_PERSONA: PERSONA,
      HARNESS_APPROVAL: 'auto',
      HARNESS_CLARIFY: 'off',
      RUST_LOG: 'info',
    },
    'serve',
  );

  const problems = [];
  try {
    const h = await until('服务起来', async () => {
      const r = await get('/api/health');
      return r.status === 200 ? r.body : null;
    });
    console.log(`[健康] engine=${h.engine} model=${h.model} protocol=${h.protocol} ✅`);

    let sid = null;
    for (const t of TURNS.filter((_, i) => i + 1 >= FROM)) {
      const t0 = Date.now();
      const before = sid
        ? ((await get(`/api/sessions/${encodeURIComponent(sid)}`)).body.turns ?? []).length
        : 0;
      const r = sid
        ? await post(`/api/sessions/${encodeURIComponent(sid)}/messages`, { input: t.input })
        : await post('/api/run', { input: t.input });
      if (r.status !== 202) throw new Error(`${t.id} 提交失败 ${r.status} ${JSON.stringify(r.body)}`);
      if (!sid) sid = r.body.sessionId;

      const turn = await until(
        `${t.id} 完成`,
        async () => {
          const d = await get(`/api/sessions/${encodeURIComponent(sid)}`);
          const turns = d.body.turns ?? [];
          return turns.length > before && turns[turns.length - 1]?.summary
            ? turns[turns.length - 1]
            : null;
        },
        TURN_MS,
      );
      const secs = ((Date.now() - t0) / 1000).toFixed(1);
      // 从事件里数任务：小模型偶尔一个任务都不拆，这正是要看见的
      const latest = await get('/api/latest');
      const evs = latest.body.events ?? [];
      const tasks = new Set(
        evs
          .filter((e) => e.type === 'task.created')
          .map((e) => e.payload?.task?.id ?? e.payload?.taskId)
          .filter(Boolean),
      );
      const summary = String(turn.summary ?? '').replace(/\s+/g, ' ').slice(0, 160);
      // 意图判定结果也是这一轮的产出：它不改任务状态，但"文件侧全过、判定说没解决"
      // 正是需要被记录下来的校准信号（判定偏严 / 判定不准，两种都要看得见）。
      const verdict = evs.find((e) => e.type === 'intent.verdict')?.payload;
      const vText = verdict
        ? `意图=${verdict.verdict}/ok=${verdict.ok}${
            (verdict.missing ?? []).length ? ` 缺=${verdict.missing[0]}` : ''
          }`
        : '意图=未判';
      console.log(`[${t.id}] ${secs}s 任务≈${tasks.size}｜${vText}｜${summary}`);
      if (!verdict) problems.push(`${t.id}：没有 intent.verdict 事件（判定没接线）`);

      const bad = t.check();
      if (bad.length) {
        problems.push(...bad);
        console.log(`  ❌ ${bad.join('；')}`);
      } else {
        console.log('  ✅ 文件侧检查通过');
        if (verdict && verdict.ok === false) {
          console.log('  ⚠️ 文件侧全过但判定说缺口 —— 判定偏严，记入校准');
        }
      }
    }

    // 交付物清单：哪怕文件写对了，交付文档缺失也是"看着完成、其实没交付"
    const latest = await get('/api/latest');
    const deliv = (latest.body.events ?? []).filter(
      (e) => e.type === 'deliverable.created' || e.type === 'deliverable.ready',
    );
    console.log(`\n[交付物事件] ${deliv.length} 条（最近 run 只统计最后一段）`);

    console.log(`\n会话：${sid}`);
  } catch (e) {
    problems.push(String(e?.message ?? e));
    console.log(`\n❌ ${String(e?.message ?? e)}`);
    console.log(logs.slice(-30).join('\n'));
  } finally {
    done = true;
    killAll();
    console.log(`\n================ 任务台阶结果 ================`);
    if (problems.length === 0) console.log('✅ 六轮从简到繁全部通过');
    else {
      console.log(`❌ ${problems.length} 个问题：`);
      for (const p of problems) console.log(`  - ${p}`);
      process.exitCode = 1;
    }
    console.log(`（serve 已停；临时目录 ${DIR} 保留以便复查）`);
    setTimeout(() => process.exit(process.exitCode ?? 0), 500);
  }
}

main();
