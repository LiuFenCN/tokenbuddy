// 隔离实测：外部绝对路径的只读访问。
// A 白名单内 → 直接读到；B 白名单外 → 弹窗同意后读到；
// C 白名单外且拒绝 → 读不到、不反复弹、任务仍有最终回答。
// 密钥只从安装版设置读取后经 env 传给隔离进程，不写证据文件。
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
const wanted = process.env.QA_PROFILE_ID || settings.active_profile;
const profile = (settings.model_profiles || []).find(p => p.id === wanted) || settings;
const apiKey = profile.api_key || '';
if (!profile.base_url || !profile.model || !apiKey) throw Error('安装版设置缺少可用模型配置');

const root = fs.mkdtempSync(path.resolve(repo, 'build', 'external-read-live-'));
const data = path.join(root, 'data');
fs.mkdirSync(data, {recursive: true});
const isoSettings = JSON.parse(JSON.stringify(settings));
const allowDir = path.join(root, 'allow');
const grantDir = path.join(root, 'grant');
const denyDir = path.join(root, 'deny');
for (const d of [allowDir, grantDir, denyDir]) fs.mkdirSync(d, {recursive: true});
fs.writeFileSync(path.join(allowDir, 'skill.md'), '技能正文标记 EXT_WHITELIST_MARKER_7K2\n');
fs.writeFileSync(path.join(grantDir, 'skill.md'), '授权正文标记 EXT_GRANT_MARKER_9Q4\n');
fs.writeFileSync(path.join(denyDir, 'skill.md'), '拒绝正文标记 EXT_DENY_MARKER_3V8\n');
isoSettings.external_read_roots = [allowDir];
fs.writeFileSync(path.join(data, 'settings.json'), JSON.stringify(isoSettings, null, 2));
const exe = path.join(root, 'tokenbuddy.exe');
fs.copyFileSync(process.env.QA_EXE || path.join(repo, 'target', 'release', 'tokenbuddy.exe'), exe);
fs.cpSync(path.join(repo, 'web', 'dist'), path.join(root, 'web', 'dist'), {recursive: true});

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
    HARNESS_CLARIFY: 'off', // 不让它问"给谁看"，弹窗只来自外部授权
    HARNESS_TOOLS: 'all',
    HARNESS_LLM_TIMEOUT_SECS: '90',
  },
});

const json = (p, body) => new Promise((resolve, reject) => {
  const payload = body === undefined ? undefined : JSON.stringify(body);
  const req = http.request(base + p, {
    method: body === undefined ? 'GET' : 'POST',
    headers: payload ? {'content-type': 'application/json', 'content-length': Buffer.byteLength(payload)} : {},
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
  if (payload) req.write(payload);
  req.end();
});

const win = p => p.replace(/\\/g, '/');
const report = {
  fixture: 'isolated release exe + installed model; whitelist / grant / deny',
  exeSha256: createHash('sha256').update(fs.readFileSync(exe)).digest('hex'),
  model: profile.model,
  baseUrl: profile.base_url,
  cases: [],
};
const scenarios = [
  {
    name: 'A_whitelist',
    marker: 'EXT_WHITELIST_MARKER_7K2',
    prompt: `用 fs.read 读这个文件并把里面的标记原样告诉我：${win(path.join(allowDir, 'skill.md'))}`,
    answer: null,
    expectMarker: true,
    expectClarify: false,
  },
  {
    name: 'B_grant',
    marker: 'EXT_GRANT_MARKER_9Q4',
    prompt: `用 fs.read 读这个文件并把里面的标记原样告诉我：${win(path.join(grantDir, 'skill.md'))}`,
    answer: '允许本次只读',
    expectMarker: true,
    expectClarify: true,
  },
  {
    name: 'C_deny',
    marker: 'EXT_DENY_MARKER_3V8',
    prompt: `用 fs.read 读这个文件并把里面的标记原样告诉我：${win(path.join(denyDir, 'skill.md'))}`,
    answer: '拒绝',
    expectMarker: false,
    expectClarify: true,
  },
];

try {
  let up = false;
  for (let i = 0; i < 150; i++) {
    try { await json('/api/health'); up = true; break; } catch {
      if (app.exitCode !== null) throw Error('app exited: ' + fs.readFileSync(log, 'utf8').slice(-600));
      await delay(200);
    }
  }
  if (!up) throw Error('health never up: ' + fs.readFileSync(log, 'utf8').slice(-600));

  for (const s of scenarios) {
    let sessionId = '';
    for (let retry = 0; retry < 5 && !sessionId; retry++) {
      try {
        const r = await json('/api/run', {input: s.prompt});
        sessionId = r.body.sessionId;
      } catch { await delay(500); }
    }
    if (!sessionId) throw Error(s.name + ': 没能发起 run');
    const start = Date.now();
    let answered = false, events = [], turns = [], status = 'TIMEOUT';
    for (let i = 0; Date.now() - start < 180000; i++) {
      const latest = (await json('/api/latest')).body;
      if (latest.sessionId === sessionId) events = latest.events || [];
      const reqEvt = events.find(e => e.type === 'clarify.requested' &&
        String(e.payload?.question || '').includes('工作区外的文件'));
      if (reqEvt && !answered && s.answer) {
        await json('/api/clarify', {clarifyId: reqEvt.payload.clarifyId, answer: s.answer});
        answered = true;
      }
      const hist = (await json('/api/sessions/' + sessionId)).body;
      turns = hist.turns || [];
      const running = (await json('/api/health')).body.running;
      if (!running && events.length && (turns.length || events.some(e => e.type === 'error'))) {
        status = 'DONE';
        break;
      }
      await delay(600);
    }
    const finalAnswer = String(turns.at(-1)?.answer || '');
    const clarifies = events.filter(e => e.type === 'clarify.requested' &&
      String(e.payload?.question || '').includes('工作区外的文件'));
    const readEvents = events.filter(e => e.type === 'tool.call' &&
      String(e.payload?.name || e.payload?.tool || '').includes('fs.read'));
    const item = {
      name: s.name,
      status,
      seconds: Math.round((Date.now() - start) / 100) / 10,
      answered,
      clarifyCount: clarifies.length,
      readCalls: readEvents.length,
      hasMarker: finalAnswer.includes(s.marker),
      finalAnswer: finalAnswer.slice(0, 360),
    };
    item.pass = status === 'DONE'
      && item.hasMarker === s.expectMarker
      && (s.expectClarify ? clarifies.length >= 1 : clarifies.length === 0)
      && (!s.expectClarify || answered);
    report.cases.push(item);
  }
  report.pass = report.cases.every(c => c.pass);
} catch (e) {
  report.error = e.stack || String(e);
} finally {
  if (app.exitCode === null) {
    const closed = once(app, 'exit');
    app.kill();
    await closed;
  }
  fs.closeSync(logFd);
  fs.writeFileSync(path.join(root, 'results.json'), JSON.stringify(report, null, 2));
  console.log(JSON.stringify({root, pass: report.pass, cases: report.cases, error: report.error}, null, 2));
}
