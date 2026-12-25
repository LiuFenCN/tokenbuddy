//! 只对用户明确指定的输出做硬检查；其余需求交给意图评审，不从任意文件名推断交付契约。
use std::sync::LazyLock;

use regex::Regex;

use super::deliverable::{DeliverableSink, EditCheck, ObservedFile};
use super::intent::IntentVerdict;
use crate::domain::{
    entity::RiskLevel,
    event::{Event, EventBody, ToolCallPhase, WorkspaceSnapshotPayload},
    ids::RunId,
};

// 动词紧邻目标（可带引号）。不从整句话中捞扩展名，否则输入和示例也会成为必交文件。
static OUTPUT: LazyLock<Regex> = LazyLock::new(|| {
    let ext = r"\.(?:csv|txt|md|json|html|xlsx|docx|pdf|pptx|png)";
    Regex::new(&format!(
        r#"(?ix)
        (?:\b(?:convert|copy)\s+[^\r\n;,。；，]{{1,100}}?\s+(?:to|into|as)\s+
          |\b(?:save|export|write|create|generate|make|output)
            (?:\s+[^\r\n;,。；，]{{1,100}}?\s+(?:to|into|as|named|called)\b|\s+(?:to|into|as)\b)?(?:\s*[:：]\s*|\s+)
          |(?:保存|另存|导出|输出|写入|写到|写成|生成|创建|新建|转换为|转存为|输出文件名)
            (?:一份|一个)?(?:结果|CSV\s*文件|文件)?(?:路径|名为|命名为)?(?:到|至|为|成)?\s*[:：]?\s*)
        (?:[\x22'`“‘「《](?P<quoted>[^\r\n\x22'`“”‘’「」《》]+?{ext})[\x22'`”’」》]
          |(?P<bare>[\p{{L}}\p{{N}}_./:\\\-]+?{ext}))"#
    ))
    .unwrap()
});
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\b(?:columns?|headers?|fields?)\b|表头|列名|字段|列(?:必须|要求)?(?:为|是|[:：])|(?:包含|包括)(?:以下)?列)\s*(?:must\s+(?:be|include)|include|are|is|(?:必须|应当|应)?(?:为|是|包括|包含)|分别为)?\s*[:：=]?\s*").unwrap()
});
static CSV_OUTPUT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\b(?:create|generate|save|export|write)\s+(?:(?:an?|the|to)\s+)*csv\s+file\b|(?:生成|导出|输出|保存|新建|创建)(?:成|为|一份|一个)?\s*CSV(?:\s*文件|表格)?)").unwrap()
});

// 只认同一指令中明确的 CSV→CSV 转换；普通登记或泛指的 CSV 不授权采样。
static CSV_TRANSFORM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?imx)^\s*(?:convert\s+(?P<en>[\w./\\-]+\.csv)\s+(?:to|into)\s+|(?:请)?读取\s*(?P<cn>[\w./\\-]+\.csv)\s*[,，]\s*[^。；;.!?！？\r\n]{0,100}(?:计算|筛选|过滤|排序|转换|提取)[^。；;.!?！？\r\n]{0,60}[,，]\s*(?:生成|输出|导出|写入)(?:为|到)?\s*)[`'"“「]?\z"#).unwrap()
});

// 只读文本任务：三件事必须同时写在用户原话里——读取某个命名文本文件、
// 只回答它的内容、明确不改文件。少一件就不取基线，也不从任务自述里补。
static READ_ONLY_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    let ext = r"\.(?:txt|md|log|ini|json|yaml|yml)";
    Regex::new(&format!(
        r#"(?i)^[ \t]*(?:请[ \t]*)?(?:读取|读出|读一下)[ \t]+(?:[`'“‘「](?P<quoted>[^`'”’「」\r\n]{{1,120}}?{ext})[`'”’」]|(?P<bare>[\p{{L}}\p{{N}}_./:\\-]+?{ext}))[ \t]*[,，]?[ \t]*[^。；;！？!?\r\n]{{0,80}}?(?:只|仅)(?:回答|回复|输出)[^。；;！？!?\r\n]{{0,60}}?(?:[,，]|且|并|同时)[ \t]*(?:不(?:要|用|可|需)?|别|勿|禁止)(?:修改|改动|更改|改|写|动)[^。；;！？!?\r\n]{{0,40}}[。.]?[ \t]*\z"#
    ))
    .unwrap()
});
// 英文同义结构，条件与中文版一一对应，不因换个语言就放宽。
static READ_ONLY_TEXT_EN: LazyLock<Regex> = LazyLock::new(|| {
    let ext = r"\.(?:txt|md|log|ini|json|yaml|yml)";
    Regex::new(&format!(
        r#"(?i)^[ \t]*(?:please[ \t]+)?(?:read|open)[ \t]+(?:the[ \t]+)?(?:file[ \t]+)?(?:[`'“「](?P<quoted>[^`'”」\r\n]{{1,120}}?{ext})[`'”」]|(?P<bare>[\p{{L}}\p{{N}}_./:\\-]+?{ext}))[ \t]*[,;]?[ \t]*[^.;!?\r\n]{{0,80}}?(?:\b(?:only|just)\b[^.;!?\r\n]{{0,40}}?\b(?:reply|answer|respond|output)\b|\b(?:reply|answer|respond|output)\b[^.;!?\r\n]{{0,40}}?\b(?:only|just)\b)[^.;!?\r\n]{{0,60}}?[,;][ \t]*(?:do[ \t]+not|don't|never|without)[ \t]+(?:modify|change|write|edit|touch|alter)[^.;!?\r\n]{{0,40}}[.]?[ \t]*\z"#
    ))
    .unwrap()
});

static CN_COLUMN_LIST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:包含|包括|含有)\s*(?P<names>[^。；;\n]{1,200}?)\s*(?:这|共)?[一二三四五六七八九十两0-9]*\s*(?:列|个字段)").unwrap()
});

static DIR_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"在\s*[`“「]?([\w./\\-]+?)[`”」]?\s*(?:目录下|文件夹下|目录中|/\s*下)\s*(?:创建|新建|生成|保存|输出)\s*[`“「]?$" ).unwrap()
});
static DIR_AFTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)^[\x22'`”’」》]?\s+in\s+(?:the\s+)?[\x22'`]?([\w./\\-]+?)(?:/[\x22'`]?(?:\s|$)|[\x22'`]?\s+(?:folder|directory)\b)"#).unwrap()
});

fn quoted_end(c: char) -> Option<char> {
    Some(match c {
        '“' => '”',
        '‘' => '’',
        '「' => '」',
        '《' => '》',
        '\'' | '"' | '`' => c,
        _ => return None,
    })
}

// 只认从句首开始、文件名紧邻「中只把」的编辑指令；不从示例、否定句或计划里猜。
static EDIT_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"^(?:请\s*)?在\s*(?:已有的?\s*)?(?P<file>[\w./\\-]+|`[^`\r\n]+`|「[^」\r\n]+」|“[^”\r\n]+”|"[^"\r\n]+"|'[^'\r\n]+')\s*(?:中|里)\s*只(?:把|将)\s*"#
).unwrap()
});

fn literal(s: &str) -> Option<(&str, &str)> {
    let first = s.chars().next()?;
    s[first.len_utf8()..].split_once(quoted_end(first)?)
}

pub(crate) struct Replacement<'a> {
    pub(crate) path: &'a str,
    pub(crate) old: &'a str,
    pub(crate) new: &'a str,
    pub(crate) whole: bool,
}

pub(crate) fn replacement<'a>(input: &'a str, project: Option<&str>) -> Option<Replacement<'a>> {
    let mut text = input.trim();
    if let Some((line, rest)) = text.split_once('\n') {
        if let Some(dir) = line
            .trim()
            .strip_prefix("项目目录：")
            .or_else(|| line.trim().strip_prefix("项目目录:"))
        {
            // 只跳过独立且与本轮项目完全一致的上下文行，不丢弃同一行的用户要求。
            if Some(dir.trim().trim_end_matches(['/', '\\'])) == project {
                text = rest.trim_start();
            }
        }
    }
    let cap = EDIT_PATH.captures(text)?;
    let file = cap.name("file")?.as_str();
    let path = literal(file).map_or(file, |(value, _)| value);
    let (old, tail) = literal(&text[cap.get(0)?.end()..])?;
    let tail = tail.trim_start();
    let (new, tail) = literal(
        tail.strip_prefix("改为")
            .or_else(|| tail.strip_prefix("替换为"))?
            .trim_start(),
    )?;
    let tail = tail.trim().trim_end_matches(['。', '.']).trim_end();
    let whole = tail.is_empty()
        || tail.strip_prefix(['，', ',']).is_some_and(|s| {
            matches!(
                s.trim(),
                "其他内容及换行都保留" | "其他内容和换行不变" | "其余内容保持不变"
            )
        });
    Some(Replacement {
        path,
        old,
        new,
        whole,
    })
}

/// 快照本身没有 call id；只接受本轮唯一写调用内、同任务同代理的单份快照。
fn edit_snapshot<'a>(run: &RunId, events: &'a [Event]) -> Option<&'a WorkspaceSnapshotPayload> {
    let mut start = None;
    let mut snapshot = None;
    let mut ended = false;
    for e in events {
        if &e.correlation != run {
            return None;
        }
        match &e.body {
            EventBody::ToolCall(p) if p.tool == "fs.edit" => match p.phase {
                ToolCallPhase::Start if start.is_none() && p.task_id.is_some() => {
                    start = Some((p, e.seq))
                }
                ToolCallPhase::End if !ended && p.ok == Some(true) => {
                    let (begin, _) = start?;
                    let (_, seq) = snapshot?;
                    if seq >= e.seq
                        || begin.tool_call_id != p.tool_call_id
                        || begin.task_id != p.task_id
                        || begin.agent_id != p.agent_id
                    {
                        return None;
                    }
                    ended = true;
                }
                _ => return None,
            },
            EventBody::WorkspaceSnapshot(s) => {
                let (begin, seq) = start?;
                if snapshot.is_some()
                    || seq >= e.seq
                    || s.task_id != begin.task_id
                    || s.agent_id != begin.agent_id
                {
                    return None;
                }
                snapshot = Some((s, e.seq));
            }
            EventBody::ToolCall(p) if p.risk != RiskLevel::Read => return None,
            EventBody::WorkspaceRollback(_) => return None,
            _ => (),
        }
    }
    ended.then_some(snapshot?.0)
}

pub(super) fn verify_edit(
    sink: Option<&dyn DeliverableSink>,
    run: &RunId,
    project: Option<&str>,
    input: &str,
    events: &[Event],
    all_done_without_clarification: bool,
) -> Option<IntentVerdict> {
    let spec = replacement(input, project)?;
    let result = edit_snapshot(run, events)
        .ok_or("缺少本轮唯一成功编辑及其写前快照")
        .and_then(|snapshot| {
            sink.ok_or("没有项目文件读取器")?.check_edit(EditCheck {
                run: run.as_str(),
                snapshot,
                project,
                path: spec.path,
                old: spec.old,
                new: spec.new,
            })
        });
    Some(match result {
        Ok(true) if spec.whole && all_done_without_clarification => IntentVerdict::Met {
            reason: format!(
                "已逐字节核实 {} 仅发生指定替换，其他内容和换行不变",
                spec.path
            ),
        },
        Ok(true) => IntentVerdict::Unknown {
            reason: "指定替换已核实，但不能据此确认整轮要求".into(),
        },
        Ok(false) if !spec.whole || !all_done_without_clarification => IntentVerdict::Unknown {
            reason: "最终文件不等于单次替换结果，不能仅凭此判定其他要求".into(),
        },
        Ok(false) => IntentVerdict::Gap {
            reason: "最终文件与指定单次替换的结果不符".into(),
            missing: vec![format!("{} 须仅替换指定原文，保留其他全部字节", spec.path)],
        },
        Err(why) => IntentVerdict::Unknown { reason: why.into() },
    })
}

fn targets(input: &str) -> Vec<regex::Match<'_>> {
    let mut paths = Vec::new();
    for cap in OUTPUT.captures_iter(input) {
        let m = cap.name("quoted").or_else(|| cap.name("bare")).unwrap();
        let path = m.as_str();
        let before = &input[..cap.get(0).unwrap().start()];
        if is_negated(before) {
            continue;
        }
        let after = &input[m.end()..];
        if let Some(close) = input[..m.start()].chars().next_back().and_then(quoted_end) {
            if !after.starts_with(close) {
                continue;
            }
        } else if path.chars().any(char::is_whitespace)
            || after.starts_with(|c: char| c == '/' || c == '_' || c.is_ascii_alphanumeric())
            || after
                .strip_prefix('.')
                .is_some_and(|s| s.starts_with(|c: char| c.is_ascii_alphanumeric()))
        {
            continue;
        }
        paths.push(m);
    }
    paths
}

/// 不认识的列表必须返回错误，不能悄悄跳过列检查。引号内的逗号是列名的一部分。
fn columns(s: &str) -> Option<Vec<String>> {
    let mut names = Vec::new();
    let s = s.trim_start();
    let mut rest = if let Some(list) = s.strip_prefix('[') {
        list.split_once(']')?.0.trim()
    } else if let Some((list, tail)) = s.strip_prefix('`').and_then(|r| r.split_once('`')) {
        if list.contains(',')
            && (tail.trim().is_empty() || tail.trim().starts_with(['。', '.', ';', '；']))
        {
            list
        } else {
            s
        }
    } else {
        s
    };
    loop {
        let first = rest.chars().next()?;
        let (name, tail) = if let Some(close) = quoted_end(first) {
            let (name, tail) = rest[first.len_utf8()..].split_once(close)?;
            (name, tail)
        } else {
            let end = rest
                .find(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
                .unwrap_or(rest.len());
            (&rest[..end], &rest[end..])
        };
        if name.is_empty() {
            return None;
        }
        names.push(name.to_string());
        rest = tail.trim_start();
        if let Some(next) = rest.strip_prefix([',', '，', '、']) {
            rest = next.trim_start();
        } else if let Some(next) = rest.strip_prefix("and ") {
            rest = next.trim_start();
        } else if rest.is_empty()
            || rest.starts_with(['。', '.', ';', '；', '\n'])
            || tail.starts_with('\n')
        {
            return Some(names);
        } else {
            return None;
        }
    }
}

fn transform<'a>(input: &'a str, requested: &[regex::Match<'_>]) -> Option<regex::Captures<'a>> {
    let [output] = requested else { return None };
    if !output.as_str().to_ascii_lowercase().ends_with(".csv") { return None; }
    CSV_TRANSFORM.captures(&input[..output.start()])
}

/// 只读文本任务的路径：只认用户原话里写出的确切项目相对路径。
/// 独立的项目注记行只有和本轮项目一致才跳过；示例、任务自述、目录枚举一概不推断。
fn read_only_text_path<'a>(input: &'a str, project: Option<&str>) -> Option<&'a str> {
    let mut text = input.trim();
    if let Some((line, rest)) = text.split_once('\n') {
        if let Some(dir) = line
            .trim()
            .strip_prefix("项目目录：")
            .or_else(|| line.trim().strip_prefix("项目目录:"))
        {
            if Some(dir.trim().trim_end_matches(['/', '\\'])) == project {
                text = rest.trim_start();
            }
        }
    }
    let cap = READ_ONLY_TEXT
        .captures(text)
        .or_else(|| READ_ONLY_TEXT_EN.captures(text))?;
    let path = cap
        .name("quoted")
        .or_else(|| cap.name("bare"))?
        .as_str()
        .trim();
    (!path.is_empty() && path.len() <= 256).then_some(path)
}

/// 只读文本任务的输入底片。在首任务派发前采一次，验收时按完整字节比对。
/// 采样失败不是"没有这个文件"的证据，只是没有证据 —— compare 会如实说无法核实。
pub(super) struct TextBaseline<'a> {
    project: Option<&'a str>,
    path: &'a str,
    before: Option<super::deliverable::TextSample>,
}

impl<'a> TextBaseline<'a> {
    pub fn capture(sink: &dyn DeliverableSink, project: Option<&'a str>, input: &'a str) -> Option<Self> {
        let path = read_only_text_path(input, project)?;
        Some(Self { project, path, before: sink.sample_input_text(project, path) })
    }

    pub fn compare(&self, sink: &dyn DeliverableSink) -> super::intent::TextInputEvidence<'_> {
        let same_bytes = self.before.as_ref().and_then(|before| {
            let after = sink.sample_input_text(self.project, self.path)?;
            Some(before.bytes == after.bytes)
        });
        super::intent::TextInputEvidence {
            path: self.path,
            before: self.before.as_ref().map(|s| s.text.as_str()),
            same_bytes,
        }
    }
}

pub(super) struct CsvBaseline<'a> {
    project: Option<&'a str>,
    path: &'a str,
    before: Option<super::deliverable::CsvSample>,
}

impl<'a> CsvBaseline<'a> {
    pub fn capture(sink: &dyn DeliverableSink, project: Option<&'a str>, input: &'a str) -> Option<Self> {
        let cap = transform(input, &targets(input))?;
        // 输出识别可按行匹配，但示例、引用或别的前置说明不能授权读取输入。
        let prefix = input[..cap.get(0)?.start()].trim();
        if !prefix.is_empty() {
            let dir = prefix.strip_prefix("项目目录：").or_else(|| prefix.strip_prefix("项目目录:"))?;
            if Some(dir.trim().trim_end_matches(['/', '\\'])) != project { return None; }
        }
        let path = cap.name("cn").or_else(|| cap.name("en"))?.as_str();
        Some(Self { project, path, before: sink.sample_input_csv(project, path) })
    }

    pub fn compare(&self, sink: &dyn DeliverableSink) -> super::intent::CsvInputEvidence<'_> {
        let same_bytes = self.before.as_ref().and_then(|before| {
            let after = sink.sample_input_csv(self.project, self.path)?;
            Some(before.bytes == after.bytes)
        });
        super::intent::CsvInputEvidence {
            path: self.path,
            before: self.before.as_ref().and_then(|s| s.table.as_ref()),
            same_bytes,
        }
    }
}

#[derive(Default)]
pub(super) struct Evidence {
    pub files: Vec<ObservedFile>,
    pub unverified: Vec<String>,
    pub missing: Vec<String>,
}

impl Evidence {
    pub fn gap(&self) -> Option<IntentVerdict> {
        (!self.missing.is_empty()).then(|| IntentVerdict::Gap {
            reason: "指定输出缺少可核实的产物证据".into(),
            missing: self.missing.clone(),
        })
    }
}

pub(super) fn gather<'a>(
    sink: Option<&dyn DeliverableSink>,
    project: Option<&str>,
    input: &'a str,
    claims: impl Iterator<Item = &'a str>,
) -> Evidence {
    let requested = targets(input);
    let csv_count = requested
        .iter()
        .filter(|p| p.as_str().to_ascii_lowercase().ends_with(".csv"))
        .count();
    let csv_transform = transform(input, &requested).is_some();
    let mut evidence = Evidence::default();
    let mut seen = std::collections::HashSet::new();
    for (path, target) in requested
        .into_iter()
        .map(|m| (m.as_str(), Some(m)))
        .chain(claims.filter(|_| !csv_transform).map(|p| (p, None)))
    {
        let required = target.is_some();
        let qualified = target
            .filter(|_| !path.contains(['/', '\\']))
            .and_then(|m| {
                DIR_BEFORE
                    .captures(&input[..m.start()])
                    .or_else(|| DIR_AFTER.captures(&input[m.end()..]))
            })
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .filter(|d| {
                !matches!(
                    *d,
                    "项目" | "当前项目" | "当前" | "根" | "current" | "project"
                )
            })
            .map(|dir| format!("{}/{path}", dir.trim_end_matches(['/', '\\'])));
        let path = qualified.as_deref().unwrap_or(path);
        if !seen.insert(path.to_string()) {
            continue;
        }
        if seen.len() > 32 {
            if required {
                evidence
                    .missing
                    .push(format!("未核验 {path} 等输出：超出单轮文件数上限"));
            }
            break;
        }
        let observation = sink
            .ok_or_else(|| "没有项目文件读取器".to_string())
            .and_then(|s| {
                if csv_transform {
                    s.observe_output(project, path, true)
                } else {
                    s.observe(project, path)
                }
            });
        match observation {
            Err(why) => {
                let note = format!("未核验 {path}：{why}");
                if required {
                    evidence.missing.push(note);
                } else {
                    evidence.unverified.push(note);
                }
            }
            Ok(file) => {
                if let Some(target) = target.filter(|_| path.to_ascii_lowercase().ends_with(".csv"))
                {
                    // 优先找输出名之后的约束；不要把输入 CSV 的字段或 headers.csv 本身当作要求。
                    let tail = &input[target.end()..];
                    let before = &input[..target.start()];
                    let schema = if HEADER.is_match(tail) || CN_COLUMN_LIST.is_match(tail) {
                        tail
                    } else if !before.to_ascii_lowercase().contains(".csv") {
                        before
                    } else {
                        ""
                    };
                    check_header(&file, schema, csv_count, &mut evidence.missing);
                }
                if !evidence.files.iter().any(|f| f.path == file.path) {
                    evidence.files.push(file);
                }
            }
        }
    }
    if csv_count == 0 {
        if let Some(m) = CSV_OUTPUT.find(input) {
            if !is_negated(&input[..m.start()]) {
                let csvs: Vec<_> = evidence
                    .files
                    .iter()
                    .filter(|f| f.csv_header.is_some())
                    .collect();
                match csvs.as_slice() {
                    [] => evidence
                        .missing
                        .push("要求交付 CSV，但没有可核实的 CSV 文件路径和表头".into()),
                    [one] => check_header(one, &input[m.end()..], 1, &mut evidence.missing),
                    _ if HEADER.is_match(&input[m.end()..]) => {
                        evidence.missing.push("无法确定所需表头对应哪份 CSV".into())
                    }
                    _ => (),
                }
            }
        }
    }
    evidence
}

fn is_negated(before: &str) -> bool {
    let before = before.trim_end().to_ascii_lowercase();
    [
        "don't",
        "do not",
        "not",
        "不要",
        "不必",
        "无需",
        "别",
        "如何",
        "怎么",
        "怎样",
        "how to",
        "how do i",
        "how can i",
    ]
    .iter()
    .any(|s| before.ends_with(s))
}

fn check_header(file: &ObservedFile, tail: &str, count: usize, missing: &mut Vec<String>) {
    let Some(header) = &file.csv_header else {
        missing.push(format!("未取得 {} 的 CSV 表头", file.path));
        return;
    };
    let (spec, exact) =
        if let Some(names) = CN_COLUMN_LIST.captures(tail).and_then(|c| c.name("names")) {
            (names.as_str(), false)
        } else if let Some(marker) = HEADER.find(tail) {
            let text = marker.as_str().trim().to_ascii_lowercase();
            let exact = (text.starts_with("header") || text.starts_with("表头"))
                && !["include", "包含", "包括"].iter().any(|s| text.contains(s));
            (&tail[marker.end()..], exact)
        } else {
            return;
        };
    let path = &file.path;
    match (count, columns(spec)) {
        (1, Some(names)) => {
            let absent: Vec<_> = names
                .iter()
                .filter(|n| !header.contains(n))
                .cloned()
                .collect();
            if !absent.is_empty() {
                missing.push(format!("{path} 的 CSV 表头缺列：{}", absent.join("、")));
            } else if exact && header != &names {
                missing.push(format!(
                    "{path} 的 CSV 表头与指定顺序或列数不符，应为：{}",
                    names.join("、")
                ));
            }
        }
        _ => missing.push(format!("无法确定或核对 {path} 对应的必需列名")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{deliverables::WorkspaceDeliverables, sandbox::Workspace};
    use std::{fs, path::PathBuf, sync::Arc};

    struct Fixture(PathBuf, WorkspaceDeliverables);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("tb-intent-{}", uuid::Uuid::now_v7()));
            let sink = WorkspaceDeliverables::new(Arc::new(Workspace::open(&root).unwrap()));
            Self(root, sink)
        }
        fn put(&self, path: &str, text: &str) {
            let p = self.0.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        fn check(&self, prompt: &str, claims: &[&str]) -> Evidence {
            gather(Some(&self.1), Some("main"), prompt, claims.iter().copied())
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const EDIT: &str = "项目目录：qa/\n\n在已有的 list.txt 中只把「乙：待办」改为「乙：完成」，其他内容及换行都保留。";
    const BEFORE: &str = "\u{feff}甲：留存\r\n乙：待办\n丙：留存\r\n";

    // 用真实工具、事件总线、文件底片；不拿手写的成功事件验证生产事件格式。
    fn perform_edit(f: &Fixture, path: &str) -> (RunId, Vec<Event>) {
        perform_edits(f, &[(path, "乙：待办", "乙：完成")])
    }

    fn perform_edits(f: &Fixture, edits: &[(&str, &str, &str)]) -> (RunId, Vec<Event>) {
        use crate::bus::EventBus;
        use crate::core::{cancel::CancelToken, llm::ToolCallReq};
        use crate::runtime::{AutoApproveBroker, Emitter};
        use crate::store::MemStore;
        use crate::tools::{ToolContext, ToolRegistry};

        let ws = Arc::new(Workspace::open(&f.0).unwrap());
        let mut registry = ToolRegistry::new(ws.clone());
        registry.register(Arc::new(crate::tools::fs::EditTool));
        let bus = Arc::new(EventBus::new(Box::new(MemStore::new())));
        let run = RunId::new();
        let cx = ToolContext {
            ws,
            emit: Emitter::new(
                bus.clone(),
                run.clone(),
                "a".into(),
                "t".into(),
                Arc::new(AutoApproveBroker),
            ),
            project: Some("qa".into()),
            dept: String::new(),
            agent: String::new(),
            task_goal: None,
            cancel: CancelToken::never(),
             session: None,
             plan: None,
        };
        for &(path, old, new) in edits {
            let req = ToolCallReq {
                id: "c".into(),
                name: "fs.edit".into(),
                arguments: serde_json::json!({"path":path,"old":old,"new":new}).to_string(),
            };
            let out = futures::executor::block_on(registry.execute(&req, &cx));
            assert!(out.ok, "{}", out.content);
        }
        let events = bus.events_of(&run).unwrap();
        (run, events)
    }

    fn verdict(f: &Fixture, run: &RunId, prompt: &str, events: &[Event]) -> IntentVerdict {
        verify_edit(Some(&f.1), run, Some("qa"), prompt, events, true).unwrap()
    }

    #[test]
    fn edit_evidence_compares_project_bytes_including_final_newline() {
        let f = Fixture::new();
        f.put("list.txt", "工作区同名文件不能作为底片");
        f.put("qa/list.txt", BEFORE);
        let (run, events) = perform_edit(&f, "list.txt");
        assert_eq!(verdict(&f, &run, EDIT, &events).ok(), Some(true));
        let expected = BEFORE.replace("乙：待办", "乙：完成");
        for bad in [
            expected.clone() + "\n",
            expected.replace("\r\n", "\n"),
            expected.replace("甲", "丁"),
        ] {
            f.put("qa/list.txt", &bad);
            assert_eq!(verdict(&f, &run, EDIT, &events).ok(), Some(false));
        }
    }

    #[test]
    fn edit_evidence_missing_snapshot_or_oversized_final_is_unknown() {
        let f = Fixture::new();
        f.put("qa/list.txt", BEFORE);
        let (run, events) = perform_edit(&f, "list.txt");
        f.put("qa/list.txt", &"x".repeat(512 * 1024 + 1));
        assert_eq!(verdict(&f, &run, EDIT, &events).ok(), None);

        f.put("qa/list.txt", &BEFORE.replace("乙：待办", "乙：完成"));
        let snap = edit_snapshot(&run, &events).unwrap();
        let archive =
            f.0.join(".harness/snapshots")
                .join(snap.snapshot_id.as_str());
        fs::remove_file(archive.join("files/qa/list.txt")).unwrap();
        assert_eq!(verdict(&f, &run, EDIT, &events).ok(), None);
    }

    #[test]
    fn edit_evidence_qualified_names_not_basename_or_extra_requirements() {
        let f = Fixture::new();
        f.put("qa/docs/本月 清单.txt", BEFORE);
        let (run, events) = perform_edit(&f, r".\qa\docs\.\本月 清单.txt");
        for path in ["docs/本月 清单.txt", r".\qa\docs\本月 清单.txt"] {
            let prompt = EDIT.replace("list.txt", &format!("`{path}`"));
            assert_eq!(verdict(&f, &run, &prompt, &events).ok(), Some(true));
            assert_eq!(
                verdict(&f, &run, &(prompt + "再写一份摘要。"), &events).ok(),
                None
            );
        }
        f.put("qa/本月 清单.txt", &BEFORE.replace("乙：待办", "乙：完成"));
        for wrong in [
            "`本月 清单.txt`",
            "`../docs/本月 清单.txt`",
            "`.harness/本月 清单.txt`",
        ] {
            assert_eq!(
                verdict(&f, &run, &EDIT.replace("list.txt", wrong), &events).ok(),
                None
            );
        }
    }

    #[test]
    fn edit_evidence_rejects_missing_failed_repeated_or_stale_writes() {
        let f = Fixture::new();
        f.put("qa/list.txt", BEFORE);
        let (run, events) = perform_edit(&f, "list.txt");
        let writes: Vec<_> = events
            .into_iter()
            .filter(|e| {
                matches!(
                    &e.body,
                    EventBody::ToolCall(_) | EventBody::WorkspaceSnapshot(_)
                )
            })
            .collect();
        assert_eq!(writes.len(), 3);
        for partial in [&writes[..0], &writes[..2], &writes[1..]] {
            assert_eq!(verdict(&f, &run, EDIT, partial).ok(), None);
        }
        let mut failed = writes.clone();
        if let EventBody::ToolCall(p) = &mut failed[2].body {
            p.ok = Some(false);
        }
        assert_eq!(verdict(&f, &run, EDIT, &failed).ok(), None);
        let mut reads = writes.clone();
        for e in &mut reads {
            if let EventBody::ToolCall(p) = &mut e.body {
                p.tool = "fs.read".into();
                p.risk = RiskLevel::Read;
            }
        }
        assert_eq!(verdict(&f, &run, EDIT, &reads).ok(), None);
        // 只看第二份底片会恰好通过，但第一笔已改坏不该动的内容。
        f.put("qa/list.txt", BEFORE);
        let (second, twice) = perform_edits(
            &f,
            &[
                ("qa/list.txt", "甲：留存", "甲：已动"),
                ("list.txt", "乙：待办", "乙：完成"),
            ],
        );
        assert_eq!(verdict(&f, &second, EDIT, &twice).ok(), None);

        // 相同路径、相同前后字节，但事件引用了另一轮的底片。
        f.put("qa/list.txt", BEFORE);
        let (next, mut stale) = perform_edit(&f, "list.txt");
        let old_id = edit_snapshot(&run, &writes).unwrap().snapshot_id.clone();
        for e in &mut stale {
            if let EventBody::WorkspaceSnapshot(s) = &mut e.body {
                s.snapshot_id = old_id.clone();
            }
        }
        assert_eq!(verdict(&f, &next, EDIT, &stale).ok(), None);
    }

    #[test]
    fn report_and_wrong_directory_cannot_satisfy_target() {
        let f = Fixture::new();
        let prompt = "Read input.csv and save results to reports/out.csv with columns id,total";
        f.put(
            ".harness/deliverables/run.md",
            "已写好 reports/out.csv，列为 id,total",
        );
        f.put("reports/out.csv", "id,total\n1,2");
        f.put("main/wrong/out.csv", "id,total\n1,2");
        let e = f.check(prompt, &[".harness/deliverables/run.md", "wrong/out.csv"]);
        assert_eq!(e.files.len(), 1);
        assert_eq!(e.files[0].path, "main/wrong/out.csv");
        assert_eq!(e.missing.len(), 1, "{:?}", e.missing);
        assert!(e.gap().unwrap().missing()[0].contains("reports/out.csv"));
        f.put("main/out.csv", "id,total\n");
        for prompt in [
            "在 reports 目录下生成 out.csv",
            "create out.csv in the reports directory",
        ] {
            assert!(f.check(prompt, &[]).missing[0].contains("reports/out.csv"));
        }
        let e = gather(None, None, prompt, std::iter::empty());
        assert!(e.missing[0].contains("没有项目文件读取器"));
    }

    #[test]
    fn checks_actual_header_not_rows_or_claims() {
        let f = Fixture::new();
        let prompt = "根据 输入.csv，导出到“报表/本月 汇总.csv”，表头为「姓名」、\"金额,含税\"。";
        f.put(
            "main/报表/本月 汇总.csv",
            "姓名,总额\r\n示例,\"金额,含税\"\r\n",
        );
        assert!(f.check(prompt, &[]).missing[0].contains("缺列：金额,含税"));
        f.put("main/报表/本月 汇总.csv", "\u{feff}姓名,\"金额,含税\"\r\n");
        let e = f.check(prompt, &[]);
        assert!(e.gap().is_none(), "{:?}", e.missing);
        assert_eq!(
            e.files[0].csv_header.as_ref().unwrap(),
            &["姓名", "金额,含税"]
        );
        assert!(f.1.observe(Some("main"), "main/报表/本月 汇总.csv").is_ok());
        assert!(f.1.observe(Some("main"), "../报表/本月 汇总.csv").is_err());
    }

    #[test]
    fn csv_transform_observes_only_the_resolved_project_output() {
        let f = Fixture::new();
        let prompt = "项目目录：qa/\n\n读取 ledger.csv，仅对 status 为确认的行按 qty 乘 unit 计算，生成 result.csv。表头为 id,amount；保留输入顺序，不要汇总行，不改源文件。";
        for wrong in ["result.csv", "qa/nested/result.csv", "qa2/result.csv", "qa/ledger.csv", "qa/.harness/result.csv"] {
            f.put(wrong, "id,amount\n不相关,999");
        }
        let claims = ["nested/result.csv", "ledger.csv", ".harness/result.csv", "qa/result.csv"];
        let check = |prompt: &str| gather(Some(&f.1), Some("qa"), prompt, claims.into_iter());
        let absent = check(prompt);
        assert!(absent.gap().is_some() && absent.files.is_empty());
        f.put("qa/result.csv", "\u{feff}id,amount\r\n\"a,b\",14\r\n\"multi\r\nline\",5");
        for path in ["result.csv", r".\qa\result.csv"] {
            let evidence = check(&prompt.replace("result.csv", path));
            assert!(evidence.gap().is_none(), "{:?}", evidence.missing);
            let [file] = evidence.files.as_slice() else { panic!("只应观察指定输出") };
            assert_eq!(file.project_path.as_deref(), Some("result.csv"));
            assert_eq!(file.path, "qa/result.csv");
            assert_eq!(serde_json::json!(file.csv_rows), serde_json::json!([["a,b", "14"], ["multi\r\nline", "5"]]));
        }
        for bad in ["../qa2/result.csv", ".harness/result.csv", "nested/missing/result.csv"] {
            let evidence = check(&prompt.replace("result.csv", bad));
            assert!(evidence.gap().is_some() && evidence.files.is_empty());
        }
    }

    #[test]
    fn csv_baseline_compares_bytes_and_keeps_original_logical_rows() {
        let f = Fixture::new();
        let goal = "项目目录：main/\n\n读取 docs/items.csv，按数量排序，生成 sorted.csv。";
        let path = "main/docs/items.csv";
        let original = "\u{feff}label,value\r\n\"x,y\",8\r\n\"two\r\nlines\",3\r\n";
        f.put(path, original);
        let b = CsvBaseline::capture(&f.1, Some("main"), goal).unwrap();
        for (text, equal) in [(original.to_owned(), true), (original.trim_start_matches('\u{feff}').into(), false),
                              (original.replace(",8", ",7"), false), (original.into(), true)] {
            f.put(path, &text);
            let e = b.compare(&f.1);
            assert_eq!(e.same_bytes, Some(equal));
            let table = e.before.unwrap();
            assert_eq!(table.header, ["label", "value"]);
            assert_eq!(serde_json::json!(table.rows), serde_json::json!([["x,y", "8"], ["two\r\nlines", "3"]]));
        }
    }

    #[test]
    fn csv_baseline_requires_explicit_read_and_exact_project_path() {
        let f = Fixture::new();
        for path in ["items.csv", "other/items.csv", "main/nested/items.csv", "main/.harness/items.csv"] {
            f.put(path, "a\nwrong");
        }
        for path in ["items.csv", "../other/items.csv", ".harness/items.csv"] {
            let goal = format!("convert {path} to summary.csv");
            let b = CsvBaseline::capture(&f.1, Some("main"), &goal).unwrap();
            // 事后出现的文件不能补作执行前基线。
            f.put("main/items.csv", "a\nlate");
            let e = b.compare(&f.1);
            assert!(e.before.is_none() && e.same_bytes.is_none());
        }
        for goal in ["read items.csv", "do not convert items.csv to new.csv", "示例：\nconvert items.csv to new.csv",
                     "项目目录：other/\nconvert items.csv to new.csv", "create new.csv", "convert items.csv to new.csv; create extra.csv"] {
            assert!(CsvBaseline::capture(&f.1, Some("main"), goal).is_none(), "{goal}");
        }
    }

    #[test]
    fn csv_baseline_never_treats_partial_bytes_or_rows_as_complete() {
        let f = Fixture::new();
        let capture = || CsvBaseline::capture(&f.1, Some("main"), "convert data.csv to final.csv").unwrap();
        let path = "main/data.csv";
        f.put(path, "col\n");
        let small = capture();
        assert!(small.compare(&f.1).before.unwrap().rows.is_empty());
        f.put(path, &"x".repeat(16 * 1024 + 1));
        assert_eq!(small.compare(&f.1).same_bytes, None);
        let large = capture();
        assert!(large.compare(&f.1).before.is_none() && large.compare(&f.1).same_bytes.is_none());
        for data in ["col\n".to_owned() + &"x\n".repeat(5), "col\n".to_owned() + &"x".repeat(513),
                     "col\n\"unclosed".into(), "col\nx,y".into()] {
            f.put(path, &data);
            let b = capture();
            let e = b.compare(&f.1);
            assert_eq!(e.same_bytes, Some(true));
            assert!(e.before.is_none());
        }
    }

    #[test]
    fn csv_rows_require_explicit_conversion_and_complete_bounded_records() {
        let f = Fixture::new();
        let prompt = "convert source.csv to reports/other.csv";
        let path = "main/reports/other.csv";
        f.put(path, "key,value\n");
        let e = f.check(prompt, &[]);
        assert_eq!(e.files[0].project_path.as_deref(), Some("reports/other.csv"));
        assert_eq!(e.files[0].csv_rows, Some(vec![]));
        for data in ["a,b\n".repeat(5), "a,".to_string() + &"b".repeat(512),
                     "a,".to_string() + &"b".repeat(16 * 1024), "a\n".into(), "\"bad,b".into()] {
            f.put(path, &format!("key,value\n{data}"));
            assert!(f.check(prompt, &[]).files[0].csv_rows.is_none());
        }
        f.put(path, "key,value\nx,1");
        for other in ["create reports/other.csv", "read source.csv", "do not convert source.csv to reports/other.csv"] {
            assert!(f.check(other, &["reports/other.csv"]).files[0].csv_rows.is_none());
        }
    }

    #[test]
    fn reading_or_mentioning_inputs_does_not_require_an_output() {
        let f = Fixture::new();
        assert!(f
            .check(
                "Compare src.csv and old.csv. Do not write example.csv.",
                &[]
            )
            .gap()
            .is_none());
        assert_eq!(
            targets("convert input.csv to output.csv")
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>(),
            ["output.csv"]
        );
        assert!(targets("write a summary of input.csv").is_empty());
        assert!(f.check("生成一份 CSV 文件，表头为 id", &[]).gap().is_some());
        f.put("main/any.csv", "id\n");
        assert!(f
            .check("生成一份 CSV 文件，表头为 id", &["any.csv"])
            .gap()
            .is_none());
    }

    #[test]
    fn malformed_or_oversized_headers_do_not_pass() {
        let f = Fixture::new();
        for header in [String::new(), "\"never closed".into(), "a".repeat(17000)] {
            f.put("main/x.csv", &header);
            let e = f.check("create x.csv", &[]);
            assert!(e.files.is_empty() && e.missing[0].contains("表头"));
        }
    }

    const READ_GOAL: &str = "项目目录：qa/\n\n读取 receipt.txt，只回复其中的收件码，不改任何文件。";

    #[test]
    fn text_baseline_compares_complete_bytes_and_never_overwrites_itself() {
        let f = Fixture::new();
        let path = "qa/receipt.txt";
        let original = "收件码 F602EE5D8D\r\n附言：请勿改动\n";
        f.put(path, original);
        let b = TextBaseline::capture(&f.1, Some("qa"), READ_GOAL).unwrap();
        let e = b.compare(&f.1);
        assert_eq!(e.path, "receipt.txt");
        assert_eq!(e.before, Some(original));
        assert_eq!(e.same_bytes, Some(true));
        for changed in [
            "收件码 F602EE5D8D\n附言：请勿改动\n",
            "收件码 WRONG\r\n附言：请勿改动\n",
        ] {
            f.put(path, changed);
            let e = b.compare(&f.1);
            assert_eq!(e.same_bytes, Some(false), "换行或内容任一变化都要判不同");
            assert_eq!(e.before, Some(original), "基线不能被验收时的文件覆盖");
        }
        f.put(path, original);
        assert_eq!(b.compare(&f.1).same_bytes, Some(true));
    }

    #[test]
    fn text_baseline_rejects_unusable_files_without_claiming_unchanged() {
        let f = Fixture::new();
        let path = "qa/receipt.txt";
        // 执行前不存在、事后才出现的文件不能补作底片。
        let b = TextBaseline::capture(&f.1, Some("qa"), READ_GOAL).unwrap();
        f.put(path, "late");
        let e = b.compare(&f.1);
        assert!(e.before.is_none() && e.same_bytes.is_none(), "{e:?}");

        let check_bad = || {
            let b = TextBaseline::capture(&f.1, Some("qa"), READ_GOAL).unwrap();
            let e = b.compare(&f.1);
            assert!(e.before.is_none() && e.same_bytes.is_none(), "{e:?}");
        };
        f.put(path, "a\0b");
        check_bad();
        fs::write(f.0.join(path), [0xff, 0xfe]).unwrap();
        check_bad();
        f.put(path, &"x".repeat(16 * 1024 + 1));
        check_bad();
        fs::remove_file(f.0.join(path)).unwrap();
        fs::create_dir(f.0.join(path)).unwrap();
        check_bad();
        fs::remove_dir(f.0.join(path)).unwrap();

        for goal in [
            "项目目录：qa/\n\n读取 ../receipt.txt，只回复其中的收件码，不改任何文件。",
            "项目目录：qa/\n\n读取 .harness/receipt.txt，只回复其中的收件码，不改任何文件。",
        ] {
            let b = TextBaseline::capture(&f.1, Some("qa"), goal).unwrap();
            let e = b.compare(&f.1);
            assert!(e.before.is_none() && e.same_bytes.is_none(), "{goal}: {e:?}");
        }
    }

    #[test]
    fn text_baseline_rejects_symlinks() {
        let f = Fixture::new();
        f.put("qa/plain.txt", "real");
        let target = f.0.join("qa/plain.txt");
        let link = f.0.join("qa/receipt.txt");
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&target, &link);
        if made.is_ok() {
            let b = TextBaseline::capture(&f.1, Some("qa"), READ_GOAL).unwrap();
            let e = b.compare(&f.1);
            assert!(e.before.is_none() && e.same_bytes.is_none(), "{e:?}");
            fs::remove_file(link).unwrap();
        }
    }

    #[test]
    fn text_baseline_requires_all_three_conditions_and_exact_user_path() {
        let f = Fixture::new();
        f.put("qa/receipt.txt", "qa 的");
        f.put("receipt.txt", "根的");
        let b = TextBaseline::capture(&f.1, Some("qa"), READ_GOAL).unwrap();
        assert_eq!(b.compare(&f.1).before, Some("qa 的"));
        let b = TextBaseline::capture(&f.1, None, "读取 receipt.txt，只回复其中的收件码，不改任何文件。").unwrap();
        assert_eq!(b.compare(&f.1).before, Some("根的"), "路径就是用户写出的那个，不按项目猜");
        // 会话绑定的项目（原话里没有注记）同样按用户写出的相对路径取。
        let b = TextBaseline::capture(&f.1, Some("qa"), "读取 receipt.txt，只回复其中的收件码，不改任何文件。").unwrap();
        assert_eq!(b.compare(&f.1).before, Some("qa 的"));

        for goal in [
            "示例：读取 receipt.txt，只回复其中的收件码，不改任何文件。",
            "项目目录：other/\n\n读取 receipt.txt，只回复其中的收件码，不改任何文件。",
            "读取 receipt.txt，把其中的收件码告诉我，不改任何文件。",
            "读取 receipt.txt，只回复其中的收件码。",
            "读取 receipt.txt，只回复其中的收件码，改一下文件。",
            "读取 receipt.txt，只回复其中的收件码，不改任何文件。\n再加一行别的。",
        ] {
            assert!(
                TextBaseline::capture(&f.1, Some("qa"), goal).is_none(),
                "不该取底片：{goal}"
            );
        }
        // 换一个明确写出的文件名就用那个路径，不按收件码或示例猜。
        let b = TextBaseline::capture(
            &f.1,
            Some("qa"),
            "读取 notes/keep.md，只回复其中的内容，不改任何文件。",
        )
        .unwrap();
        let e = b.compare(&f.1);
        assert_eq!(e.path, "notes/keep.md");
        assert!(e.before.is_none(), "不存在的文件不能凭同名推断成别的底片");
        for goal in [
            "读取 receipt.txt，只回复其中的收件码，不要改动任何文件。",
            "读取 receipt.txt，仅回答其中的内容，且不用改文件。",
            "读取 `receipt.txt`，只回复其中的收件码，不改任何文件。",
            "Read receipt.txt, reply with only the code in it, do not modify any files.",
        ] {
            assert!(
                TextBaseline::capture(&f.1, Some("qa"), goal).is_some(),
                "应取到底片：{goal}"
            );
        }
    }
}


