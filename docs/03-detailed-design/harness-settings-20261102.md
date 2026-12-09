# Harness 配置中心：需求、API 与 WebUI 设计

本文说明在线配置如何读取、校验、保存和生效，以及 Core 与 WebUI 的职责。`harness.settings.*` 管理运行参数、审批、提示和工具；Provider 和接入插件使用各自的设置接口。工作区的添加、选目录、切换与归档属于[工作区工作台](workspace-host.md)，不是设置项。

基础接口和设置页已有实现；完整 KB/团队能力仍按各自需求交付。当前状态与测试证据见[当前状态](../01-functional-requirements/todo.md#status)，新增通用配置组合见[FR-HAR-16](../02-system-specification/spec-20261031.md#fr-har-16)。

## 1. 问题与目标

设置中心解决原先只能修改 TOML/ENV 的使用问题：用户在界面中编辑并保存配置，Core 校验并报告实际生效范围。已冻结的请求保持原配置，需要重启的变更显示待生效状态。

目标：

- 提供稳定、可校验、可审计的 `harness.settings.get/save/reset`；
- 配置持久化到数据目录，重启后仍生效；
- 能热更新的作用域在**下一个 step/turn** 生效，不篡改已冻结请求、不打断运行中的 turn；
- 必须重启的作用域明确标出，不假装已生效；
- WebUI 把 Provider、运行时、审批、提示、工具/执行器、插件、系统信息组织成一个真正的设置中心；
- 坏配置、并发保存、旧版本字段、敏感值都有明确边界。

非目标（本阶段）：

- 热切换监听地址或 data_dir；仅 ingress 继续通过独立接口保存，重启生效。工作台的选目录不是切换当前进程的根；
- 在线重建 ToolHost（工具配置保存后需重启）；
- 多用户权限/审计员角色；当前仍是单 operator、token 认证；
- 任意未知字段透传；`harness.settings` API 不接受密钥值（Provider 凭据走独立 write-only 字段）。

## 2. 配置作用域

| 作用域 | 内容 | 在线保存 | 生效点 | 备注 |
| --- | --- | --- | --- | --- |
| provider | Provider/模型目录、凭据引用 | 是 | 下一个 step 的模型解析 | 走 `provider.settings.*`，独立文件 |
| runtime | 预算、重试、stop/empty 限制、compaction、定期提醒基础配置 | 是 | 下一个 step/turn | 不重置活动 run 的已计数；托管实例在[宿主全局设置](workspace-host.md#global-reminders)编辑提醒覆盖 |
| approval | 人工审批超时 | 是 | 下一个 step | 不改变已有审批；AI 开关在[工作台全局设置](workspace-host.md#global-ai-approval)，会话权限模式独立保存 |
| prompts | global/workspace 提示覆盖 | 是 | 下一个 step | session 覆盖仍优先 |
| tools | executor 注册、超时与输出上限 | 是（持久化） | 进程重启后 | 返回 `restart_required` |
| host | data_dir 等 Core 启动配置 | 否 | 重启 | 只读展示最小信息 |
| ingress | 唯一托管 ingress 的启动配置（name/command/args/cwd/env_allowlist/timeouts/restart_attempts/config） | 是（独立 `ingress.settings.*`） | 重启后 | 同一写锁/CAS；不热应用；参数/env 值不回显 |

优先级：内置默认 < TOML < 显式 ENV < 持久化 overlay（本 API 保存的值）。如设置了工作台全局提醒，覆盖上述各层的提醒字段；托管 worker 的 `harness.settings` 用 `reminders_managed` 标记设置入口。Provider 目录使用自己的 overlay，仍优先于 TOML catalog。

新会话的团队默认值不属于本表；由[工作台宿主全局设置](workspace-host.md#新会话的全局团队默认值)持有。旧 Harness 请求或 overlay 中的运行时字段 `team_enabled_by_default` 仅保留布尔输入兼容，不再生效或回显。

### 2.1 基础配置所有权与 UI 边界

- **Core 拥有**：基础配置的 defaults、limits、schema、范围/交叉校验、Provider 目录模板、凭据状态、executor 发现、ingress 启动配置，以及持久化、原子写和 CAS。所有这些值/规则/能力必须经业务 RPC 返回。
- **UI 允许**：展示 Core 返回值、编辑草稿、做与 schema 一致的即时交互校验、发起 RPC；可以显示来源/能力/警告/重启提示。
- **UI 禁止**：复制 defaults/limits/Provider 模板/executor 列表并作为权威；把 localStorage/内存草稿/本地文件当作已保存或 effective；直接读写数据库、journal、资产、Provider 凭据文件；绕过 RPC、放宽服务端校验或自动修复后提交；在 Core 未宣告能力时用本地 fallback 假装可用。
- 刷新/重连/重启后 UI 必须通过 get 重建；保存失败的草稿不能显示为成功；Provider 直填 key 只能 write-only 经 RPC 发送，浏览器不持久化/不回显。
- 规范依据：[FR-SYS-20](<../02-system-specification/spec-20261031.md#fr-sys-20>)。

### 2.2 独立 Core 启动兼容（`workspace.settings.*`）

下列仅记录旧独立 Core 的启动兼容，不是设置中心的产品功能。工作台不调用这些 RPC 添加、打开或切换工作区；已托管的 worker 不得经此 overlay 改主目录。旧独立实例使用 `<data_dir>/workspace-settings.json`：

- 严格 JSON v1、0600、原子写、≤1 MiB、u64 revision CAS；
- 保存一个 Core 主机上的规范化绝对目录；目录必须已存在、可读、非根，且不得等于数据目录或位于其下；拒绝符号链接逃逸；
- get 返回 effective/current/source/revision/restart_required/warnings/limits/apply；save 取 `workspace_dir` 与可选 `expected_revision`；reset 回到 TOML/ENV 启动配置；
- 保存/重置只持久化，`restart_required=true`，当前 Storage/ToolHost 不热切换；重启后按新目录启动；
- 既有 overlay 不自动删除或改变优先级。新版 WebUI 已移除路径表单、顶栏快捷入口，不识别用于指定主目录的旧设置深链接。独立启动、存量和归档的边界见[工作区工作台设计](workspace-host.md)；附加根和远程支持另行分阶段。

## 3. 持久化文件

`<data_dir>/harness-settings.json`，仅本进程可读：

```json
{
  "version": 1,
  "revision": 7,
  "runtime": { "...RuntimeSettings..." : true },
  "prompts": { "global": null, "workspace": "..." },
  "tools": { "executors": {}, "timeout_ms": 30000, "preview_bytes": 16384, "max_output_bytes": 1048576, "max_file_bytes": 8388608 }
}
```

规则：

- 严格 JSON、拒绝未知字段；最大 1 MiB；Unix 权限 0600、拒绝符号链接；
- 临时文件 + fsync + rename + 目录 fsync；任何失败不替换旧文件；
- 启动时读取；损坏/超限/权限错误只记录静态告警并回退 TOML/ENV，不删除文件；
- 保留启动配置（含 ENV 合并后的值）作为 reset 基线；reset 删除 overlay，revision 归零；
- 不保存凭据值、Provider catalog、插件 opaque config、data_dir/workspace；旧独立 Core 启动 overlay 仅为兼容，见 2.2；
- `revision` 每次成功保存 +1；重启后继续保留。

## 4. RPC 契约

新增 capability：`harness.settings.get`、`harness.settings.save`、`harness.settings.reset`。

### get

```json
{
  "source": "settings",
  "file": "harness-settings.json",
  "revision": 7,
  "version": 1,
  "baseline": {"runtime": {}, "prompts": {}, "tools": {}},
  "effective": {"runtime": {}, "prompts": {}, "tools": {}},
  "overridden": ["runtime", "tools"],
  "editable": ["runtime", "prompts", "tools"],
  "apply": {"runtime": "next_step", "prompts": "next_step", "tools": "restart_required"},
  "restart_required": ["tools"],
  "active": {"tools": {}},
  "read_only": {
    "data_dir": "/path",
    "workspace_dir": "/path",
    "max_clients": 4,
    "ingress": {"name": "webui"}
  },
  "warnings": ["tools_restart_pending"],
  "semantics": {
    "save": "full_replace",
    "reset": "restore_startup_baseline",
    "prompts_null": "builtin_default"
  },
  "schema": {"version": 1, "sections": ["runtime", "prompts", "tools"], "fields": {}, "cross_field": []}
}
```

`baseline` 是本次进程启动时 TOML/ENV 合并后的 runtime/prompts/tools，永不随在线保存改变；`effective` 是当前生效值（overlay 已加载则为保存值），`overridden` 是两者不同的分区名。`semantics` 固定说明：save 是整块全量替换、reset 回到启动基线、prompts 的 null 表示落到内建默认而非继承 TOML。`schema` 为可编辑字段的机器可读约束（type/min/max/unit/description/交叉规则），GUI 不应再硬编码边界；schema 为静态元数据，不包含当前值或凭据。UI 的 fallback/本地常量只能作不可保存的离线占位；schema 缺失或字段不一致时不得提交。

`source=config` 表示没有有效 overlay；此时 revision 为 0。`effective.tools` 在已保存但未重启时显示保存值，`active.tools` 显示当前进程 ToolHost 实际冻结值；同时 `restart_required` 必须为 `["tools"]`，重启并实际使用该值后必须清空。`warnings` 只放静态代码，不回显文件内容；至少定义 `settings_file_invalid|insecure|oversized|unreadable`、`tools_restart_pending`。坏文件回退后，下一次 save 会覆盖它，UI 必须先显示 warning。

### save

```json
{
  "settings": {"runtime": {}, "prompts": {}, "tools": {}},
  "expected_revision": 7
}
```

- 全量替换，不接受部分 patch；三块都必须提供；
- 校验 runtime/compaction/prompts/tools；该接口不接受审批开关或已移除的混合审批字段；
- `expected_revision` 可选；提供且与当前 revision 不符时返回 CONFLICT，data `{"code":"settings_revision_mismatch","current_revision":N}`，不落盘；
- 成功后 runtime/prompts 热安装，tools 只落盘；返回与 get 相同的结构，并附 `saved: true`；
- 并发 save/reset 由单写锁串行化；失败不改变 live 设置。

### reset

删除 overlay，恢复启动基线；runtime/prompts 立即恢复；tools 如与当前进程不同则 `restart_required:["tools"]`。幂等。可接受可选 `expected_revision`，与 save 同样做冲突检查，避免陈旧标签页清掉新保存。

### 错误

- `INVALID_PARAMS`：结构/范围/交叉引用/文档超过 1 MiB 错误；不落盘、不回显值；data 至少含静态 `section`，字段错误含静态 `field` 与 `code`（如 `{"section":"runtime","field":"max_steps","code":"out_of_range"}`、`{"section":"tools","field":"executors.*.env_allowlist","code":"unsafe_environment"}`）；未知/缺失 envelope 字段用 `{"section":"settings","code":"unknown_field|missing_field|invalid_structure"}`，不回显字段内容；
- `CONFLICT`：revision 不匹配或写锁/存储冲突；
- `INTERNAL`：持久化失败；live 保持旧值；
- 不新增专用错误 code，保持现有 RPC 兼容。

## 5. 热更新语义

- Runtime/审批/提示字段在**下一个 step**读取新快照；已经构造的 request.snapshot/模型请求不重写。
- 已接纳 turn 不取消、不重启；预算/步数上限不回退已用计数；下一次判断用新上限。
- 当前 step 冻结其 `ai_approval`、主模型和审批 deadline；进入人工的请求不因全局开关改变。AI 只处理仍合格的 Ask，不参与规则放行，也不能扩大[会话本地权限](sessions.md#permission-mode)。
- compaction 设置只影响之后构造的请求；已冻结的 plan 不改。
- ToolHost 不重建；在线保存工具配置只更新持久 overlay 与 `effective`，活动工具与下一步仍用旧 host，直到重启。
- 保存/重置不自动 resume 已停止会话，不创建新 run。

实现建议：`RuntimeSettings` 与 `PromptSettings` 放在同一个 `RwLock<Arc<LiveConfiguration>>` 代际中；begin_step 一次 clone Arc，admission、Step.prompt、Step.settings、Owner.settings 都来自该代际；save/reset 成功后一次 install 两 scope，不能分两次发布。freeze_session_configuration 必须接收 begin_step 已取的 prompts，不得再次 live 读取。

观测语义：`session.state`/`session.configuration`/`usage` 的 settings/prompt 投影始终是**观察时的 live 代际**（UI 显示当前配置），不是活动 step 的冻结快照；活动 step 的实际值记录在其 request.snapshot/Step 中，两者不应混用。

## 6. WebUI 设置中心

正式 WebUI 设置入口收在顶栏右侧单一工作台菜单（设置/重新连接/退出）中，有任一设置能力时可见；dialog 采用左侧分区 + 右侧表单，分区使用中文业务名称，Provider/executor 卡片可折叠。UI 只能展示 Core 返回的数据、保存草稿并调用 RPC；不得复制 defaults/模板/校验规则作为权威，也不得直读数据库或凭据文件。

配置界面按“常用操作 / 高级部署 / 只读诊断”分层，而不是把 Core schema 平铺成第二份技术清单：

- 有独立收益且需要日常决策的控件留在主层；算法阈值、重试细节和 Skills 来源等放入默认关闭的高级区，字段、RPC 与校验不变；
- 能由 Core 从所选模型和已保存设置安全推导的能力不要求用户重复配置。人工上下文预算只作为可选上限，不能扩大模型窗口；
- 会话右栏（会话工具）的一级标签为模型、团队、目标、任务、授权，审批、活动、用量、历史搜索、会话管理、导出、自动化与进度看板收进“更多工具”。待审批与核验提醒仍直接出现在聊天区并可直达对应操作，不改变授权或确认流程；
- 连接测试、原始 probe、computed configuration 和详细 token 分解属于诊断，不与“选择并保存模型”争夺主界面；代码高亮始终启用，不再提供无独立业务收益的本地开关；
- 配置来源必须忠实区分模型显式声明、真实人工上限和通用实现回退。通用回退不是供应商已验证能力，UI 不得将其写成“模型声明”。

当前设置中心按 5 组共 9 个标签组织（通用：通用设置；连接：服务商与模型、接入插件；助理行为：运行参数、提示词、工具；工作与资料：已归档工作区、资料库；关于：系统）；其中原“审批”中的全局 AI 审批已迁入“通用设置”，原“团队”会话操作已迁入右栏“会话工具 → 团队”。控件按 Core/宿主能力和就绪状态显示，完整交付范围与缺口由 [todo](../01-functional-requirements/todo.md) 维护：

1. **通用设置（宿主）**：管理工作台全局的新会话团队默认值、全局 AI 自动审批开关（默认关闭）与全局自动提醒（系统时间、进度看板），不依赖当前选中工作区。
2. **服务商与模型**：保留目录编辑、默认模型、连接测试与模型发现；主字段为 write-only 直填 API Key（服务端私有文件 0600，保存后不回显），环境变量/文件引用在高级区；不明文显示已存密钥。
3. **运行参数**：默认锁定防误改，解锁后可编辑。主层保留单轮时长、可选输入上限、累计预算和是否启用压缩；步数/工具/请求上限、重试、失败帮助、场景上下文策略、L1/L2 开关及算法参数、人工审批超时、Skills 来源等在高级区。说明下一 step 生效，累计预算在模型请求准入时读取。`context_budget_tokens` 只保留为有明确作用的可选人工输入上限：`null` 跟随当前模型，数字只能进一步压低而不能扩大模型窗口；会话用量须同时给出配置值、有效值、有效预算来源、模型窗口来源和最大输出来源。参考 deepseek-harness `llm-pi-ai` 的模型目录能力回退与 `compaction-basic` 的按路由模型计算压力预算思路，不另造固定 Core 上下文副本。
4. **提示词**：内建提示由 `harness.settings.get.builtin_prompt` 只读展示，`prompt_capabilities` 声明 `system_context_v1`/`tool_schemas`/`current_visible_tools`；global/workspace 三个可见状态：`null` = 清除该层（不继承启动配置的 TOML/ENV 提示；Global 落到内建，Workspace 落到 Global/内建）；`""` = 显式空覆盖；非空原文 = 覆盖。保存是完整替换，因此 null 会冻结/清除启动配置同名提示，reset 才恢复。
5. **工具**：executor 表格（名称、绝对程序、env allowlist）、timeout/preview/max_output/max_file；只读展示运行时检测到的执行器（显式优先、不覆盖）；保存后显示“需重启 Core 生效”，当前进程继续用旧值。
6. **接入插件**：只读当前 ingress 名称/命令/参数个数/cwd/env 名；可编辑启动名称、命令、参数（JSON 字符串数组，空串/换行/CR 原样）、cwd、env 白名单、超时/重试、config JSON；保存/重置只持久化并提示重启，不热应用，不显示参数/env 值。插件页在当前 Core 同时声明 `plugin.status`/`plugin.restart` 且最新 `restart_supported===true` 时提供显式“重启”确认：cancel 发送 0 RPC，busy 防重复，accepted 后不声称新实例 running，旧连接世代禁用 refresh/restart，`clear()`/重连后才读取新 instance，不自动重连或刷新；旧 Core 明确 degraded。`ingress.settings.restart_attempts` 只控制 unexpected-exit retry，不等于显式重启；完整安装/升级/启动/停止/移除、marketplace 与多插件仍未实现。
7. **已归档工作区**：查看宿主下已归档工作区并显式恢复，避免归档工作区占据左栏活动树。
8. **资料库**：workspace/global 分类、标签、条目、证据、关系、修订与搜索；global 访问检查当前 Grant。候选与 active 内容分离，批准、合并和修改执行权限与 revision 检查；图、分页、审计、导出和归档按独立能力显示。冲突或未知结果要求显式重读，迟到响应不得覆盖当前选择。参数与边界见[KB 接线](m1-contract.md#kb-current)和[复用契约](kb-reuse.md)。
9. **系统**：按权限只读展示 data_dir、当前宿主和有效工作区主目录、max_clients/ingress 名、版本/能力、revision、source、warnings；不展示插件 opaque config，不得编辑、保存、重置、添加或打开工作区。会话附加目录属于右栏“授权”区。

交互：

- 分区级脏标记；关闭/切换时提示未保存；
- 保存前本地结构/范围校验，服务端错误定位到分区；
- 保存带 expected_revision；冲突提示重新读取而不是覆盖；
- 工具分区有重启提示，禁止用 toast 假装已生效；
- 移动端用可横向滚动的分区 tab；键盘可操作；不引入构建链/第三方库；
- 界面只显示环境变量名/文件路径；直填 API Key 只存在于 password 输入并 write-only 发送，保存后清空、不回显；不渲染已存密钥值。

## 7. 验收与测试

后端：

- 文件：0600、拒绝 0644/符号链接/未知字段/超大/坏 JSON/坏 UTF-8；原子失败旧文件保留；
- get：无 overlay、overlay、坏文件回退、revision、warnings；baseline/effective/overridden 与 schema 字段约束；
- save 错误：未知 envelope/字段、越界、交叉引用（preview≤output、compaction preview≤min_result）、旧混合审批字段均返回静态 section/field/code，live 与文件不变；
- save：全量校验、范围边界、revision 冲突、并发 save、持久化失败 live 不变；
- 热更新：下个 step 使用新预算/提示/审批设置；活动 turn 不被取消/重写；
- tools：保存后 restart_required=true，重启后工具配置实际生效且 restart_required=false；
- reset：恢复启动配置并热更新 runtime/prompts；幂等；
- 无密钥/路径内容回显。

WebUI：

- node：能力缺失隐藏、分区渲染、脏/reset/冲突、字段校验、工具重启提示、API Key 输入提交后清空且不回显；
- 浏览器：真实 core 下设置保存→重新读取→重启 core→生效；工具保存后提示需重启；设置区、顶栏和旧设置深链接中没有工作区目录选择或保存入口；移动端分区切换；刷新后通过 get 重建草稿，不能把本地草稿当已保存；团队/KB 视图只经 RPC 读取持久状态；
- 边界：UI 只走 RPC，不读数据库/journal/资产/Provider 凭据文件；Core schema/defaults 缺失时禁止保存；测试需证明 fallback 不成为权威；
- 不因设置页破坏聊天/审批/导出/回放。

审查以失败、并发和旧 Core 反例复核接口行为；执行入口见[开发指南](development.md#verification)，实测结果见[验证基线](../02-system-specification/validation.md)。

## 8. 迁移与兼容

- 新文件版本 1；未来字段增加 version+迁移，不在旧二进制上猜测；
- 旧二进制不识别新 TOML/设置字段时会报 invalid TOML；升级后应使用同版本二进制。文档增加一条升级提示，避免把版本不匹配误判为配置内容错误。`runtime.auto_approve`、`PA_RUNTIME_AUTO_APPROVAL` 和 `runtime.approval_model` 已从保存接口移除（注：磁盘旧 `harness-settings.json` 加载时会静默忽略已废弃的 `auto_approve`/`approval_model` 键，见 `src/harness_settings.rs`，但保存 RPC 严格拒绝）。AI 裁决只由[工作台全局设置](workspace-host.md#global-ai-approval)管理，没有 TOML、ENV 或 Harness overlay 的第二入口。
- reset 不删除 provider overlay；两个设置文件独立；
- API 新增 capability，旧 Core 下 WebUI 隐藏设置中心，保留现有 Provider 设置能力。

## 9. 与参考 Harness 的关系

参考 `reference/deepseek-harness` 的信息架构：左侧会话、中央对话、右侧 inspector、独立设置页、搜索/命令面板、清晰的状态/空态；参考 `reference/hermes-agent` 的设置分区、profile/config capabilities、插件设置和桌面级导航。reference/ 只读；只借鉴层级与交互原则，不复制其代码、样式、文案或数据模型。
