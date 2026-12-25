/**
 * 团队设置：主助理 + 子 Agent 岗位表，谁在团队里、各管什么、手上有什么工具。
 *
 * 两份数据、两个接口，刻意不合并：
 * - 主助理的名字/性格在**助手档案**（`data/persona.json`，`/api/persona`）——
 *   那是"它是谁"；这里只改它的职责（`data/team.json` 的 `main.role`）。
 * - 子 Agent 整表替换（POST /api/agents），保存即重建装配。
 * 前端不维护第二份真话。
 */
import { useEffect, useRef, useState } from 'react';
import type { AgentSpecView, DeptScopeView, DeptView, TeamView } from './store';
import { EMPTY_PERSONA, savePersona, type Persona } from './Persona';

async function j<T>(url: string, init?: RequestInit): Promise<T> {
  const r = await fetch(url, init);
  const body = (await r.json().catch(() => null)) as unknown;
  if (!r.ok) {
    const msg =
      (body as { error?: string } | null)?.error ?? `HTTP ${r.status} ${r.statusText}`;
    throw new Error(msg);
  }
  // 200 但拿不到 JSON：多半是**旧版本服务**（没有这个接口，SPA 兜底回了 index.html）。
  // 照实说，别让人对着 "Cannot read properties of null" 猜。
  if (body == null) {
    throw new Error('服务端没有这个接口 —— 多半是程序还是旧版本，重启一下就好');
  }
  return body as T;
}

export function fetchTeam(): Promise<TeamView> {
  return j<TeamView>('/api/agents');
}

function saveTeam(
  agents: AgentSpecView[],
  mainRole: string,
  departments: DeptView[],
): Promise<TeamView> {
  return j<TeamView>('/api/agents', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      agents,
      main: { role: mainRole },
      departments: departments.map((d) => ({
        id: d.id,
        name: d.name,
        lead: d.lead,
        role: d.role,
        leadHuman: d.leadHuman ?? '',
      })),
    }),
  });
}

/** 旧后端不返回部门表：按岗位上的 dept 字符串反推一份，界面不至于空着。 */
function deriveDepts(agents: AgentSpecView[]): DeptView[] {
  const out: DeptView[] = [];
  for (const a of agents) {
    const name = (a.dept ?? '').trim();
    if (!name || out.some((d) => d.name === name)) continue;
    out.push({ id: `dept-${out.length + 1}`, name, lead: '', role: '' });
  }
  return out;
}

/** 旧后端没有 memory 字段：按默认边界补全，保存时带回完整对象。 */
function memoryOf(a: { memory?: AgentSpecView['memory'] }): NonNullable<AgentSpecView['memory']> {
  return {
    readGlobal: a.memory?.readGlobal ?? true,
    readProject: a.memory?.readProject ?? true,
    readPrivate: a.memory?.readPrivate ?? true,
    readPeerPrivate: a.memory?.readPeerPrivate ?? false,
    canLearn: a.memory?.canLearn ?? true,
    cannotLearn: a.memory?.cannotLearn ?? [],
  };
}

/** 禁用学习主题：中英文逗号/分号/换行都能分开。 */
function splitLearnTopics(v: string): string[] {
  return v
    .split(/[，,;；、\n]/)
    .map((s) => s.trim())
    .filter(Boolean)
    .slice(0, 24);
}

function resetTeam(): Promise<TeamView> {
  return j<TeamView>('/api/agents/reset', { method: 'POST' });
}

interface SuggestRow {
  id: string;
  name: string;
  tools: string[];
  changed: boolean;
}

/** 账号（人）：一个账号最多绑一个 Agent，部门跟 Agent 的岗位走。 */
interface AccountView {
  id: string;
  name: string;
  department: string;
  agentId: string;
  note: string;
  /** 这个人的习惯/偏好：托管时绑定的 Agent 照它决策。 */
  habits: string;
}

function saveAccount(row: Partial<AccountView>): Promise<{ account: AccountView }> {
  return j<{ account: AccountView }>('/api/accounts', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(row),
  });
}

function suggestTools(agents: AgentSpecView[]): Promise<{ agents: SuggestRow[] }> {
  return j<{ agents: SuggestRow[] }>('/api/agents/suggest', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ agents }),
  });
}

export function TeamPanel({
  onSaved,
  onPersona,
}: {
  onSaved: (agents: AgentSpecView[]) => void;
  onPersona?: (p: Persona) => void;
}) {
  const [team, setTeam] = useState<TeamView | null>(null);
  const [agents, setAgents] = useState<AgentSpecView[]>([]);
  /** 主 Agent 的运行时装配条目：设置页不展示成子 Agent，但保存时要原样带回去 */
  const [mainAgent, setMainAgent] = useState<AgentSpecView | null>(null);
  /** 主助理的职责（随岗位表一起存）；名字/性格走档案 */
  const [mainRole, setMainRole] = useState('');
  const [persona, setPersona] = useState<Persona>(EMPTY_PERSONA);
  /** 组织架构：部门是一等数据（有部门长、有职责），不再是岗位上的一个字符串 */
  const [depts, setDepts] = useState<DeptView[]>([]);
  /** 账号（人）：绑定到 Agent 的人，一个岗位只能挂一个人 */
  const [accounts, setAccounts] = useState<AccountView[]>([]);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState('');
  const [note, setNote] = useState('');
  const personaTimer = useRef<number | null>(null);

  useEffect(() => {
    let alive = true;
    void Promise.all([
      fetchTeam(),
      j<Persona>('/api/persona').catch(() => EMPTY_PERSONA),
      j<{ accounts: AccountView[] }>('/api/accounts').catch(() => ({ accounts: [] })),
    ])
      .then(([t, p, acc]) => {
        if (!alive) return;
        setTeam(t);
        setMainAgent(t.agents.find((a) => a.id === 'main' || a.id === 'planner') ?? null);
        setAgents(t.agents.filter((a) => a.id !== 'main' && a.id !== 'planner'));
        setMainRole(t.main?.role ?? '');
        setDepts(t.departments ?? deriveDepts(t.agents));
        setPersona(p);
        setAccounts(acc.accounts ?? []);
      })
      .catch((e) => alive && setErr(String((e as Error)?.message ?? e)));
    return () => {
      alive = false;
    };
  }, []);

  /** 名字/性格边打边存（防抖 700ms，落档案接口） */
  const patchPersona = (p: Partial<Persona>) => {
    const next = { ...persona, ...p };
    setPersona(next);
    // 顶栏、气泡、右栏是同一份名字：改一个字就立刻同步，不等防抖保存回执。
    onPersona?.(next);
    if (personaTimer.current) window.clearTimeout(personaTimer.current);
    personaTimer.current = window.setTimeout(() => {
      void savePersona({
        assistantName: next.assistantName,
        persona: next.persona,
      })
        .then((saved) => onPersona?.(saved))
        .catch((e) => setErr(String((e as Error)?.message ?? e)));
    }, 700);
  };

  const patch = (idx: number, p: Partial<AgentSpecView>) => {
    setAgents((list) => list.map((a, i) => (i === idx ? { ...a, ...p } : a)));
    setNote('');
  };

  const toggleTool = (idx: number, name: string) => {
    setAgents((list) =>
      list.map((a, i) => {
        if (i !== idx) return a;
        const has = a.tools.includes(name);
        return { ...a, tools: has ? a.tools.filter((t) => t !== name) : [...a.tools, name] };
      }),
    );
    setNote('');
  };

  const toggleMemory = (
    idx: number,
    key: 'readGlobal' | 'readProject' | 'readPrivate',
    on: boolean,
  ) => {
    setAgents((list) =>
      list.map((a, i) =>
        i === idx
          ? { ...a, memory: { ...memoryOf(a), [key]: on, readPeerPrivate: false } }
          : a,
      ),
    );
    setNote('');
  };

  const patchLearn = (
    idx: number,
    patch: Partial<Pick<NonNullable<AgentSpecView['memory']>, 'canLearn' | 'cannotLearn'>>,
  ) => {
    setAgents((list) =>
      list.map((a, i) =>
        i === idx ? { ...a, memory: { ...memoryOf(a), ...patch } } : a,
      ),
    );
    setNote('');
  };

  const patchMainLearn = (
    patch: Partial<Pick<NonNullable<AgentSpecView['memory']>, 'canLearn' | 'cannotLearn'>>,
  ) => {
    setMainAgent((a) =>
      a ? { ...a, memory: { ...memoryOf(a), ...patch } } : a,
    );
    setNote('');
  };

  const addAgent = () => {
    // id 留空：后端会按位次发一个（agent1/agent2…），中文名也不用操心 slug
    setAgents((l) => [
      ...l,
      { id: '', name: `新助手${l.length > 0 ? l.length + 1 : ''}`, role: '', avatar: '', tools: ['fs.list', 'fs.read'], enabled: true, authority: 'specialist', memory: { readGlobal: true, readProject: true, readPrivate: true, readPeerPrivate: false, canLearn: true, cannotLearn: [] } },
    ]);
    setNote('');
  };

  /** 全员（含主 Agent）：部门人数、部门长候选都按这份算 */
  const everyone = [...(mainAgent ? [mainAgent] : []), ...agents];

  /** 改名连带改成员：部门名是成员的归属键，只改表头会让所有人掉出这个部门 */
  const renameDept = (di: number, name: string) => {
    const old = depts[di]?.name ?? '';
    setDepts((list) => list.map((d, i) => (i === di ? { ...d, name } : d)));
    // 成员跟着改名：部门名是成员的归属键，只改表头会让所有人掉出这个部门
    const move = (a: AgentSpecView): AgentSpecView =>
      (a.dept ?? '') === old ? { ...a, dept: name } : a;
    setAgents((al) => al.map(move));
    setMainAgent((m) => (m ? move(m) : m));
    setNote('');
  };

  /** 部门权限开关：缺省视为开，点一下才变成明确的关 */
  const toggleScope = (di: number, key: keyof DeptScopeView) => {
    setDepts((l) =>
      l.map((d, i) => {
        if (i !== di) return d;
        const on = d.scope?.[key] !== false;
        return { ...d, scope: { ...d.scope, [key]: !on } };
      }),
    );
    setNote('');
  };

  const addDept = () => {
    setDepts((l) => [
      ...l,
      { id: `dept-${l.length + 1}`, name: `新部门${l.length + 1}`, lead: '', role: '' },
    ]);
    setNote('');
  };

  /** 账号编辑先落本地，失焦/换绑时才写库 —— 每敲一个字发请求会把光标顶掉 */
  const patchAccount = (idx: number, p: Partial<AccountView>) => {
    setAccounts((l) => l.map((a, i) => (i === idx ? { ...a, ...p } : a)));
    setNote('');
  };

  const commitAccount = async (idx: number, extra?: Partial<AccountView>) => {
    const a = { ...(accounts[idx] ?? { id: '', name: '', department: '', agentId: '', note: '', habits: '' }), ...extra };
    if (!a || !a.name.trim()) return;
    try {
      const r = await saveAccount({
        id: a.id,
        name: a.name,
        agentId: a.agentId,
        department: a.department,
        note: a.note,
        habits: a.habits,
      });
      setAccounts((l) => l.map((x, i) => (i === idx ? { ...x, ...r.account } : x)));
      setNote(`账号「${r.account.name}」已保存`);
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    }
  };

  const addAccount = () => {
    setAccounts((l) => [
      ...l,
      { id: '', name: `新同事${l.length + 1}`, department: '', agentId: '', note: '', habits: '' },
    ]);
    setNote('');
  };

  const removeAccount = async (idx: number) => {
    const a = accounts[idx];
    if (!a) return;
    if (a.id) {
      try {
        await j(`/api/accounts/${a.id}`, { method: 'DELETE' });
      } catch (e) {
        setErr(String((e as Error)?.message ?? e));
        return;
      }
    }
    setAccounts((l) => l.filter((_, i) => i !== idx));
    setNote('');
  };

  const submit = async () => {    setBusy(true);
    setErr('');
    try {
      const full = [...(mainAgent ? [mainAgent] : []), ...agents];
      const t = await saveTeam(full, mainRole, depts);
      setMainAgent(t.agents.find((a) => a.id === 'main' || a.id === 'planner') ?? mainAgent);
      setAgents(t.agents.filter((a) => a.id !== 'main' && a.id !== 'planner'));
      setTeam(t);
      setMainRole(t.main?.role ?? mainRole);
      setDepts(t.departments ?? depts);
      setNote('已保存，下一轮派活按这份分工来');
      onSaved(t.agents);
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  };

  const doSuggest = async () => {
    setBusy(true);
    setErr('');
    try {
      const r = await suggestTools(agents);
      const byId = new Map(r.agents.map((x) => [x.id, x]));
      let changed = 0;
      setAgents((list) =>
        list.map((a, i) => {
          // 新加的空 id 后端会按位次生成，这里用位次对上
          const hit = byId.get(a.id) ?? r.agents[i];
          if (!hit) return a;
          if (hit.changed) changed += 1;
          return { ...a, tools: hit.tools };
        }),
      );
      setNote(
        changed > 0
          ? `按岗位说明推荐了工具：${changed} 位有调整。确认后点「保存分工」生效。`
          : '当前工具已经和岗位说明匹配，没有要改的。',
      );
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  };

  const doReset = async () => {
    setBusy(true);
    setErr('');
    try {
      const t = await resetTeam();
      setMainAgent(t.agents.find((a) => a.id === 'main' || a.id === 'planner') ?? null);
      setAgents(t.agents.filter((a) => a.id !== 'main' && a.id !== 'planner'));
      setTeam(t);
      setMainRole(t.main?.role ?? '');
      setDepts(t.departments ?? deriveDepts(t.agents));
      setNote('已恢复默认分工（主 Agent 的名字和性格不受影响）');
      onSaved(t.agents);
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  };

  if (!team && !err) return <p className="field-note">正在读岗位表…</p>;

  return (
    <>
      {/* ---------- 主助理（默认助手）：名字/性格在这张卡，职责随分工保存 ---------- */}
      <div className="team-card team-main">
        <div className="team-head">
          <input
            className="team-avatar"
            value={persona.assistantName.slice(0, 1) || '主'}
            maxLength={2}
            title="主 Agent 的头像"
            readOnly
          />
          <input
            className="team-name"
            value={persona.assistantName}
            maxLength={24}
            placeholder="主 Agent 的名字"
            onChange={(e) => patchPersona({ assistantName: e.target.value })}
          />
          <span className="team-toggle">主 Agent</span>
        </div>
        <textarea
          className="team-role"
          value={persona.persona}
          maxLength={300}
          rows={2}
          placeholder="性格 / 说话方式：它照这段跟你说话（边打边存）"
          onChange={(e) => patchPersona({ persona: e.target.value })}
        />
        <textarea
          className="team-role"
          value={mainRole}
          maxLength={220}
          rows={2}
          placeholder="职责：怎么拆任务、怎么汇报（点下面的「保存分工」生效）"
          onChange={(e) => {
            setMainRole(e.target.value);
            setNote('');
          }}
        />
        <p className="field-note">
          主 Agent 默认<b>拥有全部工具</b>，可以直接动手，也可以把并行的活拆给团队。
          子 Agent 只配备职责所需的部分，见下面每张卡的勾选。
        </p>
        <div className="team-memory">
          <span className="mem-tag on">唯一出口</span>
          <span className="field-note">
            可读：全局环境、项目事实、<b>全部岗位的私有记忆</b>；子 Agent 不能直接对你发言。
          </span>
        </div>
        {mainAgent && (() => {
          const m = memoryOf(mainAgent);
          const canLearn = m.canLearn !== false;
          return (
            <div className="team-memory">
              <span className="field-note">自动学习：</span>
              <button
                className={`tone-chip${canLearn ? ' on' : ''}`}
                title="关闭后：回合后不提炼记忆，拆解器提出的 remember 也会被丢弃"
                onClick={() => patchMainLearn({ canLearn: !canLearn })}
              >
                {canLearn ? '允许' : '已关闭'}
              </button>
              <input
                className="team-role"
                style={{ flex: 1, minWidth: 160 }}
                value={(m.cannotLearn ?? []).join('，')}
                placeholder="禁止学习的主题/关键词，用逗号分隔（命中即丢弃）"
                disabled={!canLearn}
                onChange={(e) => patchMainLearn({ cannotLearn: splitLearnTopics(e.target.value) })}
              />
            </div>
          );
        })()}
      </div>

      {/* ---------- 组织架构：部门是一等数据 ---------- */}
      <div className="org-block">
        <div className="org-head">
          <span className="org-title">组织架构</span>
          <span className="field-note">
            <b>部门长</b>是「按部门名派活」时接活的人；没设部门长才落到该部门第一个人。
            部门名改了，成员跟着走。
          </span>
          <button className="btn" onClick={addDept} disabled={busy || depts.length >= 12}>
            加部门
          </button>
        </div>
        {depts.length === 0 && (
          <p className="field-note">还没有部门 —— 点「加部门」建一个，再把人放进去。</p>
        )}
        {depts.map((d, di) => {
          const members = everyone.filter((a) => (a.dept ?? '').trim() === d.name.trim());
          const currentLead = members.some((m) => m.id === d.lead) ? d.lead : '';
          return (
            <div className="org-row" key={`${d.id}-${di}`}>
              <input
                className="team-dept"
                value={d.name}
                maxLength={12}
                placeholder="部门名"
                title="改这里，成员会一起改到新部门名下"
                onChange={(e) => renameDept(di, e.target.value)}
              />
              <select
                className="org-lead"
                value={currentLead}
                title="按部门名派活时，活落到部门长身上"
                onChange={(e) => {
                  const lead = e.target.value;
                  setDepts((l) => l.map((x, i) => (i === di ? { ...x, lead } : x)));
                  setNote('');
                }}
              >
                <option value="">无部门长</option>
                {members.map((m) => (
                  <option key={m.id || `${di}-${m.name}`} value={m.id}>
                    {m.name || m.id}
                  </option>
                ))}
              </select>
              <input
                className="team-role org-role"
                value={d.role}
                maxLength={120}
                placeholder="这个部门管什么（进拆解器 prompt）"
                onChange={(e) => {
                  const role = e.target.value;
                  setDepts((l) => l.map((x, i) => (i === di ? { ...x, role } : x)));
                  setNote('');
                }}
              />
              <span className="org-scope" title="部门权限：只收紧不发放；主助理不受部门限制">
                {(
                  [
                    ['memoryGlobal', '环境记忆'],
                    ['memoryProject', '项目记忆'],
                    ['ledger', '台账'],
                    ['kb', '知识库'],
                  ] as const
                ).map(([key, label]) => {
                  const on = d.scope?.[key] !== false;
                  return (
                    <button
                      key={key}
                      className={`scope-chip ${on ? 'on' : 'off'}`}
                      title={on ? `停用：${label}` : `启用：${label}`}
                      onClick={() => toggleScope(di, key)}
                    >
                      {label}
                    </button>
                  );
                })}
              </span>
              <input
                className="team-dept org-projects"
                value={(d.scope?.projects ?? []).join('、')}
                placeholder="限定项目，空=全部"
                title="逗号/顿号分隔的工作区相对路径；限定后拆解器不会把本项目的活派给别的部门"
                onChange={(e) => {
                  const raw = e.target.value;
                  const projects = raw
                    .split(/[，,、\s]+/)
                    .map((s) => s.trim())
                    .filter(Boolean);
                  setDepts((l) =>
                    l.map((x, i) =>
                      i === di ? { ...x, scope: { ...x.scope, projects } } : x,
                    ),
                  );
                  setNote('');
                }}
              />
              <span className="org-count">{members.length} 人</span>
              <button
                className="mem-btn danger"
                disabled={members.length > 0}
                title={members.length > 0 ? '部门里还有人，先把人调走再删' : '删掉这个部门'}
                onClick={() => {
                  setDepts((l) => l.filter((_, i) => i !== di));
                  setNote('');
                }}
              >
                删
              </button>
            </div>
          );
        })}
      </div>

      {/* ---------- 账号（人）：人和 Agent 是两层 ---------- */}
      <div className="org-block">
        <div className="org-head">
          <span className="org-title">账号（人）</span>
          <span className="field-note">
            一个账号最多绑一个 Agent（员工蒸馏 Agent）；部门跟着 Agent 的岗位走。
            这里先落<b>本地账号</b>，不做登录，等你要多用户时再接身份。
          </span>
          <button className="btn" onClick={addAccount} disabled={busy}>
            加账号
          </button>
        </div>
        {accounts.length === 0 && (
          <p className="field-note">还没有账号 —— 加一个，再选它坐在哪个岗位上。</p>
        )}
        {accounts.map((a, ai) => (
          <div className="org-row" key={`${a.id}-${ai}`}>
            <input
              className="team-dept"
              value={a.name}
              maxLength={24}
              placeholder="姓名"
              onChange={(e) => patchAccount(ai, { name: e.target.value })}
              onBlur={() => void commitAccount(ai)}
            />
            <select
              className="org-lead"
              value={a.agentId}
              title="一个岗位只能挂一个人"
              onChange={(e) => {
                patchAccount(ai, { agentId: e.target.value });
                // 换绑立刻落库：部门要跟新岗位走
                void commitAccount(ai, { agentId: e.target.value });
              }}
            >
              <option value="">不绑定</option>
              {everyone.map((m) => (
                <option key={m.id || m.name} value={m.id}>
                  {m.name || m.id}
                  {m.dept ? `·${m.dept}` : ''}
                </option>
              ))}
            </select>
            <input
              className="team-role org-role"
              value={a.note ?? ''}
              maxLength={120}
              placeholder="备注（职责/联系方式）"
              onChange={(e) => patchAccount(ai, { note: e.target.value })}
              onBlur={() => void commitAccount(ai)}
            />
            <input
              className="team-role org-role"
              value={a.habits ?? ''}
              maxLength={240}
              placeholder="习惯/偏好：托管时绑定的 Agent 照它决策"
              title="比如：结论先行、不爱客套、先看目录再动笔；托管判断时优先照这套习惯"
              onChange={(e) => patchAccount(ai, { habits: e.target.value })}
              onBlur={() => void commitAccount(ai)}
            />
            <span className="org-count">{a.department || '未归部门'}</span>
            <button className="mem-btn danger" title="删掉这个账号" onClick={() => void removeAccount(ai)}>
              删
            </button>
          </div>
        ))}
      </div>

      <p className="field-note">
        岗位说明会<b>原样写进它的 prompt</b>：写「查证事实并给出处」，它就照这个干。
        <b>部门</b>只是分类：拆解器可以直接填部门名派活，交给该部门里排在第一位的人；
        填 id 更准，填部门更省心。
        工具决定它能动手做什么；<b>fs.write / shell.exec</b> 每次都要你点批准。
        点「按职责推荐工具」可以按这段说明给一版建议，确认后保存才生效。
        记忆按岗位装配：默认只给<b>全局/项目/自己私有</b>，同行私有事实只有主 Agent 能看。
        这也是「资源升级、权力不升级」的落点 —— 子 Agent 有岗位画像和私有记忆，
        但不对用户发言、不新建目标、不无限派生。
      </p>

      {agents.map((a, idx) => (
        <div className="team-card" key={`${a.id}-${idx}`}>
          <div className="team-head">
            <input
              className="team-avatar"
              value={a.avatar}
              maxLength={2}
              placeholder={a.name.slice(0, 1)}
              title="头像里的字，留空取名字首字"
              onChange={(e) => patch(idx, { avatar: e.target.value })}
            />
            <input
              className="team-name"
              value={a.name}
              maxLength={24}
              placeholder="名字"
              onChange={(e) => patch(idx, { name: e.target.value })}
            />
            <input
              className="team-dept"
              value={a.dept ?? ''}
              maxLength={12}
              placeholder="部门"
              title="拆解器可以直接把任务派给部门名，交给部门长或该部门里排在第一位的人"
              onChange={(e) => patch(idx, { dept: e.target.value })}
            />
            {depts.some((d) => d.lead === a.id && a.id) && (
              <span className="mem-tag on" title="按部门名派活时落到你身上">
                部门长
              </span>
            )}
            <label className="team-toggle" title="关掉 = 本轮不派活给它，配置保留">
              <input
                type="checkbox"
                checked={a.enabled}
                onChange={(e) => patch(idx, { enabled: e.target.checked })}
              />
              {a.enabled ? '在岗' : '停用'}
            </label>
            <button
              className="mem-btn danger"
              title="从团队里移除"
              onClick={() => {
                setAgents((l) => l.filter((_, i) => i !== idx));
                setNote('');
              }}
            >
              删
            </button>
          </div>

          <textarea
            className="team-role"
            value={a.role}
            maxLength={300}
            rows={2}
            placeholder="岗位说明：它会照着这段干活。留空的话只能按名字猜。"
            onChange={(e) => patch(idx, { role: e.target.value })}
          />

          <div className="tone-chips">
            {team?.catalog.map((t) => {
              const on = a.tools.includes(t.name);
              return (
                <button
                  key={t.name}
                  className={`tone-chip${on ? ' on' : ''}`}
                  title={`${t.note}${t.approval ? '（每次都要批准）' : ''}`}
                  onClick={() => toggleTool(idx, t.name)}
                >
                  {t.label}
                  {t.approval ? '·' : ''}
                </button>
              );
            })}
          </div>
          {a.tools.length === 0 && (
            <p className="field-note">一位工具都没有：它只能动嘴想，动不了手。</p>
          )}

          <div className="team-memory">
            <span className="field-note">它能读的记忆：</span>
            {([
              ['readGlobal', '全局环境'],
              ['readProject', '项目事实'],
              ['readPrivate', '本岗位私有'],
            ] as const).map(([key, label]) => {
              const on = memoryOf(a)[key];
              return (
                <button
                  key={key}
                  className={`tone-chip${on ? ' on' : ''}`}
                  title="关闭后这类事实不进入它的 prompt"
                  onClick={() => toggleMemory(idx, key, !on)}
                >
                  {label}
                </button>
              );
            })}
            <span className="mem-tag" title="只有主 Agent 能读其他岗位的私有记忆">
              同行私有 · 不可读
            </span>
            <button
              className={`tone-chip${memoryOf(a).canLearn !== false ? ' on' : ''}`}
              title="关闭后：它不自动提炼记忆，记住/沉淀类内容交回主 Agent"
              onClick={() => patchLearn(idx, { canLearn: memoryOf(a).canLearn === false })}
            >
              自动学习
            </button>
            <input
              className="team-role"
              style={{ flex: 1, minWidth: 140, padding: '2px 8px' }}
              value={(memoryOf(a).cannotLearn ?? []).join('，')}
              placeholder="禁止学习的话题，逗号分隔"
              disabled={memoryOf(a).canLearn === false}
              onChange={(e) => patchLearn(idx, { cannotLearn: splitLearnTopics(e.target.value) })}
            />
          </div>
        </div>
      ))}

      <div className="team-foot">
        <button className="btn" onClick={addAgent} disabled={busy}>
          加一位
        </button>
        <button className="btn" onClick={() => void doSuggest()} disabled={busy || agents.length === 0}>
          按职责推荐工具
        </button>
        <button className="btn" onClick={doReset} disabled={busy}>
          恢复默认
        </button>
        <span className="team-note">{note}</span>
        <button className="btn primary" onClick={submit} disabled={busy || agents.length === 0}>
          {busy ? '保存中…' : '保存分工'}
        </button>
      </div>
      {agents.length === 0 && (
        <p className="field-note">至少要留一位 —— 全删了就没有人能干活了。</p>
      )}
      {err && <p className="field-note">加载/保存失败：{err}</p>}
    </>
  );
}

