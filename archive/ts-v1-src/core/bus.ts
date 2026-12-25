/**
 * 事件总线：分配 seq、落库、扇出订阅。
 *
 * 这是全系统唯一的写入点。任何模块想让状态变化被看见，只能通过 emit()。
 * 好处是 seq 与持久化天然对齐，回放顺序永远不会错。
 *
 * 注意顺序：先落库再广播。宁可慢一帧，也不要出现「画面看见了但日志里没有」——
 * 那种不一致在排障时是无法证伪的。
 */
import type { ActorId, EventId, RunId } from '../shared/entities.ts';
import {
  makeEvent,
  type AppEvent,
  type EventOf,
  type EventPayloadMap,
  type EventType,
} from '../shared/events.ts';
import type { Store } from './store.ts';

export interface EmitMeta {
  origin: ActorId;
  correlation: RunId;
  target?: ActorId;
  causation?: EventId;
}

/** 绑定好 run 与 origin 之后的发射器签名 —— 业务代码只关心 type + payload */
export type ScopedEmit = <T extends EventType>(
  type: T,
  payload: EventPayloadMap[T],
  extra?: { target?: ActorId; causation?: EventId },
) => EventOf<T>;

export type Listener = (e: AppEvent) => void;

export class EventBus {
  private seq = new Map<string, number>();
  private listeners = new Set<Listener>();
  private readonly store: Store;
  private readonly now: () => number;

  constructor(store: Store, now: () => number = Date.now) {
    this.store = store;
    this.now = now;
  }

  emit<T extends EventType>(type: T, payload: EventPayloadMap[T], meta: EmitMeta): EventOf<T> {
    const next = (this.seq.get(meta.correlation) ?? 0) + 1;
    this.seq.set(meta.correlation, next);

    const event = makeEvent(type, payload, {
      origin: meta.origin,
      correlation: meta.correlation,
      target: meta.target,
      causation: meta.causation,
      seq: next,
      now: this.now,
    });

    // 泛型收窄在运行期不存在，这里只能断言：外部看到的是精确类型，内部统一按联合处理
    const asUnion = event as unknown as AppEvent;
    this.store.appendEvent(asUnion);
    for (const fn of this.listeners) {
      try {
        fn(asUnion);
      } catch {
        // 订阅方崩了不能连带编排：这是总线的基本义务
      }
    }
    return event;
  }

  /** 给某个 run 绑一个便捷发射器，省掉每次重复传 correlation / origin */
  scoped(runId: RunId, origin: ActorId): ScopedEmit {
    return (type, payload, extra) =>
      this.emit(type, payload, { origin, correlation: runId, ...extra });
  }

  subscribe(fn: Listener): () => void {
    this.listeners.add(fn);
    return () => {
      this.listeners.delete(fn);
    };
  }
}
