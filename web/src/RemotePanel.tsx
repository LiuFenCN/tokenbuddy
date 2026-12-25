/**
 * 远程访问面板：启用/关闭、配对码、换令牌、局域网地址与发现。
 *
 * 切片 D 的远程看屏也在这里：
 * - 主机本机（回环对端）可以选择一个窗口开始共享（30–900 秒 TTL）；
 * - 远程只能看已共享窗口的画面、停止共享/停止当前桌面会话；
 * - 远程不能开始共享，也不能输入或代替本机确认。
 *
 * 启用后本机会被自己的令牌闸门挡住，所以后端在 enable/claim/revoke 的响应里
 * 直接种 HttpOnly cookie；这个面板的 fetch 都走同源，cookie 自动带上。
 */
import { useCallback, useEffect, useState } from 'react';

interface RemoteStatus {
  ok: boolean;
  enabled: boolean;
  localPeer?: boolean;
  addr: string;
  localUrl?: string;
  lanBound: boolean;
  lanUrl?: string | null;
  discoverPort?: number;
  tokenSet: boolean;
  pairActive: boolean;
  pairCode?: string | null;
  pairExpiresAt?: number | null;
}

interface FoundHost {
  host: string;
  port: number;
  name: string;
  url: string;
  self?: boolean;
}

interface ShareStatus {
  ok: boolean;
  localPeer: boolean;
  enabled: boolean;
  sharing: boolean;
  window?: string | null;
  title?: string | null;
  process?: string | null;
  startedAt?: number | null;
  expiresAt?: number | null;
  now: number;
  ttlDefaultSecs?: number;
  ttlMaxSecs?: number;
}

interface ShareWindow {
  window: string;
  title: string;
  process: string;
  foreground: boolean;
}

async function api<T>(url: string, method = 'GET', body?: unknown): Promise<T> {
  const init: RequestInit = { method };
  if (body !== undefined) {
    init.headers = { 'content-type': 'application/json' };
    init.body = JSON.stringify(body);
  }
  const r = await fetch(url, init);
  const data = (await r.json().catch(() => null)) as (T & { error?: string }) | null;
  if (!r.ok) throw new Error(data?.error || `HTTP ${r.status}`);
  if (data == null) throw new Error('服务端没有这个接口 —— 重启程序后再试');
  return data;
}

function copyText(text: string): Promise<void> {
  if (navigator.clipboard?.writeText) return navigator.clipboard.writeText(text);
  return Promise.reject(new Error('浏览器不允许写剪贴板，请手动选中复制'));
}

export function RemotePanel() {
  const [st, setSt] = useState<RemoteStatus | null>(null);
  const [busy, setBusy] = useState('');
  const [err, setErr] = useState('');
  const [note, setNote] = useState('');
  const [showToken, setShowToken] = useState('');
  const [hosts, setHosts] = useState<FoundHost[] | null>(null);
  const [now, setNow] = useState(Date.now());

  const [share, setShare] = useState<ShareStatus | null>(null);
  const [shareErr, setShareErr] = useState('');
  const [shareNote, setShareNote] = useState('');
  const [shareSkew, setShareSkew] = useState(0);
  const [windows, setWindows] = useState<ShareWindow[] | null>(null);
  const [selectedWindow, setSelectedWindow] = useState('');
  const [ttlSecs, setTtlSecs] = useState(300);
  const [frameUrl, setFrameUrl] = useState('');
  const [frameErr, setFrameErr] = useState('');

  const reload = useCallback(async () => {
    try {
      const s = await api<RemoteStatus>('/api/remote/status');
      setSt(s);
      setErr('');
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
    }
  }, []);

  const refreshShare = useCallback(async (): Promise<ShareStatus | null> => {
    try {
      const s = await api<ShareStatus>('/api/desktop/share/status');
      setShare(s);
      setShareSkew(s.now - Date.now());
      setShareErr('');
      return s;
    } catch (e) {
      setShareErr(e instanceof Error ? e.message : String(e));
      return null;
    }
  }, []);

  useEffect(() => {
    void reload();
  }, [reload]);

  useEffect(() => {
    void refreshShare();
    const t = setInterval(() => void refreshShare(), 2000);
    return () => clearInterval(t);
  }, [refreshShare]);

  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, []);

  const localPeer = !!(share?.localPeer ?? st?.localPeer);
  const sharing = !!share?.sharing;

  // 本机面板打开且未共享时，自动读一次可共享窗口列表。
  useEffect(() => {
    if (!st?.enabled || !localPeer || sharing || windows !== null) return;
    let dead = false;
    (async () => {
      try {
        const r = await api<{ windows: ShareWindow[] }>('/api/desktop/share/candidates');
        if (dead) return;
        setWindows(r.windows);
        setSelectedWindow((prev) => {
          if (r.windows.some((w) => w.window === prev)) return prev;
          return (r.windows.find((w) => w.foreground) ?? r.windows[0])?.window ?? '';
        });
      } catch (e) {
        if (!dead) setShareErr(e instanceof Error ? e.message : String(e));
      }
    })();
    return () => {
      dead = true;
    };
  }, [st?.enabled, localPeer, sharing, windows]);

  // 共享期间轮询画面（PNG 帧 → blob URL，服务端 no-store）。
  useEffect(() => {
    if (!st?.enabled || !sharing) {
      setFrameUrl('');
      setFrameErr('');
      return;
    }
    let cancelled = false;
    let timer: number | undefined;
    let cur = '';
    const dropFrame = () => {
      if (cur) {
        URL.revokeObjectURL(cur);
        cur = '';
      }
      setFrameUrl('');
    };
    const tick = async () => {
      try {
        const r = await fetch(`/api/remote/desktop/frame?t=${Date.now()}`, { cache: 'no-store' });
        if (cancelled) return;
        if (!r.ok) {
          const b = (await r.json().catch(() => null)) as { error?: string } | null;
          setFrameErr(b?.error || `读取画面失败（HTTP ${r.status}）`);
          if (r.status === 404 || r.status === 410) dropFrame();
        } else {
          const blob = await r.blob();
          if (cancelled) return;
          const u = URL.createObjectURL(blob);
          if (cur) URL.revokeObjectURL(cur);
          cur = u;
          setFrameUrl(u);
          setFrameErr('');
        }
      } catch (e) {
        if (!cancelled) setFrameErr(e instanceof Error ? e.message : String(e));
      }
      if (!cancelled) timer = window.setTimeout(() => void tick(), 900);
    };
    void tick();
    return () => {
      cancelled = true;
      if (timer) clearTimeout(timer);
      if (cur) URL.revokeObjectURL(cur);
      setFrameUrl('');
    };
  }, [st?.enabled, sharing]);

  const act = async (name: string, fn: () => Promise<void>) => {
    setBusy(name);
    setErr('');
    setNote('');
    try {
      await fn();
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy('');
    }
  };

  const shareAct = async (name: string, fn: () => Promise<void>) => {
    setBusy(name);
    setShareErr('');
    setShareNote('');
    try {
      await fn();
    } catch (e) {
      setShareErr(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy('');
    }
  };

  const enable = () =>
    act('enable', async () => {
      const r = await api<{ token: string }>('/api/remote/enable', 'POST');
      setShowToken(r.token);
      setNote('已启用：当前浏览器的登录态已记住，其他设备需要配对码或令牌。');
      await reload();
    });

  const disable = () =>
    act('disable', async () => {
      await api('/api/remote/disable', 'POST');
      setShowToken('');
      setHosts(null);
      setWindows(null);
      setNote('已关闭远程访问，令牌与配对码已清除。');
      await reload();
      await refreshShare();
    });

  const pair = () =>
    act('pair', async () => {
      const r = await api<{ code: string; expiresAt: number }>('/api/remote/pair', 'POST');
      setNote(`配对码 ${r.code} 已生成（10 分钟内有效）`);
      await reload();
    });

  const revoke = () =>
    act('revoke', async () => {
      const r = await api<{ token: string }>('/api/remote/revoke', 'POST');
      setShowToken(r.token);
      setNote('旧令牌与旧登录态已失效；本浏览器已切换到新令牌，共享窗口也已清除。');
      await reload();
      await refreshShare();
    });

  const discover = () =>
    act('discover', async () => {
      const r = await api<{ hosts: FoundHost[] }>('/api/remote/discover');
      setHosts(r.hosts);
      setNote(r.hosts.length > 0 ? `发现 ${r.hosts.length} 台主机` : '1200 毫秒内没有主机响应');
    });

  const loadCandidates = async () => {
    const r = await api<{ windows: ShareWindow[] }>('/api/desktop/share/candidates');
    setWindows(r.windows);
    setSelectedWindow((prev) => {
      if (r.windows.some((w) => w.window === prev)) return prev;
      return (r.windows.find((w) => w.foreground) ?? r.windows[0])?.window ?? '';
    });
    return r.windows;
  };

  const refreshCandidates = () =>
    shareAct('shareCandidates', async () => {
      const list = await loadCandidates();
      setShareNote(
        list.length > 0 ? `读到 ${list.length} 个可共享窗口` : '没有找到可共享的可见窗口',
      );
    });

  const startShare = () =>
    shareAct('shareStart', async () => {
      if (!selectedWindow) throw new Error('请先选择一个要共享的窗口');
      const r = await api<ShareStatus>('/api/desktop/share/start', 'POST', {
        window: selectedWindow,
        ttl_secs: ttlSecs,
      });
      setShare(r);
      setShareSkew(r.now - Date.now());
      setShareNote('已开始共享，远程现在可以看到这个窗口的画面。');
    });

  const stopSession = () =>
    shareAct('shareStop', async () => {
      const url = localPeer ? '/api/desktop/share/stop' : '/api/remote/desktop/stop';
      await api(url, 'POST');
      setWindows(null);
      setShareNote(
        localPeer
          ? '已停止共享，并向正在进行的本机确认/桌面输入发送了停止信号。'
          : '已通知主机停止共享并中止当前桌面会话。',
      );
      await refreshShare();
    });

  const copy = (label: string, text: string) => {
    void copyText(text)
      .then(() => setNote(`${label}已复制`))
      .catch((e) => setErr(e instanceof Error ? e.message : String(e)));
  };

  const left = (() => {
    if (!st?.pairActive || !st.pairExpiresAt) return 0;
    return Math.max(0, st.pairExpiresAt - now);
  })();
  const mm = Math.floor(left / 60000);
  const ss = Math.floor((left % 60000) / 1000);

  const shareLeft = (() => {
    if (!sharing || !share?.expiresAt) return 0;
    return Math.max(0, share.expiresAt - (now + shareSkew));
  })();
  const sm = Math.floor(shareLeft / 60000);
  const sj = Math.floor((shareLeft % 60000) / 1000);

  return (
    <>
      <div className="group-title">远程访问</div>
      <p className="field-note">
        启用后，除健康检查与配对兑换外，所有接口和页面都要令牌；其他设备打开主机的局域网地址，
        输入 6 位配对码即可登录（令牌保存在 HttpOnly cookie，30 天有效）。
        关闭状态下只服务本机，行为不变。
      </p>

      {!st ? (
        <p className="field-note">{err ? `读取状态失败：${err}` : '读取状态中…'}</p>
      ) : (
        <div className="remote-panel">
          <div className="remote-state">
            <span className={`mem-tag${st.enabled ? ' on' : ''}`}>{st.enabled ? '已启用' : '未启用'}</span>
            <span className="field-note">监听 {st.addr}</span>
          </div>

          {st.enabled && (
            <div className="remote-block">
              <div className="field-note">
                本机访问：<code>{st.localUrl ?? `http://${st.addr}`}</code>
              </div>
              {st.lanBound && st.lanUrl ? (
                <div className="field-note">
                  局域网入口：<code>{st.lanUrl}</code>
                  <button className="btn ghost" onClick={() => copy('局域网地址', st.lanUrl || '')}>
                    复制
                  </button>
                </div>
              ) : (
                <div className="settings-note">
                  当前只监听本机。要让手机/另一台电脑连进来，需要把监听地址改成
                  <code>0.0.0.0:7717</code> 后重启：
                  <br />
                  <code>set HARNESS_ADDR=0.0.0.0:7717 &amp;&amp; tokenbuddy.exe --serve</code>
                </div>
              )}

              <div className="remote-actions">
                <button className="btn primary" onClick={() => void pair()} disabled={!!busy}>
                  {busy === 'pair' ? '生成中…' : '生成配对码'}
                </button>
                {st.pairActive && st.pairCode && left > 0 && (
                  <span className="remote-pair">
                    配对码 <b className="remote-code">{st.pairCode}</b>
                    <span className="field-note">
                      剩余 {mm}:{String(ss).padStart(2, '0')}
                    </span>
                    <button className="btn ghost" onClick={() => copy('配对码', st.pairCode || '')}>
                      复制
                    </button>
                  </span>
                )}
                <button className="btn" onClick={() => void revoke()} disabled={!!busy}>
                  {busy === 'revoke' ? '处理中…' : '吊销并换新令牌'}
                </button>
                <button className="btn" onClick={() => void discover()} disabled={!!busy}>
                  {busy === 'discover' ? '扫描中…' : '发现局域网主机'}
                </button>
              </div>

              {showToken && (
                <div className="remote-token">
                  <span className="field-note">令牌（只在这里显示，离开页面后不再可取回）：</span>
                  <input
                    readOnly
                    value={showToken}
                    onFocus={(e) => e.currentTarget.select()}
                    spellCheck={false}
                  />
                  <button className="btn ghost" onClick={() => copy('令牌', showToken)}>
                    复制
                  </button>
                </div>
              )}

              {hosts && (
                <div className="remote-hosts">
                  {hosts.length === 0 && <span className="field-note">没有发现局域网主机。</span>}
                  {hosts.map((h) => (
                    <div className="field-note" key={`${h.host}:${h.port}`}>
                      <code>{h.url}</code> · {h.name}
                      {h.self ? '（本机）' : ''}
                      <button className="btn ghost" onClick={() => copy('地址', h.url)}>
                        复制
                      </button>
                    </div>
                  ))}
                </div>
              )}

              <div className="settings-note">
                发现端口 UDP {st.discoverPort ?? 7718}：远程访问启用期间才回应探测，
                只返回应用名和端口，不含令牌。
              </div>

              <button className="btn ghost" onClick={() => void disable()} disabled={!!busy}>
                {busy === 'disable' ? '关闭中…' : '关闭远程访问'}
              </button>
            </div>
          )}

          {st.enabled && (
            <div className="remote-block">
              <div className="field-note">
                <b>远程看屏（共享窗口）</b>：在主机本机选择一个可见窗口共享给远程，远程只能看这一帧画面、
                停止共享或停止当前桌面会话；<b>远程不能输入，也不能代替本机确认</b>。
                窗口大小/标题按本机实际桌面抓取，最小化或关闭即失效。
              </div>

              {sharing && (
                <div className="remote-share-meta">
                  <span className="mem-tag on">正在共享</span>
                  <span className="field-note">
                    {share?.title || '（无标题窗口）'} · {share?.process || ''}
                  </span>
                  <span className="field-note">
                    剩余 {sm}:{String(sj).padStart(2, '0')}
                  </span>
                </div>
              )}

              {!localPeer && !sharing && (
                <div className="settings-note">
                  当前是远程视角：主机没有在共享窗口。看屏只能由主机本机在「设置 → 运行 → 远程访问」里选择窗口开始共享；
                  你仍然可以在下面紧急停止主机的桌面会话。
                </div>
              )}

              {sharing ? (
                <div className="remote-actions">
                  <button
                    className="btn primary"
                    onClick={() => void stopSession()}
                    disabled={!!busy}
                  >
                    {busy === 'shareStop'
                      ? '停止中…'
                      : localPeer
                        ? '停止共享并中止桌面动作'
                        : '停止桌面会话（停止共享并中止输入）'}
                  </button>
                </div>
              ) : localPeer ? (
                <>
                  <div className="remote-actions">
                    <select
                      className="remote-select"
                      value={selectedWindow}
                      onChange={(e) => setSelectedWindow(e.target.value)}
                      disabled={!!busy || !windows || windows.length === 0}
                    >
                      {windows === null && <option value="">读取窗口列表中…</option>}
                      {windows !== null && windows.length === 0 && (
                        <option value="">没有可共享的可见窗口</option>
                      )}
                      {(windows ?? []).map((w) => (
                        <option key={w.window} value={w.window}>
                          {w.title} — {w.process}
                          {w.foreground ? '（当前前台）' : ''}
                        </option>
                      ))}
                    </select>
                    <select
                      className="remote-select"
                      value={ttlSecs}
                      onChange={(e) => setTtlSecs(Number(e.target.value))}
                      disabled={!!busy}
                      title="共享时长"
                    >
                      <option value={300}>5 分钟</option>
                      <option value={600}>10 分钟</option>
                      <option value={900}>15 分钟</option>
                    </select>
                    <button
                      className="btn"
                      onClick={() => void refreshCandidates()}
                      disabled={!!busy}
                    >
                      {busy === 'shareCandidates' ? '读取中…' : '刷新窗口列表'}
                    </button>
                    <button
                      className="btn primary"
                      onClick={() => void startShare()}
                      disabled={!!busy || !selectedWindow}
                    >
                      {busy === 'shareStart' ? '共享中…' : '开始共享所选窗口'}
                    </button>
                  </div>
                  <div className="remote-actions">
                    <button
                      className="btn ghost"
                      onClick={() => void stopSession()}
                      disabled={!!busy}
                    >
                      {busy === 'shareStop' ? '停止中…' : '中止当前桌面动作'}
                    </button>
                  </div>
                </>
              ) : (
                <div className="remote-actions">
                  <button
                    className="btn"
                    onClick={() => void stopSession()}
                    disabled={!!busy}
                  >
                    {busy === 'shareStop' ? '停止中…' : '停止当前桌面会话'}
                  </button>
                </div>
              )}

              {sharing && (
                <div className="remote-share-frame">
                  {frameUrl ? (
                    <img src={frameUrl} alt="共享窗口画面" />
                  ) : (
                    <div className="field-note">
                      {frameErr ? `暂时拿不到画面：${frameErr}` : '正在读取第一帧画面…'}
                    </div>
                  )}
                  {frameUrl && frameErr && (
                    <div className="field-note remote-err">{frameErr}</div>
                  )}
                </div>
              )}

              {shareNote && <p className="field-note">{shareNote}</p>}
              {shareErr && <p className="field-note remote-err">{shareErr}</p>}
            </div>
          )}

          {!st.enabled && (
            <button className="btn primary" onClick={() => void enable()} disabled={!!busy}>
              {busy === 'enable' ? '启用中…' : '启用远程访问'}
            </button>
          )}

          {note && <p className="field-note">{note}</p>}
          {err && <p className="field-note remote-err">{err}</p>}
        </div>
      )}
    </>
  );
}