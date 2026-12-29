import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { LedgerPanel } from './Ledger';
import type { ThemeMode } from './theme';
import type { ModelHealth, ModelProfile, WindowInfo } from './useModelHealth';
import { PROVIDERS, PROTOCOL_LABEL, guessProvider, providerById, type Protocol } from './providers';
import { Select, type Option } from './Select';
import { PersonaPanel, type Persona } from './Persona';
import { FactsPanel } from './Facts';
import { FilesPanel } from './Files';
import { MemoryGraph } from './MemoryGraph';
import { ConfirmDialog, type ConfirmRequest } from './ConfirmDialog';
import { TeamPanel } from './Team';
import { HooksPanel } from './Hooks';
import { RemotePanel } from './RemotePanel';
import { MemoryImportPanel } from './MemoryImport';
import {
  AvatarCropDialog,
  AvatarMedia,
  PRESET_AVATARS,
  applyAvatarLook,
  avatarLook,
  avatarOf,
  clearAvatar as clearStoredAvatar,
  saveAvatar,
  type AvatarRole,
  type AvatarShape,
  type AvatarSize,
} from './AvatarPicker';

/** data/settings.json 的形状（GET /api/settings 返回的是**生效值**，不是文件原文） */
interface SettingsState {
  provider: string;
  protocol: string;
  base_url: string;
  model: string;
  api_key: string;
  temperature: number;
  timeout_secs: number;
  price_in: number;
  price_out: number;
  approval: string;
  clarify: string;
  /** '1' = 按上下文窗口周期批量整理长期记忆，'0' = 只留手写的 */
  auto_memory: string;
  /** Obsidian 库根目录。空 = 不投影（默认）。 */
  vault_dir: string;
  /** 自动归档阈值（天）。'0' 或空 = 不自动归档（默认）。 */
  auto_archive_days: string;
  /** 技能池自动整理周期（天）。'0' = 关。 */
  auto_tidy_days: string;
  /** 搜索用哪个后端：'' = 内置免 Key；serper/tavily/brave = 有免费额度的 API。 */
  search_provider: string;
  /** 对应搜索 API 的 Key。仅本机 data/settings.json 保存。 */
  search_api_key: string;
  /** 允许 fs.read / fs.list 只读访问的外部目录。写操作不受影响。 */
  external_read_roots: string[];
  /** 工作台「开发进度」要扫的根目录（每行一个）。空 = 不扫描，需手动配置。 */
  dev_roots: string[];
  /** 记忆召回注入条数（1–20，默认 3）。 */
  memory_recall_limit: string;
  /** 记忆召回最低相似分（0–1，0 = 只用相对下限）。 */
  memory_recall_threshold: string;
  /** 工具调用单独用的模型档位 id；空 = 跟主模型。 */
  tool_model_profile: string;
}

const EMPTY: SettingsState = {
  provider: 'lmstudio',
  protocol: 'openai',
  base_url: '',
  model: '',
  api_key: '',
  temperature: 0.2,
  timeout_secs: 120,
  price_in: 0,
  price_out: 0,
  approval: 'ui',
  clarify: 'ui',
  auto_memory: '1',
  vault_dir: '',
  auto_archive_days: '15',
  auto_tidy_days: '7',
  search_provider: '',
  search_api_key: '',
  external_read_roots: [],
  dev_roots: [],
  memory_recall_limit: '3',
  memory_recall_threshold: '0',
  tool_model_profile: '',
};

export type SettingsTab = 'model' | 'persona' | 'team' | 'ledger' | 'files' | 'run' | 'hooks' | 'look';
type Tab = SettingsTab;
type SaveState = 'idle' | 'saving' | 'saved' | 'error';

/** GET /api/skills 的一条：草稿也在列表里，但只有 active/pinned 会进提示词 */
interface SkillView {
  id: string;
  title: string;
  body: string;
  hits: number;
  used: number;
  unused: number;
  observed: number;
  successRate: number | null;
  status: string;
}

/** POST /api/model/probe 的返回：用**表单里这份配置**真敲一次端点的结果 */
interface ProbeResult {
  ok: boolean;
  reason: string | null;
  baseUrl: string;
  model: string;
  protocol: string;
  models: string[];
  latencyMs: number;
  /** 程序自己问端点要来的窗口大小 —— 人不需要知道这个值从哪个菜单看 */
  contextWindow: WindowInfo | null;
  /**
   * 端点会不会真的发工具调用。`supported: null` = 没探到（云端大多如此），
   * 不能当"不支持"用；只有 `false` 才值得当面提示一句。
   */
  modelTools?: { supported: boolean | null; source: string } | null;
  /** 按模型名自动识别出来的族/档位 */
  profile?: ModelProfile | null;
}

/** 自动保存的防抖间隔。太短会把"每敲一个字符"变成一次写盘 + 一次探测 */
const SAVE_DEBOUNCE = 700;
/** 地址/Key 变了自动重探的间隔。比保存再慢一点：先存下来，再去敲门 */
const PROBE_DEBOUNCE = 1000;

export function Settings({
  open,
  theme,
  themeResolved,
  onTheme,
  onClose,
  onSaved,
  persona,
  onPersona,
  onOnboard,
  onTeamChanged,
  initialTab,
}: {
  open: boolean;
  theme: ThemeMode;
  themeResolved: 'light' | 'dark';
  onTheme: (m: ThemeMode) => void;
  onClose: () => void;
  onSaved: () => void;
  persona: Persona;
  onPersona: (p: Persona) => void;
  /** 重新走一遍首启向导（不清记忆） */
  onOnboard: () => void;
  /** 岗位表保存后通知外层：侧栏的名字/头像/顺序要跟着换 */
  onTeamChanged: (agents: { id: string; name: string; avatar: string }[]) => void;
  /** 从侧栏「技能」等入口打开时，直接落到对应页 */
  initialTab?: SettingsTab;
}) {
  const [form, setForm] = useState<SettingsState>(EMPTY);
  const [loaded, setLoaded] = useState(false);
  const [save, setSave] = useState<SaveState>('idle');
  const [savedAt, setSavedAt] = useState('');
  const [err, setErr] = useState('');
  const [tab, setTab] = useState<Tab>('model');
  useEffect(() => {
    if (open && initialTab) setTab(initialTab);
  }, [open, initialTab]);
  /** 用表单里的配置敲出来的结果。null = 还没测过，不显示"已连上"这种话 */
  const [probe, setProbe] = useState<ProbeResult | null>(null);
  const [probing, setProbing] = useState(false);
  /** 服务端**正在生效**的配置（热切换后会跟着变） */
  const [live, setLive] = useState<ModelHealth | null>(null);
  const [profiles, setProfiles] = useState<{ id: string; label: string }[]>([]);
  const [restarting, setRestarting] = useState(false);
  /** 记忆维护（整理轮 / 投影）的忙闲与结果。空串 = 没在跑。 */
  const [memBusy, setMemBusy] = useState<'' | 'tidy' | 'export' | 'skout' | 'skin'>('');
  const [memMsg, setMemMsg] = useState('');
  /** 技能列表（草稿/已上线）：草稿是"沉淀了但还没被验证过"的打法 */
  const [skills, setSkills] = useState<SkillView[]>([]);
  const [skillBusy, setSkillBusy] = useState('');
  const [editSkill, setEditSkill] = useState<{ id: string; body: string } | null>(null);
  /** 展开查看正文的草稿/技能 id：草稿不是只能“上线”，先得能看它写了什么 */
  const [openSkill, setOpenSkill] = useState('');
  /** 递增即让 FactsPanel 重拉 —— 整理之后面板还显示合并前的两条，就是假数据 */
  const [factsToken, setFactsToken] = useState(0);
  const [confirmAsk, setConfirmAsk] = useState<(ConfirmRequest & { resolve: (v: boolean) => void }) | null>(
    null,
  );
  const askConfirm = (req: ConfirmRequest) =>
    new Promise<boolean>((resolve) => setConfirmAsk({ ...req, resolve }));
  const settleConfirm = (ok: boolean) =>
    setConfirmAsk((cur) => {
      cur?.resolve(ok);
      return null;
    });

  /* 头像只存本机（localStorage），不跟 settings.json 跑：它是这台电脑的显示偏好，
    不是模型配置。改完发一个 tb-avatar 事件，主界面立即重画。 */
  const [assistantAvatar, setAssistantAvatar] = useState(() => avatarOf('assistant'));
  const [userAvatar, setUserAvatar] = useState(() => avatarOf('user'));
  const [avatarSize, setAvatarSize] = useState<AvatarSize>(() => avatarLook().size);
  const [avatarShape, setAvatarShape] = useState<AvatarShape>(() => avatarLook().shape);
  /** 待裁剪的图：选完文件先不落盘，确认取景后才写入。 */
  const [crop, setCrop] = useState<{ role: AvatarRole; src: string } | null>(null);

  const pickAvatar = (role: AvatarRole, file?: File | null) => {
    if (!file) return;
    const isVideo = file.type.startsWith('video/');
    // 视频头像已停用：每条消息一个 <video loop> 就是几十个解码器，空闲也能
    // 把 GPU 吃到 40%。动图（GIF / WebP）观感一样，代价低一个数量级。
    if (isVideo) {
      alert('视频头像太吃 GPU，已停用。请用 GIF 或 WebP 动图（同样会动，开销低得多）');
      return;
    }
    // 动图不能走 canvas 裁剪（裁完就只剩一帧），直接按原样存；
    // 静态图仍然裁成 256×256，避免一张手机照片把 localStorage 塞满。
    const isAnimated = ['image/gif', 'image/webp', 'image/apng'].includes(file.type);
    const max = 8 * 1024 * 1024;
    if (file.size > max) {
      alert('头像请选 8MB 以内的图片');
      return;
    }
    if (!file.type.startsWith('image/')) {
      alert('这个文件不是图片');
      return;
    }
    const reader = new FileReader();
    reader.onload = () => {
      const url = String(reader.result ?? '');
      if (!/^data:(image|video)\//.test(url)) return;
      if (isAnimated) {
        saveAvatar(role, url);
        if (role === 'assistant') setAssistantAvatar(url);
        else setUserAvatar(url);
        return;
      }
      setCrop({ role, src: url });
    };
    reader.readAsDataURL(file);
  };

  const applyAvatar = (role: AvatarRole, dataUrl: string) => {
    saveAvatar(role, dataUrl);
    if (role === 'assistant') setAssistantAvatar(dataUrl);
    else setUserAvatar(dataUrl);
    setCrop(null);
  };

  const usePresetAvatar = (role: AvatarRole, src: string) => {
    saveAvatar(role, src);
    if (role === 'assistant') setAssistantAvatar(src);
    else setUserAvatar(src);
  };

  const clearAvatar = (role: AvatarRole) => {
    clearStoredAvatar(role);
    if (role === 'assistant') setAssistantAvatar('');
    else setUserAvatar('');
  };

  // 切 tab 时把内容区滚回顶部：否则从「运行」滚到底再切「助手」，
  // 用户看到的还是上一页的位置，顶部就被“藏”起来了。
  const dialogRef = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    if (!open) return;
    const reset = () => {
      const body = dialogRef.current?.querySelector<HTMLElement>('.settings-body');
      if (body) body.scrollTop = 0;
    };
    // 打开/切页时 DOM 可能还在换高度；下一帧再清一次，
    // 否则浏览器会在内容替换后保留旧的 scrollTop（真机上顶部就被“藏”起来）。
    reset();
    const raf = window.requestAnimationFrame(reset);
    const t = window.setTimeout(reset, 120);
    return () => {
      window.cancelAnimationFrame(raf);
      window.clearTimeout(t);
    };
  }, [tab, open]);

  // 只有用户真的改过东西才触发自动保存：打开面板时 setForm 一次，
  // 那一次要是也算"改动"，一开面板就会立刻写盘。
  const dirty = useRef(false);

  const reload = useCallback(async () => {
    try {
      const [s, h] = await Promise.all([
        fetch('/api/settings', { cache: 'no-store' }).then((r) => r.json()),
        fetch('/api/model/health', { cache: 'no-store' })
          .then((r) => r.json())
          .catch(() => null),
      ]);
      setForm({ ...EMPTY, ...(s as Partial<SettingsState>) });
      if (h) setLive(h as ModelHealth);
      void fetch('/api/model/profiles', { cache: 'no-store' })
        .then((r) => r.json())
        .then((p: { profiles?: { id: string; label?: string; model?: string }[] }) =>
          setProfiles(
            (p.profiles ?? []).map((x) => ({ id: x.id, label: x.label || x.model || x.id })),
          ),
        )
        .catch(() => setProfiles([]));
      dirty.current = false;
      setLoaded(true);
    } catch (e) {
      setErr(`读设置失败：${String(e)}`);
      setLoaded(true);
    }
  }, []);

  useEffect(() => {
    if (!open) return;
    setErr('');
    setSave('idle');
    setProbe(null);
    setLive(null);
    setTab('model');
    setMemMsg('');
    setLoaded(false);
    void reload();
  }, [open, reload]);

  /* ---------------- 自动保存 ---------------- */
  const persist = useCallback(async (next: SettingsState) => {
    setSave('saving');
    try {
      const r = await fetch('/api/settings', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify(next),
      });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      setSave('saved');
      setSavedAt(new Date().toLocaleTimeString());
      setErr('');
      // 保存后刷新"正在跑"那一行：热切换是立刻生效的，这里必须跟着变，
      // 否则界面会显示"框里这个还没生效"，而其实早生效了。
      onSaved();
      void fetch('/api/model/health', { cache: 'no-store' })
        .then((x) => x.json())
        .then((h) => setLive(h as ModelHealth))
        .catch(() => {
          /* 拿不到就不显示 */
        });
    } catch (e) {
      setSave('error');
      setErr(`保存失败：${String((e as Error)?.message ?? e)}`);
    }
  }, [onSaved]);

  useEffect(() => {
    if (!open || !loaded || !dirty.current) return;
    const t = window.setTimeout(() => void persist(form), SAVE_DEBOUNCE);
    return () => window.clearTimeout(t);
  }, [form, open, loaded, persist]);

  const set = <K extends keyof SettingsState>(k: K, v: SettingsState[K]) => {
    dirty.current = true;
    setForm((f) => ({ ...f, [k]: v }));
  };

  /* ---------------- 记忆维护（整理轮 / Obsidian 投影） ---------------- */
  const skillsExport = async () => {
    setMemBusy('skout');
    setMemMsg('');
    try {
      await persist(form);
      const r = await fetch('/api/skills/export', { method: 'POST' });
      const d = (await r.json().catch(() => null)) as { count?: number; error?: string } | null;
      if (!r.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
      setMemMsg(
        d?.count
          ? `已导出 ${d.count} 份技能正文到「TokenBuddy/技能」`
          : '还没有沉淀过技能，导出 0 份（技能要攒够同主题经验才会出现）',
      );
    } catch (e) {
      setMemMsg(`技能导出失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setMemBusy('');
    }
  };

  const skillsImport = async () => {
    setMemBusy('skin');
    setMemMsg('');
    try {
      await persist(form);
      const r = await fetch('/api/skills/import', { method: 'POST' });
      const d = (await r.json().catch(() => null)) as
        | { updated?: string[]; unchanged?: number; skipped?: number; error?: string }
        | null;
      if (!r.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
      const n = (d?.updated ?? []).length;
      setMemMsg(
        n > 0
          ? `已导回 ${n} 份技能正文（有历史可回滚）；未变 ${d?.unchanged ?? 0} 份、跳过 ${d?.skipped ?? 0} 份`
          : `没有需要导回的改动（未变 ${d?.unchanged ?? 0} 份、跳过 ${d?.skipped ?? 0} 份）`,
      );
    } catch (e) {
      setMemMsg(`技能导回失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setMemBusy('');
    }
  };

  const loadSkills = useCallback(async () => {
    try {
      const r = await fetch('/api/skills');
      if (!r.ok) return;
      const d = (await r.json()) as { skills?: SkillView[] };
      setSkills(d.skills ?? []);
    } catch {
      // 拉不到就保持空列表 —— 面板不该因为一次网络抖动报红
    }
  }, []);

  // 「助手」页才拉技能清单：打开设置不该为没人看的列表多打一次请求。
  // 放在 loadSkills 之后：它在依赖数组里，提到前面会在初始化时读到 TDZ。
  useEffect(() => {
    if (open && tab === 'persona') void loadSkills();
  }, [open, tab, loadSkills]);

  /** 草稿 ↔ 上线 ↔ 成熟。成熟技能仍参与召回，只是不再重复学同主题。 */
  const toggleSkill = async (sk: SkillView) => {
    const goingLive = sk.status === 'draft' || sk.status === 'mature';
    setSkillBusy(sk.id);
    setMemMsg('');
    try {
      const r = await fetch(
        `/api/skills/${encodeURIComponent(sk.id)}/${goingLive ? 'promote' : 'demote'}`,
        { method: 'POST' },
      );
      const d = (await r.json().catch(() => null)) as { ok?: boolean; error?: string } | null;
      if (!r.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
      setMemMsg(
        sk.status === 'mature'
          ? '已恢复学习（重新参与经验沉淀）'
          : goingLive
            ? '已上线（从下一轮起参与召回）'
            : '已退回草稿（不再进提示词）',
      );
      await loadSkills();
    } catch (e) {
      setMemMsg(`改技能状态失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setSkillBusy('');
    }
  };

  const archiveSkill = async (sk: SkillView) => {
    if (
      !(await askConfirm({
        title: `归档技能「${sk.title}」？`,
        body: '它不再出现在面板，也不会参与召回；以后可以在库里找回。',
        confirmLabel: '归档',
        danger: true,
      }))
    ) {
      return;
    }
    setSkillBusy(sk.id);
    setMemMsg('');
    try {
      const r = await fetch(`/api/skills/${encodeURIComponent(sk.id)}/archive`, {
        method: 'POST',
      });
      const d = (await r.json().catch(() => null)) as { ok?: boolean; error?: string } | null;
      if (!r.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
      setMemMsg('技能已归档');
      setEditSkill(null);
      await loadSkills();
    } catch (e) {
      setMemMsg(`归档失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setSkillBusy('');
    }
  };

  const saveSkillEdit = async () => {
    if (!editSkill) return;
    setSkillBusy(editSkill.id);
    setMemMsg('');
    try {
      const r = await fetch(`/api/skills/${encodeURIComponent(editSkill.id)}`, {
        method: 'PATCH',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ body: editSkill.body }),
      });
      const d = (await r.json().catch(() => null)) as { ok?: boolean; error?: string } | null;
      if (!r.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
      setMemMsg('技能正文已更新（摘要已按正文重算）');
      setEditSkill(null);
      await loadSkills();
    } catch (e) {
      setMemMsg(`保存技能失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setSkillBusy('');
    }
  };

  const tidyNow = async () => {
    setMemBusy('tidy');
    setMemMsg('');
    try {
      const r = await fetch('/api/memories/tidy', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ dryRun: false }),
      });
      const d = (await r.json().catch(() => null)) as
        | { candidates?: number; decisions?: number; applied?: string[]; note?: string; error?: string }
        | null;
      if (!r.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
      const n = d?.candidates ?? 0;
      if (n === 0) setMemMsg('没有需要整理的候选（没有相似或陈旧的事实）');
      else
        setMemMsg(
          `候选 ${n} 条，采纳 ${d?.decisions ?? 0} 个决定：` +
            ((d?.applied ?? []).join('；') || d?.note || '没有改动'),
        );
      setFactsToken((x) => x + 1);
    } catch (e) {
      setMemMsg(`整理失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setMemBusy('');
    }
  };

  const exportNow = async () => {
    setMemBusy('export');
    setMemMsg('');
    try {
      // 先把当前表单落一次盘：刚敲进去的路径可能还在 700ms 防抖里
      // （不落盘就点导出，读到的还是旧 vault_dir）
      await persist(form);
      const r = await fetch('/api/memories/export', { method: 'POST' });
      const d = (await r.json().catch(() => null)) as { path?: string; error?: string } | null;
      if (!r.ok) throw new Error(d?.error ?? `HTTP ${r.status}`);
      setMemMsg(`已写到 ${d?.path ?? '（服务端没返回路径）'}`);
    } catch (e) {
      setMemMsg(`导出失败：${String((e as Error)?.message ?? e)}`);
    } finally {
      setMemBusy('');
    }
  };

  /* ---------------- 探测（测的就是框里这份） ---------------- */
  // 探测会并发（自动那一次 + 手动那一次），慢的那次回来时不能盖掉新的结果 ——
  // 不然会出现"框里填着 7999、下面写着 1234 连不上"这种自相矛盾的画面
  const probeSeq = useRef(0);

  const runProbe = useCallback(
    async (override?: Partial<SettingsState>) => {
      const f = { ...form, ...override };
      const mine = ++probeSeq.current;
      setProbing(true);
      try {
        const r = await fetch('/api/model/probe', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({
            baseUrl: f.base_url,
            model: f.model,
            apiKey: f.api_key,
            protocol: f.protocol,
          }),
        });
        if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
        const d = (await r.json()) as ProbeResult;
        if (mine !== probeSeq.current) return; // 有更新的一次在跑，这次的结果作废
        setProbe(d);
        setErr('');
        // 连上就自动把模型挑好：LM Studio 的占位名 local-model 不在清单里，
        // 留着它等于让用户自己抄一个模型名 —— 这正是"还得复制"的那一步。
        if (d.ok && d.models.length > 0) {
          setForm((cur) => {
            if (cur.model && d.models.includes(cur.model)) return cur;
            dirty.current = true;
            return { ...cur, model: d.models[0] };
          });
        }
      } catch (e) {
        if (mine === probeSeq.current) setErr(`探测失败：${String((e as Error)?.message ?? e)}`);
      } finally {
        if (mine === probeSeq.current) setProbing(false);
      }
    },
    [form],
  );

  // 地址 / Key / 协议一变就自动重探一次：人不需要"先点测试再等结果"，
  // 改完地址过一秒模型清单自己就出来了。
  useEffect(() => {
    if (!open || !loaded) return;
    if (!/^https?:\/\/\S+/i.test(form.base_url.trim())) return;
    const t = window.setTimeout(() => void runProbe(), PROBE_DEBOUNCE);
    return () => window.clearTimeout(t);
    // 只对这三项敏感：改温度不该重敲端点
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, loaded, form.base_url, form.api_key, form.protocol]);

  const pickProvider = (id: string) => {
    const p = providerById(id);
    if (!p) return;
    dirty.current = true;
    setForm((f) => ({
      ...f,
      provider: id,
      protocol: p.protocol,
      // 地址是真的填进去，不只是放个 placeholder —— placeholder 一碰输入就没了，
      // 留人一个人对着一片空白重打一遍端口。
      base_url: p.baseUrl || f.base_url,
    }));
  };

  const modelOptions: Option[] = useMemo(() => {
    const list = probe?.models?.length ? probe.models : (live?.models ?? []);
    return list.map((m) => ({ value: m, label: m }));
  }, [probe, live]);

  // 上下文窗口是**程序问出来的**，不是人填的：优先用刚测的这份配置的结果，
  // 其次用正在生效那份。两个都没有就是还没问到。
  const win = probe?.contextWindow ?? live?.contextWindow ?? null;
  // 工具调用支持跟窗口同一个优先级：刚测的那份配置优先
  const tools = probe?.modelTools ?? live?.modelTools ?? null;
  // 档位跟“刚测的配置”走；没测过才退回正在生效那份。
  const profile = probe?.profile ?? live?.profile ?? null;

  const providerOptions: Option[] = PROVIDERS.map((p) => ({
    value: p.id,
    label: p.label,
    hint: p.note,
  }));

  async function restart() {
    setRestarting(true);
    setErr('');
    try {
      const r = await fetch('/api/settings', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ ...form, restart: true }),
      });
      if (!r.ok) throw new Error((await r.text()) || `HTTP ${r.status}`);
      await new Promise((res) => setTimeout(res, 1500));
      const t0 = Date.now();
      for (;;) {
        if (Date.now() - t0 > 15000) throw new Error('重启超时，请手动重开');
        try {
          const h = await fetch('/api/health', { cache: 'no-store' });
          if (h.ok) break;
        } catch {
          /* 新进程还没起来 */
        }
        await new Promise((res) => setTimeout(res, 500));
      }
      setRestarting(false);
      onSaved();
      onClose();
    } catch (e) {
      setErr(String((e as Error)?.message ?? e));
      setRestarting(false);
    }
  }

  if (!open) return null;

  const preset = providerById(form.provider) ?? providerById(guessProvider(form.base_url, form.protocol));
  const modelIsListed = !!form.model && modelOptions.some((o) => o.value === form.model);

  return (
    <div className="settings-mask" onClick={onClose}>
      <div className="settings" ref={dialogRef} onClick={(e) => e.stopPropagation()}>
        <header className="settings-head">
          <b>设置</b>
          <nav className="settings-tabs" role="tablist">
            {(
              [
                ['model', '模型'],
                ['persona', '助手'],
                ['team', '团队'],
                ['ledger', '台账'],
                ['files', '文件'],
                ['run', '运行'],
                ['hooks', '钩子'],
                ['look', '外观'],
              ] as [Tab, string][]
            ).map(([k, label]) => (
              <button
                key={k}
                role="tab"
                aria-selected={tab === k}
                className={tab === k ? 'cur' : ''}
                onClick={() => setTab(k)}
              >
                {label}
              </button>
            ))}
          </nav>
          <button className="settings-x" onClick={onClose} aria-label="关闭">
            ×
          </button>
        </header>

        {tab === 'model' && (
          <div className="settings-body">
            <div className="group-title">接入方</div>

            <label className="row">
              <span>用哪家</span>
              <Select
                value={form.provider}
                options={providerOptions}
                onChange={pickProvider}
                placeholder="选一个接入方"
              />
            </label>

            <div className="row-pair">
              <label className="row">
                <span>地址 Base URL</span>
                <input
                  value={form.base_url}
                  placeholder="http://127.0.0.1:1234/v1"
                  spellCheck={false}
                  onChange={(e) => set('base_url', e.target.value)}
                />
              </label>
              <label className="row">
                <span>API Key</span>
                <input
                  type="password"
                  value={form.api_key}
                  placeholder={preset?.keyHint ?? '本地不用填'}
                  onChange={(e) => set('api_key', e.target.value)}
                />
              </label>
            </div>

            <label className="row">
              <span>模型</span>
              {modelOptions.length > 0 ? (
                <Select
                  value={form.model}
                  options={
                    modelIsListed
                      ? modelOptions
                      : [{ value: form.model, label: form.model || '（未选）' }, ...modelOptions]
                  }
                  onChange={(v) => set('model', v)}
                  placeholder="选一个模型"
                />
              ) : (
                <input
                  value={form.model}
                  placeholder="连上端点后这里会自动列出可用模型"
                  spellCheck={false}
                  onChange={(e) => set('model', e.target.value)}
                />
              )}
            </label>

            <p className="field-note">
              协议：{PROTOCOL_LABEL[(form.protocol as Protocol) ?? 'openai']}。改地址不会自动改协议 ——
              选「Claude」才是 /messages，其余都是 /chat/completions。
            </p>
            <p className="field-note">
              每套「地址 + 模型」会自动留档，换别的 API 不会冲掉；底栏模型下拉里能随时切回来。
            </p>

            <div className="probe">
              <button className="btn ghost" onClick={() => void runProbe()} disabled={probing}>
                {probing ? '探测中…' : '测试这个端点'}
              </button>
              <div className="probe-out">
                {!probe && !probing && (
                  <span className="dim-inline">
                    测的是上面框里填的这份配置。改动地址会自动重测一次。
                  </span>
                )}
                {probe && (
                  <>
                    <span
                      className={`probe-tag ${probe.ok ? (probe.models.length ? 'ok' : 'warn') : 'bad'}`}
                    >
                      {probe.ok ? (probe.models.length ? '已连上' : '端点通了 · 没模型') : '连不上'}
                    </span>
                    <code>{probe.baseUrl}</code>
                    <span className="dim-inline">{probe.latencyMs} ms</span>
                    {probe.models.length > 0 && (
                      <span className="dim-inline">
                        {probe.models.length} 个模型：{probe.models.slice(0, 6).join('、')}
                        {probe.models.length > 6 ? ' …' : ''}
                      </span>
                    )}
                    {probe.reason && <span className="probe-reason">{probe.reason}</span>}
                  </>
                )}
              </div>
            </div>

            {live && (
              <p className="live-line">
                当前正在跑：
                <span className={`live-dot ${live.configured ? (live.ok ? 'ok' : 'bad') : 'mock'}`} />
                {!live.configured ? (
                  <>没有接模型</>
                ) : (
                  <>
                    <code>{live.baseUrl}</code>
                    {live.ok ? (live.models.length > 0 ? '· 通' : '· 通但没模型') : '· 不通'}
                  </>
                )}
              </p>
            )}

            <label className="row">
              <span>工具调用模型</span>
              <Select
                value={form.tool_model_profile || ''}
                options={[
                  { value: '', label: '跟主模型（默认）' },
                  ...profiles.map((p) => ({ value: p.id, label: p.label })),
                ]}
                onChange={(v) => set('tool_model_profile', v)}
                placeholder="跟主模型"
              />
            </label>
            <p className="field-note">
              工具预审等内部判断可单独用更稳/更快的档位；只影响工具调用链，不改主对话模型。会话里也可以单独切模型，上下文不丢。
            </p>

            {live && (live.fallbacks?.length ?? 0) > 0 && (
              <p className="live-line">
                备用链：
                {live.fallbacks!.map((f, i) => {
                  const status = f.lastError
                    ? `上次失败：${f.lastError.length > 120 ? `${f.lastError.slice(0, 120)}…` : f.lastError}`
                    : f.lastOk === true
                      ? '上次成功'
                      : (f.attempts ?? 0) > 0
                        ? '上次失败'
                        : '未尝试';
                  return (
                    <span className="fallback-item" key={`${f.baseUrl}-${f.model}-${i}`}>
                      {i > 0 ? ' → ' : ''}
                      <code>{f.label}</code>
                      <span className="probe-reason">{status}</span>
                      {(f.attempts ?? 0) > 0 ? (
                        <span className="probe-reason">
                          {' '}· {f.successes ?? 0}/{f.attempts ?? 0} 成功
                        </span>
                      ) : null}
                      {f.lastAttemptAt ? (
                        <span className="probe-reason"> · {new Date(f.lastAttemptAt).toLocaleString()}</span>
                      ) : null}
                    </span>
                  );
                })}
              </p>
            )}

            <div className="group-title">参数</div>
            {/* 这一格原来是让人去 LM Studio 里翻「Context Length」抄进来 ——
                机器自己能问的事，不该让用户去菜单里找。现在只显示探测结果，
                并如实标注来源：模型上限和已加载窗口可以差很远。 */}
            <p className="live-line">
              上下文窗口：
              {win ? (
                win.tokens > 0 ? (
                  <>
                    <code>{win.tokens.toLocaleString()}</code>
                    <span className="probe-reason"> · {win.source}</span>
                  </>
                ) : (
                  <span className="probe-reason">端点未上报（跟随端点，本地不填数）</span>
                )
              ) : (
                <span className="probe-reason"> 还没问到（端点不通或未探测）</span>
              )}
            </p>
            {profile && (
              <p className="live-line">
                模型档位：
                <code>{profile.familyLabel}</code>
                {profile.sizeB ? <span className="probe-reason"> · 约 {profile.sizeB}B</span> : null}
                <span className="probe-reason">
                  {' '}· {profile.tier === 'small' ? '小杯' : profile.tier === 'mid' ? '中杯' : profile.tier === 'large' ? '大杯' : '通用'}
                  {' '}· 工具最多 {profile.maxToolRounds} 轮
                  {profile.reasoningChannel ? ' · 推理通道' : ''}
                </span>
              </p>
            )}
            {win && !win.probed && (
              <p className="field-note">
                端点没报窗口大小，界面就不假装知道（不拿本地数字冒充当上下文长度）。
                内部预算按保守值 32,768 算：一轮任务里工具结果会被反复重发，快到上限时
                把较早的工具结果折成头尾两段，最近几条保留原文 —— 只压篇幅，不删调用与结果。
              </p>
            )}
            {win?.probed && win.source.includes('模型上限') && (
              <p className="field-note">
                模型还没加载，先按能力上限算；加载后会换成实际使用的窗口（派活时自动重问）。
              </p>
            )}
            {/* 只有明确探到"不会发工具调用"才提示。gemma3 / gemma3n 就是这一类：
                它的模板里没有 tools 这一档，端点会静默丢掉工具声明，模型只写散文，
                任务被打回三次也不说真正原因。 */}
            {tools && tools.supported === false && (
              <p className="field-note warn">
                这个模型不会发工具调用（{tools.source}）：只能聊天。要它读写文件、跑命令，请换一个
                声明了工具调用的模型 —— 否则一类任务会在执行阶段被反复打回。
              </p>
            )}
            <div className="row-pair">
              <label className="row">
                <span>温度</span>
                <input
                  type="number"
                  step="0.1"
                  min="0"
                  max="2"
                  value={form.temperature}
                  onChange={(e) => set('temperature', Number(e.target.value))}
                />
              </label>
              <label className="row">
                <span>超时（秒）</span>
                <input
                  type="number"
                  min="5"
                  value={form.timeout_secs}
                  onChange={(e) => set('timeout_secs', Number(e.target.value))}
                />
              </label>
            </div>
            <div className="row-pair">
              <label className="row">
                <span>输入价 $/百万 token</span>
                <input
                  type="number"
                  step="0.01"
                  min="0"
                  value={form.price_in}
                  onChange={(e) => set('price_in', Number(e.target.value))}
                />
              </label>
              <label className="row">
                <span>输出价 $/百万 token</span>
                <input
                  type="number"
                  step="0.01"
                  min="0"
                  value={form.price_out}
                  onChange={(e) => set('price_out', Number(e.target.value))}
                />
              </label>
            </div>

            <div className="settings-note">
              改完自动保存、<b>立刻生效</b>，不用重启：存盘之后模型客户端会换上新配置，
              下一次请求就走新端点。本地模型价格留 0 —— 编个价格出来，"花费"就成了假数据。
            </div>
          </div>
        )}

        {tab === 'ledger' && <LedgerPanel />}

        {tab === 'persona' && (
          <div className="settings-body">
            <PersonaPanel persona={persona} onChange={onPersona} onOnboard={onOnboard} />
            <FactsPanel reloadToken={factsToken} />
            <MemoryGraph reloadToken={factsToken} />

            <div className="group-title">记忆召回调参</div>
            <p className="field-note">
              每轮注入的经验/技能条数与最低相似分。条数越小越省上下文；阈值越高越宁缺毋滥（0 = 只按相对下限）。
            </p>
            <div className="mem-add">
              <input
                value={form.memory_recall_limit}
                placeholder="3"
                title="最多注入几条（1–20）"
                onChange={(e) => set('memory_recall_limit', e.target.value.replace(/[^\d]/g, '').slice(0, 2))}
              />
              <span className="field-note">条数 1–20</span>
              <input
                value={form.memory_recall_threshold}
                placeholder="0"
                title="最低相似分 0–1"
                style={{ marginLeft: 8 }}
                onChange={(e) =>
                  set('memory_recall_threshold', e.target.value.replace(/[^\d.]/g, '').slice(0, 5))
                }
              />
              <span className="field-note">最低分 0–1</span>
            </div>

            <MemoryImportPanel />

            <div className="group-title">开发进度：扫描哪些目录</div>
            <p className="field-note">
              工作台按这里的目录<b>下一层</b>找带 <code>.git</code> 的项目，读提交热力图、
              近 30 天提交与未提交改动。每行一个目录；留空则不扫描，需要显式配置。
              只读 <code>git log</code> / <code>git status</code>，不 add、不 commit、不改任何文件。
            </p>
            <textarea
              className="settings-textarea"
              rows={3}
              spellCheck={false}
              placeholder={'D:\\Projects'}
              value={(form.dev_roots ?? []).join('\n')}
              onChange={(e) =>
                set(
                  'dev_roots',
                  e.target.value
                    .split('\n')
                    .map((s) => s.trim())
                    .filter(Boolean),
                )
              }
            />

            <div className="group-title">Obsidian 投影</div>
              <p className="field-note">
                填 Obsidian 库的根目录，它会把「环境与项目」和「关于你」写成
                <code>TokenBuddy/记忆/MEMORY.md</code>：每次跑完自动更新，也可以点下面的「导出」立刻写一次。
                <b>只读镜像</b> —— 在 Obsidian 里改不会回流，改请在左边的分组里改（那边有历史和回滚）。
                留空 = 不投影。
              </p>
              <div className="mem-add">
                <input
                  value={form.vault_dir}
                  placeholder="比如：D:\\Notes\\Obsidian"
                  onChange={(e) => set('vault_dir', e.target.value)}
                />
                <button className="btn ghost" disabled={memBusy !== ''} onClick={() => void exportNow()}>
                  {memBusy === 'export' ? '导出中…' : '导出'}
                </button>
                <button className="btn ghost" disabled={memBusy !== ''} onClick={() => void tidyNow()}>
                  {memBusy === 'tidy' ? '整理中…' : '整理记忆'}
                </button>
              </div>
              <p className="field-note">
                「整理记忆」只会在<b>规则认为有候选</b>时才问模型一次：相似的两条要不要并、
                一条很久没用的事实还留不留。它不会删你手写的偏好，也不会一次删掉一堆 ——
                拿不准时模型该选「都留着」。
              </p>
              <div className="group-title">项目自动归档</div>
              <p className="field-note">
                多久没动过的会话自动收尾成 <code>记忆/归档/&lt;会话名&gt;-&lt;日期&gt;.md</code>。
                默认 <b>15 天</b>；填 <code>0</code> 关掉。同一会话只归档一次。
                归档后想接着干，在会话列表点「还原」—— 归档文件留着当记录，对话历史一条不丢。
              </p>
              <div className="mem-add">
                <input
                  value={form.auto_archive_days}
                  placeholder="15"
                  onChange={(e) => set('auto_archive_days', e.target.value.replace(/[^\d]/g, ''))}
                />
                <span className="field-note">天没活动就归档；0 = 关</span>
              </div>
              <div className="group-title">技能池自动整理</div>
              <p className="field-note">
                每隔几天扫一次技能池：正文完全重复的只留命中最高的一条，
                超过两个周期都没用过、命中为 0 的草稿自动归档（软删除，可在库里找回）。
                只碰技能，不动长期记忆和你的偏好。
              </p>
              <div className="mem-add">
                <input
                  value={form.auto_tidy_days}
                  placeholder="7"
                  onChange={(e) => set('auto_tidy_days', e.target.value.replace(/[^\d]/g, ''))}
                />
                <span className="field-note">天整理一次；0 = 关</span>
              </div>
              <div className="group-title">技能正文（可回写）</div>
              <p className="field-note">
                技能是「怎么干活」的打法手册，会导出成 <code>TokenBuddy/技能/&lt;技能名&gt;.md</code>。
                这一份<b>可以改</b>：改完点「导回技能」才写回库（有历史、可回滚）；
                不点导回，改的字一个都不会生效。没有 <code>skill_id</code> 的文件会被跳过。
                另外每轮跑完还会往 <code>记忆/日志/今天.md</code> 追加一段流水。
              </p>
              <div className="mem-add">
                <button className="btn ghost" disabled={memBusy !== ''} onClick={() => void skillsExport()}>
                  {memBusy === 'skout' ? '导出中…' : '导出技能'}
                </button>
                <button className="btn ghost" disabled={memBusy !== ''} onClick={() => void skillsImport()}>
                  {memBusy === 'skin' ? '导回中…' : '导回技能'}
                </button>
              </div>
              {skills.length > 0 && (
                <ul className="skill-list">
                  {skills.map((sk) => {
                    const live = sk.status !== 'draft';
                    const opened = openSkill === sk.id;
                    const editing = editSkill?.id === sk.id;
                    const rate = sk.successRate == null ? '—' : `${sk.successRate.toFixed(0)}%`;
                    const badge =
                      sk.status === 'draft'
                        ? '草稿'
                        : sk.status === 'mature'
                          ? '已成熟'
                          : sk.status === 'pinned'
                            ? '置顶'
                            : '已上线';
                    return (
                      <li key={sk.id} className={`skill-item${opened ? ' open' : ''}`}>
                        <div className="skill-row">
                          <span className={`skill-badge ${sk.status === 'draft' ? 'draft' : sk.status === 'mature' ? 'mature' : 'on'}`}>
                            {badge}
                          </span>
                          <span className="skill-title" title={sk.title}>
                            {sk.title}
                          </span>
                          <span className="skill-hits">用过 {sk.hits}</span>
                          <span className="skill-rate" title="技能被注入后，验收判定“确实用上了”的比例">
                            成功率 {rate}
                            {sk.observed ? ` · ${sk.used}/${sk.observed}` : ' · 未观测'}
                          </span>
                          <button
                            className="btn ghost"
                            onClick={() => {
                              setOpenSkill(opened ? '' : sk.id);
                              setEditSkill(null);
                            }}
                          >
                            {opened ? '收起' : '查看'}
                          </button>
                         <button
                            className="btn ghost"
                            disabled={skillBusy !== ''}
                            onClick={() =>
                              setEditSkill(editing ? null : { id: sk.id, body: sk.body })
                            }
                          >
                            {editing ? '取消编辑' : '编辑'}
                          </button>
                          <button
                            className="btn ghost danger"
                            disabled={skillBusy !== ''}
                            onClick={() => void archiveSkill(sk)}
                          >
                            删除
                          </button>
                          <button
                            className="btn ghost"
                            disabled={skillBusy !== ''}
                            onClick={() => void toggleSkill(sk)}
                          >
                            {skillBusy === sk.id
                              ? '处理中…'
                              : sk.status === 'mature'
                                ? '恢复学习'
                                : live
                                  ? '退回草稿'
                                  : '上线'}
                          </button>
                        </div>
                        {opened && (
                          <div className="skill-detail">
                            <p className="skill-explain">
                              {sk.status === 'mature'
                                ? '已成熟：仍然参与召回，但同主题的新经验不再重复沉淀；等你提出新需求，或点「恢复学习」再继续长。'
                                : live
                                  ? '已上线：从下一轮起参与召回，会占提示词预算。'
                                  : '草稿：只是攒出来的候选打法，还没验证过，所以不参与召回。觉得它在真实任务里靠得住，再点「上线」。'}
                            </p>
                            {editing ? (
                              <div className="skill-edit">
                                <textarea
                                  value={editSkill.body}
                                  onChange={(e) => setEditSkill({ id: sk.id, body: e.target.value })}
                                  rows={10}
                                />
                                <div className="skill-edit-actions">
                                  <button
                                    className="btn"
                                    disabled={skillBusy !== '' || !editSkill.body.trim()}
                                    onClick={() => void saveSkillEdit()}
                                  >
                                    {skillBusy === sk.id ? '保存中…' : '保存正文'}
                                  </button>
                                  <button className="btn ghost" onClick={() => setEditSkill(null)}>
                                    取消
                                  </button>
                                </div>
                              </div>
                            ) : (
                              <pre>{sk.body}</pre>
                            )}
                          </div>
                        )}
                      </li>
                    );
                  })}
                </ul>
              )}
              {skills.length === 0 && (
                <p className="hint">
                  还没有沉淀出技能。技能要同一主题经验攒够才会出现，默认落草稿 ——
                  草稿只在面板里可见，不会抢提示词预算。
                </p>
              )}
              {memMsg && <p className="hint">{memMsg}</p>}
          </div>
        )}

        {tab === 'team' && (
          <div className="settings-body">
            <TeamPanel onSaved={onTeamChanged} onPersona={onPersona} />
          </div>
        )}

        {tab === 'files' && (
          <div className="settings-body">
            <FilesPanel />
          </div>
        )}

        {tab === 'run' && (
          <div className="settings-body">
            <div className="group-title">人的介入</div>
            <label className="row">
              <span>审批方式</span>
              <Select
                value={form.approval}
                options={[
                  { value: 'ui', label: '界面审批（等人点，默认）' },
                  { value: 'auto', label: '全部允许（不再逐条确认）' },
                  {
                    value: 'steward',
                    label: '托管模式（自己做完再回来）',
                  },
                ]}
                onChange={(v) => set('approval', v)}
              />
            </label>

            <label className="row">
              <span>拆解追问</span>
              <Select
                value={form.clarify}
                options={[
                  { value: 'ui', label: '界面追问（等人回，默认）' },
                  { value: 'off', label: '不问，按最合理假设继续' },
                ]}
                onChange={(v) => set('clarify', v)}
              />
            </label>

            <div className="settings-note">
              这两项在启动时装配进调度器，改完要重启一次才生效（模型那页不用）。
            </div>
            <button className="btn ghost" onClick={() => void restart()} disabled={restarting}>
              {restarting ? '重启中…' : '重启程序'}
            </button>

            <div className="group-title">长期记忆</div>
            <label className="row">
              <span>整理节奏</span>
              <Select
                value={form.auto_memory}
                options={[
                  { value: '1', label: '按上下文窗口批量整理（默认）' },
                  { value: '0', label: '不自动整理，只留我手写的' },
                ]}
                onChange={(v) => set('auto_memory', v)}
              />
            </label>
            <div className="settings-note">
              开会话后每 6 轮（一个上下文窗口周期）批量提炼一次，不再每条消息都写记忆；
              说「记住…」时当轮立即记。会同时收：关于你的偏好、常住地、环境/项目事实、
              可复用做法和踩过的坑，分好类放进「助手 → 长期记忆」。<b>立刻生效</b>。
            </div>

            <RemotePanel />

            <div className="group-title">搜索</div>
            <label className="row">
              <span>搜索方式</span>
              <Select
                value={form.search_provider}
                options={[
                  { value: '', label: '内置（免 Key，可能被站点风控）' },
                  { value: 'serper', label: 'Serper（Google 结果，免费额度）' },
                  { value: 'tavily', label: 'Tavily（免费额度）' },
                  { value: 'brave', label: 'Brave Search（免费额度）' },
                ]}
                onChange={(v) => set('search_provider', v)}
              />
            </label>
            <label className="row">
              <span>API Key</span>
              <input
                type="password"
                value={form.search_api_key}
                placeholder="选了 API 才需要填"
                spellCheck={false}
                onChange={(e) => set('search_api_key', e.target.value)}
              />
            </label>
            <div className="settings-note">
              免费额度一般够个人用：Serper 送 2,500 次、Tavily 每月 1,000 次、Brave 每月 2,000 次。
              Key 只存本机 <code>data/settings.json</code>；内置方式不用 Key，但可能被 360/百度的反爬拦。
            </div>

            <div className="group-title">外部文件只读访问</div>
            <p className="field-note">
              每行一个目录。这里的目录（含子目录）允许 <code>fs.read</code> / <code>fs.list</code> 读取；
              <b>写操作永远只能在工作区内</b>。默认放行 WorkBuddy 的 <code>skills</code> 目录；
              没在清单里的本机绝对路径，Agent 读时会弹窗问你「允许本次 / 允许此目录 / 拒绝」，
              选允许才读，不回答就是拒绝。改完立刻生效。
            </p>
            <textarea
              className="settings-textarea"
              rows={4}
              spellCheck={false}
              placeholder={'C:\\Users\\you\\.workbuddy\\skills'}
              value={form.external_read_roots.join('\n')}
              onChange={(e) =>
                set(
                  'external_read_roots',
                  e.target.value.split('\n').map((s) => s.trim()).filter(Boolean),
                )
              }
            />
          </div>
        )}

        {tab === 'hooks' && <HooksPanel />}

        {tab === 'look' && (
          <div className="settings-body">
            <div className="group-title">对话头像</div>
            <div className="avatar-setting">
              <div className="avatar-card">
                <div className="avatar-preview-wrap">
                  {assistantAvatar ? (
                    <AvatarMedia className="avatar-preview" src={assistantAvatar} />
                  ) : (
                    <span className="avatar-preview empty">{(persona.assistantName || '柒').slice(0, 1)}</span>
                  )}
                </div>
                <div className="avatar-info">
                  <div className="avatar-title">
                    <b>助手</b>
                    <span>{persona.assistantName || '小助'}</span>
                  </div>
                  <div className="avatar-presets" aria-label="默认头像">
                    {PRESET_AVATARS.map((a) => (
                      <button
                        key={a.id}
                        title={a.label}
                        className={assistantAvatar === a.src ? 'cur' : ''}
                        onClick={() => usePresetAvatar('assistant', a.src)}
                      >
                        <img src={a.src} alt={a.label} />
                      </button>
                    ))}
                  </div>
                  <div className="avatar-actions">
                    <label className="btn ghost avatar-pick">
                      上传头像 / 动图（GIF、WebP）
                      <input
                        type="file"
                        accept="image/*"
                        onChange={(e) => {
                          pickAvatar('assistant', e.target.files?.[0]);
                          e.currentTarget.value = '';
                        }}
                      />
                    </label>
                    {assistantAvatar && (
                      <button className="btn ghost" onClick={() => clearAvatar('assistant')}>
                        恢复默认
                      </button>
                    )}
                  </div>
                </div>
              </div>

              <div className="avatar-card">
                <div className="avatar-preview-wrap">
                  {userAvatar ? (
                    <AvatarMedia className="avatar-preview" src={userAvatar} />
                  ) : (
                    <span className="avatar-preview empty">{(persona.userName || '你').slice(0, 1)}</span>
                  )}
                </div>
                <div className="avatar-info">
                  <div className="avatar-title">
                    <b>我</b>
                    <span>{persona.userName || '你'}</span>
                  </div>
                  <div className="avatar-presets" aria-label="默认头像">
                    {PRESET_AVATARS.map((a) => (
                      <button
                        key={a.id}
                        title={a.label}
                        className={userAvatar === a.src ? 'cur' : ''}
                        onClick={() => usePresetAvatar('user', a.src)}
                      >
                        <img src={a.src} alt={a.label} />
                      </button>
                    ))}
                  </div>
                  <div className="avatar-actions">
                    <label className="btn ghost avatar-pick">
                      上传头像 / 动图（GIF、WebP）
                      <input
                        type="file"
                        accept="image/*"
                        onChange={(e) => {
                          pickAvatar('user', e.target.files?.[0]);
                          e.currentTarget.value = '';
                        }}
                      />
                    </label>
                    {userAvatar && (
                      <button className="btn ghost" onClick={() => clearAvatar('user')}>
                        恢复默认
                      </button>
                    )}
                  </div>
                </div>
              </div>
              <div className="avatar-style-row">
                <span>显示大小</span>
                {(
                  [
                    ['sm', '小'],
                    ['md', '中'],
                    ['lg', '大'],
                  ] as [AvatarSize, string][]
                ).map(([k, label]) => (
                  <button
                    key={k}
                    className={avatarSize === k ? 'cur' : ''}
                    onClick={() => {
                      setAvatarSize(k);
                      applyAvatarLook(k, avatarShape);
                    }}
                  >
                    {label}
                  </button>
                ))}
                <span className="avatar-style-sep">形状</span>
                {(
                  [
                    ['circle', '圆形'],
                    ['rounded', '圆角矩形'],
                  ] as [AvatarShape, string][]
                ).map(([k, label]) => (
                  <button
                    key={k}
                    className={avatarShape === k ? 'cur' : ''}
                    onClick={() => {
                      setAvatarShape(k);
                      applyAvatarLook(avatarSize, k);
                    }}
                  >
                    {label}
                  </button>
                ))}
              </div>
              <div className="settings-note">
                点默认头像直接换；静态图可拖动选范围、滑杆放大，确认后裁成 256×256；
                GIF / WebP 动图原样播放。视频头像是每帧独立解码器，几十条消息就能把
                GPU 吃到 40%，所以已停用 —— 要动图请转成 WebP / GIF。只保存在本机，不上传。
              </div>
            </div>

            <div className="group-title">主题</div>
            <div className="theme-pick">
              {(
                [
                  ['system', '跟随系统'],
                  ['light', '日间'],
                  ['dark', '夜间'],
                ] as [ThemeMode, string][]
              ).map(([k, label]) => (
                <button key={k} className={theme === k ? 'cur' : ''} onClick={() => onTheme(k)}>
                  {label}
                </button>
              ))}
            </div>
            <div className="settings-note">
              当前显示：{themeResolved === 'dark' ? '夜间' : '日间'}。主题只影响界面，立刻生效、不用重启；
              选择会记住，下次打开还是它。
            </div>

            <div className="group-title">背景</div>
            <div className="settings-note">
              界面背景是启动视频的最后一帧（保存在本机）。面板是半透明毛玻璃，会透出这张图 ——
              所以换个主题时间隔感变化比普通换肤更明显。
            </div>
          </div>
        )}

        <div className="settings-attribution">
          <span>TokenBuddy · 作者 LiuFenCN（六六）</span>
          <a href="https://github.com/LiuFenCN/tokenbuddy" target="_blank" rel="noreferrer">仓库</a>
          <a href="mailto:792818521@qq.com">792818521@qq.com</a>
          <span>LiuFenCN NonCommercial Attribution License 1.0 · 商业使用需授权</span>
        </div>
        <footer className="settings-foot">
          {err && <span className="settings-err">{err}</span>}
          {!err && save === 'saving' && <span className="settings-status">保存中…</span>}
          {!err && save === 'saved' && (
            <span className="settings-status ok">已自动保存 {savedAt}</span>
          )}
          {!err && save === 'idle' && <span className="settings-status dimmed">改动会自动保存</span>}
          {/* 关窗只是收进托盘，这里才是真的退进程 —— 桌面端唯一的显式出口之一（另一个是托盘右键菜单） */}
          <button
            className="btn ghost quit"
            title="整个程序退出（托盘图标一起消失，正在跑的那一轮会中断）"
            onClick={() => void fetch('/api/window/quit', { method: 'POST' }).catch(() => {})}
          >
            退出程序
          </button>
          <button className="btn ghost" onClick={onClose}>
            关闭
          </button>
        </footer>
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
        {crop && (
          <AvatarCropDialog
            role={crop.role}
            src={crop.src}
            onCancel={() => setCrop(null)}
            onDone={(url) => applyAvatar(crop.role, url)}
          />
        )}
      </div>
    </div>
  );
}
