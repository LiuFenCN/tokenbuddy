//! `AGENTS.md` 的读盘实现。
//!
//! 只读、走 [`Workspace`] 的路径解析：`AGENTS.md` 只能来自工作区内，
//! 不给"项目说明"开一条能读任意系统文件的旁路。
//! 读不到、编码不对、权限不足，一律当作"没有这个文件"，不让一轮任务因为
//! 一份可选的说明文件失败。

use std::sync::Arc;

use crate::core::notes::{render_notes, ProjectNotes};
use crate::tools::Workspace;

pub struct WorkspaceNotes {
    ws: Arc<Workspace>,
}

impl WorkspaceNotes {
    pub fn new(ws: Arc<Workspace>) -> Self {
        Self { ws }
    }

    fn read(&self, rel: &str) -> Option<String> {
        let path = self.ws.resolve(rel).ok()?;
        if !path.is_file() {
            return None;
        }
        std::fs::read_to_string(path).ok()
    }
}

impl ProjectNotes for WorkspaceNotes {
    fn block(&self, project: Option<&str>) -> String {
        let root = self.read("AGENTS.md");
        let project_file = project
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .and_then(|p| self.read(&format!("{p}/AGENTS.md")).map(|c| (p.to_string(), c)));
        render_notes(
            root.as_deref(),
            project_file
                .as_ref()
                .map(|(name, body)| (name.as_str(), body.as_str())),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_root_and_project_files() {
        let dir = std::env::temp_dir().join(format!("tb-notes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("game")).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "根：用 cargo test").unwrap();
        std::fs::write(dir.join("game/AGENTS.md"), "项目：不要动 legacy/").unwrap();
        let ws = Arc::new(Workspace::open(&dir).unwrap());
        let notes = WorkspaceNotes::new(ws);
        let out = notes.block(Some("game"));
        assert!(out.contains("cargo test"));
        assert!(out.contains("legacy/"));
        assert!(
            notes.block(None).contains("cargo test"),
            "没有项目名时至少给根说明"
        );
    }

    #[test]
    fn missing_file_is_silent() {
        let dir = std::env::temp_dir().join(format!("tb-notes-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ws = Arc::new(Workspace::open(&dir).unwrap());
        assert!(WorkspaceNotes::new(ws).block(Some("game")).is_empty());
    }

    #[test]
    fn path_outside_workspace_is_not_read() {
        let dir = std::env::temp_dir().join(format!("tb-notes-jail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ws = Arc::new(Workspace::open(&dir).unwrap());
        // 项目名里塞穿越路径：Workspace::resolve 必须挡住。
        assert!(WorkspaceNotes::new(ws).block(Some("../../etc")).is_empty());
    }
}
