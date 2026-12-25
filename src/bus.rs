//! 事件总线 —— **全系统唯一的事件写入点**。
//!
//! 它做四件事，顺序不可换：
//!  1. 分配 `seq`（per run 单调递增，从 1 开始）
//!  2. 盖上时间戳与协议版本
//!  3. **先落库**，再广播
//!  4. 通知订阅者，且订阅者 panic 不能牵连调用方
//!
//! 第 3 步的顺序是刻意的：先广播后落库，一旦落库失败，3D 层已经演完了一段
//! 无法回放的动画。先落库后广播，最坏情况是画面慢半拍，但历史绝不会缺。
//!
//! 重入限制：订阅者里**不要**再调 `emit`。锁在通知前已释放，所以不会死锁，
//! 但会产生"事件里套事件"的顺序歧义 —— 需要级联就由编排层显式发。

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

use crate::domain::event::{Event, EventBody, EventId, RunId, PROTOCOL_VERSION};
use crate::domain::ids::ActorId;
use crate::store::{Store, StoreError};

pub type Listener = Arc<dyn Fn(&Event) + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum BusError {
    #[error("落库失败，事件未广播：{0}")]
    Store(#[from] StoreError),
    #[error("总线内部状态被 poison（某个持有者 panic 了）：{0}")]
    Poisoned(String),
}

/// 待发事件。`seq` / `ts` / `id` / `v` 由总线填，调用方填不出错。
#[derive(Clone, Debug)]
pub struct EventDraft {
    pub body: EventBody,
    pub origin: ActorId,
    pub target: Option<ActorId>,
    pub correlation: RunId,
    pub causation: Option<EventId>,
}

impl EventDraft {
    pub fn new(correlation: &RunId, origin: impl Into<ActorId>, body: EventBody) -> Self {
        EventDraft {
            body,
            origin: origin.into(),
            target: None,
            correlation: correlation.clone(),
            causation: None,
        }
    }

    pub fn to(mut self, target: impl Into<ActorId>) -> Self {
        self.target = Some(target.into());
        self
    }

    pub fn caused_by(mut self, id: &EventId) -> Self {
        self.causation = Some(id.clone());
        self
    }
}

struct Inner {
    store: Box<dyn Store>,
    seq: HashMap<RunId, u64>,
    listeners: Vec<Listener>,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
    /// 已发出的条数（订阅者用来做断言）
    emitted: u64,
}

pub struct EventBus {
    inner: Mutex<Inner>,
}

impl EventBus {
    pub fn new(store: Box<dyn Store>) -> Self {
        Self::with_clock(store, Box::new(now_ms))
    }

    /// 注入时钟。测试里需要固定时间，否则断言会随运行时刻漂。
    pub fn with_clock(store: Box<dyn Store>, now: Box<dyn Fn() -> i64 + Send + Sync>) -> Self {
        EventBus {
            inner: Mutex::new(Inner {
                store,
                seq: HashMap::new(),
                listeners: Vec::new(),
                now,
                emitted: 0,
            }),
        }
    }

    pub fn subscribe(&self, f: Listener) {
        self.lock().listeners.push(f);
    }

    pub fn unsubscribe_all(&self) {
        self.lock().listeners.clear();
    }

    /// 发事件。返回落库后的完整事件（带 seq 与 id）。
    pub fn emit(&self, draft: EventDraft) -> Result<Event, BusError> {
        let (event, listeners) = {
            let mut g = self.lock();

            let seq = {
                // 内存里的计数器是权威，但它**只覆盖本进程见过的事件**。
                // 服务重启后再往一个老 run 上补事件（比如"事后回滚"），
                // 计数器会从 0 重新数，于是 seq=1 撞上库里已有的一条 ——
                // 主键冲突，或者更糟：回放顺序错乱。
                // 所以第一次见到某个 run 时，先把水位从库里捞上来。
                if !g.seq.contains_key(&draft.correlation) {
                    let from_store = g.store.max_seq(&draft.correlation).unwrap_or(0);
                    g.seq.insert(draft.correlation.clone(), from_store);
                }
                let counter = g.seq.entry(draft.correlation.clone()).or_insert(0);
                *counter += 1;
                *counter
            };
            let event = Event {
                id: EventId::new(),
                seq,
                ts: (g.now)(),
                origin: draft.origin,
                target: draft.target,
                correlation: draft.correlation,
                causation: draft.causation,
                v: PROTOCOL_VERSION,
                body: draft.body,
            };

            g.store.append(&event).map_err(|e| {
                // 落库失败就把 seq 退回去，否则后续事件会出现空洞
                let counter = g.seq.entry(event.correlation.clone()).or_insert(1);
                *counter -= 1;
                BusError::Store(e)
            })?;
            g.emitted += 1;

            // 先克隆监听器再释放锁：订阅者做慢操作也不能阻塞下一次 emit
            (event, g.listeners.clone())
        };

        for l in listeners {
            // 订阅方崩了不能连带编排。这是总线的基本义务 ——
            // 3D 层一个渲染 bug 把整个任务链搞挂，是绝不能接受的
            let _ = catch_unwind(AssertUnwindSafe(|| l(&event)));
        }

        Ok(event)
    }

    pub fn emitted_count(&self) -> u64 {
        self.lock().emitted
    }

    /// 某个 run 已经发出到第几条
    pub fn current_seq(&self, run: &RunId) -> u64 {
        self.lock().seq.get(run).copied().unwrap_or(0)
    }

    /// 从库/内存里取出某个 run 的完整事件流（回放用）
    pub fn events_of(&self, run: &RunId) -> Result<Vec<Event>, BusError> {
        let g = self.lock();
        g.store.events_of(run).map_err(BusError::Store)
    }

    /// 进程重启后，把库里已有的 seq 水位线接上。
    ///
    /// 不接的话 seq 会从 1 重新开始，与历史事件撞号 —— 回放顺序立刻乱掉。
    pub fn restore_seq(&self, run: &RunId) -> Result<u64, BusError> {
        let max = {
            let g = self.lock();
            g.store.max_seq(run).map_err(BusError::Store)?
        };
        self.lock().seq.insert(run.clone(), max);
        Ok(max)
    }

    /// 借用底层 store 做一次操作（登记 run、落投影、收尾等）。
    ///
    /// 放在总线里而不是把 store 单独传出去，是为了保证**只有一处写入口**：
    /// 想动存储，必须经过总线，绕不开 seq 与广播。
    pub fn with_store<R>(
        &self,
        f: impl FnOnce(&mut dyn Store) -> Result<R, StoreError>,
    ) -> Result<R, BusError> {
        let mut g = self.lock();
        f(g.store.as_mut()).map_err(BusError::Store)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(p) => panic!("事件总线被 poison：{}", p),
        }
    }
}

/// 系统时钟，epoch 毫秒
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entity::{AgentId, AgentState};
    use crate::domain::event::AgentStatusPayload;
    use crate::store::MemStore;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn status_body() -> EventBody {
        EventBody::AgentStatus(AgentStatusPayload {
            agent_id: AgentId::from_raw("agent:a"),
            state: AgentState::Working,
            previous: None,
            task_id: None,
            progress: None,
            detail: None,
        })
    }

    fn bus() -> EventBus {
        EventBus::new(Box::new(MemStore::new()))
    }

    #[test]
    fn seq_starts_at_one_and_increments_per_run() {
        let b = bus();
        let r1 = RunId::from_raw("run_1");
        let r2 = RunId::from_raw("run_2");
        assert_eq!(
            b.emit(EventDraft::new(&r1, "system:t", status_body()))
                .unwrap()
                .seq,
            1
        );
        assert_eq!(
            b.emit(EventDraft::new(&r1, "system:t", status_body()))
                .unwrap()
                .seq,
            2
        );
        // 不同 run 的 seq 各自独立
        assert_eq!(
            b.emit(EventDraft::new(&r2, "system:t", status_body()))
                .unwrap()
                .seq,
            1
        );
    }

    #[test]
    fn listener_panic_does_not_kill_the_bus() {
        let b = bus();
        b.subscribe(Arc::new(|_| panic!("3D 层崩了")));
        let hits = Arc::new(AtomicU64::new(0));
        let h = hits.clone();
        b.subscribe(Arc::new(move |_| {
            h.fetch_add(1, Ordering::SeqCst);
        }));

        let r = RunId::from_raw("run_1");
        assert!(b
            .emit(EventDraft::new(&r, "system:t", status_body()))
            .is_ok());
        assert!(b
            .emit(EventDraft::new(&r, "system:t", status_body()))
            .is_ok());
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "一个订阅者崩了，另一个必须照常收到"
        );
    }

    #[test]
    fn restore_seq_continues_instead_of_colliding() {
        let b = bus();
        let r = RunId::from_raw("run_1");
        b.emit(EventDraft::new(&r, "system:t", status_body()))
            .unwrap();
        b.emit(EventDraft::new(&r, "system:t", status_body()))
            .unwrap();
        // 模拟进程重启：新总线接旧库
        let events = b.events_of(&r).unwrap();
        let b2 = EventBus::new(Box::new(MemStore::with_events(events)));
        assert_eq!(b2.restore_seq(&r).unwrap(), 2);
        assert_eq!(
            b2.emit(EventDraft::new(&r, "system:t", status_body()))
                .unwrap()
                .seq,
            3
        );
    }
}
