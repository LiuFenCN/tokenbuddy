/**
 * 左侧菜单的真实页面：工作台 / 技能 / 定时任务 / MCP / 插件。
 *
 * 它们直接铺在中间对话栏上，不再做悬浮设置窗：左栏和右栏保持原位，
 * 关闭后立刻回到消息列表，不打断当前会话的上下文。
 *
 * 这里的取舍：
 * - 技能和定时任务直接读写后端，不拿“假列表”糊人；
 * - MCP 只列本机配置的 stdio 服务器，测试按钮真的会握手并 tools/list；
 * - 插件 = 本地扩展包清单：只声明使用哪些内置工具，可启停，不执行任意脚本；
 *   连接器统一走 MCP，避免两套重复实现。
 */
import { useCallback, useEffect, useMemo, useState, type ReactNode } from 'react';
import { FilePeek } from './FilePeek';
import { WorkbenchPage } from './Workbench';

export type HubKind = 'skills' | 'cron' | 'mcp' | 'plugins' | 'workbench' | 'sleep';

type Skill = {
  id: string;
  title: string;
  summary?: string;
  body: string;
  project?: string;
  hits: number;
  used: number;
  unused: number;
  observed: number;
  successRate: number | null;
  created_at: number;
  status: string;
  paused?: boolean;
};

type CronTask = {
  id: string;
  title: string;
  prompt: string;
  project: string;
  cron: string;
  enabled: boolean;
  createdAt: number;
  lastRunAt: number | null;
  timezone: string;
  locked: boolean;
  creator: string;
  sourceEventId?: string | null;
  timeoutSecs?: number;
};

type CronFiring = {
  id: string;
  cronId: string;
  trigger: string;
  plannedAt: number;
  firedAt: number | null;
  state: 'pending' | 'handled' | 'failed' | 'skipped' | 'coalesced' | string;
  sessionId?: string | null;
  runId?: string | null;
  note: string;
};

type InboxWork = {
  id: string;
  title: string;
  state: string;
  ownerAgent: string;
  project: string;
  openAsk: string;
  updatedAt: number;
};

type InboxCronFailure = {
  id: string;
  cronId: string;
  plannedAt: number;
  firedAt: number | null;
  note: string;
};

type InboxRun = {
  runId: string;
  sessionId: string;
  sessionTitle: string;
  project: string;
  status: string;
  summary: string;
  startedAt: number;
  endedAt: number | null;
};

type InboxData = {
  total: number;
  approvals: string[];
  clarifications: string[];
  work: InboxWork[];
  cronFailures: InboxCronFailure[];
  working?: InboxRun[];
  done?: InboxRun[];
  mutedProjects?: string[];
  mutedSessions?: string[];
};

type McpServer = {
  name: string;
  description: string;
  transport: string;
  command: string;
  args: string[];
  cwd?: string | null;
  url?: string | null;
  enabled: boolean;
  status: string;
  family?: string | null;
  source?: string | null;
  disabled_reason?: string | null;
  toolsCount: number;
};

type ToolInfo = { name: string; label: string; risk: string; note: string };

type WorkbenchRun = {
  runId: string;
  sessionId: string;
  sessionTitle: string;
  status: string;
  startedAt: number;
  endedAt: number | null;
  durationMs: number;
  costUsd: number;
  tokensIn: number;
  tokensOut: number;
  cacheHitTokens: number | null;
  summary: string;
};

type WorkbenchData = {
  ok: boolean;
  project: string;
  sessions: { total: number; active: number; archived: number };
  runs: { total: number; done: number; running: number; failed: number };
  tasks: { done: number; rejections: number; errors: number };
  usage: {
    tokensIn: number;
    tokensOut: number;
    tokensTotal: number;
    costUsd: number;
    cacheHitTokens: number | null;
    cacheAvailable: boolean;
    cacheReportedTasks: number;
  };
  lastActivityAt: number;
  recent: WorkbenchRun[];
};

function fmtCount(n: number): string {
  if (n >= 100_000_000) return `${(n / 100_000_000).toFixed(1)} 亿`;
  if (n >= 10_000) return `${(n / 10_000).toFixed(1)} 万`;
  return n.toLocaleString('zh-CN');
}

function fmtDuration(ms: number): string {
  if (!ms) return '—';
  if (ms < 1000) return `${ms}ms`;
  const s = Math.round(ms / 1000);
  if (s < 60) return `${s}s`;
  return `${Math.floor(s / 60)}m ${s % 60}s`;
}

function pct(a: number, b: number): number {
  if (!b) return 0;
  return Math.max(0, Math.min(100, (a / b) * 100));
}

const ALL = '__all';

type DevProj = {
  name: string;
  path: string;
  isRepo: boolean;
  branch: string;
  commitsTotal: number;
  commits30d: number;
  commits7d: number;
  activeDays30d: number;
  streak: number;
  lastCommitAt: number;
  lastSubject: string;
  dirty: number;
  insertions30d: number;
  deletions30d: number;
  days: Record<string, number>;
};

type DevTotals = {
  projects: number;
  repos: number;
  commits7: number;
  commits30: number;
  active7: number;
  dirty: number;
  insertions30: number;
  deletions30: number;
};

type DevData = {
  ok: boolean;
  totals: DevTotals;
  days: { d: string; n: number }[];
  projects: DevProj[];
  error?: string;
};

/// 提交量 → 色阶。0/1-2/3-5/6-9/10+，和贡献图一样的五档，
/// 差别靠"比昨天多一点就深一格"分辨，而不是靠精确数值。
function heatLevel(n: number): number {
  if (!n) return 0;
  if (n <= 2) return 1;
  if (n <= 5) return 2;
  if (n <= 9) return 3;
  return 4;
}

/** 26 周 × 7 天的提交热力图。列是周，行是星期。 */
function Heatmap({ days }: { days: { d: string; n: number }[] }) {
  const weeks = useMemo(() => {
    if (!days.length) return [] as (({ d: string; n: number } | null)[])[];
    const flat: ({ d: string; n: number } | null)[] = [];
    const firstWeekday = new Date(`${days[0].d}T00:00:00`).getDay();
    for (let i = 0; i < firstWeekday; i += 1) flat.push(null);
    for (const x of days) flat.push(x);
    while (flat.length % 7 !== 0) flat.push(null);
    const out: (({ d: string; n: number } | null)[])[] = [];
    for (let i = 0; i < flat.length; i += 7) out.push(flat.slice(i, i + 7));
    return out;
  }, [days]);

  return (
    <div className="wb-heat-wrap">
      <div className="wb-heat" role="img" aria-label="每日提交热力图">
        {weeks.map((week, wi) => (
          <div className="wb-week" key={wi}>
            {week.map((cell, ci) =>
              cell ? (
                <i
                  key={ci}
                  className={`wb-cell l${heatLevel(cell.n)}`}
                  title={`${cell.d} · ${cell.n} 次提交`}
                />
              ) : (
                <i key={ci} className="wb-cell blank" />
              ),
            )}
          </div>
        ))}
      </div>
      <div className="wb-heat-legend">
        <span>少</span>
        {[0, 1, 2, 3, 4].map((l) => (
          <i key={l} className={`wb-cell l${l}`} />
        ))}
        <span>多</span>
      </div>
    </div>
  );
}

/**
 * 工作台 = 开发进度。
 *
 * 这里读的是 git，不是会话：会话数、token 是"AI 帮了多少忙"，跟"项目走到哪"
 * 是两回事，混在一起会让闲聊也推高进度。主会话是聊天的地方，不是项目，
 * 所以它只以一行"AI 侧用量"露个脸，不占项目行。
 */
/* ================== 工作台：资产 / 流水 ================== */

interface LedgerEntity {
  id: string;
  kind: string;
  name: string;
  attrs: string;
  status: string;
  /** 归属部门。空 = 公司级，哪个部门都查得到。 */
  dept?: string;
  created_at: number;
  updated_at: number;
}

interface LedgerLast {
  body: string;
  source: string;
  at: number;
}

interface LedgerEntityRow {
  entity: LedgerEntity;
  last?: LedgerLast | null;
}

interface LedgerEvent {
  id: string;
  entity_id: string;
  kind: string;
  body: string;
  source: string;
  run_id?: string | null;
  at: number;
}

interface ApprovalRule {
  ruleKey: string;
  toolName: string;
  identity: string;
  action: 'deny' | 'allow_always' | string;
  createdAt: number;
  updatedAt: number;
}

function attrText(raw: string): string {
  try {
    const v = JSON.parse(raw) as Record<string, unknown>;
    return Object.entries(v)
      .map(([k, x]) => `${k}=${typeof x === 'string' ? x : JSON.stringify(x)}`)
      .join('；');
  } catch {
    return '';
  }
}

const SOURCE_LABEL: Record<string, string> = {
  manual: '你',
  steward: '托管',
  run: '运行',
  capture: '抽取',
};

/** 资产：台账的当前状态。事件流才是真相，这一页只是它的物化视图。 */
function AssetPane() {
  const [rows, setRows] = useState<LedgerEntityRow[]>([]);
  const [q, setQ] = useState('');
  const [kind, setKind] = useState('全部');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  const load = useCallback(async () => {
    setBusy(true);
    setError('');
    const params = new URLSearchParams({ limit: '200' });
    if (kind !== '全部') params.set('kind', kind);
    if (q.trim()) params.set('q', q.trim());
    try {
      const r = await fetch(`/api/ledger/entities?${params}`, { cache: 'no-store' });
      const d = (await r.json()) as { entities?: LedgerEntityRow[]; error?: string };
      if (!r.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setRows(d.entities ?? []);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setRows([]);
    } finally {
      setBusy(false);
    }
  }, [kind, q]);

  useEffect(() => {
    void load();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [kind]);

  const kinds = useMemo(() => {
    const m = new Map<string, number>();
    for (const r of rows) m.set(r.entity.kind, (m.get(r.entity.kind) ?? 0) + 1);
    return m;
  }, [rows]);

  const lastAt = rows.reduce((a, r) => Math.max(a, r.entity.updated_at), 0);

  return (
    <>
      <div className="wb-top">
        <div className="wb-proj">
          <label htmlFor="wb-kind">类别</label>
          <select id="wb-kind" value={kind} onChange={(e) => setKind(e.target.value)}>
            {['全部', '资产', '爱好', '项目', '人', '账号', '设备', '其他'].map((k) => (
              <option key={k} value={k}>
                {k}
              </option>
            ))}
          </select>
        </div>
        <input
          className="wb-search"
          value={q}
          placeholder="按名称找，比如 相机 / 星火"
          maxLength={40}
          onChange={(e) => setQ(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') void load();
          }}
        />
        <button className="wb-refresh" onClick={() => void load()} disabled={busy}>
          {busy ? '读台账…' : '刷新'}
        </button>
      </div>

      {error && <div className="wb-error">{error}</div>}

      {rows.length > 0 && (
        <div className="wb-kpis">
          <div className="wb-kpi">
            <span>主体</span>
            <b>{rows.length}</b>
            <em>{kinds.size} 个类别</em>
          </div>
          {(kinds.get('资产') ?? 0) > 0 && (
            <div className="wb-kpi">
              <span>资产</span>
              <b>{kinds.get('资产')}</b>
              <em>在台账里</em>
            </div>
          )}
          {(kinds.get('项目') ?? 0) > 0 && (
            <div className="wb-kpi">
              <span>项目</span>
              <b>{kinds.get('项目')}</b>
              <em>在做的活</em>
            </div>
          )}
          <div className="wb-kpi">
            <span>最近更新</span>
            <b>{lastAt ? fmtTime(lastAt) : '—'}</b>
            <em>每笔都留了原话</em>
          </div>
        </div>
      )}

      {rows.length === 0 ? (
        <div className="wb-empty">
          台账还是空的。跟我说一句「记一下：主机 64G 内存」，或在「设置 → 台账」里采纳候选。
        </div>
      ) : (
        <div className="wb-table wb-assets">
          <div className="wb-tr wb-th">
            <span>名称</span>
            <span>类别</span>
            <span>状态</span>
            <span>部门</span>
            <span>属性</span>
            <span>最近变更</span>
          </div>
          {rows.map(({ entity, last }) => (
            <div className="wb-tr" key={entity.id} title={entity.id}>
              <span className="wb-projname">{entity.name}</span>
              <span>{entity.kind}</span>
              <span>{entity.status}</span>
              <span className="wb-dept">{entity.dept ? entity.dept : '公司级'}</span>
              <span className="wb-last">{attrText(entity.attrs) || '—'}</span>
              <span className="wb-last">
                {last ? `${last.body} · ${fmtTime(last.at)}` : fmtTime(entity.updated_at)}
              </span>
            </div>
          ))}
        </div>
      )}
      <p className="wb-footnote">
        这一页读的是 `entities`（当前状态）。每一条都能在「流水」里追到谁、什么时候、说了什么；
        删了实体行也能由事件流重建。
      </p>
    </>
  );
}

/** 流水：全台账的变更事件，最近在前。 */
function FlowPane() {
  const [rows, setRows] = useState<{ entity: LedgerEntity; event: LedgerEvent; by?: string }[]>([]);
  const [rules, setRules] = useState<ApprovalRule[]>([]);
  const [busy, setBusy] = useState(false);
  const [deletingKey, setDeletingKey] = useState('');
  const [error, setError] = useState('');

  const load = useCallback(async () => {
    setBusy(true);
    setError('');
    try {
      const [flowRes, ruleRes] = await Promise.all([
        fetch('/api/ledger/flow?limit=120', { cache: 'no-store' }),
        fetch('/api/approval-rules', { cache: 'no-store' }),
      ]);
      const d = (await flowRes.json()) as {
        flow?: { entity: LedgerEntity; event: LedgerEvent; by?: string }[];
        error?: string;
      };
      if (!flowRes.ok) throw new Error(d.error ?? `HTTP ${flowRes.status}`);
      setRows(d.flow ?? []);
      if (ruleRes.ok) {
        const rd = (await ruleRes.json()) as { rules?: ApprovalRule[] };
        setRules(rd.rules ?? []);
      } else {
        setRules([]);
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setRows([]);
      setRules([]);
    } finally {
      setBusy(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const removeRule = async (ruleKey: string) => {
    setDeletingKey(ruleKey);
    setError('');
    try {
      const res = await fetch('/api/approval-rules', {
        method: 'DELETE',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ ruleKey }),
      });
      const d = (await res.json().catch(() => ({}))) as { error?: string };
      if (!res.ok) throw new Error(d.error ?? `HTTP ${res.status}`);
      await load();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setDeletingKey('');
    }
  };

  return (
    <>
      <div className="wb-top">
        <div className="wb-proj">
          <span className="wb-flow-title">台账变更流</span>
        </div>
        <button className="wb-refresh" onClick={() => void load()} disabled={busy}>
          {busy ? '读流水…' : '刷新'}
        </button>
      </div>

      {error && <div className="wb-error">{error}</div>}

      {rows.length === 0 ? (
        <div className="wb-empty">还没有任何变更。记一笔之后这里会按时间倒序列出来。</div>
      ) : (
        <ul className="mem-list wb-flow">
          {rows.map(({ entity, event, by }) => (
            <li className="mem-item" key={event.id}>
              <span className={`mem-tag kind-${entity.kind}`}>{entity.kind}</span>
              <span className="mem-text">
                <b>{entity.name}</b> · {event.body}
              </span>
              <span className="mem-hits">
                {SOURCE_LABEL[event.source] ?? event.source}
              </span>
              {by ? (
                <span className="wb-flow-by" title="谁记的">
                  {by}
                </span>
              ) : null}
              <span className="mem-hist-meta">{fmtTime(event.at)}</span>
            </li>
          ))}
        </ul>
      )}
      {rules.length > 0 && (
        <section className="wb-section">
          <div className="wb-section-head">
            <h3>审批规则</h3>
            <span className="wb-hint">{rules.length} 条</span>
          </div>
          <ul className="mem-list wb-flow">
            {rules.map((r) => (
              <li className="mem-item" key={r.ruleKey}>
                <span className={`mem-tag ${r.action === 'deny' ? 'firing-failed' : ''}`}>
                  {r.action === 'deny' ? '拒绝' : '始终允许'}
                </span>
                <span className="mem-text">
                  <b>{r.toolName}</b> · {r.identity}
                </span>
                <span className="mem-hist-meta">{fmtTime(r.updatedAt)}</span>
                <button
                  className="rule-remove"
                  type="button"
                  title="撤销这条规则，下次同类动作重新审批"
                  disabled={deletingKey === r.ruleKey}
                  onClick={() => void removeRule(r.ruleKey)}
                >
                  {deletingKey === r.ruleKey ? '撤销中…' : '撤销'}
                </button>
              </li>
            ))}
          </ul>
        </section>
      )}

      <p className="wb-footnote">
        事件只追加：撤销是再写一条反向事件，不会从历史里抹掉。这一页就是"它什么时候知道这件事的"。
      </p>
    </>
  );
}

/** 知识库：存进来的资料 + 能带出处的检索。 */
interface KbDoc {
  id: string;
  title: string;
  source: string;
  project: string;
  created_at: number;
  updated_at: number;
}

interface KbHit {
  doc_id: string;
  title: string;
  source: string;
  heading: string;
  text: string;
  rank: number;
}

function KbPane() {
  const [docs, setDocs] = useState<KbDoc[]>([]);
  const [title, setTitle] = useState('');
  const [source, setSource] = useState('');
  const [text, setText] = useState('');
  const [q, setQ] = useState('');
  const [hits, setHits] = useState<KbHit[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  const load = useCallback(async () => {
    try {
      const r = await fetch('/api/kb?limit=100', { cache: 'no-store' });
      const d = (await r.json()) as { docs?: KbDoc[]; error?: string };
      if (!r.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setDocs(d.docs ?? []);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const add = async () => {
    if (!title.trim() || !text.trim()) {
      setError('标题和正文都要有');
      return;
    }
    setBusy(true);
    setError('');
    try {
      const r = await fetch('/api/kb', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ title: title.trim(), text, source: source.trim() }),
      });
      const d = (await r.json()) as { ok?: boolean; chunks?: number; error?: string };
      if (!r.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setTitle('');
      setSource('');
      setText('');
      await load();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const remove = async (id: string) => {
    setBusy(true);
    try {
      const r = await fetch(`/api/kb/${encodeURIComponent(id)}`, { method: 'DELETE' });
      if (!r.ok && r.status !== 404) throw new Error(`HTTP ${r.status}`);
      await load();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const search = async () => {
    const query = q.trim();
    if (!query) {
      setHits(null);
      return;
    }
    setBusy(true);
    setError('');
    try {
      const r = await fetch(`/api/kb/search?q=${encodeURIComponent(query)}&limit=6`, {
        cache: 'no-store',
      });
      const d = (await r.json()) as { hits?: KbHit[]; error?: string };
      if (!r.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setHits(d.hits ?? []);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <>
      <div className="wb-top">
        <input
          className="wb-search"
          value={q}
          placeholder="在知识库里搜一段，比如 部署 / 定价"
          onChange={(e) => setQ(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') void search();
          }}
        />
        <button className="wb-refresh" onClick={() => void search()} disabled={busy}>
          检索
        </button>
      </div>

      {error && <div className="wb-error">{error}</div>}

      {hits && (
        <section className="wb-section">
          <div className="wb-section-head">
            <h3>检索结果</h3>
            <span className="wb-hint">{hits.length} 段</span>
          </div>
          {hits.length === 0 ? (
            <div className="wb-empty">没有命中。换个词，或者先把资料存进来。</div>
          ) : (
            <ul className="mem-list">
              {hits.map((h, i) => (
                <li className="mem-item" key={`${h.doc_id}-${i}`}>
                  <span className="mem-tag kind-项目">{h.heading || '正文'}</span>
                  <span className="mem-text">
                    <b>{h.title}</b> · {h.text.slice(0, 220)}
                    {h.text.length > 220 ? '…' : ''}
                  </span>
                  {h.source && <span className="mem-hits">{h.source}</span>}
                </li>
              ))}
            </ul>
          )}
        </section>
      )}

      <section className="wb-section">
        <div className="wb-section-head">
          <h3>存一份资料</h3>
          <span className="wb-hint">按 Markdown 小节切段，检索时能定位到哪一节</span>
        </div>
        <div className="kb-add">
          <input
            className="kb-title"
            value={title}
            placeholder="标题，比如「TokenBuddy 部署手册」"
            maxLength={80}
            onChange={(e) => setTitle(e.target.value)}
          />
          <input
            className="kb-source"
            value={source}
            placeholder="来源（文件名 / URL，可空）"
            maxLength={120}
            onChange={(e) => setSource(e.target.value)}
          />
          <textarea
            className="kb-text"
            value={text}
            rows={6}
            placeholder="粘贴正文。用 # 小节标题分段，检索结果会带上小节名。"
            onChange={(e) => setText(e.target.value)}
          />
          <div className="kb-actions">
            <span className="wb-hint">{text.length} 字</span>
            <button className="wb-refresh" onClick={() => void add()} disabled={busy}>
              {busy ? '入库…' : '入库'}
            </button>
          </div>
        </div>
      </section>

      <section className="wb-section">
        <div className="wb-section-head">
          <h3>已存资料</h3>
          <span className="wb-hint">{docs.length} 份</span>
        </div>
        {docs.length === 0 ? (
          <div className="wb-empty">还没有资料。上面粘一段正文 + 标题就能存。</div>
        ) : (
          <ul className="mem-list">
            {docs.map((d) => (
              <li className="mem-item" key={d.id}>
                <span className="mem-text">
                  <b>{d.title}</b>
                  {d.source ? ` · ${d.source}` : ''}
                </span>
                <span className="mem-hist-meta">{fmtTime(d.updated_at)}</span>
                <span className="mem-tools">
                  <button
                    className="mem-btn danger"
                    disabled={busy}
                    onClick={() => void remove(d.id)}
                  >
                    删
                  </button>
                </span>
              </li>
            ))}
          </ul>
        )}
      </section>
    </>
  );
}

interface WorkDecision {
  id: number;
  workId: string;
  fromState: string;
  toState: string;
  actor: string;
  openAsk: string;
  runId?: string;
  decidedAt: number;
}

interface WorkChange {
  path: string;
  status: 'added' | 'modified' | 'deleted' | 'unknown' | string;
  additions: number;
  deletions: number;
  diff: string;
  binary: boolean;
  truncated: boolean;
  revertible: boolean;
  note?: string | null;
}

interface WorkChanges {
  workId: string;
  runId: string;
  snapshotCount: number;
  files: WorkChange[];
  additions: number;
  deletions: number;
  truncated: boolean;
  revertible: boolean;
  notes: string[];
}

const CHANGE_LABEL: Record<string, string> = {
  added: '新增',
  modified: '修改',
  deleted: '删除',
  unknown: '未知',
};

interface WorkItem {
  id: string;
  project: string;
  title: string;
  state: 'todo' | 'doing' | 'review' | 'done' | 'dropped' | 'suggested' | 'blocked' | 'waiting_human' | 'archived' | string;
  ownerAgent: string;
  /** 归属部门。空 = 公司级（谁都能看见），有值 = 该部门与主助理可见。 */
  dept: string;
  progress: number;
  dueAt: number | null;
  updatedAt: number;
  /** 谁登记、谁收单（agent id）；账号表把它翻成人名。 */
  openedBy?: string;
  closedBy?: string;
  description?: string;
  source?: 'human' | 'agent' | 'suggestion' | string;
  taskKey?: string;
  continuityKey?: string;
  openAsk?: string;
  lastReport?: string;
  /** 最近一次验收打回的意见 */
  reviewNote?: string;
  /** 发起这件工单的那一轮运行（点开可回放/打开关联会话） */
  createdFromRun?: string | null;
  permissionSnapshot?: string;
  modelSnapshot?: string;
  acceptedAt?: number | null;
  decidedAt?: number | null;
  /** 追加式证据：桌面动作本机确认、核验结论与动作后截图（不可撤回） */
  evidence?: WorkEvidence[];
}

interface WorkEvidence {
  kind?: string;
  at?: number;
  actor?: string;
  action?: string;
  window?: string;
  target?: string;
  verdict?: string;
  summary?: string;
  screenshot?: string;
  approvedBy?: string;
  runId?: string;
  irreversible?: boolean;
}

const WORK_LABEL: Record<string, string> = {
  todo: '待办',
  doing: '在做',
  review: '待验收',
  done: '已完成',
  dropped: '已放弃',
  suggested: '待接受',
  blocked: '阻塞',
  waiting_human: '等人',
  archived: '已归档',
};

/** 工单页：跨轮次的工作项。Agent 用 work.add / work.done 写，人也可以在这里补。 */
function WorkPane({ onOpenSession }: { onOpenSession?: (sessionId: string) => void }) {
  const [items, setItems] = useState<WorkItem[]>([]);
  const [state, setState] = useState('');
  const [dept, setDept] = useState('');
  /** 看板（默认）与列表两种视图，数据同一份 */
  const [view, setView] = useState<'board' | 'list'>('board');
  /** 打开的工单详情 id（点卡片进入，带验收/打回/回放） */
  const [detailId, setDetailId] = useState<string | null>(null);
  const [rework, setRework] = useState('');
  const [replayBusy, setReplayBusy] = useState(false);
  const [replayMsg, setReplayMsg] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [title, setTitle] = useState('');
  const [due, setDue] = useState('');
  /** agent id → 人名。工单里的 openedBy/closedBy 是 agent，审计要看到"谁"。 */
  const [names, setNames] = useState<Record<string, string>>({});
  const [history, setHistory] = useState<Record<string, WorkDecision[]>>({});
  const [expandedHistory, setExpandedHistory] = useState<Record<string, boolean>>({});
  const [historyLoading, setHistoryLoading] = useState('');
  /** 待验收工单的净改动（复用写盘快照，不另存版本库） */
  const [changes, setChanges] = useState<Record<string, WorkChanges>>({});
  const [changesLoading, setChangesLoading] = useState('');
  const [changesMsg, setChangesMsg] = useState('');
  const [revertBusy, setRevertBusy] = useState(false);

  useEffect(() => {
    void fetch('/api/accounts', { cache: 'no-store' })
      .then((r) => (r.ok ? r.json() : { accounts: [] }))
      .then((d: { accounts?: { agentId?: string; name?: string }[] }) => {
        const m: Record<string, string> = { owner: '董事长', main: '主助理' };
        for (const a of d.accounts ?? []) {
          if (a.agentId) m[a.agentId] = a.name ?? a.agentId;
        }
        setNames(m);
      })
      .catch(() => {});
  }, []);

  const load = useCallback(async () => {
    setBusy(true);
    setError('');
    try {
      const q = state ? `&state=${state}` : '';
      const r = await fetch(`/api/work?limit=80${q}`, { cache: 'no-store' });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      const d = (await r.json()) as { items?: WorkItem[] };
      setItems(d.items ?? []);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setItems([]);
    } finally {
      setBusy(false);
    }
  }, [state]);

  useEffect(() => {
    void load();
  }, [load]);

  const add = async () => {
    if (!title.trim()) return;
    setBusy(true);
    setError('');
    try {
      const r = await fetch('/api/work', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          title: title.trim(),
          dueAt: due ? new Date(`${due}T00:00:00`).getTime() : null,
          state: 'todo',
        }),
      });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      setTitle('');
      setDue('');
      await load();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const finish = async (id: string) => {
    setBusy(true);
    try {
      await fetch(`/api/work/${id}/done`, { method: 'POST' });
      await load();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const decide = async (id: string, state: string, openAsk = '') => {
    setBusy(true);
    setError('');
    try {
      const r = await fetch(`/api/work/${id}/decision`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ state, openAsk }),
      });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      await load();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  /** 提交验收：todo/doing → review，不直接落 done。 */
  const submitReview = (id: string) => decide(id, 'review');

  /** 打回重做：review → doing，并把意见写进 review_note（同时保留在决策轨迹里）。 */
  const reworkItem = async (id: string) => {
    const note = rework.trim();
    if (!note) {
      setError('打回请写一句意见，让 Agent 知道要改什么');
      return;
    }
    await decide(id, 'doing', note);
    setRework('');
  };

  const loadChanges = useCallback(async (id: string) => {
    setChangesLoading(id);
    try {
      const r = await fetch(`/api/work/${encodeURIComponent(id)}/changes`, { cache: 'no-store' });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      const d = (await r.json()) as WorkChanges;
      setChanges((prev) => ({ ...prev, [id]: d }));
    } catch (e) {
      setChanges((prev) => ({
        ...prev,
        [id]: {
          workId: id,
          runId: '',
          snapshotCount: 0,
          files: [],
          additions: 0,
          deletions: 0,
          truncated: false,
          revertible: false,
          notes: [e instanceof Error ? e.message : String(e)],
        },
      }));
    } finally {
      setChangesLoading('');
    }
  }, []);

  /** 撤回这一轮实际写盘的改动：复用现有 /api/rollback（快照回滚），不另造一套版本机制。 */
  const revertRun = async (id: string, runId: string) => {
    if (!runId) return;
    setRevertBusy(true);
    setChangesMsg('');
    setError('');
    try {
      const r = await fetch('/api/rollback', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ runId }),
      });
      const d = (await r.json()) as {
        ok?: boolean;
        error?: string;
        restored?: string[];
        dropped?: string[];
        skipped?: string[];
      };
      if (!r.ok || !d.ok) throw new Error(d.error || `HTTP ${r.status}`);
      const skipped = d.skipped ?? [];
      setChangesMsg(
        `已撤回本轮改动：还原 ${d.restored?.length ?? 0} 个，删除 ${d.dropped?.length ?? 0} 个` +
          (skipped.length ? `，撤不回 ${skipped.length} 个：${skipped.slice(0, 3).join('；')}` : ''),
      );
      await load();
      await loadChanges(id);
    } catch (e) {
      setChangesMsg(`撤回失败：${e instanceof Error ? e.message : String(e)}`);
    } finally {
      setRevertBusy(false);
    }
  };

  const openDetail = (w: WorkItem) => {
    setDetailId(w.id);
    setRework('');
    setReplayMsg('');
    setChangesMsg('');
    setError('');
    void loadChanges(w.id);
    if (!(w.id in history)) {
      setHistoryLoading(w.id);
      void fetch(`/api/work/${encodeURIComponent(w.id)}/decisions`, { cache: 'no-store' })
        .then((r) => (r.ok ? r.json() : { decisions: [] }))
        .then((d: { decisions?: WorkDecision[] }) =>
          setHistory((prev) => ({ ...prev, [w.id]: d.decisions ?? [] })),
        )
        .catch(() => setHistory((prev) => ({ ...prev, [w.id]: [] })))
        .finally(() => setHistoryLoading(''));
    }
  };

  /** 卡片详情里的「打开关联会话 / 回放」：拿 run 所属会话，交给主界面走现有回放链路。 */
  const openReplay = async (w: WorkItem) => {
    if (!w.createdFromRun) return;
    setReplayBusy(true);
    setReplayMsg('');
    try {
      const r = await fetch(`/api/replay/${encodeURIComponent(w.createdFromRun)}`, {
        cache: 'no-store',
      });
      const d = (await r.json()) as { sessionId?: string | null; error?: string };
      if (!r.ok) throw new Error(d.error || `HTTP ${r.status}`);
      if (d.sessionId && onOpenSession) {
        setDetailId(null);
        onOpenSession(d.sessionId);
      } else if (!d.sessionId) {
        setReplayMsg('这条运行没有关联到会话（可能来自定时任务或已清理）。');
      } else {
        setReplayMsg('当前页面不支持跳转会话。');
      }
    } catch (e) {
      setReplayMsg(e instanceof Error ? e.message : String(e));
    } finally {
      setReplayBusy(false);
    }
  };

  const toggleHistory = async (id: string) => {
    const open = !expandedHistory[id];
    setExpandedHistory((prev) => ({ ...prev, [id]: open }));
    if (open && !(id in history)) {
      setHistoryLoading(id);
      try {
        const r = await fetch(`/api/work/${id}/decisions`, { cache: 'no-store' });
        const d = (await r.json()) as { decisions?: WorkDecision[] };
        setHistory((prev) => ({ ...prev, [id]: d.decisions ?? [] }));
      } catch {
        setHistory((prev) => ({ ...prev, [id]: [] }));
      } finally {
        setHistoryLoading('');
      }
    }
  };

  /** 部门筛选是本地视图：接口本来就返回全量，主助理视角要能一眼分开各部门的单子 */
  const depts = Array.from(
    new Set(items.map((w) => (w.dept ?? '').trim()).filter(Boolean)),
  );
  const shown = !dept
    ? items
    : dept === '__none'
      ? items.filter((w) => !(w.dept ?? '').trim())
      : items.filter((w) => (w.dept ?? '').trim() === dept);
  const OPEN_STATES = ['todo', 'doing', 'review', 'blocked', 'waiting_human'];
  const open = shown.filter((w) => OPEN_STATES.includes(w.state)).length;
  const overdue = shown.filter(
    (w) => w.dueAt && w.dueAt < Date.now() && OPEN_STATES.includes(w.state),
  ).length;
  const detail = detailId ? items.find((w) => w.id === detailId) ?? null : null;
  const detailChanges = detail ? changes[detail.id] : undefined;

  return (
    <>
      <div className="wb-toolbar">
        <div className="wb-view-toggle" role="tablist" aria-label="工单视图">
          <button
            role="tab"
            aria-selected={view === 'board'}
            className={view === 'board' ? 'cur' : ''}
            onClick={() => setView('board')}
          >
            看板
          </button>
          <button
            role="tab"
            aria-selected={view === 'list'}
            className={view === 'list' ? 'cur' : ''}
            onClick={() => setView('list')}
          >
            列表
          </button>
        </div>
        <select value={state} onChange={(e) => setState(e.target.value)} title="按状态筛选">
          <option value="">全部状态</option>
          <option value="todo">待办</option>
          <option value="doing">在做</option>
          <option value="review">待验收</option>
          <option value="suggested">待接受</option>
          <option value="blocked">阻塞</option>
          <option value="waiting_human">等人</option>
          <option value="done">已完成</option>
          <option value="dropped">已放弃</option>
          <option value="archived">已归档</option>
        </select>
        {depts.length > 0 && (
          <select
            value={dept}
            onChange={(e) => setDept(e.target.value)}
            title="按部门筛选：部门内的单子只有本部门和主助理看得见"
          >
            <option value="">全部部门</option>
            <option value="__none">公司级（不分部门）</option>
            {depts.map((d) => (
              <option key={d} value={d}>
                {d}
              </option>
            ))}
          </select>
        )}
        <input
          value={title}
          onChange={(e) => setTitle(e.target.value)}
          placeholder="要做什么（一句话能验收）"
          maxLength={120}
        />
        <input
          value={due}
          onChange={(e) => setDue(e.target.value)}
          placeholder="到期 2026-12-20"
          type="date"
          title="不填表示不限期"
        />
        <button className="mem-btn" onClick={() => void add()} disabled={busy || !title.trim()}>
          登记
        </button>
        <button className="mem-btn" onClick={() => void load()} disabled={busy}>
          {busy ? '读工单…' : '刷新'}
        </button>
      </div>

      {error && <div className="wb-error">{error}</div>}

      <div className="wb-kpis">
        <div className="wb-kpi">
          <span>未完成</span>
          <b>{open}</b>
          <em>待办 + 在做 + 待验收 + 阻塞</em>
        </div>
        <div className="wb-kpi">
          <span>待验收</span>
          <b>{shown.filter((w) => w.state === 'review').length}</b>
          <em>等人通过或打回</em>
        </div>
        <div className="wb-kpi">
          <span>逾期</span>
          <b>{overdue}</b>
          <em>过了到期日还没收工</em>
        </div>
      </div>

      {view === 'board' ? (
        <div className="kb-board">
          {(
            [
              ['todo', '待办', ['todo', 'suggested']],
              ['doing', '进行中', ['doing']],
              ['review', '待验收', ['review']],
              ['blocked', '阻塞', ['blocked', 'waiting_human']],
            ] as [string, string, string[]][]
          ).map(([key, label, states]) => {
            const col = shown.filter((w) => states.includes(w.state));
            return (
              <div className="kb-col" key={key}>
                <div className="kb-col-head">
                  <b>{label}</b>
                  <span>{col.length}</span>
                </div>
                <div className="kb-cards">
                  {col.length === 0 && <div className="kb-empty">暂无</div>}
                  {col.map((w) => {
                    const late =
                      w.dueAt && w.dueAt < Date.now() && OPEN_STATES.includes(w.state);
                    return (
                      <button
                        type="button"
                        className={`kb-card state-${w.state}`}
                        key={w.id}
                        onClick={() => openDetail(w)}
                      >
                        <div className="kb-card-top">
                          <span className="kb-id">{w.id.replace(/^wi_/, '').slice(0, 6)}</span>
                          {w.state === 'suggested' && (
                            <span className="mem-tag state-suggested">待接受</span>
                          )}
                          {w.state === 'waiting_human' && (
                            <span className="mem-tag state-waiting_human">等人</span>
                          )}
                          <span className="kb-time">{fmtTime(w.updatedAt)}</span>
                        </div>
                        <div className="kb-card-title">{w.title}</div>
                        {w.reviewNote && (
                          <div className="kb-card-note">打回意见：{w.reviewNote}</div>
                        )}
                        {w.openAsk && <div className="kb-card-note">问：{w.openAsk}</div>}
                        <div className="kb-card-meta">
                          {w.project && <span>{w.project}</span>}
                          <span>{names[w.ownerAgent] ?? (w.ownerAgent || '未指派')}</span>
                          {w.dept && <span className="mem-tag dept">{w.dept}</span>}
                          {w.dueAt && (
                            <span className={late ? 'late' : ''}>
                              {fmtTime(w.dueAt).slice(0, 10)} 到期
                            </span>
                          )}
                        </div>
                      </button>
                    );
                  })}
                </div>
              </div>
            );
          })}
        </div>
      ) : shown.length === 0 ? (
        <div className="wb-empty">
          还没有工作项。跟主助理说「这件事记一下，下周做」它会用 work.add 登记；也可以上面直接加。
        </div>
      ) : (
        <ul className="mem-list wb-flow">
          {shown.map((w) => {
            const late =
              w.dueAt && w.dueAt < Date.now() && OPEN_STATES.includes(w.state);
            return (
              <li className="mem-item" key={w.id}>
                <span className={`mem-tag state-${w.state}`}>{WORK_LABEL[w.state] ?? w.state}</span>
                <span className="mem-text">
                  <b>{w.title}</b>
                  {w.description ? <span className="wb-desc"> · {w.description}</span> : null}
                  {w.ownerAgent ? ` · ${w.ownerAgent}` : ''}
                </span>
                {w.dept && <span className="mem-tag dept">{w.dept}</span>}
                {w.source && w.source !== 'human' && (
                  <span className="mem-tag source">{w.source === 'agent' ? 'Agent 登记' : w.source}</span>
                )}
                {w.openAsk && <span className="wb-ask">问：{w.openAsk}</span>}
                {w.lastReport && <span className="wb-report">回报：{w.lastReport}</span>}
                {w.openedBy && (
                  <span className="mem-hits" title={`登记人：${w.openedBy}`}>
                    登记 {names[w.openedBy] ?? w.openedBy}
                  </span>
                )}
                {w.closedBy && (
                  <span className="mem-hits" title={`收单人：${w.closedBy}`}>
                    收单 {names[w.closedBy] ?? w.closedBy}
                  </span>
                )}
                <span className={`mem-hits${late ? ' late' : ''}`}>
                  {w.dueAt ? `到期 ${fmtTime(w.dueAt).slice(0, 10)}` : '不限期'}
                </span>
                {w.state === 'suggested' && (
                  <>
                    <button className="mem-btn" onClick={() => void decide(w.id, 'todo')} disabled={busy}>
                      接受
                    </button>
                    <button className="mem-btn danger" onClick={() => void decide(w.id, 'dropped')} disabled={busy}>
                      拒绝
                    </button>
                  </>
                )}
                {(w.state === 'blocked' || w.state === 'waiting_human') && (
                  <>
                    <button className="mem-btn" onClick={() => void decide(w.id, 'todo')} disabled={busy}>
                      转待办
                    </button>
                    <button className="mem-btn danger" onClick={() => void decide(w.id, 'dropped')} disabled={busy}>
                      放弃
                    </button>
                  </>
                )}
                {(w.state === 'todo' || w.state === 'doing') && (
                  <button className="mem-btn" onClick={() => void submitReview(w.id)} disabled={busy}>
                    提交验收
                  </button>
                )}
                {w.state === 'review' && (
                  <>
                    <button className="mem-btn" onClick={() => void finish(w.id)} disabled={busy}>
                      通过验收
                    </button>
                    <button className="mem-btn danger" onClick={() => openDetail(w)} disabled={busy}>
                      打回…
                    </button>
                  </>
                )}
                <button
                  className="mem-btn ghost"
                  onClick={() => void toggleHistory(w.id)}
                  disabled={busy || historyLoading === w.id}
                  title="查看这件工单的接受、拒绝、阻塞、收工轨迹"
                >
                  {expandedHistory[w.id] ? '收起轨迹' : '轨迹'}
                </button>
                {expandedHistory[w.id] && (
                  <div className="wb-history">
                    {historyLoading === w.id ? (
                      <span className="wb-history-empty">读取轨迹…</span>
                    ) : !(history[w.id] ?? []).length ? (
                      <span className="wb-history-empty">暂无决策记录</span>
                    ) : (
                      (history[w.id] ?? []).map((d) => (
                        <span className="wb-history-row" key={d.id}>
                          <span>{(names[d.actor] ?? d.actor) || '系统'}</span>
                          <span className="wb-history-arrow">
                            {WORK_LABEL[d.fromState] ?? d.fromState} → {WORK_LABEL[d.toState] ?? d.toState}
                          </span>
                          <span className="wb-history-time">{fmtTime(d.decidedAt)}</span>
                          {d.openAsk && <span className="wb-ask">问：{d.openAsk}</span>}
                        </span>
                      ))
                    )}
                  </div>
                )}
                <span className="mem-hist-meta">最近 {fmtTime(w.updatedAt)}</span>
              </li>
            );
          })}
        </ul>
      )}
      {detail && (
        <div
          className="kb-modal-bg"
          role="dialog"
          aria-modal="true"
          onClick={() => setDetailId(null)}
        >
          <div className="kb-modal" onClick={(e) => e.stopPropagation()}>
            <div className="kb-modal-head">
              <span className={`mem-tag state-${detail.state}`}>
                {WORK_LABEL[detail.state] ?? detail.state}
              </span>
              <b>{detail.title}</b>
              <button className="btn ghost" onClick={() => setDetailId(null)} aria-label="关闭">
                ×
              </button>
            </div>

            <div className="kb-detail-grid">
              <span>项目</span>
              <em>{detail.project || 'main'}</em>
              <span>负责</span>
              <em>{names[detail.ownerAgent] ?? (detail.ownerAgent || '未指派')}</em>
              <span>部门</span>
              <em>{detail.dept || '公司级'}</em>
              <span>到期</span>
              <em>{detail.dueAt ? fmtTime(detail.dueAt).slice(0, 10) : '不限期'}</em>
              <span>最近</span>
              <em>{fmtTime(detail.updatedAt)}</em>
              {detail.openedBy && (
                <>
                  <span>登记</span>
                  <em>{names[detail.openedBy] ?? detail.openedBy}</em>
                </>
              )}
              {detail.closedBy && (
                <>
                  <span>收单</span>
                  <em>{names[detail.closedBy] ?? detail.closedBy}</em>
                </>
              )}
            </div>

            {detail.description && (
              <div className="kb-section">
                <span>说明</span>
                <p>{detail.description}</p>
              </div>
            )}
            {detail.openAsk && (
              <div className="kb-section">
                <span>卡在的问题</span>
                <p>{detail.openAsk}</p>
              </div>
            )}
            {detail.lastReport && (
              <div className="kb-section">
                <span>最近回报</span>
                <p>{detail.lastReport}</p>
              </div>
            )}
            {detail.reviewNote && (
              <div className="kb-section kb-review-note">
                <span>打回意见</span>
                <p>{detail.reviewNote}</p>
              </div>
            )}
            {detail.evidence && detail.evidence.length > 0 && (
              <div className="kb-section">
                <span>桌面动作证据</span>
                {detail.evidence.map((ev, i) => (
                  <p className="field-note" key={`${ev.at ?? 0}-${i}`}>
                    {ev.at ? `${fmtTime(ev.at)} · ` : ''}
                    {ev.action || '桌面动作'} ·{' '}
                    {ev.verdict === 'applied'
                      ? '已生效'
                      : ev.verdict === 'contradicted'
                        ? '未达预期'
                        : '无法确认'}
                    {ev.target ? ` · 目标 ${ev.target}` : ''}
                    {ev.approvedBy ? ' · 本机确认' : ''}
                    {ev.summary ? ` — ${ev.summary}` : ''}
                    {ev.screenshot ? ` · 截图 ${ev.screenshot}` : ''}
                    {ev.irreversible ? ' · 不可撤回' : ''}
                  </p>
                ))}
              </div>
            )}

            <div className="kb-section kb-changes">
              <span>本轮改动</span>
              {changesLoading === detail.id ? (
                <p className="field-note">读取本轮写盘记录…</p>
              ) : !detailChanges ? (
                <p className="field-note">没有改动记录。</p>
              ) : (
                <>
                  {detailChanges.files.length > 0 && (
                    <div className="kb-change-summary">
                      共 {detailChanges.files.length} 个文件 · +{detailChanges.additions} -{detailChanges.deletions}
                      {detailChanges.truncated ? '（内容已截断）' : ''}
                      {detailChanges.revertible
                        ? ' · 可撤回'
                        : detailChanges.files.length > 0
                          ? ' · 部分或全部不可撤回'
                          : ''}
                    </div>
                  )}
                  {detailChanges.notes.map((n, i) => (
                    <p className="field-note" key={i}>
                      {n}
                    </p>
                  ))}
                  {detailChanges.files.length === 0 && detailChanges.notes.length === 0 && (
                    <p className="field-note">本轮没有文件净改动（可能只是对话或只读操作）。</p>
                  )}
                  {detailChanges.files.map((f) => (
                    <details className="kb-change" key={f.path}>
                      <summary>
                        <span className={`kb-change-tag is-${f.status}`}>
                          {CHANGE_LABEL[f.status] ?? f.status}
                        </span>
                        <code>{f.path}</code>
                        <span className="kb-change-stat">
                          +{f.additions} -{f.deletions}
                        </span>
                      </summary>
                      {f.note && <p className="field-note">{f.note}</p>}
                      {f.binary ? (
                        <p className="field-note">二进制文件，仅记录变更。</p>
                      ) : f.diff ? (
                        <pre className="kb-diff">
                          {f.diff.split('\n').map((line, i) => (
                            <div
                              key={i}
                              className={
                                line.startsWith('+')
                                  ? 'kb-diff-add'
                                  : line.startsWith('-')
                                    ? 'kb-diff-del'
                                    : 'kb-diff-ctx'
                              }
                            >
                              {line || ' '}
                            </div>
                          ))}
                        </pre>
                      ) : (
                        <p className="field-note">净内容没有文本差异。</p>
                      )}
                      {f.truncated && <p className="field-note">文件较大，diff 只展示前一部分。</p>}
                    </details>
                  ))}
                  {detail.state === 'review' &&
                    detailChanges.revertible &&
                    detailChanges.files.length > 0 &&
                    detailChanges.runId && (
                      <button
                        className="btn"
                        onClick={() => void revertRun(detail.id, detailChanges.runId)}
                        disabled={revertBusy}
                      >
                        {revertBusy ? '撤回中…' : '撤回本轮改动'}
                      </button>
                    )}
                  {changesMsg && <p className="field-note">{changesMsg}</p>}
                </>
              )}
            </div>

            <div className="kb-actions">
              {detail.state === 'suggested' && (
                <>
                  <button className="btn primary" onClick={() => void decide(detail.id, 'todo')} disabled={busy}>
                    接受
                  </button>
                  <button className="btn" onClick={() => void decide(detail.id, 'dropped')} disabled={busy}>
                    拒绝
                  </button>
                </>
              )}
              {(detail.state === 'blocked' || detail.state === 'waiting_human') && (
                <>
                  <button className="btn primary" onClick={() => void decide(detail.id, 'todo')} disabled={busy}>
                    转待办
                  </button>
                  <button className="btn" onClick={() => void decide(detail.id, 'dropped')} disabled={busy}>
                    放弃
                  </button>
                </>
              )}
              {(detail.state === 'todo' || detail.state === 'doing') && (
                <button className="btn primary" onClick={() => void submitReview(detail.id)} disabled={busy}>
                  提交验收
                </button>
              )}
              {detail.state === 'review' && (
                <div className="kb-review-box">
                  <textarea
                    value={rework}
                    onChange={(e) => setRework(e.target.value)}
                    placeholder="打回意见：要改什么、哪里不过关（必填，会给 Agent 看）"
                    rows={2}
                    maxLength={500}
                  />
                  <div className="kb-review-btns">
                    <button className="btn" onClick={() => void reworkItem(detail.id)} disabled={busy || !rework.trim()}>
                      打回重做
                    </button>
                    <button className="btn primary" onClick={() => void finish(detail.id)} disabled={busy}>
                      通过验收
                    </button>
                  </div>
                </div>
              )}
            </div>

            <div className="kb-replay">
              {detail.createdFromRun ? (
                <button className="btn" onClick={() => void openReplay(detail)} disabled={replayBusy}>
                  {replayBusy ? '读取运行…' : '打开关联会话 / 回放'}
                </button>
              ) : (
                <span className="field-note">手工登记，没有关联的运行记录。</span>
              )}
              {replayMsg && <span className="field-note">{replayMsg}</span>}
            </div>

            <div className="kb-history-box">
              <div className="kb-history-title">决策轨迹</div>
              {historyLoading === detail.id ? (
                <span className="wb-history-empty">读取轨迹…</span>
              ) : !(history[detail.id] ?? []).length ? (
                <span className="wb-history-empty">暂无决策记录</span>
              ) : (
                (history[detail.id] ?? []).map((d) => (
                  <span className="wb-history-row" key={d.id}>
                    <span>{(names[d.actor] ?? d.actor) || '系统'}</span>
                    <span className="wb-history-arrow">
                      {WORK_LABEL[d.fromState] ?? d.fromState} → {WORK_LABEL[d.toState] ?? d.toState}
                    </span>
                    <span className="wb-history-time">{fmtTime(d.decidedAt)}</span>
                    {d.openAsk && <span className="wb-ask">意见：{d.openAsk}</span>}
                  </span>
                ))
              )}
            </div>
          </div>
        </div>
      )}
      <p className="wb-footnote">
        收工只改状态、不删行：历史要能回答"这件事当时做完了吗"。工作项跨轮次保留，tasks 只在一轮里有效。
        Agent 完成后先进入「待验收」，详情里能审阅本轮改动并撤回本轮写盘，确认没问题再点「通过验收」；打回会带着意见回到进行中。
        部门内的单子**只有本部门和主助理看得见**（不带部门的算公司级）；拆解器上下文里只注入公司级那部分。
      </p>
    </>
  );
}

interface UsageDay {
  day: string;
  runs: number;
  tasks: number;
  tokensIn: number;
  tokensOut: number;
  costUsd: number;
}

interface UsageProject {
  project: string;
  runs: number;
  tasks: number;
  tokensIn: number;
  tokensOut: number;
  costUsd: number;
}

interface UsageAccount {
  agent: string;
  name: string;
  department: string;
  tasks: number;
  tokensIn: number;
  tokensOut: number;
  account: string;
}

interface UsageWork {
  id: string;
  title: string;
  state: string;
  project: string;
  ownerAgent: string;
  ownerName: string;
  runs: number;
  tasks: number;
  tokensIn: number;
  tokensOut: number;
  costUsd: number;
}

interface UsageUnattributed {
  runs: number;
  tasks: number;
  tokensIn: number;
  tokensOut: number;
  costUsd: number;
}

/** 用量页：token / 轮次 / 成本，按天、按项目、按账号、按工单各一张。数据来自事件流，不另建账单。 */
function UsagePane() {
  const [days, setDays] = useState(30);
  const [data, setData] = useState<{
    days: UsageDay[];
    projects: UsageProject[];
    byAccount?: UsageAccount[];
    byWork?: UsageWork[];
    unattributed?: UsageUnattributed;
  } | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  const load = useCallback(async (n: number) => {
    setBusy(true);
    setError('');
    try {
      const r = await fetch(`/api/usage?days=${n}`, { cache: 'no-store' });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      setData((await r.json()) as {
        days: UsageDay[];
        projects: UsageProject[];
        byAccount?: UsageAccount[];
        byWork?: UsageWork[];
        unattributed?: UsageUnattributed;
      });
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setData(null);
    } finally {
      setBusy(false);
    }
  }, []);

  useEffect(() => {
    void load(days);
  }, [days, load]);

  const total = (data?.days ?? []).reduce(
    (a, d) => ({
      runs: a.runs + d.runs,
      tasks: a.tasks + d.tasks,
      tin: a.tin + d.tokensIn,
      tout: a.tout + d.tokensOut,
      cost: a.cost + d.costUsd,
    }),
    { runs: 0, tasks: 0, tin: 0, tout: 0, cost: 0 },
  );

  return (
    <>
      <div className="wb-toolbar">
        <select
          value={days}
          onChange={(e) => setDays(Number(e.target.value))}
          title="统计窗口"
        >
          {[7, 14, 30, 90].map((n) => (
            <option key={n} value={n}>
              近 {n} 天
            </option>
          ))}
        </select>
        <button className="mem-btn" onClick={() => void load(days)} disabled={busy}>
          {busy ? '统计中…' : '刷新'}
        </button>
      </div>

      {error && <div className="wb-error">{error}</div>}

      <div className="wb-kpis">
        <div className="wb-kpi">
          <span>轮次</span>
          <b>{total.runs}</b>
          <em>近 {days} 天</em>
        </div>
        <div className="wb-kpi">
          <span>完成任务</span>
          <b>{total.tasks}</b>
          <em>不含被驳回</em>
        </div>
        <div className="wb-kpi">
          <span>输入 token</span>
          <b>{total.tin.toLocaleString()}</b>
          <em>提示词 + 上下文</em>
        </div>
        <div className="wb-kpi">
          <span>输出 token</span>
          <b>{total.tout.toLocaleString()}</b>
          <em>模型产出</em>
        </div>
        <div className="wb-kpi">
          <span>成本</span>
          <b>${total.cost.toFixed(2)}</b>
          <em>按轮次记账</em>
        </div>
      </div>

      <div className="wb-flow-title">按天</div>
      {data && data.days.length === 0 && (
        <p className="field-note">这段时间还没有轮次 —— 或者模型没回 token 用量。</p>
      )}
      {data && data.days.length > 0 && (
        <table className="wb-assets">
          <thead>
            <tr>
              <th>日期</th>
              <th>轮次</th>
              <th>任务</th>
              <th>入 token</th>
              <th>出 token</th>
              <th>成本</th>
            </tr>
          </thead>
          <tbody>
            {data.days.map((d) => (
              <tr key={d.day}>
                <td>{d.day}</td>
                <td>{d.runs}</td>
                <td>{d.tasks}</td>
                <td>{d.tokensIn.toLocaleString()}</td>
                <td>{d.tokensOut.toLocaleString()}</td>
                <td>${d.costUsd.toFixed(2)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}

      <div className="wb-flow-title">按项目</div>
      {data && data.projects.length === 0 && (
        <p className="field-note">还没有任何项目用量。</p>
      )}
      {data && data.projects.length > 0 && (
        <table className="wb-assets">
          <thead>
            <tr>
              <th>项目</th>
              <th>轮次</th>
              <th>任务</th>
              <th>入 token</th>
              <th>出 token</th>
              <th>成本</th>
            </tr>
          </thead>
          <tbody>
            {data.projects.map((p) => (
              <tr key={p.project}>
                <td title={p.project}>{p.project === 'main' ? '主工作区' : p.project.split(/[\\/]/).pop()}</td>
                <td>{p.runs}</td>
                <td>{p.tasks}</td>
                <td>{p.tokensIn.toLocaleString()}</td>
                <td>{p.tokensOut.toLocaleString()}</td>
                <td>${p.costUsd.toFixed(2)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}

      <div className="wb-flow-title">按账号</div>
      {data && (data.byAccount ?? []).length === 0 && (
        <p className="field-note">
          这段时间还没有任务事件。账号与用量要能对上人 —— 先在「部门」页的账号里把 Agent 绑给人。
        </p>
      )}
      {data && (data.byAccount ?? []).length > 0 && (
        <table className="wb-assets">
          <thead>
            <tr>
              <th>人 / 账号</th>
              <th>部门</th>
              <th>执行者</th>
              <th>任务</th>
              <th>入 token</th>
              <th>出 token</th>
            </tr>
          </thead>
          <tbody>
            {(data.byAccount ?? []).map((a) => (
              <tr key={a.agent}>
                <td title={a.account}>
                  {a.name}
                  {a.account ? '' : '（未绑账号）'}
                </td>
                <td>{a.department || '—'}</td>
                <td>{a.agent}</td>
                <td>{a.tasks}</td>
                <td>{a.tokensIn.toLocaleString()}</td>
                <td>{a.tokensOut.toLocaleString()}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}

      <div className="wb-flow-title">按工单</div>
      <p className="field-note">
        只统计通过 work.add 登记或 Agent 提交验收等动作关联到的轮次；一轮同时关联多张工单时成本与 token 按件均摊。
        没登记工单、也没走 work.done 的轮次会留在「未归因」。
      </p>
      {data && (data.byWork ?? []).length === 0 && (
        <p className="field-note">这段时间还没有能归到工单上的轮次。</p>
      )}
      {data && (data.byWork ?? []).length > 0 && (
        <table className="wb-assets">
          <thead>
            <tr>
              <th>工单</th>
              <th>状态</th>
              <th>负责人</th>
              <th>轮次</th>
              <th>入 token</th>
              <th>出 token</th>
              <th>成本</th>
            </tr>
          </thead>
          <tbody>
            {(data.byWork ?? []).map((w) => (
              <tr key={w.id}>
                <td title={`${w.id} · ${w.project === 'main' ? '主工作区' : w.project}`}>
                  {w.title}
                </td>
                <td>{WORK_LABEL[w.state] ?? w.state}</td>
                <td>{w.ownerName || '未指派'}</td>
                <td>{w.runs}</td>
                <td>{w.tokensIn.toLocaleString()}</td>
                <td>{w.tokensOut.toLocaleString()}</td>
                <td>${w.costUsd.toFixed(2)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      {data?.unattributed && data.unattributed.runs > 0 && (
        <p className="field-note">
          未归因：{data.unattributed.runs} 轮 · 入 {data.unattributed.tokensIn.toLocaleString()} / 出{' '}
          {data.unattributed.tokensOut.toLocaleString()} token · ${data.unattributed.costUsd.toFixed(2)}
        </p>
      )}
    </>
  );
}

/** 收件箱页：把挂着的审批、追问、待处理工单和失败定时触发聚到一处。这里只读，操作仍回主会话或工单页。 */
function InboxPane() {
  const [data, setData] = useState<InboxData | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  const load = useCallback(async () => {
    setBusy(true);
    setError('');
    try {
      const r = await fetch('/api/inbox', { cache: 'no-store' });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      setData((await r.json()) as InboxData);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setData(null);
    } finally {
      setBusy(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const groups: { label: string; count: number; children: ReactNode }[] = [
    {
      label: '待审批',
      count: data?.approvals.length ?? 0,
      children: data && data.approvals.length > 0 ? (
        <ul className="inbox-list">
          {data.approvals.map((id) => (
            <li className="inbox-item" key={id}>
              <span className="inbox-id">{id}</span>
              <span className="inbox-note">回到主会话处理这条命令审批</span>
            </li>
          ))}
        </ul>
      ) : (
        <div className="wb-empty">没有挂起的审批。</div>
      ),
    },
    {
      label: '待追问',
      count: data?.clarifications.length ?? 0,
      children: data && data.clarifications.length > 0 ? (
        <ul className="inbox-list">
          {data.clarifications.map((id) => (
            <li className="inbox-item" key={id}>
              <span className="inbox-id">{id}</span>
              <span className="inbox-note">回到主会话回答这条澄清问题</span>
            </li>
          ))}
        </ul>
      ) : (
        <div className="wb-empty">没有等待回答的追问。</div>
      ),
    },
    {
      label: '待处理工单',
      count: data?.work.length ?? 0,
      children: data && data.work.length > 0 ? (
        <ul className="inbox-list">
          {data.work.map((w) => (
            <li className="inbox-item" key={w.id}>
              <div className="inbox-main">
                <b>{w.title || '未命名工单'}</b>
                <span className={`hub-badge ${w.state === 'blocked' ? 'firing-failed' : w.state === 'waiting_human' ? 'firing-pending' : ''}`}>
                  {WORK_LABEL[w.state] ?? w.state}
                </span>
              </div>
              <div className="inbox-meta">
                <span>{w.project || 'main'}</span>
                <span>{w.ownerAgent || '系统'}</span>
                <span>{fmtTime(w.updatedAt)}</span>
              </div>
              {w.openAsk && <div className="wb-ask">问：{w.openAsk}</div>}
            </li>
          ))}
        </ul>
      ) : (
        <div className="wb-empty">没有待接受、阻塞或等人的工单。</div>
      ),
    },
    {
      label: '失败定时触发',
      count: data?.cronFailures.length ?? 0,
      children: data && data.cronFailures.length > 0 ? (
        <ul className="inbox-list">
          {data.cronFailures.map((f) => (
            <li className="inbox-item" key={f.id}>
              <div className="inbox-main">
                <b>定时任务 {f.cronId}</b>
                <span className="hub-badge firing-failed">失败</span>
              </div>
              <div className="inbox-meta">
                <span>计划 {fmtTime(f.plannedAt)}</span>
                <span>触发 {fmtTime(f.firedAt)}</span>
              </div>
              {f.note && <div className="wb-report">{f.note}</div>}
            </li>
          ))}
        </ul>
      ) : (
        <div className="wb-empty">最近没有失败的定时触发。</div>
      ),
    },
  ];

  const unmute = async (body: { project?: string; sessionId?: string }) => {
    await fetch('/api/mute', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ ...body, muted: false }),
    }).catch(() => {});
    void load();
  };

  return (
    <>
      <div className="wb-toolbar">
        <button className="mem-btn" onClick={() => void load()} disabled={busy}>
          {busy ? '读取中…' : '刷新'}
        </button>
        {data && <span className="mem-hist-meta">共 {data.total} 件需要输入</span>}
      </div>

      {error && <div className="wb-error">{error}</div>}

      <div className="wb-kpis">
        <div className="wb-kpi">
          <span>需要输入</span>
          <b>{data?.total ?? 0}</b>
          <em>审批、追问、工单、失败定时（已置顶）</em>
        </div>
        <div className="wb-kpi">
          <span>工作中</span>
          <b>{data?.working?.length ?? 0}</b>
          <em>正在跑的轮次</em>
        </div>
        <div className="wb-kpi">
          <span>已完成</span>
          <b>{data?.done?.length ?? 0}</b>
          <em>最近结束的轮次</em>
        </div>
      </div>

      {((data?.mutedProjects?.length ?? 0) > 0 || (data?.mutedSessions?.length ?? 0) > 0) && (
        <div className="wb-toolbar">
          <span className="mem-hist-meta">已静音：</span>
          {(data?.mutedProjects ?? []).map((p) => (
            <button key={`p-${p}`} className="mem-btn" onClick={() => void unmute({ project: p })} title="点击取消静音">
              项目 {p} ✕
            </button>
          ))}
          {(data?.mutedSessions ?? []).map((s) => (
            <button key={`s-${s}`} className="mem-btn" onClick={() => void unmute({ sessionId: s })} title="点击取消静音">
              会话 {s.slice(0, 8)} ✕
            </button>
          ))}
        </div>
      )}

      <section className="wb-section">
        <div className="wb-section-head">
          <h3>需要输入</h3>
          <span className="wb-hint">{data?.total ?? 0} 件 · 置顶</span>
        </div>
        {groups.map((g) => (
          <div key={g.label} style={{ marginTop: 10 }}>
            <div className="wb-section-head">
              <h4 style={{ margin: 0 }}>{g.label}</h4>
              <span className="wb-hint">{g.count} 件</span>
            </div>
            {g.children}
          </div>
        ))}
      </section>

      <section className="wb-section">
        <div className="wb-section-head">
          <h3>工作中</h3>
          <span className="wb-hint">{data?.working?.length ?? 0} 件</span>
        </div>
        {data && (data.working?.length ?? 0) > 0 ? (
          <ul className="inbox-list">
            {data.working!.map((r) => (
              <li className="inbox-item" key={r.runId}>
                <div className="inbox-main">
                  <b>{r.sessionTitle || '未命名会话'}</b>
                  <span className="hub-badge firing-pending">运行中</span>
                </div>
                <div className="inbox-meta">
                  <span>{r.project || 'main'}</span>
                  <span>{fmtTime(r.startedAt)}</span>
                </div>
              </li>
            ))}
          </ul>
        ) : (
          <div className="wb-empty">当前没有正在跑的轮次。</div>
        )}
      </section>

      <section className="wb-section">
        <div className="wb-section-head">
          <h3>已完成</h3>
          <span className="wb-hint">{data?.done?.length ?? 0} 件</span>
        </div>
        {data && (data.done?.length ?? 0) > 0 ? (
          <ul className="inbox-list">
            {data.done!.map((r) => (
              <li className="inbox-item" key={r.runId}>
                <div className="inbox-main">
                  <b>{r.sessionTitle || '未命名会话'}</b>
                  <span className={`hub-badge ${r.status === 'done' ? 'firing-handled' : 'firing-failed'}`}>
                    {r.status === 'done' ? '完成' : '失败'}
                  </span>
                </div>
                <div className="inbox-meta">
                  <span>{r.project || 'main'}</span>
                  <span>{fmtTime(r.endedAt ?? r.startedAt)}</span>
                </div>
                {r.summary && <div className="wb-report">{r.summary}</div>}
              </li>
            ))}
          </ul>
        ) : (
          <div className="wb-empty">还没有已完成的轮次。</div>
        )}
      </section>

      <p className="wb-footnote">需要输入置顶；工作/完成里的项目或会话可在左侧静音，静音后不再出现在这里，也不计入角标。</p>
    </>
  );
}

function LegacyWorkbenchPage({
  projects: _projects,
  current: _current,
  onOpenSession,
}: {
  projects: string[];
  current: string;
  onOpenSession?: (sessionId: string) => void;
}) {
  const [sel, setSel] = useState(ALL);
  const [data, setData] = useState<DevData | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [ai, setAi] = useState<{ tokens: number; runs: number } | null>(null);
  /** 工作台三页：项目（git 进度）/ 资产（台账当前状态）/ 流水（谁什么时候改了什么） */
  const [page, setPage] = useState<'project' | 'inbox' | 'work' | 'assets' | 'flow' | 'kb' | 'usage'>('project');

  const load = useCallback(async (refresh = false) => {
    setBusy(true);
    setError('');
    try {
      // 默认走后端缓存（45 秒内复用，`.git` 一变就失效）；点「刷新」才强制重读
      const r = await fetch(`/api/dev/progress${refresh ? '?refresh=1' : ''}`, { cache: 'no-store' });
      const d = (await r.json()) as DevData & { error?: string };
      if (!d.ok) throw new Error(d.error || '读不到 git 记录');
      setData(d);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setData(null);
    } finally {
      setBusy(false);
    }
    // AI 用量是附带信息，拿不到就不显示，不拖累主视图。
    try {
      const r2 = await fetch('/api/workbench/all', { cache: 'no-store' });
      const d2 = (await r2.json()) as { ok: boolean; totals?: { tokens: number; runs: number } };
      if (d2.ok && d2.totals) setAi({ tokens: d2.totals.tokens, runs: d2.totals.runs });
    } catch {
      setAi(null);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const picked = useMemo(
    () => (data && sel !== ALL ? data.projects.find((p) => p.path === sel) ?? null : null),
    [data, sel],
  );

  // 选中单个项目时，热力图只算它自己的提交。
  const days = useMemo(() => {
    if (!data) return [] as { d: string; n: number }[];
    if (!picked) return data.days;
    return data.days.map((x) => ({ d: x.d, n: picked.days[x.d] ?? 0 }));
  }, [data, picked]);

  const kpi: (DevTotals & { active7: number }) | null = picked
    ? {
        projects: 1,
        repos: picked.isRepo ? 1 : 0,
        commits7: picked.commits7d,
        commits30: picked.commits30d,
        active7: picked.commits7d > 0 ? 1 : 0,
        dirty: picked.dirty,
        insertions30: picked.insertions30d,
        deletions30: picked.deletions30d,
      }
    : data
      ? data.totals
      : null;

  const tabBar = (
    <div className="wb-tabs" role="tablist">
      {(
        [
          ['project', '项目'],
          ['inbox', '收件箱'],
          ['work', '工单'],
          ['assets', '资产'],
          ['flow', '流水'],
          ['kb', '知识库'],
          ['usage', '用量'],
        ] as ['project' | 'inbox' | 'work' | 'assets' | 'flow' | 'kb' | 'usage', string][]
      ).map(([k, label]) => (
        <button
          key={k}
          role="tab"
          aria-selected={page === k}
          className={page === k ? 'cur' : ''}
          onClick={() => setPage(k)}
        >
          {label}
        </button>
      ))}
    </div>
  );

  if (page === 'inbox') {
    return (
      <div className="wb">
        {tabBar}
        <InboxPane />
      </div>
    );
  }
  if (page === 'work') {
    return (
      <div className="wb">
        {tabBar}
        <WorkPane onOpenSession={onOpenSession} />
      </div>
    );
  }
  if (page === 'assets') {
    return (
      <div className="wb">
        {tabBar}
        <AssetPane />
      </div>
    );
  }
  if (page === 'flow') {
    return (
      <div className="wb">
        {tabBar}
        <FlowPane />
      </div>
    );
  }
  if (page === 'kb') {
    return (
      <div className="wb">
        {tabBar}
        <KbPane />
      </div>
    );
  }
  if (page === 'usage') {
    return (
      <div className="wb">
        {tabBar}
        <UsagePane />
      </div>
    );
  }

  return (
    <div className="wb">
      {tabBar}
      <div className="wb-top">
        <div className="wb-proj">
          <label htmlFor="wb-project">项目</label>
          <select
            id="wb-project"
            value={sel}
            onChange={(e) => setSel(e.target.value)}
            disabled={busy}
          >
            <option value={ALL}>全部项目</option>
            {(data?.projects ?? []).map((p) => (
              <option key={p.path} value={p.path}>
                {p.name}
              </option>
            ))}
          </select>
        </div>
        <button className="wb-refresh" onClick={() => void load(true)} disabled={busy}>
          {busy ? '读 git…' : '刷新'}
        </button>
      </div>

      {error && <div className="wb-error">{error}</div>}

      {kpi && (
        <div className="wb-kpis">
          <div className="wb-kpi">
            <span>项目</span>
            <b>{kpi.projects}</b>
            <em>{kpi.repos} 个 git 仓库</em>
          </div>
          <div className="wb-kpi">
            <span>近 7 天提交</span>
            <b>{kpi.commits7}</b>
            <em>近 30 天 {kpi.commits30}</em>
          </div>
          <div className="wb-kpi">
            <span>{picked ? '连续活跃' : '7 天内动过的项目'}</span>
            <b>{picked ? `${picked.streak} 天` : kpi.active7}</b>
            <em>{picked ? `近 30 天活跃 ${picked.activeDays30d} 天` : '有提交就算动过'}</em>
          </div>
          <div className="wb-kpi">
            <span>未提交改动</span>
            <b>{kpi.dirty}</b>
            <em>{picked ? `净增 ${picked.insertions30d} / 删 ${picked.deletions30d} 行` : '全项目合计'}</em>
          </div>
        </div>
      )}

      {data && (
        <section className="wb-section">
          <div className="wb-section-head">
            <h3>{picked ? `${picked.name} 的提交热力图` : '全部项目提交热力图'}</h3>
            <span className="wb-hint">近 26 周 · 一格一天</span>
          </div>
          <Heatmap days={days} />
        </section>
      )}

      {data && (
        <section className="wb-section">
          <div className="wb-section-head">
            <h3>各项目进度</h3>
            <span className="wb-hint">点一行看这个项目</span>
          </div>
          {data.projects.length === 0 ? (
            <div className="wb-empty">
              没找到 git 项目。在「设置 → 助手」里配置开发根目录，或确认目录仍然存在。
            </div>
          ) : (
            <div className="wb-table wb-projlist">
              <div className="wb-tr wb-th">
                <span>项目</span>
                <span>分支</span>
                <span>近 30 天提交</span>
                <span>活跃天</span>
                <span>未提交</span>
                <span>最近提交</span>
              </div>
              {data.projects.map((p) => (
                <div
                  className={`wb-tr wb-projrow${p.isRepo ? '' : ' off'}`}
                  key={p.path}
                  onClick={() => setSel(p.path === sel ? ALL : p.path)}
                  title={p.path}
                >
                  <span className="wb-projname">{p.name}</span>
                  <span className="wb-branch">
                    {p.isRepo ? p.branch || 'HEAD' : '不是 git 仓库'}
                    {p.isRepo && p.dirty > 0 && <i className="wb-dirty" title="有未提交改动" />}
                  </span>
                  <span className="wb-rate">
                    <b>{p.commits30d}</b>
                    <i className="wb-mini-track">
                      <u
                        style={{
                          width: `${pct(
                            p.commits30d,
                            Math.max(1, ...data.projects.map((x) => x.commits30d)),
                          )}%`,
                        }}
                      />
                    </i>
                    <em>共 {p.commitsTotal}</em>
                  </span>
                  <span>{p.activeDays30d}</span>
                  <span>{p.dirty || '—'}</span>
                  <span className="wb-last">
                    {p.lastCommitAt ? fmtTime(p.lastCommitAt) : '—'}
                    {p.lastSubject ? ` · ${p.lastSubject}` : ''}
                  </span>
                </div>
              ))}
            </div>
          )}
          <p className="wb-footnote">
            数字全部来自 `git log` / `git status`，只读，不 add 不 commit。
            「近 30 天」按提交日期算，「净增」是 numstat 的增删合计。
          </p>
        </section>
      )}

      {ai && (
        <p className="wb-footnote">
          AI 侧用量（含主会话，单独统计）：{fmtCount(ai.tokens)} token · {ai.runs} 轮次。
        </p>
      )}

      {!data && !error && busy && <div className="wb-empty">正在读 git…</div>}
    </div>
  );
}


const KIND_TITLE: Record<HubKind, string> = {
  workbench: '工作台',
  skills: '技能',
  cron: '定时任务',
  mcp: 'MCP',
  plugins: '插件',
  sleep: '睡眠',
};

const KIND_NOTE: Record<HubKind, string> = {
  workbench:
    '工作交接台：先看需要你拍板的事，再看工单、项目进度和资料。审批、追问、验收都在一块屏里完成。',
  skills:
    '所有项目共享同一份技能目录；每轮由主 Agent 按项目和当前需求挑要用的几条，不复制技能。草稿先审再上线。',
  cron: '到点后台自动提交一句话，走的还是普通对话链路，会留下会话和轮次。',
  mcp: '连接器统一放这里：本机 stdio 服务器配置，测试会真的启动进程、initialize、tools/list。',
  plugins: '扩展包是本地清单：声明会用到哪些内置工具，可启停；不负责连接器。',
  sleep:
    '你离开一段时间后，它会把今天的对话与任务过一遍，写一页日记、顺手固化几条长期事实和经验；只在真正空闲时动手。',
};

function fmtTime(ms: number | null): string {
  if (!ms) return '还没跑过';
  const d = new Date(ms);
  return `${d.getMonth() + 1}-${d.getDate()} ${String(d.getHours()).padStart(2, '0')}:${String(
    d.getMinutes(),
  ).padStart(2, '0')}`;
}

export function HubDialog({
  kind,
  projects,
  project,
  onClose,
  onOpenSession,
  onAskCommit,
}: {
  kind: HubKind;
  projects: string[];
  /** 当前项目。工作台默认看它，但页内可切换。 */
  project: string;
  onClose: () => void;
  onOpenSession?: (sessionId: string) => void;
  /** 把「对某条 git 提交的询问」发到主会话；由 App 接上现有发送与排队链路。 */
  onAskCommit?: (text: string, projectPath: string) => void | Promise<void>;
}) {
  return (
    <section
      className="hub-inline"
      role="region"
      aria-label={KIND_TITLE[kind]}
    >
      <div className="hub-panel">
        <div className="hub-head">
          <div>
            <b>{KIND_TITLE[kind]}</b>
            <span>{KIND_NOTE[kind]}</span>
          </div>
          <button className="hub-close" onClick={onClose} aria-label="关闭">
            ×
          </button>
        </div>
        <div className={`hub-body${kind === 'workbench' ? ' hub-body-wb' : ''}`}>
          {kind === 'workbench' && (
            <WorkbenchPage
              projects={projects}
              current={project}
              onOpenSession={onOpenSession}
              onAskCommit={onAskCommit}
              renderResource={(k) =>
                k === 'assets' ? (
                  <AssetPane />
                ) : k === 'flow' ? (
                  <FlowPane />
                ) : k === 'kb' ? (
                  <KbPane />
                ) : (
                  <UsagePane />
                )
              }
            />
          )}
          {kind === 'skills' && <SkillsPage projects={projects} />}
          {kind === 'cron' && <CronPage projects={projects} onOpenSession={onOpenSession} />}
          {kind === 'mcp' && <McpPage />}
          {kind === 'plugins' && <PluginsPage />}
          {kind === 'sleep' && <SleepPage />}
        </div>
      </div>
    </section>
  );
}

function SkillsPage({ projects }: { projects: string[] }) {
  const [skills, setSkills] = useState<Skill[]>([]);
  const [busy, setBusy] = useState('');
  const [msg, setMsg] = useState('');
  const [openId, setOpenId] = useState<string | null>(null);
  const [confirmId, setConfirmId] = useState<string | null>(null);
  const [q, setQ] = useState('');
  const [collection, setCollection] = useState('all');

  const collections = useMemo(() => {
    const names = skills.map((s) => s.title.split(' · ')[0] || '其他');
    return Array.from(new Set(names)).sort((a, b) => a.localeCompare(b, 'zh'));
  }, [skills]);

  const shown = useMemo(() => {
    const needle = q.trim().toLowerCase();
    const live = (s: Skill) => s.status === 'active' || s.status === 'pinned';
    return skills
      .filter((s) => {
        const group = s.title.split(' · ')[0] || '其他';
        if (collection !== 'all' && group !== collection) return false;
        if (!needle) return true;
        return `${s.title}\n${s.summary ?? ''}`.toLowerCase().includes(needle);
      })
      .sort((a, b) => {
        const d = Number(live(b)) - Number(live(a));
        return d || a.title.localeCompare(b.title, 'zh');
      });
  }, [skills, q, collection]);

  const load = useCallback(async () => {
    try {
      const r = await fetch('/api/skills', { cache: 'no-store' });
      const d = (await r.json()) as { skills?: Skill[] };
      setSkills(d.skills ?? []);
    } catch {
      setMsg('技能列表加载失败');
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const act = async (id: string, action: 'promote' | 'demote' | 'archive') => {
    setBusy(id + action);
    try {
      const r = await fetch(`/api/skills/${encodeURIComponent(id)}/${action}`, { method: 'POST' });
      const d = (await r.json()) as { error?: string };
      if (!r.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setMsg('状态已更新');
      await load();
    } catch (e) {
      setMsg(`操作失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setBusy('');
    }
  };

  const tidy = async () => {
    setBusy('tidy');
    try {
      const r = await fetch('/api/skills/tidy', { method: 'POST' });
      const d = (await r.json()) as { error?: string; merged?: number };
      if (!r.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setMsg(`已整理${typeof d.merged === 'number' ? `，合并 ${d.merged} 组` : ''}`);
      await load();
    } catch (e) {
      setMsg(`整理失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setBusy('');
    }
  };

  const setPaused = async (s: Skill) => {
    setBusy(s.id + 'pause');
    try {
      const r = await fetch(`/api/skills/${encodeURIComponent(s.id)}/pause`, { method: 'POST' });
      const d = (await r.json()) as { error?: string; paused?: boolean };
      if (!r.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setMsg(d.paused ? '已暂停：每轮召回不再注入这条技能' : '已重新启用');
      await load();
    } catch (e) {
      setMsg(`操作失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setBusy('');
    }
  };

  const setScope = async (s: Skill, project: string) => {
    setBusy(s.id + 'scope');
    try {
      const r = await fetch(`/api/skills/${encodeURIComponent(s.id)}/scope`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ project }),
      });
      const d = (await r.json()) as { error?: string };
      if (!r.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setMsg(project ? `作用域已改为项目 ${project}` : '作用域已改为全局');
      await load();
    } catch (e) {
      setMsg(`操作失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setBusy('');
    }
  };

  return (
    <>
      <div className="hub-toolbar hub-toolbar-skills">
        <div className="hub-filters">
          <input
            className="hub-search"
            placeholder="搜索技能名或用途"
            value={q}
            onChange={(e) => setQ(e.target.value)}
          />
          <select className="hub-select" value={collection} onChange={(e) => setCollection(e.target.value)}>
            <option value="all">全部分类</option>
            {collections.map((c) => (
              <option key={c} value={c}>{c}</option>
            ))}
          </select>
        </div>
        <span>{shown.length} / {skills.length} 个技能</span>
        <button className="btn ghost" disabled={busy === 'tidy'} onClick={() => void tidy()}>
          {busy === 'tidy' ? '整理中…' : '立即整理同主题'}
        </button>
      </div>
      {msg && <div className="hub-msg">{msg}</div>}
      {skills.length === 0 && <div className="hub-empty">还没有沉淀过技能。</div>}
      {skills.length > 0 && shown.length === 0 && <div className="hub-empty">没有匹配的技能。</div>}
      <ul className="hub-list">
        {shown.map((s) => {
          const live = s.status === 'active' || s.status === 'pinned';
          return (
            <li className="hub-card" key={s.id}>
              <div className="hub-card-top">
                <b>{s.title || '未命名技能'}</b>
                <span className={`hub-badge ${live ? 'ok' : 'draft'}`}>
                  {s.status === 'pinned' ? '置顶' : live ? '已上线' : '草稿'}
                </span>
                <span className="hub-badge scope">
                  {s.project === 'global' ? '全局技能' : `项目 ${s.project || 'main'}`}
                </span>
                {s.paused && <span className="hub-badge draft">已暂停</span>}
                {s.successRate != null && (
                  <span className="hub-rate">成功率 {Math.round(s.successRate)}%</span>
                )}
              </div>
              <div className="hub-meta">
                命中 {s.hits} · 采用 {s.used} · 未采用 {s.unused}
              </div>
              {s.summary && <div className="hub-skill-summary">{s.summary}</div>}
              <div className="hub-actions">
                <button className="btn ghost" onClick={() => setOpenId(openId === s.id ? null : s.id)}>
                  {openId === s.id ? '收起正文' : '查看正文'}
                </button>
                <button
                  className="btn ghost"
                  disabled={busy === s.id + (live ? 'demote' : 'promote')}
                  onClick={() => void act(s.id, live ? 'demote' : 'promote')}
                >
                  {live ? '转草稿' : '上线'}
                </button>
                <button
                  className="btn ghost"
                  disabled={busy === s.id + 'pause'}
                  onClick={() => void setPaused(s)}
                  title="暂停后每轮召回不再注入这条技能；条目保留，可随时重新启用"
                >
                  {s.paused ? '启用' : '暂停'}
                </button>
                <select
                  className="hub-select"
                  value={s.project === 'global' || !s.project ? '' : s.project}
                  disabled={busy === s.id + 'scope'}
                  onChange={(e) => void setScope(s, e.target.value)}
                  title="项目级技能只在对应工作区召回；全局技能所有项目可用"
                >
                  <option value="">全局</option>
                  {projects
                    .filter((p) => p && p !== 'global')
                    .map((p) => (
                      <option key={p} value={p}>
                        项目 {p}
                      </option>
                    ))}
                </select>
                {confirmId === s.id ? (
                  <button className="btn ghost danger" onClick={() => void act(s.id, 'archive')}>
                    确认归档
                  </button>
                ) : (
                  <button className="btn ghost" onClick={() => setConfirmId(s.id)}>
                    归档
                  </button>
                )}
              </div>
              {openId === s.id && <div className="hub-skill-body">{s.body}</div>}
            </li>
          );
        })}
      </ul>
    </>
  );
}

type Mode = 'daily' | 'weekly' | 'hours' | 'minutes' | 'custom';

function buildCron(mode: Mode, at: string, every: number, weekday: number, custom: string): string {
  if (mode === 'custom') return custom.trim();
  const [h, m] = at.split(':').map((x) => Number(x) || 0);
  if (mode === 'daily') return `${m} ${h} * * *`;
  if (mode === 'weekly') return `${m} ${h} * * ${weekday}`;
  if (mode === 'hours') return `0 */${Math.max(1, every)} * * *`;
  return `*/${Math.max(1, every)} * * * *`;
}

function CronPage({
  projects,
  onOpenSession,
}: {
  projects: string[];
  onOpenSession?: (sessionId: string) => void;
}) {
  const [tasks, setTasks] = useState<CronTask[]>([]);
  const [firings, setFirings] = useState<CronFiring[]>([]);
  const [msg, setMsg] = useState('');
  const [title, setTitle] = useState('');
  const [prompt, setPrompt] = useState('');
  const [project, setProject] = useState('main');
  const [timeoutSecs, setTimeoutSecs] = useState(600);
  const [mode, setMode] = useState<Mode>('daily');
  const [at, setAt] = useState('08:30');
  const [every, setEvery] = useState(2);
  const [weekday, setWeekday] = useState(1);
  const [custom, setCustom] = useState('0 9 * * *');
  const [confirmId, setConfirmId] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const [taskRes, firingRes] = await Promise.all([
        fetch('/api/cron', { cache: 'no-store' }),
        fetch('/api/cron/firings?limit=50', { cache: 'no-store' }),
      ]);
      const td = (await taskRes.json()) as { tasks?: CronTask[] };
      const fd = (await firingRes.json()) as { firings?: CronFiring[] };
      setTasks(td.tasks ?? []);
      setFirings(fd.firings ?? []);
    } catch {
      setMsg('定时任务加载失败');
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const expression = useMemo(
    () => buildCron(mode, at, every, weekday, custom),
    [mode, at, every, weekday, custom],
  );

  const create = async () => {
    if (!prompt.trim()) {
      setMsg('任务内容不能为空');
      return;
    }
    try {
      const r = await fetch('/api/cron', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          title: title.trim() || project,
          prompt: prompt.trim(),
          project,
          cron: expression,
          timezone: 'local',
          timeout_secs: timeoutSecs,
        }),
      });
      const d = (await r.json()) as { ok?: boolean; error?: string };
      if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setTitle('');
      setPrompt('');
      setMsg('已创建');
      await load();
    } catch (e) {
      setMsg(`创建失败：${String((e as Error)?.message ?? e)}`);
    }
  };

  const toggle = async (t: CronTask) => {
    try {
      await fetch(`/api/cron/${encodeURIComponent(t.id)}`, {
        method: 'PATCH',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ enabled: !t.enabled }),
      });
      await load();
    } catch {
      setMsg('启停失败');
    }
  };

  const remove = async (id: string) => {
    try {
      await fetch(`/api/cron/${encodeURIComponent(id)}`, { method: 'DELETE' });
      setConfirmId(null);
      await load();
    } catch {
      setMsg('删除失败');
    }
  };

  const runNow = async (t: CronTask) => {
    setMsg('');
    try {
      const r = await fetch(`/api/cron/${encodeURIComponent(t.id)}/run`, { method: 'POST' });
      const d = (await r.json()) as { ok?: boolean; error?: string; sessionId?: string };
      if (!r.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setMsg(d.sessionId ? `已立即运行，会话 ${d.sessionId.slice(0, 8)}…` : '已立即运行');
      await load();
    } catch (e) {
      setMsg(`立即运行失败：${String((e as Error)?.message ?? e)}`);
    }
  };

  const latestByCron = new Map(firings.map((f) => [f.cronId, f]));
  const FIRING_LABEL: Record<string, string> = {
    pending: '等待触发',
    handled: '已提交',
    failed: '失败',
    skipped: '跳过',
    coalesced: '合并',
    timeout: '超时中止',
  };

  return (
    <>
      <div className="hub-form">
        <input
          className="hub-input"
          placeholder="任务名（可空）"
          value={title}
          onChange={(e) => setTitle(e.target.value)}
        />
        <textarea
          className="hub-input hub-textarea"
          placeholder="到点要让助手做什么，例如：查上海天气并提醒我带伞"
          value={prompt}
          onChange={(e) => setPrompt(e.target.value)}
        />
        <div className="hub-form-row">
          <label>
            工作区
            <select value={project} onChange={(e) => setProject(e.target.value)}>
              {['main', ...projects.filter((p) => p !== 'main')].map((p) => (
                <option value={p} key={p}>
                  {p === 'main' ? 'main · 主工作区' : p}
                </option>
              ))}
            </select>
          </label>
          <label>
            频率
            <select value={mode} onChange={(e) => setMode(e.target.value as Mode)}>
              <option value="daily">每天</option>
              <option value="weekly">每周</option>
              <option value="hours">每隔 N 小时</option>
              <option value="minutes">每隔 N 分钟</option>
              <option value="custom">自定义 cron</option>
            </select>
          </label>
          {(mode === 'daily' || mode === 'weekly') && (
            <label>
              时间
              <input type="time" value={at} onChange={(e) => setAt(e.target.value)} />
            </label>
          )}
          {mode === 'weekly' && (
            <label>
              星期
              <select value={weekday} onChange={(e) => setWeekday(Number(e.target.value))}>
                {['周日', '周一', '周二', '周三', '周四', '周五', '周六'].map((d, i) => (
                  <option value={i} key={d}>
                    {d}
                  </option>
                ))}
              </select>
            </label>
          )}
          {(mode === 'hours' || mode === 'minutes') && (
            <label>
              间隔
              <input
                type="number"
                min={1}
                max={mode === 'minutes' ? 59 : 23}
                value={every}
                onChange={(e) => setEvery(Number(e.target.value))}
              />
            </label>
          )}
          <label>
            单次超时（秒）
            <input
              type="number"
              min={30}
              max={7200}
              value={timeoutSecs}
              title="一次触发最长跑多久，超过自动中止并记失败；默认 600 秒"
              onChange={(e) => setTimeoutSecs(Number(e.target.value) || 600)}
            />
          </label>
        </div>
        {mode === 'custom' && (
          <input
            className="hub-input"
            value={custom}
            onChange={(e) => setCustom(e.target.value)}
            placeholder="分 时 日 月 周，例如 0 9 * * *"
          />
        )}
        <div className="hub-form-foot">
          <span className="hub-cron">{expression}</span>
          <button className="btn primary" onClick={() => void create()}>
            创建任务
          </button>
        </div>
      </div>
      {msg && <div className="hub-msg">{msg}</div>}
      {tasks.length === 0 && <div className="hub-empty">还没有定时任务。</div>}
      <ul className="hub-list">
        {tasks.map((t) => (
          <li className="hub-card" key={t.id}>
            <div className="hub-card-top">
              <b>{t.title}</b>
              <span className={`hub-badge ${t.enabled ? 'ok' : 'draft'}`}>
                {t.enabled ? '启用' : '停用'}
              </span>
              <span className="hub-cron">{t.cron}</span>
            </div>
            <div className="hub-meta">
              {t.project} · 时区 {t.timezone || 'local'} · 超时 {t.timeoutSecs ?? 600}s · 上次 {fmtTime(t.lastRunAt)}
              {latestByCron.get(t.id) && (
                <span className={`hub-badge firing-${latestByCron.get(t.id)!.state}`}>
                  {FIRING_LABEL[latestByCron.get(t.id)!.state] ?? latestByCron.get(t.id)!.state}
                </span>
              )}
            </div>
            {latestByCron.get(t.id)?.note ? (
              <div className="wb-report">{latestByCron.get(t.id)!.note}</div>
            ) : null}
            <div className="hub-skill-body">{t.prompt}</div>
            <div className="hub-actions">
              <button className="btn ghost" onClick={() => void toggle(t)}>
                {t.enabled ? '停用' : '启用'}
              </button>
              <button
                className="btn ghost"
                onClick={() => void runNow(t)}
                title="不等时间表，现在就提交这一次"
              >
                立即运行
              </button>
              {confirmId === t.id ? (
                <button className="btn ghost danger" onClick={() => void remove(t.id)}>
                  确认删除
                </button>
              ) : (
                <button
                  className="btn ghost"
                  onClick={() => setConfirmId(t.id)}
                  title="只删任务；会话与触发历史保留"
                >
                  删除
                </button>
              )}
            </div>
          </li>
        ))}
      </ul>

      <div className="wb-section-head" style={{ marginTop: 16 }}>
        <h3>触发记录</h3>
        <span className="wb-hint">
          最近 {Math.min(20, firings.length)} / {firings.length} 条 · 删除任务不删历史
        </span>
      </div>
      {firings.length === 0 ? (
        <div className="hub-empty">还没有触发记录。</div>
      ) : (
        <ul className="inbox-list">
          {firings.slice(0, 20).map((f) => (
            <li className="inbox-item" key={f.id}>
              <div className="inbox-main">
                <b>{tasks.find((t) => t.id === f.cronId)?.title || `任务 ${f.cronId.slice(0, 8)}`}</b>
                <span className={`hub-badge firing-${f.state}`}>
                  {FIRING_LABEL[f.state] ?? f.state}
                </span>
                {f.trigger && <span className="inbox-note">触发：{f.trigger}</span>}
                {f.sessionId && onOpenSession && (
                  <button className="mem-btn" onClick={() => onOpenSession(f.sessionId!)}>
                    打开会话
                  </button>
                )}
              </div>
              <div className="inbox-meta">
                <span>计划 {fmtTime(f.plannedAt)}</span>
                <span>触发 {fmtTime(f.firedAt)}</span>
              </div>
              {f.note && <div className="wb-report">{f.note}</div>}
            </li>
          ))}
        </ul>
      )}
    </>
  );
}

function McpPage() {
  const [servers, setServers] = useState<McpServer[]>([]);
  const [name, setName] = useState('');
  const [desc, setDesc] = useState('');
  const [transport, setTransport] = useState('stdio');
  const [command, setCommand] = useState('');
  const [args, setArgs] = useState('');
  const [cwd, setCwd] = useState('');
  const [url, setUrl] = useState('');
  const [envText, setEnvText] = useState('');
  const [headersText, setHeadersText] = useState('');
  const [risk, setRisk] = useState('external');
  const [msg, setMsg] = useState('');
  const [testing, setTesting] = useState('');
  const [tools, setTools] = useState<Record<string, string[]>>({});
  const [confirmId, setConfirmId] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const r = await fetch('/api/mcp', { cache: 'no-store' });
      const d = (await r.json()) as { servers?: McpServer[] };
      setServers(d.servers ?? []);
    } catch {
      setMsg('MCP 列表加载失败');
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const parsePairs = (text: string) => {
    const out: Record<string, string> = {};
    for (const line of text.split('\n')) {
      const i = line.indexOf('=');
      if (i > 0) out[line.slice(0, i).trim()] = line.slice(i + 1).trim();
    }
    return out;
  };

  const create = async () => {
    if (!name.trim()) {
      setMsg('名称不能为空');
      return;
    }
    if (transport === 'stdio' && !command.trim()) {
      setMsg('stdio 服务器需要命令');
      return;
    }
    if (transport === 'http' && !url.trim()) {
      setMsg('HTTP 服务器需要 URL');
      return;
    }
    try {
      const r = await fetch('/api/mcp', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          name: name.trim(),
          description: desc.trim(),
          transport,
          command: transport === 'stdio' ? command.trim() : '',
          args: args
            .split('\n')
            .map((s) => s.trim())
            .filter(Boolean),
          cwd: cwd.trim() || null,
          url: transport === 'http' ? url.trim() : null,
          env: parsePairs(envText),
          headers: parsePairs(headersText),
          risk,
          enabled: true,
        }),
      });
      const d = (await r.json()) as { ok?: boolean; error?: string };
      if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setName('');
      setDesc('');
      setCommand('');
      setArgs('');
      setCwd('');
      setUrl('');
      setEnvText('');
      setHeadersText('');
      setMsg('已添加');
      await load();
    } catch (e) {
      setMsg(`添加失败：${String((e as Error)?.message ?? e)}`);
    }
  };

  const test = async (server: McpServer) => {
    setTesting(server.name);
    setMsg('');
    try {
      const r = await fetch(`/api/mcp/${encodeURIComponent(server.name)}/test`, { method: 'POST' });
      const d = (await r.json()) as {
        ok?: boolean;
        error?: string;
        serverInfo?: { name?: string; version?: string };
        tools?: { name: string }[];
      };
      if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      const list = (d.tools ?? []).map((t) => t.name);
      setTools((cur) => ({ ...cur, [server.name]: list }));
      setMsg(
        `连接成功${d.serverInfo?.name ? `：${d.serverInfo.name}` : ''}${
          d.serverInfo?.version ? ` v${d.serverInfo.version}` : ''
        }，发现 ${list.length} 个工具`,
      );
      await load();
    } catch (e) {
      setMsg(`连接失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setTesting('');
    }
  };

  const toggle = async (s: McpServer) => {
    try {
      await fetch(`/api/mcp/${encodeURIComponent(s.name)}`, {
        method: 'PATCH',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ enabled: !s.enabled }),
      });
      await load();
    } catch {
      setMsg('启停失败');
    }
  };

  const remove = async (n: string) => {
    try {
      await fetch(`/api/mcp/${encodeURIComponent(n)}`, { method: 'DELETE' });
      setConfirmId(null);
      await load();
    } catch {
      setMsg('删除失败');
    }
  };

  return (
    <>
      <div className="hub-section-title">连接器 / MCP 服务器</div>
      <div className="hub-meta">
        MCP 目录全局共享；项目在能力配置里选择启用哪些。列表里的工具数来自最近一次测试/刷新。
      </div>
      <div className="hub-form">
        <div className="hub-form-row">
          <label>
            名称
            <input className="hub-input" value={name} onChange={(e) => setName(e.target.value)} />
          </label>
          <label>
            传输
            <select className="hub-input" value={transport} onChange={(e) => setTransport(e.target.value)}>
              <option value="stdio">stdio</option>
              <option value="http">HTTP</option>
            </select>
          </label>
        </div>
        <label>
          说明
          <input className="hub-input" value={desc} onChange={(e) => setDesc(e.target.value)} />
        </label>
        {transport === 'stdio' ? (
          <>
            <label>
              命令
              <input
                className="hub-input"
                value={command}
                onChange={(e) => setCommand(e.target.value)}
                placeholder="npx / uvx / 绝对路径"
              />
            </label>
            <label>
              参数（每行一个）
              <textarea
                className="hub-input hub-textarea short"
                value={args}
                onChange={(e) => setArgs(e.target.value)}
                placeholder="-y\n@modelcontextprotocol/server-filesystem\nC:\Users\you\projects"
              />
            </label>
            <div className="hub-form-row">
              <label>
                工作目录
                <input className="hub-input" value={cwd} onChange={(e) => setCwd(e.target.value)} />
              </label>
              <label>
                风险
                <select className="hub-input" value={risk} onChange={(e) => setRisk(e.target.value)}>
                  <option value="read">只读，不弹审批</option>
                  <option value="local_write">本地写入</option>
                  <option value="external">外部副作用</option>
                </select>
              </label>
            </div>
            <label>
              环境变量（每行 KEY=VALUE）
              <textarea
                className="hub-input hub-textarea short"
                value={envText}
                onChange={(e) => setEnvText(e.target.value)}
              />
            </label>
          </>
        ) : (
          <>
            <label>
              URL
              <input
                className="hub-input"
                value={url}
                onChange={(e) => setUrl(e.target.value)}
                placeholder="http://127.0.0.1:8000/mcp"
              />
            </label>
            <label>
              请求头（每行 KEY=VALUE）
              <textarea
                className="hub-input hub-textarea short"
                value={headersText}
                onChange={(e) => setHeadersText(e.target.value)}
              />
            </label>
            <label>
              风险
              <select className="hub-input" value={risk} onChange={(e) => setRisk(e.target.value)}>
                <option value="read">只读，不弹审批</option>
                <option value="local_write">本地写入</option>
                <option value="external">外部副作用</option>
              </select>
            </label>
          </>
        )}
        <div className="hub-form-foot">
          <span className="hub-meta">不会自动安装依赖；密钥不要写进说明，放环境变量或请求头</span>
          <button className="btn primary" onClick={() => void create()}>
            添加服务器
          </button>
        </div>
      </div>
      {msg && <div className="hub-msg">{msg}</div>}
      {servers.length === 0 && <div className="hub-empty">还没有配置 MCP 服务器。</div>}
      <ul className="hub-list">
        {servers.map((s) => (
          <li className="hub-card" key={s.name}>
            <div className="hub-card-top">
              <b>{s.name}</b>
              <span className={`hub-badge ${s.enabled ? 'ok' : 'draft'}`}>
                {s.status || (s.enabled ? '已启用' : '已停用')}
              </span>
            </div>
            {s.description && <div className="hub-meta">{s.description}</div>}
            <div className="hub-meta">
              {s.transport} · {s.family || '未分类'} · {s.source || '本地'} · 工具 {s.toolsCount}
            </div>
            <div className="hub-meta">
              {s.transport === 'http' ? s.url : `${s.command} ${s.args.join(' ')}`}
            </div>
            {s.disabled_reason && <div className="hub-meta">不可用：{s.disabled_reason}</div>}
            {tools[s.name]?.length ? (
              <div className="hub-meta">工具：{tools[s.name].join('、')}</div>
            ) : null}
            <div className="hub-actions">
              <button
                className="btn ghost"
                disabled={testing === s.name}
                onClick={() => void test(s)}
              >
                {testing === s.name ? '连接中…' : '测试/刷新'}
              </button>
              <button className="btn ghost" onClick={() => void toggle(s)}>
                {s.enabled ? '停用' : '启用'}
              </button>
              {confirmId === s.name ? (
                <button className="btn ghost danger" onClick={() => void remove(s.name)}>
                  确认删除
                </button>
              ) : (
                <button className="btn ghost" onClick={() => setConfirmId(s.name)}>
                  删除
                </button>
              )}
            </div>
          </li>
        ))}
      </ul>
    </>
  );
}

type Plugin = {
  id: string;
  name: string;
  version: string;
  description: string;
  enabled: boolean;
  tools: string[];
  skills: string[];
};

function PluginsPage() {
  const [plugins, setPlugins] = useState<Plugin[]>([]);
  const [tools, setTools] = useState<ToolInfo[]>([]);
  const [msg, setMsg] = useState('');
  const [showForm, setShowForm] = useState(false);
  const [name, setName] = useState('');
  const [desc, setDesc] = useState('');
  const [picked, setPicked] = useState<string[]>([]);
  const [confirmId, setConfirmId] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const [p, t] = await Promise.all([
        fetch('/api/plugins', { cache: 'no-store' }).then((r) => r.json()),
        fetch('/api/tools', { cache: 'no-store' }).then((r) => r.json()),
      ]);
      setPlugins((p as { plugins?: Plugin[] }).plugins ?? []);
      setTools((t as { tools?: ToolInfo[] }).tools ?? []);
    } catch {
      setMsg('插件列表加载失败');
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const create = async () => {
    if (!name.trim()) {
      setMsg('插件名不能为空');
      return;
    }
    try {
      const r = await fetch('/api/plugins', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          name: name.trim(),
          description: desc.trim(),
          tools: picked,
        }),
      });
      const d = (await r.json()) as { ok?: boolean; error?: string };
      if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setName('');
      setDesc('');
      setPicked([]);
      setShowForm(false);
      setMsg('扩展包已添加');
      await load();
    } catch (e) {
      setMsg(`添加失败：${String((e as Error)?.message ?? e)}`);
    }
  };

  const toggle = async (p: Plugin) => {
    try {
      await fetch(`/api/plugins/${encodeURIComponent(p.id)}`, {
        method: 'PATCH',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ enabled: !p.enabled }),
      });
      await load();
    } catch {
      setMsg('启停失败');
    }
  };

  const remove = async (id: string) => {
    try {
      await fetch(`/api/plugins/${encodeURIComponent(id)}`, { method: 'DELETE' });
      setConfirmId(null);
      await load();
    } catch {
      setMsg('删除失败');
    }
  };

  return (
    <>
      <div className="hub-section-title">扩展包（本地清单，可启停）</div>
      <div className="hub-toolbar">
        <span>{plugins.length} 个扩展包</span>
        <button className="btn ghost" onClick={() => setShowForm((v) => !v)}>
          {showForm ? '收起' : '新建扩展包'}
        </button>
      </div>
      {showForm && (
        <div className="hub-form">
          <input
            className="hub-input"
            placeholder="扩展包名称，例如「天气增强」"
            value={name}
            onChange={(e) => setName(e.target.value)}
          />
          <input
            className="hub-input"
            placeholder="一句话说明（可空）"
            value={desc}
            onChange={(e) => setDesc(e.target.value)}
          />
          <div className="hub-meta">声明会用到哪些内置工具（只在相关任务命中时才会补进来）</div>
          <div className="hub-check-grid">
            {tools.map((t) => (
              <label key={t.name} className="hub-check">
                <input
                  type="checkbox"
                  checked={picked.includes(t.name)}
                  onChange={(e) =>
                    setPicked((cur) =>
                      e.target.checked ? [...cur, t.name] : cur.filter((x) => x !== t.name),
                    )
                  }
                />
                <span>
                  {t.label || t.name}
                  <em>{t.name}</em>
                </span>
              </label>
            ))}
          </div>
          <div className="hub-form-foot">
            <span />
            <button className="btn primary" onClick={() => void create()}>
              保存扩展包
            </button>
          </div>
        </div>
      )}
      {msg && <div className="hub-msg">{msg}</div>}
      {plugins.length === 0 && <div className="hub-empty">还没有扩展包。扩展包只声明工具，不执行任意脚本。</div>}
      <ul className="hub-list">
        {plugins.map((p) => (
          <li className="hub-card" key={p.id}>
            <div className="hub-card-top">
              <b>{p.name}</b>
              <span className={`hub-badge ${p.enabled ? 'ok' : 'draft'}`}>
                {p.enabled ? '已启用' : '已停用'}
              </span>
              <span className="hub-meta">v{p.version}</span>
            </div>
            {p.description && <div className="hub-meta">{p.description}</div>}
            <div className="hub-meta">
              工具：{p.tools.length ? p.tools.join('、') : '未声明'}
            </div>
            <div className="hub-actions">
              <button className="btn ghost" onClick={() => void toggle(p)}>
                {p.enabled ? '停用' : '启用'}
              </button>
              {confirmId === p.id ? (
                <button className="btn ghost danger" onClick={() => void remove(p.id)}>
                  确认删除
                </button>
              ) : (
                <button className="btn ghost" onClick={() => setConfirmId(p.id)}>
                  删除
                </button>
              )}
            </div>
          </li>
        ))}
      </ul>
    </>
  );
}

/* ------------------------------------------------------------------ *
 * 睡眠：空闲复盘
 * ------------------------------------------------------------------ */

type SleepDiary = { date: string; path: string; bytes: number; mtime: number };

type SleepInfo = {
  ok?: boolean;
  error?: string;
  enabled: boolean;
  idleMinutes: number;
  running: boolean;
  idleMs: number;
  lastAt: number;
  lastDay: string;
  lastDiary: string;
  lastFacts: number;
  lastLessons: number;
  lastError?: string | null;
  today: { date: string; weekday: string; window?: string; turns: number; failed: number };
  diaries: SleepDiary[];
};

function fmtClock(ms: number): string {
  if (!ms) return '还没复盘过';
  const d = new Date(ms);
  return `${d.getMonth() + 1}-${d.getDate()} ${String(d.getHours()).padStart(2, '0')}:${String(
    d.getMinutes(),
  ).padStart(2, '0')}`;
}

function fmtIdle(ms: number): string {
  const m = Math.floor(ms / 60000);
  if (m < 1) return '不到 1 分钟';
  if (m < 60) return `${m} 分钟`;
  return `${Math.floor(m / 60)} 小时 ${m % 60} 分钟`;
}

function SleepPage() {
  const [info, setInfo] = useState<SleepInfo | null>(null);
  const [err, setErr] = useState('');
  const [busy, setBusy] = useState('');
  const [idleDraft, setIdleDraft] = useState('');
  const [msg, setMsg] = useState('');
  const [peek, setPeek] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const r = await fetch('/api/sleep', { cache: 'no-store' });
      const d = (await r.json()) as SleepInfo;
      if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setInfo(d);
      setIdleDraft((v) => v || String(d.idleMinutes));
      setErr('');
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    }
  }, []);

  useEffect(() => {
    void load();
    // 复盘是后台异步的：页面开着的时候每 10 秒看一眼状态，
    // 不然点完「现在复盘」要手动刷新才看得到结果。
    const t = setInterval(() => void load(), 10_000);
    return () => clearInterval(t);
  }, [load]);

  const patch = async (body: Record<string, unknown>, label: string) => {
    setBusy(label);
    setMsg('');
    try {
      const r = await fetch('/api/sleep/config', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(body),
      });
      const d = (await r.json()) as { ok?: boolean; error?: string };
      if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      await load();
      setMsg('已保存');
    } catch (e) {
      setMsg(`保存失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setBusy('');
    }
  };

  const runNow = async (lookbackDays?: number) => {
    setBusy('run');
    setMsg('');
    try {
      const r = await fetch('/api/sleep/run', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(lookbackDays ? { lookbackDays } : {}),
      });
      const d = (await r.json()) as { ok?: boolean; error?: string };
      if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      setMsg('开始复盘了，整理完这里会自己更新');
      await load();
    } catch (e) {
      setMsg(`没能开始：${String((e as Error)?.message ?? e)}`);
    } finally {
      setBusy('');
    }
  };

  if (!info) {
    return (
      <div className="sleep-page">
        <p className="hub-empty">{err ? `状态读不到：${err}` : '读取睡眠状态…'}</p>
      </div>
    );
  }

  return (
    <div className="sleep-page">
      <div className="sleep-grid">
        <div className="sleep-card">
          <span className="sleep-k">上次复盘</span>
          <b>{fmtClock(info.lastAt)}</b>
          <em>
            {info.lastAt
              ? `事实 ${info.lastFacts} 条 · 经验 ${info.lastLessons} 条`
              : '还没有复盘记录'}
          </em>
        </div>
        <div className="sleep-card">
          <span className="sleep-k">待整理窗口（{info.today.weekday}）</span>
          <b>{info.today.turns} 轮对话</b>
          <em>
            {info.today.window || info.today.date}
            {info.today.failed ? ` · ${info.today.failed} 轮没完成` : ''}
          </em>
        </div>
        <div className="sleep-card">
          <span className="sleep-k">现在空闲</span>
          <b>{fmtIdle(info.idleMs)}</b>
          <em>
            门槛 {info.idleMinutes} 分钟{info.running ? ' · 正在整理' : ''}
          </em>
        </div>
      </div>

      <div className="sleep-controls">
        <label className="sleep-toggle">
          <input
            type="checkbox"
            checked={info.enabled}
            disabled={busy === 'toggle'}
            onChange={(e) => void patch({ enabled: e.target.checked }, 'toggle')}
          />
          <span>空闲时自动复盘</span>
        </label>

        <label className="sleep-idle">
          <span>空闲门槛</span>
          <input
            type="number"
            min={3}
            max={720}
            value={idleDraft}
            onChange={(e) => setIdleDraft(e.target.value)}
          />
          <span>分钟</span>
          <button
            className="btn ghost"
            disabled={busy === 'idle'}
            onClick={() => void patch({ idleMinutes: Number(idleDraft) }, 'idle')}
          >
            保存
          </button>
        </label>

        <button className="btn" disabled={busy === 'run' || info.running} onClick={() => void runNow()}>
          {info.running ? '正在整理…' : '现在复盘'}
        </button>
        <button
          className="btn ghost"
          disabled={busy === 'run' || info.running}
          onClick={() => void runNow(7)}
          title="按时间回看最近 7 天，用来补升级前漏掉的间隔期；不会删除任何记忆或会话"
        >
          补整最近 7 天
        </button>
      </div>

      {(msg || info.lastError) && (
        <p className={`sleep-note ${info.lastError ? 'bad' : ''}`}>{msg || info.lastError}</p>
      )}

      {info.lastDiary && (
        <p className="sleep-last">
          上次写下的日记：<code>{info.lastDiary}</code>
          <button className="btn ghost" onClick={() => setPeek(info.lastDiary)}>
            打开
          </button>
        </p>
      )}

      <div className="ctx-head ctx-head-gap">
        <b>日记</b>
        <span>{info.diaries.length} 篇</span>
      </div>
      {info.diaries.length === 0 ? (
        <p className="hub-empty">还没有日记。等它空闲时整理一次，或点上面的「现在复盘」。</p>
      ) : (
        <ul className="sleep-diaries">
          {info.diaries.map((d) => (
            <li key={d.path}>
              <button onClick={() => setPeek(d.path)}>
                <b>{d.date}</b>
                <em>{(d.bytes / 1024).toFixed(1)} KB</em>
              </button>
            </li>
          ))}
        </ul>
      )}

      {peek && <FilePeek path={peek} onClose={() => setPeek(null)} onChanged={() => void load()} />}
    </div>
  );
}

