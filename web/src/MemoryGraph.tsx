/**
 * 记忆星图：把散在四个库里的记忆画成一张关系图。
 *
 * 节点来自：
 * - 助手档案里的「关于你的记忆」（persona.json）
 * - 长期事实 facts（环境 / 项目）
 * - L1 经验 lessons
 * - L2 技能 skills
 * - L3 错误模式 patterns
 *
 * 边不是"模型觉得相关"，而是**字面共现**：中文按二元字组、英文按单词，
 * Jaccard 过阈值才连。这样这张图可解释 —— 点开一条能看见它和谁共享了
 * 哪些词，而不是一张看着热闹、实际靠猜的图。
 *
 * 布局是确定性的弹簧模型（不用随机数）：同一份记忆每次打开位置一致，
 * 用户才能靠位置记住"那条在左上"。
 */
import { useEffect, useMemo, useRef, useState } from 'react';
import { fetchPersona } from './Persona';

type Kind =
  | 'persona'
  | 'preference'
  | 'env'
  | 'project'
  | 'lesson'
  | 'skill'
  | 'pattern'
  | 'tool';

/** 边的来源。显式引用 > 工具调用 > 字面共现 > 同类兜底。 */
type EdgeKind = 'explicit' | 'tool' | 'token' | 'kind';

interface Node {
  id: string;
  kind: Kind;
  text: string;
  title: string;
  /** 这条从哪个文件/表来的：点开要能回答"这信息可信吗、多久没更新了" */
  source: string;
  updatedAt?: number;
  /** 只有工具节点有：`[[tool:weather.today]]` 指向的名字 */
  toolName?: string;
  aliases?: string[];
}

interface Edge {
  a: string;
  b: string;
  weight: number;
  shared: string[];
  kind: EdgeKind;
}

interface Placed {
  node: Node;
  x: number;
  y: number;
  z: number;
  r: number;
}

const KIND_LABEL: Record<Kind, string> = {
  persona: '关于你',
  preference: '偏好',
  env: '环境事实',
  project: '项目事实',
  lesson: '经验',
  skill: '技能',
  pattern: '错误模式',
  tool: '工具',
};

const KIND_COLOR: Record<Kind, string> = {
  persona: '#e2915b',
  preference: '#8f8ce8',
  env: '#dcae62',
  project: '#6cbb90',
  lesson: '#c9a227',
  skill: '#b4551f',
  pattern: '#e0796a',
  tool: '#6aa6d8',
};

const EDGE_LABEL: Record<EdgeKind, string> = {
  explicit: '显式引用',
  tool: '工具',
  token: '字面共现',
  kind: '同类近邻',
};

/** 时间戳统一成"几天前"。库里有 ms，也有秒，别混着算。 */
function fmtAge(ts?: number): string {
  if (!ts || !Number.isFinite(ts)) return '时间未知';
  const ms = ts < 1_000_000_000_000 ? ts * 1000 : ts;
  const days = Math.floor((Date.now() - ms) / 86_400_000);
  if (days <= 0) return '今天更新';
  if (days === 1) return '昨天更新';
  if (days < 30) return `${days} 天前`;
  if (days < 365) return `${Math.floor(days / 30)} 个月前`;
  return `${Math.floor(days / 365)} 年前`;
}

function isStale(ts?: number): boolean {
  if (!ts || !Number.isFinite(ts)) return false;
  const ms = ts < 1_000_000_000_000 ? ts * 1000 : ts;
  return Date.now() - ms > 60 * 86_400_000;
}

const STOP = new Set([
  '的', '了', '是', '我', '你', '他', '她', '在', '有', '和', '就', '不', '也', '都',
  '要', '会', '把', '被', '这', '那', '个', '一', '上', '下', '中', '对', '给', '让',
  '而', '或', '与', '到', '从', '为', '以', '及', '其', '之', '很', '还', '又', '能',
  '吗', '呢', '吧', '啊', '着', '过', '得', '地', '用', '做', '写', '说', '看',
]);

function tokens(text: string): Set<string> {
  const out = new Set<string>();
  const chunks = text.toLowerCase().match(/[\u4e00-\u9fff]+|[a-z0-9_]+/g) ?? [];
  for (const chunk of chunks) {
    if (/^[a-z0-9_]+$/.test(chunk)) {
      if (chunk.length >= 3) out.add(chunk);
      continue;
    }
    for (let i = 0; i + 1 < chunk.length; i += 1) {
      const bi = chunk.slice(i, i + 2);
      if (STOP.has(bi[0]) && STOP.has(bi[1])) continue;
      out.add(bi);
    }
  }
  return out;
}

function jaccard(a: Set<string>, b: Set<string>): { score: number; shared: string[] } {
  if (a.size === 0 || b.size === 0) return { score: 0, shared: [] };
  let inter = 0;
  const shared: string[] = [];
  for (const t of a) {
    if (b.has(t)) {
      inter += 1;
      if (shared.length < 6) shared.push(t);
    }
  }
  return { score: inter / (a.size + b.size - inter), shared };
}

async function getJson<T>(url: string): Promise<T> {
  const r = await fetch(url);
  const body = (await r.json().catch(() => null)) as unknown;
  if (!r.ok) throw new Error((body as { error?: string } | null)?.error ?? `HTTP ${r.status}`);
  return body as T;
}

async function loadNodes(): Promise<Node[]> {
  const [persona, memories, lessons, skills, patterns, catalog] = await Promise.all([
    fetchPersona(),
    getJson<{ memories: { id: string; kind: string; text: string; createdAt?: number }[] }>(
      '/api/memories?limit=60&all=1',
    ),
    getJson<{ lessons: { id: string; body: string; created_at?: number }[] }>('/api/lessons'),
    getJson<{
      skills: { id: string; title: string; body: string; created_at?: number; status?: string }[];
    }>('/api/skills'),
    getJson<{ patterns: { id: string; title: string; body: string; created_at?: number }[] }>(
      '/api/patterns',
    ),
    getJson<{
      tools: { name: string; label: string; risk: string; note: string; aliases?: string[] }[];
    }>('/api/tools'),
  ]);

  const out: Node[] = [];
  for (const m of persona.memories ?? []) {
    const raw = (m as { kind?: string }).kind ?? 'about';
    const kind: Kind =
      raw === 'env'
        ? 'env'
        : raw === 'project'
          ? 'project'
          : raw === 'lesson'
            ? 'lesson'
            : raw === 'trap'
              ? 'pattern'
              : 'persona';
    out.push({
      id: `persona:${m.id}`,
      kind,
      text: m.text,
      title: m.text.length > 28 ? `${m.text.slice(0, 28)}…` : m.text,
      source: '助手档案 data/persona.json',
      updatedAt: (m as { createdAt?: number }).createdAt,
    });
  }
  for (const m of memories.memories ?? []) {
    const kind: Kind = m.kind === 'project' ? 'project' : m.kind === 'preference' ? 'preference' : 'env';
    out.push({
      id: `${kind}:${m.id}`,
      kind,
      text: m.text,
      title: m.text.length > 28 ? `${m.text.slice(0, 28)}…` : m.text,
      source: '长期记忆（SQLite facts）',
      updatedAt: m.createdAt,
    });
  }
  for (const l of lessons.lessons ?? []) {
    out.push({
      id: `lesson:${l.id}`,
      kind: 'lesson',
      text: l.body,
      title: l.body.length > 30 ? `${l.body.slice(0, 30)}…` : l.body,
      source: '经验库（SQLite lessons）',
      updatedAt: l.created_at,
    });
  }
  for (const s of skills.skills ?? []) {
    // 归档技能不该继续出现在星图上：它不是"现在还会用的关系"。
    if (s.status === 'archived') continue;
    out.push({
      id: `skill:${s.id}`,
      kind: 'skill',
      text: `${s.title}\n${s.body}`,
      title: s.title.length > 28 ? `${s.title.slice(0, 28)}…` : s.title,
      source: '技能库（SQLite skills）',
      updatedAt: s.created_at,
    });
  }
  for (const p of patterns.patterns ?? []) {
    out.push({
      id: `pattern:${p.id}`,
      kind: 'pattern',
      text: `${p.title}\n${p.body}`,
      title: p.title.length > 28 ? `${p.title.slice(0, 28)}…` : p.title,
      source: '错误模式库（SQLite patterns）',
      updatedAt: p.created_at,
    });
  }
  // 工具也是记忆的一等公民：技能正文写 `[[tool:weather.today]]`，
  // 或者在正文里直接提"天气"，都该连到这条工具文档，而不是只连到另一条经验。
  for (const t of catalog.tools ?? []) {
    out.push({
      id: `tool:${t.name}`,
      kind: 'tool',
      toolName: t.name,
      aliases: t.aliases?.length ? t.aliases : [t.label],
      text: `${t.name} · ${t.label}\n${t.note}\n风险：${t.risk}\n别名：${(t.aliases ?? [t.label]).join('、')}`,
      title: `${t.label} · ${t.name}`,
      source: '工具目录（内置 TOOL_CATALOG）',
    });
  }
  return out;
}

function buildEdges(nodes: Node[]): Edge[] {
  const toks = new Map(nodes.map((n) => [n.id, tokens(`${n.title} ${n.text}`)]));
  const byId = new Map(nodes.map((n) => [n.id, n]));
  const byTitle = new Map(nodes.map((n) => [n.title.toLowerCase(), n]));
  const edges = new Map<string, Edge>();
  const pairKey = (a: string, b: string) => (a < b ? `${a}\u0000${b}` : `${b}\u0000${a}`);
  const addEdge = (a: string, b: string, weight: number, kind: EdgeKind, shared: string[]) => {
    if (a === b) return;
    const key = pairKey(a, b);
    const old = edges.get(key);
    if (old && old.weight >= weight) return;
    edges.set(key, { a, b, weight, kind, shared });
  };
  const resolve = (raw: string): Node | undefined => {
    const clean = raw.trim();
    if (!clean) return undefined;
    const lower = clean.toLowerCase();
    const exact =
      byId.get(clean) ??
      byId.get(`tool:${clean}`) ??
      byId.get(`skill:${clean}`) ??
      byId.get(`env:${clean}`) ??
      byId.get(`persona:${clean}`);
    if (exact) return exact;
    const title = byTitle.get(lower);
    if (title) return title;
    if (clean.length < 2) return undefined;
    // 语义别名：技能里写 [[用户位置]]，指向"常住地/IP 定位"那条环境事实。
    // 人写的名字不必等于数据库里的整句。
    if (['用户位置', '我的位置', '当前位置'].includes(lower)) {
      return nodes.find((n) => n.kind === 'env' && /常住地|常驻|IP 定位/.test(n.text));
    }
    return nodes.find((n) => n.title.toLowerCase().includes(lower));
  };

  // 1) 显式引用：技能/经验正文里的 [[标题]] / [[tool:weather.today]]。
  //    这是人写下的关系，权重最高，也不参与"每点最多三条"的裁剪。
  const refRe = /\[\[([^\[\]]{1,160})\]\]/g;
  for (const n of nodes) {
    for (const m of n.text.matchAll(refRe)) {
      const target = resolve(m[1]);
      if (target) addEdge(n.id, target.id, 0.98, 'explicit', [`[[${m[1]}]]`]);
    }
  }

  // 2) 工具引用：正文提到工具名或别名（"天气""搜索"）就连到工具文档。
  //    这样历史技能不必逐条补 `[[tool:...]]`，也能被星图串起来。
  for (const n of nodes) {
    if (n.kind !== 'tool' || !n.toolName) continue;
    const keys = [n.toolName, ...(n.aliases ?? [])].filter((k) => k.length >= 2);
    for (const other of nodes) {
      if (other.id === n.id) continue;
      const hay = `${other.title} ${other.text}`.toLowerCase();
      const hits = keys.filter((k) => hay.includes(k.toLowerCase())).slice(0, 4);
      if (hits.length) addEdge(other.id, n.id, 0.86, 'tool', hits);
    }
  }

  // 3) 字面共现：中文按二元字组、英文按单词，Jaccard 过阈值才连。
  const candidates: Edge[] = [];
  for (let i = 0; i < nodes.length; i += 1) {
    for (let j = i + 1; j < nodes.length; j += 1) {
      const a = nodes[i];
      const b = nodes[j];
      if (edges.has(pairKey(a.id, b.id))) continue;
      const { score, shared } = jaccard(toks.get(a.id)!, toks.get(b.id)!);
      // 0.08 在真实短句上才连得出来；再低就会凭停用词乱连。
      if (score >= 0.08) candidates.push({ a: a.id, b: b.id, weight: score, shared, kind: 'token' });
    }
  }
  candidates.sort((x, y) => y.weight - x.weight);
  const degree = new Map<string, number>();
  for (const e of edges.values()) {
    degree.set(e.a, (degree.get(e.a) ?? 0) + 1);
    degree.set(e.b, (degree.get(e.b) ?? 0) + 1);
  }
  // 共现边只做补充，不让一个节点被七八条弱边拖成毛球。
  for (const e of candidates) {
    if ((degree.get(e.a) ?? 0) >= 3 || (degree.get(e.b) ?? 0) >= 3) continue;
    edges.set(pairKey(e.a, e.b), e);
    degree.set(e.a, (degree.get(e.a) ?? 0) + 1);
    degree.set(e.b, (degree.get(e.b) ?? 0) + 1);
  }

  // 4) 兜底：完全没连上的非工具节点按"同类最近"接一条边，免得孤点漂着。
  for (const n of nodes) {
    if (n.kind === 'tool' || (degree.get(n.id) ?? 0) > 0) continue;
    let best: { id: string; score: number; shared: string[]; rank: number } | null = null;
    for (const other of nodes) {
      if (other.id === n.id) continue;
      const { score, shared } = jaccard(toks.get(n.id)!, toks.get(other.id)!);
      const rank = score + (other.kind === n.kind ? 0.5 : 0);
      if (!best || rank > best.rank) best = { id: other.id, score, shared, rank };
    }
    if (!best) continue;
    const target = byId.get(best.id);
    if (!target) continue;
    addEdge(n.id, target.id, Math.max(0.12, best.score), 'kind', best.shared);
    degree.set(n.id, (degree.get(n.id) ?? 0) + 1);
    degree.set(target.id, (degree.get(target.id) ?? 0) + 1);
  }
  return [...edges.values()];
}

/**
 * 3D 星图布局：Fibonacci 球面，节点铺在一颗球的外壳上。
 * 用确定性索引而不是随机数 —— 同一份记忆每次打开位置一致，人能靠位置记。
 * 2D 弹簧布局会得到一张"摊平的网"；这里要的是能转起来的星图。
 */
function layout(nodes: Node[], edges: Edge[]): Placed[] {
  const n = nodes.length;
  if (n === 0) return [];
  const deg = new Map<string, number>();
  for (const e of edges) {
    deg.set(e.a, (deg.get(e.a) ?? 0) + 1);
    deg.set(e.b, (deg.get(e.b) ?? 0) + 1);
  }
  const golden = Math.PI * (1 + Math.sqrt(5));
  return nodes.map((node, i) => {
    const t = (i + 0.5) / n;
    const phi = Math.acos(Math.max(-1, Math.min(1, 1 - 2 * t)));
    const theta = golden * i;
    const ring = 218 + (i % 4) * 14;
    const d = deg.get(node.id) ?? 0;
    return {
      node,
      x: 500 + ring * Math.sin(phi) * Math.cos(theta),
      y: 350 + ring * Math.sin(phi) * Math.sin(theta),
      z: ring * Math.cos(phi),
      r: 5 + Math.min(d, 6) * 1.7 + (node.kind === 'skill' ? 3 : 0),
    };
  });
}

/** 3D -> 2D：先绕 Y 转（左右），再绕 X 转（俯仰），最后做一点透视。 */
function projectPoint(
  p: Placed,
  yaw: number,
  pitch: number,
  zoom: number,
  pan: { x: number; y: number },
): { x: number; y: number; scale: number; depth: number } {
  const yr = (yaw * Math.PI) / 180;
  const xr = (pitch * Math.PI) / 180;
  const x0 = p.x - 500;
  const y0 = p.y - 350;
  const z0 = p.z;
  // rotate Y
  const x1 = x0 * Math.cos(yr) + z0 * Math.sin(yr);
  const z1 = -x0 * Math.sin(yr) + z0 * Math.cos(yr);
  // rotate X
  const y1 = y0 * Math.cos(xr) - z1 * Math.sin(xr);
  const z2 = y0 * Math.sin(xr) + z1 * Math.cos(xr);
  const perspective = 980 / (980 + z2);
  return {
    x: 500 + pan.x + x1 * perspective * zoom,
    y: 350 + pan.y + y1 * perspective * zoom,
    scale: perspective * zoom,
    depth: z2,
  };
}

export function MemoryGraph({ reloadToken = 0 }: { reloadToken?: number }) {
  const [nodes, setNodes] = useState<Node[]>([]);
  const [edges, setEdges] = useState<Edge[]>([]);
  const [selected, setSelected] = useState<Node | null>(null);
  const [err, setErr] = useState('');
  const [busy, setBusy] = useState(false);
  const [zoom, setZoom] = useState(1);
  const [pan, setPan] = useState({ x: 0, y: 0 });
  const [yaw, setYaw] = useState(0);
  const [pitch, setPitch] = useState(0);
  const [filter, setFilter] = useState<Kind | 'all'>('all');
  const [query, setQuery] = useState('');
  const dragRef = useRef<{
    mode: 'rotate' | 'pan';
    x: number;
    y: number;
    yaw: number;
    pitch: number;
    panX: number;
    panY: number;
    captured: boolean;
  } | null>(null);
  // 从节点上起手也能转球；拖过一段距离就把松手后的 click 吞掉，免得误选中。
  const suppressClickRef = useRef(false);
  const svgRef = useRef<SVGSVGElement | null>(null);
  // 默认收起：星图是"想看一眼关系"时才打开的视图，不该一进设置就占满
  // 整个滚动区（真机上它把下面的 Obsidian / 技能设置全挤出了视口）。
  const [open, setOpen] = useState(false);
  const [lastLoaded, setLastLoaded] = useState<number | null>(null);

  useEffect(() => {
    let alive = true;
    const load = () => {
      setBusy(true);
      setErr('');
      void loadNodes()
        .then((ns) => {
          if (!alive) return;
          setNodes(ns);
          setEdges(buildEdges(ns));
          setLastLoaded(Date.now());
        })
        .catch((e) => alive && setErr(String((e as Error)?.message ?? e)))
        .finally(() => alive && setBusy(false));
    };
    load();
    // 开着的时候每分钟重读一次：新记的经验/改过的技能不用关设置页才出现。
    const timer = open ? window.setInterval(load, 60_000) : null;
    return () => {
      alive = false;
      if (timer) window.clearInterval(timer);
    };
  }, [reloadToken, open]);

  const placed = useMemo(() => layout(nodes, edges), [nodes, edges]);
  const projected = useMemo(
    () =>
      new Map(
        placed.map((p) => [p.node.id, { ...p, ...projectPoint(p, yaw, pitch, zoom, pan) }]),
      ),
    [placed, yaw, pitch, zoom, pan],
  );
  // 没选中时只给最"重"的几个节点挂标签。37 个标签全铺在球面上，
  // 中间会糊成一团，反而没人看得清 —— 其余靠悬停 tooltip 和搜索。
  const labelTop = useMemo(
    () =>
      new Set(
        [...placed]
          .sort((a, b) => b.r - a.r)
          .slice(0, 6)
          .map((p) => p.node.id),
      ),
    [placed],
  );

  // 滚轮缩放必须用原生 non-passive 监听：React 的 onWheel 在 Chrome 里
  // 常被当成 passive，`preventDefault()` 拦不住页面跟着滚。
  useEffect(() => {
    const el = svgRef.current;
    if (!open || !el) return;
    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      const step = e.deltaY > 0 ? -0.1 : 0.1;
      setZoom((z) => Math.max(0.6, Math.min(2.4, z + step)));
    };
    el.addEventListener('wheel', onWheel, { passive: false });
    return () => el.removeEventListener('wheel', onWheel);
  }, [open]);

  const neighbors = useMemo(() => {
    if (!selected) return new Set<string>();
    const set = new Set<string>();
    for (const e of edges) {
      if (e.a === selected.id) set.add(e.b);
      if (e.b === selected.id) set.add(e.a);
    }
    return set;
  }, [selected, edges]);

  const counts = useMemo(() => {
    const out = new Map<Kind, number>();
    for (const n of nodes) out.set(n.kind, (out.get(n.kind) ?? 0) + 1);
    return out;
  }, [nodes]);

  const visible = useMemo(() => {
    const q = query.trim().toLowerCase();
    return nodes.filter((n) => {
      if (filter !== 'all' && n.kind !== filter) return false;
      if (!q) return true;
      return `${n.title} ${n.text}`.toLowerCase().includes(q);
    });
  }, [nodes, filter, query]);

  const visibleIds = useMemo(() => new Set(visible.map((n) => n.id)), [visible]);
  const detailEdges = useMemo(() => {
    if (!selected) return [];
    return edges
      .filter((e) => e.a === selected.id || e.b === selected.id)
      .sort((a, b) => b.weight - a.weight)
      .slice(0, 6)
      .map((e) => ({
        edge: e,
        other: nodes.find((n) => n.id === (e.a === selected.id ? e.b : e.a)),
      }));
  }, [selected, edges, nodes]);
  const resetView = () => {
    setZoom(1);
    setPan({ x: 0, y: 0 });
    setYaw(0);
    setPitch(0);
  };

  return (
    <section className="memgraph">
      <div className="memgraph-head">
        <div>
          <h3>记忆星图</h3>
          <p className="memgraph-note">
            {nodes.length} 个节点 · {edges.length} 条边（[[引用]] / 工具 / 字面共现 / 同类近邻）。
            {lastLoaded
              ? ` 数据读取于 ${new Date(lastLoaded).toLocaleTimeString('zh-CN', { hour12: false })}，打开时每分钟自动重读。`
              : ''}
            {open ? '左键拖动旋转 · 右键拖动平移 · 滚轮缩放；点节点看来源与邻居。' : '点「展开」看关系图。'}
          </p>
        </div>
        <div className="memgraph-zoom">
          {open && (
            <>
              <button onClick={() => setZoom((z) => Math.max(0.6, z - 0.15))}>−</button>
              <span>{Math.round(zoom * 100)}%</span>
              <button onClick={() => setZoom((z) => Math.min(2.4, z + 0.15))}>+</button>
              <button
                title="立刻重读记忆库，不等下一分钟"
                onClick={() => {
                  setBusy(true);
                  void loadNodes()
                    .then((ns) => {
                      setNodes(ns);
                      setEdges(buildEdges(ns));
                      setLastLoaded(Date.now());
                    })
                    .catch((e) => setErr(String((e as Error)?.message ?? e)))
                    .finally(() => setBusy(false));
                }}
              >
                刷新
              </button>
              <button title="回到初始视角" onClick={resetView}>
                重置
              </button>
            </>
          )}
          <button className="memgraph-toggle" onClick={() => setOpen((v) => !v)}>
            {open ? '收起' : '展开'}
          </button>
        </div>
      </div>
      {err && <p className="files-err">{err}</p>}
      {busy && nodes.length === 0 && <p className="files-empty">正在把记忆摊开…</p>}

      {open && (
        <>
          <div className="memgraph-find">
            <input
              value={query}
              placeholder="搜一条记忆：路径、工具、踩过的坑…"
              onChange={(e) => setQuery(e.target.value)}
            />
            {query && (
              <button className="memgraph-clear" onClick={() => setQuery('')}>
                清空
              </button>
            )}
            <span className="memgraph-match">
              {query || filter !== 'all' ? `${visible.length} 条命中` : '点分类筛选'}
            </span>
          </div>
          {query.trim() && visible.length > 0 && (
            <ul className="memgraph-results">
              {visible.slice(0, 8).map((n) => (
                <li key={n.id}>
                  <button onClick={() => setSelected(n)}>
                    <i style={{ background: KIND_COLOR[n.kind] }} />
                    <span className="memgraph-result-kind">{KIND_LABEL[n.kind]}</span>
                    <span>{n.text}</span>
                  </button>
                </li>
              ))}
            </ul>
          )}
        </>
      )}

      {open && (
        <div className="memgraph-stage">
        <div className="memgraph-hint">左键旋转 · 右键平移 · 滚轮缩放</div>
        <div className="memgraph-3d">3D</div>
        <svg
          ref={svgRef}
          viewBox="0 0 1000 700"
          role="img"
          aria-label="记忆关系图"
          className="memgraph-svg"
          onPointerDown={(e) => {
            e.preventDefault();
            suppressClickRef.current = false;
            dragRef.current = {
              mode: e.button === 2 ? 'pan' : 'rotate',
              x: e.clientX,
              y: e.clientY,
              yaw,
              pitch,
              panX: pan.x,
              panY: pan.y,
              captured: false,
            };
          }}
          onPointerMove={(e) => {
            const d = dragRef.current;
            if (!d) return;
            const dx = e.clientX - d.x;
            const dy = e.clientY - d.y;
            if (Math.abs(dx) + Math.abs(dy) > 5) {
              suppressClickRef.current = true;
              // 先别抢指针：没拖动时让 click 落在节点上，点节点才能看原文。
              // 一旦真的开始拖，再捕获，光标滑出图也不断线。
              if (!d.captured) {
                d.captured = true;
                e.currentTarget.setPointerCapture(e.pointerId);
              }
            }
            if (d.mode === 'pan') {
              setPan({ x: d.panX + dx, y: d.panY + dy });
            } else {
              setYaw(d.yaw + dx * 0.55);
              setPitch(Math.max(-82, Math.min(82, d.pitch - dy * 0.45)));
            }
          }}
          onPointerUp={() => {
            dragRef.current = null;
          }}
          onPointerCancel={() => {
            dragRef.current = null;
          }}
          onContextMenu={(e) => e.preventDefault()}
        >
          <defs>
            <radialGradient id="mg-bg" cx="50%" cy="45%" r="65%">
              <stop offset="0%" stopColor="#1a1612" />
              <stop offset="100%" stopColor="#0e0c0a" />
            </radialGradient>
            <filter id="mg-glow" x="-60%" y="-60%" width="220%" height="220%">
              <feGaussianBlur stdDeviation="4" result="b" />
              <feMerge>
                <feMergeNode in="b" />
                <feMergeNode in="SourceGraphic" />
              </feMerge>
            </filter>
          </defs>
          <rect width="1000" height="700" fill="url(#mg-bg)" rx="16" />
          {edges.map((e) => {
            const a = projected.get(e.a);
            const b = projected.get(e.b);
            if (!a || !b) return null;
            if (!visibleIds.has(e.a) || !visibleIds.has(e.b)) return null;
            const hot = selected && (e.a === selected.id || e.b === selected.id);
            const back = (a.scale + b.scale) / 2 < 0.9;
            const tone =
              e.kind === 'explicit'
                ? '#e2a267'
                : e.kind === 'tool'
                  ? '#6aa6d8'
                  : e.kind === 'kind'
                    ? '#6f6254'
                    : '#5a4a3a';
            return (
              <line
                key={`${e.a}-${e.b}`}
                x1={a.x}
                y1={a.y}
                x2={b.x}
                y2={b.y}
                stroke={hot ? '#f0b27a' : tone}
                strokeWidth={(hot ? 1.7 : 0.7 + e.weight * 2) * ((a.scale + b.scale) / 2)}
                strokeDasharray={e.kind === 'tool' ? '5 4' : e.kind === 'kind' ? '2 5' : undefined}
                opacity={selected ? (hot ? 0.95 : 0.2) : back ? 0.25 : 0.62}
              />
            );
          })}
          {[...placed]
            .sort(
              (a, b) =>
                (projected.get(b.node.id)?.depth ?? 0) - (projected.get(a.node.id)?.depth ?? 0),
            )
            .map((p) => {
              if (!visibleIds.has(p.node.id)) return null;
              const q = projected.get(p.node.id);
              if (!q) return null;
              const lit = !selected || selected.id === p.node.id || neighbors.has(p.node.id);
              const front = q.scale > 0.92;
              const showLabel = selected
                ? selected.id === p.node.id || (neighbors.has(p.node.id) && front)
                : labelTop.has(p.node.id) && front;
              return (
                <g
                  key={p.node.id}
                  transform={`translate(${q.x} ${q.y}) scale(${Math.max(0.55, q.scale)})`}
                  opacity={lit ? Math.min(1, 0.32 + q.scale * 0.62) : 0.25}
                  onClick={() => {
                    if (suppressClickRef.current) {
                      suppressClickRef.current = false;
                      return;
                    }
                    setSelected(p.node);
                  }}
                  className="memgraph-node"
                >
                  <title>{p.node.title}</title>
                  <circle r={p.r + 3} fill={KIND_COLOR[p.node.kind]} opacity={0.16} />
                  <circle
                    r={p.r}
                    fill={KIND_COLOR[p.node.kind]}
                    filter={lit && front ? 'url(#mg-glow)' : undefined}
                    stroke={selected?.id === p.node.id ? '#fff' : 'transparent'}
                    strokeWidth={1.7}
                  />
                  {showLabel && (
                    <text
                      x={q.x > 500 ? p.r + 7 : -(p.r + 7)}
                      y={4}
                      textAnchor={q.x > 500 ? 'start' : 'end'}
                      fontSize={13}
                      fill="#e6ddd2"
                      className="memgraph-label"
                    >
                      {p.node.title.length > 11 ? `${p.node.title.slice(0, 11)}…` : p.node.title}
                    </text>
                  )}
                </g>
              );
            })}
        </svg>
        </div>
      )}

      {open && selected && (
        <div className="memgraph-detail">
          <div className="memgraph-detail-head">
            <span className="memgraph-badge" style={{ borderColor: KIND_COLOR[selected.kind] }}>
              {KIND_LABEL[selected.kind]}
            </span>
            <button onClick={() => setSelected(null)}>收起</button>
          </div>
          <p>{selected.text}</p>
          <div className="memgraph-meta">
            <span>来源：{selected.source}</span>
            {selected.kind === 'tool' ? (
              <span>定义：随应用版本内置，不走长期记忆的过期判断</span>
            ) : (
              <span className={isStale(selected.updatedAt) ? 'stale' : ''}>
                更新：{fmtAge(selected.updatedAt)}
                {isStale(selected.updatedAt) ? ' · 可能过时，建议复核' : ''}
              </span>
            )}
          </div>
          {detailEdges.some((d) => d.edge.kind === 'explicit' || d.edge.kind === 'tool') && (
            <div className="memgraph-inline">
              <b>内联的相关笔记</b>
              {detailEdges
                .filter((d) => (d.edge.kind === 'explicit' || d.edge.kind === 'tool') && d.other)
                .slice(0, 3)
                .map(({ edge, other }) => (
                  <article key={`inline-${other!.id}`}>
                    <header>
                      <span className="memgraph-badge" style={{ borderColor: KIND_COLOR[other!.kind] }}>
                        {KIND_LABEL[other!.kind]}
                      </span>
                      <span className="memgraph-inline-title">{other!.title}</span>
                      <em>{EDGE_LABEL[edge.kind]}</em>
                      <button onClick={() => setSelected(other!)}>打开</button>
                    </header>
                    <p>
                      {other!.text.length > 360 ? `${other!.text.slice(0, 360)}…` : other!.text}
                    </p>
                  </article>
                ))}
            </div>
          )}
          {detailEdges.length > 0 ? (
            <div className="memgraph-links">
              <b>和这些记忆相连（{detailEdges.length}）</b>
              {detailEdges.map(({ edge, other }) =>
                other ? (
                  <button key={other.id} onClick={() => setSelected(other)}>
                    <i style={{ background: KIND_COLOR[other.kind] }} />
                    <span className="memgraph-result-kind">{KIND_LABEL[other.kind]}</span>
                    <span className="memgraph-link-text">{other.title}</span>
                    <em>
                      {EDGE_LABEL[edge.kind]}
                      {edge.shared.length ? `：${edge.shared.slice(0, 4).join('、')}` : ''}
                    </em>
                  </button>
                ) : null,
              )}
            </div>
          ) : (
            <p className="memgraph-linknote">暂时没有连到别的记忆（孤立节点）。</p>
          )}
        </div>
      )}

      <div className="memgraph-legend">
        <button
          className={filter === 'all' ? 'cur' : ''}
          onClick={() => setFilter('all')}
        >
          全部 {nodes.length}
        </button>
        {(Object.keys(KIND_LABEL) as Kind[]).map((k) => (
          <button
            key={k}
            className={filter === k ? 'cur' : ''}
            onClick={() => setFilter(filter === k ? 'all' : k)}
          >
            <i style={{ background: KIND_COLOR[k] }} />
            {KIND_LABEL[k]} {counts.get(k) ?? 0}
          </button>
        ))}
      </div>
    </section>
  );
}
