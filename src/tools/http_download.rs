//! `http.download`：把公网 URL 的二进制内容下载到工作区。
//!
//! 与 `http.get` 的区别不是“多一个工具”，而是**用途不同**：
//! `http.get` 把正文送进上下文，适合读网页；图片、压缩包、PDF、音视频
//! 不能塞进上下文，只能落盘。两者共用同一套协议白名单与 SSRF 闸门，
//! 免得“读网页时拦了 127.0.0.1，下载时又放过去”。

use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::fs::human_size;
use super::http::{allow_private, check_url};
use super::{object_schema, str_arg, Tool, ToolContext, ToolOutcome};
use crate::domain::entity::RiskLevel;

const MAX_BYTES: usize = 100 * 1024 * 1024; // 100 MB
const TIMEOUT: Duration = Duration::from_secs(180);

pub struct HttpDownloadTool {
    client: reqwest::Client,
}

impl Default for HttpDownloadTool {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpDownloadTool {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .user_agent("Mozilla/5.0 (compatible; tokenbuddy-harness/0.1)")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        HttpDownloadTool { client }
    }
}

impl Tool for HttpDownloadTool {
    fn name(&self) -> &str {
        "http.download"
    }

    fn description(&self) -> &str {
        "下载公网上的图片/PDF/压缩包/音视频等二进制文件到工作区。\
         适合 http.get 读不了的素材；返回保存路径、体积和 Content-Type。\
         只允许公网 http/https，默认拒绝内网与回环地址。"
    }

    fn parameters(&self) -> Value {
        object_schema(
            &[
                (
                    "url",
                    "string",
                    "完整下载地址，必须以 http:// 或 https:// 开头",
                ),
                (
                    "path",
                    "string",
                    "保存到工作区的相对路径，例如 `assets/logo.png`",
                ),
            ],
            &["url", "path"],
        )
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::LocalWrite
    }

    fn call<'a>(&'a self, args: Value, cx: &'a ToolContext) -> BoxFuture<'a, ToolOutcome> {
        Box::pin(async move {
            let Some(raw) = str_arg(&args, "url") else {
                return ToolOutcome::err("缺少 `url` 参数。");
            };
            let Some(rel) = str_arg(&args, "path") else {
                return ToolOutcome::err("缺少 `path` 参数（保存到工作区的相对路径）。");
            };
            let url = match check_url(&raw, allow_private()) {
                Ok(u) => u,
                Err(e) => return ToolOutcome::err(e),
            };
            let path = match cx.ws.resolve(&rel) {
                Ok(p) => p,
                Err(e) => return ToolOutcome::err(e.to_string()),
            };
            if path.is_dir() {
                return ToolOutcome::err(format!("{rel} 是目录，不是文件。"));
            }
            let Some(parent) = path.parent() else {
                return ToolOutcome::err(format!("无法确定 {rel} 的父目录。"));
            };
            if !parent.exists() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    return ToolOutcome::err(format!(
                        "父目录创建失败：{}（{e}）",
                        cx.ws.relative(parent)
                    ));
                }
            }

            let resp = match self.client.get(url.clone()).send().await {
                Ok(r) => r,
                Err(e) => return ToolOutcome::err(format!("下载请求失败：{e}")),
            };
            let status = resp.status();
            if !status.is_success() {
                return ToolOutcome::err(format!("下载失败：HTTP {status}（{raw}）"));
            }
            let ctype = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("(未声明)")
                .to_string();
            let expected = resp.content_length();

            // 先写临时文件，完整成功后再改名。中途超限/断线不会留下半截
            // 文件被下游当成完整资源。
            let tmp = path.with_extension(format!(
                "{}.part",
                path.extension().and_then(|s| s.to_str()).unwrap_or("bin")
            ));
            let mut file = match tokio::fs::File::create(&tmp).await {
                Ok(f) => f,
                Err(e) => return ToolOutcome::err(format!("创建临时文件失败：{e}")),
            };
            let mut total: usize = 0;
            let mut body = resp;
            loop {
                match body.chunk().await {
                    Ok(Some(chunk)) => {
                        total += chunk.len();
                        if total > MAX_BYTES {
                            let _ = tokio::fs::remove_file(&tmp).await;
                            return ToolOutcome::err(format!(
                                "文件超过 {} 上限，已中止，未保存。",
                                human_size(MAX_BYTES as u64)
                            ));
                        }
                        if let Err(e) = file.write_all(&chunk).await {
                            let _ = tokio::fs::remove_file(&tmp).await;
                            return ToolOutcome::err(format!("写文件失败：{e}"));
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        return ToolOutcome::err(format!("下载中断：{e}"));
                    }
                }
            }
            if let Err(e) = file.flush().await {
                let _ = tokio::fs::remove_file(&tmp).await;
                return ToolOutcome::err(format!("收尾写文件失败：{e}"));
            }
            drop(file);

            if total == 0 {
                let _ = tokio::fs::remove_file(&tmp).await;
                return ToolOutcome::err(format!("下载到 0 字节，可能被站点拦截：{raw}"));
            }

            // 覆盖已有文件才需要存档；新文件没有可回滚的旧内容。
            if path.exists() {
                let manifest = match cx.ws.snapshot_before_write(
                    cx.emit.run_id().as_str(),
                    cx.emit.task_id().as_str(),
                    &format!("http.download:{rel}"),
                    std::slice::from_ref(&rel),
                ) {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        return ToolOutcome::err(format!(
                            "覆盖前的快照失败（{e}），为了不留下撤不回的改动，这次没有保存。"
                        ));
                    }
                };
                let _ = cx.emit.workspace_snapshot(&manifest);
            }

            if let Err(e) = tokio::fs::rename(&tmp, &path).await {
                let _ = tokio::fs::remove_file(&tmp).await;
                return ToolOutcome::err(format!("保存到 {rel} 失败：{e}"));
            }

            let expected_note = expected
                .map(|n| format!("，服务器声明 {}", human_size(n)))
                .unwrap_or_default();
            ToolOutcome::ok(format!(
                "已下载 {rel}（{}，{ctype}{expected_note}）。",
                human_size(total as u64)
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn refuses_private_hosts_and_non_http_schemes() {
        assert!(check_url("file:///C:/Windows/win.ini", false).is_err());
        assert!(check_url("http://127.0.0.1:7717/api/health", false).is_err());
        assert!(check_url("http://localhost:8080/x", false).is_err());
        assert!(check_url("https://example.com/logo.png", false).is_ok());
    }

    #[tokio::test]
    #[ignore]
    async fn downloads_a_real_url_to_workspace() {
        use crate::bus::EventBus;
        use crate::domain::entity::{AgentId, TaskId};
        use crate::domain::ids::RunId;
        use crate::runtime::{AutoApproveBroker, Emitter};
        use crate::store::MemStore;
        use crate::tools::{ToolRegistry, Workspace};
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!("tb-dl-{}", uuid::Uuid::now_v7().simple()));
        let ws = Arc::new(Workspace::open(&dir).unwrap());
        let reg = ToolRegistry::default_set(ws);
        let emit = Emitter::new(
            Arc::new(EventBus::new(Box::new(MemStore::new()))),
            RunId::from_raw("r"),
            AgentId::from_raw("a"),
            TaskId::from_raw("t"),
            Arc::new(AutoApproveBroker),
        );
        let cx = ToolContext {
            ws: reg.workspace_arc(),
            emit,
            project: None,
            task_goal: None,
            cancel: crate::core::cancel::CancelToken::never(),
             session: None,
             plan: None,
        dept: String::new(),
        agent: String::new(),
        };
        let req = crate::core::llm::ToolCallReq {
            id: "c1".into(),
            name: "http.download".into(),
            arguments: json!({
                "url": "https://example.com/",
                "path": "assets/example.html"
            })
            .to_string(),
        };
        let out = reg.execute(&req, &cx).await;
        assert!(out.ok, "{}", out.content);
        let file = dir.join("assets/example.html");
        assert!(file.is_file(), "{}", out.content);
        assert!(std::fs::metadata(&file).unwrap().len() > 0);
        let _ = std::fs::remove_dir_all(dir);
    }
}


