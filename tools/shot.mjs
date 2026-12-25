/**
 * 界面截图存档（连**已经在跑的窗口**，不自己起浏览器）。
 *
 * 为什么不用无头 Edge：glass 效果的验收点是 backdrop-filter 到底糊没糊到东西，
 * 而 headless + --disable-gpu 走的是软件合成，可能出现"代码对、截图平"的假阴性。
 * 这里直接挂 CDP 到真窗口（tokenbuddy.exe 带 TOKENBUDDY_CDP_PORT 启动），
 * 截到的就是用户屏幕上那一层。
 *
 * 用法：
 *   node tools/shot.mjs 9333            → 日间/夜间/窄窗 三张，存 tools/shot-*.png
 *   node tools/shot.mjs 9333 out/prefix → 换输出前缀
 */
import { writeFileSync } from 'node:fs';
import { setTimeout as sleep } from 'node:timers/promises';

const PORT = Number(process.argv[2] ?? 9333);
const PREFIX = process.argv[3] ?? 'tools/shot';

class Cdp {
  constructor(ws) {
    this.ws = ws;
    this.id = 0;
    this.pending = new Map();
    ws.addEventListener('message', (ev) => {
      const m = JSON.parse(ev.data);
      if (m.id && this.pending.has(m.id)) {
        const { resolve, reject } = this.pending.get(m.id);
        this.pending.delete(m.id);
        m.error ? reject(new Error(m.error.message)) : resolve(m.result);
      }
    });
  }
  static async connect(url) {
    const ws = new WebSocket(url);
    await new Promise((res, rej) => {
      ws.addEventListener('open', res, { once: true });
      ws.addEventListener('error', () => rej(new Error('CDP 连接失败')), { once: true });
    });
    return new Cdp(ws);
  }
  send(method, params = {}) {
    const id = ++this.id;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }
  async eval(expression) {
    const r = await this.send('Runtime.evaluate', {
      expression,
      returnByValue: true,
      awaitPromise: true,
    });
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? '页面异常');
    return r.result.value;
  }
  async shot(file) {
    const r = await this.send('Page.captureScreenshot', { format: 'png' });
    writeFileSync(file, Buffer.from(r.data, 'base64'));
    console.log(`  存 ${file}`);
  }
}

async function page() {
  for (let i = 0; i < 60; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${PORT}/json`);
      const pages = (await r.json()).filter((t) => t.type === 'page' && t.webSocketDebuggerUrl);
      // 挑真正加载了应用的页面：about:blank 不算
      const hit = pages.find((p) => !/^about:blank$/.test(p.url)) ?? pages[0];
      if (hit) return hit;
    } catch {
      /* 窗口还没起来 */
    }
    await sleep(250);
  }
  throw new Error(`连不上 CDP ${PORT}`);
}

const t = await page();
const cdp = await Cdp.connect(t.webSocketDebuggerUrl);
await cdp.send('Page.enable');
await cdp.send('Runtime.enable');
// 关缓存：反复改样式反复截图时，index.html 命中旧缓存会让人以为改动没生效
await cdp.send('Network.enable');
await cdp.send('Network.setCacheDisabled', { cacheDisabled: true });

console.log(`目标页面：${t.url}`);
await cdp.send('Emulation.setDeviceMetricsOverride', {
  width: 1440,
  height: 900,
  deviceScaleFactor: 1,
  mobile: false,
});

for (const mode of ['light', 'dark']) {
  await cdp.eval(`localStorage.setItem('tokenbuddy.theme', '${mode}'); location.reload();`);
  await sleep(1600);
  await cdp.shot(`${PREFIX}-${mode}.png`);
}

// 窄窗：验证自适应（顶栏换行、侧栏收窄、无横向溢出）
await cdp.send('Emulation.setDeviceMetricsOverride', {
  width: 1024,
  height: 760,
  deviceScaleFactor: 1,
  mobile: false,
});
await sleep(700);
const overflow = await cdp.eval(
  `(() => ({ sw: document.documentElement.scrollWidth, cw: document.documentElement.clientWidth,
             side: getComputedStyle(document.querySelector('.side')).width }))()`,
);
console.log('  窄窗溢出检查：', JSON.stringify(overflow));
await cdp.shot(`${PREFIX}-narrow.png`);

cdp.ws.close();
process.exit(0);
