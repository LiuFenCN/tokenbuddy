/**
 * 工作区文件树与预览。
 *
 * 数据来自只读接口 `/api/workspace/tree` 与 `/api/workspace/file`；
 * 路径由服务端 `Workspace::resolve` 过一遍沙箱，前端不做任何路径拼接之外的猜测。
 * 树是扁平的（服务端一次给全，最多 500 项），这里按已展开目录过滤出可见行，
 * 折叠/展开就不再打一次请求。
 */
import { useEffect, useMemo, useState } from 'react';
import { FilePeek } from './FilePeek';

interface Entry {
  path: string;
  name: string;
  dir: boolean;
  size: number;
}

interface Preview {
  path: string;
  size: number;
  chars: number;
  truncated: boolean;
  content: string;
}

function humanSize(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

function parentOf(path: string): string {
  const i = path.lastIndexOf('/');
  return i < 0 ? '' : path.slice(0, i);
}

export function FilesPanel({ reloadToken = 0 }: { reloadToken?: number }) {
  const [entries, setEntries] = useState<Entry[]>([]);
  const [root, setRoot] = useState('');
  const [open, setOpen] = useState<Set<string>>(new Set());
  const [preview, setPreview] = useState<Preview | null>(null);
  const [err, setErr] = useState('');
  const [loading, setLoading] = useState(false);
  const [truncated, setTruncated] = useState(false);
  const [peekPath, setPeekPath] = useState<string | null>(null);

  const load = async () => {
    setLoading(true);
    setErr('');
    try {
      // no-store 不是洁癖：带缓存策略的同一 URL 请求在无头 Edge 里曾一直
      // 挂在 pending（无 Resource Timing、服务端也收不到），UI 永远转圈。
      // 显式 no-store 后同一份代码稳定返回 200。
      const r = await fetch('/api/workspace/tree', { cache: 'no-store' });
      const body = (await r.json().catch(() => null)) as
        | { ok?: boolean; error?: string; root?: string; entries?: Entry[]; truncated?: boolean }
        | null;
      if (!r.ok || !body?.ok) throw new Error(body?.error ?? `HTTP ${r.status}`);
      setEntries(body.entries ?? []);
      setRoot(body.root ?? '');
      setTruncated(Boolean(body.truncated));
      // 默认展开第一层目录，省得进来是一片折叠的
      setOpen(
        new Set((body.entries ?? []).filter((e) => e.dir && !e.path.includes('/')).map((e) => e.path)),
      );
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    } finally {
      setLoading(false);
    }
  };

  useEffect(() => {
    void load();
    // 外层可在任务结束后递增 token，让面板看到新写出来的文件
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [reloadToken]);

  const visible = useMemo(() => {
    return entries.filter((e) => {
      const parts = e.path.split('/');
      for (let i = 1; i < parts.length; i += 1) {
        const anc = parts.slice(0, i).join('/');
        if (!open.has(anc)) return false;
      }
      return true;
    });
  }, [entries, open]);

  const toggle = (path: string) => {
    setOpen((s) => {
      const next = new Set(s);
      if (next.has(path)) next.delete(path);
      else next.add(path);
      return next;
    });
  };

  const openFile = async (path: string) => {
    setErr('');
    try {
      const r = await fetch(`/api/workspace/file?path=${encodeURIComponent(path)}`);
      const body = (await r.json().catch(() => null)) as
        | (Preview & { ok?: boolean; error?: string })
        | null;
      if (!r.ok || !body?.ok) throw new Error(body?.error ?? `HTTP ${r.status}`);
      setPreview(body);
    } catch (e) {
      setPreview(null);
      setErr(String((e as Error)?.message ?? e));
    }
  };

  return (
    <section className="files-panel">
      <div className="files-head">
        <div>
          <h3>工作区文件</h3>
          <p className="files-root" title={root}>
            {root
              ? root.startsWith('\\\\?\\')
                ? root.slice(4)
                : root
              : '（未启用工作区）'}
          </p>
        </div>
        <button className="files-refresh" onClick={() => void load()} disabled={loading}>
          {loading ? '读取中…' : '刷新'}
        </button>
      </div>

      {err && <p className="files-err">{err}</p>}
      {truncated && <p className="files-note">目录项超过 500，后面还有没列出来的。</p>}

      <div className="files-split">
        <div className="files-tree" role="tree">
          {(loading || visible.length === 0) && (
            <p className="files-empty tree-empty">
              {loading ? '正在读取目录…' : '这个工作区还是空的。'}
            </p>
          )}
          {visible.map((e) => {
            const depth = e.path.split('/').length - 1;
            const isOpen = open.has(e.path);
            return (
              <div
                key={e.path}
                className={`files-row${e.dir ? ' dir' : ''}`}
                style={{ paddingLeft: 8 + depth * 16 }}
                role="treeitem"
                aria-expanded={e.dir ? isOpen : undefined}
                onClick={() => (e.dir ? toggle(e.path) : void openFile(e.path))}
                title={e.path}
              >
                <span className="files-caret">{e.dir ? (isOpen ? '▾' : '▸') : '·'}</span>
                <span className="files-name">{e.name}</span>
                {!e.dir && <span className="files-size">{humanSize(e.size)}</span>}
              </div>
            );
          })}
        </div>

        <div className="files-view">
          {preview ? (
            <>
              <div className="files-view-head">
                <span title={preview.path}>{preview.path}</span>
                <span className="files-size">
                  {humanSize(preview.size)}
                  {preview.truncated ? ` · 只显示前 ${preview.chars} 字` : ''}
                </span>
                <button className="btn ghost" onClick={() => setPeekPath(preview.path)}>
                  编辑 / 删除
                </button>
              </div>
              <pre className="files-code">{preview.content}</pre>
            </>
          ) : (
            <p className="files-empty">点左边一个文件看内容。这里只读，不会改工作区。</p>
          )}
        </div>
      </div>
      <p className="files-foot">
        这里只预览 UTF-8 文本，单文件上限 2MB；`.harness` 下的快照与交付物不对工具和这里开放。
      </p>

      {peekPath && (
        <FilePeek
          path={peekPath}
          onClose={() => setPeekPath(null)}
          onChanged={(p, kind) => {
            // 删掉的文件还留在预览里就成了"幽灵"：一并清掉，再刷树。
            if (kind === 'deleted' && preview?.path === p) setPreview(null);
            void load();
          }}
        />
      )}
    </section>
  );
}
