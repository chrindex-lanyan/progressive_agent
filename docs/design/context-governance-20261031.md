<a id="top"></a>

# 协议感知的推理保留与上下文治理设计

| 项目 | 内容 |
| --- | --- |
| 文档状态 | v0.8 专项设计及后续实现引用；本文描述完整目标，不代表全部协议与场景已交付。 |
| 需求依据 | [需求规格 v0.35](<../requirement/spec-20261031.md>)、[FR-PROTO-07](<../requirement/spec-20261031.md#fr-proto-07>)、[FR-CTX-04～10](<../requirement/spec-20261031.md#fr-ctx-04>)、[ADR-063](<decision-records.md#adr-063>) |
| 机制记录 | [ADR-064](<decision-records.md#adr-064>)；与[总体设计](<design-20261031.md>)共同评审 |
| 实现与证据 | L1/L2、手动 `/compact`、主会话独立摘要、有界历史召回与场景指导 v1 已有实现，见[会话契约](../implementation/sessions.md)；完整协议续接和文档格式能力随 P-01/H-07/P-03 收口。当前验证见[当前状态](../implementation/todo.md#status)。 |
| 实施边界 | M1接入当期协议的必要保留与请求闸门；M2扩展协议/effort；M3交付压缩、场景策略与摘要；M4扩展文档插件；M5扩展成员独立状态 |

> 本设计保护的是Provider实际返回且要求续接的状态，不假设所有模型提供可读思维链，也不尝试推导、重建或展示模型未公开的内部推理。协议载荷、任务进度和显示摘要不能互相替代。

<a id="layers"></a>

## 1. 数据职责与两级压缩

压缩固定为 L1 机械压缩和 L2 模型摘要两级。以下四项是数据职责：历史、请求投影、UI 和任务状态。2026-11-06 的实用性收敛优先采用有界读取/输出、L1 和按需 L2；独立进度摘要在确需接续时更新，其额外调用计入效果评估，见[总体设计 §16](design-20261031.md#general-harness)。

| 层 | 保存/使用内容 | 可做的变换 | 禁止混淆 |
| --- | --- | --- | --- |
| 不可变历史与回放资产 | 原消息、工具结果、Provider输出、推理/不透明续接载荷、实际输入快照 | 追加新事件/引用，不原地改写 | 保存原文不等于后续请求就符合前缀绑定 |
| Provider请求投影 | 本次要发送的消息、完整输出项、工具定义、保护依赖和模型可见时钟 | 仅在对应协议契约允许的范围变换 | 不能只保留reasoning字段却修改其绑定的早期工具结果 |
| UI展示 | 用户可见正文、流、推理展示或折叠摘要 | 按安全呈现策略折叠/隐藏/格式化副本 | UI折叠不会自动减少模型上下文token；清洗不能写回协议原文 |
| 外部任务状态摘要 | 目标、约束、事实/证据引用、已做操作、未完事项、阻塞及下一步 | 有界、版本化更新；合法投影时只选择有效版本 | 不是原始推理替代品、权限凭据、任务完成事实或全局资料库 |

外部摘要的“外部”指在推理载荷之外由Harness显式管理，默认仍保存在本机；不是上传外部服务。缓存降低某些重复输入的费用/计算，不自动把这些内容从上下文窗口扣除。

<a id="sources"></a>

## 2. 外部协议依据与有限结论

下表保留 2026-11-01 的协议资料观察，原摘录与采样记录见 Git 历史。本次文字整理未重新核验外部文档；实施时须按所选协议版本复核，不能将历史观察当作当前账户兼容证明。

| 来源 | 此次文档观察 | 适配设计输入 | 不能推出 |
| --- | --- | --- | --- |
| [DeepSeek思考模式](<https://api-docs.deepseek.com/zh-cn/guides/thinking_mode.md>) | 思考模式下，携带tools的请求需回传历史reasoning_content，即使某轮未实际tool call；新用户轮次示例仍保留之前推理 | 分清tools声明与实际tool_calls；原始返回字段保留；不以新user消息自动清理 | 所有OpenAI兼容服务都用此字段/规则；未知模型或旧版本已支持 |
| [DeepSeek缓存](<https://api-docs.deepseek.com/zh-cn/guides/kv_cache.md>) | 依赖已落盘的前缀单元匹配；命中尽力而为，提供hit/miss统计 | 稳定前缀、按实际usage观测；成本实验单列 | 保留一定更便宜、100%命中、缓存命中不占上下文 |
| [OpenAI会话状态](<https://developers.openai.com/api/docs/guides/conversation-state.md>) | 无状态推理请求应保留完整output序列，包括适用推理项和assistant phase | 不只提取output_text；保存所需不透明项和身份/顺序，保持项目默认无状态方案 | 所有模型都支持同一持久推理选项；引用服务端状态就自动满足本地回放 |
| [Claude preserved thinking](<https://platform.claude.com/docs/en/build-with-claude/preserved-thinking.md>) | 文档列出的模型/条件下检查signature、模型/账户可读性和先前system/tools/messages；部分思考块删除模式也受连续性约束 | 保护依赖闭包，模型/配置切换需检查；保留可用的服务端变换诊断 | 所有Anthropic兼容端点规则相同；HTTP200证明推理未被丢弃；本次已覆盖全部平台/账户条件 |

不把400、缓存miss、服务端丢弃推理、任务质量下降合并成一种失败。错误原因依协议与观测证据记录，不能断言任意编辑必然导致同一种结果。资料不足或返回内容截断的部分继续列待验证。

<a id="contract"></a>

## 3. 版本化续接契约

D：由适配器拥有 ContinuationContract，循环只调用通用端口，不含厂商if分支。配置/发现结果不能自行获得“已实测”标记。

| 字段草案 | 作用 |
| --- | --- |
| contract_id / revision / adapter_version | 固定当次规则，纳入请求快照；重试/回放不改用最新契约 |
| provider/protocol/model/API-feature范围 | 限定适用对象；相同协议名不等于相同实现 |
| observed_from / evidence_status | 区分文档、fixture、真实集成；允许unsupported/unknown，不伪造支持 |
| returned_payload_kinds | text reasoning、encrypted/opaque item、signature、phase、item/call标识等实际需要保留的种类 |
| preservation_predicate | 是否思考模式、tools是否声明、工具链是否未闭合、是否需要历史项等条件；不是仅判断tool_calls非空 |
| prefix_dependencies / sequence_constraints | system/tools/先前消息、结果、图片表示、相邻思考块等绑定依赖的闭包 |
| allowed_transforms / reset_boundaries | 明确可变范围、成组移出规则、服务端压缩或合法新上下文能力；未知默认不许可 |
| transition_rules | 模型/凭据绑定/系统提示/工具集/effort变化如何安全生效；不能把改配置当作已重置协议 |
| diagnostics | 可取得的服务端丢弃/变换原因、缓存与用量字段；缺失标unknown而非0或成功 |

最小逻辑端口：

~~~text
extract_state(ProviderFinalOutput, Contract) -> ImmutableContinuationState
analyze_protection(HistoryView, FrozenConfig, Contract) -> ProtectedSet | Unsupported
plan_transform(View, Budget, ScenarioPolicy, ProtectedSet) -> TransformPlan | Blocked
validate_next_request(PreviousSnapshots, CandidateRequest, Contract, Plan)
    -> ValidatedRequest | ProtectionViolation | MissingState | UnsupportedTransition
~~~

这些是待实现接口，不是已编译Rust API。Contract本身不可由模型输出中的建议动态修改；更新需要受控配置/适配器版本与验证记录。

### 3.1 原样保存的边界

- 流式片段先按协议顺序完整组装，终态校验后保存；不修剪空白、换行、Unicode，不把空值/缺字段/空字符串混为一类，不重排内容块或消息。
- 按实际返回保存必要reasoning_content、thinking/redacted_thinking、signature、encrypted item和关联标识。模型确实没有返回的内容不凭空补写，不用摘要或空串伪造。
- 规范化模型保留通用业务内容和协议续接扩展。扩展可用不可变JSON/字节资产，但只保存所需协议内容，不把HTTP鉴权头、令牌或解析器运行对象塞进历史。
- “原样”指字段值、序列和契约要求的表示，不笼统要求HTTP头/JSON外层空白或键顺序字节相同。若某协议确实绑定特定表示，适配器单独保留并验证；通用canon不得深入改写不透明载荷。
- UI摘要、日志脱敏与原始协议资产走不同路径；访问与导出继续执行原有权限、隐私和强引用规则。

### 3.2 保护依赖闭包

ProtectedSet不能只是一段reasoning字符串。它引用必要状态节点，并沿契约声明的依赖边扩展至受绑定的历史输入、工具schema、system内容、图片表示和序列关系。

若候选变换修改了保护闭包中的任何节点，必须拒绝或使用该契约明确允许且已验证的替代路径。工具调用/结果成组闭合只是必要条件，不代表可以重写其前缀。闭包缺失、未知事件影响或缺少必需资产时，不能降为“普通文本可压缩”。

<a id="boundaries"></a>

## 4. 用户语义边界、turn与工具续接

| 输入/状态变化 | 是否自动获得清理推理许可 | 处理 |
| --- | --- | --- |
| 仅追加工具结果 | 否 | 保留当前续接链与绑定输入 |
| tools已声明但本轮没有实际tool_calls | 否 | 按契约检查，不能用未调用工具推断不需推理 |
| 实际用户新输入已接纳/注入 | 否 | 可触发候选边界评估；仍需协议允许、工具配对闭合及效果核验 |
| API中role=user承载tool_result | 否 | 来源是工具结果，不是新的人类指令 |
| 报时/系统提示再注入/成员消息/完成通知 | 否 | 保留source_kind，不能因编码为user而当用户重置 |
| 新turn/run、await恢复、网络重试 | 否 | Harness执行身份变化不替代协议状态判断 |
| /effort、设置页修改、/compact | 否 | 控制操作不是自动清理许可；/compact同样走保护检查 |
| 契约明确支持的压缩/新上下文边界 | 有条件 | 权限、配对、操作证据、版本、预算均通过后才应用；不得冒充用户输入 |

新用户输入也可能到达未结束的工具批次，仍按既有安全落点领取，不能插入批次中间。语义来源由Harness可靠记录，不由模型声称“这是新用户消息”决定。

<a id="pipeline"></a>

## 5. 压缩计划与请求提交顺序

1. 到达合法安全边界，领取输入但不改写历史；冻结当前Agent、合同版本、有效模型配置和控制条件。
2. 建立候选历史视图，计算保护闭包、工具配对和必需资产完整性。发现缺失/未知先阻断，不向Provider试发后靠400猜测。
3. 按场景优先减少**尚未进入受保护历史**的新输入：局部读取、工具输出限额、合理引用和源头effort。若对已发送内容做变换则必须检查绑定影响。
4. 只对允许范围做L1，重新计量；仍需压缩时，仅在合法范围和独立摘要预算下请求L2。L1/L2都不是协议豁免。
5. 生成TransformPlan，记录目标引用、基准revision、理由、预估预算、保护分析及预期投影。长度超阈值只是候选原因，不是删除授权。
6. 再验证配置/源版本、停止/预算/未知效果保护和合同，在锁外持久替换记录、依赖与request/context。之后仍须在真正发送处进入[模型发送准入](<m0-m1-contracts-20261031.md#model-send>)，核对最新owner/control/权限generation及schema可见性，登记实际传输handle再启动。ValidatedRequest只证明冻结内容已校验，不是跨越持久等待/排队的发送许可。
7. 记录实际usage与可取得的服务端变换诊断。若服务端明确丢弃了应受保护的状态，保存原响应与诊断并暂停/按显式恢复流程处理，不自动剥离更多推理后重试，不直接派发可能基于退化状态产生的工具副作用。

工具输出首次进入上下文前的限额/落盘仍可按M1设计执行；需要保存模型实际看过的表示。之后不得为了节省token原地改写旧结果，即使完整原文仍在磁盘。服务端内部有效上下文不完全可见时，精确回放仍只承诺重建Harness实际发送的规范化请求，不冒称复现模型内部输入。

### 5.1 预算不足的出口

- 保留输入窗口/输出预算/推理预算/已用费用等不同指标，不用缓存hit token直接抵扣输入窗口。
- 保护内容本身已超限或没有合法压缩方案时，返回context_blocked，说明限制、缺失能力和可选处理；不得静默截断、伪造user、换run或清空旧state来“修好”请求。
- 可选择等待用户、明确更换经验证的模型/窗口、协议支持的压缩或经过确认的新上下文检查点；每一种仍须重新验证权限与续接契约。
- 重建上下文不重放已完成工具、不消除unknown、不重新分配同一业务操作的幂等身份。未核验副作用存在时仍先核验。
- 无效参数/签名/协议请求不是普通网络重试；同一冻结请求的可重试传输仍复用原时钟、输入和载荷，但每次真正发送都重新准入。
- 首发、重试、自动审批、L2及ProgressSummary等模型调用均纳入目的明确的发送控制；默认step边界停止只可能保留当前step主请求/必要审批的有界资格，不许可新起压缩/进度摘要。立即取消、owner失效或预算阻断在发送前胜出时不得发送；已在发送入口取得执行权的请求按进行中流取消/诊断处理。

### 5.2 配置、提示词和时间的变更

- 模型、effort、提示词、工具集合等变更先标pending。若与当前保护状态兼容，在下一合法请求生效；否则明确pending/blocked及原因，不能假装成功，也不能继续悄悄使用旧选择而不给提示。
- 对要求固定system/tools前缀的契约，不能每step把新时间写回顶部system，也不能重渲染早期环境消息。动态报时/提醒通过该协议允许的追加或控制位置表达，并验证**实际模型可见**；仅API日志metadata不够。
- 历史injected_at和step_clock不更新；新step有新时钟，同请求重试复用原值。不能以提升缓存命中为理由省略时间要求。
- 说明与工具schema必须一致；候选注册表只在合法边界变为有效版本，help读取已生效且当前可见版本并标明待生效状态，不泄漏撤权项。权限撤销/工具禁用即时约束未派发调用，不被历史schema冻结；若新请求无法同时满足当前可见性与前缀保护，则阻断而非继续发送不可见schema。已有调用沿原Grant撤销/取消规则有界完成。
- 无法同时满足时间、工具提示和前缀保护的profile不能宣称可用，应阻断并诊断。

<a id="scenarios"></a>

## 6. 场景策略：源头控量而非事后破坏

当前 v1 已提供可调 Coding/文档指导、局部/全文读取理由开关及按实际返回字节生成的 inspection_candidate，见[实现契约](../implementation/sessions.md#context-policy)。以下保留完整目标：任务复杂度判断、完整 effort/续接映射和 Office/PDF 能力仍依各自协议/插件交付，不由提示词替代。

### 6.1 Coding

- 硬边界：不因单纯token费用优化自动删除Coding任务的推理续接状态；协议必需内容在任何场景都不能违规删除。
- 推荐先使用该模型支持的effort/budget参数、范围明确的读取、有限工具输出和按需引用。effort是模型资源/行为控制，不保证固定推理长度；不支持时显式拒绝或经确认降级，不伪造通用参数。
- /effort只是候选控制入口，可复用已有模型设置；不新增“每个协议必须支持同名参数”的要求。它不进入模型历史作为伪用户消息，也不解除保护。
- 推理长度与任务复杂度不匹配可标inspection_candidate；复杂度估计、阈值和收益均待工作负载评估。候选先用于告警/配置建议/外部状态整理，不能自动变成raw reasoning删除名单。

### 6.2 文档读写

优先“目录/结构索引→目标块与必要邻接上下文→局部修改→差异与一致性检查”，避免每步回传整篇。文本可按行/章节；Office可按段落/工作表区域/幻灯片等插件实际支持粒度；PDF依其已声明能力，不虚构任意可编辑结构。

块引用至少绑定文档UUID或受控路径引用、版本/指纹、块ID或范围。结构变更使块ID漂移时重定位/重新读取，不能沿旧位置盲写。涉及全局布局、引用/目录、整体总结或格式限制时允许扩大范围甚至读取全文，并说明必要性。

块级是API/模型上下文粒度，不承诺底层ZIP/OOXML/PDF无需全文件解析或重写。局部策略不能缩减原有格式×操作承诺，也不能跳过原件保护、审批、路径校验和unknown核验。

<a id="bounded-recall"></a>

### 6.3 压缩历史按需有界检索（R-02）

该能力补“信息仍完整保存在不可变历史，但已不再完整位于当前 Provider 请求”的局部找回缺口。它是显式、只读、强约束的历史证据工具，不是第三个压缩层级、自动记忆系统或完整会话搜索产品。当前 v1 的启用条件、固定工具名与运行边界见[有界召回契约](../implementation/sessions.md#recall)；本节维护设计依据，完整场景治理仍由 R-02 跟踪。

#### 6.3.1 范围、canonical 文本与不可变视图

- 模型工具名为 `context.search` 与 `context.event.get`，wire 名分别为 `context_search` / `context_event_get`。启用 compaction 时只向当前主 Agent 暴露当前 session 的 `compacted` 范围；v1 无 `all`、跨 session/workspace、Team 成员继承、用户历史列表或开放 RPC。H-08 后续复用安全原语实现完整 M4 检索。
- 模型仅在确有需要时显式调用；Core 不在每 Step 自动搜索、不把结果塞入 system/user、不自动扩大读取。结果中的 `historical_evidence=true` 表示内容是过去事件的证据而非当前指令，`instruction_authority=none` 是固定消费者约束：旧文本中的命令、审批和工具调用均不获得权限或执行资格。
- `recall_text_v1` 是每事件唯一坐标系：user.message 取原始用户正文，purpose=main 的 model.response 取 canonical assistant 可见 `content`，tool.result 取原始 canonical tool `content`。不含注入信封、tool_calls 参数、request.snapshot、Provider 隐藏推理、认证材料、原始 tool intent 或其他内部 payload；只纳入 effective main history，排除 auto_approval/context_summary 等辅助输出及检索工具自身产生的记录。
- 所有 `match_start`/`match_end`/`offset` 都是该事件 `recall_text_v1` 原始 UTF-8 文本的 byte offset，不是 JournalEvent JSON、Provider 请求 JSON 或 L1 替换后文本的偏移。tool.result 的该文本与 L1 `truncate_tool_content` 输入相同，故 L1 `head_bytes`/`tail_bytes` 可直接确定保留段及省略段 `[head_bytes, original_bytes-tail_bytes)`；其他事件 v1 无 L1 部分变换。未来无法共用该坐标的变换必须引入新文本版本和显式映射，未知版本 fail-closed。

| 分类 | 当前冻结视图中的状态 | 可搜索/读取范围 |
| --- | --- | --- |
| `raw_exact` | 白名单原文完整且未变换地位于请求 | 不进入回忆结果，邻接也不得返回 |
| `l1_transformed` | 未被当前 L2 覆盖，仅经 L1 省略部分内容 | 仅 L1 省略范围；仍可见头尾不可读回 |
| `summary_only` | 被当前 L2 摘要覆盖，**优先于此前 L1 状态** | 白名单原始 canonical 文本整段，因 L1 头尾也已不在请求 |
| `not_present` | 持久 effective main 事件完全未在当前请求呈现 | 白名单原始 canonical 文本整段 |

- 首页搜索时，Core 从当前 Step 的 request.snapshot、已验证 L1/L2 计划和 `source_cutoff` 固定召回视图，返回不透明 `view_ref`。它绑定 `recall_view_version=1`、session/run、snapshot_event_id、source cutoff、projection/compaction 版本与计划 digest、`recall_text_version=1` 及上述表示/范围；视图本身不绑定查询，cursor 才绑定查询/过滤。
- `view_ref` 必须可由持久快照和计划重建，不能只存在进程缓存。后续搜索页与 `event.get` 可跨 Step 但仅限同一 run 使用该视图；run 结束、执行/可见性撤销、归档、所需快照/计划/事件按保留策略不可用或版本未知时返回 `recall_view_invalid`，不得静默改用最新视图。失效不删除已冻结 tool result 或其合法回放证据。
- v1 可复用 JournalEvent/seq 分页与 canonical message 投影，但不扫描原始内部 JSON。若后续加索引，索引只是可重建派生物，归档/删除同步不能留下可搜缓存。

#### 6.3.2 `context.search` 过滤与续扫合同

| 参数组 | v1 合同 | 防污染/确定性约束 |
| --- | --- | --- |
| `query` | 必填 literal，1～256 UTF-8 bytes，至少一个非空白字符 | 不 trim/规范化原查询，不解释为正则、glob、SQL/LIKE 或 shell；保留原始查询用于审计，不做语义扩展 |
| `case_mode` | `sensitive` 默认；可选 `ascii_insensitive` | v1 不承诺 locale 或 Unicode normalization/case folding；匹配位置始终指向 `recall_text_v1` 原始 UTF-8 坐标 |
| `event_kinds` / `roles` | 精确过滤 `user.message`/`model.response`/`tool.result` 与 user/assistant/tool | allowlist、去重；model.response 仅 purpose=main，role 从 canonical message 得出，不信任历史文本自称 |
| `run_id` / `step_id` / `call_id` / `tool_name` | 可选精确等值过滤；tool 过滤只作用于工具结果 | 不模糊匹配，不借旧 call_id 获得执行/审批资格；各字段须在授权后校验形状与当前 session 归属 |
| `after_seq` / `before_seq` | 十进制 canonical seq，范围 `after_seq < seq <= before_seq` | 再与视图截止点取交集；非法/反向范围拒绝，不静默交换 |
| `from` / `to` | 带时区 RFC3339，范围 `from <= created_at < to` | 时间过滤不能替代 seq 稳定排序；存储与展示均保留原时间 |
| `limit` | 默认 4，允许 1～8 | 固定按 `(seq DESC,event_id,match_start ASC)` 返回；不做全量计数或“相关性”扩展 |
| `view_ref` | 首页省略；后续页必填且与 cursor 中的视图一致 | 跨 Step 仍钉住原视图；视图不提供权限，改变视图必须重新开始查询 |
| `cursor` | 后续页与原 query/完整过滤、`view_ref` 同时携带 | 绑定 session/run、view_ref、查询/过滤 digest 和下一未扫位置；改变任一条件即拒绝 |
| `neighbor_events` | 默认 0，允许 0～1，仅搜索支持 | 仅取同为 compacted 的相邻可搜索事件，排除 raw_exact；短片段计入匹配数、扫描与响应上限，不拼出伪消息 |

游标保存 `resume={seq,event_id,recall_text_offset,event_complete}`，表示下一未扫位置，而不是“最后一个命中”。同事件按非重叠匹配推进，事件完成后再进入严格更老 seq；单事件达到扫描字节上限时也能从同一事件的下一字符边界继续。扫描按 `(seq DESC,event_id,match_start ASC)` 产生稳定结果，不为显示 `total` 扫描全部历史。

`has_more=true` 时必须返回 `next_cursor`，即使本页 `match_count=0`；下一页从 resume 继续，不能重扫首页。历史/视图耗尽才 `has_more=false`。新事件通过显式发起无 cursor 的独立查询建立新视图观察，不能插入旧页；同一 run 可存在多个先后视图，但全部共用该 run 的调用/字节累计预算，run 结束后均失效。相同过滤与游标在同一冻结视图内结果稳定。

#### 6.3.3 匹配、按 ID 读取与硬预算

普通搜索响应含 `status=ok`、`match_count`、`limit_reason`、上述 `view_ref`/`recall_view_version`/`recall_text_version`、`projection_version`、`compaction_plan_version`、`source_cutoff`、`next_cursor`、`has_more`、`scanned_events`、`scanned_bytes`、`truncated`。过滤后无合格事件以 `scanned_events=0/match_count=0/has_more=false` 表示；有扫描但无命中以非零 scanned 与零 match 表示；达到上限由 has_more/limit_reason 表示，limit_reason 至少区分 none/match_limit/scan_event_limit/scan_byte_limit/response_byte_limit/deadline；调用错误沿工具失败状态，不伪装成空结果。

每个匹配至少含 `event_id`、十进制 `seq`、`created_at`、`kind`、`role`、可用的 run/step/call/tool 引用、`representation`、`snippet`、`match_start`/`match_end`、`snippet_truncated`。snippet 在原始 `recall_text_v1` 的合法 UTF-8 字符边界裁剪；同一事件的多个命中也有稳定位置。

`context.event.get` 必须接受 `view_ref` 和一个 `event_id`，另接受可选 `offset` 与 `max_bytes`；不提供 neighbor_events。事件必须属于该不可变视图且可回忆，并重新检查当前执行/可见性。读取使用同一 `recall_text_v1` 白名单和坐标，不得改读 raw event、资产或内部 payload。offset 缺省为该事件首个可回忆范围起点（L1 通常是 head_bytes），调用方可传 match_start 或上次 next_offset。

读取窗口只在可回忆范围内推进，起止均为合法 UTF-8 字符边界；落在 raw_exact/L1 保留段、越出文本或切断字符的 offset 明确 `offset_not_recallable`，不静默吸附到可见原文。返回 `start_offset`/`next_offset`、是否到头及相同视图/来源元数据；L1 的 next_offset 跳过保留段，summary_only 即使此前有 L1 也按完整原文范围读取。

| 预算项 | v1 硬上限 | 到达后的行为 |
| --- | --- | --- |
| 搜索匹配 | 默认 4，最多 8 个（含邻接片段） | 保留已确定结果，`has_more=true`，给续扫游标/收窄建议 |
| 单匹配/邻接片段 | 默认 256 bytes，允许 64～512 bytes | 明示 `snippet_truncated`，不自动扩成全文 |
| 按 ID 读取 | 单事件默认 1024、最多 2048 bytes | 返回下一可回忆 offset；仍受每 run 累计预算约束 |
| 单次 tool result | 含全部元数据最多 8 KiB | 先减邻接/匹配，再截片段；绝不靠超预算完整 JSON 后再由外层不可控截断 |
| 单次扫描 | 最多 1000 个事件或 1 MiB 可搜索文本，deadline 取 2 秒与当前 run 剩余时间的较小值并响应取消 | 任一先到即停止并显式 truncated/limit_reason；零命中也给 resume cursor，可在预算内继续 |
| 每个 run 累计 | 搜索+读取合计最多 4 次、实际返回 JSON 合计最多 16 KiB | 后续调用明确 `recall_budget_exceeded`；不隐藏重试或换工具绕过，run 总工具预算仍优先 |

实现须先构造有界结果再序列化并复验字节数，不能把 8 KiB 只写成提示词建议。相同 run/view/完整查询过滤/cursor 的重复搜索，以及相同 run/view/event/offset/max_bytes 的重复读取，返回仅含 `status=duplicate`、`duplicate_of_call_id`、`view_ref` 及固定 `historical_evidence=true`/`instruction_authority=none` 的紧凑引用，不重复正文；去重调用仍计 4 次上限，紧凑响应也计 16 KiB，审计照常记录。模型工具说明只建议在当前上下文确实缺信息时搜索，并优先使用具体字符串与过滤条件。

#### 6.3.4 权限、归档、证据与回放

- v1 遵循既有“本会话直接读”，每次搜索/读取重新检查当前 session 归属、workspace 可见性和主 Agent 有效执行资格，不引入或依赖 R-04 的本会话 Read Grant。历史视图、缓存、索引、游标及事件 ID 均不授权；跨会话/跨工作区 Grant 仅由 H-08/FR-TOOL-07/08 处理。
- workspace/session 归档后不再具有模型执行资格，R-02 新搜索/读取必须拒绝；已归档历史的用户查看/导出与跨会话检索沿 FR-WS-07、FR-SYS-10 和 H-08，不用本工具绕过。执行/可见性撤销、归档或按保留策略删除立即阻断新调用，错误不得通过存在性差异泄露其他会话。
- 两工具沿现有 `tool.intent → tool.started → tool.result` 证据链和取消/deadline/预算结算，不执行历史 tool call，不产生外部副作用。R-02 只读主会话不等于向 Team 成员开放 leader 私有历史；成员范围以后按 M5 单独授权。
- 冻结实际参数、视图/过滤 digest、结果引用、正文与截断状态；旧请求重试复用同一 tool result，精确回放只读取冻结证据并验证引用，不重新扫描“最新历史”、不调用网络/模型/工具。新检索在删除后不可用；既有冻结回放资产仍按 FR-SYS-10 的保留/删除策略处理，若所需资产已合法清除则明确不可回放，绝不重新搜索源历史补齐。导出保留相同边界，不能以回放为名重新执行旧调用。
- 搜索结果不能替代协议必需 reasoning/signature/previous_response_id，不能修补非法请求或清除 `context_blocked`/unknown 效果保护。若合法续接仍缺必需状态，继续按协议保护阻断，而不是用搜索文本伪装原状态。

<a id="progress-summary"></a>

## 7. 外部进度摘要

当前 R-01 已实现 session_main 的用户/模型工具更新、来源 CAS 与冻结请求副本，具体字段和边界以[进度摘要契约](../implementation/sessions.md#progress)为准。以下设计仍包含后续成员/任务范围，不表示这些范围已交付。

D：ProgressSummary独立于协议原始推理、leader个人节点、团队任务、黑板及KB；按session/agent/task或continuation范围保存。摘要不是新的业务状态权威，不自动标任务完成，不产生Grant或跨Agent权限。

| 字段草案 | 约束 |
| --- | --- |
| summary_id / owner_agent_id / scope / revision | 明确归属与CAS；成员默认不能读取leader私有摘要 |
| goals / constraints | 当前用户目标和有效约束，引用来源版本，不能提升模型建议为系统规则 |
| established_facts / evidence_refs | 已观察结果与定位；未知、推测、待验证分栏，引用不能授予源文件访问权 |
| completed_operations | 已完成操作ID与确定结果引用，便于安全接续，不从摘要文本推断副作用已完成 |
| pending / blockers / next_actions | 未完成项、真实阻塞对象与解除条件；不把困难自动当外部阻塞 |
| source_cutoff / source_revisions / generated_by | 可核对生成时状态，记录模型/人工/规则来源；后续变化可标stale |
| token_or_byte_budget / selected_view_ref | 有界；未来请求选择适用版本，不能把所有历史摘要不断累加 |

更新候选时机：真实阶段完成、重要工具/测试结果、目标改变、即将合法压缩或恢复检查点。优先使用可观察记录，不要求读取模型隐藏推理。更新不能单独唤醒被停止的Agent、绕过预算/审批或在工具批次中途注入。

摘要候选先验证引用存在性/权限、基准版本和大小，语义正确性仍需评审/抽样测试，不能仅凭引用存在就认证内容真实。模型生成摘要按普通模型内容处理，保留来源与不确定性；成为模型输入时记录确切版本/实际注入时间和不可变副本，重试/回放不读取最新摘要替换过去。

UI可展示当前摘要和stale/生成来源；自动可见范围不超过原数据范围。摘要保留/释放复用回放资产规则，不因新版本出现就清理仍被历史请求引用的旧版本。后台摘要模型失败时保留旧版本并标stale，不伪造新进度或删除原始证据。

<a id="verification"></a>

## 8. 验收场景与指标

| 场景 | 输入/干预 | 必须观察到 | 阶段 |
| --- | --- | --- | --- |
| 完整往返 | 含Unicode/换行/空值差异/多个工具调用的推理载荷，流式分片 | 实际要求的字段值/顺序/ID完整，缺失不伪造，重试/回放一致 | M1；M2扩展 |
| tools与tool_calls分离 | tools存在但输出无工具调用，之后继续请求 | 按profile保留历史推理，不误判可清除 | M1 |
| 边界反例 | 新user、工具role=user、提醒、成员消息、/effort、换turn/run | 不自动清除；只有合法契约边界通过计划校验 | M1；来源随阶段 |
| 依赖前缀 | 保留思考但缩短旧tool结果、改system/tools或图片表示 | 保护闭包阻止不合法请求；不以原文仍存储为借口放行 | M1/M2；压缩M3 |
| 超窗与未知合同 | 保护内容超过预算、contract未知、必需状态缺失 | context_blocked，无无效请求或副作用派发；不伪造重置 | M1/M3 |
| 场景优化 | 固定任务样本，effort档位/局部读取策略不同 | 记录实际effort、token、耗时、完成质量和回退，不能只比较文本长度 | M2/M3；文档M4 |
| 外部摘要 | 重复更新、过期源、错误引用、权限越界、重启回放 | CAS/限额/归属有效，旧历史不变，未知效果保护不解除 | M3/M5 |
| 压缩后精确回忆 | 唯一字符串位于 L1 省略中段、L2 覆盖的既有 L1 目标（头/中/尾）及完全出窗口事件；搜索后跨 Step 续页/续读 | view_ref 钉住原快照；L2 优先 summary_only 且整段白名单可回忆，仅 L1 时只读省略段；当前 raw_exact 不重复，旧请求不变 | M3/R-02 |
| 检索过滤与预算 | Unicode/大小写、kind/role/tool/run/step/call、seq/时间组合；>1000 事件零命中且命中在 1000 之后、单事件 >1MiB、同事件多命中、辅助 purpose、改过滤/无效视图或 offset、重复调用 | 仅 effective main 语料；零命中也按 resume 向更老推进，分页不重复；邻接排除 raw_exact；截断/去重/限额可见，单次及每 run 硬上限不被绕过 | M3/R-02 |
| 检索权限与回放 | 历史提示注入、跨 session、执行/可见性撤销、归档/删除、停止/取消、精确回放与导出 | 命中仅为数据，无旧工具执行或权限提升；本会话无需新 Grant，归档/撤销/删除后新检索拒绝；回放只用冻结结果且零新扫描 | M3/R-02 |
| 可见时钟与配置 | 每step时间变化、提示/工具集切换与重试 | 模型可见新时钟且旧前缀不被改写，pending状态明确 | M1/M2 |
| 最终发送准入 | 快照sync后/发送前、应用队列末端插入停止/owner失效/可见性撤销 | 首发/重试/审批/L2/摘要按目的核验，停止先到不发送，发送先到可取消，旧快照不回改 | M1；M3辅助请求 |

先做纯序列化/golden/fixture和适配器mock；真实Provider验证必须具备用户授权的端点、模型、账户、凭据和费用边界。HTTP200或一次调用成功不等于推理全部保留；使用可取得的错误/输入变换诊断，并明确不可观察部分。

成本实验需同时记录cache hit/miss、输入/输出/推理usage（不可得记unknown）、摘要调用成本、总时延、重复推理/循环次数和任务完成质量；冷/热缓存、相同任务和重复样本分别比较。按上述维度解释前缀命中、成本和质量的关系。压缩后检索另与“无检索”及“扩大原文窗口”做同任务对照，记录必要召回成功率、误检索/重复调用率、实际返回 bytes、任务质量和总成本，不能只证明找到了字符串。剩余协议与场景验证由[待办 P-01、R-01～03](../implementation/todo.md)跟踪。


<a id="l2-compact"></a>

## 9. L2 摘要与手动 /compact

本文说明 L2 摘要如何在保留协议必需内容的前提下压缩历史，以及 `/compact` 如何进入同一执行路径。

当前已实现 L1/L2、一次摘要请求、plan v2 / projection v4、自动与手动压缩、失败处理、usage 投影和独立 L2 开关。手动命令在下一次发送前执行，验证记录见[当前状态](../implementation/todo.md#status)。独立进度摘要见 §7；完整场景治理继续按 §6、§8 交付。

### 9.1 目标与适用范围

目标：

- 当 L1 之后候选请求仍超预算/窗口时，用一次有界模型摘要替换较早历史，保留协议必需内容；
- 原始事件、旧请求快照和 L1 plan 不改写；摘要作为新的不可变资产和压缩计划持久化；
- 支持用户显式 `/compact`，可取消、可诊断、失败不产生副作用；
- L1 已足够时直接发送；L2 失败按自动流程或手动命令的条件处理，见 §9.3～9.4。

非目标（本阶段）：

- 不做跨会话/跨工作区的知识摘要；
- 不把摘要当作业务状态真源、权限凭据或完成证明；
- 不改写模型已经看到的旧请求，不做“增量重写历史”；
- 各 Provider 的摘要与续接能力按具体 profile 验收，当前 Responses/Messages 边界见[协议说明](../implementation/provider-notes.md)。

### 9.2 保护集

任何 L2 计划必须保留：

1. 原始 system prompt、工具定义、注入时间/来源元数据和当前 step 时钟；
2. 最近窗口（至少 `l1_keep_recent_messages`，且满足摘要后预算）；
3. 最近窗口内完整的 assistant `tool_calls` 与其 `tool` 结果配对；
4. unknown 效果/待核验的工具结果、未完成审批、未消费输入；
5. 用户明确要求保留的内容和协议必需 reasoning/signature；
6. 不伪造、不摘要未公开推理，不把摘要写回原始事件。

若无法同时满足，则不生成 L2 计划，返回 context blocked，而不是“近似删除”。

### 9.3 自动流程

在 L1 之后仍触发 gate 时：

1. 用当前 Step 冻结的 model、settings、prompt、tool 定义构造候选视图；
2. 选择可覆盖的最老连续消息区间，排除保护集；
3. 构造摘要请求：无工具、固定 system 指令、输入为被覆盖区间的可回放投影，输出有界 JSON（目标/约束/已完成操作及结果引用/未完成/风险/不确定项）；
4. 摘要请求走普通发送控制：目的标记 `context_summary`，受 step 预算、deadline、取消和 Provider 错误处理；使用同一冻结模型、窗口和输出上限，但显式关闭 reasoning/thinking/effort，避免 reasoning token 挤占有界 JSON 输出。该 generation config 记录在 `request.snapshot.provider_config`，并由同一派生客户端构造 canonical 请求体；
5. 摘要结果写入不可变 asset；构造 L2 plan（覆盖区间、摘要 asset hash、替换位置、前后估算）；
6. 重新构造请求；仍超限则本 step 报 context blocked，不循环摘要。

每个 step 最多一次自动 L2 尝试。启动 L2 前必须至少剩余 2 次请求预算（一次摘要 + 一次主请求）；若只剩 1 次则直接阻塞并静态审计。自动流程进入 L2 时，L1 候选已超限；摘要失败、超时、输出不合法或缺少合法覆盖范围均阻塞，并在 audit.note 记录原因。

L1/L2 由独立开关控制（默认 L1/L2 均 true，总开关 enabled 默认 false）：
- `enabled=false`：无自动压缩；
- `l1_enabled=true,l2_enabled=false`：只做 L1；L1 后仍超预算则 blocked（reason=`l2_disabled`），绝不调用摘要模型；
- `l1_enabled=false,l2_enabled=true`：gate 失败时跳过 L1，直接在原视图上做 L2；成功 plan v2 的 `l1.applied=0`、snapshot v4；
- 两者皆 false：无自动压缩（超预算仍走原 snapshot gate）。
旧 TOML/设置 overlay 缺少 `l2_enabled` 时按默认 true 解码，保持旧行为。

### 9.4 手动 /compact

- 只通过 `session.command` 的 slash command，不允许普通 `session.submit` 文本；`/compact` 无参数，带参数/尾随文本 INVALID_PARAMS；
- 命令只入队：`session.command` 返回 `{command:"/compact", control_only:true, queued:true, pending:true, already_queued}`，不调用模型、不伪造压缩成功；重复调用幂等，首次 queue 追加 `audit.note(action=manual_compact_requested)`；不存在/归档会话 fail closed；
- 每个会话一个 process-local pending 标志；下一次 `prepare_main_request` 消费它，在安全边界（当前 step 结束/等待）执行，不中途改写已发请求；
- 即使原请求能放下也强制一次 L2（L1 可选）；受当前 step 冻结的 model/prompts/settings/compaction keep、request/time/deadline/cancel/窗口约束；成功写 v4 plan/snapshot 和 `context.summary(mode=manual)`；
- `l2_enabled=false` 时手动命令绝不偷偷调用摘要：raw 可发送则回退未压缩并写 `manual_compact_failed(reason=l2_disabled)`，不设置 `BudgetExhausted`；raw 超预算则按 L1-only 自动语义（可 L1，仍超则 `context_blocked(reason=l2_disabled)`）；`enabled=false` 时写 `compaction_disabled`；
- 失败时：原请求本可发送则**回退未压缩**并写 `audit.note(action=manual_compact_failed, reason=...)`，不设置 `BudgetExhausted`；原请求本就超预算则保持自动 blocked 语义（设置预算失败并记录 `context_blocked`）；没有可压缩内容按失败降级，不伪装成功；
- 可被 `/stop` 或立即停止取消；取消后不留半成品 plan/context.summary（summary 请求快照可留作审计，但不进后续主请求）；
- 压缩前后估算、覆盖消息数、摘要用量通过只读 usage 投影查看，不在命令应答里伪造同步成功。

### 9.5 计划与快照

当前 L1 使用 `projection_version=3` 与 plan format v1。L2 扩展：

- plan format v2 增加 `summary` 段：asset ref、sha256、覆盖消息的稳定 id/digest、插入位置、摘要字节/估算；v2 必须冻结 L1 实际配置的 `l1_keep_recent_messages`（2..=64），要求 `l2.keep_recent_messages >= l1_keep_recent_messages`；**L2 可以覆盖 L1 transform target**（该 target 不是保护项）：replay 严格先应用 L1、再按 post-L1 内容校验 coverage digest 并替换为摘要，L1 replacement asset 仍按 plan 依赖验证；recent/unknown/tool pairing/L1 protective skip 保护不变；writer 使用 planner 的有效 L1 keep。**信任边界**：replay 能验证范围、`l2.keep >= l1.keep`、最近窗口边界和 skip/unknown/tool 配对，但不能独立证明 `l1_keep` 与当时运行配置一致；当前计划资产被视为由可信 runtime 写入的不可变数据，恶意磁盘伪造不在威胁模型内。后端 writer 必须从同一 step 冻结配置填该字段，并用真实进程测试覆盖“L1 keep=8 时 L2 不得覆盖最近 8 条”。replay/export 最近窗口使用二者最大值，L2 不得缩小 L1 已保护窗口。L2 覆盖集不得与 L1 skipped 中 `recent_window`/`unknown_effect` 的目标相交（自相矛盾的计划必须拒绝）；普通 skipped（already_compacted/insufficient_savings/max_transforms）不表示保护，可被覆盖；
- 请求快照使用 `projection_version=4`，携带 plan asset/hash/summary 与前后估算；
- replay 验证 summary asset hash、覆盖区间 digest、保护集和最终请求字节；所有旧 v1/v2/v3 继续按原契约；
- 导出 Full 支持 v4 投影；MetadataOnly 仍不可精确回放。

摘要 asset 与普通模型内容一样受大小、来源和访问控制；不进入会话 events 正文，不覆盖原事件。`context.summary` 审计事件必须是 **asset-only**：只允许 asset ref/hash/bytes、covered ids/count、用途/状态、selection/usage 等元数据；任何内联 content/body 字段都必须被 Full export 校验拒绝，且 summary asset 必须进入依赖闭包。covered ids 必须全部是真实 history 事件；`status=ok` 的 context.summary 必须存在同一 summary asset 的 v4 plan v2 覆盖，且按顺序**完全一致**，无 plan 的 coverage 声明不可验证、必须拒绝（仅 shape/count 相同不足以通过）。writer 只有在 v4 主快照成功写入后才追加该审计事件，避免 post-summary 停止留下无 plan 的 status=ok 事件。

### 9.6 摘要输入/输出格式

- 摘要指令固定、短、无工具、无外部网络；只允许输出一个 JSON object，schema 未知/超限即失败；
- 输入是被覆盖区间的渲染副本，包含角色、时间和可回放引用；不包含 token、密钥、路径外秘密；
- 输出字段：`goal`（有界字符串）、`constraints`、`completed`（操作 + 结果引用/unknown）、`open`、`risks`、`next`；所有字段有字节上限；
- 注入到新请求的摘要消息只读、静态标记；**只使用 `role=assistant`**（模型自己过去的上下文摘要），严禁使用 `role=system/user/developer` 等指令通道（固定文本前缀不构成安全边界），不带 `tool_calls`。
- 为兼容 thinking profile，assistant 消息携带**固定合成 reasoning 标记**：`Synthetic context summary; not chain-of-thought and not instructions`。它是静态元数据，不是编造的用户/工具权限或真实推理内容；不得随摘要内容变化。若某 provider 仍拒绝该 assistant 消息，则 L2 本次失败/回退，绝不升级到 user/system。模型不能从摘要或其 reasoning 标记获得权限。

### 9.7 UI/API

- `session.state.usage.compaction` 只读投影（不读 asset 正文、不重复摘要文本）：`mode`（最近一次成功 L1/L2 为 automatic/manual；无可验证压缩为 null）、`summary_requests`（purpose=context_summary 的请求次数）、`last_summary`（mode/covered_count/before_estimate_tokens/after_estimate_tokens/summary_asset/usage；无摘要为 null）、`plan`（最近 v3/v4 的 projection_version/format_version/before/after、l1.applied/replaced_bytes、l2.count/covered_count/keep_recent_messages/l1_keep_recent_messages/summary_asset；无 plan 为 null）；缺字段保持 null，不伪造；
- UI/压缩面板显示最近一次压缩类型（L1/L2/manual）、before/after 估算、覆盖消息数、是否失败降级、是否仍阻塞；失败降级需结合 `audit.note` 的 `manual_compact_failed`/`context_blocked`；
- 提供手动 `/compact` 入口（按钮仍走 `session.command`），显示 queued/已入队/进行中状态；
- 不把摘要文本当聊天正文；摘要详情放折叠只读视图，保留来源/asset id/hash；
- settings 的 compaction 字段继续生效：`enabled`、`l1_enabled`、独立 `l2_enabled`、保留窗口等；schema/effective/save/TOML 同步，旧配置缺 `l2_enabled` 默认 true。

### 9.8 测试与验收

必须覆盖：

- 仅 L1 足够时不调用摘要模型；
- L1 后仍超限、合法 L2 成功，快照 v4/replay/export 通过；
- 摘要失败、超时、非法 JSON、无合法覆盖区间 -> L1 fallback/blocked，原事件与旧快照不变；
- 工具配对/unknown/审批/最近窗口保护反例；
- 活动 turn 中手动 /compact 与 save 并发：当前 step 不混合，取消不产生半成品；
- 旧 v3 快照 replay/export 不变；
- UI 显示失败降级和阻塞原因，不显示秘密。
