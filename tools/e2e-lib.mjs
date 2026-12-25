// e2e 共用：工作区与清场。
// 工作区目录名带 pid —— 每次跑都是全新目录，测试正确性不依赖"上一轮删干净"。
// 为什么删除只"尽力而为"：宿主环境会给 node 注入 safe-delete shim，
// 会话累计删除超过阈值（50 个文件）就抛 SAFE_DELETE_BULK_CONFIRM_REQUIRED，
// 让"测试已全过、只是收尾清场"的脚本以崩溃告终，被外层循环误判为失败。
// ui-verify.mjs 早期就踩过同一坑（见其 Edge profile 注释），这里是同一对策。
import { rmSync } from 'node:fs';

export function workspaceDir(name) {
  return `data/${name}-ws-${process.pid}`;
}

export function safeRm(dir) {
  try {
    rmSync(dir, { recursive: true, force: true });
  } catch (e) {
    const msg = String(e?.message ?? e).split('\n')[0];
    console.log(`[清理] ${dir} 没删掉（${msg}）—— 不影响测试结果，可手动删`);
  }
}
