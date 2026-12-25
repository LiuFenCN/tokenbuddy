// 隔离实测：会话入口唯一性与睡眠整理窗口。只读安装版数据副本，不改线上数据。
import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import http from 'node:http';
import {spawn} from 'node:child_process';
import {once} from 'node:events';
import {setTimeout as delay} from 'node:timers/promises';

const installed = process.env.QA_INSTALL || 'C:/Program Files/TokenBuddy';
const repo = process.env.QA_REPO || process.cwd();
const root = fs.mkdtempSync(path.resolve(repo, 'build', 'session-sleep-live-'));
const data = path.join(root, 'data');
fs.cpSync(path.join(installed, 'data'), data, {recursive: true});
const exe = path.join(root, 'tokenbuddy.exe');
fs.copyFileSync(path.join(repo, 'target', 'release', 'tokenbuddy.exe'), exe);
fs.cpSync(path.join(repo, 'web', 'dist'), path.join(root, 'web', 'dist'), {recursive: true});

// Windows 本机把 7681-7780 留作保留端口；应用命中会回退随机端口，
// 测试脚本就找不到它了。这里直接避开这段，也避开 <20000 的低端。
// 用有上限的 for 循环，绝不留死循环（之前 while 版本在这卡死过）。
let port = 0;
for (let attempt = 0; attempt < 50 && (port < 20000 || (port >= 7681 && port <= 7780)); attempt++) {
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
if (!port) throw Error('拿不到可用的高端口');
const base = 'http://127.0.0.1:' + port;
const clean = {...process.env};
for (const k of Object.keys(clean)) {
  if (k.startsWith('HARNESS_') || k.startsWith('QA_') ||
      /^(HTTP_PROXY|HTTPS_PROXY|ALL_PROXY|NO_PROXY)$/i.test(k)) delete clean[k];
}
const log = path.join(root, 'app.log');
const logFd = fs.openSync(log, 'w');
const app = spawn(exe, ['--serve'], {
  cwd: root,
  windowsHide: true,
  stdio: ['ignore', logFd, logFd],
  env: {
    ...clean,
    HARNESS_ADDR: '127.0.0.1:' + port,
    HARNESS_DB: path.join(data, 'harness.db'),
    HARNESS_WORKSPACE: path.join(root, 'workspace'),
    HARNESS_PERSONA: path.join(data, 'persona.json'),
  },
});

// 用 node:http 直连，避开 undici fetch 读代理环境变量的问题。
const json = (p) => new Promise((resolve, reject) => {
  const req = http.get(base + p, {timeout: 8000}, r => {
    let buf = '';
    r.setEncoding('utf8');
    r.on('data', c => buf += c);
    r.on('end', () => {
      if (r.statusCode !== 200) return reject(Error(`${p}: HTTP ${r.statusCode}`));
      try { resolve(JSON.parse(buf)); } catch (e) { reject(Error(`${p}: bad JSON: ${e.message}`)); }
    });
  });
  req.on('timeout', () => req.destroy(Error(`${p}: timeout`)));
  req.on('error', reject);
});

const windowStart = (w) => String(w || '').split('→')[0].trim();
const report = {fixture: 'isolated copy of installed data + release exe', port};
try {
  let up = false;
  for (let i = 0; i < 150; i++) {
    try { await json('/api/health'); up = true; break; } catch {
      if (app.exitCode !== null) throw Error(`application exited, log: ${fs.readFileSync(log, 'utf8').slice(-800)}`);
      await delay(200);
    }
  }
  if (!up) throw Error(`health never up, log: ${fs.readFileSync(log, 'utf8').slice(-800)}`);
  const sessions = (await json('/api/sessions')).sessions || [];
  const mainFamily = sessions.filter(s => {
    const project = (s.project || 'main').trim();
    const title = (s.title || '').trim();
    return !s.archived && project === 'main' && (title === '主会话' || title.startsWith('主会话 · 分支'));
  }).sort((a, b) => (b.updatedAt || 0) - (a.updatedAt || 0));
  const home = mainFamily[0];
  const latest = await json('/api/latest');
  const replay = latest.runId ? await json('/api/replay/' + encodeURIComponent(latest.runId)) : {};
  const sleep = await json('/api/sleep');
  const backfill = await json('/api/sleep?lookbackDays=7');
  const defStart = windowStart(sleep.today?.window);
  const bfStart = windowStart(backfill.today?.window);
  report.result = {
    mainFamilyCount: mainFamily.length,
    homeId: home?.id,
    homeTitle: home?.title,
    latestSessionId: latest.sessionId,
    replaySessionId: replay.sessionId,
    replayMatchesLatest: Boolean(latest.sessionId && replay.sessionId === latest.sessionId),
    homeMatchesLatest: Boolean(home && home.id === latest.sessionId),
    sleepWindow: sleep.today?.window,
    backfillWindow: backfill.today?.window,
    windowMovedBack: Boolean(defStart && bfStart && bfStart < defStart),
    sleepTurns: sleep.today?.turns,
    backfillTurns: backfill.today?.turns,
  };
  report.pass = report.result.replayMatchesLatest
    && report.result.homeMatchesLatest
    && report.result.windowMovedBack;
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
