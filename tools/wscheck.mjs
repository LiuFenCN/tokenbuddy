/**
 * 端到端自检：连 WS → 提交一句话 → 自动扮演"人"点批准 → 校验整条链。
 *
 * 为什么要有这个脚本：审批通道是**唯一**一条从 UI 流回服务端的指令，
 * 而它恰恰是单元测试覆盖不到的地方 —— 单测能测 broker 的 oneshot，
 * 测不了"WS 帧格式对不对、服务端认不认这个 type、点完之后 run 会不会继续"。
 *
 * 用法：
 *   1) 另开一个终端起服务：HARNESS_APPROVAL=ui cargo run --bin serve
 *   2) node tools/wscheck.mjs
 *
 * 环境变量：HARNESS_URL（默认 http://127.0.0.1:7717）、INPUT（提交内容）、
 *          DECISION=denied 可改测"拒绝"分支
 */

const BASE = process.env.HARNESS_URL ?? 'http://127.0.0.1:7717';
const INPUT = process.env.INPUT ?? '帮我查一下 2026 年 AI Agent 赛道的融资情况，出一份简报';
const DECISION = process.env.DECISION === 'denied' ? 'denied' : 'approved';

const counts = new Map();
const problems = [];
let asked = 0;
let resolved = 0;
let summary = null;
let done = false;

const ws = new WebSocket(BASE.replace(/^http/, 'ws') + '/ws');
const timer = setTimeout(() => finish('超时（45s 内没走完）'), 45_000);

ws.onerror = (e) => {
  console.error('WS 连接失败：', e.message ?? e);
  finish('WS 错误');
};

ws.onmessage = (m) => {
  let d;
  try {
    d = JSON.parse(m.data);
  } catch {
    return;
  }

  if (d.type === 'hello') {
    console.log(`[hello] engine=${d.engine} model=${d.model ?? '(无)'} 待审批=${(d.pendingApprovals ?? []).length}`);
    void submit();
    return;
  }
  if (d.type === 'approval.ack') {
    console.log(`[ack] ${d.approvalId} -> ${d.decision} ok=${d.ok}`);
    if (!d.ok) problems.push(`服务端不认这张审批单：${d.approvalId}`);
    return;
  }
  if (d.type === 'lagged') {
    problems.push(`事件积压丢弃 ${d.dropped} 条`);
    return;
  }
  if (!d.seq) return;

  counts.set(d.type, (counts.get(d.type) ?? 0) + 1);

  switch (d.type) {
    case 'plan.ready':
      console.log(`[plan] ${d.payload.taskIds.length} 个任务 / ${d.payload.edges.length} 条依赖边`);
      break;
    case 'task.dispatched':
      console.log(`[dispatch] ${d.payload.to} <- ${d.payload.taskId.slice(0, 10)} 第 ${d.payload.attempt} 次`);
      break;
    case 'task.rejected':
      console.log(`[reject] ${Math.round(d.payload.score ?? 0)} 分 · ${d.payload.reason}`);
      break;
    case 'task.completed':
      console.log(`[done] ${Math.round(d.payload.score ?? 0)} 分 · ${d.payload.result.artifacts.length} 个产出物`);
      break;
    case 'approval.requested': {
      asked += 1;
      const p = d.payload;
      console.log(`[审批] ${p.title} | 风险 ${p.risk} | ${p.detail}`);
      // 模拟人看了一秒再点
      setTimeout(() => {
        ws.send(JSON.stringify({ type: 'approval', approvalId: p.approvalId, decision: DECISION }));
      }, 1000);
      break;
    }
    case 'approval.resolved':
      resolved += 1;
      console.log(`[审批结果] ${d.payload.decision} by ${d.payload.by}`);
      break;
    case 'error':
      console.log(`[error] ${d.payload.code}: ${d.payload.message}`);
      problems.push(`error 事件：${d.payload.code}`);
      break;
    case 'agent.message':
      if (d.payload.final && !d.payload.taskId) summary = d.payload.text;
      break;
    case 'memory.saved':
      // run 到此结束（汇总 -> memory.saved -> save_board -> finish_run）
      setTimeout(() => finish(null), 600);
      break;
  }
};

async function submit() {
  const r = await fetch(`${BASE}/api/run`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ input: INPUT }),
  });
  console.log(`[提交] HTTP ${r.status}`);
  if (r.status !== 202) problems.push(`/api/run 返回 ${r.status}`);
}

function finish(reason) {
  if (done) return;
  done = true;
  clearTimeout(timer);
  try {
    ws.close();
  } catch {
    /* ignore */
  }

  const total = [...counts.values()].reduce((a, b) => a + b, 0);
  console.log('\n================ 自检结果 ================');
  console.log(`事件总数 ${total}`);
  console.log(
    [...counts.entries()]
      .sort((a, b) => b[1] - a[1])
      .map(([k, v]) => `  ${k.padEnd(20)} ${v}`)
      .join('\n'),
  );
  console.log(`汇报：${summary ?? '(未收到)'}`);

  if (reason) problems.push(reason);
  if (asked !== resolved) problems.push(`审批请求 ${asked} 次，结果 ${resolved} 次 —— 不成对，UI 会永远关不掉`);
  if (asked === 0) problems.push('整轮没有触发过审批，审批通道等于没验证');
  if (!summary) problems.push('没收到主助理的汇总汇报');
  if (DECISION === 'approved' && counts.get('task.completed') === 0) {
    problems.push('批准了却没有任何任务完成');
  }

  if (problems.length) {
    console.log('\n❌ 问题：');
    for (const p of problems) console.log(`  - ${p}`);
    process.exit(1);
  }
  console.log('\n✅ 通过：审批成对、汇报到达、链路走完');
  process.exit(0);
}
