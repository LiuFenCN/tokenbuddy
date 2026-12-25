/**
 * WS 出站指令的唯一入口。
 *
 * 为什么单独一个模块而不是挂在 store 上：store 是纯 reducer，
 * 一旦它持有 socket，就会有人开始"在 reducer 里顺手发消息"，
 * 于是状态更新和网络副作用混在一起，回放和调试都变得不可预期。
 *
 * 这里只允许发**两种**反向指令：审批（点一下）和追问回答（打一段话）。
 * 想加别的之前先想清楚：它会不会让看板开始自己推断状态
 * （那就破坏了"事件流是唯一真相源"）。
 */
import type { ClientCommand } from './protocol';

let sock: WebSocket | null = null;

export function setSocket(s: WebSocket | null): void {
  sock = s;
}

export function isSocketOpen(): boolean {
  return sock !== null && sock.readyState === WebSocket.OPEN;
}

/** 返回 false 表示没连上 —— 调用方必须把这件事显式告诉用户，不能静默吞掉 */
export function sendApproval(
  approvalId: string,
  decision: 'approved' | 'denied',
  remember = false,
): boolean {
  if (!isSocketOpen()) return false;
  const cmd: ClientCommand = {
    type: 'approval',
    approvalId,
    decision,
    remember: decision === 'approved' && remember ? true : undefined,
  };
  try {
    sock!.send(JSON.stringify(cmd));
    return true;
  } catch {
    return false;
  }
}

/**
 * 回答一次追问。空答案不发 —— 服务端也会拒，但在这里先挡住能省一次
 * "我明明打了字却没生效"的困惑。
 */
export function sendClarify(clarifyId: string, answer: string): boolean {
  const text = answer.trim();
  if (!text || !isSocketOpen()) return false;
  const cmd: ClientCommand = { type: 'clarify', clarifyId, answer: text };
  try {
    sock!.send(JSON.stringify(cmd));
    return true;
  } catch {
    return false;
  }
}
