-- ============================================================================
--  可选模块：FTS5 全文检索加速（L1 记忆层的 BM25 通道）
--
--  为什么单独一个文件：FTS5 是编译期开关，不是所有 SQLite 构建都有。
--    - 官方 sqlite.org 的 Windows/CLI 发行版：有
--    - Android platform-tools 自带的 sqlite3：没有
--    - better-sqlite3 / node:sqlite 内置：有
--  混在 schema.sql 里会让整个初始化在第 245 行直接失败，前面建好的表还得手工清。
--
--  用法（确认你的构建支持 FTS5）：
--    SELECT 1 FROM pragma_compile_options WHERE compile_options LIKE '%FTS5%';
--    sqlite3 data/harness.db < src/server/db/schema-fts.sql
--
--  卸载（不影响主表，只是以后召回少了 BM25 通道）：
--    DROP TRIGGER trg_mem_ai; DROP TRIGGER trg_mem_ad; DROP TRIGGER trg_mem_au;
--    DROP TABLE memories_fts;
-- ============================================================================

-- trigram 分词器支持中文子串匹配（需要 SQLite >= 3.34）；
-- 若报 "no such tokenizer: trigram"，换成 tokenize='unicode61' 并把查询改成前缀匹配。
CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
  title,
  summary,
  tags,
  content='memories',
  content_rowid='rowid',
  tokenize='trigram'
);

-- 三个触发器保持 FTS 与主表同步（external content 模式必须手工维护）
CREATE TRIGGER IF NOT EXISTS trg_mem_ai AFTER INSERT ON memories BEGIN
  INSERT INTO memories_fts(rowid, title, summary, tags)
  VALUES (new.rowid, new.title, new.summary, new.tags);
END;

CREATE TRIGGER IF NOT EXISTS trg_mem_ad AFTER DELETE ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, title, summary, tags)
  VALUES ('delete', old.rowid, old.title, old.summary, old.tags);
END;

CREATE TRIGGER IF NOT EXISTS trg_mem_au AFTER UPDATE ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, title, summary, tags)
  VALUES ('delete', old.rowid, old.title, old.summary, old.tags);
  INSERT INTO memories_fts(rowid, title, summary, tags)
  VALUES (new.rowid, new.title, new.summary, new.tags);
END;

-- 首装时把已有记忆回填进索引（external content 表不会自动回填）
INSERT INTO memories_fts(memories_fts) VALUES ('rebuild');

-- 召回查询示例：
--   SELECT m.id, m.summary, bm25(memories_fts) AS rank
--   FROM memories_fts f JOIN memories m ON m.rowid = f.rowid
--   WHERE memories_fts MATCH ?1 AND m.status = 'active'
--   ORDER BY rank LIMIT 20;
