//! 一次 run 的取消信号。
//!
//! ## 为什么是协作式，而不是直接把整轮 future drop 掉
//!
//! 抢占式取消看着痛快，`tokio::select!` 一挂就行，但事件流会缺一条终态：
//! 那一轮在回放里既没有交付、也没有失败、更没有"被人叫停"，看起来像凭空消失。
//! 而且 `finish_run` 不会执行，会话表里会留一行永远没有 summary 的轮次 ——
//! 下一轮拿历史时，它会被当成"上一轮没给出结论"。
//!
//! 所以这里只发信号，由编排器在**它自己挑的检查点**收尾：发 `run.cancelled`、
//! 写一条说明中止的 summary、正常关闭 run、释放串行锁。
//! 单次模型请求本身是可中断的：`runtime::llm` 把 `complete()` 包在 `select!` 里，
//! 取消一响就把请求 future 丢掉、HTTP 连接直接断，不用等它把话说完。
//! 仍在跑的只剩工具调用（会自己看 `cancel` 标志），所以停止的延迟是毫秒级。
//!
//! ## 为什么用 watch 而不是 AtomicBool
//!
//! 光有 `AtomicBool` 的话，卡在审批等待（最长 180s）里的那一轮得等超时才肯看一眼标志，
//! "停止"按钮会像坏了一样。`watch::Receiver::changed()` 可以被 await，
//! 取消的瞬间就把等待中的分支唤醒。

use std::sync::OnceLock;

use tokio::sync::watch;

/// 服务端持有的那一半。只负责"喊停"。
#[derive(Debug, Clone)]
pub struct CancelHandle {
    tx: watch::Sender<bool>,
}

impl CancelHandle {
    /// 幂等。重复点"停止"不该报错，也不该把状态翻回去。
    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }
}

/// 编排器持有的那一半。只读，不能喊停 —— 避免某段业务逻辑自己把整轮掐了。
#[derive(Debug, Clone)]
pub struct CancelToken {
    rx: watch::Receiver<bool>,
}

impl CancelToken {
    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    /// 等到被取消。已经取消了就立刻返回。
    ///
    /// `changed()` 返回 Err 表示所有 Sender 都没了 —— 正常路径下不会发生
    /// （`never()` 用一个全局 Sender 兜着），真发生了也应当成"可以收尾"，
    /// 否则等待分支会永远挂着。
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let mut rx = self.rx.clone();
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::never()
    }
}

impl CancelToken {
    /// 给 `Orchestrator::run()`、demo 和大部分单测用：一个永不触发的信号。
    ///
    /// Sender 必须活到进程结束：一旦被 drop，`changed()` 会立刻返回 Err，
    /// `cancelled()` 就会把"正常等待"误判成"已取消"。用 OnceLock 全局留一个，
    /// 每次只派生新的 Receiver，不会随调用次数泄漏。
    pub fn never() -> Self {
        static KEEP: OnceLock<watch::Sender<bool>> = OnceLock::new();
        let rx = KEEP.get_or_init(|| watch::channel(false).0).subscribe();
        CancelToken { rx }
    }
}

/// 每轮开一对。串行锁保证同一时刻只有一个 run，所以服务端只需要留一个槽。
pub fn pair() -> (CancelHandle, CancelToken) {
    let (tx, rx) = watch::channel(false);
    (CancelHandle { tx }, CancelToken { rx })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn cancel_wakes_a_waiter_instead_of_making_it_poll() {
        let (h, t) = pair();
        assert!(!t.is_cancelled());
        let waiter = tokio::spawn({
            let t = t.clone();
            async move { t.cancelled().await }
        });
        // 给 waiter 一点时间真正挂到 changed() 上，否则测的是"启动前已取消"那条快路径
        tokio::time::sleep(Duration::from_millis(10)).await;
        h.cancel();
        tokio::time::timeout(Duration::from_millis(300), waiter)
            .await
            .expect("取消没能把等待中的分支唤醒")
            .unwrap();
        assert!(t.is_cancelled());
    }

    #[tokio::test]
    async fn cancelling_twice_is_harmless_and_already_cancelled_returns_at_once() {
        let (h, t) = pair();
        h.cancel();
        h.cancel();
        tokio::time::timeout(Duration::from_millis(50), t.cancelled())
            .await
            .expect("已取消时 cancelled() 必须立即返回");
    }

    #[tokio::test]
    async fn the_never_token_does_not_look_cancelled_when_its_sender_is_gone() {
        // 这条守的是"OnceLock 里的 Sender 不能丢"：丢了的话任何等待分支都会瞬间结束，
        // 表现是每一轮刚开工就被自己中止。
        let t = CancelToken::never();
        assert!(!t.is_cancelled());
        let r = tokio::time::timeout(Duration::from_millis(30), t.cancelled()).await;
        assert!(r.is_err(), "never 的等待不该自己返回：{r:?}");
    }

    #[tokio::test]
    async fn clones_see_the_same_signal() {
        let (h, t) = pair();
        let t2 = t.clone();
        h.cancel();
        assert!(t.is_cancelled() && t2.is_cancelled());
    }
}
