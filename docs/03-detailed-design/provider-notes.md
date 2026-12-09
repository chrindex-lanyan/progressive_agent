# Provider 协议与能力边界

本文用于选择和维护模型适配器，按协议、能力、原图输入、请求投影、模型发现与工具注册查阅。当前配置方式见 [README](../../readme.md#models)，完整目标见[协议需求](../02-system-specification/spec-20261031.md#fr-proto-01)。

## 协议选择

| profile | 推理路径 | 认证与消息形式 | 当前验证范围 |
| --- | --- | --- | --- |
| `open_ai` | `POST base + /chat/completions` | Chat messages 与 function tools | loopback；具体端点另行验收 |
| `deep_seek` | `POST base + /chat/completions` | Chat profile 下的 DeepSeek 适配 | 受限真实 DeepSeek S1；范围见状态与待办 |
| `open_ai_responses` | `POST base + /responses` | `instructions/input`、`function_call/function_call_output` | 文本 v1、显式 effort 加密续接，loopback |
| `anthropic_messages` | `POST base + /messages` | `x-api-key`、`anthropic-version: 2023-06-01`、system/content blocks | 文本 v1、显式 thinking 签名续接，loopback |

每个 profile 独立完成投影、流式聚合和错误映射。未知 profile 或不支持的内容显式拒绝；协议切换须满足历史续接条件。

模型的展示名称、请求 `wire_model` 和响应 `model` 分别记录。请求 ID 以有效配置及管理目录为依据，模型能力以明确配置和验证为依据。

输入窗口和最大输出分别携带来源：`declared` 仅用于目录或旧 Provider 中真实显式配置的值；`legacy_harness_budget` 仅用于实际存在的旧人工 Harness 上限；省略能力时使用通用实现回退 1000000 / 128000，并标为 `default_fallback`，不得描述成供应商或模型已声明。会话用量同时显示可选人工输入上限、实际生效预算及其来源，避免“有效值被人工压低”却仍显示为模型窗口。显式填写等于通用回退的数值仍是 `declared`，来源不按数值猜测。Provider 设置全量保存时，同一 provider/model 的未变化回退值保留来源；内部 overlay 可省略该数值以在重载后恢复回退语义，公开的可编辑目录形状不增加来源配置项。

<a id="adapter-capabilities"></a>

## 接入能力与拒绝规则

设置页的“接入能力与限制”来自 provider.settings.get 的只读 adapter_capabilities。version=1、scope=adapter_implementation 表示程序的实现范围，unsupported_behavior=reject 表示不支持的请求明确报错。该信息独立于模型能力声明、已激活配置和真实端点验收；不会按模型名推断、修改目录、读取密钥或探测端点。

| 能力 | OpenAI Chat | DeepSeek Chat | Responses | Anthropic Messages |
| --- | --- | --- | --- | --- |
| 文本、函数工具、同轮多个调用 | 已接通 | 已接通 | 已接通 | 已接通 |
| PNG/JPEG 图片输入 | 显式激活 | 拒绝 | 显式激活 | 显式激活 |
| 强制回复符合 JSON Schema（非工具参数） | 未启用 | 未启用 | 未启用 | 未启用 |
| 思考配置 | reasoning_effort | thinking 开关和 effort | reasoning.effort | 显式 adaptive/手动预算，可选 effort |
| 思考状态保留 | 无 | reasoning_content，工具历史须完整 | 默认完整加密原项；显式兼容见下文 | 默认完整签名与脱敏块；显式空签名兼容见下文 |
| 思考续接中的指令变化 | 按文本规则检查 | 按文本规则检查 | 追加新指令，保留前缀 | 阻断 |
| 思考续接中的工具变化 | 按文本规则检查 | 按文本规则检查 | 须启用独立动态工具；同名定义变化阻断 | 阻断 |
| 思考续接中的 effort 变化 | 按文本规则检查 | 按文本规则检查 | 须启用独立配置更新，且位于新 user 边界 | 阻断 |
| L1/L2 | 按文本规则检查 | 按文本规则检查 | 不改写受保护的续接历史；预算不足时阻断 | 不改写签名历史；预算不足时阻断 |

“已接通”仍要求所选模型支持且配置允许；同轮多个调用不承诺并行执行。后四行描述已启用思考的历史；Responses/Anthropic 未启用思考时沿用文本模式。完整前缀与合法变更仍由各协议校验，不通过丢弃状态、自动切换协议或省略请求字段降级。具体 effort 集合、预算与独立开关见下文。普通对话不要求 JSON Schema 回复；仅支持文本的模型可关闭 `tools`，不会向端点发送工具定义。Anthropic Messages 对仅含协议和主机的地址默认使用 `/v1/messages` 和 `/v1/models`；明确填写的反向代理前缀及完整 `/messages` 路径原样保留。文本模式接受部分兼容网关主动发送的思考/脱敏思考块，但不将其当作答复或签名续接状态。兼容网关可按不同索引交错发送内容块；适配器按最终索引组装文本、工具调用和签名状态，仍拒绝重复索引、错误的块类型和不完整终止。Responses 已配置思考挡位时，`reasoning.encrypted_content` 可以只出现在 `response.completed`，但同一条目在各事件中的 ID、顺序和其他字段必须一致；默认拒绝缺少加密状态的终帧；显式开启兼容后仅按下文条件接纳。

矩阵不写入 ModelCapabilities、模型目录或冻结请求。WebUI 只展示当前 profile 的已识别版本，缺失、未知版本或无效字段不显示该面板；重新读取旧 Core 后清除旧矩阵，保存仍只包含用户配置。设置读取/保存/重置绑定发起时的连接版本；重连清除矩阵，旧响应不回填，后续写入须重新读取 revision。跨协议回归核对多调用配对、图片原字节投影、关闭视觉和不支持协议的拒绝，以及显式思考配置；真实端点可接受的模型子集继续单列验收。

<a id="image-input"></a>

## 原图输入

Linux 主会话接受显式指定的 PNG/JPEG 原文件：`path` 可相对主工作区，也可为工作区外完整本机绝对路径；也接受[由操作者上传](workspace-tools.md#image-uploads)的原图。目录模型须同时声明 vision=true 与激活 vision_enabled=true；旧式 ProviderConfig 可显式设置 vision_enabled=true。OpenAI Chat、Responses 与 Anthropic Messages 支持这一激活，DeepSeek 拒绝。声明不触发自动发现、格式转换、OCR 或端点请求；未选中的不支持配置仍可保存，选择时才拒绝。

| 边界 | 规则 |
| --- | --- |
| 输入来源 | `session.submit.images` 是有序数组，每项仅含 `path` 或 `upload_id`。`path` 可相对主工作区，也可为工作区外完整本机绝对路径；统一使用 `/`，拒绝网址、空路径、`..`、重复路径、含反斜线或冒号的路径、受保护路径和越界链接。工作区外路径仍要经过普通读取的规范化、符号链接和句柄位置检查，只打开所选的普通文件。上传 ID 绑定当前逻辑客户端及会话。附加根图片见[附加根图片](workspace-tools.md#attached-root-images)；跨会话图片及成员输入另批接入。 |
| 原图验证 | 按实际字节识别并完整解码。只接受静态 PNG/JPEG，拒绝动画、损坏和截断文件。每张最多 1 MiB、每边最多 4096 像素，工作区文件读取另受 `tools.max_file_bytes` 更低上限约束。单次输入及完整请求含历史均最多 4 张、4 MiB。 |
| 持久化 | 首次入队保存原字节的 SHA-256 资产和来源、尺寸、MIME，绑定 session、operation 和 input。相同操作及原文、图片来源顺序重试使用首次接受的字节。源路径变更、删除或上传暂存清除后，历史仍使用原资产。 |
| 协议投影 | 文本在前、图片依提交顺序。Chat 使用 image_url 的内嵌 data URL；Responses 使用 input_image 与 detail=auto；Messages 使用 image/base64 source。拒绝远程 URL、file_id 和未知图片字段。 |
| 续接与预算 | 有序图片随原历史保留，签名/加密续接、重试及重开保持字节。含图片历史禁止 L1/L2 改写；预算不足或请求超限时阻断。现有 JSON 字节保守估算也计入 base64，可能在文件大小上限前触发预算；不把它当作真实模型的视觉 token 成本。 |
| 证据与清理 | 私有完整消息保存为资产，普通 transcript 只给文本及图片元数据。回放核对图片字节和冻结来源；完整导出、备份和停机资产保留包含尚未消费的图片。schema 24 为 inputs 增加 images_json，旧输入为空数组；离线维护仍不迁移。 |

字段依据 [OpenAI 图片输入](https://developers.openai.com/api/docs/guides/images-vision)和 [Anthropic vision](https://platform.claude.com/docs/en/build-with-claude/vision)。本实现采用较小的本地格式与大小范围，不承诺所有模型都支持。界面、下载和重试操作见[会话原图](sessions.md#image-input)；完整格式矩阵继续由 H-07 跟进。

附加根图片的规范化私有副本与直接用户原图分别保存，详见[附加根图片](workspace-tools.md#attached-root-images)。实验性 `responses_configuration_updates=true` 不支持附加根图片的发现、执行及既有图片历史切换；默认 Responses 视觉仍可使用。

<a id="document-input"></a>

## 文档输入与同会话读取

主会话的 Chat Completions、OpenAI Responses 和 Anthropic Messages 请求使用同一份文本投影。Harness 在原文边界前列出 `document_id` 和格式，原文逐字保留。请求不内联原件字节、上传 ID 或资产引用。文档本身无需视觉。同次提交图片仍须满足[原图协议](#image-input)。

有工具能力的主会话在本步纳入文档或此前已消费文档后，`document.inspect` 增加 `document_id` 来源，与工作区 `path` 二选一。Core 按当前会话重新核对直接用户输入、确切消费快照和原件摘要。已消费的文档可在同一主会话后续回合和压缩后按 ID 读取。尚未消费、成员、其他会话和附加根均无此来源权限。操作者下载权限独立。

没有文档来源的会话保留原工具定义。首份文档在已有活动 Run 或审批等待时暂缓接受，待该 Run 结束后可重试。对保护前缀已冻结旧 `document.inspect` 定义的续接，会话继续使用原定义，添加文档须从新会话发起。Core 在认领上传或持久化前检查。

## 请求投影与续接

### Chat Completions

文本、function tools、单 choice 以及显式激活的原图按上述范围投影。Chat 分片按自身事件契约聚合；Responses 的 output item 与 Messages 的 content block 使用各自适配器。当前 profile 未支持的内容、旧式 function_call 和自定义工具返回明确错误。

OpenAI Chat Completions 对选中的挡位发送顶层 `reasoning_effort`；目录模型须声明 `thinking` 和要开放的挡位，标准挡位默认同名，自定义挡位需显式配置 `thinking_level_map`。未选挡位不发送该字段，沿用端点默认；显式选择 `none` 则发送该值。只配置端点和模型支持的子集（[OpenAI 字段](https://platform.openai.com/docs/api-reference/chat/create#chat_create-reasoning_effort)）；不发送 DeepSeek 式开关，不保存或重放推理载体，非标准 `reasoning_content` 仍拒绝。

<a id="responses-continuation"></a>

### Responses 文本与加密续接

请求使用 instructions/input/max_output_tokens、stream=true、store=false，函数往返使用 function_call/function_call_output。不设置 effort 时维持文本 v1 的投影和旧冻结回放；reasoning/compaction 及未知输出明确拒绝。 Core 自有的 L2 摘要不是供应商的 compaction 项：没有原生续接时，以普通 assistant 文本投影已验证的摘要，离线回放使用相同冻结配置。普通历史仍不接受 `reasoning_content`，也不改写原生续接载体或图片历史。

目录中的 Chat Completions 和 Responses 均为已声明的标准挡位 `none/minimal/low/medium/high/xhigh/max` 提供同名映射；显式映射优先，自定义挡位必须映射，不按模型名推断或自动选择默认挡位。声明支持思考但未选择挡位，或选择标准挡位 `none` 的默认映射时，Responses 显式发送 `reasoning.effort="none"`，不请求加密思考或开启续接；未声明思考的模型和此前无思考参数的冻结请求仍省略该字段。旧式 `thinking=false` 等效于关闭；旧冻结与显式 `reasoning_effort`（包括显式 `none`）沿用原请求契约。

选中受保护的 effort 时，请求发送 `reasoning.effort` 与 `include=["reasoning.encrypted_content"]`，不接受 DeepSeek 式布尔映射。设置页「Responses 推理强度」可直接添加端点支持的标准挡位，也可把自定义名 `careful` 映射到 `medium` 后选为模型默认。会话工具只列出 Core 验证通过的挡位；协议可投影不代表端点能产生可续接密文，实际能力须用工具结果回填后的请求验收，见 [OpenAI reasoning 文档](https://developers.openai.com/api/docs/guides/reasoning)。 当前 PA 不发送 `reasoning.summary`，也不会把 Responses 的 `summary_text` 投影到聊天；回放保留的 `summary` 与加密字段不等同于实时可见的思考正文。

受保护的 Responses 流将 `response.output_item.done` 和 `response.completed` 中消息 `output_text` 的 `logprobs:null` 视为省略：它不改变可见文本，不写入续接载体，下一请求也不发送该空值。依据是[阿里云公开流式示例](https://www.alibabacloud.com/help/zh/model-studio/compatibility-with-openai-responses-api#code-block-4)中的字段形状，以及 [OpenAI SDK 的可选 `logprobs`](https://github.com/openai/openai-python/blob/138e3d14c4bff1322e5c96de711e272bebb77cc2/src/openai/types/responses/response_output_text.py)。示例中的正文有删节；离线夹具采用一致的合成正文和密文、工具哨兵，不代表真实端点的加密续接验收。数组（含空数组）原样保留；`annotations:null`、别处的未知字段或完成帧的实际差异仍拒绝。原终态大小上限、载体与裸请求校验不变。

同一流入口也将推理条目的 `content:null` 视为省略。依据是[阶跃星辰公开 SSE 示例](https://platform.stepfun.com/docs/zh/api-reference/responses/responses-create.md)的两种完成帧，以及 [OpenAI SDK 的可选推理正文](https://github.com/openai/openai-python/blob/138e3d14c4bff1322e5c96de711e272bebb77cc2/src/openai/types/responses/response_reasoning_item.py#L48-L49)。示例未返回密文；离线严格模式使用合成密文，并单独验证原有缺密文兼容开关。空占位不会进入续接载体或下一次请求；推理正文数组（含空数组）、摘要、密文与工具项仍按原规则保留和校验。默认仍拒绝缺失密文，大小上限仍按未归一化的终态计算，已存载体和裸请求不接纳这个空占位。

<a id="responses-reasoning-preview-parts"></a>

[阶跃星辰公开流式示例](https://platform.stepfun.com/docs/zh/api-reference/responses/responses-create.md)中的 `response.reasoning_part.added` 和 `response.reasoning_part.done` 是 `reasoning_text` 的分段预览。受保护的 Responses 流将这两个包裹名按已有预览规则处理：正文须为字符串，分段索引有界，条目 ID、输出位置和类型必须一致，条目完成后的迟到预览仍拒绝。这些分片不显示在聊天、不进入续接载体或下一请求；完整终态仍是唯一回放来源，密文要求、工具路由和终态对账不变。示例未提供密文，不代表严格模式可按无密文续接。

responses_dynamic_tools 和 responses_configuration_updates 是两个独立、默认关闭的模型能力；旧式 ProviderConfig 同样支持。仅用于 Responses 且选中挡位已有 effort 映射。设置页在“高级模型配置”中分别提供动态工具和思考挡位续接开关；新建/发现模型保持关闭，旧 Core 未提供的字段不补写。

对于已验证支持原样回放、但不总是返回密文的 Responses 网关，可在该模型显式设置 `responses_unencrypted_reasoning_replay = true`，或在“高级模型配置”开启对应开关。默认关闭，仅对非 `none` 的推理请求生效；始终保留 `store:false` 并请求密文，不切换服务端历史。完整终态的推理条目缺少或返回 `null` 密文时才放行，按原顺序在同一端点和模型回放；损坏条目、冲突、空串密文与终态缺失仍拒绝。模式绑定到冻结续接记录，启用或关闭后请新建会话。

该选项不是加密续接，原条目可能含推理正文，会按现有私有续接记录保存，并在后续请求发给同一端点。真正接纳缺密文条目时，完成步骤的 `model.response` 元数据只记固定标记 `responses_reasoning_compat: "missing_encrypted_content"`；WebUI 在当前运行（空闲时为最近运行）的聊天状态区显示一条固定告警；旧事件离开近期窗口后仍保留在会话审计中。告警不记录正文、推理 ID 或密文。仅开启开关、流中暂缺密文或失败时不记这项告警。

Core 的 `provider.settings.get.adapter_capabilities` 描述各协议的配置方式与协议级合法选项，不声明任一端点或模型支持全部值；WebUI 按该能力数据画控件。Chat Completions 与 Responses 分别使用各自的强度字段，Anthropic 分开自适应／手动思考预算与可选推理强度，DeepSeek 可用内建挡位或单独配置思考开关。`session.state.configuration.thinking` 区分挡位声明、实际可选挡位与默认挡位；WebUI 不从模型名或厂商目录推断。

「会话工具 → 模型」可为已保存模型选用会话挡位或恢复继承。声明 `session.settings.live` 的 Core 允许运行中保存兼容的模型选择和挡位；已冻结的请求及其重试沿用原配置，下一个尚未冻结的推理步骤读取保存值。`session.thinking.set` 仍须携带 `metadata.revision` 作为 `expected_revision`，冲突时重读。不修改服务商目录；换到不同模型会清掉旧覆盖值，失效挡位仍可显式恢复继承。

除已保存的历史外，Core 还检查正在使用的冻结配置。如果旧请求可能写入绑定旧模型或思考配置的原生续接数据，或可能产生目标不能保留的推理／图片，本次修改拒绝并保留原值。不丢弃续接数据，也不插入伪造用户消息。Responses 的思考挡位续接还要求下述用户边界；打开这个能力不保证可以在同一工具续步中改挡位。

| 完成响应契约 | metadata.profile_version | 本批请求规则 |
| --- | --- | --- |
| reasoning-v1/v2/v3 | 2 | 旧记录继续按原版本读取；v2/v3 分别支持进度/失败提醒 |
| reasoning-v4 | 3 | 两个能力均关闭；工具与 effort 保持不变 |
| reasoning-v5 | 4 | 仅动态工具开启 |
| reasoning-v6 | 5 | 仅思考挡位续接开启；工具保持不变 |
| reasoning-v7 | 6 | 两个能力均开启 |

表中契约均带 open_ai_responses/ 前缀。provider_continuation 保存端点摘要、请求模型、实际选中 effort、原请求摘要、输入计数和有序 output。原样保留 reasoning 的 id/summary/encrypted_content 与可选 content/status、message 的 phase/文本分片、函数项的 call_id/参数及实际存在的 id。`content_part` 按 `output_text` 或 `reasoning_text` 绑定对应条目，推理分片不进入正文。函数项 `id` 可缺省，不用 `call_id` 补造；完整项仍须有 `call_id`，工具结果按它配对。done 项须与最终 output 一致（身份只比较两边实际提供的函数项 id）；默认严格模式拒绝缺少密文的推理项；显式兼容的例外见上文。终态漏项、标识矛盾、未知字段或语义事件一律报错。完整 output 上限为 1024 项、4 MiB JSON，单帧/总流为 8/16 MiB。参见 [API 项定义](https://developers.openai.com/api/reference/resources/conversations/subresources/items/methods/create)。

每次续接先恢复原位置并校验整个原请求摘要，覆盖 instructions、input 顺序、工具、模型、根 effort 和输出上限，再原样回传 output 并追加工具结果或新输入。变化的 step clock 留在冻结快照，新输入时间沿用持久消息，503 重试复用冻结 body。实现依据 [OpenAI 前缀保留规则](https://developers.openai.com/api/docs/guides/preserved-reasoning)；loopback 不证明服务端推理复用效果。

v4～v7 的 request_instructions 保留原 instructions。项目 AGENTS、会话提示等完整指令集改变时，在当前 input 末尾追加受控 developer 消息；重置同样追加，相同内容不重复。当前 system_asset 仍保存实际选中的完整指令，预算、发送和回放使用同一投影，不改变工具权限或审批。

动态工具保留原 request_tools，并记录每次 request_tool_choice。新名称通过 additional_tools 追加，用 allowed_tools 限制当前集合，全部停用发送 none，重新启用相同定义不重复追加。原选择恢复后再核对请求摘要。根与历史定义合计最多 1024 个名称、4 MiB JSON；同名定义或描述变化拒绝，包括 help 参数枚举随注册集发生的变化。当前 tools_asset 与执行 registry 仍决定调用权限。格式依据[追加工具规则](https://developers.openai.com/api/docs/guides/tools-tool-search)和[可调用集合约束](https://developers.openai.com/api/docs/guides/function-calling)。

思考挡位续接保留 request_reasoning_effort 对应的原 HTTP reasoning.effort。当前选中 effort 改变时，只在最近 assistant output 之后、工具结果完整且存在新的 API user 消息时，在该消息前插入 configuration_update；仅含 type 与 reasoning.effort。当前进度或周期提醒使用 user 消息时也可提供此边界。工具结果之后没有新 user 输入则在发送前阻断，返回 continuation_configuration_requires_user_boundary；不会伪造用户消息或重写原头部。新挡位持续有效直到下次更新；相同挡位不追加，调回原挡位也追加。冻结配置与 carrier 的 reasoning_effort 记录实际选择，不能用响应中的根 effort 代替。首版不提供 text.format 或其他配置变更；仅对已确认支持 configuration_update 的端点/模型开启。

以下固定项可保存为 {index,item}，每种最多一个且位置不同。后续投影按原位置恢复，已完整的原请求不重复插入。

| 字段 | 边界与限制 | 独立冻结来源 |
| --- | --- | --- |
| progress | user/input_text；历史后追加，最多 128 KiB JSON；停用记录仅含标记 | progress_summary_asset 及当前选择，旧副本只作历史 |
| failure_reminder | user/input_text；在进度之后、周期提醒之前，最多 8 KiB JSON | tool_failure_reminder v2 与原事件核对阈值、计数、时间、发送准入及限频 |
| additional_tools | v5/v7；developer/additional_tools；非空新增定义，在末尾或指令更新之前 | tools_asset 核对当前可调用定义，旧定义不授予执行权限 |
| instruction_update | developer/input_text；指令改变时在末尾追加；正文最多 1 MiB UTF-8，完整项最多 8 MiB JSON | system_asset；角色、固定标记和完整指令独立核对 |
| configuration_update | v6/v7；紧邻新的 user 消息之前；历史项也必须保持合法位置 | 冻结 ProviderConfig 的实际 effort；根 effort、当前更新、位置和字段闭合均核对 |

主会话完整响应写入校验摘要的 message_asset，实时事件、预览和 transcript 不携带不透明载荷。离线回放与完整导出核对所有冻结来源、原位置、契约及请求摘要，包括没有后续请求的最终响应。修改 metadata、删去更新或降级契约不能绕过冻结能力要求。成员工具循环也保留原项与步骤证据。失败 partial 仅供审计，不派发工具，诊断不包含加密字段。

发送前停止不提交追加项；重开保持停止且不调用模型，显式恢复后从已完成响应重新投影。工具停用后，即使模型返回调用也在派发前拒绝。旧历史须先在相关指令、工具或 effort 未变时完成响应，建立对应原值记录后才能追加变更；此前无法从摘要恢复原文时继续阻断。已有能力对应的历史不能直接关闭该能力。旧冻结记录不迁移或改写，旧 Core 不认识契约时须拒绝。

续接历史禁止 L1/L2 改写；无合法压缩且预算不足时停止新请求并保留记录。模型/协议/输出上限、同名工具定义变化，或未开启对应能力的工具/effort 变化仍返回 provider_continuation_incompatible 并记录静态错误码。其余模型专属配置和同名工具 schema 变更随 P-01 高级续接暂缓。显式启用的 PNG/JPEG 已实现，见[原图输入](#image-input)；当前采用无状态续接，不使用 previous_response_id，服务端 compaction 与 background 未启用。已支持能力为“已实现＋待真实端点测试”，其他平台另验。

<a id="anthropic-continuation"></a>

### Anthropic Messages 文本与签名续接

请求使用顶层 system、必需 max_tokens、交替消息、`input_schema` 和 `tool_use/tool_result`，流式响应按 Messages SSE 校验。认证使用独立 API key 头与固定版本头。

[Anthropic SDK 的公开 SSE 夹具](https://github.com/anthropics/anthropic-sdk-python/blob/4de03c2ddc247084770a04a203d2e71666a6ad37/tests/lib/streaming/fixtures/tool_use_response.txt) 中，普通 `tool_use` 起始块携带 `caller: {"type":"direct"}`。文本和签名模式都把这个精确附注视为已有的直接工具调用，不存储、不回传该附注。非直调来源或带额外语义的 `caller` 对象仍拒绝；调用 ID、参数、签名、脱敏块和冻结请求的校验不变。

文本起始块的空引用占位可省略：支持 [Anthropic SDK 里的 `citations: null`](https://github.com/anthropics/anthropic-sdk-typescript/blob/9efe3eebf64bd762a34caf362a1cd1a0f0858f92/tests/api-resources/MessageStream.test.ts#L224) 和 [Anthropic 流式录制里的 `citations: []`](https://github.com/pydantic/pydantic-ai/blob/27d8d641f8fa851ba6971f80b26c88811a900235/tests/models/cassettes/test_citations/test_document_citations%5Banthropic-document-stream%5D.yaml#L41)。文本和签名模式都不保存或回传占位；非空引用、畸形值和真实 `citations_delta` 仍不支持。离线回归重放这两种起始块形状，核对载体、签名、脱敏块及后续工具请求不变；未回放包含真实引用的完整录制，也未请求真实端点。

未配置 `anthropic_thinking` 时保持文本模式，请求不增加思考字段。网关主动发出的已识别 thinking 块不会写入答复或回放载体；未知的内容类型仍拒绝。assistant-first 历史使用非空白 `(empty)` 协议占位；L2 摘要仅允许精确固定 reasoning marker 与 summary prefix 的组合移除静态 metadata，不能借此丢弃模型思考状态。usage 只保留实际观察到的组件，缺失字段保持未知。

签名续接须明确配置模式。目录模式声明 thinking、挡位和默认挡位，并在 thinking_level_map 的选中项设置 anthropic_thinking；旧式 ProviderConfig 直接设置该字段。设置页“高级模型配置”的映射示例：

```json
{"careful":{"anthropic_thinking":{"type":"adaptive"},"reasoning_effort":"high"}}
```

| 配置 | 请求与限制 |
| --- | --- |
| `{"type":"adaptive"}` | 由支持该模式的模型决定是否思考；不得附带预算或其他字段 |
| `{"type":"enabled","budget_tokens":1024}` | 手动预算为整数，至少 1024 且小于实际 max_tokens；目录未指定 output_tokens 时，实际输出预算为 min(max_output_tokens, 131072) |
| 可选 reasoning_effort | 发送 output_config.effort；允许 low/medium/high/xhigh/max，只配置目标模型明确支持的子集 |

模式与 DeepSeek 的 thinking 布尔字段独立；不从模型名、发现结果或 UI 标签推断能力，不自动启用新模式。协议字段依据 [Anthropic thinking](https://platform.claude.com/docs/en/build-with-claude/thinking)、[preserved thinking](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking)和 [effort](https://platform.claude.com/docs/en/build-with-claude/effort) 文档；真实端点另验。

默认使用 `provider_continuation` 的 `anthropic_messages/thinking-v1` 契约（`metadata.profile_version=2`）。按原顺序保存 `text`、`thinking`、`redacted_thinking` 和 `tool_use`，包含空思考正文的非空签名、脱敏数据、调用 ID 和完整参数对象。正文/工具调用视图必须与原块投影一致，最多 1024 块、4 MiB JSON；签名按不透明数据保存，不解析。默认缺失签名即报错；重复签名、签名后的思考分片、未知语义块、非空 `input_transformations`、截断或缺少终止事件在两种模式下均不能形成可派发响应。

仅对已验证接受空签名的 Anthropic 兼容网关，可在该模型的“高级模型配置”开启「允许 Anthropic 回放空签名思考」（目录或旧式 ProviderConfig：`anthropic_allow_empty_signature = true`）。默认关闭；未请求 `thinking` 时开关不产生协议效果。启用后仍发送原配置的 `thinking` 和可选 effort，只有完整响应中结构合法、未提供签名的思考块才以 `signature: ""` 和原思考内容回放给同一端点和模型；真实签名和脱敏数据保持原样，错误类型或畸形签名分片不会被当作缺签。不会将思考改成可见正文，也不会自动换模式或重试已执行的工具。

兼容模式使用独立的 `anthropic_messages/thinking-v2` 载体和 `metadata.profile_version=3`，即使某轮全部有签名，也与严格模式的历史不可互切；启用或关闭后请新建会话。只有完成响应确实接受了空签名思考，才记录固定告警 `anthropic_thinking_compat: "missing_signature"`；页面提示不包含思考正文或签名。空签名不是有效签名，也不意味着服务端能验证原思考状态；启用前需验收工具结果回填后的请求，而不是只看首次推理成功。

首版绑定模型、规范端点、思考模式、system、tools、输出上限和完整原请求摘要；reasoning effort（请求体的 `output_config.effort`）随每个请求发送，只在载体里留档供审计，不属于阻断条件。历史原块直接回传，工具结果按原调用配对；每个新请求必须以 user 消息结束。进度和失败提醒使用现有 v2 冻结来源，记下原末尾 user 消息内的块位置；后续投影在原位置恢复缺少的提醒，再核对完整请求摘要。工具结果始终先于同一 user 消息中的参考文本，不重复插入已有前缀。

主会话不透明状态仍写入 `message_asset`；成员工具循环保留完整响应和步骤证据。可信操作员 WebUI 在实时预览和 `session.transcript` 聊天投影中只展示供应商返回的 `thinking` 正文（最多保留末尾 32 KiB），作为独立于回答的思考区：生成时打开，结束后历史项默认折叠。普通插件的预览和 transcript 不新增 Anthropic 思考正文；聊天投影不包含签名、脱敏块、续接载体或兼容告警原文。未请求 thinking 或只收到空正文、脱敏块时，不显示思考区。此投影不改变原始资产与完整导出的回放数据。最终响应即使没有下一次请求，也要独立核对冻结配置、system/tools、提醒来源及请求摘要；缺失载体、内容/位置变化和 metadata 降级不能绕过验证。重试沿用冻结请求；存储重开不自动发送，停止后须显式恢复。停止后无新输入的恢复在 Anthropic thinking 下会在发送前返回 `provider_continuation_requires_user_message`，提示先发送一条输入；不注入伪造 user 消息、不新增自动请求；存在排队输入、计划 occurrence、goal 轮、progress/时钟通知或待投递失败提醒等 user 边界时仍按原路径恢复。

不改写受保护的前缀，L1/L2 不得覆盖它；预算不足时保留历史并阻断新请求。已有续接历史中的指令、工具、思考模式、空签名策略、端点或输出上限变化同样阻断，返回 `provider_continuation_incompatible`。reasoning effort 是唯一例外：它按请求发送，Anthropic 的前缀校验只比较 `system`、`tools` 和 `messages`，改 effort 只让缓存断点失效，不会让签名历史失效，因此会话挡位可以运行中或运行后保存并从下一个未冻结步骤生效。动态工具、指令更新及 beta 控制随 P-01 高级续接暂缓。已支持的显式原图范围见[图片输入](#image-input)。

## 显式模型发现

`provider.models.discover` 是独立 capability，由已接线 runtime 提供。旧 Core 可继续使用 Provider 设置页，发现入口按实际能力显示。

### 请求与凭据

| 目标 | 请求和凭据规则 |
| --- | --- |
| 已保存 Provider | 请求仅含 `provider_id`，按已保存配置执行 |
| 草稿目标 | `provider_id/profile/base_url/api_key?`；新目标或规范化 profile+推理端点变化时提供一次性 key，使用默认 transport/timeouts |
| 与保存目标相同的草稿 | 可复用保存的凭据与 transport/timeouts |
| 旧式单 Provider | 复用预构造 client；缺失时拒绝 |

一次性 key 只用于本次发现请求。持久目录和凭据的变更仍由设置保存接口负责。

<a id="model-discovery-limits"></a>

### 管理请求与限额

- OpenAI/DeepSeek/Responses：单页 `GET base + /models`，Bearer 认证。
- Anthropic：`x-api-key` 与固定版本头，`limit=1000`，按 `after_id=last_id` 有界翻页。
- 响应流受 connect/idle/total/cancel/redirect 限制，HTTP 错误 body 跳过读取，返回受控诊断。
- 聚合上限为 1 MiB、8 页、1024 个唯一模型；重复或缺失游标、畸形页、字节溢出返回错误。恰好收齐 1024 个唯一模型且列表读完时，不因条数标记截断。若同页还有未纳入的唯一模型，或已满额且上游声明还有后页，则标记 `truncated=true`，不再请求下一页。
- compact report 上限为 960 KiB；超限保留稳定前缀并标记 `truncated=true`。内部 frame 上限仍为 1 MiB。

结果仅含 `provider_id/profile/models/truncated/pages`，模型项仅含 `wire_model/display_name/suggested_id`。context、vision、thinking、tools 等能力由独立配置与验证提供。

### 前端与等待

WebUI 在用户点击后发起发现，候选先进入本地草稿；选择“加入草稿”后按 Core 默认模板合并，最终由保存按钮执行 revision CAS。默认模型与 revision 随保存结果更新。

WebUI 接入桥对业务 method 精确为 `provider.models.discover` 的 `rpc.dispatch`（含其 batch）等待 155 秒，UI deadline 为 150 秒。普通 RPC 等待 30 秒，专用期限见[任务操作](sessions.md#jobs)与[文档预览](workspace-tools.md#office-preview)。客户端使用固定上限，失败由用户决定后续操作。

发现过程只读取管理目录，推理调用、后台同步、结果缓存和自动保存各有独立边界。当前发现验收使用 loopback，真实 OpenAI/Anthropic 账户尚待验证。

## 成员工具与协议

成员 driver 复用各 profile 的 function-tools 编码，`tools=true` 时先检查模型工具能力。可见工具来自本次实际 registry，help 与执行侧使用同一集合。

当前无 KB 服务时为 `file.read/file.list/file.glob/file.search/help`（5 项）；安装 KB 后增加 `kb.search/kb.item.get/kb.category.list` 为 8 项；pending proposal 服务就绪时再增加 `kb.proposal.create/kb.proposal.create_new` 为 10 项；开启团队通信时再增加固定发往 leader 的 `team.message.send`，合计最多 11 项。`file.glob`/`file.search` 的 wire 名为 `file_glob`/`file_search`，均为 Allow/effect=none 的只读工具；写文件、命令和完整成员审批仍按后续团队阶段交付。详细契约见[成员工具接线](m1-contract.md#team-tools)和 [H-06 文件搜索](workspace-tools.md#search)。

<a id="deepseek-preset"></a>

## Provider 设置的双投影与传输引用

| RPC | `catalog` 的用途 | 客户端要求 |
| --- | --- | --- |
| `provider.settings.get` | 可编辑目录：真实 base URL、凭据路径／ENV 名、请求头 ENV 引用、代理引用与搜索策略 | 仅此投影可回填编辑器；不返回密钥或 ENV 值 |
| `provider.settings.save/reset` | sanitized 展示回执：URL 占位、传输脱敏、凭据文件仅表示是否配置，不含搜索策略 | 不可当成下一份保存目录；成功后必须重新 get，读取权威目录与 revision |

同名字段的两种形状刻意保留，不改变现有 RPC。WebUI 保存／重置成功后仍先清除一次性密钥，再执行权威 get；回读失败或写入结果不确定时锁定后续写入，直到重新读取成功。revision CAS、凭据清理和持久化故障语义不变。

所有自定义请求头条目仅接受 `{value_env:"ENV_NAME"}`，包括看起来不敏感的头名；未发布的静态 `{value:…}` 格式直接拒绝，不设兼容通道。基础 TOML 非法仍阻止启动；覆盖目录非法仍告警回退到基础目录且保留原文件。配置纯校验只检查引用语法、受控头及边界，不读取 ENV 值。实际构造传输时才解析引用，并继续检查换行与每头／总字节上限。代理继续接受无凭据的 `{url}` 或 `{url_env}`；含凭据代理只能由 ENV 提供。

## DeepSeek 预置插件

`deep_seek` 服务商可配置 `plugin = "deepseek"`，通过随包 Python 3 子进程执行 Chat HTTP/SSE 传输。Core 保留消息投影、推理/工具历史续接、SSE 校验、用量和错误归一；`provider.test` 与模型发现继续由 Core 发管理请求。现有四种 profile 都可继续使用原传输。

同一服务商设置 `web_search = true` 后提供独立搜索，最多启用一个搜索服务商。搜索复用该服务商的官方 API Key、base URL、请求头、代理及超时配置；允许模型列表为空。模型传输开关与搜索开关独立，对话模型可以来自其他服务商。

官方 [Search 指南](https://api-docs.deepseek.com/guides/search/)于 2026-11-06 核对：`POST /v1/tools/search`、Bearer API Key、`query/count/need_content=false`。搜索接口本身无需推理调用；若开启 Harness 自动审批，审批仍按现有模型请求预算计数。当前规范化为有界引用结果，空结果成功，HTTP/协议/凭据错误分别返回稳定诊断，重定向拒绝，取消回收进程。供应商按请求计费，模型 Token usage 不包含搜索费用。

Core 通过统一的请求、结果和取消接口调用搜索。当前供应商仅 DeepSeek。模型侧工具名为 `web.search`，wire 名为 `web_search`；最多 4 个不同查询、2 个并发搜索、合并后最多 20 条。默认 Ask，适用现有自动审批开关。Linux 主会话可用独立 Ask 工具[读取显式 URL](workspace-tools.md#web-read)。结果仅作为外部证据。管理界面的 `plugin.status/restart` 当前仍管理长期接入插件；DeepSeek 每次操作独立启动和回收，状态体现在模型/工具事件中。

启用搜索后先以 Ask 保存供应商，再核对 Core 回读的规范化搜索端点、请求头 ENV 引用与代理。确认后可勾选“信任已核对的搜索端点与传输配置（Allow）”并保存。`provider.settings.get` 的 `search_policy_review` 包含 ID、协议、端点、`transport` 和绑定摘要；`transport.headers` 为小写头名到 ENV 引用名的映射，`transport.proxy` 为规范化 `{url}`、`{url_env}` 或 `null`，绝不包含解析后的 ENV 值。`pa-search-trust-v2` 摘要绑定以上完整范围；头名大小写／顺序与代理默认端口等价变体不改变绑定。更换、增加或删除请求头／代理引用，以及改变端点、供应商 ID 或协议，都须先按 Ask 保存，再重新读取并复核。禁用搜索清除 Allow。设置写入继续要求当前 revision，持久策略仍为 Allow 模式与绑定摘要。同一 ENV 引用的值轮换不改变摘要，仍属于服务启动环境的既有信任边界，纯校验不解析它。

仅在加载 TOML 或持久覆盖目录时，匹配旧 `pa-search-trust-v1` 摘要且整个目录仍合法的 Allow 会在内存中降为 Ask；不自动改写文件或 revision。错误摘要、未启用的搜索、无效传输或其他无效目录不会被“修复”。新保存严格只接受 v2；冻结步骤、历史事件、回放证据及推理续接不运行这项加载迁移。

每次搜索调用捕获一次当前供应商和策略，审批期间保持同一绑定。匹配当前绑定的 Allow 可跳过该搜索调用的通常审批，`force_manual` 优先。Ask 仍沿用 Harness 审批规则。搜索授权限于 `web.search`。

配置保存、审批冻结、流式响应与取消已使用真实 Python 子进程和 loopback 假服务验证。DeepSeek 新预置插件及 Search 的真实账户验收仍待执行；此前受限真实 S1 对应 Core 原传输。内部协议见[运行契约](m1-contract.md#deepseek-preset)。

## 来源与验收


外部协议施工时需复核所用版本与端点，历史调研与实现过程通过 Git 查阅。

原调研入口：[OpenAI Responses API](https://platform.openai.com/docs/api-reference/responses)、[Anthropic Messages API](https://docs.anthropic.com/en/api/messages)、[Anthropic Models API](https://docs.anthropic.com/en/api/models-list)、[DeepSeek 模型目录](https://api-docs.deepseek.com/quick_start/pricing)。历史参考工程对照与模型名讨论保留在 Git 历史中。

实际测试、真实账户和平台证据统一见[验证基线](../02-system-specification/validation.md)；现有三协议满足当前使用范围。高级续接扩展和 R-10 通用 Provider 桥暂缓。

DeepSeek 预置插件当前支持直连和 `http://` 代理（HTTPS 目标经 CONNECT 隧道）。`https://` 代理在任何网络发送前拒绝，返回 `preset_proxy_scheme`；Core 原模型传输仍保留其代理支持。
