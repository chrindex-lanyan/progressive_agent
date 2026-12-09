<a id="top"></a>

# 数据、业务接口与事件参考

本文是查阅手册，分为概念模型、业务方法和持久事件三部分。需求与验收以[主规格](spec-20261031.md)为准；完整处理链路见[总体设计](../03-detailed-design/design-20261031.md)，实际运行接线见[运行契约](../03-detailed-design/m1-contract.md)。

| 内容 | 阅读规则 | 入口 |
| --- | --- | --- |
| 实体与字段 | 概念模型用于说明关系；实际结构以对应版本 schema/DTO 为准 | [数据模型](#data-model) |
| 业务方法 | 方法索引包含已实现切片和后续草案；调用前检查实例能力与当前参数 | [方法索引](#api-methods) |
| 持久事件 | 用于理解日志角色和载荷；读取时按事件版本校验 | [事件目录](#event-catalog) |
| 协议保护与结算 | 续接、主结果、准入、文件发布等概念 | [增量参考](#v030-additions) |

[FR-HAR-01～18](spec-20261031.md#general-harness)按主线与候选选择；实际进入施工的能力再补接口，候选阶段仅保留使用条件。本页保留原实体与方法锚点，便于既有需求和设计继续引用。

<a id="data-model"></a>

## 1. 数据模型（概念级）

本节给出概念模型，结构细节可在实现时调整，行为以[主规范第5节](<spec-20261031.md#sec-5>)和[第6节](<spec-20261031.md#sec-6>)为准。

- **身份与真源**：UUID表示稳定业务身份，名称只作标签；回放依赖历史记录和不可变资产，业务状态以 SQLite 为准；TOML 提供配置基线，在线设置 overlay 按[配置优先级](../03-detailed-design/harness-settings-20261102.md)覆盖。
- **运行态与认证**：核心有效业务Grant只驻留内存，历史审计不恢复授权；核心ClientRef及客户名额在重启后重新登记。接入凭据与认证会话归插件管理，不据Core重启清空配置Token，见[接入状态分责](<#model-accesssession>)和[ADR-073](<../03-detailed-design/decision-records.md#adr-073>)。
- **恢复与备份**：业务边界按[ADR-056](<../03-detailed-design/decision-records.md#adr-056>)收敛；完整备份覆盖日志、业务状态与必要依赖，记录导出不能替代完整备份。

关键不变量保留在 [主规范 7.2](<spec-20261031.md#sec-7-2>)，这里不重复。

| 领域 | 实体入口 |
| --- | --- |
| [配置与会话](<#models-config>) | [Provider](<#model-provider>)、[ModelConfig](<#model-modelconfig>)、[Workspace](<#model-workspace>)、[Session](<#model-session>) |
| [历史与回放](<#models-history>) | [SessionEvent](<#model-sessionevent>)、[RequestSnapshot](<#model-requestsnapshot>)、[ReplayAsset](<#model-replayasset>)、[ReplayAssetRef](<#model-replayassetref>)、[SurfaceReplacement](<#model-surfacereplacement>) |
| [工具与访问控制](<#models-tools>) | [ToolAudit](<#model-toolaudit>)、[Approval](<#model-approval>)、[AgentApprovalState](<#model-agentapprovalstate>)、[ToolCallState](<#model-toolcallstate>)、[AuthorizationGrant](<#model-authorizationgrant>)、[AccessSession](<#model-accesssession>) |
| [团队与计划](<#models-team>) | [Team](<#model-team>)、[TeamMember](<#model-teammember>)、[TeamMessage](<#model-teammessage>)、[TaskNodeList](<#model-tasknodelist>)、[TaskNode](<#model-tasknode>)、[TeamTask](<#model-teamtask>)、[MemberCompletion](<#model-membercompletion>)、[MemberRun](<#model-memberrun>)、[MemberAwait](<#model-memberawait>)、[TeamMessageDelivery](<#model-teammessagedelivery>)、[AgentWake](<#model-agentwake>)、[TaskDispatch](<#model-taskdispatch>)、[BlackboardEntry](<#model-blackboardentry>) |
| [资料库](<#models-kb>) | [KbCategory](<#model-kbcategory>)、[KbItem](<#model-kbitem>)、[KbRelation](<#model-kbrelation>)、[KbTag](<#model-kbtag>)、[KbItemTag](<#model-kbitemtag>)、[KbRelatedTag](<#model-kbrelatedtag>)、[KbEvidence](<#model-kbevidence>)、[KbRevision](<#model-kbrevision>)、[KbChangeProposal](<#model-kbchangeproposal>)、[KbMergeJob](<#model-kbmergejob>)、[KbMergeItem](<#model-kbmergeitem>) |
| [插件与后台任务](<#models-services>) | [PluginProcess](<#model-pluginprocess>)、[SearchProvider](<#model-searchprovider>)、[ExportJob](<#model-exportjob>)、[SchedulerJob](<#model-schedulerjob>) |

<a id="models-config"></a>

### 配置与会话

<a id="model-provider"></a>

#### Provider

**字段草案**

- id（UUID）、name、protocol、source（builtin/plugin）、`plugin_id`、`base_url`、headers、proxy
- `credential_ref`、enabled

**约束与说明**

- 名称仅作标签、按作用域唯一；
- TOML 提供启动基线；在线目录以 `provider.settings.*` 管理的持久 overlay 为准，SQLite 仅作缓存；
- `credential_ref` 只存引用。
- 删除前需解绑会话

<a id="model-modelconfig"></a>

#### ModelConfig

**字段草案**

- id（UUID）、`provider_id`、`model_name`、`context_window`、`max_output`、`input_threshold`
- `output_threshold`、vision、`reasoning_efforts`、`default_effort`、`effort_map`

**约束与说明**

- 属于一个 Provider；
- 模型名在 Provider 内唯一。
- 输入阈值驱动压缩，输出阈值只用于请求构造与告警

<a id="model-workspace"></a>

#### Workspace

**字段草案**

- id（UUID）、owner、name、`main_folder`、`extra_folders`、remote、status（`active`/archived）
- `archived_at`、`archived_kb_status`

**约束与说明**

- 同一实体取消归档保留 id、会话/资料/提案关联，校验路径冲突但不自动启动会话或复活 Grant；
- 独立新建才换 id；
- 活跃主文件夹唯一；
- archived 不参与默认检索/调度/运行，磁盘文件不由移除删除；
- `extra_folders` 每项含 path 与 access(read/write)。
- owner 为多用户预留

<a id="model-session"></a>

#### Session

**字段草案**

- id（UUID）、owner、`workspace_id`、title、status、`model_selection`、`system_prompt_ref`
- `wake_block_reason`、`resume_required`

**约束与说明**

- 标题可变、可重复；
- 属于一个工作区；
- 对话进度由事件投影维护；
- 显式停止/暂停与预算唤醒限制持久化于 SQLite，须用户明确恢复。
- owner 为多用户预留

<a id="models-history"></a>

### 历史与回放

<a id="model-sessionevent"></a>

#### SessionEvent

**字段草案**

- `schema_version`、seq、`session_id`、type、payload、`created_at`

**约束与说明**

- 存储于每会话 JSONL；
- 只追加、不改写；
- `session_id`+seq 唯一。
- 模型可见即已记录

<a id="model-requestsnapshot"></a>

#### RequestSnapshot

**字段草案**

- seq、`session_id`、`agent_id`、`model_selection`、`request_params`、`projection_version`
- `renderer_version`、`system_prompt_ref`、`tool_schema_ref`、`tool_schema_digest`、`input_event_seqs`
- `replacement_refs`、`step_clock`、`replay_asset_refs`、`debug_request_ref`（可空）
- `rendered_request_digest`、`replay_status`、`last_checked_at`

**约束与说明**

- 记录所属 Agent 实际提交的规范化模型输入；
- `replay_asset_refs` 为必需依赖，`debug_request_ref` 仅供诊断、允许失效且不影响回放；
- 摘要仅校验，不代替内容；
- `step_clock` 保留当时采样值/时区。
- 回放可用性按必需资产实际完整性验证，缓存 ok 不代替检查

<a id="model-replayasset"></a>

#### ReplayAsset

**字段草案**

- id（UUID）
- kind（`system_prompt`/`tool_schema`/replacement/message/`tool_result`/attachment/`request_blob`）
- `content_ref`、digest、size、`created_at`、`retention_class`（replay/debug）

**约束与说明**

- 内容不可变；
- 必需 replay 内容由 ReplayAssetRef 强引用，不因归档/导出/TTL 删除；
- debug `request_blob` 仅作为可选诊断附件，允许按策略清理，缺失不导致 `replay_status`=`missing_asset`。
- 跨会话去重不授予跨会话读取权

<a id="model-replayassetref"></a>

#### ReplayAssetRef

**字段草案**

- id（UUID）、`asset_id`、`session_id`、`agent_id`、`request_seq`、kind、`created_at`

**约束与说明**

- 仅登记必需 replay 依赖，(`asset_id`, `session_id`, `request_seq`) 唯一；
- 不为可选 `debug_request_ref` 建立强依赖；
- 保留/归档会话保持引用；
- 真正删除或经明确许可释放历史后，才可解除引用并检查其他依赖再 GC。
- 回放检查重新验证所需内容与摘要

<a id="model-surfacereplacement"></a>

#### SurfaceReplacement

**字段草案**

- id、`session_id`、reason、`start_seq`、`end_seq`、`replacement_event_id`、`created_at`

**约束与说明**

- 压缩或提示词替换的遮蔽范围。
- 投影时使用，原始事件保留

<a id="models-tools"></a>

### 工具与访问控制

<a id="model-toolaudit"></a>

#### ToolAudit

**字段草案**

- id、`session_id`、`member_id`、`run_id`、tool、`args_digest`、`result_digest`、`approval_id`、耗时、错误

**约束与说明**

- 审计用途。
- 参数与结果只存摘要或脱敏副本

<a id="model-approval"></a>

#### Approval

**字段草案**

- id、`session_id`、`tool_call_id`、risk、stage（automatic/manual）、`automatic_error`、`reason_code`
- `format_rejection_count`、status、`decided_by`、reason、`expires_at`

**约束与说明**

- 最终批准/拒绝后不可变；
- 自动阶段不可用/异常不是批准，保持不执行并转人工；
- 人工拒绝/超时则最终拒绝。
- 格式驳回与服务故障分别记录，格式升级后的合法人工确认关联恢复记录

<a id="model-agentapprovalstate"></a>

#### AgentApprovalState

**字段草案**

- `session_id`、`agent_id`、`format_rejection_streak`、`format_review_required`
- `last_counted_tool_call_id`、`triggered_by_call_id`、`resolved_by_approval_id`、`updated_at`

**约束与说明**

- SQLite 按稳定 Agent 身份保存计数/人工标记；
- 同一调用去重，复用成员或重启不绕过。
- 仅合法调用获人工确认后解除格式标记，不改变用户配置、权限或停止/预算状态

<a id="model-toolcallstate"></a>

#### ToolCallState

**字段草案**

- `tool_call_id`、`session_id`、`agent_id`、`member_id`、`run_id`
- state（`not_started`/`in_progress`/`settled`/`unknown`）、`recovery_kind`（ordinary/`durable_wait`）
- `idempotency_key`、`intent_event_seq`、`dispatch_marker_ref`、`result_event_seq`、`verification_ref`
- `reconciled_at`

**约束与说明**

- 意图只表示计划，dispatch 标记在副作用前持久化并表示可能已执行；
- 专用等待先对账；
- 已知真实结果恢复为 `settled`，已记录 `outcome_unknown` 仍为 `unknown`；
- 可确认未派发才 `interrupted`，证据不足/矛盾保守为 `unknown`；
- 已有工具响应不重复补写。
- 核验以追加记录表达，不改已见历史，不用 `settled` 字样推断失败操作从未产生效果

<a id="model-authorizationgrant"></a>

#### AuthorizationGrant

**字段草案**

- id、grantee、scope、target、mode、`expires_at`、`revoked_at`、`created_by`

**约束与说明**

- 仅内存、不写盘、进程退出失效；
- 审计事件可持久化；
- 自动审批不得创建。
- 撤销阻止后续调用，进行中调用按已定审批完成并审计

<a id="model-accesssession"></a>

#### 接入状态分责：插件认证会话与核心逻辑客户

**核心字段草案（IngressClient）**

- 核心ClientRef、插件实例引用、插件逻辑客户键、登记/活动/结束状态；用于归组、路由与默认4/最小1的容量管理，不是用户认证凭据。
- 同一WebUI的HTTP/WS绑定一个逻辑客户；不以共享配置Token或OS用户名把所有客户合成一个，也不逐请求/物理连接计数。
- 核心重启/插件退出清旧引用和占用；客户结束/超时回收不自动停止后台业务。

**插件内部状态**

- 口令/Token、登录、Cookie/Bearer或SSH认证、过期与关联规则由接入插件定义；不再由核心保存token_hash或生成/验证启动码。
- Linux 正式 WebUI 默认校验用户配置口令/Token；核心不输出该值，不提供统一auth.verify/auth.ws_handshake业务方法。
- 认证失效、核心名额回收与业务任务结束是三个生命周期，不能以短HTTP连接结束或单个WS关闭无条件替代整个客户结束。

<a id="models-team"></a>

### 团队与计划

<a id="model-team"></a>

#### Team

**字段草案**

- id（UUID）、`session_id`、`leader_member_id`

**约束与说明**

- 与会话一对一；
- 恰好一个 leader。
- 名称/标题不承担关系

<a id="model-teammember"></a>

#### TeamMember

**字段草案**

- id（UUID）、`team_id`、name（团队内唯一，仅显示）、role、`model_selection`、persona、`tool_scope`、status
- `parent_member_id`、`active_run_id`、`last_completion_id`、`last_finished_at`、`wake_block_reason`

**约束与说明**

- 成员身份与上下文可复用；
- `active_run_id` 指向当前执行，结束后不销毁成员；
- 运行结果以对应 MemberCompletion 为准，不把 completed/failed 当成员永久退役。
- 仍受显式停止/暂停和预算限制

<a id="model-teammessage"></a>

#### TeamMessage

**字段草案**

- id、`team_id`、`sender_id`、`sender_run_id`、`recipient_id`、`related_run_id`、`completion_id`
- kind（chat/completion/`notification`/await）、`content_ref`
- state（aggregate：queued/delivered/consumed）、`created_at`、`wake_result`

**约束与说明**

- recipient 为空表示广播；
- 消息内容用 `content_ref`/不可变副本；
- 整体 state 只作聚合，逐接收者状态以 TeamMessageDelivery 为准；
- 界面查看不推进 Agent 消费。
- 普通消息与完成通知分开

<a id="model-tasknodelist"></a>

#### TaskNodeList

**字段草案**

- `session_id`、revision、`reminder_interval_sec`、`last_reminded_at`、`last_checked_turn_id`

**约束与说明**

- 每个会话一份；
- 由主智能体/leader 维护；
- 用户只读可见；
- 子智能体不可读写；
- 与 TeamTask 独立。
- 周期提醒与自行停止续行是不同触发方式，续行幂等性由 `source_turn_id` 调度记录保证

<a id="model-tasknode"></a>

#### TaskNode

**字段草案**

- id（UUID）、`session_id`、title（可变、可重复）、detail、status（pending/`in_progress`/done/`blocked`）
- `order_index`、`blocked_reason`、`waiting_for`、`unblock_condition`、revision、`created_at`、`updated_at`
- `completed_at`

**约束与说明**

- 仅 leader 工具批量添加/更新；
- 用户端只读；
- CAS 使用列表 revision；
- `blocked` 时必须说明真实外部阻塞原因和等待对象/解除条件；
- 全部完成或空列表不触发节点提醒/续行。
- harness 不自动标完成

<a id="model-teamtask"></a>

#### TeamTask

**字段草案**

- id（UUID）、`team_id`、subject（可变、可重复）、description、status、`assignment_mode`（auto/manual）
- `queue_state`（queued/assigned/`in_progress`/done/`blocked`）、priority、`owner_id`、`blocked_by`
- `required_tools`、`write_scopes`、`queued_at`、`dispatched_at`、`lease_id`、`dispatch_attempts`
- `max_attempts`、`recovery_policy`、`recovery_evidence_ref`、`last_error`、revision

**约束与说明**

- revision 用于并发更新；
- 状态受控枚举；
- 一个任务同一时间最多一个有效 assignment；
- 失联且无法安全接续时 `blocked`，不能把旧状态投射到新执行；
- 恢复策略/证据不由模型自报单工具幂等替代。
- 显式指派忙时排队

<a id="model-membercompletion"></a>

#### MemberCompletion

**字段草案**

- id、`team_id`、`member_id`、`run_id`、status（completed/failed/stopped/`orphaned`）、`result_ref`
- `error_category`、`task_id`、`created_at`、`notified_at`

**约束与说明**

- 每个 `member_id` + `run_id` 的结束/失联通知按一条完成记录去重；
- `orphaned` 不是业务成功或确定失败，后续核验另追加证据/通知而不覆盖历史；
- 去重投递，不以成员身份代替执行轮次；
- 旧 run 结果不能覆盖新 run 状态。
- 禁止唤醒时保留通知，界面查看不等于模型消费

<a id="model-memberrun"></a>

#### MemberRun

**字段草案**

- id（UUID，即 `run_id`）、`team_id`、`member_id`、`task_id`、`dispatch_id`（可空）、attempt
- status（prepared/running/waiting/completed/failed/stopped/`orphaned`）、`lease_id`
- `owner_generation`、`started_at`、`heartbeat_at`、`finished_at`、`result_ref`、`error_category`
- `recovery_ref`

**约束与说明**

- 每次独立尝试一行；
- 正常推进须当前有效执行权，失效 owner 不得继续派发副作用；
- 消息型 run 与任务型 run 都需识别实际执行者；
- 旧进程的 running/waiting 行不是活性证据；
- 仅在安全检查点及效果确认后可登记恢复者，否则 `orphaned`；
- 终态与晚到核验证据不覆盖新 run。
- 整体重跑安全性不由单工具幂等推断

<a id="model-memberawait"></a>

#### MemberAwait

**字段草案**

- id、`leader_session_id`、`leader_agent_id`、`leader_turn_id`、`leader_tool_call_id`、`member_ids`
- `watched_runs`、`timeout_ms`（本次有效值）、`deadline_at`
- status（sleeping/resolved/`timed_out`/cancelled/`interrupted`）
- `wake_reason`（completion/message/`user_input`/timeout/`orphaned`/`interrupted`）、`result_ref`
- `delivery_refs`、`created_at`、`resolved_at`

**约束与说明**

- 同一 turn 中挂起的可恢复等待；
- `member_ids`/`watched_runs` 用于报告，不过滤合法消息；
- 恢复先确认对应调用和被关注执行的真实状态/有效 owner，不凭旧 running 行续等；
- 安全恢复保持原 deadline，过期按既有超时处理，否则仅收尾一次；
- 触发引用不等于正文已消费；
- 默认等待结果只引用触发消息，正文走原角色的单一投影路径；
- 结果/消费关联先完成对账，再由普通工具恢复处理剩余调用。
- 用户停止、预算、权限仍优先

<a id="model-teammessagedelivery"></a>

#### TeamMessageDelivery

**字段草案**

- id（UUID）、`message_id`、`recipient_id`、`delivered_to_run_id`（可空）、`consumed_by_run_id`（可空）
- state（queued/delivered/consumed）、`delivered_at`、`consumed_at`、`wake_result`

**约束与说明**

- (`message_id`, `recipient_id`) 唯一；
- 接收者身份决定路由，消费 run 记录实际处理者而不作为拒收旧来源的过滤器；
- 广播逐接收者处理，await 与 inbox 共用消费。
- 同一消息不因重投再次作为新输入，历史查询与正常请求重试不属于重复注入

<a id="model-agentwake"></a>

#### AgentWake

**字段草案**

- id（UUID）、`agent_id`、`session_id`、`target_run_id`（可空，记录实际承接执行）
- `source_refs`（message/completion/event 及来源 run）、`dedupe_key`、reason
- state（pending/claimed/completed/`blocked`）、`block_reason`、`created_at`、`claimed_at`、`completed_at`

**约束与说明**

- 同一 Agent 的唤醒请求可合并并保留全部来源，不能按来源 `run_id` 丢弃合法消息；
- 已有运行在安全边界消费，空闲/等待按规则唤醒，不开并发 turn；
- 消息到达与循环收尾须协调，避免丢唤醒。
- 执行前重验用户控制、工作区状态、预算与核验门槛

<a id="model-taskdispatch"></a>

#### TaskDispatch

**字段草案**

- id、`task_id`、`member_id`、`run_id`、mode（auto/manual）
- status（queued/assigned/started/completed/failed/cancelled/`orphaned`）、`lease_id`
- `lease_owner`、`owner_generation`、`lease_expires_at`、`heartbeat_at`、attempt、`created_at`
- `started_at`、`completed_at`、error

**约束与说明**

- 任务派发的执行权权威；
- MemberRun/TeamTask 相关字段是关联或投影，不是独立授权；
- 推进须当前有效 owner/代际/lease；
- 受信恢复器可标失联与阻塞但不伪造成功；
- 过期不证明旧操作没有效果。
- 安全接续保留已完成结果，新的尝试不重放已完成逻辑操作，只有明确整体重跑安全才可有限重派

<a id="model-blackboardentry"></a>

#### BlackboardEntry

**字段草案**

- id（UUID）、`team_id`、key、`content_type`（text/link）、text、`relative_link`、revision、`lock_mode`
- `lock_owner`、`lock_expires_at`、`created_by`、`updated_at`

**约束与说明**

- 每个会话团队独立；
- key 在团队内唯一；
- text 为普通文本，可含 URL/路径文字但不自动访问；
- `relative_link` 仅用于受控工作区相对文件引用；
- 不存二进制附件；
- 写入需持写锁并以 revision 校验。
- 锁状态持久化

<a id="models-kb"></a>

### 资料库

<a id="model-kbcategory"></a>

#### KbCategory

**字段草案**

- id（UUID）、`parent_id`、name、depth、scope（workspace/global）、`workspace_id`

**约束与说明**

- scope=workspace 时 `workspace_id` 必填；
- 全局库时为空；
- depth 不超过 3。
- 同父同名唯一，名称不是跨库主键

<a id="model-kbitem"></a>

#### KbItem

**字段草案**

- id（UUID）、`category_id`、title（可变、可重复）、body、process、structure、`relation_summary`、confidence
- status（draft/`active`）、revision、scope（workspace/global）、`workspace_id`、origins、`created_by`
- `created_at`、`updated_at`

**约束与说明**

- 保存当前资料版本；
- `active` 三要素必须完整；
- 模型候选新增/修改在 KbChangeProposal 中保存，不因待审而覆盖/隐藏 `active` 内容；
- origins（来源工作区/库、条目 UUID、revision、合并操作引用的集合）记录一个或多个来源；
- scope=workspace 时 `workspace_id` 必填。
- 大小受限

<a id="model-kbrelation"></a>

#### KbRelation

**字段草案**

- id（UUID）、`from_item_id`、`to_item_id`、`relation_type`、direction、`process_note`、`structure_note`
- confidence、`evidence_ids`、`created_at`、`updated_at`

**约束与说明**

- 端点用 UUID；
- 显式关系；
- 参与检索与关系遍历；
- 环检测。
- 置信度变化可审计

<a id="model-kbtag"></a>

#### KbTag

**字段草案**

- id（UUID）、name、scope（workspace/global）、`workspace_id`

**约束与说明**

- 同名标签在同一资料库内唯一；
- 名称不是跨库主键。
- 全局库标签与工作区库标签互不共享

<a id="model-kbitemtag"></a>

#### KbItemTag

**字段草案**

- `item_id`、`tag_id`

**约束与说明**

- 多对多

<a id="model-kbrelatedtag"></a>

#### KbRelatedTag

**字段草案**

- `item_id`、`tag_id`

**约束与说明**

- 不校验 tag 是否存在（见 [FR-KB-10](<spec-20261031.md#fr-kb-10>)）

<a id="model-kbevidence"></a>

#### KbEvidence

**字段草案**

- id（UUID）、`item_id`、type、locator、excerpt、`captured_at`

**约束与说明**

- `item_id` 用 UUID；
- 类型受控。
- 可增删并审计

<a id="model-kbrevision"></a>

#### KbRevision

**字段草案**

- id（UUID）、`item_id`、seq、`change_summary`、`changed_elements`、`confidence_before`、`confidence_after`
- `evidence_ids`、actor、`created_at`

**约束与说明**

- `item_id` 用 UUID；
- 默认仅保留最近 50 条；
- 裁剪策略可配置。
- 认知更新必须留痕

<a id="model-kbchangeproposal"></a>

#### KbChangeProposal

**字段草案**

- id（UUID）、scope、`workspace_id`、`target_item_id`（新增时可为空）、`base_revision`、`proposed_content`
- `proposed_relations`、`proposed_evidence`、`proposed_confidence`
- status（`pending_review`/approved/rejected/conflicted）、reason、`proposed_by`、`created_at`
- `reviewed_by`、`reviewed_at`、`result_revision`

**约束与说明**

- `target_item_id` 用 UUID；
- SQLite 保存独立候选变更与审核记录；
- 批准前不影响 `active` 数据或正式检索；
- 批准需当前权限（全局写 Grant）/三要素/基准版本校验并原子应用；
- 拒绝不改旧版，冲突不得静默覆盖；
- 归档时冻结为只读，取消归档后保持提案身份并重新校验。
- 所属库的权限与容量约束仍适用

<a id="model-kbmergejob"></a>

#### KbMergeJob

> **合并控制表（当前）**：使用 `kb_merge_jobs`/`kb_merge_units`/`kb_merge_mappings`；status 为 planned/applying/completed/partial/cancelled/conflict/failed，保存摘要、selection/summary、revision、error 与已应用来源。显式映射的 summary 含有界字段及集合逐项前后摘录、完整值指纹和截断计数，不保存整条正文或 Grant。具体语义统一见[合并契约](../03-detailed-design/m1-contract.md#kb-merge)。

**字段草案**

- id（UUID）、`source_workspace_id`、`target_scope`（global）
- status（preparing/`pending_review`/applying/completed/partial/failed/cancelled）、selection
- `source_snapshot_ref`、`target_base_revisions`、`plan_revision`、`preview_counts`、`created_by`
- `created_at`、`completed_at`、error

**约束与说明**

- 用户发起，源内容只读；
- 目标读取/写入分别检查有效 Grant，模型候选人工确认后才能应用；
- 启动/提交/归档关键段检查源空闲并防竞态，审核等待不持长锁；
- 源/目标变更或授权失效不静默继续旧计划。
- 记录已应用与未应用范围，失败/取消不删源

<a id="model-kbmergeitem"></a>

#### KbMergeItem

**字段草案**

- id（UUID）、`merge_job_id`、`source_refs`（来源 UUID/revision 集合）、action（create/update/skip）
- `target_uuid`、`base_target_revision`、`proposal_ref`、`idempotency_key`
- status（pending/applied/`skipped`/conflicted/failed）、`result_revision`、error

**约束与说明**

- 计划确认后绑定稳定逻辑操作和目标；
- create 首次分配新 UUID，update 保持已有目标 UUID；
- 同一次提交/重试复用目标与已应用结果，不重复新增或递增 revision。
- 追加多来源并校验关系/证据，错误不覆盖源或未确认的目标数据

<a id="models-services"></a>

### 插件与后台任务

<a id="model-pluginprocess"></a>

#### PluginProcess

**字段草案**

- id（UUID）、name（仅标签）、kind（access/search/document/provider）、capabilities、command、args、env、workdir；access是受核心托管的可信接入实现
- `protocol_version`、`timeout_ms`、`restart_policy`、status、`last_error`

**约束与说明**

- 真源 TOML（配置）加内存（运行状态）；
- 由 Harness 父进程启动并管理；
- 语言无关；
- stdin/`stdout` 专用于 NDJSON JSON-RPC 2.0，`stderr` 作限额/脱敏诊断。
- 运行状态仅内存，配置在 TOML

<a id="model-searchprovider"></a>

#### SearchProvider

**字段草案**

- id（UUID）、name、kind（deepseek）、`plugin_id`、endpoint、model、`credential_ref`、count
- `send_original_question`、options、enabled

**约束与说明**

- 真源 TOML；
- 凭据只存引用；
- 首版 DeepSeek Search 插件。
- 查询结果规范化

<a id="model-exportjob"></a>

#### ExportJob

**字段草案**

- id（UUID）、kind（session/kb）、target_id（UUID）、scope、format、status、内部artifact_path、checksum；对外使用任务/产物引用，不以私有路径或HTTP URL作唯一业务结果
- `created_at`、`completed_at`、error

**约束与说明**

- 导出任务；
- 仅用户发起；
- artifact 0600 + TTL；
- 状态持久化，重启时将未完成标记失败。
- 审计

<a id="model-schedulerjob"></a>

#### SchedulerJob

**字段草案**

- id、kind、`dedupe_key`、payload、`next_run_at`、state

**约束与说明**

- 重启后恢复调度状态；
- 调度租约用于单进程内的重复回调防护，不宣称分布式共识；
- 单进程调度；
- tasknode 续行以 session/agent + `source_turn_id` 去重，已处理源不重复唤醒；自然完成 run 在 wake 入队前已落库时不回填重建 wake。
- 执行前重验节点、控制状态和预算；恢复只完成已提交 snapshot 的 delivery 收尾，不启动新业务 turn。

<a id="api-methods"></a>

## 2. 业务方法索引

接入与认证归可信插件，核心仅提供通用业务RPC和内部插件桥；当前选择见[插件接入设计](<../04-plugin-api/api-transports-20261031.md>)。UDS/匿名管道及旧核心HTTP/WS选型只保留历史，不限制插件。以下索引混合当前已实现方法与留存草案；标为“已实现”的以实际 `system.info.capabilities` 与源码为准，插件登录/管理方法单列，不是公开核心接入接口。

[auth](<#api-auth>) · [system](<#api-system>) · [session](<#api-session>) · [approval](<#api-approval>) · [question](<#api-question>) · [grant](<#api-grant>) · [provider](<#api-provider>) · [settings](<#api-settings>) · [workspace](<#api-workspace>) · [kb](<#api-kb>) · [team](<#api-team>) · [tasknode](<#api-tasknode>) · [command](<#api-command>) · [plugin](<#api-plugin>) · [export](<#api-export>) · [search](<#api-search>) · [notify](<#api-notify>)

<a id="api-auth"></a>

### 接入认证方法归插件，不属于核心业务API

旧auth.verify/auth.ws_handshake/auth.logout及核心验证码/Bearer示例记录了过去方案；当前认证接口和生命周期由所选可信接入插件定义。HTTP/WS、SSH Channel等可以有不同登录封装，但接入认证由插件执行；当前自动 Token 启动辅助见[实现差异](../04-plugin-api/api-transports-20261031.md#implementation-differences)。

Linux默认正式 Rust WebUI 是唯一预置 Web UI，采用配置口令/Token；核心只接收插件认可且已登记的ClientRef及通用业务请求，执行逻辑客户容量和业务规则，不做第二次凭据校验。具体插件可自行使用auth.*命名，但不得把它当作当前核心方法清单。

<a id="api-system"></a>

### system

**方法索引**

- system.info

**说明**

- 返回版本、构建信息与实际能力清单。workspace、KB、Provider、插件及团队能力按服务就绪情况追加，客户端逐项门控；`team.activity` 是实时事件，方法查询使用 `team.completion.list` 等独立入口。
- `team` 字段暴露 `auto_dispatch` 与 `team.get.capabilities.auto_dispatch` 同源（dispatch readiness）；`completion_read_ready` 控制 completion.list/history，`team_dispatch_ready` 控制 auto；

  无 runtime 时 auto=false，但 history/activity 可读；`schema_version` 与团队 persistence 的当前值见[持久边界](../03-detailed-design/m1-contract.md#storage)；`team.message_wake`/`team.completion.wake`/`team.manual_completion.wake` 等 additive 能力只表示各自持久通知契约可用，不保证 runtime 已配置/空闲，await/auto_wake=false；

  `team.member.kb_proposal` 是展示/发现能力，不是 tools=true 准入；KB 最低 DB schema 为 6，KB index schema 为 1。
- 核心提供承载无关健康/版本数据；GET /healthz、GET /version是 WebUI/HTTP 插件的可选外部绑定，不是核心直接HTTP路由

<a id="api-session"></a>

### session

已实现的会话与控制入口如下；通用 `session.update` 仍为草案。模型绑定与提示更新使用表中的专用方法。

| 类别 | 方法 | 关键参数与返回 |
| --- | --- | --- |
| 会话 | `session.create` | `operation_id`、可选 `title`、可选 `selection{provider_id,model_id}`、可选 `interactive`（默认 true）；显式 false 返回 interactive=false，旧默认响应形状不变；返回会话信息并发出 `session.event` 通知 |
| 会话 | `session.list` | 可选 `limit`（1..1000）、`lifecycle`（active/archived/deleted/all，默认 active）；返回 sessions、metadata、truncated |
| 会话 | `session.get` / `session.metadata` | `session_id`；分别返回会话信息与 metadata（lifecycle/selection/system_prompt/prompt_mode/revision） |
| 会话 | `session.events` | `session_id`、`after_seq`（规范十进制字符串，默认 `"0"`）、可选 `limit`（1..1000，默认 100）；返回 events/next_seq |
| 会话 | `session.transcript` | `session_id`、`after_seq`（默认 `"0"`）、可选 `limit`（1..128，默认 32）；返回 messages/next_seq/has_more，渲染版 user.message 带 display_content 与 injection |
| 会话 | `session.state` | `session_id`；返回 session/controls/inputs/runs/metadata/management_pending/stop_mode/active_run_id/pending_approval_id/configuration/approval_state 等 |
| 控制 | `session.submit` | `session_id`、`operation_id`、`text`（非空白、≤128 KiB）；控制命令在此明确拒绝；返回入队记录和 queued |
| 控制 | `session.command` | `session_id`、`command`；`/stop` 或 `/compact`；无参数，可含首尾空白。stop 返回 control_only=true/queued=false，compact 返回 queued/pending/already_queued；详情见[运行契约](../03-detailed-design/m1-contract.md#control) |
| 控制 | `session.stop` / `session.resume` | `session_id`；stop 可选 `mode`（boundary/immediate，默认 boundary），resume 可选 `reset_budget` |
| 生命周期 | `session.archive` / `session.delete` / `session.restore` | `session_id`、`operation_id`；返回 operation/metadata/state 与 requires_resume |
| 核验 | `tool.verification.list` | `session_id`；返回 unresolved（≤64）、unresolved_total、verifications（≤64）、verifications_total、requires_explicit_resume |
| 核验 | `tool.verification.submit` | `session_id`、`operation_id`、`call_id`、`resolution`（confirmed_not_executed/confirmed_completed）、`evidence`（非空白、≤16 KiB） |
| 核验 | `tool.verification.acknowledge` | 操作者；`session_id`、`operation_id`、`call_id`、`primary_event_id`；保留未知、要求显式恢复；见[运行契约](../03-detailed-design/m1-contract.md#control) |
| 审批 | `approval.list` / `approval.decide` | list 取 `session_id`；decide 取 `session_id`、`approval_id`、`approved`、可选 `reason` |
| 提问 | `question.list` / `question.answer` / `question.cancel` | list 取 `session_id`、可选 limit 1..200；answer 取 `session_id`、`question_id`、`operation_id` 与互斥 text/option_ids；cancel 取 session/question ID。回答不是审批，详见[提问合同](../03-detailed-design/sessions.md#questions) |
| 模型 | `session.configuration` | `session_id`；只读检查，不写 durable metadata |
| 模型 | `session.model.select` | `session_id`、`operation_id`、`selection{provider_id,model_id}` |
| 提示 | `session.prompt.set` | `session_id`、`operation_id`、`prompt`、可选 `mode=override/append`；prompt 必须显式存在。缺省 override 保持旧行为：null 继承、空串是覆盖；append 组合当前继承提示与正文，null+append 拒绝 |
| 回放 | `session.replay` | `session_id`；逐 request.snapshot 重建并比对 request_sha256，不调用模型/工具、不用当前配置或工具表 |

**说明**

- 会话CRUD、输入/注入、显式停止、用户明确恢复（先校验预算）、事件补拉和导出；手动压缩/停止走 `session.command`（`/compact`、`/stop`），不是独立 `session.compact`；网络断连不等于业务停止。
- `session.plan.get` 只读当前会话的个人 plan（≤500 项、依赖 ≤64），返回 revision、`reminder_interval_sec`（默认 600）、`last_reminded_at`、`last_checked_turn_id` 和有序 items（含 detail/order_index/阻塞/完成时间等元数据）；持久化在团队 schema 中，不等同于团队任务板；`session.plan.set` 已移除，RPC 返回 -32601 且 revision 不变。

<a id="api-approval"></a>

### approval

**方法索引**

- approval.list
- approval.decide

**说明**

- 审批列表与决策

<a id="api-question"></a>

### question

**方法索引**

- question.list
- question.answer
- question.cancel

**说明**

- 主 Agent 的 `user.question` 产生一次一个结构化问题；公共 RPC 只负责读取、明确回答和取消。问题/答案 ID、超时、迟到与重启语义见[提问契约](../03-detailed-design/sessions.md#questions)。
- `question.answer` 必须携带独立 `operation_id`，不写 inputs、不产生审批 permit、不调用 `approval.decide`，也不因回答而创建新 run。

<a id="api-automation"></a>

### automation

**已实现方法**

- automation.list
- automation.save
- automation.set_enabled
- automation.delete
- automation.runs

**说明**

- 用户创建绑定会话的一次性或固定周期任务；Core 调度后进入普通输入、预算、审批与工具权限流程。模型不能创建或编辑自动化。
- 定义使用 revision/CAS，领取与暂停/删除串行化；漏周期最多补一次，未知执行效果不自动重跑。字段、限额、恢复和结果口径见[自动化契约](../03-detailed-design/sessions.md#automations)。

<a id="api-grant"></a>

### grant

**方法索引**

- grant.list
- grant.grant
- grant.revoke

**说明**

- 当前实现为 `grant.list/grant.grant/grant.revoke`，仅作用于 KB global scope；subject 只能操作自己的 grant。
- 仅内存，不写盘；客户端关闭或 Core 退出即清理，重启不恢复。
- 当前客户端记录、跨窗口撤权及响应约束统一见[授权契约](../03-detailed-design/kb-reuse.md#两级范围与-grant)；跨会话/工作区及完整工具授权仍由 R-04 跟踪。

<a id="api-provider"></a>

### provider

**已实现方法**

- provider.info
- provider.catalog
- provider.test
- provider.settings.get
- provider.settings.save
- provider.settings.reset

**说明**

- TOML 为启动基线，数据目录的私有 `provider-catalog.json` overlay 优先；reset 删除 overlay；
- 在线目录只保存凭据引用（环境变量名或 0600 绝对路径），不保存密钥值；
- 直填凭据先写入新的私有文件，再原子发布目录；提交前失败保留旧目录和旧凭据。清除凭据在目录提交后生效，随后清理无引用文件；清理失败返回 `provider_key_cleanup_pending` 告警，再次保存或重置可重试。旧固定路径仍可读取；
- provider.test 每次只做一次显式 GET 模型列表，不调用推理；
- 保存后的目录热替换后续请求，已冻结的 step 模型不变；协议支持边界仍以实际 profile 为准。

<a id="api-settings"></a>

### settings

**已实现/规划方法**

- harness.settings.get
- harness.settings.save
- harness.settings.reset

**说明**

- 持久化 runtime/approval/prompts/tools 到 `<data_dir>/harness-settings.json`（0600、严格 JSON、revision/CAS）；
- runtime/prompts 在下一个 step/turn 生效；tools 保存后需重启 Core；
- get 返回 source/revision/effective/apply/restart_required/只读启动域/静态 warnings；不包含凭据、Provider 目录或插件 opaque 配置；
- 完整契约见 [Harness 配置中心设计](<../03-detailed-design/harness-settings-20261102.md>)。

<a id="api-workspace"></a>

### workspace

**已实现方法**

- workspace.settings.get / workspace.settings.save / workspace.settings.reset（旧独立 Core 启动兼容；不作为工作台设置或路由接口）
- workspace.get / workspace.list
- workspace.archive / workspace.restore

**说明**

- **独立 Core 的旧启动目录配置**使用 durable overlay：`<data_dir>/workspace-settings.json`，严格 JSON v1、0600、原子写、≤1 MiB、u64 revision CAS；
- get 返回 `effective.workspace_dir`、`source`、`revision`、`restart_required=true`、`current.workspace_dir`、`warnings`、`limits`、`apply.workspace=restart_required`；
- save 取 Core 主机绝对目录与可选 `expected_revision`；目录必须已存在、可读、非根、非数据目录或其后代，拒绝符号链接逃逸；reset 回到 TOML/ENV 启动配置；两者都不改变当前进程的工作区，必须重启 Core；
- Linux schema 21 起的 workspace.get 返回当前身份/路径/lifecycle/revision/execution_available；workspace.list 默认 active，可指定 lifecycle=archived/all，返回 current 标记和 current_workspace_id，最多 10000 项；
- workspace.archive/restore 只管理当前身份，要求 workspace_id、operation_id、expected_revision、confirm=true。归档保留项目与历史、停止会话并撤销相关授权；恢复不启动旧运行，详细准入和幂等语义见[运行契约](../03-detailed-design/m1-contract.md#workspace-lifecycle)；
- Linux schema 22 已提供[停机显式新建/选择身份](../03-detailed-design/m1-contract.md#workspace-identity)，同路径另建保留原归档身份并分配新 UUID，恢复校验活跃路径冲突；独立 Core 不支持在线切换；Linux 工作台切换走宿主接口，通用 workspace.upsert/export 仍未实现。KB merge 由独立 kb.merge.* 提供；KB-local kb.scope.archive 与工作区生命周期相互独立，恢复工作区不解除独立的 KB 归档。剩余范围见[todo](../01-functional-requirements/todo.md)。

**Linux Core 原生多工作区契约**（[启动](../03-detailed-design/development.md#workbench-run)）：Core 的本机受信 Unix socket 接收 NDJSON。外层 `workbench.request` 参数为 `{workspace_id?,request}`，返回内层 JSON-RPC 应答。无作用域只支持 `workbench.list`、`workbench.browse`、`workbench.add`、`workbench.open`；业务调用须明确提供已就绪的工作区 UUID。`workbench.subscribe {workspace_id}` 在同一连接订阅，产生带 `{workspace_id,event}` 的 `workbench.event`。会话通知超过 1 MiB 时，原作用域内改发轻量 `session.state`，提示按现有 API 对账，不因单帧超限断开订阅；状态通知仍保留生命周期与修订号。WebUI 把浏览器的 `X-PA-Workspace` 和 `/ws?workspace_id=<UUID>` 转发给这一契约；不保存业务状态，不在找不到工作区或会话时回退。`session.create` 不接收 cwd。

<a id="api-kb"></a>

### kb

当前接口按主题维护，具体参数、能力发现、版本和降级规则以链接契约为准。本节不重复施工日志、历史能力总数或测试轮次；状态统一见[待办](../01-functional-requirements/todo.md)，最新实测见[验证基线](validation.md)。

| 主题 | 当前入口与行为 |
| --- | --- |
| 基础资料与观测 | 分类、标签、条目、证据、容量及 scope 的读写入口见[KB 接线](../03-detailed-design/m1-contract.md#kb-current)。分类最多三级，active 资料须有分类和完整三要素；关联标签只作展示，不进入受控标签索引。 |
| 用户与模型授权 | 用户 global 操作持当前客户端 Grant；主会话读取是隐式能力，提交提案须有独立且绑定消费会话的写入授权，彼此不继承。撤权、生命周期及重启边界见[全局授权](../03-detailed-design/m1-contract.md#kb-model-global-read)。 |
| 主模型工具 | 工作区与获授权全局范围均支持有界查询、分类发现、新建/修改待审提案及逐次人工审批删除。模型不能审核提案；删除不会被自动审批代替。参数、注册范围及执行证据见[模型工具](../03-detailed-design/m1-contract.md#kb-model-tools)和[全局写入与删除](../03-detailed-design/m1-contract.md#kb-model-global-write)。 |
| 提案审核 | 候选与 active 分离；已有目标绑定基准版本，每目标仅一个 pending，批准以 CAS 原子应用，拒绝保持旧版。同操作重放不重复修订，归档冻结审核。用户证据/关系候选支持完整集合替换，模型集合入口继续随 P-03；字段、端点版本与 WebUI 边界见[提案契约](../03-detailed-design/m1-contract.md#kb-current)。 |
| 关系与历史 | [直接关系分页](../03-detailed-design/m1-contract.md#kb-current)、[有界关系图](../03-detailed-design/m1-contract.md#kb-relation-graph)分别报告范围、方向及截断；[保留修订历史](../03-detailed-design/m1-contract.md#kb-revision-history)和[保存的变更详情](../03-detailed-design/m1-contract.md#kb-revision-detail)只显示实际保存记录，不由当前内容伪造旧快照。 |
| 审计 | [审计列表与详情](../03-detailed-design/m1-contract.md#kb-audit-detail)支持条目、动作和 actor 精确过滤；读取本身不写审计。详情仅开放规定的提案/归档动作，digest 核验只覆盖声明字段，不代表完整历史或真实性证明。每次全局读取仍需当前权限。 |
| 整理合并 | [显式映射与集合差异](../03-detailed-design/m1-contract.md#kb-merge-candidates)支持明确主来源的多源分组、来源状态和保存后的完整分页；[一次模型整理](../03-detailed-design/m1-contract.md#kb-organization)生成可重读的待审目标内容，确认前不应用，源内容保留。跨工作区与归档来源须独立选择和授权。 |
| 归档与导出 | KB-local archive 仅冻结当前工作区 KB 写入，完整工作区生命周期另见[工作区契约](../03-detailed-design/m1-contract.md#workspace-lifecycle)。[KB 接线](../03-detailed-design/m1-contract.md#kb-current)规定只读 ZIP 导出、原始敏感内容确认、任务/产物引用、取消、TTL 和权限；导出不恢复授权、不导入或自动上传。 |

数据库当前版本以[存储契约](../03-detailed-design/m1-contract.md#storage)为准。kb.observe.summary.schema_version 表示 KB 最低需求，不能作为数据库当前版本。完整 FR-KB-01～18 和 FR-TOOL-10 的未验范围继续在 P-03 对账；已有 UI 审核人、时间与结果不能直接代验所有候选内容的完整阅读。

<a id="api-team"></a>

### team

**已实现方法**

- team.get
- team.member.create / list / stop / invoke
- team.message.send / list
- team.task.save / list / claim_next
- team.completion.list
- team.board.list / acquire / put / release / history

**说明**

- 团队、成员、消息、任务、黑板与个人 plan 持久化在 SQLite（[当前存储契约](../03-detailed-design/m1-contract.md#storage)）；团队懒创建，一个会话一个 leader，成员上限 32；
- `team.member.invoke` 支持显式 `tools`（默认 false）：tools=false/省略为 legacy 真实单轮无工具；tools=true 走独立 `team.member.tools` 门的成员工具循环；文件/KB 读取只读，pending proposal 由 T-37 独立能力发现；manual/auto 统一 token/finalizer/late/completion，持久化 run 与消息；leader 不能经此调用；成员停止或已有 running run 时拒绝；manual 终态 notify；
- **Team 只读工具循环 Stage1（当前，已完成 Linux 验收；完整 M5 未完成）**：`team.member.tools` 独立 gate，仅在 recovery 通过、非 stopping、runtime active 且 schema≥12 时广告；

  `system.info.capabilities` 与 `team.get.capabilities.tools` 同源，基础 `TEAM_CAPABILITIES` 不变。`team.task.save` 也显式 `tools`，创建默认 false、更新省略保留；

  auto candidate 复制 task.tools。tools=true 必须模型声明 tools，manual 失败/auto 候选跳过且不阻塞下一任务。只读 allowlist 为 `file.read`/`file.list`/`file.glob`/`file.search`/`help`（H-06；T-27 当时 `file.read`/`file.list`/`help`），help schema 同步过滤；

  write/edit/command/approval 不可达且非 allowlist 无副作用。manual/auto 共用 driver、冻结 RuntimeSettings 预算、step/tool CAS 证据和 finalizer；

  steps/requests/tool_calls 计数超限返回预算错误，不降级单轮；active_ms 在进度结算校验。T-27 当时 startup recovery 幂等结算 intent/prepared→interrupted、started→unknown，不重放；

  T-36 起 KB read started 为 interrupted/none，仅非 KB 仍 unknown；task-linked auto 仍按 T-24 转 blocked；task-less manual/idle 不转，T-32a task-linked manual 按该切片成功/失败/中断规则结算。

  activity 只有 content-free 元数据；team-local replay verifier 只对计数/顺序/hash/settled 对账，不调用 Provider/工具或重建 session，不等于完整 session replay/export。

  await/auto_wake 仍 false；完整成员工具/写工具/审批、完整 M5、自动重派、多实例 takeover、Windows/macOS 未完成；本 Stage1 未做真实 Provider 验收（Responses/Anthropic 仅 loopback）。

  Stage1 Linux 最终计数与 Firefox/独立复审证据见 implementation/progress 的 T-27。
- **Team 成员 workspace KB 只读工具 Stage2（T-36 已完成，Core/浏览器 registry 局部切片，Linux 验证；独立终审 P0/P1/P2=0）**：H-06 起无 KbService 时为五工具 `file.read/file.list/file.glob/file.search/help`；T-36 当时三工具不变，详见 [H-06 文件搜索](../03-detailed-design/workspace-tools.md#search)；

  安装后成员 registry 稳定追加 kb.search/kb.item.get（wire kb_search/kb_item_get），help 与执行共用动态名单。仅 model_search/model_item_get，workspace/active/有界、拒绝 scope/subject/global、archived 可读，不经过 ToolHost/RPC/KbGrants，无 per-member KB identity/audit。

  每次调用沿用成员证据/预算/permit，risk=allow/effect=none、无 approval/artifact；dispatch 后取消/截止等待真实 worker。Engine 按 durable row.tool_name、stop/finalizer 共用 helper 与 startup 三处 KB started→interrupted/none，非 KB 仍 unknown。

  无新 RPC/capability/UI/schema，schema15/wiring90 不变；WebUI 不推断 KB 可用性，团队 replay 仅结构验证。
- **Team 成员 pending KB proposal v1（T-37，已完成（Core/WebUI 局部切片，Linux 验证；独立终审 P0/P1/P2=0））**：T-36 只读 KB 工具之上仅增加成员工具 kb.proposal.create（wire kb_proposal_create），为已有 active workspace 条目记录 pending_review 候选，外部 API/UI 人工审核。

  成功仅 applied=false/requires_review=true 且 active body/revision 不变，不表示批准/active 写/主会话写/exactly-once；不提供 approve/reject/新 target/evidence 与 relations/global/merge、export、archive、restore/plan/member message/await/自动 retry 或完整 M4/M5。

  成员 registry 在 T-37/H-06 阶段为 5/7/8（当前已扩展为 5/8/10 项：无 KB 五工具 `file.read/file.list/file.glob/file.search/help`，有 KB 读取加 `kb.search/item.get/category.list` 为 8，proposal 就绪加 `kb.proposal.create/create_new` 为 10，开启团队通信另加 `team.message.send` 最多 11 项）；KB_READ_ONLY_TOOL_NAMES 仍仅用于只读 KB 工具的 interrupted 例外。

  system.info-only team.member.kb_proposal + TeamCapabilities.kb_proposal（默认 false）仅展示/发现，不是 tools=true 准入；完整 wiring 90→91（wiring91；

  T-36 时最多 90）、base TEAM_CAPABILITIES 13、无新 RPC。system.info.team.read_only_tools = member_tools_ready AND NOT member_kb_proposal_ready；

  H-06 后 schema<16/无 KB 为 true（分别 7/5 工具），proposal-ready 为 false 与 8 工具，team.tools/no_tools 不变。成员 adapter 仅 KbService::model_proposal_create(session, slot.call_id, args)，不用 ToolHost/主 KB/RPC/KbGrant/client_ref；

  仅 active workspace、base_revision CAS、单 target pending、有限 candidate/reason；scope/subject 解析前拒绝，archived kb_scope_archived 不建行；

  subject model:session:<root-session>，共享命名空间，无 per-member identity/Grant/audit。call_id 即 operation：同 id 同参返回原 pending，不重复写；

  同 id 不同参 kb_operation_reused；不同 id 同 target pending kb_proposal_pending；无自动重试。prepared effect=unknown，成功 pending result/confirmed，确定失败 failed/none，dispatch 后不确定 unknown，dispatch 前取消/截止/admission revocation interrupted/none；

  record_member_tool_result 存储边界校验 tool_name/status=completed/result.status=pending_review/applied=false/requires_review=true/非 nil proposal_id，其他/畸形 confirmed 拒绝不改行。

  unknown 走 mark_member_tool_unknown/content-free activity/member_tool_outcome_unknown + 现有 failure/progress finalizer，run 失败、task-linked task blocked/owner 清空，不设主会话 NeedsReview、不自动 retry/redispatch。

  started proposal 在 Engine::settle_unfinished、stop/success/failure finalizer、startup recovery 走 historical unknown；T-36 interrupted 例外仅限 kb.search/kb.item.get；

  confirmed 不被 stop/finalizer/recovery 改写；终态 unknown 仅真实 late confirmed pending 可升级 evidence，不复活 run/task/completion/wake/active item，late failure/none 保持 unknown。

  schema v15→16 先 counted repair，再单一 IMMEDIATE 只重建 team_member_tool_calls，effect CHECK 增加 confirmed，保留 rowid/全列/FK/unique/status CHECK、重建索引，失败保留 v15 且无 _v16 残留，单向迁移旧二进制拒绝 v16。

  验证记录见[当前状态](../01-functional-requirements/todo.md#status)。
- **Team 工具终态证据与恢复**：stop 与 progress finalizer 在同一 IMMEDIATE 事务内补齐缺失 provider call 行并结算 intent/prepared→interrupted、非 KB started→unknown；

  T-36 的 kb.search/kb.item.get started 在 Engine、stop/finalizer 与 startup 均转 interrupted/effect=none，其他工具语义不变；不重放 Provider/工具。

  非法/超长 provider id 与 tool name 使用确定性 SHA-256 占位，超过 256 KiB 的 arguments 保存 code+原始长度+SHA-256 descriptor 并置 format_error；原始值只在既有有界 step 响应中，counted=0 不增加 tools_used。

  terminal late result 仅 started/unknown 且 started_at 必须存在，interrupted 不可改写为 result。manual/auto finalizer 失败保留 active run、发 recovery_required 并关闭新 automatic dispatch，completion 读取与 manual tools gate 不被伪装成失败。
- **M5 安全重派 v1（T-29，已完成（Core/WebUI 安全重派 admission v1 局部切片））**：`system.info` 新增 system.info-only capability `team.task.redispatch`（不是 RPC、不进入 `TEAM_CAPABILITIES`/base13）；

  schema 仍 12，完整 wiring 84→85。`MAX_TASK_ATTEMPTS=2`，attempt=2 仅 auto；只允许完整失败的 auto 历史：stored/effective 均 auto、tools=false，旧 run.input==canonical(stored)==canonical(effective)，write_scopes 仅 effective==stored 且在 tools=false 下 inert（无历史快照）、owner NULL、无 active dispatch/run、无 tools/tool_calls/late、run/dispatch/completion 一一对应且 attempts 连续 1..N。

  否则 `team_task_redispatch_denied` + reasons（status_not_blocked/active_execution/unknown_or_incomplete/tools_history/input_changed/policy_changed/owner_present/attempt_limit/manual_history_unsupported）。

  普通 pending→blocked 保留且不消费 attempt；blocked→pending 重新 admission；completed/cancelled/in_progress→blocked|pending 均拒绝，不能分两段绕过。

  startup parking 跳过 active dispatch/running run，orphan/一致性 recovery 原语义不变；active 分支用 cfg(test) cleanup 后 hook 验证，不存在生产 same-epoch 特判。

  team.task.save pending、auto candidate、dispatch admission、startup repair 均走同一 admission；startup 将不安全 pending 幂等转 blocked，safe no-history 保持 pending。

  manual claim 仅 no-history，任何历史 `manual_history_unsupported`；manual invoke 不绑定 dispatch attempt（残余），不能作为重派路径。auto candidate 先过滤 unsafe pending；

  coordinator 仅在 dispatch Ok(None)（admission/CAS 拒绝）时排除该任务并 continue，candidate/dispatch storage/join error 均停止；manual success/failure 终态均 notify coordinator。

  失败不自动 pending/重派，完整 M5/await/takeover 未完成。
- **T-32a task-linked manual invoke（当前局部切片）**：`team.member.invoke` 可选 `task_id` 由独立 `team.member.task_invoke`/`team.get.capabilities.task_invoke` 门控，完整 wiring 88→89；

  无 task_id 的旧调用不变。仅 manual+in_progress+owner=member、canonical input/tools 精确匹配、无历史与活动执行的任务可在 start-run 同一 IMMEDIATE 内绑定，run.task_id=Some、dispatch_id=NULL、attempt=1；

  成功任务 completed，失败/stop/orphan 转 blocked，均 best-effort CAS+owner NULL。single-turn/tool progress、late finalizer、active TaskSave guard 与 recovery 均覆盖；

  history-bearing manual task 禁止 retry/pending/claim，leader 新建任务。T-32a 当时 manual completion 不创建 notice/wake；T-35 起首次正常 completed/failed 的独立唤醒见下一条，task-less/stop/orphan/late 仍不通知。

  WebUI 双 capability gate、可运行任务过滤、canonical 只读与 fresh team.get fail-closed。不是 manual retry、完整 M5 或跨平台验收。
- **T-35 task-linked manual completion notice/wake（当前局部切片）**：仅新产生的 task=Some、dispatch=NULL、attempt=1 manual run 首次正常 completed/failed（single-turn/tool progress）原子写入一条独立 `team_manual_completion` input 并在 cleanup 后 best-effort 唤醒 leader；

  task-less、automatic、stopped/orphaned、late/duplicate 与历史 completion 不回溯。独立 `ManualCompletionNoticeSource/Body`、`manual_notice_version=1`、producer=manual_member_invoke、renderer/digest 与 automatic v1 完全分离；

  body 不含 dispatch/member name/finish reason，summary/error 有界。schema v15 仅重建 inputs CHECK 增加新 origin，保留 rowid/全部 ID/消耗/索引；`team.manual_completion.wake` 与 `TeamCapabilities.manual_completion_wake` 同源，recovered/非 stopping/schema≥15，完整 wiring 89→90，不新增 RPC。

  notice.id=operation=completion.id，producer 同事务验 manual assignment 与跨业务碰撞；source 重验冻结 run/completion/notice provenance，但不把后续可变的 task assignment/status/owner/revision/subject/description 当权威。

  pure batch 只读，mixed direct 解锁，runner/projection/history/bundle 严格回放；零请求防 hot loop、无 timer/exactly-once。WebUI 独立三态与 ready/legacy/mismatch 任务提示，不从 auto completion/task invoke 推断。

  不是 manual retry、member/member、broadcast、await、takeover、完整 M5、真实 Provider 或跨平台验收。
- `team.task.claim_next` 只供 idle worker 显式窃取**无 owner 的 pending manual 队列**任务；assignment_mode=auto 由自动派发器处理，claim_next 返回 null、直接 claim_task 返回 team_task_not_claimable；按 priority 降序、created_at、id 的确定性顺序，依赖未完成不选；写入用 revision+owner CAS 原子领取；不是自动 dispatch；
- **assignment_mode（v10 additive）**：`NOT NULL DEFAULT manual` + CHECK；迁移旧行和省略字段的新建均为 manual；只有显式 RPC `assignment_mode=auto` 才进入自动队列；更新省略保留原值；非法值返回 invalid。owner reservation 不自动抢派/改派；reservation queue 与空闲优先领取未做；`queue_state` 只是只读投影；
- **dispatch/run/completion/late（v10 additive）**：`team_task_dispatches`、run 的 late/completion 字段为 additive；`dispatch.run_id` 单向外键，无循环；`run.task_id`/`dispatch_id` 非 FK，dispatch_id 反向唯一；admission 在 task+message+run+dispatch 同一 IMMEDIATE 事务；只有 `mark_dispatch_running` changed==1 后才调用 Provider；
- `team.task.save` 与 `claim_next` 都保证**同一 worker 至多一个 in_progress**；同一 member 至多一个 running run 由 SQLite partial unique index `team_member_one_running` 保障。旧 v5 重复 running 脏数据启动 fail closed；
- `TaskSave` 支持 `clear_owner`/`clear_blocked_by`：空 owner、空 blocked_by、空 write_scopes 默认保留，必须显式 clear；清除 owner 后仍 in_progress 会被拒绝；completed/blocked 可保持原状态，重入队必须显式 `status=pending`；pending 显式 owner 不算 busy/不被窃取；
- **stop（v10，T-24 修订）**：`team.member.stop` 不再早返回；取消 dispatch/run，写 stopped completion，释放 board locks；对每个成功取消的实际 running task-linked auto dispatch（T-24）或 T-32a task-linked manual run，在同一 IMMEDIATE 事务内 best-effort CAS：仅当 task 仍为该 team/member 所有且 `in_progress` 时转 `blocked`、owner NULL、revision+1、updated_at=now；

  外部已变 task 不覆盖，task-less manual run（task_id/dispatch_id NULL）与 idle stop 保持 task-neutral；T-32a task-linked manual stop 转 blocked；

  stopped completion/run/dispatch 的既有语义不变；auto blocked 不自动重派/重试，须重读后显式 `team.task.save(status=pending, expected_revision=当前 revision)`；

  T-32a manual blocked 禁止 retry，须新建任务；stop event 不新增 `task_status`；无工具循环、await/wake、retry；
- **recovery/shutdown（v10）**：host 顺序 recovery→activate→coordinator→mark；`begin_shutdown` + 统一 budget drain，timeout abort JoinSet，但 spawn_blocking 不可强杀，由 terminal gate 保护，active 行留待下次 orphan recovery；

  recovery 全验证 fail closed，释放 board locks，completion 按 changed 计数；active task-linked dispatch 的中断任务按 T-24 同一事务 best-effort 转 blocked-for-review；

  T-32a task-linked manual orphan 同样转 blocked，且不计 dispatch orphan；process_epoch finalizer 在单实例锁下不再比较，可接受；多实例 takeover 未做；HTTP cancel 为协作式，永久忽略 cancel 只由 test-only pending 任务验证，不冒充真实 HTTP；
- **readiness/capability（v10）**：`completion_read_ready` = migration+recovery+mark；`team_dispatch_ready` = read+coordinator+runtime active；

  `system.info.team.auto_dispatch` 与 `team.get.capabilities.auto_dispatch` 同源；仅真实 RPC `team.completion.list` 进 capabilities（按 wiring 最大 78）；

  `team.get.activity` 是只读快照；`team.activity` 是 ephemeral Core broadcast，不是 RPC/capability/journal；无 runtime 时 auto=false，但 history/activity 可读；

  Core.initialized 兼容路径 readiness=false，不是 host 启动路径；
- 任务 priority -1000..1000，依赖 ≤64 拒绝环；write_scopes 仅 advisory，不是锁；黑板锁 TTL≤1h、revision/CAS/history，仅 write lock；个人 plan ≤500 项；
- `session.plan.get`/`team.get` plan 只读；`session.plan.set` 已移除；leader 专用 task.plan.get/set 维护个人 plan；
- FR-LOOP-20/17 接线、M3 不标完成；`system.info.team` 不再固定 `auto_dispatch=false`；persistence 使用当前存储版本；
- **M5-A WebUI（已完成）**：任务/成员页提供 auto 选择、`team.get.activity` 只读快照与 `team.completion.list` 列表/详情；基础 TEAM_CAPABILITIES 不变，completion capability 独立 gate；

  新建任务省略 assignment_mode 为 manual，显式 auto 才进入自动队列，编辑默认保留，显式 manual 可改回；旧/部分 Core 即使响应带 auto 字段也不显示 badge/hint；activity/completion 只读，严格只接受 JSON 数组，非法 envelope/对象/行 fail closed 并保留旧行、单次请求不重试；

  `team.activity` 以 150ms 有界失效刷新，busy/inactive/迟到响应隔离；stop 文案按是否有活动 run/锁条件显示，无活动 run 明确“不新增 completion”；现代停止文案版本中立：任务状态由 Core 按活动 dispatch 或 T-32a task-linked manual run 收尾，停止后刷新 `team.get` 的结果是权威，不同版本 Core 可能不同，不承诺所有旧 Core 都转 blocked；

  旧 Core 文案不变；Firefox 仅覆盖 idle-stop 中立文案与 manual/already-blocked 不变，active dispatch 的 blocked 由 Rust 覆盖；文本 XSS 安全，窄屏 438 边界；
- **M5-A UI 证据边界**：Node 283/283（lead-m5-ui-node-review-fixes2.log）、Python 68/68、scripts 67/67、static rendering、静态图 3/3；Firefox default `lead133-default7` 248 checks complete、deep `lead133-deep2` 276 checks complete、done=0（deep 对象）、两次 fixture model_requests=5；

  最终 P0/P1/P2=0 是独立证据复核+Lead 逐行核对，不是第二次独立全量 diff 审计；本行 248/276 为历史 base-UI 证据；真实旧 Core binary 未跑；「闭合自动派发任务终态」（2026-11-03）已在真实 Firefox + loopback mock 中验证非空 auto 成功结果，T-22 已提供失败终态证据；

  无真实 S1；完整 M5 未完成；旧 Merge UI Node273/Firefox240/268 为历史；
- **client/operator-attributed message wake v1（T-30，已完成（Core/WebUI client/operator-attributed direct message wake v1 局部切片））**：仅普通 member sender → 当前 team role=leader recipient 的 durable leader-directed input；

  recipient=NULL 保留旧语义，leader sender/member→member/leader→member/recipient=NULL/跨 session/team/role 不创建 input。不是 autonomous member 模型发言、completion 唤醒、same-turn await、timeout/takeover 或完整 M5；

  await/auto_wake=false。SendTeamMessage additive operation_id：leader-directed 必填，同时作为 message.id/input.id/input.operation_id；

  完整重复返回原消息，旧消息无 input/参数冲突/operation 跨业务 `team_message_operation_reused`；UI 只在显式重试复用，不自动重试。schema v13 重建 inputs，origin 扩为 `user/operator_verification/team_message`，保留 rowid/id/consumed_by/UNIQUE/索引；

  message+input 同 IMMEDIATE，input 失败回滚。执行信任边界为 Session 级 `team_read_only`：从 history 批次重建，纯 team 批次只读，User/Operator 解锁；只读 registry 为 file.read/file.list/file.glob/file.search/help/task.plan.get（H-06，无KB 6），加 KB 读取后追加 kb.search/kb.item.get（含KB 8），并用同一 allowlist 的 per-tool 守卫在 intent 前拒绝其他工具（`team_message_read_only`），不写 intent/started/approval/effect、不增 failures/format_failures/force_manual；

  未来工具默认拒绝。post-commit notify 先 hydrate、处理 pending team self-stop、再 kick；idle 一次 run，active 下一步；cold start 扫描已 hydrate 的全部 session；

  stop/budget/review/lifecycle 只持久、恢复后重评；notify 失败不回滚、不伪称执行；重复 notify/已 consumed 不建 run/Provider 请求。专用 `render_team_injection` + `source_sha256` 固定字段顺序，projection/bundle 篡改 fail closed；

  digest 只证明冻结声明，不证明团队表仍存在。capability `team.message.wake` system.info-only，完整 wiring 86→87，base13/TEAM_CAPABILITIES 不变，schema12→13；

  TeamCapabilities `message_wake` 默认 false，仅在 recovered/非 stopping/schema≥13 时为 true。UI 新旧 Core 行为、operation_id、来源标签、只读分诊/用户解锁。

  最终 host/musl 各1091/0（lib964、20 suites）、Node464/464、Python72/72、scripts136/136、Firefox default419/76 deep461/78、docs29/2111；

  证据 tmp/team-message-wake-verification；UI transport retry/旧Core/mismatch仅Node，Windows/macOS未验证，不是完整 M5/GA/新 RC/autonomous/completion/await/full auto-wake。
- **auto/T-32a task-linked finalizer 任务终态（当前，T-24 另补中断路径）**：completed/blocked 的 auto 成功/失败终态由 auto dispatch finalizer 产生；

  T-32a task-linked manual 由对应 manual finalizer 产生。成功 `complete_member_run` 时，task 必须从 `in_progress`+owner member 原子转 `completed`、owner NULL、revision +1；

  失败 `fail_member_run_v2` 同理转 `blocked`。task-less manual invoke、late/重复 finalize 不改任务状态；T-32a manual 仅首次正常 finalize 结算，late 不复活；

  均不重复通知。**CAS 分两类**：task CAS 仅校验 team_tasks 的 status/owner 谓词失配时，finalizer 仍落 run/completion（不转任务）；dispatch CAS 若 team_task_dispatches 已 terminal（stop/orphan/cancelled 等），finalizer 必须按 late 处理，不写新 run/completion、不改 task、不重复通知，不把旧 run 正常化。

  `team.activity` completion 增加 additive `task_status`；该任务终态本身不新增 RPC，T-35 的独立通知 capability/schema 见上条；stop/startup orphan 的 interrupted 路径不写 `task_status`，另按 T-24 转 blocked-for-review。
- **auto Provider 失败浏览器切片（T-22，已完成）**：复用上述 auto 成功路径中的成员，第二个 UI auto 任务的第7次精确四消息请求返回一次预期503；task blocked/owner null/revision0→2、failed completion/task_status=blocked，保留成功记录；

  settle后第二次 completion.list 仍 success+failed 两行且 id/run不变，claim_next/member_invoke delta0、最终总数7且无自动重派。预期失败不计 fixture rejected/errors；

  报告由原始响应派生，restart前 team-auto-evidence.json 落盘并重读，438任务/activity/completion分别垂直可见。Firefox final2 default337/deep365 complete、fixture7/probe1、67截图；

  显式 requeue 仍由 Rust 覆盖，loopback mock不是真实 S1，旧Core仅Node，不宣称完整 M5。
- **失败 finalizer CAS 谓词失配（T-23，已完成，test-only）**：存储与真实Core协调器回归覆盖任务在失败结算前已 cancelled/owner保留；验证 !late、failed run/completion、实际task_status=cancelled、原owner/revision不变、completion/event唯一且无自动重派。

  Lead host/musl各894（lib各791）、team_invoke19/19、双clippy/build/fmt全过；Firefox final default337/deep365 complete为既有UI回归，fixture7/probe1、67截图。

  无生产代码/schema/RPC变化；loopback mock不是真实S1，旧Core仅Node，不宣称完整M5。
- **stop/orphan/recovery 的中断任务（T-24，已完成）**：仅实际 running 的 task-linked auto dispatch 在 `team.member.stop` 成功取消或 startup recovery 成功 orphan 时，于同一 IMMEDIATE 事务内 best-effort CAS：仅当 task 仍属该 team/member 且 `in_progress` 时转 `blocked`、owner NULL、revision+1、updated_at=now；

  外部已变 task（cancelled/completed/pending/换 owner）不覆盖，且仍完成 run/dispatch/completion 的 interrupted finalize。stopped/orphaned completion/run/dispatch、board lock 清理、recovery report 与重复/迟到处理语义不变；

  task-less manual/no-dispatch/idle task 保持 neutral；T-32a task-linked manual 是后续独立切片的显式例外。blocked 不自动进入派发队列、不自动重试/重派，leader 须重读后显式 `team.task.save(status=pending, expected_revision=当前 revision)`；

  stop event 不新增 `task_status`。旧版本已 orphan 且仍 `in_progress`+owner 的 task 不做全局 sweep。不新增 RPC/capability/schema；Rust 覆盖 active-dispatch blocking，Firefox idle-stop 仅覆盖中立文案与 manual/already-blocked 不变。
- **失败 finalizer terminal dispatch 安全网（T-25，已完成，test-only）**：新增失败侧直接回归，构造 dispatch 已 cancelled、run 仍 running、task 仍 in_progress+owner、message pending、无 completion 的一致性窗口；

  要求 fail_member_run_v2 返回 late、completion_id/status为空，不写失败run/completion，不改task owner/revision、message或dispatch。仅补既有安全网测试，无生产语义/schema/RPC变化。

  最终host/musl各896（lib各793）、team_invoke19/19、双clippy/build/fmt全过；Firefox final default337/deep365 complete为既有UI回归。纯storage直接SQL窗口，不是真实stop/recovery事件集成，不宣称完整M5。
- **残余边界**：task-less manual/no-dispatch/idle 仍是任务中性边界；T-32a task-linked manual 不再是 neutral，但其 blocked/completed 历史禁止 retry，leader 必须新建任务；失败绝不自动 pending/重派，中断同样不自动 pending/重派/重试，leader 只能显式 `team.task.save` 重新入队；完整 M5/P-04、await/auto-wake、完整成员工具/写工具/审批（Stage1 只读循环已实现）、完整预算、完整自动重派未完成（仅 T-29 窄安全重派 v1 已完成）、多实例仍未完成。
- **M5-A 只是基础切片**：预算/verification/archive admission、完整 FR-TEAM-13/14/15/16、完整成员工具/写工具/审批（Stage1 只读循环已实现）、await/auto-wake、完整自动重派未完成（仅 T-29 窄安全重派 v1 已完成）、多实例 takeover、真实 S1、Windows/macOS 未完成；完整 M5 不标完成。

**主 Agent 计划工具（tool-capable request only，非 RPC / 非 ToolHost）**

- `task.plan.get`：只读当前会话个人 plan，`effect=read`，返回 revision、`reminder_interval_sec`（默认 600）、`last_reminded_at`、`last_checked_turn_id` 与有序 items；不进入 `system.info.capabilities`，也不进入成员或 tool-less 请求。
- `task.plan.set`：全量替换（省略的 item 删除；保留 id 更新，省略 id 新建），必须带 `expected_revision` 做 plan 级 CAS；status 限 pending/in_progress/done/blocked，items≤500、依赖≤64 且无环，`effect=write`。schema 为 additive：item 含 detail/order_index/`blocked_reason`/waiting_for/`unblock_condition`/`completed_at`/created_at/updated_at；`waiting_on` 仅作旧输入 alias，输出恒为 waiting_for。
- blocked 项强校验三项非空 `blocked_reason`/waiting_for/`unblock_condition`；非 blocked 时清空三项。`done` 的 `completed_at` 由服务端生成；actionable 基线只在新进 actionable 时重置，已 actionable 的修改保持原基线，便于后续提醒判断（本轮仅存储，不调度）。
- 两个工具均产生 `tool.intent`/`tool.started`/`tool.result` 链；写存储结果不确定时返回 `effect=unknown` + `plan_storage_uncertain`，不能冒充未写。
- `help` 的通用索引包含两工具；按名称查询返回精确 schema。它们只属于主 Agent 请求，不是 ToolHost 工具，也不是成员工具。
**模型 KB 工具（tool-capable + KB wiring only，非 RPC / 非 ToolHost）**

当前行为统一见[模型工具契约](../03-detailed-design/m1-contract.md#kb-model-tools)。本节不重复维护工具总数、参数限制和版本状态；全局模型授权及完整 M4 仍按[待办](../01-functional-requirements/todo.md#next)推进。

<a id="api-tasknode"></a>

### tasknode

**已实现方法**

- tasknode.list
- tasknode.reminder.configure

**说明**

- `tasknode.list` 是只读 RPC，当前返回与 `session.plan.get`/`team.get.plan` 兼容的同一 plan 视图；参数为 `session_id`；不提供 `tasknode.set`；
- 不提供用户直接修改方法；节点增删改排仅通过主智能体内部 `task.plan.get/set`，成员不得调用；
- `tasknode_wakes` 已用于 FR-LOOP-20 受控自然结束续行；`tasknode_reminder_occurrences` 已用于 FR-LOOP-17 后端周期提醒。
- **活动 step 惰性检查**：仅由活动 Owner 在 `begin_step` 后、`prepare` 前触发；仅当该 step 的主工具 registry 含 `task.plan.set` 时检查；不创建额外 Owner/run/wake/model；空/全 done/合法 blocked 不提醒；missed 多个周期只补最新一次。
- **reserve→delivery→occurrence**：reserve occurrence → committed main snapshot（auxiliary asset + reminder）→ `reminder.injected` → 带 `snapshot_event_id` 的 delivery → occurrence `delivered` 且单调更新 `last_reminded_at`/`last_checked_turn_id`；完整证据链才进入有效历史。
- **configure**：`tasknode.reminder.configure` 取 `session_id`、`interval_sec`、`expected_interval_sec`；区间 60..86400，按 interval CAS；

  只改 interval（必要时初始化基线），不改 plan revision、节点或 tasknode 审计；返回最新 plan。注：WebUI 已在后续迭代移除 `tasknode.reminder.configure` 的前端编辑表单，仅保留只读周期展示（RPC 接口保持兼容）；面向用户的全局自动提醒（系统时间、进度看板）改由工作台 `workbench.settings.get/save` 管理。
- **身份与恢复**：occurrence 身份/证据绑定 `(rule_id, occurrence_id, due_at, plan_revision, interval_sec)`；`interval_sec` 是持久身份的一部分，snapshot/reminder/delivery/finalize 必须精确匹配。停止/崩溃后由下一活动 step 按已提交 snapshot 收尾 delivery；未绑定 snapshot 的 pending/claimed 才可取消/重建；self_stop 与周期提醒共享 `last_*` 基线，不叠加。
- **兼容与失败闭合**：v6 未发布开发 occurrence 的 interval 默认 600；不得据此推导其他旧周期。若旧 snapshot 缺失/不一致，严格证据分支 fail-closed，不猜补、不重放成新历史。中断 auxiliary snapshot 仍可独立 replay/export。
- **tool-less 边界**：tool-less 活动 step 可能清理过期 occurrence lease，但不创建/注入 occurrence、不更新 `last_*`、不唤醒；`auto_wake=false` 不变。
- **WebUI**：只读显示 revision、提醒元数据、有序节点、阻塞三项和完成时间；提供周期 configure 与显式重读；个人 plan 无写入口、无 timer/kick，不把团队 `auto_wake` 混同个人续行；窄屏真实 DOM 检查（报告测试宽度 450、截图 438，边界差异已记录）无横向溢出。个人 plan 的 `session.plan.set`、`tasknode.set`、`task.plan.set` 三类写均禁止。
- **触发与预算**：仅 `NaturalCompleted` 且 run completed、无 pending input/审批、session active、未 user-stopped/budget-exhausted/needs-review、plan actionable、预算未耗尽时，入队一条 `self_stop` wake；以 `source_turn_id` 去重；继承源 run 的 steps/requests/tools/active_ms，不重置预算。
- **用户/控制优先**：start 前、claim 后、snapshot 后、delivery 前均复验；pending user input 或停止只取消尚无 committed snapshot 的 pending/claimed wake；已有 committed snapshot 的 claim 即使 stop/submit 竞态也完成 delivery 收尾（stop 阻止后续 model，submit 后续用户 turn 优先）；claim 本身不是执行授权；SQL run 只在首次 `begin_step` 成功后创建，`begin_step` 前停止不建空 run，`begin_step` 后停止按已接纳 step 处理。
- **证据链**：顺序为已提交 main snapshot（含 auxiliary_messages_asset 与 reminder metadata）→ `reminder.injected` → 带 `snapshot_event_id` 的 delivery；只有完整链进入模型有效历史，未绑定 reminder 不进入。`tasknode.updated` 是 plan SQL 成功后的 best-effort 审计，journal 失败不回滚/重试。
- **恢复与完成竞态**：恢复只从已提交 snapshot 完成 delivery，不启动新业务 turn；已 claim 但无 snapshot 的 wake 释放/取消；自然完成 run 在 wake 入队前已落库时，不重建 wake、不凭空续行。
- **导出边界**：Full export 校验并导出 snapshot/auxiliary asset/reminder/delivery 证据，但 wake outbox（`tasknode_wakes`）不属于 Full export，也不是调度恢复或自动续行授权；完整 delivery 才进入有效历史；中断的 auxiliary snapshot 即使无 delivery 也可独立 replay/export，不伪造 delivery。未发布 legacy delivery 缺 `snapshot_event_id` 时直接拒绝，不猜测补齐。
- UI 只读展示 revision/提醒元数据/有序节点/阻塞三项/完成时间；旧 Core 缺字段时显示“不可得（旧 Core）”，不伪造。旧 Core 仅做 Node 降级，未跑真实旧 Core；Firefox 噪声不算应用失败。

<a id="api-command"></a>

### command

**方法索引**

- command.list
- command.invoke

**说明**

- 可用斜杠命令

<a id="api-plugin"></a>

### plugin

**已实现方法**

- plugin.status
- plugin.restart

**说明**

- `plugin.status` 投影 Host 已校验的 `plugin.ready` 握手和进程状态（starting/running/restarting/stopped/failed），以及 ClientRegistry 容量 `used/limit/available`；未 ready 时 `plugins` 可为空；`failed` 表示重启次数耗尽，成功重启会把每次意外退出的 retry budget 重置；保持 `read_only:true`，新增 `restart_supported:true` 与 `restart_reason:null|explicit|unexpected`。
- `plugin.restart` 仅支持单一已配置且 ready 的 managed ingress plugin；参数必须恰为 `{confirm:true}`，false/缺失/未知字段/错误类型均 `-32602`，未 ready 为 `NOT_READY`，成功仅 `{accepted:true}`，accepted 不代表新实例 running。

  Host 只依据匹配 request id 的已验证 `rpc.dispatch` forwarded response（无 error 且 `result.accepted=true`）动作，batch 按 id；accepted response 先入 writer FIFO，再发 `plugin.shutdown`；

  无 id 的 notification 不重启。显式重启独立于 unexpected-exit retry，`restart_attempts=0` 也可、重置 retry budget、回收旧实例/clients 后 handshake 新实例；

  configured 时 `system.info` 同时广告 `plugin.status`/`plugin.restart`；完整 wiring 最大能力 79→80。UI 需认证、两 capability、最新 `restart_supported===true`，显式确认、cancel 0 RPC、busy 防重复；

  accepted 后旧连接世代禁用 refresh/restart，`clear()`/重连后才读取新 instance，不自动刷新或重连；旧 Core degraded。
- endpoint/authentication 在 Core 侧脱敏；无 marketplace/install/upgrade/start/stop/remove/多插件完整生命周期；接入插件仍由启动配置/ingress 设置托管，`ingress.settings.restart_attempts` 只控制 unexpected-exit retry，不等于显式重启能力。

<a id="api-export"></a>

### export

**方法索引**

- export.status
- export.cancel

**说明**

- 查询/取消记录导出任务，不是完整备份接口。
- session.export/kb.export返回现有任务或产物引用；简单操作可直接完成，内容可经受控流读取，但原始HTTP body/临时URL不是唯一业务结果，不为每个短操作强制建job。

<a id="api-search"></a>

### search

**方法索引**

- search.test
- search.config.get
- search.config.update

**说明**

- 搜索配置与连通性测试。
- 查询必须走工具，不暴露任意 URL 抓取

<a id="api-notify"></a>

### notify

**方法索引**

- session.event
- session.status
- assistant.stream
- tool.progress
- approval.requested
- plugin.status
- blackboard.changed
- team.message
- team.member.completed
- team.member.failed
- heartbeat

**说明**

- 服务器到客户端的 JSON-RPC `notification`

<a id="event-catalog"></a>

## 3. 持久会话事件目录

> 会话事件公共字段为 `schema_version`、`session_id`、seq、type、payload、`created_at`；模型请求/输入和工具事件必须可唯一归属 Agent，成员事件还保留 `member_id`/`run_id`。按影响区分“模型输入”“投影控制”（如替换/遮蔽）和“纯审计”，不能仅按事件名字判断可跳过；未知影响默认拒绝回放，只有兼容契约明确不影响投影的审计事件才可忽略并告警。本表是模型可见历史与必要会话审计目录，不是 SQLite 全业务数据库重建协议；业务内容进入模型时保存实际正文或可取回不可变引用。消费、结果与请求快照通过稳定关联对账，不假定 JSONL 与 SQLite 能组成同一原子事务。实时 WS 展示不是真源。

| 事件入口 | 用途摘要（详见条目） |
| --- | --- |
| [session/created](<#event-session-created>) | 会话创建 |
| [system/message](<#event-system-message>) | 系统提示变更或注入；正文必须可重建，不能只存不可取回内容的摘要；配置变更与实际注入按载荷用途区分 |
| [user/message](<#event-user-message>) | 用户消息或注入消息 |
| [assistant/message](<#event-assistant-message>) | 成功的模型响应 |
| [assistant/attempt](<#event-assistant-attempt>) | 失败、重试或取消的尝试 |
| [tool/call](<#event-tool-call>) | 工具执行意图 |
| [tool/dispatch_started](<#event-tool-dispatch-started>) | 普通外部操作的开始/派发许可标记，持久化门槛通过后才允许副作用；仅表明可能执行，不是成功证明 |
| [tool/result](<#event-tool-result>) | 响应配对不等于效果已知，`outcome_unknown` 不解除核验保护；同一调用不重复补写结果，… |
| [approval/requested](<#event-approval-requested>) | 审批请求 |
| [approval/decided](<#event-approval-decided>) | 审批决策 |
| [question/requested](<#event-question-requested>) | 主 Agent 结构化问题、Core 选项 ID 与 deadline 已持久化 |
| [question/answered](<#event-question-answered>) | 首个有效答案与 answer ID 已持久化；不是审批 |
| [question/closed](<#event-question-closed>) | 取消、超时、停止或重启关闭 pending 问题 |
| [approval/mode_changed](<#event-approval-mode-changed>) | 连续格式驳回升级/解除的会话审计；业务状态在 SQLite，实际给模型的说明按注入契约记录 |
| [turn/start](<#event-turn-start>) | 轮次开始 |
| [turn/end](<#event-turn-end>) | 轮次结束；`stop_origin` 区分模型自行结束、用户控制、保护阈值与错误，不用模型文字冒充用… |
| [step/start](<#event-step-start>) | 步骤开始 |
| [step/end](<#event-step-end>) | 步骤结束 |
| [request/context](<#event-request-context>) | 请求前持久化实际模型输入；只以必需引用与版本重建，调试副本可缺失；`step_clock` 与注入时… |
| [compaction/started](<#event-compaction-started>) | 压缩开始 |
| [compaction/completed](<#event-compaction-completed>) | 压缩完成 |
| [surface/replaced](<#event-surface-replaced>) | 遮蔽/替换范围 |
| [reminder/injected](<#event-reminder-injected>) | 主动提醒，含运行中节点提醒和自行停止续行提醒；`source_turn_id` 去重，控制状态优先；… |
| [injection/delivered](<#event-injection-delivered>) | 记录实际注入及其模型可见时间戳；关联源消息/提醒；重试和回放复用，不重复注入 |
| [tasknode/updated](<#event-tasknode-updated>) | 主智能体任务节点列表变更 |
| [team/created 等](<#event-team-created>) | 团队、任务与黑板业务/审计事件；只有实际进入模型的内容才额外记录为注入事件 |
| [team/message](<#event-team-message>) | 成员消息；广播按接收者 fanout，逐接收者状态由 TeamMessageDelivery 管… |
| [team/message/delivered 等](<#event-team-message-delivered>) | 逐接收者投递/消费审计；唤醒/查看不是正文消费，按模型可见记录对账；旧来源 run 不过滤，aw… |
| [team/run/started 等](<#event-team-run-started>) | 执行轮次审计；业务状态以 SQLite 为准；`orphaned` 不得当作 completed/f… |
| [team/task/dispatched 等](<#event-team-task-dispatched>) | 任务派发/开始/重派/失联审计；与 TaskDispatch/MemberRun 状态对应；or… |
| [agent/wake/queued 等](<#event-agent-wake-queued>) | 合并唤醒保留多来源引用，不按来源 run 过滤；与循环收尾协调防丢唤醒；受用户/预算/工作区/核… |
| [team/member/completed](<#event-team-member-completed>) | 成员本次运行结束；按 completion/member/run 关联去重，旧运行结果不得改变新… |
| [authorization/granted 等](<#event-authorization-granted>) | 授权变更审计，不用于恢复有效 Grant |

<a id="event-session-created"></a>

### session/created

**事件**

- session/created

**载荷字段**

- `workspace_id`、title、`model_selection`、`schema_version`

**契约**

- 会话创建

<a id="event-system-message"></a>

### system/message

**事件**

- system/message

**载荷字段**

- text 或 `immutable_text_ref`、digest（校验）、version、source、`injected_at`（实际注入时）

**契约**

- 系统提示变更或注入；
- 正文必须可重建，不能只存不可取回内容的摘要。
- 配置变更与实际注入按载荷用途区分

<a id="event-user-message"></a>

### user/message

**事件**

- user/message

**载荷字段**

- content_blocks、source（user/injection/system-reminder）、请求landing；实际落点/降级原因通过后续独立决策或投递事实关联，字段名在M3固化，不原地修改已写user/message

**契约**

- 用户消息或注入消息；原文持久化不等于已被模型消费。immediate没有合法中断点时接纳为next-step并反馈实际落点/原因；不修改旧请求快照、不插入工具批次。

<a id="event-assistant-message"></a>

### assistant/message

**事件**

- assistant/message

**载荷字段**

- `content_blocks`、usage、`stop_reason`、`model_selection`

**契约**

- 成功的模型响应

<a id="event-assistant-attempt"></a>

### assistant/attempt

**事件**

- assistant/attempt

**载荷字段**

- `attempt_no`、`error_category`、retryable、usage

**契约**

- 失败、重试或取消的尝试

<a id="event-tool-call"></a>

### tool/call

**事件**

- tool/call

**载荷字段**

- `tool_call_id`、name、arguments、`idempotency_key`、`execution_mode`

**契约**

- 工具执行意图

<a id="event-tool-dispatch-started"></a>

### tool/`dispatch_started`

**事件**

- tool/`dispatch_started`

**载荷字段**

- `tool_call_id`、`agent_id`、`run_id`、`owner_generation`、`idempotency_key`、`started_at`

**契约**

- 普通外部操作的开始/派发许可标记，持久化门槛通过后才允许副作用。
- 仅表明可能执行，不是成功证明

<a id="event-tool-result"></a>

### tool/`result`

**事件**

- tool/`result`

**载荷字段**

- `tool_call_id`、state（ok/error/`interrupted`/`outcome_unknown`）、`error_kind`、`command_results`
- `batch_status`、`output_ref`、digest、`duration_ms`

**契约**

- 响应配对不等于效果已知，`outcome_unknown` 不解除核验保护；
- 同一调用不重复补写结果，后续核验另追加状态/证据；
- 工具层状态与命令业务结果分离。
- 正常进程非零退出保留明确失败项/停止原因，不能据此把工具层成功误报为整批业务成功

<a id="event-approval-requested"></a>

### approval/requested

**事件**

- approval/requested

**载荷字段**

- `approval_id`、`tool_call_id`、risk、reason、`expires_at`

**契约**

- 审批请求

<a id="event-approval-decided"></a>

### approval/decided

**事件**

- approval/decided

**载荷字段**

- `approval_id`、decision、`decided_by`、`reason_code`、reason

**契约**

- 审批决策

<a id="event-question-requested"></a>

### question/`requested`

**事件**

- question/`requested`

**载荷字段**

- `question`：完整问题记录，含 question/run/step ID、request、Core 生成的 opt IDs、kind、allow_text、timeout 与 deadline

**契约**

- 每会话最多一个 pending；非交互创建直接为 needs_input，不等待也不默选。
- 等待期间尚未收到答案，不写 tool.started。

<a id="event-question-answered"></a>

### question/`answered`

**事件**

- question/`answered`

**载荷字段**

- `question`：answered 记录，含 Core 首次接受时生成的 answer ID、规范化答案和回答时间

**契约**

- 只在当前 Owner/run/step/question 与 deadline 均有效时接受；回答不是审批或唤醒许可。
- 同 operation 重放不重复追加；相同答案的新 operation 返回 already_answered。

<a id="event-question-closed"></a>

### question/`closed`

**事件**

- question/`closed`

**载荷字段**

- `question`：cancelled/expired/interrupted 终态与 reason

**契约**

- 取消、超时、两种停止和重启均不伪造答案；迟到回答只写不含正文的 audit.note。
- 三类 question 事件均为 control_evidence，导出与离线回放不重新等待或调用工具。

<a id="event-approval-mode-changed"></a>

### approval/`mode_changed`

**事件**

- approval/`mode_changed`

**载荷字段**

- `agent_id`、`format_rejection_streak`、`format_review_required`、reason、`source_tool_call_id`
- `resolved_by_approval_id`

**契约**

- 连续格式驳回升级/解除的会话审计。
- 业务状态在 SQLite，实际给模型的说明按注入契约记录

<a id="event-turn-start"></a>

### turn/start

**事件**

- turn/start

**载荷字段**

- `turn_id`、trigger

**契约**

- 轮次开始

<a id="event-turn-end"></a>

### turn/end

**事件**

- turn/end

**载荷字段**

- `turn_id`、reason（completed/cancelled/error/`interrupted`）、`stop_origin`、usage

**契约**

- 轮次结束。
- `stop_origin` 区分模型自行结束、用户控制、保护阈值与错误，不用模型文字冒充用户停止

<a id="event-step-start"></a>

### step/start

**事件**

- step/start

**载荷字段**

- `step_id`、`turn_id`、`model_selection`

**契约**

- 步骤开始

<a id="event-step-end"></a>

### step/end

**事件**

- step/end

**载荷字段**

- `step_id`、status、usage

**契约**

- 步骤结束

<a id="event-request-context"></a>

### `request/context`

**事件**

- `request/context`

**载荷字段**

- `step_id`、`agent_id`、`model_selection`、`request_params`、`projection_version`、`renderer_version`
- `system_prompt_ref`、`tool_schema_ref`、`tool_schema_digest`、`input_event_seqs`、`replacement_refs`
- `step_clock`、`replay_asset_refs`、`debug_request_ref`（可空）、`rendered_request_digest`

**契约**

- 请求前持久化实际模型输入；
- 只以必需引用与版本重建，调试副本可缺失。
- `step_clock` 与注入时间沿原记录，不在回放时重采

<a id="event-compaction-started"></a>

### compaction/started

**事件**

- compaction/started

**载荷字段**

- trigger（auto/manual）、reason

**契约**

- 压缩开始

<a id="event-compaction-completed"></a>

### compaction/completed

**事件**

- compaction/completed

**载荷字段**

- `surface_id`、`summary_ref`、model、`tokens_before`、`tokens_after`

**契约**

- 压缩完成

<a id="event-surface-replaced"></a>

### surface/replaced

**事件**

- surface/replaced

**载荷字段**

- reason、`start_seq`、`end_seq`、`replacement_ref`

**契约**

- 遮蔽/替换范围

<a id="event-reminder-injected"></a>

### reminder/injected

**事件**

- reminder/injected

**载荷字段**

- `rule_id`、trigger（interval/`self_stop`）、`source_turn_id`、`tasknode_revision`
- kind（time/steps/budget/tasknode）、text、`target_agent_id`、`injected_at`、timezone

**契约**

- 主动提醒，含运行中节点提醒和自行停止续行提醒；
- `source_turn_id` 去重，控制状态优先。
- 逐步时间信息记录于 `request/context`，不使用周期报时提醒

<a id="event-injection-delivered"></a>

### injection/delivered

**事件**

- injection/delivered

**载荷字段**

- `source_event_seq` 或 `message_id`、`target_agent_id`、`injected_at`、timezone、`rendered_content_ref`

**契约**

- 记录实际注入及其模型可见时间戳；
- 关联源消息/提醒。
- 重试和回放复用，不重复注入；可关联请求/实际落点及降级原因。只有实际投影才记录本事件与injected_at，排队或请求中断不等于模型已看到消息。

<a id="event-tasknode-updated"></a>

### tasknode/updated

**事件**

- tasknode/updated

**载荷字段**

- revision、`node_id`、status、`order_index`、counts

**契约**

- 主智能体任务节点列表变更

<a id="event-team-created"></a>

### team/created 等

**事件**

- team/created
- team/member/created
- team/task/updated
- blackboard/changed

**载荷字段**

- 资源 ID 与变更摘要

**契约**

- 团队、任务与黑板业务/审计事件。
- 只有实际进入模型的内容才额外记录为注入事件

<a id="event-team-message"></a>

### team/message

**事件**

- team/message

**载荷字段**

- `message_id`、`team_id`、`sender_id`、`sender_run_id`、`recipient_id`、`related_run_id`、`completion_id`
- kind、`content_ref`、`injected_at`

**契约**

- 成员消息；
- 广播按接收者 fanout，逐接收者状态由 TeamMessageDelivery 管理。
- `content_ref` 必须可取回

<a id="event-team-message-delivered"></a>

### team/message/delivered 等

**事件**

- team/message/delivered
- team/message/consumed

**载荷字段**

- `message_id`、`recipient_id`、`consumed_by_run_id`、state、`projection_ref`、`wake_result`

**契约**

- 逐接收者投递/消费审计；
- 唤醒/查看不是正文消费，按模型可见记录对账。
- 旧来源 run 不过滤，await/inbox 正文只投影一次

<a id="event-team-run-started"></a>

### team/run/started 等

**事件**

- team/run/started
- team/run/ended
- team/run/`orphaned`

**载荷字段**

- `run_id`、`member_id`、`task_id`、attempt、status、`lease_id`、`error_category`

**契约**

- 执行轮次审计；
- 业务状态以 SQLite 为准。
- `orphaned` 不得当作 completed/failed

<a id="event-team-task-dispatched"></a>

### team/task/dispatched 等

**事件**

- team/task/dispatched
- team/task/started
- team/task/requeued
- team/task/`orphaned`

**载荷字段**

- `task_id`、`dispatch_id`、`member_id`、`run_id`、`lease_id`、attempt、reason

**契约**

- 任务派发/开始/重派/失联审计；
- 与 TaskDispatch/MemberRun 状态对应。
- orphan 不等于失败

<a id="event-agent-wake-queued"></a>

### agent/wake/queued 等

**事件**

- agent/wake/queued
- agent/wake/claimed
- agent/wake/`blocked`
- agent/wake/completed

**载荷字段**

- `wake_id`、`agent_id`、`dedupe_key`、reason、`source_refs`、state、`block_reason`

**契约**

- 合并唤醒保留多来源引用，不按来源 run 过滤；
- 与循环收尾协调防丢唤醒。
- 受用户/预算/工作区/核验控制

<a id="event-team-member-completed"></a>

### team/member/completed

**事件**

- team/member/completed

**载荷字段**

- `completion_id`、`member_id`、`run_id`、status（completed/failed/stopped/`orphaned`）、`result_ref`
- `error_category`、`task_id`

**契约**

- 成员本次运行结束。
- 按 completion/member/run 关联去重，旧运行结果不得改变新运行状态

<a id="event-authorization-granted"></a>

### authorization/granted 等

**事件**

- authorization/granted
- authorization/revoked

**载荷字段**

- `grant_id`、scope、target、mode、`expires_at`

**契约**

- 授权变更审计，不用于恢复有效 Grant


<a id="v030-additions"></a>

## 4. 协议保护与结算概念

以下是专项设计的实体导航，不是定稿SQL结构或已实现API；其语义优先满足[当前需求](<spec-20261031.md>)与[ADR-063](<../03-detailed-design/decision-records.md#adr-063>)。

| 概念 | 字段/关联草案 | 权威与边界 |
| --- | --- | --- |
| ContinuationContract | contract_id/revision、adapter_version、适用Provider/模型/协议、保留条件、依赖、允许变换、证据等级 | 受控适配配置；请求保存当时不可变版本，不由模型自改 |
| ContinuationState | 实际返回的载荷/签名/ID/phase/顺序引用及绑定范围 | JSONL关联的不可变replay资产；不是推测内部思维，不含传输密钥 |
| ProtectedSet / TransformPlan | 依赖闭包、源版本、候选变换范围/理由、校验结果 | 可确定性重建的投影控制；缓存通过不代替当前完整性校验 |
| ProgressSummary | owner/scope/revision、来源截止点/版本、目标/事实证据/已做与未完事项/stale | SQLite管理版本；实际模型输入另存不可变引用；不是业务或权限真源 |
| AssistantCallManifest | local_call_id、provider_call_id、ordinal、参数/工具引用、预留主响应身份 | 随最终assistant提交，恢复的调用全集，不代表已执行 |
| PrimaryResultSlot | call_id、主响应event_id、Settling/Committed/Indeterminate、evidence refs | Journal/唯一结算服务；不同回调不能各补一个主响应，SQL仅缓存 |
| JournalAppendState | Ready/NeedsReconcile/Quarantined、可信边界、待对账event_id | 单写者控制，不确定时不继续追加或派发 |
| DispatchAdmission | call/operation/plan、epoch/owner/step、权限generation、单次Permit/StartedCall | 有效资格仅内存；日志标记不能复活许可；真实开始处再次核验 |
| ReadSnapshot / PreparedWrite | root/parent/entry身份、摘要、基准、目标/新内容、condition_scope | 文件后端及同目标协调；路径安全不等于所有外部写者的CAS |

RequestSnapshot应补续接契约/适配版本、协议状态/保护依赖及实际摘要版本引用；ReplayAsset的具体kind可扩展contract、provider_state、progress_summary，不把必需内容归入可TTL清理的debug。业务状态、模型输入和执行资格继续分责，不为每个概念机械新增独立表。

API方法、错误和事件名随对应阶段冻结。新状态/字段不能绕过默认step边界停止、即刻权限拒绝、Grant仅内存、未知效果保护或历史回放条件。
