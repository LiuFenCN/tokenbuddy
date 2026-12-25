//! 走 UI 的审批：把 `approval.requested` 事件摆到人面前，等一个点击。
//!
//! 这是全系统**唯一**一个反向通道 —— 别的地方都是"事件单向流出去"，
//! 只有这里必须从 UI 流回来一个决定。所以它被单独关在一个模块里，
//! 而不是散在 serve 的 WS 循环里。
//!
//! 三条安全默认值，不能改：
//!
//! 1. **超时即过期。** 人不理它，不能变成"默认同意"。宁可卡住重来。
//! 2. **不认识的审批单 id 一律拒绝。** 允许前端凭空批准一个不存在的审批单，
//!    等于给了一条绕过后端的旁路。
//! 3. **同一张单只能投一次。** `oneshot` 天然保证 —— 第二次 `resolve` 找不到发送端。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::oneshot;

use crate::domain::event::ApprovalDecision;
use crate::runtime::{ApprovalBroker, ApprovalRequest};

pub struct UiApprovalBroker {
    /// 审批单 id → 唤醒通道。放进 map 的瞬间，等待中的 `decide` 就已经挂起了
    /// 审批单 id → (唤醒通道, 请求快照)。快照用来在「始终允许」时落精确规则。
    pending: Mutex<HashMap<String, (oneshot::Sender<ApprovalDecision>, ApprovalRequest)>>,
    /// 人多久不理就当过期。默认 3 分钟：够点一下，又不至于让整条链卡到天荒地老
    timeout: Duration,
    by: String,
}

impl UiApprovalBroker {
    pub fn new() -> Self {
        UiApprovalBroker {
            pending: Mutex::new(HashMap::new()),
            timeout: Duration::from_secs(180),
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

    /// UI 点了按钮。返回 false 表示这张单已经不在等待中（重复点击 / 已超时）。
    pub fn resolve(&self, approval_id: &str, decision: ApprovalDecision) -> bool {
        self.resolve_with(approval_id, decision).is_some()
    }

    /// 决议同时取出请求快照；服务端在「始终允许」时按快照落库。
    pub fn resolve_with(
        &self,
        approval_id: &str,
        decision: ApprovalDecision,
    ) -> Option<ApprovalRequest> {
        let entry = {
            let mut g = self.pending.lock().unwrap();
            g.remove(approval_id)
        };
        match entry {
            Some((tx, req)) => {
                let _ = tx.send(decision);
                Some(req)
            }
            None => None,
        }
    }

    /// 当前还挂着几张单（健康检查 / 页面重连后补弹窗用）
    pub fn pending_ids(&self) -> Vec<String> {
        let g = self.pending.lock().unwrap();
        g.keys().cloned().collect()
    }

    /// 待审批的完整请求快照（工作台收件箱展示摘要 / 风险用）。
    /// 只读克隆，不移除等待通道 —— 审批仍然只能由 `resolve_with` 结单。
    pub fn pending_requests(&self) -> Vec<ApprovalRequest> {
        let g = self.pending.lock().unwrap();
        g.values().map(|(_, req)| req.clone()).collect()
    }

    /// 整轮被叫停：把还挂着的单全部以 `Cancelled` 结掉。
    ///
    /// 不能只是把 Sender 丢掉（那样 `decide()` 会走 `Denied`），
    /// 也不能什么都不做（那样这条链要再等满 180s 才肯看一眼取消标志，
    /// 串行锁不释放，"停止"按钮等于坏的）。
    /// 发 `Cancelled` 会让工具层正常补一条 `approval.resolved(cancelled)`，
    /// 回放里就能看清楚：不是人拒绝了这个动作，是整轮到此为止。
    pub fn cancel_all(&self) -> usize {
        let senders: Vec<_> = {
            let mut g = self.pending.lock().unwrap();
            g.drain().map(|(_, (tx, _req))| tx).collect()
        };
        let n = senders.len();
        for tx in senders {
            let _ = tx.send(ApprovalDecision::Cancelled);
        }
        n
    }
}

impl Default for UiApprovalBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl ApprovalBroker for UiApprovalBroker {
    fn by(&self) -> String {
        self.by.clone()
    }

    fn decide<'a>(&'a self, req: ApprovalRequest) -> BoxFuture<'a, ApprovalDecision> {
        Box::pin(async move {
            let id = req.approval_id.to_string();
            let (tx, rx) = oneshot::channel();
            {
                let mut g = self.pending.lock().unwrap();
                g.insert(id.clone(), (tx, req.clone()));
            }

            // 锁必须在 await 之前释放 —— 在持锁状态下等一个人点按钮，
            // 会让所有其他审批单连注册都注册不进来，整条链一起僵死
            let got = tokio::time::timeout(self.timeout, rx).await;

            // 无论走哪条路径都要清残留：超时的单子若留在 map 里，
            // 之后 UI 再点一下就会"批准"一张早已作废的单
            self.pending.lock().unwrap().remove(&id);

            match got {
                Ok(Ok(d)) => d,
                // 发送端被丢弃（正常不会发生），按拒绝处理
                Ok(Err(_)) => ApprovalDecision::Denied,
                Err(_) => ApprovalDecision::Expired,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entity::{AgentId, RiskLevel, TaskId};
    use crate::domain::event::ApprovalKind;
    use crate::domain::ids::ApprovalId;
    use std::sync::Arc;

    fn request(id: &str) -> ApprovalRequest {
        ApprovalRequest {
            approval_id: ApprovalId::from_raw(id),
            kind: ApprovalKind::Tool,
            risk: RiskLevel::LocalWrite,
            title: "写入草稿".into(),
            detail: "data/drafts/brief.md".into(),
            task_id: TaskId::from_raw("t1"),
            agent_id: AgentId::from_raw("writer"),
            tool_name: Some("fs.write".into()),
            identity: Some("data/drafts/brief.md".into()),
        }
    }

    #[tokio::test]
    async fn approve_from_ui_unblocks_the_waiter() {
        let broker = Arc::new(UiApprovalBroker::new());
        let b2 = broker.clone();
        let waiter = tokio::spawn(async move { b2.decide(request("apv_1")).await });

        // 等注册进 map（否则 resolve 会找不到单子）
        for _ in 0..50 {
            if !broker.pending_ids().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(broker.pending_ids().len(), 1);
        assert!(broker.resolve("apv_1", ApprovalDecision::Approved));

        assert_eq!(waiter.await.unwrap(), ApprovalDecision::Approved);
        assert!(
            broker.pending_ids().is_empty(),
            "批完必须清干净，否则后续会误批作废单"
        );
    }

    #[tokio::test]
    async fn timeout_never_becomes_a_silent_yes() {
        // 人不理它 = 过期。绝不能默认放行 —— 那等于审批形同虚设
        let broker = UiApprovalBroker::new().with_timeout(Duration::from_millis(30));
        let d = broker.decide(request("apv_1")).await;
        assert_eq!(d, ApprovalDecision::Expired);
        assert!(broker.pending_ids().is_empty());
    }

    #[tokio::test]
    async fn unknown_approval_id_is_rejected_not_propagated() {
        let broker = UiApprovalBroker::new();
        assert!(
            !broker.resolve("apv_forged", ApprovalDecision::Approved),
            "不能允许前端批准一个不存在的审批单"
        );
    }

    #[tokio::test]
    async fn second_click_on_same_id_does_nothing() {
        let broker = Arc::new(UiApprovalBroker::new());
        let b2 = broker.clone();
        let waiter = tokio::spawn(async move { b2.decide(request("apv_1")).await });
        for _ in 0..50 {
            if !broker.pending_ids().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(broker.resolve("apv_1", ApprovalDecision::Denied));
        assert!(
            !broker.resolve("apv_1", ApprovalDecision::Approved),
            "同一张单不能被改判"
        );
        assert_eq!(waiter.await.unwrap(), ApprovalDecision::Denied);
    }
}
