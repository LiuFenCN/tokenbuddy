/**
 * 头像：默认头像库 + 上传后裁剪取景。
 *
 * 为什么不是直接把原图塞进 localStorage：
 * - 一张手机照片 3MB，localStorage 总共只有 5MB 左右，贴两三次就满了；
 * - 头像在消息里只显示 28px，原图既没必要，也会让每次开窗都解码一张大图。
 * 所以这里统一裁成 256×256 的 JPEG（几十 KB），并把取景范围交给用户自己拖。
 */
import { useEffect, useRef, useState } from 'react';

export type AvatarRole = 'user' | 'assistant';
export type AvatarShape = 'circle' | 'rounded';
export type AvatarSize = 'sm' | 'md' | 'lg';

const AVATAR_KEY = (role: AvatarRole) => `tb.avatar.${role}`;
const AVATAR_LOOK_KEY = 'tb.avatar.look';
/** 已从服务端同步到哪个版本（体积+时间戳）。版本没变就不再拉图。 */
const AVATAR_VERSION_KEY = (role: AvatarRole) => `tb.avatar.v.${role}`;
const AVATAR_SIZE_PX: Record<AvatarSize, number> = { sm: 28, md: 36, lg: 48 };

export function avatarLook(): { size: AvatarSize; shape: AvatarShape } {
  try {
    const saved = JSON.parse(localStorage.getItem(AVATAR_LOOK_KEY) || '{}') as {
      size?: AvatarSize;
      shape?: AvatarShape;
    };
    return {
      size: saved.size === 'sm' || saved.size === 'lg' ? saved.size : 'md',
      shape: saved.shape === 'circle' ? 'circle' : 'rounded',
    };
  } catch {
    return { size: 'md', shape: 'rounded' };
  }
}

/** 头像尺寸/形状是全局显示偏好，写到根节点上让所有消息一次跟着变。 */
export function applyAvatarLook(size: AvatarSize, shape: AvatarShape): void {
  try {
    localStorage.setItem(AVATAR_LOOK_KEY, JSON.stringify({ size, shape }));
  } catch {
    // 存不下只影响下次启动，当前这次照样生效
  }
  document.documentElement.style.setProperty('--avatar-size', `${AVATAR_SIZE_PX[size]}px`);
  document.documentElement.style.setProperty(
    '--avatar-radius',
    shape === 'circle' ? '999px' : '10px',
  );
  document.documentElement.dataset.avatarShape = shape;
}

function svgAvatar(emoji: string, from: string, to: string): string {
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="256" height="256" viewBox="0 0 256 256">
<defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1">
<stop offset="0" stop-color="${from}"/><stop offset="1" stop-color="${to}"/>
</linearGradient></defs>
<rect width="256" height="256" fill="url(#g)"/>
<circle cx="128" cy="128" r="88" fill="rgba(255,255,255,.10)"/>
<text x="128" y="166" font-size="120" text-anchor="middle">${emoji}</text>
</svg>`;
  return `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`;
}

/** 默认头像：不依赖外部图床，断网也能用。 */
export const PRESET_AVATARS: { id: string; label: string; src: string }[] = [
  { id: 'cat', label: '猫', src: svgAvatar('🐱', '#f1b183', '#c96b42') },
  { id: 'fox', label: '狐狸', src: svgAvatar('🦊', '#f6c27a', '#d97a3f') },
  { id: 'panda', label: '熊猫', src: svgAvatar('🐼', '#c9d4d6', '#7e9397') },
  { id: 'robot', label: '机器人', src: svgAvatar('🤖', '#9eb7cf', '#637f9b') },
  { id: 'moon', label: '月亮', src: svgAvatar('🌙', '#b6a9d8', '#77679d') },
  { id: 'leaf', label: '叶子', src: svgAvatar('🍀', '#9fc994', '#5f8f61') },
];

const DEFAULT_ASSISTANT_AVATAR = PRESET_AVATARS[0].src;
const DEFAULT_USER_AVATAR = PRESET_AVATARS[4].src;

/** 子 Agent 也要有脸：按岗位 id 固定分一张，用户改 id 也不会掉回文字首字。 */
export function defaultAgentAvatar(id: string): string {
  switch (id) {
    case 'files':
      return PRESET_AVATARS[2].src;
    case 'browser':
      return PRESET_AVATARS[1].src;
    case 'writer':
      return PRESET_AVATARS[4].src;
    case 'runner':
      return PRESET_AVATARS[3].src;
    case 'planner':
      return DEFAULT_ASSISTANT_AVATAR;
    default:
      return PRESET_AVATARS[5].src;
  }
}

export function avatarKind(src: string): 'image' | 'video' {
  return /^data:video\/|^blob:.*video/i.test(src) || /\.(mp4|webm|mov)(\?|$)/i.test(src)
    ? 'video'
    : 'image';
}

/** 头像不再支持视频。
 *
 * 一屏几十条消息各带一个 `<video autoPlay loop>`，就是几十个独立解码器；
 * 实测什么都不干，GPU 的 Video Decode 也被吃到 40%+。动图（WebP / GIF）
 * 走图片解码，代价低一个数量级，观感一样 —— 所以视频这条路直接砍掉。
 *
 * 老数据（localStorage 里已经是 data:video）在启动时迁成静态帧，
 * 不让它继续在界面上解码。
 */
export function migrateVideoAvatars(): void {
  const roles: AvatarRole[] = ['assistant', 'user'];
  for (const role of roles) {
    let src = '';
    try {
      src = localStorage.getItem(AVATAR_KEY(role)) || '';
    } catch {
      continue;
    }
    if (avatarKind(src) !== 'video') continue;
    const v = document.createElement('video');
    v.muted = true;
    v.playsInline = true;
    v.preload = 'auto';
    v.src = src;
    let settled = false;
    const finish = (out: string | null) => {
      if (settled) return;
      settled = true;
      if (out) saveAvatar(role, out);
      else clearAvatar(role);
      v.removeAttribute('src');
      v.load();
    };
    v.addEventListener('loadeddata', () => {
      try {
        v.currentTime = Math.min(0.25, (v.duration || 1) / 2);
      } catch {
        finish(null);
      }
    });
    v.addEventListener('seeked', () => {
      try {
        const c = document.createElement('canvas');
        c.width = 256;
        c.height = 256;
        const g = c.getContext('2d');
        if (!g || !v.videoWidth) return finish(null);
        // cover：头像框是方的，原视频不是方的时裁中间，不拉伸
        const s = Math.max(256 / v.videoWidth, 256 / v.videoHeight);
        const w = v.videoWidth * s;
        const h = v.videoHeight * s;
        g.drawImage(v, (256 - w) / 2, (256 - h) / 2, w, h);
        finish(c.toDataURL('image/jpeg', 0.85));
      } catch {
        finish(null);
      }
    });
    v.addEventListener('error', () => finish(null));
    window.setTimeout(() => finish(null), 8000);
    v.load();
  }
}

export async function syncAvatarsFromServer(): Promise<void> {
  let manifest: Partial<Record<AvatarRole, string | null>>;
  try {
    const r = await fetch('/api/avatar/manifest', { cache: 'no-store' });
    if (!r.ok) return;
    manifest = (await r.json()) as Partial<Record<AvatarRole, string | null>>;
  } catch {
    return; // 服务端没起来就用本机那份，不报错也不清空
  }
  for (const role of ['assistant', 'user'] as AvatarRole[]) {
    const remote = manifest[role] || '';
    // 服务端没有这张 = 本机选的（比如内置默认图），不要拿空值覆盖本地
    if (!remote) continue;
    let local = '';
    try {
      local = localStorage.getItem(AVATAR_VERSION_KEY(role)) || '';
    } catch {
      continue;
    }
    if (local === remote) continue;
    try {
      const r = await fetch(`/api/avatar/${role}`, { cache: 'no-store' });
      if (!r.ok) continue;
      const blob = await r.blob();
      const url = await new Promise<string>((resolve, reject) => {
        const fr = new FileReader();
        fr.onload = () => resolve(String(fr.result ?? ''));
        fr.onerror = () => reject(fr.error);
        fr.readAsDataURL(blob);
      });
      if (!/^data:image\//.test(url)) continue;
      localStorage.setItem(AVATAR_KEY(role), url);
      localStorage.setItem(AVATAR_VERSION_KEY(role), remote);
      window.dispatchEvent(new Event('tb-avatar'));
    } catch {
      // 拉失败就继续用本机的，下一轮启动再试
    }
  }
}

export function AvatarMedia({
  src,
  className,
  alt = '',
}: {
  src: string;
  className?: string;
  alt?: string;
}) {
  // 历史遗留的视频地址在迁移完成前先按静态图渲染（迁移会把它换成 JPEG）。
  return <img className={className} src={src} alt={alt} />;
}

export function avatarOf(role: AvatarRole): string {
  try {
    const saved = localStorage.getItem(AVATAR_KEY(role));
    if (saved) return saved;
  } catch {
    // 读不到就落到内置默认：头像不该因为隐私模式空一块
  }
  return role === 'assistant' ? DEFAULT_ASSISTANT_AVATAR : DEFAULT_USER_AVATAR;
}

/** 把"服务端现在是什么版本"记在本机，下次启动版本没变就不必再下载。 */
function rememberVersion(role: AvatarRole, version: string | null): void {
  try {
    if (version) localStorage.setItem(AVATAR_VERSION_KEY(role), version);
    else localStorage.removeItem(AVATAR_VERSION_KEY(role));
  } catch {
    /* 存不下只影响下次多拉一次图 */
  }
}

/**
 * 头像除了本机，也在服务端留一份（`data/avatar/<role>.<ext>`）。
 * 只存 localStorage 的话，清一次缓存、换一个 WebView2 用户目录就没了，
 * 而且没法从外部换。写失败不影响界面：本机这份照样生效。
 */
function pushAvatar(role: AvatarRole, src: string): void {
  void fetch(`/api/avatar/${role}`, {
    method: 'PUT',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ data_url: src }),
  })
    .then((r) => (r.ok ? (r.json() as Promise<{ version?: string | null }>) : null))
    .then((body) => rememberVersion(role, body?.version ?? null))
    .catch(() => {
      /* 同步失败：本机还有那份，下次启动再对一次 */
    });
}

export function saveAvatar(role: AvatarRole, src: string): void {
  try {
    localStorage.setItem(AVATAR_KEY(role), src);
  } catch {
    // 写满时至少不要静默失败：界面会重新读一次，读到旧值用户能看出来
    console.warn('头像保存失败：本机存储可能已满');
  }
  window.dispatchEvent(new Event('tb-avatar'));
  pushAvatar(role, src);
}

export function clearAvatar(role: AvatarRole): void {
  try {
    localStorage.removeItem(AVATAR_KEY(role));
  } catch {
    /* 清不掉也不影响当前会话 */
  }
  rememberVersion(role, null);
  window.dispatchEvent(new Event('tb-avatar'));
  pushAvatar(role, '');
}

const STAGE = 300;

interface CropDialogProps {
  role: AvatarRole;
  src: string;
  onCancel: () => void;
  onDone: (dataUrl: string) => void;
}

/**
 * 裁剪弹窗：300×300 的取景框，底图按 cover 铺满。
 * 拖动 = 选范围，滑杆 = 缩放；确认后按同一套参数画到 256×256。
 */
export function AvatarCropDialog({ role, src, onCancel, onDone }: CropDialogProps) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const imgRef = useRef<HTMLImageElement | null>(null);
  const dragRef = useRef<{ x: number; y: number; ox: number; oy: number } | null>(null);
  const [ready, setReady] = useState(false);
  const [zoom, setZoom] = useState(1);
  const [offset, setOffset] = useState({ x: 0, y: 0 });
  const [natural, setNatural] = useState({ w: 0, h: 0 });

  useEffect(() => {
    const img = new Image();
    img.onload = () => {
      imgRef.current = img;
      setNatural({ w: img.naturalWidth, h: img.naturalHeight });
      setReady(true);
    };
    img.src = src;
    return () => {
      img.onload = null;
    };
  }, [src]);

  const baseScale = natural.w > 0 && natural.h > 0 ? Math.max(STAGE / natural.w, STAGE / natural.h) : 1;
  const drawScale = baseScale * zoom;

  /** 把绘制偏移夹在“不露出空白”的范围内。 */
  const clampOffset = (x: number, y: number, z: number) => {
    const overX = Math.max(0, (natural.w * baseScale * z - STAGE) / 2);
    const overY = Math.max(0, (natural.h * baseScale * z - STAGE) / 2);
    return {
      x: Math.max(-overX, Math.min(overX, x)),
      y: Math.max(-overY, Math.min(overY, y)),
    };
  };

  useEffect(() => {
    const canvas = canvasRef.current;
    const img = imgRef.current;
    if (!canvas || !img || !ready) return;
    const ctx = canvas.getContext('2d');
    if (!ctx) return;
    ctx.clearRect(0, 0, STAGE, STAGE);
    const w = natural.w * drawScale;
    const h = natural.h * drawScale;
    ctx.drawImage(img, STAGE / 2 - w / 2 + offset.x, STAGE / 2 - h / 2 + offset.y, w, h);
  }, [ready, drawScale, offset, natural]);

  useEffect(() => {
    setOffset((o) => clampOffset(o.x, o.y, zoom));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [zoom]);

  const confirm = () => {
    const img = imgRef.current;
    if (!img) return;
    const out = document.createElement('canvas');
    out.width = 256;
    out.height = 256;
    const ctx = out.getContext('2d');
    if (!ctx) return;
    const k = 256 / STAGE;
    const w = natural.w * drawScale * k;
    const h = natural.h * drawScale * k;
    ctx.fillStyle = '#111';
    ctx.fillRect(0, 0, 256, 256);
    ctx.drawImage(
      img,
      256 / 2 - w / 2 + offset.x * k,
      256 / 2 - h / 2 + offset.y * k,
      w,
      h,
    );
    onDone(out.toDataURL('image/jpeg', 0.9));
  };

  return (
    <div className="avatar-crop-mask" role="dialog" aria-modal="true" aria-label="裁剪头像">
      <div className="avatar-crop">
        <div className="avatar-crop-head">
          <b>{role === 'assistant' ? '裁剪助手头像' : '裁剪我的头像'}</b>
          <span>拖动选范围，滑杆放大</span>
        </div>
        <canvas
          ref={canvasRef}
          width={STAGE}
          height={STAGE}
          className="avatar-crop-stage"
          onPointerDown={(e) => {
            e.currentTarget.setPointerCapture(e.pointerId);
            dragRef.current = { x: e.clientX, y: e.clientY, ox: offset.x, oy: offset.y };
          }}
          onPointerMove={(e) => {
            const d = dragRef.current;
            if (!d) return;
            const next = clampOffset(d.ox + e.clientX - d.x, d.oy + e.clientY - d.y, zoom);
            setOffset(next);
          }}
          onPointerUp={() => {
            dragRef.current = null;
          }}
          onPointerCancel={() => {
            dragRef.current = null;
          }}
        />
        <div className="avatar-crop-zoom">
          <span>缩放</span>
          <input
            type="range"
            min="1"
            max="3"
            step="0.02"
            value={zoom}
            onChange={(e) => setZoom(Number(e.target.value))}
          />
          <span>{Math.round(zoom * 100)}%</span>
        </div>
        <div className="avatar-crop-actions">
          <button
            className="btn ghost"
            onClick={() => {
              setZoom(1);
              setOffset({ x: 0, y: 0 });
            }}
          >
            复位
          </button>
          <button className="btn ghost" onClick={onCancel}>
            取消
          </button>
          <button className="btn primary" onClick={confirm} disabled={!ready}>
            用这张
          </button>
        </div>
      </div>
    </div>
  );
}
