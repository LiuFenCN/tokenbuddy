<div align="center">
  <img src="assets/tokenbuddy.png" width="96" height="96" alt="TokenBuddy">
  <h1>TokenBuddy</h1>
  <p><strong>本地优先的桌面 AI Agent 工作台</strong><br>
  主助理拆活，子 Agent 并行执行；工具调用有审批，过程有事件流，经验能沉淀。</p>
  <p>
    <a href="LICENSE">License: LiuFenCN NonCommercial Attribution 1.0</a> ·
    Windows 10/11 · Rust + React
  </p>
</div>

TokenBuddy 不是又一个聊天框。它把一次任务当成一条可追踪的工程流水线：**主助理理解目标、拆解任务、派给子 Agent、验收交付、汇总给你**；文件、命令、网页、搜索、桌面操作等副作用统一收在工具层，经过风险分级和审批闸门；每次状态变化写入事件流，界面从事件流投影，而不是维护另一份“看起来差不多”的状态。

它默认连接本地模型（LM Studio / llama.cpp / Ollama），也支持 OpenAI、DeepSeek、Kimi、Claude、Gemini 等兼容或原生协议。所有会话、记忆、设置与工作区数据默认保存在本机 `data/`。

> 当前正式支持 **Windows 10/11**。macOS / Linux 尚未完成验证。

## 核心能力

| 能力 | 说明 |
|---|---|
| **主助理 + 子 Agent 团队** | 主助理先自己理解并执行，需要并行或分工时才派活；岗位、头像、说明书与工具权限可编辑，任务有硬校验/软验收、打回重做与交付物。 |
| **事件流驱动的内核** | 业务事件 append-only 写入 SQLite，状态可从事件重放重建；WebSocket 实时推送到界面，刷新或切换会话不会出现两套记录。 |
| **工具层与审批闸门** | 文件、Shell、HTTP、网页搜索、浏览器、桌面观察、MCP 等工具统一注册；风险分级写在工具自身，审批在注册表统一拦截。支持单次批准/拒绝、长期规则及审批审计。 |
| **工作区与撤销** | 文件工具以工作区为根；写盘前做快照，支持检查改动并回滚；工作区外读取需要单独授权。`shell.exec` 使用进程作业对象限制进程树/超时/资源，但它不是完整沙箱，见[安全策略](SECURITY.md)。 |
| **工作台 v2** | 独立全宽工作区：“需要我”聚合待审批、待追问、待验收、阻塞等事项，可直接处理；常驻工单详情展示改动 Diff、证据、时间线与决策；项目页显示 Git 进度、提交节点，并可对某条提交发起询问或登记意见。 |
| **持续记忆** | 经验（L1）、技能（L2）、错误模式（L3）、长期事实与助手档案；带召回对账、置信度/衰减、修改流水与回滚；可只读投影到 Obsidian。 |
| **多协议模型接入** | 文档对话支持 OpenAI 兼容（`/chat/completions`）、Anthropic 原生（`/messages`）、Gemini 原生（`generateContent`）；模型档位、上下文预算压缩、端点健康探测与备用 profile。 |
| **扩展入口** | 技能、插件、MCP、Hooks 与定时任务（Cron）集中在管理面板；工具执行与外部只读访问有审计和授权记录。 |
| **桌面体验** | Rust 内核 + 原生窗口（wry/tao + WebView2）同进程运行，单实例、托盘驻留、启动画面；前端为 React + Vite + Zustand，无 UI 框架。 |

## 快速开始

### 环境

- Windows 10/11（需要 Microsoft Edge WebView2 Runtime）
- Rust **1.85+**
- Node.js **18+**（仅构建前端需要）
- Git（工作台的项目进度与提交时间线功能需要）
- 一个模型端点：本地 LM Studio / llama.cpp / Ollama，或云端 API

### 1. 构建前端

```powershell
cd web
npm ci
npm run build
cd ..
```

### 2. 构建并启动桌面应用

```powershell
cargo build --release --bin tokenbuddy
.\target\release\tokenbuddy.exe
```

程序会在 `127.0.0.1:7717` 启动内核，并用原生窗口承载界面。`web/dist` 需要位于可执行文件的工作目录或上层目录（安装包会把两者并排安装）。

开发时可以只启动内核：

```powershell
cargo run --bin tokenbuddy -- --serve
```

另开终端运行前端热更新（Vite 会把 `/api` 和 `/ws` 代理到 `7717`）：

```powershell
cd web
npm run dev
```

### 3. 接入模型

首次打开「设置 → 模型」：

1. 选择接入方（LM Studio / llama.cpp 桌面端 / Ollama / Strata / OpenAI / DeepSeek / Kimi / Claude / Gemini / 自定义）；
2. 端点、模型名和 API Key（本地通常免 Key）；
3. 点击「测试这个端点」，确认返回真实状态后再开始任务。

本地 LM Studio 默认地址是 `http://127.0.0.1:1234/v1`；Ollama 是 `http://127.0.0.1:11434/v1`。也可以用环境变量覆盖（优先级：环境变量 > `data/settings.json` > 内置默认）：

| 变量 | 默认 | 说明 |
|---|---|---|
| `HARNESS_LLM_BASE_URL` | `http://127.0.0.1:1234/v1` | OpenAI 兼容地址，写到 `/v1` 为止 |
| `HARNESS_LLM_MODEL` | `local-model` | 模型名；LM Studio 可忽略，Ollama/云端需真实模型名 |
| `HARNESS_LLM_API_KEY` | 空 | 本地模型通常不需要 |
| `HARNESS_LLM_CONTEXT_WINDOW` | 自动探测 | 端点不报上下文窗口时手动钉死 |
| `HARNESS_DB` | `data/harness.db` | SQLite 数据库路径 |
| `HARNESS_ADDR` | `127.0.0.1:7717` | 内核监听地址 |
| `HARNESS_ENGINE` | 真实模型 | 设为 `mock` 可跑离线演示/测试 |

### 4. 安装包（可选）

仓库包含 NSIS 安装脚本 `installer/TokenBuddy.nsi`，会安装 `tokenbuddy.exe` 与 `web/dist`，并提示安装 WebView2：

```powershell
cd installer
makensis TokenBuddy.nsi
```

## 数据与安全

- **数据目录**：`data/`（SQLite 数据库、设置、会话、记忆、日志、快照等）。这是运行数据，不是源码，已在 `.gitignore` 中排除。
- **默认只监听本机**：`127.0.0.1:7717`。不要把服务直接暴露到公网；远程访问需要自行加反向代理、强认证与 HTTPS。
- **副作用需审批**：Shell、写文件、联网、桌面操作等走工具审批；`shell.exec` 不是完整沙箱，批准前请确认命令和工作目录。
- **工作区边界**：文件工具以工作区为根；外部只读目录需单独授权并留痕。
- **云端模型**：选择云端端点时，任务上下文与工具结果会发送给对应服务商，请按数据敏感度选择本地或云端模型。

完整说明见 [SECURITY.md](SECURITY.md)。

## 项目结构

```text
src/
  domain/        实体、事件契约、状态机与 reducer（零 IO）
  bus.rs         EventBus：分配 seq、先落库再广播
  store/         Store trait、内存实现、SQLite 实现
  core/          拆解/验收/调度、团队、记忆、技能、MCP、Hooks、定时与工作台数据
  runtime/       模型运行时、AgentRuntime 抽象、审批/追问 UI 通道
  tools/         工具层、注册表、风险分级、沙箱、快照与撤销
  server/        axum HTTP/WS、静态前端托管与 API
  bin/           tokenbuddy.exe 桌面壳与开发自检工具
web/             React + Vite + Zustand 前端
tests/           集成测试
tools/           端到端脚本、模型评测与界面截图脚本
sql/schema.sql   事件、记忆、任务等表结构与触发器
archive/         TypeScript v1 旧实现（仅作对照）
docs/            架构、记忆、协议与工作台设计文档
installer/       Windows NSIS 安装脚本
```

## 测试与验证

```powershell
# Rust 单元测试（不联网）
cargo test --offline --lib

# 前端类型检查与构建
cd web
.\node_modules\.bin\tsc.cmd --noEmit
npm run build
```

端到端脚本在 `tools/`，例如：

```powershell
node tools/e2e-tools.mjs          # 工具审批 + 写盘 + 撤销
node tools/e2e-memory.mjs         # 长期事实与记忆投影
node tools/e2e-shell-rollback.mjs # 命令副作用撤销
```

这些脚本使用临时数据库与假模型端点，不会改动你的 `data/harness.db`。更多约定见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 文档

- [架构方案](docs/architecture.md)
- [记忆系统设计](docs/memory-design.md)
- [模型协议说明](docs/llm-protocols.md)
- [工作区、记忆星图与子 Agent 能力](docs/workspace-and-graph.md)
- [上下文效率与性能笔记](docs/context-efficiency.md)

## 说明与边界

- 这是持续迭代中的工程原型，不是“全自动无需看管”的 Agent：审批、验收、回滚和记忆都以**人可检查**为前提。
- 本地小模型在工具调用、JSON 稳定性和长上下文上差异很大；接入前先跑「测试这个端点」与简单任务观察行为。
- 工作台的项目进度只读 Git（`git log` / `git status`），不会自动 commit/push；开发根目录默认不扫描，需在「设置 → 助手」显式配置。
- 启动背景/界面素材属于项目展示资源；替换或再分发时请遵守 [LICENSE](LICENSE) 及素材自身权利。

## 许可证

本项目采用 **LiuFenCN NonCommercial Attribution License 1.0**（SPDX：`LicenseRef-LiuFenCN-NonCommercial-1.0`，基于 PolyForm Noncommercial 1.0.0 + Additional Attribution Terms）发布，完整条款见 [LICENSE](LICENSE)，版权声明见 [NOTICE](NOTICE)，商业授权说明见 [COMMERCIAL.md](COMMERCIAL.md)。

- 非商业用途免费；任何分发副本和使用本软件的产品界面 / 关于页都必须展示仓库、作者和联系方式。
- 商业用途（包括企业内部生产使用、SaaS、收费产品、客户交付等）需事先取得作者书面授权：LiuFenCN（六六）· 792818521@qq.com · <https://github.com/LiuFenCN/tokenbuddy>。
- 2026-12-30 之前已发布的版本仍按原 AGPL-3.0 授权，已授予的权利不可撤销；详见 [LICENSE-CHANGE.md](LICENSE-CHANGE.md)。第三方依赖遵循各自许可证。

## 使用限制补充 / Use restrictions

- 不向 Anthropic, PBC 及其关联方、继承方，以及为其工作的员工、承包商、代理人，和为其利益运行的系统（包括 Claude、Claude Code 等）授予任何许可；详见 [LICENSE](LICENSE) 第 6 条。
- 不得用于宣扬、支持、美化、辩解或传播军国主义、日本军国主义、侵略战争、战争罪、反人类罪、恐怖主义等目的；详见 [LICENSE](LICENSE) 第 7 条。
- No license is granted to Anthropic, PBC and its affiliates, successors, agents, or systems (including Claude and Claude Code); see LICENSE Section 6. The Software may not be used for prohibited uses including militarism, Japanese militarism, wars of aggression, war crimes, crimes against humanity, or terrorism; see LICENSE Section 7.
