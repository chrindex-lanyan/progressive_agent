# 功能迭代待办

> 订阅适配见第 4 项。保留人工验收清单，OpenHarmony 暂缓。早期方案（[团队协作增强](团队协作增强方案-2026-12-13.md)、[长程任务预算简化](长程任务预算简化方案-2026-12-13.md)、[桌面端实施](桌面端实施方案-2026-12-13.md)、[SSH 远程工作区](SSH远程工作区方案-2026-12-11.md)）保留在同目录供架构决策与设计文档追溯。

| 顺序 | 事项 | 当前状态 | 目标与下一步 |
| --- | --- | --- | --- |
| 待验收 | [S1、S2、S3、S5](v0.2.16-功能全景与独立审核.md#design-results) | 已实现黑板草稿保护、自动续跑状态、跨平台检索和桌面退出调整。[S3 集中命中翻页](场景审查试点/README.md#linux-validation)已通过配套版本验收。用户确认 Debian 13 GNOME X11 的托盘误判已解决 | 按[桌面验收项](../../desktop/README.md#实机验收关注项)复核 AppIndicator、无托盘和扩展重启 |
| 已完成 | [S6 长会话导出](v0.2.16-功能全景与独立审核.md#design) | JSON 和 Markdown 按固定日志边界逐条读取，释放共享存储锁后校验并输出 | 约 15 MiB 合成会话完成并发追加测试，旧快照排除新消息，超过 16 MiB 时两种导出均拒绝 |
| 待实测 | Responses 旧会话续接 | 已修复跨轮 ID 冲突、同文消息误删及终帧遗漏已完成正文的问题。仅有推理的空回复按限额重试，失败记录含输出项计数 | 在原聚合网关上使用含修复的构建，保留旧会话并验证能连续续跑两步，工具结果只回填一次。见[续接兼容说明](../03-详细设计/模型服务商协议适配说明.md#responses-continuation) |
| 已完成 | [受保护续接历史压缩](../03-详细设计/上下文压缩设计.md#含模型续接状态的会话) | 支持跨模型复用摘要、订阅模型沿用工具预览和跳过历史未知工具组。自动触发条件保持不变 | 已统一有效历史构建，修复手动分段压缩提前中止和预览回弹。后续按实测评估重建耗时，见[设计复核](上下文压缩设计复核.md) |
| 已完成 | Provider 协议分层与插件化重构 | 已完成[兼容基线](场景审查试点/README.md#provider-compatibility)、[语义接口 v1](../04-插件接口文档/插件接口参考.md#provider-inference)、S4、DeepSeek 投影与清单能力、搜索和网页提取 | [语义 v2](#provider-evolution) 已用模拟订阅验证有序内容与私有续接。OpenAI OAuth 适配见第 4 项 |
| 已完成 | 内置浏览器与 Direct CDP（P1/P2） | 常驻工具、截图产物、浏览器插件、按站点审批和接管面板已接入 | 本机隔离浏览器已验证。打包后的跨平台交互留作人工验收 |
| 待验收 | Windows x64 / Ubuntu 22.04 桌面端实机点验 | Windows 两种便携包及 Debian 12 上的 AppImage 已核对校验值 | 按[实机验收项](../../desktop/README.md#实机验收关注项)核对 Windows 顶栏拖动、托盘、原生对话框、长会话及可选 NSIS 安装包，另在 Ubuntu 22.04 复核 AppImage 的构建与运行 |
| 4（进行中） | [Provider 订阅适配](#subscription-reference) | [OpenAI OAuth](../../readme.md#使用-chatgpt-账号) 与[编程订阅](../../readme.md#使用编程订阅)已接入。MiniMax、千问、Kimi、OpenCode Go 待实测，GLM 仅离线验证 | 使用自有账号验收 OpenAI 与 MiniMax。沿用现有 API 配置和历史会话，按下表逐项推进 |
| 5（暂停） | OpenHarmony ARM64 平台适配 | 待前置条件确认 | 确定设备、SDK/API 版本、部署形态、权限和验证环境后按[目标平台与验证矩阵](../02-系统规格需求/目标平台与验证矩阵.md)推进 |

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
4. **插件能力已接入**　Core 读取 [DeepSeek 清单](../../plugins/deepseek/plugin.json)，向 WebUI 提供可用思考档位、视觉输入、搜索与网页提取状态。已覆盖[停用、升级与旧配置保存](../../tests/unit/runtime/settings.rs)和[双工作区刷新](../../tests/native_workspace_service.rs)。网页提取随服务商和已启用的插件能力生效。
5. **网页提取与验收已接入**　[DeepSeek Fetch](https://api-docs.deepseek.com/guides/search/) 通过独立审批接收单个网址。保留搜索与直连读取的原有行为。见[协议说明](../03-详细设计/模型服务商协议适配说明.md)、[插件接口](../04-插件接口文档/插件接口参考.md)与[架构决策](../03-详细设计/架构决策记录.md#adr-098)。

---

**语义插件接入复核**　已用[第二个模拟厂商](../../tests/unit/providers/fixture-provider.mjs)验证模型配置、思考档位、工具续接、搜索、提取和停用。新厂商可按[接口说明](../04-插件接口文档/插件接口参考.md#provider-inference)接入 Chat 语义 v1。OpenAI OAuth 走语义 v2。

<a id="provider-evolution"></a>

### PA Provider Protocol 演进（v2 已验证）

[推理语义 v2](../04-插件接口文档/插件接口参考.md#provider-v2) 直接从会话消息生成有序内容块。新路由显式启用，可使用 API 密钥或插件管理的账号引用。原有 API 直连、语义 v1 和旧 DeepSeek 插件保持原路径。

- [模拟订阅](../../tests/unit/providers/subscription.rs)覆盖版本不匹配、文本和工具交错、私有游标、延后上报用量、切换账号和模型、压缩检查点、取消及会话过期。
- [Linux 会话回归](../../tests/unit/runtime/subscription_v2.rs)验证工具审批后停止、重开、恢复及离线回放。原始写入只执行一次，人工修改保留。
- OpenAI OAuth 已采用独立进程管理凭据和刷新，使用 HTTP 流式推理。未启用常驻私有连接。参考[订阅调研](#subscription-reference)。

## 2. 内置浏览器与 Direct CDP 自动化插件（P1/P2）

### 已实现范围

- **常驻工具**　`tool.invoke` 支持复用 daemon，保留 oneshot。截图文件经私有目录导入并验证，不占用工具响应帧。
- **浏览器**　[pa-browser](../../plugins/browser/plugin.json) 默认关闭。启用后可在独立浏览器环境中浏览已授权站点、查看无障碍树、点击、输入、截图及读取控制台和网络摘要。授权限定到协议、主机和端口。
- **接管面板**　Windows 桌面默认嵌入 WebView2，Linux 优先使用外部 Chromium。两者均使用 CDP，支持同页接管与交还。图像预览支持按帧更新、静止时高清显示和输入法。详见[浏览器接口](../04-插件接口文档/插件接口参考.md#browser-control)。
- **依赖检测**　启用后缺少外部浏览器时提示 5 秒，插件管理提供手动连接验证和安装指引。已验证 Windows 原生窗口及外部浏览器自动化、Debian 缺依赖提示数据。待实机验收 Windows 可见窗口的焦点和缩放、Linux 已安装 Chromium 时的接管体验。
- **SSH 开发预览**　浏览器仍在 PA 本机运行。SSH 会话中，模型和右栏打开 `localhost`、`127.0.0.1` 或 `[::1]` 时，自动转发到工作区。已在 1 号虚拟机验证本机与远端同端口、远端未启动和 SSH 断开。转发失败不会访问本机同端口，确认请求未发送时不会阻断会话。
- **SSH 作业超时（已完成）**　`job.start` 与本地共用默认时限，脚本只能缩短作业时限。已在 Debian 上验证超时回收、取消、输出回读和网络隔离。需配套升级至助手协议 1.2。
- **[命令结果与人工拦截](命令结果与人工拦截审查.md)（已完成）**　日志超限只限制留存内容。超时或断连导致命令影响未知时，跳过同批剩余调用，交回模型核查。主动停止、旧会话待核验记录和原有权限策略保留。
- **范围外**　原可选 P3 的既有用户配置接入与 WebDriver 暂不开展。

---

<a id="subscription-reference"></a>

## 4. Provider 插件适配参考

本轮参考 1 号开发工作区的 `reference/dsh-chatgpt-subscription/src/host/providers/`。WorkBuddy 不在本轮范围内。

| 顺序 | 服务 | 接入方式与验收重点 |
| --- | --- | --- |
| 已接入，待实测 | OpenAI OAuth | 设备授权、模型发现、工具续接、退出后重登，检查旧会话可恢复 |
| 1 待实测 | [MiniMax M Plan](https://platform.minimax.cn/docs/m-plan/other-tools) | 核对订阅密钥返回的模型列表。长会话复测 DeepSeek-Flash 的工具参数、重试与用量 |
| 2 待实测 | [千问 AI 平台 Token Plan](https://platform.qianwenai.com/docs/token-plan/overview) | 确认套餐域名的 `/compatible-mode/v1/models` 能用订阅密钥查询，验证思考回填、模型切换。只用于允许的交互场景 |
| 3 待实测 | [Kimi Code](https://www.kimi.com/code/docs/) | 用会员订阅密钥核对模型目录、上下文与图片能力，验证思考档位及工具结果回填 |
| 4 待实测 | [OpenCode Go](https://opencode.ai/docs/console/go/) | 公开目录已按 Messages 地址筛选。实测 `minimax-m4` 的工具调用、重启续接、并行会话隔离与限额错误 |
| 5 暂缓上线 | [GLM Coding Plan](https://docs.bigmodel.cn/cn/coding-plan/tool/others) | 已离线验证 Messages 思考开关和档位。确认 PA 属于官方允许的工具后再开放订阅入口 |

[离线测试](../../plugins/coding-plans/src/tests.rs)覆盖套餐地址、鉴权头、签名和工具回填、用量、配额及断流。接下来优先使用 OpenAI 和 MiniMax 个人账号核对实际对话、工具调用、重启续接及套餐用量。订阅凭据不写入配置快照与会话历史，不向按量计费地址回退。

### 订阅接入前的协议评估

2026-12-25 对照 1 号工作区 `dsh-chatgpt-subscription` 的 `4b4f356e`。下表记录该版本适配器采用的实现方式。厂商支持范围和账号授权需在正式适配时另行确认。

| 适配器 | 消息或传输方式 | 对 PA 的影响 |
| --- | --- | --- |
| `codex-chatgpt/responses-client.ts` | Responses，含 HTTP 和可选 WebSocket | 登录方式与请求格式分别处理。保留原始输出项和续接条件。 |
| `kimi-code/client.ts`、`mapper.ts` | Chat Completions 与 Anthropic Messages | 同一订阅可有不同消息格式。按实际端点选择适配器。 |
| `glm-coding-plan/mapper-openai.ts`、`mapper-anthropic.ts` | Chat Completions 与 Anthropic Messages | 协议选择和区域端点由插件管理。 |
| `minimax-code/types.ts`、`adapter.ts` | Anthropic Messages 及厂商扩展 | 思考签名与流内错误需按该端点校验。 |
| `opencode-go/protocol.ts` | 包含 Gemini GenerateContent | 消息块、函数调用和流事件要显式转换。 |
| `aws-quick/protocol.ts`、`client.ts` | 双向 WebSocket 和二进制 EventStream | 插件管理连接和事件解码。工具请求仍需 PA 审批。 |
| `antigravity-acp/adapter.ts`、`acp-client.ts` | ACP 会话创建、提示与异步更新 | 本地代理可能自行执行工具。先验证能否由 PA 全程控制执行。 |

**建议**　保留[语义 v1](../../crates/plugin-protocol/src/provider.rs)及现有 API 直连。v1 已隔离供应商传输，但输入仍使用 Chat 消息数组，工具参数和流式增量也沿用 Chat 结构。它适合可以无损转换的端点。不要把签名、加密项或私有会话状态拼入文本。

1. 首个订阅插件先把账户授权与推理分开。设置中记录账号引用，插件管理登录、刷新和注销，业务请求与历史记录不携带登录材料。已有 API 密钥配置不迁移。
2. 后续接入真实厂商时，对照[模拟插件](../../tests/unit/providers/fixture-subscription.mjs)验证续接数据能否离线回放、账号变更如何隔离，以及远程会话失效时的恢复方式。
3. 只有需要跨轮保持连接或接收反向工具请求时才引入常驻进程。验收要覆盖工具只执行一次、取消、连接丢失、重启恢复、换模型和压缩后的回放。无法保证由 PA 审批的代理操作先不接入。
