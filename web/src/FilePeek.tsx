/**
 * 文件预览 / 编辑弹层。
 *
 * 为什么单独做一个弹层，而不是复用右栏的只读预览：用户点的是"我刚拿到的那个文件"，
 * 期待的是能看、能改、能删，原地弹一层最直接；右栏留着看整棵树。
 *
 * 不是所有文件都该当纯文本看：
 *  - html/htm  → sandbox iframe 真渲染（脚本只能在自己那个不透明源里跑）
 *  - md        → 渲染成排版，可切回源码
 *  - 图片/PDF  → 直接走 raw 接口显示
 *  - 其它文本  → 可编辑的 textarea
 *
 * 后端接口：
 *  - GET  /api/workspace/file?path=…      读文本（2MB 上限、UTF-8）
 *  - GET  /api/workspace/file/raw?path=…  读原始字节（图片 / HTML / PDF）
 *  - POST /api/workspace/file/write       {path, content}
 *  - POST /api/workspace/file/delete      {path} → 移到工作区 .trash/
 *  - POST /api/workspace/reveal           {path} → 资源管理器定位
 */
import { useEffect, useMemo, useState } from 'react';
import { createPortal } from 'react-dom';

interface Body {
  ok?: boolean;
  error?: string;
  path?: string;
  size?: number;
  chars?: number;
  truncated?: boolean;
  content?: string;
}

function humanSize(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

const IMAGE_EXT = ['png', 'jpg', 'jpeg', 'gif', 'webp', 'bmp', 'svg', 'ico'];

function extOf(p: string): string {
  const m = /\.([a-z0-9]+)$/i.exec(p.split(/[\\/]/).pop() ?? '');
  return (m?.[1] ?? '').toLowerCase();
}

function rawUrl(p: string): string {
  return `/api/workspace/file/raw?path=${encodeURIComponent(p)}`;
}

/**
 * 给预览用的 HTML 加一段"先跑"的内存存储垫片。
 *
 * sandbox without allow-same-origin 时源是不透明的，访问 localStorage 会直接
 * 抛 SecurityError——整段脚本在顶部就死掉，游戏只画个空画布。这里在页面脚本
 * 之前把 localStorage/sessionStorage 换成内存实现，读写都成功、关掉即忘。
 */
const STORAGE_SHIM = `<script>(function(){try{
var mem={};
function make(){return{
  getItem:function(k){k=String(k);return Object.prototype.hasOwnProperty.call(mem,k)?mem[k]:null;},
  setItem:function(k,v){mem[String(k)]=String(v);},
  removeItem:function(k){delete mem[String(k)];},
  clear:function(){mem={};},
  key:function(i){var ks=Object.keys(mem);return i>=0&&i<ks.length?ks[i]:null;},
  get length(){return Object.keys(mem).length;}
};}
var s=make();
Object.defineProperty(window,'localStorage',{configurable:true,get:function(){return s;}});
Object.defineProperty(window,'sessionStorage',{configurable:true,get:function(){return s;}});
}catch(e){}})();</script>`;

function sandboxHtml(src: string): string {
  const head = /<head[^>]*>/i.exec(src);
  if (head) {
    const at = head.index + head[0].length;
    return src.slice(0, at) + STORAGE_SHIM + src.slice(at);
  }
  return STORAGE_SHIM + src;
}

function esc(s: string): string {
  return s
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;');
}

/** 极简 Markdown：标题、列表、引用、围栏代码、粗体/斜体/行内码/链接。 */
function renderMarkdown(src: string): string {
  const lines = src.replace(/\r\n?/g, '\n').split('\n');
  const out: string[] = [];
  let inCode = false;
  let code: string[] = [];
  let list: 'ul' | 'ol' | null = null;

  const inline = (s: string) =>
    esc(s)
      .replace(/`([^`]+)`/g, '<code>$1</code>')
      .replace(/\[([^\]]+)\]\((https?:[^)]+)\)/g, '<a href="$2" target="_blank" rel="noreferrer">$1</a>')
      .replace(/\*\*([^*]+)\*\*/g, '<b>$1</b>')
      .replace(/\*([^*]+)\*/g, '<i>$1</i>');

  const closeList = () => {
    if (list) {
      out.push(`</${list}>`);
      list = null;
    }
  };

  for (const raw of lines) {
    const line = raw.trimEnd();
    if (/^```/.test(line)) {
      if (inCode) {
        out.push(`<pre><code>${esc(code.join('\n'))}</code></pre>`);
        code = [];
        inCode = false;
      } else {
        closeList();
        inCode = true;
      }
      continue;
    }
    if (inCode) {
      code.push(raw);
      continue;
    }
    if (!line.trim()) {
      closeList();
      continue;
    }
    const h = /^(#{1,6})\s+(.*)$/.exec(line);
    if (h) {
      closeList();
      const n = h[1].length;
      out.push(`<h${n}>${inline(h[2])}</h${n}>`);
      continue;
    }
    if (/^>\s?/.test(line)) {
      closeList();
      out.push(`<blockquote>${inline(line.replace(/^>\s?/, ''))}</blockquote>`);
      continue;
    }
    const ul = /^[-*+]\s+(.*)$/.exec(line);
    const ol = /^\d+\.\s+(.*)$/.exec(line);
    if (ul || ol) {
      const kind = ul ? 'ul' : 'ol';
      if (list !== kind) {
        closeList();
        list = kind;
        out.push(`<${kind}>`);
      }
      out.push(`<li>${inline((ul ?? ol)![1])}</li>`);
      continue;
    }
    closeList();
    out.push(`<p>${inline(line)}</p>`);
  }
  if (inCode) out.push(`<pre><code>${esc(code.join('\n'))}</code></pre>`);
  closeList();
  return out.join('\n');
}

interface FilePeekProps {
  path: string;
  onClose: () => void;
  /** 保存/删除之后通知外层刷新产物列表 / 文件树 */
  onChanged?: (path: string, kind: 'saved' | 'deleted') => void;
}

export function FilePeek(props: FilePeekProps) {
  // 每个文件独占草稿和读取状态；切换路径时不能沿用上一份文件的保存权限。
  return <FilePeekSession key={props.path} {...props} />;
}

function FilePeekSession({ path, onClose, onChanged }: FilePeekProps) {
  const [text, setText] = useState('');
  const [saved, setSaved] = useState('');
  const [size, setSize] = useState(0);
  const [readState, setReadState] = useState<'loading' | 'complete' | 'partial' | 'failed' | 'media'>('loading');
  const loading = readState === 'loading';
  const truncated = readState === 'partial';
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState('');
  const [note, setNote] = useState('');
  const [confirmDel, setConfirmDel] = useState(false);
  /** 预览 or 源码。默认按扩展名决定，可以随时切。 */
  const [view, setView] = useState<'preview' | 'source'>(() =>
    ['html', 'htm', 'md', 'markdown'].includes(extOf(path)) ? 'preview' : 'source',
  );

  const ext = useMemo(() => extOf(path), [path]);
  const isHtml = ext === 'html' || ext === 'htm';
  const isMd = ext === 'md' || ext === 'markdown';
  const isImage = IMAGE_EXT.includes(ext);
  const isPdf = ext === 'pdf';
  const canPreview = isHtml || isMd || isImage || isPdf;

  useEffect(() => {
    if (isImage || isPdf) {
      setReadState('media');
      return;
    }
    const controller = new AbortController();
    const load = async () => {
      try {
        const r = await fetch(`/api/workspace/file?path=${encodeURIComponent(path)}`, {
          cache: 'no-store', signal: controller.signal,
        });
        const b = (await r.json().catch(() => null)) as Body | null;
        if (controller.signal.aborted) return;
        if (!r.ok || !b?.ok) throw new Error(b?.error ?? `HTTP ${r.status}`);
        if (typeof b.content !== 'string' || typeof b.truncated !== 'boolean') {
          throw new Error('文件读取结果不完整，无法编辑');
        }
        setText(b.content);
        setSaved(b.content);
        setSize(b.size ?? 0);
        setReadState(b.truncated ? 'partial' : 'complete');
      } catch (e) {
        if (controller.signal.aborted) return;
        setErr(String((e as Error)?.message ?? e));
        setReadState('failed');
      }
    };
    void load();
    return () => controller.abort();
  }, [path, isImage, isPdf]);

  const dirty = text !== saved;

  const canSave = readState === 'complete' && dirty && !busy;
  const save = async () => {
    if (!canSave) return;
    setBusy(true);
    setErr('');
    setNote('');
    try {
      const r = await fetch('/api/workspace/file/write', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ path, content: text }),
      });
      const b = (await r.json().catch(() => null)) as Body | null;
      if (!r.ok || !b?.ok) throw new Error(b?.error ?? `HTTP ${r.status}`);
      setSaved(text);
      setNote('已保存');
      onChanged?.(path, 'saved');
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  };

  const remove = async () => {
    if (busy) return;
    setBusy(true);
    setErr('');
    try {
      const r = await fetch('/api/workspace/file/delete', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ path }),
      });
      const b = (await r.json().catch(() => null)) as Body | null;
      if (!r.ok || !b?.ok) throw new Error(b?.error ?? `HTTP ${r.status}`);
      onChanged?.(path, 'deleted');
      onClose();
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
    } finally {
      setBusy(false);
    }
  };

  const reveal = async () => {
    try {
      await fetch('/api/workspace/reveal', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ path }),
      });
    } catch {
      setErr('打不开资源管理器');
    }
  };

  // Esc 关闭；Ctrl/Cmd+S 保存（桌面端习惯）。放在 save 定义之后，
  // 免得闭包引用了还没初始化的 const。
  useEffect(() => {
    const key = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        onClose();
      }
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 's') {
        e.preventDefault();
        void save();
      }
    };
    window.addEventListener('keydown', key);
    return () => window.removeEventListener('keydown', key);
  });

  const body = () => {
    if (loading) return <p className="peek-empty">读取中…</p>;
    if (isImage) {
      return (
        <div className="peek-media">
          <img src={rawUrl(path)} alt={path} />
        </div>
      );
    }
    if (isPdf) {
      return (
        <iframe className="peek-frame" title={path} src={rawUrl(path)} />
      );
    }
    if (readState === 'failed') {
      return (
        <p className="peek-empty">
          这个文件没法当文本编辑（可能是图片或非 UTF-8）。
          <br />
          可以点「在资源管理器打开」用系统程序看。
        </p>
      );
    }
    if (view === 'preview' && isHtml) {
      return (
        <iframe
          className="peek-frame"
          title={path}
          sandbox="allow-scripts allow-forms"
          srcDoc={sandboxHtml(text)}
          // 自动聚焦：不然方向键落在主界面上，iframe 里的监听收不到。
          onLoad={(e) => e.currentTarget.contentWindow?.focus()}
        />
      );
    }
    if (view === 'preview' && isMd) {
      return (
        <div
          className="peek-md"
          // 内容已经整段 esc 过再拼标签，链接只放行 http(s)。
          dangerouslySetInnerHTML={{ __html: renderMarkdown(text) }}
        />
      );
    }
    return (
      <textarea
        className="peek-body"
        value={text}
        readOnly={readState !== 'complete'}
        spellCheck={false}
        onChange={(e) => setText(e.target.value)}
        placeholder="（空文件）"
      />
    );
  };

  // 必须挂到 document.body：弹层所在的列有 filter/backdrop-filter，
  // 会让 position:fixed 相对那一列定位，弹层就会缩在中间一栏里、被右栏盖住。
  return createPortal(
    <div className="peek-mask" onClick={onClose} role="dialog" aria-modal="true">
      <div className="peek" onClick={(e) => e.stopPropagation()}>
        <div className="peek-head">
          <div className="peek-title">
            <b title={path}>{path.split(/[\\/]/).slice(-2).join('/')}</b>
            <span>
              {isImage || isPdf ? ext.toUpperCase() : humanSize(size)}
              {truncated ? ' · 仅预览前段，不能保存；请用外部编辑器修改' : ''}
              {dirty ? ' · 未保存' : ''}
              {canPreview ? ` · ${isHtml ? 'HTML' : isMd ? 'Markdown' : isImage ? '图片' : 'PDF'}` : ''}
            </span>
          </div>
          <div className="peek-actions">
            {canPreview && !isImage && !isPdf && (
              <>
                <button
                  className={view === 'preview' ? 'on' : ''}
                  onClick={() => setView('preview')}
                  disabled={loading}
                >
                  预览
                </button>
                <button
                  className={view === 'source' ? 'on' : ''}
                  onClick={() => setView('source')}
                  disabled={loading}
                >
                  源码
                </button>
              </>
            )}
            {!isImage && !isPdf && (
              <button onClick={() => void save()} disabled={!canSave}>
                {busy ? '处理中…' : '保存'}
              </button>
            )}
            <button onClick={() => void reveal()} disabled={loading}>
              在资源管理器打开
            </button>
            {confirmDel ? (
              <>
                <button className="danger" onClick={() => void remove()} disabled={busy}>
                  确认删除
                </button>
                <button onClick={() => setConfirmDel(false)}>取消</button>
              </>
            ) : (
              <button onClick={() => setConfirmDel(true)} disabled={loading || busy}>
                移到回收站
              </button>
            )}
            <button className="ghost" onClick={onClose}>
              关闭
            </button>
          </div>
        </div>
        {err && <p className="peek-err">{err}</p>}
        {note && <p className="peek-note">{note}</p>}
        {body()}
        <div className="peek-foot">
          删除只是移到工作区 <code>.trash/</code>，不会永久销毁；Ctrl+S 保存，Esc 关闭。
          {isHtml && ' HTML 预览在隔离沙箱里跑，碰不到主界面和接口；只引用文档内联内容，同目录的外部图片/样式可能加载不到。'}
        </div>
      </div>
    </div>,
    document.body,
  );
}
