# 功能迭代待办

> 状态：现行待办索引（2026-12-19 更新），只保留尚未完成或计划开展的迭代项，已落地的历史方案文档仍保留在同目录供 ADR 与设计文档追溯。

| 顺序 | 事项 | 当前状态 | 目标与下一步 |
| --- | --- | --- | --- |
| 1 | Provider 协议分层与插件化重构 | 待设计/实施 | Core 收敛为仅内置 3 个通用标准协议（OpenAI Chat Completions / OpenAI Responses / Anthropic Messages）与通用 `web.read`；各厂商私有能力（对话方言、网页搜索、网页提取）统一由语义级 Provider 插件承载 |
| 2 | Windows x64 桌面端实机点验 | 代码与便携包已就绪 | 在真实 Windows 桌面环境完成无边框顶栏拖动、托盘、原生对话框、长会话与可选 NSIS 安装包点验 |
| 3 | Linux ARM64 远端 `pa-helper` 交叉发布 | 待补充交叉产物 | 补充 `aarch64-unknown-linux-musl` `pa-helper` 打包并随 SSH 插件分发，支持直连 ARM64 Linux 远端工作区 |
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
