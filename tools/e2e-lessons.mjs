/**
 * 端到端：**L1 记忆层有没有真的被复用**。
 *
 *     node tools/e2e-lessons.mjs
 *
 * `memory.saved` 从第一版就发，但此前只是一条没人读的统计字符串。
 * 这条脚本要证明五件事，每一件都不能靠"表里有一行"来回答：
 *
 *  1. 一轮跑完，沉淀的是**打回原因 / 被采纳的交付要点**，不是"几个任务、打回几次"；
 *  2. 下一轮拆解时，那条经验真的进了**模型收到的用户消息**（查 prompt 原文）；
 *  3. 经验是**跨会话**的 —— 换一个全新会话提交，同样带得过来；
 *  4. 同一句话再说一遍，经验**判重**：不再发 memory.saved、表里不出现重复行，
 *     只把旧条刷新（重新排回最新）；
 *  5. 注入按**相关性**排序：与本轮输入重合最高的经验排第一，
 *     而不是死板的"最近优先"；
 *  6. 验收顺手给出的**采用信号**真的落库：adopted 三态（1 / 0 / NULL）都在，
 *     且没被注入的行不许有采纳判断。
 *
 * 差分自证：第一轮的拆解 prompt 里必须**没有**经验段。否则"第二轮看到了"
 * 可能只是 prompt 模板里本来就有的固定文字。
 *
 * 用 `HARNESS_DB` 指到脚本自己的库：几条 e2e 串着跑时共用 data/harness.db
 * 会让别处写进去的经验混进来，第一轮就带上历史，差分断言会随机失败。
 *
 * 前置：cargo build
 * 环境：KEEP=1 保留现场；VERBOSE=1 打印子进程输出
 */

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync} from 'node:fs';
import { workspaceDir, safeRm } from './e2e-lib.mjs';
import { join } from 'node:path';

const BASE = 'http://127.0.0.1:7806';
const FAKE_PORT = '7996';
const WS_DIR = workspaceDir('e2e-lessons');
const DUMP = join(WS_DIR, 'prompts.jsonl');
const DB = join(WS_DIR, 'harness.db');

const TURN1 = '第一轮：整理一份 AI Agent 赛道简报';
const TURN2 = '第二轮：换个角度再补一段风险提示';
const TURN3 = '另一个会话：完全不相干的一份清单';

const problems = [];
const children = [];
const logs = {};
let done = false;

function boot(cmd, args, env, tag) {
  const p = spawn(cmd, args, {
    env: { ...process.env, ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
    shell: false,
  });
  logs[tag] = [];
  const keep = (b) => {
    const lines = String(b).split('\n').filter(Boolean);
    logs[tag].push(...lines);
    if (logs[tag].length > 30) logs[tag].splice(0, logs[tag].length - 30);
  };
  p.stdout.on('data', (b) => {
    keep(b);
    if (process.env.VERBOSE) process.stdout.write(`[${tag}] ${b}`);
  });
  p.stderr.on('data', (b) => {
    keep(b);
    process.stdout.write(`[${tag}] ${b}`);
  });
  p.on('exit', (code) => {
    if (!done && code !== 0) problems.push(`${tag} 提前退出（code ${code}）`);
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
  } catch {
    // 服务还没监听时 fetch 会直接抛；轮询Utils 应该把它当成"还没就绪"而不是终止
    return { status: 0, body: {} };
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

async function until(label, probe, ms = 25_000) {
  const t0 = Date.now();
  let last;
  while (Date.now() - t0 < ms) {
    last = await probe();
    if (last) return last;
    await new Promise((r) => setTimeout(r, 150));
  }
  const tail = (logs.serve ?? []).slice(-6).join(' | ');
  throw new Error(`等不到「${label}」（${ms}ms）。服务端：${tail}`);
}

/** 会话里第 n 轮写完 summary 才算这一轮真收尾了 */
async function waitTurn(sid, n) {
  return until(`会话 ${sid.slice(0, 12)} 的第 ${n} 轮`, async () => {
    const d = await get(`/api/sessions/${encodeURIComponent(sid)}`);
    const turns = d.body.turns ?? [];
    return turns.length >= n && turns[n - 1]?.summary ? turns[n - 1] : null;
  });
}

function readDump() {
  if (!existsSync(DUMP)) return [];
  return readFileSync(DUMP, 'utf8')
    .split('\n')
    .filter(Boolean)
    .map((l) => {
      try {
        return JSON.parse(l);
      } catch {
        return {};
      }
    });
}

async function main() {
  const EXE = process.platform === 'win32' ? '.exe' : '';
  safeRm(WS_DIR);
  mkdirSync(WS_DIR, { recursive: true });

  boot(
    join('target', 'debug', 'fakellm' + EXE),
    [],
    { HARNESS_FAKE_PORT: FAKE_PORT, HARNESS_FAKE_DUMP: DUMP, HARNESS_FAKE_APPLIED: '1' },
    'fakellm',
  );
  boot(
    join('target', 'debug', 'tokenbuddy' + EXE),
    ['--serve'],
    {
      HARNESS_LLM_MODEL: 'fake',
      HARNESS_LLM_BASE_URL: `http://127.0.0.1:${FAKE_PORT}/v1`,
      HARNESS_WORKSPACE: WS_DIR,
      HARNESS_DB: DB,
      HARNESS_APPROVAL: 'auto',
      HARNESS_CLARIFY: 'off',
      HARNESS_ADDR: '127.0.0.1:7806',
      // 让替身在验收时顺带回答"注入的经验有没有用上"：第一条 true、其余 false、
      // 没被问到的保持 NULL —— 三种取值都要有真实写入路径才敢断言。
      HARNESS_FAKE_APPLIED: '1',
      RUST_LOG: 'info',
    },
    'serve',
  );

  try {
    const health = await until('服务起来', async () => {
      const h = await get('/api/health');
      return h.status === 200 ? h.body : null;
    });
    console.log(`[health] engine=${health.engine}`);

    /* ---- 第一轮 ---- */
    const r1 = await post('/api/run', { input: TURN1 });
    if (r1.status !== 202 || !r1.body.sessionId) throw new Error(`第一轮提交失败：${r1.status}`);
    const sid = r1.body.sessionId;
    const t1 = await waitTurn(sid, 1);
    console.log(`[第一轮] summary=${String(t1.summary).slice(0, 40)}…`);

    const l1 = await get('/api/latest');
    const mem = (l1.body.events ?? []).find((e) => e.type === 'memory.saved');
    if (!mem) problems.push('第一轮没有 memory.saved 事件');
    const lesson = mem?.payload?.summary ?? '';
    console.log(`[经验] ${lesson.slice(0, 90)}…`);
    if (lesson.includes('通过线') || lesson.includes('个任务，打回')) {
      problems.push(`沉淀的还是统计数字，不是可复用的经验：${lesson}`);
    }
    if (!lesson.includes('最后被采纳的是') && !lesson.includes('没有留下需要特别避开的坑')) {
      problems.push(`经验里既没有打回原因也没有被采纳的交付要点：${lesson}`);
    }

    /* ---- 第二轮：同一会话 ---- */
    const r2 = await post(`/api/sessions/${encodeURIComponent(sid)}/messages`, { input: TURN2 });
    if (r2.status !== 202) problems.push(`第二轮提交返回 ${r2.status}`);
    await waitTurn(sid, 2);

    /* ---- 第三轮：全新会话，验证经验是跨会话的 ---- */
    const r3 = await post('/api/run', { input: TURN3 });
    if (r3.status !== 202 || !r3.body.sessionId) throw new Error(`第三轮提交失败：${r3.status}`);
    const sid3 = r3.body.sessionId;
    if (sid3 === sid) problems.push('第三轮没开出新会话，跨会话无从验证');
    await waitTurn(sid3, 1);

    /* ---- 第四轮：把第一轮原话再说一遍 → 那条经验应被判重 ----
     * 判重命中的证据链是两段：
     *  a) 这一轮**不再发 memory.saved** —— 回放里"脑子亮了几次"必须等于
     *     "真正新增了几条经验"，重复沉淀再发事件就是假信号；
     *  b) /api/lessons 里这条经验只有一份，且因为被"刷新"过，仍应排在最新。
     */
    const r4 = await post('/api/run', { input: TURN1 });
    if (r4.status !== 202 || !r4.body.sessionId) throw new Error(`第四轮提交失败：${r4.status}`);
    const sid4 = r4.body.sessionId;
    await waitTurn(sid4, 1);
    const l4 = await get('/api/latest');
    // 断言按 kind 收窄到 experience（第十三批）：L2 技能沉淀（kind=skill）
    // 也是合法的 memory.saved —— 同话判重管的是"经验不再复制"，
    // 技能攒够门槛沉淀是另一条真实的链路，不能混为一谈。
    const mem4 = (l4.body.events ?? []).filter(
      (e) => e.type === 'memory.saved' && (e.payload?.kind ?? 'experience') === 'experience',
    );
    if (mem4.length > 0) {
      problems.push(
        `第四轮（与第一轮同话）又发了 ${mem4.length} 条 experience —— 经验没判重，回放会数出假的新记忆`,
      );
    } else {
      console.log('[去重] 第四轮没有再发 experience（同话不再沉淀）✅');
    }
    const ls = await get('/api/lessons');
    const rows0 = ls.body.lessons ?? [];
    const texts = rows0.map((r) => r.body);
    console.log(`[经验表] /api/lessons 共 ${texts.length} 条`);
    if (ls.status !== 200 || texts.length < 3) {
      problems.push(`/api/lessons 应至少回 3 条经验，实际 status=${ls.status}、${texts.length} 条`);
    }
    const norm = (t) => String(t).replace(/\s+/g, '');
    const uniq = new Set(texts.map(norm));
    if (uniq.size !== texts.length) {
      problems.push(`经验表里有重复项：${texts.length} 条只有 ${uniq.size} 种内容`);
    }
    if (texts.length > 0 && !norm(texts[texts.length - 1]).includes(norm(lesson).slice(0, 12))) {
      problems.push('第四轮刷新的那条经验没有排回最新 —— created_at 没被更新');
    }
    /* ---- 置信度：被注入过的经验必须留下命中痕迹 ----
     * 每轮编排器都会给 injected=true 的经验 mark_lessons_hit：
     * salience 朝 1 走一步、hits +1。全 0.5 / 0 = 机制根本没跑。 */
    const touched = rows0.filter((r) => r.hits >= 1);
    if (touched.length === 0) {
      problems.push('没有任何经验的 hits >= 1 —— mark_lessons_hit 没生效（置信度机制空转）');
    } else {
      const bad = touched.find((r) => !(r.salience > 0.5 && r.salience < 1.0));
      if (bad) problems.push(`命中过的经验 salience 异常：${JSON.stringify(bad).slice(0, 120)}`);
      console.log(
        `[置信度] ${touched.length}/${rows0.length} 条被注入过：salience=${touched
          .map((r) => r.salience.toFixed(3))
          .join('/')}、hits=${touched.map((r) => r.hits).join('/')} ✅`,
      );
    }

    /* ---- 去假模型收到的原文里查 ---- */
    const plans = readDump().filter((x) => x.kind === 'plan');
    console.log(`[prompt] 共 ${readDump().length} 条请求，其中拆解 ${plans.length} 次`);
    if (plans.length < 4) {
      problems.push(`拆解只被调了 ${plans.length} 次，四轮应有 4 次`);
    } else {
      const [p1, p2, p3, p4] = plans;
      // dump 只记**最后一条 user 消息**；能在这里找到，就证明经验在用户消息里，
      // 而不是被塞进 system prompt（那样会让 prompt 缓存失效，也绕过了本用例）。
      if (p1.user.includes('以前踩过的坑')) {
        problems.push('第一轮的 prompt 里就有经验段 —— 第二轮的"带过来了"无从证明');
      }
      if (!p2.user.includes('以前踩过的坑')) {
        problems.push('第二轮（同会话）的拆解 prompt 里没有经验段');
      }
      if (!p3.user.includes('以前踩过的坑')) {
        problems.push('第三轮（新会话）的拆解 prompt 里没有经验段 —— 经验不是跨会话的');
      }
      const probe = lesson.replace(/\s+/g, '').slice(0, 14);
      const flat = p2.user.replace(/\s+/g, '');
      if (probe && !flat.includes(probe)) {
        problems.push(`第二轮 prompt 里找不到上一轮那条经验的内容（找不到「${probe}」）`);
      }
      if (!p2.user.includes(TURN2)) problems.push('第二轮 prompt 里没有本轮用户说的话');
      // 经验段必须排在会话历史之前：它在拼装时位于最前面，
      // 顺序反了说明两者被混成一段，模型分不清"上个月的坑"和"刚才聊的"。
      const iLesson = p2.user.indexOf('以前踩过的坑');
      const iHistory = p2.user.indexOf('这个会话之前已经聊过');
      if (iHistory >= 0 && iLesson > iHistory) {
        problems.push('经验段排在会话历史之后，两段上下文的顺序乱了');
      }
      console.log(`[顺序] 经验段 @${iLesson}，会话历史 @${iHistory}`);

      // 第四轮（与第一轮同话）：刚被"刷新"的那条经验按相关性应排第一 ——
      // 本轮输入就是第一轮的原话，bigram 重合最高。排序失效的话第一条会是别的。
      if (!p4.user.includes('以前踩过的坑')) {
        problems.push('第四轮的 prompt 里没有经验段');
      } else {
        const after = p4.user.slice(p4.user.indexOf('以前踩过的坑'));
        const first = (after.match(/\n1\. (.+)/) ?? [])[1] ?? '';
        if (!first.includes('第一轮：整理一份 AI Agent 赛道')) {
          problems.push(
            `第四轮的相关排序没把刚被刷新的经验排第一，第一条是：${first.slice(0, 50)}`,
          );
        } else {
          console.log('[排序] 第四轮注入的第 1 条经验正是刚被刷新的那条 ✅');
        }
      }
    }

    /* ---- 召回日志：每轮的对账单必须真的落了账 ----
     * memory_recalls 是调排序权重时的对账依据：某轮池子里每条经验
     * 得了多少分、有没有真被注入。缺账 = 调权重永远是盲调。 */
    const rec = await get('/api/lessons/recalls');
    if (rec.status !== 200) {
      problems.push(`/api/lessons/recalls HTTP ${rec.status}`);
    } else {
      const rows = rec.body.recalls ?? [];
      const inj = rows.filter((x) => x.injected);
      if (rows.length === 0) problems.push('召回日志一行都没有 —— memory_recalls 没落账');
      const mine4 = rows.filter((x) => x.runId === l4.body.runId);
      if (mine4.length === 0) problems.push('第四轮的召回日志缺失');
      if (inj.length < 3) {
        problems.push(`injected 行太少（${inj.length}）—— 第 2/3/4 轮至少都注入过经验`);
      }
      const bad = rows.find((x) => !['ranked', 'fallback'].includes(x.reason));
      if (bad) problems.push(`reason 字段异常：${JSON.stringify(bad).slice(0, 120)}`);
      // 第四轮注入的行里必须有刚被刷新的那条（prompt 侧已断言过，这里对账日志侧）
      const probe = norm(lesson).slice(0, 12);
      if (!mine4.some((x) => x.injected && norm(x.body).includes(probe))) {
        problems.push('第四轮召回日志的 injected 行里找不到被刷新的那条经验');
      }
      console.log(`[召回日志] ${rows.length} 行 / 注入 ${inj.length} 行 ✅`);

      /* ---- 采纳信号：三态都得在真实数据里出现 ----
       * 验收顺手回答"这条经验有没有痕迹"，写回 memory_recalls.adopted：
       *   1 = 有痕迹，0 = 明确没用上，null = 没观测到（**不能**当成 0）。
       * 替身按"第一条用上了、其余没用上"回答，所以三种值都应出现；
       * 没被注入的行根本不该被问到 —— 它们的 adopted 必须仍是 null。 */
      const adopted = rec.body.adopted ?? 0;
      const notAdopted = rec.body.notAdopted ?? 0;
      const unobserved = rec.body.unobserved ?? 0;
      if (adopted < 1) problems.push('没有任何 recall 行 adopted=1 —— 采纳信号没写进去');
      if (notAdopted < 1) {
        problems.push('没有任何 recall 行 adopted=0 —— false 分支没被覆盖（三态会退化成两态）');
      }
      if (unobserved < 1) problems.push('unobserved=0 —— 没观测到的行被误写成 0/1 了');
      const nonInjAdopted = rows.filter((x) => !x.injected && x.adopted !== null);
      if (nonInjAdopted.length > 0) {
        problems.push(
          `没注入的行不该有采纳判断，却有 ${nonInjAdopted.length} 行被写了 adopted=${JSON.stringify(
            nonInjAdopted[0].adopted,
          )}`,
        );
      }
      console.log(
        `[采纳信号] 用上 ${adopted} / 没用上 ${notAdopted} / 未观测 ${unobserved} ✅`,
      );
    }
  } catch (e) {
    problems.push(String(e?.message ?? e));
  } finally {
    done = true;
    killAll();
    if (!process.env.KEEP) safeRm(WS_DIR);
  }

  if (problems.length) {
    console.log('\n❌ 问题：');
    for (const p of problems) console.log(`  - ${p}`);
    process.exit(1);
  }
  console.log('\n✅ 通过：经验有内容、真进了下几轮的 user prompt、跨会话、同话判重、相关优先');
  process.exit(0);
}

main();
