/**
 * 日夜主题。
 *
 * 三个档位而不是两个：`system` 跟随操作系统，是默认 —— 白天用电脑的人
 * 打开一个深色工具会立刻觉得"这不是我的软件"。但切到日间/夜间之后必须**记住**，
 * 所以三档都要能落盘，不能只做一个开关。
 *
 * 落盘用 localStorage：WebView2 的用户数据目录跟着 exe 名走，重启窗口后
 * 仍然读得到（这条实测过，别再改成"每次启动问服务端"）。
 */
import { useEffect, useState } from 'react';

export type ThemeMode = 'system' | 'light' | 'dark';
export type ResolvedTheme = 'light' | 'dark';

const KEY = 'tokenbuddy.theme';

function readMode(): ThemeMode {
  try {
    const v = localStorage.getItem(KEY);
    if (v === 'light' || v === 'dark' || v === 'system') return v;
  } catch {
    // 隐私模式下 localStorage 可能抛异常 —— 用默认值，不该因此白屏
  }
  return 'system';
}

function systemTheme(): ResolvedTheme {
  return window.matchMedia?.('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

export function useTheme(): {
  mode: ThemeMode;
  resolved: ResolvedTheme;
  setMode: (m: ThemeMode) => void;
  toggle: () => void;
} {
  const [mode, setModeState] = useState<ThemeMode>(readMode);
  const [resolved, setResolved] = useState<ResolvedTheme>(() =>
    mode === 'system' ? systemTheme() : mode,
  );

  useEffect(() => {
    const mq = window.matchMedia?.('(prefers-color-scheme: dark)');
    const apply = () => {
      const r: ResolvedTheme = mode === 'system' ? systemTheme() : mode;
      setResolved(r);
      document.documentElement.dataset.theme = r;
      // 让原生控件（滚动条、输入框光标、select 下拉）跟着换皮
      document.documentElement.style.colorScheme = r;
    };
    apply();
    try {
      localStorage.setItem(KEY, mode);
    } catch {
      /* 存不下就算了，本次会话仍然生效 */
    }
    mq?.addEventListener('change', apply);
    return () => mq?.removeEventListener('change', apply);
  }, [mode]);

  return {
    mode,
    resolved,
    setMode: setModeState,
    // 顶栏那个按钮只在明暗之间切：点了"跟随系统"的人多半是想立刻看到变化，
    // 再点一次却什么都没发生会以为按钮坏了
    toggle: () => setModeState(resolved === 'dark' ? 'light' : 'dark'),
  };
}
