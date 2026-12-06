# 会话交互与预算

## 适用范围

本文维护已实现的会话导航、历史搜索、指标、提示词、场景策略、进度摘要、有界历史召回、后台作业、结构化提问、累计预算和用户自动化。通用持久化、审批与执行权见[核心运行契约](m1-contract.md)，完成状态和剩余工作见[todo](todo.md)。当前验收范围为 Linux/loopback；验证结果统一记录在[验证基线](validation.md)。

<a id="permission-mode"></a>

## 本地会话权限

| 模式 | 常驻本地权限 |
| --- | --- |
| `read-only` | 默认只读。主根变更或写型隔离命令需要明确的单次人工批准；无法按要求隔离的命令拒绝，不退回宿主运行。 |
| `workspace-write`（默认） | 主根结构化写入与确实受隔离、命中本地规则的命令由策略放行，不询问 AI。普通隔离 Bash 在实际验证通过的范围可写，不能建立范围就拒绝（见[工作区命令隔离](workspace-tools.md#workspace-command-sandbox)）。其他在准备阶段无法隔离的命令需要显式人工批准（告知宿主执行范围）或被拒绝；已准备为隔离运行的命令启动失败不降级。 |
| `danger-full-access` | 允许范围内的本地主根命令按 Core 宿主账号权限执行，不提供 OS 命令隔离；仍受执行器、工具和硬限制约束。 |

本地权限模式持久化在各自会话，重启后保留。只有认证操作者可在会话空闲时更改；拒绝运行中或正在等待工具审批的切换。先读 `session.configuration` 的 `permission_mode` 与数值 `revision`，再以 CAS 提交 `session.permission.set`：

~~~json
{
  "session_id": "<session UUID>",
  "operation_id": "<operation UUID>",
  "expected_revision": 0,
  "mode": "workspace-write",
  "confirm_dangerous": false
}
~~~

用刚读到的 revision 替换示例值；冲突时重读，不覆盖。成功返回更新后的会话配置；`confirm_dangerous` 缺省为 `false`，设置 `danger-full-access` 须显式提交 `true`。模式选择不授予远程 SSH、附加根或其它来源权限，不覆盖固定人工闸门、项目规则和硬拒绝。完全权限只跳过普通本地宿主命令的逐次审批；若批次已被分类为删除、跨界、凭据、触及保护路径、改变权限或其他固定人工风险，整批仍需人工。全局 AI 审批与会话的授权无关，见[审批契约](m1-contract.md#tools)。

同一 WebUI 页面中，权限写入回执不确定时，连接重建或切回该会话不会清除未决状态。暂不能发送、重试附件提交或恢复运行，草稿、停止和只读操作不受这项限制。旧 revision 不能证明写入失败；收到匹配回执或读到更新的持久 revision 后可恢复操作。如果仍不能确认，可用原权限下拉再次明确选择（也可选回原档），由带新 operation ID 的 CAS 仲裁，不自动重试；选择完全权限仍须确认。

<a id="navigation"></a>

## 会话导航

桌面 WebUI 顶栏「会话」按钮与侧栏内「关闭」控制会话栏。侧栏的新建、搜索、刷新为文字按钮，随列表滚动时仍固定在上方；新建与搜索互斥展开，折叠保留草稿，Escape 归还焦点，当前筛选以角标提示。「会话工具 → 更多工具 → 活动」包含输入队列、历史 Run、停止/恢复、后台作业和用量摘要，不再占据聊天下方；内容随工具面板滚动；后台对账不会重建未变化的活动列表，作业输出更新保持正在阅读的展开项和焦点，运行记录最近在前。待处理计数不含已进入运行的输入；等待审批时可从聊天区直接进入审批；工具结果未确认时显示阻塞提示，WebUI 不执行核验或重试。主界面保留运行状态、输入区恢复入口及 `/stop`。输入框下方的辅助工具栏承载权限选择、发送/恢复和停止或排队提示，不挤占文本输入宽度。较矮的桌面横向窗口缩紧布局，保留输入和发送入口；窄屏做不溢出的回归检查。活动优先展示等待回答、运行中及待核验等控制状态。最新一次运行确认失败、且没有新运行或可确认是失败后才入队的新输入时，主界面显示失败；直接解释已知原因及可尝试的处理步骤，并附安全的 HTTP 状态和错误标签，不显示服务商响应正文。未记录更具体原因时明确显示，不能将未发出请求误报为服务商拒绝。「会话工具」的一级标签依次为模型、团队、目标、任务、大黑板、授权，默认落在模型。审批与活动放在「更多工具」；待处理审批仍直接显示在聊天主界面。当前会话的授权、撤销和[本地权限模式](#permission-mode)独立于[工作台全局 AI 开关](../design/workspace-host.md#global-ai-approval)和工作区的人工审批超时。目标在「目标」标签中直接管理，不另开弹窗。用量、历史搜索、会话管理、导出与回放、自动化和进度摘要收在「更多工具」。「会话管理」可查看、选中和复制当前会话 ID；技能在运行参数设置中管理。会话提示与连接及生效配置诊断分别位于模型页的折叠区；诊断保留必要的技术值，日常字段和指标优先显示中文。部分参数的补充解释由「说明」浮层展示，支持悬停、键盘或点击；授权边界、错误和危险操作警告持续可见。代码高亮始终启用，不再提供本地关闭开关。会话绑定的附加根及权限见[附加根](workspace-tools.md#attached-roots)。工具成果可显式下载，也可按部署配置[预览 PDF](workspace-tools.md#pdf-preview)或[预览 Office 页面](workspace-tools.md#office-preview)。

### 个人任务

聊天记录与输入框之间的「个人任务」栏默认折叠：标题汇总待处理、进行中、阻塞与已完成数量，展开仅显示状态和标题，长列表独立滚动。「任务」页展示同一份计划的详情、依赖、阻塞原因及完成时间；没有计划时隐藏聊天任务栏，全部完成后保留。两处共用 `session.plan.get`，随既有事件与定期对账刷新，刷新不主动展开或抢焦点。切换会话、工作区、退出登录或确认失去访问权限时清除旧数据。仅通知断开或重连时，丢弃旧连接的在途读取，保留同一会话已确认的计划、展开状态和滚动位置并标为「同步中」；读取失败则标为「待刷新」。成功读到空计划后按实际结果清空。

个人计划由模型通过 `task.plan.get/set` 维护，页面只读，不新增提醒或任务写入操作。它与团队任务/黑板、目标和后台作业各自独立。

### 默认大黑板

普通会话无需 Team 或可选插件。支持工具的主模型可在本次实际提供工具的请求中，用 `blackboard.get`（线名 `blackboard_get`）列出当前会话的键和修订，或传 `key` 读取一项（不存在返回 `entry: null`）。`blackboard.put`（`blackboard_put`）接受 `key`、`text`、`expected_revision`，成功返回键和新修订。新键从预期修订 0 创建；冲突返回 `current_revision`，应先读后决定是否更新。结果未知不重跑原调用。工具不接受外部会话或工作区 ID；最多 64 个键，键和值合计最多 64 KiB UTF-8。

「会话工具 → 大黑板」是独立只读标签。只在已认证、已选会话且 Core 公告 `session.blackboard.list` 时显示；该方法只接受 `session_id`，在当前工作区查所属会话，按键返回 `{session_id, entries: [{key, text, revision}]}`，不提供 WebUI 写方法。归档会话仍可读，删除后不可读。刷新用既有会话通知和重连，不轮询；切换会话或工作区、退出登录或丧失访问时清除旧内容。正文、换行和链接状文本按纯文本展示，不加载或解引用。

当前板以会话日志里的 `blackboard.updated` 为准，可在重启后读回。不写入旧 Team 黑板、不搬迁历史或租约，也不创建 Team；旧黑板不合并进来。

历史会话链接既可直接重载，也可在已登录的同一页面打开。连续打开只处理最后一次导航；链接不可用时保留当前会话，并在聊天区提示。若已加载的会话列表没有该项，WebUI 按 ID 读取会话；不会自动发送消息或恢复运行。取消放弃未保存的系统提示时，保留原会话、链接与草稿。

托管导航以[工作区树](../design/workspace-host.md)为目标：左栏顶层「＋」选择已存在的 Core 宿主目录，登记后只展开分支；各工作区行内「＋」按该行 UUID 直接新建默认标题会话并打开。展开/收起不切换聊天；点会话才进入该会话，历史链接包含工作区和会话两个 ID。切换聊天保留逐工作区文字/链接草稿和后台运行；还有未确认的本地文件附件或未保存设置时会提示先处理。独立 Core 继续使用部署时绑定的路径，WebUI 不再提供「下次启动目录」或路径设置。参见[工作台设计](../design/workspace-host.md)和[启动方式](../development.md#workbench-run)。

进入托管工作台时，各工作区分支独立读取分页摘要。列表显示标题等导航信息，不预读未选会话的聊天、状态或任务；点击会话或恢复带会话 ID 的链接并核对归属后，才读取该会话的内容。首次实际打开工作区仍会运行原有崩溃恢复和日志校验。主动切到「已归档会话」时使用原有归档分页，保留到期归档进入回收站的处理；默认活动列表不会触发这项维护。

托管侧栏的工作区名与会话名单行自适应，显示不下时用省略号；仅截断的名称在悬停或键盘聚焦时显示全名，浮层最多五行，超出可滚动。会话执行时名字旁显示转圈，所属工作区只要有一个会话在执行就一起显示，即使该会话不在当前页。排队、等待审批或回答、停下后都不显示转圈。侧栏只读取各工作区 `workspace.get` 的 `running_session_ids` 实时快照，不改变分页、焦点或运行。已打开工作区的运行通知会触发快速读取，其他已就绪的工作区约每三秒对账，不必重新选择。

[工作区归档](m1-contract.md#workspace-lifecycle)独立于会话生命周期：归档期间仍可查看、搜索和导出历史，新建、发送、恢复运行、会话管理及新历史/附加根授权禁用。状态由 workspace.get 和 workspace.changed 同步，包括没有选中会话的窗口；重连清除旧状态，周期读取修复丢失通知。恢复工作区后会话保持用户停止，须另行恢复运行，权限也须重新授予。同一路径可保留旧归档身份和另建的新身份；用户先[停机选择 UUID](m1-contract.md#workspace-identity)，再启动查看对应历史，列表中的 current 标记始终表示当前 Core 身份。

启动恢复根据已提交请求快照核对输入消费状态，仅补有确切证据的消费标记。会话和工作区的归档状态保持，不新增用户消息或自动运行；缺失或相互矛盾的消费记录会阻止启动。

### 自动标题

新建交互会话时留空标题（工作区行内「＋」也是如此），主模型可以在正常工具循环中通过 `set_session_title` 设置一次简短标题。若主运行正常结束还未命名，Core 从本轮已获主响应的首条合格真人文本取一段，整理为单行、最多 80 个 Unicode 字符的标题；即使模型不支持工具也适用。自动化、团队通知和附件内容不用于兜底，没有合格正文时保留 `Untitled`。两种方式均不另发模型请求，不覆盖创建时指定或已保存的标题，不给未记录命名资格的旧会话或非交互会话补命名。标题写入会话日志并同步到聊天标题和侧栏；重启和精确回放不会重新生成标题。

有操作员权限时，可在「会话工具 → 更多 → 会话管理」修改活跃会话标题。手动保存比较读取时的标题，并记录操作 ID；冲突或结果未知时重读标题后再处理，不自动覆盖或重试。人工标题不会被之后的自动命名覆盖。改名不发起模型请求，也不向模型历史中插入一条消息。

### 聊天滑动窗口

支持 `session.transcript.window` 时，首次打开或重载页面从 `tail:true` 的高水位开始，不从第 1 条事件补齐。页面存活期间断线重连，实时对账以保留的 `after_seq` 继续前进；用户主动点「更早消息」时，以排他的 `before_seq` 读取当前历史窗，按顺序显示但不停止实时对账；「返回实时」回到实时窗。向上浏览或操作历史卡片（含折叠卡片）时暂停跟随，新消息和新提问不会拉回尾部；点「返回实时」或主动将外层视口滚到真正底部后恢复。实时窗保留至多 320 条消息（估算 3 MiB）和 256 条事件（估算 1 MiB），同时最多渲染 300 行，浏览历史时只保留当前历史页；完整历史继续保留在 Core，可用历史搜索或导出访问。Core 读窗保留日志完整性和附件来源校验，不复制全部正文；校验仍可能扫描整份日志。`session.state.window` 支持 `window:true`，只返回有限的待处理预览和最近运行，并独立返回精确的待处理输入、累计轮次及步数；未请求窗口的旧调用仍返回原形状。同一历史页若有大量工具卡，先按屏分批显示完再请求更早页。用后续事件确认后才生效的提醒或时钟通知，可单独补入实时窗口，不改变前向游标。旧 Core 没有尾页协议时按固定节奏逐页追赶，继续接收新消息，但不能倒序浏览。窗口仅限制客户端观测，不改变模型记忆、压缩、授权或存储保留策略。聊天条目显示已落盘的事件时间和序号；工具卡的调用记录沿用包含该调用的助手事件（同一批并行调用可共享序号），工具结果则使用自己的记录。没有可靠记录时不补造时间或轮步编号。

停止、恢复、归档、删除、还原、会话设置和工具核验的回执若携带会话状态，状态部分与 `automation.runs` 的 `session_state`、这类操作的状态通知复用同一窗口。保留各操作的业务字段（例如停止时的作业排空结果），`inputs` 和 `runs` 只用于预览，精确计数从 `window` 读取。

普通记录时间按浏览器所在系统的本地时区显示，并标明该时刻的 UTC 偏移；消息和工具卡片可悬停查看带原始精度的时间。持久记录、排序、审计导出和原始数据不改写；定时任务仍按其明确设置的时区显示。

「服务端预览已截断」表示列表采用较小的显示预算，不表示记录丢失。普通列表中，每段正文开头、思考末尾最多 32,000 个 UTF-8 字节，与页面渲染上限一致；最多 64 个调用和每项 2 KiB 的业务参数。若单条编码后仍太大，进一步缩小预览并保留条目身份、分页和按需读取入口。支持 `session.transcript.preview` 时，展开才读长正文、思考或工具内容的第一窗；滚到边缘时按需读相邻窗，或使用「更早一段／后一段」。思考从末尾开始，正文和工具从开头开始。每窗最多 32 KiB UTF-8；同一页面只保留一个展开段的最多三扇相邻窗，来回滚动可重读已移出的内容。关闭、切换会话或断开时清空并取消请求。Core 在 Linux 上复用未改变且已校验的日志版本，日志有变化仍会重验；解码和资产校验不持全局存储锁。预览不暴露模型续传载体、签名或脱敏思考，也不能找回原工具执行时未保存的内容。需要完整原始持久记录时用有授权的完整会话导出，而非仅含元数据的「导出审计日志」。

发送和审批点击后先显示带转圈的本地临时状态，不算作已成功或写入历史。发送按相同操作 ID 或输入 ID 与正式消息对账；审批收到匹配终态即可收起待审区，不等全量刷新，并区分已记录和已生效。超时或连接失败显示「待核对」，不会自动重复提交。

实时思考属于临时预览。模型发送结束信号且 Core 验证落库后，页面才生成正式卡片；收到提交通知后优先读取聊天窗口，无需等待工作区、授权、原始事件或会话状态对账。正式记录接替匹配的实时预览；通知丢失时，HTTP 取到同轮步的正式卡片，也会在同一次刷新中撤下旧预览。通知本身不提供卡片内容或推进持久游标。

当前会话的运行状态、提问和审批摘要独立于聊天历史和事件补拉。思考结束、工具返回不代表整轮结束。运行栏在活跃会话空闲时保留位置；状态未同步时展示上次确认的信息而不播放运行转圈，读取恢复后更新，不把状态读取失败当成运行失败。

页面显示「实时通知已断开」时，断开的是 WebSocket 通知通道。页面会尝试重连并继续定期 HTTP 读取；提示不保证 HTTP 已成功。原因不明时可记录提示里的关闭码和出现时间，关闭码 `1006` 本身不能区分网络、代理或服务端中断。

<a id="image-input"></a>

## 会话原图

在消息输入框打开“附加图片”，可填写主工作区相对路径，也可从本机选择 PNG/JPEG 原图。每行填写一个路径，路径和上传合计最多 4 张，每张最多 1 MiB。选文件即开始暂存，显示“原图已就绪”后可随非空消息发送。准备图片期间不会调用模型。须明确启用模型视觉，限制见[原图协议](provider-notes.md#image-input)。

同一登录客户端重载后，可打开“查看未提交图片”，把当前会话已就绪的原图加入草稿。缺少分片且本页没有原文件的项目可手动丢弃。其他会话的图片只显示状态及可用的丢弃操作。提交中的项目请在对应会话查阅。上传范围和暂存期限见[上传契约](workspace-tools.md#image-uploads)。

发送结果待核对时，页面保留原操作编号、文字和完整图片来源，手动重试复用该操作。重载或退出会丢失本页的待核对状态，重新发送前请先检查会话记录。退出登录或重启 Core 后，未提交原图须重新选择。

队列和对话显示来源、尺寸与字节数。工作区图片显示路径，上传图片显示来源标签。点击“查看原图”后，界面从会话资产分块读取，核对长度和 SHA-256，再显示图片并提供“下载原图”。下载与首次提交的字节一致。收起、切换会话、重连或注销会释放预览。仅支持路径原图的旧 Core 仍显示路径入口。

在支持视觉的 Linux 主会话，模型可用 `root_image_read` 主动读取主工作区的相对 PNG/JPEG 路径：省略 `root_id` 即读主根，无需用户先上传；副本只在当前会话使用，不自动扩展给成员或其他会话。提供 `root_id` 则走[附加根图片](workspace-tools.md#attached-root-images)的显式授权；重开不恢复附加根权限。两种读取均检查受保护路径、字节数和像素，并冻结结果供回放；不会给既有受保护前缀补加工具。同一工作区 UUID 按离线重定位流程切换路径后，原会话仍可回放主根冻结副本；新读图只使用当前主根，附加根的授权和撤权行为不变。启用 Responses 思考挡位续接时仍不开放这条主动读图路径。

<a id="document-input"></a>

## 会话文档

在输入框打开“附加文档”，从本机选择 DOCX、XLSX、PPTX 或 PDF。每次最多 2 份，每份最多 8 MiB。文件先暂存和验证，操作者确认后随非空消息发送，也可同次发送图片。仅发送文档无需启用模型视觉。“查看未提交文档”可显式恢复本会话已就绪的暂存，刷新列表不会自动接管或丢弃其他页面的草稿。暂存与共享限额见[上传契约](workspace-tools.md#document-uploads)。

首次添加文档时，当前会话如有活动 Run 或正等待审批，请等其结束再发送。使用冻结旧文档工具定义的受保护续接会话须改在新会话发送。遇到明确拒绝时可继续使用仍就绪的草稿。遇到结果待核对时，页面保留同一操作编号、原文和附件顺序。“核对上次发送”复用这一操作。刷新或退出后请先查看已接受记录，再决定是否重发。

“会话文档”列出已接受原件，包括尚未消费的排队输入和可读的归档历史。对话中的文档卡也提供下载。界面按资产分块读取并核对字节数及 SHA-256。下载不读取原路径，也不调用模型。活动主会话中可在列表或对话卡显式打开[页面预览](workspace-tools.md#input-document-previews)，待消费和已消费的附件均可使用。关闭预览或切换卡片会释放临时图像。归档会话或缺少渲染环境时仍可下载。

独立的操作者 RPC `session.input.documents.page` 与上传验证环境分开。参数为 `session_id`，可选 `limit`（默认 32，范围 1～32）和 `cursor`。结果为 `items` 和 `next_cursor`，每条包含输入、提交操作和文档元数据，`consumed_by` 表示确切的消费快照或为空。游标绑定工作区、会话和首次分页的入队上界，依最近入队倒序及组内附件顺序续页。没有 Provider 时也可读取。列表不返回原文或文件字节，也不授予模型附件权限。模型来源规则见[文档协议](provider-notes.md#document-input)。

<a id="metrics"></a>

## 会话指标

「会话工具 → 更多工具 → 活动」中的六项指标只使用 `session.state` 和已有通知/对账，不发起模型请求：

| 指标 | 口径 |
| --- | --- |
| 轮次、步数 | 持久 Run 数量及 steps 合计；不等于并发数或模型请求数。 |
| TPS | 最近 main 响应的 completion_tokens / snapshot→response 墙钟耗时，包含准入、网络和完整响应；不使用辅助请求替代缺失的主请求。 |
| 总 Token | 已报告 usage 的 total_tokens 合计；缺 usage 不补零。 |
| 缓存命中率 | 已统一去重的 cached_tokens / prompt_tokens；未报告或分母无效显示未知。 |
| 上下文 | 最近有实报的请求输入 / min(context_budget_tokens, context_window)；不是当前草稿的实时计数，也不包含还没发送就被 Core 拦下的请求。 |

`runtime.context_budget_tokens` 是**可选人工输入上限**，默认 `null`：跟随当前模型的输入窗口，不要求再配一份固定 Core 数字。显式设置只能降低、不能扩大模型窗口；`session.state.usage.budget` 分别报告 `configured_context_budget_tokens`、实际生效的 `context_budget_tokens` 和 `context_budget_source`（`model_window` / `operator_cap`，未选模型时为 `unavailable`），可判断配置是否真正生效。模型未声明能力时采用 **1000000（1M 输入）/ 128000（128K 最大输出）** 的通用回退，与 DSH 当前目录一致，但这仍不是具体端点能力保证。目录模型的 `output_tokens` 留空时默认 **131072（128Ki 输出）**，但不超过 `max_output_tokens`；实际输出不保证达到上限，累计费用/请求额度仍独立约束。

主请求的本地窗口检查使用冻结请求体的保守字节估算，不是模型的实际 token 计数。只有模型明确声明窗口、L2 摘要确实缩小请求、且只差本地窗口检查时，才容许发送给服务商裁决：比原窗口边界最多多 1%、至多 16 KiB，请求体仍不超过 2 MiB，显式输入上限及原 256 字节余量保持不变。未声明窗口、没有完成 L2 缩减、运营预算不足或超过上述界限时仍在本地拦截。界面区分未发送的本地预判、摘要后仍不足、以及已发送并由服务商拒绝；普通 HTTP 400 不自动解释为上下文超限。

如果会话因为主请求的本地上下文检查而暂停，在启用压缩的情况下，可以点「恢复运行」（不必勾选「重置预算」），或者发送一条新消息，让 Core 重新评估旧历史并尝试 L1/L2。手动停止的会话仍须显式恢复；请求次数、时长和累计用量限制也不因此解除。原始历史始终保留；如果受保护内容或压缩后的请求仍超出上限，Core 会再次暂停，不会在后台循环发摘要请求。

L2 的系统提示不再随逐步时钟变化。同一会话内，只有摘要的实际冻结请求体、模型选择、摘要配置及仍在使用的同一传输实例全部相同，才复用已验证候选（不再发摘要请求或占用其额度）；覆盖、配置或传输实例变化时重新摘要。Core 重启或重新创建服务商客户端后，不把旧传输的候选当作本次摘要的结果。如果应用旧摘要后主请求仍无法通过或仍有软压力，L2 可以把已校验的旧摘要作为只读资料，连同下一段连续、完整的旧消息一起生成新摘要，从而逐步向前推进覆盖范围。旧摘要已解除软压力时，自动压缩不会仅为扩展覆盖而另发摘要；显式 `/compact` 在原始主请求仍可发送时可以主动扩展。每步仍最多新发一次摘要，为主请求保留请求额度，不扩大摘要输入上限，不跨越近期消息、未知效果或未闭合工具调用的保护边界。旧摘要及新增覆盖均绑定到冻结请求，回放逐段核对。只有绑定可回放的主快照才记为「已应用」，本地阻断留下的合格候选不会提前进入主历史或删除原消息。新窗口宽限用 v4 投影的计划格式 v3 固化；旧投影及 v4 的常规计划格式 v2 仍可回放。

缺失、非法或不可比较的值显示 `—`；真实零值保留。指标随活动面板宽度换行，tooltip 保留口径和缺失信息。

操作者可从「会话工具 → 团队 → 成员 → 查看子会话」打开[成员只读观测](team-observation.md)。在弹窗中切换成员、翻页、刷新或关闭；主会话与未发送草稿保留。成员计量独立显示，最后结算 Token 不是整轮或团队总数。浏览不会启动运行或赋予成员写权限。

<a id="disk-usage"></a>

### 会话在磁盘上占用多少空间

选择会话，在“会话工具 → 会话管理”中展开“会话存储占用”。界面按 MiB 列出日志、已登记附件与工具成果，以及两者的小计。小于 1 MiB 的非空项目显示“不足 1 MiB”。“刷新统计”读取当前数值，切换会话后可重新展开。

日志取当前会话 `events.jsonl` 的文件长度。输入文档、原图和工具成果按已登记的源文件大小统计，同一会话内相同内容只计一次，在不同会话分别登记的相同文件可出现在各自的小计中。独立保存的模型资产和工作区共享数据库未分摊到会话。Core 用 `session.disk_usage` 读取日志长度和本会话的附件索引。正常聊天与状态轮询不会触发此查询。

<a id="history-search"></a>

## 用户历史搜索

H-08 已提供当前 workspace 的完整会话分页、标题/ID 查询、选定会话及跨会话可见正文搜索、原文分段读取和可重建文本索引。当前正文对象为主会话消息，成员历史随团队授权与工具接入继续。这些 RPC 只读存储，不调用模型、不追加历史，也不依赖 Runtime。跨 workspace 的模型读取使用下述独立人工授权，用户搜索 RPC 保持当前 workspace 范围。本功能不借用模型的压缩后召回范围。

| RPC | 参数与边界 | 返回与语义 |
| --- | --- | --- |
| session.list.page | limit 默认 100，1～1000；lifecycle 为 active（默认）/archived/deleted/all；query 最多 256 UTF-8 字节且不含控制字符；cursor 最多 4096 字节 | sessions、metadata、has_more、next_cursor；query 去首尾空白后按 ASCII 大小写不敏感的字面量匹配标题或 ID，% 和 _ 没有通配语义。 |
| session.search | session_id、非空 query（最多 256 UTF-8 字节）；case_mode 为 ascii_insensitive（默认）或 sensitive；limit 默认 20，1～50；snippet_bytes 默认 512，64～1024；cursor 最多 4096 字节 | matches、source_cutoff、has_more、next_cursor、limit_reason、scanned_events/bytes；按事件序号和字节位置升序返回不重叠命中，零命中页仍可能需要继续扫描。 |
| session.search.page | query、case_mode、limit、snippet_bytes 与 session.search 相同；lifecycle 为 active（默认）/archived/all；cursor 最多 8192 字节；不接受外部 workspace_id | 当前 workspace 的 matches、source_cutoffs、scanned_sessions/events/bytes、has_more、next_cursor、limit_reason；all 只包含 active/archived。每个命中另带最多 256 UTF-8 字节的 session_title、截断标记、session_lifecycle 和 session_revision。 |
| session.event.get | session_id、event_id；offset 默认 0；max_bytes 默认 2048，1～4096；可选 expected_text_sha256 为 64 位小写十六进制指纹 | 原文 text、start_offset、next_offset、end_of_event；偏移必须是 UTF-8 边界，字节预算容不下下一个字符时明确报错，不能读取任意资产。 |

列表按 created_at、id 升序分页，首次请求固定上界；游标绑定 workspace、生命周期和归一化查询，每页重新读取当前 metadata。这是有界导航视图；期间改名、归档/恢复或新增会话后需刷新，不承诺跨页事务快照。旧 session.list 保持原契约。

正文使用 visible_text_v1：用户消息取已验证的原始输入，排除 Harness 注入包裹；主模型响应取 content，排除 reasoning_content、工具参数和审批/L2 辅助响应；工具结果取消息 content。每条引用包含 session_id、event_id、seq、created_at、type、role、text_version、text_sha256、text_bytes；命中另含 match_start/end 和 excerpt_start/end，全部位置以原文 UTF-8 字节计算。snippet_bytes 小于关键词长度时扩大到能容纳完整关键词，仍不超过 1024 字节。历史数据标记 historical_evidence=true、instruction_authority=none，不授予执行或自动审批权限。

正文游标固定首次最后事件的序号、ID 和摘要，并绑定会话、workspace、原查询、大小写模式和续扫位置；分页期间追加的事件不进入该次结果。原文读取可提交搜索返回的指纹，变化时拒绝。每次调用验证当前 workspace 与生命周期；active/archived 可读，deleted 拒绝。缺失或损坏资产明确失败，不伪装成无命中。

正文索引是进程内的派生数据，按 canonical workspace、会话、事件及校验摘要绑定可见文本、ASCII 折叠文本、SHA-256 和三字节过滤器。过滤器只排除不可能命中的事件，实际命中仍按原文定位；中文、短查询、大小写模式和 UTF-8 偏移沿用上述契约。索引最多保留 512 条、8 MiB 计费内容及有界容器元数据，按最近访问淘汰；计费包含原文、折叠副本、过滤器、指纹和资产引用。超大条目仍可有界读取，只是不留在索引中。未命中、淘汰、重启或恢复后按需重建；索引不落盘，也不写入备份或会话导出。

索引命中前仍核验当前身份、生命周期和完整 journal；复用文本前重新验证本次读取所需的全部来源资产，包括用户输入的原始与渲染表示，并计入原有共享资产预算。过滤器无命中也不能跳过这些检查。会话生命周期操作清除对应条目，工作区归档/恢复清除该身份的条目；删除后不能读取，归档后的用户历史仍可按保留策略重建。物理释放在停机状态进行，重开后的索引不能恢复已释放来源。索引不保存 Grant、逐次授权或执行权，撤权检查与持久来源审计仍在索引之外执行；取消后不发布部分搜索结果。

**归档逻辑保留期（90 天）**：`session.list.page` 的 `metadata` 对已归档会话附带从冻结归档审计派生的 `archived_at` 与 `retention`（`window_days=90`、`expires_at`、`remaining_days`、`state=within_window|expiring_soon|expired`，到期前 7 天起预警）。超过 90 天后仅做**逻辑过期**（转为 `deleted` 回收站状态，日志、审计与资产全部保留，仍可恢复或导出，不会自动物理删除）；真正的物理删除必须走停机 `session-retention` 显式退役。注：当前清扫挂在 `session.list.page` 上存在已记录缺陷（见 [缺陷清单 DEF-CORE-01](../defects.md)）。

跨会话搜索按会话 created_at、id，再按事件序号和字节位置升序扫描。首次固定会话目录上界，每个来源在首次访问时固定自己的事件截止点；尚未访问来源的新事件仍可能纳入，因此不是跨页事务快照。游标绑定 workspace、查询、大小写和生命周期筛选，只保存位置，不授予权限。续页重新核验当前来源行及状态；已删除、物理释放或不再符合筛选的来源跳过，旧游标不能重建其历史。刷新可重新纳入显式恢复的来源。

每次正文调用在获得存储锁后执行 2 秒工作预算，并最多读取 32 MiB 不重复资产。搜索每页最多扫描 1000 个事件，正文窗口为 1 MiB，跨窗口关键词和 UTF-8 对齐最多额外消耗 258 字节；响应 JSON 上限 128 KiB。达到边界时返回可前进游标和原因；尚未取得任何进展则明确报错。验证 journal 和读取完整资产也计入工作预算；该预算不是排队等待在内的端到端超时。

跨会话一页最多访问 32 个来源，共享上述事件、正文、资产、时间和响应预算；进入下一来源不重置限额。零命中页也可继续扫描，单个来源未扫完时保留其内部位置。取消拒绝发布结果；后续来源损坏时整页失败，不能以此前命中掩盖错误。

WebUI 的侧栏由服务端按标题/ID 搜索，通过“加载更多”续页；当前选中会话可不在已加载页或当前筛选内，重载仍按 URL 中的会话 ID 读取。首次通知连接或重连作废在途列表后，会重新读取当前筛选的第一页，避免侧栏停留在加载中。旧 Core 回退到原列表与本地过滤，并保留截断提示。会话工具中的“历史搜索”显式提交正文查询，展示引用、位置和字面量摘录；“查看原文”“从头读取”“继续读取”每次只展示当前分段，不自动执行历史文本。修改条件、切换会话或重连会清除旧结果，迟到响应不能覆盖新上下文。缺少相应能力时明确不可用。

搜索范围可选“当前会话”或“当前工作区”；工作区范围另选活动、已归档或两者，默认两者。工作区每次显示当前页最多 20 处命中，续页先清除上一页摘录和原文；读取按命中来源 ID 与指纹进行，不切换当前对话。展示和读取前核验来源 metadata，每批最多 4 个并发请求；来源状态通知或周期核验发现版本/生命周期变化、来源缺失或检查失败时清空相关视图。没有选中会话时仍可核验工作区结果，迟到响应不能恢复已清除正文。用户搜索不创建 Grant，也不扩大模型可见范围；模型读取规则另见下文。

<a id="history-grants"></a>

## 跨会话正文与产物授权

正常主请求可以直接搜索和读取同工作区其他活动会话中[经核验的用户原文](#history-text-ownership)。正文视图按目标会话选择，不受其他来源是否有显式 Grant 影响。显式授权路径仍可读取同一数据目录内的其他活动会话，包括不同工作区；来源及接收工作区和会话均须活动，来源和接收会话不能相同。工具文本产物单独授权，与正文或全局知识库权限互不包含。成员历史、任意文件、附件和其他数据目录不在本范围。Runtime 接入后提供 `grant.session_history`、`grant.session_artifacts` 和 `grant.cross_workspace`。

用户调用 grant.grant，提交 target（session_history 或 session_artifacts）、scopes=["read"]、consumer_session_id 和 source_session_id。创建者由已认证客户端确定，write、其他主体和未知字段拒绝；grant.revoke 只接受 grant_id，只有创建客户端可撤销。grant.list 只接受空对象，分别返回两种 target 的 version=1、scope、grants 和 history。每客户端两类授权共用 32 个活跃名额、最近 128 条实际变更记录；响应按类型过滤，倒序并标明截断。每个接收会话最多累计 32 条来源权限依赖，包含“来源会话＋权限类型”和[附加根](workspace-tools.md#attached-roots)；同一来源的两种会话权限分别计数。重复授予幂等，记录淘汰不删除活跃权限。

跨 workspace 创建还须明确提交 source_workspace_id、confirm=true 和非空 UUID operation_id；source_workspace_id 必须与当前 workspace 不同。省略它仍只允许同 workspace 来源，不根据会话 ID 自动扩大范围。同 workspace 请求不能附带确认或 operation_id。Core 在实际存储工作者上核验来源的 canonical 身份与生命周期，在线读取不切换 Store 身份。

每个跨 workspace Grant 最多保留一次待使用读取授权，以 read_operation_id 表示；用完后保留 Grant，使已经读入的内容仍可进入后续模型请求。每次新搜索、翻页、原文片段、产物列表或产物片段，均须人工提交新的 operation_id。重复同一操作不补充次数，撤销后旧操作不能重建 Grant；待使用时再次确认不叠加次数。每客户端最多记住 128 个不同跨 workspace 确认操作，达到上限后须重新登录；这个操作账本不随最近 128 条变更记录的淘汰而丢失。`history.sources` 和 `history.artifact.sources` 中已授权来源的元数据不消耗新的跨区读取次数，但仍核对传递来源并提交审计；未授权候选另见[来源发现](#history-source-discovery)。

未指定 `lifetime` 的旧授权只存内存，登出、客户端关闭、接入退出及关机清理授权与本次登录记录。若接入声明 `grant.session_history.session_lifetime`，经认证的人工接入可为同工作区两个活动会话调用 `grant.grant`，额外指定 `lifetime:"session"`，且只能授予 `session_history` 的 `read`。来源工作区 ID、确认次数、工具产物、工作区附加根和成员记录均不属于这一授权。会话级授权持久化，重登、重连、Core 重启不需要重新授予；人工接入可持 grant_id 和 `lifetime:"session"` 撤销，即使创建它的登录已经退出。会话级授权在任一端会话归档、删除或工作区归档时失效，恢复不会重建。生命周期屏障在实际存储工作者上生效；排队的旧授权请求不能跨越生命周期或客户端关闭。模型不能创建或撤销授权，已进入上下文的正文仍按原来源/传递依赖规则复核。

| 模型工具 | 权限与输入 |
| --- | --- |
| history.sources | 空对象；`sources` 列出该 Step 已冻结且仍有效的 `session_history` 授权来源的会话／工作区 ID 和最多 64 UTF-8 字节标题，`local_candidates` 另列同区候选 ID。 |
| history.search | 同区原文视图或显式 `session_history`；来源 session_id、字面量 query、可选 cursor；limit 默认/最大 5，snippet_bytes 为 64..256，默认 256。 |
| history.event.get | 与搜索相同的来源范围；来源 session_id、event_id、必填 expected_text_sha256、UTF-8 offset、max_bytes（默认 2048，1..4096）。 |
| history.artifact.sources | session_artifacts；空对象，仅列出产物授权来源会话及工作区 ID。 |
| history.artifact.list | session_artifacts；来源 session_id、可选 cursor、limit（默认 5，1..5）；返回事件、产物位置、工具名、指纹、字节数和文本类型。 |
| history.artifact.get | session_artifacts；来源 session_id、event_id、artifact_index、expected_sha256、UTF-8 offset、max_bytes（默认 2048，1..4096）。 |

wire 名将点替换为下划线，如 history_artifact_get。六个工具共用每 Run 最多 4 次成功读取、16 KiB 序列化结果预算；工作从入队前计时最多 2 秒，并受工具次数、取消及运行时间预算约束。正文搜索和产物列表每页扫描最多 1000 个事件、1 MiB 正文/元数据；验证资产共用 32 MiB 读取上限。产物列表游标绑定工作区、会话及冻结的 journal 截止点，能从同一结果内继续，不纳入后来追加的事件。无进展、无效游标或 UTF-8 切分明确失败。产物工具仍按独立的当前授权提供；help 和正文执行受所属主请求约束。Step 冻结正文及其传递来源可使用的会话 Grant ID；新建或撤销后重授的 ID 不会扩大旧 Step 的读取范围。跨工作区仍可对同一个有效的已冻结 Grant 人工确认下一次读取。正文游标不能跨视图使用。

<a id="managed-single-text"></a>

### 逐件交给另一工作区的主模型

操作者在 A 选择一份已产生的 `file.read` UTF-8 文本成果，指定 B 的一个接收主会话，并确认“模型读取”。两个工作区由各自的 Core worker 管理。界面在已知来源为命令输出时只显示人工下载。旧记录没有工具名时会说明可选来源，创建授权时由源 Core 核对真实文件工具结果。

接收模型通过 `history.shared_text.sources` 发现获准条目，使用 `history.shared_text.get` 携带同一 grant 和 `next_offset` 顺序读取。每页最多 4,096 个原文字节，游标按 UTF-8 实际边界前进。返回值带来源工作区、会话、事件、成果序号、总长和 SHA-256。该项在一次正常运行中可跨多页读完。上述六种历史检索工具继续共用原有的每轮限额。已选成果自身的长度、单向游标、工具和模型请求预算限制此次读取。

同一创建请求可幂等重试。只有所选接收主会话获得读取能力。读到末尾后无法再次从头领取。中途撤销会阻止下一页和继续使用先前页的模型请求及回放。接收者的回执保留原来源。真实验收涵盖 108,016 字节的 27 页，以及一个只收到首块的独立接收者。产品入口见[工作台路由](../../src/workspaces/asset_model.rs)和[接收端读取](../../src/history_access/managed_text.rs)。

<a id="history-source-discovery"></a>

**发现和读取分别核验。** 正常主请求可在没有会话正文 Grant 时提供 `history.sources`、`history.search` 和 `history.event.get`，但不会给原本没有相应工具的受保护续接前缀强加定义；执行核对调用所属主请求快照。`local_candidates` 只包含当前工作区内其他已完成创建且活动的会话 ID 和工作区 ID，不包含标题、正文或产物；该 Step 已冻结正文 Grant 的目标不列入，即使其授权后来失效。最多列 16 个候选，按创建时间和 ID 倒序，`local_candidates_truncated` 指示还有候选未列出。知道 ID 或收到候选都不能替代读取时的校验。成员及 Team 只读消息轮不继承此能力。

只有候选、没有已授权来源时，目录仍提交绑定 run/step/call 的 v2 审计并计入历史读取配额，但来源和 Grant 列表为空，不给会话累计来源依赖；重启后只能恢复配额记录，不能据此恢复正文权限。显式来源和跨区逐次正文确认不变。

<a id="history-text-ownership"></a>

**同区原文视图。** 如果该 Step 没为目标会话冻结显式正文 Grant，就以目标的持久输入记录、已核验日志和原文一致性为依据，返回同区用户直接提交的正文；操作者核验文本是下述独立来源。不会返回旧版无归属记录、自动提示、模型派生消息、附件或引用所指向的内容。例：B 粘贴一段文字作为新提交，C 来读 B 可以看到 B 的副本；B 只写 A 的 ID，C 只看到那个 ID。B 此前自动读入的 A 内容不属于 B 的原文；要读 A 原文，必须以 A 为目标，若 A 在另一工作区仍需外部授权。

同区原文在返回前登记有工作区和会话 ID 的来源审计，不写不存在的 Grant ID。后续请求仍核对该来源；重启只从审计恢复依赖，实际开放前须由存储重新证明来源已完成创建且处于活动状态。归档后不能继续使用；恢复后须重新核验。同一个 Step 对已冻结显式正文 Grant 的目标走下述授权视图，对其他同区目标仍可读原文。已冻结的目标若失去该授权，读取拒绝，不静默切换投影。[混合来源回归](../../tests/unit/runtime/history_access.rs#L700)在同一主请求中验证两种视图，以及晚授、撤销和重授如何影响目录与读取。

<a id="history-explicit-copy"></a>

**显式文本副本的提交入口。** 在 WebUI 的 B 输入框粘贴或输入文字，只更新[按会话保存的本地草稿](../../plugins/webui/static/app.mjs#L549-L552)。[查看原文](../../plugins/webui/static/session-history.mjs#L113-L133)只读取并显示 A；复制到剪贴板、新建 B、保存草稿都不提交源正文。普通文本[发送到当前会话](../../plugins/webui/static/actions.mjs#L139-L175)才经 [`session.submit`](../../src/core.rs#L3108-L3135) 写入 B。消费后，B 的 `user.message` 使用 B 的新输入 ID；来源事件不会被移到 B。相同字节可有相同正文指纹，但事件仍须与目标会话匹配。仅发送 A 的 ID 或链接时，B 的新输入只有这些字面内容。

[实际提交回归](../../tests/unit/core/session_history.rs#L1071)经 Core 客户端 RPC、临时库及回环模型夹具执行：B 只发引用时，C 能搜到引用，却搜不到 A 的正文；B 再提交查看到的原文后，C 不用 Grant、不必先读 A，即可搜到并按 B 的新事件 ID 读到相同字节，审计也只登记 B。以 B 为目标提交 A 的事件 ID 和正确指纹仍失败；明确以 A 为目标才读 A 的原文。回放、导出、上下文读取及草稿没有这条新提交证据。定时提示虽然可保留旧 `user` 类型，但[原文投影](../../src/storage/session_history.rs#L265-L313)还会排除定时输入身份及发生记录；不会因为角色是 `user` 而视作人工副本。

**操作者核验是另一种输入。** [`tool.verification.submit`／`tool.verification.acknowledge`](../../src/core.rs#L3257-L3289)记录的是操作核验；Core 组合核验描述和操作者证据，保存为 `operator_verification`。该记录被正常注入且核验通过时，现行同区投影允许读取这段核验文本（包含[Core 的描述](../../src/storage.rs#L1106-L1120)），不是浏览或复制 A 时触发的正文提交。上述回归不改变或认证核验记录的可见范围。

**显式授权视图。** 按授权读取另一个会话时，`history.search` 与 `history.event.get` 不展示来源会话自动保存的 `history.*` 和 `context.search`／`context.event.get` 工具结果。前者按已核验的来源审计所记调用 ID 区分，后者按同一 journal 中的工具意向和调用 ID 区分。过滤早于正文索引、摘录和指纹检查，不会因为人工历史提前读过或提供有效指纹而重现自动回读。用户将相同文字作为新消息提交时，那条消息仍是正文；只提交 ID 或链接只显示这些字面内容，不会带出引用原文。主模型其他正文不靠字面相似性判定为显式副本。

[合成 A→B→C 回归](../../tests/unit/storage/history_access.rs#L166-L338)在人工索引已缓存时核对搜索和逐条读取，并重开临时库确认只有另行提交的正文命中。

<a id="history-typed-inputs"></a>

**输入来源不等于消息角色。** Team 消息、Team 自动和手工运行完成通知、后台作业完成通知，为在接收会话内续接而使用 `user.message`，不等于接收会话独立提交了正文。模型读其他会话时按持久化的类型排除这四类输入，不按正文标记或角色猜测。`user` 和 `operator_verification` 仍走原正文校验；未标记或未识别类型的记录也不改变原投影校验。这不证明所有 `user` 记录都是即时手输，例如既有定时请求也可以用已保存的用户提示生成该类型。[四类输入回归](../../tests/unit/storage/history_access.rs#L733-L976)使用生产渲染器生成合成记录，从人工检索及缓存预热，到模型搜索、按指纹读取和重开临时库，核对同字节的独立提交仍可读。

人工历史、来源会话自身的上下文与回放、产物路径和显式授权的传递检查不变。

产物仅来自 file.read、command.execute 的主会话 tool.result：必须具有匹配 run/step/call/plan_hash 的 intent 和 started，以及相同 primary_result_event_id。只取 Core 规范化结果顶层 artifacts 中的 text/plain; charset=utf-8 条目；用户/模型正文、嵌套 result.artifacts、迟到结果和成员记录不能声明产物。读取必须同时匹配来源、事件、位置和指纹，journal 和资产读取均固定到授权来源 workspace；缺失或损坏的来源资产不能借用当前 workspace 的同哈希副本。整份资产核验 SHA-256、大小和 UTF-8 后才返回有界片段。产物是保存时的历史文本，不代表当前工作区文件；二进制、Office/PDF、图片和任意资产 hash 入口不在本范围。

每次读取在实际存储工作者上同时检查新来源和此前已读来源的全部权限，正文返回前提交 audit.note/action=session_history_read，记录来源、权限类型、实际 Grant ID、run/step/call、方法、结果大小和 SHA-256。v2 增加 source_permissions，同时保留 source_session_ids；v1 记录按正文权限恢复依赖。v3 可携带附加根依赖，source_session_ids 只保留会话来源。附加根文档读取使用独立文档来源，仅由 root.document.inspect 发布。恢复、压缩与后续请求需要有效文档授权，普通根读取无法替代，跨会话传递暂未开放；根工具与 root.instructions 的规则冻结/拒绝展示均先记录来源，不消耗六种历史工具的 4 次/16 KiB 配额。跨 workspace 使用 v4：source_permissions 中明确记录来源 workspace，cross_read_authorizations 绑定本次各外部来源的 Grant ID 与 operation_id；元数据枚举的该数组为空。v1～v3 不接受外部来源或单次授权字段。未知版本、类型、重复或不匹配来源拒绝。沿用 action 名，使旧版本遇到不支持的记录时拒绝继续，而非遗漏新权限。审计不保存可恢复授权；取消、超时、损坏证据或提交失败不暴露结果。来源预检不更新内存依赖；只有确认审计已提交才登记新依赖，随后取消返回也保留已确认的审计与依赖。已经通过最终准入的有界读取可结束，撤权后的新读取拒绝。

显式授权视图的来源依赖按类型传递：B 读过 A 的产物，C 再按授权读取 B 的历史，必须同时拥有 C→B 的正文权限和 C→A 的产物权限；A 的正文权限不能替代。仅阅读 B 的同区原文时，不读取 B 导入的上下文；而 C 已消费的 B 原文在跨工作区传递时仍视为外部来源。跨 workspace 导入时，把来源审计中的相对 workspace 解释为来源自己的 canonical workspace；不能改绑为接收方。每次新内容读取，其传递集合中的每个外部来源均须有新的单次授权，即使通过同 workspace 中间会话读取也不能绕过。先检查完整集合，再在同一内存锁下统一消耗次数；缺少任一来源时不提前消耗其他来源。已消耗之后的取消或审计失败不退回次数。其他 workspace 的附加根依赖不能改绑成本地根，当前不支持的范围明确拒绝。循环来源终止且受数量限制。后续 main、L2、自动审批、重试及工具准入继续按当前权限核对已消费的累计来源；给同一来源有效重授后可继续使用既有证据，但新 Grant ID 不允许旧 Step 再读。重启时从验证过的 journal 恢复依赖，仅从独立的持久授权登记恢复仍有效的会话级 Grant。缺权限时在 Provider 实际发送前拒绝；插件还在握手后、正文或凭据进入管道前复查。压缩和摘要不解除约束；成员不能继承授权，已有这些来源的主会话暂不允许派生成员请求。冻结回放和完整导出保留已返回文本及来源证据，不重新读取产物或调用模型。

WebUI 的[跨会话授权面板](../../plugins/webui/static/index.html#L196-L199)明确区分无需面板授权的同区已核验原文、显式授权的较宽可见正文，以及独立授权的工具文本产物。面板提供读取范围、来源会话及可选来源工作区 ID、显式授予/撤销、当前授权和登录记录。来源工作区留空表示当前范围；跨 workspace 须具备能力并通过显示接收会话、来源工作区/会话和读取范围的人工确认。待使用和需再次确认分别显示；已用完可点击“确认下一次读取”。授权消耗记录 read_consumed，重新确认记录 read_authorized；消耗不是撤销，也不保证读取成功。刷新只调用 grant.list，保留两项来源草稿，不自动确认或重试授予。查看说明或变更授权本身不提交输入、读取来源或启动模型。确认期间切会话、连接或修改来源使确认作废；切换类型、会话、重连和退出使旧响应失效。跨窗口撤权按 target 更新视图，另一类型不受影响；在途变更保持操作锁，避免重复提交。

[跨工作区浏览器回归](../../scripts/browser_smoke_webui_cross_workspace.py)使用独立 WebUI、临时 Core/数据目录和回环模型夹具，检查两种显式授权分别确认、每次新读取消耗一次确认。点击撤销正文授权后，检查认证 RPC 确认同一个 Grant ID；再发送输入，依赖该来源的模型请求以 `transport_admission_refused` 记为未发送，夹具没有收到新请求。撤权不等于删除记录，也不把旧 Step 的显式读取切换为默认原文。

<a id="prompts"></a>

## 会话提示词

`session.prompt.set` 使用 session_id、operation_id、显式 prompt 和可选 mode。旧请求省略 mode 时按 override 处理；同 operation 参数改变会冲突。

| 请求 | 行为 |
| --- | --- |
| 字符串 + override | 覆盖 workspace/global/builtin；空串是有效覆盖。 |
| 字符串 + append | 继承 workspace > global > builtin，再追加两个换行和正文；空追加不增加字节，来源仍为 session_append。 |
| null + 省略 mode/override | 清除会话提示，恢复继承。 |
| null + append | 拒绝，不静默转换。 |

每级正文及组合结果最多 128 KiB UTF-8；错误不回显正文。metadata 保存 prompt_mode，Step 冻结最终文本及 `prompt_source=session_append`；prompt_asset 保存组合后的基础提示，system_asset 另含环境/工具和 AGENTS/Skills 后缀。继承设置变化只影响新 Step，旧回放和导出读取冻结资产。Responses 显式 effort 会话在具备原始指令记录后，把变更及重置追加为当前边界的 developer 消息，原 instructions 不变；旧历史的兼容限制见[协议续接](provider-notes.md#responses-continuation)。旧 JSON 缺模式时按 override 兼容；非法组合、篡改和不完整证据仍拒绝。

新构建的主请求会附加答复语言规则：根据用户最近亲自发送的消息作答；用户明确指定回复语言时按指定。引用内容、文件、工具输出和自动通知不改变答复语言。规则不改用户文本或配置的基础提示；已有持久响应且续接载体通过校验的受保护推理前缀，若未包含该规则，则继续沿用原前缀，不重写历史；仅有未发送的旧快照不会锁定布局。WebUI 提供覆盖/追加/清除，保护模式和正文草稿，保存后读取 Core 对账；旧 Core 缺少模式字段时禁用追加，不把追加降级为覆盖。

<a id="context-policy"></a>

## 场景策略与推理检查提示

`runtime.context_policy` 通过 TOML 或 Harness 设置读写，在下一 Step 冻结。WebUI 的“运行预算”页提供对应控件；缺字段或完整 schema 的旧 Core 隐藏该设置并保留原值。

| 字段 | 默认值与边界 | 行为 |
| --- | --- | --- |
| scenario | off；可选 coding / document | coding 指导先定位符号、限定读取和输出；document 指导结构→目标块及邻接→局部修改→差异/一致性检查。 |
| explain_read_scope | true | 场景启用时要求简要说明局部范围为何足够，或全文读取为何必要；属于模型指导，不新增工具参数或读取审批。 |
| inspection_reasoning_bytes | null；启用时 1024～16777216 整数 | 单条 main 响应实际返回的 canonical reasoning_content 达到 UTF-8 字节阈值时记录检查候选。 |

文档指导要求绑定受控路径、已观察版本/指纹和行/块范围，结构变化后重新定位；全局布局、目录/引用、整体总结和格式限制允许扩大范围。策略按现有工具能力执行。effort 参数与完整协议续接归 P-01，Office/PDF 块级读写归 H-07/P-03。

场景后缀进入 system_asset 并计入原请求预算；基础 prompt_asset 保持原文。主请求 snapshot 的 context_policy v1 固定全部配置及 system_offset；重试重用同一请求，回放/导出校验版本、字段、偏移和冻结文本。审批/L2 辅助请求使用各自固定提示。默认 off 且阈值 null 时不增加请求内容或该 snapshot 字段。

检查候选与 model.response 原子保存为 inspection_candidate，包含 reason、scenario、reasoning_bytes、threshold_bytes 和 advisory_only=true；来源由原响应的 session/run/step/snapshot 绑定。大消息仍使用原 message_asset。正文、工具调用和 Provider usage 不用于代算推理长度；没有返回文本的隐藏推理保持未知。该候选不估计任务复杂度或质量，也不触发额外请求、状态清理、停止或权限变更。冻结候选须与当时配置及原文字节数一致，包括不再进入下一请求的最终回复。

`session.state.usage.steps` 最近 20 条响应携带候选，WebUI 用量区展示其中最近一个；显示冻结阈值，切换会话清空旧提示。候选不携带推理正文，原事件与资产仍可按原有规则查询和导出。

<a id="failure-reminders"></a>

## 连续失败提醒与格式升级

`runtime.tool_failure_help_threshold` 默认为 5，允许 1～100 的整数；通过 TOML 或 Harness“运行预算”设置，从下一 Step 生效。旧配置沿用默认值，旧 Core 没有字段/schema 时 WebUI 隐藏控件且不补写字段。

工具失败按同一 Agent 的已结算调用顺序统计，每个 call_id 至多一次。参数/格式错误、自动审批的格式驳回、启动/基础设施失败和工具超时增加计数；completed 清零，包括命令正常运行后的非零业务退出；普通审批拒绝、取消和 help fallback 保持计数。成功 help 清零工具失败连续数，但不能解除人工审批升级。

达到阈值后，在下一主请求的 Step 边界加入 help 建议，不插入工具批次。首次提醒后，须再增加当前冻结阈值数量的失败才能提醒；成功调用重置计数和限频状态。提醒的计数、阈值、时间绑定 request.snapshot，计入上下文预算；审批和 L2 辅助请求不携带。原文本模式使用 tool_failure_reminder v1/system_offset 保持系统后缀字节不变；Responses 显式 effort 与 Anthropic 显式 thinking 模式使用 v2、system_offset=0，在进度之后、周期等辅助提醒之前追加参考消息，保持原系统前缀。完成响应记录原输入位置，历史提醒仅描述原请求边界，不表示当前计数；合法恢复见 [Responses](provider-notes.md#responses-continuation) 和 [Anthropic](provider-notes.md#anthropic-continuation) 契约。重试沿用同一冻结请求，不重复计数。

提醒已尝试发送的证据来自 model.request.started；准备快照本身不消耗提醒。最终准入拒绝记录 model_not_sent，恢复时排除；崩溃后无法证明未发送的 started 保守视为可能已发送。恢复只重建状态，不启动模型或工具。回放和 full export 按原版本校验冻结系统后缀或追加输入、Step 时间、来源顺序与连续失败数；启用续接时也校验最终响应中的原位置与正文，不执行原调用。

格式驳回另按 FR-TOOL-19 统计：尚未升级时，正常完成的合法自动审批决定中断格式错误序列；连续三次后进入人工复核，只能通过合法调用获人工确认解除。自动审批的格式驳回由 approval_evaluation 计一次格式错误，结算另计一次工具层失败，不重复累加格式数。新审计显式记录 format_streak_reset；旧记录保持原解释，不因升级代码而解除既有人工要求。

<a id="clock-notices"></a>

## 系统时间通知与查询

在 **设置中心 → 全局设置 → 自动提醒 → 系统时间提醒** 中可独立开启或关闭提醒，以及设置间隔：默认开启、**30 分钟**，允许 10～120 分钟。首次应用到所有工作区前保留各工作区现有配置；保存后对已有和以后打开的工作区统一生效。独立实例仍在 **运行参数 → 高级运行参数与场景策略** 中设置（`runtime.clock_notice_enabled`、`runtime.clock_notice_interval_minutes`）。

达到间隔后，Core 在下一次已有的主模型请求中附上该请求采样的 UTC 时间。首次从第一个主请求的快照计时，此后从上次成功投递的通知计时。通知不唤醒空闲会话，也不会随重试重新生成。关闭自动提醒不影响模型主动查询系统时间。

支持工具的主模型可以随时调用 `get_system_time`（业务参数为 `{}`）。返回同一个采样时刻的 `utc`、宿主本地时间 `local` 和 `utc_offset_seconds`。它不运行命令、不修改时钟，也不把宿主时区当作用户或浏览器时区；查询不重置周期通知。升级前已冻结工具表的受保护续接保留原工具表；要使用新工具可开启新会话。

<a id="progress"></a>

## 独立进度摘要

当前范围为 `session_main`：一个会话主 Agent 与用户共享一个有版本的摘要，成员不能读取或更新。摘要独立于个人计划、团队任务、KB、L2 与协议续接状态；引用和文字不授予权限，不证明整个任务完成，也不清除停止、预算或核验控制。成员、跨会话和跨 workspace 的摘要继续由 M5/R-04 扩展。

在 **设置中心 → 全局设置 → 自动提醒 → 进度看板提醒** 中可开关提醒（默认开启）并分别调整三个阈值；独立实例仍在 **运行参数 → 高级运行参数与场景策略** 中设置（开关对应 `runtime.progress_reminder_enabled`）。保存从下一执行步生效，不清空已有看板或已累计的计数。关闭提醒不禁止读写看板。

| 阈值 | 默认值 | 可设置范围 | Runtime 配置项 |
| --- | ---: | ---: | --- |
| 已开始的主会话轮次 | 10 轮 | 1～10,000 轮 | `runtime.progress_reminder_rounds` |
| 已完成的主模型步骤（跨轮累计） | 100 步 | 1～100,000 步 | `runtime.progress_reminder_steps` |
| 经过时间 | 30 分钟 | 10～120 分钟 | `runtime.progress_reminder_minutes` |

任一阈值达到后，在下一次已有的主模型请求中加入一条 `progress.reminder`；多个阈值同时达到也只加一条。主响应成功写入日志后，轮次、步数、时间一起重新计数。仅有快照、请求被拒绝或没有成功响应不清零。经过时间含空闲时间，但不单独唤醒会话；起点是首次主请求的快照或上次成功投递提醒的请求时间，与系统时间通知独立。重试、审批、摘要及仅调用看板读写工具的维护步骤不加主步骤计数。

提醒请支持工具调用的主 Agent 先调用 `progress_get` 再调用 `progress_update` 保存简短汇报；没有新进展就如实说明，不等待确认。仅收到提醒或回复文本不会自动写看板。保存成功后，「会话工具 → 定期汇报进展」区分「模型汇报」和「人工汇报」。历史提醒按原正文和冻结请求回放，不按当前阈值重新计算。

### 目标与自动续跑

「会话工具 → 目标」一级标签直接显示正文、状态、阻塞原因、已用轮次及是否授权自动续跑；活动区继续显示简要状态。用户可创建并启动、编辑、暂停或启动已有目标。已完成或轮次耗尽后可另建目标；也可先提高耗尽目标的上限，再启动原目标。WebUI 与 Core 以 `goal_id` 和 `revision` 并发校验：新版本不会被旧草稿静默覆盖，保存结果未知不会自动重试。

直接用户提出明确长期任务时，主 Agent 可用 `goal_create` 记录待启动目标（默认上限 256，可设置 1–1000）；记录不授予自动续跑。`goal_get` 读取当前目标、修订及执行授权。`goal_update` 用精确 ID 和修订修改；已获准自动轮可给同一目标追加澄清、暂停、说明具体阻塞或验证后完成，但不能自行启动/恢复或改变上限。文字不能扩充现有执行权限，工具调用仍走原权限与审批路径。

用户在空闲会话启动目标时，不需要新聊天输入；Core 会通过持久化目标通知开始自动轮。会话在活动时启动目标，则在自然停轮且工具结果和运行收尾持久化后续跑；此后目标仍进行中才继续。已排队的用户输入优先，目标接管本次停轮时不会同时触发个人待办唤醒。自动轮在第一步接纳内部续跑消息时计一次；普通用户轮、模型重试和未接纳候选不计。上限耗尽为 `exhausted`，不等于完成。

手动停止、效果待核验和预算封锁优先于目标；暂停目标只阻止下一次自动轮，不等同于立即取消已在执行的步骤。重启只恢复持久目标和轮次，不恢复续跑授权；普通会话恢复也不重新启动目标。解除会话封锁后，须再次通过目标入口启动。

管理 RPC：`session.goal.get` 仅读 `{session_id}`；`session.goal.create` 接收会话 ID、正文和可选轮次上限；`session.goal.update` 只接受编辑、暂停或启动，携带当前目标 ID 和修订。三者返回 `{goal, armed}`；历史或归档会话可读，归档、非交互及团队只读会话不能修改。验收跟踪见[会话目标待办](todo.md#session-goal-controls)。

交互式主会话默认 `runtime.max_steps = 0`、`runtime.max_tool_calls = 0`、`runtime.max_requests = 0`（不设单轮累计次数上限）。已有显式正值仍生效；非交互运行、团队成员及自动唤醒在设为 0 时保留 128 步、512 个工具和 256 个请求的有限值。单轮活动时长、会话累计用量、主动停止、审批和未知效果核验继续生效。

| 入口 | 参数与行为 |
| --- | --- |
| `session.progress.get` | `session_id`；返回 revision、summary、stale/status、来源截止点/digest、最近失败及最多 16 条来源预览。归档会话可读。 |
| `session.progress.save` | `session_id`、`operation_id`、`update`；当前 workspace 的 active 会话才能修改；不会启动 Run。 |
| `session.progress.history` | `session_id`、可选 `before_revision`（不含该修订）和 `limit`（默认 8，最多 10）；逆序返回已保存的历史修订和续页游标。只读，不提供证据 ID，也不会启动 Run。 |
| `progress_get` / `progress_update` | canonical `progress.get` / `progress.update`；仅当前主 Agent 的普通工具注册表。`progress_get` 读取当前摘要（新版工具参数带 `description`），压缩后也能用；更新使用同一 Update。沿普通工具预算、停止、owner 和一次性准入；没有独立后台模型调用。 |

Update 必填 `expected_revision`、`source_cutoff`、`source_digest`、`enabled`、`document`，拒绝未知字段；首次 expected_revision=0。revision 和全部可用来源的 digest 同时 CAS，失败应显式重新读取，不能自动重试或覆盖。相同 operation/参数返回原版本；改参数或复用其他业务 operation 冲突，重启不丢失操作身份。`generated_by` 由服务端写入 user，或模型的 run/step/call/selection，客户端不能指定。

常驻工具声明只携带紧凑入参；完整 `document_schema` 由 get 按需返回，避免未使用摘要的普通对话反复承担详细结构的上下文开销。服务端始终按下列完整字段与限额校验。

| Document 分区 | 规则 |
| --- | --- |
| goals / constraints | `{text,evidence_refs}`；模型填写必须有同会话依据，用户可直接写自己的目标/约束。 |
| established_facts | 同上，必须有依据；只声明按引用当时观察到的事实，引用存在不认证语义正确。 |
| hypotheses / unknowns / pending / next_actions | 文本列表，分别保存推测、待验证、未完成和下一步。 |
| completed_operations | `{call_id,result_event_id}`；须匹配本会话已知 completed 的工具结果，effect 为 none/read/write/confirmed；拒绝 unknown。 |
| blockers | `{reason,waiting_for,unblock_condition,evidence_refs}`；说明等待对象与解除条件，必须有依据。 |

正文最多 8192 UTF-8 字节，每段文字 1024 字节，每分区 32 条、合计 64 条；每条最多 8 个不重复引用、合计最多 64 个来源。允许来源只有本会话 user.message 与有已知 intent 的 tool.result，排除 progress 工具自身记录、模型断言和隐藏推理。保存和回放均校验引用资产；每次引用验证与每次预览各有 2 MiB 读取预算，超限证据拒绝，超限预览返回 `preview_unavailable=read_budget`。预览只给最近 16 条、每条 512 UTF-8 字节；旧引用仍保留且必须有效。

每版保存稳定 summary_id、递增 revision、source_cutoff/digest/source_revisions、生成来源与时间。可用来源出现新事件即 stale；它不检查当前文件/KB 内容，也不保证语义仍正确。已解析候选因正文、版本、来源或证据校验失败时记录 progress.failed，保留原版本并标 update_failed/stale。成功更新清除该版本的失败状态；较旧基准的迟到冲突不覆盖当前失败说明。单会话最多 1024 条摘要更新/失败审计，满额明确拒绝。

Runtime 在合法主请求边界选择最新 enabled 版本，并冻结实际选择时间、当时 seq/来源和 stale 状态。摘要以独立 user-role 参考数据进入候选请求，接受同一上下文预算；不进入系统提示、审批或 L2 摘要请求，也不参与 L2 的历史覆盖。request.snapshot 的 `progress_summary_asset` 保存不可变副本；重试、精确回放和 full export 使用该版本，验证其原始选择边界，不读取新版代替旧版。停用只阻止未来选择正文，历史副本保留。Responses 显式 effort 与 Anthropic 显式 thinking 模式使用 Frozen v2：每次边界保留已选历史位置，追加当前选择；停用后只发送 enabled=false、版本和来源边界等标记，不发送停用正文。启用正文仍按同一作用域、证据、CAS 和预算验证；标记及历史参考都不授予权限。回放按原 Frozen 版本重建，v1 的既有渲染不变；对应协议状态见 [Responses](provider-notes.md#responses-continuation) 和 [Anthropic](provider-notes.md#anthropic-continuation) 续接。资产随现有保留机制保存，GC 由 R-05 跟踪。

WebUI 的「定期汇报进展」仅显示最新一条的标题、正文和保存时间。标题从简短的首条进展、阻塞或下一步提取；打开面板时才读取，面板开启期间遇到新的汇报结果或已落盘的证据变化会重读。上次汇报已过时或更新失败时，状态行会标明显示的是旧汇报。界面不展示高级维护、历史修订、来源与版本，原有记录和后端接口仍兼容。切会话、重连或能力变化会丢弃过期读取；正文使用安全文本节点。

<a id="recall"></a>

## 压缩历史有界召回

`context_search` / `context_event_get`（canonical `context.search` / `context.event.get`）仅在 Step 的 `compaction.enabled=true` 时加入主 Agent 工具与 help。没有用户 RPC、成员继承或跨会话/工作区范围；既有 capabilities 不变。调用使用普通工具预算、当前 owner 和一次性准入，运行结束、停止、撤销或归档后不能继续读取。历史文字不授予权限，不修复协议续接状态，也不清除预算、unknown 或核验控制。

首次搜索从当前 Step 的 main request.snapshot 建立不可变 `view_ref`，绑定会话/run、快照与请求摘要、source_cutoff、投影/压缩计划版本和 digest。后续搜索或读取只能使用同一 run 已返回的视图，可跨 Step；视图不绑定查询，分页 cursor 绑定完整查询/过滤与下一未扫位置。失效返回错误，不能静默切换最新视图。没有自动搜索或额外模型请求。

正文坐标固定为 `recall_text_v1` 原始 UTF-8 byte offset：用户消息取原始正文，main 模型响应只取可见 content，工具结果取 canonical tool content。排除注入信封、隐藏推理、工具参数、辅助响应、内部 payload 和召回工具自身结果。完整可见的 raw_exact 不可召回；L1 只开放省略中段；L2 summary_only 优先于 L1，可读被覆盖的完整原文；未出现在请求中的白名单事件可读完整原文。

| 入口 | 参数与返回 |
| --- | --- |
| context.search | query 为 1～256 bytes 非纯空白 literal；默认 sensitive，可选 ascii_insensitive。支持 event_kinds/roles、run_id/step_id/call_id/tool_name、after_seq < seq <= before_seq、from <= RFC3339 time < to 精确过滤。拒绝未知字段、反向范围和外部身份。 |
| 搜索分页 | limit 默认 4、范围 1～8；snippet_bytes 默认 256、范围 64～512；neighbor_events 为 0 或 1，只补一个较旧的相邻合格事件，共享限额。按 seq 降序、event_id、match_start 升序返回非重叠 literal 匹配，片段按 UTF-8 边界裁剪。 |
| context.event.get | 必填 view_ref/event_id；offset 默认首个可召回字节，max_bytes 默认 1024、范围 1～2048。拒绝可见头尾、越界和字符中间偏移；返回 text/start_offset/next_offset/end_of_event/truncated。 |
| 结果约束 | historical_evidence=true、instruction_authority=none；保留视图/查询 digest、事件身份、来源/正文 SHA-256、表示类型及确切偏移。错误使用 failed，不伪装为空结果。 |

单次扫描最多 1000 个合格事件或 1 MiB 可搜索文本，deadline 为 2 秒与 run 剩余时间的较小值；日志验证逐事件、资产读取逐块检查取消。扫描准备阶段超时明确失败；匹配阶段到限保留已确定结果，并返回 limit_reason/has_more/next_cursor，零命中也可续扫。完整 tool outcome 最多 8 KiB；同一 run 最多 4 次已准入召回，结果 JSON 累计最多 16 KiB，包含元数据和失败说明。为剩余调用预留有界诊断空间，超额拒绝只返回固定小错误，不返回历史正文。

相同 view/查询/过滤/cursor 或 view/event/offset/max_bytes 返回 status=duplicate、duplicate_of_call_id 及固定证据标记；仍计调用和实际 JSON 字节数。计数、视图与 cursor 发行依据均来自持久 intent/result，重启或更换 Step 不重置额度。

结果沿 tool.intent → tool.started → tool.result 冻结；精确回放只读取引用证据并核验正文范围、来源、视图和配额，不重新执行查询。Full export 保留相同依赖；缺快照、计划或来源资产则明确失败。当前 loopback 验收只证明功能与边界，literal 命中不证明真实任务质量或成本收益；效果基线已按用户要求取消，不构成功能交付前置。

<a id="jobs"></a>

## 非交互后台作业

模型工具 `job_start`（canonical `job.start`）复用 command.execute 的 executor/argv/cwd/env、风险、审批、超时和输出预算；没有操作员 job.start RPC。Runtime 在当前 Owner/Step 消费一次性 permit 后交给 JobService；返回 job_accepted 仅表示持久接收，不表示命令成功。稳定 job ID 为 call_id，归属为 session_id + job_id。

预计持续较久且适合非交互执行的任务，优先在**启动前**选后台作业，并按原作业 ID 检查输出和终态。等待提前返回不终止作业，但作业依然受执行时限（默认 30 秒，由 `tools.timeout_ms` 限制）约束：确实需要更长的单次执行，应合理设置时限。已超时终止的前台命令不能靠创建后台任务补回，不能自动重跑；如需继续同会话，见[保留未知并恢复](m1-contract.md#control)。

主工作区原生 `command_execute` 固定前台软等待 10 秒（审批时间不计入）；短命令保持原结果，不创建作业。仍在运行时由同一 worker、同一进程和一次性准入接管为后台作业，持久接收后才返回 `job_accepted`、`promoted_from_foreground:true`、`foreground_wait_ms:10000`；这不表示业务成功。提升前后输出使用同一有界流和持久游标，不重跑命令、不重算原命令及 run 的绝对截止时间。等待提升写库期间仍持续轮询原执行，原硬截止与取消回收不因存储争用而暂停；若执行已结束或接收已撤销，不返回虚假接收。并发/历史额度不足则继续原前台执行并说明提升被拒绝；存储故障撤销执行，不伪造接收。已持久化但尚未确认的交接，只有终态提交成功后才能返回前台事实结果，并保留完整输出资产。附加根、SSH、PTY 不使用此自动提升路径。提升后不随 Owner 自然结束取消，仍受会话停止、存储撤销和 Core 关闭监督。Boundary 停止允许当前 Step 的前台执行及合法后续工具完成，但禁止自动提升并取消已接收后台作业；Immediate 停止与 Core 关闭取消前台和后台执行。

重启后的未知结果确认按一次已校验会话快照关联主结果，避免对每个历史槽重复读取整段日志和无关模型消息资产。旧外置清单仍核验槽位元数据；同一快照中即使不含未知结果的响应，其内联消息与清单也必须满足恢复路径的长度及身份契约。缺失、遗漏、重复或跨会话的主结果身份均拒绝解除拦截。所有未知项明确处理后才能清除待核验状态，原结果和确认收据不改写；仍须显式恢复，不重放旧命令。

| 接口 | 参数与行为 |
| --- | --- |
| job.list | session_id；返回最近最多 64 条摘要，不周期性暴露完整 argv/env。 |
| job.status | session_id、job_id；读取完整持久状态，不查询或 signal 持久 PID。 |
| job.output | 另收 after_seq（默认 0）、limit（默认 8，1..32）；返回 base64/UTF-8 lossy chunks、next_seq、has_more、字节数与截断。 |
| job.wait | timeout_ms 默认/最大 30000；0 为立即快照且 timed_out=false；重复调用不执行命令。 |
| job.cancel | 只对活动作业请求取消并有界等待回收；终态返回 `cancel_requested:false`，不终止可能残留的进程。 |
| 模型 job_read | canonical job.read；读取 job/输出，可带 timeout_ms 0..30000；`inspect_process:true` 额外返回可信只读进程观察，默认不查询；run 取消只结束本次读取。 |

每 workspace 最多 4 个活动作业，每会话保留 64 条；满额只淘汰最老且没有未消费完成通知的终态，活动记录不淘汰；没有可淘汰记录时拒绝新作业，先处理待通知结果。chunk 最多 8192 字节，单次最多 32 个，总输出受 tools.max_output_bytes 限制。序号是持久游标；重复/空页不凭通知推进。模型读取沿普通 intent/started/result 准入，不加入 Team 只读成员工具。

状态为 starting → running → completed/failed/cancelled，可经 cancelling。completed 的 business_success 仍可能为 false；基础设施失败/未知效果单独表达。SQLite 保存状态和输出，不保存 PID。job.started/job.finished 为 audit_only；full export 保留审计依赖，超大结果使用带全文 hash 的 bounded_result_v1 投影，job.status 保留全文。

| 生命周期 | 行为 |
| --- | --- |
| 会话停止、归档、删除 | 建立启动围栏，取消所属作业并等待；超时通过 background_jobs_stop_timed_out 明示。 |
| Core 关闭 | 全局撤销并 owning drain；仅确有回收证据时记录 reaped=true；关闭期间结算不创建完成通知，避免重启后因停机取消另起自动轮。 |
| 存储故障 | runtime poison 同时撤销独立 JobService，静默作业也取消；存储不可用不伪造终态。 |
| 崩溃后恢复 | 活动记录转 interrupted/unknown/core_restarted、reaped=false；不补发完成通知、不重跑、不使用旧 PID，不恢复 permit。 |

start 注册、停止扫描和 drain 使用生命周期/会话围栏；持久 cancelling 不再 spawn。输出 writer 故障关闭接收并取消进程。后台令牌不随启动它的 Owner 自然结束而取消；真正命令超时、进程组所有权和回收由 ToolHost 管理。

WebUI 输出按 seq 对账，所有迟到结果和错误检查 session/epoch。桥接对 job.wait/job.cancel/session.stop 预留 40 秒，浏览器默认 45 秒，显式 timeout 优先；普通单请求桥接 30 秒，模型发现 155 秒。Core 串行执行 batch，期限逐项相加，最多 64 项；超时不自动重试。PTY/stdin 不在当前范围。

### 完成通知、去重与进程观察

自动提升已落库、但终态仍走原前台工具结果时，保留终态、输出和 `job.finished`，不再排入 `job_completion` 或另请求唤醒。Core 正常运行时，走后台路径的作业会将终态与不超过 4 KiB 的通知保存在同一个 SQLite 事务中；通知输入的来源为 `job_completion`，身份固定为 job ID。审计事件仍为 audit_only。提交后请求现有 Runtime 唤醒：空闲会话可开始一次有界运行，忙会话在下一个安全输入边界处理；纯 JOB 到达不抢占已冻结的请求。停止、预算、审批、问题、待核验、存储故障和关闭闸门照常生效。真人输入优先，纯 JOB 维持之前的 Team 只读边界，不获得真人或目标授权，并在后续步骤继续使用无人值守预算。

后台作业的未知效果也通知并请求唤醒，正文要求用 `job_read` 的 `inspect_process:true` 检查，而不是仅因这条后台通知新增待核验闸门。不能由此自动重跑、接管旧进程或按任意 PID 发送信号。进程观察只使用同一 Core 为自有子进程保留的可信只读引用，返回观察时间、范围及逐脚本的 alive/exited/unverifiable；没有引用、重启或失去所有权时明确无法确认。单个首领退出不证明整个进程组退出，历史 job 状态也不替代当前观察。Linux 最多保留 128 个只读引用；预算耗尽时不等待、不额外打开引用，而是返回无法确认，不影响原作业监督。

模型实际读到终态且主 `tool.result` 已提交后，才可撤回尚未注入、尚未消费的对应通知。运行中快照、等待超时、取消、失败、迟到证据和操作员只读 RPC 都不算确认；已经写入 user.message 或 request.snapshot 的通知不改写。恢复只修复已提交快照的消费状态与主回执证明的去重，不发送模型请求，也不对历史终态补通知。

<a id="questions"></a>

## 结构化提问

主 Agent 工具 `user_question`（canonical `user.question`）每次创建一个文本、单选或多选问题。question 最多 4096 UTF-8 字节；选择题 2..8 个不重复标签，每个最多 256 字节，Core 生成稳定选项 ID。timeout_seconds 为 1..3600，默认 300，并受 approval_timeout_seconds 上限约束。无默认答案，回答不授予审批权限。非交互会话立即返回 needs_input，不等候或默选。

| RPC | 参数与行为 |
| --- | --- |
| question.list | session_id，limit 1..200；只读对账。 |
| question.answer | session_id、question_id、operation_id、answer；答案为非空 text 或合法 option_ids，二者互斥；文本上限 8000 字节。 |
| question.cancel | session_id、question_id；仅 pending 转 cancelled，重复取消返回 already_closed。 |

首次有效回答返回 accepted/effective 和唯一 answer_id；同 operation/规范化答案幂等，同问题相同答案可返回 already_answered，不同答案或 operation 复用冲突。曾因创建竞态记 late 的相同 operation 可在同一问题仍有效时重新求值；关闭的问题不会复活。迟到、停止或 Owner/Run/Step 不匹配返回 accepted=false/late=true/effective=false，答案正文不持久化。

question_gate 串行化创建/安装、回答/取消、关闭与停止；等待不持全局锁，暂停 turn 活跃计时。deadline_utc 和单调 Instant 来自同一创建点。回答在取得 Store 锁后判定一次截止时间：排队跨过截止时间不能写入答案；已经接受的回答只核对等待者仍有效，不因随后跨过截止而失效。回答不写普通 inputs、不创建 permit、不 kick 新 run。pending 在重启时关闭为 interrupted；不重新等待或重放回答。

question.requested/answered/closed 是 control_evidence，进入 full bundle；验证 interactive、答案身份及工具调用关联，回放不调用 Provider/工具。WebUI 使用 Core 选项 ID、安全文本节点和稳定 operation；刷新/重连对账，旧 list 不能覆盖本地终态，切会话清空草稿。网络失败不自动重试；取消、超时和中断分别显示。

<a id="session-document-grants"></a>

## 同工作区单文档授权

在来源会话的「会话文档」中，操作者可选择一个已纳入运行的直接用户文档，填入同工作区另一活动会话的 ID 并授予只读下载。接收会话从「会话文档」准备下载；来源方和接收方均可撤销。排队、暂存、照片、工具成果及其他工作区不属于此功能。授权不复制或注入模型上下文，也不继承给成员和后台作业。

已认证的人工接入声明 `session.document_grant` 时，使用其 `.create`、`.list`、`.revoke`、`.read` RPC。Core 绑定来源会话、直接用户输入、已消费快照与单个文档 ID；不接受客户端提供的文件路径、自由资产引用或通配符。重复授予同一对会话同一个文档返回现有授权，每工作区至多 128 条。仍有效的授权跨登录和 Core 重启保留；任一端归档、删除或物理退役、工作区归档均删除授权，恢复不重建。

`.read` 只在接收会话下工作，每页最多 48 KiB，重查授权并验证原件。首次读提交一条仅审计的下载启动记录，后续页使用同一 `download_id` 且限同一登录客户；已撤销、跨会话或跨客户端的游标不能继续。撤回不能收回已交付字节。原附件的普通下载仍由所属会话使用；普通资产哈希接口不承认文档 Grant。若其他会话的无来源哈希下载碰巧命中同一文档摘要，也不会放行。离线备份保留当时有效的授权；恢复早于撤销的快照会恢复当时的授权状态。

<a id="budget"></a>

## 会话累计预算

计量范围为同一 session 生命周期内主模型、L2 摘要、自动审批、每次重试及成员请求。保留单 turn/成员上限；`runtime.cumulative.max_requests` 支持 1..10^9，max_tokens 支持 1..10^12，null/省略为不限。

每次请求读取同一限额/价格快照，在共享 Store 锁内耐久追加 budget.admitted 后才发送；并发成员不能重复消费余额。已准入请求计数不退还。Token 预留为规范化请求 JSON 字节数 + 输出上限；完整 usage 结算，组件不一致取较大值，真实超额保留并阻断后续准入。缺 usage、失败、取消和未结算请求保留预留；仅证明未发送时释放 Token 预留。

耗尽设置 budget_exhausted；调整限额后须显式恢复。reset_budget 不清累计账本，不撤销已发生效果。旧历史无可靠 usage/预留时保持未知：请求上限仍可用，启用 Token 上限则拒绝后续请求。恢复不重发，导出验证 budget.opened/admitted/settled 的唯一身份、顺序、预留和冻结配置。

prices 最多 64 个模型版本，含 selection、version、三位大写 currency、input_per_million、output_per_million 和可空 cached_input_per_million，单价有限且非负。价格在准入冻结，改价不重算历史；缺 usage/价格为 unknown，已知部分只列 subtotal，多币种分开。费用不参与硬限额，不预置市场价格。

`session.state.usage.cumulative` 返回准入/报告/计费用量、未知与未结算数、用途、余额、估算费用及结果事件引用。observed_wall_ms 为首个主 run/账本请求至最后结算的跨度，包含等待/闲置；不等于成员耗时之和。跨 session 项目预算、货币限额、自动后备和账单同步未实现。

<a id="automations"></a>

## 用户自动化

自动化绑定当前 workspace 中已有的 session，提交用户预先保存的任务正文。一次性任务使用 due_at，周期任务使用固定的 elapsed interval；与个人节点提醒独立。Core ready 后每秒检查到期项；客户端断开不撤销定义，Core 停机期间不执行。

| RPC | 参数与行为 |
| --- | --- |
| automation.list | session_id；返回该会话最多 32 个未删除定义。 |
| automation.save | id、session_id、expected_revision、title、prompt、due_at、interval_seconds、timezone、enabled；新建 revision=0，同 id 同初始定义重试返回现有定义，异参冲突；编辑全量替换并 CAS。 |
| automation.set_enabled | session_id、id、expected_revision、enabled；暂停/恢复下一次领取，不解除会话停止、预算或核验。已执行的一次性任务须编辑新的 due_at。 |
| automation.delete | session_id、id、expected_revision、confirm=true；删除为墓碑，保留输入、结果与历史，不取消已入队执行。 |
| automation.runs | session_id、id、offset（≤10000）、limit（1..100，默认 20）；按 created_at/id 倒序，返回持久结果和当前会话等待/控制状态。 |

DTO 拒绝未知字段。title 非空且≤256 UTF-8 字节，prompt 非空且≤16 KiB，slash 控制命令拒绝。due_at 为 1970..9999 的 RFC3339 时间，存储为 UTC 毫秒；interval_seconds 为 null 或 60..31536000。timezone 是≤64 字节的有界显示标签，不参与时间算数；WebUI 校验 IANA 时区并按保存时区显示，不支持的标签明确回退 UTC。周期是固定秒数，不承诺本地日历时间或夏令时墙钟重复。

每次领取在共享 Store 围栏内重查 definition revision/启用状态，原子写 occurrence、稳定 input/operation UUID、下一次 due_at。漏掉多个周期时只生成一条记录，下一次沿原周期推进到当前时间之后；同一会话已有未结束自动化或普通输入/运行时等待，扫描先排除持久 busy 项，避免前面的忙会话阻塞其他任务。仅修改名称、正文或显示时区保留领取进度；只有明确修改 due_at/interval 才重新安排时间，不能因普通编辑重复执行已领取的一次性任务。

暂停、删除和领取经同一 Store 锁串行。领取先提交时，该次输入继续有效；暂停/删除先提交时不新增输入。已入队或执行中的工作使用会话停止控制，不能把“暂停定时器”解释成已取消外部效果。

调度输入走普通 Runtime、用户消息冻结、请求/工具准入和累计账本；不创建 Grant、不分享客户端 global Grant、不自动批准 Manual、不重置预算。缺模型/凭据、会话停止/归档、预算或核验阻塞时记录 needs_attention 并暂停定义。人工提问/审批仍在原会话处理；非交互自动化的 needs_input 立即停止，普通非交互会话维持既有提问契约。

结果状态为 queued/running/completed/needs_attention。queued 只证明持久入队，completed 只证明关联 run 已结束，不承诺任务质量、独立后台作业成功或全部业务目标达成。结果提供 input_id/run_id，正文和工具证据在原会话中。未获回答的问题、人工拒绝和失败运行需要处理，暂停后续调度；先持久化会话停止，再写失败终态，关闭这两次写入之间的崩溃重试窗口。

恢复时，未开始的 queued 输入保留同一身份；已绑定 run 的记录按持久 run/问题/审批对账。已完成 run 可收尾结果，未确认完成的转 needs_attention 并停止，不重新发送模型或恢复旧执行权。用户检查后可显式恢复会话/重新安排任务，旧失败结果不改写成成功。每次调度工作计入 Runtime drain，睡眠只持有 Weak 引用，不延长实例生命周期。

存储 schema 20 保留定义和 occurrence；停机备份同步支持，删除定义不抹除执行证据。单数据库最多 1024 条定义（含墓碑）、每会话 32 个可见定义、每定义 4096 条结果；历史达到上限暂停并显示 history_limit，物理 GC 由 todo 的生命周期工作跟踪。会话 full export 包含普通输入、冻结请求和执行证据；定义、启用状态和调度恢复权仅属数据库备份，不通过会话包恢复。

WebUI 在会话工具“自动化”页提供创建/编辑/暂停/恢复/删除和分页结果。读取、刷新和重连对账由用户显式触发；不自动重试变更。保存错误须先重读再继续，所有异步响应校验 session/epoch/request/定义身份，结果切换或能力撤销使旧响应失效。参考工程仅用于理解持久执行身份、到期合并和人工处理边界，代码独立实现。

## 验证

执行命令和测试文件映射见[开发指南](../development.md#verification)。重点覆盖停止/存储故障回收、问题截止与迟到、并发预算、旧记录恢复、冻结回放、导出、桌面/窄屏及跨会话异步状态；当前实测汇总见[验证基线](validation.md)。
