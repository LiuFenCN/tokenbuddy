/**
 * 工作台 v2：一个对象（工单）+ 三个镜头（需要我 / 全部工单 / 项目与资料）。
 *
 * 设计取舍：
 * - 默认看「需要我」：审批、追问、待验收、待接受、阻塞、失败定时触发，按需要人介入排序；
 * - 收件箱里的审批/追问能就地处理，工单能直接进右栏详情；
 * - 左栏是视图 + 项目 + 资料，不再把七个报表页签平铺；
 * - 项目进度、资产、流水、知识库、用量继续复用原有面板，不另造数据源。
 */
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react';
import { sendApproval, sendClarify } from './ws';

const ALL = '__all';

/* ================================================================== *
 * 类型
 * ================================================================== */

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

interface WorkItem {
  id: string;
  project: string;
  title: string;
  state: string;
  ownerAgent: string;
  dept?: string;
  progress?: number;
  dueAt?: number | null;
  updatedAt: number;
  openedBy?: string;
  closedBy?: string;
  description?: string;
  source?: string;
  taskKey?: string;
  continuityKey?: string;
  openAsk?: string;
  lastReport?: string;
  reviewNote?: string;
  createdFromRun?: string | null;
  permissionSnapshot?: string;
  modelSnapshot?: string;
  acceptedAt?: number | null;
  decidedAt?: number | null;
  evidence?: WorkEvidence[];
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

interface ApprovalItem {
  id: string;
  kind?: string;
  risk?: string;
  title: string;
  detail?: string;
  taskId?: string | null;
  agentId?: string;
  toolName?: string | null;
}

interface ClarifyItem {
  id: string;
  question: string;
  hint?: string | null;
  options?: string[];
  taskId?: string | null;
  agentId?: string;
}

interface InboxCronFailure {
  id: string;
  cronId: string;
  plannedAt: number;
  firedAt: number | null;
  note: string;
  sessionId?: string | null;
  project?: string;
}

interface InboxRun {
  runId: string;
  sessionId: string;
  sessionTitle: string;
  project: string;
  status: string;
  summary: string;
  startedAt: number;
  endedAt: number | null;
}

interface InboxWork {
  id: string;
  title: string;
  state: string;
  ownerAgent: string;
  project: string;
  openAsk: string;
  reviewNote?: string;
  description?: string;
  dueAt?: number | null;
  createdFromRun?: string | null;
  evidenceCount?: number;
  updatedAt: number;
}

interface InboxData {
  total: number;
  approvals: string[];
  clarifications: string[];
  approvalItems?: ApprovalItem[];
  clarifyItems?: ClarifyItem[];
  work: InboxWork[];
  cronFailures: InboxCronFailure[];
  working?: InboxRun[];
  done?: InboxRun[];
  mutedProjects?: string[];
  mutedSessions?: string[];
}

type ViewKey =
  | 'attention'
  | 'open'
  | 'doing'
  | 'review'
  | 'blocked'
  | 'all'
  | 'projects'
  | 'assets'
  | 'flow'
  | 'kb'
  | 'usage';

type ResourceKey = 'assets' | 'flow' | 'kb' | 'usage';
type AttentionKind = 'approval' | 'clarify' | 'cron';
type AttentionSel = { kind: AttentionKind; id: string } | null;

type AttentionQueueItem =
  | { kind: 'approval'; key: string; item: ApprovalItem }
  | { kind: 'clarify'; key: string; item: ClarifyItem }
  | { kind: 'work'; key: string; item: WorkItem }
  | { kind: 'cron'; key: string; item: InboxCronFailure };

/* ================================================================== *
 * 小工具
 * ================================================================== */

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

const OPEN_STATES = ['suggested', 'todo', 'doing', 'review', 'blocked', 'waiting_human'];
const ATTENTION_WORK_STATES = ['suggested', 'review', 'blocked', 'waiting_human'];

const RISK_LABEL: Record<string, string> = {
  read: '只读',
  local_write: '本机写入',
  external_side_effect: '外部副作用',
};

const CHANGE_LABEL: Record<string, string> = {
  added: '新增',
  modified: '修改',
  deleted: '删除',
  unknown: '未知',
};

function fmtTime(ms: number | null | undefined): string {
  if (!ms) return '—';
  const d = new Date(ms);
  return `${d.getMonth() + 1}-${d.getDate()} ${String(d.getHours()).padStart(2, '0')}:${String(
    d.getMinutes(),
  ).padStart(2, '0')}`;
}

function fmtCount(n: number): string {
  if (n >= 100_000_000) return `${(n / 100_000_000).toFixed(1)} 亿`;
  if (n >= 10_000) return `${(n / 10_000).toFixed(1)} 万`;
  return n.toLocaleString('zh-CN');
}

function pct(a: number, b: number): number {
  if (!b) return 0;
  return Math.max(0, Math.min(100, (a / b) * 100));
}

function projectOf(w: WorkItem): string {
  return (w.project || 'main').trim() || 'main';
}

function stateLabel(state: string): string {
  return WORK_LABEL[state] ?? state;
}

function stateTone(state: string): string {
  if (state === 'review') return 'is-review';
  if (state === 'blocked' || state === 'waiting_human') return 'is-blocked';
  if (state === 'suggested') return 'is-suggested';
  if (state === 'doing') return 'is-doing';
  if (state === 'done') return 'is-done';
  return '';
}

function riskLabel(risk?: string): string {
  return RISK_LABEL[risk ?? ''] ?? risk ?? '未知';
}

function shortId(id: string): string {
  return id.replace(/^wi_/, '').replace(/^apv_/, 'A·').replace(/^ask_/, 'Q·').slice(0, 10);
}

/* ================================================================== *
 * 工作台入口
 * ================================================================== */

export function WorkbenchPage({
  projects,
  current,
  onOpenSession,
  onAskCommit,
  renderResource,
}: {
  projects: string[];
  current: string;
  onOpenSession?: (sessionId: string) => void;
  onAskCommit?: (text: string, projectPath: string) => void | Promise<void>;
  renderResource: (kind: ResourceKey) => ReactNode;
}) {
  const [view, setView] = useState<ViewKey>('attention');
  const [scope, setScope] = useState<string>(current || ALL);
  const [layout, setLayout] = useState<'list' | 'board'>('list');
  const [search, setSearch] = useState('');
  const [workItems, setWorkItems] = useState<WorkItem[]>([]);
  const [workBusy, setWorkBusy] = useState(false);
  const [workError, setWorkError] = useState('');
  const [inbox, setInbox] = useState<InboxData | null>(null);
  const [inboxBusy, setInboxBusy] = useState(false);
  const [inboxError, setInboxError] = useState('');
  const [names, setNames] = useState<Record<string, string>>({
    owner: '董事长',
    main: '主助理',
  });
  const [selWorkId, setSelWorkId] = useState<string | null>(null);
  const [selAttention, setSelAttention] = useState<AttentionSel>(null);

  const loadWork = useCallback(async () => {
    setWorkBusy(true);
    setWorkError('');
    try {
      const r = await fetch('/api/work?limit=200', { cache: 'no-store' });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      const d = (await r.json()) as { items?: WorkItem[] };
      setWorkItems(d.items ?? []);
    } catch (e) {
      setWorkError(e instanceof Error ? e.message : String(e));
      setWorkItems([]);
    } finally {
      setWorkBusy(false);
    }
  }, []);

  const loadInbox = useCallback(async () => {
    setInboxBusy(true);
    setInboxError('');
    try {
      const r = await fetch('/api/inbox', { cache: 'no-store' });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      setInbox((await r.json()) as InboxData);
    } catch (e) {
      setInboxError(e instanceof Error ? e.message : String(e));
      setInbox(null);
    } finally {
      setInboxBusy(false);
    }
  }, []);

  const reloadAll = useCallback(async () => {
    await Promise.all([loadWork(), loadInbox()]);
  }, [loadWork, loadInbox]);

  useEffect(() => {
    void loadWork();
    void loadInbox();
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
  }, [loadWork, loadInbox]);

  useEffect(() => {
    if (view === 'attention') void loadInbox();
  }, [view, loadInbox]);

  const projectNames = useMemo(() => {
    const set = new Set<string>();
    for (const p of projects) if (p.trim()) set.add(p.trim());
    for (const w of workItems) set.add(projectOf(w));
    return Array.from(set).sort((a, b) => a.localeCompare(b));
  }, [projects, workItems]);

  const scoped = useMemo(
    () => (scope === ALL ? workItems : workItems.filter((w) => projectOf(w) === scope)),
    [workItems, scope],
  );

  const mutedProjects = inbox?.mutedProjects ?? [];

  const openItems = useMemo(
    () => scoped.filter((w) => OPEN_STATES.includes(w.state)),
    [scoped],
  );
  const doingItems = useMemo(() => scoped.filter((w) => w.state === 'doing'), [scoped]);
  const reviewItems = useMemo(() => scoped.filter((w) => w.state === 'review'), [scoped]);
  const blockedItems = useMemo(
    () => scoped.filter((w) => w.state === 'blocked' || w.state === 'waiting_human'),
    [scoped],
  );

  const approvalItems = useMemo<ApprovalItem[]>(() => {
    if (inbox?.approvalItems) return inbox.approvalItems;
    return (inbox?.approvals ?? []).map((id) => ({ id, title: `命令审批 ${id}` }));
  }, [inbox]);

  const clarifyItems = useMemo<ClarifyItem[]>(() => {
    if (inbox?.clarifyItems) return inbox.clarifyItems;
    return (inbox?.clarifications ?? []).map((id) => ({ id, question: `等待回答的追问 ${id}` }));
  }, [inbox]);

  const cronFailures = useMemo(
    () =>
      (inbox?.cronFailures ?? []).filter(
        (f) =>
          (scope === ALL || (f.project || 'main') === scope) &&
          !mutedProjects.includes(f.project || ''),
      ),
    [inbox, scope, mutedProjects],
  );

  const attentionWork = useMemo(
    () =>
      scoped
        .filter((w) => ATTENTION_WORK_STATES.includes(w.state))
        .filter((w) => !mutedProjects.includes(projectOf(w)))
        .sort((a, b) => {
          const order: Record<string, number> = {
            review: 0,
            suggested: 1,
            blocked: 2,
            waiting_human: 3,
          };
          const d = (order[a.state] ?? 9) - (order[b.state] ?? 9);
          return d !== 0 ? d : b.updatedAt - a.updatedAt;
        }),
    [scoped, mutedProjects],
  );

  const attentionCount =
    approvalItems.length + clarifyItems.length + attentionWork.length + cronFailures.length;

  const queue = useMemo<AttentionQueueItem[]>(() => {
    const q: AttentionQueueItem[] = [];
    for (const item of approvalItems) {
      q.push({ kind: 'approval', key: `approval:${item.id}`, item });
    }
    for (const item of clarifyItems) {
      q.push({ kind: 'clarify', key: `clarify:${item.id}`, item });
    }
    for (const item of attentionWork) {
      q.push({ kind: 'work', key: `work:${item.id}`, item });
    }
    for (const item of cronFailures) {
      q.push({ kind: 'cron', key: `cron:${item.id}`, item });
    }
    return q;
  }, [approvalItems, clarifyItems, attentionWork, cronFailures]);

  const selectedWork = useMemo(() => {
    if (!selWorkId) return null;
    const hit = workItems.find((w) => w.id === selWorkId);
    if (hit) return hit;
    const inInbox = (inbox?.work ?? []).find((w) => w.id === selWorkId);
    if (!inInbox) return null;
    return {
      id: inInbox.id,
      project: inInbox.project,
      title: inInbox.title,
      state: inInbox.state,
      ownerAgent: inInbox.ownerAgent,
      openAsk: inInbox.openAsk,
      reviewNote: inInbox.reviewNote,
      description: inInbox.description,
      dueAt: inInbox.dueAt,
      createdFromRun: inInbox.createdFromRun,
      updatedAt: inInbox.updatedAt,
      evidence: [],
    } as WorkItem;
  }, [selWorkId, workItems, inbox]);

  const selectedApproval = useMemo(
    () =>
      selAttention?.kind === 'approval'
        ? approvalItems.find((x) => x.id === selAttention.id) ?? null
        : null,
    [selAttention, approvalItems],
  );
  const selectedClarify = useMemo(
    () =>
      selAttention?.kind === 'clarify'
        ? clarifyItems.find((x) => x.id === selAttention.id) ?? null
        : null,
    [selAttention, clarifyItems],
  );
  const selectedCron = useMemo(
    () =>
      selAttention?.kind === 'cron'
        ? cronFailures.find((x) => x.id === selAttention.id) ?? null
        : null,
    [selAttention, cronFailures],
  );

  // 选中的事项被处理后从数据里消失，右栏跟着收起，避免展示幽灵条目。
  useEffect(() => {
    if (selAttention?.kind === 'approval' && inbox && !selectedApproval) {
      setSelAttention(null);
    }
    if (selAttention?.kind === 'clarify' && inbox && !selectedClarify) {
      setSelAttention(null);
    }
    if (selAttention?.kind === 'cron' && inbox && !selectedCron) {
      setSelAttention(null);
    }
  }, [selAttention, inbox, selectedApproval, selectedClarify, selectedCron]);

  const selectWork = (w: WorkItem) => {
    setSelWorkId(w.id);
    setSelAttention(null);
  };
  const selectAttention = (kind: AttentionKind, id: string) => {
    setSelAttention({ kind, id });
    setSelWorkId(null);
  };

  const viewItemList = useMemo(() => {
    let list: WorkItem[];
    if (view === 'open') list = openItems;
    else if (view === 'doing') list = doingItems;
    else if (view === 'review') list = reviewItems;
    else if (view === 'blocked') list = blockedItems;
    else list = scoped;
    const q = search.trim().toLowerCase();
    if (!q) return list;
    return list.filter((w) =>
      `${w.title} ${w.description ?? ''} ${w.id} ${w.project ?? ''} ${w.ownerAgent ?? ''}`
        .toLowerCase()
        .includes(q),
    );
  }, [view, openItems, doingItems, reviewItems, blockedItems, scoped, search]);

  const isWorkView =
    view === 'attention' ||
    view === 'open' ||
    view === 'doing' ||
    view === 'review' ||
    view === 'blocked' ||
    view === 'all';

  const viewMeta: Record<string, { title: string; note: string }> = {
    attention: { title: '需要我', note: '审批、追问、待验收、待接受、阻塞、失败定时 — 先处理这些' },
    open: { title: '未完成', note: '待接受 + 待办 + 在做 + 待验收 + 阻塞' },
    doing: { title: '进行中', note: 'Agent 正在推进的工单' },
    review: { title: '待验收', note: '通过了才算完成；打回会带意见回到进行中' },
    blocked: { title: '阻塞 / 等人', note: '卡在问题或等外部输入' },
    all: { title: '全部工单', note: '跨项目的完整工单列表' },
  };

  return (
    <div className="wbn">
      <aside className="wbn-side">
        <div className="wbn-side-scroll">
          <div className="wbn-side-label">工作</div>
          <WorkbenchNav
            icon="●"
            label="需要我"
            count={attentionCount}
            active={view === 'attention'}
            hot={attentionCount > 0}
            onClick={() => setView('attention')}
          />
          <WorkbenchNav
            icon="○"
            label="未完成"
            count={openItems.length}
            active={view === 'open'}
            onClick={() => setView('open')}
          />
          <WorkbenchNav
            icon="▸"
            label="进行中"
            count={doingItems.length}
            active={view === 'doing'}
            onClick={() => setView('doing')}
          />
          <WorkbenchNav
            icon="✓"
            label="待验收"
            count={reviewItems.length}
            active={view === 'review'}
            onClick={() => setView('review')}
          />
          <WorkbenchNav
            icon="!"
            label="阻塞 / 等人"
            count={blockedItems.length}
            active={view === 'blocked'}
            onClick={() => setView('blocked')}
          />
          <WorkbenchNav
            icon="≡"
            label="全部工单"
            count={scoped.length}
            active={view === 'all'}
            onClick={() => setView('all')}
          />

          <div className="wbn-side-label">项目</div>
          <ProjectNavButton
            name="全部项目"
            active={view === 'projects' && scope === ALL}
            onClick={() => {
              setScope(ALL);
              setView('projects');
            }}
          />
          {projectNames.map((p) => (
            <ProjectNavButton
              key={p}
              name={p}
              active={view === 'projects' && scope === p}
              count={workItems.filter((w) => projectOf(w) === p && OPEN_STATES.includes(w.state)).length}
              onClick={() => {
                setScope(p);
                setView('projects');
              }}
            />
          ))}

          <div className="wbn-side-label">资料与记录</div>
          <WorkbenchNav
            icon="▢"
            label="资产"
            active={view === 'assets'}
            onClick={() => setView('assets')}
          />
          <WorkbenchNav
            icon="≋"
            label="流水"
            active={view === 'flow'}
            onClick={() => setView('flow')}
          />
          <WorkbenchNav
            icon="◇"
            label="知识库"
            active={view === 'kb'}
            onClick={() => setView('kb')}
          />
          <WorkbenchNav
            icon="◔"
            label="用量"
            active={view === 'usage'}
            onClick={() => setView('usage')}
          />
        </div>
        <p className="wbn-side-foot">需要你拍板的事排在最前；报表和档案放在下面。</p>
      </aside>

      <section className="wbn-main">
        {view === 'projects' ? (
          <ProjectProgressPane
            projects={projectNames}
            scope={scope}
            onScope={setScope}
            workItems={workItems}
            onReload={reloadAll}
            onOpenWork={(w) => {
              setView('all');
              setScope(projectOf(w));
              selectWork(w);
            }}
            onAttentionFor={(p) => {
              setScope(p);
              setView('attention');
            }}
            onAskCommit={onAskCommit}
          />
        ) : isWorkView ? (
          <div className="wbn-work">
            <header className="wbn-top">
              <div className="wbn-title">
                <h2>{viewMeta[view]?.title ?? '工作台'}</h2>
                <p>{viewMeta[view]?.note}</p>
              </div>
              <div className="wbn-top-actions">
                <label className="wbn-scope">
                  <span>项目</span>
                  <select
                    value={scope}
                    onChange={(e) => setScope(e.target.value)}
                    aria-label="按项目筛选"
                  >
                    <option value={ALL}>全部项目</option>
                    {projectNames.map((p) => (
                      <option key={p} value={p}>
                        {p}
                      </option>
                    ))}
                  </select>
                </label>
                <button
                  className="mem-btn"
                  onClick={() => void reloadAll()}
                  disabled={workBusy || inboxBusy}
                >
                  {workBusy || inboxBusy ? '刷新中…' : '刷新'}
                </button>
              </div>
            </header>

            {(workError || inboxError) && (
              <div className="wb-error">{workError || inboxError}</div>
            )}

            <div className="wbn-split">
              <div className="wbn-middle">
                {view === 'attention' ? (
                  <AttentionList
                    queue={queue}
                    selectedWorkId={selWorkId}
                    selectedAttention={selAttention}
                    names={names}
                    busy={inboxBusy}
                    onSelectWork={selectWork}
                    onSelectAttention={selectAttention}
                    onRefresh={() => void loadInbox()}
                  />
                ) : (
                  <>
                    <div className="wbn-toolbar">
                      <input
                        className="wbn-search"
                        value={search}
                        onChange={(e) => setSearch(e.target.value)}
                        placeholder="搜工单标题、编号、项目或负责人"
                        aria-label="搜索工单"
                      />
                      <div className="wb-view-toggle" role="tablist" aria-label="工单视图">
                        <button
                          role="tab"
                          aria-selected={layout === 'list'}
                          className={layout === 'list' ? 'cur' : ''}
                          onClick={() => setLayout('list')}
                        >
                          列表
                        </button>
                        <button
                          role="tab"
                          aria-selected={layout === 'board'}
                          className={layout === 'board' ? 'cur' : ''}
                          onClick={() => setLayout('board')}
                        >
                          看板
                        </button>
                      </div>
                    </div>
                    {layout === 'board' ? (
                      <WorkBoard
                        items={viewItemList}
                        names={names}
                        selectedId={selWorkId}
                        onSelect={selectWork}
                      />
                    ) : (
                      <WorkList
                        items={viewItemList}
                        names={names}
                        selectedId={selWorkId}
                        onSelect={selectWork}
                        empty={
                          view === 'review'
                            ? '没有等你验收的工单。'
                            : view === 'blocked'
                              ? '没有阻塞或等人的工单。'
                              : '这个视图里还没有工单。'
                        }
                      />
                    )}
                  </>
                )}
              </div>

              <aside className="wbn-detail" aria-label="选中事项详情">
                {selectedWork ? (
                  <WorkDetailPane
                    item={selectedWork}
                    names={names}
                    onReload={reloadAll}
                    onOpenSession={onOpenSession}
                  />
                ) : selectedApproval ? (
                  <ApprovalDetail
                    item={selectedApproval}
                    onDone={async () => {
                      setSelAttention(null);
                      await reloadAll();
                    }}
                  />
                ) : selectedClarify ? (
                  <ClarifyDetail
                    item={selectedClarify}
                    onDone={async () => {
                      setSelAttention(null);
                      await reloadAll();
                    }}
                  />
                ) : selectedCron ? (
                  <CronDetail
                    item={selectedCron}
                    onOpenSession={onOpenSession}
                    onRefresh={() => void reloadAll()}
                  />
                ) : (
                  <DetailPlaceholder
                    view={view}
                    attentionCount={attentionCount}
                    reviewCount={reviewItems.length}
                    doingCount={doingItems.length}
                  />
                )}
              </aside>
            </div>
          </div>
        ) : (
          <div className="wbn-resource">
            <header className="wbn-top wbn-resource-head">
              <div className="wbn-title">
                <h2>
                  {view === 'assets'
                    ? '资产'
                    : view === 'flow'
                      ? '流水'
                      : view === 'kb'
                        ? '知识库'
                        : '用量'}
                </h2>
                <p>资料与记录：继承项目上下文，不再和「需要我」抢首屏。</p>
              </div>
              <div className="wbn-top-actions">
                <label className="wbn-scope">
                  <span>项目</span>
                  <select
                    value={scope}
                    onChange={(e) => setScope(e.target.value)}
                    aria-label="项目上下文"
                  >
                    <option value={ALL}>全部项目</option>
                    {projectNames.map((p) => (
                      <option key={p} value={p}>
                        {p}
                      </option>
                    ))}
                  </select>
                </label>
              </div>
            </header>
            <div className="wb wbn-legacy">
              {renderResource(view as ResourceKey)}
            </div>
          </div>
        )}
      </section>
    </div>
  );
}

function WorkbenchNav({
  icon,
  label,
  count,
  active,
  hot,
  onClick,
}: {
  icon: string;
  label: string;
  count?: number;
  active: boolean;
  hot?: boolean;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      className={`wbn-nav-item${active ? ' cur' : ''}${hot ? ' hot' : ''}`}
      onClick={onClick}
      aria-current={active ? 'page' : undefined}
    >
      <span className="wbn-nav-ico" aria-hidden="true">
        {icon}
      </span>
      <span className="wbn-nav-label">{label}</span>
      {typeof count === 'number' && count > 0 && (
        <span className={`wbn-nav-count${hot ? ' hot' : ''}`}>{count > 99 ? '99+' : count}</span>
      )}
    </button>
  );
}

function ProjectNavButton({
  name,
  count,
  active,
  onClick,
}: {
  name: string;
  count?: number;
  active: boolean;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      className={`wbn-nav-item wbn-nav-proj${active ? ' cur' : ''}`}
      onClick={onClick}
      title={name}
    >
      <span className="wbn-nav-ico" aria-hidden="true">
        ▸
      </span>
      <span className="wbn-nav-label">{name}</span>
      {typeof count === 'number' && count > 0 && <span className="wbn-nav-count">{count}</span>}
    </button>
  );
}

/* ================================================================== *
 * 需要我：统一队列
 * ================================================================== */

function AttentionList({
  queue,
  selectedWorkId,
  selectedAttention,
  names,
  busy,
  onSelectWork,
  onSelectAttention,
  onRefresh,
}: {
  queue: AttentionQueueItem[];
  selectedWorkId: string | null;
  selectedAttention: AttentionSel;
  names: Record<string, string>;
  busy: boolean;
  onSelectWork: (w: WorkItem) => void;
  onSelectAttention: (kind: AttentionKind, id: string) => void;
  onRefresh: () => void;
}) {
  return (
    <div className="wbn-queue">
      <div className="wbn-queue-head">
        <span>
          {queue.length === 0 ? '现在没有需要你处理的事' : `${queue.length} 件事需要你介入`}
        </span>
        <button className="mem-btn ghost" onClick={onRefresh} disabled={busy}>
          {busy ? '刷新中…' : '刷新'}
        </button>
      </div>
      {queue.length === 0 ? (
        <div className="wbn-empty">
          <b>暂时没有待办动作。</b>
          <p>正在跑的任务、最近完成的轮次仍在右侧「工作」视图里；有新审批或追问会出现在这里。</p>
        </div>
      ) : (
        <ul className="wbn-queue-list">
          {queue.map((q) => {
            if (q.kind === 'approval') {
              const active = selectedAttention?.kind === 'approval' && selectedAttention.id === q.item.id;
              return (
                <li key={q.key}>
                  <button
                    className={`wbn-queue-item${active ? ' cur' : ''}`}
                    onClick={() => onSelectAttention('approval', q.item.id)}
                  >
                    <div className="wbn-q-top">
                      <span className="wbn-kind is-approval">待审批</span>
                      <span className={`wbn-risk risk-${q.item.risk ?? 'read'}`}>
                        {riskLabel(q.item.risk)}
                      </span>
                      <span className="wbn-q-time">{shortId(q.item.id)}</span>
                    </div>
                    <b>{q.item.title || '命令审批'}</b>
                    {q.item.detail && <p>{q.item.detail}</p>}
                    <div className="wbn-q-meta">
                      {q.item.toolName && <span>工具 {q.item.toolName}</span>}
                      {q.item.agentId && <span>{names[q.item.agentId] ?? q.item.agentId}</span>}
                    </div>
                  </button>
                </li>
              );
            }
            if (q.kind === 'clarify') {
              const active = selectedAttention?.kind === 'clarify' && selectedAttention.id === q.item.id;
              return (
                <li key={q.key}>
                  <button
                    className={`wbn-queue-item${active ? ' cur' : ''}`}
                    onClick={() => onSelectAttention('clarify', q.item.id)}
                  >
                    <div className="wbn-q-top">
                      <span className="wbn-kind is-clarify">待回答</span>
                      <span className="wbn-q-time">{shortId(q.item.id)}</span>
                    </div>
                    <b>{q.item.question || '等待你的回答'}</b>
                    {q.item.hint && <p>{q.item.hint}</p>}
                    <div className="wbn-q-meta">
                      {q.item.agentId && <span>{names[q.item.agentId] ?? q.item.agentId}</span>}
                      {(q.item.options?.length ?? 0) > 0 && (
                        <span>{q.item.options!.length} 个选项</span>
                      )}
                    </div>
                  </button>
                </li>
              );
            }
            if (q.kind === 'work') {
              const active = selectedWorkId === q.item.id;
              return (
                <li key={q.key}>
                  <button
                    className={`wbn-queue-item${active ? ' cur' : ''}`}
                    onClick={() => onSelectWork(q.item)}
                  >
                    <div className="wbn-q-top">
                      <span className={`wbn-state ${stateTone(q.item.state)}`}>
                        {stateLabel(q.item.state)}
                      </span>
                      <span className="wbn-q-time">{shortId(q.item.id)}</span>
                      <span className="wbn-q-time">{fmtTime(q.item.updatedAt)}</span>
                    </div>
                    <b>{q.item.title || '未命名工单'}</b>
                    {q.item.openAsk && <p className="is-warn">问：{q.item.openAsk}</p>}
                    {q.item.reviewNote && <p className="is-warn">打回：{q.item.reviewNote}</p>}
                    {!q.item.openAsk && !q.item.reviewNote && q.item.description && (
                      <p>{q.item.description}</p>
                    )}
                    <div className="wbn-q-meta">
                      <span>{projectOf(q.item)}</span>
                      <span>{names[q.item.ownerAgent] ?? (q.item.ownerAgent || '未指派')}</span>
                      {typeof q.item.dueAt === 'number' && q.item.dueAt > 0 && (
                        <span>{fmtTime(q.item.dueAt).slice(0, 5)} 到期</span>
                      )}
                      {(q.item.evidence?.length ?? 0) > 0 && (
                        <span>{q.item.evidence!.length} 条证据</span>
                      )}
                    </div>
                  </button>
                </li>
              );
            }
            const active = selectedAttention?.kind === 'cron' && selectedAttention.id === q.item.id;
            return (
              <li key={q.key}>
                <button
                  className={`wbn-queue-item${active ? ' cur' : ''}`}
                  onClick={() => onSelectAttention('cron', q.item.id)}
                >
                  <div className="wbn-q-top">
                    <span className="wbn-kind is-cron">定时失败</span>
                    <span className="wbn-q-time">{fmtTime(q.item.firedAt ?? q.item.plannedAt)}</span>
                  </div>
                  <b>定时任务 {q.item.cronId}</b>
                  {q.item.note && <p className="is-warn">{q.item.note}</p>}
                  <div className="wbn-q-meta">
                    {q.item.project && <span>{q.item.project}</span>}
                    <span>计划 {fmtTime(q.item.plannedAt)}</span>
                  </div>
                </button>
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}

/* ================================================================== *
 * 工单列表 / 看板
 * ================================================================== */

function WorkList({
  items,
  names,
  selectedId,
  onSelect,
  empty,
}: {
  items: WorkItem[];
  names: Record<string, string>;
  selectedId: string | null;
  onSelect: (w: WorkItem) => void;
  empty: string;
}) {
  if (items.length === 0) {
    return <div className="wbn-empty"><b>{empty}</b></div>;
  }
  return (
    <ul className="wbn-work-list">
      {items.map((w) => {
        const late = w.dueAt && w.dueAt < Date.now() && OPEN_STATES.includes(w.state);
        return (
          <li key={w.id}>
            <button
              type="button"
              className={`wbn-work-row${selectedId === w.id ? ' cur' : ''}`}
              onClick={() => onSelect(w)}
            >
              <div className="wbn-row-main">
                <span className={`wbn-state ${stateTone(w.state)}`}>{stateLabel(w.state)}</span>
                <b>{w.title || '未命名工单'}</b>
              </div>
              <div className="wbn-row-meta">
                <span>{projectOf(w)}</span>
                <span>{names[w.ownerAgent] ?? (w.ownerAgent || '未指派')}</span>
                {w.dept && <span>{w.dept}</span>}
                {w.dueAt && (
                  <span className={late ? 'late' : ''}>
                    {fmtTime(w.dueAt).slice(0, 5)} 到期
                  </span>
                )}
                <span className="wbn-q-time">{fmtTime(w.updatedAt)}</span>
              </div>
              {w.openAsk && <div className="wbn-row-note is-warn">问：{w.openAsk}</div>}
              {w.reviewNote && <div className="wbn-row-note is-warn">打回：{w.reviewNote}</div>}
              {!w.openAsk && !w.reviewNote && w.lastReport && (
                <div className="wbn-row-note">回报：{w.lastReport}</div>
              )}
            </button>
          </li>
        );
      })}
    </ul>
  );
}

function WorkBoard({
  items,
  names,
  selectedId,
  onSelect,
}: {
  items: WorkItem[];
  names: Record<string, string>;
  selectedId: string | null;
  onSelect: (w: WorkItem) => void;
}) {
  const cols: [string, string, string[]][] = [
    ['todo', '待接受 / 待办', ['suggested', 'todo']],
    ['doing', '进行中', ['doing']],
    ['review', '待验收', ['review']],
    ['blocked', '阻塞 / 等人', ['blocked', 'waiting_human']],
    ['closed', '已结束', ['done', 'dropped', 'archived']],
  ];
  if (items.length === 0) {
    return <div className="wbn-empty"><b>当前视图没有工单。</b></div>;
  }
  return (
    <div className="wbn-board">
      {cols.map(([key, label, states]) => {
        const col = items.filter((w) => states.includes(w.state));
        return (
          <div className="wbn-col" key={key}>
            <div className="wbn-col-head">
              <b>{label}</b>
              <span>{col.length}</span>
            </div>
            <div className="wbn-cards">
              {col.length === 0 && <div className="wbn-col-empty">暂无</div>}
              {col.map((w) => (
                <button
                  type="button"
                  key={w.id}
                  className={`wbn-card${selectedId === w.id ? ' cur' : ''}`}
                  onClick={() => onSelect(w)}
                >
                  <div className="wbn-card-top">
                    <span className={`wbn-state ${stateTone(w.state)}`}>{stateLabel(w.state)}</span>
                    <span className="wbn-q-time">{shortId(w.id)}</span>
                  </div>
                  <b>{w.title || '未命名工单'}</b>
                  {w.openAsk && <p className="is-warn">问：{w.openAsk}</p>}
                  {w.reviewNote && <p className="is-warn">打回：{w.reviewNote}</p>}
                  <div className="wbn-q-meta">
                    <span>{projectOf(w)}</span>
                    <span>{names[w.ownerAgent] ?? (w.ownerAgent || '未指派')}</span>
                  </div>
                </button>
              ))}
            </div>
          </div>
        );
      })}
    </div>
  );
}

/* ================================================================== *
 * 右栏：工单详情
 * ================================================================== */

function WorkDetailPane({
  item,
  names,
  onReload,
  onOpenSession,
}: {
  item: WorkItem;
  names: Record<string, string>;
  onReload: () => Promise<void>;
  onOpenSession?: (sessionId: string) => void;
}) {
  const [tab, setTab] = useState<'overview' | 'changes' | 'evidence' | 'timeline'>('overview');
  const [changes, setChanges] = useState<WorkChanges | null>(null);
  const [changesLoading, setChangesLoading] = useState(false);
  const [changesMsg, setChangesMsg] = useState('');
  const [revertBusy, setRevertBusy] = useState(false);
  const [decisions, setDecisions] = useState<WorkDecision[]>([]);
  const [decisionsLoading, setDecisionsLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [rework, setRework] = useState('');
  const [replayBusy, setReplayBusy] = useState(false);
  const [replayMsg, setReplayMsg] = useState('');

  const loadChanges = useCallback(async (id: string) => {
    setChangesLoading(true);
    try {
      const r = await fetch(`/api/work/${encodeURIComponent(id)}/changes`, { cache: 'no-store' });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      setChanges((await r.json()) as WorkChanges);
    } catch (e) {
      setChanges({
        workId: id,
        runId: '',
        snapshotCount: 0,
        files: [],
        additions: 0,
        deletions: 0,
        truncated: false,
        revertible: false,
        notes: [e instanceof Error ? e.message : String(e)],
      });
    } finally {
      setChangesLoading(false);
    }
  }, []);

  const loadDecisions = useCallback(async (id: string) => {
    setDecisionsLoading(true);
    try {
      const r = await fetch(`/api/work/${encodeURIComponent(id)}/decisions`, { cache: 'no-store' });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      const d = (await r.json()) as { decisions?: WorkDecision[] };
      setDecisions(d.decisions ?? []);
    } catch {
      setDecisions([]);
    } finally {
      setDecisionsLoading(false);
    }
  }, []);

  useEffect(() => {
    setError('');
    setChangesMsg('');
    setReplayMsg('');
    setRework('');
    setChanges(null);
    setDecisions([]);
    setTab('overview');
    void loadChanges(item.id);
    void loadDecisions(item.id);
  }, [item.id, loadChanges, loadDecisions]);

  const decide = async (state: string, openAsk = '') => {
    setBusy(true);
    setError('');
    try {
      const r = await fetch(`/api/work/${encodeURIComponent(item.id)}/decision`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ state, openAsk }),
      });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      setRework('');
      await onReload();
      await loadDecisions(item.id);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const finish = async () => {
    setBusy(true);
    setError('');
    try {
      const r = await fetch(`/api/work/${encodeURIComponent(item.id)}/done`, { method: 'POST' });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      await onReload();
      await loadDecisions(item.id);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const reworkItem = async () => {
    const note = rework.trim();
    if (!note) {
      setError('打回请写一句意见，让 Agent 知道要改什么');
      return;
    }
    await decide('doing', note);
  };

  const revertRun = async (runId: string) => {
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
      await onReload();
      await loadChanges(item.id);
      await loadDecisions(item.id);
    } catch (e) {
      setChangesMsg(`撤回失败：${e instanceof Error ? e.message : String(e)}`);
    } finally {
      setRevertBusy(false);
    }
  };

  const openReplay = async () => {
    if (!item.createdFromRun) return;
    setReplayBusy(true);
    setReplayMsg('');
    try {
      const r = await fetch(`/api/replay/${encodeURIComponent(item.createdFromRun)}`, {
        cache: 'no-store',
      });
      const d = (await r.json()) as { sessionId?: string | null; error?: string };
      if (!r.ok) throw new Error(d.error || `HTTP ${r.status}`);
      if (d.sessionId && onOpenSession) {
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

  const evidence = item.evidence ?? [];
  const evidenceCount = evidence.length;
  const changeCount = changes?.files.length ?? 0;
  const timelineCount = decisions.length;
  const late = item.dueAt && item.dueAt < Date.now() && OPEN_STATES.includes(item.state);
  const isReview = item.state === 'review';

  return (
    <div className="wbn-detail-inner">
      <header className="wbn-detail-head">
        <div className="wbn-detail-kicker">
          <span className={`wbn-state ${stateTone(item.state)}`}>{stateLabel(item.state)}</span>
          <span className="wbn-q-time">{item.id}</span>
          <span className="wbn-q-time">{fmtTime(item.updatedAt)}</span>
        </div>
        <h3>{item.title || '未命名工单'}</h3>
        <div className="wbn-detail-meta">
          <span>项目 {projectOf(item)}</span>
          <span>负责 {names[item.ownerAgent] ?? (item.ownerAgent || '未指派')}</span>
          <span>部门 {item.dept || '公司级'}</span>
          <span className={late ? 'late' : ''}>
            到期 {item.dueAt ? fmtTime(item.dueAt).slice(0, 10) : '不限期'}
          </span>
        </div>
        {item.createdFromRun && (
          <div className="wbn-detail-replay">
            <button className="btn ghost" onClick={() => void openReplay()} disabled={replayBusy}>
              {replayBusy ? '读取运行…' : '打开关联会话 / 回放'}
            </button>
            {replayMsg && <span className="field-note">{replayMsg}</span>}
          </div>
        )}
      </header>

      <div className="wbn-detail-tabs" role="tablist" aria-label="工单详情">
        {(
          [
            ['overview', '概览'],
            ['changes', `改动${changeCount ? ` ${changeCount}` : ''}`],
            ['evidence', `证据${evidenceCount ? ` ${evidenceCount}` : ''}`],
            ['timeline', `时间线${timelineCount ? ` ${timelineCount}` : ''}`],
          ] as ['overview' | 'changes' | 'evidence' | 'timeline', string][]
        ).map(([k, label]) => (
          <button
            key={k}
            role="tab"
            aria-selected={tab === k}
            className={tab === k ? 'cur' : ''}
            onClick={() => setTab(k)}
          >
            {label}
          </button>
        ))}
      </div>

      <div className="wbn-detail-body">
        {tab === 'overview' && (
          <>
            <div className="kb-detail-grid">
              <span>登记</span>
              <em>{item.openedBy ? names[item.openedBy] ?? item.openedBy : '—'}</em>
              <span>收单</span>
              <em>{item.closedBy ? names[item.closedBy] ?? item.closedBy : '—'}</em>
              {item.source && (
                <>
                  <span>来源</span>
                  <em>{item.source === 'agent' ? 'Agent 登记' : item.source}</em>
                </>
              )}
            </div>

            {item.description && (
              <div className="kb-section">
                <span>说明</span>
                <p>{item.description}</p>
              </div>
            )}
            {item.openAsk && (
              <div className="kb-section">
                <span>卡在的问题</span>
                <p className="is-warn">{item.openAsk}</p>
              </div>
            )}
            {item.lastReport && (
              <div className="kb-section">
                <span>最近回报</span>
                <p>{item.lastReport}</p>
              </div>
            )}
            {item.reviewNote && (
              <div className="kb-section kb-review-note">
                <span>打回意见</span>
                <p>{item.reviewNote}</p>
              </div>
            )}

            <div className="wbn-evidence-hint">
              <span>验收提示</span>
              <p>
                {isReview
                  ? evidenceCount > 0
                    ? `有 ${evidenceCount} 条证据；先看「改动」和「证据」，再决定通过或打回。`
                    : '这件工单没有记录证据；通过前请确认改动与检查结果。'
                  : '完成前会经过待验收；验收时看改动和证据。'}
              </p>
            </div>
          </>
        )}

        {tab === 'changes' && (
          <div className="kb-section kb-changes">
            {changesLoading ? (
              <p className="field-note">读取本轮写盘记录…</p>
            ) : !changes ? (
              <p className="field-note">没有改动记录。</p>
            ) : (
              <>
                {changes.files.length > 0 && (
                  <div className="kb-change-summary">
                    共 {changes.files.length} 个文件 · +{changes.additions} -{changes.deletions}
                    {changes.truncated ? '（内容已截断）' : ''}
                    {changes.revertible
                      ? ' · 可撤回'
                      : changes.files.length > 0
                        ? ' · 部分或全部不可撤回'
                        : ''}
                  </div>
                )}
                {changes.notes.map((n, i) => (
                  <p className="field-note" key={i}>
                    {n}
                  </p>
                ))}
                {changes.files.length === 0 && changes.notes.length === 0 && (
                  <p className="field-note">本轮没有文件净改动（可能只是对话或只读操作）。</p>
                )}
                {changes.files.map((f) => (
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
                {item.state === 'review' && changes.revertible && changes.files.length > 0 && changes.runId && (
                  <button
                    className="btn"
                    onClick={() => void revertRun(changes.runId)}
                    disabled={revertBusy}
                  >
                    {revertBusy ? '撤回中…' : '撤回本轮改动'}
                  </button>
                )}
                {changesMsg && <p className="field-note">{changesMsg}</p>}
              </>
            )}
          </div>
        )}

        {tab === 'evidence' && (
          <div className="kb-section">
            <span>桌面动作证据 / 核验记录</span>
            {evidence.length === 0 ? (
              <p className="field-note">没有记录证据。通过验收前请确认改动和检查结果。</p>
            ) : (
              <div className="wbn-evidence-list">
                {evidence.map((ev, i) => (
                  <div className="wbn-evidence-card" key={`${ev.at ?? 0}-${i}`}>
                    <div className="wbn-evidence-top">
                      <span
                        className={`wbn-state ${
                          ev.verdict === 'applied'
                            ? 'is-done'
                            : ev.verdict === 'contradicted'
                              ? 'is-blocked'
                              : 'is-suggested'
                        }`}
                      >
                        {ev.verdict === 'applied'
                          ? '已生效'
                          : ev.verdict === 'contradicted'
                            ? '未达预期'
                            : '无法确认'}
                      </span>
                      <span className="wbn-q-time">{ev.at ? fmtTime(ev.at) : '时间未知'}</span>
                      {ev.irreversible && <span className="wbn-risk risk-external_side_effect">不可撤回</span>}
                    </div>
                    <b>{ev.action || '桌面动作'}</b>
                    {ev.target && <p>目标：{ev.target}</p>}
                    {ev.summary && <p>{ev.summary}</p>}
                    <div className="wbn-q-meta">
                      {ev.approvedBy && <span>本机确认</span>}
                      {ev.actor && <span>执行者 {names[ev.actor] ?? ev.actor}</span>}
                      {ev.screenshot && <span>截图 {ev.screenshot}</span>}
                    </div>
                  </div>
                ))}
              </div>
            )}
          </div>
        )}

        {tab === 'timeline' && (
          <div className="kb-history-box">
            <div className="kb-history-title">决策轨迹</div>
            {decisionsLoading ? (
              <span className="wb-history-empty">读取轨迹…</span>
            ) : decisions.length === 0 ? (
              <span className="wb-history-empty">暂无决策记录</span>
            ) : (
              decisions.map((d) => (
                <span className="wb-history-row" key={d.id}>
                  <span>{names[d.actor] ?? (d.actor || '系统')}</span>
                  <span className="wb-history-arrow">
                    {stateLabel(d.fromState)} → {stateLabel(d.toState)}
                  </span>
                  <span className="wb-history-time">{fmtTime(d.decidedAt)}</span>
                  {d.openAsk && <span className="wb-ask">意见：{d.openAsk}</span>}
                </span>
              ))
            )}
          </div>
        )}
      </div>

      {error && <div className="wb-error">{error}</div>}

      <footer className="wbn-detail-actionbar">
        {item.state === 'suggested' && (
          <>
            <button className="btn primary" onClick={() => void decide('todo')} disabled={busy}>
              接受
            </button>
            <button className="btn" onClick={() => void decide('dropped')} disabled={busy}>
              拒绝
            </button>
          </>
        )}
        {(item.state === 'blocked' || item.state === 'waiting_human') && (
          <>
            <button className="btn primary" onClick={() => void decide('todo')} disabled={busy}>
              转待办
            </button>
            <button className="btn" onClick={() => void decide('dropped')} disabled={busy}>
              放弃
            </button>
          </>
        )}
        {(item.state === 'todo' || item.state === 'doing') && (
          <button className="btn primary" onClick={() => void decide('review')} disabled={busy}>
            提交验收
          </button>
        )}
        {isReview && (
          <div className="kb-review-box">
            <textarea
              value={rework}
              onChange={(e) => setRework(e.target.value)}
              placeholder="打回意见：要改什么、哪里不过关（必填，会给 Agent 看）"
              rows={2}
              maxLength={500}
            />
            <div className="kb-review-btns">
              <button
                className="btn"
                onClick={() => void reworkItem()}
                disabled={busy || !rework.trim()}
              >
                打回重做
              </button>
              <button className="btn primary" onClick={() => void finish()} disabled={busy}>
                通过验收
              </button>
            </div>
          </div>
        )}
        {(item.state === 'done' || item.state === 'dropped' || item.state === 'archived') && (
          <span className="field-note">这件工单已经结束；状态和轨迹保留，不会删除。</span>
        )}
      </footer>
    </div>
  );
}

/* ================================================================== *
 * 右栏：审批 / 追问 / 定时失败
 * ================================================================== */

function ApprovalDetail({
  item,
  onDone,
}: {
  item: ApprovalItem;
  onDone: () => Promise<void>;
}) {
  const [remember, setRemember] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [done, setDone] = useState('');

  const decide = async (decision: 'approved' | 'denied') => {
    setBusy(true);
    setError('');
    const ok = sendApproval(item.id, decision, remember);
    if (!ok) {
      setBusy(false);
      setError('主会话连接未就绪（或审批单已过期）；请回到主会话处理，或刷新后再试。');
      return;
    }
    setDone(decision === 'approved' ? '已同意' : '已拒绝');
    setTimeout(() => {
      void onDone();
    }, 300);
  };

  return (
    <div className="wbn-detail-inner">
      <header className="wbn-detail-head">
        <div className="wbn-detail-kicker">
          <span className="wbn-kind is-approval">待审批</span>
          <span className={`wbn-risk risk-${item.risk ?? 'read'}`}>{riskLabel(item.risk)}</span>
          <span className="wbn-q-time">{item.id}</span>
        </div>
        <h3>{item.title || '命令审批'}</h3>
        {item.detail && <p className="wbn-detail-desc">{item.detail}</p>}
      </header>
      <div className="wbn-detail-body">
        <div className="kb-detail-grid">
          <span>工具</span>
          <em>{item.toolName || '—'}</em>
          <span>类型</span>
          <em>{item.kind === 'policy' ? '策略审批' : '工具审批'}</em>
          <span>执行者</span>
          <em>{item.agentId || '—'}</em>
          {item.taskId && (
            <>
              <span>任务</span>
              <em>{item.taskId}</em>
            </>
          )}
        </div>
        <div className="wbn-action-note">
          <b>同意会继续执行这一步；拒绝会阻止这次动作。</b>
          <label className="wbn-remember">
            <input
              type="checkbox"
              checked={remember}
              onChange={(e) => setRemember(e.target.checked)}
            />
            记住这次选择（只允许完全相同的工具和参数，路径或命令一变仍需重新审批）
          </label>
        </div>
        {done && <div className="wbn-action-ok">{done}，正在收起…</div>}
      </div>
      {error && <div className="wb-error">{error}</div>}
      <footer className="wbn-detail-actionbar">
        <button className="btn primary" onClick={() => void decide('approved')} disabled={busy}>
          同意执行
        </button>
        <button className="btn" onClick={() => void decide('denied')} disabled={busy}>
          拒绝
        </button>
      </footer>
    </div>
  );
}

function ClarifyDetail({
  item,
  onDone,
}: {
  item: ClarifyItem;
  onDone: () => Promise<void>;
}) {
  const [answer, setAnswer] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [done, setDone] = useState('');

  const reply = async (text: string) => {
    if (!text.trim()) return;
    setBusy(true);
    setError('');
    const ok = sendClarify(item.id, text);
    if (!ok) {
      setBusy(false);
      setError('主会话连接未就绪（或追问已超时）；请回到主会话回答，或刷新后再试。');
      return;
    }
    setDone('已回答');
    setTimeout(() => {
      void onDone();
    }, 300);
  };

  const options = item.options?.length ? item.options : ['按默认继续'];

  return (
    <div className="wbn-detail-inner">
      <header className="wbn-detail-head">
        <div className="wbn-detail-kicker">
          <span className="wbn-kind is-clarify">待回答</span>
          <span className="wbn-q-time">{item.id}</span>
        </div>
        <h3>{item.question || '等待你的回答'}</h3>
        {item.hint && <p className="wbn-detail-desc">{item.hint}</p>}
      </header>
      <div className="wbn-detail-body">
        <div className="wbn-clarify-opts">
          {options.map((o) => (
            <button key={o} className="mem-btn" onClick={() => void reply(o)} disabled={busy}>
              {o}
            </button>
          ))}
        </div>
        <div className="wbn-clarify-input">
          <textarea
            value={answer}
            onChange={(e) => setAnswer(e.target.value)}
            rows={3}
            placeholder="一句话回答就行（不回也行，等太久它会按最合理假设开工）"
            onKeyDown={(e) => {
              if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
                e.preventDefault();
                void reply(answer);
              }
            }}
          />
          <button
            className="btn primary"
            onClick={() => void reply(answer)}
            disabled={busy || !answer.trim()}
          >
            回答
          </button>
        </div>
        {done && <div className="wbn-action-ok">{done}，正在收起…</div>}
      </div>
      {error && <div className="wb-error">{error}</div>}
    </div>
  );
}

function CronDetail({
  item,
  onOpenSession,
  onRefresh,
}: {
  item: InboxCronFailure;
  onOpenSession?: (sessionId: string) => void;
  onRefresh: () => void;
}) {
  return (
    <div className="wbn-detail-inner">
      <header className="wbn-detail-head">
        <div className="wbn-detail-kicker">
          <span className="wbn-kind is-cron">定时失败</span>
          <span className="wbn-q-time">{item.id}</span>
        </div>
        <h3>定时任务 {item.cronId} 失败</h3>
        {item.note && <p className="wbn-detail-desc is-warn">{item.note}</p>}
      </header>
      <div className="wbn-detail-body">
        <div className="kb-detail-grid">
          <span>项目</span>
          <em>{item.project || 'main'}</em>
          <span>计划</span>
          <em>{fmtTime(item.plannedAt)}</em>
          <span>触发</span>
          <em>{fmtTime(item.firedAt)}</em>
        </div>
        <div className="wbn-action-note">
          <b>失败的任务不会自动消失。</b>
          <p>打开关联会话看失败原因；修复后在「定时任务」里重新启用或手动触发。</p>
        </div>
      </div>
      <footer className="wbn-detail-actionbar">
        {item.sessionId && onOpenSession && (
          <button className="btn primary" onClick={() => onOpenSession(item.sessionId!)}>
            打开关联会话
          </button>
        )}
        <button className="btn" onClick={onRefresh}>
          刷新
        </button>
      </footer>
    </div>
  );
}

/* ================================================================== *
 * 右栏占位
 * ================================================================== */

function DetailPlaceholder({
  view,
  attentionCount,
  reviewCount,
  doingCount,
}: {
  view: ViewKey;
  attentionCount: number;
  reviewCount: number;
  doingCount: number;
}) {
  return (
    <div className="wbn-placeholder">
      <div className="wbn-placeholder-mark" aria-hidden="true">
        {view === 'attention' ? '●' : '▤'}
      </div>
      <b>{view === 'attention' ? '选一件需要你的事' : '选一张工单'}</b>
      <p>
        {view === 'attention'
          ? `当前有 ${attentionCount} 件需要你介入；点左侧条目，这里会展开审批 / 追问 / 验收 / 证据。`
          : `左侧列表里点一张工单，这里会展开详情；当前待验收 ${reviewCount} 件、进行中 ${doingCount} 件。`}
      </p>
    </div>
  );
}

/* ================================================================== *
 * 项目进度（保留原有 git 进度视图，但降级为二级入口）
 * ================================================================== */

interface DevProj {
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
}

interface DevTotals {
  projects: number;
  repos: number;
  commits7: number;
  commits30: number;
  active7: number;
  dirty: number;
  insertions30: number;
  deletions30: number;
}

interface DevData {
  ok: boolean;
  totals: DevTotals;
  days: { d: string; n: number }[];
  projects: DevProj[];
  error?: string;
}

interface CommitNode {
  hash: string;
  shortHash: string;
  subject: string;
  author: string;
  at: number;
  refs: string;
  filesChanged: number;
  insertions: number;
  deletions: number;
}

interface CommitFile {
  path: string;
  status: string;
  additions: number;
  deletions: number;
}

interface CommitDetail {
  hash: string;
  shortHash: string;
  subject: string;
  body: string;
  author: string;
  email: string;
  at: number;
  refs: string;
  files: CommitFile[];
  insertions: number;
  deletions: number;
  patch: string;
  patchTruncated: boolean;
}

function heatLevel(n: number): number {
  if (!n) return 0;
  if (n <= 2) return 1;
  if (n <= 5) return 2;
  if (n <= 9) return 3;
  return 4;
}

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
    </div>
  );
}

function ProjectProgressPane({
  projects: _projects,
  scope,
  onScope,
  workItems,
  onReload,
  onOpenWork,
  onAttentionFor,
  onAskCommit,
}: {
  projects: string[];
  scope: string;
  onScope: (v: string) => void;
  workItems: WorkItem[];
  onReload: () => Promise<void>;
  onOpenWork: (w: WorkItem) => void;
  onAttentionFor: (projectName: string) => void;
  onAskCommit?: (text: string, projectPath: string) => void | Promise<void>;
}) {
  const [data, setData] = useState<DevData | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [ai, setAi] = useState<{ tokens: number; runs: number } | null>(null);
  const [commits, setCommits] = useState<CommitNode[]>([]);
  const [commitsBusy, setCommitsBusy] = useState(false);
  const [commitsError, setCommitsError] = useState('');
  const [expandedHash, setExpandedHash] = useState<string | null>(null);
  const [details, setDetails] = useState<Record<string, CommitDetail>>({});
  const [detailBusy, setDetailBusy] = useState('');
  const [detailError, setDetailError] = useState<{ hash: string; text: string } | null>(null);
  const [askHash, setAskHash] = useState<string | null>(null);
  const [askText, setAskText] = useState('');
  const [askBusy, setAskBusy] = useState(false);
  const [askMsg, setAskMsg] = useState<{
    hash: string;
    text: string;
    tone: 'ok' | 'err';
  } | null>(null);
  const commitReqRef = useRef(0);

  const load = useCallback(async (refresh = false) => {
    setBusy(true);
    setError('');
    try {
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
    () => (data && scope !== ALL ? data.projects.find((p) => p.path === scope || p.name === scope) ?? null : null),
    [data, scope],
  );

  const loadCommits = useCallback(async (name: string) => {
    const seq = ++commitReqRef.current;
    if (!name) {
      setCommits([]);
      setCommitsBusy(false);
      setCommitsError('');
      return;
    }
    setCommitsBusy(true);
    setCommitsError('');
    try {
      const r = await fetch(
        `/api/dev/commits?project=${encodeURIComponent(name)}&limit=40`,
        { cache: 'no-store' },
      );
      const d = (await r.json().catch(() => ({}))) as {
        ok?: boolean;
        commits?: CommitNode[];
        error?: string;
      };
      if (!r.ok || !d.ok) throw new Error(d.error || `HTTP ${r.status}`);
      if (seq !== commitReqRef.current) return;
      setCommits(d.commits ?? []);
    } catch (e) {
      if (seq !== commitReqRef.current) return;
      setCommits([]);
      setCommitsError(e instanceof Error ? e.message : String(e));
    } finally {
      if (seq === commitReqRef.current) setCommitsBusy(false);
    }
  }, []);

  const pickedName = picked?.name ?? '';
  useEffect(() => {
    setExpandedHash(null);
    setDetails({});
    setDetailBusy('');
    setDetailError(null);
    setAskHash(null);
    setAskText('');
    setAskMsg(null);
    void loadCommits(pickedName);
  }, [pickedName, loadCommits]);

  const projectAttention = useMemo(
    () =>
      picked
        ? workItems.filter(
            (w) => projectOf(w) === picked.name && ATTENTION_WORK_STATES.includes(w.state),
          )
        : [],
    [picked, workItems],
  );

  const linkedWorkFor = (c: CommitNode): WorkItem[] => {
    if (!picked) return [];
    return workItems.filter(
      (w) =>
        projectOf(w) === picked.name &&
        (w.taskKey === `commit:${c.hash}` ||
          w.taskKey === `git-commit:${c.hash}` ||
          (w.description ?? '').includes(c.hash) ||
          (w.title ?? '').includes(c.shortHash)),
    );
  };

  const toggleCommit = async (c: CommitNode) => {
    if (expandedHash === c.hash) {
      setExpandedHash(null);
      return;
    }
    setExpandedHash(c.hash);
    setAskHash(null);
    setAskText('');
    setAskMsg(null);
    setDetailError(null);
    if (!picked || details[c.hash]) return;
    setDetailBusy(c.hash);
    try {
      const r = await fetch(
        `/api/dev/commit?project=${encodeURIComponent(picked.name)}&hash=${encodeURIComponent(c.hash)}`,
        { cache: 'no-store' },
      );
      const d = (await r.json().catch(() => ({}))) as {
        ok?: boolean;
        commit?: CommitDetail;
        error?: string;
      };
      if (!r.ok || !d.ok || !d.commit) throw new Error(d.error || `HTTP ${r.status}`);
      setDetails((prev) => ({ ...prev, [c.hash]: d.commit! }));
    } catch (e) {
      setDetailError({
        hash: c.hash,
        text: e instanceof Error ? e.message : String(e),
      });
    } finally {
      setDetailBusy((cur) => (cur === c.hash ? '' : cur));
    }
  };

  const submitAsk = async (c: CommitNode, sendToMain: boolean) => {
    const text = askText.trim();
    if (!text || !picked) return;
    setAskBusy(true);
    setAskMsg(null);
    try {
      const firstLine = text.split('\n')[0].trim().slice(0, 90);
      const title = `提交 ${c.shortHash}：${firstLine}`.slice(0, 180);
      const desc = [
        `用户对提交 ${c.shortHash}（${c.hash}）发起询问/意见：`,
        text,
        '',
        `提交：${c.subject || '(无提交信息)'}`,
        `作者：${c.author || '未知'}`,
        `时间：${fmtTime(c.at)}`,
        `改动：${c.filesChanged} 个文件，+${c.insertions} -${c.deletions}`,
        '',
        '请结合这条提交回答或给出处理意见；如需修改代码，先说明方案再动手。',
      ].join('\n');
      const row = {
        id: '',
        project: picked.name,
        title,
        state: 'todo',
        ownerAgent: 'main',
        dept: '',
        progress: 0,
        dueAt: null,
        deps: '',
        createdFromRun: null,
        openedBy: 'owner',
        closedBy: '',
        updatedAt: 0,
        description: desc,
        source: 'human',
        taskKey: `commit:${c.hash}`,
        continuityKey: `git-commit:${c.hash}`,
        openAsk: '',
        lastReport: '',
        reviewNote: '',
        permissionSnapshot: '',
        modelSnapshot: '',
        acceptedAt: null,
        decidedAt: null,
        evidence: [],
      };
      const r = await fetch('/api/work', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(row),
      });
      const d = (await r.json().catch(() => ({}))) as { item?: WorkItem; error?: string };
      if (!r.ok || !d.item) throw new Error(d.error || `HTTP ${r.status}`);
      await onReload();
      if (sendToMain && onAskCommit) {
        await onAskCommit(
          `关于提交 ${c.shortHash}（${picked.name} / ${c.hash}）的询问或意见：\n${text}\n\n提交信息：${c.subject}\n请结合这条提交回答，或给出处理意见；如果要改代码，先说明方案。`,
          picked.path,
        );
        setAskText('');
        setAskMsg({
          hash: c.hash,
          text: '已登记关联工单并发送给主会话；主会话会带着这条提交的上下文回答。',
          tone: 'ok',
        });
      } else {
        setAskText('');
        setAskMsg({
          hash: c.hash,
          text: sendToMain
            ? '已登记为关联工单；当前页面不能直接唤起主会话，可以切到主会话继续问。'
            : '已登记为关联工单；主会话在该项目下能看到这条意见。',
          tone: 'ok',
        });
      }
    } catch (e) {
      setAskMsg({
        hash: c.hash,
        text: `未提交成功：${e instanceof Error ? e.message : String(e)}`,
        tone: 'err',
      });
    } finally {
      setAskBusy(false);
    }
  };

  const days = useMemo(() => {
    if (!data) return [] as { d: string; n: number }[];
    if (!picked) return data.days;
    return data.days.map((x) => ({ d: x.d, n: picked.days[x.d] ?? 0 }));
  }, [data, picked]);

  const kpi = picked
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

  const selectValue = picked ? picked.path : ALL;

  return (
    <div className="wbn-project">
      <header className="wbn-top">
        <div className="wbn-title">
          <h2>项目进度</h2>
          <p>开发健康度 + 每个项目的提交节点；点节点看改动，可直接对某条提交发起询问或意见。</p>
        </div>
        <div className="wbn-top-actions">
          <label className="wbn-scope">
            <span>项目</span>
            <select
              value={selectValue}
              onChange={(e) => {
                const v = e.target.value;
                if (v === ALL) {
                  onScope(ALL);
                  return;
                }
                const hit = data?.projects.find((p) => p.path === v);
                onScope(hit?.name ?? v);
              }}
              disabled={busy}
              aria-label="选择项目"
            >
              <option value={ALL}>全部项目</option>
              {data?.projects.map((p) => (
                <option key={p.path} value={p.path}>
                  {p.name}
                </option>
              ))}
              {scope !== ALL && !picked && <option value={scope}>{scope}</option>}
            </select>
          </label>
          <button
            className="mem-btn"
            onClick={() => {
              void load(true);
              if (pickedName) void loadCommits(pickedName);
            }}
            disabled={busy}
          >
            {busy ? '读 git…' : '刷新'}
          </button>
        </div>
      </header>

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

      {picked && (
        <div className="wbn-project-need">
          <div className="wbn-project-need-main">
            <b>
              {projectAttention.length > 0
                ? `${picked.name} 有 ${projectAttention.length} 件需要你决策`
                : `${picked.name} 目前没有待你决策的工单`}
            </b>
            <span>待验收 / 待接受 / 阻塞 / 等人会列在这里；工具审批在「需要我」。</span>
            {projectAttention.length > 0 && (
              <div className="wbn-project-need-list">
                {projectAttention.slice(0, 4).map((w) => (
                  <button
                    key={w.id}
                    className="wbn-linked-chip"
                    onClick={() => onOpenWork(w)}
                    title="打开工单详情"
                  >
                    <span className={`wbn-state ${stateTone(w.state)}`}>
                      {stateLabel(w.state)}
                    </span>
                    <span>{w.title}</span>
                  </button>
                ))}
              </div>
            )}
          </div>
          {projectAttention.length > 0 && (
            <button className="btn" onClick={() => onAttentionFor(picked.name)}>
              去「需要我」
            </button>
          )}
        </div>
      )}

      {picked && (
        <section className="wb-section wbn-commit-section">
          <div className="wb-section-head">
            <h3>提交节点</h3>
            <span className="wb-hint">
              {picked.name} · 最近 {commits.length || 40} 条 · 点节点看正文、文件和 diff
            </span>
          </div>
          {commitsError && <div className="wb-error">{commitsError}</div>}
          {commitsBusy && commits.length === 0 ? (
            <div className="wb-empty">正在读这个项目的提交记录…</div>
          ) : commits.length === 0 ? (
            <div className="wb-empty">
              {picked.isRepo ? '这个仓库还没有提交，或者读不到提交记录。' : '这个目录不是 git 仓库。'}
            </div>
          ) : (
            <div className="wbn-commits">
              {commits.map((c) => {
                const open = expandedHash === c.hash;
                const linked = linkedWorkFor(c);
                const detail = details[c.hash];
                return (
                  <div className={`wbn-commit${open ? ' open' : ''}`} key={c.hash}>
                    <button
                      className="wbn-commit-head"
                      onClick={() => void toggleCommit(c)}
                      aria-expanded={open}
                    >
                      <span className="wbn-commit-rail" aria-hidden="true">
                        <i className="wbn-commit-dot" />
                        <i className="wbn-commit-line" />
                      </span>
                      <span className="wbn-commit-main">
                        <span className="wbn-commit-title">
                          <code>{c.shortHash}</code>
                          <b>{c.subject || '(无提交信息)'}</b>
                        </span>
                        <span className="wbn-commit-meta">
                          <span>{c.author || '未知作者'}</span>
                          <span>{fmtTime(c.at)}</span>
                          <span className="wbn-commit-stat">
                            +{c.insertions} -{c.deletions}
                          </span>
                          {c.filesChanged > 0 && <span>{c.filesChanged} 个文件</span>}
                          {c.refs && <em className="wbn-commit-ref">{c.refs}</em>}
                        </span>
                      </span>
                      <span className="wbn-commit-caret" aria-hidden="true">
                        {open ? '▾' : '▸'}
                      </span>
                    </button>

                    {linked.length > 0 && (
                      <div className="wbn-commit-linked">
                        {linked.map((w) => (
                          <button
                            key={w.id}
                            className="wbn-linked-chip"
                            onClick={() => onOpenWork(w)}
                            title="打开关联工单"
                          >
                            <span className={`wbn-state ${stateTone(w.state)}`}>
                              {stateLabel(w.state)}
                            </span>
                            <span>{w.title}</span>
                          </button>
                        ))}
                      </div>
                    )}

                    {open && (
                      <div className="wbn-commit-body">
                        {detailBusy === c.hash && (
                          <p className="field-note">读取提交详情和 diff…</p>
                        )}
                        {detailError?.hash === c.hash && (
                          <div className="wb-error">{detailError.text}</div>
                        )}
                        {detail && (
                          <>
                            {detail.body && (
                              <pre className="wbn-commit-msg">{detail.body}</pre>
                            )}
                            {detail.files.length > 0 && (
                              <div className="wbn-commit-files">
                                {detail.files.map((f) => (
                                  <div className="wbn-commit-file" key={f.path}>
                                    <span className={`wbn-cf-tag is-${f.status}`}>
                                      {f.status === 'A'
                                        ? '新增'
                                        : f.status === 'D'
                                          ? '删除'
                                          : '修改'}
                                    </span>
                                    <code>{f.path}</code>
                                    <span className="wbn-commit-stat">
                                      +{f.additions} -{f.deletions}
                                    </span>
                                  </div>
                                ))}
                              </div>
                            )}
                            {detail.patch && (
                              <details className="wbn-commit-patch">
                                <summary>
                                  查看这条提交的 diff
                                  {detail.patchTruncated ? '（内容较长，已截断）' : ''}
                                </summary>
                                <pre className="kb-diff">{detail.patch}</pre>
                              </details>
                            )}
                          </>
                        )}

                        <div className="wbn-commit-ask">
                          <label htmlFor={`wbn-ask-${c.hash}`}>
                            对这条提交发起询问或意见
                          </label>
                          <textarea
                            id={`wbn-ask-${c.hash}`}
                            value={askHash === c.hash ? askText : ''}
                            onChange={(e) => {
                              setAskHash(c.hash);
                              setAskText(e.target.value);
                            }}
                            rows={2}
                            maxLength={1000}
                            placeholder="例如：这里为什么这样改？/ 这个边界是不是漏了？/ 建议换成…"
                          />
                          <div className="wbn-commit-ask-row">
                            <button
                              className="btn primary"
                              onClick={() => void submitAsk(c, true)}
                              disabled={
                                askBusy || askHash !== c.hash || !askText.trim()
                              }
                            >
                              {askBusy ? '处理中…' : '询问主会话'}
                            </button>
                            <button
                              className="btn"
                              onClick={() => void submitAsk(c, false)}
                              disabled={
                                askBusy || askHash !== c.hash || !askText.trim()
                              }
                            >
                              只登记意见
                            </button>
                            <span className="field-note">
                              会生成一条关联此提交的工单，主会话能接着处理。
                            </span>
                          </div>
                          {askMsg?.hash === c.hash && (
                            <div
                              className={
                                askMsg.tone === 'ok' ? 'wbn-action-ok' : 'wb-error'
                              }
                            >
                              {askMsg.text}
                            </div>
                          )}
                        </div>
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          )}
        </section>
      )}

      {!picked && data && (
        <section className="wb-section wbn-commit-section">
          <div className="wb-section-head">
            <h3>提交节点</h3>
            <span className="wb-hint">按项目查看提交记录</span>
          </div>
          <div className="wb-empty">
            当前是全部项目总览。在上方项目选择器，或下面「各项目进度」表里点一个项目，就能看它的提交节点、diff，并对某条提交留言。
          </div>
        </section>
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
              没找到 git 项目。在「设置 → 助手」里配开发根目录。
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
                  onClick={() => onScope(scope === p.name ? ALL : p.name)}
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
            数字全部来自 `git log` / `git status`，只读；「近 30 天」按提交日期算，「净增」是 numstat 的增删合计。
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