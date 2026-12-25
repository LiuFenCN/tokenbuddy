import { useCallback, useEffect, useState } from 'react';

type Source = {
  label: string;
  tool: string;
  path: string;
  exists: boolean;
  size: number;
  entries: number;
};

type ImportResult = {
  ok: boolean;
  scanned: number;
  added: number;
  skipped: number;
  prefs?: number;
  error?: string;
  sources: { label: string; path: string; added?: number; skipped?: number; error?: string }[];
};

function fmtSize(n: number): string {
  if (n >= 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${n} B`;
}

/** 「从其他 Agent 导入记忆」。
 *
 * 只做三件事：列出来源、点一下导入、报清加了几条 / 跳过几条重复。
 * 不提供"预览全文" —— 档案里有私人路径与账号，界面没必要把它们摊开。
 */
export function MemoryImportPanel() {
  const [sources, setSources] = useState<Source[]>([]);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState('');
  const [error, setError] = useState('');

  const load = useCallback(async () => {
    try {
      const r = await fetch('/api/import/sources', { cache: 'no-store' });
      const d = (await r.json()) as { sources?: Source[] };
      setSources(d.sources ?? []);
    } catch {
      // 拉不到就不显示这一块的内容，不影响设置页其它页签
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const run = useCallback(async () => {
    setBusy(true);
    setError('');
    setNote('');
    try {
      const r = await fetch('/api/import/memories', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: '{}',
      });
      const d = (await r.json()) as ImportResult;
      if (!d.ok) throw new Error(d.error || '导入失败');
      const failed = d.sources.filter((s) => s.error);
      setNote(
        `切出 ${d.scanned} 条，新写入 ${d.added} 条（其中偏好 ${d.prefs ?? 0} 条），` +
          `跳过重复 ${d.skipped} 条。` +
          (failed.length ? ` ${failed.length} 个来源读不了。` : ''),
      );
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }, []);

  const usable = sources.filter((s) => s.exists && s.entries > 0);

  return (
    <>
      <div className="group-title">从其他 Agent 导入记忆</div>
      <p className="field-note">
        把本机其他 AI 工具写下的「关于你」的档案切条搬进长期记忆，含路径、项目，
        也含<b>偏好</b>——带「偏好/反感/拒绝/严禁/不可擅改/只用」这类说法、且不是路径或命令的句子，
        会单独标成偏好。一句一条（超过 200 字才截断），<b>重复的只留一条</b>，点两次不会翻倍。
        只读源文件，不写回；导入后按「环境 / 项目 / 偏好」分类显示在长期记忆里。
      </p>
      {sources.length === 0 ? (
        <p className="field-note">没找到可导入的档案。常见位置是
          <code>~/.workbuddy/memory</code>、<code>~/.workbuddy/memery</code>。
        </p>
      ) : (
        <ul className="imp-list">
          {sources.map((s) => (
            <li key={s.path} className={s.exists ? '' : 'off'}>
              <span className="imp-tool">{s.tool}</span>
              <span className="imp-label">{s.label}</span>
              <span className="imp-meta">
                {s.exists ? `${fmtSize(s.size)} · 可切 ${s.entries} 条` : '文件不存在'}
              </span>
              <span className="imp-path" title={s.path}>
                {s.path}
              </span>
            </li>
          ))}
        </ul>
      )}
      <div className="mem-add">
        <button className="btn ghost" disabled={busy || usable.length === 0} onClick={() => void run()}>
          {busy ? '导入中…' : '导入到长期记忆'}
        </button>
        <button className="btn ghost" disabled={busy} onClick={() => void load()}>
          重新扫描
        </button>
      </div>
      {note && <p className="field-note">{note}</p>}
      {error && <p className="field-note err">{error}</p>}
    </>
  );
}
