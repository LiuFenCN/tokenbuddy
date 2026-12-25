import { useCallback, useEffect, useState } from 'react';
import { Select } from './Select';

/* 钩子：在固定的几个生命点上跑一条本机命令。
 * 这一页只做四件事：看见有哪些、加一条、停一条、试跑一次。
 * 不做"随便插一段"—— 能插的点就那四个，多了就是给自己埋雷。 */

type HookEvent = 'user_prompt' | 'pre_tool' | 'post_tool' | 'stop';

type Hook = {
  id: string;
  event: HookEvent;
  matcher: string;
  command: string;
  timeout: number;
  enabled: boolean;
};

type ProbeOut = { ok: boolean; exit: number | null; stdout: string; stderr: string; ms: number };

const EVENTS: { key: HookEvent; label: string; note: string }[] = [
  { key: 'user_prompt', label: '收到消息', note: '这句话进拆解器之前。可以拦下，也可以补一段上下文' },
  { key: 'pre_tool', label: '工具之前', note: '每次调用工具前。拦下后模型会看到理由并改道' },
  { key: 'post_tool', label: '工具之后', note: '工具跑完。只能补一句说明，改不了结果' },
  { key: 'stop', label: '一轮结束', note: '跑完 / 失败 / 被叫停都触发，用来收尾' },
];

const evLabel = (e: string) => EVENTS.find((x) => x.key === e)?.label ?? e;

async function jpost<T>(url: string, body: unknown): Promise<T> {
  const r = await fetch(url, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });
  const j = (await r.json()) as T & { error?: string };
  if (!r.ok) throw new Error(j.error || `HTTP ${r.status}`);
  return j;
}

export function HooksPanel() {
  const [rows, setRows] = useState<Hook[]>([]);
  const [event, setEvent] = useState<HookEvent>('pre_tool');
  const [matcher, setMatcher] = useState('shell.exec');
  const [command, setCommand] = useState('');
  const [timeout, setTimeoutSec] = useState(20);
  const [err, setErr] = useState('');
  const [probe, setProbe] = useState<Record<string, ProbeOut>>({});
  const [busy, setBusy] = useState('');

  const load = useCallback(async () => {
    try {
      const r = await fetch('/api/hooks', { cache: 'no-store' });
      const j = (await r.json()) as { hooks?: Hook[] };
      setRows(j.hooks ?? []);
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const save = async () => {
    const cmd = command.trim();
    if (!cmd) {
      setErr('先写命令');
      return;
    }
    setBusy('save');
    setErr('');
    try {
      const r = await jpost<{ hooks: Hook[] }>('/api/hooks', {
        event,
        matcher: matcher.trim(),
        command: cmd,
        timeout,
        enabled: true,
      });
      setRows(r.hooks);
      setCommand('');
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    } finally {
      setBusy('');
    }
  };

  const toggle = async (h: Hook) => {
    try {
      const r = await jpost<{ hooks: Hook[] }>('/api/hooks', { ...h, enabled: !h.enabled });
      setRows(r.hooks);
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    }
  };

  const remove = async (h: Hook) => {
    try {
      const r = await jpost<{ hooks: Hook[] }>('/api/hooks', { id: h.id, delete: true });
      setRows(r.hooks);
      setProbe((p) => {
        const n = { ...p };
        delete n[h.id];
        return n;
      });
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    }
  };

  const test = async (h: Hook) => {
    setBusy(h.id);
    setErr('');
    try {
      const out = await jpost<ProbeOut>('/api/hooks/test', h);
      setProbe((p) => ({ ...p, [h.id]: out }));
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    } finally {
      setBusy('');
    }
  };

  return (
    <div className="settings-body">
      <div className="group-title">钩子</div>
      <p className="field-note">
        在这四个点上跑一条本机命令（<code>cmd /C</code>）。事件 JSON 从标准输入进：退出码 0 放行，
        2 拦下（stderr 当理由），或者在 stdout 里写{' '}
        <code>{'{"decision":"block","reason":"…","context":"…"}'}</code>。命令是你自己的脚本，
        它有什么权限，钩子就有什么权限。
      </p>
      <p className="field-note">
        事件体是 UTF-8（已替你把控制台切到 65001）。但 PowerShell 5.1 读脚本只认带 BOM 的 UTF-8 ——
        脚本里写了中文提示，要么存成「UTF-8 with BOM」，要么改用 <code>pwsh</code> 7。
      </p>

      {rows.length === 0 ? (
        <p className="field-note">还没有钩子。下面加一条试试，比如工具之前拦掉 <code>shell.exec</code>。</p>
      ) : (
        <div className="hook-list">
          {rows.map((h) => (
            <div key={h.id} className={`hook-row${h.enabled ? '' : ' off'}`}>
              <div className="hook-main">
                <span className="hook-ev">{evLabel(h.event)}</span>
                <code className="hook-match">{h.event === 'pre_tool' || h.event === 'post_tool' ? h.matcher || '*' : '—'}</code>
                <code className="hook-cmd" title={h.command}>
                  {h.command}
                </code>
                <span className="hook-time">{h.timeout}s</span>
                <button className="btn mini" onClick={() => void test(h)} disabled={busy === h.id}>
                  {busy === h.id ? '跑…' : '试跑'}
                </button>
                <button className="btn mini" onClick={() => void toggle(h)}>
                  {h.enabled ? '停' : '启'}
                </button>
                <button className="btn mini" onClick={() => void remove(h)}>
                  删
                </button>
              </div>
              {probe[h.id] && (
                <pre className="hook-probe">
                  {`exit=${probe[h.id].exit ?? 'null'} ${probe[h.id].ms}ms\n`}
                  {probe[h.id].stdout.trim() ? `stdout:\n${probe[h.id].stdout.trim()}\n` : ''}
                  {probe[h.id].stderr.trim() ? `stderr:\n${probe[h.id].stderr.trim()}` : ''}
                </pre>
              )}
            </div>
          ))}
        </div>
      )}

      <div className="group-title">加一条</div>
      <div className="row-pair">
        <label className="row">
          <span>什么时候</span>
          <Select
            value={event}
            options={EVENTS.map((e) => ({ value: e.key, label: e.label, hint: e.note }))}
            onChange={(v) => setEvent(v as HookEvent)}
          />
        </label>
        <label className="row">
          <span>盯哪个工具</span>
          <input
            value={matcher}
            placeholder="shell.exec / fs.* / *"
            spellCheck={false}
            disabled={event !== 'pre_tool' && event !== 'post_tool'}
            onChange={(e) => setMatcher(e.target.value)}
          />
        </label>
      </div>
      <label className="row">
        <span>命令</span>
        <input
          value={command}
          placeholder="python D:\scripts\check.py  /  powershell -File D:\scripts\notify.ps1"
          spellCheck={false}
          onChange={(e) => setCommand(e.target.value)}
        />
      </label>
      <label className="row">
        <span>超时（秒）</span>
        <input
          type="number"
          min={1}
          max={300}
          value={timeout}
          onChange={(e) => setTimeoutSec(Number(e.target.value) || 20)}
        />
      </label>
      <p className="field-note">{EVENTS.find((e) => e.key === event)?.note}。超时到点直接杀掉，不会卡住这一轮。</p>

      {err && <p className="settings-err">{err}</p>}
      <div className="settings-foot">
        <button className="btn" onClick={() => void save()} disabled={busy === 'save'}>
          {busy === 'save' ? '保存中…' : '加上这条'}
        </button>
      </div>
    </div>
  );
}
