//! SQLite 实现。
//!
//! 用 `rusqlite` 的 bundled 特性自带 SQLite 源码编译，所以**不依赖机器上装了什么** ——
//! 这点很关键：本机 `sqlite3` 命令行是 Android platform-tools 版，没编 FTS5，
//! 拿它当依赖会在别人机器上直接翻车。

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use super::{
    bigram_index, AccountRow, ApprovalRuleRow, CronFiringRow, UsageAgent, UsageDay, UsageProject, UsageSummary, UsageUnattributed, UsageWork, WorkDecisionRow, WorkEvidence, WorkItemRow, fts_query, fts_query_any, normalize_lesson, CronRow, EntityEventRow, EntityRow, ExternalGrantRow,
    FactCandidateRow, FactRow, KbChunkRow, KbDocRow, KbHit, LessonRow, LessonSave, MemoryEditRow,
    MemoryStatusEditRow, PlaceRow, RecallLogEntry,
    RecallView, RunBrief, ProjectProgress, SessionOrigin, SessionRow, Store, StoreError, TurnFile, TurnRow,
    WorkbenchRunRow, WorkbenchSnapshot,
};
use crate::domain::event::{Event, EventBody, EventId, RunId, PROTOCOL_VERSION};
use crate::domain::ids::TaskId;
use crate::domain::reducer::BoardState;

/// schema 编译进二进制。部署时只有一个 exe，不用带 .sql 文件。
const SCHEMA: &str = include_str!("../../sql/schema.sql");

/// 活跃经验条数上限。超过就把最旧的归档（不删除）。
/// 32 是拍出来的：按一天十几轮、每轮约一条新经验的节奏够用一个工作周，
/// 而注入时还要过召回排序，池子太大只会拖慢判重的全量扫描。
/// 正式定义在 `store::mod`（编排器的 L2 聚类也要扫同样的池子），这里 re-export 语义。
use crate::store::{SkillRow, MAX_ACTIVE_LESSONS};

pub struct SqliteStore {
    conn: Connection,
}

/// 事实表的行 → 结构体。列顺序在几条查询里保持同一套
/// （id, kind, scope_ref, body, pinned, salience, hits, created_at）。
/// 项目**记忆**的物理标识。老版本把所有经验硬编码成
/// `project:tokenbuddy`，等于没有分桶；现在按会话所属项目分开存。
/// 技能不在此列：技能是全局目录，所有项目共享（`skill:global`）。
fn project_scope_ref(project: &str) -> String {
    let p = project.trim();
    let p = if p.is_empty() { "main" } else { p };
    format!("project:{}", p.replace(':', "_"))
}

/// 列表里展示的一句话摘要。
/// 技能正文常带 YAML frontmatter，直接截前 120 字会把 `--- name: ...`
/// 原样显示出来；这里优先取 frontmatter 的 description，再退回正文第一段。
fn display_summary(body: &str) -> String {
    let text = body
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut text = text.trim();
    let resolved: Option<String>;

    if text.starts_with("---") {
        if let Some(end_rel) = text[3..].find("\n---") {
            let front = &text[3..3 + end_rel];
            let mut desc = String::new();
            let mut in_desc = false;
            for line in front.lines() {
                let trimmed = line.trim();
                if in_desc {
                    if line.starts_with(' ') || line.starts_with('\t') {
                        if !trimmed.is_empty() {
                            if !desc.is_empty() {
                                desc.push(' ');
                            }
                            desc.push_str(trimmed);
                        }
                        continue;
                    }
                    break;
                }
                if let Some(rest) = trimmed.strip_prefix("description:") {
                    let rest = rest.trim();
                    if !rest.is_empty() && rest != ">" && rest != "|" {
                        desc.push_str(rest);
                        break;
                    }
                    in_desc = true;
                }
            }
            if !desc.trim().is_empty() {
                resolved = Some(desc.trim().to_string());
            } else {
                resolved = Some(text[3 + end_rel + 4..].trim().to_string());
            }
            text = resolved.as_deref().unwrap_or(text);
        }
    }

    let mut picked = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with("name:")
            || trimmed.starts_with("triggers:")
            || trimmed.starts_with("emoji:")
        {
            continue;
        }
        picked = trimmed.to_string();
        break;
    }
    if picked.is_empty() {
        picked = text.to_string();
    }
    picked
        .replace('\n', " ")
        .chars()
        .take(160)
        .collect::<String>()
        .trim()
        .to_string()
}

/// 一个项目可见的桶：自己的桶 + 主桶。
/// 主桶承载“踩坑经验 / 长期偏好”这类跨项目都要用的记忆；
/// 项目自己的经验不会反向漏到别的项目。
fn visible_scopes(project: &str) -> (String, String) {
    (project_scope_ref(project), project_scope_ref("main"))
}

fn fact_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FactRow> {
    Ok(FactRow {
        id: r.get(0)?,
        kind: r.get(1)?,
        scope_ref: r
            .get::<_, Option<String>>(2)?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "user:owner".to_string()),
        body: r.get(3)?,
        pinned: r.get::<_, i64>(4)? != 0,
        salience: r.get(5)?,
        hits: r.get(6)?,
        created_at: r.get(7)?,
    })
}

impl SqliteStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let conn = Connection::open(path)?;
        // WAL 只对文件库有意义，内存库设了会返回 "memory"
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Self::init(conn)
    }

    pub fn open_memory() -> Result<Self, StoreError> {
        Self::init(Connection::open_in_memory()?)
    }

    fn insert_work_decision(
        &mut self,
        work_id: &str,
        from_state: &str,
        to_state: &str,
        actor: &str,
        open_ask: &str,
        at: i64,
        run_id: &str,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO work_decisions(work_id, from_state, to_state, actor, open_ask, decided_at, run_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![work_id, from_state, to_state, actor, open_ask, at, run_id.trim()],
        )?;
        Ok(())
    }

    fn init(conn: Connection) -> Result<Self, StoreError> {
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // 迁移必须在建 schema **之前**：schema 里有 `runs(session_id, started_at)`
        // 这个索引，而老库的 runs 表里根本没有 session_id —— 先跑 schema 会直接报
        // "no such column"，然后整库打不开。这类错误的难看之处在于：
        // 它发生在启动那一刻，而人的第一反应是"升级把数据弄坏了"。
        Self::migrate(&conn)?;
        conn.execute_batch(SCHEMA)?;
        // 旧版本把每条经验/技能都写成 `project:tokenbuddy`，因为写入处是硬编码。
        // 新规则把 main 当公共主桶：把历史数据迁进 main，否则升级后旧技能会
        // 突然“不属于任何项目”而从召回里消失。
        let _ = conn.execute(
            "UPDATE memories SET scope_ref = 'project:main'
             WHERE scope_ref IN ('project:tokenbuddy', '', 'project:')",
            [],
        );
        // 技能是全局目录，不是项目私产：历史技能行不论是哪个 project 桶，
        // 统一收进 `skill:global`。所有项目都能读到同一份技能列表；
        // 项目只决定本轮启用哪几条，记忆才按项目分桶。
        let _ = conn.execute(
            "UPDATE memories SET scope_ref = 'skill:global' WHERE kind = 'skill'",
            [],
        );
        // 老库里的记忆没有全文索引条目 —— schema 只建表，不回填数据。
        // 不回填的话，"这条经验明明在，搜却搜不到"会变成最难查的一类问题。
        Self::backfill_fts(&conn)?;
        Ok(SqliteStore { conn })
    }

    /// 给 `memories` 里还没有索引条目的行补建 bigram 索引（幂等，只跑一次有效）。
    fn backfill_fts(conn: &Connection) -> Result<(), StoreError> {
        let rows: Vec<(String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.body FROM memories m
                 WHERE m.status != 'archived'
                   AND NOT EXISTS (SELECT 1 FROM memories_fts f WHERE f.memory_id = m.id)",
            )?;
            let it =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            it.collect::<Result<Vec<_>, _>>()?
        };
        for (id, body) in rows {
            conn.execute(
                "INSERT INTO memories_fts (memory_id, search_text) VALUES (?1, ?2)",
                params![id, bigram_index(&body)],
            )?;
        }
        Ok(())
    }

    /// 记忆正文写进全文索引。**先删后插**：同一条被反复更新时不能留旧词，
    /// 否则"改了这条记忆，搜旧说法还能搜到"。
    fn fts_put(&self, id: &str, body: &str) -> Result<(), StoreError> {
        self.conn
            .execute("DELETE FROM memories_fts WHERE memory_id = ?1", params![id])?;
        self.conn.execute(
            "INSERT INTO memories_fts (memory_id, search_text) VALUES (?1, ?2)",
            params![id, bigram_index(body)],
        )?;
        Ok(())
    }

    /// 把一条记忆从全文索引里摘掉。归档后必须调 —— 索引里留着它，
    /// 检索会选中一条"已经不参与注入"的行，用户搜得到却看不到，最难查。
    fn fts_del(&self, id: &str) -> Result<(), StoreError> {
        self.conn
            .execute("DELETE FROM memories_fts WHERE memory_id = ?1", params![id])?;
        Ok(())
    }

    /// 只做"加列"这一类不会丢数据的迁移。删列/改类型一律不在这里做 ——
    /// 那需要重建表，风险等级完全不同，得单独写脚本并备份。
    fn migrate(conn: &Connection) -> Result<(), StoreError> {
        let runs_exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='runs'",
            [],
            |r| r.get(0),
        )?;
        if runs_exists == 0 {
            return Ok(()); // 新库：schema 会带着 session_id 一起建出来
        }
        let has_col: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('runs') WHERE name = 'session_id'",
            [],
            |r| r.get(0),
        )?;
        if has_col == 0 {
            conn.execute("ALTER TABLE runs ADD COLUMN session_id TEXT", [])?;
        }

        // runs.answer：老库只有 summary（运行汇报），没有"用户看到的回答"。
        // 加列安全（NULL/空回退到 summary），界面才有东西可显示。
        let has_answer: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('runs') WHERE name = 'answer'",
            [],
            |r| r.get(0),
        )?;
        if has_answer == 0 {
            conn.execute("ALTER TABLE runs ADD COLUMN answer TEXT", [])?;
        }
        // runs.hidden_at：用户删掉的聊天轮次。软删除，重启后不再长回来。
        let has_hidden: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('runs') WHERE name = 'hidden_at'",
            [],
            |r| r.get(0),
        )?;
        if has_hidden == 0 {
            conn.execute("ALTER TABLE runs ADD COLUMN hidden_at INTEGER", [])?;
        }

        // memory_recalls.adopted：老库没有这一列。加列是安全的（NULL = 没观测到），
        // 但**不能在建表语句里指望它** —— CREATE TABLE IF NOT EXISTS 对已存在的
        // 表是空操作，列不会自己长出来。
        let recalls_exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memory_recalls'",
            [],
            |r| r.get(0),
        )?;
        if recalls_exists > 0 {
            let has_adopted: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('memory_recalls') WHERE name = 'adopted'",
                [],
                |r| r.get(0),
            )?;
            if has_adopted == 0 {
                conn.execute("ALTER TABLE memory_recalls ADD COLUMN adopted INTEGER", [])?;
            }
        }
        // sessions.archived_at：自动归档去重用。同一会话归档过一次就打上时间戳，
        // 之后即使再闲置也不会重复生成文件 —— 没这个戳，"14 天没活动"每天都会
        // 命中一次，vault 里会一天多一份同样的归档。
        let sessions_exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sessions'",
            [],
            |r| r.get(0),
        )?;
        if sessions_exists > 0 {
            let has_archived: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name = 'archived_at'",
                [],
                |r| r.get(0),
            )?;
            if has_archived == 0 {
                conn.execute("ALTER TABLE sessions ADD COLUMN archived_at INTEGER", [])?;
            }
            // 删除是软删除：只把会话从列表里藏起来，轮次/经验/归档文件都保留。
            let has_deleted: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name = 'deleted_at'",
                [],
                |r| r.get(0),
            )?;
            if has_deleted == 0 {
                conn.execute("ALTER TABLE sessions ADD COLUMN deleted_at INTEGER", [])?;
            }
            // 会话归属哪个工作区：空串 = 旧数据，页面会把它归到主工作区。
            let has_project: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name = 'project'",
                [],
                |r| r.get(0),
            )?;
            if has_project == 0 {
                conn.execute(
                    "ALTER TABLE sessions ADD COLUMN project TEXT NOT NULL DEFAULT ''",
                    [],
                )?;
            }
            // 会话分叉：只存指针，不复制历史。老库加空列即可。
            for col in ["parent_session_id", "branch_from_run_id"] {
                let has: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name = ?1",
                    [col],
                    |r| r.get(0),
                )?;
                if has == 0 {
                    conn.execute(&format!("ALTER TABLE sessions ADD COLUMN {col} TEXT"), [])?;
                }
            }
            // 会话级模型档位：空 = 跟全局当前档位；非空 = 本会话专用（不改全局配置）。
            let has_model: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name = 'model_profile'",
                [],
                |r| r.get(0),
            )?;
            if has_model == 0 {
                conn.execute("ALTER TABLE sessions ADD COLUMN model_profile TEXT", [])?;
            }
        }

        // entity_events.actor：旧库的台账事件没有"谁记的"。加列安全（空 = 不显示），
        // 但 CREATE TABLE IF NOT EXISTS 对已存在的表是空操作，必须显式 ALTER。
        let events_exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='entity_events'",
            [],
            |r| r.get(0),
        )?;
        if events_exists > 0 {
            let has_actor: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('entity_events') WHERE name = 'actor'",
                [],
                |r| r.get(0),
            )?;
            if has_actor == 0 {
                conn.execute(
                    "ALTER TABLE entity_events ADD COLUMN actor TEXT NOT NULL DEFAULT ''",
                    [],
                )?;
            }
        }

        // entities.dept：主体台账的归属部门。老库要显式 ALTER。
        let ent_exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='entities'",
            [],
            |r| r.get(0),
        )?;
        if ent_exists > 0 {
            let has_dept: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('entities') WHERE name = 'dept'",
                [],
                |r| r.get(0),
            )?;
            if has_dept == 0 {
                conn.execute(
                    "ALTER TABLE entities ADD COLUMN dept TEXT NOT NULL DEFAULT ''",
                    [],
                )?;
            }
        }

        // work_items.dept：工单归属部门。空 = 公司级（谁都能看见），
        // 有值 = 只有这个部门和主助理看得见。老库要显式 ALTER。
        let work_exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='work_items'",
            [],
            |r| r.get(0),
        )?;
        if work_exists > 0 {
            let has_dept: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('work_items') WHERE name = 'dept'",
                [],
                |r| r.get(0),
            )?;
            if has_dept == 0 {
                conn.execute(
                    "ALTER TABLE work_items ADD COLUMN dept TEXT NOT NULL DEFAULT ''",
                    [],
                )?;
            }
            // 审计归属：谁登记、谁收单。老库同样要补列。
            for col in ["opened_by", "closed_by"] {
                let has: i64 = conn.query_row(
                    &format!(
                        "SELECT COUNT(*) FROM pragma_table_info('work_items') WHERE name = '{col}'"
                    ),
                    [],
                    |r| r.get(0),
                )?;
                if has == 0 {
                    conn.execute(
                        &format!("ALTER TABLE work_items ADD COLUMN {col} TEXT NOT NULL DEFAULT ''"),
                        [],
                    )?;
                }
            }
            // 长任务委派生命周期：说明、来源、幂等/续接键、提问与回报、快照。
            // 新列都有默认值，老库升级后不会影响既有工单读取。
            for (col, ddl) in [
                ("description", "TEXT NOT NULL DEFAULT ''"),
                ("source", "TEXT NOT NULL DEFAULT 'human'"),
                ("task_key", "TEXT NOT NULL DEFAULT ''"),
                ("continuity_key", "TEXT NOT NULL DEFAULT ''"),
                ("open_ask", "TEXT NOT NULL DEFAULT ''"),
                ("last_report", "TEXT NOT NULL DEFAULT ''"),
                ("review_note", "TEXT NOT NULL DEFAULT ''"),
                ("permission_snapshot", "TEXT NOT NULL DEFAULT '{}'"),
                ("model_snapshot", "TEXT NOT NULL DEFAULT '{}'"),
                ("accepted_at", "INTEGER"),
                ("decided_at", "INTEGER"),
                ("evidence", "TEXT NOT NULL DEFAULT '[]'"),
            ] {
                let has: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('work_items') WHERE name = ?1",
                    [col],
                    |r| r.get(0),
                )?;
                if has == 0 {
                    conn.execute(&format!("ALTER TABLE work_items ADD COLUMN {col} {ddl}"), [])?;
                }
            }

            // work_decisions.run_id：成本归因把 Agent 决策所在的那一轮挂到工单上。
            let wd_exists: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='work_decisions'",
                [],
                |r| r.get(0),
            )?;
            if wd_exists > 0 {
                let has_run: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('work_decisions') WHERE name='run_id'",
                    [],
                    |r| r.get(0),
                )?;
                if has_run == 0 {
                    conn.execute(
                        "ALTER TABLE work_decisions ADD COLUMN run_id TEXT NOT NULL DEFAULT ''",
                        [],
                    )?;
                }
            }

            // accounts.habits：绑定人的习惯偏好，托管时 Agent 照着决策。
            let acc_exists: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='accounts'",
                [],
                |r| r.get(0),
            )?;
            if acc_exists > 0 {
                let has: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('accounts') WHERE name = 'habits'",
                    [],
                    |r| r.get(0),
                )?;
                if has == 0 {
                    conn.execute(
                        "ALTER TABLE accounts ADD COLUMN habits TEXT NOT NULL DEFAULT ''",
                        [],
                    )?;
                }
            }
        }

        // cron_tasks：时区、运行锁、创建者/来源事件。cron_firings 由 SCHEMA 建表。
        let cron_exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='cron_tasks'",
            [],
            |r| r.get(0),
        )?;
        if cron_exists > 0 {
            for (col, ddl) in [
                ("timezone", "TEXT NOT NULL DEFAULT 'local'"),
                ("locked", "INTEGER NOT NULL DEFAULT 0"),
                ("creator", "TEXT NOT NULL DEFAULT 'owner'"),
                ("source_event_id", "TEXT"),
            ] {
                let has: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('cron_tasks') WHERE name = ?1",
                    [col],
                    |r| r.get(0),
                )?;
                if has == 0 {
                    conn.execute(&format!("ALTER TABLE cron_tasks ADD COLUMN {col} {ddl}"), [])?;
                }
            }
        }
        Ok(())
    }

    /// 按 id 取一条事实行（回滚后要返回复原结果）。
    fn get_fact(&self, id: &str) -> Result<Option<FactRow>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, kind, scope_ref, body,
                        CASE WHEN status = 'pinned' THEN 1 ELSE 0 END,
                        salience, hits, created_at
                 FROM memories WHERE id = ?1 AND status != 'archived'",
                params![id],
                fact_from_row,
            )
            .optional()?)
    }

    /// 直接查 SQL（给 demo / 调试用，不经 ORM）
    pub fn query_one<T, F>(&self, sql: &str, f: F) -> Result<Option<T>, StoreError>
    where
        F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    {
        Ok(self.conn.query_row(sql, [], f).optional()?)
    }

    pub fn query_list<T, F>(&self, sql: &str, f: F) -> Result<Vec<T>, StoreError>
    where
        F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], f)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 技能与错误模式共用的写入（判重 + 插入）。kind 在 SQL 里是字面量，
    /// 两处只差这一个词 —— 逻辑养两份迟早失同步。
    fn save_kind_row(
        &mut self,
        kind: &str,
        scope: &str,
        scope_ref: &str,
        id: &str,
        run: &RunId,
        title: &str,
        body: &str,
        summary: &str,
        at: i64,
        status: &str,
    ) -> Result<LessonSave, StoreError> {
        let title = normalize_lesson(title);
        // 判重按 title（= 簇首正文前缀）：同一簇再被扫到时 title 不变，
        // 第二次沉淀在这里被拦下 —— 面板上"技能沉淀了几次"必须等于真实新增数。
        // 判重也必须按桶：项目 A 有「写周报」不代表项目 B 不能自己学一条。
        let existing: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM memories
                 WHERE kind = ?1 AND title = ?2 AND scope_ref = ?3
                 LIMIT 1",
                params![kind, title, scope_ref],
                |r| r.get(0),
            )
            .ok();
        if existing.is_some() {
            return Ok(LessonSave { duplicated: true });
        }
        self.conn.execute(
            "INSERT INTO memories
               (id, kind, scope, scope_ref, title, body, summary, salience, confidence,
                hits, status, source_run_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0.5, 0.5,
                     0, ?10, ?8, ?9)",
            params![
                id,
                kind,
                scope,
                scope_ref,
                title,
                body,
                summary,
                run.as_str(),
                at,
                status
            ],
        )?;
        // 技能/模式的标题也要能搜到 —— 用户搜的是"那个字体坑"，不是正文原句
        self.fts_put(id, &format!("{title} {body}"))?;
        Ok(LessonSave { duplicated: false })
    }

    fn recent_kind_rows(&self, kind: &str, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, body, summary, created_at, hits, salience FROM memories
             WHERE kind = ?1 AND status != 'archived'
             ORDER BY created_at ASC, id ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![kind, limit.max(1) as i64], |r| {
            Ok(SkillRow {
                id: r.get(0)?,
                title: r.get(1)?,
                body: r.get(2)?,
                summary: r.get(3)?,
                created_at: r.get(4)?,
                hits: r.get(5)?,
                salience: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 只取"已上线"（`active` / `pinned`）的行：草稿不参加召回竞争。
    fn recall_kind_rows(&self, kind: &str, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, body, summary, created_at, hits, salience FROM memories
             WHERE kind = ?1 AND status IN ('active', 'pinned', 'mature')
             ORDER BY created_at ASC, id ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![kind, limit.max(1) as i64], |r| {
            Ok(SkillRow {
                id: r.get(0)?,
                title: r.get(1)?,
                body: r.get(2)?,
                summary: r.get(3)?,
                created_at: r.get(4)?,
                hits: r.get(5)?,
                salience: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn scope_map(
        &self,
        kind: &str,
    ) -> Result<std::collections::HashMap<String, String>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, scope_ref FROM memories WHERE kind = ?1")?;
        let rows = stmt.query_map(params![kind], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<Result<std::collections::HashMap<_, _>, _>>()?)
    }
}

/// 从一段 JSON 文本里抠出字符串字段。JSON 可能被上游截断（没有收尾 `}`），
/// 完整 `serde_json` 解析会失败，但 `"summary": "……"` 这一段通常还在。
fn json_string_field(body: &str, key: &str) -> Option<String> {
    let k = format!("\"{key}\"");
    let at = body.find(&k)?;
    let rest = &body[at + k.len()..];
    let colon = rest.find(':')?;
    let rest = &rest[colon + 1..];
    let q = rest.find('"')?;
    let mut out = String::new();
    let mut esc = false;
    for ch in rest[q + 1..].chars() {
        if esc {
            out.push(match ch {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                c => c,
            });
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == '"' {
            return Some(out.trim().to_string());
        } else {
            out.push(ch);
        }
    }
    None
}

/// 执行者有时会把**任务结果信封**（`{"summary":..,"artifacts":[..]}`）当成回答发出来。
/// 那是给编排层的结构化数据，不是人话；直接塞进聊天气泡，用户看到的就是一屏 JSON。
/// 能解析出 summary 就取它，解析不出就原样返回（真回答不动）。
fn humanize_answer(raw: &str) -> String {
    let t = raw.trim();
    let body = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .unwrap_or(t);
    let body = body.strip_suffix("```").unwrap_or(body).trim();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(s) = v.get("summary").and_then(|x| x.as_str()) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
        if let Some(s) = v.get("text").and_then(|x| x.as_str()) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    // 被截断的信封：完整解析失败，但字段还在
    if body.starts_with('{') || body.starts_with("{\"") || body.contains("\"summary\"") {
        if let Some(s) = json_string_field(body, "summary") {
            if !s.is_empty() {
                return s;
            }
        }
    }
    t.to_string()
}

impl SqliteStore {
    /// 这一轮**用户看到的回答**：最后一条执行者消息（优先 main），
    /// planner 的「做完了：N/N」是运行汇报，不算回答。
    fn final_answer(&self, run: &str) -> Result<Option<String>, StoreError> {
        let payload: Option<String> = self
            .conn
            .query_row(
                "SELECT payload FROM events
                 WHERE run_id = ?1 AND type = 'agent.message'
                   AND COALESCE(agent_id, '') <> 'planner'
                 ORDER BY (CASE WHEN agent_id = 'main' THEN 0 ELSE 1 END), seq DESC
                 LIMIT 1",
                params![run],
                |r| r.get(0),
            )
            .optional()?;
        Ok(payload
            .as_deref()
            .and_then(|p| serde_json::from_str::<serde_json::Value>(p).ok())
            .and_then(|v| {
                v.get("payload")
                    .and_then(|x| x.get("text"))
                    .and_then(|x| x.as_str())
                    .map(str::to_string)
            })
            .map(|s| humanize_answer(&s))
            .filter(|s| !s.trim().is_empty()))
    }

    /// 每轮的用量只在事件里：`task.completed` 的 result 带 tokensIn/tokensOut。
    /// runs 表没这两列，读出一批轮次后按 run 求和补上 —— 界面才有"这轮烧了多少、
    /// 多快"，也才不会逼前端按字数瞎估。
    fn fill_run_tokens(&self, turns: &mut [TurnRow]) -> Result<(), StoreError> {
        let ids: Vec<&str> = turns.iter().map(|t| t.run_id.as_str()).collect();
        if ids.is_empty() {
            return Ok(());
        }
        // 一批查完：占位符按轮数拼，一次会话最多几十轮，够用。
        let marks = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT run_id,
                    COALESCE(SUM(json_extract(payload, '$.payload.result.tokensIn')), 0),
                    COALESCE(SUM(json_extract(payload, '$.payload.result.tokensOut')), 0)
             FROM events
             WHERE type = 'task.completed' AND run_id IN ({marks})
             GROUP BY run_id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(ids.iter().copied()))?;
        let mut map: std::collections::HashMap<String, (u64, u64)> =
            std::collections::HashMap::new();
        while let Some(r) = rows.next()? {
            let run: String = r.get(0)?;
            let tin: i64 = r.get(1)?;
            let tout: i64 = r.get(2)?;
            map.insert(run, (tin.max(0) as u64, tout.max(0) as u64));
        }
        for t in turns.iter_mut() {
            if let Some((tin, tout)) = map.get(&t.run_id) {
                t.tokens_in = *tin;
                t.tokens_out = *tout;
            }
        }
        Ok(())
    }

    /// 把这一轮真写进工作区的文件挂到轮次上。聊天气泡直接出可点开的产物卡，
    /// 不用让人在正文里自己找路径。两路来源：任务完成回执的 file artifact，
    /// 以及 `fs.write` 触发的工作区快照路径（主助理直答、没有任务回执时也兜得住）。
    fn fill_run_files(&self, turns: &mut [TurnRow]) -> Result<(), StoreError> {
        let ids: Vec<&str> = turns.iter().map(|t| t.run_id.as_str()).collect();
        if ids.is_empty() {
            return Ok(());
        }
        let marks = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT run_id, type, payload
             FROM events
             WHERE run_id IN ({marks})
               AND type IN ('task.completed', 'workspace.snapshot')"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let mut map: HashMap<String, Vec<TurnFile>> = HashMap::new();
        let mut seen: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
        let mut rows = stmt.query(rusqlite::params_from_iter(ids.iter().copied()))?;
        while let Some(r) = rows.next()? {
            let run: String = r.get(0)?;
            let kind: String = r.get(1)?;
            let payload: String = r.get(2)?;
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&payload) else {
                continue;
            };
            let list = map.entry(run.clone()).or_default();
            let seen = seen.entry(run).or_default();
            let mut add = |path: String, label: String, bytes: u64| {
                let path = path.trim().trim_matches('"').to_string();
                if path.is_empty() || !seen.insert(path.clone()) {
                    return;
                }
                list.push(TurnFile {
                    label: if label.trim().is_empty() {
                        path.rsplit('/').next().unwrap_or(&path).to_string()
                    } else {
                        label
                    },
                    path,
                    bytes,
                });
            };
            if kind == "task.completed" {
                if let Some(arts) = v.pointer("/payload/result/artifacts").and_then(|a| a.as_array()) {
                    for a in arts {
                        if a["kind"].as_str() != Some("file") {
                            continue;
                        }
                        let Some(path) = a["value"].as_str() else { continue };
                        let label = a["label"].as_str().unwrap_or(path);
                        let bytes = a["bytes"].as_u64().unwrap_or(0);
                        add(path.to_string(), label.to_string(), bytes);
                    }
                }
            } else if let Some(paths) = v.pointer("/payload/paths").and_then(|a| a.as_array()) {
                let bytes = v.pointer("/payload/bytes").and_then(|b| b.as_u64()).unwrap_or(0);
                for p in paths {
                    if let Some(path) = p.as_str() {
                        add(path.to_string(), String::new(), bytes);
                    }
                }
            }
        }
        for t in turns.iter_mut() {
            t.files = map.remove(&t.run_id).unwrap_or_default();
        }
        Ok(())
    }

    fn query_work_item(&self, id: &str) -> Result<WorkItemRow, StoreError> {
        let row = self.conn.query_row(
            "SELECT id, project, title, state, owner_agent, dept, progress, due_at, deps,
                    created_from_run, opened_by, closed_by, updated_at, description, source,
                    task_key, continuity_key, open_ask, last_report, review_note, permission_snapshot,
                    model_snapshot, accepted_at, decided_at, evidence FROM work_items WHERE id = ?1",
            params![id],
            |r| {
                Ok(WorkItemRow {
                    id: r.get(0)?,
                    project: r.get(1)?,
                    title: r.get(2)?,
                    state: r.get(3)?,
                    owner_agent: r.get(4)?,
                    dept: r.get(5)?,
                    progress: r.get(6)?,
                    due_at: r.get(7)?,
                    deps: r.get(8)?,
                    created_from_run: r.get(9)?,
                    opened_by: r.get(10)?,
                    closed_by: r.get(11)?,
                    updated_at: r.get(12)?,
                    description: r.get(13)?,
                    source: r.get(14)?,
                    task_key: r.get(15)?,
                    continuity_key: r.get(16)?,
                    open_ask: r.get(17)?,
                    last_report: r.get(18)?,
                    review_note: r.get(19)?,
                    permission_snapshot: r.get(20)?,
                    model_snapshot: r.get(21)?,
                    accepted_at: r.get(22)?,
                    decided_at: r.get(23)?,
                    evidence: parse_work_evidence(&r.get::<_, String>(24)?),
                })
            },
        )?;
        Ok(row)
    }
}
fn parse_work_evidence(raw: &str) -> Vec<WorkEvidence> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    serde_json::from_str(trimmed).unwrap_or_default()
}

impl Store for SqliteStore {
    fn upsert_entity(
        &mut self,
        entity: &EntityRow,
        event: &EntityEventRow,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO entities(id, kind, name, attrs, status, dept, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               kind = excluded.kind,
               name = excluded.name,
               attrs = excluded.attrs,
               status = excluded.status,
               dept = excluded.dept,
               updated_at = excluded.updated_at",
            params![
                entity.id,
                entity.kind,
                entity.name,
                entity.attrs,
                entity.status,
                entity.dept,
                entity.created_at,
                entity.updated_at
            ],
        )?;
        tx.execute(
            "INSERT INTO entity_events(id, entity_id, kind, body, payload, source, actor, run_id, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                event.id,
                event.entity_id,
                event.kind,
                event.body,
                event.payload,
                event.source,
                event.actor,
                event.run_id,
                event.at
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn entities(
        &self,
        kind: Option<&str>,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<EntityRow>, StoreError> {
        let lim = limit.clamp(1, 200) as i64;
        let q = query.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, name, attrs, status, dept, created_at, updated_at
             FROM entities
             WHERE (?1 IS NULL OR kind = ?1)
               AND (?2 IS NULL OR name LIKE '%' || ?2 || '%' OR id LIKE '%' || ?2 || '%')
             ORDER BY updated_at DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![kind, q, lim], |r| {
            Ok(EntityRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                name: r.get(2)?,
                attrs: r.get(3)?,
                status: r.get(4)?,
                dept: r.get(5)?,
                created_at: r.get(6)?,
                updated_at: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn entity_events(&self, entity_id: &str, limit: usize) -> Result<Vec<EntityEventRow>, StoreError> {
        let lim = limit.clamp(1, 200) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT id, entity_id, kind, body, payload, source, actor, run_id, at
             FROM entity_events
             WHERE entity_id = ?1
             ORDER BY at DESC, id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![entity_id, lim], |r| {
            Ok(EntityEventRow {
                id: r.get(0)?,
                entity_id: r.get(1)?,
                kind: r.get(2)?,
                body: r.get(3)?,
                payload: r.get(4)?,
                source: r.get(5)?,
                actor: r.get(6)?,
                run_id: r.get(7)?,
                at: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn add_candidate(&mut self, row: &FactCandidateRow) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO fact_candidates(id, kind, name, body, attrs, confidence, source, run_id, status, created_at, decided_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                row.id,
                row.kind,
                row.name,
                row.body,
                row.attrs,
                row.confidence,
                row.source,
                row.run_id,
                row.status,
                row.created_at,
                row.decided_at
            ],
        )?;
        Ok(())
    }

    fn fact_candidates(
        &self,
        status: Option<&str>,
        limit: usize,
    ) -> Result<Vec<FactCandidateRow>, StoreError> {
        let lim = limit.clamp(1, 200) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, name, body, attrs, confidence, source, run_id, status, created_at, decided_at
             FROM fact_candidates
             WHERE (?1 IS NULL OR status = ?1)
             ORDER BY created_at DESC, id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![status, lim], |r| {
            Ok(FactCandidateRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                name: r.get(2)?,
                body: r.get(3)?,
                attrs: r.get(4)?,
                confidence: r.get(5)?,
                source: r.get(6)?,
                run_id: r.get(7)?,
                status: r.get(8)?,
                created_at: r.get(9)?,
                decided_at: r.get(10)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn decide_candidate(
        &mut self,
        id: &str,
        status: &str,
        at: i64,
    ) -> Result<Option<FactCandidateRow>, StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE fact_candidates SET status = ?2, decided_at = ?3
             WHERE id = ?1 AND status = 'pending'",
            params![id, status, at],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let row = tx.query_row(
            "SELECT id, kind, name, body, attrs, confidence, source, run_id, status, created_at, decided_at
             FROM fact_candidates WHERE id = ?1",
            params![id],
            |r| {
                Ok(FactCandidateRow {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    name: r.get(2)?,
                    body: r.get(3)?,
                    attrs: r.get(4)?,
                    confidence: r.get(5)?,
                    source: r.get(6)?,
                    run_id: r.get(7)?,
                    status: r.get(8)?,
                    created_at: r.get(9)?,
                    decided_at: r.get(10)?,
                })
            },
        )?;
        tx.commit()?;
        Ok(Some(row))
    }

    fn entity_flow(&self, limit: usize) -> Result<Vec<(EntityRow, EntityEventRow)>, StoreError> {
        let lim = limit.clamp(1, 400) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT e.id, e.kind, e.name, e.attrs, e.status, e.created_at, e.updated_at,
                    v.id, v.entity_id, v.kind, v.body, v.payload, v.source, v.actor, v.run_id, v.at
             FROM entity_events v
             JOIN entities e ON e.id = v.entity_id
             ORDER BY v.at DESC, v.id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![lim], |r| {
            Ok((
                EntityRow {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    name: r.get(2)?,
                    attrs: r.get(3)?,
                    status: r.get(4)?,
                    dept: r.get(5)?,
                    created_at: r.get(6)?,
                    updated_at: r.get(7)?,
                },
                EntityEventRow {
                    id: r.get(7)?,
                    entity_id: r.get(8)?,
                    kind: r.get(9)?,
                    body: r.get(10)?,
                    payload: r.get(11)?,
                    source: r.get(12)?,
                    actor: r.get(13)?,
                    run_id: r.get(14)?,
                    at: r.get(15)?,
                },
            ))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn kb_put_doc(
        &mut self,
        doc: &KbDocRow,
        chunks: &[KbChunkRow],
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        // 同 id 重新入库：旧段与旧索引必须一起清掉，否则搜出来的是上一版正文。
        let olds: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM kb_chunks WHERE doc_id = ?1")?;
            let rows = stmt.query_map(params![doc.id], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for id in &olds {
            tx.execute("DELETE FROM kb_fts WHERE chunk_id = ?1", params![id])?;
        }
        tx.execute("DELETE FROM kb_chunks WHERE doc_id = ?1", params![doc.id])?;
        tx.execute(
            "INSERT INTO kb_docs(id, title, source, project, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
               title = excluded.title, source = excluded.source,
               project = excluded.project, updated_at = excluded.updated_at",
            params![
                doc.id,
                doc.title,
                doc.source,
                doc.project,
                doc.created_at,
                doc.updated_at
            ],
        )?;
        for c in chunks {
            tx.execute(
                "INSERT INTO kb_chunks(id, doc_id, ord, heading, text)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![c.id, c.doc_id, c.ord, c.heading, c.text],
            )?;
            let idx = bigram_index(&format!("{} {}", c.heading, c.text));
            tx.execute(
                "INSERT INTO kb_fts(chunk_id, search_text) VALUES (?1, ?2)",
                params![c.id, idx],
            )?;
        }
        tx.commit()?;
        Ok(chunks.len())
    }

    fn kb_docs(&self, limit: usize) -> Result<Vec<KbDocRow>, StoreError> {
        let lim = limit.clamp(1, 200) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT id, title, source, project, created_at, updated_at
             FROM kb_docs ORDER BY updated_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![lim], |r| {
            Ok(KbDocRow {
                id: r.get(0)?,
                title: r.get(1)?,
                source: r.get(2)?,
                project: r.get(3)?,
                created_at: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn kb_delete(&mut self, id: &str) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let olds: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id FROM kb_chunks WHERE doc_id = ?1")?;
            let rows = stmt.query_map(params![id], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        for cid in &olds {
            tx.execute("DELETE FROM kb_fts WHERE chunk_id = ?1", params![cid])?;
        }
        tx.execute("DELETE FROM kb_chunks WHERE doc_id = ?1", params![id])?;
        let gone = tx.execute("DELETE FROM kb_docs WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(gone > 0)
    }

    fn kb_search(&self, query: &str, limit: usize) -> Result<Vec<KbHit>, StoreError> {
        let limit = limit.clamp(1, 20) as i64;
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let sql = "SELECT c.doc_id, d.title, d.source, c.heading, c.text, f.rank
                   FROM (SELECT chunk_id, rank FROM kb_fts
                         WHERE kb_fts MATCH ?1 ORDER BY rank) f
                   JOIN kb_chunks c ON c.id = f.chunk_id
                   JOIN kb_docs d ON d.id = c.doc_id
                   ORDER BY f.rank LIMIT ?2";
        let run = |fts: String| -> Result<Vec<KbHit>, StoreError> {
            let mut stmt = self.conn.prepare(sql)?;
            let rows = stmt.query_map(params![fts, limit], |r| {
                Ok(KbHit {
                    doc_id: r.get(0)?,
                    title: r.get(1)?,
                    source: r.get(2)?,
                    heading: r.get(3)?,
                    text: r.get(4)?,
                    rank: r.get(5)?,
                })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        };
        if let Some(fts) = fts_query(q) {
            let got = run(fts)?;
            if !got.is_empty() {
                return Ok(got);
            }
        }
        // 知识库不做"任一 bigram 命中"的放宽：这样查「harness.db」会因为
        // "ar" 这种边角 bigram 命中一堆无关段落。检索要么按整词命中，
        // 要么走下面的原文包含 —— 回空比回一堆噪声诚实。
        let mut stmt = self.conn.prepare(
            "SELECT c.doc_id, d.title, d.source, c.heading, c.text, 0.0
             FROM kb_chunks c JOIN kb_docs d ON d.id = c.doc_id
             WHERE c.text LIKE ?1 OR d.title LIKE ?1
             ORDER BY d.updated_at DESC LIMIT ?2",
        )?;
        let pat = format!("%{q}%");
        let rows = stmt.query_map(params![pat, limit], |r| {
            Ok(KbHit {
                doc_id: r.get(0)?,
                title: r.get(1)?,
                source: r.get(2)?,
                heading: r.get(3)?,
                text: r.get(4)?,
                rank: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /* ---------- 账号（人） ---------- */

    fn accounts(&self) -> Result<Vec<AccountRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, department, agent_id, note, habits, created_at, updated_at
             FROM accounts ORDER BY updated_at DESC, name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(AccountRow {
                id: r.get(0)?,
                name: r.get(1)?,
                department: r.get(2)?,
                agent_id: r.get(3)?,
                note: r.get(4)?,
                habits: r.get(5)?,
                created_at: r.get(6)?,
                updated_at: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn upsert_account(&mut self, row: &AccountRow) -> Result<AccountRow, StoreError> {
        let name = row.name.trim();
        if name.is_empty() {
            return Err(StoreError::Codec(serde_json::Error::io(std::io::Error::new(std::io::ErrorKind::InvalidInput, "账号名不能为空"))));
        }
        let now = crate::store::now_ms();
        let id = if row.id.trim().is_empty() {
            format!("acc_{}", uuid::Uuid::now_v7().simple())
        } else {
            row.id.trim().to_string()
        };
        // 一个 Agent 只绑一个账号：换人时把旧账号的绑定解开，不然"两个人管一个岗位"
        if !row.agent_id.trim().is_empty() {
            self.conn.execute(
                "UPDATE accounts SET agent_id = '', updated_at = ?1 WHERE agent_id = ?2 AND id <> ?3",
                params![now, row.agent_id.trim(), id],
            )?;
        }
        let created = if row.created_at > 0 { row.created_at } else { now };
        self.conn.execute(
            "INSERT INTO accounts(id, name, department, agent_id, note, habits, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               department = excluded.department,
               agent_id = excluded.agent_id,
               note = excluded.note,
               habits = excluded.habits,
               updated_at = excluded.updated_at",
            params![
                id,
                name,
                row.department.trim(),
                row.agent_id.trim(),
                row.note.trim(),
                row.habits.trim(),
                created,
                now
            ],
        )?;
        Ok(AccountRow {
            id,
            name: name.to_string(),
            department: row.department.trim().to_string(),
            agent_id: row.agent_id.trim().to_string(),
            note: row.note.trim().to_string(),
            habits: row.habits.trim().to_string(),
            created_at: created,
            updated_at: now,
        })
    }

    fn delete_account(&mut self, id: &str) -> Result<bool, StoreError> {
        let n = self
            .conn
            .execute("DELETE FROM accounts WHERE id = ?1", params![id.trim()])?;
        Ok(n > 0)
    }

    /* ---------- 用量 ---------- */

    /// 按天 + 按项目聚合。token 只认 task.completed / task.denied 的 result，
    /// 与工作台的口径一致；成本取 runs.cost_usd（一轮一笔，不会重复计数）。
    fn usage_summary(&self, days: usize) -> Result<UsageSummary, StoreError> {
        let days = days.clamp(1, 365) as i64;
        let since = crate::store::now_ms() - days * 24 * 3600 * 1000;

        let mut day_tasks: std::collections::BTreeMap<String, (u32, i64, i64)> =
            std::collections::BTreeMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT date(e.ts / 1000, 'unixepoch', 'localtime') AS d,
                        COALESCE(SUM(CASE WHEN e.type = 'task.completed'
                                          AND NOT COALESCE(json_extract(e.payload, '$.payload.result.denied'), 0)
                                          THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                          THEN COALESCE(json_extract(e.payload, '$.payload.result.tokensIn'), 0)
                                          ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                          THEN COALESCE(json_extract(e.payload, '$.payload.result.tokensOut'), 0)
                                          ELSE 0 END), 0)
                 FROM events e WHERE e.ts >= ?1 GROUP BY d",
            )?;
            let rows = stmt.query_map(params![since], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (d, tasks, tin, tout) = row?;
                day_tasks.insert(d, (tasks as u32, tin, tout));
            }
        }

        let mut day_runs: std::collections::BTreeMap<String, (u32, f64)> =
            std::collections::BTreeMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT date(started_at / 1000, 'unixepoch', 'localtime') AS d,
                        COUNT(*), COALESCE(SUM(cost_usd), 0)
                 FROM runs WHERE started_at >= ?1 GROUP BY d",
            )?;
            let rows = stmt.query_map(params![since], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            })?;
            for row in rows {
                let (d, runs, cost) = row?;
                day_runs.insert(d, (runs as u32, cost));
            }
        }

        let mut day_list: Vec<UsageDay> = Vec::new();
        for (d, (tasks, tin, tout)) in day_tasks.iter() {
            let (runs, cost) = day_runs.get(d).copied().unwrap_or((0, 0.0));
            day_list.push(UsageDay {
                day: d.clone(),
                runs,
                tasks: *tasks,
                tokens_in: *tin,
                tokens_out: *tout,
                cost_usd: cost,
            });
        }
        for (d, (runs, cost)) in day_runs.iter() {
            if !day_tasks.contains_key(d) {
                day_list.push(UsageDay {
                    day: d.clone(),
                    runs: *runs,
                    tasks: 0,
                    tokens_in: 0,
                    tokens_out: 0,
                    cost_usd: *cost,
                });
            }
        }
        // 近的在前
        day_list.sort_by(|a, b| b.day.cmp(&a.day));

        // 按项目：成本单独取一次（LEFT JOIN 会把一个 run 的成本按事件行放大）
        let mut costs: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
        {
            let mut cs = self.conn.prepare(
                "SELECT CASE WHEN s.project = '' THEN 'main' ELSE s.project END AS p,
                        COALESCE(SUM(r.cost_usd), 0)
                 FROM runs r JOIN sessions s ON s.id = r.session_id
                 WHERE r.started_at >= ?1 GROUP BY p",
            )?;
            let rows = cs.query_map(params![since], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
            })?;
            for row in rows {
                let (p, c) = row?;
                costs.insert(p, c);
            }
        }
        let mut projects: Vec<UsageProject> = Vec::new();
        {
            let mut ps = self.conn.prepare(
                "SELECT CASE WHEN s.project = '' THEN 'main' ELSE s.project END AS p,
                        COUNT(DISTINCT r.id),
                        COALESCE(SUM(CASE WHEN e.type = 'task.completed'
                                          AND NOT COALESCE(json_extract(e.payload, '$.payload.result.denied'), 0)
                                          THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                          THEN COALESCE(json_extract(e.payload, '$.payload.result.tokensIn'), 0)
                                          ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                          THEN COALESCE(json_extract(e.payload, '$.payload.result.tokensOut'), 0)
                                          ELSE 0 END), 0)
                 FROM runs r
                 JOIN sessions s ON s.id = r.session_id
                 LEFT JOIN events e ON e.run_id = r.id
                 WHERE r.started_at >= ?1 GROUP BY p",
            )?;
            let rows = ps.query_map(params![since], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?;
            let mut by_project: std::collections::HashMap<String, UsageProject> =
                std::collections::HashMap::new();
            for row in rows {
                let (p, runs, tasks, tin, tout) = row?;
                let cost = costs.get(&p).copied().unwrap_or(0.0);
                by_project.insert(
                    p.clone(),
                    UsageProject {
                        project: p,
                        runs: runs as u32,
                        tasks: tasks as u32,
                        tokens_in: tin,
                        tokens_out: tout,
                        cost_usd: cost,
                    },
                );
            }
            projects = by_project.into_values().collect();
        }
        projects.sort_by(|a, b| b.tokens_out.cmp(&a.tokens_out));
        // 按执行者：账号表能把这个 agent id 翻成人名，用量才落得到人头上。
        let mut by_agent: Vec<UsageAgent> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT COALESCE(NULLIF(e.agent_id, ''), 'main') AS a,
                        COALESCE(SUM(CASE WHEN e.type = 'task.completed'
                                          AND NOT COALESCE(json_extract(e.payload, '$.payload.result.denied'), 0)
                                          THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                          THEN COALESCE(json_extract(e.payload, '$.payload.result.tokensIn'), 0)
                                          ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                          THEN COALESCE(json_extract(e.payload, '$.payload.result.tokensOut'), 0)
                                          ELSE 0 END), 0)
                 FROM events e
                 WHERE e.ts >= ?1 AND e.type IN ('task.completed', 'task.denied')
                 GROUP BY a ORDER BY 2 DESC, 3 DESC LIMIT 30",
            )?;
            let rows = stmt.query_map(params![since], |r| {
                Ok(UsageAgent {
                    agent: r.get(0)?,
                    tasks: r.get::<_, i64>(1)? as u32,
                    tokens_in: r.get(2)?,
                    tokens_out: r.get(3)?,
                })
            })?;
            for row in rows {
                by_agent.push(row?);
            }
        }

        // 按工单归因：工单通过 created_from_run（登记它的那一轮）或 Agent 决策的
        // run_id（比如 work.done 提交验收的那一轮）关联到具体运行。
        let mut work_meta: std::collections::HashMap<String, (String, String, String, String)> =
            std::collections::HashMap::new();
        let mut links: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, title, state, project, owner_agent, COALESCE(created_from_run, '')
                 FROM work_items",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?;
            for row in rows {
                let (id, title, state, project, owner, from_run) = row?;
                work_meta.insert(id.clone(), (title, state, project, owner));
                let run_id = from_run.trim();
                if !run_id.is_empty() {
                    links.entry(run_id.to_string()).or_default().push(id);
                }
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare("SELECT work_id, run_id FROM work_decisions WHERE run_id <> ''")?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (work_id, run_id) = row?;
                if work_meta.contains_key(&work_id) {
                    links.entry(run_id).or_default().push(work_id);
                }
            }
        }
        for ids in links.values_mut() {
            ids.sort();
            ids.dedup();
        }

        // 窗口内每一轮的消耗：成本取 runs.cost_usd，任务/token 取事件里的结果。
        let mut run_cost: std::collections::HashMap<String, f64> =
            std::collections::HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id, COALESCE(cost_usd, 0) FROM runs WHERE started_at >= ?1")?;
            let rows = stmt.query_map(params![since], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
            })?;
            for row in rows {
                let (id, cost) = row?;
                run_cost.insert(id, cost);
            }
        }
        let mut run_ev: std::collections::HashMap<String, (i64, i64, i64)> =
            std::collections::HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT e.run_id,
                        COALESCE(SUM(CASE WHEN e.type = 'task.completed'
                                          AND NOT COALESCE(json_extract(e.payload, '$.payload.result.denied'), 0)
                                          THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(COALESCE(json_extract(e.payload, '$.payload.result.tokensIn'), 0)), 0),
                        COALESCE(SUM(COALESCE(json_extract(e.payload, '$.payload.result.tokensOut'), 0)), 0)
                 FROM events e JOIN runs r ON r.id = e.run_id
                 WHERE r.started_at >= ?1 AND e.type IN ('task.completed', 'task.denied')
                 GROUP BY e.run_id",
            )?;
            let rows = stmt.query_map(params![since], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (rid, tasks, tin, tout) = row?;
                run_ev.insert(rid, (tasks, tin, tout));
            }
        }

        // (runs, tasks, tokens_in, tokens_out, cost)，共享轮次按件均摊。
        let mut work_acc: std::collections::HashMap<String, (u32, f64, f64, f64, f64)> =
            std::collections::HashMap::new();
        let mut unattr_runs = 0u32;
        let mut unattr_tasks = 0i64;
        let mut unattr_tin = 0i64;
        let mut unattr_tout = 0i64;
        let mut unattr_cost = 0.0f64;
        for (rid, cost) in run_cost.iter() {
            let (tasks, tin, tout) = run_ev.get(rid).copied().unwrap_or((0, 0, 0));
            let linked = links
                .get(rid)
                .map(|ids| {
                    ids.iter()
                        .filter(|id| work_meta.contains_key(*id))
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if linked.is_empty() {
                unattr_runs += 1;
                unattr_tasks += tasks;
                unattr_tin += tin;
                unattr_tout += tout;
                unattr_cost += *cost;
                continue;
            }
            let share = 1.0 / linked.len() as f64;
            for wid in linked {
                let e = work_acc.entry(wid).or_insert((0, 0.0, 0.0, 0.0, 0.0));
                e.0 += 1;
                e.1 += tasks as f64 * share;
                e.2 += tin as f64 * share;
                e.3 += tout as f64 * share;
                e.4 += *cost * share;
            }
        }
        let mut by_work: Vec<UsageWork> = work_acc
            .into_iter()
            .filter_map(|(id, (runs, tasks, tin, tout, cost))| {
                let (title, state, project, owner) = work_meta.get(&id)?.clone();
                Some(UsageWork {
                    id,
                    title,
                    state,
                    project: if project.is_empty() {
                        "main".to_string()
                    } else {
                        project
                    },
                    owner_agent: owner,
                    runs,
                    tasks: tasks.round() as u32,
                    tokens_in: tin.round() as i64,
                    tokens_out: tout.round() as i64,
                    cost_usd: cost,
                })
            })
            .collect();
        by_work.sort_by(|a, b| {
            b.cost_usd
                .partial_cmp(&a.cost_usd)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.tokens_out.cmp(&a.tokens_out))
                .then_with(|| a.id.cmp(&b.id))
        });
        by_work.truncate(100);

        Ok(UsageSummary {
            days: day_list,
            projects,
            by_agent,
            by_work,
            unattributed: UsageUnattributed {
                runs: unattr_runs,
                tasks: unattr_tasks.max(0) as u32,
                tokens_in: unattr_tin,
                tokens_out: unattr_tout,
                cost_usd: unattr_cost,
            },
        })
    }
    /* ---------- 工作项（工单） ---------- */

    fn work_items(
        &self,
        project: Option<&str>,
        state: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkItemRow>, StoreError> {
        let lim = limit.clamp(1, 200) as i64;
        let p = project.map(str::trim).filter(|s| !s.is_empty());
        let st = state.map(str::trim).filter(|s| !s.is_empty());
        let mut stmt = self.conn.prepare(
            "SELECT id, project, title, state, owner_agent, dept, progress, due_at, deps,
                    created_from_run, opened_by, closed_by, updated_at, description, source,
                    task_key, continuity_key, open_ask, last_report, review_note, permission_snapshot,
                    model_snapshot, accepted_at, decided_at, evidence
             FROM work_items
             WHERE (?1 IS NULL OR project = ?1)
               AND (?2 IS NULL OR state = ?2)
             ORDER BY CASE state WHEN 'review' THEN 0 WHEN 'doing' THEN 1 WHEN 'todo' THEN 2 WHEN 'suggested' THEN 3 ELSE 4 END,
                      updated_at DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![p, st, lim], |r| {
            Ok(WorkItemRow {
                id: r.get(0)?,
                project: r.get(1)?,
                title: r.get(2)?,
                state: r.get(3)?,
                owner_agent: r.get(4)?,
                dept: r.get(5)?,
                progress: r.get(6)?,
                due_at: r.get(7)?,
                deps: r.get(8)?,
                created_from_run: r.get(9)?,
                opened_by: r.get(10)?,
                closed_by: r.get(11)?,
                updated_at: r.get(12)?,
                description: r.get(13)?,
                source: r.get(14)?,
                task_key: r.get(15)?,
                continuity_key: r.get(16)?,
                open_ask: r.get(17)?,
                last_report: r.get(18)?,
                review_note: r.get(19)?,
                permission_snapshot: r.get(20)?,
                model_snapshot: r.get(21)?,
                accepted_at: r.get(22)?,
                decided_at: r.get(23)?,
                evidence: parse_work_evidence(&r.get::<_, String>(24)?),
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn upsert_work_item(&mut self, row: &WorkItemRow) -> Result<WorkItemRow, StoreError> {
        let title = row.title.trim();
        if title.is_empty() {
            return Err(StoreError::Codec(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "工作项要有标题",
            ))));
        }
        let state = if row.state.trim().is_empty() {
            "todo".to_string()
        } else {
            row.state.trim().to_string()
        };
        if !WorkItemRow::is_state(&state) {
            return Err(StoreError::Codec(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "状态只能是 todo/doing/review/done/dropped/suggested/blocked/waiting_human/archived，收到 {state}"
                ),
            ))));
        }
        let source = match row.source.trim() {
            "" => "human".to_string(),
            other => other.trim().to_string(),
        };
        let now = crate::store::now_ms();
        let id = if row.id.trim().is_empty() {
            format!("wi_{}", uuid::Uuid::now_v7().simple())
        } else {
            row.id.trim().to_string()
        };
        let progress = row.progress.clamp(0, 100);
        let created = if row.project.trim().is_empty() { "" } else { row.project.trim() };
        let permission_snapshot = if row.permission_snapshot.trim().is_empty() {
            "{}".to_string()
        } else {
            row.permission_snapshot.trim().to_string()
        };
        let model_snapshot = if row.model_snapshot.trim().is_empty() {
            "{}".to_string()
        } else {
            row.model_snapshot.trim().to_string()
        };
        let evidence_json = if row.evidence.is_empty() {
            "[]".to_string()
        } else {
            serde_json::to_string(&row.evidence)?
        };
        self.conn.execute(
            "INSERT INTO work_items(id, project, title, state, owner_agent, dept, progress, due_at, deps,
                                    created_from_run, opened_by, closed_by, updated_at, description,
                                    source, task_key, continuity_key, open_ask, last_report, review_note,
                                    permission_snapshot, model_snapshot, accepted_at, decided_at, evidence)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                     ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25)
             ON CONFLICT(id) DO UPDATE SET
               project = excluded.project,
               title = excluded.title,
               state = excluded.state,
               owner_agent = excluded.owner_agent,
               dept = excluded.dept,
               progress = excluded.progress,
               due_at = excluded.due_at,
               deps = excluded.deps,
               opened_by = CASE WHEN excluded.opened_by = '' THEN work_items.opened_by ELSE excluded.opened_by END,
               closed_by = CASE WHEN excluded.closed_by = '' THEN work_items.closed_by ELSE excluded.closed_by END,
               description = excluded.description,
               source = excluded.source,
               task_key = excluded.task_key,
               continuity_key = excluded.continuity_key,
               open_ask = excluded.open_ask,
               last_report = excluded.last_report,
               review_note = excluded.review_note,
               permission_snapshot = excluded.permission_snapshot,
               model_snapshot = excluded.model_snapshot,
               accepted_at = COALESCE(excluded.accepted_at, work_items.accepted_at),
               decided_at = COALESCE(excluded.decided_at, work_items.decided_at),
               evidence = CASE WHEN excluded.evidence = '[]' THEN work_items.evidence ELSE excluded.evidence END,
               updated_at = excluded.updated_at",
            params![
                id,
                created,
                title,
                state,
                row.owner_agent.trim(),
                row.dept.trim(),
                progress,
                row.due_at,
                if row.deps.trim().is_empty() { "[]" } else { row.deps.trim() },
                row.created_from_run,
                row.opened_by.trim(),
                row.closed_by.trim(),
                now,
                row.description.trim(),
                source,
                row.task_key.trim(),
                row.continuity_key.trim(),
                row.open_ask.trim(),
                row.last_report.trim(),
                row.review_note.trim(),
                permission_snapshot,
                model_snapshot,
                row.accepted_at,
                row.decided_at,
                evidence_json,
            ],
        )?;
        let saved = self.query_work_item(&id)?;
        Ok(saved)
    }

    fn append_work_evidence(
        &mut self,
        id: &str,
        evidence: &WorkEvidence,
    ) -> Result<Option<WorkItemRow>, StoreError> {
        let id = id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let mut row = match self.query_work_item(id) {
            Ok(r) => r,
            Err(_) => return Ok(None),
        };
        row.evidence.push(evidence.clone());
        if row.evidence.len() > 20 {
            let drop = row.evidence.len() - 20;
            row.evidence.drain(0..drop);
        }
        let json = serde_json::to_string(&row.evidence)?;
        self.conn.execute(
            "UPDATE work_items SET evidence = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, json, crate::store::now_ms()],
        )?;
        Ok(Some(self.query_work_item(id)?))
    }

    fn finish_work_item(&mut self, id: &str, at: i64, by: &str) -> Result<Option<WorkItemRow>, StoreError> {
        let before = self.query_work_item(id.trim()).ok();
        let changed = self.conn.execute(
            "UPDATE work_items SET state = 'done', progress = 100, updated_at = ?2,
                closed_by = CASE WHEN ?3 = '' THEN closed_by ELSE ?3 END
             WHERE id = ?1 AND state != 'done'",
            params![id.trim(), at, by.trim()],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.insert_work_decision(
            id.trim(),
            before.as_ref().map(|r| r.state.as_str()).unwrap_or_default(),
            "done",
            by.trim(),
            "",
            at,
            "",
        )?;
        let row = self.query_work_item(id.trim())?;
        Ok(Some(row))
    }

    fn decide_work_item(
        &mut self,
        id: &str,
        state: &str,
        by: &str,
        open_ask: &str,
    ) -> Result<Option<WorkItemRow>, StoreError> {
        self.decide_work_item_from(id, state, by, open_ask, "")
    }

    fn decide_work_item_from(
        &mut self,
        id: &str,
        state: &str,
        by: &str,
        open_ask: &str,
        run_id: &str,
    ) -> Result<Option<WorkItemRow>, StoreError> {
        let state = state.trim();
        if !WorkItemRow::is_state(state) {
            return Err(StoreError::Codec(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("非法工单决策状态：{state}"),
            ))));
        }
        let now = crate::store::now_ms();
        let before = self.query_work_item(id.trim()).ok();
        let changed = self.conn.execute(
            "UPDATE work_items SET
                state = ?2,
                updated_at = ?3,
                decided_at = ?3,
                accepted_at = CASE WHEN ?2 IN ('todo', 'doing') THEN COALESCE(accepted_at, ?3) ELSE accepted_at END,
                owner_agent = CASE WHEN ?2 IN ('todo', 'doing') AND ?4 <> '' THEN ?4 ELSE owner_agent END,
                closed_by = CASE WHEN ?2 IN ('dropped', 'done', 'archived') AND ?4 <> '' THEN ?4 ELSE closed_by END,
                open_ask = CASE WHEN ?2 = 'waiting_human' THEN ?5 ELSE open_ask END,
                review_note = CASE
                    WHEN ?2 = 'review' THEN ''
                    WHEN ?2 IN ('todo', 'doing') AND ?5 <> '' THEN ?5
                    ELSE review_note END
             WHERE id = ?1 AND state != 'done'",
            params![id.trim(), state, now, by.trim(), open_ask.trim()],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.insert_work_decision(
            id.trim(),
            before.as_ref().map(|r| r.state.as_str()).unwrap_or_default(),
            state,
            by.trim(),
            open_ask.trim(),
            now,
            run_id,
        )?;
        let row = self.query_work_item(id.trim())?;
        Ok(Some(row))
    }

    fn work_decisions(
        &self,
        work_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkDecisionRow>, StoreError> {
        let wid = work_id.map(str::trim).filter(|s| !s.is_empty());
        let lim = limit.clamp(1, 200) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT id, work_id, from_state, to_state, actor, open_ask, decided_at, run_id
             FROM work_decisions
             WHERE (?1 IS NULL OR work_id = ?1)
             ORDER BY decided_at DESC, id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![wid, lim], |r| {
            Ok(WorkDecisionRow {
                id: r.get(0)?,
                work_id: r.get(1)?,
                from_state: r.get(2)?,
                to_state: r.get(3)?,
                actor: r.get(4)?,
                open_ask: r.get(5)?,
                decided_at: r.get(6)?,
                run_id: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn append(&mut self, e: &Event) -> Result<(), StoreError> {
        let payload = serde_json::to_string(&e.body)?;
        let task_id = e.body.task_ref().map(|t| t.as_str().to_string());
        let agent_id = e.body.agent_ref().map(|a| a.as_str().to_string());

        let tx = self.conn.transaction()?;
        // run 不存在就补一条最小记录，避免外键把第一条事件拦在门外
        tx.execute(
            "INSERT OR IGNORE INTO runs(id, user_input, started_at) VALUES (?1, '', ?2)",
            params![e.correlation.as_str(), e.ts],
        )?;
        tx.execute(
            "INSERT INTO events(id, run_id, seq, type, ts, origin, target, task_id, agent_id, causation, payload)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                e.id.as_str(),
                e.correlation.as_str(),
                e.seq as i64,
                e.kind(),
                e.ts,
                e.origin,
                e.target,
                task_id,
                agent_id,
                e.causation.as_ref().map(|c| c.as_str().to_string()),
                payload,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn events_of(&self, run: &RunId) -> Result<Vec<Event>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, seq, ts, origin, target, causation, payload
             FROM events WHERE run_id = ?1 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![run.as_str()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, String>(6)?,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (id, seq, ts, origin, target, causation, payload) = row?;
            let body: EventBody = serde_json::from_str(&payload)?;
            out.push(Event {
                id: EventId::from_raw(id),
                seq: seq as u64,
                ts,
                origin,
                target,
                correlation: run.clone(),
                causation: causation.map(EventId::from_raw),
                v: PROTOCOL_VERSION,
                body,
            });
        }
        Ok(out)
    }

    fn max_seq(&self, run: &RunId) -> Result<u64, StoreError> {
        let n: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events WHERE run_id = ?1",
            params![run.as_str()],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    fn recover_orphan_runs(&mut self, now: i64) -> Result<(), StoreError> {
        // 上一进程的 run 已经没有被任何线程推进，重启后先给它一个明确终态。
        // 不这么做，UI 会永远显示「正在跑」，用户既不能发新任务也看不到怎么结束。
        self.conn.execute(
            "UPDATE runs SET
               status = 'interrupted',
               ended_at = ?1,
               summary = '服务重启，这一轮没有跑完：进程在任务中途退出。已经写下的文件不会自动撤销。'
             WHERE status = 'running'",
            params![now],
        )?;
        self.conn.execute(
            "UPDATE tasks SET state = 'failed', updated_at = ?1
             WHERE state NOT IN ('done', 'failed', 'denied', 'blocked')",
            params![now],
        )?;
        self.clear_cron_locks()?;
        Ok(())
    }

    fn begin_run(
        &mut self,
        run: &RunId,
        user_input: &str,
        started_at: i64,
        session_id: Option<&str>,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO runs(id, session_id, user_input, started_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET user_input = excluded.user_input",
            params![run.as_str(), session_id, user_input, started_at],
        )?;
        if let Some(s) = session_id {
            // 会话的活跃时间跟着轮次走：列表按它倒序才有意义
            self.conn.execute(
                "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
                params![s, started_at],
            )?;
        }
        Ok(())
    }

    fn ensure_session(&mut self, id: &str, title: &str, at: i64) -> Result<(), StoreError> {
        self.ensure_session_in(id, title, "", at)
    }

    fn ensure_session_in(
        &mut self,
        id: &str,
        title: &str,
        project: &str,
        at: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO sessions(id, title, project, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4)
             ON CONFLICT(id) DO UPDATE SET
               updated_at = excluded.updated_at,
               -- 先建的空会话，等第一句话到了再补标题；已有标题不被覆盖
               title = CASE
                 WHEN sessions.title = '' AND excluded.title != '' THEN excluded.title
                 ELSE sessions.title
               END,
               project = CASE
                 WHEN excluded.project != '' THEN excluded.project
                 ELSE sessions.project
               END",
            params![id, title, project, at],
        )?;
        Ok(())
    }

    fn ensure_session_branch(
        &mut self,
        id: &str,
        title: &str,
        project: &str,
        at: i64,
        parent_session_id: &str,
        branch_from_run_id: &str,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO sessions(
                id, title, project, created_at, updated_at, parent_session_id, branch_from_run_id
             ) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6)
             ON CONFLICT(id) DO NOTHING",
            params![
                id,
                title,
                project,
                at,
                parent_session_id,
                branch_from_run_id
            ],
        )?;
        Ok(())
    }

    fn session_origin(&self, id: &str) -> Result<Option<SessionOrigin>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT parent_session_id, branch_from_run_id FROM sessions WHERE id = ?1")?;
        let mut rows = stmt.query(params![id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(SessionOrigin {
            parent_session_id: row.get(0)?,
            branch_from_run_id: row.get(1)?,
        }))
    }

    fn session_of_run(&self, run_id: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT session_id FROM runs WHERE id = ?1",
                params![run_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    fn turns_until(
        &self,
        session: &str,
        run_id: &str,
        limit: usize,
    ) -> Result<Vec<TurnRow>, StoreError> {
        // 先定位分叉点的时间，再取该时间之前的轮次（含分叉点本身）。
        // 用 id 兜底：同一毫秒内启动的两轮也不会跨过分叉点。
        let mut stmt = self.conn.prepare(
            "SELECT id, user_input, COALESCE(summary, ''), COALESCE(answer, ''), started_at,
                    COALESCE(ended_at, 0)
             FROM runs
             WHERE session_id = ?1
               AND hidden_at IS NULL
               AND (started_at, id) <= (
                 SELECT started_at, id FROM runs WHERE id = ?2 AND session_id = ?1
               )
             ORDER BY started_at ASC, id ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![session, run_id, limit as i64], |r| {
            Ok(TurnRow {
                run_id: r.get(0)?,
                input: r.get(1)?,
                summary: r.get(2)?,
                answer: r.get(3)?,
                started_at: r.get(4)?,
                ended_at: r.get(5)?,
                tokens_in: 0,
                tokens_out: 0,
                files: Vec::new(),
            })
        })?;
        let mut out = rows.collect::<Result<Vec<_>, _>>()?;
        for t in out.iter_mut() {
            if t.answer.trim().is_empty() {
                if let Some(a) = self.final_answer(&t.run_id)? {
                    t.answer = a;
                }
            } else {
                t.answer = humanize_answer(&t.answer);
            }
        }
        self.fill_run_tokens(&mut out)?;
        self.fill_run_files(&mut out)?;
        Ok(out)
    }

    fn cron_tasks(&self) -> Result<Vec<CronRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, prompt, project, cron, enabled, created_at, last_run_at,
                    timezone, locked, creator, source_event_id
             FROM cron_tasks ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(CronRow {
                id: r.get(0)?,
                title: r.get(1)?,
                prompt: r.get(2)?,
                project: r.get(3)?,
                cron: r.get(4)?,
                enabled: r.get::<_, i64>(5)? != 0,
                created_at: r.get(6)?,
                last_run_at: r.get(7)?,
                timezone: r.get(8)?,
                locked: r.get::<_, i64>(9)? != 0,
                creator: r.get(10)?,
                source_event_id: r.get(11)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn put_cron(&mut self, row: &CronRow) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO cron_tasks(id,title,prompt,project,cron,enabled,created_at,last_run_at,
                                    timezone,locked,creator,source_event_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
             ON CONFLICT(id) DO UPDATE SET
               title=excluded.title, prompt=excluded.prompt, project=excluded.project,
               cron=excluded.cron, enabled=excluded.enabled,
               timezone=excluded.timezone, locked=excluded.locked,
               creator=excluded.creator, source_event_id=excluded.source_event_id",
            params![
                row.id,
                row.title,
                row.prompt,
                row.project,
                row.cron,
                if row.enabled { 1 } else { 0 },
                row.created_at,
                row.last_run_at,
                if row.timezone.trim().is_empty() { "local" } else { row.timezone.trim() },
                if row.locked { 1 } else { 0 },
                if row.creator.trim().is_empty() { "owner" } else { row.creator.trim() },
                row.source_event_id,
            ],
        )?;
        Ok(())
    }

    fn set_cron_enabled(&mut self, id: &str, enabled: bool) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE cron_tasks SET enabled = ?2 WHERE id = ?1",
            params![id, if enabled { 1 } else { 0 }],
        )?;
        Ok(())
    }

    fn delete_cron(&mut self, id: &str) -> Result<(), StoreError> {
        self.conn
            .execute("DELETE FROM cron_tasks WHERE id = ?1", params![id])?;
        Ok(())
    }

    fn mark_cron_run(&mut self, id: &str, at: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE cron_tasks SET last_run_at = ?2 WHERE id = ?1",
            params![id, at],
        )?;
        Ok(())
    }

    fn claim_cron_lock(&mut self, id: &str) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE cron_tasks SET locked = 1 WHERE id = ?1 AND locked = 0",
            params![id],
        )?;
        Ok(changed > 0)
    }

    fn release_cron_lock(&mut self, id: &str) -> Result<(), StoreError> {
        self.conn
            .execute("UPDATE cron_tasks SET locked = 0 WHERE id = ?1", params![id])?;
        Ok(())
    }

    fn clear_cron_locks(&mut self) -> Result<(), StoreError> {
        self.conn.execute("UPDATE cron_tasks SET locked = 0", [])?;
        Ok(())
    }

    fn cron_firings(
        &self,
        cron_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<CronFiringRow>, StoreError> {
        let lim = limit.clamp(1, 200) as i64;
        let cid = cron_id.map(str::trim).filter(|s| !s.is_empty());
        let mut stmt = self.conn.prepare(
            "SELECT id, cron_id, trigger, planned_at, fired_at, state, session_id, run_id, note
             FROM cron_firings
             WHERE (?1 IS NULL OR cron_id = ?1)
             ORDER BY planned_at DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![cid, lim], |r| {
            Ok(CronFiringRow {
                id: r.get(0)?,
                cron_id: r.get(1)?,
                trigger: r.get(2)?,
                planned_at: r.get(3)?,
                fired_at: r.get(4)?,
                state: r.get(5)?,
                session_id: r.get(6)?,
                run_id: r.get(7)?,
                note: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn record_cron_firing(&mut self, row: &CronFiringRow) -> Result<String, StoreError> {
        let id = if row.id.trim().is_empty() {
            format!("cf_{}", uuid::Uuid::now_v7().simple())
        } else {
            row.id.trim().to_string()
        };
        let state = match row.state.trim() {
            "" => "pending".to_string(),
            other => other.trim().to_string(),
        };
        let trigger = match row.trigger.trim() {
            "" => "scheduled".to_string(),
            other => other.trim().to_string(),
        };
        self.conn.execute(
            "INSERT INTO cron_firings(id, cron_id, trigger, planned_at, fired_at, state,
                                      session_id, run_id, note)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                id,
                row.cron_id.trim(),
                trigger,
                row.planned_at,
                row.fired_at,
                state,
                row.session_id,
                row.run_id,
                row.note.trim(),
            ],
        )?;
        Ok(id)
    }

    fn external_read_grants(&self) -> Result<Vec<ExternalGrantRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT path, decision, created_at, updated_at
             FROM external_read_grants
             ORDER BY updated_at ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ExternalGrantRow {
                path: r.get(0)?,
                decision: r.get(1)?,
                created_at: r.get(2)?,
                updated_at: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn put_external_read_grant(&mut self, row: &ExternalGrantRow) -> Result<(), StoreError> {
        let path = row.path.trim().to_string();
        if path.is_empty() {
            return Ok(());
        }
        let decision = match row.decision.trim() {
            "allow_root" | "deny_path" => row.decision.trim().to_string(),
            _ => return Ok(()),
        };
        let now = crate::bus::now_ms();
        self.conn.execute(
            "INSERT INTO external_read_grants(path, decision, created_at, updated_at)
             VALUES (?1,?2,?3,?3)
             ON CONFLICT(path) DO UPDATE SET decision = excluded.decision, updated_at = excluded.updated_at",
            params![path, decision, now],
        )?;
        Ok(())
    }

    fn approval_rules(&self) -> Result<Vec<ApprovalRuleRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT rule_key, tool_name, identity, action, created_at, updated_at
             FROM approval_rules ORDER BY updated_at ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ApprovalRuleRow {
                rule_key: r.get(0)?,
                tool_name: r.get(1)?,
                identity: r.get(2)?,
                action: r.get(3)?,
                created_at: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn approval_rule(&self, rule_key: &str) -> Result<Option<ApprovalRuleRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT rule_key, tool_name, identity, action, created_at, updated_at
             FROM approval_rules WHERE rule_key = ?1",
        )?;
        let mut rows = stmt.query_map(params![rule_key], |r| {
            Ok(ApprovalRuleRow {
                rule_key: r.get(0)?,
                tool_name: r.get(1)?,
                identity: r.get(2)?,
                action: r.get(3)?,
                created_at: r.get(4)?,
                updated_at: r.get(5)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    fn put_approval_rule(&mut self, row: &ApprovalRuleRow) -> Result<(), StoreError> {
        let rule_key = row.rule_key.trim().to_string();
        let tool_name = row.tool_name.trim().to_string();
        let identity = row.identity.trim().to_string();
        if rule_key.is_empty() || tool_name.is_empty() || identity.is_empty() {
            return Ok(());
        }
        let action = match row.action.trim() {
            "deny" | "allow_always" => row.action.trim().to_string(),
            _ => return Ok(()),
        };
        let now = crate::bus::now_ms();
        self.conn.execute(
            "INSERT INTO approval_rules(rule_key, tool_name, identity, action, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?5)
             ON CONFLICT(rule_key) DO UPDATE SET tool_name=excluded.tool_name,
               identity=excluded.identity, action=excluded.action, updated_at=excluded.updated_at",
            params![rule_key, tool_name, identity, action, now],
        )?;
        Ok(())
    }

    fn delete_approval_rule(&mut self, rule_key: &str) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "DELETE FROM approval_rules WHERE rule_key = ?1",
            params![rule_key.trim()],
        )?;
        Ok(changed > 0)
    }

    fn rename_session_project(&mut self, from: &str, to: &str) -> Result<usize, StoreError> {
        Ok(self.conn.execute(
            "UPDATE sessions SET project = ?2 WHERE project = ?1",
            params![from, to],
        )?)
    }

    fn sessions(&self, limit: usize) -> Result<Vec<SessionRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.title, s.project, s.created_at, s.updated_at,
                    (SELECT COUNT(*) FROM runs r WHERE r.session_id = s.id) AS n,
                    s.archived_at IS NOT NULL AS a, s.parent_session_id, s.branch_from_run_id
             FROM sessions s WHERE s.deleted_at IS NULL
             ORDER BY s.updated_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(SessionRow {
                id: r.get(0)?,
                title: r.get(1)?,
                project: r.get(2)?,
                created_at: r.get(3)?,
                updated_at: r.get(4)?,
                runs: r.get::<_, i64>(5)? as u32,
                archived: r.get::<_, i64>(6)? != 0,
                parent_session_id: r.get(7)?,
                branch_from_run_id: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn inbox_runs(&self, limit: usize) -> Result<Vec<crate::store::InboxRunRow>, StoreError> {
        let lim = limit.clamp(1, 200) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT r.id, r.session_id, COALESCE(s.title,''), COALESCE(s.project,''),
                    r.status, COALESCE(r.summary,''), r.started_at, r.ended_at
             FROM runs r JOIN sessions s ON s.id = r.session_id
             WHERE s.deleted_at IS NULL AND r.hidden_at IS NULL
               AND r.status IN ('running', 'done', 'failed')
             ORDER BY COALESCE(r.ended_at, r.started_at) DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![lim], |r| {
            Ok(crate::store::InboxRunRow {
                run_id: r.get(0)?,
                session_id: r.get(1)?,
                session_title: r.get(2)?,
                project: r.get(3)?,
                status: r.get(4)?,
                summary: r.get(5)?,
                started_at: r.get(6)?,
                ended_at: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn session_row(&self, id: &str) -> Result<Option<SessionRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.title, s.project, s.created_at, s.updated_at,
                    (SELECT COUNT(*) FROM runs r WHERE r.session_id = s.id) AS n,
                    s.archived_at IS NOT NULL AS a, s.parent_session_id, s.branch_from_run_id
             FROM sessions s WHERE s.id = ?1 AND s.deleted_at IS NULL",
        )?;
        let mut rows = stmt.query_map(params![id], |r| {
            Ok(SessionRow {
                id: r.get(0)?,
                title: r.get(1)?,
                project: r.get(2)?,
                created_at: r.get(3)?,
                updated_at: r.get(4)?,
                runs: r.get::<_, i64>(5)? as u32,
                archived: r.get::<_, i64>(6)? != 0,
                parent_session_id: r.get(7)?,
                branch_from_run_id: r.get(8)?,
            })
        })?;
        Ok(rows.next().transpose()?)
    }

    fn session_model(&self, id: &str) -> Result<Option<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT model_profile FROM sessions WHERE id = ?1 AND deleted_at IS NULL",
        )?;
        let mut rows = stmt.query(params![id])?;
        let val: Option<Option<String>> = rows.next()?.map(|r| r.get(0)).transpose()?;
        Ok(val.flatten().filter(|s| !s.trim().is_empty()))
    }

    fn set_session_model(&mut self, id: &str, profile: Option<&str>) -> Result<bool, StoreError> {
        let exists: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sessions WHERE id = ?1 AND deleted_at IS NULL",
            params![id],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Ok(false);
        }
        let val = profile.map(str::trim).filter(|s| !s.is_empty());
        self.conn.execute(
            "UPDATE sessions SET model_profile = ?2 WHERE id = ?1",
            params![id, val],
        )?;
        Ok(true)
    }

    fn session_exists(&self, id: &str) -> Result<bool, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT 1 FROM sessions WHERE id = ?1 AND deleted_at IS NULL")?;
        let mut rows = stmt.query(params![id])?;
        Ok(rows.next()?.is_some())
    }

    fn workbench_projects(&self) -> Result<Vec<ProjectProgress>, StoreError> {
        // 三条查询各管一块（会话 / 轮次 / 任务与 token），在 Rust 里按项目名并起来。
        // 用一条大 SQL 也能做，但三个 LEFT JOIN 的聚合互相干扰，数字很容易在
        // 某个项目上翻倍 —— 分开算，各自 group by，合并时只是加法。
        let mut map: std::collections::BTreeMap<String, ProjectProgress> = Default::default();

        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(NULLIF(s.project, ''), 'main') AS p, COUNT(*), MAX(s.updated_at)
             FROM sessions s WHERE s.deleted_at IS NULL GROUP BY p",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u32, r.get::<_, i64>(2)?))
        })?;
        for row in rows {
            let (p, n, last) = row?;
            let e = map.entry(p.clone()).or_insert_with(|| ProjectProgress {
                project: p,
                ..Default::default()
            });
            e.sessions = n;
            e.last_activity_at = last;
        }

        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(NULLIF(s.project, ''), 'main') AS p, COUNT(*),
                    COALESCE(SUM(CASE WHEN r.status = 'done' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN r.status = 'failed' THEN 1 ELSE 0 END), 0)
             FROM runs r JOIN sessions s ON s.id = r.session_id
             WHERE s.deleted_at IS NULL GROUP BY p",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u32,
                r.get::<_, i64>(2)? as u32,
                r.get::<_, i64>(3)? as u32,
            ))
        })?;
        for row in rows {
            let (p, total, done, failed) = row?;
            let e = map.entry(p.clone()).or_insert_with(|| ProjectProgress {
                project: p,
                ..Default::default()
            });
            e.runs = total;
            e.runs_done = done;
            e.runs_failed = failed;
        }

        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(NULLIF(s.project, ''), 'main') AS p,
                    COALESCE(SUM(CASE WHEN e.type = 'task.completed'
                                      AND NOT COALESCE(json_extract(e.payload, '$.payload.result.denied'), 0)
                                      THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN e.type = 'task.rejected' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                      THEN COALESCE(json_extract(e.payload, '$.payload.result.tokensIn'), 0)
                                        + COALESCE(json_extract(e.payload, '$.payload.result.tokensOut'), 0)
                                      ELSE 0 END), 0)
             FROM events e
             JOIN runs r ON r.id = e.run_id
             JOIN sessions s ON s.id = r.session_id
             WHERE s.deleted_at IS NULL GROUP BY p",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as u32,
                r.get::<_, i64>(2)? as u32,
                r.get::<_, i64>(3)? as u64,
            ))
        })?;
        for row in rows {
            let (p, done, rej, tok) = row?;
            let e = map.entry(p.clone()).or_insert_with(|| ProjectProgress {
                project: p,
                ..Default::default()
            });
            e.tasks_done = done;
            e.task_rejections = rej;
            e.tokens = tok;
        }

        // 最近动过的排前面：工作台第一眼要看到"现在在做的那个"。
        let mut out: Vec<ProjectProgress> = map.into_values().collect();
        out.sort_by(|a, b| b.last_activity_at.cmp(&a.last_activity_at).then(a.project.cmp(&b.project)));
        Ok(out)
    }

    fn workbench(&self, project: &str) -> Result<WorkbenchSnapshot, StoreError> {
        // 旧数据 project='' 在语义上就是主工作区 main；统计时按同一口径归一，
        // 否则「主会话」的工作台会漏掉升级前所有会话。
        let project = if project.trim().is_empty() {
            "main"
        } else {
            project.trim()
        };
        let project_sql = "CASE WHEN s.project = '' THEN 'main' ELSE s.project END = ?1 AND s.deleted_at IS NULL";

        let mut snap = WorkbenchSnapshot {
            project: project.to_string(),
            ..Default::default()
        };

        /* ---------- 会话 ---------- */
        let (total, active, archived, last): (i64, i64, i64, i64) = self.conn.query_row(
            &format!(
                "SELECT COUNT(*),
                        COALESCE(SUM(CASE WHEN s.deleted_at IS NULL AND s.archived_at IS NULL
                                          THEN 1 ELSE 0 END), 0),
                        COALESCE(SUM(CASE WHEN s.deleted_at IS NULL AND s.archived_at IS NOT NULL
                                          THEN 1 ELSE 0 END), 0),
                        COALESCE(MAX(s.updated_at), 0)
                 FROM sessions s
                 WHERE {project_sql}"
            ),
            params![project],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        snap.sessions_total = total as u32;
        snap.sessions_active = active as u32;
        snap.sessions_archived = archived as u32;
        snap.last_activity_at = last;

        /* ---------- 轮次 ---------- */
        let (runs, done, running, failed, cost): (i64, i64, i64, i64, f64) = self.conn.query_row(
            &format!(
                "SELECT COUNT(*),
                            COALESCE(SUM(CASE WHEN r.status = 'done' THEN 1 ELSE 0 END), 0),
                            COALESCE(SUM(CASE WHEN r.status = 'running' THEN 1 ELSE 0 END), 0),
                            COALESCE(SUM(CASE WHEN r.status = 'failed' THEN 1 ELSE 0 END), 0),
                            COALESCE(SUM(r.cost_usd), 0)
                     FROM runs r JOIN sessions s ON s.id = r.session_id
                     WHERE {project_sql}"
            ),
            params![project],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        snap.runs_total = runs as u32;
        snap.runs_done = done as u32;
        snap.runs_running = running as u32;
        snap.runs_failed = failed as u32;
        snap.cost_usd = cost;

        /* ---------- 任务与 token ---------- */
        // TaskCompletedPayload.result 里带着 tokensIn/tokensOut/cacheHitTokens。
        // 直接聚合事件而不是另建账单表：事件是真相源，统计不该有第二份。
        let (tasks_done, rejections, errors, tin, tout, cache, cache_reported): (
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
        ) = self.conn.query_row(
            &format!(
                "SELECT
                   COALESCE(SUM(CASE WHEN e.type = 'task.completed'
                                     AND NOT COALESCE(json_extract(e.payload, '$.payload.result.denied'), 0)
                                     THEN 1 ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN e.type = 'task.rejected' THEN 1 ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN e.type = 'error' THEN 1 ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                     THEN COALESCE(json_extract(e.payload, '$.payload.result.tokensIn'), 0)
                                     ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                     THEN COALESCE(json_extract(e.payload, '$.payload.result.tokensOut'), 0)
                                     ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                     THEN COALESCE(json_extract(e.payload, '$.payload.result.cacheHitTokens'), 0)
                                     ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                     AND json_extract(e.payload, '$.payload.result.cacheHitTokens') IS NOT NULL
                                     THEN 1 ELSE 0 END), 0)
                 FROM events e
                 JOIN runs r ON r.id = e.run_id
                 JOIN sessions s ON s.id = r.session_id
                 WHERE {project_sql}"
            ),
            params![project],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )?;
        snap.tasks_done = tasks_done as u32;
        snap.task_rejections = rejections as u32;
        snap.errors = errors as u32;
        snap.tokens_in = tin as u64;
        snap.tokens_out = tout as u64;
        snap.cache_reported_tasks = cache_reported as u32;
        snap.cache_hit_tokens = (cache_reported > 0).then_some(cache as u64);

        /* ---------- 最近几轮 ---------- */
        let mut stmt = self.conn.prepare(&format!(
            "SELECT r.id, COALESCE(r.session_id, ''), COALESCE(s.title, ''), r.status,
                    r.started_at, r.ended_at, r.cost_usd, COALESCE(r.summary, ''),
                    (SELECT COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                              THEN COALESCE(json_extract(e.payload, '$.payload.result.tokensIn'), 0)
                                              ELSE 0 END), 0)
                       FROM events e WHERE e.run_id = r.id),
                    (SELECT COALESCE(SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                              THEN COALESCE(json_extract(e.payload, '$.payload.result.tokensOut'), 0)
                                              ELSE 0 END), 0)
                       FROM events e WHERE e.run_id = r.id),
                    (SELECT CASE WHEN SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                                AND json_extract(e.payload, '$.payload.result.cacheHitTokens') IS NOT NULL
                                               THEN 1 ELSE 0 END) > 0
                                 THEN SUM(CASE WHEN e.type IN ('task.completed', 'task.denied')
                                               THEN COALESCE(json_extract(e.payload, '$.payload.result.cacheHitTokens'), 0)
                                               ELSE 0 END)
                            END
                       FROM events e WHERE e.run_id = r.id)
             FROM runs r JOIN sessions s ON s.id = r.session_id
             WHERE {project_sql}
             ORDER BY r.started_at DESC LIMIT 8"
        ))?;
        let recent = stmt.query_map(params![project], |r| {
            Ok(WorkbenchRunRow {
                run_id: r.get(0)?,
                session_id: r.get(1)?,
                session_title: r.get(2)?,
                status: r.get(3)?,
                started_at: r.get(4)?,
                ended_at: r.get(5)?,
                cost_usd: r.get(6)?,
                summary: r.get(7)?,
                tokens_in: r.get::<_, i64>(8)? as u64,
                tokens_out: r.get::<_, i64>(9)? as u64,
                cache_hit_tokens: r.get::<_, Option<i64>>(10)?.map(|n| n as u64),
            })
        })?;
        snap.recent = recent.collect::<Result<Vec<_>, _>>()?;

        Ok(snap)
    }

    fn stale_sessions(
        &self,
        idle_before: i64,
        limit: usize,
    ) -> Result<Vec<SessionRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT s.id, s.title, s.project, s.created_at, s.updated_at,
                    (SELECT COUNT(*) FROM runs r WHERE r.session_id = s.id) AS n,
                    s.parent_session_id, s.branch_from_run_id
             FROM sessions s
             WHERE s.archived_at IS NULL AND s.deleted_at IS NULL AND s.updated_at < ?1
             ORDER BY s.updated_at ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![idle_before, limit as i64], |r| {
            Ok(SessionRow {
                id: r.get(0)?,
                title: r.get(1)?,
                project: r.get(2)?,
                created_at: r.get(3)?,
                updated_at: r.get(4)?,
                runs: r.get::<_, i64>(5)? as u32,
                archived: false,
                parent_session_id: r.get(6)?,
                branch_from_run_id: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn mark_session_archived(&mut self, id: &str, at: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE sessions SET archived_at = ?2 WHERE id = ?1",
            params![id, at],
        )?;
        Ok(())
    }

    fn clear_session_archived(&mut self, id: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE sessions SET archived_at = NULL WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    fn rename_session(&mut self, id: &str, title: &str) -> Result<bool, StoreError> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(false);
        }
        let n = self.conn.execute(
            "UPDATE sessions SET title = ?2 WHERE id = ?1 AND deleted_at IS NULL",
            params![id, title],
        )?;
        Ok(n > 0)
    }

    fn hide_session(&mut self, id: &str) -> Result<bool, StoreError> {
        let n = self.conn.execute(
            "UPDATE sessions SET deleted_at = ?2 WHERE id = ?1 AND deleted_at IS NULL",
            params![id, crate::bus::now_ms()],
        )?;
        Ok(n > 0)
    }

    fn record_place(
        &mut self,
        city: &str,
        region: &str,
        country: &str,
        at: i64,
    ) -> Result<u32, StoreError> {
        // 同一个城市累计；region/country 以最新一次为准（行政区划名会变，
        // 例如 ip-api 有时给「广东」有时给「Guangdong」）。
        self.conn.execute(
            "INSERT INTO place_obs (city, region, country, hits, first_seen, last_seen, promoted)
             VALUES (?1, ?2, ?3, 1, ?4, ?4, 0)
             ON CONFLICT(city) DO UPDATE SET
               hits = hits + 1,
               region = CASE WHEN excluded.region <> '' THEN excluded.region ELSE place_obs.region END,
               country = CASE WHEN excluded.country <> '' THEN excluded.country ELSE place_obs.country END,
               last_seen = excluded.last_seen",
            params![city, region, country, at],
        )?;
        let hits: i64 = self.conn.query_row(
            "SELECT hits FROM place_obs WHERE city = ?1",
            params![city],
            |r| r.get(0),
        )?;
        Ok(hits as u32)
    }

    fn places_ready(&mut self, threshold: u32, limit: usize) -> Result<Vec<PlaceRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT city, region, country, hits, last_seen FROM place_obs
             WHERE promoted = 0 AND hits >= ?1
             ORDER BY hits DESC, last_seen DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![threshold as i64, limit as i64], |r| {
            Ok(PlaceRow {
                city: r.get(0)?,
                region: r.get(1)?,
                country: r.get(2)?,
                hits: r.get::<_, i64>(3)? as u32,
                last_seen: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn mark_place_promoted(&mut self, city: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE place_obs SET promoted = 1 WHERE city = ?1",
            params![city],
        )?;
        Ok(())
    }

    fn runs_between(
        &self,
        since_ms: i64,
        until_ms: i64,
        limit: usize,
    ) -> Result<Vec<RunBrief>, StoreError> {
        // 睡眠整理要覆盖"上次整理到现在"的全部轮次。旧实现先取 sessions(200)
        // 再取 turns_of(40)，间隔期一长就会静默丢；这里直接从 runs 按时间取。
        let mut stmt = self.conn.prepare(
            "SELECT r.id, COALESCE(s.title, ''), r.user_input,
                    COALESCE(r.summary, ''), COALESCE(r.answer, ''), r.started_at
             FROM runs r LEFT JOIN sessions s ON s.id = r.session_id
             WHERE r.started_at >= ?1 AND r.started_at <= ?2 AND r.hidden_at IS NULL
             ORDER BY r.started_at DESC, r.id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![since_ms, until_ms, limit as i64], |r| {
            Ok(RunBrief {
                run_id: r.get(0)?,
                session_title: r.get(1)?,
                input: r.get(2)?,
                summary: r.get(3)?,
                answer: r.get(4)?,
                started_at: r.get(5)?,
            })
        })?;
        let mut out = rows.collect::<Result<Vec<_>, _>>()?;
        out.reverse();
        for row in out.iter_mut() {
            if row.answer.trim().is_empty() {
                if let Some(a) = self.final_answer(&row.run_id)? {
                    row.answer = a;
                }
            } else {
                row.answer = humanize_answer(&row.answer);
            }
        }
        Ok(out)
    }

    fn turns_of(&self, session: &str, limit: usize) -> Result<Vec<TurnRow>, StoreError> {
        // 先按开始时间 **倒序** 取最近 N 条，再翻转成正序：
        // 直接正序 + LIMIT 拿到的是最老的几轮，那样"接着说"会停留在会话开头
        let mut stmt = self.conn.prepare(
            "SELECT id, user_input, COALESCE(summary, ''), COALESCE(answer, ''), started_at,
                    COALESCE(ended_at, 0)
             FROM runs WHERE session_id = ?1 AND hidden_at IS NULL
             ORDER BY started_at DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![session, limit as i64], |r| {
            Ok(TurnRow {
                run_id: r.get(0)?,
                input: r.get(1)?,
                summary: r.get(2)?,
                answer: r.get(3)?,
                started_at: r.get(4)?,
                ended_at: r.get(5)?,
                tokens_in: 0,
                tokens_out: 0,
                files: Vec::new(),
            })
        })?;
        let mut out = rows.collect::<Result<Vec<_>, _>>()?;
        out.reverse();
        // 老库没有 answer 列的那些轮，直接从事件里回填，历史对话才不会只剩汇报
        for t in out.iter_mut() {
            if t.answer.trim().is_empty() {
                if let Some(a) = self.final_answer(&t.run_id)? {
                    t.answer = a;
                }
            } else {
                // 早先落库的回答可能还带着任务结果信封（一屏 JSON），读出来时清一遍
                t.answer = humanize_answer(&t.answer);
            }
        }
        self.fill_run_tokens(&mut out)?;
        self.fill_run_files(&mut out)?;
        Ok(out)
    }

    fn runs_of(&self, session: &str) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM runs WHERE session_id = ?1 AND hidden_at IS NULL
             ORDER BY started_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![session], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn hide_run(&mut self, run: &str) -> Result<bool, StoreError> {
        let n = self.conn.execute(
            "UPDATE runs SET hidden_at = ?2 WHERE id = ?1 AND hidden_at IS NULL",
            params![run, crate::bus::now_ms()],
        )?;
        Ok(n > 0)
    }

    fn hide_runs_from(&mut self, session: &str, run: &str) -> Result<usize, StoreError> {
        let now = crate::bus::now_ms();
        // 先定位这一轮的开始时间；找不到就当没这回事，交给上层报 404。
        let at: Option<i64> = self
            .conn
            .query_row(
                "SELECT started_at FROM runs WHERE id = ?1 AND session_id = ?2",
                params![run, session],
                |r| r.get(0),
            )
            .ok();
        let Some(at) = at else { return Ok(0) };
        let n = self.conn.execute(
            "UPDATE runs SET hidden_at = ?3 WHERE session_id = ?1 AND hidden_at IS NULL \
             AND (started_at > ?2 OR id = ?4)",
            params![session, at, now, run],
        )?;
        Ok(n)
    }

    fn save_lesson(
        &mut self,
        id: &str,
        run: &RunId,
        body: &str,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        self.save_lesson_in("main", id, run, body, at)
    }

    fn save_lesson_in(
        &mut self,
        project: &str,
        id: &str,
        run: &RunId,
        body: &str,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        // `memories` 表从第一版 schema 就留着，但一直没人写。
        // kind 固定 'lesson'：别把"这一轮的复盘"和用户偏好、Agent 画像混在一起，
        // 将来注入 prompt 时才能按类型各取各的。
        let body = normalize_lesson(body);
        let short: String = body.chars().take(120).collect();
        let scope_ref = project_scope_ref(project);

        // 入口去重，两级：
        // 1) SQL 等值 —— 快路径，绝大多数重复（同话重跑）在这就被拦下；
        // 2) Rust 侧近似比较（Dice ≥ 0.75）—— 拦改写过的同义经验。
        //    只在 miss 后才扫全量 active，量小（≤ MAX_ACTIVE_LESSONS），不值得优化。
        // 两条都必须限定在同一个项目桶里：A 项目的周报经验不该拦住 B 项目自己学。
        let mut existing: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM memories
                 WHERE kind = 'lesson' AND status != 'archived' AND body = ?1
                   AND scope_ref = ?2
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                params![body, scope_ref],
                |r| r.get(0),
            )
            .ok();
        if existing.is_none() {
            let rows: Vec<(String, String)> = {
                let mut stmt = self.conn.prepare(
                    "SELECT id, body FROM memories
                     WHERE kind = 'lesson' AND status != 'archived' AND scope_ref = ?1",
                )?;
                let it = stmt.query_map(params![scope_ref], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                it.collect::<Result<Vec<_>, _>>()?
            };
            existing = rows
                .into_iter()
                .find(|(_, old)| super::lessons_similar(&body, old))
                .map(|(id, _)| id);
        }
        if let Some(old_id) = existing {
            self.conn.execute(
                "UPDATE memories SET created_at = ?2, source_run_id = ?3 WHERE id = ?1",
                params![old_id, at, run.as_str()],
            )?;
            return Ok(LessonSave { duplicated: true });
        }

        self.conn.execute(
            "INSERT OR REPLACE INTO memories
             (id, kind, scope, scope_ref, title, body, summary, salience, confidence,
              status, source_run_id, created_at)
             VALUES (?1, 'lesson', 'project', ?2, ?3, ?4, ?5,
                     0.5, 0.7, 'active', ?6, ?7)",
            params![id, scope_ref, short, body, short, run.as_str(), at],
        )?;
        self.fts_put(id, &body)?;

        // 池子上限：按**桶**分别裁剪，active 超过 MAX 条时只留本桶最新 MAX 条。
        // 以前这里是全库裁剪：项目 A 学习多了会把项目 B 的经验归档掉。
        self.conn.execute(
            "UPDATE memories SET status = 'archived'
             WHERE kind = 'lesson' AND status = 'active' AND scope_ref = ?2
               AND id NOT IN (
                 SELECT id FROM memories
                 WHERE kind = 'lesson' AND status = 'active' AND scope_ref = ?2
                 ORDER BY created_at DESC, id DESC LIMIT ?1
               )",
            params![MAX_ACTIVE_LESSONS, scope_ref],
        )?;
        Ok(LessonSave { duplicated: false })
    }

    fn recent_lessons(&self, limit: usize) -> Result<Vec<String>, StoreError> {
        Ok(self
            .recent_lesson_rows(limit)?
            .into_iter()
            .map(|r| r.body)
            .collect())
    }

    fn recent_lesson_rows(&self, limit: usize) -> Result<Vec<LessonRow>, StoreError> {
        let n = limit.clamp(1, 16) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT id, body, created_at, salience, hits FROM memories
             WHERE kind = 'lesson' AND status != 'archived'
             ORDER BY created_at DESC, id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![n], |r| {
            Ok(LessonRow {
                id: r.get(0)?,
                body: r.get(1)?,
                created_at: r.get(2)?,
                salience: r.get(3)?,
                hits: r.get(4)?,
            })
        })?;
        let mut out: Vec<LessonRow> = rows.collect::<Result<Vec<_>, _>>()?;
        // SQL 取的是"最新 N 条"，喂给模型时要按时间正序 —— 倒序会让人以为
        // 后写的那条发生在前面，复盘顺序整个反了。
        out.reverse();
        Ok(out)
    }

    fn recent_lesson_rows_in(
        &self,
        project: &str,
        limit: usize,
    ) -> Result<Vec<LessonRow>, StoreError> {
        let n = limit.clamp(1, 16) as i64;
        let (own, main) = visible_scopes(project);
        let mut stmt = self.conn.prepare(
            "SELECT id, body, created_at, salience, hits FROM memories
             WHERE kind = 'lesson' AND status != 'archived'
               AND scope_ref IN (?1, ?2)
             ORDER BY created_at DESC, id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![own, main, n], |r| {
            Ok(LessonRow {
                id: r.get(0)?,
                body: r.get(1)?,
                created_at: r.get(2)?,
                salience: r.get(3)?,
                hits: r.get(4)?,
            })
        })?;
        let mut out: Vec<LessonRow> = rows.collect::<Result<Vec<_>, _>>()?;
        out.reverse();
        Ok(out)
    }

    /// 命中登记：一次一批（一条 UPDATE 带动态 IN 不划算，条数 ≤ 3，逐条即可）。
    /// salience 朝 1.0 走 25% 的剩余距离 —— 第一次 0.6 → 0.7 → 0.775…，
    /// 增量递减所以存在天然的收益饱和，刷不出"满分经验"。
    fn mark_lessons_hit(&mut self, ids: &[&str], at: i64) -> Result<(), StoreError> {
        for id in ids {
            self.conn.execute(
                "UPDATE memories
                 SET hits = hits + 1,
                     last_hit_at = ?2,
                     salience = MIN(0.999, salience + (1.0 - salience) * 0.25)
                 WHERE id = ?1 AND kind IN ('lesson', 'skill', 'pattern')",
                params![id, at],
            )?;
        }
        Ok(())
    }

    fn demote_lessons(&mut self, ids: &[&str], factor: f64, _at: i64) -> Result<(), StoreError> {
        let factor = factor.clamp(0.0, 1.0);
        for id in ids {
            self.conn.execute(
                "UPDATE memories
                 SET salience = MAX(0.0, salience * ?2)
                 WHERE id = ?1 AND kind IN ('lesson', 'skill', 'pattern')",
                params![id, factor],
            )?;
        }
        Ok(())
    }

    fn save_skill(
        &mut self,
        id: &str,
        run: &RunId,
        title: &str,
        body: &str,
        summary: &str,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        self.save_skill_in("main", id, run, title, body, summary, at)
    }

    fn save_skill_in(
        &mut self,
        _project: &str,
        id: &str,
        run: &RunId,
        title: &str,
        body: &str,
        summary: &str,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        // 技能是**全局目录**，不是某项目私产：所有项目都能读到同一份技能列表，
        // 由主 Agent 按项目需求决定本轮启用哪几条。项目隔离只用于记忆，不用于技能。
        self.save_kind_row(
            "skill",
            "global",
            "skill:global",
            id,
            run,
            title,
            body,
            summary,
            at,
            "draft",
        )
    }

    fn recent_skills(&self, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        self.recent_kind_rows("skill", limit)
    }

    fn recent_skills_in(&self, _project: &str, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        // 技能目录全局；项目只决定“本轮启用”哪些，不拥有独立技能桶。
        self.recent_skills(limit)
    }

    fn recall_skills(&self, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        self.recall_kind_rows("skill", limit)
    }

    fn recall_skills_in(&self, _project: &str, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        self.recall_skills(limit)
    }

    fn memory_scopes(
        &self,
        kind: &str,
    ) -> Result<std::collections::HashMap<String, String>, StoreError> {
        self.scope_map(kind)
    }

    fn set_memory_scope(&mut self, id: &str, scope_ref: &str) -> Result<bool, StoreError> {
        let n = self.conn.execute(
            "UPDATE memories SET scope_ref = ?2 WHERE id = ?1",
            params![id, scope_ref.trim()],
        )?;
        Ok(n > 0)
    }

    fn set_memory_status(
        &mut self,
        kind: &str,
        id: &str,
        status: &str,
    ) -> Result<bool, StoreError> {
        // 白名单而非拼字符串：状态是整个记忆层的语义，不能由调用方随手传值
        // （'deleted'、'Active ' 这类写法会让召回过滤悄悄失效）。
        if !matches!(
            status,
            "active" | "pinned" | "draft" | "mature" | "archived"
        ) {
            return Ok(false);
        }
        let old: Option<String> = self
            .conn
            .query_row(
                "SELECT status FROM memories WHERE id = ?1 AND kind = ?2",
                params![id, kind],
                |r| r.get(0),
            )
            .optional()?;
        let Some(old) = old else {
            return Ok(false);
        };
        if old == status {
            // 幂等：重复点"上线"不该在流水里造出一条假迁移。
            return Ok(true);
        }
        let n = self.conn.execute(
            "UPDATE memories SET status = ?3 WHERE id = ?1 AND kind = ?2",
            params![id, kind, status],
        )?;
        if n > 0 {
            // 技能治理的护栏：状态迁移必须留痕，否则"什么时候上线的、
            // 谁退回的"在库里不可复现。正文流水在 memory_edits，这里只记状态。
            self.conn.execute(
                "INSERT INTO memory_status_edits
                   (memory_id, kind, old_status, new_status, actor, reason, ts)
                 VALUES (?1, ?2, ?3, ?4, 'human', 'skill promote/demote', ?5)",
                params![id, kind, old, status, crate::bus::now_ms()],
            )?;
        }
        Ok(n > 0)
    }

    fn memory_statuses(&self, kind: &str) -> Result<HashMap<String, String>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, status FROM memories WHERE kind = ?1")?;
        let rows = stmt.query_map(params![kind], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    fn memory_status_edits(&self, id: &str) -> Result<Vec<MemoryStatusEditRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT old_status, new_status, actor, reason, ts
             FROM memory_status_edits
             WHERE memory_id = ?1
             ORDER BY ts ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![id], |r| {
            Ok(MemoryStatusEditRow {
                old_status: r.get(0)?,
                new_status: r.get(1)?,
                actor: r.get(2)?,
                reason: r.get(3)?,
                ts: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// 采用统计：只算 `adopted` 非 NULL 的召回。
    fn adoption_stats(
        &self,
    ) -> Result<std::collections::HashMap<String, crate::core::lessons::AdoptionStat>, StoreError>
    {
        let mut stmt = self.conn.prepare(
            "SELECT lesson_id,
                    SUM(CASE WHEN adopted = 1 THEN 1 ELSE 0 END),
                    SUM(CASE WHEN adopted = 0 THEN 1 ELSE 0 END)
             FROM memory_recalls
             WHERE adopted IS NOT NULL
             GROUP BY lesson_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                crate::core::lessons::AdoptionStat {
                    used: r.get::<_, i64>(1)? as u32,
                    unused: r.get::<_, i64>(2)? as u32,
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    fn save_pattern(
        &mut self,
        id: &str,
        run: &RunId,
        title: &str,
        body: &str,
        summary: &str,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        self.save_kind_row(
            "pattern",
            "project",
            &project_scope_ref("main"),
            id,
            run,
            title,
            body,
            summary,
            at,
            "active",
        )
    }

    fn recent_patterns(&self, limit: usize) -> Result<Vec<SkillRow>, StoreError> {
        self.recent_kind_rows("pattern", limit)
    }

    fn rejection_texts(&self, limit: usize) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT payload FROM events
             WHERE type = 'task.rejected'
             ORDER BY ts ASC, rowid ASC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.max(1) as i64], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for payload in rows {
            let payload = payload?;
            // 提取与 compose_lesson 同构：issues 的人话诊断优先，空才退 reason。
            match serde_json::from_str::<crate::domain::EventBody>(&payload) {
                Ok(crate::domain::EventBody::TaskRejected(p)) => {
                    if p.issues.is_empty() {
                        out.push(p.reason);
                    } else {
                        for i in p.issues {
                            out.push(i.message);
                            if let Some(s) = i.suggestion {
                                out.push(s);
                            }
                        }
                    }
                }
                // 解析不了的静默跳过：打回聚类是锦上添花，不该因脏数据炸收尾
                _ => {}
            }
        }
        Ok(out)
    }

    fn archive_lessons(&mut self, ids: &[&str]) -> Result<(), StoreError> {
        for id in ids {
            self.conn.execute(
                "UPDATE memories SET status = 'archived'
                 WHERE id = ?1 AND kind = 'lesson' AND status = 'active'",
                params![id],
            )?;
        }
        Ok(())
    }

    /* ============ 事实层（kind = env | project） ============ */

    fn list_tidy_facts(&self, limit: usize) -> Result<Vec<FactRow>, StoreError> {
        // 整理轮要看项目桶，但注入绝不能走这条（跨项目串数据）。
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, scope_ref, body,
                    CASE WHEN status = 'pinned' THEN 1 ELSE 0 END AS pinned,
                    salience, hits, created_at
             FROM memories
             WHERE kind IN ('env', 'project', 'preference', 'trap') AND status != 'archived'
               AND NOT (scope_ref LIKE 'agent:%')
             ORDER BY pinned DESC, created_at DESC, id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit.max(1) as i64], fact_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn list_facts(&self, limit: usize) -> Result<Vec<FactRow>, StoreError> {
        // 全局事实按预算取；Agent 私有事实另外全量带上。
        // 不分开取的话，岗位私有记忆会把 32 行预算挤满，全局路径反而被
        // 挤出注入池 —— 那是最不该丢的一类记忆。
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, scope_ref, body,
                    CASE WHEN status = 'pinned' THEN 1 ELSE 0 END AS pinned,
                    salience, hits, created_at
             FROM memories
             WHERE kind IN ('env', 'project', 'preference', 'trap') AND status != 'archived'
               -- 项目事实只在该项目里注入；全局事实池不能把它们串到别的项目。
               AND NOT (scope_ref LIKE 'project:%')
               -- Agent 私有事实由下面单独取，并按读取者的边界过滤
               AND NOT (scope_ref LIKE 'agent:%')
             ORDER BY pinned DESC, created_at DESC, id DESC
             LIMIT ?1",
        )?;
        let mut rows: Vec<FactRow> = stmt
            .query_map(params![limit.max(1) as i64], fact_from_row)?
            .collect::<Result<Vec<_>, _>>()?;

        let mut stmt = self.conn.prepare(
            "SELECT id, kind, scope_ref, body,
                    CASE WHEN status = 'pinned' THEN 1 ELSE 0 END AS pinned,
                    salience, hits, created_at
             FROM memories
             WHERE kind IN ('env', 'project', 'preference', 'trap') AND status != 'archived'
               AND scope_ref LIKE 'agent:%'
             ORDER BY pinned DESC, created_at DESC, id DESC",
        )?;
        rows.extend(
            stmt.query_map([], fact_from_row)?
                .collect::<Result<Vec<_>, _>>()?,
        );
        Ok(rows)
    }

    fn list_note_facts(&self, limit: usize) -> Result<Vec<FactRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, scope_ref, body,
                    CASE WHEN status = 'pinned' THEN 1 ELSE 0 END AS pinned,
                    salience, hits, created_at
             FROM memories
             WHERE (
                    kind IN ('env', 'project', 'preference', 'trap', 'pattern')
                 OR (
                    kind IN ('lesson', 'experience')
                    AND body NOT LIKE '%这一轮%'
                    AND body NOT LIKE '%拿到结果%'
                    AND body NOT LIKE '%一次通过%'
                 )
             )
               AND status != 'archived'
               AND body NOT LIKE '%最后被采纳的是%'
             ORDER BY pinned DESC, created_at DESC, id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit.max(1) as i64], |r| {
            Ok(FactRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                scope_ref: r
                    .get::<_, Option<String>>(2)?
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "user:owner".to_string()),
                body: r.get(3)?,
                pinned: r.get::<_, i64>(4)? != 0,
                salience: r.get(5)?,
                hits: r.get(6)?,
                created_at: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn put_fact(
        &mut self,
        id: &str,
        kind: &str,
        body: &str,
        pinned: bool,
        run: Option<&RunId>,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        insert_fact(&self.conn, id, kind, body, pinned, run, at, "user:owner")
    }

    fn put_project_fact(
        &mut self,
        id: &str,
        project: &str,
        kind: &str,
        body: &str,
        pinned: bool,
        run: Option<&RunId>,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        let scope_ref = format!("project:{project}");
        insert_fact(&self.conn, id, kind, body, pinned, run, at, &scope_ref)
    }

    fn put_agent_fact(
        &mut self,
        id: &str,
        agent: &str,
        kind: &str,
        body: &str,
        pinned: bool,
        run: Option<&RunId>,
        at: i64,
    ) -> Result<LessonSave, StoreError> {
        let scope_ref = format!("agent:{agent}");
        insert_fact(&self.conn, id, kind, body, pinned, run, at, &scope_ref)
    }

    fn list_project_facts(&self, project: &str, limit: usize) -> Result<Vec<FactRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, scope_ref, body,
                    CASE WHEN status = 'pinned' THEN 1 ELSE 0 END AS pinned,
                    salience, hits, created_at
             FROM memories
             WHERE kind IN ('project', 'trap', 'experience') AND scope_ref = ?2 AND status != 'archived'
             ORDER BY pinned DESC, created_at DESC, id DESC
             LIMIT ?1",
        )?;
        let scope_ref = format!("project:{project}");
        let rows = stmt.query_map(params![limit.max(1) as i64, scope_ref], |r| {
            Ok(FactRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                scope_ref: r
                    .get::<_, Option<String>>(2)?
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "user:owner".to_string()),
                body: r.get(3)?,
                pinned: r.get::<_, i64>(4)? != 0,
                salience: r.get(5)?,
                hits: r.get(6)?,
                created_at: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn bump_fact_hits(&self, ids: &[String]) -> Result<(), StoreError> {
        if ids.is_empty() {
            return Ok(());
        }
        // 一条 UPDATE 打全部，不用逐条 prepare：这个函数每轮每个执行器都会调，
        // 逐条写会把"拼 prompt"变成一串小事务。
        let mut stmt = self.conn.prepare("UPDATE memories SET hits = hits + 1 WHERE id = ?1")?;
        for id in ids {
            stmt.execute(params![id])?;
        }
        Ok(())
    }

    fn update_memory(
        &mut self,
        id: &str,
        body: &str,
        reason: &str,
        actor: &str,
        run: Option<&RunId>,
        at: i64,
    ) -> Result<bool, StoreError> {
        let old: Option<String> = self
            .conn
            .query_row(
                "SELECT body FROM memories WHERE id = ?1 AND status != 'archived'",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(old) = old else {
            return Ok(false);
        };
        let new = normalize_lesson(body);
        if new.is_empty() {
            return Ok(false);
        }
        let short: String = new.chars().take(120).collect();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO memory_edits (memory_id, op, old_body, new_body, reason, actor, run_id, ts)
             VALUES (?1, 'update', ?2, ?3, ?4, ?5, ?6, ?7)",
            params![id, old, new, reason, actor, run.map(|r| r.as_str()), at],
        )?;
        tx.execute(
            "UPDATE memories SET body = ?2, summary = ?3 WHERE id = ?1",
            params![id, new, short],
        )?;
        tx.commit()?;
        self.fts_put(id, &new)?;
        Ok(true)
    }

    fn rename_memory(&mut self, id: &str, title: &str) -> Result<bool, StoreError> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(false);
        }
        let n = self.conn.execute(
            "UPDATE memories SET title = ?2 WHERE id = ?1 AND status != 'archived'",
            params![id, title],
        )?;
        Ok(n > 0)
    }

    fn update_memory_raw(
        &mut self,
        id: &str,
        body: &str,
        reason: &str,
        actor: &str,
        at: i64,
    ) -> Result<bool, StoreError> {
        let old: Option<String> = self
            .conn
            .query_row(
                "SELECT body FROM memories WHERE id = ?1 AND status != 'archived'",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(old) = old else {
            return Ok(false);
        };
        let new = body.replace("\r\n", "\n").replace('\r', "\n");
        let new = new.trim();
        if new.is_empty() {
            return Ok(false);
        }
        let short = display_summary(new);
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO memory_edits (memory_id, op, old_body, new_body, reason, actor, ts)
             VALUES (?1, 'update', ?2, ?3, ?4, ?5, ?6)",
            params![id, old, new, reason, actor, at],
        )?;
        tx.execute(
            "UPDATE memories SET body = ?2, summary = ?3 WHERE id = ?1",
            params![id, new, short],
        )?;
        tx.commit()?;
        self.fts_put(id, new)?;
        Ok(true)
    }

    fn memory_edits(&self, id: &str) -> Result<Vec<MemoryEditRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, memory_id, op, old_body, new_body, reason, actor, run_id, ts
             FROM memory_edits WHERE memory_id = ?1 ORDER BY ts ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![id], |r| {
            Ok(MemoryEditRow {
                id: r.get(0)?,
                memory_id: r.get(1)?,
                op: r.get(2)?,
                old_body: r.get(3)?,
                new_body: r.get(4)?,
                reason: r.get(5)?,
                actor: r.get(6)?,
                run_id: r.get(7)?,
                ts: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn rollback_memory(&mut self, id: &str, at: i64) -> Result<Option<FactRow>, StoreError> {
        let old: Option<String> = self
            .conn
            .query_row(
                "SELECT old_body FROM memory_edits
                 WHERE memory_id = ?1 AND old_body IS NOT NULL
                 ORDER BY ts DESC, id DESC LIMIT 1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(old) = old else {
            return Ok(None);
        };
        let current: Option<String> = self
            .conn
            .query_row(
                "SELECT body FROM memories WHERE id = ?1 AND status != 'archived'",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(current) = current else {
            // 行已经不在了（被删）：流水还在，但复原需要知道 kind 等字段 ——
            // M1 不瞎猜，如实返回"没有可复原的行"，由调用方报 404。
            return Ok(None);
        };
        let short: String = old.chars().take(120).collect();
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO memory_edits (memory_id, op, old_body, new_body, reason, actor, ts)
             VALUES (?1, 'restore', ?2, ?3, '回滚', 'human', ?4)",
            params![id, current, old, at],
        )?;
        tx.execute(
            "UPDATE memories SET body = ?2, summary = ?3 WHERE id = ?1",
            params![id, old, short],
        )?;
        tx.commit()?;
        self.fts_put(id, &old)?;
        self.get_fact(id)
    }

    fn set_fact_pinned(&mut self, id: &str, pinned: bool) -> Result<bool, StoreError> {
        // status = 'pinned' 就是"置顶"，和经验的 pinned 语义一致。
        // 只改 kind=env/project，避免误把某条经验变成置顶。
        let status = if pinned { "pinned" } else { "active" };
        let n = self.conn.execute(
            "UPDATE memories SET status = ?2
             WHERE id = ?1 AND status != 'archived' AND kind IN ('env', 'project', 'preference')",
            params![id, status],
        )?;
        Ok(n > 0)
    }

    fn archive_memory(
        &mut self,
        id: &str,
        reason: &str,
        actor: &str,
        at: i64,
    ) -> Result<bool, StoreError> {
        let old: Option<String> = self
            .conn
            .query_row(
                "SELECT body FROM memories WHERE id = ?1 AND status != 'archived'",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(old) = old else {
            return Ok(false);
        };
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO memory_edits (memory_id, op, old_body, new_body, reason, actor, ts)
             VALUES (?1, 'archive', ?2, NULL, ?3, ?4, ?5)",
            params![id, old, reason, actor, at],
        )?;
        tx.execute(
            "UPDATE memories SET status = 'archived' WHERE id = ?1",
            params![id],
        )?;
        tx.commit()?;
        // 归档行还要从全文索引里摘掉：留着会让检索选中一条"已下沉"的记忆
        self.fts_del(id)?;
        Ok(true)
    }

    fn search_memories(&self, query: &str, limit: usize) -> Result<Vec<FactRow>, StoreError> {
        let limit = limit.clamp(1, 50) as i64;
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let Some(fts) = fts_query(q) else {
            // 单字查询：bigram 索引里没有它，退化成 LIKE。
            // 中文用户真的会用单字搜（"书"），退一步比返回空好。
            let pat = format!("%{}%", q);
            let mut stmt = self.conn.prepare(
                "SELECT id, kind, scope_ref, body,
                        CASE WHEN status = 'pinned' THEN 1 ELSE 0 END,
                        salience, hits, created_at
                 FROM memories
                 WHERE status != 'archived' AND body LIKE ?1
                 ORDER BY created_at DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![pat, limit], fact_from_row)?;
            return Ok(rows.collect::<Result<Vec<_>, _>>()?);
        };

        // 子查询里先按 FTS 排序再关联 —— 直接把 MATCH 写在 join 上时
        // `rank` 的可见性依赖实现细节，分开写最稳。
        let mut stmt = self.conn.prepare(
            "SELECT m.id, m.kind, m.scope_ref, m.body,
                    CASE WHEN m.status = 'pinned' THEN 1 ELSE 0 END,
                    m.salience, m.hits, m.created_at
             FROM (SELECT memory_id, rank FROM memories_fts
                   WHERE memories_fts MATCH ?1 ORDER BY rank) f
             JOIN memories m ON m.id = f.memory_id
             WHERE m.status != 'archived'
             ORDER BY f.rank, m.created_at DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![fts, limit], fact_from_row)?;
        let got: Vec<FactRow> = rows.collect::<Result<Vec<_>, _>>()?;
        if !got.is_empty() {
            return Ok(got);
        }
        // AND 太严时退一步：任一 bigram 命中即可。宁可回几条弱相关，
        // 也不要让"明明有这条记忆"被一个空数组否认掉。
        let Some(any) = fts_query_any(q) else {
            return Ok(Vec::new());
        };
        let rows = stmt.query_map(params![any, limit], fact_from_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// 召回日志：append-only，像 events 一样。一次一轮的全部条目放一个事务里
    /// —— 要么整轮的账都在，要么都不在，半本账比没有账更误导。
    fn log_lesson_recalls(
        &mut self,
        run: &RunId,
        entries: &[RecallLogEntry],
        at: i64,
    ) -> Result<(), StoreError> {
        if entries.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        for e in entries {
            tx.execute(
                "INSERT INTO memory_recalls
                 (run_id, lesson_id, score, injected, reason, recalled_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    run.as_str(),
                    e.lesson_id,
                    e.score,
                    e.injected as i64,
                    e.reason,
                    at
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn recalls_of_run(&self, run: &RunId) -> Result<Vec<RecallLogEntry>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT lesson_id, score, injected, reason FROM memory_recalls
             WHERE run_id = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![run.as_str()], |r| {
            Ok(RecallLogEntry {
                lesson_id: r.get(0)?,
                score: r.get(1)?,
                injected: r.get::<_, i64>(2)? != 0,
                // reason 列当前只有两个合法值；万一将来加新值，旧代码照实透传
                reason: match r.get::<_, String>(3)?.as_str() {
                    "fallback" => "fallback",
                    _ => "ranked",
                },
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    fn recent_lesson_recalls(&self, limit: usize) -> Result<Vec<RecallView>, StoreError> {
        let n = limit.clamp(1, 500) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT r.run_id, r.lesson_id, COALESCE(m.body, ''), r.score,
                    r.injected, r.reason, r.recalled_at, r.adopted
             FROM memory_recalls r
             LEFT JOIN memories m ON m.id = r.lesson_id
             ORDER BY r.id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![n], |r| {
            Ok(RecallView {
                run_id: r.get(0)?,
                lesson_id: r.get(1)?,
                body: r.get(2)?,
                score: r.get(3)?,
                injected: r.get::<_, i64>(4)? != 0,
                reason: r.get(5)?,
                recalled_at: r.get(6)?,
                // NULL 必须留成 None：三态是"没观测"，不是"没用上"
                adopted: r.get::<_, Option<i64>>(7)?.map(|v| v != 0),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    fn mark_recall_adopted(
        &mut self,
        run: &RunId,
        lesson_id: &str,
        adopted: bool,
    ) -> Result<(), StoreError> {
        if adopted {
            // "用上了"一次就算数，后到的证据不再抹
            self.conn.execute(
                "UPDATE memory_recalls SET adopted = 1
                 WHERE run_id = ?1 AND lesson_id = ?2",
                params![run.as_str(), lesson_id],
            )?;
        } else {
            // "没用上"是弱证据：只填仍然空着的那一格
            self.conn.execute(
                "UPDATE memory_recalls SET adopted = 0
                 WHERE run_id = ?1 AND lesson_id = ?2 AND adopted IS NULL",
                params![run.as_str(), lesson_id],
            )?;
        }
        Ok(())
    }

    fn finish_run(&mut self, run: &RunId, summary: &str, cost_usd: f64) -> Result<(), StoreError> {
        // 用户看到的回答 = 这一轮最后一条执行者消息（优先 main，其次任何非 planner）。
        // 没有执行者消息就留空 —— **绝不回退到 summary**：summary 是给日志看的
        // 运行汇报（「做完了：1/1」「只是记东西」），拿它填 answer 会让历史里
        // 每一轮都变成报告，用户会以为模型没回答、只在播报状态。
        let answer = self.final_answer(run.as_str())?.unwrap_or_default();

        self.conn.execute(
            "UPDATE runs SET status = 'done', ended_at = ?2, summary = ?3, answer = ?4,
                             cost_usd = ?5 WHERE id = ?1",
            params![
                run.as_str(),
                crate::bus::now_ms(),
                summary,
                answer,
                cost_usd
            ],
        )?;
        Ok(())
    }

    fn save_board(&mut self, board: &BoardState) -> Result<(), StoreError> {
        let Some(run) = board.run_id.clone() else {
            return Ok(());
        };
        let tx = self.conn.transaction()?;
        for t in board.tasks.values() {
            tx.execute(
                "INSERT INTO tasks(id, run_id, title, state, assignee, attempts, score, progress, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   state = excluded.state, assignee = excluded.assignee,
                   attempts = excluded.attempts, score = excluded.score,
                   progress = excluded.progress, updated_at = excluded.updated_at",
                params![
                    t.id.as_str(),
                    run.as_str(),
                    t.title,
                    t.state.as_str(),
                    t.assignee.as_ref().map(|a| a.as_str().to_string()),
                    t.attempts as i64,
                    t.score,
                    t.progress,
                    t.updated_at,
                ],
            )?;
        }
        for a in board.agents.values() {
            tx.execute(
                "INSERT INTO agents(run_id, id, state, task_id, progress, detail, last_ts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(run_id, id) DO UPDATE SET
                   state = excluded.state, task_id = excluded.task_id,
                   progress = excluded.progress, detail = excluded.detail,
                   last_ts = excluded.last_ts",
                params![
                    run.as_str(),
                    a.id.as_str(),
                    a.state.as_str(),
                    a.task_id.as_ref().map(|t| t.as_str().to_string()),
                    a.progress,
                    a.detail,
                    a.last_ts,
                ],
            )?;
        }
        for ap in board.approvals.values() {
            tx.execute(
                "INSERT INTO approvals(id, run_id, title, risk, task_id, created_at, decision)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET decision = excluded.decision",
                params![
                    ap.id.as_str(),
                    run.as_str(),
                    ap.title,
                    format!("{:?}", ap.risk).to_lowercase(),
                    ap.task_id.as_ref().map(|t| t.as_str().to_string()),
                    ap.created_at,
                    ap.decision.map(|d| format!("{d:?}").to_lowercase()),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// 只读探查：某 run 里某个任务的完整派活-打回-完成链路。
/// demo 用它证明"一条 SQL 就能回放单个任务的一生"。
pub fn task_trail(
    store: &SqliteStore,
    run: &RunId,
    task: &TaskId,
) -> Result<Vec<String>, StoreError> {
    store.query_list(
        &format!(
            "SELECT seq || ' ' || type || COALESCE(' #' || attempt, '') || COALESCE(' ' || score, '')
             FROM v_run_timeline
             WHERE run_id = '{}' AND task_id = '{}'
             ORDER BY seq",
            run.as_str().replace('\'', "''"),
            task.as_str().replace('\'', "''"),
        ),
        |r| r.get::<_, String>(0),
    )
}

/// 事实写入口的唯一实现：判重、插入、审计、全文索引都在这里。
/// `scope_ref` 决定这条事实属于谁：`user:owner` 全局，`project:main` 只属于 main 项目。
#[allow(clippy::too_many_arguments)]
fn insert_fact(
    conn: &Connection,
    id: &str,
    kind: &str,
    body: &str,
    pinned: bool,
    run: Option<&RunId>,
    at: i64,
    scope_ref: &str,
) -> Result<LessonSave, StoreError> {
    // 事实层只收三类：环境、项目、偏好。偏好是"这个人怎么做事"，
    // 和环境的区别在于它约束的是行为而不是路径 —— 导入别的 agent 的档案时
    // 必须能和路径、项目名分开，否则「不要 Docker」会跟「Docker 装在 C 盘」混作一类。
    if kind != "env" && kind != "project" && kind != "preference" {
        return Ok(LessonSave { duplicated: false });
    }
    let body = normalize_lesson(body);
    if body.is_empty() {
        return Ok(LessonSave { duplicated: false });
    }
    let short: String = body.chars().take(120).collect();
    let scope = if scope_ref.starts_with("project:") {
        "project"
    } else if scope_ref.starts_with("agent:") {
        "agent"
    } else {
        "user"
    };

    // 判重只看同一 scope 下的同 kind 事实：跨项目的同名文件不算重复。
    let existing: Option<String> = {
        let mut stmt = conn.prepare(
            "SELECT id, body FROM memories
             WHERE kind = ?1 AND scope_ref = ?2 AND status != 'archived'",
        )?;
        let it = stmt.query_map(params![kind, scope_ref], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let rows: Vec<(String, String)> = it.collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .find(|(_, old)| old == &body || super::lessons_similar(&body, old))
            .map(|(id, _)| id)
    };
    if let Some(old_id) = existing {
        conn.execute(
            "UPDATE memories SET created_at = ?2, source_run_id = ?3 WHERE id = ?1",
            params![old_id, at, run.map(|r| r.as_str())],
        )?;
        return Ok(LessonSave { duplicated: true });
    }

    let status = if pinned { "pinned" } else { "active" };
    conn.execute(
        "INSERT INTO memories
           (id, kind, scope, scope_ref, title, body, summary, salience, confidence,
            hits, status, source_run_id, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0.5, 0.8,
                 0, ?8, ?9, ?10)",
        params![
            id,
            kind,
            scope,
            scope_ref,
            short,
            body,
            short,
            status,
            run.map(|r| r.as_str()),
            at
        ],
    )?;
    conn.execute(
        "INSERT INTO memory_edits (memory_id, op, old_body, new_body, reason, actor, run_id, ts)
         VALUES (?1, 'add', NULL, ?2, ?3, 'agent', ?4, ?5)",
        params![id, body, "新增事实", run.map(|r| r.as_str()), at],
    )?;
    conn.execute("DELETE FROM memories_fts WHERE memory_id = ?1", params![id])?;
    conn.execute(
        "INSERT INTO memories_fts (memory_id, search_text) VALUES (?1, ?2)",
        params![id, bigram_index(&body)],
    )?;
    Ok(LessonSave { duplicated: false })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::entity::{AgentId, AgentState, Task, TaskResult};
    use crate::domain::event::{AgentStatusPayload, TaskCompletedPayload, TaskCreatedPayload};

    fn mk_event(seq: u64, body: EventBody) -> Event {
        Event {
            id: EventId::new(),
            seq,
            ts: 1_763_000_000_000 + seq as i64,
            origin: "agent:planner".into(),
            target: None,
            correlation: RunId::from_raw("run_1"),
            causation: None,
            v: PROTOCOL_VERSION,
            body,
        }
    }

    fn status() -> EventBody {
        EventBody::AgentStatus(AgentStatusPayload {
            agent_id: AgentId::from_raw("agent:a"),
            state: AgentState::Thinking,
            previous: None,
            task_id: None,
            progress: None,
            detail: Some("思考中".into()),
        })
    }

    #[test]
    fn restart_marks_orphan_runs_and_tasks_as_terminal() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.begin_run(&RunId::from_raw("run_orphan"), "写长文", 100, None)
            .unwrap();
        s.conn
            .execute(
                "INSERT INTO tasks(id, run_id, title, state, attempts, progress, updated_at)
                 VALUES ('t_orphan', 'run_orphan', '写长文', 'dispatched', 1, 0.3, 100)",
                [],
            )
            .unwrap();

        let mut restored = SqliteStore::init(s.conn).unwrap();
        restored.recover_orphan_runs(200).unwrap();

        let (status, ended, summary): (String, Option<i64>, String) = restored
            .conn
            .query_row(
                "SELECT status, ended_at, summary FROM runs WHERE id = 'run_orphan'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "interrupted");
        assert_eq!(ended, Some(200));
        assert!(summary.contains("服务重启"), "要写清为什么停了：{summary}");

        let task_state: String = restored
            .conn
            .query_row("SELECT state FROM tasks WHERE id = 't_orphan'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(task_state, "failed", "重启后任务也不能永远停在 dispatched");
    }

    #[test]
    fn branch_session_keeps_a_pointer_and_truncates_parent_at_run() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.ensure_session_in("ses_parent", "原会话", "main", 1)
            .unwrap();
        for (i, run) in ["run_a", "run_b", "run_c"].iter().enumerate() {
            s.begin_run(
                &RunId::from_raw(*run),
                &format!("第 {i} 轮"),
                100 + i as i64,
                Some("ses_parent"),
            )
            .unwrap();
        }

        s.ensure_session_branch("ses_child", "分支", "main", 200, "ses_parent", "run_b")
            .unwrap();

        let origin = s.session_origin("ses_child").unwrap().unwrap();
        assert_eq!(origin.parent_session_id.as_deref(), Some("ses_parent"));
        assert_eq!(origin.branch_from_run_id.as_deref(), Some("run_b"));

        // 分叉点之前的父会话历史可读；分叉点之后的不该被带进新会话。
        let until = s.turns_until("ses_parent", "run_b", 20).unwrap();
        assert_eq!(until.len(), 2, "只取到 run_b 为止");
        assert_eq!(until[0].run_id, "run_a");
        assert_eq!(until[1].run_id, "run_b");
        assert!(s
            .turns_until("ses_parent", "run_missing", 20)
            .unwrap()
            .is_empty());

        // 列表里能看见分叉来源，前端才画得出树/标记。
        let rows = s.sessions(10).unwrap();
        let child = rows.iter().find(|r| r.id == "ses_child").unwrap();
        assert_eq!(child.parent_session_id.as_deref(), Some("ses_parent"));
        assert_eq!(child.branch_from_run_id.as_deref(), Some("run_b"));
    }

    #[test]
    fn adoption_stats_only_counts_rows_that_were_actually_observed() {
        // 落 3 条有观测的召回 + 1 条没观测（adopted 保持 NULL）。
        let mut s = SqliteStore::open_memory().unwrap();
        let runs: Vec<RunId> = (0..4)
            .map(|i| RunId::from_raw(&format!("run_{i}")))
            .collect();
        for (i, run) in runs.iter().enumerate() {
            let id = if i < 3 { "l1" } else { "l2" };
            s.log_lesson_recalls(
                run,
                &[crate::store::RecallLogEntry {
                    lesson_id: id.into(),
                    score: 0.3,
                    injected: true,
                    reason: "ranked",
                }],
                1,
            )
            .unwrap();
        }
        s.mark_recall_adopted(&runs[0], "l1", true).unwrap();
        s.mark_recall_adopted(&runs[1], "l1", false).unwrap();
        s.mark_recall_adopted(&runs[2], "l1", true).unwrap();
        let stats = s.adoption_stats().unwrap();
        assert_eq!(
            stats.get("l1"),
            Some(&crate::core::lessons::AdoptionStat { used: 2, unused: 1 })
        );
        assert!(!stats.contains_key("l2"), "NULL 观测不能算成没用上");
    }

    #[test]
    fn place_observations_accumulate_until_threshold() {
        // 一次 IP 漂移不该变成"常住地"；攒够次数才出现在 ready 列表里，
        // 提升过一次之后不再重复出现（否则每轮都会新写一条同义事实）。
        let mut s = SqliteStore::open_memory().unwrap();
        assert_eq!(s.record_place("上海", "广东", "中国", 1).unwrap(), 1);
        assert_eq!(s.record_place("上海", "广东", "中国", 2).unwrap(), 2);
        assert!(s.places_ready(3, 3).unwrap().is_empty(), "两次还没到阈值");

        assert_eq!(s.record_place("上海", "", "", 3).unwrap(), 3);
        let ready = s.places_ready(3, 3).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].city, "上海");
        assert_eq!(ready[0].hits, 3);
        assert_eq!(ready[0].region, "广东", "空字段不该覆盖已有的省份");

        s.mark_place_promoted("上海").unwrap();
        assert!(
            s.places_ready(3, 3).unwrap().is_empty(),
            "提升过的不该再出现"
        );
    }

    #[test]
    fn stale_sessions_skip_the_ones_already_archived() {
        // 自动归档靠这一条守：归档过一次就要留戳，否则"14 天没活动"每天都会
        // 再命中一次，vault 里一天多一份同样的归档。
        let mut s = SqliteStore::open_memory().unwrap();
        s.ensure_session("ses_old", "旧会话", 1_000).unwrap();
        s.ensure_session("ses_new", "新会话", 9_000).unwrap();
        let stale = s.stale_sessions(5_000, 10).unwrap();
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert_eq!(stale[0].id, "ses_old");

        s.mark_session_archived("ses_old", 10_000).unwrap();
        let again = s.stale_sessions(5_000, 10).unwrap();
        assert!(again.is_empty(), "已归档的会话不该再被扫出来：{again:?}");
    }

    #[test]
    fn empty_session_gets_its_title_from_the_first_message() {
        // UI 新建会话时标题是空的，第一句话到了才补；用户自己命名的标题不能被覆盖。
        let mut s = SqliteStore::open_memory().unwrap();
        s.ensure_session("ses_new", "", 1_000).unwrap();
        s.ensure_session("ses_named", "我起的名字", 1_000).unwrap();

        s.ensure_session("ses_new", "帮我查明天天气", 2_000)
            .unwrap();
        s.ensure_session("ses_named", "另一句话", 2_000).unwrap();

        let list = s.sessions(10).unwrap();
        let by_id = |id: &str| list.iter().find(|x| x.id == id).unwrap().title.clone();
        assert_eq!(by_id("ses_new"), "帮我查明天天气");
        assert_eq!(by_id("ses_named"), "我起的名字");
    }

    #[test]
    fn round_trip_preserves_event_exactly() {
        let mut s = SqliteStore::open_memory().unwrap();
        let e = mk_event(1, status());
        s.append(&e).unwrap();
        let back = s.events_of(&RunId::from_raw("run_1")).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(back[0], e, "落库再读出必须一模一样，否则回放会漂");
    }

    #[test]
    fn duplicate_seq_is_rejected_by_unique_index() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.append(&mk_event(1, status())).unwrap();
        assert!(
            s.append(&mk_event(1, status())).is_err(),
            "重复 seq 必须被唯一索引拦下"
        );
    }

    #[test]
    fn update_is_blocked_by_trigger() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.append(&mk_event(1, status())).unwrap();
        let r = s
            .conn
            .execute("UPDATE events SET type = 'hacked' WHERE seq = 1", []);
        assert!(r.is_err(), "改历史必须被触发器拒绝");
    }

    #[test]
    fn timeline_view_exposes_task_and_attempt() {
        let mut s = SqliteStore::open_memory().unwrap();
        let mut t = Task::new(&RunId::from_raw("run_1"), "取证", "查数据", 1000);
        t.id = crate::domain::ids::TaskId::from_raw("t_1");
        s.append(&mk_event(
            1,
            EventBody::TaskCreated(TaskCreatedPayload {
                task: t,
                rationale: None,
            }),
        ))
        .unwrap();

        let row = s
            .query_one(
                "SELECT task_id, type FROM v_run_timeline WHERE run_id = 'run_1' AND seq = 1",
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .unwrap();
        assert_eq!(row, Some(("t_1".to_string(), "task.created".to_string())));
    }

    #[test]
    fn run_ownership_and_hidden_ancestors_are_visible_to_replay_guards() {
        let s = SqliteStore::open_memory().unwrap();
        s.conn
            .execute(
                "INSERT INTO sessions(id,title,created_at,updated_at) VALUES ('ses_a','主会话',1,2)",
                [],
            )
            .unwrap();
        s.conn
            .execute(
                "INSERT INTO runs(id,session_id,user_input,started_at,hidden_at) \
                 VALUES ('run_hidden','ses_a','删掉的旧轮',1000,1500)",
                [],
            )
            .unwrap();
        s.conn
            .execute(
                "INSERT INTO runs(id,session_id,user_input,started_at) \
                 VALUES ('run_a','ses_a','现在这一轮',2000)",
                [],
            )
            .unwrap();
        assert_eq!(s.session_of_run("run_a"), Some("ses_a".to_string()));
        assert_eq!(s.session_of_run("missing"), None);
        let between = s.runs_between(0, 3000, 10).unwrap();
        assert_eq!(between.len(), 1, "{between:?}");
        assert_eq!(between[0].run_id, "run_a");
        // 分支读父会话历史时只该看到分叉点本身，用户已删的轮次不能复活。
        let rows = s.turns_until("ses_a", "run_a", 10).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].run_id, "run_a");
    }

    #[test]
    fn max_seq_reads_watermark() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.append(&mk_event(1, status())).unwrap();
        s.append(&mk_event(2, status())).unwrap();
        assert_eq!(s.max_seq(&RunId::from_raw("run_1")).unwrap(), 2);
    }

    /* ---------- 会话 ---------- */

    #[test]
    fn workbench_aggregates_runs_tasks_and_tokens() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.ensure_session("ses_1", "主会话", 100).unwrap();
        s.begin_run(&RunId::from_raw("run_1"), "你好", 100, Some("ses_1"))
            .unwrap();
        s.finish_run(&RunId::from_raw("run_1"), "已完成", 0.25)
            .unwrap();

        let mut result = TaskResult::new("交付");
        result.tokens_in = Some(120);
        result.tokens_out = Some(30);
        result.cache_hit_tokens = Some(40);
        s.append(&mk_event(
            1,
            EventBody::TaskCompleted(TaskCompletedPayload {
                task_id: TaskId::from_raw("task_1"),
                result,
                duration_ms: 1000,
                score: None,
            }),
        ))
        .unwrap();

        let w = s.workbench("main").unwrap();
        assert_eq!(w.sessions_total, 1);
        assert_eq!(w.runs_total, 1);
        assert_eq!(w.runs_done, 1);
        assert_eq!(w.tasks_done, 1);
        assert_eq!(w.tokens_in, 120);
        assert_eq!(w.tokens_out, 30);
        assert_eq!(w.cache_hit_tokens, Some(40));
        assert_eq!(w.cache_reported_tasks, 1);
        assert_eq!(w.recent.len(), 1);
        assert_eq!(w.recent[0].tokens_in, 120);
        assert_eq!(w.cost_usd, 0.25);
    }

    #[test]
    fn old_database_without_session_column_still_opens() {
        // 真实场景：升级前建的库，runs 里没有 session_id。
        // 如果不先迁移再建 schema，启动就会因为索引引用了不存在的列而直接失败
        let dir = std::env::temp_dir().join(format!("harness-mig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.db");
        let _ = std::fs::remove_file(&path);
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE runs (id TEXT PRIMARY KEY, user_input TEXT NOT NULL DEFAULT '',
                   started_at INTEGER NOT NULL, ended_at INTEGER,
                   status TEXT NOT NULL DEFAULT 'running', cost_usd REAL NOT NULL DEFAULT 0,
                   summary TEXT);
                 INSERT INTO runs(id, user_input, started_at) VALUES ('run_old', '旧的一轮', 1);",
            )
            .unwrap();
        }

        let s = SqliteStore::open(&path).expect("老库必须能打开");
        let n: i64 = s
            .query_one(
                "SELECT COUNT(*) FROM pragma_table_info('runs') WHERE name = 'session_id'",
                |r| r.get(0),
            )
            .unwrap()
            .unwrap();
        assert_eq!(n, 1, "迁移应补上 session_id 列");
        // 老数据要还在，且 session_id 为空（不猜它属于哪个会话）
        let row = s
            .query_one(
                "SELECT user_input, session_id FROM runs WHERE id = 'run_old'",
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .unwrap()
            .unwrap();
        assert_eq!(row, ("旧的一轮".to_string(), None));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn turns_of_returns_the_latest_n_in_chronological_order() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.ensure_session("ses_1", "第一句", 100).unwrap();
        for (i, input) in ["第一轮", "第二轮", "第三轮", "第四轮"].iter().enumerate() {
            let run = RunId::from_raw(format!("run_{i}"));
            s.begin_run(&run, input, 100 + i as i64, Some("ses_1"))
                .unwrap();
            s.finish_run(&run, &format!("{input}的结论"), 0.0).unwrap();
        }

        let turns = s.turns_of("ses_1", 2).unwrap();
        assert_eq!(turns.len(), 2);
        // 取的是**最近两轮**，且按时间正序给出去（planner 直接拼进 prompt）
        assert_eq!(turns[0].input, "第三轮", "不能取成最老的两轮：{turns:?}");
        assert_eq!(turns[1].input, "第四轮");
        assert_eq!(turns[1].summary, "第四轮的结论");

        let all = s.turns_of("ses_1", 10).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0].input, "第一轮");

        let sessions = s.sessions(10).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].runs, 4, "轮数应等于该会话里的 run 数");
        assert_eq!(sessions[0].title, "第一句");

        assert_eq!(s.runs_of("ses_1").unwrap().len(), 4);
    }

    #[test]
    fn hidden_run_stays_out_of_turns_and_history() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.ensure_session("ses_h", "删掉的对话", 100).unwrap();
        for i in 0..3 {
            let run = RunId::from_raw(format!("run_h{i}"));
            s.begin_run(&run, &format!("第{i}轮"), 100 + i, Some("ses_h"))
                .unwrap();
            s.finish_run(&run, "回答", 0.0).unwrap();
        }
        assert_eq!(s.turns_of("ses_h", 10).unwrap().len(), 3);
        assert!(s.hide_run("run_h1").unwrap());
        assert!(!s.hide_run("run_h1").unwrap(), "重复删应该返回 false");

        let turns = s.turns_of("ses_h", 10).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].input, "第0轮");
        assert_eq!(turns[1].input, "第2轮");
        assert_eq!(
            s.runs_of("ses_h").unwrap(),
            vec!["run_h0".to_string(), "run_h2".to_string()]
        );
    }

    #[test]
    fn truncate_from_run_keeps_only_prefix() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.ensure_session("ses_t", "编辑重发", 100).unwrap();
        for i in 0..4 {
            let run = RunId::from_raw(format!("run_t{i}"));
            s.begin_run(&run, &format!("第{i}轮"), 100 + i, Some("ses_t"))
                .unwrap();
            s.finish_run(&run, "回答", 0.0).unwrap();
        }
        // 从第 1 轮开始截断：第 1/2/3 轮全藏，只留第 0 轮
        let n = s.hide_runs_from("ses_t", "run_t1").unwrap();
        assert_eq!(n, 3, "应该一次把 1 之后的全部藏掉");
        let turns = s.turns_of("ses_t", 10).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].input, "第0轮");
        // 再从第 0 轮截断：它自己也藏掉，等于清空这段对话
        assert_eq!(s.hide_runs_from("ses_t", "run_t0").unwrap(), 1);
        assert!(s.turns_of("ses_t", 10).unwrap().is_empty());
    }

    #[test]
    fn recall_log_round_trips_per_run() {
        let mut s = SqliteStore::open_memory().unwrap();
        let run = RunId::from_raw("run_rec");
        s.save_lesson("mem_1", &run, "周报要写进度百分比", 1000)
            .unwrap();
        s.save_lesson("mem_2", &run, "图表库版本要先核对", 2000)
            .unwrap();

        let entries = vec![
            RecallLogEntry {
                lesson_id: "mem_2".into(),
                score: 0.42,
                injected: true,
                reason: "ranked",
            },
            RecallLogEntry {
                lesson_id: "mem_1".into(),
                score: 0.07,
                injected: false,
                reason: "ranked",
            },
        ];
        s.log_lesson_recalls(&run, &entries, 3000).unwrap();

        // 往返逐字段一致 —— 这是对账单，漂一个分数就白记了
        assert_eq!(s.recalls_of_run(&run).unwrap(), entries);
        assert!(s
            .recalls_of_run(&RunId::from_raw("run_none"))
            .unwrap()
            .is_empty());

        // 只读视图：新 → 旧，且 JOIN 出经验正文（看"它为什么没被注入"不用二次查库）
        let views = s.recent_lesson_recalls(10).unwrap();
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].lesson_id, "mem_1");
        assert_eq!(views[0].body, "周报要写进度百分比");
        assert!(views[1].injected && !views[0].injected);
    }

    #[test]
    fn adopted_signal_is_three_state_and_true_wins() {
        // 三态是这套信号的全部意义：NULL = 没观测到，不是"没用上"。
        // 若把 NULL 当 0 参与调权重，一条还没被任何验收碰过的经验会被判死。
        let mut s = SqliteStore::open_memory().unwrap();
        let run = RunId::from_raw("run_adopt");
        s.save_lesson("mem_1", &run, "周报要写进度百分比", 1000)
            .unwrap();
        s.save_lesson("mem_2", &run, "图表库版本要先核对", 2000)
            .unwrap();
        let entries = vec![
            RecallLogEntry {
                lesson_id: "mem_2".into(),
                score: 0.42,
                injected: true,
                reason: "ranked",
            },
            RecallLogEntry {
                lesson_id: "mem_1".into(),
                score: 0.07,
                injected: false,
                reason: "ranked",
            },
        ];
        s.log_lesson_recalls(&run, &entries, 3000).unwrap();

        let before = s.recent_lesson_recalls(10).unwrap();
        assert!(
            before.iter().all(|v| v.adopted.is_none()),
            "刚落的账必须是未观测"
        );

        s.mark_recall_adopted(&run, "mem_2", true).unwrap();
        s.mark_recall_adopted(&run, "mem_1", false).unwrap();
        let after = s.recent_lesson_recalls(10).unwrap();
        // 新 → 旧：mem_1 在前
        assert_eq!(after[0].adopted, Some(false));
        assert_eq!(after[1].adopted, Some(true));

        // 后到的 false 不许抹掉已经观测到的 true（一条任务说没用上 ≠ 全轮没用上）
        s.mark_recall_adopted(&run, "mem_2", false).unwrap();
        let views = s.recent_lesson_recalls(10).unwrap();
        assert_eq!(views[1].adopted, Some(true), "true 必须保住");

        // 名单外的 id（模型编出来的）不该改到任何行
        s.mark_recall_adopted(&run, "mem_999", true).unwrap();
        assert_eq!(s.recent_lesson_recalls(10).unwrap().len(), 2);
    }

    #[test]
    fn runs_without_session_do_not_pollute_session_lists() {
        // 老数据/一次性 run 的 session_id 是 NULL，不能被算进任何会话
        let mut s = SqliteStore::open_memory().unwrap();
        s.begin_run(&RunId::from_raw("run_solo"), "单次任务", 1, None)
            .unwrap();
        s.ensure_session("ses_1", "t", 2).unwrap();
        assert!(s.turns_of("ses_1", 10).unwrap().is_empty());
        let sessions = s.sessions(10).unwrap();
        assert_eq!(sessions[0].runs, 0, "空会话不该把单次 run 算进来");
    }

    #[test]
    fn lessons_are_returned_oldest_first_and_capped() {
        let mut s = SqliteStore::open_memory().unwrap();
        for i in 1..=5 {
            s.save_lesson(
                &format!("mem_{i}"),
                &RunId::from_raw(&format!("run_{i}")),
                &format!("第 {i} 条经验"),
                i as i64 * 1000,
            )
            .unwrap();
        }
        let got = s.recent_lessons(3).unwrap();
        assert_eq!(
            got,
            vec!["第 3 条经验", "第 4 条经验", "第 5 条经验"],
            "要的是最近三条，而且必须旧 → 新：{got:?}"
        );
    }

    #[test]
    fn duplicate_lessons_refresh_the_old_row_instead_of_duplicating() {
        let mut s = SqliteStore::open_memory().unwrap();
        let body = "「整理简报」这一轮：最后被采纳的是：按季度分组。";
        let first = s
            .save_lesson("mem_a", &RunId::from_raw("run_1"), body, 1000)
            .unwrap();
        assert!(!first.duplicated);

        // 同一句话（哪怕首尾多了一堆空白）再来一遍：不写新行，只刷新旧条
        let second = s
            .save_lesson(
                "mem_b",
                &RunId::from_raw("run_2"),
                &format!("  {body}  "),
                2000,
            )
            .unwrap();
        assert!(second.duplicated, "规范化后相同的经验应被判重");

        let got = s.recent_lessons(10).unwrap();
        assert_eq!(
            got,
            vec![body],
            "只该有一条，且存的是规范化后的文本：{got:?}"
        );
    }

    #[test]
    fn mark_hit_updates_hits_salience_and_last_hit() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.save_lesson(
            "mem_1",
            &RunId::from_raw("run_1"),
            "周报要写进度百分比",
            1000,
        )
        .unwrap();
        s.save_lesson(
            "mem_2",
            &RunId::from_raw("run_1"),
            "图表库要先核对版本",
            2000,
        )
        .unwrap();

        // 只有 mem_1 被注入 → 只有它涨 salience
        s.mark_lessons_hit(&["mem_1"], 3000).unwrap();
        let rows = s.recent_lesson_rows(10).unwrap();
        let hit = rows.iter().find(|r| r.id == "mem_1").unwrap();
        let untouched = rows.iter().find(|r| r.id == "mem_2").unwrap();
        assert!(
            (hit.salience - 0.625).abs() < 1e-9,
            "0.5 + (1-0.5)*0.25 应该 = 0.625，实际 {}",
            hit.salience
        );
        assert!(
            (untouched.salience - 0.5).abs() < 1e-9,
            "没被注入的不该动：{}",
            untouched.salience
        );

        // hits / last_hit_at 落在库列里（直查，绕过视图）
        let (hits, last_hit): (i64, i64) = s
            .conn
            .query_row(
                "SELECT hits, last_hit_at FROM memories WHERE id = 'mem_1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((hits, last_hit), (1, 3000));

        // 再命中一次：增量递减（0.625 → 0.71875），饱和逼近 1 而不是线性累加
        s.mark_lessons_hit(&["mem_1"], 4000).unwrap();
        let rows = s.recent_lesson_rows(10).unwrap();
        let hit = rows.iter().find(|r| r.id == "mem_1").unwrap();
        assert!(
            (hit.salience - 0.71875).abs() < 1e-9,
            "第二次命中应走到 0.71875，实际 {}",
            hit.salience
        );

        // 不存在的 id 静默跳过 —— 记账不该因为对不上账而报错
        s.mark_lessons_hit(&["mem_gone"], 5000).unwrap();
    }

    /// 记忆按项目桶隔离；技能是全局目录，所有项目看到同一份。
    /// 判重也按全局：同一个打法不应该在每个项目里各长一条。
    #[test]
    fn memories_are_project_scoped_but_skills_are_global() {
        let mut s = SqliteStore::open_memory().unwrap();
        let run = RunId::from_raw("run_bucket");

        s.save_lesson_in("proj_a", "l_a", &run, "A 项目做法", 1000)
            .unwrap();
        s.save_lesson_in("proj_b", "l_b", &run, "B 项目做法", 1100)
            .unwrap();
        s.save_lesson_in("main", "l_main", &run, "公共踩坑", 1200)
            .unwrap();
        // A 看见 A + main，不看见 B；B 对称
        let a = s.recent_lesson_rows_in("proj_a", 10).unwrap();
        let b = s.recent_lesson_rows_in("proj_b", 10).unwrap();
        assert!(a.iter().any(|r| r.id == "l_a"));
        assert!(a.iter().any(|r| r.id == "l_main"));
        assert!(!a.iter().any(|r| r.id == "l_b"));
        assert!(b.iter().any(|r| r.id == "l_b"));
        assert!(!b.iter().any(|r| r.id == "l_a"));

        s.save_skill_in("proj_a", "sk_a", &run, "A 技能", "正文", "摘要", 2000)
            .unwrap();
        assert!(s.set_memory_status("skill", "sk_a", "active").unwrap());
        // 技能是全局目录：A 项目沉淀的，B/main 也能读到（但由各项目决定是否启用）
        assert_eq!(s.recall_skills_in("proj_a", 10).unwrap().len(), 1);
        assert_eq!(s.recall_skills_in("proj_b", 10).unwrap().len(), 1);
        assert_eq!(s.recall_skills_in("main", 10).unwrap().len(), 1);

        // 同一个 title 是全局判重：B 不能把 A 的技能再复制一条
        let dup = s
            .save_skill_in("proj_b", "sk_b", &run, "A 技能", "正文", "摘要", 2100)
            .unwrap();
        assert!(dup.duplicated, "技能判重必须全局，不能跨项目重复长");
        assert_eq!(s.recent_skills_in("proj_b", 10).unwrap().len(), 1);
    }

    #[test]
    fn skills_persist_dedup_by_title_and_stay_out_of_the_lesson_pool() {
        let mut s = SqliteStore::open_memory().unwrap();
        let run = RunId::from_raw("run_s");
        let title = "写周报前先看上周的周报结构…（3 条同主题经验）";
        let saved = s
            .save_skill(
                "sk_1",
                &run,
                title,
                "【技能】以下 3 条经验是同一类做法…",
                "写周报前先看上周的周报结构",
                5000,
            )
            .unwrap();
        assert!(!saved.duplicated);

        // 同簇再被扫到 → title 相同 → 判重，不落第二行
        let again = s
            .save_skill(
                "sk_2",
                &run,
                title,
                "另一份正文",
                "写周报前先看上周的周报结构",
                6000,
            )
            .unwrap();
        assert!(
            again.duplicated,
            "同 title 技能必须判重，否则面板每次 run 亮一次"
        );

        let skills = s.recent_skills(10).unwrap();
        assert_eq!(skills.len(), 1, "{skills:?}");
        assert_eq!(skills[0].id, "sk_1");
        assert!(skills[0].body.contains("3 条经验"));
        assert_eq!(skills[0].hits, 0);

        // kind 隔离是双向的：技能不混进经验池（否则会被注入 prompt），
        // 经验也不会被技能查询读到
        s.save_lesson("mem_1", &run, "一条普通经验", 7000).unwrap();
        assert_eq!(s.recent_lesson_rows(16).unwrap().len(), 1);
        assert_eq!(s.recent_skills(10).unwrap().len(), 1);
    }

    /// A2：技能先落草稿 —— 能看见、能审、**但不抢注入位**；上线后才进召回。
    #[test]
    fn skill_draft_is_visible_but_not_recalled_until_promoted() {
        let mut s = SqliteStore::open_memory().unwrap();
        let run = RunId::from_raw("run_d");
        s.save_skill(
            "sk_d",
            &run,
            "先读再写…（3 条同主题经验）",
            "【技能】…",
            "先读再写",
            1000,
        )
        .unwrap();

        // 面板看得到（人得能审阅），召回看不到（prompt 预算不给未验证打法）
        assert_eq!(s.recent_skills(10).unwrap().len(), 1);
        assert!(s.recall_skills(10).unwrap().is_empty(), "草稿不该进召回");
        assert_eq!(
            s.memory_statuses("skill")
                .unwrap()
                .get("sk_d")
                .map(String::as_str),
            Some("draft")
        );

        // 上线：从下一轮起参加竞争
        assert!(s.set_memory_status("skill", "sk_d", "active").unwrap());
        assert_eq!(s.recall_skills(10).unwrap().len(), 1);
        // 重复上线是幂等的，不能在流水里造出一条假迁移
        assert!(s.set_memory_status("skill", "sk_d", "active").unwrap());

        // 退回草稿：历史保留，但立刻停止召回（不是删除）
        assert!(s.set_memory_status("skill", "sk_d", "draft").unwrap());
        assert!(s.recall_skills(10).unwrap().is_empty());
        assert_eq!(s.recent_skills(10).unwrap().len(), 1);

        // 状态迁移必须留痕：draft→active、active→draft 各一条
        let edits: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM memory_status_edits WHERE memory_id = 'sk_d'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(edits, 2, "技能上下线没有写流水，版本护栏就是空的");

        // 非法状态/不存在的 id 必须返回 false，不能假装改成功
        assert!(!s.set_memory_status("skill", "sk_d", "deleted").unwrap());
        assert!(!s.set_memory_status("skill", "sk_gone", "active").unwrap());

        // kind 必须对上：拿经验 id 走技能端点不能把它藏起来
        s.save_lesson("mem_lesson", &run, "一条普通经验", 2000)
            .unwrap();
        assert!(!s.set_memory_status("skill", "mem_lesson", "draft").unwrap());
        assert_eq!(s.recent_lesson_rows(16).unwrap().len(), 1);
        assert_eq!(s.recent_skills(10).unwrap()[0].id, "sk_d");
    }

    /// 技能与经验对称吃正负反馈（第十四批）：技能被注入一次涨 salience、
    /// 打回轮跌 salience —— 否则技能会变成只涨不跌的第二套特权阶层。
    #[test]
    fn skills_get_symmetric_feedback_on_salience() {
        let mut s = SqliteStore::open_memory().unwrap();
        let run = RunId::from_raw("run_f");
        s.save_skill(
            "sk_1",
            &run,
            "写周报…（3 条同主题经验）",
            "【技能】…",
            "写周报前先看上周的周报结构",
            1000,
        )
        .unwrap();

        // 被注入 → 涨：0.5 → 0.625（与经验同一公式），hits 记账
        s.mark_lessons_hit(&["sk_1"], 2000).unwrap();
        let sk = &s.recent_skills(10).unwrap()[0];
        assert!((sk.salience - 0.625).abs() < 1e-9, "实际 {}", sk.salience);
        assert_eq!(sk.hits, 1);

        // 打回轮 → 跌：0.625 * 0.75 = 0.46875，hits 是历史事实不动
        s.demote_lessons(&["sk_1"], 0.75, 3000).unwrap();
        let sk = &s.recent_skills(10).unwrap()[0];
        assert!((sk.salience - 0.46875).abs() < 1e-9, "实际 {}", sk.salience);
        assert_eq!(sk.hits, 1, "跌只动权重，不动命中史");

        // summary / salience 往返一致（recent_skills 是召回侧唯一数据源）
        assert_eq!(sk.summary, "写周报前先看上周的周报结构");
    }

    /// L3 反思的执行动作：归档出池 = 不再进注入/召回/聚类，但行保留可审计。
    #[test]
    fn archived_dormant_lessons_leave_the_pool_but_keep_the_row() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.save_lesson(
            "mem_old",
            &RunId::from_raw("run_1"),
            "四十天前的老经验",
            1000,
        )
        .unwrap();
        s.save_lesson(
            "mem_new",
            &RunId::from_raw("run_1"),
            "昨天刚记的新经验",
            2000,
        )
        .unwrap();

        s.archive_lessons(&["mem_old", "mem_gone"]).unwrap();

        let rows = s.recent_lesson_rows(10).unwrap();
        assert_eq!(
            rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["mem_new"],
            "休眠条目出池：{rows:?}"
        );
        // 行保留：审计还能看到它为什么被清出去
        let (status, body): (String, String) = s
            .conn
            .query_row(
                "SELECT status, body FROM memories WHERE id = 'mem_old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (status.as_str(), body.as_str()),
            ("archived", "四十天前的老经验")
        );
        // 重复归档静默幂等
        s.archive_lessons(&["mem_old"]).unwrap();
    }

    #[test]
    fn demote_lowers_salience_but_keeps_hits_history() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.save_lesson("mem_1", &RunId::from_raw("run_1"), "先查来源再下结论", 1000)
            .unwrap();
        s.save_lesson(
            "mem_2",
            &RunId::from_raw("run_1"),
            "图表库要先核对版本",
            2000,
        )
        .unwrap();

        // 先涨一次：0.5 → 0.625
        s.mark_lessons_hit(&["mem_1"], 3000).unwrap();

        // 这轮跑砸了 → 只有被注入的 mem_1 跌，且 hits / last_hit_at 保持原样
        s.demote_lessons(&["mem_1"], 0.75, 4000).unwrap();
        let rows = s.recent_lesson_rows(10).unwrap();
        let hit = rows.iter().find(|r| r.id == "mem_1").unwrap();
        let untouched = rows.iter().find(|r| r.id == "mem_2").unwrap();
        assert!(
            (hit.salience - 0.46875).abs() < 1e-9,
            "0.625 * 0.75 应该 = 0.46875，实际 {}",
            hit.salience
        );
        assert!(
            (untouched.salience - 0.5).abs() < 1e-9,
            "没被注入的不该跟着跌：{}",
            untouched.salience
        );
        let (hits, last_hit): (i64, i64) = s
            .conn
            .query_row(
                "SELECT hits, last_hit_at FROM memories WHERE id = 'mem_1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((hits, last_hit), (1, 3000), "跌只动权重，不动命中史");

        // 渐近 0 永远不到 0 —— 连跌四次的低权重经验仍在池子里，只是排位往后挪
        for _ in 0..4 {
            s.demote_lessons(&["mem_1"], 0.75, 5000).unwrap();
        }
        let rows = s.recent_lesson_rows(10).unwrap();
        let hit = rows.iter().find(|r| r.id == "mem_1").unwrap();
        assert!(
            hit.salience > 0.0 && hit.salience < 0.15,
            "实际 {}",
            hit.salience
        );

        // factor 被钳到 [0,1]：离谱参数既不能变成涨幅、也不能一步砸穿到 0
        s.save_lesson("mem_3", &RunId::from_raw("run_x"), "钳制测试经验", 8000)
            .unwrap();
        s.demote_lessons(&["mem_3"], 42.0, 9000).unwrap();
        let rows = s.recent_lesson_rows(10).unwrap();
        let clamped = rows.iter().find(|r| r.id == "mem_3").unwrap();
        assert!(
            (clamped.salience - 0.5).abs() < 1e-9,
            "factor=42 钳到 1.0 → 不变：{}",
            clamped.salience
        );
        s.demote_lessons(&["mem_3"], -1.0, 9500).unwrap();
        let rows = s.recent_lesson_rows(10).unwrap();
        let clamped = rows.iter().find(|r| r.id == "mem_3").unwrap();
        assert!(
            (clamped.salience - 0.0).abs() < 1e-9,
            "factor=-1 钳到 0 → 一步到底：{}",
            clamped.salience
        );
    }

    #[test]
    fn refreshed_lesson_stays_recallable_as_latest() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.save_lesson("mem_1", &RunId::from_raw("run_1"), "旧经验", 1000)
            .unwrap();
        s.save_lesson("mem_2", &RunId::from_raw("run_2"), "新经验", 2000)
            .unwrap();
        // 那条旧经验又被踩了一遍 → 刷新鲜度，重新变成"最新"。
        // 这是去重更新 created_at 的行为证据：只看行数证明不了"刷过"。
        let out = s
            .save_lesson("mem_3", &RunId::from_raw("run_3"), "旧经验", 3000)
            .unwrap();
        assert!(out.duplicated);
        assert_eq!(
            s.recent_lessons(10).unwrap(),
            vec!["新经验", "旧经验"],
            "被刷新的经验必须排回最新：{:?}",
            s.recent_lessons(10).unwrap()
        );
    }

    #[test]
    fn archived_lessons_are_not_injected() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.save_lesson("mem_1", &RunId::from_raw("run_1"), "还有效", 1000)
            .unwrap();
        s.save_lesson("mem_2", &RunId::from_raw("run_2"), "已归档", 2000)
            .unwrap();
        s.conn
            .execute("UPDATE memories SET status='archived' WHERE id='mem_2'", [])
            .unwrap();
        assert_eq!(s.recent_lessons(10).unwrap(), vec!["还有效"]);
    }

    #[test]
    fn paraphrased_lesson_counts_as_duplicate() {
        let mut s = SqliteStore::open_memory().unwrap();
        let first = s
            .save_lesson(
                "mem_a",
                &RunId::from_raw("run_1"),
                "「做图表」这一轮：被打回时卡在：图表库版本不对。",
                1000,
            )
            .unwrap();
        assert!(!first.duplicated);

        // 换个说法（删掉一个冒号、去掉"打回"）再来一遍：Dice ≈ 0.83，判重。
        // 刻意用真实算过的例子：大幅缩写（Dice ≈ 0.58）就**不该**并上，
        // 阈值 0.75 的保守性是特性 —— 宁可多存，不可错并。
        let second = s
            .save_lesson(
                "mem_b",
                &RunId::from_raw("run_2"),
                "「做图表」这一轮：被打回时卡在图表库版本。",
                2000,
            )
            .unwrap();
        assert!(second.duplicated, "改写过的同义经验必须判重");
        assert_eq!(s.recent_lessons(10).unwrap().len(), 1, "池子里只能有一条");

        // 完全不同的经验照常新增，不能被误并（这对句子的 Dice ≈ 0.18）
        let third = s
            .save_lesson(
                "mem_c",
                &RunId::from_raw("run_3"),
                "「整理简报」这一轮：最后被采纳的是：按季度分组列出要点。",
                3000,
            )
            .unwrap();
        assert!(!third.duplicated);
        assert_eq!(s.recent_lessons(10).unwrap().len(), 2);
    }

    #[test]
    fn same_tail_but_different_topic_is_not_merged() {
        let mut s = SqliteStore::open_memory().unwrap();
        // 端到端真踩过的形态：两轮任务不同（head 不同），但产出摘要几乎一样
        //（tail 雷同，整体 Dice ≈ 0.77）。LCP ≈ 0.51、Dice < 0.8，都不能并。
        let common =
            "最后被采纳的是：工作区根目录下没有可读材料，因此结论只能基于任务本身；结论已写入工作区文件。";
        let first = s
            .save_lesson(
                "mem_a",
                &RunId::from_raw("run_1"),
                &format!("「第一轮：整理一份赛道简报」这一轮：{common}"),
                1000,
            )
            .unwrap();
        assert!(!first.duplicated);
        let second = s
            .save_lesson(
                "mem_b",
                &RunId::from_raw("run_2"),
                &format!("「第二轮：换个角度补风险提示」这一轮：{common}"),
                2000,
            )
            .unwrap();
        assert!(
            !second.duplicated,
            "主题不同的两条经验不能被雷同的 tail 并掉"
        );
        assert_eq!(s.recent_lessons(10).unwrap().len(), 2);
    }

    #[test]
    fn oldest_active_lessons_are_archived_once_the_pool_is_full() {
        // 每条经验的主体词互不相同（从字表滑窗取词），把 bigram 重合度
        // 压到阈值以下，避免测试数据自己先被判重并掉 —— 第一版就是这么挂的。
        const HAN: [char; 34] = [
            '一', '二', '三', '四', '五', '六', '七', '八', '九', '十', '甲', '乙', '丙', '丁',
            '戊', '己', '庚', '辛', '壬', '癸', '子', '丑', '寅', '卯', '辰', '巳', '午', '未',
            '申', '酉', '戌', '亥', '金', '木',
        ];
        let word = |i: i64| -> String {
            // 步进取 5：相邻两条的主体词起点差 5 > 窗口宽 4，零重叠，
            // 再叠加不同的数字尾，bigram 重合度远低于 0.75 的判重阈值。
            let start = ((i - 1) * 5) % HAN.len() as i64;
            HAN[start as usize..]
                .iter()
                .chain(HAN.iter())
                .take(4)
                .collect::<String>()
        };

        let mut s = SqliteStore::open_memory().unwrap();
        for i in 1..=(MAX_ACTIVE_LESSONS as i64 + 2) {
            s.save_lesson(
                &format!("mem_{i}"),
                &RunId::from_raw(&format!("run_{i}")),
                &format!("经验{}：{}{}", i, word(i), i * 13),
                i * 1000,
            )
            .unwrap();
        }
        let active_count: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM memories WHERE kind='lesson' AND status='active'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(active_count, MAX_ACTIVE_LESSONS as i64, "active 池必须封顶");
        // 注入口另有 clamp(1,16) 的上限，别用它观测池子大小 —— 第一版就是这么误判的
        let active: Vec<String> = s.recent_lessons(MAX_ACTIVE_LESSONS + 5).unwrap();
        // 最旧的两条被归档：不再出现在注入列表里
        assert!(!active.iter().any(|l| l.contains(&word(1))));
        assert!(!active.iter().any(|l| l.contains(&word(2))));
        // 但没有丢：表里还在，只是 status 变了
        let archived: i64 = s
            .conn
            .query_row(
                "SELECT COUNT(*) FROM memories WHERE kind='lesson' AND status='archived'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(archived, 2, "归档 2 条，不是删除");
        // 归档后的经验不再挡判重：同主题再来一条算新的
        let again = s
            .save_lesson(
                "mem_new",
                &RunId::from_raw("run_new"),
                &format!("经验1：{}13", word(1)),
                99_000,
            )
            .unwrap();
        assert!(!again.duplicated, "归档条目不应参与判重");
    }

    /* ---------- 事实层（env / project） + 版本流水 + 中文检索 ---------- */

    #[test]
    fn fact_round_trip_and_pinned_order() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.put_fact("f_env", "env", "游戏根目录在 D:\\Games", true, None, 1000)
            .unwrap();
        s.put_fact(
            "f_proj",
            "project",
            "TokenBuddy：AI Agent Harness",
            false,
            None,
            2000,
        )
        .unwrap();

        let rows = s.list_facts(10).unwrap();
        assert_eq!(rows.len(), 2);
        // 置顶排在前面 —— 注入预算不够时，被砍掉的必须是"没那么重要"的那条
        assert_eq!(rows[0].id, "f_env");
        assert!(rows[0].pinned);
        assert_eq!(rows[1].kind, "project");

        // 事实不许污染经验池
        assert!(
            s.recent_lessons(10).unwrap().is_empty(),
            "env/project 不该出现在经验池"
        );
    }

    #[test]
    fn bump_fact_hits_counts_only_the_ids_it_is_given() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.put_fact("f_a", "env", "游戏根目录在 D:\\Games", false, None, 1000)
            .unwrap();
        s.put_fact("f_b", "env", "代理端口 7890", false, None, 2000)
            .unwrap();

        s.bump_fact_hits(&["f_a".to_string(), "f_a".to_string()])
            .unwrap();
        s.bump_fact_hits(&[]).unwrap();
        // 不存在的 id 不该报错：计数是尽力而为，不能反过来影响一轮任务
        s.bump_fact_hits(&["f_missing".to_string()]).unwrap();

        let rows = s.list_facts(10).unwrap();
        let a = rows.iter().find(|r| r.id == "f_a").unwrap();
        let b = rows.iter().find(|r| r.id == "f_b").unwrap();
        assert_eq!(a.hits, 2);
        assert_eq!(b.hits, 0);
    }

    #[test]
    fn same_fact_written_twice_is_deduped_not_duplicated() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.put_fact("f1", "env", "游戏根目录在 D:\\Games", false, None, 1000)
            .unwrap();
        let second = s
            .put_fact("f2", "env", "游戏根目录在  D:\\Games ", false, None, 2000)
            .unwrap();
        assert!(second.duplicated, "同一事实换个空格不该写第二行");
        assert_eq!(s.list_facts(10).unwrap().len(), 1);
    }

    #[test]
    fn project_facts_stay_inside_their_own_project() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.put_project_fact(
            "p_main",
            "main",
            "project",
            "main 的交付目录是 out/",
            false,
            None,
            1000,
        )
        .unwrap();
        s.put_project_fact(
            "p_other",
            "other",
            "project",
            "other 的交付目录是 dist/",
            false,
            None,
            2000,
        )
        .unwrap();

        let main = s.list_project_facts("main", 10).unwrap();
        assert_eq!(main.len(), 1, "只该看到自己项目的事实：{main:?}");
        assert_eq!(main[0].id, "p_main");
        assert!(main[0].scope_ref.starts_with("project:"));

        let all = s.list_facts(10).unwrap();
        assert!(
            all.iter().all(|r| !r.id.starts_with("p_")),
            "项目事实不能进全局池：{all:?}"
        );
    }

    #[test]
    fn agent_private_facts_are_stored_but_never_crowd_out_global_facts() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.put_fact("g", "env", "全局路径 D:\\Games", false, None, 1000)
            .unwrap();
        s.put_agent_fact(
            "a1",
            "browser",
            "env",
            "browser 的站点经验：登录页要等 3 秒",
            false,
            None,
            2000,
        )
        .unwrap();
        s.put_agent_fact(
            "a2",
            "files",
            "env",
            "files 的工作区约定：先读目录",
            false,
            None,
            3000,
        )
        .unwrap();

        // 全局池原本只给 1 行预算：私有事实不能把它挤掉
        let all = s.list_facts(1).unwrap();
        assert!(all.iter().any(|r| r.id == "g"), "全局事实被挤掉了：{all:?}");
        assert!(
            all.iter().any(|r| r.id == "a1"),
            "岗位私有事实没带上：{all:?}"
        );
        assert!(
            all.iter().any(|r| r.id == "a2"),
            "岗位私有事实没带上：{all:?}"
        );
        let browser = all.iter().find(|r| r.id == "a1").unwrap();
        assert_eq!(browser.scope_ref, "agent:browser");
    }

    #[test]
    fn update_is_patch_style_and_rollback_restores() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.put_fact("f1", "env", "游戏根目录在 D:\\Games", false, None, 1000)
            .unwrap();
        assert!(s
            .update_memory("f1", "游戏根目录在 E:\\Games", "人手动修改", "human", None, 2000)
            .unwrap());

        let rows = s.list_facts(10).unwrap();
        assert_eq!(rows[0].body, "游戏根目录在 E:\\Games");

        let edits = s.memory_edits("f1").unwrap();
        assert_eq!(edits.len(), 2, "add + update 各一条流水：{:?}", edits);
        assert_eq!(edits[1].op, "update");
        assert_eq!(edits[1].old_body.as_deref(), Some("游戏根目录在 D:\\Games"));
        assert_eq!(edits[1].actor, "human");

        // 回滚：正文复原，且流水里留下 restore 记录（审计能看出"谁回滚的"）
        let back = s.rollback_memory("f1", 3000).unwrap().expect("应能回滚");
        assert_eq!(back.body, "游戏根目录在 D:\\Games");
        let edits = s.memory_edits("f1").unwrap();
        assert_eq!(edits.last().unwrap().op, "restore");
    }

    #[test]
    fn update_keeps_the_run_that_made_the_change() {
        use crate::domain::ids::RunId;
        let mut s = SqliteStore::open_memory().unwrap();
        let run = RunId::from_raw("run_sleep_2026-12-05");
        s.put_fact("f1", "env", "代理端口是 7890", false, Some(&run), 1000)
            .unwrap();
        s.update_memory("f1", "代理端口是 10808", "睡眠补丁修正", "sleep", Some(&run), 2000)
            .unwrap();

        let edits = s.memory_edits("f1").unwrap();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[1].run_id.as_deref(), Some("run_sleep_2026-12-05"));
        // 人手动改的没有 run：不能编一个出来
        s.update_memory("f1", "代理端口是 10809", "人手动修改", "human", None, 3000)
            .unwrap();
        let edits = s.memory_edits("f1").unwrap();
        assert_eq!(edits.last().unwrap().run_id, None);
    }

    #[test]
    fn search_finds_chinese_two_char_word() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.put_fact(
            "f1",
            "project",
            "本周周报的模板定在 docs 下",
            false,
            None,
            1000,
        )
        .unwrap();
        s.put_fact("f2", "env", "显卡驱动版本 551", false, None, 2000)
            .unwrap();

        // 两字查询是最容易被 trigram 分词坑掉的一档 —— bigram 索引必须命中它
        let hit = s.search_memories("周报", 10).unwrap();
        assert_eq!(hit.len(), 1, "两字中文必须能搜到：{hit:?}");
        assert_eq!(hit[0].id, "f1");

        // 经验也要能搜到（同一个索引，跨 kind）
        s.save_lesson(
            "l1",
            &RunId::from_raw("run_1"),
            "字体缓存要清干净再重启",
            3000,
        )
        .unwrap();
        let hit = s.search_memories("字体缓存", 10).unwrap();
        assert!(
            hit.iter().any(|r| r.id == "l1"),
            "经验没进全文索引：{hit:?}"
        );
    }

    #[test]
    fn pinning_changes_order_without_touching_body_or_history() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.put_fact("f1", "env", "游戏根目录在 D:\\Games", false, None, 1000)
            .unwrap();
        s.put_fact("f2", "project", "TokenBuddy 用 Rust 写", false, None, 2000)
            .unwrap();
        // 新到旧：f2 在前
        assert_eq!(s.list_facts(10).unwrap()[0].id, "f2");

        assert!(s.set_fact_pinned("f1", true).unwrap());
        let rows = s.list_facts(10).unwrap();
        assert_eq!(rows[0].id, "f1", "置顶后应排第一");
        assert!(rows[0].pinned);
        // 置顶不算内容修改：不写 update 流水
        assert_eq!(s.memory_edits("f1").unwrap().len(), 1, "只该有 add 一条");

        // 不是事实的 kind 不能被置顶（防止误把经验改成 pinned）
        s.save_lesson("l1", &RunId::from_raw("run_1"), "一条经验", 3000)
            .unwrap();
        assert!(
            !s.set_fact_pinned("l1", true).unwrap(),
            "经验不该被这条接口改动"
        );
    }

    #[test]
    fn search_prefers_all_bigrams_then_falls_back() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.put_fact("f1", "env", "游戏根目录在 D:\\Games", false, None, 1000)
            .unwrap();
        s.put_fact("f2", "project", "交付目录放在 output 下", false, None, 2000)
            .unwrap();

        // 精确查询：只出现"目录"的那条不该被算命中（OR 查询会把它捞进来）
        let hit = s.search_memories("游戏根目录", 10).unwrap();
        assert_eq!(hit.len(), 1, "精确查询被 OR 放宽了：{hit:?}");
        assert_eq!(hit[0].id, "f1");

        // 但确实没有全 bigram 命中时，要退化成 OR 而不是回空
        let loose = s.search_memories("游戏目录", 10).unwrap();
        assert!(!loose.is_empty(), "AND 无结果时应退一步，不该回空");
    }

    #[test]
    fn single_char_query_degrades_to_like_not_empty() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.put_fact("f1", "env", "显卡型号 4070", false, None, 1000)
            .unwrap();
        let hit = s.search_memories("显", 10).unwrap();
        assert_eq!(hit.len(), 1, "单字查询不该直接返回空");
    }

    #[test]
    fn fts_index_is_backfilled_for_old_rows() {
        // 模拟"先有数据、后加索引"：直接插一行绕过 put_fact，再重开库
        let dir = std::env::temp_dir().join(format!("tb-fts-backfill-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        {
            let s = SqliteStore::open(&dir).unwrap();
            s.conn
                .execute(
                    "INSERT INTO memories (id, kind, scope, body, created_at)
                     VALUES ('old', 'lesson', 'project', '旧数据也要能搜到', 1000)",
                    [],
                )
                .unwrap();
        }
        // 重开：backfill 必须把它补进索引
        let s = SqliteStore::open(&dir).unwrap();
        let hit = s.search_memories("旧数据", 10).unwrap();
        assert_eq!(hit.len(), 1, "老数据没被回填索引：{hit:?}");
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn accounts_keep_one_human_per_agent() {
        let mut s = SqliteStore::open_memory().unwrap();
        let a = s
            .upsert_account(&AccountRow {
                name: "张三".into(),
                department: String::new(),
                agent_id: "files".into(),
                habits: "结论先行，不爱客套".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(a.id.starts_with("acc_"));
        assert_eq!(a.department, "");
        assert_eq!(a.habits, "结论先行，不爱客套", "习惯偏好要能落库读回");

        // 同一个人绑到另一个岗位：旧行要留，新行接管
        let b = s
            .upsert_account(&AccountRow {
                id: a.id.clone(),
                name: "张三".into(),
                agent_id: "browser".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(b.agent_id, "browser");

        // 另一个账号想绑同一个岗位：旧账号的绑定必须被解开
        let c = s
            .upsert_account(&AccountRow {
                name: "李四".into(),
                agent_id: "browser".into(),
                ..Default::default()
            })
            .unwrap();
        let all = s.accounts().unwrap();
        assert_eq!(all.len(), 2);
        let zhang = all.iter().find(|x| x.id == a.id).unwrap();
        assert_eq!(zhang.agent_id, "", "一个岗位不能同时挂两个人");
        assert_eq!(
            all.iter().find(|x| x.id == c.id).unwrap().agent_id,
            "browser"
        );

        assert!(s.delete_account(&c.id).unwrap());
        assert_eq!(s.accounts().unwrap().len(), 1);
    }

    #[test]
    fn entity_ledger_replays_current_state_from_events() {
        let mut s = SqliteStore::open_memory().unwrap();
        let now = 1_000i64;
        let row = EntityRow {
            id: "设备:主机".into(),
            kind: "设备".into(),
            name: "主机".into(),
            attrs: r#"{"购入价":"1.2万"}"#.into(),
            status: "active".into(),
            dept: String::new(),
            created_at: now,
            updated_at: now,
        };
        let ev = EntityEventRow {
            id: "eev_1".into(),
            entity_id: row.id.clone(),
            kind: "update".into(),
            body: "3 月买的，1.2 万".into(),
            payload: None,
            source: "run".into(),
            actor: "main".into(),
            run_id: Some("run_1".into()),
            at: now,
        };
        s.upsert_entity(&row, &ev).unwrap();

        // 改名/加价：同名 id 覆盖，事件多一条，旧事件仍在
        let row2 = EntityRow {
            attrs: r#"{"购入价":"1.2万","内存":"64G"}"#.into(),
            updated_at: now + 10,
            ..row.clone()
        };
        let ev2 = EntityEventRow {
            id: "eev_2".into(),
            body: "加了 64G 内存".into(),
            at: now + 10,
            ..ev.clone()
        };
        s.upsert_entity(&row2, &ev2).unwrap();

        let got = s.entities(Some("设备"), Some("主机"), 10).unwrap();
        assert_eq!(got.len(), 1);
        assert!(got[0].attrs.contains("64G"), "{}", got[0].attrs);
        let events = s.entity_events("设备:主机", 10).unwrap();
        assert_eq!(events.len(), 2, "旧事件不能被覆盖：{events:?}");
        assert_eq!(events[0].body, "加了 64G 内存", "最近的排最前");
        assert_eq!(events[0].actor, "main", "谁记的必须读得回来");
    }

    #[test]
    fn kb_chunks_are_searchable_and_replacing_a_doc_drops_old_chunks() {
        let mut s = SqliteStore::open_memory().unwrap();
        let (doc, chunks) = crate::tools::kb::build_doc(
            "部署手册",
            "# 启动\n双击 exe 就会启动。\n\n# 数据\n数据库在 data/harness.db。",
            "notes.md",
            "",
            1_000,
        );
        assert_eq!(s.kb_put_doc(&doc, &chunks).unwrap(), 2);

        let hits = s.kb_search("数据库", 5).unwrap();
        assert_eq!(hits.len(), 1, "应命中一段：{hits:?}");
        assert_eq!(hits[0].title, "部署手册");
        assert_eq!(hits[0].heading, "数据");

        // 同 id 覆盖：旧的「双击 exe」不该再搜得到，也不该残留旧段
        let (_, mut new_chunks) = crate::tools::kb::build_doc("部署手册", "# 启动\n用 start.bat 启动。", "", "", 1_000);
        new_chunks.iter_mut().for_each(|c| c.doc_id = doc.id.clone());
        s.kb_put_doc(
            &crate::store::KbDocRow {
                updated_at: 2_000,
                ..doc.clone()
            },
            &new_chunks,
        )
        .unwrap();
        assert!(s.kb_search("harness.db", 5).unwrap().is_empty(), "{:#?}", s.kb_search("harness.db", 5).unwrap());
        assert_eq!(s.kb_docs(10).unwrap().len(), 1);
        assert!(s.kb_delete(&doc.id).unwrap());
    }

    #[test]
    fn work_items_are_added_listed_and_finished_without_losing_history() {
        let mut s = SqliteStore::open_memory().unwrap();
        let a = s
            .upsert_work_item(&WorkItemRow {
                title: "把安装包做完".into(),
                project: "tokenbuddy".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(a.id.starts_with("wi_"));
        assert_eq!(a.state, "todo");
        s.upsert_work_item(&WorkItemRow {
            title: "等相机到货".into(),
            project: "tokenbuddy".into(),
            state: "doing".into(),
            ..Default::default()
        })
        .unwrap();

        let all = s.work_items(Some("tokenbuddy"), None, 50).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].title, "等相机到货", "做着的排最前");

        let done = s.finish_work_item(&a.id, 2_000, "planner").unwrap().unwrap();
        assert_eq!(done.state, "done");
        assert_eq!(done.progress, 100);
        // 审计链：谁收的单要落下来，事后能回答"是谁办完的"。
        assert_eq!(done.closed_by, "planner");
        // 收工不删行：历史要能回答"当时做完了吗"
        assert_eq!(s.work_items(None, None, 50).unwrap().len(), 2);
        // 重复收工返回 None，而不是报错
        assert!(s.finish_work_item(&a.id, 3_000, "").unwrap().is_none());
    }

    #[test]
    fn work_item_lifecycle_fields_round_trip() {
        let mut s = SqliteStore::open_memory().unwrap();
        let saved = s
            .upsert_work_item(&WorkItemRow {
                title: "等设计稿".into(),
                state: "waiting_human".into(),
                description: "需要先确认主色".into(),
                source: "agent".into(),
                open_ask: "主色用蓝还是石墨？".into(),
                last_report: "已整理三版色卡".into(),
                continuity_key: "spark-color".into(),
                ..Default::default()
            })
            .unwrap();
        let rows = s.work_items(None, Some("waiting_human"), 20).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, saved.id);
        assert_eq!(rows[0].description, "需要先确认主色");
        assert_eq!(rows[0].source, "agent");
        assert_eq!(rows[0].open_ask, "主色用蓝还是石墨？");
        assert_eq!(rows[0].last_report, "已整理三版色卡");
        assert_eq!(rows[0].continuity_key, "spark-color");
    }

    #[test]
    fn work_evidence_appends_caps_and_survives_plain_update() {
        let mut s = SqliteStore::open_memory().unwrap();
        let saved = s
            .upsert_work_item(&WorkItemRow {
                title: "桌面操作后的工单".into(),
                state: "doing".into(),
                ..Default::default()
            })
            .unwrap();
        let ev = WorkEvidence {
            kind: "desktop_action".into(),
            at: 1_000,
            actor: "main".into(),
            action: "点击：点击左键 (10,20) ×1".into(),
            window: "123:0xABC".into(),
            target: "记事本".into(),
            verdict: "applied".into(),
            summary: "检测到可见画面变化".into(),
            screenshot: "desktop-evidence-test.png".into(),
            approved_by: "local:desktop-confirm".into(),
            run_id: "run_1".into(),
            irreversible: true,
        };
        let one = s.append_work_evidence(&saved.id, &ev).unwrap().unwrap();
        assert_eq!(one.evidence.len(), 1);
        assert_eq!(one.evidence[0].screenshot, "desktop-evidence-test.png");
        assert!(one.evidence[0].irreversible);

        // 界面/普通更新只带空 evidence 时不能把已有证据抹掉（证据是追加式的）。
        let updated = s
            .upsert_work_item(&WorkItemRow {
                id: saved.id.clone(),
                title: "桌面操作后的工单".into(),
                state: "review".into(),
                last_report: "已做完".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(updated.evidence.len(), 1);
        assert_eq!(updated.state, "review");

        for i in 2..=24 {
            let mut next = ev.clone();
            next.at = i;
            next.summary = format!("第{i}次");
            s.append_work_evidence(&saved.id, &next).unwrap();
        }
        let capped = s.work_items(None, None, 10).unwrap().into_iter().next().unwrap();
        assert_eq!(capped.evidence.len(), 20);
        assert_eq!(capped.evidence.last().unwrap().summary, "第24次");
        assert!(s.append_work_evidence("wi_missing", &ev).unwrap().is_none());
    }

    #[test]
    fn cron_firing_audit_round_trip() {
        let mut s = SqliteStore::open_memory().unwrap();
        let row = CronFiringRow {
            cron_id: "cron_daily".into(),
            trigger: "scheduled".into(),
            planned_at: 1_000,
            fired_at: Some(1_001),
            state: "handled".into(),
            session_id: Some("ses_1".into()),
            note: "已提交".into(),
            ..Default::default()
        };
        let id = s.record_cron_firing(&row).unwrap();
        let rows = s.cron_firings(Some("cron_daily"), 20).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].state, "handled");
        assert_eq!(rows[0].session_id, Some("ses_1".into()));
        assert!(s.cron_firings(Some("cron_missing"), 20).unwrap().is_empty());
    }

    #[test]
    fn approval_rules_persist_and_lookup_by_key() {
        let mut s = SqliteStore::open_memory().unwrap();
        let now = 1_000;
        s.put_approval_rule(&ApprovalRuleRow {
            rule_key: "tool:shell.exec:rm -rf /".into(),
            tool_name: "shell.exec".into(),
            identity: "rm -rf /".into(),
            action: "deny".into(),
            created_at: now,
            updated_at: now,
        })
        .unwrap();
        s.put_approval_rule(&ApprovalRuleRow {
            rule_key: "tool:fs.write:notes/keep.md".into(),
            tool_name: "fs.write".into(),
            identity: "notes/keep.md".into(),
            action: "allow_always".into(),
            created_at: now,
            updated_at: now,
        })
        .unwrap();

        let deny = s
            .approval_rule("tool:shell.exec:rm -rf /")
            .unwrap()
            .unwrap();
        assert_eq!(deny.action, "deny");
        let allow = s
            .approval_rule("tool:fs.write:notes/keep.md")
            .unwrap()
            .unwrap();
        assert_eq!(allow.action, "allow_always");
        assert!(s.approval_rule("tool:shell.exec:other").unwrap().is_none());

        let rules = s.approval_rules().unwrap();
        assert_eq!(rules.len(), 2);

        assert!(s
            .delete_approval_rule("tool:fs.write:notes/keep.md")
            .unwrap());
        assert!(!s.approval_rule("tool:fs.write:notes/keep.md").unwrap().is_some());
        assert!(!s
            .delete_approval_rule("tool:fs.write:notes/keep.md")
            .unwrap());
        assert_eq!(s.approval_rules().unwrap().len(), 1);
    }

    #[test]
    fn external_grants_persist_roots_and_denied_paths() {
        let mut s = SqliteStore::open_memory().unwrap();
        let now = 1_000;
        s.put_external_read_grant(&ExternalGrantRow {
            path: "D:/notes".into(),
            decision: "allow_root".into(),
            created_at: now,
            updated_at: now,
        })
        .unwrap();
        s.put_external_read_grant(&ExternalGrantRow {
            path: "D:/notes/secret.md".into(),
            decision: "deny_path".into(),
            created_at: now,
            updated_at: now,
        })
        .unwrap();

        let rows = s.external_read_grants().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r.path == "D:/notes" && r.decision == "allow_root"));
        assert!(rows.iter().any(|r| r.path == "D:/notes/secret.md" && r.decision == "deny_path"));

        // 同一路径改变决定时覆盖，不新增重复行。
        s.put_external_read_grant(&ExternalGrantRow {
            path: "D:/notes".into(),
            decision: "deny_path".into(),
            created_at: now,
            updated_at: now + 1,
        })
        .unwrap();
        let rows = s.external_read_grants().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r.path == "D:/notes" && r.decision == "deny_path"));
    }

    #[test]
    fn cron_lock_is_atomic_and_releases_on_restart() {
        let mut s = SqliteStore::open_memory().unwrap();
        s.put_cron(&CronRow {
            id: "cron_lock".into(),
            title: "每日巡检".into(),
            prompt: "巡检".into(),
            project: "main".into(),
            cron: "0 9 * * *".into(),
            enabled: true,
            created_at: 1_000,
            last_run_at: None,
            timezone: "local".into(),
            locked: false,
            creator: "owner".into(),
            source_event_id: None,
        })
        .unwrap();

        assert!(s.claim_cron_lock("cron_lock").unwrap());
        assert!(!s.claim_cron_lock("cron_lock").unwrap(), "同一把锁不能被重复抢占");
        assert!(s.cron_tasks().unwrap()[0].locked);

        s.release_cron_lock("cron_lock").unwrap();
        assert!(s.claim_cron_lock("cron_lock").unwrap());

        s.clear_cron_locks().unwrap();
        assert!(!s.cron_tasks().unwrap()[0].locked);
    }

    #[test]
    fn work_item_decision_accepts_rejects_and_keeps_terminal() {
        let mut s = SqliteStore::open_memory().unwrap();
        let suggested = s
            .upsert_work_item(&WorkItemRow {
                title: "先确认方案".into(),
                state: "suggested".into(),
                source: "agent".into(),
                open_ask: "用蓝还是石墨？".into(),
                ..Default::default()
            })
            .unwrap();

        let accepted = s
            .decide_work_item(&suggested.id, "todo", "owner", "")
            .unwrap()
            .unwrap();
        assert_eq!(accepted.state, "todo");
        assert!(accepted.accepted_at.is_some());
        assert!(accepted.decided_at.is_some());
        assert_eq!(accepted.owner_agent, "owner");
        assert_eq!(accepted.open_ask, "用蓝还是石墨？");

        let rejected = s
            .decide_work_item(&suggested.id, "dropped", "owner", "")
            .unwrap()
            .unwrap();
        assert_eq!(rejected.state, "dropped");
        assert_eq!(rejected.closed_by, "owner");
        assert!(rejected.decided_at.is_some());

        let decisions = s.work_decisions(Some(&suggested.id), 20).unwrap();
        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0].from_state, "todo");
        assert_eq!(decisions[0].to_state, "dropped");
        assert_eq!(decisions[0].actor, "owner");
        assert_eq!(decisions[1].from_state, "suggested");
        assert_eq!(decisions[1].to_state, "todo");
        assert_eq!(decisions[1].actor, "owner");

        s.finish_work_item(&suggested.id, crate::bus::now_ms() + 1_000, "owner").unwrap();
        let after_finish = s.work_decisions(Some(&suggested.id), 20).unwrap();
        assert_eq!(after_finish.len(), 3);
        assert_eq!(after_finish[0].to_state, "done");
        assert_eq!(after_finish[0].from_state, "dropped");
        assert!(s.decide_work_item(&suggested.id, "todo", "owner", "").unwrap().is_none());
    }

    #[test]
    fn work_item_review_gate_keeps_rework_note_until_resubmitted() {
        let mut s = SqliteStore::open_memory().unwrap();
        let item = s
            .upsert_work_item(&WorkItemRow {
                title: "做一版看板".into(),
                state: "doing".into(),
                owner_agent: "worker".into(),
                ..Default::default()
            })
            .unwrap();

        let submitted = s
            .decide_work_item(&item.id, "review", "worker", "")
            .unwrap()
            .unwrap();
        assert_eq!(submitted.state, "review");
        assert_eq!(submitted.review_note, "");

        let reworked = s
            .decide_work_item(&item.id, "doing", "owner", "列太窄，打回重做")
            .unwrap()
            .unwrap();
        assert_eq!(reworked.state, "doing");
        assert_eq!(reworked.review_note, "列太窄，打回重做");

        // 重新提交验收时清空上次打回意见，但保留审计流水里的那条意见。
        let resubmitted = s
            .decide_work_item(&item.id, "review", "worker", "")
            .unwrap()
            .unwrap();
        assert_eq!(resubmitted.state, "review");
        assert_eq!(resubmitted.review_note, "");
        let decisions = s.work_decisions(Some(&item.id), 20).unwrap();
        assert_eq!(decisions.len(), 3);
        assert_eq!(decisions[1].to_state, "doing");
        assert_eq!(decisions[1].open_ask, "列太窄，打回重做");

        // 人工通过验收走 finish，review 卡片进入 done。
        s.finish_work_item(&item.id, crate::bus::now_ms() + 10, "owner").unwrap();
        let done = s.query_work_item(&item.id).unwrap();
        assert_eq!(done.state, "done");
        assert_eq!(done.closed_by, "owner");
    }

    #[test]
    fn usage_attributes_runs_to_work_items_and_splits_shared_runs() {
        use crate::domain::event::{Event, EventBody, TaskCompletedPayload};
        use crate::domain::ids::{EventId, RunId, TaskId};
        use crate::domain::event::PROTOCOL_VERSION;
        let mut s = SqliteStore::open_memory().unwrap();
        let now = crate::bus::now_ms();
        let mk_run = |s: &mut SqliteStore, rid: &str, cost: f64, tin: i64, tout: i64| {
            let run = RunId::from_raw(rid);
            s.begin_run(&run, "做事", now, None).unwrap();
            s.finish_run(&run, "完成", cost).unwrap();
            let mut result = TaskResult::new("交付");
            result.tokens_in = Some(tin as u64);
            result.tokens_out = Some(tout as u64);
            s.append(&Event {
                id: EventId::new(),
                seq: 1,
                ts: now,
                origin: "agent:planner".into(),
                target: None,
                correlation: run,
                causation: None,
                v: PROTOCOL_VERSION,
                body: EventBody::TaskCompleted(TaskCompletedPayload {
                    task_id: TaskId::from_raw(format!("t_{rid}")),
                    result,
                    duration_ms: 10,
                    score: None,
                }),
            })
            .unwrap();
        };
        mk_run(&mut s, "run_a", 0.6, 100, 20);
        mk_run(&mut s, "run_b", 0.4, 40, 10);
        mk_run(&mut s, "run_free", 0.2, 10, 5);

        let a = s
            .upsert_work_item(&WorkItemRow {
                title: "工单A".into(),
                state: "todo".into(),
                created_from_run: Some("run_a".into()),
                ..Default::default()
            })
            .unwrap();
        // 同一轮登记了两张工单：成本与 token 均摊，不能两边都算全量。
        let c = s
            .upsert_work_item(&WorkItemRow {
                title: "工单C".into(),
                state: "todo".into(),
                created_from_run: Some("run_a".into()),
                ..Default::default()
            })
            .unwrap();
        let b = s
            .upsert_work_item(&WorkItemRow {
                title: "工单B".into(),
                state: "todo".into(),
                ..Default::default()
            })
            .unwrap();
        s.decide_work_item_from(&b.id, "review", "worker", "", "run_b")
            .unwrap();

        let sum = s.usage_summary(30).unwrap();
        assert_eq!(sum.by_work.len(), 3);
        let get = |id: &str| sum.by_work.iter().find(|w| w.id == id).unwrap();
        assert!((get(&a.id).cost_usd - 0.3).abs() < 1e-9);
        assert!((get(&c.id).cost_usd - 0.3).abs() < 1e-9);
        assert!((get(&b.id).cost_usd - 0.4).abs() < 1e-9);
        assert_eq!(get(&a.id).tokens_in, 50);
        assert_eq!(get(&c.id).tokens_out, 10);
        assert_eq!(get(&b.id).runs, 1);
        assert_eq!(sum.unattributed.runs, 1);
        assert!((sum.unattributed.cost_usd - 0.2).abs() < 1e-9);
        assert_eq!(sum.unattributed.tokens_in, 10);
        let total_attr: f64 = sum.by_work.iter().map(|w| w.cost_usd).sum();
        assert!((total_attr + sum.unattributed.cost_usd - 1.2).abs() < 1e-9);

        let dec = s.work_decisions(Some(&b.id), 10).unwrap();
        assert_eq!(dec[0].run_id, "run_b");
    }
}





