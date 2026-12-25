// 隔离实测：同样的“最近兑换码”请求，必须真的走联网搜索而不是闲聊快路。
// 只读安装版设置里的模型/搜索配置；密钥不进命令行、不写证据文件。
import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import {spawn} from 'node:child_process';
import {randomBytes,createHash} from 'node:crypto';
import {once} from 'node:events';
import {setTimeout as delay} from 'node:timers/promises';

const installed = process.env.QA_INSTALL || 'C:/Program Files/TokenBuddy';
const repo = process.env.QA_REPO || process.cwd();
const settings = JSON.parse(fs.readFileSync(path.join(installed, 'data', 'settings.json'), 'utf8'));
const profile = (settings.model_profiles || []).find(p => p.id === settings.active_profile) || settings;
const apiKey = profile.api_key || '';
const searchKey = settings.search_api_key || '';
if (!profile.base_url || !profile.model || !apiKey || !searchKey) {
  throw Error('安装版设置里缺少可用的模型或搜索配置');
}

const root = fs.mkdtempSync(path.resolve(repo, 'build', 'search-live-'));
const data = path.join(root, 'data');
fs.mkdirSync(data, {recursive: true});
fs.copyFileSync(path.join(installed, 'data', 'settings.json'), path.join(data, 'settings.json'));
const exe = path.join(root, 'tokenbuddy.exe');
fs.copyFileSync(process.env.QA_EXE || path.join(repo, 'target', 'release', 'tokenbuddy.exe'), exe);
fs.cpSync(path.join(repo, 'web', 'dist'), path.join(root, 'web', 'dist'), {recursive: true});

const probe = net.createServer();
probe.listen(0, '127.0.0.1');
await once(probe, 'listening');
const port = probe.address().port;
await new Promise(r => probe.close(r));
const base = 'http://127.0.0.1:' + port;
const prompt = '晚上好,帮我找一下最近绝区零游戏的奖励兑换码';

const report = {
  prompt,
  fixture: 'isolated copy of release exe + installed settings, real model and real Tavily',
  exeSha256: createHash('sha256').update(fs.readFileSync(exe)).digest('hex'),
  model: profile.model,
  baseUrl: profile.base_url,
};
const clean = {...process.env};
for (const k of Object.keys(clean)) {
  if (k.startsWith('HARNESS_') || k.startsWith('QA_')) delete clean[k];
}
const app = spawn(exe, ['--serve'], {
  cwd: root,
  windowsHide: true,
  stdio: 'ignore',
  env: {
    ...clean,
    HARNESS_ADDR: '127.0.0.1:' + port,
    HARNESS_DB: path.join(data, 'qa.db'),
    HARNESS_WORKSPACE: path.join(root, 'workspace'),
    HARNESS_PERSONA: path.join(data, 'persona.json'),
    HARNESS_ENGINE: 'llm',
    HARNESS_LLM_PROTOCOL: 'openai',
    HARNESS_LLM_BASE_URL: profile.base_url,
    HARNESS_LLM_MODEL: profile.model,
    HARNESS_LLM_API_KEY: apiKey,
    HARNESS_APPROVAL: 'ui',
    HARNESS_CLARIFY: 'off',
    HARNESS_LLM_TIMEOUT_SECS: '60',
  },
});

const json = (p, body) => fetch(base + p, {
  method: body === undefined ? 'GET' : 'POST',
  headers: {'content-type': 'application/json'},
  body: body === undefined ? undefined : JSON.stringify(body),
  signal: AbortSignal.timeout(15000),
}).then(async r => {
  if (!r.ok) throw Error(p + ': HTTP ' + r.status);
  return r.json();
});

const redact = s => String(s).split(apiKey).join('[redacted]').split(searchKey).join('[redacted]');
try {
  let health;
  for (let i = 0; i < 100; i++) {
    try { health = await json('/api/health'); break; } catch {
      if (app.exitCode !== null) throw Error('application exited');
      await delay(200);
    }
  }
  if (!health || health.engine !== 'llm') throw Error('wrong engine: ' + JSON.stringify(health));
  report.health = {engine: health.engine, model: health.model};

  const start = Date.now();
  const {sessionId} = await json('/api/run', {input: prompt});
  let status = 'TIMEOUT', events = [], turns = [];
  for (let i = 0; Date.now() - start < 180000; i++) {
    const hist = await json('/api/sessions/' + sessionId);
    const latest = await json('/api/latest');
    const running = (await json('/api/health')).running;
    turns = hist.turns || [];
    if (latest.sessionId === sessionId) events = latest.events || [];
    if (!running && events.length && (turns.length || events.some(e => e.type === 'error'))) {
      status = 'DONE';
      break;
    }
    await delay(700);
  }
  const turn = turns.at(-1) || {};
  const tools = events.filter(e => e.type === 'tool.call').map(e => e.payload);
  const answer = String(turn.answer || events.filter(e => e.type === 'agent.message').at(-1)?.payload?.text || '');
  const created = events.find(e => e.type === 'task.created')?.payload;
  const webCalls = tools.filter(t => t.tool === 'web.search' || t.tool === 'mcp.call');
  const hasUrl = /https?:\/\//.test(answer);
  const falseClaims = ['没有联网能力', '没有可检索的工具', '工具调用次数已用完', '工具用完了']
    .filter(s => answer.includes(s));
  report.result = {
    status,
    seconds: Math.round((Date.now() - start) / 100) / 10,
    rationale: created?.rationale,
    toolCalls: tools.map(t => [t.tool, t.phase, t.ok]),
    webSearchOk: webCalls.some(t => t.phase === 'end' && t.ok),
    hasUrl,
    falseClaims,
    errors: events.filter(e => e.type === 'error').map(e => redact(e.payload?.message || '')),
    answer: redact(answer),
  };
  report.pass = status === 'DONE' && report.result.webSearchOk && hasUrl
    && !falseClaims.length && !String(created?.rationale || '').includes('闲聊');
} catch (e) {
  report.error = redact(e.stack || e.message || e);
} finally {
  if (app.exitCode === null) {
    const closed = once(app, 'exit');
    app.kill();
    await closed;
  }
  const out = path.join(root, 'results.json');
  fs.writeFileSync(out, redact(JSON.stringify(report, null, 2)));
  console.log(redact(JSON.stringify({pass: report.pass, result: report.result, error: report.error, evidence: out}, null, 2)));
  if (!report.pass) process.exitCode = 1;
}
