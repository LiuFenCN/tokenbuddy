/**
 * 接入方预设。
 *
 * 为什么要有这张表：光给一个空的「Base URL」输入框，人得自己去 LM Studio / ollama /
 * 云厂商的文档里抄端口、抄路径、还要记住"填到 /v1 为止"。填错了界面上只会得到
 * 一句"连不上"，根本看不出是漏了 `/v1` 还是端口写错。
 *
 * 所以选择「用哪家」直接把地址填好，人只需要在它不对的时候改 —— 而不是从零写一遍。
 *
 * protocol 有三种是"真的不一样"的：OpenAI 兼容（`/chat/completions` + Bearer）、
 * Anthropic 原生（`/messages` + x-api-key）、Gemini 原生（`/models/{model}:generateContent`
 * + x-goog-api-key）。剩下的差异都在地址里。
 */

export type Protocol = 'openai' | 'anthropic' | 'gemini';

export interface ProviderPreset {
  id: string;
  label: string;
  /** 选中它就把这个填进地址框 */
  baseUrl: string;
  protocol: Protocol;
  /** API Key 输入框的提示 */
  keyHint: string;
  /** 下拉项后面的一句注解 */
  note: string;
  /** 要不要 key —— 用来提示"这项空着大概率连不上" */
  needsKey: boolean;
}

export const PROVIDERS: ProviderPreset[] = [
  {
    id: 'lmstudio',
    label: 'LM Studio',
    baseUrl: 'http://127.0.0.1:1234/v1',
    protocol: 'openai',
    keyHint: '本地不用填',
    note: '本机图形界面，加载模型即用',
    needsKey: false,
  },
  {
    id: 'llamacpp',
    label: 'llama.cpp 桌面端',
    baseUrl: 'http://127.0.0.1:8080/v1',
    protocol: 'openai',
    keyHint: '本地不用填',
    note: '官方 llama-server / 桌面端的默认端口（8080）',
    needsKey: false,
  },
  {
    id: 'ollama',
    label: 'Ollama',
    baseUrl: 'http://127.0.0.1:11434/v1',
    protocol: 'openai',
    keyHint: '本地不用填',
    note: '走 /v1 兼容层（需 ≥ 0.1.24）',
    needsKey: false,
  },
  {
    id: 'strata',
    label: 'Strata',
    baseUrl: 'http://127.0.0.1:47831/v1',
    protocol: 'openai',
    keyHint: '没设 key 就留空',
    note: '本机推理引擎；界面显示 8080 时把端口改成 8080',
    needsKey: false,
  },
  {
    id: 'openai',
    label: 'OpenAI',
    baseUrl: 'https://api.openai.com/v1',
    protocol: 'openai',
    keyHint: 'sk-…',
    note: '官方 API',
    needsKey: true,
  },
  {
    id: 'deepseek',
    label: 'DeepSeek',
    baseUrl: 'https://api.deepseek.com/v1',
    protocol: 'openai',
    keyHint: 'sk-…',
    note: 'OpenAI 兼容',
    needsKey: true,
  },
  {
    id: 'moonshot',
    label: 'Kimi / Moonshot',
    baseUrl: 'https://api.moonshot.cn/v1',
    protocol: 'openai',
    keyHint: 'sk-…',
    note: 'OpenAI 兼容',
    needsKey: true,
  },
  {
    id: 'anthropic',
    label: 'Claude（Anthropic）',
    baseUrl: 'https://api.anthropic.com/v1',
    protocol: 'anthropic',
    keyHint: 'sk-ant-…',
    note: '原生 messages 协议',
    needsKey: true,
  },
  {
    id: 'gemini',
    label: 'Gemini（Google）',
    baseUrl: 'https://generativelanguage.googleapis.com/v1beta',
    protocol: 'gemini',
    keyHint: 'AIza…',
    note: '原生 generateContent 协议',
    needsKey: true,
  },
  {
    id: 'custom',
    label: '自定义（OpenAI 兼容）',
    baseUrl: '',
    protocol: 'openai',
    keyHint: '看服务端要求',
    note: 'vLLM / OneAPI / 任何兼容层',
    needsKey: false,
  },
];

export const providerById = (id: string): ProviderPreset | undefined =>
  PROVIDERS.find((p) => p.id === id);

export const PROTOCOL_LABEL: Record<Protocol, string> = {
  openai: 'OpenAI 兼容 · /chat/completions',
  anthropic: 'Anthropic 原生 · /messages',
  gemini: 'Gemini 原生 · /models/{model}:generateContent',
};

/** 从一条地址反推它大概是谁家的（用于没有存过 provider 的老配置） */
export function guessProvider(baseUrl: string, protocol: string): string {
  const u = (baseUrl || '').toLowerCase();
  if (protocol === 'gemini' || u.includes('generativelanguage.googleapis.com')) {
    return 'gemini';
  }
  if (protocol === 'anthropic' || u.includes('anthropic')) return 'anthropic';
  if (u.includes(':1234')) return 'lmstudio';
  if (u.includes(':11434')) return 'ollama';
  if (u.includes(':47831')) return 'strata';
  // llama-server 默认 8080；LM Studio 里的 llama.cpp router 常用 9931
  if (u.includes(':8080') || u.includes(':9931')) return 'llamacpp';
  if (u.includes('api.openai.com')) return 'openai';
  if (u.includes('moonshot')) return 'moonshot';
  if (u.includes('deepseek')) return 'deepseek';
  return 'custom';
}
