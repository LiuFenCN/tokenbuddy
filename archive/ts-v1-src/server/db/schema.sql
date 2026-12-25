-- ============================================================================
--  AI Agent Harness · 数据层 schema v1
--  目标：SQLite（WAL）单文件起步，可平移到 Postgres + pgvector
--
--  设计取舍：
--   1. events 表是 append-only 的真相源，其余表都是「投影」（读模型）。
--      任何一张投影表被写坏，都可以用 events 重放重建 —— 这是排障和信任的基础。
--   2. L1 记忆用 SQLite 存结构化事实 + BLOB 存向量；规模上来后换 pgvector，
--      只需迁移 memories 一张表（见文件末尾附录）。
--   3. 进化层（L2/L3/L4）全部版本化：技能有 draft/live，策略有版本与回滚指针。
-- ============================================================================

PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
PRAGMA synchronous = NORMAL;

CREATE TABLE IF NOT EXISTS schema_meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
INSERT OR IGNORE INTO schema_meta(key, value) VALUES ('schema_version', '1');


-- ----------------------------------------------------------------------------
-- 1. runs —— 一次「帮我做 X」= 一个 run = 一个 correlation ID
-- ----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS runs (
  id            TEXT PRIMARY KEY,                 -- run_xxx，与事件 correlation 同值
  user_input    TEXT NOT NULL,
  input_source  TEXT NOT NULL DEFAULT 'text' CHECK (input_source IN ('text','stt')),
  status        TEXT NOT NULL DEFAULT 'running'
                CHECK (status IN ('running','awaiting_review','done','rejected','failed','cancelled')),
  plan_json     TEXT,                             -- task DAG 快照
  summary       TEXT,                             -- 主助理最终人话汇报
  tokens_in     INTEGER NOT NULL DEFAULT 0,
  tokens_out    INTEGER NOT NULL DEFAULT 0,
  cost_usd      REAL    NOT NULL DEFAULT 0,
  started_at    INTEGER NOT NULL,                 -- epoch ms
  ended_at      INTEGER,
  parent_run_id TEXT REFERENCES runs(id) ON DELETE SET NULL
);
CREATE INDEX IF NOT EXISTS idx_runs_started ON runs(started_at DESC);
CREATE INDEX IF NOT EXISTS idx_runs_status  ON runs(status);


-- ----------------------------------------------------------------------------
-- 2. events —— append-only 事件日志（回放真相源）
-- ----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS events (
  id           TEXT PRIMARY KEY,
  run_id       TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  seq          INTEGER NOT NULL,                  -- run 内单调递增
  type         TEXT NOT NULL,
  ts           INTEGER NOT NULL,
  origin       TEXT NOT NULL,
  target       TEXT,
  causation_id TEXT,
  payload      TEXT NOT NULL CHECK (json_valid(payload)),
  schema_v     INTEGER NOT NULL DEFAULT 1,
  UNIQUE (run_id, seq)
);
CREATE INDEX IF NOT EXISTS idx_events_run_seq  ON events(run_id, seq);
CREATE INDEX IF NOT EXISTS idx_events_type_ts  ON events(type, ts DESC);
CREATE INDEX IF NOT EXISTS idx_events_origin   ON events(origin, ts DESC);

-- 禁止改历史事件：只准 insert，不许 update/delete（除非整 run 级联）
CREATE TRIGGER IF NOT EXISTS trg_events_immutable
BEFORE UPDATE ON events
BEGIN
  SELECT RAISE(ABORT, 'events are append-only: replay cannot be trusted after mutation');
END;


-- ----------------------------------------------------------------------------
-- 3. agents —— 子 Agent 注册表 + 画像
-- ----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS agents (
  id           TEXT PRIMARY KEY,                  -- 'researcher'（不含 agent: 前缀，统一拼接）
  name         TEXT NOT NULL,
  role         TEXT NOT NULL,                     -- 路由用职责描述
  model        TEXT,
  tools_json   TEXT NOT NULL DEFAULT '[]'
               CHECK (json_valid(tools_json)),    -- [{name, risk}]
  skills_json  TEXT NOT NULL DEFAULT '[]'
               CHECK (json_valid(skills_json)),
  avatar_key   TEXT NOT NULL DEFAULT 'default',
  state        TEXT NOT NULL DEFAULT 'idle'
               CHECK (state IN ('idle','thinking','working','done','error')),
  -- 画像（由 L1 记忆层持续更新，主助理选人时读）
  reliability  REAL NOT NULL DEFAULT 0.5,          -- 0..1
  success_cnt  INTEGER NOT NULL DEFAULT 0,
  fail_cnt     INTEGER NOT NULL DEFAULT 0,
  avg_cost_usd REAL NOT NULL DEFAULT 0,
  enabled      INTEGER NOT NULL DEFAULT 1,
  created_at   INTEGER NOT NULL
);


-- ----------------------------------------------------------------------------
-- 4. tasks —— 任务图（含验收标准，绝不允许事后补）
-- ----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS tasks (
  id            TEXT PRIMARY KEY,
  run_id        TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  parent_id     TEXT REFERENCES tasks(id) ON DELETE SET NULL,
  title         TEXT NOT NULL,
  goal          TEXT NOT NULL,
  -- 验收标准：必须随 dispatch 一起落库，是 review 的唯一依据
  acceptance    TEXT NOT NULL DEFAULT '[]'
                CHECK (json_valid(acceptance)),
  assignee      TEXT REFERENCES agents(id) ON DELETE SET NULL,
  state         TEXT NOT NULL DEFAULT 'created'
                CHECK (state IN ('created','planning','dispatched','running',
                                 'review','redo','done','rejected','failed')),
  priority      INTEGER NOT NULL DEFAULT 0,
  attempts      INTEGER NOT NULL DEFAULT 0,       -- >=3 升级人工
  score         REAL,                             -- 软校验得分 0..100
  result_json   TEXT CHECK (result_json IS NULL OR json_valid(result_json)),
  context_digest TEXT,                            -- 注入上下文摘要，查串台用
  deadline_at   INTEGER,
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL,
  finished_at   INTEGER
);
CREATE INDEX IF NOT EXISTS idx_tasks_run_state ON tasks(run_id, state);
CREATE INDEX IF NOT EXISTS idx_tasks_assignee  ON tasks(assignee, state);

-- task DAG 的入边：to_task 依赖 from_task
CREATE TABLE IF NOT EXISTS task_edges (
  from_task TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  to_task   TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  PRIMARY KEY (from_task, to_task)
);

-- 打回问题清单（结构化，喂给下一轮 redo）
CREATE TABLE IF NOT EXISTS review_issues (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id      TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  attempt      INTEGER NOT NULL,
  criterion_id TEXT,
  severity     TEXT NOT NULL CHECK (severity IN ('blocker','major','minor')),
  message      TEXT NOT NULL,
  suggestion   TEXT,
  resolved     INTEGER NOT NULL DEFAULT 0,
  created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_review_issues_task ON review_issues(task_id, attempt);


-- ----------------------------------------------------------------------------
-- 5. tool_calls / approvals —— 审计：它到底动了什么手脚
-- ----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS tool_calls (
  id             TEXT PRIMARY KEY,
  run_id         TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  task_id        TEXT REFERENCES tasks(id) ON DELETE SET NULL,
  agent_id       TEXT REFERENCES agents(id) ON DELETE SET NULL,
  tool           TEXT NOT NULL,
  risk           TEXT NOT NULL CHECK (risk IN ('read','local_write','external_side_effect')),
  args_json      TEXT CHECK (args_json IS NULL OR json_valid(args_json)),
  result_preview TEXT,
  ok             INTEGER NOT NULL DEFAULT 0,
  error          TEXT,
  duration_ms    INTEGER,
  approval_id    TEXT,
  created_at     INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tool_calls_run ON tool_calls(run_id, created_at);
CREATE INDEX IF NOT EXISTS idx_tool_calls_tool ON tool_calls(tool, ok);

CREATE TABLE IF NOT EXISTS approvals (
  id           TEXT PRIMARY KEY,
  run_id       TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  kind         TEXT NOT NULL CHECK (kind IN ('tool','policy')),
  ref_id       TEXT,                              -- tool_call_id / policy_version_id
  risk         TEXT NOT NULL,
  title        TEXT NOT NULL,
  detail       TEXT,
  decision     TEXT NOT NULL DEFAULT 'pending'
               CHECK (decision IN ('pending','approved','denied','expired')),
  grant_scope  TEXT CHECK (grant_scope IN ('once','run','session')),
  decided_by   TEXT,                              -- 'user:me' / 'policy:auto'
  decided_at   INTEGER,
  expires_at   INTEGER,
  created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_approvals_pending ON approvals(decision, created_at);


-- ----------------------------------------------------------------------------
-- 6. memories —— L1 记忆层（性价比最高，先做这个）
--
--    三类内容分 kind 存，召回排序统一走 score()：
--      preference    用户偏好/禁忌      → 每次派活前注入
--      experience    任务经验/套路      → 拆任务时召回
--      agent_profile 谁擅长什么/翻过车  → 选 Agent 时召回
--      lesson        L3 反思教训        → 拆任务时召回（负面约束）
--      skill         L2 技能索引        → 指向 skills 表
-- ----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS memories (
  id             TEXT PRIMARY KEY,
  kind           TEXT NOT NULL
                 CHECK (kind IN ('preference','experience','agent_profile','skill','lesson')),
  scope          TEXT NOT NULL CHECK (scope IN ('global','user','agent','project')),
  scope_ref      TEXT,                            -- 'agent:researcher' / 'project:tokenbuddy'
  title          TEXT,
  body           TEXT NOT NULL,                   -- 完整内容（回放/审阅用）
  summary        TEXT NOT NULL,                   -- prompt 注入用压缩版，控 token
  tags           TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(tags)),
  salience       REAL NOT NULL DEFAULT 0.5 CHECK (salience BETWEEN 0 AND 1),  -- 重要度
  confidence     REAL NOT NULL DEFAULT 0.6 CHECK (confidence BETWEEN 0 AND 1),-- 可信度
  hits           INTEGER NOT NULL DEFAULT 0,      -- 被召回次数
  last_hit_at    INTEGER,
  source_run_id  TEXT REFERENCES runs(id) ON DELETE SET NULL,
  source_task_id TEXT,
  -- 向量：SQLite 用 BLOB（float32 小端连续内存）；也兼容存 JSON 数组（调试用）
  embedding      BLOB,
  embed_model    TEXT,                            -- 'bge-m3' / 'text-embedding-3-small'
  embed_dim      INTEGER,
  -- 生命周期
  status         TEXT NOT NULL DEFAULT 'active'
                 CHECK (status IN ('active','superseded','pinned','expired')),
  superseded_by  TEXT REFERENCES memories(id) ON DELETE SET NULL,
  expires_at     INTEGER,                         -- NULL = 永久
  created_at     INTEGER NOT NULL,
  -- 默认取当前 ms：漏传也不会炸，主表时间戳永远有值
  updated_at     INTEGER NOT NULL DEFAULT (CAST(strftime('%s','now') AS INTEGER) * 1000)
);
CREATE INDEX IF NOT EXISTS idx_mem_kind_scope  ON memories(kind, scope, status);
CREATE INDEX IF NOT EXISTS idx_mem_salience    ON memories(salience DESC, last_hit_at DESC);
CREATE INDEX IF NOT EXISTS idx_mem_source_run  ON memories(source_run_id);

-- 召回日志：用于调 salience 衰减与评估召回质量
CREATE TABLE IF NOT EXISTS memory_recalls (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  memory_id   TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
  run_id      TEXT REFERENCES runs(id) ON DELETE CASCADE,
  task_id     TEXT,
  score       REAL NOT NULL,                      -- 本次综合得分
  used        INTEGER NOT NULL DEFAULT 0,         -- 主助理是否真的采用了它
  created_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_recalls_mem ON memory_recalls(memory_id, created_at DESC);

-- 全文检索（FTS5）不在这里：部分 SQLite 构建（Windows/Android platform-tools、
-- 某些静态编译版）未编入 fts5 模块，直接建虚拟表会整文件报错。
-- 需要 BM25 加速时：sqlite3 data/harness.db < src/server/db/schema-fts.sql
-- 不装也能跑：应用层用 LIKE + 向量做召回（见附录 B 的 w2 项降级为 0）。


-- ----------------------------------------------------------------------------
-- 7. L2 技能层 —— 先草稿，跑成功再转正
-- ----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS skills (
  id            TEXT PRIMARY KEY,
  name          TEXT NOT NULL,
  version       INTEGER NOT NULL DEFAULT 1,
  status        TEXT NOT NULL DEFAULT 'draft'
                CHECK (status IN ('draft','canary','live','retired')),
  -- 技能包本体：可执行的步骤/提示词/工具白名单
  body          TEXT NOT NULL,
  io_schema     TEXT CHECK (io_schema IS NULL OR json_valid(io_schema)),
  tools_json    TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(tools_json)),
  owner_agent   TEXT REFERENCES agents(id) ON DELETE SET NULL,
  derived_from_task TEXT,                         -- 从哪个成功任务沉淀
  success_cnt   INTEGER NOT NULL DEFAULT 0,
  fail_cnt      INTEGER NOT NULL DEFAULT 0,
  promoted_at   INTEGER,                          -- canary → live 的时间
  rollback_to   INTEGER,                          -- 回滚到哪个 version
  created_at    INTEGER NOT NULL,
  UNIQUE (name, version)
);
CREATE INDEX IF NOT EXISTS idx_skills_status ON skills(status, name);


-- ----------------------------------------------------------------------------
-- 8. L3 反思层 —— 结构化教训，进策略库做负面约束
-- ----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS lessons (
  id           TEXT PRIMARY KEY,
  trigger      TEXT NOT NULL,                     -- 触发场景（关键词语义匹配）
  lesson       TEXT NOT NULL,                     -- 教训本体（祈使句）
  evidence_run TEXT REFERENCES runs(id) ON DELETE SET NULL,
  evidence_task TEXT,
  severity     TEXT NOT NULL DEFAULT 'major' CHECK (severity IN ('minor','major','blocker')),
  applied_cnt  INTEGER NOT NULL DEFAULT 0,
  created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_lessons_trigger ON lessons(trigger);


-- ----------------------------------------------------------------------------
-- 9. L4 编排自改 —— 版本化 + 沙箱回放 + 人工点头，三道护栏
-- ----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS policy_versions (
  id            TEXT PRIMARY KEY,
  target        TEXT NOT NULL,                    -- 'planner.system_prompt' / 'router.rules'
  version       INTEGER NOT NULL,
  status        TEXT NOT NULL DEFAULT 'draft'
                CHECK (status IN ('draft','sandbox_verified','canary','live','rolled_back','rejected')),
  diff          TEXT NOT NULL,                    -- 改动内容（unified diff 或 json patch）
  rationale     TEXT NOT NULL,                    -- 为什么改（反思层产出）
  author        TEXT NOT NULL,                    -- 'agent:evolver' / 'user:me'
  approved_by   TEXT,                             -- 必须是人
  approved_at   INTEGER,
  canary_runs   TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(canary_runs)),
  rollback_to   TEXT REFERENCES policy_versions(id) ON DELETE SET NULL,
  created_at    INTEGER NOT NULL,
  UNIQUE (target, version)
);
CREATE INDEX IF NOT EXISTS idx_policy_live ON policy_versions(target, status);


-- ----------------------------------------------------------------------------
-- 10. 读模型（视图）—— 看板与排障面板直接查这些，别在应用层拼
-- ----------------------------------------------------------------------------

-- 任务看板：到 3D 层只需这一个查询
DROP VIEW IF EXISTS v_task_board;
CREATE VIEW v_task_board AS
SELECT
  t.id, t.run_id, t.title, t.state, t.assignee, a.name AS assignee_name,
  a.avatar_key, t.attempts, t.score, t.priority, t.updated_at,
  (SELECT COUNT(*) FROM task_edges e WHERE e.to_task = t.id)   AS dep_count,
  (SELECT COUNT(*) FROM task_edges e WHERE e.from_task = t.id) AS child_count
FROM tasks t LEFT JOIN agents a ON a.id = t.assignee;

-- Agent 负载：谁在忙、忙几个、靠不靠得住
DROP VIEW IF EXISTS v_agent_load;
CREATE VIEW v_agent_load AS
SELECT
  a.id, a.name, a.role, a.state, a.reliability,
  a.success_cnt, a.fail_cnt,
  (SELECT COUNT(*) FROM tasks t
    WHERE t.assignee = a.id AND t.state IN ('dispatched','running','redo')) AS active_tasks
FROM agents a WHERE a.enabled = 1;

-- 记忆新鲜度：salience 随时间与使用衰减，低于阈值应归档。
-- 折算因子有 0.2 的地板：老记忆不会归零（用户偏好这类东西放半年也还有效），
-- 只是排序靠后。pinned 完全不衰减。
DROP VIEW IF EXISTS v_memory_freshness;
CREATE VIEW v_memory_freshness AS
SELECT
  id, kind, scope, summary, salience, confidence, hits, last_hit_at,
  ROUND(age_days, 1) AS age_days,
  ROUND(
    salience
    * CASE WHEN status = 'pinned' THEN 1.0
           ELSE MAX(0.2, 1.0 - age_days / 180.0) END
    * (0.5 + 0.5 * confidence)
  , 4) AS effective_score
FROM (
  SELECT m.id, m.kind, m.scope, m.summary, m.salience, m.confidence, m.hits,
         m.last_hit_at, m.status,
         (CAST(strftime('%s','now') AS INTEGER) * 1000.0
          - COALESCE(m.last_hit_at, m.created_at)) / 86400000.0 AS age_days
  FROM memories m
  WHERE m.status IN ('active', 'pinned')
);

-- run 时间线：排障时一条 SQL 看清整条链路
DROP VIEW IF EXISTS v_run_timeline;
CREATE VIEW v_run_timeline AS
SELECT run_id, seq, ts, type, origin, target, causation_id,
       COALESCE(json_extract(payload, '$.taskId'),
                json_extract(payload, '$.task.id')) AS task_id,
       json_extract(payload, '$.agentId') AS agent_id,
       json_extract(payload, '$.state')   AS state,
       payload
FROM events;


-- ============================================================================
-- 附录 A：迁移到 Postgres + pgvector（规模 > 50 万条记忆时）
-- ============================================================================
-- CREATE EXTENSION IF NOT EXISTS vector;
-- ALTER TABLE memories ALTER COLUMN embedding TYPE vector(1024)
--   USING convert_to(embedding, 'UTF8')::vector;   -- 或直接重算
-- CREATE INDEX ON memories USING hnsw (embedding vector_cosine_ops)
--   WITH (m = 16, ef_construction = 64);
-- 其余表几乎零改动：BLOB→bytea、TEXT json→jsonb、INTEGER ms→bigint。
--
-- 附录 B：召回打分（应用层，先粗糙后调优）
--   score = w1*cosine(q, m.embedding)
--         + w2*fts_bm25(q, m)
--         + w3*m.salience
--         + w4*recency_decay(m.last_hit_at, m.created_at)
--         + w5*m.confidence
--         - w6*punish(m.kind='lesson' AND 命中已解决场景)
--   起始权重建议 w = [0.5, 0.2, 0.1, 0.1, 0.1]，top-k=8，注入前按 token 预算裁剪。
-- ============================================================================
