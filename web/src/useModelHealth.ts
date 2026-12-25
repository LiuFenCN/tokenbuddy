/**
 * 模型端点的真实状态。
 *
 * 这个 hook 存在的唯一理由是**不许再骗人**：以前顶栏那个「已连接」标的是
 * WebSocket 通不通 —— 服务端当然在线，因为界面就是它发的。于是端口填错、
 * LM Studio 没开、模型没加载，界面上都还是一片绿。
 *
 * 现在只有两种情况会显示「已连上」：服务端拿**当前生效的配置**去敲
 * `GET /v1/models` 成功了，并且端点确实报出了模型。
 */
import { useCallback, useEffect, useRef, useState } from 'react';

/** 上下文窗口：多大、这个数字哪来的 */
export interface WindowInfo {
  tokens: number;
  /** 人话来源，例如「LM Studio · 已加载窗口」 */
  source: string;
  /** false = 没问到，用的是默认值 */
  probed: boolean;
}

/** 模型档位：按族/参数量给出的工具轮数与上下文建议 */
export interface ModelProfile {
  family: string;
  familyLabel: string;
  sizeB: number | null;
  tier: string;
  nativeTools: boolean;
  toolStyle: string;
  reasoningChannel: boolean;
  maxToolRounds: number;
  contextHint: number;
  temperatureHint: number;
  notes: string;
}

export interface ModelFallback {
  label: string;
  model: string;
  baseUrl: string;
  protocol: string;
  lastAttemptAt?: number | null;
  lastOk?: boolean | null;
  lastError?: string | null;
  attempts?: number;
  successes?: number;
}

export interface ModelHealth {
  engine: string;
  /** false = 演示引擎，压根没接模型 */
  configured: boolean;
  ok: boolean;
  reason: string | null;
  baseUrl: string | null;
  model: string | null;
  models: string[];
  latencyMs: number | null;
  /** 程序自己问端点要来的窗口大小；问不到时 probed=false、tokens=0（跟随端点） */
  contextWindow: WindowInfo | null;
  /** 最近一次真发出去的 prompt 有多大（= 当前上下文占用），端点没数时为 0 */
  contextUsed?: number;
  /** 自动识别出来的模型档位；没接模型时为 null */
  profile: ModelProfile | null;
  /** 端点会不会真的发工具调用：null = 没探到（云端大多如此），false 才值得提示 */
  modelTools?: { supported: boolean | null; source: string } | null;
  /** 主端点故障后按顺序尝试的备用端点（不含密钥）。 */
  fallbacks?: ModelFallback[];
}

/** 轮询间隔。太勤会每 5 秒给 LM Studio 敲一次门，太懒则改完设置看不到变化 */
const POLL_MS = 15000;

export function useModelHealth(): {
  health: ModelHealth | null;
  loading: boolean;
  refresh: () => Promise<void>;
} {
  const [health, setHealth] = useState<ModelHealth | null>(null);
  const [loading, setLoading] = useState(false);
  // 并发保护：轮询和手动刷新撞在一起时，只让最后一次的结果落地
  const seq = useRef(0);

  const refresh = useCallback(async () => {
    const mine = ++seq.current;
    setLoading(true);
    try {
      const r = await fetch('/api/model/health', { cache: 'no-store' });
      const d = (await r.json()) as ModelHealth;
      if (mine === seq.current) setHealth(d);
    } catch (e) {
      if (mine === seq.current) {
        setHealth({
          engine: 'unknown',
          configured: true,
          ok: false,
          reason: `读不到服务端状态：${String(e)}`,
          baseUrl: null,
          model: null,
          models: [],
          latencyMs: null,
          contextWindow: null,
          profile: null,
        });
      }
    } finally {
      if (mine === seq.current) setLoading(false);
    }
  }, []);

  useEffect(() => {
    void refresh();
    const t = window.setInterval(() => void refresh(), POLL_MS);
    // 窗口从后台回来时立刻补一次：定时器在后台可能被节流，回来先看到的是旧状态
    const onVis = () => {
      if (document.visibilityState === 'visible') void refresh();
    };
    document.addEventListener('visibilitychange', onVis);
    return () => {
      window.clearInterval(t);
      document.removeEventListener('visibilitychange', onVis);
    };
  }, [refresh]);

  return { health, loading, refresh };
}
