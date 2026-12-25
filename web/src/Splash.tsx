/**
 * 启动视频层：最多盖 1.8 秒就淡出，让界面从三边弹入；
 * 但视频**继续播到最后一帧**，播完把末帧交给背景，再卸载这一层。
 *
 * 用户明确的规则：
 * - 没有跳过按钮，也不等视频播完才放人；
 * - 视频不是被切断：界面出来之后它还在下面继续跑，最后停在末帧；
 * - 界面在底层照常挂载，视频只盖在上面这一层。
 *
 * 截帧的坑（上一版踩过的，别再踩）：
 * - 视频还没解码就 drawImage 会画出**纯黑**且不报错，存进 localStorage
 *   就是永久黑背景 —— 所以 `looksLikePhoto()` 先验：黑场/过曝/纯色一律不存。
 * - 截不到帧不打紧：App 那边 `boot-last.jpg` 已经无条件铺在底下了，这里返 null 就好。
 */
import { useEffect, useRef, useState } from 'react';

const VIDEO_SRC = '/media/boot.mp4';
/** 界面什么时候出来；不是视频的结束时间。 */
const SPLASH_REVEAL_MS = 1800;
/** 视频坏掉/永不结束时，最多再等这么久就强制收尾，别让残影留一辈子。 */
const SPLASH_FORCE_END_MS = 16_000;

/** 缩到 64 宽算亮度均值与标准差，判"这是不是一张真照片"。 */
function looksLikePhoto(canvas: HTMLCanvasElement): boolean {
  const c = document.createElement('canvas');
  c.width = 64;
  c.height = 36;
  const g = c.getContext('2d');
  if (!g) return false;
  g.drawImage(canvas, 0, 0, 64, 36);
  const { data } = g.getImageData(0, 0, 64, 36);
  let sum = 0;
  let sumSq = 0;
  const n = data.length / 4;
  for (let i = 0; i < data.length; i += 4) {
    const l = 0.2126 * data[i] + 0.7152 * data[i + 1] + 0.0722 * data[i + 2];
    sum += l;
    sumSq += l * l;
  }
  const mean = sum / n;
  const std = Math.sqrt(Math.max(0, sumSq / n - mean * mean));
  // 纯黑(<8)、过曝(>248)、几乎纯色(std<6)都不当帧
  return mean > 8 && mean < 248 && std > 6;
}

export function Splash({ onDone }: { onDone: (frame: string | null) => void }) {
  const videoRef = useRef<HTMLVideoElement>(null);
  const doneRef = useRef(false);
  const [revealed, setRevealed] = useState(false);

  useEffect(() => {
    const v = videoRef.current;
    if (!v) return;
    const finish = () => {
      if (doneRef.current) return;
      doneRef.current = true;
      // 截当前帧（正常路径是末帧）。try/catch：跨域 taint 或解码半途失败
      // 都不该把人卡在片头
      let frame: string | null = null;
      try {
        const c = document.createElement('canvas');
        c.width = v.videoWidth || 1280;
        c.height = v.videoHeight || 720;
        const g = c.getContext('2d');
        if (g && v.videoWidth) {
          g.drawImage(v, 0, 0);
          if (looksLikePhoto(c)) frame = c.toDataURL('image/jpeg', 0.82);
        }
      } catch {
        // 截不到就算了 —— 兜底图还在
      }
      onDone(frame);
    };
    // 启动片只按 1x 播放。WebView 在界面动画/毛玻璃同时跑时可能丢帧，
    // 这里显式钉死速率，避免任何上游把它当“可追帧”的视频加速到结尾。
    v.defaultPlaybackRate = 1;
    v.playbackRate = 1;
    const keepRate = () => {
      if (v.playbackRate !== 1) v.playbackRate = 1;
    };
    v.addEventListener('ratechange', keepRate);
    // 到点只让界面出来，**不卸载视频**：它继续播到 ended。
    const revealTimer = window.setTimeout(() => setRevealed(true), SPLASH_REVEAL_MS);
    const forceTimer = window.setTimeout(finish, SPLASH_FORCE_END_MS);
    v.addEventListener('ended', finish);
    v.addEventListener('error', finish);
    v.play().catch(() => {
      // 自动播放被拦：界面照样到点出现；视频层由 forceTimer 收尾
    });
    return () => {
      window.clearTimeout(revealTimer);
      window.clearTimeout(forceTimer);
      v.removeEventListener('ended', finish);
      v.removeEventListener('error', finish);
      v.removeEventListener('ratechange', keepRate);
    };
  }, [onDone]);

  return (
    <div className={`splash${revealed ? ' splash-revealed' : ''}`}>
      <video ref={videoRef} src={VIDEO_SRC} muted playsInline autoPlay className="splash-video" />
    </div>
  );
}
