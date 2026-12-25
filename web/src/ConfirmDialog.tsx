/**
 * 应用内确认框。
 *
 * 为什么不用 window.confirm：WebView2 弹的是系统模态，标题写着 `127.0.0.1:7717`，
 * 和应用的深色玻璃面板完全不是一套东西，用户一眼就觉得"这不是这个软件"。
 * 这个组件只负责显示；调用方拿 Promise<boolean>，写法仍和 confirm 一样。
 */
import { useEffect, type ReactNode } from 'react';

export interface ConfirmRequest {
  title: string;
  body?: ReactNode;
  confirmLabel?: string;
  cancelLabel?: string;
  danger?: boolean;
}

export function ConfirmDialog({
  open,
  title,
  body,
  confirmLabel = '确定',
  cancelLabel = '取消',
  danger = false,
  onConfirm,
  onCancel,
}: ConfirmRequest & {
  open: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onCancel();
      if (e.key === 'Enter') onConfirm();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, onCancel, onConfirm]);

  if (!open) return null;

  return (
    <div className="confirm-backdrop" onPointerDown={(e) => e.target === e.currentTarget && onCancel()}>
      <div className="confirm-card" role="dialog" aria-modal="true" aria-label={title}>
        <div className="confirm-icon" aria-hidden="true">
          {danger ? '!' : '?'}
        </div>
        <div className="confirm-main">
          <h3>{title}</h3>
          {body && <div className="confirm-body">{body}</div>}
        </div>
        <div className="confirm-actions">
          <button className="confirm-cancel" onClick={onCancel}>
            {cancelLabel}
          </button>
          <button className={`confirm-ok${danger ? ' danger' : ''}`} onClick={onConfirm}>
            {confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
}
