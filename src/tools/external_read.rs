//! 工作区外路径的**只读**授权弹窗。
//!
//! 用户给了本机绝对路径（技能文档、配置、参考材料）时，旧沙箱只会回一句
//! "路径越界"，模型于是既读不到文件、又只能瞎编。这里把决定权还给人：
//! 弹一张和 `ask_user` 同源的卡片，给三个明确选项。
//!
//! 方向性和审批一致 —— **没人答 / 超时 = 拒绝**，绝不默认放行；
//! 但拒绝不是任务失败，只是这一份材料没拿到，可以继续用别的来源干活。
//! 授权范围只有 `fs.read` / `fs.list`：写工具从不走这条通道。

use std::sync::Arc;

use futures::future::BoxFuture;

use crate::core::cancel::CancelToken;
use crate::domain::event::{
    ClarifyRequestedPayload, ClarifyResolvedPayload, ClarifyScope, EventBody,
};
use crate::domain::ids::{actor_user, ClarifyId};
use crate::runtime::{ClarifyBroker, ClarifyRequest, Emitter};
use crate::tools::sandbox::{ExternalReadDecision, ExternalReadGuard};

/// 三张按钮的字面值。判定用 `contains`，用户手打"允许"也算数。
pub const ALLOW_ONCE: &str = "允许本次只读";
pub const ALLOW_DIR: &str = "允许此目录只读";
pub const DENY: &str = "拒绝";
pub const OPTIONS: [&str; 3] = [ALLOW_ONCE, ALLOW_DIR, DENY];

pub struct UiExternalReadGuard {
    clarifier: Arc<dyn ClarifyBroker>,
}

impl UiExternalReadGuard {
    pub fn new(clarifier: Arc<dyn ClarifyBroker>) -> Self {
        Self { clarifier }
    }
}

impl ExternalReadGuard for UiExternalReadGuard {
    fn authorize<'a>(
        &'a self,
        path: &'a str,
        emit: &'a Emitter,
        cancel: &'a CancelToken,
    ) -> BoxFuture<'a, ExternalReadDecision> {
        Box::pin(async move {
            let id = ClarifyId::new();
            let question = format!("要读取工作区外的文件（只读）：{path}。允许吗？");
            let hint = Some(
                "只会读文本，不会写入或修改任何文件。拒绝就当没看见这份材料，任务照常继续。"
                    .to_string(),
            );
            let agent_id = emit.agent_id().clone();
            let options: Vec<String> = OPTIONS.iter().map(|s| s.to_string()).collect();
            if emit
                .send(EventBody::ClarifyRequested(ClarifyRequestedPayload {
                    clarify_id: id.clone(),
                    agent_id: agent_id.clone(),
                    question: question.clone(),
                    hint: hint.clone(),
                    options: options.clone(),
                    expires_at: None,
                    scope: ClarifyScope::Execution,
                }))
                .is_err()
            {
                return ExternalReadDecision::Denied;
            }

            let ask = self.clarifier.ask(ClarifyRequest {
                clarify_id: id.clone(),
                question,
                hint,
                options,
                task_id: Some(emit.task_id().clone()),
                agent_id,
            });
            tokio::pin!(ask);
            let mut stopped = false;
            let answer = tokio::select! {
                a = &mut ask => a,
                _ = cancel.cancelled() => {
                    stopped = true;
                    None
                }
            };
            let answer = answer.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            let _ = emit.send(EventBody::ClarifyResolved(ClarifyResolvedPayload {
                clarify_id: id,
                answer: answer.clone(),
                timed_out: answer.is_none(),
                by: actor_user("user"),
                scope: ClarifyScope::Execution,
            }));
            if stopped {
                return ExternalReadDecision::Denied;
            }
            match answer.as_deref() {
                Some(a) if a.contains("允许此目录") => ExternalReadDecision::AlwaysRoot,
                Some(a) if a.contains("允许") => ExternalReadDecision::Once,
                _ => ExternalReadDecision::Denied,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::EventBus;
    use crate::domain::entity::{AgentId, TaskId};
    use crate::domain::ids::RunId;
    use crate::runtime::{AssumeBroker, ApprovalBroker, AutoApproveBroker};
    use crate::store::{MemStore, SqliteStore};
    use crate::tools::Workspace;

    struct ScriptedClarifier {
        answer: Option<String>,
    }
    impl ClarifyBroker for ScriptedClarifier {
        fn by(&self) -> String {
            "user:me".into()
        }
        fn ask<'a>(
            &'a self,
            _req: ClarifyRequest,
        ) -> BoxFuture<'a, Option<String>> {
            let a = self.answer.clone();
            Box::pin(async move { a })
        }
    }

    fn context() -> (Emitter, CancelToken) {
        let emit = Emitter::new(
            Arc::new(EventBus::new(Box::new(MemStore::new()))),
            RunId::from_raw("run_ext"),
            AgentId::from_raw("writer"),
            TaskId::from_raw("t_ext"),
            Arc::new(AutoApproveBroker) as Arc<dyn ApprovalBroker>,
        );
        (emit, CancelToken::never())
    }

    #[tokio::test]
    async fn the_three_buttons_map_to_three_decisions() {
        for (answer, expected) in [
            (ALLOW_ONCE, ExternalReadDecision::Once),
            (ALLOW_DIR, ExternalReadDecision::AlwaysRoot),
            (DENY, ExternalReadDecision::Denied),
        ] {
            let guard = UiExternalReadGuard::new(Arc::new(ScriptedClarifier {
                answer: Some(answer.into()),
            }));
            let (emit, cancel) = context();
            assert_eq!(
                guard.authorize("D:/notes/a.md", &emit, &cancel).await,
                expected,
                "按钮 {answer} 的判定不对"
            );
        }
    }

    #[tokio::test]
    async fn nobody_answering_means_denied() {
        let guard = UiExternalReadGuard::new(Arc::new(AssumeBroker));
        let (emit, cancel) = context();
        assert_eq!(
            guard.authorize("D:/notes/a.md", &emit, &cancel).await,
            ExternalReadDecision::Denied
        );
    }

    #[tokio::test]
    async fn allow_once_does_not_expand_the_whitelist() {
        let ws = Workspace::open(std::env::temp_dir().join("harness-ext-once")).unwrap();
        let (emit, cancel) = context();
        let root = std::env::temp_dir().join("harness-ext-outside");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("a.md");
        std::fs::write(&file, "hello").unwrap();
        let path = file.to_string_lossy().to_string();

        // 没配白名单、没挂 guard → 一律拒绝
        assert!(ws.resolve_read(&path, &emit, &cancel).await.is_err());

        let ws = ws.with_external_read(
            Vec::new(),
            Some(Arc::new(UiExternalReadGuard::new(Arc::new(ScriptedClarifier {
                answer: Some(ALLOW_ONCE.into()),
            })))),
        );
        let got = ws.resolve_read(&path, &emit, &cancel).await.unwrap().unwrap();
        assert_eq!(got, file.canonicalize().unwrap());
        assert!(
            !ws.external_roots()
                .iter()
                .any(|r| r == &root.canonicalize().unwrap()),
            "允许一次不能把目录写进白名单"
        );
        std::fs::remove_file(&file).ok();
        std::fs::remove_dir(&root).ok();
    }

    #[tokio::test]
    async fn refusing_once_never_pops_again_for_the_same_file() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct CountingClarifier {
            asks: AtomicUsize,
        }
        impl ClarifyBroker for CountingClarifier {
            fn by(&self) -> String {
                "user:me".into()
            }
            fn ask<'a>(&'a self, _req: ClarifyRequest) -> BoxFuture<'a, Option<String>> {
                self.asks.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Some(DENY.into()) })
            }
        }

        let root = std::env::temp_dir().join("harness-ext-denied-twice");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("a.md");
        std::fs::write(&file, "hello").unwrap();
        let path = file.to_string_lossy().to_string();
        let counter = Arc::new(CountingClarifier {
            asks: AtomicUsize::new(0),
        });
        let ws = Workspace::open(std::env::temp_dir().join("harness-ext-denied-ws"))
            .unwrap()
            .with_external_read(
                Vec::new(),
                Some(Arc::new(UiExternalReadGuard::new(counter.clone()))),
            );
        let (emit, cancel) = context();
        assert!(ws.resolve_read(&path, &emit, &cancel).await.is_err());
        assert!(ws.resolve_read(&path, &emit, &cancel).await.is_err());
        assert_eq!(
            counter.asks.load(Ordering::Relaxed),
            1,
            "用户拒绝一次后不能再弹同一张窗"
        );
        std::fs::remove_file(&file).ok();
        std::fs::remove_dir(&root).ok();
    }

    #[tokio::test]
    async fn directory_and_deny_decisions_are_persisted() {
        let ws_dir = std::env::temp_dir().join("harness-ext-persist-ws");
        let outside = std::env::temp_dir().join("harness-ext-persist-outside");
        std::fs::create_dir_all(&outside).unwrap();
        let file = outside.join("a.md");
        std::fs::write(&file, "hello").unwrap();
        let path = file.to_string_lossy().to_string();

        let bus = Arc::new(EventBus::new(Box::new(SqliteStore::open_memory().unwrap())));
        let emit = Emitter::new(
            bus.clone(),
            RunId::from_raw("run_persist"),
            AgentId::from_raw("writer"),
            TaskId::from_raw("t_persist"),
            Arc::new(AutoApproveBroker),
        );
        let cancel = CancelToken::never();

        let ws = Workspace::open(&ws_dir).unwrap().with_external_read_policy(
            Vec::new(),
            Vec::new(),
            Some(Arc::new(UiExternalReadGuard::new(Arc::new(ScriptedClarifier {
                answer: Some(ALLOW_DIR.into()),
            })))),
        );
        assert!(ws.resolve_read(&path, &emit, &cancel).await.is_ok());

        let grants = bus.with_store(|s| s.external_read_grants()).unwrap();
        let root = outside.canonicalize().unwrap();
        assert!(
            grants.iter().any(|g| g.path == root.to_string_lossy() && g.decision == "allow_root"),
            "目录授权没有落库：{grants:?}"
        );

        let ws2 = Workspace::open(&ws_dir).unwrap().with_external_read_policy(
            Vec::new(),
            Vec::new(),
            Some(Arc::new(UiExternalReadGuard::new(Arc::new(ScriptedClarifier {
                answer: Some(DENY.into()),
            })))),
        );
        assert!(ws2.resolve_read(&path, &emit, &cancel).await.is_err());
        let grants = bus.with_store(|s| s.external_read_grants()).unwrap();
        let canon_file = file.canonicalize().unwrap();
        assert!(
            grants.iter().any(|g| g.path == canon_file.to_string_lossy() && g.decision == "deny_path"),
            "拒绝记录没有落库：{grants:?}"
        );

        std::fs::remove_file(&file).ok();
        std::fs::remove_dir(&outside).ok();
        std::fs::remove_dir(&ws_dir).ok();
    }

    #[tokio::test]
    async fn allow_directory_adds_only_that_directory() {
        let ws = Workspace::open(std::env::temp_dir().join("harness-ext-dir")).unwrap();
        let root = std::env::temp_dir().join("harness-ext-outside-dir");
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("a.md");
        std::fs::write(&file, "hello").unwrap();
        let path = file.to_string_lossy().to_string();
        let ws = ws.with_external_read(
            Vec::new(),
            Some(Arc::new(UiExternalReadGuard::new(Arc::new(ScriptedClarifier {
                answer: Some(ALLOW_DIR.into()),
            })))),
        );
        let (emit, cancel) = context();
        assert!(ws.resolve_read(&path, &emit, &cancel).await.is_ok());
        let canon = root.canonicalize().unwrap();
        assert!(ws.external_roots().iter().any(|r| r == &canon));
        // 第二次不再弹窗：即使把 guard 换成永远拒绝，也该直接放行
        let roots = ws.external_roots();
        let ws2 = ws.with_external_read(
            roots,
            Some(Arc::new(UiExternalReadGuard::new(Arc::new(AssumeBroker)))),
        );
        assert!(ws2.resolve_read(&path, &emit, &cancel).await.is_ok());
        std::fs::remove_file(&file).ok();
        std::fs::remove_dir(&root).ok();
    }
}
