# 功能迭代待办

> 本索引记录未完成的迭代项及下一步，2026-12-24 按 v0.2.16 核对。早期方案（[团队协作增强](团队协作增强方案-2026-12-13.md)、[长程任务预算简化](长程任务预算简化方案-2026-12-13.md)、[桌面端实施](桌面端实施方案-2026-12-13.md)、[SSH 远程工作区](SSH远程工作区方案-2026-12-11.md)）保留在同目录供架构决策与设计文档追溯。

| 顺序 | 事项 | 当前状态 | 目标与下一步 |
| --- | --- | --- | --- |
| 待验收 | [S1、S2、S3、S5](v0.2.16-功能全景与独立审核.md#design-results) | 已实现黑板草稿保护、自动续跑状态、跨平台检索和桌面退出调整。[S3 集中命中翻页](场景审查试点/README.md#linux-validation)已通过配套版本验收。用户确认 Debian 13 GNOME X11 的托盘误判已解决 | 按[桌面验收项](../../desktop/README.md#实机验收关注项)复核 AppIndicator、无托盘和扩展重启 |
| 暂缓 | [S6 长会话导出](v0.2.16-功能全景与独立审核.md#design) | 暂无实测卡顿证据，保留现有快照导出和大小上限 | 有实际长会话样本和性能需求时，先测导出耗时、峰值内存及并发写入延迟，再决定是否分段读取 |
| 待实测 | Responses 旧会话续接 | 已修复跨轮 ID 冲突、同文消息误删及终帧遗漏已完成正文的问题。仅有推理的空回复按限额重试，失败记录含输出项计数 | 在原聚合网关上使用含修复的构建，保留旧会话并验证能连续续跑两步，工具结果只回填一次。见[续接兼容说明](../03-详细设计/模型服务商协议适配说明.md#responses-continuation) |
| 待处理 | 受保护续接历史阻止压缩 | v0.2.17 已复现。受保护的模型历史会使手动摘要跳过、自动 L1 和 L2 无法生成计划。发送硬上限和总窗口余额的口径不同 | 在完整轮次边界评估建立新摘要检查点，保留原始历史和工具配对。区分发送余量、窗口余额与实际阻断原因，复测暂停后恢复和离线回放 |
| 1 | Provider 协议分层与插件化重构 | 已完成[兼容基线](场景审查试点/README.md#provider-compatibility)、[语义接口 v1](../04-插件接口文档/插件接口参考.md#provider-inference)、[S4 推理错误分类](v0.2.16-功能全景与独立审核.md#design)、DeepSeek 字段与思考续接迁移及插件能力清单接入 | 下一步核对服务端网页提取接口，完成搜索、网页读取与提取的联合验收 |
| 2 | 内置浏览器与 Direct CDP 自动化插件（P1/P2） | P0 图片回传已完成，已有常驻进程管理 | 先让工具调用复用常驻进程并支持截图产物，再接入浏览器、按站点授权和接管面板 |
| 3 | Windows x64 / Ubuntu 22.04 桌面端实机点验 | Windows 两种便携包及 Debian 12 上的 AppImage 已核对校验值 | 按[实机验收项](../../desktop/README.md#实机验收关注项)核对 Windows 顶栏拖动、托盘、原生对话框、长会话及可选 NSIS 安装包，另在 Ubuntu 22.04 复核 AppImage 的构建与运行 |
| 4 | Provider 插件适配 | 待接入 OpenAI OAuth、Kimi Plan、GLM Plan、MiniMax M Plan | 基于第 1 项的语义接口，参考 [dsh 订阅适配](#subscription-reference)，逐项核对授权、模型与思考档位，验证对话和工具续接 |
| 5 | OpenHarmony ARM64 平台适配 | 待前置条件确认 | 确定设备、SDK/API 版本、部署形态、权限和验证环境后按[目标平台与验证矩阵](../02-系统规格需求/目标平台与验证矩阵.md)推进 |

---

手动压缩、MCP 客户端和服务商设置的本轮修复及复测见[审核记录](v0.2.16-功能全景与独立审核.md#manual-compact)。

## 1. Provider 协议分层与插件化重构

### 背景与目标

将“通用行业线协议”与“单厂商私有方言及增值能力”解耦，使 Core 保持精简、不因厂商接口变化频繁修改核心枚举：

- **Core 内置范围**：只保留 OpenAI Chat Completions、OpenAI Responses、Anthropic Messages 三条通用协议，以及内置通用直连网页读取工具（`web.read`，含 SSRF/重定向/体积限制与 Ask 审批，作为无厂商依赖的兜底能力）。
- **Provider 插件范围**：各厂商特有协议、思考/续接字段、网页搜索（`web.search`）与服务端网页提取（`web.extract`）统一通过独立 Rust Provider 插件提供，以 DeepSeek Provider 插件作为首个完整实现。

### 实施顺序

随包分发的 Rust 预置插件已能协商推理语义接口，独立搜索沿用原协议。Core 和插件共用不依赖网络的 DeepSeek 投影库，支持直连、旧插件和离线回放。

1. **兼容基线已固定**　[DeepSeek 回归用例](../../tests/unit/runtime/deepseek_compat.rs)读取 v0.2.17 生成的配置和合成快照，校验离线重建的 `request_sha256`，并验证带思考内容和工具调用的会话重启后能继续运行。后续迁移保留旧样本和原始校验值。
2. **语义接口 v1 已接入**　Core 在发出请求前协商版本，传入消息、工具、思考档位及连接配置。新版 DeepSeek 插件组装请求并解析事件流，旧版保持字节转发。已补充[跨进程契约](../../plugins/deepseek/tests/protocol.rs)及[取消、超时、异常结束、工具续接与用量对照](../../tests/unit/providers/semantic.rs)。
   - **S4 已实施**　内建与插件推理共享 HTTP 错误分类、等待提示与流内错误映射，由 Core 决定是否重试。[对照用例](../../tests/unit/providers/preset.rs)覆盖普通限流、带等待提示的限流、额度耗尽、慢网关分块响应和上下文超限。搜索审批与费用独立。
3. **DeepSeek 字段与续接已迁移**　[插件投影库](../../plugins/deepseek/projection/src/lib.rs)负责请求字段、档位映射和思考内容处理。Core 负责通用工具配对、回退时机及快照校验。[重开回归](../../tests/unit/runtime/deepseek_compat.rs)核对两步请求摘要与唯一工具回执。
4. **插件能力已接入**　Core 读取 [DeepSeek 清单](../../plugins/deepseek/plugin.json)，向 WebUI 提供可用思考档位、视觉输入、搜索与网页提取状态。已覆盖[停用、升级与旧配置保存](../../tests/unit/runtime/settings.rs)和[双工作区刷新](../../tests/native_workspace_service.rs)。网页提取仅展示接入状态。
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

---

<a id="subscription-reference"></a>

## 4. Provider 插件适配参考

1 号开发工作区的 `reference/dsh-chatgpt-subscription/src/host/providers/` 下可对照四种订阅实现。OpenAI OAuth 参考 `codex-chatgpt`，Kimi Plan 参考 `kimi-code`，GLM Plan 参考 `glm-coding-plan`，MiniMax M Plan 参考 `minimax-code`。
