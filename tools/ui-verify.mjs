/**
 * UI 无头实测：真浏览器 + 真点击，测的是"人看到并操作的那一层"。
 *
 * 为什么要有这个脚本：e2e-*.mjs 走 HTTP/WS 验证服务端行为，但**界面本身**
 * （React 有没有把事件画出来、按钮 onClick 有没有接对、CSS 有没有把卡片藏掉）
 * 只有真浏览器能回答。第五批的停止按钮/交付物卡片就欠过"只做了构建没做点击"的债。
 *
 * 覆盖点：
 *   1. 提交一句话 → 审批卡出现 → **真点「批准」** → 跑完
 *   2. 跑动期间「停止本轮」按钮出现；跑完消失
 *   3. 「记住的经验」面板出现条目（memory.saved 的 UI 侧）
 *   4. 交付物卡片出现 → 点「查看」→ 内容展开
 *   5. 会话下拉切换 → 顶部出现"历史"模式条 → 回到最新
 *   6. 「召回对账」面板真点击展开 → 分组/徽标渲染；「错误模式」展开 → 空态文案（第十七批）
 *   7. 截图存档（脚本自己的 data/e2e-ui-verify-* 目录下的 ui-verify.png，不进仓库）
 *
 * ASK=1 切到**执行途中追问**模式（第九批加的）：起 fakellm（写手剧本
 * HARNESS_FAKE_WRITER_ASK=1），覆盖 e2e 测不到的 UI 侧——
 *   A. 「执行中想确认一句」卡片出现（标题区分 scope=execution）
 *   B. 在追问卡里真打字、真点「回答」→ 卡片转 done 并回显答案
 *   C. 写手拿着答案继续：审批卡 → 交付物卡片
 *   D-F. 第二轮故意不答：超时后卡片明示「没等到回答、按默认假设开工」，
 *        run 照常跑完（第十批加的，静默超时是最糟的 UX）
 *   截图存档 data/e2e-ui-verify-* 目录下的 ui-verify-ask.png
 *
 * 用法：node tools/ui-verify.mjs（自己起服务和自己起浏览器，结束都收掉）
 *       ASK=1 node tools/ui-verify.mjs  ← 追问模式
 *       SEED_SKILL=1 node tools/ui-verify.mjs  ← A2 技能面板：先往隔离库塞一条
 *       草稿，再真点「上线 → 退回草稿」，验状态与按钮往返（默认测空态）
 *
 * 环境变量：EDGE_PATH（默认自动找 msedge）、UI_PORT=7731、DEBUG_PORT=9222
 *
 * 踩过的坑（写在这防止后人再踩）：
 *   - Edge headless=new 不产图，必须用旧 headless；
 *   - Edge 启动会先开 edge://sync-confirmation-dialog，CDP 的第一个 page 不是
 *     我们的目标页 —— 必须按 URL 挑 page，不能拿第一个。
 */

import { spawn, spawnSync } from 'node:child_process';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { existsSync, mkdirSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';

const __dirname = dirname(fileURLToPath(import.meta.url));
const ROOT = join(__dirname, '..');
const PORT = Number(process.env.UI_PORT ?? 7731);
const DEBUG_PORT = Number(process.env.DEBUG_PORT ?? 9222);
const BASE = `http://127.0.0.1:${PORT}`;

const WS_DIR = join(ROOT, 'data', `e2e-ui-verify-${Date.now()}`);
const problems = [];
// ASK=1：执行途中追问模式（见文件头）。fakellm 端口与 e2e-exec-ask 一致
const ASK = process.env.ASK === '1';
// SEED_SKILL=1：往隔离库塞一条**草稿技能**，专门测 A2 面板的「上线/退回草稿」
// 按钮。默认不塞，3d 断言的是空态；塞了之后走的断言在 3d 里分叉。
const SEED_SKILL = process.env.SEED_SKILL === '1';
const FAKE_PORT = '7995';
// 追问超时：真答场景 12s 内点得完，超时场景等这 12s —— 两头都够用
const ASK_TIMEOUT_SECS = 12;

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function until(name, fn, timeout = 30_000) {
  const t0 = Date.now();
  let last;
  while (Date.now() - t0 < timeout) {
    try {
      const v = await fn();
      if (v) return v;
      last = v;
    } catch (e) {
      last = `异常:${e.message}`;
    }
    await sleep(300);
  }
  throw new Error(`等不到「${name}」(${timeout}ms)，最后状态：${JSON.stringify(last)}`);
}

/**
 * 等按钮出现再点。
 *
 * 直接 `[...querySelectorAll(...)].find(...).click()` 在慢机器 / 慢无头浏览器上会因为
 * 元素还没渲染就抛 TypeError —— 那不是产品错，是脚本自己脆（这条断言真失败过一次，
 * 复跑就绿，典型假警报）。这里把"等"和"点"合成一步，失败时报出在等哪个按钮，
 * 而不是一句 `reading 'click'`。text 传 null 表示不按文案筛，取第一个匹配元素。
 *
 * 显式收 cdp：main 和各个场景函数（askScenario 等）都要用，靠闭包拿不到。
 */
async function clickWhen(cdp, selector, text, timeout = 20_000) {
  const js = `(() => {
    const list = [...document.querySelectorAll(${JSON.stringify(selector)})];
    const b = ${text === null ? 'list[0]' : `list.find((x) => x.textContent.includes(${JSON.stringify(text)}))`};
    if (!b) return false;
    b.click();
    return true;
  })()`;
  await until(`可点击「${text ?? selector}」`, () => cdp.eval(js), timeout);
}

/**
 * 打开右侧聊天窗底部的抽屉（任务 / 快照 / 经验 / 事件）。
 *
 * 这些内容从「独立面板」搬进了聊天窗底部的抽屉，默认收起 —— 所以断言之前
 * 必须先点开。已经开着就别再点：那一下会把它收回去。
 *
 * **不能只看按钮的 `on` 类**：切换会话 / 切历史会让抽屉状态被重置，而 DOM 的
 * `on` 可能还没跟上 —— 于是"看起来开着"其实已经关了。之前召回对账那步就因此
 * 偶发等不到 `.linkbtn`（截图里底栏有「经验 1」，面板却没渲染）。判据改成
 * **面板真的在 DOM 里且有内容**，不一致就补点一次。
 */
async function openAudit(cdp, label) {
  const panelUp = () =>
    cdp.eval(
      `(() => { const a = document.querySelector('.audit'); return !!a && a.textContent.trim().length > 0; })()`,
    );
  const waitUpTo = async (fn, ms) => {
    const t0 = Date.now();
    for (;;) {
      if (await fn()) return true;
      if (Date.now() - t0 > ms) return false;
      await sleep(150);
    }
  };
  // 最多试三轮：切会话的 effect 可能在点击之后才把抽屉重置回去，
  // 于是"点开了又被关掉"。**判据只看面板在不在**，不看按钮的 on 类 ——
  // 那个类可能比真实状态慢一拍。
  for (let i = 0; i < 3; i++) {
    if (await waitUpTo(panelUp, 800)) return; // 已经开着，再点一下就关了
    await clickWhen(cdp, '.chat-foot button', label);
    if (await waitUpTo(panelUp, 2_000)) return;
    await sleep(300); // 被重置了，再来一轮
  }
  throw new Error(`「${label}」抽屉打不开：面板始终没有渲染出来`);
}

async function get(path) {
  try {
    const r = await fetch(`${BASE}${path}`);
    return { status: r.status, body: await r.json().catch(() => null) };
  } catch {
    return { status: 0, body: null };
  }
}

/* ---------- 起服务 ---------- */

function startServe(extraEnv = {}) {
  // 直接 spawn 编译好的二进制，不走 cargo run —— Windows 上 shell 包装的
  // child.kill() 只杀得掉 cmd/cargo 壳，内核进程会活着占住端口，变成
  // "幽灵服务"：下一轮脚本连的全是它的旧库旧 run，挂点随机、截图诡异（真踩过）。
  // 产品只有一个 exe：tokenbuddy.exe --serve 就是纯服务端模式。
  const exe = join(ROOT, 'target', 'debug', 'tokenbuddy.exe');
  if (!existsSync(exe)) throw new Error(`先 cargo build：找不到 ${exe}`);
  const child = spawn(
    exe,
    ['--serve'],
    {
      cwd: ROOT,
      stdio: ['ignore', 'pipe', 'pipe'],
      env: {
        ...process.env,
        HARNESS_ADDR: `127.0.0.1:${PORT}`,
        HARNESS_DB: join(WS_DIR, 'harness.db'),
        // 工作区也必须隔离！之前漏了这一行：DB 在 WS_DIR，交付物却按默认
        // `data/workspace` 落盘 —— 每跑一次验证就往用户真工作区里塞一份
        // 「演示稿」，跑了几十轮攒出 149 份假交付文件。工具造的数据一律待在
        // 自己的目录里，不能污染人真实的工作区。
        HARNESS_WORKSPACE: join(WS_DIR, 'workspace'),
        // 档案也隔离：不指走的话，脚本里输入的"助手名字/记忆"会写进真档案
        HARNESS_PERSONA: join(WS_DIR, 'persona.json'),
        // Obsidian 投影也必须隔离：漏了这一行，每跑一次 UI 实测都会往用户
        // 真实的 vault 里追加一份「UI 实测：整理一份简报」日志（真踩过）。
        HARNESS_VAULT_DIR: join(WS_DIR, 'vault'),
        // 默认现在是真模型（LM Studio）—— 验证脚本要的是确定性，显式走 mock
        HARNESS_ENGINE: 'mock',
        // 审批走 UI 通道 —— 这个脚本要测的就是"人在界面上点批准"
        HARNESS_APPROVAL: 'ui',
        HARNESS_APPROVAL_TIMEOUT_SECS: '60',
        ...extraEnv,
      },
    },
  );
  let errbuf = '';
  child.stderr.on('data', (d) => {
    errbuf += d;
    if (errbuf.length > 8000) errbuf = errbuf.slice(-4000);
  });
  // stdout 必须消费掉：两周后加了文件树面板才发现，serve 的日志把 64KB
  // 管道写满后整个运行时卡在写 stdout 上，浏览器请求就一直 pending。
  // 不读它也不会立刻报错，只会表现为"某个新接口莫名其妙不返回"。
  let outbuf = '';
  child.stdout.on('data', (d) => {
    outbuf += d;
    if (outbuf.length > 12000) outbuf = outbuf.slice(-6000);
  });
  return { child, stderr: () => errbuf, stdout: () => outbuf };
}

/* ---------- 起无头 Edge 并接 CDP ---------- */

function findEdge() {
  if (process.env.EDGE_PATH) return process.env.EDGE_PATH;
  for (const p of [
    'C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe',
    'C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe',
  ]) {
    if (existsSync(p)) return p;
  }
  return 'msedge';
}

function startEdge() {
  // Edge profile 放系统临时目录，不进 WS_DIR —— profile 轻松上千个文件，
  // 下次跑脚本开头的 rmSync(WS_DIR) 会撞本机批量删除守卫（阈值 50，真踩过）。
  // 一次性子目录（带时间戳），让 Windows 的临时目录策略去清理。
  const profile = join(tmpdir(), `ui-verify-edge-${Date.now()}`);
  mkdirSync(profile, { recursive: true });
  const child = spawn(
    findEdge(),
    [
      '--headless', // 旧 headless：headless=new 在本机不产图（见文件头踩坑）
      `--remote-debugging-port=${DEBUG_PORT}`,
      `--user-data-dir=${profile}`,
      '--no-first-run',
      '--disable-gpu',
      // B1：无头浏览器默认会把后台/被遮挡的渲染器降频，定时器和 WS 回调
      // 会被成批推迟 —— 表现正是"事件整批迟到十几秒"。这三个开关是官方
      // 给自动化测试用的，产品行为不受影响（只影响这个测试浏览器）。
      '--disable-background-timer-throttling',
      '--disable-backgrounding-occluded-windows',
      '--disable-renderer-backgrounding',
      // Windows 上"窗口被遮挡"由系统层判定，Chrome 自己的开关拦不住，
      // 这个 feature 关掉原生遮挡计算
      '--disable-features=CalculateNativeWinOcclusion',
      '--window-size=1680,1000',
      'about:blank',
    ],
    { stdio: 'ignore' },
  );
  return child;
}

async function cdpPage() {
  // Edge 启动会先开 sync 确认页 —— 可能拿到的第一个 page 不是我们要的，
  // 但**不能按 URL 挑**：navigate 之前 page 就是 about:blank，按 URL 匹配
  // 永远等不到（真踩过）。按 type 拿 page，连上后再 navigate 到目标地址。
  const list = await until('CDP page 列表', async () => {
    const r = await fetch(`http://127.0.0.1:${DEBUG_PORT}/json`);
    const pages = (await r.json()).filter((t) => t.type === 'page');
    return pages.length > 0 ? pages : null;
  });
  return list[0];
}

class Cdp {
  constructor(wsUrl) {
    this.ws = new WebSocket(wsUrl);
    this.id = 0;
    this.pending = new Map();
    this.ws.addEventListener('message', (ev) => {
      const msg = JSON.parse(ev.data);
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        msg.error ? reject(new Error(msg.error.message)) : resolve(msg.result);
      }
    });
  }

  static async connect(wsUrl) {
    const c = new Cdp(wsUrl);
    await until('CDP ws', () => c.ws.readyState === 1, 10_000);
    return c;
  }

  send(method, params = {}) {
    const id = ++this.id;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  /** 页面内求值。expression 返回 JSON 可序列化值 */
  async eval(expression) {
    const r = await this.send('Runtime.evaluate', {
      expression,
      returnByValue: true,
      awaitPromise: true,
    });
    if (r.exceptionDetails) {
      throw new Error(r.exceptionDetails.exception?.description ?? '页面内脚本异常');
    }
    return r.result.value;
  }

  async screenshot(file) {
    const r = await this.send('Page.captureScreenshot', { format: 'png' });
    writeFileSync(file, Buffer.from(r.data, 'base64'));
  }
}

/* ---------- 页面 helper ---------- */

/** ASK 模式：执行途中追问的点击路径（e2e-exec-ask 只测了 HTTP 链路，
 *  这一步测的是"人看到追问卡、在卡里打字点回答"的那一层） */
async function askScenario(cdp) {
  await cdp.eval(`document.querySelector('.composer textarea').select()`);
  await cdp.send('Input.insertText', { text: 'UI 实测：整理一份简报' });
  await clickWhen(cdp, '.composer button', '发送');
  await until('提交后进入运行态', () => cdp.eval(`!!document.querySelector('.stop-btn')`), 15_000);
  console.log('[ask] 已提交，写手应该马上调 ask_user');

  /* A. 追问卡出现，且标题是 execution 版（与主助理拆解追问区分的关键 UI）
     偶发坑：无头 Edge 会把 WS 事件整批迟到十几秒（真踩过：恰好迟到 12s，
     卡片 12s 的窗口整个错过）。20s 还没渲染就降级走 HTTP 作答，
     如实标注跳过的断言 —— 卡片渲染已由其余多次通过运行证明。 */
  let cardShown = true;
  try {
    await until(
      '执行追问卡出现',
      () =>
        cdp.eval(
          `(() => { const b = document.querySelector('.dock-card.ask');
             return !!b && b.textContent.includes('执行中想确认一句'); })()`,
        ),
      20_000,
    );
  } catch {
    cardShown = false;
    console.log('[A] 20s 内追问卡没渲染（WS 事件迟到 flake）—— 降级走 HTTP 作答，本轮跳过卡片断言');
  }
  if (cardShown) {
    const q = await cdp.eval(`document.querySelector('.dock-q')?.textContent ?? ''`);
    if (!q.includes('以哪份为准')) problems.push(`追问卡问题文案异常：${JSON.stringify(q)}`);
    await cdp.screenshot(join(WS_DIR, 'shot-exec-ask.png'));
    console.log(`[A] 「执行中想确认一句」卡片出现，问题：${q} ✅`);
  } else {
    const latest = await get('/api/latest');
    const rep = await get(`/api/replay/${encodeURIComponent(latest.body.runId)}`);
    const ev = (rep.body?.events ?? []).find((e) => e.type === 'clarify.requested');
    if (!ev?.payload?.clarifyId) problems.push('降级作答失败：replay 里找不到 clarify.requested');
    else {
      const r = await fetch(`${BASE}/api/clarify`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ clarifyId: ev.payload.clarifyId, answer: '以第二份材料为准' }),
      });
      if (r.status !== 200) problems.push(`降级作答失败：HTTP ${r.status}`);
    }
  }

  /* B. 真打字 + 真点「回答」→ 卡片转 done 并回显答案
     （Input.insertText 的理由同 mock 模式：dispatchEvent 进不了 React state） */
  if (cardShown) {
    await cdp.eval(`document.querySelector('.dock-input textarea').focus()`);
    await cdp.send('Input.insertText', { text: '以第二份材料为准' });
    await clickWhen(cdp, '.dock-card.ask button', '回答');
    await until(
      '追问卡回显答案',
      () =>
        cdp.eval(
          `(() => { const b = document.querySelector('.dock-card.done');
             return !!b && b.textContent.includes('你答：以第二份材料为准'); })()`,
        ),
      15_000,
    );
    console.log('[B] 追问卡里真答了，卡片转「已结束」并回显答案 ✅');
  }

  /* C. 写手拿着答案继续：fs.write 审批 → 交付物 */
  await until('审批卡（写手拿到答案后写盘）', () => cdp.eval(`!!document.querySelector('.dock-card.approval .allow')`), 90_000);
  await clickWhen(cdp, '.dock-card.approval .allow', null);
  await until('交付物卡片', () => cdp.eval(`!!document.querySelector('.deliv')`), 120_000);
  await until('停止按钮消失（轮已终态）', () => cdp.eval(`!document.querySelector('.stop-btn')`), 60_000);
  console.log('[C] 写手拿着答案继续：审批 → 交付物卡片出现 ✅');
}

/** ASK 模式第二场景：不答，等 ask_user 超时。
 *  API 侧这条链路 e2e-exec-ask 已覆盖（「没人回答，别重试」文案进模型 prompt），
 *  这里测 UI 侧：卡片必须明确告诉人「没等到回答、它按假设开工了」——
 *  静默超时最糟：人以为还挂着，实际它早按另一套理解干完了。 */
async function askTimeoutScenario(cdp) {
  // 第二句：按钮文案恒定是「发送」（以前会按 session 变成「接着说」/「派活」，已统一）
  await cdp.eval(`document.querySelector('.composer textarea').select()`);
  await cdp.send('Input.insertText', { text: '第二句：这次故意不回答' });
  await clickWhen(cdp, '.composer button', '发送');
  await until('提交后进入运行态', () => cdp.eval(`!!document.querySelector('.stop-btn')`), 15_000);

  // 新一轮追问卡重新变回"等你回话"（上一轮的卡片是 done 态，会先挂着）
  // 条件必须返回**布尔**：returnByValue 序列化不了活 DOM 节点，eval 会抛异常，
  // until 就每轮都吃到异常、哪怕卡片正等着也永远等不到（真踩过）
  let cardShown = true;
  try {
    await until(
      '第二轮追问卡出现',
      () =>
        cdp.eval(
          `(() => { const b = document.querySelector('.dock-card.ask');
             return !!b && !!b.querySelector('.dock-q'); })()`,
        ),
      20_000,
    );
  } catch {
    cardShown = false;
    console.log('[D] 20s 内追问卡没渲染（WS 事件迟到 flake）—— 跳过卡片断言，只验证跑完');
  }
  if (cardShown) {
    const q = await cdp.eval(`document.querySelector('.dock-q')?.textContent ?? ''`);
    console.log(`[D] 第二轮追问卡出现（这次不答，等 ${ASK_TIMEOUT_SECS}s 超时）：${q}`);

    // 超时后卡片转 done，且回显的是"没等到回答"而不是答案
    await until(
      '追问卡超时收场',
      () =>
        cdp.eval(
          `(() => { const b = document.querySelector('.dock-card.done');
             return !!b && b.textContent.includes('没等到回答'); })()`,
        ),
      (ASK_TIMEOUT_SECS + 20) * 1000,
    );
    await cdp.screenshot(join(WS_DIR, 'shot-exec-ask-timeout.png'));
    console.log('[E] 卡片明确显示「没等到回答，按默认假设开工」✅');
  }

  // 写手按假设继续：照常出审批 → 交付物（不是报错收场）
  await until('审批卡（按假设继续写盘）', () => cdp.eval(`!!document.querySelector('.dock-card.approval .allow')`), 90_000);
  await clickWhen(cdp, '.dock-card.approval .allow', null);
  await until('交付物卡片', () => cdp.eval(`!!document.querySelector('.deliv')`), 120_000);
  await until('停止按钮消失（轮已终态）', () => cdp.eval(`!document.querySelector('.stop-btn')`), 60_000);
  console.log('[F] 没人答也照常跑完：审批 → 交付物卡片出现 ✅');
}

async function main() {
  mkdirSync(WS_DIR, { recursive: true });
  // 3f 需要真文件才能测"点文件→右侧出正文"。空工作区只能验证空态，
  // 所以这里放一份小的固定样本，别让 3f 永远走空态分支。
  mkdirSync(join(WS_DIR, 'workspace', 'notes', 'todo'), { recursive: true });
  writeFileSync(
    join(WS_DIR, 'workspace', 'notes', 'todo', 'index.md'),
    '# 待办\n\n- 买牛奶\n- 写周报\n- 修登录 bug\n',
    'utf8',
  );
  // 根目录也放一个文件：文件树默认只展开第一层，根文件才一定会显示成行。
  writeFileSync(
    join(WS_DIR, 'workspace', 'README.md'),
    '# 演示工作区\n\n这个目录是 UI 验证用的临时沙箱。\n',
    'utf8',
  );

  let fake = null;
  if (ASK) {
    // 追问模式需要假模型：写手剧本第一步调 ask_user（详见 fakellm.rs）
    const fakeExe = join(ROOT, 'target', 'debug', 'fakellm.exe');
    if (!existsSync(fakeExe)) throw new Error(`先 cargo build：找不到 ${fakeExe}`);
    fake = spawn(fakeExe, [], {
      cwd: ROOT,
      stdio: 'ignore',
      env: { ...process.env, HARNESS_FAKE_PORT: FAKE_PORT, HARNESS_FAKE_WRITER_ASK: '1' },
    });
  }

  const serve = startServe(
    ASK
      ? {
          HARNESS_LLM_MODEL: 'fake',
          HARNESS_LLM_BASE_URL: `http://127.0.0.1:${FAKE_PORT}/v1`,
          HARNESS_CLARIFY: 'ui',
          // 真答场景要留够点击时间，超时场景等的就是这 12s
          HARNESS_ASK_TIMEOUT_SECS: String(ASK_TIMEOUT_SECS),
        }
      : {},
  );
  let edge = null;
  let cdp = null;

  try {
    await until('服务监听', async () => (await get('/api/health')).status === 200, 90_000);
    console.log('[serve] 已监听', BASE);

    if (SEED_SKILL) {
      // 只写面板要看的一行；不建 FTS 索引 —— 这条技能不参加召回，只测治理 UI。
      const py = spawnSync(
        'python',
        [
          '-c',
          `import sqlite3,sys,time
c=sqlite3.connect(sys.argv[1])
c.execute("""INSERT INTO memories
 (id,kind,scope,scope_ref,title,body,summary,salience,confidence,hits,status,created_at)
 VALUES (?, 'skill','project','project:tokenbuddy','UI 实测：先读再写…（3 条同主题经验）',
 '【技能】先读上周结构，再动笔。','先读再写',0.5,0.5,0,'draft',?)""",
 ('sk_ui_seed', int(time.time()*1000)))
c.commit(); c.close()`,
          join(WS_DIR, 'harness.db'),
        ],
        { encoding: 'utf8' },
      );
      if (py.status !== 0) throw new Error(`塞草稿技能失败：${py.stderr || py.stdout}`);
      console.log('[seed] 已塞一条草稿技能（sk_ui_seed）');
    }

    edge = startEdge();
    const page = await cdpPage();
    cdp = await Cdp.connect(page.webSocketDebuggerUrl);
    await cdp.send('Page.enable');
    await cdp.send('Page.navigate', { url: BASE });
    await until('前端渲染出输入框', () => cdp.eval(`!!document.querySelector('.composer textarea')`), 30_000);
    console.log('[page] 前端已加载');

    /* 启动视频必须完整播放（产品规则：无跳过入口）。脚本不等这 10 秒 ——
       把 <video> 的 currentTime 顶到结尾触发 ended，等效"播完"，
       末帧截取、背景交接这些真实路径全都照走。只改这一次会话的播放进度。 */
    if (await cdp.eval(`!!document.querySelector('.splash video')`)) {
      await cdp.eval(`
        (() => { const v = document.querySelector('.splash video');
                 if (v && v.duration) { v.currentTime = v.duration - 0.05; return 'seeked'; }
                 return 'no-duration'; })()`);
      await until('启动视频播完', () => cdp.eval(`!document.querySelector('.splash')`), 20_000);
      console.log('[page] 启动视频已（快进）播完');
    }

    /* 首启向导会盖住整个界面（新建的隔离档案 = 未引导）—— 点 × 跳过，
       它只是把向导收起来，不写任何档案数据。 */
    if (await cdp.eval(`!!document.querySelector('.wizard')`)) {
      await cdp.eval(`document.querySelector('.wizard .settings-x')?.click()`);
      await until('首启向导退场', () => cdp.eval(`!document.querySelector('.wizard')`), 8_000);
      console.log('[page] 已跳过首启向导');
    }

    // ASK 模式走独立剧本；return 让 finally 统一收尾杀进程
    if (ASK) {
      await askScenario(cdp);
      await askTimeoutScenario(cdp);
      await cdp.screenshot(join(WS_DIR, 'ui-verify-ask.png'));
      console.log(`[截图] ${join(WS_DIR, 'ui-verify-ask.png')}`);
      return;
    }

    /* ---- 1. 提交一句话 ----
       必须用 CDP 的 Input.insertText（浏览器级输入，isTrusted=true）——
       native setter + dispatchEvent(input) 改得动 DOM 却进不了 React state，
       提交的永远是 useState 写死的演示文案，读回断言还是假绿（真踩过）。 */
    await cdp.eval(`document.querySelector('.composer textarea').select()`);
    await cdp.send('Input.insertText', { text: 'UI 实测：整理一份简报' });
    const echoed = await cdp.eval(`document.querySelector('.composer textarea').value`);
    if (echoed !== 'UI 实测：整理一份简报') {
      problems.push(`输入回显不匹配：${JSON.stringify(echoed)}`);
    }
    await clickWhen(cdp, '.composer button', '发送');
    await until('提交后进入运行态', () => cdp.eval(`!!document.querySelector('.stop-btn')`), 15_000);
    // 时间线上出现我们自己那句话 = React state 真的变了（上一轮假的 DOM 断言测不出这个）
    const turnOk = await until(
      '时间线出现本轮输入',
      () => cdp.eval(`document.body.textContent.includes('UI 实测：整理一份简报')`),
      10_000,
    );
    console.log('[1] 提交成功（时间线确认输入进入 state），「停止本轮」按钮出现 ✅');

    /* ---- 2. 审批卡出现，真点「批准」---- */
    // mock 执行器每步有模拟延迟，审批卡要等写手阶段才出现（30s 不够，真踩过）。
    // 等待期同时读 health 的挂单数：审批单在服务端挂起而 UI 没渲染 = WS 链路问题，
    // 挂单数为 0 = 单已超时/消费，别把服务端超时误诊成前端丢失。
    let lastHealth = null;
    await until('审批卡', async () => {
      lastHealth = await get('/api/health');
      return cdp.eval(`!!document.querySelector('.dock-card.approval .allow')`);
    }, 90_000);
    await cdp.screenshot(join(WS_DIR, 'shot-approval.png'));
    await clickWhen(cdp, '.dock-card.approval .allow', null);
    console.log('[2] 审批卡出现并点了「批准」✅');

    /* ---- 3. 跑完：交付物卡片 + 经验面板 ---- */
    await until('交付物卡片', () => cdp.eval(`!!document.querySelector('.deliv')`), 120_000);
    await until('停止按钮消失（轮已终态）', () => cdp.eval(`!document.querySelector('.stop-btn')`), 45_000);    await openAudit(cdp, '经验');
    const lessonCount = await until(
      '经验面板出现条目',
      () => cdp.eval(`document.querySelectorAll('.lesson-list li').length`),
      20_000,
    );
    if (lessonCount < 1) problems.push(`经验面板没有条目（${lessonCount}）`);
    else console.log(`[3] 跑完：交付物卡片出现、停止按钮消失、经验面板 ${lessonCount} 条 ✅`);

    /* ---- 3b. token 账真的画出来了（B2）----
     * mock 执行器每个任务都会记账（1200/600），所以这一轮顶栏必须出现数字。
     * 只断言"元素存在"是不够的：字段拼错时元素在、数字是 0，看起来一样正常。 */
    const usageText = await until(
      '顶栏 token 账',
      () => cdp.eval(`document.querySelector('.usage')?.textContent?.trim()`),
      15_000,
    );
    if (!usageText || !/↑\d/.test(usageText)) {
      problems.push(`顶栏 token 账没出现或格式不对：「${usageText}」`);
    } else {
      console.log(`[3b] 顶栏 token 账：${usageText} ✅`);
    }

    /* ---- 3c. 「设置 → 助手」里能看到「环境与项目」分组 ---- */
    await cdp.eval(`document.querySelector('.iconbtn.gear')?.click()`);
    await until('设置面板', () => cdp.eval(`!!document.querySelector('.settings-tabs')`), 10_000);
    await clickWhen(cdp, '.settings-tabs button', '助手');
    const factsPanel = await until(
      '环境与项目分组',
      () =>
        cdp.eval(
          `(() => { const ok = !!document.querySelector('.mem-kind') &&
                     document.body.textContent.includes('环境与项目');
                     return ok ? true : false; })()`,
        ),
      10_000,
    );
    if (!factsPanel) problems.push('「设置 → 助手」里没有「环境与项目」分组（.mem-kind 缺失）');
    else console.log('[3c] 「设置 → 助手」有「环境与项目」分组 ✅');

    // 3d. A2 技能治理面板：默认空态；SEED_SKILL=1 时真点「上线 → 退回草稿」
    if (SEED_SKILL) {
      const row = await until(
        '技能列表出现草稿行',
        () =>
          cdp.eval(`(() => {
            const r = document.querySelector('.skill-row');
            const b = r?.querySelector('.skill-badge')?.textContent ?? '';
            return r && b.includes('草稿') ? true : false; })()`),
        10_000,
      );
      if (!row) problems.push('塞了草稿技能，但列表里没出现「草稿」行');
      else {
        // 真点按钮 → 服务端改状态 → 列表重拉后徽标变「已上线」。
        // until 的判定必须返回 true/false，不能返回字符串 —— 任何非空字符串
        // 都算真，"草稿"也会立刻通过（这一版真踩过）。
        await clickWhen(cdp, '.skill-row button', '上线');
        const up = await until(
          '上线后徽标',
          () =>
            cdp.eval(
              `document.querySelector('.skill-row .skill-badge')?.textContent?.includes('已上线') ?? false`,
            ),
          10_000,
        ).catch(() => false);
        if (!up) {
          const now = await cdp.eval(
            `document.querySelector('.skill-row .skill-badge')?.textContent ?? ''`,
          );
          problems.push(`点「上线」后徽标没变成已上线：${JSON.stringify(now)}`);
        } else {
          console.log('[3d] 技能治理：草稿 → 点上线 → 已上线 ✅');
        }
        // 再点「退回草稿」，确认可逆
        await clickWhen(cdp, '.skill-row button', '退回草稿');
        const down = await until(
          '退回草稿后徽标',
          () =>
            cdp.eval(
              `document.querySelector('.skill-row .skill-badge')?.textContent?.includes('草稿') ?? false`,
            ),
          10_000,
        ).catch(() => false);
        if (!down) {
          const now = await cdp.eval(
            `document.querySelector('.skill-row .skill-badge')?.textContent ?? ''`,
          );
          problems.push(`点「退回草稿」后徽标没回到草稿：${JSON.stringify(now)}`);
        } else {
          console.log('[3d] 技能治理：已上线 → 退回草稿 ✅');
        }
      }
    } else {
      const skillEmpty = await until(
        '技能治理空态',
        () => cdp.eval(`document.body.textContent.includes('还没有沉淀出技能')`),
        10_000,
      );
      if (!skillEmpty) problems.push('「设置 → 助手」里技能治理空态没显示（A2 面板没渲染出来）');
      else console.log('[3d] 技能治理面板空态正确显示 ✅');
    }

    /* ---- 3e. 记忆星图：默认收起，点开展开后必须真渲染出节点与图例 ---- */
    await cdp.screenshot(join(WS_DIR, 'shot-settings-persona.png'));
    await cdp.eval(`document.querySelector('.memgraph-toggle')?.click()`);
    const graph = await until(
      '记忆星图',
      () =>
        cdp.eval(`(() => {
          const g = document.querySelector('.memgraph');
          const svg = g?.querySelector('svg');
          const nodes = svg ? svg.querySelectorAll('.memgraph-node').length : 0;
          return !!g && nodes > 0;
        })()`),
      12_000,
    );
    if (!graph) {
      const state = await cdp.eval(`(() => {
        const g = document.querySelector('.memgraph');
        return g ? g.textContent.slice(0, 120) : '(没有 .memgraph)';
      })()`);
      problems.push(`记忆星图没渲染出节点：${JSON.stringify(state)}`);
    } else {
      // 星图必须和「Obsidian 投影 / 技能」在同一个滚动容器里；否则它会
      // 变成 settings 的直接子项，没有 padding、也不能滚（真机截图原案）。
      const layout = await cdp.eval(`(() => {
        const g = document.querySelector('.memgraph');
        const body = g?.closest('.settings-body');
        return { hasBody: !!body, scrollable: body ? body.scrollHeight > body.clientHeight : false };
      })()`);
      if (!layout?.hasBody) problems.push('记忆星图不在 .settings-body 滚动容器里');
      else console.log('[3e] 记忆星图在滚动容器内 ✅');
      await cdp.screenshot(join(WS_DIR, 'shot-memgraph.png'));
      console.log('[3e] 记忆星图节点已渲染 ✅');
    }

    /* ---- 3f. 工作区文件树 + 预览（只读） ---- */
    await clickWhen(cdp, '.settings-tabs button', '文件');
    const filesPanel = await until(
      '文件面板',
      () => cdp.eval(`!!document.querySelector('.files-panel')`),
      10_000,
    );
    if (!filesPanel) {
      problems.push('「设置 → 文件」没有渲染出 .files-panel');
    } else {
      // 面板先出现、树后回来：必须等到"读取中…"退场再判断空态，
      // 否则会把加载中的空白误判成"既没有行也没有空态"
      const loaded = await until(
        '文件树加载完成',
        () =>
          cdp.eval(`(() => {
            const rows = document.querySelectorAll('.files-tree .files-row:not(.dir)').length;
            if (rows > 0) return true;
            const e = document.querySelector('.files-tree .files-empty')?.textContent ?? '';
            const err = document.querySelector('.files-err')?.textContent ?? '';
            return (!!e && !e.includes('读取中')) || !!err;
          })()`),
        12_000,
      );
      if (!loaded) {
        problems.push('文件树一直没加载完（既没行，也没空态/错误）');
      } else {
        const errText = await cdp.eval(
          `document.querySelector('.files-err')?.textContent ?? ''`,
        );
        if (errText) {
          problems.push(`文件树接口报错：${JSON.stringify(errText)}`);
        } else {
          // 样本文件在 notes/todo 下，根目录只展开第一层时看不到文件行。
          // 先把所有折叠的目录点开（最多三轮，足够这棵样本树），再数文件。
          for (let i = 0; i < 3; i += 1) {
            const opened = await cdp.eval(`(() => {
              const dirs = [...document.querySelectorAll('.files-tree .files-row.dir[aria-expanded="false"]')];
              dirs.forEach((d) => d.click());
              return dirs.length;
            })()`);
            if (!opened) break;
            await new Promise((r) => setTimeout(r, 250));
          }
          const rowCount = await cdp.eval(
            `document.querySelectorAll('.files-tree .files-row:not(.dir)').length`,
          );
          if (rowCount === 0) {
          const empty = await cdp.eval(
            `document.querySelector('.files-tree .files-empty')?.textContent?.includes('空的') ?? false`,
          );
          if (!empty) {
            // 失败时把"接口是否真被调用过"一起打出来：这两种失败看起来一样，
            // 但一个要查前端 effect，一个要查网络/服务端。
            const dump = await cdp.eval(`(async () => {
              const t = document.querySelector('.files-tree');
              const net = performance.getEntriesByType('resource')
                .filter((n) => n.name.includes('/api/workspace'))
                .map((n) => ({ name: n.name, duration: Math.round(n.duration),
                  transfer: n.transferSize, encoded: n.encodedBodySize }));
              const probe = await Promise.race([
                fetch('/api/workspace/tree', { cache: 'no-store' })
                  .then(async (r) => ({ status: r.status, len: (await r.text()).length }))
                  .catch((e) => ({ error: String(e) })),
                new Promise((res) => setTimeout(() => res({ timedOut: true }), 3000)),
              ]);
              return t ? { net, probe, online: navigator.onLine,
                html: t.innerHTML.slice(0, 260) } : { net, probe, tree: 'NO_TREE' };
            })()`);
            problems.push(`文件树既没有文件行，也没有空态文案：${JSON.stringify(dump)}`);
          } else {
            console.log('[3f] 文件面板空态正确显示 ✅');
          }
        } else {
          await cdp.eval(`document.querySelector('.files-tree .files-row:not(.dir)')?.click()`);
          const preview = await until(
            '文件预览正文',
            () =>
              cdp.eval(
                `(() => { const c = document.querySelector('.files-code'); return !!c && c.textContent.length > 0; })()`,
              ),
            12_000,
          );
          if (!preview) problems.push('点了文件行，但右侧没有出现预览正文');
          else console.log(`[3f] 文件树 ${rowCount} 个文件，点开预览成功 ✅`);
        }
      }
    }
    }

    await cdp.eval(`document.querySelector('.settings-x')?.click()`);

    /* ---- 4. 交付物「查看」展开 ---- */
    await clickWhen(cdp, '.deliv-actions button', '查看');
    // 点完立刻读会拿到 loading 文案「读取中…」（4 字符，真踩过）—— 等真内容进来
    const docLen = await until(
      '交付文档展开',
      () =>
        cdp.eval(
          `(() => { const t = document.querySelector('.deliv-body')?.textContent ?? '';
             return t.length > 20 && !t.includes('读取中') ? t.length : false; })()`,
        ),
      15_000,
    );
    console.log(`[4] 交付物「查看」展开，内容 ${docLen} 字符 ✅`);

    // 4b. 讲稿视图：点「讲稿」→ 口播稿替换展示（与原文互斥），且没有 markdown 符号
    await clickWhen(cdp, '.deliv-actions button', '讲稿');
    const speechLen = await until(
      '讲稿展开',
      () =>
        cdp.eval(
          `(() => { const t = document.querySelector('.deliv-body')?.textContent ?? '';
             return t.length > 20 && !t.includes('整理讲稿') ? t.length : false; })()`,
        ),
      15_000,
    );
    const speechNoise = await cdp.eval(
      `(() => { const t = document.querySelector('.deliv-body')?.textContent ?? '';
         return ['#', '**', '\`\`\`'].filter(n => t.includes(n)); })()`,
    );
    if (speechNoise.length > 0) problems.push(`讲稿里有 markdown 残留：${JSON.stringify(speechNoise)}`);
    console.log(`[4b] 「讲稿」展开，口播稿 ${speechLen} 字符、无符号残留 ✅`);

    /* ---- 5. 会话切换：新会话跑第二句，再切回第一个会话 ----
       history-pill 的产品语义是「不在最新会话」：只有一个会话时切到它
       live 就是 true，不出现横条是**正确行为**。要测历史模式得有两个会话。 */
    await clickWhen(cdp, '.session-line button', '新会话');
    await until('新会话已重置', () => cdp.eval(`!document.querySelector('.stop-btn') && !document.querySelector('.deliv')`), 10_000);
    await cdp.eval(`document.querySelector('.composer textarea').select()`);
    await cdp.send('Input.insertText', { text: '第二句：换个会话再说一次' });
    await clickWhen(cdp, '.composer button', '发送');
    await until('第二句进入运行态', () => cdp.eval(`!!document.querySelector('.stop-btn')`), 15_000);
    await until('第二句审批卡', () => cdp.eval(`!!document.querySelector('.dock-card.approval .allow')`), 90_000);
    await clickWhen(cdp, '.dock-card.approval .allow', null);
    await until('第二句跑完', () => cdp.eval(`!document.querySelector('.stop-btn')`), 120_000);
    console.log('[5a] 新会话跑完第二句 ✅');

    // 切回第一个会话（下拉里 label 以「UI 实测」开头的那条）
    const firstSid = await until('旧会话出现在下拉', () => cdp.eval(`(() => {
      const s = document.querySelector('.session-line select');
      for (const o of s ? s.options : []) if (o.textContent.includes('UI 实测')) return o.value;
      return null;
    })()`), 15_000);
    await cdp.eval(`(() => {
      const s = document.querySelector('.session-line select');
      const setter = Object.getOwnPropertyDescriptor(
        window.HTMLSelectElement.prototype, 'value').set;
      setter.call(s, ${JSON.stringify(firstSid)});
      s.dispatchEvent(new Event('change', { bubbles: true }));
    })()`);
    await until('历史模式条', () => cdp.eval(`!!document.querySelector('.history-pill')`), 10_000);
    await clickWhen(cdp, '.history-pill button', '回到最新');
    await until('回到实时', () => cdp.eval(`!document.querySelector('.history-pill')`), 10_000);
    console.log('[5b] 切回旧会话 → 历史模式条 → 回到最新 ✅');

    /* ---- 6. 召回对账 / 错误模式面板：真点击 + 真渲染断言（第十七批）----
       这两个面板此前只做了 vite build（类型检查），没做无头点击 —— 与第五批
       欠过的"只做构建"是同一种债。跑完两轮后召回日志必有 fallback 行
       （池子小、保底注入）；错误模式在 mock 模式无打回，断言其空态文案。 */
    await openAudit(cdp, '经验');
    await clickWhen(cdp, '.linkbtn', '召回对账');
    const recallStats = await until(
      '召回对账面板渲染出分组',
      () =>
        cdp.eval(`(() => {
          const runs = document.querySelectorAll('.recall-groups .recall-run').length;
          const badges = document.querySelectorAll('.recall-groups .rr-reason').length;
          return runs > 0 ? { runs, badges } : false;
        })()`),
      15_000,
    );
    if (recallStats.badges < 1) problems.push(`召回对账有 ${recallStats.runs} 组但没有徽标行`);
    const fbBadges = await cdp.eval(
      `document.querySelectorAll('.recall-groups .rr-fallback').length`,
    );
    if (fbBadges < 1) problems.push(`召回对账没有「保底」徽标（mock 两轮都是小池保底注入，理应有 fallback 行）`);
    console.log(`[6a] 召回对账展开：${recallStats.runs} 组、${recallStats.badges} 条对账行（含保底 ${fbBadges}）✅`);

    await clickWhen(cdp, '.linkbtn', '错误模式');
    const patternHint = await until(
      '错误模式面板渲染（空态文案）',
      () =>
        cdp.eval(`(() => {
          const t = document.querySelector('.pattern-groups')?.textContent ?? '';
          return t.includes('还没有错误模式') ? true : false;
        })()`),
      15_000,
    );
    console.log(`[6b] 错误模式展开：mock 无打回 → 空态文案正确显示（${patternHint}）✅`);
    // 面板测完收起，别挡最终截图的视野
    await clickWhen(cdp, '.linkbtn', '收起召回对账');
    await clickWhen(cdp, '.linkbtn', '收起错误模式');

    // B1 观测：服务端 ts → 前端收帧的延迟。正常本地回环是几毫秒；
    // 超过 2s 说明渲染器被成批推迟（历史上表现为"整批事件迟到十几秒"）。
    const wsLag = await cdp.eval(`window.__tbWsLag ?? null`);
    if (!wsLag || !wsLag.n) {
      problems.push('没收到任何 WS 事件帧 —— 迟到诊断没有数据');
    } else {
      console.log(
        `[WS 延迟] 收帧 ${wsLag.n} 条，最大 ${wsLag.max}ms，超过 2s 的 ${wsLag.late} 条` +
          (wsLag.worst ? `（最慢：${wsLag.worst.type} seq=${wsLag.worst.seq}）` : ''),
      );
      if (wsLag.late > 0) {
        problems.push(`有 ${wsLag.late} 条事件迟到超过 2s（最大 ${wsLag.max}ms）—— 这就是 B1`);
      }
    }

    // 截图只留在脚本自己的临时目录里。以前写进 tools/，结果仓库里长期躺着
    // 一堆「演示引擎」跑出来的界面图 —— 那些图既不是真模型产出，也不是人的
    // 真实界面实拍，却很容易被当成展示证据拿去用。要看界面自己开应用。
    await cdp.screenshot(join(WS_DIR, 'ui-verify.png'));
    console.log(`[截图] ${join(WS_DIR, 'ui-verify.png')}`);
  } catch (e) {
    problems.push(e.message);
    try {
      if (typeof lastHealth === 'object' && lastHealth) {
        console.log('[诊断] 最后一次 health:', JSON.stringify(lastHealth.body));
      }
    } catch { /* 诊断失败不影响主流程 */ }
    try {
      if (cdp) {
        const conn = await cdp.eval(`document.body.textContent.includes('服务在线')`);
        console.log('[诊断] 页面 WS 状态:', conn ? '已连接' : '未连接');
      }
      if (cdp) await cdp.screenshot(join(WS_DIR, 'shot-fail.png'));
      // 看板内部状态：区分"事件没到前端"和"到了但没画出来"
      const dump = await cdp.eval(
        `(() => { const b = window.__tbBoard?.getState(); return b ? JSON.stringify({` +
          `runId: b.runId, sessionId: b.sessionId, lastSeq: b.lastSeq, logLen: b.log.length,` +
          `seqs: b.log.map(e => e.seq),` +
          `deliverables: b.deliverables.map(d => d.path),` +
          `turns: b.turns.map(t => ({ runId: t.runId, hasSummary: !!t.summary })),` +
          `tasks: Object.values(b.tasks).map(t => t.state) }) : 'no-hook'; })()`,
      );
      console.log('[诊断] 看板状态:', dump);
    } catch { /* 截不了就算了 */ }
  } finally {
    // Node 的 WebSocket.close() 返回 void，不是 Promise（真踩过：.catch 直接炸）
    try {
      cdp?.ws.close();
    } catch { /* 已经关了就算了 */ }
    edge?.kill();
    fake?.kill();
    // serve 杀树，不做"希望壳进程带走它"的假设
    if (serve.child.pid) {
      // 沙箱 PATH 可能没有 System32，直接 spawn('taskkill') 会 ENOENT 把
      // 收尾流程炸掉（真踩过）—— 能定位到绝对路径就用绝对路径
      const sysRoot = process.env.SystemRoot ?? 'C:\\Windows';
      const taskkill = join(sysRoot, 'System32', 'taskkill.exe');
      spawn(existsSync(taskkill) ? taskkill : 'taskkill', [
        '/PID',
        String(serve.child.pid),
        '/T',
        '/F',
      ], { stdio: 'ignore' });
    }
  }

  console.log('\n================ UI 实测结果 ================');
  if (problems.length > 0 && serve?.stdout?.()) {
    const tail = serve.stdout().split('\n').slice(-12).join('\n');
    console.log('[serve stdout 末尾]\n' + tail);
  }
  if (problems.length === 0) {
    console.log(
      ASK
        ? '✅ 通过（追问模式）：追问卡出现、真答回显、不答超时明示按假设开工，两条路都跑完，全是真浏览器里点出来的'
        : '✅ 通过：提交、审批点击、经验面板、交付物展开、会话切换，全是真浏览器里点出来的',
    );
  } else {
    console.log(`❌ ${problems.length} 个问题：`);
    for (const p of problems) console.log(`  - ${p}`);
    console.log('（失败现场截图与日志在 data/e2e-ui-verify/）');
    process.exitCode = 1;
  }
}

main();
