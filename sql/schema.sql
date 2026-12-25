-- ============================================================================
-- AI Agent Harness · SQLite schema
--
-- 设计原则：
--   1. events 是唯一真相源，append-only。任何状态都能由它重放重建。
--   2. tasks / agents / approvals 是**可丢弃投影**，只为"让人能用 SQL 查"而存在。
--   3. 拒绝 UPDATE events：改历史 = 改真相，不可接受。
--
-- 执行方式：由 SqliteStore::open 在启动时自动 exec（幂等，可重复跑）。
-- ============================================================================

PRAGMA foreign_keys = ON;

-- ---------------------------------------------------------------------------
-- 会话：一个会话里可以有多轮 run
--
-- 为什么要单独一张表而不是"在 runs 上记个 parent"：会话需要有自己的一生
-- （建、改名、多轮、可能一直用下去），而 run 是一次性的。
-- 把两个生命周期塞进一张表，最后一定会出现"这一轮的 parent 指向了上一轮的
-- 某个任务"这种含混的记录。
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS sessions (
  id         TEXT PRIMARY KEY,
  title      TEXT    NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  -- 归档戳：只有显式开了 auto_archive_days 才会写。NULL = 从没归档过。
  -- 没有它就是"14 天没活动"每天都会命中一次，vault 里一天多一份同样的归档。
  archived_at INTEGER,
  -- 软删除戳：NULL = 正常显示。删除会话只藏列表，轮次/经验/归档文件都保留。
  deleted_at  INTEGER,
  -- 这个会话属于哪个工作区目录（工作区顶层目录名）。空 = 旧数据，归主工作区。
  project     TEXT    NOT NULL DEFAULT '',
  -- 分支来源：从某个会话的某一轮之后另开一条对话线。
  -- 只记指针，不复制 runs/events：父会话保持 append-only，子会话读历史时
  -- 沿 parent 递归到分叉点再拼接。
  parent_session_id TEXT,
  branch_from_run_id TEXT,
  -- 会话级模型档位 id。空 = 跟全局当前档位；非空 = 只覆盖本会话。
  model_profile TEXT
);

-- ---------------------------------------------------------------------------
-- 一次完整任务链
--
-- session_id 可为空：老库里的 run 没有会话概念，迁移时留空比编一个更好的多 ——
-- 编一个会让"哪些 run 属于同一会话"变成猜测。
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS runs (
  id         TEXT PRIMARY KEY,
  session_id TEXT,
  user_input TEXT    NOT NULL DEFAULT '',
  started_at INTEGER NOT NULL,
  ended_at   INTEGER,
  status     TEXT    NOT NULL DEFAULT 'running',  -- running | done | failed
  cost_usd   REAL    NOT NULL DEFAULT 0,
  summary    TEXT,
  -- 用户在这一轮真正看到的回复（主助理/执行者的最终回答）。
  -- summary 是运行汇报（「做完了：1/1」），只给内部与上下文用；
  -- 界面的对话气泡必须显示 answer，否则历史一刷新就只剩交付状态。
  -- 界面上被用户删掉的轮次：软删除，历史/分支不再返回，但审计与经验还在。
  hidden_at  INTEGER,
  answer     TEXT
);

CREATE INDEX IF NOT EXISTS idx_runs_session ON runs(session_id, started_at);

-- 定时任务：到点把 prompt 当成一句话提交（走 /api/run 的同一条链路）。
CREATE TABLE IF NOT EXISTS cron_tasks (
  id          TEXT PRIMARY KEY,
  title       TEXT NOT NULL,
  prompt      TEXT NOT NULL,
  project     TEXT NOT NULL DEFAULT 'main',
  -- 标准 5 段 cron：分 时 日 月 周
  cron        TEXT NOT NULL,
  enabled     INTEGER NOT NULL DEFAULT 1,
  -- 时区：local = 跟随本机；否则用 IANA 名，如 Asia/Shanghai。
  timezone    TEXT NOT NULL DEFAULT 'local',
  -- 运行锁：同一定时任务被判定为仍在跑时，不重复触发。
  locked      INTEGER NOT NULL DEFAULT 0,
  -- 谁创建：owner / main / agent id；手动触发不在这里留痕，进 cron_firings。
  creator     TEXT NOT NULL DEFAULT 'owner',
  source_event_id TEXT,
  created_at  INTEGER NOT NULL,
  last_run_at INTEGER
);

-- 定时任务触发审计：每次到点、手动、跳过、失败都留一条，便于回答“当时为什么跑/没跑”。
CREATE TABLE IF NOT EXISTS cron_firings (
  id          TEXT PRIMARY KEY,
  cron_id     TEXT NOT NULL,
  trigger     TEXT NOT NULL DEFAULT 'scheduled', -- scheduled | manual | coalesced | skipped
  planned_at  INTEGER NOT NULL,
  fired_at    INTEGER,
  state       TEXT NOT NULL DEFAULT 'pending', -- pending | handled | failed | skipped | coalesced
  session_id  TEXT,
  run_id      TEXT,
  note        TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_cron_firings_cron ON cron_firings(cron_id, planned_at DESC);

-- 外部只读授权：allow_root = 目录级长期只读；deny_path = 路径级拒绝。
-- Once 只对当次请求有效，不落库；目录授权与拒绝记录跨重启保留。
CREATE TABLE IF NOT EXISTS external_read_grants (
  path        TEXT PRIMARY KEY,
  decision    TEXT NOT NULL, -- allow_root | deny_path
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_ext_grants_decision ON external_read_grants(decision);

-- 工具审批规则。本轮只持久化 `deny`；批准默认仍是 Once，不把一次放行写成长期白名单。
-- rule_key = tool:{tool_name}:{identity}；identity 是能稳定区分动作的最小参数集。
CREATE TABLE IF NOT EXISTS approval_rules (
  rule_key    TEXT PRIMARY KEY,
  tool_name   TEXT NOT NULL,
  identity    TEXT NOT NULL,
  action      TEXT NOT NULL, -- deny（保留位：allow_always，待 UI 显式选择后启用）
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_approval_rules_action ON approval_rules(action);

-- ---------------------------------------------------------------------------
-- 事件流：真相源
--
-- payload 存的是 EventBody 的 JSON（形如 {"type":"task.dispatched","payload":{...}}），
-- 信封字段单独成列，这样按 run/type/task 过滤时不必 json_extract 全表扫。
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS events (
  id        TEXT    PRIMARY KEY,
  run_id    TEXT    NOT NULL REFERENCES runs(id),
  seq       INTEGER NOT NULL,
  type      TEXT    NOT NULL,
  ts        INTEGER NOT NULL,
  origin    TEXT    NOT NULL,
  target    TEXT,
  task_id   TEXT,
  agent_id  TEXT,
  causation TEXT,
  payload   TEXT    NOT NULL,
  UNIQUE (run_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_ev_run_seq ON events(run_id, seq);
CREATE INDEX IF NOT EXISTS idx_ev_type    ON events(type);
CREATE INDEX IF NOT EXISTS idx_ev_task    ON events(run_id, task_id);
CREATE INDEX IF NOT EXISTS idx_ev_agent   ON events(run_id, agent_id);

-- 历史不许改。删整库请直接 rm data/harness.db —— 那才是"重来一次"的正确姿势。
CREATE TRIGGER IF NOT EXISTS trg_events_immutable
BEFORE UPDATE ON events
BEGIN
  SELECT RAISE(ABORT, 'events 是 append-only 的：改历史等于改真相');
END;

-- ---------------------------------------------------------------------------
-- 投影表（可由事件流重建，删了不心疼）
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS tasks (
  id         TEXT PRIMARY KEY,
  run_id     TEXT    NOT NULL,
  title      TEXT    NOT NULL DEFAULT '',
  state      TEXT    NOT NULL,
  assignee   TEXT,
  attempts   INTEGER NOT NULL DEFAULT 0,
  score      REAL,
  progress   REAL    NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_tasks_run ON tasks(run_id);

CREATE TABLE IF NOT EXISTS agents (
  run_id   TEXT    NOT NULL,
  id       TEXT    NOT NULL,
  state    TEXT    NOT NULL,
  task_id  TEXT,
  progress REAL    NOT NULL DEFAULT 0,
  detail   TEXT,
  last_ts  INTEGER NOT NULL,
  PRIMARY KEY (run_id, id)
);

CREATE TABLE IF NOT EXISTS approvals (
  id         TEXT    PRIMARY KEY,
  run_id     TEXT    NOT NULL,
  title      TEXT    NOT NULL,
  risk       TEXT    NOT NULL,
  task_id    TEXT,
  created_at INTEGER NOT NULL,
  decision   TEXT
);
CREATE INDEX IF NOT EXISTS idx_apv_run ON approvals(run_id);

-- ---------------------------------------------------------------------------
-- L1 记忆层
--
-- salience（重要度）会随时间衰减，见 v_memory_freshness。
-- pin 住的条目用 status='pinned'，不参与衰减 —— 用户偏好不该因为"三个月没用到"就作废。
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS memories (
  id             TEXT PRIMARY KEY,
  kind           TEXT    NOT NULL,   -- preference | experience | agent_profile | skill | lesson
  scope          TEXT    NOT NULL,   -- global | user | agent | project
  scope_ref      TEXT,
  title          TEXT,
  body           TEXT    NOT NULL,
  summary        TEXT,
  tags           TEXT    NOT NULL DEFAULT '[]',
  salience       REAL    NOT NULL DEFAULT 0.5,
  confidence     REAL    NOT NULL DEFAULT 0.5,
  hits           INTEGER NOT NULL DEFAULT 0,
  status         TEXT    NOT NULL DEFAULT 'active',  -- active | pinned | archived
  source_run_id  TEXT,
  source_task_id TEXT,
  created_at     INTEGER NOT NULL,
  last_hit_at    INTEGER,
  expires_at     INTEGER
);
CREATE INDEX IF NOT EXISTS idx_mem_kind_scope ON memories(kind, scope, status);
CREATE INDEX IF NOT EXISTS idx_mem_salience   ON memories(salience DESC, last_hit_at DESC);

-- 召回日志（append-only，像 events 一样只写不改）。
-- 每轮拆解前给池子里每条经验打的分都落一行：没有它，调排序权重（Ochiai
-- 阈值、半衰期）永远是盲调 —— 你看不到"哪条该被注入而没被注入"。
-- injected=1 的行就是那次真正进 prompt 的；reason: ranked=按分选中,
-- fallback=全不相关退回最近 N 条（分数没参与，记 0）。
CREATE TABLE IF NOT EXISTS memory_recalls (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id      TEXT    NOT NULL,
  lesson_id   TEXT    NOT NULL,
  score       REAL    NOT NULL,
  injected    INTEGER NOT NULL,          -- 0/1
  reason      TEXT    NOT NULL,          -- ranked | fallback | skill | pattern | superseded
  recalled_at INTEGER NOT NULL,
  -- 经验到底有没有被模型用上（NULL = 没观测到，1 = 有证据，0 = 有证据说没用上）。
  -- **必须允许 NULL**：把"没观测"记成"没采用"会让权重一路跌到地板，
  -- 这是静默毁数据，不是保守。
  adopted     INTEGER
);
CREATE INDEX IF NOT EXISTS idx_recalls_run    ON memory_recalls(run_id);
CREATE INDEX IF NOT EXISTS idx_recalls_lesson ON memory_recalls(lesson_id);

-- ---------------------------------------------------------------------------
-- 记忆写入流水（append-only）
--
-- 源码有 git（第十九批 git init 了），但 git 管的是文件，管不到**运行时库里的一行记忆**：
-- 库里有会话、档案、召回日志，diff 不出"哪条事实改了"。所以记忆侧自建这份流水。
-- 每次 add / update / archive 都留一行；rollback 取最近一条 old_body 复原，再记一条 restore。
-- 没有它，agent 改错自己的记忆之后，连"改之前长什么样"都不可复现。
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS memory_edits (
  id        INTEGER PRIMARY KEY AUTOINCREMENT,
  memory_id TEXT    NOT NULL,
  op        TEXT    NOT NULL,          -- add | update | delete | archive | restore
  old_body  TEXT,
  new_body  TEXT,
  reason    TEXT    NOT NULL DEFAULT '',
  actor     TEXT    NOT NULL DEFAULT 'agent',  -- human | agent | auto
  run_id    TEXT,
  ts        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_edits_memory ON memory_edits(memory_id, ts);

-- ---------------------------------------------------------------------------
-- 技能上/下线流水（append-only）
--
-- memory_edits 的 old_body/new_body 是**正文**，rollback 会拿 old_body 复原记忆。
-- 把状态变更塞进同一张表会让一次"退回草稿"在回滚时被误当成正文修改，
-- 所以状态单独一张表：只记 draft/active/pinned/archived 的迁移，不碰正文。
-- 没有它，"这条技能什么时候上线的、是谁退回的"在库里不可复现。
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS memory_status_edits (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  memory_id  TEXT    NOT NULL,
  kind       TEXT    NOT NULL,
  old_status TEXT,
  new_status TEXT    NOT NULL,
  actor      TEXT    NOT NULL DEFAULT 'human',  -- human | agent | auto
  reason     TEXT    NOT NULL DEFAULT '',
  ts         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_status_edits_memory ON memory_status_edits(memory_id, ts);

-- ---------------------------------------------------------------------------
-- 记忆全文检索
--
-- 中文不能直接用默认分词：unicode61 会把整句当一个 token，等于没建索引。
-- 写入侧把正文切成字符 bigram 用空格连起来（"周报" → "周报" 本身就是一个
-- bigram），查询侧同样切法再拼 FTS 查询 —— 零外部分词器，2 字词也能命中。
-- ---------------------------------------------------------------------------
CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
  memory_id UNINDEXED,
  search_text
);

-- 事实层（kind = env | project）的排序索引。与经验池共用 memories 表，
-- 但查询侧互不越界：经验只认 kind='lesson'，事实只认 env/project。
CREATE INDEX IF NOT EXISTS idx_mem_facts ON memories(kind, status, created_at);

-- ---------------------------------------------------------------------------
-- 视图
-- ---------------------------------------------------------------------------
DROP VIEW IF EXISTS v_run_timeline;
CREATE VIEW v_run_timeline AS
SELECT
  e.run_id,
  e.seq,
  e.ts,
  e.type,
  e.origin,
  e.target,
  -- append 时已算好归属，这里做兜底，保证老数据也查得出来
  COALESCE(e.task_id,
           json_extract(e.payload, '$.payload.taskId'),
           json_extract(e.payload, '$.payload.task.id')) AS task_id,
  COALESCE(e.agent_id,
           json_extract(e.payload, '$.payload.agentId')) AS agent_id,
  json_extract(e.payload, '$.payload.attempt')  AS attempt,
  json_extract(e.payload, '$.payload.decision') AS decision,
  json_extract(e.payload, '$.payload.score')    AS score
FROM events e;

DROP VIEW IF EXISTS v_run_summary;
CREATE VIEW v_run_summary AS
SELECT
  run_id,
  COUNT(*)                                                          AS events,
  MAX(seq)                                                          AS last_seq,
  MIN(ts)                                                           AS started_at,
  MAX(ts)                                                           AS last_event_at,
  SUM(CASE WHEN type = 'task.completed'      THEN 1 ELSE 0 END)     AS tasks_done,
  SUM(CASE WHEN type = 'task.rejected'       THEN 1 ELSE 0 END)     AS rejections,
  SUM(CASE WHEN type = 'approval.requested'  THEN 1 ELSE 0 END)     AS approvals_asked,
  SUM(CASE WHEN type = 'approval.resolved'   THEN 1 ELSE 0 END)     AS approvals_resolved,
  SUM(CASE WHEN type = 'error'               THEN 1 ELSE 0 END)     AS errors
FROM events
GROUP BY run_id;

-- 每个 Agent 的最后状态（窗口函数，SQLite 3.25+）
DROP VIEW IF EXISTS v_agent_states;
CREATE VIEW v_agent_states AS
SELECT run_id, agent_id, state, ts
FROM (
  SELECT
    run_id,
    agent_id,
    json_extract(payload, '$.payload.state') AS state,
    ts,
    ROW_NUMBER() OVER (PARTITION BY run_id, agent_id ORDER BY seq DESC) AS rn
  FROM events
  WHERE type = 'agent.status' AND agent_id IS NOT NULL
)
WHERE rn = 1;

-- 记忆新鲜度：salience 随时间线性衰减，但留 0.2 地板。
-- 早期版本衰减到 0，导致任何超过 120 天的记忆得分归零 —— 等于永久作废用户偏好，
-- 这是个会静默毁数据的坑。pinned 条目不衰减。
DROP VIEW IF EXISTS v_memory_freshness;
CREATE VIEW v_memory_freshness AS
SELECT
  m.id,
  m.kind,
  m.scope,
  m.status,
  m.summary,
  m.salience,
  CAST((CAST(strftime('%s', 'now') AS INTEGER) * 1000 - COALESCE(m.last_hit_at, m.created_at))
       / 86400000 AS INTEGER) AS age_days,
  ROUND(
    m.salience
    * CASE
        WHEN m.status = 'pinned' THEN 1.0
        ELSE MAX(0.2, 1.0 - MIN(1.0,
             (CAST(strftime('%s', 'now') AS INTEGER) * 1000 - COALESCE(m.last_hit_at, m.created_at))
             / (1000.0 * 86400 * 180)))
      END
    * (0.5 + 0.5 * m.confidence)
  , 4) AS effective_score
FROM memories m
WHERE m.status != 'archived'
ORDER BY effective_score DESC;

-- 网络出口定位观测（常住地推断用）。
-- 只记"没点名城市、按 IP 定位"的那几次：用户点名查北京不算住在北京。
-- hits 到阈值才由 serve 提升成一条 env 事实；promoted 防重复提升。
-- 设计成独立小表而不是直接写 memories：观测是原始数据（可能有很多城市），
-- 事实是结论（只该有一条"当前常住地"）。
CREATE TABLE IF NOT EXISTS place_obs (
  city        TEXT PRIMARY KEY,
  region      TEXT NOT NULL DEFAULT '',
  country     TEXT NOT NULL DEFAULT '',
  hits        INTEGER NOT NULL DEFAULT 0,
  first_seen  INTEGER NOT NULL,
  last_seen   INTEGER NOT NULL,
  promoted    INTEGER NOT NULL DEFAULT 0
);

-- ---------------------------------------------------------------------------
-- 主体台账（第一步：实体 + 事件）
--
-- entities 是"当前状态"的物化视图，entity_events 是唯一真相：
-- 每一条变更都追加一行，撤销 = 再写一条反向事件，绝不 UPDATE/DELETE 历史。
-- 名称不用 slug：用户说的是中文，id 直接 `kind:name`，SQLite 存得下也不难读。
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS entities (
  id         TEXT PRIMARY KEY,
  kind       TEXT NOT NULL,
  name       TEXT NOT NULL,
  attrs      TEXT NOT NULL DEFAULT '{}',
  status     TEXT NOT NULL DEFAULT 'active',
  dept       TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_entities_kind ON entities(kind, updated_at DESC);

CREATE TABLE IF NOT EXISTS entity_events (
  id        TEXT PRIMARY KEY,
  entity_id TEXT NOT NULL,
  kind      TEXT NOT NULL,             -- update | note | decision | measure | revert
  body      TEXT NOT NULL,
  payload   TEXT,                      -- 本次变更的 attrs 补丁（JSON）
  source    TEXT NOT NULL DEFAULT 'run', -- run | manual | external
  -- 谁记的：Agent id 或账号名。空 = 老数据/系统自动，界面不显示
  actor     TEXT NOT NULL DEFAULT '',
  run_id    TEXT,
  at        INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_entity_events_entity ON entity_events(entity_id, at DESC);

-- 工作项：项目里"还没干完的事"。第二步才接工具，先把形状定下来。
CREATE TABLE IF NOT EXISTS work_items (
  id               TEXT PRIMARY KEY,
  project          TEXT NOT NULL DEFAULT '',
  title            TEXT NOT NULL,
  -- todo | doing | review | done | dropped | suggested | blocked | waiting_human | archived
  state            TEXT NOT NULL DEFAULT 'todo',
  owner_agent      TEXT NOT NULL DEFAULT '',
  dept             TEXT NOT NULL DEFAULT '',
  progress         INTEGER NOT NULL DEFAULT 0,
  due_at           INTEGER,
  deps             TEXT NOT NULL DEFAULT '[]',
  created_from_run TEXT,
  -- 谁登记、谁收单（agent id）。账号表把 agent 翻成"人"，审计才落得到人头上。
  opened_by        TEXT NOT NULL DEFAULT '',
  closed_by        TEXT NOT NULL DEFAULT '',
  updated_at       INTEGER NOT NULL,
  -- 任务背景/验收说明，避免只剩一句标题。
  description      TEXT NOT NULL DEFAULT '',
  -- human | agent | suggestion；suggestion 表示先提议、等人接受再开工。
  source           TEXT NOT NULL DEFAULT 'human',
  -- 幂等键：同源事件重复登记时更新同一条，不要长出重复工单。
  task_key         TEXT NOT NULL DEFAULT '',
  -- 续接键：被阻塞/等待人工后，下一轮按它找到同一件事继续。
  continuity_key   TEXT NOT NULL DEFAULT '',
  -- 需要人回答/审批的具体问题；空 = 不卡在等人工。
  open_ask         TEXT NOT NULL DEFAULT '',
  -- 最近一次进度回报（短文本）。
  last_report      TEXT NOT NULL DEFAULT '',
  -- 最近一次验收打回的意见（重新提交验收时清空）。
  review_note      TEXT NOT NULL DEFAULT '',
  -- 权限与模型快照（JSON）：归档/回查时知道这件事当时按什么口径跑。
  permission_snapshot TEXT NOT NULL DEFAULT '{}',
  model_snapshot  TEXT NOT NULL DEFAULT '{}',
  accepted_at      INTEGER,
  decided_at       INTEGER,
  -- 追加式证据（JSON 数组：桌面动作确认/核验/截图等），不随状态流转清空。
  evidence         TEXT NOT NULL DEFAULT '[]'
);

-- 工单决策审计：控制面动作流水，append-only。work_items 只留当前状态，
-- 谁在什么时间把建议单变成待办/拒绝/阻塞/等人/归档，由这张表保留历史。
CREATE TABLE IF NOT EXISTS work_decisions (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  work_id     TEXT NOT NULL,
  from_state  TEXT NOT NULL DEFAULT '',
  to_state    TEXT NOT NULL,
  actor       TEXT NOT NULL DEFAULT '',
  open_ask    TEXT NOT NULL DEFAULT '',
  -- Agent 做决策时所在的一轮；成本归因用它把这一轮花销记到这张工单上。
  run_id      TEXT NOT NULL DEFAULT '',
  decided_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_work_decisions_work ON work_decisions(work_id, decided_at DESC);

-- 成本/度量：每个 run 按项目与部门归集，工作台的度量页读它。
CREATE TABLE IF NOT EXISTS metrics (
  id          TEXT PRIMARY KEY,
  run_id      TEXT NOT NULL,
  project     TEXT NOT NULL DEFAULT '',
  department  TEXT NOT NULL DEFAULT '',
  tokens_in   INTEGER NOT NULL DEFAULT 0,
  tokens_out  INTEGER NOT NULL DEFAULT 0,
  cost_usd    REAL NOT NULL DEFAULT 0,
  duration_ms INTEGER NOT NULL DEFAULT 0,
  at          INTEGER NOT NULL
);


-- ---------------------------------------------------------------------------
-- 回合后抽取的候选事实（待确认队列）
--
-- 模型在每轮结束后自己"看出"的东西一律先进这里，不直接写台账：
-- 推断错一条，后面每一轮都会拿它当前提，而用户根本不知道它记了什么。
-- 托管档（approval=steward）才自动采纳，其余档位等人在台账页点一下。
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS fact_candidates (
  id         TEXT PRIMARY KEY,
  kind       TEXT NOT NULL,
  name       TEXT NOT NULL,
  body       TEXT NOT NULL,
  attrs      TEXT NOT NULL DEFAULT '{}',
  confidence REAL NOT NULL DEFAULT 0.5,
  source     TEXT NOT NULL DEFAULT 'capture',  -- capture | steward
  run_id     TEXT,
  status     TEXT NOT NULL DEFAULT 'pending',  -- pending | accepted | rejected
  created_at INTEGER NOT NULL,
  decided_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_cand_status ON fact_candidates(status, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_cand_entity ON fact_candidates(kind, name);

-- ---------------------------------------------------------------------------
-- 知识库：用户丢进来的长文/资料，切成段后 bigram 全文检索
--
-- 为什么不用向量库：中文场景下把每段切成字符 bigram 丢进 FTS5，已经能覆盖
-- "记得大概写过什么"这类检索；向量库要多一个常驻进程、一份模型文件，
-- 还得处理与台账/记忆同一套来源标注。先把"能查到 + 能引用到段落"做通。
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS kb_docs (
  id         TEXT PRIMARY KEY,
  title      TEXT NOT NULL,
  source     TEXT NOT NULL DEFAULT '',
  project    TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_kb_docs_time ON kb_docs(updated_at DESC);

CREATE TABLE IF NOT EXISTS kb_chunks (
  id      TEXT PRIMARY KEY,
  doc_id  TEXT NOT NULL,
  ord     INTEGER NOT NULL,
  heading TEXT NOT NULL DEFAULT '',
  text    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_kb_chunks_doc ON kb_chunks(doc_id, ord);

CREATE VIRTUAL TABLE IF NOT EXISTS kb_fts USING fts5(
  chunk_id UNINDEXED,
  search_text
);

-- ---------------------------------------------------------------------------
-- 账号（人）
--
-- 组织模型里"人"和"Agent"是两层：Agent 是岗位与执行者，账号是坐在这个岗位上的人。
-- 一个账号最多绑一个 Agent（员工蒸馏 Agent），一个部门可以只挂一个 Agent 蒸馏整部门。
-- 现在只做本地账号表（不做登录），先把"人 ↔ Agent ↔ 部门"的关系落成数据。
-- ---------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS accounts (
  id         TEXT PRIMARY KEY,
  name       TEXT NOT NULL,
  department TEXT NOT NULL DEFAULT '',
  agent_id   TEXT NOT NULL DEFAULT '',
  note       TEXT NOT NULL DEFAULT '',
  -- 这个人的习惯/偏好：托管时绑定的 Agent 照着它做判断
  habits     TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_accounts_agent ON accounts(agent_id);



