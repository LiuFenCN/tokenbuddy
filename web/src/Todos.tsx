/**
 * 长任务待办清单。
 *
 * 数据源头在服务端 `data/todos/<session>.json`：一次长任务（≥2 个任务）跑完，
 * 编排器就把图里的任务抄进来；这里的勾选/续跑都直接改那份文件。
 *
 * “继续未完成”不走规划器：服务端把 pending/failed 项按顺序排成一条依赖链，
 * 用 preset plan 直接开工——重新拆一遍图很可能改写标题，还把做完的又排进来。
 */
import { useCallback, useEffect, useRef, useState } from 'react';

type Todo = {
  id: string;
  title: string;
  goal: string;
  agent: string;
  status: 'pending' | 'in_progress' | 'done' | 'failed' | 'skipped' | string;
  run_id: string;
  updated_at: number;
  /** 空 / `user` = 用户写的；`agent` = Agent 用 update_plan 登记的 */
  origin?: string;
};

const LABEL: Record<string, string> = {
  pending: '待做',
  in_progress: '执行中',
  done: '完成',
  failed: '失败',
  skipped: '已跳过',
};

function statusTone(s: string): string {
  if (s === 'done') return 'ok';
  if (s === 'failed') return 'bad';
  if (s === 'skipped') return 'dim';
  if (s === 'in_progress') return 'run';
  return 'todo';
}

export function Todos({
  sessionId,
  running,
  onStarted,
  showInfo,
  showError,
}: {
  sessionId: string | null;
  running: boolean;
  onStarted: () => void;
  showInfo: (t: string) => void;
  showError: (t: string) => void;
}) {
  const [items, setItems] = useState<Todo[]>([]);
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState('');
  const [addOpen, setAddOpen] = useState(false);
  const [newTitle, setNewTitle] = useState('');
  const [newGoal, setNewGoal] = useState('');
  const [dragId, setDragId] = useState<string | null>(null);
  const dragRef = useRef<string | null>(null);

  const load = useCallback(async () => {
    if (!sessionId) {
      setItems([]);
      return;
    }
    try {
      const r = await fetch(`/api/todos?session=${encodeURIComponent(sessionId)}`, {
        cache: 'no-store',
      });
      const d = (await r.json().catch(() => null)) as { ok?: boolean; items?: Todo[] } | null;
      if (r.ok && d?.ok) setItems(d.items ?? []);
    } catch {
      // 拉不到不影响对话；下一次轮询会重试
    }
  }, [sessionId]);

  useEffect(() => {
    void load();
    const t = window.setInterval(() => void load(), 6000);
    return () => window.clearInterval(t);
  }, [load]);

  const pending = items.filter((i) => i.status !== 'done' && i.status !== 'skipped');
  const doneCount = items.filter((i) => i.status === 'done').length;

  const toggle = async (it: Todo) => {
    const next = it.status === 'done' ? 'pending' : 'done';
    setBusy(true);
    setMsg('');
    try {
      const r = await fetch('/api/todos/status', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ session: sessionId, id: it.id, status: next }),
      });
      const d = (await r.json().catch(() => null)) as { ok?: boolean; error?: string } | null;
      if (!r.ok || !d?.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
      setItems((cur) => cur.map((x) => (x.id === it.id ? { ...x, status: next } : x)));
    } catch (e) {
      showError(`改状态失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setBusy(false);
    }
  };

  const add = async () => {
    if (!sessionId || busy) return;
    const title = newTitle.trim();
    if (!title) return;
    setBusy(true);
    try {
      const r = await fetch('/api/todos/add', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ session: sessionId, title, goal: newGoal.trim() }),
      });
      const d = (await r.json().catch(() => null)) as { ok?: boolean; error?: string } | null;
      if (!r.ok || !d?.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
      setNewTitle('');
      setNewGoal('');
      setAddOpen(false);
      await load();
    } catch (e) {
      showError(`新增失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setBusy(false);
    }
  };

  const del = async (it: Todo) => {
    if (!sessionId || busy) return;
    setBusy(true);
    try {
      const r = await fetch('/api/todos/delete', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ session: sessionId, id: it.id }),
      });
      const d = (await r.json().catch(() => null)) as { ok?: boolean; error?: string } | null;
      if (!r.ok || !d?.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
      setItems((cur) => cur.filter((x) => x.id !== it.id));
    } catch (e) {
      showError(`移除失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setBusy(false);
    }
  };

  /** 拖到 target 上：本地先重排（不等网络），再按新顺序落盘。 */
  const dropOn = async (target: Todo) => {
    const from = dragRef.current;
    dragRef.current = null;
    setDragId(null);
    if (!sessionId || !from || from === target.id) return;
    const cur = items;
    const fromIdx = cur.findIndex((x) => x.id === from);
    const toIdx = cur.findIndex((x) => x.id === target.id);
    if (fromIdx < 0 || toIdx < 0) return;
    const next = [...cur];
    const [moved] = next.splice(fromIdx, 1);
    next.splice(toIdx, 0, moved);
    setItems(next);
    try {
      const r = await fetch('/api/todos/reorder', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ session: sessionId, ids: next.map((x) => x.id) }),
      });
      const d = (await r.json().catch(() => null)) as { ok?: boolean; error?: string } | null;
      if (!r.ok || !d?.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
    } catch (e) {
      showError(`排序没保存上：${String((e as Error)?.message ?? e)}`);
      void load();
    }
  };

  const cont = async () => {
    if (!sessionId || busy || running || !pending.length) return;
    setBusy(true);
    setMsg('');
    try {
      const r = await fetch(`/api/sessions/${encodeURIComponent(sessionId)}/todos/continue`, {
        method: 'POST',
      });
      const d = (await r.json().catch(() => null)) as {
        ok?: boolean;
        error?: string;
        count?: number;
      } | null;
      if (!r.ok || !d?.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
      showInfo(`已开始按顺序做剩下 ${d?.count ?? pending.length} 项`);
      setMsg('已交给主助理，按清单顺序往下做');
      // 新 run 的 turn 落库有一点点延迟；给对话流一拍再重取。
      window.setTimeout(onStarted, 1200);
    } catch (e) {
      showError(`续跑失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setBusy(false);
    }
  };

  if (!sessionId) {
    return <p className="ctx-empty">先打开一个会话，待办才会挂到它名下。</p>;
  }

  return (
    <div className="ctx-list todo-list">
      <div className="ctx-head">
        <b>待办清单</b>
        <span>
          {pending.length} 项未完成 · {doneCount} 项已完
        </span>
        <button
          className="todo-new"
          title="手动新增一条待办"
          aria-label="新增待办"
          onClick={() => setAddOpen((v) => !v)}
        >
          {addOpen ? '收起' : '+ 新增'}
        </button>
      </div>

      {addOpen && (
        <div className="todo-add-form">
          <input
            value={newTitle}
            maxLength={120}
            placeholder="标题，例如：整理采访录音"
            onChange={(e) => setNewTitle(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter') void add();
            }}
          />
          <textarea
            value={newGoal}
            maxLength={2000}
            placeholder="具体要做什么（可空；空了就拿标题当目标）"
            onChange={(e) => setNewGoal(e.target.value)}
          />
          <div className="todo-add-actions">
            <button className="todo-go" disabled={busy || !newTitle.trim()} onClick={() => void add()}>
              添加到清单
            </button>
            <button className="todo-refresh" onClick={() => setAddOpen(false)}>
              取消
            </button>
          </div>
        </div>
      )}

      {items.length === 0 && (
        <p className="ctx-empty">
          还没有待办。这里放的是<b>按任务目标排的计划</b>：一次拆成 2 个以上任务的长任务
          会按计划自动进清单；执行失败的不进来（失败记在运行记录里）。
          也可以点右上角「+ 新增」自己排。
        </p>
      )}

      {items.map((it) => (
        <div
          className={`todo-row ${it.status} ${dragId === it.id ? 'dragging' : ''}`}
          key={it.id}
          draggable
          onDragStart={(e) => {
            dragRef.current = it.id;
            setDragId(it.id);
            e.dataTransfer.effectAllowed = 'move';
            e.dataTransfer.setData('text/plain', it.id);
          }}
          onDragOver={(e) => {
            if (dragRef.current && dragRef.current !== it.id) e.preventDefault();
          }}
          onDrop={(e) => {
            e.preventDefault();
            void dropOn(it);
          }}
          onDragEnd={() => {
            dragRef.current = null;
            setDragId(null);
          }}
        >
          <span className="todo-grip" title="拖动调整顺序" aria-hidden="true">
            ⋮⋮
          </span>
          <button
            className={`todo-check ${it.status === 'done' ? 'on' : ''}`}
            title={
              it.status === 'in_progress' && running
                ? '这一条正在执行，等它跑完'
                : it.status === 'done'
                  ? '标回未完成'
                  : '标记完成'
            }
            aria-label={it.status === 'done' ? '标回未完成' : '标记完成'}
            disabled={busy || (running && it.status === 'in_progress')}
            onClick={() => void toggle(it)}
          >
            {it.status === 'done' ? '✓' : ''}
          </button>
          <div className="todo-main" title={`${it.title}\n\n${it.goal}`}>
            <b>
              {it.title}
              {it.origin === 'agent' && (
                <span className="todo-origin" title="Agent 自己排的步骤，可随时删；它不会动你手写的条目">
                  计划
                </span>
              )}
            </b>
            <em>{it.goal}</em>
          </div>
          <span className={`todo-tag ${statusTone(it.status)}`}>{LABEL[it.status] ?? it.status}</span>
          <button
            className="todo-del"
            title="从清单移除（不会删工作区文件）"
            aria-label={`移除 ${it.title}`}
            disabled={busy}
            onClick={() => void del(it)}
          >
            ✕
          </button>
        </div>
      ))}

      {items.length > 0 && (
        <div className="todo-actions">
          <button className="todo-go" disabled={busy || running || !pending.length} onClick={() => void cont()}>
            {running ? '正在跑…' : `继续未完成（${pending.length}）`}
          </button>
          <button className="todo-refresh" disabled={busy} onClick={() => void load()}>
            刷新
          </button>
        </div>
      )}
      {msg && <p className="todo-note">{msg}</p>}
      {items.length > 0 && (
        <p className="todo-help">
          拖左边把手可以调顺序；续跑按当前顺序串成依赖链，一项一项做，已完成的不会再做。
          打勾 = 标记完成，再点一次可改回待做。
        </p>
      )}
    </div>
  );
}
