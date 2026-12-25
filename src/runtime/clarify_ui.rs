//! 走 UI 的追问：把 `clarify.requested` 摆到人面前，等一段文字回来。
//!
//! 和 [`super::approval_ui`] 是同一套骨架，但有一条**方向相反**的默认值：
//!
//! - 审批没人理会 → 过期，等于拒绝（拿不准就不做危险动作）；
//! - 追问没人理会 → 返回 `None`，主助理**照常开工**（拿不准也要干活，只是可能没那么贴）。
//!
//! 这两条相反的默认值不是随手定的。把追问也做成"超时即中止"，
//! 结果就是"用户去泡了杯咖啡，回来发现任务没了"——比问错还糟。
//!
//! 另外三条和审批一致：不认识的 id 一律不认（防伪造）、同一张单只能答一次、
//! 锁必须在 await 之前释放（否则一个人不回答会卡住所有其他追问）。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::oneshot;

use crate::runtime::{ClarifyBroker, ClarifyRequest};

pub struct UiClarifyBroker {
    /// clarify id → (唤醒通道, 请求快照)。快照只用于工作台收件箱展示问题。
    pending: Mutex<HashMap<String, (oneshot::Sender<String>, ClarifyRequest)>>,
    /// 等多久。追问是"顺带问一句"，不是"这道门过不去"；
    /// 60 秒够人看一眼并回答，超时就按"没答"继续，不再把整轮锁死两分钟。
    timeout: Duration,
    by: String,
}

impl UiClarifyBroker {
    pub fn new() -> Self {
        UiClarifyBroker {
            pending: Mutex::new(HashMap::new()),
            timeout: Duration::from_secs(60),
            by: "user:me".into(),
        }
    }

    pub fn with_timeout(mut self, d: Duration) -> Self {
        self.timeout = d;
        self
    }

    pub fn with_by(mut self, by: &str) -> Self {
        self.by = by.to_string();
        self
    }

    /// UI 提交了答案。返回 false = 这张单已不在等待中（重复提交 / 已超时）。
    ///
    /// 空白答案按"没答"处理（返回 false 让前端知道没生效），
    /// 而不是当成 `Some("")` —— 一个空字符串会让 planner 以为"用户说了，
    /// 但是什么都没说"，比没答更容易误导它。
    pub fn resolve(&self, clarify_id: &str, answer: &str) -> bool {
        let answer = answer.trim();
        if answer.is_empty() {
            return false;
        }
        let entry = {
            let mut g = self.pending.lock().unwrap();
            g.remove(clarify_id)
        };
        match entry {
            Some((tx, _req)) => tx.send(answer.to_string()).is_ok(),
            None => false,
        }
    }

    pub fn pending_ids(&self) -> Vec<String> {
        let g = self.pending.lock().unwrap();
        g.keys().cloned().collect()
    }

    /// 待追问的完整请求快照（工作台收件箱展示问题 / 选项用）。
    pub fn pending_requests(&self) -> Vec<ClarifyRequest> {
        let g = self.pending.lock().unwrap();
        g.values().map(|(_, req)| req.clone()).collect()
    }

    /// 整轮被叫停。把还挂着的单全部作废，返回清掉了几张。
    ///
    /// 这里**必须主动清理**：`ask_clarify` 用 `select!` 抢在取消分支返回时，
    /// `ask()` 这个 future 会被直接 drop，而它注册进 map 的 Sender 不会自己消失 ——
    /// 于是 `/api/health` 里 `pendingClarifications` 永远不空，
    /// 用户之后答的每一句都会石沉大海。
    /// 取出后直接 drop Sender，等待方（如果还在）会收到 `RecvError` → 按"没人答"收尾。
    pub fn cancel_all(&self) -> usize {
        let senders: Vec<_> = {
            let mut g = self.pending.lock().unwrap();
            g.drain().map(|(_, (tx, _req))| tx).collect()
        };
        let n = senders.len();
        drop(senders);
        n
    }
}

impl Default for UiClarifyBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl ClarifyBroker for UiClarifyBroker {
    fn by(&self) -> String {
        self.by.clone()
    }

    fn ask<'a>(&'a self, req: ClarifyRequest) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let id = req.clarify_id.to_string();
            let (tx, rx) = oneshot::channel();
            {
                let mut g = self.pending.lock().unwrap();
                g.insert(id.clone(), (tx, req.clone()));
            }

            let got = tokio::time::timeout(self.timeout, rx).await;
            // 无论走哪条路径都清残留：留在 map 里的作废单被答一次，
            // 就会把一段早已没人听的话塞进一个已经结束的 await
            self.pending.lock().unwrap().remove(&id);

            match got {
                Ok(Ok(a)) => Some(a),
                // 发送端被丢弃 / 超时：都当成"没人回答"，让主助理按假设继续
                Ok(Err(_)) | Err(_) => None,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entity::AgentId;
    use crate::domain::ids::ClarifyId;
    use std::sync::Arc;

    fn request(id: &str) -> ClarifyRequest {
        ClarifyRequest {
            clarify_id: ClarifyId::from_raw(id),
            question: "这批数据指哪些？".into(),
            hint: None,
            options: vec![],
            task_id: None,
            agent_id: AgentId::from_raw("planner"),
        }
    }

    async fn wait_until_pending(broker: &UiClarifyBroker) {
        for _ in 0..60 {
            if !broker.pending_ids().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    #[tokio::test]
    async fn answer_from_ui_unblocks_the_waiter() {
        let broker = Arc::new(UiClarifyBroker::new());
        let b2 = broker.clone();
        let waiter = tokio::spawn(async move { b2.ask(request("ask_1")).await });
        wait_until_pending(&broker).await;

        assert!(broker.resolve("ask_1", "  就用 7 月那批  "));
        assert_eq!(
            waiter.await.unwrap().as_deref(),
            Some("就用 7 月那批"),
            "答案要 trim 过再交出去，否则模型会以为用户打了一堆空格"
        );
        assert!(broker.pending_ids().is_empty());
    }

    #[tokio::test]
    async fn timeout_means_no_answer_not_failure() {
        // 这一条是默认值的方向问题：追问超时必须让主助理继续干活
        let broker = UiClarifyBroker::new().with_timeout(Duration::from_millis(20));
        assert_eq!(broker.ask(request("ask_1")).await, None);
        assert!(broker.pending_ids().is_empty());
    }

    #[tokio::test]
    async fn blank_answer_is_not_an_answer() {
        let broker = Arc::new(UiClarifyBroker::new());
        let b2 = broker.clone();
        let waiter = tokio::spawn(async move { b2.ask(request("ask_1")).await });
        wait_until_pending(&broker).await;

        assert!(!broker.resolve("ask_1", "   "), "空答案不该被当成回答");
        // 单子还在等 —— 用户还有机会好好答一次
        assert_eq!(broker.pending_ids().len(), 1);
        assert!(broker.resolve("ask_1", "7 月"));
        assert_eq!(waiter.await.unwrap().as_deref(), Some("7 月"));
    }

    #[tokio::test]
    async fn unknown_id_is_ignored() {
        let broker = UiClarifyBroker::new();
        assert!(!broker.resolve("ask_forged", "随便乱答"));
    }

    #[tokio::test]
    async fn second_answer_on_same_id_does_nothing() {
        let broker = Arc::new(UiClarifyBroker::new());
        let b2 = broker.clone();
        let waiter = tokio::spawn(async move { b2.ask(request("ask_1")).await });
        wait_until_pending(&broker).await;
        assert!(broker.resolve("ask_1", "第一次"));
        assert!(!broker.resolve("ask_1", "第二次"), "同一张单不能被改答");
        assert_eq!(waiter.await.unwrap().as_deref(), Some("第一次"));
    }
}
