/**
 * 自绘下拉框。
 *
 * 为什么不用原生 `<select>`：原生下拉的选项列表是**浏览器自己画的一层弹窗**，
 * 它既不吃页面的 CSS 变量，也拍不进截图（CDP 截不到那个弹层）。
 * 深色主题下就出现了"点开一片白底浅灰字，根本看不清"——而且我连它是白底
 * 都只能靠用户截图才知道，自己截不到。
 *
 * 自绘之后：颜色跟着主题变量走，能截图核对，也能在选项后面挂一句注解。
 */
import { useEffect, useRef, useState, type ReactNode } from 'react';

export interface Option {
  value: string;
  label: string;
  /** 第二行灰色说明（参考稿那种「标题 + 一行解释」） */
  hint?: string;
  /** 行首小图标；不传就不留位 */
  icon?: ReactNode;
}

export function Select({
  value,
  options,
  onChange,
  placeholder = '请选择',
  disabled = false,
  width,
  searchable = false,
}: {
  value: string;
  options: Option[];
  onChange: (v: string) => void;
  placeholder?: string;
  disabled?: boolean;
  width?: number;
  /** 选项多时在弹层里给一个搜索框（项目/模型这类长列表） */
  searchable?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [q, setQ] = useState('');
  const box = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (!box.current?.contains(e.target as Node)) setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setOpen(false);
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey);
    };
  }, [open]);

  const cur = options.find((o) => o.value === value);
  const ql = q.trim().toLowerCase();
  const shown = ql
    ? options.filter((o) => `${o.label} ${o.hint ?? ''}`.toLowerCase().includes(ql))
    : options;

  return (
    <div className={`sel${open ? ' open' : ''}`} ref={box} style={width ? { width } : undefined}>
      <button
        type="button"
        className="sel-btn"
        disabled={disabled}
        aria-haspopup="listbox"
        aria-expanded={open}
        onClick={() => {
          setQ('');
          setOpen((v) => !v);
        }}
      >
        <span className={cur ? '' : 'sel-ph'}>{cur?.label ?? placeholder}</span>
        <i className="sel-caret" aria-hidden />
      </button>
      {open && (
        <ul className="sel-list" role="listbox">
          {searchable && options.length > 5 && (
            <li className="sel-search-li">
              <input
                className="sel-search"
                placeholder="搜索…"
                value={q}
                onChange={(e) => setQ(e.target.value)}
                onMouseDown={(e) => e.stopPropagation()}
              />
            </li>
          )}
          {shown.length === 0 && <li className="sel-empty">没有可选项</li>}
          {shown.map((o) => (
            <li
              key={o.value}
              role="option"
              aria-selected={o.value === value}
              className={o.value === value ? 'cur' : ''}
              onClick={() => {
                onChange(o.value);
                setOpen(false);
              }}
            >
              {o.icon && <span className="sel-ico">{o.icon}</span>}
              <span className="sel-main">
                <span className="sel-label">{o.label}</span>
                {o.hint && <span className="sel-hint">{o.hint}</span>}
              </span>
              {o.value === value && (
                <span className="sel-check" aria-hidden>
                  ✓
                </span>
              )}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
