# 功能迭代待办

> 状态：现行待办索引（2026-12-23 更新），只保留尚未完成或计划开展的迭代项；早期已落地的方案文档（[团队协作增强](团队协作增强方案-2026-12-13.md)、[长程任务预算简化](长程任务预算简化方案-2026-12-13.md)、[桌面端实施](桌面端实施方案-2026-12-13.md)、[SSH 远程工作区](SSH远程工作区方案-2026-12-11.md)）保留在同目录供 ADR 与设计文档追溯。

| 顺序 | 事项 | 当前状态 | 目标与下一步 |
| --- | --- | --- | --- |
| 1 | Provider 协议分层与插件化重构 | 待设计/实施 | Core 收敛为仅内置 3 个通用标准协议（OpenAI Chat Completions / OpenAI Responses / Anthropic Messages）与通用 `web.read`；各厂商私有能力（对话方言、网页搜索、网页提取）统一由语义级 Provider 插件承载 |
| 2 | 内置浏览器与 Direct CDP 自动化插件（P1/P2） | P0（工具与 MCP 图片回传）已完成 | 基于已打通的工具多模态回传，补充 `tool` 常驻 Daemon 插件能力、纯 Rust Direct CDP 插件 `pa-browser`（复用系统 Chrome/Edge）、Origin 级会话审批与 WebUI 右栏 Screencast 接管面板 |
| 3 | Windows x64 / Ubuntu 22.04 桌面端实机点验 | 代码与打包脚本已就绪 | 在真实 Windows 桌面环境完成无边框顶栏拖动、托盘、原生对话框、长会话与可选 NSIS 安装包点验，并补 Ubuntu 22.04 基线 AppImage 复核 |
| 4 | OpenHarmony ARM64 平台适配 | 待前置条件确认 | 待确定 SDK、目标部署形态与权限 profile 后推进，详见[目标平台与验证矩阵](../02-系统规格需求/目标平台与验证矩阵.md) |

---

## 1. Provider 协议分层与插件化重构

### 背景与目标

将“通用行业线协议”与“单厂商私有方言及增值能力”解耦，使 Core 保持精简、不因厂商接口变化频繁修改核心枚举：

- **Core 内置范围**：只保留 OpenAI Chat Completions、OpenAI Responses、Anthropic Messages 三条通用协议，以及内置通用直连网页读取工具（`web.read`，含 SSRF/重定向/体积限制与 Ask 审批，作为无厂商依赖的兜底能力）。
- **Provider 插件范围**：各厂商特有协议、思考/续接字段、网页搜索（`web.search`）与服务端网页提取（`web.extract`）统一通过独立 Rust Provider 插件提供，以 DeepSeek Provider 插件作为首个完整实现。

### 核心拆解

1. **语义级 Provider 插件协议（stdio JSON-RPC）**：
   - 将当前仅做原始 HTTP 字节代理的传输壳升级为语义级接口：Core 向插件传入规范化消息序列、工具定义、思考档位与凭证/代理/超时；插件负责厂商请求拼装与流解析，回传规范化事件流（`text_delta`、`reasoning_delta`、`tool_call`、`usage`、续接载体、`done`）。
   - 插件同时按能力声明可选暴露 `web.search`（多查询并发、去重与裁剪）与 `web.extract`（服务端网页正文提取）。
2. **清单驱动能力声明**：
   - 插件通过 `plugin.json` 声明所支持的思考档位、视觉输入、搜索与网页提取能力，Core 与 WebUI「服务商与模型」页面动态读取，移除 Core 中对 `Profile::DeepSeek` 的硬编码分支。
3. **DeepSeek 迁移与历史兼容**：
   - 以原生 Rust 预置插件提供 DeepSeek 对话、网页搜索与网页提取能力并随包默认加载，消除运行时外部解释器依赖。
   - 保留对存量 `provider-catalog.json` 及历史 `request.snapshot` 中 `"profile": "deep_seek"` 记录的只读回放与迁移兼容，确保已有会话升级不断档。
4. **验证与文档同步**：
   - 补齐语义级协议契约测试、历史回放兼容测试与 WebUI 动态服务商配置回归；同步更新[模型服务商协议适配说明](../03-详细设计/模型服务商协议适配说明.md)、[插件接口参考](../04-插件接口文档/插件接口参考.md)与[架构决策记录](../03-详细设计/架构决策记录.md)。

---

## 2. 内置浏览器与 Direct CDP 自动化插件（P1/P2）

### 背景与目标

P0 已在 Core 与 WebUI 打通 MCP / 工具图片回传与缩略图预览（可直接配合官方 `playwright-mcp` / `chrome-devtools-mcp` 使用）。后续迭代旨在提供零 Node.js 依赖的一等浏览器自动化与可视接管体验，同时保持 Core 与插件边界清晰、不在 Tauri 壳内引入跨引擎（WebKitGTK / WebView2）子 WebView 复杂度：

1. **P1 — 常驻 `tool` 插件 + 纯 Rust Direct CDP 引擎 `pa-browser`**：
   - 为 `plugin_supervisor` 开放 `kind == "tool"` + `lifecycle == "daemon"` 常驻 JSON-RPC 会话（并支持通过插件私有数据目录交换大产物，避免撑爆 1 MiB 帧上限）。
   - 实现纯 Rust `plugins/browser/`（`pa-browser`），自动发现系统已安装的 Chrome / Edge / Chromium 并通过 WebSocket 直连 CDP（避免 `chromedriver` 与浏览器大版本锁死），提供导航、无障碍树快照（`Accessibility.getFullAXTree`）、点击/输入、截图与控制台/网络读取。
   - 在审批体系中补充 Origin 级会话授权（`origin_grant`），硬拒绝 PA 自身 WebUI loopback 地址、`file://`/`chrome://`/`javascript:`/`data:`、URL 内嵌凭据与工作区外文件上传。
2. **P2 — WebUI 右栏内置浏览器与人工接管面板**：
   - 在 WebUI 右栏新增浏览器标签页，基于 CDP `Page.startScreencast` 在 `<canvas>` 上实时预览并支持“接管交互”（人工输入密码/验证码或完成登录后交回模型），辅以一键弹出本机有头窗口与严格仅限 `localhost` 的开发预览模式，确保浏览器版、Linux WebKitGTK、Windows WebView2 与远程 SSH 体验完全一致。
3. **可选 P3**：
   - 按需扩展浏览器插件附着已有登录态，或以独立适配层兼容 W3C WebDriver（Firefox/Selenium）。
