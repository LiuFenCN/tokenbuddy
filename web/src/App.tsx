import { Fragment, useCallback, useEffect, useMemo, useRef, useState, type CSSProperties, type MutableRefObject, type ReactNode, type RefObject } from 'react';
import type { PointerEvent as ReactPointerEvent } from 'react';
import {
  AvatarMedia,
  avatarLook,
  avatarOf,
  applyAvatarLook,
  migrateVideoAvatars,
  syncAvatarsFromServer,
} from './AvatarPicker';
import {
  AGENT_AVATAR,
  AGENT_LABEL,
  AGENT_ORDER,
  agentName,
  allSettled,
  applyMainIdentity,
  applyTeam,
  useBoard,
  type AgentView,
  type ClarifySlot,
  type DeliverableView,
  type LessonView,
  type RollbackView,
  type SessionView,
  type SnapshotView,
  type TaskView,
  type TurnAttachment,
  type TurnView,
} from './store';
import { isAppEvent, type AppEvent, type ModelProfile } from './protocol';
import { sendApproval, sendClarify, setSocket } from './ws';
import { Settings, type SettingsTab } from './Settings';
import { EMPTY_PERSONA, Onboarding, fetchPersona, type Persona } from './Persona';
import { ConfirmDialog, type ConfirmRequest } from './ConfirmDialog';
import { HubDialog, type HubKind } from './Hubs';
import { ProjectDialog } from './ProjectDialog';
import { Select, type Option } from './Select';
import { ModelPicker } from './ModelPicker';
import { buildModelGroups, type ModelGroup } from './modelGroups';
import { FilePeek } from './FilePeek';
import { Todos } from './Todos';
import { Splash } from './Splash';
import { useTheme, type ThemeMode } from './theme';
import { useModelHealth, type ModelHealth } from './useModelHealth';

const NOISY = new Set(['agent.status', 'task.updated', 'tool.call']);

/**
 * 把消息里的 http(s) 链接变成可点的 <a>。
 *
 * 为什么必须做：天气、搜索这类外部数据，用户手机上看到的和我们查到的
 * 经常不是一个数；只给一句"来源：wttr.in"没法核对，必须能直接点开原始数据。
 */
/**
 * 链接正文里的显示名：保留可识别的域名 + 末段，不把整条百分号 URL 铺在消息里。
 * href 仍然是原始 URL —— 只是“看起来短”，不是跳转到一个缩短服务。
 */
function shortLinkLabel(url: string): string {
  try {
    const u = new URL(url);
    let path = u.pathname;
    try {
      path = decodeURIComponent(path);
    } catch {
      /* 非法编码就保留原样，至少还能点开 */
    }
    const last = path.split('/').filter(Boolean).pop() ?? '';
    const tail = last.replace(/\.(html?|php|aspx?)$/i, '');
    const label = tail ? `${u.hostname}/${tail}` : u.hostname;
    return label.length > 36 ? `${label.slice(0, 33)}…` : label;
  } catch {
    return url.length > 40 ? `${url.slice(0, 37)}…` : url;
  }
}

function withLinks(text: string) {
  // 模型经常把链接包在反引号或 Markdown 里；连尾巴一起当成 URL，点开就是 404。
  const clean = text.replace(/`(https?:\/\/[^`\s]+)`/g, '$1');
  const parts = clean.split(
    /(\[[^\]]+\]\(https?:\/\/[^\s)]+\)|https?:\/\/[^\s<>"）)]+|github\.com\/[^\s<>"）)|]+)/g,
  );
  return parts.map((p, i) => {
    const md = p.match(/^\[([^\]]+)\]\((https?:\/\/[^\s)]+)\)$/);
    if (md) {
      return (
        <a key={i} href={md[2]} target="_blank" rel="noreferrer noopener">
          {md[1]}
        </a>
      );
    }
    // 模型常写 `github.com/x`（没有协议头）—— 不补 https:// 就永远点不开
    if (/^github\.com\//.test(p)) {
      const tail = p.match(/[。，、；：！？,.!?;:）)）」』"'`]+$/)?.[0] ?? '';
      const url = tail ? p.slice(0, -tail.length) : p;
      return (
        <span key={i}>
          <a href={`https://${url}`} title={`https://${url}`} target="_blank" rel="noreferrer noopener">
            {shortLinkLabel(`https://${url}`)}
          </a>
          {tail}
        </span>
      );
    }
    if (!/^https?:\/\//.test(p)) return p;
    // 中文句号、右括号、引号、反引号常被一起吞进链接
    const tail = p.match(/[。，、；：！？,.!?;:）)）」』"'`]+$/)?.[0] ?? '';
    const url = tail ? p.slice(0, -tail.length) : p;
    return (
      <span key={i}>
        <a href={url} title={url} target="_blank" rel="noreferrer noopener">
          {shortLinkLabel(url)}
        </a>
        {tail}
      </span>
    );
  });
}

/** 行内 Markdown：**粗体** 与 `代码` 起样式，剩下的片段照旧交给 withLinks
 *  去认 [文字](url) 和裸链。以前整段当纯文本上屏，`**` 原样露出来，
 *  读一份周报满屏星号 —— 这是"阅读有点麻烦"的一半原因。 */
function mdInline(text: string): ReactNode[] {
  const out: ReactNode[] = [];
  const re = /(\*\*[^*\n]+\*\*|`[^`\n]+`)/g;
  let last = 0;
  let m: RegExpExecArray | null;
  let k = 0;
  const pushPlain = (s: string) => {
    if (!s) return;
    out.push(<span key={`p${k++}`}>{withLinks(s)}</span>);
  };
  while ((m = re.exec(text))) {
    pushPlain(text.slice(last, m.index));
    const tok = m[0];
    if (tok.startsWith('**')) {
      out.push(<strong key={`b${k++}`}>{tok.slice(2, -2)}</strong>);
    } else {
      out.push(<code key={`c${k++}`}>{tok.slice(1, -1)}</code>);
    }
    last = m.index + tok.length;
  }
  pushPlain(text.slice(last));
  return out;
}

/**
 * 气泡里只显示"人说的话"，不显示我们自己拼进去的上下文块。
 *
 * 发出去的那句话前面可能挂着引用、项目目录、附件清单（服务端存的是**整段 wire**），
 * 刷新后从库里读回来，这些东西会原样出现在用户自己的气泡里 —— 看着像程序把自己的
 * 工作计划贴在你脸上。这里按固定格式把它们剥掉；格式改了就同步改这里。
 */
function stripWireNotes(raw: string): string {
  let s = raw;
  for (let guard = 0; guard < 4; guard += 1) {
    const before = s;
    s = s.replace(/^用户引用了会话里的一段原话（作答时以此为对象）：\n「[\s\S]*?」\n\n/, '');
    s = s.replace(/^项目目录：[^\n]*\n\n/, '');
    s = s.replace(/^附件（已保存到工作区，可直接读取）：\n(?:- [^\n]*\n)*\n?/, '');
    if (before === s) break;
  }
  return s.trim();
}

/** 块级 Markdown：标题 / 列表 / 表格 / 代码块 / 引用 / 段落。
 *  只认模型真会写的那几种，别在这里造一个完整的解析器。 */
function mdBlocks(src: string): ReactNode[] {
  const lines = src.replace(/\r\n/g, '\n').split('\n');
  const out: ReactNode[] = [];
  let i = 0;
  let key = 0;

  const isSep = (s: string) => /^\s*\|?[\s:|-]+$/.test(s) && s.includes('-');
  const cells = (s: string) =>
    s
      .replace(/^\s*\|/, '')
      .replace(/\|\s*$/, '')
      .split('|')
      .map((c) => c.trim());
  const listRe = /^\s*(?:[-*+]|\d+[.)])\s+/;

  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) {
      i++;
      continue;
    }

    // 代码块
    if (line.trim().startsWith('```')) {
      const body: string[] = [];
      i++;
      while (i < lines.length && !lines[i].trim().startsWith('```')) body.push(lines[i++]);
      i++;
      out.push(
        <pre className="md-pre" key={key++}>
          <code>{body.join('\n')}</code>
        </pre>,
      );
      continue;
    }

    // 表格：表头行 + 分隔行才认，否则只当普通文本
    if (line.includes('|') && i + 1 < lines.length && isSep(lines[i + 1])) {
      const head = cells(line);
      i += 2;
      const rows: string[][] = [];
      while (i < lines.length && lines[i].trim() && lines[i].includes('|')) rows.push(cells(lines[i++]));
      out.push(
        <div className="md-table" key={key++}>
          <table>
            <thead>
              <tr>
                {head.map((h, j) => (
                  <th key={j}>{mdInline(h)}</th>
                ))}
              </tr>
            </thead>
            <tbody>
              {rows.map((r, j) => (
                <tr key={j}>
                  {r.map((c, jj) => (
                    <td key={jj}>{mdInline(c)}</td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>,
      );
      continue;
    }

    // 标题
    const h = line.match(/^(#{1,4})\s+(.*)$/);
    if (h) {
      const level = h[1].length;
      const Tag = (['h1', 'h2', 'h3', 'h4'] as const)[level - 1];
      out.push(<Tag key={key++}>{mdInline(h[2])}</Tag>);
      i++;
      continue;
    }

    // 列表（连续若干行）
    if (listRe.test(line)) {
      const ordered = /^\s*\d/.test(line);
      const items: string[] = [];
      while (i < lines.length && listRe.test(lines[i])) items.push(lines[i++].replace(listRe, ''));
      out.push(
        ordered ? (
          <ol key={key++}>
            {items.map((it, j) => (
              <li key={j}>{mdInline(it)}</li>
            ))}
          </ol>
        ) : (
          <ul key={key++}>
            {items.map((it, j) => (
              <li key={j}>{mdInline(it)}</li>
            ))}
          </ul>
        ),
      );
      continue;
    }

    // 引用
    if (/^\s*>\s?/.test(line)) {
      const body: string[] = [];
      while (i < lines.length && /^\s*>\s?/.test(lines[i])) body.push(lines[i++].replace(/^\s*>\s?/, ''));
      out.push(<blockquote key={key++}>{mdInline(body.join('\n'))}</blockquote>);
      continue;
    }

    // 段落：连续非空行并成一段，行内换行保留
    const para: string[] = [];
    while (
      i < lines.length &&
      lines[i].trim() &&
      !lines[i].trim().startsWith('```') &&
      !/^(#{1,4})\s+/.test(lines[i]) &&
      !listRe.test(lines[i]) &&
      !/^\s*>\s?/.test(lines[i]) &&
      !(lines[i].includes('|') && i + 1 < lines.length && isSep(lines[i + 1]))
    ) {
      para.push(lines[i++]);
    }
    out.push(
      <p key={key++}>
        {para.map((l, j) => (
          <span key={j}>
            {mdInline(l)}
            {j < para.length - 1 ? <br /> : null}
          </span>
        ))}
      </p>,
    );
  }
  return out;
}

/** 执行过程里的一行：照参考稿的样子分三类 ——
 *  阶段（第 N 轮推理）只有灰标签；工具是「运行 + 等宽工具名」；其余一句话配勾。
 *  正在跑的最后一行给个跳动圆点，别用勾假装已经完成了。 */
function StepRow({ text, live }: { text: string; live?: boolean }) {
  if (/^第\s*\d+\s*轮推理$/.test(text)) {
    return (
      <li className="rl-phase">
        {text}
      </li>
    );
  }
  if (text.startsWith('调用 ')) {
    return (
      <li className="rl-row">
        <i className={`rl-ico ${live ? 'live' : 'ok'}`}>{live ? null : <Ico name="check" />}</i>
        <span>
          运行 <code>{text.slice(3)}</code>
        </span>
      </li>
    );
  }
  if (text.startsWith('思考：')) {
    // 摘要是灰字一行，不按 Markdown 渲染；星号和反引号在这里只会显得脏。
    const plain = text
      .slice(3)
      .replace(/\*\*/g, '')
      .replace(/`/g, '');
    return <li className="rl-think">{clip(plain, 160)}</li>;
  }
  const failed = text.startsWith('失败') || text.startsWith('打回');
  return (
    <li className={`rl-row${failed ? ' bad' : ''}`}>
      <i className={`rl-ico ${live ? 'live' : failed ? 'bad' : 'ok'}`}>
        {live ? null : failed ? <span className="rl-dot" /> : <Ico name="check" />}
      </i>
      <span>{text}</span>
    </li>
  );
}

/** 助手气泡正文：段落之间给间距，别挤成一坨 */
function Md({ text }: { text: string }) {
  return <div className="md">{mdBlocks(text)}</div>;
}

/**
 * 这一轮的执行过程。
 *
 * 实时那一轮的事件在内存里（`steps`），一刷新就没了 —— 历史轮次只剩一句
 * 最终回答，用户看不到"它到底干了什么、调了哪个工具"。所以历史轮次按需
 * 拉一次 `/api/replay/{runId}`，把同一套步骤重新拼出来。
 */
function RunLog({
  runId,
  steps,
  awaiting,
}: {
  runId?: string;
  steps: string[];
  awaiting?: boolean;
}) {
  const [loaded, setLoaded] = useState<string[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [open, setOpen] = useState(false);
  const shown = steps.length ? steps : loaded ?? [];

  useEffect(() => {
    // 只在真展开时去拉：一屏四十多条轮次，全量抓一遍是四十多个请求。
    if (!open || steps.length || !runId || awaiting || loaded) return;
    let dead = false;
    setBusy(true);
    fetch(`/api/replay/${encodeURIComponent(runId)}`)
      .then((r) => (r.ok ? r.json() : null))
      .then((d) => {
        if (dead || !d?.events) return;
        setLoaded(stepsOf(d.events as AppEvent[], runId));
      })
      .catch(() => setLoaded([]))
      .finally(() => {
        if (!dead) setBusy(false);
      });
    return () => {
      dead = true;
    };
  }, [runId, steps.length, awaiting, loaded, open]);

  // 历史轮次也要有这一行可点 —— 没点开之前不知道几步，但入口必须先存在，
  // 否则"看不到执行过程"又回来了。
  if (!steps.length && !runId && !awaiting) return null;
  return (
    <details
      className="runlog"
      open={awaiting || open}
      onToggle={(e) => setOpen((e.currentTarget as HTMLDetailsElement).open)}
    >
      <summary className="runlog-head">
        <span className="runlog-title">执行过程</span>
        <span className="runlog-meta">
          {shown.length ? `${shown.length} 步` : busy ? '读取记录…' : ''}
          {awaiting ? ' · 进行中' : ''}
        </span>
        <span className="runlog-caret" aria-hidden />
      </summary>
      <ol className="runlog-body">
        {shown.map((s, k) => (
          <StepRow key={k} text={s} live={awaiting && k === shown.length - 1} />
        ))}
        {!shown.length && (
          <li className="rl-think">这一轮没留下过程记录（老轮次，或记录已被清理）。</li>
        )}
      </ol>
    </details>
  );
}

type IconName =
  | 'copy'
  | 'check'
  | 'speak'
  | 'stop'
  | 'up'
  | 'down'
  | 'share'
  | 'retry'
  | 'quote'
  | 'branch'
  | 'trash'
  | 'edit'
  | 'paperclip'
  | 'folder'
  | 'shield'
  | 'chip'
  | 'plus'
  | 'arrowUp'
  | 'x'
  | 'dots'
  | 'archive'
  | 'home'
  | 'spark';

/** 消息操作只留图标，文字进 title / aria-label。 */
function Ico({ name }: { name: IconName }) {
  const paths: Record<IconName, ReactNode> = {
    copy: (
      <>
        <rect x="9" y="9" width="11" height="11" rx="2" />
        <path d="M5 15V5a2 2 0 0 1 2-2h10" />
      </>
    ),
    check: <path d="M4 12.5l5 5L20 6.5" />,
    spark: (
      <>
        <path d="M12 3l2.2 5.8L20 11l-5.8 2.2L12 19l-2.2-5.8L4 11l5.8-2.2L12 3z" />
      </>
    ),
    speak: (
      <>
        <path d="M4 9v6h3l5 4V5l-5 4H4z" />
        <path d="M16 8.5c1.2 1 1.2 6 0 7" />
      </>
    ),
    stop: <rect x="6" y="6" width="12" height="12" rx="2" />,
    up: (
      <>
        <path d="M7 11v9H4v-9h3z" />
        <path d="M7 11l4-8a2 2 0 0 1 3 1l-1 6h6a2 2 0 0 1 2 2l-2 8H7" />
      </>
    ),
    down: (
      <g transform="rotate(180 12 12)">
        <path d="M7 11v9H4v-9h3z" />
        <path d="M7 11l4-8a2 2 0 0 1 3 1l-1 6h6a2 2 0 0 1 2 2l-2 8H7" />
      </g>
    ),
    share: (
      <>
        <path d="M4 13v6a1 1 0 0 0 1 1h14a1 1 0 0 0 1-1v-6" />
        <path d="M12 3v13" />
        <path d="M7 8l5-5 5 5" />
      </>
    ),
    retry: (
      <>
        <path d="M20 11a8 8 0 1 1-2.3-5.7" />
        <path d="M20 4v7h-7" />
      </>
    ),
    quote: (
      <>
        <path d="M7 8h3v5H7zM7 13c0 2 1 3 2 3" />
        <path d="M14 8h3v5h-3zM14 13c0 2 1 3 2 3" />
      </>
    ),
    branch: (
      <>
        <circle cx="6" cy="6" r="2.2" />
        <circle cx="18" cy="6" r="2.2" />
        <circle cx="12" cy="18" r="2.2" />
        <path d="M8 7v2a3 3 0 0 0 3 3h1M16 7v2a3 3 0 0 1-3 3h-1" />
      </>
    ),
    trash: (
      <>
        <path d="M4 7h16" />
        <path d="M9 7V5h6v2" />
        <path d="M6 7l1 13h10l1-13" />
        <path d="M10 11v6M14 11v6" />
      </>
    ),
    edit: (
      <>
        <path d="M4 20h4l10-10-4-4L4 16v4z" />
        <path d="M14 6l4 4" />
      </>
    ),
    paperclip: (
      <>
        <path d="M20 11l-8.2 8.2a4.5 4.5 0 0 1-6.4-6.4l8.9-8.9a3 3 0 0 1 4.2 4.2L9 17.4a1.5 1.5 0 0 1-2.1-2.1L14 8.2" />
      </>
    ),
    folder: (
      <>
        <path d="M3 8V6a2 2 0 0 1 2-2h5l2 2h7a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8z" />
      </>
    ),
    plus: (
      <>
        <path d="M12 5v14M5 12h14" />
      </>
    ),
    shield: (
      <>
        <path d="M12 3.5l7 2.8v5.2c0 4.3-2.9 7.7-7 9.5-4.1-1.8-7-5.2-7-9.5V6.3l7-2.8z" />
        <path d="M9 12l2 2 4-4" />
      </>
    ),
    chip: (
      <>
        <rect x="7" y="7" width="10" height="10" rx="2" />
        <path d="M10 3v3M14 3v3M10 18v3M14 18v3M3 10h3M3 14h3M18 10h3M18 14h3" />
      </>
    ),
    archive: (
      <>
        <path d="M4 5h16v4H4z" />
        <path d="M6 9v10h12V9" />
        <path d="M10 13h4" />
      </>
    ),
    arrowUp: (
      <>
        <path d="M12 20V5" />
        <path d="M6 11l6-6 6 6" />
      </>
    ),
    x: <path d="M6 6l12 12M18 6L6 18" />,
    dots: <path d="M6 12h.01M12 12h.01M18 12h.01" strokeWidth={2.4} />,
    home: (
      <>
        <path d="M4 11l8-7 8 7" />
        <path d="M6 10v9h12V10" />
      </>
    ),
  };
  return (
    <svg
      className="ico"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={1.8}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      {paths[name]}
    </svg>
  );
}

function BubbleAvatar({ role, label }: { role: 'user' | 'assistant'; label: string }) {
  const src = avatarOf(role);
  if (src) {
    return <AvatarMedia className="bubble-avatar" src={src} />;
  }
  return <span className="bubble-avatar fallback">{label.trim().slice(0, 1) || '·'}</span>;
}

function fmtDuration(ms?: number): string {
  if (!ms || ms <= 0) return '';
  if (ms < 1000) return `${ms}ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
  const m = Math.floor(ms / 60_000);
  const s = Math.round((ms % 60_000) / 1000);
  return `${m}m ${s}s`;
}

/** 出字速度：只看输出 token，除以本轮真实耗时。本地小模型也照样算得出来。 */
function fmtTokRate(tokensOut: number, ms?: number): string {
  if (!tokensOut || !ms || ms <= 0) return '';
  const rate = tokensOut / (ms / 1000);
  if (!isFinite(rate) || rate <= 0) return '';
  return rate >= 10 ? `${Math.round(rate)}` : rate.toFixed(1);
}

/** 输入框上方排队的一条消息。id 用时间戳+序号，编辑/删除时好定位。 */
type Att = { name: string; path: string; size: number };
/** 排队的一条消息：附件跟着这条走，不能只存文字，否则贴图会跟错人。 */
type QueuedMsg = { id: string; text: string; atts?: Att[]; quote?: string; project?: string };
let queuedSeq = 0;
const nextQueuedId = () => `q_${Date.now()}_${++queuedSeq}`;

/**
 * 背景与启动视频：
 * - 底层背景无条件铺 `boot-last.jpg`（启动视频的末帧导出图）—— 首屏立刻有照片，
 *   截帧失败、视频缺失、缓存坏了，底下的照片都在，不会一屏黑渐变。
 * - 视频层（`Splash`）盖在上面**完整播放**：用户明确没有跳过功能，必须播完。
 * - 播完截到的末帧存 localStorage（下次开窗先铺缓存帧，视觉上无缝接着上次），
 *   存前用亮度均值/标准差验过 —— 未解码时画出来是纯黑且不报错，存进去就是永久黑背景。
 */
const BOOT_FALLBACK = '/media/boot-last.jpg';
/** 启动视频末帧的本地缓存键 */
const BOOT_FRAME_KEY = 'tokenbuddy.bootFrame';

/** `/api/lessons/recalls` 的一行：某轮里某条经验/技能的得分与注入对账。 */
interface RecallView {
  runId: string;
  lessonId: string;
  body: string;
  score: number;
  injected: boolean;
  reason: string;
  recalledAt: number;
}

const REASON_LABEL: Record<string, string> = {
  ranked: '竞争入选',
  skill: '技能',
  pattern: '错误模式',
  superseded: '技能替场',
  fallback: '保底',
};

/** `/api/patterns` 的一行：一条错误模式（同型打回 ≥3 次的沉淀物）。 */
interface PatternView {
  id: string;
  title: string;
  body: string;
  hits: number;
  createdAt: number;
}

type DocMode = 'doc' | 'speech';

/** 主工作区里的会话：根「主会话」和从它分出去的线都算，不能只认精确标题。 */
function isMainSession(s: SessionView): boolean {
  if ((s.project?.trim() || 'main') !== 'main') return false;
  const title = (s.title || '').trim();
  return title === '主会话' || title.startsWith('主会话 · 分支');
}

/** 「主会话」= 主工作区那条**根会话**，id 固定不变。
 *
 * 以前这里按标题前缀 + updatedAt 取最新，结果按一下分支、「主会话」就跳到分支上，
 * 同一个名字下面轮流显示不同时间线 —— 人看到的就是"记录乱串、昨天的消息没了"。
 * 分支是另一条线，不是主会话：回主会话永远是回根节点。
 */
function pickHomeSession(rows: SessionView[]): SessionView | undefined {
  const root = rows
    .filter(
      (s) =>
        !s.archived &&
        (s.project?.trim() || 'main') === 'main' &&
        !s.parentSessionId &&
        s.title.trim() === '主会话',
    )
    .sort((a, b) => (a.createdAt || 0) - (b.createdAt || 0))[0];
  if (root) return root;
  // 老库一条「主会话」都没有时，才回退到"家族里最新的那条"。
  return rows
    .filter((s) => !s.archived && isMainSession(s))
    .sort((a, b) => (b.updatedAt || 0) - (a.updatedAt || 0))[0];
}

function isWorkspaceSession(s: SessionView): boolean {
  const name = s.project?.trim() || 'main';
  return name !== 'main';
}

export default function App() {
  const conn = useBoard((s) => s.conn);
  const agents = useBoard((s) => s.agents);
  const tasks = useBoard((s) => s.tasks);
  const approvals = useBoard((s) => s.approvals);
  const clarifies = useBoard((s) => s.clarifies);
  const messages = useBoard((s) => s.messages);
  const log = useBoard((s) => s.log);
  const teamLog = useBoard((s) => s.teamLog);
  const runId = useBoard((s) => s.runId);
  const snapshots = useBoard((s) => s.snapshots);
  const rollbacks = useBoard((s) => s.rollbacks);
  const sessionId = useBoard((s) => s.sessionId);
  const sessions = useBoard((s) => s.sessions);
  const turns = useBoard((s) => s.turns);
  const live = useBoard((s) => s.live);
  const running = useBoard((s) => s.running);
  const deliverables = useBoard((s) => s.deliverables);
  const lessons = useBoard((s) => s.lessons);
  // 这一轮是从哪一刻开始等的。刚发出去时看板还挂着上一轮的事件，
  // 不设一道时间闸，上一轮答案会先闪一下才被清空（用户原话：很难看）。
  const liveSinceRef = useRef(0);

  // 这一轮花了多少 token。真相源是 task.completed 里的 result（执行器真的记账了），
  // 这里只是求和显示 —— 不在前端另算"字符/2.2"，那种估算一改就和账本对不上。
  const usage = Object.values(tasks).reduce(
    (acc, t) => {
      acc.tin += t.result?.tokensIn ?? 0;
      acc.tout += t.result?.tokensOut ?? 0;
      acc.cost += t.result?.costUsd ?? 0;
      return acc;
    },
    { tin: 0, tout: 0, cost: 0 },
  );

  const [input, setInput] = useState('');
  /**
   * 输入框里的「/」「@」面板。
   * start = 那个符号在文本里的下标，q = 符号后面已经打的字。
   * 只记这两样，不缓存候选列表 —— 候选永远是当前项目文件 / 命令表现算的。
   */
  const [pal, setPal] = useState<{
    kind: 'cmd' | 'file' | 'skills' | 'plugins';
    start: number;
    q: string;
    sel: number;
  } | null>(null);
  const taRef = useRef<HTMLTextAreaElement>(null);
  const [submitting, setSubmitting] = useState(false);
  /** 是否贴着底部。不在底部时才浮出「回到最新」那颗按钮。 */
  const [atBottom, setAtBottom] = useState(true);
  // 自己发消息的计数器：发一句就一定把时间线拉到底，不管当时是不是翻在上面。
  // 靠 turns.length 判断不够 —— 排队/替换会让长度不变，而"发出去却不滚"最气人。
  const [sendTick, setSendTick] = useState(0);
  /** 排队条默认收成一行，点开才展开逐条操作。 */
  const [queueOpen, setQueueOpen] = useState(false);
  // 任务在跑时继续输入 → 进排队列表。每条可「直接发送（打断当前）/编辑/删除」。
  // 用户原话：「不要再用本轮强制计算对话」—— 能不能发由服务端决定，前端不该锁死。
  const [queued, setQueued] = useState<QueuedMsg[]>([]);
  /** 引用的一段原话。挂成一个独立的小卡片，不往输入框里塞 "> "。 */
  const [quote, setQuote] = useState<string | null>(null);
  /** 附件先上传到工作区，消息里只带相对路径 —— 别把 base64 塞进上下文。 */
  const [attached, setAttached] = useState<{ name: string; path: string; size: number }[]>([]);
  const [uploading, setUploading] = useState(false);
  /** 项目 = 工作区里的顶层目录；选中后消息带「项目目录：X/」，产物自然落在那。 */
  const [projectDir, setProjectDir] = useState(
    () => localStorage.getItem('tokenbuddy.project') || 'main',
  );
  const [projectDirs, setProjectDirs] = useState<string[]>([]);
  /** 当前项目目录里的文件（真实落盘，不是会话交付卡）。 */
  const [projectFiles, setProjectFiles] = useState<{ path: string; name: string; size: number }[]>([]);
  /** 点开的文件（预览 / 编辑 / 删除弹层）。null = 没开。 */
  const [peekPath, setPeekPath] = useState<string | null>(null);
  /** 文件被改/删后递增，触发项目文件列表重取。 */
  const [filesNonce, setFilesNonce] = useState(0);
  const [projectDialog, setProjectDialog] = useState(false);
  const [projectBusy, setProjectBusy] = useState(false);
  const [projectErr, setProjectErr] = useState('');
  const [approval, setApproval] = useState('ui');
  const [modelPick, setModelPick] = useState('');
  /** 设置里存过的全部模型配置，切换 API 后旧模型仍要能选回来。 */
  const [modelProfiles, setModelProfiles] = useState<ModelProfile[]>([]);
  const [activeProfile, setActiveProfile] = useState('');
  const [notice, setNotice] = useState<{ text: string; tone: 'error' | 'info' } | null>(null);
  const showError = useCallback((text: string) => setNotice({ text, tone: 'error' }), []);
  const showInfo = useCallback((text: string) => setNotice({ text, tone: 'info' }), []);
  /** 应用内确认框；Promise<boolean> 和原来的 confirm 用法一致。 */
  const [confirmAsk, setConfirmAsk] = useState<(ConfirmRequest & { resolve: (v: boolean) => void }) | null>(null);
  const askConfirm = useCallback(
    (req: ConfirmRequest) =>
      new Promise<boolean>((resolve) => {
        setConfirmAsk({ ...req, resolve });
      }),
    [],
  );
  const settleConfirm = useCallback((ok: boolean) => {
    setConfirmAsk((cur) => {
      cur?.resolve(ok);
      return null;
    });
  }, []);

  // 气泡里的链接交给系统浏览器打开。
  // wry 没有处理 target="_blank" 的回调，锚点点了没反应（用户："链接无法直接点击跳转"）；
  // 统一在捕获阶段拦下来，走 /api/open_url，既不把应用界面顶掉，也真能跳转。
  useEffect(() => {
    const onClick = (e: MouseEvent) => {
      const el = e.target as HTMLElement | null;
      const a = el?.closest?.('a') as HTMLAnchorElement | null;
      if (!a) return;
      const href = a.getAttribute('href') ?? '';
      if (!/^https?:\/\//i.test(href)) return;
      e.preventDefault();
      e.stopPropagation();
      void fetch('/api/open_url', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ url: href }),
      }).catch(() => {});
    };
    document.addEventListener('click', onClick, true);
    return () => document.removeEventListener('click', onClick, true);
  }, []);
  const [engine, setEngine] = useState<string | null>(null);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [settingsTab, setSettingsTab] = useState<SettingsTab>('model');
  const [hub, setHub] = useState<HubKind | null>(null);
  const [inboxTotal, setInboxTotal] = useState(0);
  const [muted, setMuted] = useState<{ projects: string[]; sessions: string[] }>({
    projects: [],
    sessions: [],
  });
  const [sessionModel, setSessionModel] = useState('');
  /* ---------- 助手档案：名字/称呼/语气/关于我的记忆 ---------- */
  const [persona, setPersona] = useState<Persona | null>(null);
  /** 长期事实（env/project）。与 persona.memories 分开展示：
   * 前者是"世界状态"，后者是"关于我这个人"。混在一起会看不出哪条该删。 */
  const [facts, setFacts] = useState<
    {
      id: string;
      kind: string;
      scopeRef?: string;
      text: string;
      pinned: boolean;
      /** 服务端判定：过一夜就错的那种（天气/气温/湿度），界面上归「短期」 */
      volatile?: boolean;
    }[]
  >([]);
  /** 每日记忆（当前会话的日记）。以前只在库里躺着，界面上看不到 —— 记忆页只剩「长期」一项。 */
  const [daily, setDaily] = useState<{ text: string; updatedAt?: number } | null>(null);
  /** 经验库（/api/lessons 最近 20 条）。不用 store 里那份：那是本会话事件，
   *  换会话就是 0 条 —— 记忆页要看的是「库里到底攒了什么」。 */
  const [memLessons, setMemLessons] = useState<
    { id: string; body: string; hits?: number; createdAt?: number }[]
  >([]);
  // 头像存在 localStorage（本机设置，不跟服务端跑）。设置页改完后发一个事件，
  // 这里 bump 一下重画 —— 否则要刷新整页才看得到新头像。
  const [, setAvatarRev] = useState(0);
  const [copiedId, setCopiedId] = useState<string | null>(null);
  /** 消息级 UI 状态：点赞、删除、朗读、编辑。都不写服务端历史，只影响当前看板。 */
  const [feedback, setFeedback] = useState<Record<string, 'up' | 'down'>>({});
  const [hiddenMsgs, setHiddenMsgs] = useState<string[]>([]);
  const [readId, setReadId] = useState<string | null>(null);
  const [editing, setEditing] = useState<{ key: string; text: string } | null>(null);
  const [edited, setEdited] = useState<Record<string, string>>({});
  /** 左侧会话行内改标题/删除：只动列表，不碰当前对话状态。 */
  const [renamingSession, setRenamingSession] = useState<{ id: string; title: string } | null>(null);
  /** 左侧工作区名行内重命名。 */
  const [renamingWorkspace, setRenamingWorkspace] = useState<{ name: string; value: string } | null>(
    null,
  );
  useEffect(() => {
    const look = avatarLook();
    applyAvatarLook(look.size, look.shape);
  }, []);

  useEffect(() => {
    const bump = () => setAvatarRev((n) => n + 1);
    window.addEventListener('tb-avatar', bump);
    return () => window.removeEventListener('tb-avatar', bump);
  }, []);
  // 名字以档案为准：用户改过「小助」，气泡就不该还写「主助理」。
  const assistantName = persona?.assistantName?.trim() || '主助理';
  const userName = persona?.userName?.trim() || '你';
  /** 向导开着吗。首次启动由 `/api/persona` 的 onboarded 决定；
   *  之后可以从设置里点「重新引导」再开一次。 */
  const [wizard, setWizard] = useState(false);
  // 窄窗开局就不要把抽屉展开：它一开就盖住整个时间线，人第一眼会以为界面坏了
  const [sideOpen, setSideOpen] = useState(() => window.innerWidth > 980);
  // 三栏各自可拖宽：左栏菜单 160–300，右栏上下文 280–480，中间吃剩余。
  // 宽度只存本机（localStorage），不跟服务端设置走。
  const [navW, setNavW] = useState(() => {
    const v = Number(localStorage.getItem('tb.navW'));
    return Number.isFinite(v) && v >= 160 && v <= 300 ? v : 208;
  });
  const [sideW, setSideW] = useState(() => {
    const v = Number(localStorage.getItem('tb.sideW'));
    return Number.isFinite(v) && v >= 280 && v <= 480 ? v : 360;
  });
  const beginColDrag = (which: 'nav' | 'side', startX: number, startW: number) => {
    const move = (ev: PointerEvent) => {
      const dx = ev.clientX - startX;
      const raw = which === 'nav' ? startW + dx : startW - dx;
      const next = Math.round(
        which === 'nav' ? Math.min(300, Math.max(160, raw)) : Math.min(480, Math.max(280, raw)),
      );
      if (which === 'nav') setNavW(next);
      else setSideW(next);
    };
    const up = () => {
      window.removeEventListener('pointermove', move);
      window.removeEventListener('pointerup', up);
      setNavW((w) => {
        localStorage.setItem('tb.navW', String(w));
        return w;
      });
      setSideW((w) => {
        localStorage.setItem('tb.sideW', String(w));
        return w;
      });
      document.body.style.cursor = '';
      document.body.style.userSelect = '';
    };
    document.body.style.cursor = 'col-resize';
    document.body.style.userSelect = 'none';
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', up);
  };
  const bootedRef = useRef(false);
  const sessionSwitchSeq = useRef(0);

  /* ---------- 拉一次档案，决定要不要弹首启向导 ---------- */
  useEffect(() => {
    let alive = true;
    void fetchPersona().then((p) => {
      if (!alive) return;
      setPersona(p);
      // 只有**服务端明确说没引导过**才弹。拿不到档案时 onboarded 兜底为 true，
      // 因此网络抖一下不会让人重新填一遍表。
      if (!p.onboarded) setWizard(true);
    });
    return () => {
      alive = false;
    };
  }, []);

  /* ---------- 拉一次岗位表，让界面上的人跟服务端对齐 ---------- */
  // 默认分工是用户可改的（设置 → 团队），所以名字/头像/顺序都不能写死在前端。
  // 拉不到就用 store 里的兜底默认 —— 网络抖一下不至于让侧栏空掉。
  // 这几张表是模块级可变对象，React 感知不到变化，所以要手动 bump 一下。
  const [, setTeamTick] = useState(0);
  const onTeamChanged = useCallback(
    (agents: { id: string; name: string; avatar: string }[]) => {
      applyTeam(agents);
      setTeamTick((n) => n + 1);
    },
    [],
  );
  useEffect(() => {
    let alive = true;
    void fetch('/api/agents')
      .then((r) => (r.ok ? r.json() : null))
      .then((j: { agents?: { id: string; name: string; avatar: string }[] } | null) => {
        if (alive && j?.agents) {
          applyTeam(j.agents);
          setTeamTick((n) => n + 1);
        }
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, []);

  // 档案里的名字是主 Agent 的唯一显示名：改名后右栏/任务卡/团队设置里
  // 都不该再露出「主助理」这个兜底名。
  useEffect(() => {
    applyMainIdentity(persona?.assistantName);
    setTeamTick((n) => n + 1);
  }, [persona?.assistantName]);

  /* ---------- 启动视频 → 背景 ---------- */
  // 视频最多盖 2 秒（Splash 自己计时），到时立刻放行，不再额外等。
  const [splash, setSplash] = useState(true);
  // 启动视频最多盖 1.8 秒；到点后 UI 各栏从自己的方向弹入。
  // 用独立状态而不是等 Splash 卸载：视频要在 UI 出来之后继续播到最后一帧。
  const [uiIn, setUiIn] = useState(false);
  /** 入场动画只跑一次。窗口最小化/还原时 WebView 会重建合成层，
   *  若入场 animation 还挂在元素上，左栏会莫名其妙再滑一次。 */
  const [introDone, setIntroDone] = useState(false);
  // 视频头像已停用：老数据在启动时迁成一张静态帧，别让它在后台继续解码。
  // 迁完再跟服务端对一次头像（版本变了才下载），换机器/清缓存不丢。
  useEffect(() => {
    migrateVideoAvatars();
    void syncAvatarsFromServer();
  }, []);
  useEffect(() => {
    const t = window.setTimeout(() => setUiIn(true), 1800);
    const t2 = window.setTimeout(() => setIntroDone(true), 2600);
    return () => {
      window.clearTimeout(t);
      window.clearTimeout(t2);
    };
  }, []);
  const onSplashDone = useCallback((frame: string | null) => {
    // frame 为 null = 这一次没截到可用的帧（解码没赶上/截出来是黑场/视频缺失）。
    // 此时**什么都不动**：兜底图已经在下面那个 effect 里铺好了，别把它撤掉。
    if (frame) {
      try {
        localStorage.setItem(BOOT_FRAME_KEY, frame);
      } catch {
        // 存不下（配额/隐私模式）就只用这一次，不影响启动
      }
      document.documentElement.style.setProperty('--boot-bg', `url("${frame}")`);
      document.documentElement.dataset.boot = '1';
    }
    setSplash(false);
  }, []);

  useEffect(() => {
    // 桌面应用里那套「后退 / 刷新 / 另存为 / 检查」是浏览器的菜单，不是我们的功能。
    // 输入框和代码块保留原生菜单（复制/粘贴/剪切真的要用）。
    const onCtx = (e: MouseEvent) => {
      const t = e.target as HTMLElement | null;
      if (t?.closest('textarea, input, code, pre, [contenteditable="true"]')) return;
      e.preventDefault();
    };
    window.addEventListener('contextmenu', onCtx);
    return () => window.removeEventListener('contextmenu', onCtx);
  }, []);

  useEffect(() => {
    const el = document.documentElement;
    const use = (src: string) => {
      el.style.setProperty('--boot-bg', `url("${src}")`);
      el.dataset.boot = '1';
    };

    // 先无条件铺兜底图：首屏就有照片，不用等视频、也不用等缓存读出来
    use(BOOT_FALLBACK);

    const cached = localStorage.getItem(BOOT_FRAME_KEY);
    if (!cached) return;
    // 缓存里那张可能已经坏了（截到黑场被存下来过）。解不出来就当没有 ——
    // 宁可继续用兜底图，也不能拿一张黑图把背景盖掉。
    const probe = new Image();
    probe.onload = () => use(cached);
    probe.onerror = () => {
      try {
        localStorage.removeItem(BOOT_FRAME_KEY);
      } catch {
        /* 清不掉也无所谓：下次照样走兜底 */
      }
    };
    probe.src = cached;
  }, []);

  const { health, refresh: refreshHealth } = useModelHealth();

  const refreshInbox = useCallback(async () => {
    try {
      const r = await fetch('/api/inbox', { cache: 'no-store' });
      if (!r.ok) return;
      const d = (await r.json()) as {
        total?: number;
        mutedProjects?: string[];
        mutedSessions?: string[];
      };
      setInboxTotal(typeof d.total === 'number' && Number.isFinite(d.total) ? d.total : 0);
      setMuted({
        projects: Array.isArray(d.mutedProjects) ? d.mutedProjects : [],
        sessions: Array.isArray(d.mutedSessions) ? d.mutedSessions : [],
      });
    } catch {
      // 收件箱只是提示角标：后端暂时读不到时不打断主会话。
    }
  }, []);

  const toggleMute = useCallback(
    async (opts: { project?: string; sessionId?: string }, mutedNow: boolean) => {
      try {
        await fetch('/api/mute', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ ...opts, muted: !mutedNow }),
        });
        void refreshInbox();
      } catch {
        /* 静音失败不打断主会话 */
      }
    },
    [refreshInbox],
  );

  // 会话级模型档位：跟着当前会话走，空 = 跟全局默认。
  useEffect(() => {
    if (!sessionId) {
      setSessionModel('');
      return;
    }
    let alive = true;
    void fetch(`/api/sessions/${encodeURIComponent(sessionId)}`, { cache: 'no-store' })
      .then((r) => (r.ok ? r.json() : null))
      .then((d: { modelProfile?: string | null } | null) => {
        if (alive) setSessionModel(typeof d?.modelProfile === 'string' ? d.modelProfile : '');
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [sessionId]);

  useEffect(() => {
    void refreshInbox();
    const t = window.setInterval(() => void refreshInbox(), 10_000);
    return () => window.clearInterval(t);
  }, [refreshInbox]);
  const { mode: themeMode, resolved: theme, setMode: setThemeMode, toggle: toggleTheme } = useTheme();

  /* ---------- 底栏：设置 / 项目 / 模型 ---------- */
  useEffect(() => {
    let alive = true;
    void fetch('/api/settings', { cache: 'no-store' })
      .then((r) => (r.ok ? r.json() : null))
      .then((d: { approval?: string } | null) => {
        if (alive && d?.approval) setApproval(d.approval);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, []);

  const loadProjectDirs = useCallback(async () => {
    const r = await fetch('/api/workspace/tree?path=', { cache: 'no-store' });
    const d = r.ok
      ? ((await r.json()) as { entries?: { path: string; name: string; dir: boolean }[] } | null)
      : null;
    const dirs = (d?.entries ?? [])
      // 项目是**工作区顶层目录**。根目录树里也会带回 main/notes 这种子目录，
      // 如果照名字收进来，侧栏会出现两个都叫 notes 的工作区（真机踩过）。
      .filter((e) => e.dir && !e.name.startsWith('.') && !e.path.includes('/'))
      .map((e) => e.name);
    setProjectDirs([...new Set(dirs)]);
    // 之前选的项目被删了就别继续挂着；工作区根不能当项目，回主工作区。
    setProjectDir((cur) => (cur && !dirs.includes(cur) ? 'main' : cur || 'main'));
    return dirs;
  }, []);

  const createProject = useCallback(
    async (name: string) => {
      setProjectBusy(true);
      setProjectErr('');
      try {
        const r = await fetch('/api/projects/new', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ name }),
        });
        const d = (await r.json()) as { ok?: boolean; name?: string; error?: string };
        if (!r.ok || !d.ok) {
          setProjectErr(d.error ?? '新建失败');
          return;
        }
        const made = d.name ?? name;
        await loadProjectDirs();
        setProjectDir(made);
        setProjectDialog(false);
        showInfo(`项目「${made}」已建好，接下来的文件会落到这个目录`);
      } catch {
        setProjectErr('请求没送达，检查服务端是否还在');
      } finally {
        setProjectBusy(false);
      }
    },
    [loadProjectDirs, showInfo],
  );

  const refreshFacts = useCallback(async () => {
    try {
      const q = projectDir ? `?project=${encodeURIComponent(projectDir)}` : '';
      const r = await fetch(`/api/memories${q}`);
      if (!r.ok) return;
      const d = (await r.json()) as {
        memories?: {
          id: string;
          kind: string;
          scopeRef?: string;
          text: string;
          pinned: boolean;
        }[];
      };
      setFacts(d.memories ?? []);
    } catch {
      // 记忆拉不到不影响对话
    }
  }, [projectDir]);

  const deleteFact = useCallback(
    async (id: string, text: string) => {
      const ok = await askConfirm({
        title: '删掉这条长期记忆？',
        body: `“${text}”\n\n会软归档（不是物理删除），以后整理轮仍能找回。`,
        confirmLabel: '删除',
        danger: true,
      });
      if (!ok) return;
      try {
        const r = await fetch(`/api/memories/${encodeURIComponent(id)}`, { method: 'DELETE' });
        if (!r.ok) throw new Error(`HTTP ${r.status}`);
        await refreshFacts();
        showInfo('已归档这条记忆');
      } catch (e) {
        showError(`删除失败：${String(e)}`);
      }
    },
    [askConfirm, refreshFacts, showInfo, showError],
  );

  useEffect(() => {
    void refreshFacts();
  }, [refreshFacts]);

  const syncVault = useCallback(async () => {
    try {
      const r = await fetch('/api/memories/sync', { method: 'POST' });
      const d = (await r.json()) as {
        ok?: boolean;
        error?: string;
        imported?: number;
        updated?: number;
        pinned?: number;
        archived?: number;
        conflicts?: number;
      };
      if (!r.ok || !d.ok) {
        showError(d.error ?? '同步失败');
        return;
      }
      showInfo(
        `已双向同步：新增 ${d.imported ?? 0}、改 ${d.updated ?? 0}、置顶 ${d.pinned ?? 0}、归档 ${d.archived ?? 0}` +
          (d.conflicts ? `，${d.conflicts} 条冲突按文件为准` : ''),
      );
      await refreshFacts();
      void refreshHealth();
    } catch {
      showError('同步请求没送达');
    }
  }, [showError, showInfo, refreshHealth, refreshFacts]);

  const openProjectFolder = useCallback(async () => {
    setProjectBusy(true);
    try {
      const r = await fetch('/api/projects/open', { method: 'POST' });
      const d = (await r.json()) as { ok?: boolean; name?: string; error?: string };
      if (!r.ok || !d.ok) {
        if (d.error && d.error !== '已取消') showError(d.error);
        return;
      }
      await loadProjectDirs();
      if (d.name) setProjectDir(d.name);
      showInfo(d.name ? `已切到项目「${d.name}」` : '已切到工作区根');
    } catch {
      showError('打开文件夹失败，检查服务端是否还在');
    } finally {
      setProjectBusy(false);
    }
  }, [loadProjectDirs, showError, showInfo]);

  async function renameWorkspace(from: string, to: string) {
      const clean = to.trim();
      if (!clean || clean === from) {
        setRenamingWorkspace(null);
        return;
      }
      try {
        const r = await fetch('/api/projects/rename', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ from, to: clean }),
        });
        const d = (await r.json()) as { ok?: boolean; error?: string };
        if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
        await loadProjectDirs();
        await refreshSessions();
        setProjectDir((cur) => (cur === from ? clean : cur));
        setRenamingWorkspace(null);
        showInfo(`工作区「${from}」已改名为「${clean}」`);
      } catch (e) {
        showError(`改名失败：${String((e as Error)?.message ?? e)}`);
      }
  }

  async function newWorkspaceSession(project: string) {
      try {
        const r = await fetch('/api/sessions', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ project, title: '' }),
        });
        const d = (await r.json()) as { ok?: boolean; sessionId?: string; error?: string };
        if (!r.ok || !d.ok || !d.sessionId) throw new Error(d.error ?? `HTTP ${r.status}`);
        await refreshSessions();
        setProjectDir(project);
        await switchSession(d.sessionId);
        showInfo(`已在「${project}」新建会话`);
      } catch (e) {
        showError(`新建会话失败：${String((e as Error)?.message ?? e)}`);
      }
  }

  async function revealWorkspace(project: string) {
      try {
        const r = await fetch('/api/projects/reveal', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ name: project }),
        });
        const d = (await r.json()) as { ok?: boolean; error?: string };
        if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
      } catch (e) {
        showError(`打开文件夹失败：${String((e as Error)?.message ?? e)}`);
      }
  }

  async function archiveWorkspace(project: string) {
      if (
        !(await askConfirm({
          title: `归档工作区「${project}」？`,
          body: '整个工作区会移到 .archive 里，文件不删；归档后不再显示在左侧。',
          confirmLabel: '归档',
        }))
      ) {
        return;
      }
      try {
        const r = await fetch('/api/projects/archive', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ name: project }),
        });
        const d = (await r.json()) as { ok?: boolean; error?: string };
        if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
        await loadProjectDirs();
        await refreshSessions();
        if (projectDir === project) await openHomeSession();
        showInfo(`工作区「${project}」已归档`);
      } catch (e) {
        showError(`归档失败：${String((e as Error)?.message ?? e)}`);
      }
  }

  async function deleteWorkspace(project: string) {
      if (
        !(await askConfirm({
          title: `删除工作区「${project}」？`,
          body: '整个工作区会移到 .trash 里，不会物理删除；确认后从左侧列表移除。',
          confirmLabel: '删除',
          danger: true,
        }))
      ) {
        return;
      }
      try {
        const r = await fetch('/api/projects/delete', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ name: project }),
        });
        const d = (await r.json()) as { ok?: boolean; error?: string };
        if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
        await loadProjectDirs();
        await refreshSessions();
        if (projectDir === project) await openHomeSession();
        showInfo(`工作区「${project}」已移入回收目录`);
      } catch (e) {
        showError(`删除失败：${String((e as Error)?.message ?? e)}`);
      }
  }

  useEffect(() => {
    // 顶层目录 = 可选工作区。工作区根不能直接当项目。
    void loadProjectDirs().catch(() => {});
  }, [sessionId, loadProjectDirs]);

  useEffect(() => {
    // 项目是“这个会话用什么目录”，不是全局偏好：A 会话做 main、
    // B 会话做 game-mod 时不该互相改。本会话没手动选过就跟着它的归属工作区。
    // 还没落到会话上（草稿）时不覆盖：点工作区新建的草稿要保住它自己的目录。
    if (!sessionId) return;
    const key = `tokenbuddy.project.${sessionId}`;
    const saved = localStorage.getItem(key);
    if (saved) {
      setProjectDir(saved);
      return;
    }
    const row = sessions.find((s) => s.id === sessionId);
    const fallback = row?.project?.trim() || localStorage.getItem('tokenbuddy.project.draft') || 'main';
    setProjectDir(fallback);
  }, [sessionId, sessions]);

  useEffect(() => {
    // 记住每个会话上次选的工作区；不然刷新会话列表会被归属工作区覆盖回去。
    const key = sessionId ? `tokenbuddy.project.${sessionId}` : 'tokenbuddy.project.draft';
    if (projectDir) localStorage.setItem(key, projectDir);
  }, [projectDir, sessionId]);

  useEffect(() => {
    // 「当前项目产物」读的是项目目录里真实存在的文件；
    // 没有选项目时不要递归工作区根 —— 那会一次扫出几百个会话目录。
    if (!projectDir) {
      setProjectFiles([]);
      return;
    }
    let alive = true;
    fetch(`/api/workspace/tree?path=${encodeURIComponent(projectDir)}`, { cache: 'no-store' })
      .then((r) => r.json())
      .then((d) => {
        if (!alive) return;
        const files = ((d.entries ?? []) as { path: string; name: string; dir: boolean; size: number }[])
          .filter((e) => !e.dir)
          .slice(0, 200);
        setProjectFiles(files);
      })
      .catch(() => {
        if (alive) setProjectFiles([]);
      });
    return () => {
      alive = false;
    };
  }, [projectDir, sessionId, filesNonce]);

  /** 产物列表行上的删除：确认后移到 .trash，刷新列表并关掉正在看的弹层。 */
  const trashFile = useCallback(
    async (p: string) => {
      const ok = await askConfirm({
        title: '把这个文件移到回收站？',
        body: `${p}\n\n不会永久删除，文件会落到工作区 .trash/ 里，可以找回。`,
        confirmLabel: '移到回收站',
        danger: true,
      });
      if (!ok) return;
      try {
        const r = await fetch('/api/workspace/file/delete', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ path: p }),
        });
        const b = (await r.json().catch(() => null)) as { ok?: boolean; error?: string } | null;
        if (!r.ok || !b?.ok) throw new Error(b?.error ?? `HTTP ${r.status}`);
        showInfo('已移到回收站');
        setFilesNonce((n) => n + 1);
        setPeekPath((cur) => (cur === p ? null : cur));
      } catch (e) {
        showError(`删除失败：${String((e as Error)?.message ?? e)}`);
      }
    },
    [askConfirm, showInfo, showError],
  );

  /** 底栏下拉的数据源：用户存过的每套配置 + 当前端点报出的模型。 */
  const loadModelProfiles = useCallback(async () => {
    try {
      const r = await fetch('/api/model/profiles', { cache: 'no-store' });
      if (!r.ok) return;
      const d = (await r.json()) as { profiles?: ModelProfile[]; active?: string | null };
      setModelProfiles(d.profiles ?? []);
      setActiveProfile(d.active ?? '');
    } catch {
      // 读不到就退回当前端点列表，不能因此打断使用
    }
  }, []);

  useEffect(() => {
    void loadModelProfiles();
  }, [loadModelProfiles]);

  /** 删掉一个 API（连同它下面存过的模型配置）。
   *  正在用的那组不给删：删了当前会话立刻没有可用模型，等于把人晾在这儿。 */
  const removeModelGroup = useCallback(
    async (g: ModelGroup) => {
      if (g.profileIds.length === 0) {
        showInfo('这一组是当前端点临时探测出来的，没有存过配置，删不了；换个端点它自己就不出现了');
        return;
      }
      const activeBase = modelProfiles.find((p) => p.id === activeProfile)?.base_url;
      if (activeBase === g.key) {
        showInfo('这是正在用的 API，先在下面挑别的模型，再回来删它');
        return;
      }
      const ok = await askConfirm({
        title: `删除 ${g.label}？`,
        danger: true,
        confirmLabel: '删除',
        body: (
          <>
            会删掉这个地址下存过的 {g.profileIds.length} 套模型配置（{g.host ?? g.key}）。
            地址本身不会被卸载，随时可以在设置里重新加回来。
          </>
        ),
      });
      if (!ok) return;
      let removed = 0;
      for (const id of g.profileIds) {
        try {
          const r = await fetch('/api/model/profiles', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ action: 'remove', id }),
          });
          if (r.ok) removed += 1;
        } catch {
          // 单条失败继续删剩下的，最后按实际删掉的条数报
        }
      }
      await loadModelProfiles();
      showInfo(removed > 0 ? `已删掉 ${g.label} 的 ${removed} 套配置` : '没删掉，接口报错了');
    },
    [activeProfile, modelProfiles, askConfirm, loadModelProfiles, showInfo],
  );

  /** 切换某套已存配置是否参与故障备用；开关即时热切换备用列表，不重启。 */
  const toggleModelFallback = useCallback(
    async (profileId: string, enabled: boolean) => {
      try {
        const r = await fetch('/api/model/profiles', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ action: 'set_fallback', id: profileId, enabled }),
        });
        if (!r.ok) throw new Error((await r.text()).slice(0, 200));
        await loadModelProfiles();
      } catch (e) {
        showError(e instanceof Error ? e.message : String(e));
      }
    },
    [loadModelProfiles, showError],
  );

  /** 上移 / 下移备用配置顺序；顺序立即写盘并热切换备用列表。 */
  const moveModelFallback = useCallback(
    async (profileId: string, direction: 'up' | 'down') => {
      try {
        const r = await fetch('/api/model/profiles', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ action: 'move', id: profileId, direction }),
        });
        if (!r.ok) throw new Error((await r.text()).slice(0, 200));
        await loadModelProfiles();
      } catch (e) {
        showError(e instanceof Error ? e.message : String(e));
      }
    },
    [loadModelProfiles, showError],
  );

  useEffect(() => {
    if (activeProfile && modelProfiles.some((p) => p.id === activeProfile)) {
      setModelPick(activeProfile);
    } else if (health?.model) {
      setModelPick(health.model);
    }
  }, [health?.model, activeProfile, modelProfiles]);

  /** 底栏下拉：按 API（base_url）分成两级，OpenRouter 的付费模型不进列表。 */
  const modelGroups = useMemo(
    () =>
      buildModelGroups(
        modelProfiles,
        health?.baseUrl ?? null,
        (health?.models ?? []).filter((m): m is string => !!m),
      ),
    [health?.baseUrl, health?.models, modelProfiles],
  );
  // 当前档位若被过滤掉了（比如曾选过 OpenRouter 付费模型），按钮上仍显示真名，
  // 不能假装没选——否则用户以为空着，实际请求还在打那个会 402 的模型。
  const modelCurrentLabel = useMemo(() => {
    const hit = modelProfiles.find((p) => p.id === (modelPick || activeProfile));
    if (hit) return hit.model;
    if (modelPick.startsWith('model:')) return modelPick.slice(6);
    return health?.model || '';
  }, [health?.model, modelPick, activeProfile, modelProfiles]);

  const saveComposerSetting = useCallback(
    async (patch: Record<string, string>) => {
      try {
        const r = await fetch('/api/settings', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(patch),
        });
        if (!r.ok) throw new Error((await r.text()).slice(0, 200));
        await refreshHealth();
        void loadModelProfiles();
      } catch (e) {
        showError(`设置没保存上：${String((e as Error)?.message ?? e)}`);
      }
    },
    [refreshHealth, showError, loadModelProfiles],
  );

  const pickFiles = useCallback(
    async (files: FileList | File[] | null) => {
      if (!files || files.length === 0) return;
      setUploading(true);
      try {
        for (const f of Array.from(files)) {
          const fd = new FormData();
          fd.append('file', f, f.name);
          const r = await fetch('/api/uploads', { method: 'POST', body: fd });
          const d = (await r.json().catch(() => null)) as
            | { ok?: boolean; files?: { name: string; path: string; size: number }[]; error?: string }
            | null;
          if (!r.ok || !d?.ok || !d.files?.length) throw new Error(d?.error ?? `HTTP ${r.status}`);
          setAttached((cur) => [...cur, ...(d.files ?? [])]);
        }
      } catch (e) {
        showError(`附件没传上去：${String((e as Error)?.message ?? e)}`);
      } finally {
        setUploading(false);
      }
    },
    [showError],
  );

  /* ---------- 交付物查看（按 runId 缓存原文与讲稿） ---------- */
  const [docView, setDocView] = useState<{ runId: string; mode: DocMode } | null>(null);
  const [docCache, setDocCache] = useState<Record<string, { doc?: string; speech?: string }>>({});
  const [docLoading, setDocLoading] = useState(false);
  const [speaking, setSpeaking] = useState(false);

  /**
   * 服务端"最新一轮"所属的会话。
   *
   * 判断"现在是不是在看历史"靠它：会话 id 不同 = 历史，此时不能再跟随广播，
   * 否则读旧账时被新事件顶掉页面。
   */
  const newestSessionRef = useRef<string | undefined>(undefined);

  /* ---------- 小工具：拉轮次、回放某个 run ---------- */

  const fetchTurns = useCallback(async (id: string): Promise<TurnView[]> => {
    try {
      const r = await fetch(`/api/sessions/${encodeURIComponent(id)}`);
      if (!r.ok) return [];
      const d = await r.json();
      return ((d.turns ?? []) as TurnView[]).slice();
    } catch {
      return [];
    }
  }, []);

  const replayInto = useCallback(async (run: string) => {
    const apply = useBoard.getState().apply;
    try {
      const r = await fetch(`/api/replay/${encodeURIComponent(run)}`);
      if (!r.ok) return;
      const d = await r.json();
      // 事件按 run 存，没有 sessionId；后端现在会带出来。切换会话的瞬间
      // 若拿到别会话的回放，必须整包丢掉，否则时间线会混进另一个版本。
      const current = useBoard.getState().sessionId;
      if (d.sessionId && current && d.sessionId !== current) return;
      for (const e of (d.events ?? []) as unknown[]) {
        if (isAppEvent(e)) apply(e as AppEvent);
      }
    } catch {
      // 回放失败不该挡住页面：至少会话列表和轮次还在，人还能接着发
    }
  }, []);

  const refreshSessions = useCallback(async () => {
    try {
      const r = await fetch('/api/sessions');
      if (!r.ok) return;
      const d = await r.json();
      const rows = (d.sessions ?? []) as SessionView[];
      useBoard.getState().setSessions(rows);
      // 当前界面上挂着的会话可能已经被删/归档（老版本会留下孤儿会话）。
      // 找不到归属就回主会话：绝不把一堆消息留在“不属于任何会话”的状态。
      const cur = useBoard.getState().sessionId;
      if (!cur || !rows.some((s) => s.id === cur)) {
        // 兜底只回主会话：随便挑一条最近的，会把人扔进某个工作区的旧会话里
        const home = pickHomeSession(rows);
        if (home) {
          const list = await fetchTurns(home.id);
          useBoard.getState().openSession(home.id, list);
          newestSessionRef.current = home.id;
        }
      }
    } catch {
      // 静默：列表拉不到不影响正在看的内容
    }
  }, [fetchTurns]);

  /* ---------- 连接：先回放，再挂 WS ---------- */
  useEffect(() => {
    if (bootedRef.current) return;
    bootedRef.current = true;

    const board = useBoard.getState();
    const apply = board.apply;
    const setConn = board.setConn;
    let ws: WebSocket | null = null;
    let alive = true;
    let reconnectTimer: number | undefined;
    let heartbeat: number | undefined;

    (async () => {
      // 先把会话表拉回来：入口默认是「主会话」，不是库里最新的那条 —
      // 那条很可能是隐藏的旧试跑会话，开机就打开它等于把人扔进垃圾堆。
      await refreshSessions();
      const rows = useBoard.getState().sessions;
      const home = pickHomeSession(rows);
      // 刷新页面后不该是一片空白：先把最近一轮的事件重放一遍
      try {
        const r = await fetch('/api/latest');
        if (r.ok) {
          const data = await r.json();
          const sid: string | null = data.sessionId ?? null;
          const row = sid ? rows.find((s) => s.id === sid) : undefined;
          // 只认「工作区会话」或「主会话」：主工作区里那些没有入口的旧会话不认，
          // 认了刷新页面就会停在一条左栏根本看不见的会话里。
          const keep = Boolean(
            sid &&
              row &&
              (isWorkspaceSession(row) || isMainSession(row)),
          );
          if (sid && keep) {
            const list = await fetchTurns(sid);
            useBoard.getState().openSession(sid, list);
            newestSessionRef.current = sid;
          } else if (home && !useBoard.getState().sessionId) {
            const list = await fetchTurns(home.id);
            useBoard.getState().openSession(home.id, list);
            newestSessionRef.current = home.id;
          }
          if (sid && keep) {
            for (const e of (data.events ?? []) as unknown[]) {
              if (isAppEvent(e)) apply(e as AppEvent);
            }
          }
        }
      } catch {
        // 服务没起来就安静地等 WS，别在界面上刷红字
      }
      if (!alive) return;

      const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';

      /* ---------- 补拉回放：WS 只推"连上之后"的事件 ---------- */
      // 广播没有订阅者就没有回放：提交如果抢在 WS 建立之前（界面无启动层后
      // 这完全可能），run 的前缀事件（run.started / plan / task.created）就
      // 永久错过 —— lastSeq 从半路开始，任务面板空白、轮次永远换不成真相，
      // 而且**一点报错都没有**。所以每次连上（含断线重连）都补拉一次：
      //   已知 run → 回放这个 run（seq 过滤器天然去重，已见过的直接丢弃）
      //   还没有 run → 拿最近一轮兜底（与页面加载时的行为一致）
      const backfill = async () => {
        try {
          const rid = useBoard.getState().runId;
          const url = rid
            ? `/api/replay/${encodeURIComponent(rid)}`
            : '/api/latest';
          const r = await fetch(url, { cache: 'no-store' });
          if (!r.ok) return;
          const d = await r.json();
          // WS 刚连上时 runId 可能还没落进看板；/api/latest 是全局最新一轮，
          // 它可能属于别的会话。没有这层校验，切菜单就会把旧会话的答案
          // 灌进当前页面，看起来像同一问题被改写了。
          const current = useBoard.getState().sessionId;
          if (d.sessionId && d.sessionId !== current) return;
          for (const e of (d.events ?? []) as unknown[]) {
            if (isAppEvent(e)) apply(e as AppEvent);
          }
        } catch {
          // 补拉失败不拦着人：下一轮开始前还有机会连上
        }
      };

      /* ---------- 轮次重取：两端看到的记录必须是同一份 ---------- */
      // WS 只补"当前这一轮"的事件，服务停过/重启过，别的窗口里新发的几轮
      // 在这边就永远缺着 —— 客户端窗口和浏览器标签各看一版，就是"记录不一致"。
      // 每次连上都把当前会话的轮次重取一遍（一次 GET，很便宜），再把还没落库
      // 的那一轮（正在跑的）留在末尾。
      const syncTurns = async () => {
        const st0 = useBoard.getState();
        const id = st0.sessionId;
        if (!id) return;
        const list = await fetchTurns(id);
        const st = useBoard.getState();
        // 等回来的时候人可能已经切了会话，别把别的会话的轮次灌进来
        if (st.sessionId !== id) return;
        if (list.length === 0 && st.turns.length > 0) return;
        const known = new Set(list.map((t) => t.runId));
        const keep = st.turns.filter((t) => !known.has(t.runId) && (!t.runId || t.runId === st.runId));
        st.setTurns([...list, ...keep]);
      };

      const connect = () => {
        if (!alive) return;
        setConn('connecting');
        const socket = new WebSocket(`${proto}//${location.host}/ws`);
        ws = socket;
        socket.onopen = () => {
          setConn('open');
          setSocket(socket);
          heartbeat = window.setInterval(() => {
            if (socket.readyState === WebSocket.OPEN) {
              socket.send(JSON.stringify({ type: 'ping' }));
            }
          }, 25000);
          void (async () => {
            await backfill();
            await syncTurns();
          })();
        };
        const drop = () => {
          setConn('closed');
          setSocket(null);
          if (heartbeat !== undefined) {
            window.clearInterval(heartbeat);
            heartbeat = undefined;
          }
          // 断线只清状态不重连时，后端早跑完了界面也会永远停在「理解中」
          if (alive) reconnectTimer = window.setTimeout(connect, 1500);
        };
        socket.onclose = drop;
        socket.onerror = drop;
        socket.onmessage = (m) => {
        let data: unknown;
        try {
          data = JSON.parse(m.data);
        } catch {
          return;
        }
        const frame = data as { type?: string };
        // hello / pong / lagged / ack 是控制帧，不是业务事件
        if (frame.type === 'hello') {
          const h = data as { engine?: string; model?: string | null; running?: boolean };
          setEngine(h.engine ?? null);
          if (typeof h.running === 'boolean') useBoard.getState().setRunning(h.running);
          return;
        }
        if (frame.type === 'approval.ack') {
          const a = data as { ok?: boolean };
          if (!a.ok) {
            // 静默失败最糟：人以为自己批了，实际单子早过期，界面会一直卡着
            showError('这张审批单已失效（超时或已被处理），请等下一张');
          }
          return;
        }
        if (frame.type === 'clarify.ack') {
          const a = data as { ok?: boolean };
          if (!a.ok) {
            // 这句话没人收 —— 必须说出来。否则人以为答完了，
            // 实际主助理已经按假设开工，两边对同一份活的理解就此分岔
            showError('这次追问已经结束了（可能等超时了），你打的这段没被采用');
          }
          return;
        }
        if (frame.type === 'lagged') {
          showError('前端处理落后，部分过程事件被丢弃（状态仍准确）');
          return;
        }
        if (!isAppEvent(data)) return;
        // 事件迟到诊断（B1）：服务端 ts 与本机收帧时刻的差值。
        // 无头 Edge 偶发"整批事件迟到十几秒"，没有这个数就只能靠复跑猜；
        // 记在 window 上供 ui-verify 断言，超过 2s 也 warn 一次 ——
        // 正常本地回环是几毫秒，十几秒必然不是"网络慢"。
        {
          const lag = Date.now() - (data as { ts: number }).ts;
          const w = window as unknown as {
            __tbWsLag?: {
              max: number;
              late: number;
              n: number;
              last: number;
              worst?: { type: string; seq: number; lag: number };
            };
          };
          const s = w.__tbWsLag ?? (w.__tbWsLag = { max: 0, late: 0, n: 0, last: 0 });
          s.n += 1;
          s.last = lag;
          if (lag > s.max) {
            s.max = lag;
            // 只记"最慢的那一帧"就够定位：事件类型能区分是渲染阻塞还是网络
            s.worst = { type: data.type, seq: data.seq, lag };
          }
          if (lag > 2000) {
            s.late += 1;
            console.warn(`[WS] 事件迟到 ${lag}ms（seq=${data.seq}）`);
          }
        }
        // 看历史时不跟随广播：事件流是全局的，跟下去会把这一页顶掉
        if (!useBoard.getState().live) return;
        if (frame.type === 'run.cancelled') {
          const c = (data as { payload?: { tasksAborted?: number } }).payload;
          showInfo(
            `本轮已停止，${c?.tasksAborted ?? 0} 项没继续。已经写下的文件不会自动撤销，需要的话点「撤销本轮写盘」。`,
          );
        }
        apply(data as AppEvent);
        };
      };
      connect();
    })();

    return () => {
      alive = false;
      if (reconnectTimer !== undefined) window.clearTimeout(reconnectTimer);
      if (heartbeat !== undefined) window.clearInterval(heartbeat);
      ws?.close();
    };
  }, [fetchTurns, refreshSessions, showError, showInfo]);

  // 兜底轮询：WS 万一断在中途，不能让界面永远停在「理解中」。
  // 每 4s 对一次后端 running；后端已收尾就把当前会话的轮次重取一遍。
  useEffect(() => {
    const t = window.setInterval(() => {
      void (async () => {
        try {
          const r = await fetch('/api/health', { cache: 'no-store' });
          if (!r.ok) return;
          const h = await r.json();
          if (typeof h.running === 'boolean') useBoard.getState().setRunning(h.running);
          const st = useBoard.getState();
          const sid = st.sessionId;
          if (!sid || h.running) return;
          const list = await fetchTurns(sid);
          const after = useBoard.getState();
          if (after.sessionId !== sid) return;
          const known = new Set(list.map((x) => x.runId));
          const keep = after.turns.filter(
            (x) => !known.has(x.runId) && (!x.runId || x.runId === after.runId),
          );
          after.setTurns([...list, ...keep]);
        } catch {
          // 本地回环偶发抖动，下一拍再补
        }
      })();
    }, 4000);
    return () => window.clearInterval(t);
  }, [fetchTurns]);

  /* ---------- 撤销本轮写盘 ---------- */
  // 为什么这必须是个按钮而不是"自动回滚"：撤不撤是人的判断。
  // 自动撤会把"其实写得挺好"的那一轮也一起抹掉，而那是最难解释的一种损失。
  const [rolling, setRolling] = useState(false);
  const [rollbackMsg, setRollbackMsg] = useState<string | null>(null);
  const doRollback = useCallback(async () => {
    if (!runId || rolling) return;
    setRolling(true);
    setRollbackMsg(null);
    try {
      const r = await fetch('/api/rollback', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ runId }),
      });
      const data = await r.json().catch(() => ({}));
      if (!r.ok) {
        setRollbackMsg(`撤销失败：${data.error ?? `HTTP ${r.status}`}`);
      } else {
        const n = (data.restored?.length ?? 0) + (data.dropped?.length ?? 0);
        const skip = data.skipped?.length ?? 0;
        setRollbackMsg(
          n === 0
            ? '没有可撤销的写盘（快照已用过，或这一轮没写文件）'
            : `已撤销 ${n} 个文件${skip > 0 ? `，${skip} 个撤不回` : ''}`,
        );
      }
    } catch (e) {
      setRollbackMsg(`撤销失败：${String(e)}`);
    } finally {
      setRolling(false);
    }
  }, [runId, rolling]);

  /* ---------- 会话切换 ---------- */

  const switchSession = useCallback(
    async (id: string, force = false) => {
      // force 用于「点主会话」这种重复点同一个会话的场景：不重新拉一遍，
      // 人看到的就是点了没反应。
      if (!id || (id === sessionId && !force)) return;
      const seq = ++sessionSwitchSeq.current;
      setNotice(null);
      setRollbackMsg(null);
      setDocView(null);
      setPreviewOpen(false);
      const board = useBoard.getState();
      // 详情一次拿齐：轮次给时间线，runs 给"最后跑的是哪一轮"
      let list: TurnView[] = [];
      let lastRun: string | undefined;
      try {
        const r = await fetch(`/api/sessions/${encodeURIComponent(id)}`);
        if (r.ok) {
          const d = await r.json();
          list = (d.turns ?? []) as TurnView[];
          const runs = (d.runs ?? []) as string[];
          lastRun = runs[runs.length - 1];
        }
      } catch {
        // 拉不到就当空会话，不拦着人往下走
      }
      // 连点两个会话时，后发的请求可能先回来。只有最后一次点击说了算。
      if (seq !== sessionSwitchSeq.current) return;
      board.openSession(id, list);
      board.setLive(id === newestSessionRef.current);
      // 只回放该会话的最后一次 run。
      // 回放全部会把多个 run 的事件按 seq 混在一起 —— seq 是 per-run 的，
      // 混起来等于把三条时间线叠成一团，看板上会出现"已完成又回到待派"。
      if (lastRun && seq === sessionSwitchSeq.current) await replayInto(lastRun);
    },
    [sessionId, replayInto],
  );

  /** 从某一轮之后另开一条会话线。父会话不动，分支只记指针。 */
  const branchFrom = useCallback(
    async (runId: string): Promise<string | undefined> => {
      const from = useBoard.getState().sessionId;
      if (!from) return undefined;
      // 分支会切换当前会话，之后发的消息就不在主会话里了。这一步必须让人自己点头，
      // 不然点错了会以为"记录丢了"。
      const ok = await askConfirm({
        title: '从这一轮另开一条会话线？',
        body: '新开的线只记下分叉点，主会话本身不动。之后发的消息会进新线，点「主会话」随时能回到主线。',
        confirmLabel: '开一条',
      });
      if (!ok) return undefined;
      try {
        const r = await fetch(`/api/sessions/${encodeURIComponent(from)}/branch`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ runId }),
        });
        const d = (await r.json()) as {
          ok?: boolean;
          sessionId?: string;
          error?: string;
        };
        if (!r.ok || !d.ok || !d.sessionId) throw new Error(d.error ?? `HTTP ${r.status}`);
        await refreshSessions();
        await switchSession(d.sessionId);
        showInfo('已进入分支会话；点左侧「主会话」回到主线。');
        return d.sessionId;
      } catch (e) {
        showError(`建分支失败：${String((e as Error)?.message ?? e)}`);
        return undefined;
      }
    },
    [askConfirm, refreshSessions, switchSession, showError, showInfo],
  );

  /** 删除一轮：先落服务端软删除，再从当前时间线拿掉。刷新/重启不再回来。 */
  const deleteTurn = useCallback(
    async (runId?: string) => {
      if (!runId) return;
      try {
        const r = await fetch(`/api/runs/${encodeURIComponent(runId)}/hide`, {
          method: 'POST',
        });
        const d = (await r.json().catch(() => ({}))) as { ok?: boolean; error?: string };
        if (!r.ok || !d.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
        useBoard.getState().setTurns(useBoard.getState().turns.filter((t) => t.runId !== runId));
        showInfo('已删除这轮对话，刷新也不会再出现。');
      } catch (e) {
        showError(`删除失败：${String((e as Error)?.message ?? e)}`);
      }
    },
    [showError, showInfo],
  );

  const openHomeSession = useCallback(async () => {
    const board = useBoard.getState();
    setProjectDir('main');
    const home = pickHomeSession(board.sessions);
    if (!home) {
      // 后端开机就保证有一条「主会话」；列表还没回来或它刚被删掉时现建一条，
      // 不然点「主会话」只会打开空白看板，人看到的就是“点了没反应”。
      try {
        const r = await fetch('/api/sessions', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ project: 'main', title: '主会话' }),
        });
        const d = (await r.json()) as { sessionId?: string };
        if (d.sessionId) {
          await refreshSessions();
          newestSessionRef.current = d.sessionId;
          await switchSession(d.sessionId, true);
          return;
        }
      } catch {
        // 建不出来就先开空白，至少不把人卡住
      }
      board.openSession(undefined, []);
      board.setLive(true);
      return;
    }
    if (home.id === board.sessionId) {
      // 已经在主会话里：悄悄重拉一遍就好。这里弹一句"已在主会话"等于
      // 告诉用户"你点的东西什么也没发生"，纯噪音。
      const list = await fetchTurns(home.id);
      useBoard.getState().openSession(home.id, list);
      newestSessionRef.current = home.id;
      useBoard.getState().setLive(true);
      return;
    }
    // 主会话就是「最新」：不然点完之后还会挂一条“正在看历史会话”的横幅，
    // 「回到最新」也会跳回刚被删掉的工作区会话。
    newestSessionRef.current = home.id;
    await switchSession(home.id, true);
  }, [switchSession, fetchTurns, refreshSessions, showInfo]);

  const newSession = useCallback(() => {
    setNotice(null);
    setRollbackMsg(null);
    setDocView(null);
    setPreviewOpen(false);
    const board = useBoard.getState();
    // 不在服务端建空会话：没内容的会话会堆满列表，
    // 而列表一旦被垃圾占满，人就再也不看它了。第一句话提上去时由 /api/run 建。
    board.openSession(undefined, []);
    board.setLive(true);
  }, []);

  const backToLatest = useCallback(async () => {
    const id = newestSessionRef.current;
    const rows = useBoard.getState().sessions;
    const row = id ? rows.find((s) => s.id === id) : undefined;
    // 「最新」必须是一条现在还进得来的会话：工作区会话，或主会话。
    // 工作区被删后它的会话会脱离到主工作区（不在列表里），
    // 这时再跳过去只会看到一段“出自已删工作区”的历史。
    const usable = Boolean(
      row && (!isWorkspaceSession(row) ? row.title.trim() === '主会话' : true),
    );
    if (!id || !usable) {
      await openHomeSession();
      return;
    }
    await switchSession(id, true);
  }, [openHomeSession, switchSession]);

  const renameSession = useCallback(
    async (id: string, title: string) => {
      const clean = title.trim();
      if (!clean) return;
      try {
        const r = await fetch(`/api/sessions/${encodeURIComponent(id)}`, {
          method: 'PATCH',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ title: clean }),
        });
        if (!r.ok) throw new Error(`HTTP ${r.status}`);
        useBoard.getState().setSessions(
          useBoard.getState().sessions.map((s) => (s.id === id ? { ...s, title: clean } : s)),
        );
        setRenamingSession(null);
      } catch (e) {
        showError(`改标题失败：${String(e)}`);
      }
    },
    [],
  );

  const deleteSession = useCallback(
    async (id: string) => {
      const row = useBoard.getState().sessions.find((s) => s.id === id);
      const name = row?.title || '未命名会话';
      if (
        !(await askConfirm({
          title: `删除会话「${name}」？`,
          body: '轮次和历史经验会保留，只是不再显示在左侧列表。',
          confirmLabel: '删除',
          danger: true,
        }))
      ) {
        return;
      }
      try {
        const r = await fetch(`/api/sessions/${encodeURIComponent(id)}`, { method: 'DELETE' });
        if (!r.ok) throw new Error(`HTTP ${r.status}`);
        useBoard.getState().setSessions(
          useBoard.getState().sessions.filter((s) => s.id !== id),
        );
        const left = useBoard.getState().sessions.filter(isWorkspaceSession);
        // 删的是当前会话，或工作区会话被我删光了 —— 都回到主会话，
        // 不留一张没有归属的看板。
        if (useBoard.getState().sessionId === id || left.length === 0) {
          await openHomeSession();
        }
      } catch (e) {
        showError(`删除失败：${String(e)}`);
      }
    },
    [openHomeSession, askConfirm],
  );

  /* ---------- 叫停本轮 ---------- */
  // 刚点完发送、POST 还在路上时点停止，服务端可能还没登记这一轮（409）。
  // 不能就这么弹「当前没有在跑的任务」—— 隔几百毫秒再试，最多三次。
  const stopRun = useCallback(async () => {
    for (let i = 0; i < 3; i++) {
      try {
        const r = await fetch('/api/cancel', { method: 'POST' });
        if (r.status === 409) {
          if (i < 2) {
            await new Promise((res) => setTimeout(res, 700));
            continue;
          }
          useBoard.getState().setRunning(false);
          showInfo('当前没有在跑的任务');
        } else if (!r.ok) {
          showError(`停止失败：HTTP ${r.status}`);
        } else {
          useBoard.getState().setRunning(true);
          showInfo('已叫停：这一轮立刻中断，不会等它把话说完。');
        }
        return;
      } catch (e) {
        showError(`停止失败：${String(e)}`);
        return;
      }
    }
  }, [showError, showInfo]);

  /* ---------- 提交 ---------- */
  const sendText = useCallback(
    async (
      raw: string,
      force = false,
      attsOverride?: Att[],
      quoteOverride?: string | null,
      projectOverride?: string,
    ) => {
      const text = raw.trim();
      if (!text || submitting) return false;
      const atts = attsOverride ?? attached;
      // 引用跟着这句话走：排队项带自己的引用，直接从输入框发的用当前那张卡片
      const quoted = quoteOverride !== undefined ? quoteOverride : quote;
      // 任务在跑时继续输入 → 排队，不锁输入框。force=直接发送：先叫停当前，
      // 越过 running 判断立刻送出（排队列表里「直接发送」用的就是它）。
      if (running && !force) {
        setQueued((q) => [
          ...q,
          {
            id: nextQueuedId(),
            text,
            atts: atts.length ? atts : undefined,
            quote: quoted || undefined,
            project: projectOverride,
          },
        ]);
        setInput('');
        // 附件跟着这条排队走，输入框清干净，免得下一句把它带走
        setAttached([]);
        if (quoteOverride === undefined) setQuote(null);
        showInfo('任务还在跑，这句已排队；本轮结束后自动发出。');
        return false;
      }
      setSubmitting(true);
      setNotice(null);
      // 先把输入框清干净、把「在跑」立起来：点完发送的那一下，按钮就该是停止，
      // 而不是先挂一个「发送中」等 HTTP 回来。发失败再把这句话还给输入框。
      if (!attsOverride) {
        setInput('');
        setAttached([]);
      }
      useBoard.getState().setRunning(true);
      // 主工作区的草稿直接并进常驻「主会话」：否则每句话都会新建一条
      // 落在 main、却因为不进会话区而永远看不见的会话。
      const sendProject = projectOverride ?? projectDir;
      const draftProject = sendProject || 'main';
      if (!useBoard.getState().sessionId && draftProject === 'main') {
        await openHomeSession();
      }
      const sid = useBoard.getState().sessionId;
      // 自己说的话立刻上时间线：等下一轮拉回来才显示，会让人以为没发出去
      const pending: TurnView = {
        runId: '',
        input: text,
        summary: '',
        answer: '',
        startedAt: Date.now(),
      };
      useBoard.getState().setTurns([...useBoard.getState().turns, pending]);
      // 自己发的话一定跳到最新（此前如果在上面翻历史，也要跟着下来）
      setSendTick((n) => n + 1);
      if (quoteOverride === undefined) setQuote(null);
      useBoard.getState().setLive(true);
      liveSinceRef.current = Date.now();

      // 附件、项目和引用只在**送给模型的那一句**里出现；气泡里仍显示用户原话。
      const notes: string[] = [];
      if (quoted) {
        // 引用写成明确的一段话，让模型知道这是"被指着说的原话"，不是新要求
        notes.push(`用户引用了会话里的一段原话（作答时以此为对象）：\n「${quoted}」`);
      }
      if (sendProject) notes.push(`项目目录：${sendProject}/`);
      if (atts.length) {
        notes.push(
          `附件（已保存到工作区，可直接读取）：\n${atts.map((a) => `- ${a.path}`).join('\n')}`,
        );
      }
      const wire = notes.length ? `${notes.join('\n\n')}\n\n${text}` : text;
      // 发送失败时把刚才清空的内容还回去；用户已经开始打下一句就不覆盖。
      const restoreDraft = () => {
        useBoard.getState().setRunning(false);
        if (attsOverride) return; // 排队项失败：回队列，不回输入框
        setInput((cur) => (cur.trim() ? cur : text));
        setAttached((cur) => (cur.length ? cur : atts));
        if (quoteOverride === undefined && quoted) setQuote((cur) => cur ?? quoted);
      };
      try {
        const r = sid
          ? await fetch(`/api/sessions/${encodeURIComponent(sid)}/messages`, {
              method: 'POST',
              headers: { 'content-type': 'application/json' },
              body: JSON.stringify({ input: wire }),
            })
          : await fetch('/api/run', {
              method: 'POST',
              headers: { 'content-type': 'application/json' },
              // project 显式带上：会话归属不能靠从 wire 里猜「项目目录：」那行，
              // title 也只取用户原话（别让「项目目录：x/」混进会话标题）。
              body: JSON.stringify({ input: wire, project: sendProject || undefined, title: text }),
            });
        if (r.status === 409) {
          showError('已有任务在跑，等它结束再发');
          // 这句话没送出去，时间线上那条乐观记录得撤掉，否则它永远不会变成真的
          useBoard.getState().setTurns(useBoard.getState().turns.filter((t) => t !== pending));
          // 话没发出去，把刚才清掉的输入还回去（用户可能已经开始打下一句，别覆盖）
          restoreDraft();
          return false;
        } else if (!r.ok) {
          showError(`提交失败：HTTP ${r.status}`);
          useBoard.getState().setTurns(useBoard.getState().turns.filter((t) => t !== pending));
          restoreDraft();
          return false;
        } else if (!sid) {
          // 新会话：服务端刚建好，认下来。**不能**用 openSession，
          // 它会把看板清空 —— 而这一轮的事件可能已经先到了，清掉就丢
          const d = await r.json().catch(() => ({}));
          const created: string | undefined = d.sessionId;
          if (created) {
            newestSessionRef.current = created;
            useBoard.setState({ sessionId: created });
          }
        } else {
          newestSessionRef.current = sid;
        }
        useBoard.getState().setRunning(true);
        return true;
      } catch (e) {
        showError(`提交失败：${String(e)}`);
        useBoard.getState().setTurns(useBoard.getState().turns.filter((t) => t !== pending));
        restoreDraft();
        return false;
      } finally {
        setSubmitting(false);
      }
    },
    [submitting, running, showError, attached, projectDir, openHomeSession, quote],
  );

  const submit = useCallback(() => {
    void sendText(input);
  }, [input, sendText]);

  /**
   * 原位重试：把这一轮从时间线（和库里）摘掉，再用同一句话重发。
   *
   * 以前这里直接调 sendText，结果是同一条提问在会话里出现两次 ——
   * 重试变成了"重复一次"，记录也脏了。失败那一轮本来就不该留在历史里。
   */
  const retryTurn = useCallback(
    async (t: TurnView) => {
      const text = (t.input ?? '').trim();
      if (!text) return;
      if (t.runId) {
        try {
          const r = await fetch(`/api/runs/${encodeURIComponent(t.runId)}/hide`, {
            method: 'POST',
          });
          const d = (await r.json().catch(() => ({}))) as { ok?: boolean };
          if (!r.ok || !d.ok) throw new Error(`HTTP ${r.status}`);
        } catch (e) {
          showError(`重试前没清掉这一轮失败：${String((e as Error)?.message ?? e)}`);
          return;
        }
        useBoard.getState().setTurns(useBoard.getState().turns.filter((x) => x.runId !== t.runId));
      }
      await sendText(text);
    },
    [sendText, showError],
  );

  // 队首：上一轮一收尾就自动发出。不依赖「停止本轮」按钮，
  // 模型冷加载很久也不会让人的后续消息丢掉。
  useEffect(() => {
    if (queued.length === 0 || running || submitting) return;
    const first = queued[0];
    setQueued((q) => q.slice(1));
    // 排队项自己的引用（没有就传 null，别把输入框里新贴的那张带过去）
    void sendText(first.text, false, first.atts, first.quote ?? null);
  }, [queued, running, submitting, sendText]);

  /** 排队项编辑：内容（连同附件）送回输入框，从队列移除，光标聚焦。 */
  const editQueued = useCallback((id: string) => {
    setQueued((q) => {
      const hit = q.find((x) => x.id === id);
      if (hit) {
        setInput(hit.text);
        if (hit.atts?.length) setAttached((cur) => [...cur, ...hit.atts!]);
        if (hit.quote) setQuote(hit.quote);
      }
      return q.filter((x) => x.id !== id);
    });
  }, []);

  /** 排队项直接发送：叫停当前这一轮，然后把这句立刻送出去。 */
  const sendQueuedNow = useCallback(
    async (id: string) => {
      const hit = queued.find((x) => x.id === id);
      if (!hit || submitting) return;
      setQueued((q) => q.filter((x) => x.id !== id));
      if (running) {
        await stopRun();
        // stop 是「停止派新活」，正在跑的会先收尾；running 由事件置 false。
        // 这里直接 force 送出，服务端若仍在收尾会返回 409，送不出去时放回队首。
        useBoard.setState({ running: false });
      }
      const ok = await sendText(hit.text, true, hit.atts, hit.quote ?? null, hit.project);
      if (!ok) setQueued((q) => [{ ...hit }, ...q]);
    },
    [queued, submitting, running, stopRun, sendText],
  );

  /* ---------- 交付物读取 ---------- */
  const ensureContent = useCallback(
    async (rid: string, m: DocMode): Promise<string | null> => {
      const hit = docCache[rid]?.[m];
      if (hit !== undefined) return hit;
      setDocLoading(true);
      try {
        const url =
          m === 'doc'
            ? `/api/deliverables/${encodeURIComponent(rid)}`
            : `/api/deliverables/${encodeURIComponent(rid)}/speech`;
        const r = await fetch(url);
        const d = await r.json().catch(() => ({}));
        if (!r.ok) {
          showError(`读${m === 'doc' ? '交付物' : '讲稿'}失败：${d.error ?? `HTTP ${r.status}`}`);
          return null;
        }
        const content = m === 'doc' ? String(d.content ?? '') : String(d.speech ?? '');
        setDocCache((c) => ({ ...c, [rid]: { ...c[rid], [m]: content } }));
        return content;
      } catch (e) {
        showError(`读${m === 'doc' ? '交付物' : '讲稿'}失败：${String(e)}`);
        return null;
      } finally {
        setDocLoading(false);
      }
    },
    [docCache, showError],
  );

  const toggleView = useCallback(
    async (rid: string, m: DocMode) => {
      if (docView?.runId === rid && docView.mode === m) {
        setDocView(null);
        setPreviewOpen(false);
        return;
      }
      setDocView({ runId: rid, mode: m });
      setPreviewOpen(true);
      await ensureContent(rid, m);
    },
    [docView, ensureContent],
  );

  const copyDoc = useCallback(
    async (rid: string) => {
      const text = await ensureContent(rid, 'doc');
      if (text == null) return;
      try {
        await navigator.clipboard.writeText(text);
        showInfo('交付文档已复制');
      } catch {
        showError('复制失败（窗口没给剪贴板权限），可以展开后手动选中');
      }
    },
    [ensureContent, showError, showInfo],
  );

  const downloadDoc = useCallback(
    async (rid: string) => {
      const text = await ensureContent(rid, 'doc');
      if (text == null) return;
      const url = URL.createObjectURL(new Blob([text], { type: 'text/markdown;charset=utf-8' }));
      const a = document.createElement('a');
      a.href = url;
      a.download = `${rid}.md`;
      a.click();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
    },
    [ensureContent],
  );

  const speakDoc = useCallback(
    async (rid: string) => {
      const synth = window.speechSynthesis;
      if (!synth) {
        showError('这个环境不支持语音合成（speechSynthesis），可以看讲稿文字');
        return;
      }
      if (speaking) {
        synth.cancel();
        setSpeaking(false);
        return;
      }
      const text = await ensureContent(rid, 'speech');
      if (!text) return;
      // 分段朗读：speechSynthesis 对长文本会中途卡死，按行切小段排队最稳
      const parts = text.split('\n').filter((x) => x.trim());
      synth.cancel();
      parts.forEach((p, i) => {
        const u = new SpeechSynthesisUtterance(p);
        u.lang = 'zh-CN';
        u.rate = 1.05;
        if (i === parts.length - 1) u.onend = () => setSpeaking(false);
        synth.speak(u);
      });
      setSpeaking(true);
    },
    [speaking, ensureContent, showError],
  );

  /* ---------- 召回对账 ---------- */
  const [recallsOpen, setRecallsOpen] = useState(false);
  const [recallsLoading, setRecallsLoading] = useState(false);
  const [recalls, setRecalls] = useState<RecallView[] | null>(null);
  const toggleRecalls = useCallback(async () => {
    if (recallsOpen) {
      setRecallsOpen(false);
      return;
    }
    setRecallsOpen(true);
    if (recalls) return; // 拉过一次就缓存；对账是事后审计，不需要实时
    setRecallsLoading(true);
    try {
      const r = await fetch('/api/lessons/recalls');
      const d = await r.json().catch(() => ({}));
      if (!r.ok) {
        showError(`读召回日志失败：${d.error ?? `HTTP ${r.status}`}`);
        return;
      }
      setRecalls((d.recalls ?? []) as RecallView[]);
    } catch (e) {
      showError(`读召回日志失败：${String(e)}`);
    } finally {
      setRecallsLoading(false);
    }
  }, [recallsOpen, recalls, showError]);

  // 按轮分组（日志新 → 旧，组序保持首次出现顺序 = 新轮在前）
  const recallGroups = useMemo(() => {
    if (!recalls) return [];
    const groups: { runId: string; items: RecallView[] }[] = [];
    for (const r of recalls) {
      const g = groups.find((x) => x.runId === r.runId);
      if (g) g.items.push(r);
      else groups.push({ runId: r.runId, items: [r] });
    }
    return groups;
  }, [recalls]);

  /* ---------- 错误模式 ---------- */
  const [patternsOpen, setPatternsOpen] = useState(false);
  const [patternsLoading, setPatternsLoading] = useState(false);
  const [patterns, setPatterns] = useState<PatternView[] | null>(null);
  const togglePatterns = useCallback(async () => {
    if (patternsOpen) {
      setPatternsOpen(false);
      return;
    }
    setPatternsOpen(true);
    if (patterns) return; // 拉过一次就缓存；模式是沉淀物，不是实时流
    setPatternsLoading(true);
    try {
      const r = await fetch('/api/patterns');
      const d = await r.json().catch(() => ({}));
      if (!r.ok) {
        showError(`读错误模式失败：${d.error ?? `HTTP ${r.status}`}`);
        return;
      }
      setPatterns((d.patterns ?? []) as PatternView[]);
    } catch (e) {
      showError(`读错误模式失败：${String(e)}`);
    } finally {
      setPatternsLoading(false);
    }
  }, [patternsOpen, patterns, showError]);

  // 按创建顺序排，不按更新时间 —— 任务卡片跟着它跳来跳去会让人抓不住节奏
  const taskList = useMemo(
    () => Object.values(tasks).sort((a, b) => a.createdAt - b.createdAt),
    [tasks],
  );
  const pendingApprovals = useMemo(
    () => Object.values(approvals).filter((a) => !a.decision),
    [approvals],
  );
  const settled = allSettled(tasks);
  // 左栏只关心主助理对人说的话。planner 的收尾汇报属于右栏工作现场，
  // 混进对话气泡会让"这轮到底回了我什么"变得看不出来。
  const lastMessage = [...messages]
    .reverse()
    .find(
      (m) =>
        m.agentId === 'main' &&
        // 交付信封（{"summary":...} / ```json）不是给人看的话，等落定后由服务端清洗
        !/^\s*(```|\{)/.test(m.text),
    );

  /* ---------- 一轮收工后把轮次刷新成服务端真相 ---------- */
  // 乐观插入的那条没有 runId，也没有 summary；跑完不换成真的，
  // 下一轮 planner 用到的历史就与界面显示的对不上
  const settledRef = useRef(false);
  useEffect(() => {
    if (!settled) {
      settledRef.current = false;
      return;
    }
    if (settledRef.current) return;
    settledRef.current = true;
    void refreshSessions();
    const sid = useBoard.getState().sessionId;
    if (sid) {
      void fetchTurns(sid).then((list) => {
        const board = useBoard.getState();
        // 拉取期间用户可能已经切到别的会话，慢响应不能覆盖新看板。
        if (board.sessionId === sid) board.setTurns(list);
      });
    }
  }, [settled, fetchTurns, refreshSessions]);

  const decide = useCallback(
    (id: string, d: 'approved' | 'denied', remember = false) => {
      setNotice(null);
      if (!sendApproval(id, d, remember)) {
        // 送不出去必须说清楚。静默失败会让人以为"我批了，它怎么还卡着"
        showError('还没连上服务端，这次点击没送出去 —— 等重连后再点');
      }
    },
    [showError],
  );

  /* ---------- 追问 ---------- */
  const [answer, setAnswer] = useState('');
  const answerRef = useRef<HTMLTextAreaElement>(null);
  const latestClarify = clarifies.length > 0 ? clarifies[clarifies.length - 1] : undefined;
  const waitingClarify = latestClarify && !latestClarify.answered ? latestClarify : undefined;

  // 新问题一来就把光标放进去：这类卡片本来就是"停下来等你"，还得让人先找输入框很蠢
  useEffect(() => {
    if (waitingClarify) answerRef.current?.focus();
  }, [waitingClarify?.id]);

  useEffect(() => {
    void refreshInbox();
  }, [pendingApprovals.length, waitingClarify?.id, refreshInbox]);

  const replyClarify = useCallback(
    (id: string, text: string) => {
      setNotice(null);
      if (!sendClarify(id, text)) {
        showError('还没连上服务端，这句话没送出去 —— 等重连后再答');
        return;
      }
      setAnswer('');
    },
    [showError],
  );

  // 当前会话是不是"已归档"。归档只清列表归属感，历史一条没删 ——
  // 还原就是把那个戳清掉，接着往下说。
  const currentArchived = useMemo(
    () => Boolean(sessionId && sessions.find((s) => s.id === sessionId)?.archived),
    [sessions, sessionId],
  );
  const [restoring, setRestoring] = useState(false);

  /**
   * 左侧「会话区」只列**其它工作区**的会话；主工作区（main）的会话一律不进列表，
   * 它只通过「主会话」这个常驻入口进出。列表空着也不代表坏了 —— 默认就是主会话。
   */
  const workspaceGroups = useMemo(() => {
    const by = new Map<string, SessionView[]>();
    for (const s of sessions) {
      if (!isWorkspaceSession(s)) continue;
      const name = s.project?.trim();
      if (!name) continue;
      const list = by.get(name) ?? [];
      list.push(s);
      by.set(name, list);
    }
    const names = projectDirs.filter((d) => d !== 'main');
    return names.map((name) => ({ name, sessions: by.get(name) ?? [] }));
  }, [sessions, projectDirs]);

  const activeWorkspace = useMemo(() => {
    const cur = sessions.find((s) => s.id === sessionId);
    return cur?.project?.trim() || projectDir || 'main';
  }, [sessions, sessionId, projectDir]);
  /** 右栏：子 Agent 群聊 + 四个"当前项目"页。 */
  const [ctxTab, setCtxTab] = useState<'task' | 'memory' | 'dodo' | 'deliv' | 'res' | 'terminal'>('task');
  /** 记忆页内部分页：长期 / 短期 / 每日 / 经验。一页堆到底没法看。 */
  const [memTab, setMemTab] = useState<'long' | 'short' | 'daily' | 'lesson'>('long');
  // 天气那种「过一夜就错」的事实，服务端标了 volatile，从长期里摘出去
  const longFacts = facts.filter((f) => !f.volatile);
  const shortFacts = facts.filter((f) => f.volatile);
  // 每日记忆按会话存，所以切会话 / 第一次点开「记忆」时再拉，不常驻轮询
  useEffect(() => {
    if (ctxTab !== 'memory' || !sessionId) {
      setDaily(null);
      return;
    }
    let alive = true;
    void (async () => {
      try {
        const r = await fetch(`/api/digest?session=${encodeURIComponent(sessionId)}`);
        const d = await r.json().catch(() => null);
        if (alive && d?.ok) {
          setDaily({ text: String(d.text ?? ''), updatedAt: d.updated_at ?? undefined });
        }
      } catch {
        /* 读不到就当没有日记，不打扰用户 */
      }
    })();
    void (async () => {
      try {
        const r = await fetch('/api/lessons');
        const d = (await r.json().catch(() => null)) as
          | { lessons?: { id: string; body: string; hits?: number; created_at?: number }[] }
          | null;
        if (alive && d?.lessons) {
          setMemLessons(
            d.lessons
              .slice()
              .sort((a, b) => (b.created_at ?? 0) - (a.created_at ?? 0))
              .map((l) => ({ id: l.id, body: l.body, hits: l.hits, createdAt: l.created_at })),
          );
        }
      } catch {
        /* 经验读不到就留空 */
      }
    })();
    return () => {
      alive = false;
    };
  }, [ctxTab, sessionId]);
  const [previewOpen, setPreviewOpen] = useState(false);
  const restoreSession = useCallback(async () => {
    if (!sessionId) return;
    setRestoring(true);
    try {
      const r = await fetch(`/api/sessions/${encodeURIComponent(sessionId)}/restore`, {
        method: 'POST',
      });
      const d = await r.json().catch(() => ({}));
      if (!r.ok || d.ok === false) {
        setNotice({ text: `还原失败：${d.error ?? r.status}`, tone: 'error' });
        return;
      }
      setNotice({ text: '已还原，这个会话可以接着说了', tone: 'info' });
      await refreshSessions();
    } catch {
      setNotice({ text: '还原请求没送达，检查服务端是否还在', tone: 'error' });
    } finally {
      setRestoring(false);
    }
  }, [sessionId, refreshSessions]);

  /* ---------- 时间线自动贴底 ---------- */
  // 这个 ref 现在由挂载回调写（见下面的 attachThread），所以得是可写引用
  const threadRef = useRef<HTMLDivElement | null>(null) as MutableRefObject<HTMLDivElement | null>;
  const stickRef = useRef(true);
  const threadMoRef = useRef<MutationObserver | null>(null);
  const threadRoRef = useRef<ResizeObserver | null>(null);
  useEffect(() => {
    const el = threadRef.current;
    if (!el) return;
    // 只有人本来就在底部时才跟着滚。往上翻着看历史时被拽回底部是很恼人的
    if (stickRef.current) el.scrollTop = el.scrollHeight;
    // running 也要进依赖：收尾时 task.completed 先把 running 置 false，
    // 回答正文随后才长出来，不跟着这一拍滚，最后一句会被输入框压住半截。
  }, [
    turns.length,
    messages.length,
    taskList.length,
    running,
    turns[turns.length - 1]?.answer?.length,
  ]);

  const onThreadScroll = () => {
    const el = threadRef.current;
    if (!el) return;
    const near = el.scrollHeight - el.scrollTop - el.clientHeight < 80;
    stickRef.current = near;
    setAtBottom((cur) => (cur === near ? cur : near));
  };

  /** 「回到最新」：手点一下就等于表态"我要跟着新内容走"，把贴底开关也打开。 */
  const jumpToLatest = useCallback(() => {
    const el = threadRef.current;
    if (!el) return;
    stickRef.current = true;
    el.scrollTop = el.scrollHeight;
    setAtBottom(true);
  }, []);

  // 流式输出时内容一直在长：轮次数量不变，上面那个 effect 根本不会重跑，
  // 于是「执行过程」一行行加、气泡越拉越长，滚动条停在原地。
  // 直接盯内容变化（子节点 + 文本节点 + 高度），人本来就在底部就贴住底部；
  // 往上翻着看历史时一律不动。
  //
  // 用回调 ref 而不是空依赖的 effect：切工作台、切会话时这个 div 会被卸载重建，
  // 空依赖的 effect 只会盯住最早那一个已经脱离文档的节点，之后再也不响应 ——
  // 表现就是"有时候滚、有时候不滚"。
  const attachThread = useCallback((el: HTMLDivElement | null) => {
    threadRef.current = el;
    threadMoRef.current?.disconnect();
    threadRoRef.current?.disconnect();
    threadMoRef.current = null;
    threadRoRef.current = null;
    if (!el) return;
    const stick = () => {
      if (stickRef.current) el.scrollTop = el.scrollHeight;
    };
    stick();
    const mo = new MutationObserver(stick);
    mo.observe(el, { childList: true, subtree: true, characterData: true });
    const ro = new ResizeObserver(stick);
    ro.observe(el);
    threadMoRef.current = mo;
    threadRoRef.current = ro;
  }, []);

  // 切会话 / 首次打开时直接落到最新一句。否则重新打开旧会话会停在顶部的
  // 历史产物上，用户以为「刚才的回答没了」。
  useEffect(() => {
    const el = threadRef.current;
    if (!el) return;
    stickRef.current = true;
    el.scrollTop = el.scrollHeight;
  }, [sessionId]);

  // 自己发出消息：无视"人在上面翻历史"的选择，强制贴底。
  // 发两拍（下一帧再来一次）是因为气泡刚插入时高度还没算完，一帧不够。
  useEffect(() => {
    if (!sendTick) return;
    const stickNow = () => {
      const el = threadRef.current;
      if (!el) return;
      stickRef.current = true;
      setAtBottom(true);
      el.scrollTop = el.scrollHeight;
    };
    stickNow();
    const id = requestAnimationFrame(stickNow);
    const t = window.setTimeout(stickNow, 160);
    return () => {
      cancelAnimationFrame(id);
      clearTimeout(t);
    };
  }, [sendTick]);

  const openSettings = useCallback((tab: SettingsTab = 'model') => {
    setSettingsTab(tab);
    setSettingsOpen(true);
  }, []);

  /* ================================================================== *
   * 输入框的 / 与 @ 面板
   * ------------------------------------------------------------------
   * 一级是分组的命令表（常用 / 快捷功能 / 技能），带 › 的进二级面板；
   * @ 直接列当前工作区文件，选中插入「@路径」—— 不上传、不塞 base64，
   * 模型真要读的时候自己 fs.read 那个路径。
   * 键盘是主路径：↑↓ 选、Enter/Tab 确认、Esc 退回上一级（一级再按就关）。
   * ================================================================== */
  const [palSkills, setPalSkills] = useState<{ id: string; title: string; body: string }[]>([]);
  const [palPlugins, setPalPlugins] = useState<{ id: string; name: string; description: string }[]>([]);

  // 一级面板里要显示技能/插件名，所以 cmd 也顺手取一次（只取一次，之后命中缓存）
  useEffect(() => {
    if (!pal) return;
    if ((pal.kind === 'skills' || pal.kind === 'cmd') && palSkills.length === 0) {
      void fetch('/api/skills', { cache: 'no-store' })
        .then((r) => r.json())
        .then((d) => {
          const rows = (d?.skills ?? []) as { id: string; title: string; body: string }[];
          setPalSkills(rows.map((s) => ({ id: s.id, title: s.title, body: s.body })));
        })
        .catch(() => {});
    }
    if ((pal.kind === 'plugins' || pal.kind === 'cmd') && palPlugins.length === 0) {
      void fetch('/api/plugins', { cache: 'no-store' })
        .then((r) => r.json())
        .then((d) => {
          const rows = (d?.plugins ?? []) as { id: string; name: string; description: string }[];
          setPalPlugins(rows.map((p) => ({ id: p.id, name: p.name, description: p.description })));
        })
        .catch(() => {});
    }
  }, [pal, palSkills.length, palPlugins.length]);

  const openPal = useCallback(
    (kind: 'cmd' | 'file' | 'skills' | 'plugins') => {
      setPal((p) => ({ kind, start: p ? p.start : input.length, q: '', sel: 0 }));
    },
    [input.length],
  );

  type PalItem = { key: string; label: string; hint: string; group?: string; insert?: string; act?: () => void };

  /** 技能正文是整份 SKILL.md：取 frontmatter 的 description，没有就取第一句真话，
   *  不要把那堆 `--- name: xxx`、`# 标题`、表格竖线直接摊到菜单里。 */
  const skillBlurb = (body: string) => {
    const lines = (body || '').split(/\r?\n/).map((l) => l.trim());
    const junk = (s: string) => !s || /^[|\-_=*·\s]+$/.test(s);
    const tidy = (s: string) =>
      s
        .replace(/^["'「“”]+|["'」“”]+$/g, '')
        .replace(/^[^\p{L}\p{N}]+/u, '')
        .replace(/[*`#]/g, '')
        .replace(/\s+/g, ' ')
        .trim();
    let raw = tidy((lines.find((l) => /^description\s*:/i.test(l)) ?? '').replace(/^description\s*:/i, ''));
    if (junk(raw)) {
      raw = tidy(
        lines.find(
          (l) =>
            !junk(l) && !l.startsWith('---') && !l.startsWith('|') && !/^[a-zA-Z_-]+\s*:/.test(l),
        ) ?? '',
      );
    }
    if (junk(raw)) return '';
    // 到第一个句号/分号就收，别把半句话吊在省略号前面
    const m = /^(.{4,62}?)[。；;]/.exec(raw);
    return m ? m[1] : raw.slice(0, 62);
  };

  const palItems = useMemo<PalItem[]>(() => {
    if (!pal) return [];
    const q = pal.q.trim().toLowerCase();
    const hit = (...s: string[]) => !q || s.some((x) => (x ?? '').toLowerCase().includes(q));
    const short = (s: string, n = 64) => (s ?? '').replace(/\s+/g, ' ').trim().slice(0, n);

    if (pal.kind === 'file') {
      return projectFiles
        .filter((f) => hit(f.name, f.path))
        .slice(0, 40)
        .map((f) => ({ key: f.path, label: f.name, hint: f.path, insert: `@${f.path} ` }));
    }

    if (pal.kind === 'skills') {
      return palSkills
        .filter((s) => hit(s.title, s.id))
        .slice(0, 60)
        .map((s) => ({
          key: s.id,
          label: s.title,
          hint: skillBlurb(s.body),
          insert: `用技能「${s.title}」：`,
        }));
    }

    if (pal.kind === 'plugins') {
      return palPlugins
        .filter((p) => hit(p.name))
        .slice(0, 60)
        .map((p) => ({
          key: p.id,
          label: p.name,
          hint: short(p.description),
          insert: `用插件「${p.name}」：`,
        }));
    }

    const out: PalItem[] = [];
    const add = (group: string, it: Omit<PalItem, 'group'>) => out.push({ ...it, group });

    // 打 / 就是为了挑技能/插件：直接把名字摊出来，选中的是一条引用写进输入框，
    // 让模型知道这轮该用哪个；不是去跳页面。
    const sk = palSkills.filter((s) => hit(s.title, s.id));
    sk.slice(0, 8).forEach((s) =>
      add('技能', {
        key: `sk:${s.id}`,
        label: s.title,
        hint: skillBlurb(s.body),
        insert: `用技能「${s.title}」：`,
      }),
    );
    if (sk.length > 8) {
      add('技能', {
        key: 'sk:more',
        label: `全部 ${sk.length} 个技能`,
        hint: '按名字搜 ›',
        act: () => openPal('skills'),
      });
    }

    const pls = palPlugins.filter((p) => hit(p.name));
    pls.slice(0, 6).forEach((p) =>
      add('插件', {
        key: `pl:${p.id}`,
        label: p.name,
        hint: short(p.description),
        insert: `用插件「${p.name}」：`,
      }),
    );
    if (palPlugins.length === 0) {
      if (!q)
        add('插件', { key: 'pl:none', label: '还没有装插件', hint: '插件页里可以加', act: () => setHub('plugins') });
    } else if (pls.length > 6) {
      add('插件', { key: 'pl:more', label: `全部 ${pls.length} 个插件`, hint: '›', act: () => openPal('plugins') });
    }

    const ops: PalItem[] = [];
    if (running) ops.push({ key: 'stop', label: '停止', hint: '叫停当前这一波', act: () => void stopRun() });
    ops.push({ key: 'settings', label: '设置', hint: '模型与端点', act: () => openSettings('model') });
    ops.push({ key: 'cron', label: '定时任务', hint: '打开定时任务页', act: () => setHub('cron') });
    ops.push({ key: 'clear', label: '清空输入', hint: '把输入框清空', act: () => setInput('') });
    ops.filter((it) => hit(it.label, it.hint)).forEach((it) => add('操作', it));

    return out;
  }, [pal, projectFiles, palSkills, palPlugins, running, openPal, openSettings, stopRun]);

  /** 把正在输入的那个 token 换掉；文字里选择的东西一律用这个落地，保证光标不乱跳。 */
  const applyToken = useCallback(
    (text: string) => {
      const ta = taRef.current;
      const caret = ta?.selectionStart ?? input.length;
      setPal((p) => {
        if (!p) return null;
        const next = input.slice(0, p.start) + text + input.slice(caret);
        setInput(next);
        requestAnimationFrame(() => {
          if (!ta) return;
          ta.focus();
          const at = p.start + text.length;
          ta.setSelectionRange(at, at);
        });
        return null;
      });
    },
    [input],
  );

  const choosePalItem = useCallback(
    (it: PalItem) => {
      if (it.insert !== undefined) {
        applyToken(it.insert);
        return;
      }
      applyToken('');
      it.act?.();
    },
    [applyToken],
  );

  /** 在光标前找最后一个未闭合的 / 或 @，决定要不要开面板。 */
  const syncPal = useCallback((value: string, caret: number) => {
    const before = value.slice(0, caret);
    const m = /(^|\s)([/@])([^\s/@]*)$/.exec(before);
    if (!m) {
      setPal(null);
      return;
    }
    setPal((p) => {
      const kind = m[2] === '/' ? 'cmd' : 'file';
      const start = caret - m[3].length - 1;
      // 同一个位置继续打字：保留高亮项，别每次输入都跳回第一行
      const sel = p && p.start === start && p.kind === kind ? p.sel : 0;
      return { kind, start, q: m[3], sel };
    });
  }, []);

  const copyText = useCallback((id: string, text: string) => {
    // 先在点击手势里同步复制：`await navigator.clipboard` 之后手势已经用完，
    // `execCommand('copy')` 再执行会被浏览器拒绝（WebView 里实测过）。
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.style.position = 'fixed';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.focus();
    ta.select();
    let ok = false;
    try {
      ok = document.execCommand('copy');
    } catch {
      ok = false;
    }
    ta.remove();
    if (!ok && navigator.clipboard) {
      void navigator.clipboard.writeText(text).catch(() => {});
    }
    setCopiedId(id);
    window.setTimeout(() => setCopiedId((cur) => (cur === id ? null : cur)), 1500);
  }, []);

  const speakText = useCallback((key: string, text: string) => {
    if (!('speechSynthesis' in window)) {
      showError('这台机器没有可用的朗读引擎');
      return;
    }
    if (readId === key) {
      window.speechSynthesis.cancel();
      setReadId(null);
      return;
    }
    window.speechSynthesis.cancel();
    const u = new SpeechSynthesisUtterance(text);
    u.lang = 'zh-CN';
    u.onend = () => setReadId((cur) => (cur === key ? null : cur));
    u.onerror = () => setReadId(null);
    setReadId(key);
    window.speechSynthesis.speak(u);
  }, [readId, showError]);

  const forwardText = useCallback((key: string, text: string) => {
    if (navigator.share) {
      void navigator.share({ text }).catch(() => copyText(`${key}-f`, text));
      return;
    }
    copyText(`${key}-f`, text);
  }, [copyText]);

  const quoteText = useCallback((text: string) => {
    const flat = text.replace(/\s+/g, ' ').trim();
    if (!flat) return;
    // 存完整片段（发出去的是全文），卡片上用 CSS 压成两行，超出的省略。
    setQuote(flat);
    setNotice({ text: '已引用这一段，直接在输入框里写你的追问', tone: 'info' });
  }, []);

  return (
    <div className={`app${sideOpen ? '' : ' no-side'}${hub === 'workbench' ? ' workbench-open' : ''}${uiIn ? ' ui-in' : ''}${introDone ? ' intro-done' : ''}`}>
      <TopBar
        theme={theme}
        onToggleTheme={toggleTheme}
        health={health}
        engine={engine}
        conn={conn}
        runId={runId}
        usage={usage}
        onOpenSettings={openSettings}
        onRefreshHealth={() => void refreshHealth()}
        assistantName={assistantName}
      />

      <main
        className={`workspace${previewOpen && docView ? ' with-preview' : ''}`}
        style={{ '--nav-w': `${navW}px`, '--side-w': `${sideW}px` } as CSSProperties}
      >
        <aside className="nav-rail">
          <button className="nav-new" onClick={() => { setHub(null); void openHomeSession(); }} title="回到主会话（默认入口）">
            <span><Ico name="home" /></span> 主会话
          </button>
          <nav className="nav-menu">
            <button
              className={hub === 'workbench' ? 'cur' : ''}
              onClick={() => setHub('workbench')}
              title={inboxTotal > 0 ? `工作台 · ${inboxTotal} 件待处理` : '工作台'}
            >
              <i>▦</i> 工作台
              {inboxTotal > 0 && (
                <span className="nav-badge">{inboxTotal > 99 ? '99+' : inboxTotal}</span>
              )}
            </button>
            <button className={hub === 'skills' ? 'cur' : ''} onClick={() => setHub('skills')}>
              <i>✧</i> 技能
            </button>
            <button className={hub === 'cron' ? 'cur' : ''} onClick={() => setHub('cron')}>
              <i>◷</i> 定时任务
            </button>
            <button className={hub === 'plugins' ? 'cur' : ''} onClick={() => setHub('plugins')}>
              <i>◫</i> 插件
            </button>
            <button className={hub === 'mcp' ? 'cur' : ''} onClick={() => setHub('mcp')}>
              <i>⌘</i> MCP
            </button>
            <button className={hub === 'sleep' ? 'cur' : ''} onClick={() => setHub('sleep')}>
              <i>☾</i> 睡眠
            </button>
          </nav>
          <div className="nav-proj-title">
            工作区 <span>{persona?.userName || '本机'}</span>
          </div>
          <div className="nav-projects">
            {workspaceGroups
              .map((g) => (
              <section className="nav-ws-group" key={g.name}>
                <div
                  role="button"
                  tabIndex={0}
                  className={`nav-ws${activeWorkspace === g.name ? ' cur' : ''}`}
                  title={`${g.name}（${g.sessions.length} 个会话）`}
                  onClick={() => {
                    if (renamingWorkspace?.name === g.name) return;
                    setHub(null);
                    // 点工作区 = 在这个工作区开一张新草稿；第一句话才落库，
                    // 归属跟着这个目录走（不会并进别的会话里）。
                    setProjectDir(g.name);
                    newSession();
                  }}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      setProjectDir(g.name);
                      newSession();
                    }
                  }}
                >
                  <Ico name="folder" />
                  {renamingWorkspace?.name === g.name ? (
                    <input
                      className="nav-proj-rename"
                      autoFocus
                      value={renamingWorkspace.value}
                      onClick={(e) => e.stopPropagation()}
                      onChange={(e) =>
                        setRenamingWorkspace({ name: g.name, value: e.target.value })
                      }
                      onBlur={() => setRenamingWorkspace(null)}
                      onKeyDown={(e) => {
                        e.stopPropagation();
                        if (e.key === 'Enter') {
                          void renameWorkspace(g.name, renamingWorkspace.value);
                        }
                        if (e.key === 'Escape') setRenamingWorkspace(null);
                      }}
                    />
                  ) : (
                    <span className="nav-ws-name">{g.name === 'main' ? 'main · 主工作区' : g.name}</span>
                  )}
                  <span className="nav-ws-n">{g.sessions.length}</span>
                  <span className="nav-proj-act">
                    <button
                      title="在这个工作区新建会话"
                      aria-label="新建会话"
                      onClick={(e) => {
                        e.stopPropagation();
                        void newWorkspaceSession(g.name);
                      }}
                    >
                      <Ico name="plus" />
                    </button>
                    {g.name !== 'main' && (
                      <button
                        title="重命名工作区"
                        aria-label="重命名工作区"
                        onClick={(e) => {
                          e.stopPropagation();
                          setRenamingWorkspace({ name: g.name, value: g.name });
                        }}
                      >
                        <Ico name="edit" />
                      </button>
                    )}
                    {g.name !== 'main' && (
                      <button
                        title="归档工作区（移到 .archive，文件保留）"
                        aria-label="归档工作区"
                        onClick={(e) => {
                          e.stopPropagation();
                          void archiveWorkspace(g.name);
                        }}
                      >
                        <Ico name="archive" />
                      </button>
                    )}
                    <button
                      title={muted.projects.includes(g.name) ? '取消静音工作区（恢复收件箱提醒）' : '静音工作区（收件箱不再提醒这个项目）'}
                      aria-label={muted.projects.includes(g.name) ? '取消静音工作区' : '静音工作区'}
                      className={muted.projects.includes(g.name) ? 'muted' : ''}
                      onClick={(e) => {
                        e.stopPropagation();
                        void toggleMute({ project: g.name }, muted.projects.includes(g.name));
                      }}
                    >
                      <Ico name="speak" />
                    </button>
                    <button
                      title="在资源管理器中打开项目文件夹"
                      aria-label="打开项目文件夹"
                      onClick={(e) => {
                        e.stopPropagation();
                        void revealWorkspace(g.name);
                      }}
                    >
                      <Ico name="folder" />
                    </button>
                    {g.name !== 'main' && (
                      <button
                        title="删除工作区（移到 .trash，不物理删除）"
                        aria-label="删除工作区"
                        className="danger"
                        onClick={(e) => {
                          e.stopPropagation();
                          void deleteWorkspace(g.name);
                        }}
                      >
                        <Ico name="trash" />
                      </button>
                    )}
                  </span>
                </div>
                {g.sessions.length === 0 ? (
                  <p className="nav-empty">这个工作区还没有会话</p>
                ) : (
                  g.sessions.map((s) => (
                    <div
                      key={s.id}
                      role="button"
                      tabIndex={0}
                      className={`nav-proj${s.id === sessionId ? ' cur' : ''}${s.archived ? ' archived' : ''}`}
                      title={s.archived ? '已归档 · 打开后可还原' : s.title}
                      onClick={() => {
                        if (!renamingSession) {
                          setHub(null);
                          setProjectDir(g.name);
                          void switchSession(s.id);
                        }
                      }}
                      onKeyDown={(e) => {
                        if (e.key === 'Enter' || e.key === ' ') void switchSession(s.id);
                      }}
                    >
                      <span className="nav-proj-dot" />
                      {renamingSession?.id === s.id ? (
                        <input
                          className="nav-proj-rename"
                          autoFocus
                          value={renamingSession.title}
                          onClick={(e) => e.stopPropagation()}
                          onChange={(e) => setRenamingSession({ id: s.id, title: e.target.value })}
                          onBlur={() => setRenamingSession(null)}
                          onKeyDown={(e) => {
                            e.stopPropagation();
                            if (e.key === 'Enter') void renameSession(s.id, renamingSession.title);
                            if (e.key === 'Escape') setRenamingSession(null);
                          }}
                        />
                      ) : (
                        <span className="nav-proj-name">{s.title || '未命名会话'}</span>
                      )}
                      <span className="nav-proj-meta">
                        {s.archived ? '归档' : `${s.runs} 轮`}
                      </span>
                      <span className="nav-proj-act">
                        <button
                          title="改标题"
                          aria-label="改标题"
                          onClick={(e) => {
                            e.stopPropagation();
                            setRenamingSession({ id: s.id, title: s.title || '' });
                          }}
                        >
                          <Ico name="edit" />
                        </button>
                        <button
                          title={muted.sessions.includes(s.id) ? '取消静音会话' : '静音会话（收件箱与角标不再提醒）'}
                          aria-label={muted.sessions.includes(s.id) ? '取消静音' : '静音'}
                          className={muted.sessions.includes(s.id) ? 'muted' : ''}
                          onClick={(e) => {
                            e.stopPropagation();
                            void toggleMute({ sessionId: s.id }, muted.sessions.includes(s.id));
                          }}
                        >
                          <Ico name="speak" />
                        </button>
                        <button
                          title="删除会话"
                          aria-label="删除会话"
                          className="danger"
                          onClick={(e) => {
                            e.stopPropagation();
                            void deleteSession(s.id);
                          }}
                        >
                          <Ico name="trash" />
                        </button>
                      </span>
                    </div>
                  ))
                )}
              </section>
            ))}
            {workspaceGroups.length === 0 && (
              <p className="nav-empty">还没有项目工作区</p>
            )}
            {workspaceGroups.length > 0 &&
              workspaceGroups.every((g) => g.sessions.length === 0) && (
                <p className="nav-empty">
                  这里只放工作区的会话；现在没有，直接在「主会话」里聊就行。
                </p>
              )}
          </div>
          <div
            className="col-grip nav-grip"
            title="拖动调整左栏宽度"
            onPointerDown={(e) => {
              e.preventDefault();
              beginColDrag('nav', e.clientX, navW);
            }}
          />
        </aside>

        <section className="thread-wrap">
          {!live && (
            <div className="history-pill">
              正在看历史会话 · 新的运行不会顶掉这一页
              <button onClick={() => void backToLatest()}>回到最新</button>
            </div>
          )}
          <div className="thread" ref={attachThread} onScroll={onThreadScroll}>
            {turns.length === 0 && !running ? (
              <EmptyState health={health} onOpenSettings={openSettings} />
            ) : (
              turns.map((t, i) => {
                const isLast = i === turns.length - 1;
                const docs = t.runId ? deliverables.filter((d) => d.runId === t.runId) : [];
                // 当前在跑/刚结束这一轮：看板任务回执里的 file artifact 也要挂到气泡上。
                const liveAttachments: TurnAttachment[] = t.runId
                  ? Object.values(tasks).flatMap((task) => task.result?.artifacts ?? [])
                      .filter((a) => a.kind === 'file')
                      .map((a) => ({ label: a.label, path: a.value, bytes: a.bytes }))
                  : [];
                const attachments = mergeAttachments(t.attachments ?? [], liveAttachments);
                // 左栏是**对话**：只显示主助理真正回复给人的话。
                // summary 是「做完了：1/1」这类运行汇报，出现在聊天气泡里会让
                // 每一轮都像"新开了一个会话，而且它没回我"（用户原话）。
                const reply = (t.answer ?? '').trim();
                // 用户气泡只显示他打的那句话：引用/项目/附件这些是我们拼进 wire 的上下文，
                // 不该在刷新后从库里回显出来。
                const shownInput = stripWireNotes(t.input ?? '');
                // 等待期这一轮还没有 answer：也给 assistant 行留个位置，
                // 否则用户提交后整段空白，既看不到"在想"，也看不到思考过程。
                // 这一轮的真话只能从看板里取，但看板可能还挂着上一轮的尾巴 ——
                // 只认"这次发送之后"产生的那句，否则上一轮答案会先闪一下。
                const liveText =
                  isLast && running && lastMessage && lastMessage.ts >= liveSinceRef.current
                    ? lastMessage.text.trim()
                    : '';
                const shown = reply || liveText;
                const awaiting = isLast && running && !shown;
                // 等待期这一轮还没有 runId：store 里的 runId 可能还是上一轮的，
                // 直接拿它会先把上一轮的思考步骤播一遍（用户看到的就是"闪一下"）。
                // 只认这次发送之后产生的流水。
                const steps =
                  isLast && running && !t.runId
                    ? stepsOf(
                        teamLog.filter((e) => e.ts >= liveSinceRef.current),
                        runId,
                      )
                    : stepsOf(teamLog, t.runId);
                const doneAt = t.durationMs ? t.startedAt + t.durationMs : t.startedAt;
                const mk = `turn-${t.runId || 'pending'}-${i}`;
                const uk = `${mk}-u`;
                const ak = `${mk}-a`;
                if (hiddenMsgs.includes(mk)) return null;
                return (
                  <article className="turn" key={mk}>
                    {!hiddenMsgs.includes(uk) && (
                      <div className="msg-row user">
                        <BubbleAvatar role="user" label={userName} />
                        <div className="msg-col">
                          <div className="msg-who">
                            <span>{userName}</span>
                          </div>
                          <div className="bubble user">
                            {editing?.key === uk ? (
                              <div className="msg-edit">
                                <textarea
                                  value={editing.text}
                                  onChange={(e) => setEditing({ key: uk, text: e.target.value })}
                                />
                                <div>
                                  <button
                                    className="btn primary"
                                    onClick={() => {
                                      setEdited((m) => ({ ...m, [uk]: editing.text.trim() || shownInput }));
                                      setEditing(null);
                                    }}
                                  >
                                    保存
                                  </button>
                                  <button
                                    className="btn ghost"
                                    title="从这一句重新开始：这句之后的所有轮次一并丢弃，改好的内容作为新的问题重发"
                                    onClick={() => {
                                      const text = editing.text.trim() || shownInput;
                                      setEdited((m) => ({ ...m, [uk]: text }));
                                      setEditing(null);
                                      void (async () => {
                                        // 「编辑后重发」＝从这句**截断**，不是往后追加。
                                        // 交后端按 started_at 一次截断：前端 turns 里
                                        // 可能有重排/合并过的条目，逐条 hide 容易漏，
                                        // 漏掉的那几条看着就是"这句之后的记录没被舍弃"。
                                        let dropped = 0;
                                        const fromRun = turns[i]?.runId;
                                        if (sessionId && fromRun) {
                                          try {
                                            const rr = await fetch(
                                              `/api/sessions/${encodeURIComponent(sessionId)}/truncate`,
                                              {
                                                method: 'POST',
                                                headers: { 'content-type': 'application/json' },
                                                body: JSON.stringify({ runId: fromRun }),
                                              },
                                            );
                                            const dd = (await rr.json().catch(() => ({}))) as {
                                              ok?: boolean;
                                              dropped?: number;
                                            };
                                            if (rr.ok && dd.ok) dropped = dd.dropped ?? 0;
                                          } catch {
                                            // 截断失败就退回逐条 hide
                                          }
                                        }
                                        if (!dropped) {
                                          const cut = turns.slice(i);
                                          const dropIds = cut
                                            .map((x) => x.runId)
                                            .filter((id): id is string => Boolean(id));
                                          await Promise.all(
                                            dropIds.map(async (rid) => {
                                              try {
                                                const rr = await fetch(
                                                  `/api/runs/${encodeURIComponent(rid)}/hide`,
                                                  { method: 'POST' },
                                                );
                                                const dd = (await rr.json().catch(() => ({}))) as {
                                                  ok?: boolean;
                                                };
                                                if (rr.ok && dd.ok) dropped += 1;
                                              } catch {
                                                // 单条隐藏失败不拦着发；最多多留一条旧记录
                                              }
                                            }),
                                          );
                                        }
                                        useBoard.getState().setTurns(turns.slice(0, i));
                                        if (dropped > 0) {
                                          showInfo(
                                            `已从这句重新开始，后面 ${dropped} 轮已丢弃（刷新也不会回来）`,
                                          );
                                        }
                                        await sendText(text);
                                      })();
                                    }}
                                  >
                                    保存并重发
                                  </button>
                                  <button className="btn ghost" onClick={() => setEditing(null)}>
                                    取消
                                  </button>
                                </div>
                              </div>
                            ) : (
                              <p>{edited[uk] ?? shownInput}</p>
                            )}
                          </div>
                          <div className="msg-actions">
                            <button
                              title={copiedId === uk ? '已复制' : '复制'}
                              aria-label="复制"
                              onClick={() => copyText(uk, shownInput)}
                            >
                              <Ico name={copiedId === uk ? 'check' : 'copy'} />
                            </button>
                            <button
                              title="转发"
                              aria-label="转发"
                              onClick={() => forwardText(uk, shownInput)}
                            >
                              <Ico name="share" />
                            </button>
                            {!editing && (
                              <button
                                title="编辑"
                                aria-label="编辑"
                                onClick={() => setEditing({ key: uk, text: edited[uk] ?? shownInput })}
                              >
                                <Ico name="edit" />
                              </button>
                            )}
                            <button
                              title="删除"
                              aria-label="删除"
                              className="danger"
                              onClick={() => {
                                if (t.runId) void deleteTurn(t.runId);
                                else setHiddenMsgs((v) => [...v, uk]);
                              }}
                            >
                              <Ico name="trash" />
                            </button>
                            <time className="msg-time">{timeOf(t.startedAt)}</time>
                          </div>
                        </div>
                      </div>
                    )}

                    {(shown || awaiting) && !hiddenMsgs.includes(ak) && (
                      <div className="msg-row assistant">
                        <BubbleAvatar role="assistant" label={assistantName} />
                        <div className="msg-col">
                          <div className="msg-who">
                            <span>{assistantName}</span>
                            {t.inherited && <span className="branch-mark">分支前</span>}
                            {(() => {
                              // 有账本就报真账：token 与出字速度比"预计消耗 ◇x"
                              // 实在，本地模型也照样有数。老轮次没有 token 就退回耗时。
                              const tin = t.tokensIn ?? 0;
                              const tout = t.tokensOut ?? 0;
                              if (tin + tout > 0) {
                                const rate = fmtTokRate(tout, t.durationMs);
                                return (
                                  <span
                                    className="bubble-cost"
                                    title={`输入 ${tin} · 输出 ${tout}${t.durationMs ? ` · 耗时 ${fmtDuration(t.durationMs)}` : ''}`}
                                  >
                                    共 {fmtTokens(tin + tout)} tokens
                                    {rate ? ` · ${rate} tok/s` : ''}
                                    {t.durationMs ? ` · ${fmtDuration(t.durationMs)}` : ''}
                                  </span>
                                );
                              }
                              return t.durationMs ? (
                                <span className="bubble-cost">共用时 {fmtDuration(t.durationMs)}</span>
                              ) : null;
                            })()}
                          </div>
                          {/* 思考过程放在气泡里：它属于这一句回答的一部分，
                              单独摆一张卡会让人以为又开了一个回合。 */}
                          <div className="bubble assistant">
                            <RunLog runId={t.runId} steps={steps} awaiting={awaiting} />
                            {shown ? (
                              <Md text={shown} />
                            ) : (
                              <p className="bubble-thinking">
                                <span className="think-pulse" />
                                {steps.length ? '正在思考…' : '正在理解任务…'}
                              </p>
                            )}
                          </div>
                          {attachments.length > 0 && (
                            <div className="attach-list">
                              {attachments.map((a, i) => (
                                <button
                                  type="button"
                                  className="attach-card"
                                  key={`${a.path}-${i}`}
                                  title={`预览 ${a.path}`}
                                  onClick={() => setPeekPath(a.path)}
                                >
                                  <Ico name="paperclip" />
                                  <span className="attach-card-main">
                                    <b>{attachmentName(a)}</b>
                                    <em>
                                      {a.path}
                                      {a.bytes ? ` · ${fmtBytes(a.bytes)}` : ''}
                                    </em>
                                  </span>
                                </button>
                              ))}
                            </div>
                          )}
                          {reply && <div className="msg-actions">
                            <button
                              title={copiedId === ak ? '已复制' : '复制'}
                              aria-label="复制"
                              onClick={() => copyText(ak, reply)}
                            >
                              <Ico name={copiedId === ak ? 'check' : 'copy'} />
                            </button>
                            <button
                              title={readId === ak ? '停止朗读' : '朗读'}
                              aria-label="朗读"
                              onClick={() => speakText(ak, reply)}
                            >
                              <Ico name={readId === ak ? 'stop' : 'speak'} />
                            </button>
                            <button
                              title="赞"
                              aria-label="赞"
                              className={feedback[ak] === 'up' ? 'on' : ''}
                              onClick={() =>
                                setFeedback((f) => {
                                  const next = { ...f };
                                  if (next[ak] === 'up') delete next[ak];
                                  else next[ak] = 'up';
                                  return next;
                                })
                              }
                            >
                              <Ico name="up" />
                            </button>
                            <button
                              title="踩"
                              aria-label="踩"
                              className={feedback[ak] === 'down' ? 'on' : ''}
                              onClick={() =>
                                setFeedback((f) => {
                                  const next = { ...f };
                                  if (next[ak] === 'down') delete next[ak];
                                  else next[ak] = 'down';
                                  return next;
                                })
                              }
                            >
                              <Ico name="down" />
                            </button>
                            <button
                              title="转发"
                              aria-label="转发"
                              onClick={() => forwardText(ak, reply)}
                            >
                              <Ico name="share" />
                            </button>
                            {isLast && (usage.tin > 0 || usage.tout > 0) && (
                              <span className="msg-token" title="本轮 token 用量">
                                ↑{fmtTokens(usage.tin)} / ↓{fmtTokens(usage.tout)}
                              </span>
                            )}
                            <button
                              title="从这一轮分叉出新会话"
                              aria-label="分支"
                              disabled={running}
                              onClick={() => void branchFrom(t.runId)}
                            >
                              <Ico name="branch" />
                            </button>
                            <button
                              title="重试（原位重跑这一轮，不会多出一条提问）"
                              aria-label="重试"
                              disabled={running}
                              onClick={() => void retryTurn(t)}
                            >
                              <Ico name="retry" />
                            </button>
                            <button
                              title="引用追问"
                              aria-label="引用追问"
                              onClick={() => quoteText(reply)}
                            >
                              <Ico name="quote" />
                            </button>
                            <button
                              title="删除"
                              aria-label="删除"
                              className="danger"
                              onClick={() => {
                                if (t.runId) void deleteTurn(t.runId);
                                else setHiddenMsgs((v) => [...v, ak]);
                              }}
                            >
                              <Ico name="trash" />
                            </button>
                            <time className="msg-time">{timeOf(doneAt)}</time>
                          </div>}
                        </div>
                      </div>
                    )}

                    {docs.map((d) => (
                      <DeliverableCard
                        key={d.runId}
                        d={d}
                        open={null}
                        content={undefined}
                        loading={false}
                        speaking={speaking}
                        onToggle={(m) => void toggleView(d.runId, m)}
                        onCopy={() => void copyDoc(d.runId)}
                        onDownload={() => void downloadDoc(d.runId)}
                        onSpeak={() => void speakDoc(d.runId)}
                        onOpenFile={() => setPeekPath(d.path)}
                      />
                    ))}

                    {/* 运行状态只在「子 Agent」右栏里说。左栏这一轮只留一条
                        对话：以前这里再画一层「正在理解任务… / 1 个任务交付」
                        和底部一排岗位芯片，等于同一件事说三遍，还会在提交瞬间
                        把上一轮的收尾卡片闪出来。 */}

                    {/* 不再用“runId 为空”判定发送失败：服务端已接收但事件先于
                        sessionId 到达时，乐观 turn 会短暂没有 runId，断言会误报。
                        真正的提交失败已在上面的 submit 里撤掉乐观记录并提示。 */}

                  </article>
                );
              })
            )}
            {/* 翻上去看历史时浮出来；点一下回到底部，并把"跟新内容走"重新打开 */}
            {!atBottom && (
              <div className="jump-wrap">
                <button className="jump-latest" onClick={jumpToLatest} title="回到最新消息">
                  ↓
                </button>
              </div>
            )}
          </div>

          {/* 排队消息（待发送）：任务在跑时继续输入的内容堆在这，按先后顺序排。
              参考稿那样一条一行：≡ + 缩略图 + 正文，行尾三个图标按钮（立刻发 / 编辑 / 删）。
              超过 2 条先只露前两条，底下留一个「展开」，别把聊天区顶没了。 */}
          {queued.length > 0 && (
            <div className={`queue-dock${queueOpen ? ' open' : ''}`}>
              {(queueOpen ? queued : queued.slice(0, 2)).map((q) => (
                <div className="queue-row" key={q.id}>
                  <span className="queue-ico" aria-hidden="true">
                    ≡
                  </span>
                  {q.atts?.length ? (
                    /\.(png|jpe?g|gif|webp|bmp)$/i.test(q.atts[0].path) ? (
                      <img
                        className="queue-thumb"
                        src={`/api/workspace/file/raw?path=${encodeURIComponent(q.atts[0].path)}`}
                        alt=""
                      />
                    ) : (
                      <span className="queue-thumb file" aria-hidden="true">
                        <Ico name="paperclip" />
                      </span>
                    )
                  ) : null}
                  <span className="queue-text" title={q.text}>
                    {q.text}
                  </span>
                  <span className="queue-acts">
                    <button
                      onClick={() => void sendQueuedNow(q.id)}
                      title="打断当前任务，立刻发送这条"
                      aria-label="立刻发送这条"
                    >
                      <Ico name="arrowUp" />
                    </button>
                    <button onClick={() => editQueued(q.id)} title="放回输入框修改" aria-label="编辑这条">
                      <Ico name="dots" />
                    </button>
                    <button
                      className="danger"
                      onClick={() => setQueued((list) => list.filter((x) => x.id !== q.id))}
                      title="删除这条排队消息"
                      aria-label="删除这条"
                    >
                      <Ico name="x" />
                    </button>
                  </span>
                </div>
              ))}
              {queued.length > 2 && (
                <button className="queue-more" onClick={() => setQueueOpen((v) => !v)}>
                  {queueOpen ? '收起' : `还有 ${queued.length - 2} 条 · 展开全部`}
                </button>
              )}
            </div>
          )}

          {/* 输入区只跟中间这栏同宽。会话切换在左栏，这里不再重复一个下拉；
              上边是输入框，附件/项目/授权/模型/上下文压在它下面一行。 */}
          <footer className="composer">
            {/* 提示条原来是一个 104px 高的浮层，正压在最后一条消息上。
                现在收进输入区，占自己的位置，不盖任何内容。 */}
            {notice && (
              <div className={`notice ${notice.tone === 'info' ? 'info' : ''}`}>
                <span>{notice.text}</span>
                <button className="notice-x" onClick={() => setNotice(null)} aria-label="关闭">
                  ×
                </button>
              </div>
            )}
            <div className="composer-inner">
              {pal && (
                <div className="cmdk" role="listbox" aria-label="命令面板">
                  <div className="cmdk-top">
                    {pal.kind === 'cmd' ? (
                      <span className="cmdk-title">命令</span>
                    ) : (
                      <button
                        className="cmdk-back"
                        onMouseDown={(e) => {
                          e.preventDefault();
                          openPal('cmd');
                        }}
                        title="返回上一级（Esc）"
                      >
                        ‹{' '}
                        {pal.kind === 'file'
                          ? `工作区 · ${projectDir}`
                          : pal.kind === 'skills'
                            ? '技能'
                            : '插件'}
                      </button>
                    )}
                    <span className="cmdk-hint">
                      {pal.q ? `“${pal.q}” · ` : ''}↑↓ 选 · Enter 确认 · Esc{' '}
                      {pal.kind === 'cmd' ? '关' : '返回'}
                    </span>
                  </div>
                  {palItems.length === 0 && (
                    <div className="cmdk-empty">
                      {pal.kind === 'skills'
                        ? '没有匹配的技能'
                        : pal.kind === 'plugins'
                          ? '没有匹配的插件'
                          : pal.kind === 'file'
                            ? '工作区里没有匹配的文件'
                            : '没有匹配项'}
                    </div>
                  )}
                  {palItems.map((it, i) => (
                    <Fragment key={it.key}>
                      {it.group && (i === 0 || palItems[i - 1].group !== it.group) && (
                        <div className="cmdk-group">{it.group}</div>
                      )}
                      <button
                        className={`cmdk-item${i === Math.min(pal.sel, palItems.length - 1) ? ' on' : ''}`}
                        role="option"
                        aria-selected={i === pal.sel}
                        // mousedown 而不是 click：click 之前 textarea 会先失焦，光标位置就丢了
                        onMouseDown={(e) => {
                          e.preventDefault();
                          choosePalItem(it);
                        }}
                      >
                        <b>{it.label}</b>
                        <span>{it.hint}</span>
                      </button>
                    </Fragment>
                  ))}
                </div>
              )}
              {/* 附件单独一行放正文上方：挤在工具条里会把 ＋/下拉挤到第二行 */}
              {attached.length > 0 && (
                <div className="attach-row">
                  {attached.map((a, i) => (
                    <span className="attach-chip" key={`${a.path}-${i}`} title={`${a.path}（${fmtBytes(a.size)}）`}>
                      <b>{a.name}</b>
                      <button
                        onClick={() => setAttached((cur) => cur.filter((_, j) => j !== i))}
                        aria-label="移除附件"
                        title="移除这个附件（服务端文件保留）"
                      >
                        ×
                      </button>
                    </span>
                  ))}
                </div>
              )}
              {quote && (
                // 引用不再是往输入框里插 "> " 文本 —— 那样用户分不清该在哪儿打字。
                // 现在是一张独立的小卡片，输入框保持干净，取消就是点 ×。
                <div className="quote-chip">
                  <Ico name="quote" />
                  <div className="quote-chip-body">
                    <b>引用</b>
                    <span>{quote}</span>
                  </div>
                  <button
                    className="quote-chip-x"
                    onClick={() => setQuote(null)}
                    title="取消引用"
                    aria-label="取消引用"
                  >
                    ×
                  </button>
                </div>
              )}
              <div className="composer-row">
                <textarea
                  rows={3}
                  ref={taRef}
                  value={input}
                  onPaste={(e) => {
                    // Ctrl+V 贴图：截图/复制的图片走附件通道传进工作区，不往输入框塞 base64。
                    // 剪贴板里同时有文字（从网页复制一段带图的内容）时，文字照常粘，图另挂成附件。
                    const items = Array.from(e.clipboardData?.items ?? []);
                    const files = items
                      .filter((it) => it.kind === 'file')
                      .map((it) => it.getAsFile())
                      .filter((f): f is File => !!f);
                    if (files.length === 0) return;
                    const hasText = (e.clipboardData?.getData('text/plain') ?? '').length > 0;
                    if (!hasText) e.preventDefault();
                    const stamp = new Date().toISOString().slice(0, 19).replace(/[-:T]/g, '').slice(4);
                    void pickFiles(
                      files.map((f, i) => {
                        const ext = (f.type.split('/')[1] || 'png').replace('jpeg', 'jpg');
                        return f.name && f.name !== 'image.png'
                          ? f
                          : new File([f], `粘贴-${stamp}-${i + 1}.${ext}`, { type: f.type });
                      }),
                    );
                  }}
                  onChange={(e) => {
                    setInput(e.target.value);
                    syncPal(e.target.value, e.target.selectionStart ?? e.target.value.length);
                  }}
                  onKeyDown={(e) => {
                    if (e.nativeEvent.isComposing) return;
                    if (pal && palItems.length > 0) {
                      if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
                        e.preventDefault();
                        const step = e.key === 'ArrowDown' ? 1 : -1;
                        setPal((p) =>
                          p ? { ...p, sel: (p.sel + step + palItems.length) % palItems.length } : p,
                        );
                        return;
                      }
                      if (e.key === 'Enter' || e.key === 'Tab') {
                        e.preventDefault();
                        choosePalItem(palItems[Math.min(pal.sel, palItems.length - 1)]);
                        return;
                      }
                      if (e.key === 'Escape') {
                        e.preventDefault();
                        // 二级面板先退回一级，一级再按才关
                        if (pal.kind !== 'cmd') openPal('cmd');
                        else setPal(null);
                        return;
                      }
                    }
                    // Ctrl/⌘+Enter 一律发送（有时候手就停在修饰键上）
                    if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
                      e.preventDefault();
                      void submit();
                      return;
                    }
                    if (e.key === 'Enter' && !e.shiftKey) {
                      e.preventDefault();
                      void submit();
                    }
                    if (e.key === 'Escape') taRef.current?.blur();
                  }}
                  placeholder={
                    sessionId
                      ? '发消息或创建任务…　/ 技能　@ 资料'
                      : `说一句话，${assistantName}会自己拆任务、派活、验收　/ 技能　@ 资料`
                  }
                  title={'Enter 发送 · Shift+Enter 换行 · Ctrl/⌘+Enter 发送\n/ 命令 · @ 工作区资料 · ↑↓ 选 · Esc 关'}
                />
              </div>

              <div className="composer-tools">
                {/* 一个 ＋ 就是上传附件：比写「附件」两个字省地方，也少一个图标 */}
                <label className="tool-btn plus-btn" title={`上传附件到工作区，${assistantName}可以直接读`}>
                  <span>{uploading ? '…' : '＋'}</span>
                  <input
                    id="tb-attach"
                    type="file"
                    multiple
                    hidden
                    disabled={uploading}
                    onChange={(e) => {
                      void pickFiles(e.target.files);
                      e.target.value = '';
                    }}
                  />
                </label>

                <div className="tool-pick project-pick" title="选择项目工作区：产物、资源和文件操作都落在这个目录下">
                  <Ico name="folder" />
                  <Select
                    value={projectDir}
                    placeholder="选工作区"
                    searchable
                    options={[
                      { value: '__new__', label: '创建新项目', hint: '在工作区根目录下建一个', icon: <Ico name="plus" /> },
                      { value: '__open__', label: '通过本地文件夹创建', hint: '选一个已有目录', icon: <Ico name="folder" /> },
                      ...projectDirs.map((d) => ({
                        value: d,
                        label: d,
                        hint: d === projectDir ? '当前工作区' : undefined,
                        icon: <Ico name="folder" />,
                      })),
                    ]}
                    onChange={(v) => {
                      if (v === '__new__') {
                        setProjectErr('');
                        setProjectDialog(true);
                        return;
                      }
                      if (v === '__open__') {
                        void openProjectFolder();
                        return;
                      }
                      setProjectDir(v);
                    }}
                  />
                </div>

                <div
                  className="tool-pick"
                  title={
                    '授权模式：\n· 每次确认：写文件、跑命令前先问\n· 自动执行：不再逐条确认'
                  }
                >
                  <Ico name="shield" />
                  <Select
                    value={approval}
                    options={[
                      {
                        value: 'ui',
                        label: '每次确认',
                        hint: '写文件、跑命令前先问一句',
                        icon: <Ico name="shield" />,
                      },
                      {
                        value: 'auto',
                        label: '全部允许',
                        hint: '不再逐条确认，直接执行',
                        icon: <Ico name="check" />,
                      },
                      {
                        value: 'steward',
                        label: '托管模式',
                        hint: '自己拆计划、自己干、自己审核返工，直到达成目标',
                        icon: <Ico name="spark" />,
                      },
                    ]}
                    onChange={(v) => {
                      setApproval(v);
                      void saveComposerSetting({ approval: v });
                    }}
                  />
                </div>

                <div
                  className="tool-pick model-pick"
                  title="切换模型：先选 API，再选该 API 下的模型；设置里存过的每套配置都会留在这里"
                >
                  <Ico name="chip" />
                  <ModelPicker
                    value={modelPick || activeProfile || health?.model || ''}
                    width={168}
                    groups={modelGroups}
                    currentLabel={modelCurrentLabel}
                    onRemoveGroup={(g) => void removeModelGroup(g)}
                    onToggleFallback={(id, enabled) => void toggleModelFallback(id, enabled)}
                    onMoveFallback={(id, direction) => void moveModelFallback(id, direction)}
                    onChange={(v) => {
                      setModelPick(v);
                      if (v.startsWith('model:')) {
                        // 当前端点里的另一个模型：只改模型名，不动地址/密钥
                        void saveComposerSetting({ model: v.slice(6) });
                        return;
                      }
                      // 已存配置：整套地址、协议、密钥、模型一起切过去
                      void (async () => {
                        try {
                          const r = await fetch('/api/model/profiles', {
                            method: 'POST',
                            headers: { 'Content-Type': 'application/json' },
                            body: JSON.stringify({ action: 'activate', id: v }),
                          });
                          if (!r.ok) throw new Error((await r.text()).slice(0, 200));
                          await loadModelProfiles();
                          await refreshHealth();
                        } catch (e) {
                          showError(`切换模型配置失败：${String((e as Error)?.message ?? e)}`);
                        }
                      })();
                    }}
                  />
                </div>

                {sessionId && (
                  <div
                    className="tool-pick model-pick"
                    title="本会话专用模型：只影响这个会话，上下文保留；留空跟全局默认"
                  >
                    <Ico name="branch" />
                    <select
                      className="hub-select"
                      value={sessionModel}
                      onChange={(e) => {
                        const pid = e.target.value;
                        void (async () => {
                          try {
                            const r = await fetch(
                              `/api/sessions/${encodeURIComponent(sessionId)}/model`,
                              {
                                method: 'POST',
                                headers: { 'Content-Type': 'application/json' },
                                body: JSON.stringify({ profileId: pid }),
                              },
                            );
                            const d = (await r.json().catch(() => ({}))) as { error?: string };
                            if (!r.ok) throw new Error(d.error ?? `HTTP ${r.status}`);
                            setSessionModel(pid);
                            showInfo(
                              pid
                                ? '本会话已切换模型，下一轮生效；上下文保留'
                                : '本会话恢复跟随全局默认模型',
                            );
                          } catch (err) {
                            showError(`切换会话模型失败：${String((err as Error)?.message ?? err)}`);
                          }
                        })();
                      }}
                    >
                      <option value="">本会话：跟全局</option>
                      {modelProfiles.map((p) => (
                        <option key={p.id} value={p.id}>
                          本会话：{p.label || p.model || p.id}
                        </option>
                      ))}
                    </select>
                  </div>
                )}

                {(() => {
                  // 窗口只认端点报的数（/api/health 的 contextWindow）；它没报就是 0，
                  // 界面显示「?」，不拿内部的保守预算冒充成"上下文长度"。
                  const max = health?.contextWindow?.tokens ?? 0;
                  // 占用只认服务端记的「最近一次请求的 prompt_tokens」。
                  // 账本里的 tokens_in 是一轮多轮推理的累加，拿它当占用会算出 77k/64k
                  // 这种荒唐数字（实测就是这样），所以宁可显示 0，也不用假数据凑。
                  const used = health?.contextUsed ?? 0;
                  const pct = max > 0 ? Math.min(100, (used / max) * 100) : 0;
                  const circumference = 2 * Math.PI * 9;
                  const left = Math.max(0, max - used);
                  return (
                    // 这枚环以前只能看一个 tooltip（悬停才出、还看不清数字）。
                    // 现在挪上去就展开一张明细：占了多少、还剩多少、窗口哪来的。
                    <div className="ctx-meter">
                      <div
                        className={`ctx-ring${pct >= 80 ? ' hot' : ''}${max === 0 ? ' unknown' : ''}`}
                        role="button"
                        tabIndex={0}
                        aria-label="本轮上下文占用，展开看明细"
                      >
                        <svg viewBox="0 0 24 24" aria-hidden="true">
                          <circle className="track" cx="12" cy="12" r="9" />
                          <circle
                            className="fill"
                            cx="12"
                            cy="12"
                            r="9"
                            strokeDasharray={`${circumference}`}
                            strokeDashoffset={`${circumference * (1 - pct / 100)}`}
                          />
                        </svg>
                        <span>{max > 0 ? `${Math.round(pct)}%` : '?'}</span>
                      </div>
                      <div className="ctx-pop" role="dialog" aria-label="上下文占用明细">
                        <div className="ctx-pop-head">
                          <span>上下文占用</span>
                          <b>{max > 0 ? `${pct.toFixed(0)}%` : '未知'}</b>
                        </div>
                        {max > 0 ? (
                          <>
                            <div className="ctx-pop-bar">
                              <i style={{ width: `${pct}%` }} />
                            </div>
                            <div className="ctx-pop-nums">
                              {used.toLocaleString()} / {max.toLocaleString()} tok
                            </div>
                            <dl>
                              <div>
                                <dt>发进模型的</dt>
                                <dd>{used.toLocaleString()}</dd>
                              </div>
                              <div>
                                <dt>本轮输出</dt>
                                <dd>{usage.tout.toLocaleString()}</dd>
                              </div>
                              <div>
                                <dt>剩余</dt>
                                <dd>{left.toLocaleString()}</dd>
                              </div>
                              <div>
                                <dt>窗口来源</dt>
                                <dd>{health?.contextWindow?.source ?? '端点'}</dd>
                              </div>
                              {usage.cost > 0 && (
                                <div>
                                  <dt>花费</dt>
                                  <dd>${usage.cost.toFixed(4)}</dd>
                                </div>
                              )}
                            </dl>
                            <p className="ctx-pop-note">
                              窗口大小直接取端点上报值；占用取本轮最后一次请求的 prompt_tokens。
                              超过 80% 会变琥珀色，此时该开新会话或让它做摘要。
                            </p>
                          </>
                        ) : (
                          <p className="ctx-pop-note">
                            端点没报出上下文窗口大小（llama.cpp / LM Studio 可以在加载参数里看到），
                            报出来之后这里才有百分比。
                          </p>
                        )}
                      </div>
                    </div>
                  );
                })()}

                <span className="grow" />

                {currentArchived && (
                  <button
                    className="tool-btn"
                    disabled={restoring}
                    onClick={() => void restoreSession()}
                    title="这个会话已归档（15 天没动过）。还原后可以接着对话，归档文件仍留在 Obsidian"
                  >
                    {restoring ? '还原中…' : '还原归档'}
                  </button>
                )}
                {/* 发送与停止是同一按钮的两态：点完发送的那一下就是停止
                    （不等服务端回应）。任务在跑时继续输入并发送 → 自动排队，
                    所以这里没有单独的「排队发送」，标签永远是「发送」。 */}
                {running && !input.trim() ? (
                  <button
                    className="stop-btn"
                    onClick={() => void stopRun()}
                    title="立刻中断这一轮（会断开正在进行的那次模型请求）"
                  >
                    <Ico name="stop" />
                    <span>停止</span>
                  </button>
                ) : (
                  <button
                    className="send"
                    onClick={() => void submit()}
                    disabled={submitting || !input.trim()}
                    title={running ? '任务在跑：发出去会自动排队，本轮结束接着跑' : undefined}
                  >
                    {submitting ? '发送中' : '发送'}
                  </button>
                )}
              </div>
            </div>
          </footer>

          {hub && (
            <HubDialog
              kind={hub}
              projects={projectDirs}
              project={activeWorkspace}
              onClose={() => setHub(null)}
              onOpenSession={(id) => {
                setHub(null);
                setProjectDir(activeWorkspace);
                void switchSession(id);
              }}
              onAskCommit={async (text, projectPath) => {
                setHub(null);
                if (!useBoard.getState().sessionId) await openHomeSession();
                await sendText(text, false, undefined, undefined, projectPath);
              }}
            />
          )}

          {peekPath && (
            <FilePeek
              path={peekPath}
              onClose={() => setPeekPath(null)}
              onChanged={() => setFilesNonce((n) => n + 1)}
            />
          )}
        </section>

        {previewOpen && docView && (
          <PreviewPane
            view={docView}
            content={docCache[docView.runId]?.[docView.mode]}
            loading={docLoading}
            onClose={() => {
              setPreviewOpen(false);
              setDocView(null);
            }}
          />
        )}

        <aside className={`side${sideOpen ? '' : ' is-hidden'}`}>
          <div
            className="col-grip side-grip"
            title="拖动调整右栏宽度"
            onPointerDown={(e) => {
              e.preventDefault();
              beginColDrag('side', e.clientX, sideW);
            }}
          />
          <div className="context-rail">
            <div className="ctx-tabs">
              {(
                [
                  ['task', '子 Agent'],
                  ['memory', '记忆'],
                  ['dodo', '待办'],
                  ['deliv', '产物'],
                  ['res', '资源'],
                  ['terminal', '终端'],
                ] as const
              ).map(([id, label]) => (
                <button
                  key={id}
                  className={ctxTab === id ? 'cur' : ''}
                  onClick={() => setCtxTab(id)}
                >
                  {label}
                </button>
              ))}
              <button
                className="ctx-fold"
                onClick={() => setSideOpen(false)}
                title="收起右侧面板"
                aria-label="收起右侧面板"
              >
                ›
              </button>
            </div>
            <div className="ctx-body">
              {ctxTab === 'task' && (
                <AgentChat
                  agents={agents}
                  tasks={taskList}
                  snapshots={snapshots}
                  rollbacks={rollbacks}
                  lessons={lessons}
                  log={log}
                  teamLog={teamLog}
                  running={running}
                  rolling={rolling}
                  rollbackMsg={rollbackMsg}
                  canRollback={!!runId && settled}
                  onRollback={() => void doRollback()}
                  recallsOpen={recallsOpen}
                  recallsLoading={recallsLoading}
                  recallGroups={recallGroups}
                  onToggleRecalls={() => void toggleRecalls()}
                  patternsOpen={patternsOpen}
                  patternsLoading={patternsLoading}
                  patterns={patterns}
                  onTogglePatterns={() => void togglePatterns()}
                  onOpenFile={(p) => setPeekPath(p)}
                />
              )}
              {ctxTab === 'memory' && (
                <div className="ctx-list">
                  {/* 记忆分层用页签，别堆成一根长条 */}
                  <div className="mem-tabs" role="tablist">
                    {(
                      [
                        ['long', '长期', longFacts.length + (persona?.memories?.length ?? 0)],
                        ['short', '短期', shortFacts.length],
                        ['daily', '每日', daily?.text ? 1 : 0],
                        ['lesson', '经验', memLessons.length],
                      ] as [typeof memTab, string, number][]
                    ).map(([k, label, n]) => (
                      <button
                        key={k}
                        role="tab"
                        aria-selected={memTab === k}
                        className={memTab === k ? 'cur' : ''}
                        onClick={() => setMemTab(k)}
                      >
                        {label}
                        <em>{n}</em>
                      </button>
                    ))}
                  </div>

                  {memTab === 'long' && (
                    <>
                      {longFacts.length > 0 && (
                        <>
                          <p className="ctx-sub">
                            偏好、环境与项目 · 跨会话成立
                            {projectDir ? `（当前项目 ${projectDir}）` : ''}
                          </p>
                          {longFacts.slice(0, 20).map((f) => (
                            <div className="ctx-mem" key={f.id}>
                              <span className="ctx-kind">
                                {f.scopeRef?.startsWith('project:')
                                  ? `项目 ${f.scopeRef.slice('project:'.length)}`
                                  : ({ env: '环境', project: '项目', preference: '偏好' } as Record<
                                      string,
                                      string
                                    >)[f.kind] ?? f.kind}
                              </span>
                              <p>{f.text}</p>
                              <button
                                className="ctx-mem-del"
                                title="归档这条记忆（不物理删除）"
                                aria-label="删除记忆"
                                onClick={() => void deleteFact(f.id, f.text)}
                              >
                                ×
                              </button>
                            </div>
                          ))}
                        </>
                      )}

                      {(persona?.memories?.length ?? 0) > 0 && (
                        <p className="ctx-sub">关于你 · 偏好与习惯</p>
                      )}
                      {(persona?.memories ?? []).slice(0, 30).map((m) => (
                        <div className="ctx-mem" key={m.id}>
                          <span className="ctx-kind">{m.kind ?? 'about'}</span>
                          <p>{m.text}</p>
                        </div>
                      ))}
                      {!longFacts.length && !persona?.memories?.length && (
                        <p className="ctx-empty">还没有长期记忆</p>
                      )}

                      <button className="ctx-more" onClick={() => void syncVault()}>
                        与 Obsidian 双向同步
                      </button>
                      <button className="ctx-more" onClick={() => openSettings('run')}>
                        去设置里整理 / 搜索
                      </button>
                    </>
                  )}

                  {memTab === 'short' && (
                    <>
                      <p className="ctx-sub">
                        天气、气温这类过一次就错的事实 · 不作长期记忆，可以随手归档
                      </p>
                      {shortFacts.length > 0 ? (
                        shortFacts.map((f) => (
                          <div className="ctx-mem short" key={f.id}>
                            <span className="ctx-kind">短期</span>
                            <p>{f.text}</p>
                            <button
                              className="ctx-mem-del"
                              title="归档这条（不物理删除）"
                              aria-label="删除记忆"
                              onClick={() => void deleteFact(f.id, f.text)}
                            >
                              ×
                            </button>
                          </div>
                        ))
                      ) : (
                        <p className="ctx-empty">没有短期记忆 —— 当前没有会过期的世界状态</p>
                      )}
                    </>
                  )}

                  {memTab === 'daily' && (
                    <>
                      <p className="ctx-sub">当前会话的日记 · 空闲时自动汇总，长对话靠它接住上下文</p>
                      {daily?.text ? (
                        <div className="ctx-daily">
                          <Md text={daily.text} />
                        </div>
                      ) : (
                        <p className="ctx-empty">还没有日记 —— 跑几轮、空闲一会儿，它会把当天过一遍写成一页。</p>
                      )}
                    </>
                  )}

                  {memTab === 'lesson' && (
                    <>
                      <p className="ctx-sub">可复用的做法与踩过的坑 · 每轮收尾时提炼，下一轮按相关度召回</p>
                      {memLessons.length > 0 ? (
                        <ul className="lesson-list">
                          {memLessons.slice(0, 12).map((l) => (
                            <li key={l.id} title={l.createdAt ? new Date(l.createdAt).toLocaleString() : ''}>
                              {l.body}
                              {typeof l.hits === 'number' && l.hits > 0 && (
                                <em className="lesson-hits">召回 {l.hits}</em>
                              )}
                            </li>
                          ))}
                        </ul>
                      ) : (
                        <p className="ctx-empty">还没有沉淀经验</p>
                      )}
                    </>
                  )}
                </div>
              )}
              {ctxTab === 'dodo' && (
                <Todos
                  sessionId={sessionId ?? null}
                  running={running}
                  showInfo={showInfo}
                  showError={showError}
                  onStarted={() => {
                    const sid = sessionId;
                    if (sid) {
                      void fetchTurns(sid).then((list) => useBoard.getState().setTurns(list));
                    }
                    void refreshSessions();
                  }}
                />
              )}
              {ctxTab === 'deliv' && (
                <div className="ctx-list">
                  <div className="ctx-head" title="每轮运行结束后的交付说明文档（.harness/deliverables/），不是工作区里的原始文件">
                    <b>会话交付</b>
                    <span>{deliverables.length} 份</span>
                  </div>
                  {deliverables.map((d) => (
                    <button
                      key={d.runId}
                      className="ctx-file"
                      title={`${d.path}（点击预览 / 编辑）`}
                      onClick={() => setPeekPath(d.path)}
                    >
                      <span>▤</span>
                      <div>
                        <code>{d.path.split(/[\\/]/).slice(-2).join('/')}</code>
                        <em>{fmtBytes(d.bytes)}</em>
                      </div>
                    </button>
                  ))}
                  {deliverables.length === 0 && <p className="ctx-empty">这一轮没有生成交付说明（直接写文件的任务可能只产文件、不产说明）</p>}

                  <div className="ctx-head ctx-head-gap">
                    <b>项目文件</b>
                    <span>{projectDir ? `${projectDir}/` : '未选项目'}</span>
                  </div>
                  {projectDir ? (
                    projectFiles.length ? (
                      projectFiles.map((f) => (
                        <div className="ctx-row" key={f.path}>
                          <button
                            className="ctx-file"
                            title={`${f.path}（点击预览 / 编辑）`}
                            onClick={() => setPeekPath(f.path)}
                          >
                            <span>▤</span>
                            <div>
                              <code>{f.path}</code>
                              <em>{fmtBytes(f.size)}</em>
                            </div>
                          </button>
                          <button
                            className="ctx-del"
                            title="移到回收站"
                            aria-label={`删除 ${f.path}`}
                            onClick={(e) => {
                              e.stopPropagation();
                              void trashFile(f.path);
                            }}
                          >
                            <Ico name="trash" />
                          </button>
                        </div>
                      ))
                    ) : (
                      <p className="ctx-empty">这个项目目录里还没有文件</p>
                    )
                  ) : (
                    <p className="ctx-empty">在输入框下方选一个项目，才会显示它的文件</p>
                  )}
                </div>
              )}
              {ctxTab === 'res' && (
                <div className="ctx-list">
                  <div className="ctx-head">
                    <b>当前项目资源</b>
                    <span>{snapshots.length} 次快照</span>
                  </div>
                  {snapshots.map((s) => (
                    <div className="ctx-res" key={s.id}>
                      <b>{s.reason || '写盘前快照'}</b>
                      <span>
                        {s.paths.length} 个文件 · {fmtBytes(s.bytes)}
                        {s.revertible ? ' · 可还原' : ''}
                      </span>
                    </div>
                  ))}
                  {snapshots.length === 0 && <p className="ctx-empty">本轮没有写盘快照</p>}
                </div>
              )}
              {ctxTab === 'terminal' && (
                <div className="ctx-list">
                  <div className="ctx-head">
                    <b>当前项目终端</b>
                    <span>{projectDir || 'main'}</span>
                  </div>
                  {(() => {
                    const shells = log
                      .filter((e) => /shell\.exec/.test(JSON.stringify(e)))
                      // 选了项目就只看命令里出现过这个项目的；没选项目时
                      // 才显示工作区根的全部记录，不拿全局日志冒充项目日志。
                      .filter((e) => !projectDir || JSON.stringify(e).includes(projectDir))
                      .slice(-20)
                      .reverse();
                    if (shells.length === 0) {
                      return <p className="ctx-empty">这个项目还没有跑过终端命令</p>;
                    }
                    return shells.map((e, i) => (
                      <div className="ctx-shell" key={`${e.id}-${i}`}>
                        <b>shell.exec</b>
                        <code>{JSON.stringify(e.payload)}</code>
                      </div>
                    ));
                  })()}
                </div>
              )}
            </div>
          </div>
        </aside>
        {!sideOpen && (
          <button
            className="side-reopen"
            onClick={() => setSideOpen(true)}
            title="展开右侧面板"
            aria-label="展开右侧面板"
          >
            ⟨
          </button>
        )}
      </main>

      {/* 等人的两件事（审批 / 追问）永远贴在输入框上方：
          放在侧栏里会被忽略，而这两件事恰恰是"不处理就卡着"的 */}
      <ActionDock
        approvals={pendingApprovals}
        clarify={waitingClarify}
        lastClarify={latestClarify}
        answer={answer}
        answerRef={answerRef}
        setAnswer={setAnswer}
        onDecide={decide}
        onReply={replyClarify}
        assistantName={assistantName}
      />

      {/* 启动视频：最多盖 2 秒，无跳过入口；界面在它底下照常挂载 */}
      {splash && <Splash onDone={onSplashDone} />}

      <ProjectDialog
        open={projectDialog}
        busy={projectBusy}
        error={projectErr}
        onCancel={() => setProjectDialog(false)}
        onCreate={(name) => void createProject(name)}
      />

      <ConfirmDialog
        open={!!confirmAsk}
        title={confirmAsk?.title ?? ''}
        body={confirmAsk?.body}
        confirmLabel={confirmAsk?.confirmLabel}
        cancelLabel={confirmAsk?.cancelLabel}
        danger={confirmAsk?.danger}
        onConfirm={() => settleConfirm(true)}
        onCancel={() => settleConfirm(false)}
      />

      <Settings
        open={settingsOpen}
        initialTab={settingsTab}
        theme={themeMode}
        themeResolved={theme}
        onTheme={setThemeMode}
        onClose={() => setSettingsOpen(false)}
        onSaved={() => {
          void refreshHealth();
          void loadModelProfiles();
        }}
        persona={persona ?? EMPTY_PERSONA}
        onPersona={setPersona}
        onOnboard={() => {
          setSettingsOpen(false);
          setWizard(true);
        }}
        onTeamChanged={onTeamChanged}
      />

      {/* 首启向导：只在**确认没引导过**时弹。拉档案失败时 `onboarded` 兜底为 true，
          所以断网不会让人对着一个填不完的表单发呆。 */}
      {wizard && (
        <Onboarding
          initial={persona}
          onDone={(p) => {
            setPersona(p);
            setWizard(false);
          }}
          onSkip={() => setWizard(false)}
        />
      )}
    </div>
  );
}

/* ================================================================== *
 * 顶栏
 * ================================================================== */

function TopBar({
  theme,
  onToggleTheme,
  health,
  engine,
  conn,
  runId,
  usage,
  onOpenSettings,
  onRefreshHealth,
  assistantName,
}: {
  theme: 'light' | 'dark';
  onToggleTheme: () => void;
  health: ModelHealth | null;
  engine: string | null;
  conn: string;
  runId?: string;
  usage: { tin: number; tout: number; cost: number };
  onOpenSettings: () => void;
  onRefreshHealth: () => void;
  assistantName: string;
}) {
  const winCmd = (action: 'drag' | 'minimize' | 'maximize' | 'close') => {
    void fetch(`/api/window/${action}`, { method: 'POST' }).catch(() => {});
  };
  const dragStart = (e: ReactPointerEvent<HTMLElement>) => {
    if (e.button !== 0) return;
    if ((e.target as HTMLElement).closest('button, input, select, textarea, a')) return;
    winCmd('drag');
  };
  return (
    <header
      className="topbar"
      onPointerDown={dragStart}
      onDoubleClick={(e) => {
        if ((e.target as HTMLElement).closest('button, input, select, textarea, a')) return;
        winCmd('maximize');
      }}
    >
      <div className="brand">
        <span className="mark" />
        <strong>TokenBuddy</strong>
        <span className="brand-agent">
          <AvatarMedia className="top-avatar" src={avatarOf('assistant')} />
          {assistantName}
        </span>
        <span className="sub">全职助手 · 本地执行 · 记忆在人这边</span>
      </div>

      <div className="meta">
        {runId && <code className="runid">{runId.slice(0, 14)}</code>}
        {(usage.tin > 0 || usage.tout > 0) && (
          <span
            className="usage"
            title={`本轮模型账本：输入 ${usage.tin.toLocaleString()} tok / 输出 ${usage.tout.toLocaleString()} tok${
              usage.cost > 0 ? `\n按设置里的单价估算 ≈ $${usage.cost.toFixed(4)}` : '\n本地模型单价 0，没花钱'
            }`}
          >
            ↑{fmtTokens(usage.tin)} / ↓{fmtTokens(usage.tout)}
          </span>
        )}
        <ModelBadge health={health} engine={engine} onOpenSettings={onOpenSettings} onRefresh={onRefreshHealth} />
        <span className={`conn conn-${conn}`} title="界面与本地服务的 WebSocket 连接（和模型无关）">
          {conn === 'open' ? '服务在线' : conn === 'connecting' ? '连接中' : '服务离线'}
        </span>
        <button
          className="iconbtn"
          onClick={onToggleTheme}
          title={theme === 'dark' ? '切到日间模式' : '切到夜间模式'}
          aria-label="切换主题"
        >
          {theme === 'dark' ? '☾' : '☀'}
        </button>
        <button className="iconbtn gear" onClick={onOpenSettings} title="设置">
          ⚙
        </button>
        <span className="win-sep" />
        <button
          className="iconbtn win-btn"
          onClick={() => winCmd('minimize')}
          title="最小化"
          aria-label="最小化"
        >
          <svg viewBox="0 0 12 12" aria-hidden="true">
            <line x1="2" y1="6" x2="10" y2="6" />
          </svg>
        </button>
        <button
          className="iconbtn win-btn"
          onClick={() => winCmd('maximize')}
          title="最大化 / 还原"
          aria-label="最大化或还原"
        >
          <svg viewBox="0 0 12 12" aria-hidden="true">
            <rect x="2.5" y="2.5" width="7" height="7" />
          </svg>
        </button>
        <button
          className="iconbtn win-btn win-close"
          onClick={() => winCmd('close')}
          title="收进托盘（后台继续跑；真退出在托盘右键菜单里）"
          aria-label="收进托盘"
        >
          <svg viewBox="0 0 12 12" aria-hidden="true">
            <line x1="2.5" y1="2.5" x2="9.5" y2="9.5" />
            <line x1="9.5" y1="2.5" x2="2.5" y2="9.5" />
          </svg>
        </button>
      </div>
    </header>
  );
}

/** 模型连线徽章。**只报真实探测结果**，连不上就把原因写出来。 */
function ModelBadge({
  health,
  engine,
  onOpenSettings,
  onRefresh,
}: {
  health: ModelHealth | null;
  engine: string | null;
  onOpenSettings: () => void;
  onRefresh: () => void;
}) {
  if (!health) {
    return (
      <span className="model-badge pending" title="正在探测模型端点">
        <i className="led" />
        检测模型…
      </span>
    );
  }
  if (!health.configured) {
    return (
      <button className="model-badge mock" onClick={onOpenSettings} title="当前是演示引擎，产出是写死的脚本">
        <i className="led" />
        演示引擎 · 未接模型
      </button>
    );
  }
  if (!health.ok) {
    return (
      <button
        className="model-badge bad"
        onClick={onOpenSettings}
        title={`端点：${health.baseUrl ?? '?'}\n错误：${health.reason ?? ''}\n点这里去设置里改端点`}
      >
        <i className="led" />
        模型未连上 · {shortErr(health.reason)}
      </button>
    );
  }
  if (health.models.length === 0) {
    return (
      <button
        className="model-badge warn"
        onClick={onOpenSettings}
        title={`端点通了（${health.baseUrl}），但没有加载任何模型`}
      >
        <i className="led" />
        端点通了 · 没加载模型
      </button>
    );
  }
  // 一切正常就**什么都不画**：顶栏常驻一个"已连上 · gemma-4-E2B…"只是在
  // 占地儿，模型名在设置里、在输入框的模型选择里都看得到。出问题才吱声。
  return null;
}

function shortErr(reason: string | null): string {
  if (!reason) return '原因未知';
  const s = reason.replace(/\s+/g, ' ').trim();
  // 端点填错时原文能有一行那么长，顶栏只留最有辨识度的一截
  return s.length > 28 ? `${s.slice(0, 28)}…` : s;
}

/* ================================================================== *
 * 空状态
 * ================================================================== */

function EmptyState({ health, onOpenSettings }: { health: ModelHealth | null; onOpenSettings: () => void }) {
  const bad = health && health.configured && !health.ok;
  const empty = health && health.configured && health.ok && health.models.length === 0;
  const mock = health && !health.configured;
  // 一切正常时**什么都不画**：输入框的 placeholder 已经说了怎么用，
  // 中间再立一块「交给主助理一句话」只是重复，还把时间线挤出一片空白。
  // 只有真出问题（没连上 / 没模型 / 演示引擎）才出一张提示卡。
  if (!bad && !empty && !mock) return null;
  return (
    <div className="empty">
      <div className="warn-card">
        <strong>{mock ? '现在是演示引擎' : bad ? '模型还没连上' : '端点通了，但没加载模型'}</strong>
        <p>
          {mock
            ? '演示引擎的拆解与产出是写死的脚本，不会调用任何模型。要干真活，去设置里选一家接入方（LM Studio / Ollama / OpenAI …）。'
            : bad
              ? `当前端点 ${health?.baseUrl ?? '?'} 探测失败：${health?.reason ?? ''}`
              : `端点 ${health?.baseUrl ?? '?'} 可以访问，但里面没有已加载的模型 —— 先在 LM Studio 里加载一个。`}
        </p>
        <button onClick={onOpenSettings}>去设置里改端点</button>
      </div>
    </div>
  );
}

/* ================================================================== *
 * 交付卡片
 * ================================================================== */

function DeliverableCard({
  d,
  open,
  content,
  loading,
  speaking,
  onToggle,
  onCopy,
  onDownload,
  onSpeak,
  onOpenFile,
}: {
  d: DeliverableView;
  open: DocMode | null;
  content?: string;
  loading: boolean;
  speaking: boolean;
  onToggle: (m: DocMode) => void;
  onCopy: () => void;
  onDownload: () => void;
  onSpeak: () => void;
  /** 点文件名/「打开」→ 弹预览编辑层 */
  onOpenFile: () => void;
}) {
  return (
    <div className="deliv">
      <div className="deliv-head">
        <span className="deliv-tag">交付</span>
        <code
          className="deliv-path"
          title={`${d.path}（点击预览 / 编辑）`}
          role="button"
          tabIndex={0}
          onClick={onOpenFile}
          onKeyDown={(e) => {
            if (e.key === 'Enter' || e.key === ' ') {
              e.preventDefault();
              onOpenFile();
            }
          }}
        >
          {d.path.split(/[\\/]/).slice(-2).join('/')}
        </code>
        <span className="dim-inline">
          {d.sections} 段 · {fmtBytes(d.bytes)}
          {d.cancelled ? ' · 被中止' : ''}
        </span>
      </div>
      <div className="deliv-actions">
        <button onClick={onOpenFile}>打开 / 编辑</button>
        <button onClick={() => onToggle('doc')}>{open === 'doc' ? '收起' : '查看全文'}</button>
        <button onClick={() => onToggle('speech')}>{open === 'speech' ? '收起讲稿' : '口播讲稿'}</button>
        <button onClick={onSpeak} disabled={loading}>
          {speaking ? '停止朗读' : '朗读'}
        </button>
        <button onClick={onCopy} disabled={loading}>
          复制
        </button>
        <button onClick={onDownload} disabled={loading}>
          下载 .md
        </button>
      </div>
      {open && (
        <pre className="deliv-body">{loading || content === undefined ? '读取中…' : content || '（空）'}</pre>
      )}
    </div>
  );
}

/* ================================================================== *
 * 独立预览栏：文档 / 网页 / 代码 / 口播讲稿
 * ================================================================== */

function PreviewPane({
  view,
  content,
  loading,
  onClose,
}: {
  view: { runId: string; mode: DocMode };
  content?: string;
  loading: boolean;
  onClose: () => void;
}) {
  const text = content ?? '';
  const trimmed = text.trimStart().toLowerCase();
  const isHtml = trimmed.startsWith('<!doctype') || trimmed.startsWith('<html');
  const isCode = /(^|\n)(fn |pub fn |function |import |const |let |class |def |#include|package )/.test(text);
  return (
    <section className="preview-pane">
      <div className="preview-head">
        <div>
          <b>{view.mode === 'speech' ? '口播讲稿' : '对话产物'}</b>
          <code>{view.runId.slice(0, 14)}</code>
        </div>
        <button className="iconbtn" onClick={onClose} title="收起预览">
          ✕
        </button>
      </div>
      <div className="preview-body">
        {loading || content === undefined ? (
          <p className="ctx-empty">读取中…</p>
        ) : isHtml ? (
          <iframe title="网页预览" sandbox="" srcDoc={text} />
        ) : (
          <pre className={isCode ? 'is-code' : ''}>{text || '（空）'}</pre>
        )}
      </div>
    </section>
  );
}

/* ================================================================== *
 * 审批 / 追问 dock
 * ================================================================== */

function ActionDock({
  approvals,
  clarify,
  lastClarify,
  answer,
  answerRef,
  setAnswer,
  onDecide,
  onReply,
  assistantName,
}: {
  approvals: { id: string; title: string; detail: string; risk: string; agentId?: string; localOnly?: boolean }[];
  clarify?: ClarifySlot;
  lastClarify?: ClarifySlot;
  answer: string;
  answerRef: RefObject<HTMLTextAreaElement>;
  setAnswer: (v: string) => void;
  onDecide: (id: string, d: 'approved' | 'denied', remember?: boolean) => void;
  onReply: (id: string, text: string) => void;
  assistantName: string;
}) {
  const [remember, setRemember] = useState<Record<string, boolean>>({});
  if (approvals.length === 0 && !clarify && !lastClarify) return null;
  return (
    <div className="dock">
      {clarify && (
        <div className="dock-card ask">
          <div className="dock-head">
            <strong>{clarify.scope === 'execution' ? '执行中想确认一句' : `${assistantName}问了一句`}</strong>
            <span className="dock-badge">等你回话</span>
          </div>
          <p className="dock-q">{clarify.question}</p>
          {clarify.hint && <p className="dock-hint">{clarify.hint}</p>}
          {/* 模型没给选项时也摆两个最常用的：让人点一下就走，不用逼着打字。
              和授权弹窗的「批准/拒绝」一样，默认路径永远一眼可见。 */}
          <div className="dock-opts">
            {(clarify.options.length
              ? clarify.options
              : ['按默认继续', '今天']
            ).map((o) => (
              <button key={o} onClick={() => onReply(clarify.id, o)}>
                {o}
              </button>
            ))}
          </div>
          <div className="dock-input">
            <textarea
              ref={answerRef}
              rows={1}
              value={answer}
              onChange={(e) => setAnswer(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
                  e.preventDefault();
                  onReply(clarify.id, answer);
                }
              }}
              placeholder="一句话回答就行（不回也行，等太久它会按最合理假设开工）"
            />
            <button className="send" onClick={() => onReply(clarify.id, answer)} disabled={!answer.trim()}>
              回答
            </button>
          </div>
        </div>
      )}

      {!clarify && lastClarify && (
        <div className="dock-card done">
          <div className="dock-head">
            <strong>{lastClarify.scope === 'execution' ? '执行中问过一句' : `${assistantName}问过一句`}</strong>
            <span className="dock-badge dim">已结束</span>
          </div>
          <p className="dock-hint">
            {lastClarify.question} →{' '}
            {lastClarify.answer ? `你答：${lastClarify.answer}` : '没等到回答，它按默认假设开工了'}
          </p>
        </div>
      )}

      {approvals.map((a) => (
        <div className={`dock-card approval risk-${a.risk}`} key={a.id}>
          <div className="dock-head">
            <strong>{a.title}</strong>
            <span className={`dock-badge risk-${a.risk}`}>{riskLabel(a.risk)}</span>
          </div>
          {a.detail && <p className="dock-hint">{a.detail}</p>}
          {a.localOnly ? (
            <div className="dock-foot">
              <span className="dim-inline">
                需在运行 TokenBuddy 的本机弹窗点「确定」；远程页面、MCP、托管模式不能代批
              </span>
            </div>
          ) : (
            <div className="dock-foot">
              <span className="dim-inline">{a.agentId ?? '未知执行者'}</span>
              <div className="dock-actions">
              <label className="dock-remember" title="只允许完全相同的工具和参数；路径或命令一变仍需重新审批">
                <input
                  type="checkbox"
                  checked={Boolean(remember[a.id])}
                  onChange={(e) =>
                    setRemember((prev) => ({ ...prev, [a.id]: e.target.checked }))
                  }
                />
                始终允许同一动作
              </label>
              <button className="deny" onClick={() => onDecide(a.id, 'denied', false)}>
                拒绝
              </button>
              <button
                className="allow"
                onClick={() => onDecide(a.id, 'approved', Boolean(remember[a.id]))}
              >
                批准
              </button>
            </div>
          </div>
          )}
        </div>
      ))}
    </div>
  );
}

/* ================================================================== *
 * 右侧：把过程做成一场聊天
 *
 * 为什么不再是一摞面板：子 Agent 干活的过程本身就是**对话** —— 谁说了什么、
 * 谁接了哪张单、谁被打回，顺着时间读下来，比"子 Agent / 任务 / 工作区"三块
 * 分组表格清楚得多，也更贴合人看群聊的习惯。
 * 真正需要翻查的三件事（写盘快照、沉淀的经验、原始事件）收进底部那排小按钮，
 * 日常不占视线，出问题再点开。
 * ================================================================== */

type ChatLine =
  | { kind: 'msg'; id: string; agentId: string; text: string; ts: number; cont: boolean }
  | {
      kind: 'sys';
      id: string;
      text: string;
      ts: number;
      tone: 'info' | 'ok' | 'warn' | 'bad';
      /** 同一句话连着出现几次。只在合并后的第一条上记，渲染成 · ×N */
      repeat?: number;
    }
  | {
      kind: 'file';
      id: string;
      path: string;
      ts: number;
      sections: number;
      bytes: number;
      cancelled: boolean;
    };

/**
 * 事件流 → 聊天记录。纯函数：同一个 run 重放两遍必须给出一模一样的结果，
 * 否则切会话回来会看到两套不同的说法。
 *
 * 刻意**静默**的几类：`agent.status`（成员状态在顶栏）、`task.updated`（进度条级别的
 * 噪音）、`tool.call`（一次写文件就两帧，能把整段对话冲没）、`workspace.snapshot`
 * （工作区抽屉里有）。
 */
function chatOf(log: AppEvent[], currentRunId: string): ChatLine[] {
  const lines: ChatLine[] = [];
  const titles = new Map<string, string>();
  // 这条任务是谁在干。判定"要不要进右栏"全看它：
  // 主助理自己接的活不该在「子 Agent」面板里播报（用户原话：这跟子 Agent
  // 根本没关系，为什么要在这里输出没用的信息）。
  const owners = new Map<string, string>();
  const isSub = (id?: string) => Boolean(id && id !== 'main' && id !== 'planner');
  let prevAgent = '';
  let prevTs = 0;

  for (const e of log) {
    // 系统消息把"连续发言"切断：中间插了一条公告，下一条得重新露面
    if (e.type !== 'agent.message') prevAgent = '';

    switch (e.type) {
      case 'agent.message': {
        const text = e.payload.text.trim();
        if (!text) break;
        // 右侧是「子 Agent 工作现场」，不是聊天窗口：
        // 主助理/planner 的话一律不进这里 —— 面向用户的回答在左栏对话流里，
        // 主助理自己干活的结果也不算"子 Agent 的消息"（用户原话：
        // 右侧只放子 Agent 的，主 Agent 只保留和子 Agent 相关的派活）。
        // 派活本身由 plan.ready / task.dispatched 这些系统行呈现。
        const fromLead = e.payload.agentId === 'main' || e.payload.agentId === 'planner';
        if (fromLead) break;
        // 同一个人 90 秒内接着说，就不再重复头像和名字 —— 群聊里没人每句都自报家门
        const cont = e.payload.agentId === prevAgent && e.ts - prevTs < 90_000;
        lines.push({ kind: 'msg', id: e.id, agentId: e.payload.agentId, text, ts: e.ts, cont });
        prevAgent = e.payload.agentId;
        prevTs = e.ts;
        break;
      }

      case 'plan.ready':
        // 一句"查下天气"被拆成 1 个任务，不是协作，是仪式。
        // 只有真的并行拆开（≥2 个任务）才值得播报。
        if (e.payload.taskIds.length > 1) {
          lines.push({
            kind: 'sys',
            id: e.id,
            ts: e.ts,
            tone: 'info',
            text: `拆成 ${e.payload.taskIds.length} 个任务`,
          });
        }
        break;

      // 立卡不单独播报：紧接着的那一步派活才是有信息量的
      case 'task.created':
        titles.set(e.payload.task.id, e.payload.task.title);
        break;

      case 'task.dispatched': {
        const p = e.payload;
        owners.set(p.taskId, p.to);
        // 派给主助理 = 它自己干，没有"协作"可看，右栏不该出现这一行
        if (!isSub(p.to)) break;
        const who = agentName(p.to);
        lines.push({
          kind: 'sys',
          id: e.id,
          ts: e.ts,
          tone: 'info',
          text: `「${clip(titles.get(p.taskId) ?? '任务', 20)}」→ ${who}${
            p.attempt > 1 ? ` · 第 ${p.attempt} 次` : ''
          }`,
        });
        break;
      }

      case 'task.completed':
      case 'task.denied': {
        const p = e.payload;
        const denied = e.type === 'task.denied' || p.result.denied;
        // 主助理自己交付的活不进右栏 —— 它就是左栏那个回答本身
        if (!isSub(owners.get(p.taskId))) break;
        const score = p.score != null ? ` · ${Math.round(p.score)} 分` : '';
        lines.push({
          kind: 'sys',
          id: e.id,
          ts: e.ts,
          tone: denied ? 'warn' : 'ok',
          text: `「${clip(titles.get(p.taskId) ?? '任务', 20)}」${denied ? '已拒绝' : `交付${score}`}`,
        });
        break;
      }

      case 'task.rejected': {
        const p = e.payload;
        if (!isSub(owners.get(p.taskId))) break;
        const score = p.score != null ? ` · ${Math.round(p.score)} 分` : '';
        lines.push({
          kind: 'sys',
          id: e.id,
          ts: e.ts,
          tone: 'warn',
          text: `「${clip(titles.get(p.taskId) ?? '任务', 18)}」被打回${score} · ${clip(
            p.reason,
            30,
          )}`,
        });
        break;
      }

      case 'task.blocked':
      case 'task.failed': {
        const p = e.payload;
        if (!isSub(owners.get(p.taskId))) break;
        lines.push({
          kind: 'sys',
          id: e.id,
          ts: e.ts,
          tone: 'warn',
          text: `「${clip(titles.get(p.taskId) ?? '任务', 18)}」${e.type === 'task.blocked' ? '依赖阻塞' : '失败'} · ${clip(
            p.reason,
            30,
          )}`,
        });
        break;
      }

      case 'clarify.requested': {
        const p = e.payload;
        lines.push({
          kind: 'sys',
          id: e.id,
          ts: e.ts,
          tone: 'warn',
          text: `${agentName(p.agentId)}问：${clip(p.question, 34)}`,
        });
        break;
      }

      case 'clarify.resolved': {
        const p = e.payload;
        // 「答了空」和「没等到」是两件事，界面上不能糊成一句
        lines.push({
          kind: 'sys',
          id: e.id,
          ts: e.ts,
          tone: 'info',
          text: p.answer
            ? `你回：${clip(p.answer, 30)}`
            : p.timedOut
              ? '没等到回答，它按默认假设开工了'
              : '这句话作废了（本轮已结束）',
        });
        break;
      }

      case 'memory.saved':
        // 记忆沉淀不是「子 Agent 工作现场」里的事：它既不来自子 Agent，
        // 也不是派活/交付。放在右栏只会把真正的协作信息挤下去。
        // 想看沉淀了什么：底部「经验」抽屉 + 设置页的记忆面板。
        break;

      case 'workspace.rollback': {
        const p = e.payload;
        lines.push({
          kind: 'sys',
          id: e.id,
          ts: e.ts,
          tone: 'warn',
          text: `撤销本轮写盘 · 还原 ${p.restored.length} / 删除 ${p.dropped.length} / 撤不回 ${p.skipped.length}`,
        });
        break;
      }

      case 'deliverable.saved': {
        const p = e.payload;
        lines.push({
          kind: 'file',
          id: e.id,
          ts: e.ts,
          path: p.path,
          sections: p.sections,
          bytes: p.bytes,
          cancelled: p.cancelled,
        });
        break;
      }

      case 'run.cancelled':
        // 主助理自办的轮次被叫停，左栏输入区已经说过了；右栏是"子 Agent 现场"，
        // 没有子 Agent 参与就不该在这里留一条。
        if (![...owners.values()].some(isSub)) break;
        lines.push({
          kind: 'sys',
          id: e.id,
          ts: e.ts,
          tone: 'bad',
          text: `本轮被叫停 · ${e.payload.tasksAborted} 项没继续`,
        });
        break;

      // 意图验收：任务全绿但答非所问时，这是右栏唯一的实话。
      // skipped 不播报 —— 没判的事写进来只是噪音。
      // 没有子 Agent 参与的轮次也不播报：那就是主助理自己那句话，
      // 在右栏写「意图验收：已解决」看起来像一条审批结果。
      case 'intent.verdict': {
        const p = e.payload;
        if (p.verdict === 'skipped') break;
        if (![...owners.values()].some(isSub)) break;
        lines.push({
          kind: 'sys',
          id: e.id,
          ts: e.ts,
          tone: p.ok === false ? 'warn' : p.ok === true ? 'ok' : 'info',
          text:
            p.ok === true
              ? '意图验收：已解决'
              : p.ok === false
                ? `${p.gapTaskId ? '开始定向补做' : '还差'}：${(p.missing?.length ? p.missing : [p.reason]).join('；')}`
                : `未判定：${clip(p.reason, 60)}`,
        });
        break;
      }

      case 'error':
        lines.push({
          kind: 'sys',
          id: e.id,
          ts: e.ts,
          tone: 'bad',
          // 右栏跨轮保留，老错误不能写得像刚发生：新一轮已经跑起来了，
          // 用户看到「出错」会以为这轮又炸了。标明是上一轮的流水。
          text: `${
            currentRunId && e.correlation !== currentRunId ? '上一轮出错' : '出错'
          } · ${e.payload.code}：${clip(e.payload.message, 40)}`,
        });
        break;

      default:
        break;
    }
  }
  return mergeRepeats(lines);
}

/**
 * 同一句系统提示连着出现（一次失败既被运行时报了一次、又被终态报了一次），
 * 只留第一条，后面用 `· ×N` 记次数。
 *
 * 只合并**相邻**且文案完全一致的行：中间夹了别的事件就说明是两件事，
 * 合并会把时间线读成假的。
 */
function mergeRepeats(lines: ChatLine[]): ChatLine[] {
  const out: ChatLine[] = [];
  for (const l of lines) {
    const prev = out[out.length - 1];
    if (
      l.kind === 'sys' &&
      prev &&
      prev.kind === 'sys' &&
      prev.tone === l.tone &&
      prev.text === l.text
    ) {
      out[out.length - 1] = { ...prev, repeat: (prev.repeat ?? 1) + 1 };
      continue;
    }
    out.push(l);
  }
  return out;
}

// 头像来自岗位表（applyTeam 填充）；planner 与没有头像的子 Agent 都落默认图
const AVATAR = AGENT_AVATAR;

/** 岗位头像是图片（data/http）还是旧版本存下的文字首字。 */
function agentFace(id: string): { img?: string; text: string } {
  const v = AVATAR[id] ?? '';
  if (/^(data:image\/|https?:\/\/)/i.test(v)) return { img: v, text: '' };
  return { text: v || id.slice(0, 1) };
}

/** 右侧那一列：一条会跟着事件长出来的群聊 */
function AgentChat(props: {
  agents: Record<string, AgentView | undefined>;
  tasks: TaskView[];
  snapshots: SnapshotView[];
  rollbacks: RollbackView[];
  lessons: LessonView[];
  /** 本轮事件（审计用） */
  log: AppEvent[];
  /** 会话级事件：右侧子 Agent 面板跨轮累积，不会每问一句就换一列 */
  teamLog: AppEvent[];
  running: boolean;
  rolling: boolean;
  rollbackMsg: string | null;
  canRollback: boolean;
  onRollback: () => void;
  recallsOpen: boolean;
  recallsLoading: boolean;
  recallGroups: { runId: string; items: RecallView[] }[];
  onToggleRecalls: () => void;
  patternsOpen: boolean;
  patternsLoading: boolean;
  patterns: PatternView[] | null;
  onTogglePatterns: () => void;
  /** 点时间线里的文件 → 弹预览编辑层 */
  onOpenFile: (path: string) => void;
}) {
  const {
    agents,
    tasks,
    snapshots,
    rollbacks,
    lessons,
    log,
    teamLog,
    running,
    rolling,
    rollbackMsg,
    canRollback,
    onRollback,
    recallsOpen,
    recallsLoading,
    recallGroups,
    onToggleRecalls,
    patternsOpen,
    patternsLoading,
    patterns,
    onTogglePatterns,
    onOpenFile,
  } = props;

  const lines = useMemo(
    () => chatOf(teamLog, log[0]?.correlation ?? ''),
    [teamLog, log],
  );
  const [membersOpen, setMembersOpen] = useState(false);
  const [audit, setAudit] = useState<'none' | 'snap' | 'task' | 'know' | 'raw'>('none');
  const scroller = useRef<HTMLDivElement>(null);
  const stick = useRef(true);
  const [jump, setJump] = useState(false);

  // 只看"真的派给子 Agent 的活"。主助理自己接的单不算协作，
  // 顶栏挂个「1/1 交付」会让人以为有子 Agent 参与（用户看截图时的原话）。
  const subTasks = tasks.filter(
    (t) => Boolean(t.assignee && t.assignee !== 'main' && t.assignee !== 'planner'),
  );
  const subDone = subTasks.filter((t) => t.state === 'done').length;
  // "在忙"只认 really 在跑的两种状态。`done` 是收工后的状态，把它算在忙会让
  // 一轮跑完之后顶栏永远挂着「1 位在忙」—— 用户看到的是"说完了还在干活"。
  const busy = AGENT_ORDER.filter((id) => {
    const st = agents[id]?.state ?? 'idle';
    return st === 'thinking' || st === 'working';
  });
  const typing = busy[0];
  // 这一轮真正参与的岗位：接过活的，或者正在想/正在干。
  // 没派活就一个都不列 —— 列一排"待命"只会让人以为系统在空转。
  const engaged = AGENT_ORDER.filter((id) => {
    const st = agents[id]?.state ?? 'idle';
    return (
      subTasks.some((t) => t.assignee === id) || st === 'thinking' || st === 'working'
    );
  });
  // 一条内容都没有时不要留一条空底栏：那会在窗口底部压出一条没有理由的细线。
  // 主助理自答的普通问答同样不该有底栏 —— 「任务 1 / 经验 N / 事件 N」
  // 对一句话的回答是纯噪音（用户截图里的原话）。
  const hasFoot =
    subTasks.length > 0 || snapshots.length > 0 || recallsOpen || patternsOpen;
  const hasRaw = log.length > 0 && subTasks.length > 0;

  useEffect(() => {
    const el = scroller.current;
    if (!el) return;
    // 只有人本来就在底部才跟着滚。往上翻着读记录时被拽回底部是最恼人的
    if (stick.current) {
      el.scrollTop = el.scrollHeight;
      setJump(false);
    } else {
      setJump(true);
    }
  }, [lines.length, running, audit]);

  const onScroll = () => {
    const el = scroller.current;
    if (!el) return;
    const near = el.scrollHeight - el.scrollTop - el.clientHeight < 70;
    stick.current = near;
    setJump(!near);
  };

  // 窗口尺寸一变（拉宽、缩成抽屉、切窄窗），内容高度跟着变，旧 scrollTop 就
  // 停在半路了 —— 最后一条消息会被压在底栏底下露出半截。只在"本来就在底部"
  // 时补一次贴底；人上翻着看的时候不打扰。
  //
  // ResizeObserver 盯的是容器自己的尺寸，容器没变、里面的思考一行行加长时它不
  // 会响；内容增长还得靠 MutationObserver，否则"思考过程"一直在长、滚动条不动。
  useEffect(() => {
    const el = scroller.current;
    if (!el) return;
    const stickNow = () => {
      if (stick.current) el.scrollTop = el.scrollHeight;
    };
    stickNow();
    const ro =
      typeof ResizeObserver !== 'undefined' ? new ResizeObserver(stickNow) : null;
    ro?.observe(el);
    const mo =
      typeof MutationObserver !== 'undefined' ? new MutationObserver(stickNow) : null;
    mo?.observe(el, { childList: true, subtree: true, characterData: true });
    return () => {
      ro?.disconnect();
      mo?.disconnect();
    };
  }, []);

  const scrollToEnd = () => {
    const el = scroller.current;
    if (!el) return;
    stick.current = true;
    setJump(false);
    el.scrollTo({ top: el.scrollHeight, behavior: 'smooth' });
  };

  const toggleAudit = (k: 'snap' | 'task' | 'know' | 'raw') => setAudit((cur) => (cur === k ? 'none' : k));

  return (
    <div className="chat">
      <header className="chat-head">
        <button
          className="chat-who"
          onClick={() => setMembersOpen((v) => !v)}
          title="看这几位现在在干什么"
        >
          <i className={`chat-live${running ? ' on' : ''}`} />
          <strong>子 Agent</strong>
          <span className="chat-sub">
            {subTasks.length > 0
              ? `${subDone}/${subTasks.length} 交付`
              : busy.length > 0
                ? '正在派活'
                : '本轮没启用'}
            {busy.length > 0 ? ` · ${busy.length} 位在忙` : ''}
          </span>
          <span className="chat-caret">{membersOpen ? '▴' : '▾'}</span>
        </button>
      </header>

      {membersOpen && (
        <ul className="agents chat-members">
          {/* 只有这一轮真的接了活的岗位才出现。五个岗位全列出来"待命"，
              等于告诉用户"有一队人闲着"，其实压根没派活。 */}
          {engaged.length === 0 ? (
            <li className="agents-empty">
              这轮主助理自己处理，没有派并行任务。
            </li>
          ) : (
            engaged.map((id) => {
              const a = agents[id];
              const t = a?.taskId ? tasks.find((x) => x.id === a.taskId) : undefined;
              const st = a?.state ?? 'idle';
              return (
                <li key={id} className={`agent-row s-${st}`}>
                  <span className="dot" />
                  {agentFace(id).img ? (
                    <img className="agent-av" src={agentFace(id).img} alt="" />
                  ) : (
                    <span className="agent-av text">{agentFace(id).text}</span>
                  )}
                  <span className="name">{agentName(id)}</span>
                  <span className="st">{stateWord(st)}</span>
                  <span className="task" title={t?.title ?? a?.detail ?? ''}>
                    {t?.title ?? a?.detail ?? '—'}
                  </span>
                </li>
              );
            })
          )}
        </ul>
      )}

      <div className="chat-scroll" ref={scroller} onScroll={onScroll}>
        {lines.length === 0 && !running ? (
          <div className="chat-empty">
            还没有派发过子 Agent 任务。
          </div>
        ) : (
          lines.map((l) =>
            l.kind === 'msg' ? (
              <div className={`chat-item${l.cont ? ' cont' : ''}`} key={l.id}>
                <span className={`chat-av a-${l.agentId}`}>
                  {agentFace(l.agentId).img ? (
                    <img src={agentFace(l.agentId).img} alt="" />
                  ) : (
                    agentFace(l.agentId).text
                  )}
                </span>
                <div className="chat-main">
                  {!l.cont && (
                    <div className="chat-who-line">
                      <strong>{agentName(l.agentId)}</strong>
                      <time>{timeOf(l.ts)}</time>
                    </div>
                  )}
                  <p className="chat-bubble">{l.text}</p>
                </div>
              </div>
            ) : l.kind === 'file' ? (
              <div
                className="chat-file"
                key={l.id}
                role="button"
                tabIndex={0}
                title={`${l.path}（点击预览 / 编辑）`}
                onClick={() => onOpenFile(l.path)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault();
                    onOpenFile(l.path);
                  }
                }}
              >
                <span className="cf-ico">📄</span>
                <div className="cf-main">
                  <code title={l.path}>{l.path.split(/[\\/]/).slice(-2).join('/')}</code>
                  <span className="cf-meta">
                    {l.sections} 段 · {fmtBytes(l.bytes)}
                    {l.cancelled ? ' · 被中止' : ''}
                  </span>
                </div>
              </div>
            ) : (
              <div className={`chat-sys t-${l.tone}`} key={l.id}>
                <span>
                  {l.text}
                  {l.repeat && l.repeat > 1 ? ` · ×${l.repeat}` : ''}
                </span>
              </div>
            ),
          )
        )}

        {/* 右栏只放子 Agent 的工作现场。主助理自办时不在这里显示
            「主助理 正在拆任务」——它拆不拆、怎么拆，和子 Agent 无关。 */}
        {running && typing && typing !== 'main' && typing !== 'planner' && (
          <div className="chat-typing">
            <span className={`chat-av a-${typing}`}>
              {agentFace(typing).img ? (
                <img src={agentFace(typing).img} alt="" />
              ) : (
                agentFace(typing).text
              )}
            </span>
            <span className="dots">
              <i />
              <i />
              <i />
            </span>
            <span className="tt">{`${agentName(typing)} 正在干活`}</span>
          </div>
        )}

        {/* ---- 出问题才翻的三件事：都塞在滚动区末尾，不另开弹窗 ---- */}
        {audit === 'task' && (
          <section className="audit">
            <h3>
              任务
              <em>
                {subDone}/{subTasks.length}
              </em>
            </h3>
            <ul className="tasks">
              {subTasks.map((t) => (
                <li key={t.id} className={`task-row t-${t.state}`}>
                  <div className="task-head">
                    <span className="title" title={t.title}>
                      {t.title}
                    </span>
                    <span className="badge">{stateLabel(t)}</span>
                  </div>
                  <div className="bar">
                    <i style={{ width: `${Math.round((t.progress ?? 0) * 100)}%` }} />
                  </div>
                  <div className="task-foot">
                    <span>{t.assignee ? agentName(t.assignee) : '待指派'}</span>
                    {t.attempts > 1 && <span className="retry">试了 {t.attempts} 次</span>}
                    {t.score != null && <span className="score">{Math.round(t.score)} 分</span>}
                    {t.result?.tokensIn != null && (
                      <span
                        className="tokens"
                        title={`输入 ${(t.result.tokensIn ?? 0).toLocaleString()} / 输出 ${(
                          t.result.tokensOut ?? 0
                        ).toLocaleString()} tok`}
                      >
                        {fmtTokens((t.result.tokensIn ?? 0) + (t.result.tokensOut ?? 0))} tok
                      </span>
                    )}
                  </div>
                  {t.rejectReason && t.state !== 'done' && <p className="reason">{t.rejectReason}</p>}
                </li>
              ))}
            </ul>
          </section>
        )}

        {audit === 'snap' && (
          <section className="audit">
            <h3>
              写盘快照
              <em>{snapshots.length} 份</em>
            </h3>
            {snapshots.length === 0 ? (
              <p className="hint">这一轮还没有写盘。执行器写文件前会自动存档，所以随时能撤。</p>
            ) : (
              <ul className="snap-list">
                {snapshots
                  .slice(-6)
                  .reverse()
                  .map((s) => (
                    <li key={s.id}>
                      <span className="snap-reason">{s.reason}</span>
                      <span className="snap-paths">{s.paths.join('、')}</span>
                    </li>
                  ))}
              </ul>
            )}
            {rollbackMsg && <p className="hint">{rollbackMsg}</p>}
            {rollbacks.length > 0 && (
              <p className="hint">
                最近一次回滚：还原 {rollbacks[rollbacks.length - 1].restored}、删除{' '}
                {rollbacks[rollbacks.length - 1].dropped}、撤不回 {rollbacks[rollbacks.length - 1].skipped}
              </p>
            )}
          </section>
        )}

        {audit === 'know' && (
          <section className="audit">
            <h3>
              记住的经验
              <em>{lessons.length}</em>
            </h3>
            {lessons.length === 0 ? (
              <p className="hint">
                还没有沉淀。一轮跑完会把「走的哪个工具 / 打回卡在哪」提炼成一条经验，下一轮按相关度召回。
                答案本身不记 —— 那是这一轮的结果，不是下次能复用的做法。
              </p>
            ) : (
              <ul className="lesson-list">
                {lessons
                  .slice()
                  .reverse()
                  .map((l) => (
                    <li key={l.memoryId} title={new Date(l.ts).toLocaleString()}>
                      {l.summary}
                    </li>
                  ))}
              </ul>
            )}
            <button className="linkbtn" onClick={onToggleRecalls}>
              {recallsOpen ? '收起召回对账' : '召回对账'}
            </button>
            {recallsOpen && (
              <div className="recall-groups">
                {recallsLoading ? (
                  <p className="hint">读取中…</p>
                ) : recallGroups.length === 0 ? (
                  <p className="hint">还没有召回记录 —— 池子 ≤ 3 条时是保底注入，不进排序也不记对账。</p>
                ) : (
                  recallGroups.map((g) => (
                    <div key={g.runId} className="recall-run">
                      <div className="rr-head">
                        <code>{g.runId.slice(0, 12)}</code>
                        <span className="hint">
                          注入 {g.items.filter((x) => x.injected).length}/{g.items.length}
                        </span>
                      </div>
                      <ul className="recall-list">
                        {g.items.map((r, i) => (
                          <li key={`${r.lessonId}-${i}`} className={r.injected ? 'inj' : ''} title={r.body}>
                            <span className={`rr-reason rr-${r.reason}`}>
                              {REASON_LABEL[r.reason] ?? r.reason}
                            </span>
                            <span className="rr-score">{r.score > 0 ? r.score.toFixed(3) : '—'}</span>
                            <span className="rr-body">{clip(r.body, 40)}</span>
                          </li>
                        ))}
                      </ul>
                    </div>
                  ))
                )}
              </div>
            )}
            <button className="linkbtn" onClick={onTogglePatterns}>
              {patternsOpen ? '收起错误模式' : '错误模式'}
            </button>
            {patternsOpen && (
              <div className="pattern-groups">
                {patternsLoading ? (
                  <p className="hint">读取中…</p>
                ) : !patterns || patterns.length === 0 ? (
                  <p className="hint">还没有错误模式 —— 同一类打回出现 3 次才会沉淀，偶尔一次是噪音。</p>
                ) : (
                  <ul className="pattern-list">
                    {patterns.map((p) => (
                      <li key={p.id} title={p.body}>
                        <span className="pt-hits">{p.hits >= 1 ? `命中 ${p.hits}` : '未命中'}</span>
                        <span className="pt-body">{clip(p.body, 64)}</span>
                      </li>
                    ))}
                  </ul>
                )}
              </div>
            )}
          </section>
        )}

        {audit === 'raw' && (
          <section className="audit">
            <h3>
              原始事件
              <em>{log.length}</em>
            </h3>
            <ul className="logs">
              {log
                .slice(-80)
                .reverse()
                .map((e) => (
                  <li key={e.id} className={NOISY.has(e.type) ? 'noisy' : ''}>
                    <span className="seq">{e.seq}</span>
                    <span className="ty">{e.type}</span>
                    <span className="dt">{describe(e)}</span>
                  </li>
                ))}
            </ul>
          </section>
        )}
      </div>

      {(hasFoot || hasRaw) && (
        <footer className="chat-foot">
          {subTasks.length > 0 && (
            <button className={`chat-tab${audit === 'task' ? ' on' : ''}`} onClick={() => toggleAudit('task')}>
              任务 {subTasks.length}
            </button>
          )}
          {snapshots.length > 0 && (
            <button className={`chat-tab${audit === 'snap' ? ' on' : ''}`} onClick={() => toggleAudit('snap')}>
              快照 {snapshots.length}
            </button>
          )}
          {(lessons.length > 0 || recallsOpen || patternsOpen) && (
            <button className={`chat-tab${audit === 'know' ? ' on' : ''}`} onClick={() => toggleAudit('know')}>
              经验 {lessons.length}
            </button>
          )}
          {hasRaw && (
            <button className={`chat-tab${audit === 'raw' ? ' on' : ''}`} onClick={() => toggleAudit('raw')}>
              事件 {log.length}
            </button>
          )}
          <span className="grow" />
          {canRollback && snapshots.length > 0 && (
            <button
              className="chat-undo"
              disabled={rolling}
              onClick={onRollback}
              title="把这一轮写过的文件恢复原样"
            >
              {rolling ? '撤销中…' : '撤销写盘'}
            </button>
          )}
        </footer>
      )}

      {jump && (
        <button className="chat-jump" onClick={scrollToEnd} title="跳到最新">
          ↓
        </button>
      )}
    </div>
  );
}

/* ================================================================== *
 * 小工具
 * ================================================================== */

/**
 * 一轮的「思考过程」摘要：只收有信息量的步骤，不把每条 agent.status 都倒出来。
 * 同一句话连续出现只留一条 —— 模型会连发几条 "working"，堆在一起看不出节奏。
 */
function stepsOf(log: AppEvent[], runId?: string): string[] {
  if (!runId) return [];
  const out: string[] = [];
  // 工具 id → 它在 out 里的位置："调用 fs.read" 后面紧跟同一 id 的 failed 时，
  // 把那一行就地改成"失败 fs.read：文件不存在…"，而不是再插一行重复。
  const at = new Map<string, number>();
  for (const e of log) {
    if (e.correlation !== runId) continue;
    let text = '';
    if (e.type === 'agent.status') {
      const p = e.payload as { agentId?: string; detail?: string; state?: string };
      if (p.agentId !== 'main' && p.agentId !== 'planner') continue;
      text = p.detail?.trim() || '';
    } else if (e.type === 'tool.call') {
      const p = e.payload as {
        tool?: string;
        phase?: string;
        toolCallId?: string;
        reason?: string;
      };
      if (p.phase === 'start' && p.tool) {
        text = `调用 ${p.tool}`;
      } else if (p.phase === 'failed' && p.tool) {
        const why = (p.reason ?? '').replace(/\s+/g, ' ').trim();
        const line = why ? `失败 ${p.tool}：${clip(why, 80)}` : `失败 ${p.tool}`;
        const i = p.toolCallId ? at.get(p.toolCallId) : undefined;
        if (i !== undefined && out[i] === `调用 ${p.tool}`) {
          out[i] = line;
          continue;
        }
        text = line;
      }
    } else if (e.type === 'task.rejected') {
      const p = e.payload as { reason?: string };
      text = `打回：${clip(p.reason ?? '', 60)}`;
    } else if (e.type === 'task.denied' || e.type === 'task.blocked') {
      text = describe(e);
    } else if (e.type === 'task.failed') {
      const p = e.payload as { reason?: string };
      text = `失败：${clip(p.reason ?? '', 60)}`;
    }
    if (!text) continue;
    // "调用 1 个工具" 这种计数行没有信息量：下面就跟着一行 "运行 fs.read"。
    if (/^(调用|运行)\s*\d+\s*个工具$/.test(text)) continue;
    if (out[out.length - 1] === text) continue;
    out.push(text);
    if (e.type === 'tool.call') {
      const p = e.payload as { phase?: string; toolCallId?: string };
      if (p.phase === 'start' && p.toolCallId) at.set(p.toolCallId, out.length - 1);
    }
    if (out.length >= 40) break;
  }
  return out;
}

function timeOf(ts: number): string {
  if (!ts) return '';
  const d = new Date(ts);
  return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
}

function fmtTokens(n: number): string {
  if (n < 1000) return String(n);
  if (n < 1_000_000) return `${(n / 1000).toFixed(1)}k`;
  return `${(n / 1_000_000).toFixed(2)}M`;
}

function fmtBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

/** 同一轮可能同时从历史回执和当前任务看板拿到文件路径，按路径去重。 */
function mergeAttachments(
  first: TurnAttachment[],
  second: TurnAttachment[],
): TurnAttachment[] {
  const seen = new Set<string>();
  const out: TurnAttachment[] = [];
  for (const a of [...first, ...second]) {
    if (!a.path || seen.has(a.path)) continue;
    seen.add(a.path);
    out.push(a);
  }
  return out;
}

function attachmentName(a: TurnAttachment): string {
  return a.label?.trim() || a.path.split('/').pop() || a.path;
}

function clip(s: string, n: number): string {
  return s.length > n ? `${s.slice(0, n)}…` : s;
}

function stateWord(st: string): string {
  switch (st) {
    case 'thinking':
      return '思考中';
    case 'working':
      return '干活中';
    case 'done':
      return '完成';
    case 'error':
      return '出错';
    default:
      return '待命';
  }
}

function stateLabel(t: TaskView): string {
  switch (t.state) {
    case 'done':
      return '已交付';
    case 'rejected':
      return '打回';
    case 'failed':
      return '失败';
    case 'denied':
      return '已拒绝';
    case 'blocked':
      return '依赖阻塞';
    case 'dispatched':
      return `第 ${t.attempts} 次`;
    case 'redo':
      return '重做中';
    case 'running':
      return '执行中';
    case 'review':
      return '验收中';
    // planning 的任务还没轮到它：依赖没做完。直接显示英文会让人以为出错了
    case 'planning':
      return '等依赖';
    case 'created':
      return '待派';
    default:
      return t.state;
  }
}

/** 风险等级的人话。直接显示 `local_write` 等于没告诉用户它在问什么 */
function riskLabel(risk: string): string {
  switch (risk) {
    case 'local_write':
      return '写本地';
    case 'external_side_effect':
      return '对外生效';
    default:
      return '只读';
  }
}

function describe(e: AppEvent): string {
  switch (e.type) {
    case 'task.created':
      return `「${e.payload.task.title}」-> ${e.payload.task.assignee ?? '待指派'}`;
    case 'task.dispatched':
      return `-> ${e.payload.to} #${e.payload.attempt}`;
    case 'task.denied':
      return `已拒绝 · ${clip(e.payload.result.summary, 30)}`;
    case 'task.blocked':
      return `依赖阻塞 · ${clip(e.payload.reason, 30)}`;
    case 'task.completed':
      if (e.payload.result.denied) return '已拒绝';
      return `${Math.round(e.payload.score ?? 0)} 分 · ${e.payload.durationMs}ms`;
    case 'task.rejected':
      return `${Math.round(e.payload.score ?? 0)} 分 · ${e.payload.reason.slice(0, 30)}`;
    case 'task.failed':
      return `失败 · ${e.payload.reason.slice(0, 30)}`;
    case 'agent.status':
      return `${e.payload.agentId} -> ${e.payload.state}`;
    case 'run.started':
      return '开始理解任务';
    case 'task.updated':
      return `${Math.round((e.payload.progress ?? 0) * 100)}%`;
    case 'agent.message':
      return e.payload.text.slice(0, 34);
    case 'tool.call':
      return `${e.payload.tool} ${e.payload.phase}`;
    case 'approval.requested':
      return `⏸ ${e.payload.title}`;
    case 'approval.resolved':
      return `${
        { approved: '批准', denied: '拒绝', expired: '过期', cancelled: '本轮中止' }[
          e.payload.decision
        ] ?? e.payload.decision
      } by ${e.payload.by}`;
    case 'plan.ready':
      return `${e.payload.taskIds.length} 个任务 / ${e.payload.edges.length} 条边`;
    case 'memory.saved':
      return e.payload.summary.slice(0, 34);
    case 'workspace.snapshot':
      return `${e.payload.reason} · ${e.payload.paths.length} 个文件`;
    case 'workspace.rollback':
      return `还原 ${e.payload.restored.length} / 删除 ${e.payload.dropped.length}`;
    case 'clarify.requested':
      return `❓ ${e.payload.question.slice(0, 30)}`;
    case 'clarify.resolved':
      return e.payload.answer ? `答：${e.payload.answer.slice(0, 26)}` : '（没等到回答）';
    case 'run.cancelled':
      return `⏹ 中止：${e.payload.tasksDone} 完成 / ${e.payload.tasksAborted} 没继续`;
    case 'deliverable.saved':
      return `📄 ${e.payload.path}（${e.payload.sections} 段）`;
    case 'intent.verdict':
      return e.payload.ok === false
        ? `还差：${(e.payload.missing?.[0] ?? e.payload.reason).slice(0, 30)}`
        : `意图验收：${e.payload.verdict}`;
    case 'error':
      return `${e.payload.code}: ${e.payload.message.slice(0, 30)}`;
    default:
      return '';
  }
}

export type { ThemeMode };
