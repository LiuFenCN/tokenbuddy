//! 把交付文档写进工作区的保留目录。
//!
//! 为什么是 `.harness/deliverables/` 而不是工作区根下的 `deliverables/`：
//! 后者会被 `fs.list` 列出来、被 `shell.exec` 的整盘快照扫进去，于是下一轮
//! Agent 会把自己上一轮的产出当成"用户给的资料"再读一遍，快照里还会出现
//! "交付物记录了这次写盘、而这次写盘又要被回滚"的自引用。保留目录把这些都隔开。
//!
//! 代价是用户不能通过文件工具读到它 —— 所以必须由 `/api/deliverables/:run_id`
//! 单独开一个只读出口。这条边界写进事件与 README，不藏着。

use std::fs;
use std::path::Path;
use std::sync::Arc;

use super::sandbox::Workspace;
use crate::core::deliverable::{
    project_file_key, render_markdown, CsvSample, CsvTable, DeliverableDoc, DeliverableSaved, DeliverableSink, EditCheck,
    TextSample,
};

pub struct WorkspaceDeliverables {
    ws: Arc<Workspace>,
}

impl WorkspaceDeliverables {
    pub fn new(ws: Arc<Workspace>) -> Self {
        WorkspaceDeliverables { ws }
    }

    pub fn dir(&self) -> &Path {
        // 每次都从 ws 现取，避免把路径缓存成一个可能失效的 PathBuf
        // （Workspace 本身是固定根，但少一份可变状态就少一处不一致）
        self.ws.harness_dir()
    }

    /// 给只读接口用：按 run_id 找回来。**不接任意路径**，只接一个 ID。
    ///
    /// `run_abc/../../etc/passwd` 这类输入在 `file_name()` 这一步就被挡掉。
    /// 带历史版本：`run_1` 读最新，`run_1:v2` 读重写前留下的第 2 版。
    pub fn read(&self, run_id: &str) -> Result<String, String> {
        let (id, version) = Self::split_version(run_id)?;
        let dir = self.dir().join("deliverables");
        let path = match version {
            None => dir.join(Self::file_name(&id)?),
            Some(v) => dir.join(format!(
                "{}.v{}.md",
                Self::file_name(&id)?.strip_suffix(".md").unwrap(),
                v
            )),
        };
        fs::read_to_string(&path).map_err(|e| format!("读交付物失败（{}）：{e}", path.display()))
    }

    /// 保留的历史版本列表（旧 → 新）。主文件不算在内 —— 它就是"当前版"。
    pub fn list_versions(&self, run_id: &str) -> Result<Vec<String>, String> {
        let name = Self::file_name(run_id)?;
        let dir = self.dir().join("deliverables");
        let mut versions: Vec<u32> = Vec::new();
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                let f = e.file_name().to_string_lossy().to_string();
                if let Some(v) = Self::version_of(&f, &name) {
                    versions.push(v);
                }
            }
        }
        versions.sort_unstable();
        Ok(versions
            .into_iter()
            .map(|v| format!("{run_id}:v{v}"))
            .collect())
    }

    /// `run_1:v2` → (`run_1`, Some(2))；`run_1` → (`run_1`, None)。
    fn split_version(run_id: &str) -> Result<(String, Option<u32>), String> {
        match run_id.split_once(':') {
            Some((id, v)) => {
                let n: u32 = v
                    .strip_prefix('v')
                    .and_then(|d| d.parse().ok())
                    .ok_or_else(|| format!("版本号不合法：{v}（应为 run_id:v数字）"))?;
                Ok((id.to_string(), Some(n)))
            }
            None => Ok((run_id.to_string(), None)),
        }
    }

    /// `run_1.v2.md` → 2（仅当主文件名是 `run_1.md`）。
    fn version_of(file: &str, main: &str) -> Option<u32> {
        let stem = main.strip_suffix(".md")?;
        let rest = file.strip_prefix(stem)?.strip_prefix(".v")?;
        let v: u32 = rest.strip_suffix(".md")?.parse().ok()?;
        Some(v)
    }

    pub fn rel_path(&self, run_id: &str) -> Result<String, String> {
        Ok(format!(
            ".harness/deliverables/{}",
            Self::file_name(run_id)?
        ))
    }

    fn file_name(run_id: &str) -> Result<String, String> {
        let id = run_id.trim();
        if id.is_empty()
            || id.len() > 96
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err("runId 不合法".into());
        }
        Ok(format!("{id}.md"))
    }
}

/// 核验只打开确切位置的普通文件。先查长度，再限制实际读取量，防止读取中增长。
fn read_exact_file(path: &Path, limit: u64) -> Result<Vec<u8>, &'static str> {
    use std::io::Read;
    if path.canonicalize().map_err(|_| "无法定位核验文件")? != path {
        return Err("核验文件路径发生重定向");
    }
    let meta = fs::metadata(path).map_err(|_| "无法读取文件信息")?;
    if !meta.is_file() || meta.len() > limit {
        return Err("不是普通文件或超出核验上限");
    }
    let mut bytes = Vec::new();
    fs::File::open(path).and_then(|f| f.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|_| "读取核验文件失败")?;
    if bytes.len() as u64 != meta.len() { return Err("读取期间文件长度发生变化"); }
    Ok(bytes)
}

const CSV_LIMIT: usize = 16 * 1024;
const TEXT_LIMIT: u64 = 16 * 1024;

impl DeliverableSink for WorkspaceDeliverables {
    fn sample_input_csv(&self, project: Option<&str>, path: &str) -> Option<CsvSample> {
        let key = project_file_key(project, path).ok()?;
        if !key.to_ascii_lowercase().ends_with(".csv") { return None; }
        let abs = self.ws.resolve(&key).ok()?;
        if abs != self.ws.root().join(&key) { return None; }
        let bytes = read_exact_file(&abs, CSV_LIMIT as u64).ok()?;
        let mut rest = bytes.as_slice();
        let table = csv_header(&mut rest, false).ok().and_then(|header| {
            if serde_json::to_vec(&header).ok()?.len() > 320 { return None; }
            let rows = small_csv_rows(rest, header.len())?;
            Some(CsvTable { header, rows })
        });
        Some(CsvSample { bytes, table })
    }

    fn sample_input_text(&self, project: Option<&str>, path: &str) -> Option<TextSample> {
        let key = project_file_key(project, path).ok()?;
        let abs = self.ws.resolve(&key).ok()?;
        if abs != self.ws.root().join(&key) { return None; }
        let bytes = read_exact_file(&abs, TEXT_LIMIT).ok()?;
        if bytes.contains(&0) { return None; }
        let text = std::str::from_utf8(&bytes).ok()?.to_owned();
        Some(TextSample { bytes, text })
    }

    fn check_edit(&self, edit: EditCheck<'_>) -> Result<bool, &'static str> {
        const LIMIT: u64 = 512 * 1024;
        let snap = edit.snapshot;
        let key = project_file_key(edit.project, edit.path)?;
        let id = snap.snapshot_id.as_str();
        let task = snap.task_id.as_ref().ok_or("快照未关联任务")?;
        if !id.strip_prefix("snap_").is_some_and(|s| s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            || !snap.revertible || snap.bytes > LIMIT || snap.paths.as_slice() != [key.as_str()]
            || snap.reason.strip_prefix("fs.edit:").and_then(|p| project_file_key(edit.project, p).ok()).as_ref() != Some(&key)
        {
            return Err("快照不是目标文件的写前记录");
        }
        let dir = self.ws.harness_dir().join("snapshots").join(id);
        let manifest: super::sandbox::SnapshotManifest = serde_json::from_slice(
            &read_exact_file(&dir.join("manifest.json"), 16 * 1024)?
        ).map_err(|_| "无法解析快照清单")?;
        let [entry] = manifest.files.as_slice() else { return Err("不是单文件快照"); };
        if manifest.id != id || manifest.run_id != edit.run || manifest.task_id != task.as_str()
            || manifest.reason != snap.reason || !manifest.revertible || manifest.note.is_some()
            || entry.path != key || !entry.existed || entry.bytes != snap.bytes
        {
            return Err("快照清单与本轮编辑不符");
        }
        let before = read_exact_file(&dir.join("files").join(&key), LIMIT)?;
        if before.len() as u64 != entry.bytes { return Err("底片长度与清单不符"); }
        let before = std::str::from_utf8(&before).map_err(|_| "改前文件不是 UTF-8 文本")?;
        let at = before.find(edit.old).ok_or("改前文件中没有指定原文")?;
        if edit.old.is_empty() || edit.old == edit.new || before.rfind(edit.old) != Some(at) {
            return Err("改前文件无法唯一定位该替换");
        }
        let live = self.ws.resolve(&key).map_err(|_| "无法定位项目文件")?;
        if live != self.ws.root().join(&key) { return Err("项目文件路径发生重定向"); }
        let after = read_exact_file(&live, LIMIT)?;
        Ok(after.strip_prefix(&before.as_bytes()[..at])
            .and_then(|tail| tail.strip_prefix(edit.new.as_bytes()))
            == Some(&before.as_bytes()[at + edit.old.len()..]))
    }

    fn observe_output(&self, project: Option<&str>, path: &str, include_rows: bool) -> Result<crate::core::deliverable::ObservedFile, String> {
        use std::io::Read;
        let path = path.trim();
        let relative = project_file_key(project, path)?;
        let abs = self.ws.resolve(&relative).map_err(|_| "路径不在可核验范围内")?;
        // 也拒绝工作区内部重定向：项目里的链接不能拿兄弟项目或运行报告作证。
        if abs != self.ws.root().join(&relative) {
            return Err("路径重定向，不作为项目产物核验".into());
        }
        let meta = fs::metadata(&abs).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "指定位置没有文件",
            _ => "无法读取文件信息",
        })?;
        if !meta.is_file() { return Err("不是普通文件".into()); }
        let (csv_header, csv_rows) = if relative.to_ascii_lowercase().ends_with(".csv") {
            let mut buf = Vec::new();
            fs::File::open(abs).and_then(|f| f.take((CSV_LIMIT + 1) as u64).read_to_end(&mut buf))
                .map_err(|_| "无法读取 CSV 表头")?;
            let truncated = buf.len() > CSV_LIMIT;
            buf.truncate(CSV_LIMIT);
            let mut rest = buf.as_slice();
            let header = csv_header(&mut rest, truncated)?;
            let rows = if include_rows && !truncated && buf.len() as u64 == meta.len() {
                small_csv_rows(rest, header.len())
            } else { None };
            (Some(header), rows)
        } else { (None, None) };
        let project_path = project.map(|p| relative.strip_prefix(p).and_then(|s| s.strip_prefix('/'))
            .ok_or("无法确定项目相对路径").map(str::to_owned)).transpose()?;
        Ok(crate::core::deliverable::ObservedFile { path: relative, project_path, bytes: meta.len(), csv_header, csv_rows })
    }

    fn save(&self, doc: &DeliverableDoc) -> Result<DeliverableSaved, String> {
        let dir = self.dir().join("deliverables");
        fs::create_dir_all(&dir).map_err(|e| format!("建交付目录失败：{e}"))?;
        let name = Self::file_name(&doc.run_id.to_string())?;
        let path = dir.join(&name);
        let tmp = dir.join(format!(".{name}.tmp"));

        // 版本保留：主文件已经存在说明这是一次**重写**（重跑 / 修订）。
        // 旧版先归档成 `<id>.v{n}.md` 再覆盖 —— 历史版本丢了就真没了，
        // 而"上一版写的什么"恰恰是用户追问修订时的第一句话。
        // 归档号不进事件（协议不动），靠 list_versions 现查。
        if path.exists() {
            if let Ok(text) = fs::read(&path) {
                let stem = name.strip_suffix(".md").unwrap_or_default();
                let mut v = 1u32;
                while dir.join(format!("{stem}.v{v}.md")).exists() {
                    v += 1;
                }
                let _ = fs::write(dir.join(format!("{stem}.v{v}.md")), text);
            }
        }

        let text = render_markdown(doc);
        // 先写临时文件再改名。直接写目标文件的话，进程在写一半时被打断会留下
        // 一份看起来完整、其实缺了最后一段的交付物 —— 而没人会去核对它。
        fs::write(&tmp, text.as_bytes()).map_err(|e| format!("写交付物失败：{e}"))?;
        fs::rename(&tmp, &path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("交付物改名失败：{e}")
        })?;

        Ok(DeliverableSaved {
            path: format!(".harness/deliverables/{name}"),
            bytes: text.len() as u64,
            sections: doc.sections.len() as u32,
        })
    }
}

fn csv_header(rest: &mut &[u8], truncated: bool) -> Result<Vec<String>, String> {
    *rest = rest.strip_prefix(b"\xef\xbb\xbf").unwrap_or(*rest);
    let fields = csv_record(rest, truncated).map_err(|why| format!("CSV 表头：{why}"))?;
    if fields.iter().all(|s| s.trim().is_empty()) { return Err("CSV 表头为空".into()); }
    Ok(fields)
}

// 不发送半条记录或被截断的表格；限制转义后的提示词负载，而非只限制行数。
fn small_csv_rows(mut rest: &[u8], columns: usize) -> Option<Vec<Vec<String>>> {
    let mut rows = Vec::new();
    while !rest.is_empty() {
        if rows.len() == 4 { return None; }
        let row = csv_record(&mut rest, false).ok()?;
        if row.len() != columns || row.iter().all(|s| s.trim().is_empty()) { return None; }
        rows.push(row);
    }
    (serde_json::to_vec(&rows).ok()?.len() <= 512).then_some(rows)
}

fn csv_record(rest: &mut &[u8], truncated: bool) -> Result<Vec<String>, &'static str> {
    let bytes = *rest;
    let mut input = bytes.iter().copied().peekable();
    let mut fields = Vec::new();
    loop {
        let mut field = Vec::new();
        if input.next_if_eq(&b'"').is_some() {
            loop {
                match input.next() {
                    Some(b'"') if input.next_if_eq(&b'"').is_some() => field.push(b'"'),
                    Some(b'"') => break,
                    Some(c) => field.push(c),
                    None => return Err("引号未闭合或超过读取上限"),
                }
            }
        } else {
            while let Some(c) = input.next_if(|c| !matches!(c, b',' | b'\r' | b'\n')) {
                if c == b'"' { return Err("引号位置不合法"); }
                field.push(c);
            }
        }
        if field.contains(&0) { return Err("含空字节，不支持此编码"); }
        fields.push(String::from_utf8(field).map_err(|_| "字段不是 UTF-8")?);
        match input.next() {
            Some(b',') => continue,
            Some(b'\r') => { input.next_if_eq(&b'\n'); break; }
            Some(b'\n') => break,
            None if !truncated => break,
            None => return Err("记录超过读取上限"),
            _ => return Err("字段分隔符不合法"),
        }
    }
    *rest = &bytes[bytes.len() - input.len()..];
    Ok(fields)
}

/// 方便只读接口直接校验一个 RunId，不用先构造 Workspace。
pub fn valid_run_id(run_id: &str) -> bool {
    WorkspaceDeliverables::file_name(run_id).is_ok()
}

/// 只读接口的入口校验：`run_1`（当前版）或 `run_1:v2`（历史版）都放行，
/// 其余一律 400。和 [`valid_run_id`] 分开 —— 后者管"写入键"，这个管"读取键"。
pub fn valid_read_key(key: &str) -> bool {
    match WorkspaceDeliverables::split_version(key) {
        Ok((id, Some(_))) => valid_run_id(&id),
        Ok((id, None)) => valid_run_id(&id),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::deliverable::{DeliverableSection, DeliverableStats};
    use crate::domain::entity::Artifact;
    use crate::domain::ids::RunId;

    fn ws(dir: &Path) -> Arc<Workspace> {
        Arc::new(Workspace::open(dir).unwrap())
    }

    fn doc(run: &str) -> DeliverableDoc {
        DeliverableDoc {
            run_id: RunId::from_raw(run),
            at_ms: 1_700_000_000_000,
            input: "写一份简报".into(),
            summary: "做完了".into(),
            sections: vec![DeliverableSection {
                title: "取证".into(),
                assignee: Some("researcher".into()),
                state: "Done".into(),
                score: None,
                summary: String::new(),
                artifacts: vec![Artifact::text("来源", "https://a.example")],
            }],
            stats: DeliverableStats {
                tasks: 1,
                done: 1,
                rejections: 0,
                duration_ms: 900,
                cost_usd: 0.0,
                cancelled: false,
                events: 12,
            },
        }
    }

    #[test]
    fn csv_header_reads_one_logical_record() {
        let bytes = b"\xef\xbb\xbf\"a,b\",\"c\"\"d\",\"multi\r\nline\"\r\n\xff";
        assert_eq!(csv_header(&mut bytes.as_slice(), true).unwrap(), ["a,b", "c\"d", "multi\r\nline"]);
        assert!(csv_header(&mut b"a,\xff\n".as_slice(), false).is_err());
        assert!(csv_header(&mut b"\"a\"x,b\n".as_slice(), false).is_err());
    }

    #[test]
    fn saving_really_lands_on_disk_and_can_be_read_back() {
        let tmp = std::env::temp_dir().join(format!("tb_deliver_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let w = WorkspaceDeliverables::new(ws(&tmp));
        let saved = w.save(&doc("run_1")).expect("写盘失败");
        assert_eq!(saved.sections, 1);
        assert!(saved.bytes > 100);

        let path = tmp.join(".harness/deliverables/run_1.md");
        assert!(path.exists(), "磁盘上没有 {}", path.display());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("https://a.example"));
        assert_eq!(w.read("run_1").unwrap(), text);
        assert!(!tmp.join(".harness/deliverables/.run_1.md.tmp").exists());
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn rewriting_the_same_run_replaces_instead_of_appending() {
        let tmp = std::env::temp_dir().join(format!("tb_deliver2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let w = WorkspaceDeliverables::new(ws(&tmp));
        let mut d = doc("run_1");
        w.save(&d).unwrap();
        d.summary = "改过的结论".into();
        w.save(&d).unwrap();
        let text = w.read("run_1").unwrap();
        assert!(text.contains("改过的结论"));
        assert_eq!(text.matches("# 交付物").count(), 1, "不能追加成两份文档");
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_rewrite_archives_the_previous_version_and_it_stays_readable() {
        let tmp = std::env::temp_dir().join(format!("tb_deliver4_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let w = WorkspaceDeliverables::new(ws(&tmp));
        let mut d = doc("run_1");

        // 三连写：首写无归档，之后每写一次把旧版归档一档
        w.save(&d).unwrap();
        assert!(
            w.list_versions("run_1").unwrap().is_empty(),
            "首写不该有历史版"
        );
        d.summary = "第二版结论".into();
        w.save(&d).unwrap();
        d.summary = "第三版结论".into();
        w.save(&d).unwrap();

        // 主文件是最新
        assert!(w.read("run_1").unwrap().contains("第三版结论"));
        // 历史版按旧 → 新列出，且各归各位
        let versions = w.list_versions("run_1").unwrap();
        assert_eq!(versions, vec!["run_1:v1", "run_1:v2"], "{versions:?}");
        assert!(
            w.read("run_1:v1").unwrap().contains("写一份简报")
                && !w.read("run_1:v1").unwrap().contains("第三版")
        );
        assert!(w.read("run_1:v2").unwrap().contains("第二版结论"));
        // 不存在的版本如实报错，而不是悄悄回退到主文件
        assert!(w.read("run_1:v9").is_err());
        // 另一个 run 的文件不能被 v 号串到
        w.save(&doc("run_2")).unwrap();
        assert_eq!(w.list_versions("run_2").unwrap().len(), 0);
        // 版本号不合法照样挡在门外
        assert!(w.read("run_1:vabc").is_err());
        assert!(w.read("run_1:2").is_err());
        fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn path_traversal_is_rejected_before_touching_the_disk() {
        let tmp = std::env::temp_dir().join(format!("tb_deliver3_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let w = WorkspaceDeliverables::new(ws(&tmp));
        assert!(!valid_run_id("../secret"));
        assert!(!valid_run_id("run_1/../../etc/passwd"));
        assert!(!valid_run_id(""));
        assert!(w.read("../../etc/passwd").is_err());
        assert!(valid_run_id("run_abc-123"));
        fs::remove_dir_all(&tmp).ok();
    }
}
