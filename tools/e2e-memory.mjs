/**
 * 端到端：**长期事实（env/project）有没有真的写进去、真的带进下一轮 prompt**。
 *
 *     node tools/e2e-memory.mjs
 *
 * 这条脚本要证明四件事，每一件都不能靠"库里有一行"回答：
 *
 *  1. 模型在 plan 里给的 `remember[]` 真的落库（不是只在内存里活着）；
 *  2. 一次性语境（"这轮先别用浏览器"）**不进**长期层 —— 模型犯错，系统要兜住；
 *  3. 事实真的进了**新会话的 system prompt 原文**（查假模型收到的报文）；
 *  4. 版本流水与回滚：改一条 → 留旧值 → 回滚复原（git 管不到库里的行，流水是唯一退路）；
 *  5. 中文全文检索：`?q=` 两字词能搜到（trigram 分词会在这里失效，bigram 才行）；
 *  6. 整理轮：两条相似事实 → 模型裁决合并成一条，且 update/archive 流水都在；
 *  7. Obsidian 投影：`MEMORY.md` 真的写进了隔离的 vault，且标着"只读镜像"。
 *
 * 差分自证：第一条事实写入之前，`/api/memories` 必须是空的 —— 否则
 * "新会话里看到了"可能只是别处写进去的历史数据。
 *
 * 前置：cargo build
 * 环境：KEEP=1 保留现场；VERBOSE=1 打印子进程输出
 */

import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, readdirSync } from 'node:fs';
import { workspaceDir, safeRm } from './e2e-lib.mjs';
import { join } from 'node:path';

const BASE = 'http://127.0.0.1:7807';
const FAKE_PORT = '7997';
const WS_DIR = workspaceDir('e2e-memory');
const DUMP = join(WS_DIR, 'prompts.jsonl');
const DB = join(WS_DIR, 'harness.db');
const PERSONA = join(WS_DIR, 'persona.json');
/** Obsidian 投影的落点（隔离到工作区，绝不往真 vault 写） */
const VAULT = join(WS_DIR, 'vault');

const FACT = '我的游戏根目录在 D:\\Games';
const TURN_REMEMBER = `记住：${FACT}`;
const TURN_ONESHOT = '记住：这轮先别用浏览器';
const TURN_PLAIN = '随便看看工作区里有什么';

/** 两条相似但不被写入判重合并掉的事实（LCP=0 → 判重不过，整理轮才该出手） */
const SIM_A = 'Steam 游戏根目录在 D:\\Games';
const SIM_B = 'Epic 游戏根目录在 D:\\Games';
const TIDY_MERGED = 'Steam 和 Epic 的游戏根目录都在 D:\\Games';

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

async function waitTurn(sid, n) {
  return until(`会话 ${String(sid).slice(0, 12)} 的第 ${n} 轮`, async () => {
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

/** 开一个全新会话跑一轮，返回 { sid, plan }（plan 是这一轮拆解 prompt 的 dump） */
async function runTurn(input) {
  const before = readDump().filter((x) => x.kind === 'plan').length;
  const r = await post('/api/run', { input });
  if (r.status !== 202 || !r.body.sessionId) throw new Error(`提交失败（${r.status}）：${input}`);
  const sid = r.body.sessionId;
  await waitTurn(sid, 1);
  const plans = readDump().filter((x) => x.kind === 'plan');
  // 拆解可能因"图不合法"重试多次：取这一轮新增的最后一条
  const plan = plans.slice(before).at(-1) ?? {};
  return { sid, plan };
}

function find(rows, text) {
  return rows.find((m) => String(m.text).replace(/\s+/g, '').includes(text.replace(/\s+/g, '')));
}

async function main() {
  const EXE = process.platform === 'win32' ? '.exe' : '';
  safeRm(WS_DIR);
  mkdirSync(WS_DIR, { recursive: true });

  boot(
    join('target', 'debug', 'fakellm' + EXE),
    [],
    { HARNESS_FAKE_PORT: FAKE_PORT, HARNESS_FAKE_DUMP: DUMP, HARNESS_FAKE_REMEMBER: '1', HARNESS_FAKE_TIDY: '1', HARNESS_FAKE_TIDY_TEXT: TIDY_MERGED },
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
      HARNESS_PERSONA: PERSONA,
      HARNESS_APPROVAL: 'auto',
      HARNESS_CLARIFY: 'off',
      HARNESS_ADDR: '127.0.0.1:7807',
      // 投影落点隔离到工作区：这条脚本绝不能往真 vault 里写文件
      HARNESS_VAULT_DIR: VAULT,
      RUST_LOG: 'info',
    },
    'serve',
  );

  try {
    await until('服务起来', async () => {
      const h = await get('/api/health');
      return h.status === 200 ? h.body : null;
    });

    /* ---- 差分起点：新库不该有任何事实 ---- */
    const m0 = await get('/api/memories');
    if (m0.status !== 200) throw new Error(`/api/memories HTTP ${m0.status}`);
    if ((m0.body.memories ?? []).length !== 0) {
      problems.push(`新库开局就有 ${m0.body.memories.length} 条事实 —— 差分无从证明`);
    } else {
      console.log('[起点] 事实表为空 ✅');
    }

    /* ---- 第一轮：模型主动写一条环境事实 ---- */
    const t1 = await runTurn(TURN_REMEMBER);
    const m1 = await get('/api/memories');
    const rows1 = m1.body.memories ?? [];
    const got = find(rows1, FACT);
    if (!got) {
      problems.push(`模型写了 remember，但 /api/memories 里找不到「${FACT}」：${JSON.stringify(rows1).slice(0, 200)}`);
    } else if (got.kind !== 'env') {
      problems.push(`事实 kind 应为 env，实际 ${got.kind}`);
    } else {
      console.log(`[写入] ${got.id} kind=${got.kind} text=${got.text} ✅`);
    }

    /* ---- 第二轮：一次性语境必须被拦下 ---- */
    await runTurn(TURN_ONESHOT);
    const m2 = await get('/api/memories');
    const rows2 = m2.body.memories ?? [];
    if (rows2.length !== rows1.length) {
      problems.push(
        `一次性语境进了长期层：写之前 ${rows1.length} 条，写之后 ${rows2.length} 条`,
      );
    } else if (find(rows2, '这轮先别用浏览器')) {
      problems.push('「这轮先别用浏览器」被存成了长期事实 —— vet 没生效');
    } else {
      console.log('[过滤] 一次性语境被拦下，长期层条数不变 ✅');
    }

    /* ---- 第三轮：全新会话的 system prompt 里必须带得过来 ---- */
    const t3 = await runTurn(TURN_PLAIN);
    const system = String(t3.plan.system ?? '');
    if (!system.includes('已知的环境与项目')) {
      problems.push(`新会话的拆解 prompt 里没有事实段：${system.slice(0, 160)}`);
    } else if (!system.replace(/\s+/g, '').includes(FACT.replace(/\s+/g, ''))) {
      problems.push('事实段里没有第一轮写进去的那条事实 —— 跨会话没带过来');
    } else {
      console.log('[注入] 新会话 system prompt 里看到了那条事实 ✅');
    }
    if (system.includes('这轮先别用浏览器')) {
      problems.push('被拦下的一次性语境又出现在了 prompt 里');
    }

    /* ---- 中文全文检索：两字词必须能搜到 ---- */
    const s1 = await get('/api/memories?q=游戏根目录');
    const hits = s1.body.memories ?? [];
    if (s1.status !== 200 || !find(hits, FACT)) {
      problems.push(`?q=游戏根目录 没搜到（status=${s1.status}）—— 中文两字检索失效`);
    } else {
      console.log(`[检索] ?q=游戏根目录 命中 ${hits.length} 条 ✅`);
    }

    /* ---- 版本流水 + 回滚 ---- */
    const created = await post('/api/memories', { kind: 'project', text: 'TokenBuddy 是 Rust 项目' });
    if (created.status !== 200 || !created.body.id) {
      problems.push(`手动新增失败：${created.status} ${JSON.stringify(created.body).slice(0, 160)}`);
    } else {
      const id = created.body.id;
      const upd = await post('/api/memories', {
        id,
        kind: 'project',
        text: 'TokenBuddy 是 Rust 写的 AI Agent Harness',
        reason: '补充说明',
      });
      if (upd.status !== 200) problems.push(`更新失败：${upd.status}`);

      const ed = await get(`/api/memories/${encodeURIComponent(id)}/edits`);
      const edits = ed.body.edits ?? [];
      const up = edits.find((e) => e.op === 'update');
      if (!up) {
        problems.push(`更新没留流水：${JSON.stringify(edits).slice(0, 200)}`);
      } else if (!String(up.oldBody ?? '').includes('Rust 项目')) {
        problems.push(`update 流水里没有旧值：${JSON.stringify(up).slice(0, 160)}`);
      } else {
        console.log(`[流水] ${edits.length} 条，update 保留了旧值 ✅`);
      }

      const rb = await post(`/api/memories/${encodeURIComponent(id)}/rollback`);
      if (rb.status !== 200) {
        problems.push(`回滚失败：${rb.status} ${JSON.stringify(rb.body).slice(0, 160)}`);
      } else if (!String(rb.body.memory?.text ?? '').includes('Rust 项目')) {
        problems.push(`回滚后正文没复原：${rb.body.memory?.text}`);
      } else {
        console.log('[回滚] 正文复原，回滚本身也进流水 ✅');
      }
      const after = await post('/api/memories', { kind: 'env', text: '这条 kind 合法但没写 pinned' });
      if (after.status !== 200) problems.push(`不带 pinned 的新增应默认成功，实际 ${after.status}`);
    }

    /* ---- 置顶：只动状态不动正文，且不该写 update 流水 ---- */
    const first = rows2.find((m) => String(m.text).includes('D:\\Games'));
    if (first) {
      const pin = await post(`/api/memories/${encodeURIComponent(first.id)}/pin`, { pinned: true });
      if (pin.status !== 200) {
        problems.push(`置顶返回 ${pin.status}`);
      } else {
        const pinned = await get('/api/memories?limit=10');
        const head = (pinned.body.memories ?? [])[0];
        if (!head || head.id !== first.id || !head.pinned) {
          problems.push(`置顶后没排第一：${JSON.stringify(head).slice(0, 120)}`);
        } else {
          const ed = await get(`/api/memories/${encodeURIComponent(first.id)}/edits`);
          if ((ed.body.edits ?? []).some((e) => e.op === 'update')) {
            problems.push('置顶被写成了 update 流水 —— 正文没变却留下一条假修改记录');
          } else {
            console.log('[置顶] 排第一、且没写 update 流水 ✅');
          }
        }
      }
    } else {
      problems.push('置顶用例找不到那条环境事实');
    }

    /* ---- 整理轮：两条相似事实 → 模型裁决合并成一条（规则出候选，不每轮四操作） ---- */
    const simA = await post('/api/memories', { kind: 'env', text: SIM_A });
    const simB = await post('/api/memories', { kind: 'env', text: SIM_B });
    if (simA.status !== 200 || simB.status !== 200 || !simA.body.id || !simB.body.id) {
      problems.push(
        `两条相似事实没写进去：A=${simA.status} B=${simB.status}（判重不该把它们并掉）`,
      );
    } else {
      const beforeRows = (await get('/api/memories?limit=32')).body.memories ?? [];
      const tidy = await post('/api/memories/tidy', { dryRun: false });
      if (tidy.status !== 200) {
        problems.push(`整理失败：${tidy.status} ${JSON.stringify(tidy.body).slice(0, 160)}`);
      } else {
        const afterRows = (await get('/api/memories?limit=32')).body.memories ?? [];
        const merged = find(afterRows, 'Steam 和 Epic');
        if (!merged) {
          problems.push(`整理后找不到合并那条：${JSON.stringify(tidy.body).slice(0, 200)}`);
        } else if (afterRows.length !== beforeRows.length - 1) {
          problems.push(`整理后条数应减 1（${beforeRows.length} → ${afterRows.length}）`);
        } else {
          // 保留那条要有 update 流水；被并掉那条要有 archive 流水（不是物理消失）。
          // 模型裁决第一条候选时，被并掉的是 A 还是 B 取决于候选里的"保留方"
          // （置顶优先、否则较新），所以两条都查，不假定方向。
          const keptEd = await get(`/api/memories/${encodeURIComponent(merged.id)}/edits`);
          const edA = await get(`/api/memories/${encodeURIComponent(simA.body.id)}/edits`);
          const edB = await get(`/api/memories/${encodeURIComponent(simB.body.id)}/edits`);
          const hasUpdate = (keptEd.body.edits ?? []).some((e) => e.op === 'update');
          const archived = [...(edA.body.edits ?? []), ...(edB.body.edits ?? [])].find(
            (e) => e.op === 'archive' && String(e.oldBody ?? '').includes('游戏根目录'),
          );
          if (!hasUpdate) problems.push('合并没有在保留那条上留 update 流水');
          else if (!archived) problems.push('被并掉那条没有 archive 流水 —— 等于悄悄删了');
          else console.log('[整理] 相似两条合成一条，update + archive 流水都在 ✅');
        }
      }
    }

    /* ---- Obsidian 只读投影：写进隔离的 vault，且文件里如实标注只读 ---- */
    const ex = await post('/api/memories/export');
    if (ex.status !== 200) {
      problems.push(`导出失败：${ex.status} ${JSON.stringify(ex.body).slice(0, 160)}`);
    } else {
      const path = String(ex.body.path ?? '');
      if (!existsSync(path)) problems.push(`导出返回的路径不存在：${path}`);
      else {
        const md = readFileSync(path, 'utf8');
        if (!md.includes('只读镜像')) problems.push('投影文件里没有"只读镜像"声明');
        else if (!md.includes('游戏根目录')) problems.push('投影里没有环境事实');
        else console.log(`[投影] ${path}（${md.length} 字符）✅`);
      }
    }

    /* ---- M3 剩余：每日日志 / 归档包 / 技能正文 ---- */
    // 每日日志：三轮跑完后，当天的文件里应该有这三轮各一段（追加，不是覆盖）
    const dailyDir = join(VAULT, 'TokenBuddy', '记忆', '日志');
    const dailyFiles = existsSync(dailyDir) ? readdirSync(dailyDir).filter((f) => f.endsWith('.md')) : [];
    if (dailyFiles.length !== 1) {
      problems.push(`每日日志应正好一天一个文件，实际 ${dailyFiles.length} 个`);
    } else {
      const md = readFileSync(join(dailyDir, dailyFiles[0]), 'utf8');
      if (!md.includes(TURN_REMEMBER)) problems.push('当日日志里没有第一轮那句话');
      if (!md.includes(TURN_PLAIN)) problems.push('当日日志里没有第三轮那句话 —— 前几轮被覆盖了');
      if (!md.includes('个任务')) problems.push('当日日志里没有任务统计行');
      if (!md.includes('run：`')) problems.push('当日日志里没有 run 指纹，翻日志时对不上事件库');
      else console.log(`[日志] ${dailyFiles[0]}（${md.length} 字符，三轮都在）✅`);
    }

    // 归档包：会话收尾生成一份人读版，路径要真存在且内容对
    const ar = await post(`/api/sessions/${encodeURIComponent(t1.sid)}/archive`);
    if (ar.status !== 200) {
      problems.push(`归档失败：${ar.status} ${JSON.stringify(ar.body).slice(0, 160)}`);
    } else {
      const path = String(ar.body.path ?? '');
      if (!existsSync(path)) problems.push(`归档返回的路径不存在：${path}`);
      else {
        const md = readFileSync(path, 'utf8');
        if (!/归档：/.test(md)) problems.push('归档包没有标题');
        else if (!md.includes(TURN_REMEMBER)) problems.push('归档包里没有第一轮记录');
        else if (!md.includes('不当作第二份状态存储')) problems.push('归档包没声明它不是状态存储');
        else console.log(`[归档] ${path}（${ar.body.turns} 轮）✅`);
      }
    }

    // 技能正文：这个库还没有沉淀过技能，导出应为 0 份且不报错（证明接口通、不炸）
    const sk = await post('/api/skills/export');
    if (sk.status !== 200) {
      problems.push(`技能导出失败：${sk.status} ${JSON.stringify(sk.body).slice(0, 160)}`);
    } else if ((sk.body.count ?? -1) !== 0) {
      problems.push(`空库的技能导出应 0 份，实际 ${sk.body.count}`);
    } else {
      console.log('[技能] 空库导出 0 份、接口正常 ✅');
    }

    /* ---- 非法 kind 必须 400，不能默默当 env 存 ---- */
    const bad = await post('/api/memories', { kind: 'vehicle', text: '车是白色的' });
    if (bad.status !== 400) problems.push(`非法 kind 应返回 400，实际 ${bad.status}`);

    /* ---- 超长 / 空文本也要挡 ---- */
    const empty = await post('/api/memories', { kind: 'env', text: '   ' });
    if (empty.status !== 400) problems.push(`空文本应返回 400，实际 ${empty.status}`);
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
  console.log('\n✅ 通过：模型写的事实落库、一次性语境被拦、新会话 prompt 带得过来、中文两字可搜、改与回滚有流水、整理轮合并有流水、Obsidian 投影/每日日志/归档包/技能接口都通了');
  process.exit(0);
}

main();
