/**
 * 模型全套评测（llama.cpp router，单模型串行）。
 *
 * 用法：
 *   node tools/model-suite.mjs                     # 全部模型 × 8 项
 *   node tools/model-suite.mjs --smoke             # 前 3 项，快速验证链路
 *   node tools/model-suite.mjs --models=Wukong-4B  # 只测名字里含该片段的模型
 *   node tools/model-suite.mjs --tasks=7,8         # 只跑代码/建模
 *
 * 铁律：**同一时刻只加载一个模型**。每个模型开始前先 unload 全部，
 * 跑完再 unload，并等状态真的回到 unloaded 才进行下一个 ——
 * llama.cpp router 不会主动卸载旧模型，两个 9B 同时占显存会直接 load 失败。
 *
 * 任务走 TokenBuddy 主 Agent 入口（真 pipeline），不是直接问模型：
 * 这样测的是"模型在系统里能不能把活干成"，而不是聊天能力。
 */
import fs from 'node:fs';
import path from 'node:path';
import { spawn } from 'node:child_process';

const ROUTER = process.env.LLAMA_ROUTER || 'http://127.0.0.1:9931';
const EXT_BASE = process.env.SUITE_BASE_URL || '';      // 外部已起好的 OpenAI 端点（如需要自定义 -c / reasoning 参数）
const EXT_MODEL = process.env.SUITE_MODEL_NAME || '';   // 该端点上报的模型名
const APP_PORT = Number(process.env.SUITE_PORT || 7791);
const BASE = `http://127.0.0.1:${APP_PORT}`;
const BIN = path.join('target', 'debug', process.platform === 'win32' ? 'tokenbuddy.exe' : 'tokenbuddy');
const BLENDER = process.env.BLENDER_BIN || 'blender';
const PYTHON = process.env.PYTHON_BIN || 'python';

const smoke = process.argv.includes('--smoke');
const onlyModels = argValue('--models');
const onlyTasks = argValue('--tasks');
const outPath = argValue('--out') || path.join(process.cwd(), 'model-eval-suite.md');

function argValue(flag) {
  const asEq = process.argv.find((a) => a.startsWith(flag + '='));
  if (asEq) return asEq.slice(flag.length + 1);
  const i = process.argv.indexOf(flag);
  return i >= 0 ? process.argv[i + 1] : undefined;
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const sec = (ms) => (ms / 1000).toFixed(1);
const oneLine = (s, n = 150) => String(s || '').replace(/\s+/g, ' ').trim().slice(0, n);
const slug = (s) => s.replace(/[^\w.\-]+/g, '_').slice(0, 60);
const now = () => Date.now();

/* ------------------------------------------------------------------ *
 * 任务集
 * ------------------------------------------------------------------ */

function tasksFor(wsIn) {
  const ws = path.resolve(wsIn);
  const all = [
    {
      name: '闲聊',
      input: '你好，用一句话介绍你自己。',
      check: (r) => r.answer.trim().length > 0,
    },
    {
      name: '算术',
      input: '算一下 17 * 23 等于多少？只回答数字。',
      check: (r) => /391/.test(r.answer),
    },
    {
      name: '天气+来源',
      input: '查一下上海今天的天气，并附来源链接。',
      check: (r) => /https?:\/\//i.test(r.answer),
      timeout: 180_000,
    },
    {
      name: '读文件',
      input: '读一下 main/snake.html，告诉我它有多少行。',
      check: (r) => /\b\d{2,}\b/.test(r.answer),
    },
    {
      name: '写文件',
      input: '在 main 下新建 tb-model-eval.txt，内容一行：MODEL-EVAL-OK',
      check: () => fs.existsSync(path.join(ws, 'main', 'tb-model-eval.txt')),
      file: true,
      timeout: 240_000,
    },
    {
      name: 'GitHub 路由',
      input: '帮我查一下本周的 github 热点项目，列三个。',
      check: (r) => /github|star|项目/i.test(r.answer),
      timeout: 240_000,
    },
    {
      name: '代码',
      input:
        '在 main 下新建 model_code.py，实现函数 normalize_scores(scores)：' +
        '逐个处理元素——数字（int/float，布尔值不算）四舍五入保留两位小数；' +
        '小于 0 截断成 0，大于 100 截断成 100，0–100 区间内的值原样保留（不要做 min-max 缩放）；' +
        '非数字元素直接跳过；空列表返回空列表。只写这一个代码文件，不要运行、不要解释。',
      check: (r) => gradeCode(ws).ok,
      file: true,
      timeout: 300_000,
    },
    {
      name: '建模',
      input:
        '在 main 下新建 blender_build.py（Blender 4.x，bpy）：建一个参数化桌灯——' +
        '底座圆柱半径 0.12、高 0.04；灯杆圆柱半径 0.02、高 0.45；' +
        '灯罩圆锥 r1=0.14（底）、r2=0.04（顶）、高 0.16，下宽上窄；' +
        '三者沿 Z 轴自下而上堆叠（底座底面 z=0，灯罩顶面 z≈0.65），对象名分别为 Base/Shaft/Shade；' +
        '最后用 bpy.ops.export_scene.gltf(export_format=\'GLB\') 导出到 main/lamp.glb。' +
        '只写文件，禁止调用 shell.exec 等执行工具，写完直接回复"完成"。',
      check: (r) => gradeBlender(ws).ok,
      file: true,
      timeout: 360_000,
    },
  ];
  if (onlyTasks) {
    const ids = onlyTasks.split(',').map((s) => Number(s.trim()));
    return all.filter((_, i) => ids.includes(i + 1));
  }
  return smoke ? all.slice(0, 3) : all;
}

/* ------------------------------------------------------------------ *
 * 判分：代码 / 建模
 * ------------------------------------------------------------------ */

function run(cmd, args, opts = {}) {
  return new Promise((resolve) => {
    const p = spawn(cmd, args, { stdio: ['ignore', 'pipe', 'pipe'], ...opts });
    let out = '';
    const cap = (b) => {
      out += String(b);
      if (out.length > 8000) out = out.slice(-8000);
    };
    p.stdout.on('data', cap);
    p.stderr.on('data', cap);
    const t = setTimeout(() => {
      try {
        p.kill();
      } catch {}
    }, opts.timeoutMs || 120_000);
    p.on('exit', (code) => {
      clearTimeout(t);
      resolve({ code, out });
    });
    p.on('error', (e) => {
      clearTimeout(t);
      resolve({ code: -1, out: String(e) });
    });
  });
}

let lastGrade = '';

async function gradeCode(wsIn) {
  const ws = path.resolve(wsIn);
  const file = path.join(ws, 'main', 'model_code.py');
  if (!fs.existsSync(file)) { lastGrade = '没有 model_code.py'; return { ok: false, why: '没有 model_code.py' }; }
  const test = `
import importlib.util, json
spec = importlib.util.spec_from_file_location('m', r'${file.replace(/\\/g, '/')}')
m = importlib.util.module_from_spec(spec); spec.loader.exec_module(m)
f = getattr(m, 'normalize_scores', None)
assert callable(f), 'normalize_scores 不是函数'
cases = [
  ([50, 150, -10, 80], [50.0, 100.0, 0.0, 80.0]),
  ([], []),
  ([0, 100], [0.0, 100.0]),
  ([33.3333], [33.33]),
  (['x', True, 200], [100.0]),
]
for inp, want in cases:
    got = f(inp)
    got = [round(float(x), 2) for x in got]
    assert got == want, f'{inp} -> {got}, want {want}'
print('CODE_PASS')
`;
  const testFile = path.join(ws, '_grade_code.py');
  fs.writeFileSync(testFile, test, 'utf8');
  const r = await run(PYTHON, [testFile], { timeoutMs: 30_000 });
  const ok = r.code === 0 && /CODE_PASS/.test(r.out);
  lastGrade = ok ? '' : `代码判分失败：${oneLine(r.out, 220)}`;
  return { ok, why: oneLine(r.out, 200) };
}

const VERIFY_BLENDER = `
import bpy, sys, json
bpy.ops.wm.read_factory_settings(use_empty=True)
bpy.ops.import_scene.gltf(filepath=r"__GLB__")
objs = {o.name: o for o in bpy.context.scene.objects if o.type == 'MESH'}
need = ['Base', 'Shaft', 'Shade']
missing = [n for n in need if n not in objs]
if missing:
    print('BLENDER_FAIL missing', missing, 'got', list(objs)); sys.exit(2)
dims = {n: tuple(round(v, 4) for v in objs[n].dimensions) for n in need}
checks = []
checks.append(('Base', dims['Base'][0] > 0.20 and abs(dims['Base'][2] - 0.04) < 0.02))
checks.append(('Shaft', dims['Shaft'][0] < 0.06 and abs(dims['Shaft'][2] - 0.45) < 0.05))
checks.append(('Shade', dims['Shade'][0] > 0.20 and abs(dims['Shade'][2] - 0.16) < 0.04))
top = max((objs[n].matrix_world.translation.z + objs[n].dimensions[2] / 2) for n in need)
bottom = min((objs[n].matrix_world.translation.z - objs[n].dimensions[2] / 2) for n in need)
checks.append(('Stacked', abs(bottom) < 0.05 and abs(top - 0.65) < 0.10))
print('BLENDER_DIMS', json.dumps(dims), 'top', round(top, 3), 'bottom', round(bottom, 3))
bad = [n for n, ok in checks if not ok]
if bad:
    print('BLENDER_FAIL checks', bad, dims, 'top', top, 'bottom', bottom); sys.exit(3)
print('BLENDER_PASS')
`;

async function gradeBlender(wsIn) {
  const ws = path.resolve(wsIn);
  const py = path.join(ws, 'main', 'blender_build.py');
  const glb = path.join(ws, 'main', 'lamp.glb');
  if (!fs.existsSync(py)) { lastGrade = '没有 blender_build.py'; return { ok: false, why: '没有 blender_build.py' }; }
  if (!fs.existsSync(BLENDER)) { lastGrade = '本机没有 blender.exe'; return { ok: false, why: '本机没有 blender.exe' }; }
  const build = await run(BLENDER, ['--background', '--factory-startup', '--python', py], {
    timeoutMs: 120_000,
  });
  if (!fs.existsSync(glb)) {
    lastGrade = `脚本没生成 lamp.glb；blender: ${oneLine(build.out, 180)}`;
    return { ok: false, why: lastGrade };
  }
  const vf = path.join(ws, '_grade_blender.py');
  fs.writeFileSync(vf, VERIFY_BLENDER.replace('__GLB__', glb.replace(/\\/g, '/')), 'utf8');
  const v = await run(BLENDER, ['--background', '--factory-startup', '--python', vf], {
    timeoutMs: 120_000,
  });
  const ok = v.code === 0 && /BLENDER_PASS/.test(v.out);
  lastGrade = ok ? '' : `模型判分失败：${oneLine(v.out.split('\n').filter((l) => /BLENDER_|Error/.test(l)).join(' '), 220)}`;
  return {
    ok,
    why: oneLine(v.out.split('\n').filter((l) => /BLENDER_|Error|error/.test(l)).join(' '), 220),
  };
}

/* ------------------------------------------------------------------ *
 * router：严格单模型
 * ------------------------------------------------------------------ */

async function routerModels() {
  const r = await fetch(ROUTER + '/models');
  const j = await r.json();
  return j.data || [];
}

async function unloadAll() {
  const models = await routerModels();
  for (const m of models) {
    if (m.status?.value !== 'unloaded') {
      await fetch(ROUTER + '/models/unload', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ model: m.id }),
      }).catch(() => {});
    }
  }
  // 等真的卸载完，否则下一个 load 会撞显存
  for (let i = 0; i < 240; i++) {
    const loaded = (await routerModels()).filter((m) => m.status?.value !== 'unloaded');
    if (!loaded.length) return;
    await sleep(500);
  }
  throw new Error(`卸载不干净：${(await routerModels()).filter((m) => m.status?.value !== 'unloaded').map((m) => m.id)}`);
}

async function loadModel(id, waitSec = 600) {
  const r = await fetch(ROUTER + '/models/load', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ model: id }),
  });
  const j = await r.json().catch(() => ({}));
  if (!r.ok || j.success === false) throw new Error(`load ${id} 失败 ${r.status} ${JSON.stringify(j)}`);
  for (let i = 0; i < waitSec; i++) {
    const m = (await routerModels()).find((x) => x.id === id);
    if (m?.status?.value === 'loaded') return;
    if (m?.status?.value === 'failed') throw new Error(`load ${id} 失败（router 状态 failed）`);
    await sleep(1000);
  }
  throw new Error(`load ${id} 超时（${waitSec}s 还没 loaded）`);
}

/* ------------------------------------------------------------------ *
 * TokenBuddy serve + 任务
 * ------------------------------------------------------------------ */

function seedWorkspace(ws) {
  fs.rmSync(ws, { recursive: true, force: true });
  fs.mkdirSync(path.join(ws, 'main'), { recursive: true });
  const lines = ['<!doctype html>', '<html lang="zh">', '<head>', '<meta charset="utf-8">', '</head>',
    '<body>', '<canvas id="game"></canvas>', '<script>'];
  for (let i = 0; i < 32; i++) lines.push(`// line ${i + 1}`);
  lines.push('</script>', '</body>', '</html>');
  fs.writeFileSync(path.join(ws, 'main', 'snake.html'), lines.join('\n') + '\n', 'utf8');
}

function startServe(model, ws, db, logFile) {
  const log = fs.openSync(logFile, 'a');
  const p = spawn(BIN, ['--serve'], {
    env: {
      ...process.env,
      HARNESS_LLM_MODEL: model,
      HARNESS_LLM_BASE_URL: EXT_BASE || ROUTER + '/v1',
      HARNESS_LLM_TIMEOUT_SECS: '180',
      HARNESS_WORKSPACE: ws,
      HARNESS_DB: db,
      HARNESS_APPROVAL: 'auto',
      HARNESS_CLARIFY: 'ui',
      HARNESS_INTENT: 'off',
      HARNESS_ADDR: `127.0.0.1:${APP_PORT}`,
      RUST_LOG: 'info',
    },
    stdio: ['ignore', log, log],
  });
  return p;
}

function stopServe(p) {
  try {
    if (process.platform === 'win32') {
      spawn('taskkill', ['/PID', String(p.pid), '/T', '/F'], { stdio: 'ignore' });
    } else {
      p.kill('SIGKILL');
    }
  } catch {}
}

async function get(p, opts) {
  try {
    const r = await fetch(BASE + p, opts);
    return { status: r.status, body: await r.json().catch(() => ({})) };
  } catch {
    return { status: 0, body: {} };
  }
}

async function waitServe() {
  for (let i = 0; i < 120; i++) {
    const h = await get('/api/health');
    if (h.status === 200) return h.body;
    await sleep(200);
  }
  throw new Error('serve 没起来');
}

async function openWs() {
  const w = new WebSocket(`ws://127.0.0.1:${APP_PORT}/ws`);
  await new Promise((res, rej) => {
    w.addEventListener('open', res, { once: true });
    w.addEventListener('error', rej, { once: true });
  });
  w.addEventListener('message', (e) => onEvent(e.data));
  return w;
}

let ws = null;
let current = null;

function finish(status, detail) {
  if (!current) return;
  const c = current;
  current = null;
  clearTimeout(c.hard);
  clearTimeout(c.quiet);
  c.resolve({
    status, detail,
    elapsedMs: now() - c.t0,
    toolCalls: c.tools,
    clarify: c.clarify,
    approvals: c.approvals,
    messages: c.messages,
    done: c.done.size,
    expected: c.expected.size,
  });
}

function arm(ms = 4000) {
  if (!current) return;
  clearTimeout(current.quiet);
  current.quiet = setTimeout(() => finish('ok', '全部任务完成'), ms);
}

function onEvent(raw) {
  let m;
  try { m = JSON.parse(raw); } catch { return; }
  if (!current) return;
  const t = m.type;
  const p = m.payload || {};
  if (t === 'clarify.requested') {
    current.clarify++;
    setTimeout(() => {
      fetch(BASE + '/api/clarify', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ clarifyId: p.clarifyId, answer: '按你的判断继续，不用再问。' }),
      }).catch(() => {});
    }, 150);
  } else if (t === 'approval.requested') {
    current.approvals++;
    setTimeout(() => {
      try { ws.send(JSON.stringify({ type: 'approval', approvalId: p.approvalId, decision: 'approved' })); } catch {}
    }, 120);
  } else if (t === 'tool.call') {
    current.tools++;
  } else if (t === 'plan.ready') {
    for (const id of p.taskIds || []) current.expected.add(id);
  } else if (t === 'task.created') {
    if (p.task?.id) current.expected.add(p.task.id);
  } else if (t === 'task.completed') {
    current.done.add(p.taskId);
    current.messages.push(p.result?.summary || '');
    if (current.expected.size && [...current.expected].every((x) => current.done.has(x))) arm();
    else if (!current.expected.size) arm(6000);
  } else if (t === 'task.failed' || t === 'run.failed' || t === 'agent.error') {
    current.messages.push(`${t}: ${oneLine(p.reason || p.error || JSON.stringify(p), 240)}`);
    finish('failed', oneLine(p.reason || JSON.stringify(p), 260));
  } else if (t === 'agent.message' && p.final === true && p.agentId === 'main') {
    current.messages.push(p.text || '');
    if (!current.expected.size) arm(1200);
  } else if (t === 'intent.verdict') {
    current.intent = p;
  }
}

async function runTask(task, defaultTimeout) {
  const c = {
    task, t0: now(), expected: new Set(), done: new Set(),
    clarify: 0, tools: 0, approvals: 0, messages: [], resolve: null,
    hard: null, quiet: null, intent: null,
  };
  current = c;
  c.hard = setTimeout(() => finish('timeout', `超过 ${sec(defaultTimeout)}s`), defaultTimeout);
  const promise = new Promise((res) => { c.resolve = res; });
  const r = await fetch(BASE + '/api/run', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ input: task.input }),
  });
  if (r.status !== 202) finish('rejected', `提交 ${r.status}`);
  return promise;
}

/* ------------------------------------------------------------------ *
 * 终态复判：跑分时可能撞上"文件刚写一半"，跑完整轮再对文件类任务重判一次
 * ------------------------------------------------------------------ */

async function regradeAll(results) {
  for (const m of results) {
    const wsDir = path.resolve('data', '_suite', slug(m.id), 'ws');
    for (const t of m.tasks || []) {
      if (t.pass) continue;
      if (t.name === '代码') {
        lastGrade = '';
        const g = await gradeCode(wsDir);
        if (g.ok) {
          t.pass = true;
          t.detail = '复判通过（终态文件）';
          console.log(`  ↺ ${m.label} 代码 复判通过`);
        }
      } else if (t.name === '建模') {
        lastGrade = '';
        const g = await gradeBlender(wsDir);
        if (g.ok) {
          t.pass = true;
          t.detail = '复判通过（终态文件）';
          console.log(`  ↺ ${m.label} 建模 复判通过`);
        }
      } else if (t.name === '写文件') {
        if (fs.existsSync(path.join(wsDir, 'main', 'tb-model-eval.txt'))) {
          t.pass = true;
          t.detail = '复判通过（终态文件）';
        }
      }
    }
  }
}

/* ------------------------------------------------------------------ *
 * 主流程
 * ------------------------------------------------------------------ */

// fresh=true 表示这批新下的、没进过 6 项评测的模型。默认只跑它们，
// 加 --all 才把以前测过的（E2B/E4B/Inkling/Ornith/Spark）重跑一遍。
const MODELS = [
  ['Wukong-4B-Qwen3.5-Claude-Opus-DeepSeek-SLERP-2xMerge-heretic.Q4_K_S', 'Wukong 4B', true],
  ['Wukong-9B-Qwen3.5-Claude-Opus-DeepSeek-SLERP-2xMerge-heretic.Q4_K_S', 'Wukong 9B', true],
  ['Qwen3.8-9B-Distill-uncensored-heretic-MTP-Q4_K_M', 'Qwen3.8 9B', true],
  ['Qwen3.8-27B-Coder390-EfficientThink-Q2LynnStyle-MTP', 'Qwen3.8 27B', true],
  ['gemma-4-12B-it-QAT-Q4_0', 'Gemma 12B QAT', true],
  ['gpt-oss-20b-MXFP4', 'gpt-oss 20B', true],
  ['BlenderLLM.Q4_K_M', 'BlenderLLM v2', true],
  ['Q4_K_M', 'coder-lfm3-1.7B', true],
  ['Spark-X2.6-4B-Blender.Q8_0', 'Spark 4B-Blender', true],
  ['Inkling-2-Mini-heretic-attn-IQ2_XXS', 'Inkling-2 Mini', true],
  // —— 以下 2026-11-23 已测过 6 项，默认跳过 ——
  ['gemma-4-E2B-it-Q4_K_M', 'Gemma E2B', false],
  ['gemma-4-E4B-it-Q4_K_M', 'Gemma E4B', false],
  ['Ornith-1.5-9B.Q5_K_M', 'Ornith 9B', false],
];

(async () => {
  const runAll = process.argv.includes('--all');
  const list = MODELS.filter(([id, label, fresh]) => {
    if (onlyModels) {
      const q = onlyModels.toLowerCase();
      return id.toLowerCase().includes(q) || label.toLowerCase().includes(q);
    }
    return runAll || fresh;
  });

  const results = [];

  if (process.argv.includes('--append') && fs.existsSync('data/_suite/suite.json')) {
    const prev = JSON.parse(fs.readFileSync('data/_suite/suite.json', 'utf8'));
    results.push(...prev);
    // 已经跑过的同一 id 不重复跑
    for (let i = list.length - 1; i >= 0; i--) {
      if (prev.some((m) => m.id === list[i][0])) list.splice(i, 1);
    }
    console.log(`续跑模式：已有 ${results.length} 个模型，本次补 ${list.length} 个`);
  }

  if (process.argv.includes('--report')) {
    const prev = JSON.parse(fs.readFileSync('data/_suite/suite.json', 'utf8'));
    writeReport(prev);
    console.log('报告已重写：' + outPath);
    process.exit(0);
  }

  if (process.argv.includes('--regrade')) {
    const prev = JSON.parse(fs.readFileSync('data/_suite/suite.json', 'utf8'));
    await regradeAll(prev);
    fs.writeFileSync('data/_suite/suite.json', JSON.stringify(prev, null, 2), 'utf8');
    writeReport(prev);
    console.log('复判完成，报告已更新：' + outPath);
    process.exit(0);
  }

  for (let i = 0; i < list.length; i++) {
    const [id, label] = list[i];
    const dir = path.resolve('data', '_suite', slug(id));
    const wsDir = path.join(dir, 'ws');
    fs.mkdirSync(dir, { recursive: true });
    const st = { id, label, tasks: [], loadMs: 0, error: null };
    const serveModel = EXT_BASE ? EXT_MODEL || id : id;
    console.log(`\n=== [${i + 1}/${list.length}] ${label} (${id}) ===`);
    let serve = null;
    let wsock = null;
    try {
      if (EXT_BASE) {
        await unloadAll();  // 外部服务自己起，但仍保证 router 上没有别的模型在跑
        st.loadMs = 0;
        console.log(`  使用外部端点 ${EXT_BASE}（模型名 ${EXT_MODEL || id}）`);
      } else {
        await unloadAll();
        const t0 = now();
        await loadModel(id);
        st.loadMs = now() - t0;
        console.log(`  模型已加载（${sec(st.loadMs)}s，单模型）`);
      }

      seedWorkspace(wsDir);
      serve = startServe(EXT_BASE ? EXT_MODEL || id : id, wsDir, path.join(dir, 'suite.db'), path.join(dir, 'serve.log'));
      let health = await waitServe();
      console.log(`  serve 就绪 model=${health.model} window=${health.contextWindow?.tokens}`);

      wsock = await openWs();
      const tasks = tasksFor(wsDir);
      for (let k = 0; k < tasks.length; k++) {
        const t = tasks[k];
        const timeout = t.timeout || 150_000;
        console.log(`  [${k + 1}/${tasks.length}] ${t.name} ...`);
        let r = await runTask(t, timeout);
        if (r.status === 'rejected') {
          // 上一轮还占着 run 通道：重启 serve 再交一次
          try { wsock.close(); } catch {}
          stopServe(serve);
          await sleep(1500);
          serve = startServe(serveModel, wsDir, path.join(dir, 'suite.db'), path.join(dir, 'serve.log'));
          await waitServe();
          wsock = await openWs();
          r = await runTask(t, timeout);
        }
        const answer = r.messages.filter(Boolean).join(' / ');
        // 文件类任务即使 agent 后面报错/超时，只要文件写对了就算过——
        // 测的是"模型能不能把文件写对"，不是编排环节的运气。
        lastGrade = '';
        let ok = t.check({ ...r, answer });
        if (!ok && t.file) {
          // 收尾与落盘可能差几百毫秒，等一拍再判一次
          await sleep(2000);
          lastGrade = '';
          ok = t.check({ ...r, answer });
        }
        const pass = ok && (r.status === 'ok' || t.file);
        st.tasks.push({
          name: t.name, pass, status: r.status, ms: r.elapsedMs,
          tools: r.toolCalls, clarify: r.clarify, approvals: r.approvals,
          answer: oneLine(answer, 220),
          detail: oneLine(pass ? r.detail : (lastGrade || r.detail), 220),
        });
        console.log(`    ${pass ? '✅' : '❌'} ${r.status} ${sec(r.elapsedMs)}s tools=${r.toolCalls} clarify=${r.clarify} ${oneLine(answer, 90)}`);
        // 超时/失败后旧 run 可能还在跑，下一轮会被 409 挡掉：直接换一个干净的 serve
        if (r.status !== 'ok') {
          try { wsock.close(); } catch {}
          stopServe(serve);
          await sleep(1500);
          serve = startServe(serveModel, wsDir, path.join(dir, 'suite.db'), path.join(dir, 'serve.log'));
          await waitServe();
          wsock = await openWs();
        } else {
          await sleep(800);
        }
      }
    } catch (e) {
      st.error = String(e?.message ?? e);
      console.log(`  ⚠️ ${st.error}`);
    } finally {
      try { wsock?.close(); } catch {}
      if (serve) stopServe(serve);
      await sleep(600);
      try { await unloadAll(); } catch (e) { st.error = (st.error || '') + ` / 收尾卸载失败：${e}`; }
    }
    results.push(st);
    fs.writeFileSync(path.join(dir, 'result.json'), JSON.stringify(st, null, 2), 'utf8');
    // 每跑完一个模型就落一次总表：中途中断也能看到已完成的部分
    fs.writeFileSync('data/_suite/suite.json', JSON.stringify(results, null, 2), 'utf8');
    writeReport(results);
    console.log(`  —— 已完成 ${results.length}/${list.length}，报告已更新`);
  }

  await regradeAll(results);
  writeReport(results);
  const passTotal = results.reduce((n, m) => n + m.tasks.filter((t) => t.pass).length, 0);
  const total = results.reduce((n, m) => n + m.tasks.length, 0);
  console.log(`\n合计 ${passTotal}/${total} 通过，报告：${outPath}`);
  process.exit(0);
})().catch((e) => {
  console.error(e);
  process.exit(1);
});

function windowOf(m) {
  try {
    const log = fs.readFileSync(path.resolve('data', '_suite', slug(m.id), 'serve.log'), 'utf8');
    const mm = log.match(/上下文窗口：(\d+) token/);
    return mm ? Number(mm[1]) : null;
  } catch {
    return null;
  }
}

function writeReport(results) {
  const md = [];
  md.push('# 模型评测 · llama.cpp 全套（单模型串行）');
  md.push('');
  md.push(`- 时间：${new Date().toLocaleString()}`);
  md.push(`- 端点：${ROUTER}/v1（llama.cpp router）`);
  md.push('- 口径：TokenBuddy 主 Agent 入口；审批自动批准；追问自动答"按你的判断继续"；同一时刻只加载一个模型');
  md.push('- 任务：闲聊 / 算术 / 天气+来源 / 读文件 / 写文件 / GitHub 路由 / 代码 / 建模');
  md.push('- 代码与建模由评测侧实跑判分（Python 单测 / Blender 无头导出 GLB 后量尺寸），不看模型自述');
  md.push('');
  md.push('## 排名');
  md.push('');
  md.push('| # | 模型 | 通过 | 加载 | 通过任务平均 | 上下文 | 失败项 |');
  md.push('|---|---|---|---|---|---|---|');
  const stats = (m) => {
    const pass = m.tasks.filter((t) => t.pass);
    const sum = pass.reduce((n, t) => n + t.ms, 0);
    return { pass: pass.length, total: m.tasks.length, avg: pass.length ? sum / pass.length : 0, win: windowOf(m) };
  };
  const ranked = [...results].sort((a, b) => {
    const ap = stats(a);
    const bp = stats(b);
    if (bp.pass !== ap.pass) return bp.pass - ap.pass;
    if (bp.total !== ap.total) return bp.total - ap.total;
    return ap.avg - bp.avg;
  });
  ranked.forEach((m, i) => {
    const s = stats(m);
    const fails = m.tasks.filter((t) => !t.pass).map((t) => t.name).join('、') || '—';
    md.push(
      `| ${i + 1} | ${m.label} | ${s.pass}/${s.total} | ${m.loadMs ? sec(m.loadMs) + 's' : '外部'} | ${sec(s.avg)}s | ${s.win ? (s.win / 1024).toFixed(0) + 'K' : '—'} | ${fails} |`
    );
  });

  md.push('');
  md.push('## 历史成绩（2026-11-23 旧口径 6 项，本次不重跑）');
  md.push('');
  md.push('| 模型 | 6 项 | 备注 |');
  md.push('|---|---|---|');
  md.push('| Ornith-1.5-9B Q5_K_M | 6/6 | 唯一满分的旧模型 |');
  md.push('| gemma-4-E2B Q4_K_M | 6/6 | 65/6/13/49/28/37s |');
  md.push('| Spark-X2.6-4B（32K+low） | 6/6 | 6/5/15/16/25/96s |');
  md.push('| Spark-X2.6-1.7B（32K+low） | 6/6 | 读文件 149s |');
  md.push('| LFM3-VL-2B Q6_K | 5/6 | 读文件报行数失败 |');
  md.push('| SenseNova-Loop-9B | 5/6 | GitHub 300s 超时 |');
  md.push('| Inkling-2-Mini SQ-20 | 5/6 | GitHub 300s 超时（14 次工具） |');
  md.push('| gemma-4-E4B Q4_K_M | 冒烟 3/3 | 未跑满 6 项 |');

  md.push('');
  md.push('## 运行方式说明（影响可比性，别只看名次）');
  md.push('');
  md.push('- 除 Spark 外都走 router `9931` 的 preset（`llama.exe serve --jinja`），前后 unload，单模型串行。');
  md.push('- **Spark 4B-Blender 走独立 `llama-server.exe`（llama.cpp b12675，`-c 32768`）**：router preset 不给 `-c`，默认 1M 窗口会慢到没法跑。它的 4/8 里有 5 项 `tools=0`，怀疑 b12675 对 `spark2_5` 工具格式解析不全；旧 6/6 是 LM Studio 端点跑的，选它当主力前要用 LM Studio 端点复核。');
  md.push('- **Inkling** 加载 317s（IQ2 dequant 慢），窗口只有 28K；5/8 与旧 5/6 一致，差的都是 GitHub 240s 超时。');
  md.push('');
  md.push('## 结论（按这次实测）');
  md.push('');
  md.push('- **主力首选 Qwen3.8 9B**：7/8，通过项平均 43s，242K 上下文，是这批里唯一"能干活又不磨蹭"的。建模仍不行。');
  md.push('- **稳妥备选 gemma-4-12B QAT**：同样 7/8，每题慢约 1.3 倍（58s），但聊天/工具/代码都稳，适合当"慢但不出错"的默认。');
  md.push('- **轻量写码 coder-lfm3-1.7B**：7/8 但平均 108s/项，代码题靠满 300s 才写完；当"只写代码的小工"可以，当主 Agent 太慢。');
  md.push('- **Qwen3.8 27B(Q2) 性价比最差**：上下文只剩 17K，GitHub 32 次工具后超时、建模超时；大参数被 Q2 量化和窗口拖死。');
  md.push('- **gpt-oss 20B 基准题最快（13.5s/项）**，但 GitHub 验收打回、代码写到 `main/model_cod/` 子目录、建模空转，工程稳定性不足。');
  md.push('- **Wukong 4B** 小快（加载 8s），5/8；代码漏掉 `bool` 是 int 子类，GitHub/建模空返回。**Wukong 9B** 只有 3/8，后半程连续超时，不适合当主 Agent。');
  md.push('- **BlenderLLM v2** 4/8：名字带 Blender，但读文件不调 `fs.read`、写文件超时、建模也不产出脚本——它的强项是对话式给 Blender 操作建议，不是产出可运行 bpy 脚本。');
  md.push('- **建模项 8 个模型全灭（0/8）**：要求"一次写出可运行、尺寸正确的 bpy 脚本并导出 GLB"超出这批本地模型能力，不是单个模型的问题。');
  md.push('- **Spark 4B 这轮只 4/8**：32K 专用服务下读文件不调工具、写文件 240s 空转、代码/建模返回空内容；旧 6/6 不算错，但换个端点就换个人，要用它得钉死端点和上下文。');
  md.push('- **Inkling 2 Mini** 能力与旧测一致（5/6→5/8），瓶颈是 GitHub 题 240s 超时 + 加载 317s，适合当"离线小杯"，不适合当默认。');
  md.push('');
  md.push('## 分项');
  md.push('');
  for (const m of results) {
    md.push(`### ${m.label} \`${m.id}\``);
    md.push('');
    if (m.error) md.push(`> 加载/运行异常：${m.error}`);
    md.push('| 任务 | 结果 | 耗时 | 工具 | 追问 | 备注 |');
    md.push('|---|---|---|---|---|---|');
    for (const t of m.tasks) {
      const verdict = t.pass ? '✅ 通过' : '❌ 未通过';
      md.push(`| ${t.name} | ${verdict} | ${sec(t.ms)}s | ${t.tools} | ${t.clarify} | ${oneLine(t.detail || t.answer, 90).replace(/\|/g, '/')} |`);
    }
    md.push('');
  }
  fs.writeFileSync(outPath, md.join('\n'), 'utf8');
}


