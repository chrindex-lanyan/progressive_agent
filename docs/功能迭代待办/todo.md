# 功能迭代待办

> 本索引记录未完成的迭代项及下一步，2026-12-24 按 v0.2.16 核对。早期方案（[团队协作增强](团队协作增强方案-2026-12-13.md)、[长程任务预算简化](长程任务预算简化方案-2026-12-13.md)、[桌面端实施](桌面端实施方案-2026-12-13.md)、[SSH 远程工作区](SSH远程工作区方案-2026-12-11.md)）保留在同目录供架构决策与设计文档追溯。

| 顺序 | 事项 | 当前状态 | 目标与下一步 |
| --- | --- | --- | --- |
| 待验收 | [S1、S2、S3、S5](v0.2.16-功能全景与独立审核.md#design-results) | 已实现黑板草稿保护、自动续跑状态、跨平台检索和桌面退出调整。[S3 集中命中翻页](场景审查试点/README.md#linux-validation)已通过配套版本验收。用户确认 Debian 13 GNOME X11 的托盘误判已解决 | 按[桌面验收项](../../desktop/README.md#实机验收关注项)复核 AppIndicator、无托盘和扩展重启 |
| 暂缓 | [S6 长会话导出](v0.2.16-功能全景与独立审核.md#design) | 暂无实测卡顿证据，保留现有快照导出和大小上限 | 有实际长会话样本和性能需求时，先测导出耗时、峰值内存及并发写入延迟，再决定是否分段读取 |
| 待实测 | Responses 旧会话续接 | 已修复跨轮输出项 ID 冲突和同文消息误删，已通过离线回归 | 在原聚合网关上使用含修复的构建，保留旧会话并验证能连续续跑两步，工具结果只回填一次。见[续接兼容说明](../03-详细设计/模型服务商协议适配说明.md#responses-continuation) |
| 1 | Provider 协议分层与插件化重构 | 已有 DeepSeek 原生插件、对话传输及搜索。[旧版配置与回放基线](场景审查试点/README.md#provider-compatibility)已纳入回归 | 下一步定义版本化语义接口，一并处理 [S4 推理错误分类](v0.2.16-功能全景与独立审核.md#design) |
| 2 | 内置浏览器与 Direct CDP 自动化插件（P1/P2） | P0 图片回传已完成，已有常驻进程管理 | 先让工具调用复用常驻进程并支持截图产物，再接入浏览器、按站点授权和接管面板 |
| 3 | Windows x64 / Ubuntu 22.04 桌面端实机点验 | Windows 两种便携包及 Debian 12 上的 AppImage 已核对校验值 | 按[实机验收项](../../desktop/README.md#实机验收关注项)核对 Windows 顶栏拖动、托盘、原生对话框、长会话及可选 NSIS 安装包，另在 Ubuntu 22.04 复核 AppImage 的构建与运行 |
| 4 | OpenHarmony ARM64 平台适配 | 待前置条件确认 | 确定设备、SDK/API 版本、部署形态、权限和验证环境后按[目标平台与验证矩阵](../02-系统规格需求/目标平台与验证矩阵.md)推进 |

---

手动压缩、MCP 客户端和服务商设置的本轮修复及复测见[审核记录](v0.2.16-功能全景与独立审核.md#manual-compact)。

## 1. Provider 协议分层与插件化重构

### 背景与目标

将“通用行业线协议”与“单厂商私有方言及增值能力”解耦，使 Core 保持精简、不因厂商接口变化频繁修改核心枚举：

- **Core 内置范围**：只保留 OpenAI Chat Completions、OpenAI Responses、Anthropic Messages 三条通用协议，以及内置通用直连网页读取工具（`web.read`，含 SSRF/重定向/体积限制与 Ask 审批，作为无厂商依赖的兜底能力）。
- **Provider 插件范围**：各厂商特有协议、思考/续接字段、网页搜索（`web.search`）与服务端网页提取（`web.extract`）统一通过独立 Rust Provider 插件提供，以 DeepSeek Provider 插件作为首个完整实现。

### 实施顺序

现有 Rust 预置插件随包分发，支持独立的网页搜索。选择插件对话路由后，插件转发响应字节，Core 仍负责组装请求、解析事件流和处理历史续接。

1. **兼容基线已固定**　[DeepSeek 回归用例](../../tests/unit/runtime/deepseek_compat.rs)读取 v0.2.17 生成的配置和合成快照，校验离线重建的 `request_sha256`，并验证带思考内容和工具调用的会话重启后能继续运行。后续迁移保留旧样本和原始校验值。
2. **定义语义级协议**。为 stdio JSON-RPC 增加版本协商和契约测试。Core 传入规范化消息、工具、思考档位及连接配置，插件返回文本、推理、工具调用、用量、续接载荷和结束事件。覆盖取消、超时与异常结束。
   - **S4 随此步骤实施**。内建与插件推理应传递一致的 HTTP 状态、明确错误分类及等待提示。用临时限流、带等待提示的限流、额度耗尽三种 429 响应验证 Core 的统一重试决策。搜索涉及独立费用和审批，本次不扩展到搜索。
3. **迁移 DeepSeek**。把厂商请求拼装、流解析与思考续接移到插件，对照旧路由验证结果一致，保留历史回放兼容路径。
4. **按清单配置能力**。让 Core 和 WebUI 从 `plugin.json` 读取思考档位、视觉输入、搜索与网页提取能力，逐步移除新请求路径中的 DeepSeek 特判。覆盖插件启停和旧配置回读。
5. **补齐网页提取与验收**。确认服务端接口后实现可选 `web.extract`，复测 `web.search` 和通用 `web.read`，完成 Windows 与 Linux 回归。同步[模型服务商协议适配说明](../03-详细设计/模型服务商协议适配说明.md)、[插件接口参考](../04-插件接口文档/插件接口参考.md)与[架构决策记录](../03-详细设计/架构决策记录.md)。

---

## 2. 内置浏览器与 Direct CDP 自动化插件（P1/P2）

### 背景与目标

P0 已在 Core 与 WebUI 打通 MCP / 工具图片回传与缩略图预览（可直接配合官方 `playwright-mcp` / `chrome-devtools-mcp` 使用）。后续迭代旨在提供零 Node.js 依赖的一等浏览器自动化与可视接管体验，同时保持 Core 与插件边界清晰、不在 Tauri 壳内引入跨引擎（WebKitGTK / WebView2）子 WebView 复杂度：

1. **P1 — 常驻 `tool` 插件 + 纯 Rust Direct CDP 引擎 `pa-browser`**：
   - 现有常驻 JSON-RPC 仅供 `workspace` 使用，`tool.invoke` 仍逐次启动进程。让 `tool` + `daemon` 复用同一进程，测试连续调用、取消、崩溃和重启，保留 `oneshot` 行为。
   - 普通工具插件尚未将截图交给 Core 的产物管理模块。通过插件私有数据目录交换大文件并校验后导入，验证超过 1 MiB 的截图可预览且不挤占 RPC 帧。
   - 实现纯 Rust `plugins/browser/`（`pa-browser`），自动发现系统已安装的 Chrome / Edge / Chromium 并通过 WebSocket 直连 CDP（避免 `chromedriver` 与浏览器大版本锁死），提供导航、无障碍树快照（`Accessibility.getFullAXTree`）、点击/输入、截图与控制台/网络读取。
   - 在审批体系中补充 Origin 级会话授权（`origin_grant`），硬拒绝 PA 自身 WebUI loopback 地址、`file://`/`chrome://`/`javascript:`/`data:`、URL 内嵌凭据与工作区外文件上传。
2. **P2 — WebUI 右栏内置浏览器与人工接管面板**：
   - 在 WebUI 右栏新增浏览器标签页，基于 CDP `Page.startScreencast` 在 `<canvas>` 上实时预览并支持“接管交互”（人工输入密码/验证码或完成登录后交回模型），辅以一键弹出本机有头窗口与严格仅限 `localhost` 的开发预览模式，确保浏览器版、Linux WebKitGTK、Windows WebView2 与远程 SSH 体验完全一致。
3. **可选 P3**：
   - 按需扩展浏览器插件附着已有登录态，或以独立适配层兼容 W3C WebDriver（Firefox/Selenium）。
