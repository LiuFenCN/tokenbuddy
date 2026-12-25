/**
 * 底栏模型下拉的分组与过滤逻辑。
 *
 * 纯函数、不依赖 React：既能被界面直接用，也能被确定性脚本单独验证。
 * 规则：OpenRouter 是「免费模型 + 付费模型混在一个端点」的提供商，付费模型
 * （不带 :free 后缀）调一次就 402。所以这里只放行 :free；其它 API 由用户
 * 自己配置，按原样显示。
 */

export interface OptionLike {
  value: string;
  label: string;
  hint?: string;
  /** 已存配置的稳定 id；端点临时模型没有这个值。 */
  profileId?: string;
  /** 是否已勾选参与故障备用旁路。 */
  fallbackEnabled?: boolean;
  /** 在已存配置数组里的全局位置，用于上移 / 下移。 */
  orderIndex?: number;
}

export interface ModelGroup {
  /** base_url，作为一级分组的稳定 key */
  key: string;
  /** 一级显示的 API 名：优先用配置里起的名字，没有才退回 host */
  label: string;
  /** host（带端口）—— 名字和 host 不一样时当副标题显示，方便认出是哪个端点 */
  host?: string;
  /** 用户自己起的名字（model_profiles.label），没有就是空 */
  name?: string;
  /** 右侧灰字，比如「免费」 */
  note?: string;
  /** 这一组挂在哪些已存配置上（删 API 时按 id 逐个 Remove） */
  profileIds: string[];
  options: OptionLike[];
}

export interface ProfileLike {
  id: string;
  label: string;
  provider: string;
  base_url: string;
  model: string;
  fallback_enabled?: boolean;
}

/** 从 base_url 里取 host，用作一级分组名。
 *  带非默认端口 —— 本机常见 127.0.0.1:9931 / :7912 / :1234 并存，
 *  只写 hostname 会并列三个「127.0.0.1」，根本分不清是哪个端点。 */
export function hostOf(base: string): string {
  try {
    const u = new URL(base);
    const def = u.protocol === 'https:' ? '443' : '80';
    return u.port && u.port !== def ? `${u.hostname}:${u.port}` : u.hostname;
  } catch {
    return base.replace(/^https?:\/\//i, '').split('/')[0] || base;
  }
}

export function isOpenRouterBase(base: string): boolean {
  return /openrouter\.ai/i.test(base);
}

/** OpenRouter 只显示 :free 模型；其它端点不过滤。 */
export function modelIsVisible(base: string, model: string): boolean {
  if (!isOpenRouterBase(base)) return true;
  return model.endsWith(':free');
}

/**
 * 把「存档档位 + 当前端点报出的模型」按 API（base_url）分成两级。
 * 已被存档的模型不再在端点列表里重复一遍。
 */
export function buildModelGroups(
  profiles: ProfileLike[],
  endpointBase: string | null,
  endpointModels: string[],
): ModelGroup[] {
  const groups = new Map<string, ModelGroup>();
  const ensure = (base: string): ModelGroup => {
    let g = groups.get(base);
    if (!g) {
      g = {
        key: base,
        label: hostOf(base),
        host: hostOf(base),
        note: isOpenRouterBase(base) ? '免费' : undefined,
        profileIds: [],
        options: [],
      };
      groups.set(base, g);
    }
    return g;
  };

  for (const [idx, p] of profiles.entries()) {
    if (!modelIsVisible(p.base_url, p.model)) continue;
    const g = ensure(p.base_url);
    if (!g.profileIds.includes(p.id)) g.profileIds.push(p.id);
    // 有名字就显示名字：一串「127.0.0.1:8080」「ip:9931」谁也认不出是哪个服务。
    // 存档里的 label 通常是「模型 @ host」这种自动名，把后半截去掉，
    // host 放到副标题里，一级就只剩干净的名字。
    const raw = (p.label ?? '').trim();
    const nm = raw.split('@')[0].trim();
    if (nm && nm !== p.base_url && nm !== g.host && nm !== p.model) {
      if (!g.name) {
        g.name = nm;
        g.label = nm;
      }
    }
    if (g.options.some((o) => o.value === p.id)) continue;
    g.options.push({
      value: p.id,
      label: p.model,
      profileId: p.id,
      fallbackEnabled: p.fallback_enabled !== false,
      orderIndex: idx,
    });
  }

  if (endpointBase) {
    const g = ensure(endpointBase);
    for (const m of endpointModels) {
      if (!modelIsVisible(endpointBase, m)) continue;
      const value = `model:${m}`;
      if (g.options.some((o) => o.value === value)) continue;
      if (profiles.some((p) => p.base_url === endpointBase && p.model === m)) continue;
      g.options.push({ value, label: m, hint: '端点' });
    }
  }

  return [...groups.values()].filter((g) => g.options.length > 0);
}
