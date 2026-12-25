/**
 * 底栏的两级模型选择器：一级选 API（含自定义端点），二级选该 API 下的模型。
 *
 * 不用原生 <select>：原生 popup 吃不到主题变量、也拍不进截图。
 * 为什么不做成单级长列表：端点能报出几百个模型，混在一起根本找不到，
 * 而且 OpenRouter 的付费模型会混进来（点了就 402）——按 API 分组后，
 * 每组只列该端点真正能用的模型。
 */
import { useEffect, useRef, useState } from 'react';
import type { ModelGroup } from './modelGroups';

export function ModelPicker({
  value,
  groups,
  currentLabel,
  onChange,
  onRemoveGroup,
  onToggleFallback,
  onMoveFallback,
  width,
}: {
  value: string;
  groups: ModelGroup[];
  currentLabel?: string;
  onChange: (v: string) => void;
  /** 删掉这个 API（连同它下面存过的模型配置）。当前正在用的那组要给提示，不能硬删。 */
  onRemoveGroup?: (g: ModelGroup) => void;
  /** 切换某套已存配置是否参与主端点故障后的备用旁路。 */
  onToggleFallback?: (profileId: string, enabled: boolean) => void;
  /** 上移 / 下移某套已存配置的备用顺序。 */
  onMoveFallback?: (profileId: string, direction: 'up' | 'down') => void;
  width?: number;
}) {
  const [open, setOpen] = useState(false);
  const [groupKey, setGroupKey] = useState<string | null>(null);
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

  const all = groups.flatMap((g) => g.options);
  const cur = all.find((o) => o.value === value);
  const group = groupKey ? groups.find((g) => g.key === groupKey) ?? null : null;
  const profileCount = all.reduce((n, o) => Math.max(n, o.orderIndex ?? -1) + 1, 0);

  const pick = (v: string) => {
    onChange(v);
    setOpen(false);
    setGroupKey(null);
  };

  return (
    <div className={`sel mpick${open ? ' open' : ''}`} ref={box} style={width ? { width } : undefined}>
      <button
        type="button"
        className="sel-btn"
        aria-haspopup="listbox"
        aria-expanded={open}
        onClick={() => {
          setGroupKey(null);
          setOpen((v) => !v);
        }}
      >
        <span className={cur || currentLabel ? '' : 'sel-ph'}>
          {cur?.label ?? currentLabel ?? '选择模型'}
        </span>
        <i className="sel-caret" aria-hidden />
      </button>
      {open && (
        <div className="mpick-panel" role="listbox">
          {!group ? (
            <>
              <div className="mpick-title">选择 API</div>
              <ul className="sel-list mpick-list">
                {groups.length === 0 && <li className="sel-empty">没有可用模型</li>}
                {groups.map((g) => (
                  <li
                    key={g.key}
                    className="mpick-group"
                    role="option"
                    aria-selected={g.options.some((o) => o.value === value)}
                    onClick={() => setGroupKey(g.key)}
                  >
                    <span className="sel-label">{g.label}</span>
                    <span className="sel-hint">
                      {g.name && g.host ? `${g.host} · ` : ''}
                      {g.note ? `${g.note} · ` : ''}
                      {g.options.length} 个模型
                    </span>
                    {onRemoveGroup && (
                      <button
                        type="button"
                        className="mpick-del"
                        title="删除这个 API（连同它下面存过的模型配置）"
                        aria-label="删除这个 API"
                        onClick={(e) => {
                          e.stopPropagation();
                          onRemoveGroup(g);
                        }}
                      >
                        ×
                      </button>
                    )}
                  </li>
                ))}
              </ul>
            </>
          ) : (
            <>
              <div className="mpick-head" onClick={() => setGroupKey(null)}>
                <span className="mpick-back" aria-hidden>
                  ‹
                </span>
                <span>
                  {group.label}
                  {group.note ? ` · ${group.note}` : ''}
                </span>
              </div>
              <ul className="sel-list mpick-list">
                {group.options.map((o) => (
                  <li
                    key={o.value}
                    role="option"
                    aria-selected={o.value === value}
                    className={o.value === value ? 'cur' : ''}
                    onClick={() => pick(o.value)}
                  >
                    {o.profileId && onToggleFallback ? (
                      <input
                        type="checkbox"
                        className="mpick-fallback"
                        title="故障时是否把这套配置作为备用端点"
                        checked={o.fallbackEnabled !== false}
                        onClick={(e) => e.stopPropagation()}
                        onChange={(e) => onToggleFallback(o.profileId!, e.target.checked)}
                      />
                    ) : null}
                    <span className="sel-label">{o.label}</span>
                    {o.hint && <span className="sel-hint">{o.hint}</span>}
                    {o.profileId && onMoveFallback ? (
                      <span className="mpick-order">
                        <button
                          type="button"
                          className="mpick-order-btn"
                          title="上移备用优先级"
                          aria-label="上移"
                          disabled={(o.orderIndex ?? 0) <= 0}
                          onClick={(e) => {
                            e.stopPropagation();
                            onMoveFallback(o.profileId!, 'up');
                          }}
                        >
                          ↑
                        </button>
                        <button
                          type="button"
                          className="mpick-order-btn"
                          title="下移备用优先级"
                          aria-label="下移"
                          disabled={(o.orderIndex ?? 0) >= profileCount - 1}
                          onClick={(e) => {
                            e.stopPropagation();
                            onMoveFallback(o.profileId!, 'down');
                          }}
                        >
                          ↓
                        </button>
                      </span>
                    ) : null}
                  </li>
                ))}
              </ul>
            </>
          )}
        </div>
      )}
    </div>
  );
}
