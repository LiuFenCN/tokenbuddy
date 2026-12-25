/**
 * 「环境与项目」：L1b 长期事实的读写面板。
 *
 * 和「关于你的记忆」（persona.json）刻意分成两组，因为两者回答的问题不同：
 * 那一组是"关于我这个人"，这一组是"这个世界现在是什么样"（游戏装在哪、
 * 项目用什么技术栈）。混在一起时，用户说"这条不对"就分不清该改偏好还是改事实。
 *
 * 数据只在服务端一份（SQLite `memories` 表，kind=env|project）。这里不缓存：
 * 每次操作后重拉 —— 界面上改完、下一轮 prompt 里还是旧值，是最难查的一类 bug。
 */
import { useEffect, useState } from 'react';

interface Fact {
  id: string;
  kind: string;
  scopeRef?: string;
  text: string;
  pinned: boolean;
  hits: number;
  createdAt: number;
}

interface AgentOption {
  id: string;
  name: string;
}

interface FactEdit {
  id: number;
  op: string;
  oldBody?: string | null;
  newBody?: string | null;
  reason?: string | null;
  actor?: string | null;
  ts: number;
}

interface StaleFact {
  id: string;
  kind: string;
  text: string;
  days: number;
}

interface PatchRow {
  name: string;
  at?: number;
  run?: string;
  add?: number;
  update?: number;
  delete?: number;
  skipped?: string[];
}

async function j<T>(url: string, init?: RequestInit): Promise<T> {
  const r = await fetch(url, init);
  const body = (await r.json().catch(() => null)) as unknown;
  if (!r.ok) {
    const msg =
      (body as { error?: string } | null)?.error ?? `HTTP ${r.status} ${r.statusText}`;
    throw new Error(msg);
  }
  return body as T;
}

const KIND_LABEL: Record<string, string> = { env: '环境', project: '项目', preference: '偏好' };

const OP_LABEL: Record<string, string> = {
  add: '新增',
  update: '修改',
  restore: '回滚',
};

export function FactsPanel({ reloadToken = 0 }: { reloadToken?: number }) {
  const [facts, setFacts] = useState<Fact[]>([]);
  const [agents, setAgents] = useState<AgentOption[]>([]);
  const [target, setTarget] = useState('');
  const [kind, setKind] = useState<'env' | 'project'>('env');
  const [draft, setDraft] = useState('');
  const [editing, setEditing] = useState<{ id: string; text: string } | null>(null);
  const [history, setHistory] = useState<{ id: string; rows: FactEdit[] } | null>(null);
  const [err, setErr] = useState('');
  const [busy, setBusy] = useState(false);
  const [stale, setStale] = useState<StaleFact[]>([]);
  const [patches, setPatches] = useState<PatchRow[]>([]);
  const [q, setQ] = useState('');
  const [shareOpen, setShareOpen] = useState('');

  /** 解析 `agent:owner,extra...,*` 形式的归属。 */
  const agentScope = (f: Fact) => {
    const ref = f.scopeRef ?? '';
    if (!ref.startsWith('agent:')) return null;
    const parts = ref
      .slice(6)
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
    const owner = parts[0] ?? '';
    return {
      owner,
      extra: parts.slice(1).filter((p) => p !== '*'),
      all: parts.includes('*'),
    };
  };
  const agentName = (id: string) =>
    agents.find((a) => a.id === id)?.name ?? id;
  const scopeLabel = (f: Fact) => {
    const a = agentScope(f);
    if (a) {
      const n = a.extra.length + (a.all ? 1 : 0);
      return n > 0 ? `共享 · ${agentName(a.owner)}（${a.all ? '全部岗位' : `${a.extra.length} 岗`}）` : `私有 · ${agentName(a.owner)}`;
    }
    if (f.scopeRef?.startsWith('project:')) return `项目 ${f.scopeRef.slice(8)}`;
    return KIND_LABEL[f.kind] ?? f.kind;
  };
  const saveShare = (f: Fact, extra: string[], all: boolean) =>
    run(() =>
      j(`/api/memories/${encodeURIComponent(f.id)}/share`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ agents: extra, all }),
      }),
    );

  const load = async () => {
    try {
      const r = await j<{ memories: Fact[] }>('/api/memories?limit=200');
      setFacts(r.memories ?? []);
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    }
  };

  // 两个只读面板各自失败都不该影响主列表：它们回答的是"该不该清理"，
  // 而主列表回答的是"它现在知道什么"。
  const loadInsights = async () => {
    void j<{ items: StaleFact[] }>('/api/memories/stale')
      .then((r) => setStale(r.items ?? []))
      .catch(() => setStale([]));
    void j<{ items: PatchRow[] }>('/api/memories/patches')
      .then((r) => setPatches(r.items ?? []))
      .catch(() => setPatches([]));
  };

  useEffect(() => {
    void load();
    void loadInsights();
    // 岗位名只是给人看的归属标签；拉不到不影响读写事实
    void j<{ agents: AgentOption[] }>('/api/agents')
      .then((r) => setAgents(r.agents ?? []))
      .catch(() => {});
    // 整理轮跑完后由外层递增 reloadToken 触发重拉（否则面板还显示已合并的两条）
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [reloadToken]);

  const run = async (fn: () => Promise<unknown>) => {
    setBusy(true);
    setErr('');
    try {
      await fn();
      await load();
      await loadInsights();
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  };

  const add = () =>
    run(async () => {
      const text = draft.trim();
      if (!text) throw new Error('写点什么再记');
      const r = await j<{ duplicated?: boolean }>('/api/memories', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ kind, text, agentId: target || undefined }),
      });
      setDraft('');
      if (r.duplicated) throw new Error('这条已经在里面了（判重命中了旧条）');
    });

  const save = (id: string, text: string) =>
    run(async () => {
      await j('/api/memories', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ id, kind: facts.find((f) => f.id === id)?.kind ?? 'env', text, reason: '人手动修改' }),
      });
      setEditing(null);
    });

  const openHistory = (id: string) =>
    run(async () => {
      const r = await j<{ edits: FactEdit[] }>(`/api/memories/${encodeURIComponent(id)}/edits`);
      setHistory({ id, rows: r.edits ?? [] });
    });

  const rollback = (id: string) =>
    run(async () => {
      await j(`/api/memories/${encodeURIComponent(id)}/rollback`, { method: 'POST' });
      const r = await j<{ edits: FactEdit[] }>(`/api/memories/${encodeURIComponent(id)}/edits`);
      setHistory({ id, rows: r.edits ?? [] });
    });

  const removeFact = (id: string) =>
    run(() => j(`/api/memories/${encodeURIComponent(id)}`, { method: 'DELETE' }));

  const clearAll = () => {
    if (!window.confirm('清空全部环境/项目事实？只做归档（可在历史里找回），不影响偏好和技能。')) return;
    void run(async () => {
      const r = await j<{ archived?: number }>('/api/memories/clear', { method: 'POST' });
      setHistory(null);
      setErr(`已归档 ${r.archived ?? 0} 条事实（偏好与技能未受影响）`);
    });
  };

  const kw = q.trim().toLowerCase();
  const shown = kw
    ? facts.filter((f) => {
        const tag = scopeLabel(f);
        return f.text.toLowerCase().includes(kw) || tag.toLowerCase().includes(kw);
      })
    : facts;

  return (
    <div className="settings-body">
      <div className="group-title">
        环境与项目 <em className="mem-count">{kw ? `${shown.length}/${facts.length}` : facts.length} 条</em>
        {facts.length > 0 && (
          <span className="mem-tools" style={{ marginLeft: 'auto' }}>
            <input
              className="mem-search"
              value={q}
              placeholder="搜索事实…"
              onChange={(e) => setQ(e.target.value)}
              style={{ width: 150, marginRight: 6 }}
            />
            <button className="mem-btn danger" disabled={busy} onClick={clearAll} title="软归档全部环境/项目事实，不删偏好和技能">
              清空事实
            </button>
          </span>
        )}
      </div>
      <p className="field-note">
        跨会话成立的客观事实：装在哪、用的什么技术栈、端点是谁。<b>每轮按岗位装配</b>
        （全局/项目默认都读，最多 8 条 / 700 字；选了岗位就只进它的 prompt）。
        别写这次的任务，也别写「这轮先别用浏览器」这种一次性要求 ——
        它下一步就会拿着这条错误前提开工。改错了可以看「历史」回滚。
      </p>

      <div className="mem-add">
        <select
          className="mem-kind"
          value={target}
          onChange={(e) => setTarget(e.target.value)}
          title="不选 = 全局事实；选了岗位 = 只进这位 Agent 的 prompt"
        >
          <option value="">全局 / 项目</option>
          {agents.map((a) => (
            <option key={a.id} value={a.id}>
              {a.name} 私有
            </option>
          ))}
        </select>
        <select
          className="mem-kind"
          value={kind}
          onChange={(e) => setKind(e.target.value as 'env' | 'project')}
          title="环境 = 这台机器/外部世界；项目 = 某个代码库/产品的约定"
        >
          <option value="env">环境</option>
          <option value="project">项目</option>
        </select>
        <input
          value={draft}
          placeholder={kind === 'env' ? '比如：游戏根目录在 D:\\Games' : '比如：TokenBuddy 用 Rust 写'}
          maxLength={200}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') void add();
          }}
        />
        <button className="btn ghost" onClick={() => void add()} disabled={busy || !draft.trim()}>
          记住
        </button>
      </div>

      {facts.length === 0 ? (
        <p className="mem-empty">还没有任何长期事实。跑几轮之后它会自己写，也可以在上面直接加。</p>
      ) : (
        <ul className="mem-list">
          {shown.map((f) => (
            <li key={f.id} className={`mem-item${f.pinned ? ' pinned' : ''}`}>
              {editing?.id === f.id ? (
                <>
                  <input
                    className="mem-edit"
                    value={editing.text}
                    maxLength={200}
                    autoFocus
                    onChange={(e) => setEditing({ id: f.id, text: e.target.value })}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') void save(f.id, editing.text);
                      if (e.key === 'Escape') setEditing(null);
                    }}
                  />
                  <button className="mem-btn" onClick={() => void save(f.id, editing.text)}>
                    存
                  </button>
                  <button className="mem-btn" onClick={() => setEditing(null)}>
                    取消
                  </button>
                </>
              ) : (
                <>
                  <span className={`mem-tag kind-${f.kind}`}>
                    {scopeLabel(f)}
                  </span>
                  <span className="mem-text">{f.text}</span>
                  {typeof f.hits === 'number' && (
                    <span
                      className={`mem-hits${f.hits > 0 ? ' used' : ''}`}
                      title="这条事实真正被拼进提示词的次数（超预算、被挤掉的都不算）"
                    >
                      {f.hits > 0 ? `用过 ${f.hits} 次` : '还没用过'}
                    </span>
                  )}
                  <span className="mem-tools">
                    {agentScope(f) && (
                      <button
                        className={`mem-btn${shareOpen === f.id ? ' on' : ''}`}
                        title="把这条岗位私有事实授权给其他岗位读取（归属不变）"
                        onClick={() => setShareOpen(shareOpen === f.id ? '' : f.id)}
                      >
                        共享
                      </button>
                    )}
                    <button
                      className={`mem-btn${f.pinned ? ' on' : ''}`}
                      title={f.pinned ? '取消置顶' : '置顶（优先占注入预算）'}
                      onClick={() =>
                        run(() =>
                          j(`/api/memories/${encodeURIComponent(f.id)}/pin`, {
                            method: 'POST',
                            headers: { 'content-type': 'application/json' },
                            body: JSON.stringify({ pinned: !f.pinned }),
                          }),
                        )
                      }
                    >
                      {f.pinned ? '置顶中' : '置顶'}
                    </button>
                    <button className="mem-btn" onClick={() => setEditing({ id: f.id, text: f.text })}>
                      改
                    </button>
                    <button
                      className="mem-btn"
                      title="看这条改过什么、谁改的"
                      onClick={() => void openHistory(f.id)}
                    >
                      历史
                    </button>
                    <button
                      className="mem-btn danger"
                      title="回滚到上一版正文"
                      onClick={() => void rollback(f.id)}
                    >
                      回滚
                    </button>
                    <button
                      className="mem-btn danger"
                      title="归档这条（可恢复，不会物理删除）"
                      disabled={busy}
                      onClick={() => void removeFact(f.id)}
                    >
                      删
                    </button>
                  </span>
                </>
              )}

              {shareOpen === f.id && agentScope(f) && (() => {
                const a = agentScope(f)!;
                return (
                  <div className="mem-history" style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                    <span className="hint">允许读取：</span>
                    {agents
                      .filter((x) => x.id !== a.owner)
                      .map((x) => {
                        const on = a.extra.includes(x.id);
                        return (
                          <button
                            key={x.id}
                            className={`mem-btn${on ? ' on' : ''}`}
                            disabled={busy}
                            onClick={() =>
                              void saveShare(
                                f,
                                on ? a.extra.filter((id) => id !== x.id) : [...a.extra, x.id],
                                a.all,
                              )
                            }
                          >
                            {x.name}
                          </button>
                        );
                      })}
                    <button
                      className={`mem-btn${a.all ? ' on' : ''}`}
                      disabled={busy}
                      onClick={() => void saveShare(f, a.extra, !a.all)}
                    >
                      全部岗位
                    </button>
                  </div>
                );
              })()}

              {history?.id === f.id && (
                <div className="mem-history">
                  {history.rows.length === 0 ? (
                    <p className="hint">还没有历史记录。</p>
                  ) : (
                    history.rows
                      .slice()
                      .reverse()
                      .map((e) => (
                        <div className="mem-hist-row" key={e.id}>
                          <span className="mem-hist-op">{OP_LABEL[e.op] ?? e.op}</span>
                          <span className="mem-hist-body">
                            {e.oldBody ? `${e.oldBody} → ` : ''}
                            {e.newBody ?? ''}
                          </span>
                          <span className="mem-hist-meta">
                            {e.actor === 'human' ? '你' : '它'}
                            {e.ts ? ` · ${new Date(e.ts).toLocaleString()}` : ''}
                          </span>
                        </div>
                      ))
                  )}
                </div>
              )}
            </li>
          ))}
        </ul>
      )}

      {/* 可能过期：只给建议。而从没被用过，也可能只是排在预算第 9 位 ——
          所以这里绝不自动删，只提供"作废"（归档，可查历史）。 */}
      {stale.length > 0 && (
        <div className="mem-insight">
          <div className="mem-insight-title">
            可能过期（超过 30 天、从没进过提示词）
            <span className="mem-insight-hint">作废只归档，不物理删除</span>
          </div>
          <ul className="mem-list">
            {stale.map((s) => (
              <li key={s.id} className="mem-item stale">
                <span className="mem-text">{s.text}</span>
                <span className="mem-hits">放了 {s.days} 天</span>
                <span className="mem-tools">
                  <button
                    className="mem-btn danger"
                    disabled={busy}
                    onClick={() =>
                      run(() => j(`/api/memories/${encodeURIComponent(s.id)}`, { method: 'DELETE' }))
                    }
                  >
                    作废
                  </button>
                </span>
              </li>
            ))}
          </ul>
        </div>
      )}

      {/* 最近的记忆补丁：睡眠整理和手写补丁都记在这里，能看见"它半夜自己改了什么" */}
      {patches.length > 0 && (
        <div className="mem-insight">
          <div className="mem-insight-title">
            最近的记忆补丁
            <span className="mem-insight-hint">每批都留了原始行和逐行结果</span>
          </div>
          <ul className="mem-list">
            {patches.slice(0, 6).map((p) => (
              <li key={p.name} className="mem-item patch">
                <span className="mem-patch-when">
                  {p.at ? new Date(p.at).toLocaleString() : p.name}
                </span>
                <span className="mem-patch-counts">
                  {p.add ? `新增 ${p.add}` : ''}
                  {p.update ? ` · 修改 ${p.update}` : ''}
                  {p.delete ? ` · 作废 ${p.delete}` : ''}
                  {!p.add && !p.update && !p.delete ? '没有落库改动' : ''}
                </span>
                {p.skipped && p.skipped.length > 0 && (
                  <span className="mem-patch-skip" title={p.skipped.join('\n')}>
                    跳过 {p.skipped.length} 条
                  </span>
                )}
              </li>
            ))}
          </ul>
        </div>
      )}

      {err && <p className="settings-err">{err}</p>}
    </div>
  );
}
