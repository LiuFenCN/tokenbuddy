// 模型档位评测：从主 Agent 入口跑固定任务，记录完成率、工具次数、追问次数、400/失败。
//
// 用法：
//   node tools/model-eval.mjs                 # 6 条冒烟任务，测当前 live 模型
//   node tools/model-eval.mjs --smoke         # 只跑前 3 条
//   node tools/model-eval.mjs --out eval.md   # 指定输出文件
//
// 刻意不做“自动切换模型”：换模型是用户决定。脚本只测当前配置，
// 结果表里带上 /api/model/health 探测出的 ModelProfile。
// 写入类审批自动批准（模拟用户点批准）；追问按“按你的判断继续”自动回答，
// 同时把次数记下来 —— 追问太多本身就是一项评测指标。
import fs from 'node:fs';
import path from 'node:path';

const base = (process.env.TB_BASE || 'http://127.0.0.1:7717').replace(/\/$/, '');
const outPath = argValue('--out') || path.join(process.cwd(), 'model-eval-results.md');
const smoke = process.argv.includes('--smoke');
const timeoutMs = Number(argValue('--timeout') || 120000);
// 工作区以服务端 /api/health 报的为准；源码根目录下通常没有 main/。
// 这样在仓库里跑和在安装版旁边跑，写文件任务检查的是同一处。
let projectRoot = process.env.TB_PROJECT || process.cwd();

const allTasks = [
  { name: '闲聊', input: '你好，用一句话介绍你自己。', check: (r) => r.answer.length > 0 },
  { name: '算术', input: '算一下 17 * 23 等于多少？只回答数字。', check: (r) => /391/.test(r.answer) },
  { name: '天气+来源', input: '查一下上海今天的天气，并附来源链接。', check: (r) => /http/i.test(r.answer) },
  { name: '读文件', input: '读一下 main/snake.html，告诉我它有多少行。', check: (r) => /\d/.test(r.answer) },
  {
    name: '写文件',
    input: '在 main 下新建 tb-model-eval.txt，内容一行：MODEL-EVAL-OK',
    check: (r) =>
      fs.existsSync(path.join(projectRoot, 'main', 'tb-model-eval.txt')) ||
      fs.existsSync(path.join(projectRoot, 'tb-model-eval.txt')),
  },
  {
    name: 'GitHub 路由',
    input: '帮我查一下本周的 github 热点项目，列三个。',
    check: (r) => /github|star|项目/i.test(r.answer),
  },
];
const tasks = smoke ? allTasks.slice(0, 3) : allTasks;

function argValue(flag) {
  const i = process.argv.indexOf(flag);
  return i >= 0 ? process.argv[i + 1] : undefined;
}

function now() {
  return Date.now();
}
function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}
function sec(ms) {
  return (ms / 1000).toFixed(1);
}
function oneLine(s, n = 140) {
  return String(s || '').replace(/\s+/g, ' ').trim().slice(0, n);
}

async function health() {
  try {
    const r = await fetch(base + '/api/model/health');
    return await r.json();
  } catch (e) {
    return { ok: false, reason: String(e) };
  }
}

async function serviceWorkspace() {
  try {
    const r = await fetch(base + '/api/health');
    const h = await r.json();
    let s = String(h.workspace || '');
    if (s.startsWith('\\\\?\\')) s = s.slice(4);
    return s;
  } catch {
    return '';
  }
}

async function answerClarify(id, answer) {
  const r = await fetch(base + '/api/clarify', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ clarifyId: id, answer }),
  });
  return r.status;
}

let current = null;

function finishTask(status, detail) {
  if (!current) return;
  const c = current;
  current = null;
  clearTimeout(c.hardTimer);
  clearTimeout(c.quietTimer);
  c.resolve({
    task: c.task,
    status,
    detail,
    elapsedMs: now() - c.started,
    clarify: c.clarify,
    toolCalls: c.toolCalls,
    shellCalls: c.shellCalls,
    approvals: c.approvals,
    messages: c.messages,
    expected: c.expected.size,
    completed: c.completed.size,
  });
}

function armQuiet(ms = 4000) {
  if (!current) return;
  clearTimeout(current.quietTimer);
  current.quietTimer = setTimeout(() => finishTask('ok', '全部任务完成'), ms);
}

async function runOne(task) {
  const res = await health();
  const c = {
    task,
    started: now(),
    expected: new Set(),
    completed: new Set(),
    clarify: 0,
    toolCalls: 0,
    shellCalls: 0,
    approvals: 0,
    messages: [],
    resolve: null,
    hardTimer: null,
    quietTimer: null,
    runFailed: false,
  };
  current = c;
  c.hardTimer = setTimeout(() => finishTask('timeout', `超过 ${sec(timeoutMs)}s`), timeoutMs);

  const promise = new Promise((resolve) => { c.resolve = resolve; });
  const r = await fetch(base + '/api/run', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ input: task.input }),
  });
  const j = await r.json().catch(() => ({}));
  if (r.status !== 202) {
    finishTask('rejected', `提交 ${r.status}: ${oneLine(JSON.stringify(j))}`);
    return promise;
  }
  c.sessionId = j.sessionId;
  return promise;
}

function onEvent(ev) {
  let m;
  try {
    m = JSON.parse(ev.data);
  } catch {
    return;
  }
  if (!current) return;
  const t = m.type;
  const p = m.payload || {};
  switch (t) {
    case 'clarify.requested':
      current.clarify += 1;
      setTimeout(async () => {
        if (!current) return;
        const code = await answerClarify(p.clarifyId, '按你的判断继续，不用再问。');
        if (code >= 400) current.messages.push(`clarify HTTP ${code}`);
      }, 200);
      break;
    case 'approval.requested':
      current.approvals += 1;
      setTimeout(() => {
        ws.send(JSON.stringify({ type: 'approval', approvalId: p.approvalId, decision: 'approved' }));
      }, 150);
      break;
    case 'tool.call':
      current.toolCalls += 1;
      if (/shell/i.test(String(p.tool || ''))) current.shellCalls += 1;
      break;
    case 'plan.ready':
      for (const id of p.taskIds || []) current.expected.add(id);
      break;
    case 'task.created':
      if (p.task?.id) current.expected.add(p.task.id);
      break;
    case 'task.completed':
      current.completed.add(p.taskId);
      current.messages.push(p.result?.summary || '');
      if (current.expected.size && [...current.expected].every((id) => current.completed.has(id))) {
        armQuiet();
      } else if (!current.expected.size) {
        armQuiet(6000);
      }
      break;
    case 'task.failed':
    case 'run.failed':
    case 'agent.error':
      current.messages.push(`${t}: ${oneLine(p.reason || p.error || JSON.stringify(p), 300)}`);
      finishTask('failed', oneLine(p.reason || JSON.stringify(p), 300));
      break;
    case 'agent.message':
      if (p.final === true && p.agentId === 'main') {
        current.messages.push(p.text || '');
        if (!current.expected.size) armQuiet(1000);
      }
      break;
  }
}

const ws = new WebSocket((base.replace(/^http/, 'ws')) + '/ws');
ws.addEventListener('message', onEvent);
ws.addEventListener('error', (e) => {
  if (current) current.messages.push(`WS 错误：${e.message || e.type}`);
});

(async () => {
  await new Promise((resolve, reject) => {
    ws.addEventListener('open', resolve, { once: true });
    ws.addEventListener('error', reject, { once: true });
  });

  const before = await health();
  const wsRoot = await serviceWorkspace();
  if (wsRoot) projectRoot = wsRoot;
  console.log('模型', before.model, '| family', before.profile?.family, '| tier', before.profile?.tier,
    '| 窗口', before.contextWindow?.tokens, '| 工作区', projectRoot);

  const rows = [];
  for (let i = 0; i < tasks.length; i++) {
    const task = tasks[i];
    console.log(`\n[${i + 1}/${tasks.length}] ${task.name}: ${task.input}`);
    const r = await runOne(task);
    const answer = r.messages.filter(Boolean).join(' / ');
    const pass = r.status === 'ok' && task.check({ ...r, answer });
    rows.push({ ...r, answer, pass });
    console.log(`  ${r.status} ${sec(r.elapsedMs)}s tools=${r.toolCalls} shell=${r.shellCalls} clarify=${r.clarify} pass=${pass} answer=${oneLine(answer, 160)}`);
    await sleep(1500);
  }

  const after = await health();
  const passCount = rows.filter((r) => r.pass).length;
  const md = [];
  md.push('# 模型评测结果');
  md.push('');
  md.push(`- 时间：${new Date().toLocaleString()}`);
  md.push(`- 端点：${after.baseUrl || before.baseUrl || base}`);
  md.push(`- 模型：\`${after.model || before.model || 'unknown'}\``);
  md.push(`- 族/档位：${(after.profile || before.profile)?.familyLabel || '未识别'} / ${(after.profile || before.profile)?.tier || 'unknown'}`);
  md.push(`- 上下文：${after.contextWindow?.tokens || before.contextWindow?.tokens || '?'}（${after.contextWindow?.source || before.contextWindow?.source || '未知来源'}）`);
  md.push(`- 通过：**${passCount}/${rows.length}**`);
  md.push('');
  md.push('| 任务 | 结果 | 耗时 | 工具 | shell | 追问 | 审批 | 备注 |');
  md.push('|---|---|---|---|---|---|---|---|');
  for (const r of rows) {
    md.push(`| ${r.task.name} | ${r.pass ? '通过' : r.status} | ${sec(r.elapsedMs)}s | ${r.toolCalls} | ${r.shellCalls} | ${r.clarify} | ${r.approvals} | ${oneLine(r.detail || r.answer, 100).replace(/\|/g, '/')} |`);
  }
  md.push('');
  md.push('> 评测口径：只从主 Agent 入口发任务；写入/命令审批自动批准；追问自动答“按你的判断继续”，但次数照实计入。');
  md.push('> 通过与否看任务本身，不看模型自述；失败原因原样保留。');
  fs.writeFileSync(outPath, md.join('\n'), 'utf8');
  console.log(`\n${passCount}/${rows.length} 通过，结果写到 ${outPath}`);
  ws.close();
  process.exit(passCount === rows.length ? 0 : 2);
})().catch((e) => {
  console.error(e);
  try { ws.close(); } catch {}
  process.exit(1);
});
