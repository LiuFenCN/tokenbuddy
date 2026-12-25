// Offline UI regression. No server, application database or real workspace files.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const tools = dirname(fileURLToPath(import.meta.url));
const web = resolve(tools, '../web');
const require = createRequire(join(web, 'package.json'));
const temp = mkdtempSync(join(tools, '.filepeek-test-'));
try {
  const spec = `
import React from 'react';
import { createRoot } from 'react-dom/client';
import { FilePeek } from './src/FilePeek';
const root = createRoot(document.getElementById('root'));
const tick = () => new Promise(done => setTimeout(done, 50));
const open = async path => { root.render(<FilePeek path={path} onClose={() => {}} />); await tick(); };
const save = () => window.dispatchEvent(new KeyboardEvent('keydown', { key: 's', ctrlKey: true }));
const button = () => [...document.querySelectorAll('button')].find(b => b.textContent === '保存');
const edit = value => {
  const el = document.querySelector('textarea');
  Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set.call(el, value);
  el.dispatchEvent(new Event('input', {bubbles: true}));
};
const check = (pass, why) => { if (!pass) throw Error(why); };
const writes = [];
let release;
window.fetch = async (url, opts) => {
  if (url.endsWith('/write')) { writes.push(JSON.parse(opts.body)); return Response.json({ok:true}); }
  const p = new URL(url, 'http://fixture.invalid').searchParams.get('path');
  if (p === 'slow.txt') await new Promise(r => { release = r; });
  if (p === 'failed.txt') return Response.json({ok:false,error:'读取失败'}, {status:415});
  if (p === 'bad.txt') return Response.json({ok:true});
  return Response.json({ok:true, content:p === 'empty.txt' ? '' : p, truncated:p === 'partial.txt'});
};
(async () => {
  await open('partial.txt');
  check(document.querySelector('textarea').readOnly && button().disabled, 'partial text is editable');
  save(); await tick();
  for (const p of ['failed.txt', 'bad.txt']) {
    await open(p); check(button().disabled && document.querySelector('.peek-err'), 'failed read not reported');
    save(); await tick();
  }
  await open('slow.txt'); save(); await tick();
  await open('empty.txt'); release(); await tick();
  check(document.querySelector('textarea').value === '', 'old response replaced the new draft');
  save(); await tick(); check(writes.length === 0, 'unsafe save request sent');
  edit('保留完整内容'); await tick(); check(!button().disabled, 'valid edit cannot save');
  save(); await tick(); save(); await tick();
  check(writes.length === 1 && writes[0].path === 'empty.txt' && writes[0].content === '保留完整内容', 'shortcut saved wrong data');
  edit(''); await tick(); button().click(); await tick();
  check(writes.length === 2 && writes[1].content === '', 'intentional empty edit not saved');
  document.body.dataset.test = 'passed';
})().catch(e => { document.body.dataset.test = 'failed'; document.body.dataset.reason = e.message; });`;
  await require('esbuild').build({ stdin: {contents: spec, resolveDir: web, loader: 'tsx'}, bundle: true, jsx: 'automatic', define: {'process.env.NODE_ENV': '"production"'}, outfile: join(temp, 'spec.js') });
  writeFileSync(join(temp, 'spec.html'), '<!doctype html><meta charset="utf-8"><div id="root"></div><script src="spec.js"></script>');
  const edge = process.env.EDGE_BIN || 'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe';
  const dom = await new Promise((done, fail) => {
    const child = spawn(edge, ['--headless', '--disable-gpu', '--disable-background-networking', '--no-first-run', '--user-data-dir=' + join(temp,'profile'), '--virtual-time-budget=8000', '--dump-dom', pathToFileURL(join(temp,'spec.html')).href], {stdio:['ignore','pipe','ignore']});
    let html = '';
    const timeout = setTimeout(() => child.kill(), 30000);
    child.stdout.setEncoding('utf8').on('data', chunk => {
      html += chunk;
      // Edge may stay resident after --dump-dom; stop only this dedicated test instance.
      if (html.includes('</html>')) child.kill();
    });
    child.on('error', e => { clearTimeout(timeout); fail(e); });
    child.on('close', () => { clearTimeout(timeout); done(html); });
  });
  assert.match(dom, /data-test="passed"/, dom.match(/data-reason="[^"]*"/)?.[0] || 'regression did not finish');
  console.log('PASS FilePeek: partial, failed, malformed, loading, stale response, unchanged, valid shortcut and intentional empty save');
} finally {
  rmSync(temp, {recursive:true, force:true, maxRetries:5, retryDelay:250});
}
