/**
 * 新建项目 / 打开文件夹。
 *
 * `window.prompt` 和 WebView2 的目录选择框各自是两套系统样式；这里只把
 * "输入名字"留在应用内。翻文件夹仍用系统原生目录框（浏览器拿不到真实路径），
 * 但选择结果会回到这张卡里，失败原因也写在卡里，不会静默。
 */
import { useEffect, useRef, useState } from 'react';

export function ProjectDialog({
  open,
  busy,
  error,
  onCancel,
  onCreate,
}: {
  open: boolean;
  busy: boolean;
  error: string;
  onCancel: () => void;
  onCreate: (name: string) => void;
}) {
  const [name, setName] = useState('');
  const input = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (!open) return;
    setName('');
    const t = window.setTimeout(() => input.current?.focus(), 40);
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onCancel();
    };
    window.addEventListener('keydown', onKey);
    return () => {
      window.clearTimeout(t);
      window.removeEventListener('keydown', onKey);
    };
  }, [open, onCancel]);

  if (!open) return null;

  return (
    <div className="confirm-backdrop" onPointerDown={(e) => e.target === e.currentTarget && onCancel()}>
      <div className="confirm-card project-card" role="dialog" aria-modal="true" aria-label="新建项目">
        <div className="confirm-icon" aria-hidden="true">
          +
        </div>
        <div className="confirm-main">
          <h3>新建项目</h3>
          <div className="confirm-body">
            会在工作区根下建一个新目录。项目之间的文件互相隔离，产物和终端记录也按项目归档。
          </div>
          <input
            ref={input}
            className="project-name"
            value={name}
            maxLength={48}
            placeholder="项目名，例如：官网改版"
            onChange={(e) => setName(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter' && !busy && name.trim()) onCreate(name.trim());
            }}
          />
          {error && <p className="project-err">{error}</p>}
        </div>
        <div className="confirm-actions">
          <button className="confirm-cancel" onClick={onCancel}>
            取消
          </button>
          <button
            className="confirm-ok"
            disabled={busy || !name.trim()}
            onClick={() => onCreate(name.trim())}
          >
            {busy ? '创建中…' : '创建'}
          </button>
        </div>
      </div>
    </div>
  );
}
