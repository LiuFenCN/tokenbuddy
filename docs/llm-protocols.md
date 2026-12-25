# 三种端点协议：差在哪、复杂任务该用哪个

> 实测环境：本机 LM Studio（`127.0.0.1:6677`），模型 `google/gemma-4-e2b`（2B 级、带思考过程）。
> 实测时间 2026-11-16。结论只对"本地 LM Studio + 小模型"这组条件负责，云厂商的
> OpenAI / Anthropic 实现另有差异，见文末"边界"。

## 1. 三个标签对应三个真实端点

| 标签 | 端点 | 谁在用 | 本质 |
|---|---|---|---|
| **LM Studio API** | `POST /api/v0/chat/completions`（模型列表 `GET /api/v0/models`） | 只在本机 LM Studio | LM Studio 自己的运行时接口，消息形状接近 OpenAI，但**带本地运行时元数据** |
| **OpenAI-compatible** | `POST /v1/chat/completions`（`GET /v1/models`） | 几乎所有客户端 | 事实标准，兼容层最厚 |
| **Anthropic-compatible** | `POST /v1/messages` | Claude 生态客户端 | 内容块 + 顶层 `system`，语义更接近 Claude 原生 |

三条都能通（`Invoke-RestMethod` 实测 200），差异不在"能不能调"，在**约束能力和可移植性**。

## 2. 实测差异

| 能力 | LM Studio 原生 | OpenAI-compatible | Anthropic-compatible |
|---|---|---|---|
| 基础对话 | ✅ | ✅ | ✅ |
| 顶层 `system` 独立字段 | ❌（作为 system 消息） | ❌（作为 system 消息） | ✅（独立字段，权重更高） |
| 工具调用 | 未单独验（模型能力列表里有 `tool_use`） | ✅（本项目主链路在用） | 协议支持 `tool_use` / `tool_result` 块（本项目已实现解析） |
| **强制 JSON Schema** | ✅ 实测 `response_format.json_schema` 返回干净 `{"ok":true}` | ✅ 同一份 schema 也生效（`json_schema` 被接受） | ❌ 没有 `response_format`，靠 prompt；实测返回**带代码围栏**的 JSON |
| `json_object` 简写 | —（未测） | ❌ 本机 shim 400：`'response_format.type' must be 'json_schema' or 'text'` | — |
| 思考过程 | `reasoning_content` 字段 | `reasoning_content` 字段 | 实测无（正文里只有答案；Claude 原生有 `thinking` 块） |
| 用量字段 | `usage`（同 OpenAI） | `usage`（prompt/completion tokens） | `input_tokens` / `output_tokens` / `cache_read_input_tokens` |
| 模型元数据 | `state`（loaded/not-loaded）、`loaded_context_length`、`quantization`、`capabilities` | 只有 `id` | 只有 `id` |
| 可移植性 | ❌ 只有 LM Studio | ✅ 最广 | ⚠️ 有 Claude 系的地方就有，但本地 shim 功能不全 |

三条实测里最重要的两条：

1. **`json_object` 已经是过时写法。** 本机 OpenAI 兼容层明确要求 `json_schema` 或 `text`。
   这也是 C1 撞到的 400（已用"去字段重发"兜住），但更好的做法是直接发 `json_schema`。
2. **Anthropic 兼容层没有结构化输出。** 同样一句"输出 JSON"，它返回：
   ```
   ```json
   { "ok": true }
   ```
   ```
   解析端必须自己剥围栏（本项目 `extract_json` 已经在做）。对小模型来说，
   这比 schema 约束少了一层保险。

## 3. 复杂任务该用哪个

**主链路：OpenAI-compatible。** 理由不是"名气大"，是这三件事同时成立：

- **工具调用**是 Agent 的基本盘，OpenAI 形状的工具消息（`tool_calls` / `role:tool`）
  所有本地和云端服务都认；
- **`json_schema` 约束解码**可用（本机实测），这是小模型最需要的保险 ——
  它不需要"更聪明"，只需要"格式不许跑偏"；
- **换端点不换代码**：vLLM、Ollama、llama.cpp、各云厂商都能接。

**什么时候值得切 Anthropic-compatible：**

- 用 Claude 系模型，需要 `system` 权重、`thinking` 块、prompt cache（`cache_read_input_tokens`）；
- 交付里工具结果是"块"结构（一个 user 消息里多个 `tool_result`），Anthropic 表达更自然；
- 不需要强制 schema（或愿意自己剥围栏）。

**LM Studio 原生接口的定位：本地运维，不进 Agent 循环。**

- 它多给的 `state` / `loaded_context_length` / `capabilities` 正是设置页
  「模型探测」想要的东西（本项目现在是通过 `/v1/models` + 试跑探测上下文窗口，
  原生接口能少一次试跑）；
- 它绑定单一厂商，写进主链路等于把"换个本地服务"变成改代码。

## 4. 对 TokenBuddy 的具体建议

1. **协议默认保持 `Protocol::OpenAi`**（现状）。已有 `Protocol::Anthropic` 实现，
   换 Claude 时不用改架构。
2. **`json: true` 已从 `json_object` 升成宽松 `json_schema`（已落地）。**
   发的是 `{"type":"json_schema","json_schema":{"name":"harness_object","schema":{"type":"object"}}}`：
   只约束"必须是一个 JSON 对象"，不规定字段（拆解图 / 验收评分 / 整理裁决形状差别太大，
   统一约定字段会逼死其中一个调用方）。本机实测返回干净 JSON、不带围栏；
   仍保留"400 且报文提到 `response_format` 就去字段重发一次"的兜底。
3. **Anthropic 解析要对 `thinking` 块做防御**：只取 `text` 块、忽略 `thinking`；
   若整条只有 `thinking` 没有 `text`，要当成"没答"而不是空交付。
   （本机 shim 没有暴露 `thinking`，所以这条先记为待验证，不假装验过。）
4. **原生接口只在设置页用**：读模型加载状态、量化、能力，决定"要不要先加载模型"。

## 5. 边界

- 本机 shim 的 `json_schema` 生效，不代表所有 OpenAI 兼容服务都支持
  （vLLM 支持 `guided_json`、Ollama 支持 `format`，名字不同）。
  `openai_chat` 已保留"400 且报文提到 `response_format` 就去字段重发一次"的退路。
- 本机的 Anthropic 兼容层是 LM Studio 实现的子集，不代表 Anthropic 官方能力
  （官方有 `thinking`、`cache_control`、`tools` 的完整语义）。
- 小模型的问题（省略字段、思考吃 token）是模型问题，不是协议问题 ——
  换协议不会让它变聪明，只会改变"约束能不能加上"。
