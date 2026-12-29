# 贡献指南

欢迎 Issue、设计讨论和 Pull Request。TokenBuddy 仍处于早期阶段，提交改动前请先确认方向和边界。

## 开发环境

- Windows 10/11（正式支持平台；其它平台尚未验证）
- Rust 1.85+
- Node.js 18+
- Microsoft Edge WebView2 Runtime（桌面窗口需要）
- Git（工作台的项目进度与提交时间线功能需要）
- 可选：LM Studio、llama.cpp、Ollama 或任意 OpenAI 兼容端点

```powershell
# 前端
cd web
npm ci
npm run build

# 后端与桌面壳
cd ..
cargo build --release --bin tokenbuddy
.\target\release\tokenbuddy.exe
```

只跑后端服务：

```powershell
cargo run --bin tokenbuddy -- --serve
```

前端热更新：

```powershell
cd web
npm run dev
```

## 提交前自检

```powershell
# 后端
cargo test --offline --lib

# 前端
cd web
.\node_modules\.bin\tsc.cmd --noEmit
npm run build
```

若改动涉及端到端链路，请运行对应脚本：

```powershell
node tools/e2e-tools.mjs
node tools/e2e-memory.mjs
node tools/e2e-shell-rollback.mjs
```

部分脚本会启动本地测试服务或假模型端点，不会修改 `data/harness.db`；运行前请看脚本顶部说明。

## 设计约束

1. **事件流是唯一真相源**：业务状态变化先成为事件，界面通过事件流投影得到，不另存一份聊天记录或看板状态。
2. **只有 `EventBus` 写事件**：core 层不直接向订阅者推送状态；payload 必须可 JSON 序列化。
3. **工具层统一管副作用**：风险分级写在工具自身，审批在 `ToolRegistry` 统一拦截；路径操作经过 `Workspace` 沙箱。
4. **界面层可替换**：删掉 `web/` 不影响内核运行；不要在主助理逻辑里写界面判断。
5. **新增事件类型**要同步 `kind()` / `visual_effect()` / `task_ref()`，让编译器帮忙守边界。
6. **不提交本地数据**：`data/`、`build/`、`target/`、`web/node_modules/`、`web/dist/`、日志、截图、临时脚本和本机路径都应在 `.gitignore` 内。

## 代码风格

- Rust 使用 `cargo fmt` 默认风格，遵循现有模块边界。
- 前端使用 React + TypeScript + Zustand，不引入 UI 框架；状态与协议类型放在现有类型文件中。
- 注释写“为什么这样做”以及踩过的坑，不写复述代码的字面意思。
- 用户可见文案以中文为主，保持简洁明确。

## 提交与许可

提交 PR 即表示你同意以项目的 **LiuFenCN NonCommercial Attribution License 1.0** 发布你的贡献，并授予作者 LiuFenCN 在商业授权协议中再许可该贡献的权利（见 [LICENSE](LICENSE)）。请确保你有权提交相关内容，不包含第三方闭源代码、未授权素材或个人隐私数据。