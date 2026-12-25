// 隔离实测：用户回"不要问我"后任务不能消失，要按原话继续开工。
// 只读安装版设置里的模型配置；密钥不进命令行、不写证据文件。
import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import http from 'node:http';
import {spawn} from 'node:child_process';
import {createHash} from 'node:crypto';
import {once} from 'node:events';
import {setTimeout as delay} from 'node:timers/promises';

const installed = process.env.QA_INSTALL || 'C:/Program Files/TokenBuddy';
const repo = process.env.QA_REPO || process.cwd();
const settings = JSON.parse(fs.readFileSync(path.join(installed, 'data', 'settings.json'), 'utf8'));
const profile = (settings.model_profiles || []).find(p => p.id === settings.active_profile) || settings;
const apiKey = profile.api_key || '';
if (!profile.base_url || !profile.model || !apiKey) throw Error('安装版设置缺少可用模型配置');

const root = fs.mkdtempSync(path.resolve(repo, 'build', 'clarify-live-'));
const data = path.join(root, 'data');
fs.mkdirSync(data, {recursive: true});
fs.copyFileSync(path.join(installed, 'data', 'settings.json'), path.join(data, 'settings.json'));
const exe = path.join(root, 'tokenbuddy.exe');
fs.copyFileSync(process.env.QA_EXE || path.join(repo, 'target', 'release', 'tokenbuddy.exe'), exe);
fs.cpSync(path.join(repo, 'web', 'dist'), path.join(root, 'web', 'dist'), {recursive: true});

// 有上限的端口探测，避开 Windows 保留段（7681-7780）。
let port = 0;
for (let i = 0; i < 50 && (port < 20000 || (port >= 7681 && port <= 7780)); i++) {
  const probe = net.createServer();
  try {
    await new Promise((resolve, reject) => {
      probe.once('error', reject);
      probe.listen(0, '127.0.0.1', resolve);
    });
    port = probe.address().port;
  } catch { port = 0; }
  await new Promise(r => probe.close(r));
}
if (!port) throw Error('拿不到可用高端口');
const base = 'http://127.0.0.1:' + port;

const clean = {...process.env};
for (const k of Object.keys(clean)) {
  if (k.startsWith('HARNESS_') || k.startsWith('QA_') ||
      /^(HTTP_PROXY|HTTPS_PROXY|ALL_PROXY|NO_PROXY)$/i.test(k)) delete clean[k];
}
const log = path.join(root, 'app.log');
const logFd = fs.openSync(log, 'w');
const app = spawn(exe, ['--serve'], {
  cwd: root, windowsHide: true, stdio: ['ignore', logFd, logFd],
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
    HARNESS_CLARIFY: 'ui',
    HARNESS_LLM_TIMEOUT_SECS: '90',
  },
});

const json = (p, body) => new Promise((resolve, reject) => {
  const data = body === undefined ? undefined : JSON.stringify(body);
  const req = http.request(base + p, {
    method: body === undefined ? 'GET' : 'POST',
    headers: data ? {'content-type': 'application/json', 'content-length': Buffer.byteLength(data)} : {},
    timeout: 15000,
  }, r => {
    let buf = '';
    r.setEncoding('utf8');
    r.on('data', c => buf += c);
    r.on('end', () => {
      if (r.statusCode !== 200 && r.statusCode !== 202 && r.statusCode !== 409) {
        return reject(Error(`${p}: HTTP ${r.statusCode} ${buf.slice(0,200)}`));
      }
      try { resolve({status: r.statusCode, body: JSON.parse(buf)}); }
      catch { reject(Error(`${p}: bad JSON ${buf.slice(0,200)}`)); }
    });
  });
  req.on('timeout', () => req.destroy(Error(`${p}: timeout`)));
  req.on('error', reject);
  if (data) req.write(data);
  req.end();
});

const prompt = 'C:\\Users\\you\\.workbuddy\\skills\\daily-news\\ 学一下这个技能然后帮我出一份日报';
const report = {
  prompt,
  fixture: 'isolated release exe + installed model, UI clarify with "不要问我" reply',
  exeSha256: createHash('sha256').update(fs.readFileSync(exe)).digest('hex'),
  model: profile.model,
  baseUrl: profile.base_url,
};
try {
  let up = false;
  for (let i = 0; i < 150; i++) {
    try { await json('/api/health'); up = true; break; } catch {
      if (app.exitCode !== null) throw Error('app exited: ' + fs.readFileSync(log, 'utf8').slice(-600));
      await delay(200);
    }
  }
  if (!up) throw Error('health never up: ' + fs.readFileSync(log, 'utf8').slice(-600));

  const {body: {sessionId}} = await json('/api/run', {input: prompt});
  const start = Date.now();
  let answered = false, latest = {}, events = [], turns = [], status = 'TIMEOUT';
  for (let i = 0; Date.now() - start < 240000; i++) {
    latest = (await json('/api/latest')).body;
    if (latest.sessionId === sessionId) events = latest.events || [];
    const reqEvt = events.find(e => e.type === 'clarify.requested');
    if (reqEvt && !answered) {
      const id = reqEvt.payload.clarifyId;
      await json('/api/clarify', {clarifyId: id, answer: '不要问我，你还没看技能文件吗干读'});
      answered = true;
      report.answeredAtSec = Math.round((Date.now() - start) / 100) / 10;
    }
    const hist = (await json('/api/sessions/' + sessionId)).body;
    turns = hist.turns || [];
    const running = (await json('/api/health')).body.running;
    if (!running && events.length && (turns.length || events.some(e => e.type === 'error'))) {
      status = 'DONE';
      break;
    }
    await delay(700);
  }

  const finalAnswer = String(turns.at(-1)?.answer || '');
  const taskCreated = events.filter(e => e.type === 'task.created');
  const agentMsgs = events.filter(e => e.type === 'agent.message');
  const errs = events.filter(e => e.type === 'error');
  const statusDetails = events
    .filter(e => e.type === 'agent.status')
    .map(e => e.payload?.detail || '')
    .filter(Boolean);
  const redact = s => String(s).split(apiKey).join('[redacted]');
  report.result = {
    status,
    seconds: Math.round((Date.now() - start) / 100) / 10,
    answered,
    clarifyCount: events.filter(e => e.type === 'clarify.requested').length,
    taskCreated: taskCreated.length,
    taskGoals: taskCreated.map(e => redact(e.payload?.goal || '').slice(0, 100)),
    agentMessages: agentMsgs.length,
    errorEvents: errs.map(e => ({code: e.payload?.code, message: redact(e.payload?.message || '').slice(0, 160)})),
    statusDetails: statusDetails.slice(0, 8),
    finalAnswer: redact(finalAnswer).slice(0, 500),
    hasFinalAnswer: finalAnswer.trim().length > 0,
  };
  // 验收：只问一次、回答后仍有任务被派、有最终回答、没有"任务消失"型错误。
  report.pass = status === 'DONE'
    && answered
    && report.result.clarifyCount === 1
    && taskCreated.length > 0
    && report.result.hasFinalAnswer
    && !errs.some(e => ['PLAN_ERROR', 'CLARIFY_LIMIT'].includes(e.payload?.code));
} catch (e) {
  report.error = e.stack || String(e);
} finally {
  if (app.exitCode === null) {
    const closed = once(app, 'exit');
    app.kill();
    await closed;
  }
  fs.closeSync(logFd);
  const out = path.join(root, 'results.json');
  fs.writeFileSync(out, JSON.stringify(report, null, 2));
  console.log(JSON.stringify({...report, evidence: out}, null, 2));
  if (!report.pass) process.exitCode = 1;
}
