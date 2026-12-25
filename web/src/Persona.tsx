/**
 * 助手档案：它叫什么、怎么说话、怎么叫我，以及"它记住了我什么"。
 *
 * 三处消费方：首启向导、设置里的「助手」页、App 顶层（决定要不要弹向导）。
 * 数据只在服务端一份（data/persona.json），这里不做本地副本 ——
 * 两份真话必然对不上：界面上改完、下一轮 prompt 还是旧的，最难查。
 */
import { useCallback, useEffect, useRef, useState } from 'react';

export interface MemoryItem {
  id: string;
  text: string;
  /** 分类：about / preference / env / project / lesson / trap */
  kind?: string;
  /** 置顶 = 每轮必带进 prompt */
  pinned: boolean;
  /** manual = 我写的；learned = 它跑完一轮自己记下的 */
  source: string;
  createdAt: number;
}

export interface Persona {
  assistantName: string;
  persona: string;
  userName: string;
  /** 走完首启向导才为 true —— 用它判断弹不弹，而不是"字段是不是空的" */
  onboarded: boolean;
  memories: MemoryItem[];
}

const MEM_KIND_LABEL: Record<string, string> = {
  about: '关于你',
  preference: '偏好',
  env: '环境',
  project: '项目',
  lesson: '经验',
  trap: '踩坑',
};

const MEM_KIND_ORDER = ['about', 'preference', 'env', 'project', 'lesson', 'trap'] as const;

export const EMPTY_PERSONA: Persona = {
  assistantName: '主助理',
  persona: '',
  userName: '你',
  onboarded: true, // 拉不到档案时**不要**弹向导：网络抖一下不该让人重新填一遍
  memories: [],
};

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

export function fetchPersona(): Promise<Persona> {
  return j<Persona>('/api/persona').catch(() => EMPTY_PERSONA);
}

export function savePersona(patch: {
  assistantName?: string;
  persona?: string;
  userName?: string;
  onboarded?: boolean;
  /** 首启时一次填的多条记忆，一行一条 */
  memories?: string[];
}): Promise<Persona> {
  return j<Persona>('/api/persona', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(patch),
  });
}

export function addMemory(text: string): Promise<Persona & { added?: boolean }> {
  return j<Persona & { added?: boolean }>('/api/persona/memories', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ text }),
  });
}

export function editMemory(
  id: string,
  patch: { text?: string; pinned?: boolean },
): Promise<Persona> {
  return j<Persona>(`/api/persona/memories/${encodeURIComponent(id)}`, {
    method: 'PATCH',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(patch),
  });
}

export function deleteMemory(id: string): Promise<Persona> {
  return j<Persona>(`/api/persona/memories/${encodeURIComponent(id)}`, { method: 'DELETE' });
}

/* ================================================================== *
 * 首启向导
 * ================================================================== */

/** 语气预设。点一下就填进去，之后还能接着改字 —— 只给选项不给编辑，
 *  会遇到"我就想它别那么客气"这种没处说的情况。 */
const TONES = [
  { label: '干练', text: '先给结论，少客套，不解释过程' },
  { label: '温和', text: '耐心解释，不催，遇到问题先安抚' },
  { label: '惜字', text: '能一句说完不写三句，不用 emoji' },
  { label: '随性', text: '像朋友聊天，可以开玩笑，但不油' },
];

const CALLS = ['你', '老板', '我'];

export function Onboarding({
  initial,
  onDone,
  onSkip,
}: {
  initial?: Persona | null;
  onDone: (p: Persona) => void;
  onSkip: () => void;
}) {
  const [name, setName] = useState(initial?.assistantName ?? '主助理');
  const [tone, setTone] = useState(initial?.persona ?? '');
  const [call, setCall] = useState(initial?.userName ?? '你');
  const [mem, setMem] = useState('');
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState('');

  const submit = async (skip = false) => {
    setBusy(true);
    setErr('');
    try {
      const lines = mem
        .split('\n')
        .map((s) => s.trim())
        .filter(Boolean);
      const p = await savePersona(
        skip
          ? { onboarded: true }
          : {
              assistantName: name,
              persona: tone,
              userName: call,
              onboarded: true,
              memories: lines,
            },
      );
      onDone(p);
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="settings-mask">
      <div className="settings wizard">
        <header className="settings-head">
          <b>先认识一下</b>
          <span className="wizard-sub">这四样决定它怎么跟你说话，以后在「设置 → 助手」里随时能改</span>
          <button className="settings-x" onClick={onSkip} aria-label="稍后再说" title="稍后再说">
            ×
          </button>
        </header>

        <div className="settings-body">
          <div className="group-title">它叫什么</div>
          <label className="row">
            <span>名字</span>
            <input
              value={name}
              maxLength={24}
              placeholder="主助理"
              onChange={(e) => setName(e.target.value)}
            />
          </label>
          <p className="field-note">
            这个名字会出现在它的每一条自我说明里。叫「小七」还是叫「老陈」都行 ——
            叫得顺口，你才会真的去用它。
          </p>

          <div className="group-title">它怎么跟你说话</div>
          <div className="tone-chips">
            {TONES.map((t) => {
              const on = tone.includes(t.text);
              return (
                <button
                  key={t.label}
                  className={`tone-chip${on ? ' on' : ''}`}
                  onClick={() => setTone(on ? tone.replace(t.text, '').trim() : `${tone} ${t.text}`.trim())}
                >
                  {t.label}
                </button>
              );
            })}
          </div>
          <label className="row">
            <span>语气</span>
            <input
              value={tone}
              placeholder="点上面的词，或者自己写一句（留空就是正常说话）"
              onChange={(e) => setTone(e.target.value)}
            />
          </label>

          <div className="group-title">它叫你什么</div>
          <div className="tone-chips">
            {CALLS.map((c) => (
              <button
                key={c}
                className={`tone-chip${call === c ? ' on' : ''}`}
                onClick={() => setCall(c)}
              >
                {c}
              </button>
            ))}
          </div>
          <label className="row">
            <span>称呼</span>
            <input value={call} maxLength={24} onChange={(e) => setCall(e.target.value)} />
          </label>

          <div className="group-title">关于你的记忆</div>
          <textarea
            className="wizard-mem"
            rows={5}
            value={mem}
            placeholder={'一行一条，它会一直记着。比如：\n我在做游戏 mod，别给我 "点击这里" 这种步骤\n交付先给结论，再给依据\n不要用 emoji'}
            onChange={(e) => setMem(e.target.value)}
          />
          <p className="field-note">
            现在想不到就不写 —— 以后聊着聊着，它会自己把值得记的记下来（能在设置里删）。
            这里写的会<b>每轮都带进它的上下文</b>，所以只写「长期成立」的事，别写这次的任务。
          </p>
          {err && <p className="settings-err">{err}</p>}
        </div>

        <footer className="settings-foot">
          <button className="btn ghost" onClick={() => void submit(true)} disabled={busy}>
            跳过，先用默认
          </button>
          <span className="grow" />
          <button className="btn primary" onClick={() => void submit(false)} disabled={busy}>
            {busy ? '保存中…' : '就这样，开始用'}
          </button>
        </footer>
      </div>
    </div>
  );
}

/* ================================================================== *
 * 设置 → 助手
 * ================================================================== */

export function PersonaPanel({
  persona,
  onChange,
  onOnboard,
}: {
  persona: Persona;
  onChange: (p: Persona) => void;
  onOnboard: () => void;
}) {
  const [name, setName] = useState(persona.assistantName);
  const [tone, setTone] = useState(persona.persona);
  const [call, setCall] = useState(persona.userName);
  const [draft, setDraft] = useState('');
  const [err, setErr] = useState('');
  const [saved, setSaved] = useState('');
  const [editing, setEditing] = useState<{ id: string; text: string } | null>(null);
  const [memKind, setMemKind] = useState<string>('all');
  const [memQuery, setMemQuery] = useState('');
  const timer = useRef<number | null>(null);

  // 外部（首启向导 / 别的页签）改完之后要把三个框同步过来，
  // 否则人看到的是旧名字，会以为保存没生效
  useEffect(() => {
    setName(persona.assistantName);
    setTone(persona.persona);
    setCall(persona.userName);
  }, [persona.assistantName, persona.persona, persona.userName]);

  /** 三项身份是**边打边存**（防抖 700ms）：没有"保存"按钮，
   *  但也不能每敲一个字符就写一次盘 */
  const persist = useCallback(
    (patch: { assistantName?: string; persona?: string; userName?: string }) => {
      if (timer.current) window.clearTimeout(timer.current);
      timer.current = window.setTimeout(() => {
        savePersona(patch)
          .then((p) => {
            onChange(p);
            setSaved('已保存');
            setErr('');
          })
          .catch((e) => setErr(String((e as Error)?.message ?? e)));
      }, 700);
    },
    [onChange],
  );

  useEffect(() => {
    if (!saved) return;
    const t = window.setTimeout(() => setSaved(''), 1600);
    return () => window.clearTimeout(t);
  }, [saved]);

  const add = async () => {
    const t = draft.trim();
    if (!t) return;
    try {
      const p = await addMemory(t);
      onChange(p);
      setDraft('');
      setErr(p.added === false ? '这条已经记着了' : '');
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    }
  };

  const rows = [...persona.memories]
    .filter((m) => {
      const kind = m.kind ?? 'about';
      if (memKind !== 'all' && kind !== memKind) return false;
      const q = memQuery.trim().toLowerCase();
      return !q || m.text.toLowerCase().includes(q);
    })
    .sort((a, b) =>
      a.pinned === b.pinned ? b.createdAt - a.createdAt : a.pinned ? -1 : 1,
    );

  const kindCounts = persona.memories.reduce<Record<string, number>>((acc, m) => {
    const k = m.kind ?? 'about';
    acc[k] = (acc[k] ?? 0) + 1;
    return acc;
  }, {});

  return (
    <div className="settings-body">
      <div className="group-title">它叫什么</div>
      <label className="row">
        <span>名字</span>
        <input
          value={name}
          maxLength={24}
          onChange={(e) => {
            setName(e.target.value);
            persist({ assistantName: e.target.value });
          }}
        />
      </label>

      <div className="group-title">它怎么跟你说话</div>
      <label className="row">
        <span>语气</span>
        <input
          value={tone}
          placeholder="比如：先给结论，少客套"
          onChange={(e) => {
            setTone(e.target.value);
            persist({ persona: e.target.value });
          }}
        />
      </label>

      <div className="group-title">它叫你什么</div>
      <label className="row">
        <span>称呼</span>
        <input
          value={call}
          maxLength={24}
          onChange={(e) => {
            setCall(e.target.value);
            persist({ userName: e.target.value });
          }}
        />
      </label>

      <p className="field-note">
        这三项改动会立刻进下一轮的 prompt —— 不用重启。它现在的自我介绍是
        「{name || '主助理'}」，叫你「{call || '你'}」。
      </p>

      <div className="group-title">
        长期记忆 <em className="mem-count">{persona.memories.length} 条</em>
      </div>
      <p className="field-note">
        不只是“你的事”：也记环境与项目事实、可复用的打法、踩过的坑。置顶的每轮必带；
        其余按分类挑最近的进上下文。带「学会」的是它自己整理的，觉得不对可以删。
      </p>
      <div className="mem-filter">
        <button className={memKind === 'all' ? 'cur' : ''} onClick={() => setMemKind('all')}>
          全部 {persona.memories.length}
        </button>
        {MEM_KIND_ORDER.filter((k) => (kindCounts[k] ?? 0) > 0).map((k) => (
          <button key={k} className={memKind === k ? 'cur' : ''} onClick={() => setMemKind(k)}>
            {MEM_KIND_LABEL[k]} {kindCounts[k]}
          </button>
        ))}
        <input
          value={memQuery}
          placeholder="搜记忆…"
          onChange={(e) => setMemQuery(e.target.value)}
        />
      </div>

      <div className="mem-add">
        <input
          value={draft}
          placeholder="加一条：偏好 / 环境 / 项目约束 / 踩坑经验"
          maxLength={200}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') void add();
          }}
        />
        <button className="btn ghost" onClick={() => void add()} disabled={!draft.trim()}>
          记住
        </button>
      </div>

      {rows.length === 0 ? (
        <p className="mem-empty">
          {persona.memories.length === 0
            ? '还什么都没记。聊几轮之后它会自己沉淀；也可以在上面直接写。'
            : '这个分类/关键词下没有记忆。换个分类或清空搜索。'}
        </p>
      ) : (
        <ul className="mem-list">
          {rows.map((m) => (
            <li key={m.id} className={`mem-item${m.pinned ? ' pinned' : ''}`}>
              {editing?.id === m.id ? (
                <>
                  <input
                    className="mem-edit"
                    value={editing.text}
                    maxLength={200}
                    autoFocus
                    onChange={(e) => setEditing({ id: m.id, text: e.target.value })}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') {
                        editMemory(m.id, { text: editing.text })
                          .then((p) => {
                            onChange(p);
                            setEditing(null);
                          })
                          .catch((e2) => setErr(String((e2 as Error)?.message ?? e2)));
                      }
                      if (e.key === 'Escape') setEditing(null);
                    }}
                  />
                  <button
                    className="mem-btn"
                    onClick={() =>
                      editMemory(m.id, { text: editing.text })
                        .then((p) => {
                          onChange(p);
                          setEditing(null);
                        })
                        .catch((e2) => setErr(String((e2 as Error)?.message ?? e2)))
                    }
                  >
                    存
                  </button>
                  <button className="mem-btn" onClick={() => setEditing(null)}>
                    取消
                  </button>
                </>
              ) : (
                <>
                  <span className={`mem-tag mem-kind-${m.kind ?? 'about'}`}>
                    {MEM_KIND_LABEL[m.kind ?? 'about'] ?? '关于你'}
                  </span>
                  <span className="mem-text">{m.text}</span>
                  {m.source === 'learned' && <span className="mem-tag">学会</span>}
                  <span className="mem-tools">
                    <button
                      className={`mem-btn${m.pinned ? ' on' : ''}`}
                      title={m.pinned ? '取消置顶' : '置顶（每轮必带）'}
                      onClick={() =>
                        editMemory(m.id, { pinned: !m.pinned })
                          .then(onChange)
                          .catch((e) => setErr(String((e as Error)?.message ?? e)))
                      }
                    >
                      {m.pinned ? '置顶中' : '置顶'}
                    </button>
                    <button className="mem-btn" onClick={() => setEditing({ id: m.id, text: m.text })}>
                      改
                    </button>
                    <button
                      className="mem-btn danger"
                      title="删掉这条"
                      onClick={() =>
                        deleteMemory(m.id)
                          .then(onChange)
                          .catch((e) => setErr(String((e as Error)?.message ?? e)))
                      }
                    >
                      删
                    </button>
                  </span>
                </>
              )}
            </li>
          ))}
        </ul>
      )}

      {err && <p className="settings-err">{err}</p>}
      {saved && <p className="settings-status ok">{saved}</p>}

      <div className="group-title">重新走一遍</div>
      <p className="field-note">
        想从头再填一遍（换名字、换语气、重写记忆）就点这里 —— 原来的记忆不会被清空。
      </p>
      <div>
        <button className="btn ghost" onClick={onOnboard}>
          重新引导
        </button>
      </div>
    </div>
  );
}
