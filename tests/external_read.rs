//! 外部只读授权的真组件测试：真 ToolRegistry + 真沙箱 + 真授权弹窗通道，
//! 只有"用户点哪个按钮"被脚本化。要证的是**拒绝之后不会反复弹窗**：
//! 模型换个写法再读同一份文件时，不能第二次打扰人，也不能拿到内容。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use futures::future::BoxFuture;

use harness::bus::EventBus;
use harness::core::cancel::CancelToken;
use harness::core::llm::ToolCallReq;
use harness::domain::entity::{AgentId, TaskId};
use harness::domain::ids::RunId;
use harness::runtime::{
    AutoApproveBroker, ClarifyBroker, ClarifyRequest, Emitter,
};
use harness::store::MemStore;
use harness::tools::external_read::{UiExternalReadGuard, DENY};
use harness::tools::{ToolContext, ToolRegistry, Workspace};
use serde_json::json;

struct RefusingUser {
    asks: Arc<AtomicUsize>,
}

impl ClarifyBroker for RefusingUser {
    fn by(&self) -> String {
        "user:test".into()
    }
    fn ask<'a>(&'a self, _req: ClarifyRequest) -> BoxFuture<'a, Option<String>> {
        self.asks.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Some(DENY.into()) })
    }
}

fn call(reg: &ToolRegistry, name: &str, args: serde_json::Value) -> harness::tools::ToolOutcome {
    let cx = ToolContext {
        ws: reg.workspace_arc(),
        emit: Emitter::new(
            Arc::new(EventBus::new(Box::new(MemStore::new()))),
            RunId::from_raw("run_ext_read"),
            AgentId::from_raw("writer"),
            TaskId::from_raw("t_ext_read"),
            Arc::new(AutoApproveBroker),
        ),
        project: None,
        dept: String::new(),
            agent: String::new(),
        task_goal: None,
        cancel: CancelToken::never(),
        plan: None,
        session: None,
    };
    let req = ToolCallReq {
        id: "c1".into(),
        name: name.into(),
        arguments: args.to_string(),
    };
    futures::executor::block_on(reg.execute(&req, &cx))
}

#[test]
fn refusal_is_final_no_second_dialog_and_no_write_escape() {
    let base = std::env::temp_dir().join(format!("harness-extread-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let outside = base.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let file = outside.join("skill.md");
    std::fs::write(&file, "原始正文 EXT_SECRET_5H1\n").unwrap();

    let asks = Arc::new(AtomicUsize::new(0));
    let ws = Workspace::open(base.join("ws"))
        .unwrap()
        .with_external_read(
            Vec::new(),
            Some(Arc::new(UiExternalReadGuard::new(Arc::new(RefusingUser {
                asks: asks.clone(),
            })))),
        );
    let reg = ToolRegistry::default_set(Arc::new(ws));
    let abs = file.to_string_lossy().replace('\\', "/");

    let first = call(&reg, "fs.read", json!({"path": abs}));
    assert!(first.ok, "拒绝不是工具故障：{}", first.content);
    assert!(
        first.content.contains("最终决定") && !first.content.contains("EXT_SECRET_5H1"),
        "拒绝文案要挡住后续重试：{}",
        first.content
    );

    // 模型换个写法再来一次：不能再弹，也不能拿到内容
    let second = call(&reg, "fs.read", json!({"path": abs}));
    assert!(!second.content.contains("EXT_SECRET_5H1"));
    assert_eq!(
        asks.load(Ordering::Relaxed),
        1,
        "同一个文件只该问一次"
    );

    // 读白名单放开过也不等于写放开
    let write = call(&reg, "fs.write", json!({"path": abs, "content": "改掉了"}));
    assert!(!write.ok, "外部路径绝不能写：{}", write.content);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "原始正文 EXT_SECRET_5H1\n"
    );
    std::fs::remove_dir_all(&base).ok();
}


