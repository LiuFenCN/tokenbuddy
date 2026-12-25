/**
 * 台账：待确认候选 + 已记主体。
 *
 * 回合后抽取出来的东西先躺在「待确认」里 —— 那是模型**推断**的，不是用户明说的；
 * 没点「记下」之前它不会进任何一轮的提示词。托管档（安装设置里 approval=steward）
 * 会自动采纳，这里同样看得到（来源标 steward），可以照样丢掉。
 */
import { useEffect, useState } from 'react';

interface Candidate {
  id: string;
  kind: string;
  name: string;
  body: string;
  attrs: string;
  confidence: number;
  source: string;
  run_id?: string | null;
  status: string;
  created_at: number;
}

interface Entity {
  id: string;
  kind: string;
  name: string;
  attrs: string;
  status: string;
  created_at: number;
  updated_at: number;
}

interface LastEvent {
  body: string;
  source: string;
  at: number;
}

interface EntityRow {
  entity: Entity;
  last?: LastEvent | null;
}

async function j<T>(url: string, init?: RequestInit): Promise<T> {
  const r = await fetch(url, { cache: 'no-store', ...init });
  const body = (await r.json().catch(() => null)) as unknown;
  if (!r.ok) {
    const msg =
      (body as { error?: string } | null)?.error ?? `HTTP ${r.status} ${r.statusText}`;
    throw new Error(msg);
  }
  return body as T;
}

function fmt(ms?: number | null): string {
  if (!ms) return '';
  return new Date(ms).toLocaleString();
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

const KINDS = ['全部', '资产', '爱好', '项目', '人', '账号', '设备', '其他'];

export function LedgerPanel() {
  const [cands, setCands] = useState<Candidate[]>([]);
  const [rows, setRows] = useState<EntityRow[]>([]);
  const [kind, setKind] = useState('全部');
  const [q, setQ] = useState('');
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState('');

  const loadCands = async () => {
    try {
      const r = await j<{ candidates: Candidate[] }>(
        '/api/ledger/candidates?status=pending&limit=30',
      );
      setCands(r.candidates ?? []);
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    }
  };

  const loadEntities = async () => {
    const params = new URLSearchParams({ limit: '60' });
    if (kind !== '全部') params.set('kind', kind);
    if (q.trim()) params.set('q', q.trim());
    try {
      const r = await j<{ entities: EntityRow[] }>(`/api/ledger/entities?${params}`);
      setRows(r.entities ?? []);
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    }
  };

  useEffect(() => {
    void loadCands();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    void loadEntities();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [kind]);

  const decide = async (c: Candidate, accept: boolean) => {
    setBusy(true);
    setErr('');
    try {
      await j(`/api/ledger/candidates/${encodeURIComponent(c.id)}`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ decision: accept ? 'accept' : 'reject' }),
      });
      setCands((cur) => cur.filter((x) => x.id !== c.id));
      if (accept) await loadEntities();
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="settings-body">
      <div className="group-title">
        待确认 <em className="mem-count">{cands.length} 条</em>
      </div>
      <p className="field-note">
        每轮结束后它自己挑出来的"长期事实"。<b>没点「记下」就不进提示词</b> ——
        推断错一条，后面每轮都会拿它当前提，所以这里宁少不多。
        托管档（运行设置里 approval=steward）会自动采纳，来源会标 steward，记错了照样能丢。
      </p>

      {cands.length === 0 ? (
        <p className="mem-empty">没有待确认的。跑几轮聊到资产、项目、设备时会自己往里攒。</p>
      ) : (
        <ul className="mem-list">
          {cands.map((c) => (
            <li key={c.id} className="mem-item">
              <span className={`mem-tag kind-${c.kind}`}>{c.kind}</span>
              <span className="mem-text">
                <b>{c.name}</b> · {c.body}
                {attrText(c.attrs) ? `（${attrText(c.attrs)}）` : ''}
              </span>
              <span className="mem-hits" title="模型自己的把握度，不是你的确认">
                {Math.round(c.confidence * 100)}%
              </span>
              <span className="mem-tools">
                <button
                  className="mem-btn on"
                  disabled={busy}
                  onClick={() => void decide(c, true)}
                >
                  记下
                </button>
                <button
                  className="mem-btn danger"
                  disabled={busy}
                  onClick={() => void decide(c, false)}
                >
                  丢掉
                </button>
              </span>
              <span className="mem-hist-meta">
                {c.source === 'steward' ? '托管自动' : '抽取'} · {fmt(c.created_at)}
              </span>
            </li>
          ))}
        </ul>
      )}

      <div className="group-title" style={{ marginTop: 18 }}>
        已记 <em className="mem-count">{rows.length} 条</em>
      </div>
      <div className="mem-add">
        <select className="mem-kind" value={kind} onChange={(e) => setKind(e.target.value)}>
          {KINDS.map((k) => (
            <option key={k} value={k}>
              {k}
            </option>
          ))}
        </select>
        <input
          value={q}
          placeholder="按名称或 id 找，比如 相机 / 星火"
          maxLength={40}
          onChange={(e) => setQ(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') void loadEntities();
          }}
        />
        <button className="btn ghost" onClick={() => void loadEntities()} disabled={busy}>
          查
        </button>
      </div>

      {rows.length === 0 ? (
        <p className="mem-empty">
          台账是空的。你可以直接跟我说「记一下：主机 64G 内存」，或者等它在候选里攒出来。
        </p>
      ) : (
        <ul className="mem-list">
          {rows.map(({ entity, last }) => (
            <li key={entity.id} className="mem-item">
              <span className={`mem-tag kind-${entity.kind}`}>{entity.kind}</span>
              <span className="mem-text">
                <b>{entity.name}</b>
                {attrText(entity.attrs) ? ` · ${attrText(entity.attrs)}` : ''}
                {last ? ` · 最近：${last.body}` : ''}
              </span>
              <span className="mem-hits">{entity.status}</span>
              <span className="mem-hist-meta">
                {last ? `${last.source === 'steward' ? '托管' : last.source === 'manual' ? '你' : '运行'} · ${fmt(last.at)}` : fmt(entity.updated_at)}
              </span>
            </li>
          ))}
        </ul>
      )}

      {err && <p className="settings-err">{err}</p>}
    </div>
  );
}
