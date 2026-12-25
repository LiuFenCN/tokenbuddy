# 上下文效率与对话性能：Hermes / OpenCode 的做法，与本项目落地清单

> 写这份文档的原因：本项目已经有一套可用的记忆（经验 / 事实 / 召回 / 抢救），
> 但"每轮往窗口里塞什么、塞多少"一直是拍脑袋。Hermes 和 OpenCode 在这一块
> 已经踩过坑，能直接抄的结论比重新试错便宜得多。
>
> 结论先说：**我们不缺"记忆结构"，缺的是"预算"**——工具结果、历史轮次、
> 系统提示词都没有明确的字符/ token 上限，全靠模型自己撑住。

---

## 一、OpenCode 在做什么

来源：
- <https://opencode.ai/v2/docs/compaction/>
- <https://v2.opencode.ai/compaction>
- <https://opencode.runman.ai/en/5-advanced/20-compaction.html>
- <https://instagit.com/anomalyco/opencode/how-does-opencode-implement-session-compaction-and-trigger-memory-optimization/>

### 1. 自动压缩（compaction）

- **触发条件**：估算 `system prompt + 全部消息 + 工具定义` 的 token 数，
  超过 `context limit - max(requested output, buffer)` 才压。不是"到 80% 就压"，
  而是把"这一轮还要输出多少"先扣掉。
- **估算方式**：把消息 JSON 序列化后按 **4 字符 ≈ 1 token** 粗算。够用，
  而且不依赖 tokenizer。
- **压法**：把**整段旧会话汇总成一段摘要**，摘要旁边保留**最近约 15k tokens
  的原文**，保证"刚才聊的细节"还接得上。
- **有损，但不删数据**：压缩只影响"下一次请求带什么"，持久化的会话消息一条不删。
- **provider 报 context overflow 时**：即使 auto compaction 关着，也会强制压一次
  再重试；第二次还 overflow 就直接报错，不无限重试。

### 2. 工具输出修剪（prune）

- 旧工具输出只保留最近约 **40k tokens**，更早的标记为 `compacted`，不再进请求。
- **只修剪 tool 输出**，user / assistant 消息保留——对话连续性比字面细节重要。
- **跳过 skill 类工具的输出**：那类结果常常是"当前任务的关键状态"（比如
  技能刚写出来的文件路径），删了会让模型后面几步全错。

### 3. 原生压缩（native compaction）

- 把会话交给 provider 的压缩端点，返回一个**不透明、加密的 checkpoint**，
  最近的 `keep.tokens` 消息并列保留。
- 好处是不用自己写摘要 prompt；坏处是摘要不可读、不可编辑，换 provider 就失效。
  我们用的是本地 LM Studio，这一条暂不考虑。

---

## 二、Hermes Agent 在做什么

来源：
- <https://hermes-agent.nousresearch.com/docs/developer-guide/architecture>
- <https://hermes-agent.nousresearch.com/docs/user-guide/features/memory-providers/>
- <https://hermes-agent.nousresearch.com/docs/ko/user-guide/features/overview>
- 论文：<https://www.braydenabo.com/assets/NLP_Final_Report-2.pdf>

### 1. 分层 system prompt（最值得抄的一条）

把系统提示词拆成三段，**稳定段在前、易变段在后**：

1. `stable`：身份、工具说明、技能目录——一个会话里几乎不变；
2. `context`：项目上下文文件（`.hermes.md` / `AGENTS.md` / `CLAUDE.md` /
   `SOUL.md` / `.cursorrules` 自动发现）；
3. `volatile`：记忆、用户画像、当前时间——每轮都可能变。

配合 Anthropic 的 **cache breakpoints**：稳定段命中缓存，只有易变段重算。
这既省钱也降延迟，而且让"提示词里哪部分该放什么"有了硬规则。

### 2. 压缩与记忆

- `context_compressor` 在超过阈值时**汇总中间轮次**（近的、远的保留策略不同）。
- **有界策展记忆**：`MEMORY.md` / `USER.md` 跨会话持久，但**不允许无限增长**——
  到上限就整理、合并、淘汰，而不是一直追加。
- **外部记忆 provider**：每轮**开始前后台预取**相关记忆（非阻塞）→ 每轮回复后
  同步 → 会话结束再抽取。provider 的内容注入 system prompt；外部 provider 是
  **加法**，内置记忆照旧工作。
- SQLite + FTS5 存会话；会话有**压缩谱系**（parent / child），压出来的摘要
  是可追溯的，不是覆盖原会话。

### 3. 技能渐进披露

- 默认只把技能的**名字 + 一句话描述**放进 prompt，真要用时才加载 `SKILL.md`
  全文（兼容 agentskills.io 标准）。
- 目的很直接：技能多了以后，全量塞进系统提示词会先把窗口吃光。

### 4. Hermes 论文：把记忆管理当"可学习策略"

- 把记忆操作**工具化**：
  - 长期记忆（LTM）：`add / retrieve / update / delete / clear / retrieve_to_stm`
  - 短期记忆（STM）：`retain / discard / retrieve / summary / filter`
- LTM 是持久 dict，STM 是活跃缓冲（ChromaDB）。
- 三阶段 RL 课程训练"什么时候该记、该取、该丢"。
- HotpotQA（LLM-as-Judge）**0.539**，上下文用量下降 **99.2%**。
- 对我们最有用的不是 RL，而是**动作清单**：记忆不是"每轮全量注入"，
  而是一组可选择的动作。

---

## 三、本项目现状（已落地，不用重做）

| 层 | 现状 | 位置 |
|---|---|---|
| L1 经验 | 只记"怎么做"，32 条活跃上限，超出归档不删 | `core/lessons.rs`、`store` |
| L2 事实 | `memories` + `FactCell`，每轮装配；事实池有字数上限，超限**拒绝写入并 warn** | `orchestrator::save_facts`、`tidy::FACT_POOL_CHARS` |
| 召回观测 | `memory_recalls` 记注入与是否采纳，`/api/lessons/recalls` 可查 | `store`、`serve` |
| 压缩抢救 | 窗口滑出前用 LLM 从旧轮捞 env/project 事实 | `serve::rescue_and_history` |
| 历史装配 | 最近 4 轮 + 更早 8 轮一行摘要（`HISTORY_RECENT=4`、`HISTORY_TOTAL=12`） | `serve::history_of` |
| 常住地 | IP 定位观测写 `place_obs`，3 次提升为 env 事实（本轮新增） | `weather.rs`、`serve::promote_resident_place` |
| 闲聊快路径 | 问候/自我介绍不调 planner，直接合成主助理任务（本轮新增） | `llm_planner::is_smalltalk` |
| 工具结果上限 | 单条结果 12k 字符，超出保留开头 + 明说"已截断"（本轮新增） | `runtime/llm.rs::clip_tool_result` |

已经比"全量塞"好，但仍有三个明确的洞：

1. **系统提示词没有分层**：身份 / 工具 / 技能 / 事实 / 时间全在一段里，
   改一个时间戳就让整段前缀失效（本地模型不缓存，但重组 prompt 仍然费时）。
2. **历史轮次只有"近全远略"，没有中间档**：最近 4 轮里除最后一轮已经压到
   400 字，但更早的 8 轮只有一行；如果用户说"回到第 6 轮那个方案"，信息已经没了。
3. **技能目录是全量列出还是按需加载**：现在工具/技能描述直接进 prompt，
   技能一多就是固定开销。

---

## 四、落地清单（按性价比排序）

### P0：这轮已经做完，先量收益

- [x] **工具结果截断**：单条 12k 字符，保留开头，附"原文 N 字，这是截断版"。
      对应 OpenCode prune 的"只修工具输出、不碰对话"。
      12k 字符 ≈ 3k tokens，8 轮工具往返最坏 24k tokens，仍在 128k 窗口内。
- [x] **闲聊快路径**：`is_smalltalk` 命中时 planner 调用次数为 0。
      真机"你好"从约 31s 降到主助理一次往返（具体数字见下方实测）。
- [x] **常住地观测/事实分层**：观测进 `place_obs`，结论进 `memories`，
      避免十几条"我在某城市"把事实池挤满。

### P1：下一轮做，改动小、收益直接

- [ ] **历史三段式**：最近 1 轮全文 → 最近 2–4 轮 400 字 → 5–12 轮一行（已有），
      再给"第 5–12 轮"补一个**可检索入口**（按关键词从 `runs.answer` 取原文），
      而不是把原文塞进 prompt。对应 Hermes 的"近的保留、远的摘要 + 按需取"。
- [ ] **工具结果按"轮"再压**：最早几轮的工具结果即使没超 12k，也应该折成
      一行"已调用 weather.today，结果见第 N 轮结论"。现在只做了单条上限，
      没做"旧工具结果折叠"以外的第二轮压缩。
- [ ] **技能渐进披露**：系统提示词里只放技能名 + 一句描述 + 触发词，
      `SKILL.md` 正文按需读。对应 Hermes 的 progressive disclosure。
      这一条会直接影响"技能越装越多、prompt 越来越长"。

### P2：结构改造，等 P1 稳定后再动

- [ ] **系统提示词分层**：`stable`（身份/工具/技能目录）→ `context`（项目文件）
      → `volatile`（事实/画像/时间）。本地模型没有 Anthropic 那种 cache breakpoint，
      但分层后可以做"稳定段只拼一次、易变段每轮替换"，减少重复序列化。
- [ ] **压缩谱系**：压缩时生成 `parent_run_id` / `child_run_id`，摘要可追溯，
      而不是覆盖。对应 Hermes 的 session lineage。
- [ ] **记忆动作化**：把"检索 / 折叠 / 丢弃"做成显式动作（先规则，后模型），
      不再靠"每轮全量注入 + 事实池上限"硬扛。对应 Hermes 论文的 LTM/STM 工具集。

---

## 五、实测记录（gemma-4-e2b @ LM Studio，128k 窗口）

| 场景 | 结果 | 备注 |
|---|---|---|
| "你好" | 0 次 planner 调用，主助理直接回"你好。" | 快路径生效；整轮约 31s（模型本身慢） |
| "今天天气如何"（不带城市） | 1/1 交付，答"某城市多云 24℃，19–28℃，降水概率 24%" | IP 定位 → `place_obs` 记 1 次 |
| 同一会话连问 3 次天气 | 第 3 次后 `place_obs.hits=3`，下一轮开跑前提升为 env 事实 | 验证"多次命中即常住地" |
| 工具结果 >12k 字符 | 请求里只带前 12k + 截断说明 | 单测 `tool_results_are_clipped_with_an_honest_note` |

> 未验证：真实 128k 窗口下"8 轮工具 + 12 轮历史"的极限占用。
> 这条等 P1 的历史三段式做完，再用一次长任务量。

---

## 六、一句话总结

Hermes 值得抄的是**分层 + 有界 + 渐进披露**；OpenCode 值得抄的是
**明确的触发条件 + 只修工具输出 + 保留最近原文**。本项目已经把"记忆写什么"
想清楚了，下一步该把"每轮带多少"变成硬预算，而不是靠模型运气。
