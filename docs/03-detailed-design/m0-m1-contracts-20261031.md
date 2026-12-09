<a id="top"></a>

# M0/M1 核心契约：持久化、执行与恢复

| 项目 | 内容 |
| --- | --- |
| 文档状态 | v0.8 核心机制设计；伪接口表达职责，不作为当前源码签名。 |
| 基线 | [需求规格 v0.35](<../02-system-specification/spec-20261031.md>)；固定Rust 1.95.0 / edition 2024 |
| 配套 | [总体设计](<design-20261031.md>) · [上下文治理](<context-governance-20261031.md>) · [验证计划](<development.md#verification>) |
| 决策状态 | 行为遵守现行需求；本文件机制由[ADR-064](<decision-records.md#adr-064>)记录为提议，不自动接受ADR-057～061 |
| 当前实现 | M0/M1 已有实现。具体接线见[运行契约](m1-contract.md)，测试范围见[当前状态](../01-functional-requirements/todo.md#status)。早期骨架/探针记录只保留历史意义。 |

本文把三类重点——持久化/恢复、停止/执行权、文件安全——收敛为可逐项实施的契约。SQLite不是全部历史真源，JSONL也不是全业务数据库；命令和插件不因这些接口成为权限沙箱。M5等待/团队、M4完整Grant仅保留接缝，不成为M1出口的全部前置条件。

阅读顺序：先看 Journal 如何确认提交，再看调用如何结算；随后核对准入、停止和文件发布边界，最后检查接入与验收。核心链路是：**持久化请求依据 → 实际执行前准入 → 执行 → 唯一主结果 → 故障对账**。

<a id="interface-map"></a>

## 1. 最小模块与权限方向

| 端口草案 | 所有者 | 主要输入/输出 | 禁止职责 |
| --- | --- | --- | --- |
| Journal.create/open/append/status/reconcile | 每会话单写者 | EventDraft、event_id、DurableReceipt或不确定结果 | 不执行工具，不以SQLite缓存覆盖历史 |
| recover_unsettled_calls | 恢复器＋Journal投影 | 已提交assistant调用全集减主响应 | 不能只扫意图/工具表；不能重跑效果 |
| settle_once | 每调用唯一结算仲裁者 | call_id、candidate→主响应/迟到证据/待对账 | 不因不同event_id生成两个主响应 |
| AdmissionCoordinator.claim_and_start | 本进程短期准入协调 | 冻结计划＋持久门槛＋当前控制→StartedCall | 不能仅排队后在协调域外自行spawn |
| request_stop / revoke_owner / revoke_grant | 控制服务 | 模式、step、generation、作用域 | 不把历史Grant审计恢复为有效授权 |
| WorkspaceAccess.validate/read_snapshot/prepare_write/commit | 文件后端＋同目标提交协调 | 受控根、ReadSnapshot、PreparedWrite、StartedCall | 校验/准备不得提前创建、截断或替换用户目标 |
| ContextProjector / ContinuationGuard | 纯投影＋协议适配器 | 冻结输入及保护契约→ValidatedRequest | 不读当前值冒充历史，不越过推理保护 |

锁/协调只保护短期准入或特定文件提交，不覆盖整个模型/工具执行。不得持SQLite事务等待网络、人工、Journal sync或进程结束；全局准入元数据锁内也不得做磁盘/网络await。不同Agent和不同文件仍可执行。

<a id="journal"></a>

## 2. Journal提交、失败与取消

### 2.1 事件与回执

EventDraft候选字段：schema_version、event_id、session_id、agent_id、type、impact、payload、created_at。seq由会话单写者分配；API中用十进制字符串，不能让调用者指定或按墙钟排序。相同event_id必须绑定相同语义内容摘要。

~~~text
append(event_id, draft) ->
    Committed { event_id, seq, content_digest, durability_receipt }
  | RejectedBeforeWrite { code }
  | Indeterminate { event_id, reconcile_required }

status(event_id) -> Committed | AbsentAtVerifiedBoundary | Indeterminate | Conflict
reconcile() -> Ready { verified_boundary } | Quarantined { diagnostic_ref }
~~~

- RejectedBeforeWrite只用于可以证明未开始写入的参数、容量/队列拒绝等情形。
- 短写、写入后的I/O失败、文件/目录sync失败、ACK丢失不能统称“未提交”。同ID已存在也不证明过了持久屏障。
- 调用方取消/drop等待不取消writer对已受理追加的结算责任；writer继续取得确定结果或进入不确定状态。调用方须以同event_id查询/重试，不能创建新ID蒙混过关。
- Committed只在完整记录、相关资产和必要屏障成功后返回。缓存回执只能在当前writer已验证其持久边界后复用。

### 2.2 创建与追加屏障

首次创建data/session目录和日志时，安全创建→完整首记录→文件flush/sync→必要父目录链sync。create barrier完成之前，不返回首次Committed、不调用模型、不派发工具。平台不支持/失败且没有已验证等效语义时显式阻断。

已有日志追加：编码完整行→有界写入→flush/sync→更新已验证高水位→返回回执→再更新SQLite索引。新目录项、重命名发布、隔离副本也需要对应发布门槛；文件sync不自动证明目录项持久。

### 2.3 Writer状态机

| 状态 | 允许动作 | 转换与保证 |
| --- | --- | --- |
| Opening | 校验schema、尾部、创建屏障、重建ID/seq索引 | 验证完成才Ready |
| Ready | 接纳有界追加，串行处理 | 成功保持Ready；任何可能部分写入转NeedsReconcile |
| NeedsReconcile | 查询不确定状态、停止新追加及依赖派发、对账 | 不允许把下一行追加到撕裂尾；对账成功再Ready |
| Quarantined | 只读诊断/受控恢复 | 中段损坏、冲突ID/seq或不能理解执行证据，不猜测修好 |
| Closing | 提交已受理项或明确不确定后结束 | 停接新项，不丢失已受理工作状态 |

对账在单写者隔离下读取磁盘，保留已ACK的可信前缀。仅允许修复最后未闭合尾字节，先保留诊断副本；完整坏行或已确认前缀损坏不得直接截断。完整但未确认的记录可在校验其身份、内容、顺序并补必要sync后成为Committed；仍不确定则隔离。不能因为status=Absent缓存就允许重复写入。

同一事件的重新确认不是重新执行它描述的操作。dispatch_ready只证明可能已执行，不会因被补sync、outbox重新发布或回放而触发工具。

### 2.4 最小故障门槛 J-01～J-04

| 编号 | 注入点 | 断言 |
| --- | --- | --- |
| J-01 | 新建文件/目录的每个sync前后，首次许可之后 | 已确认日志可按路径恢复；屏障失败没有模型/工具派发 |
| J-02 | 短写、ENOSPC、flush/file-sync/dir-sync失败，再提交第二事件 | writer先对账或隔离，不把撕裂尾拼成中段损坏 |
| J-03 | 调用者drop、sync成功ACK丢失、同ID重试 | 唯一事件/seq与内容，查询可判定或明确不确定，不因drop丢结算责任 |
| J-04 | 同ID异参、重复seq、高schema、中段损坏 | 显式冲突/隔离，不覆盖、不跳坏行推断未执行 |

这些场景要求真实 Journal 故障测试；早期 P-01/P-02 标准库模型不能代替状态机、真实 kill 或断电验证。当前覆盖范围见状态与待办。

<a id="calls"></a>

## 3. 调用全集、结算槽与恢复顺序

### 3.1 assistant提交即固化调用清单

完整Provider响应通过聚合/续接校验后，assistant/message同时保存call manifest：每项本地tool_call_id、provider_call_id、ordinal、工具名、原始参数引用及所属step。一个上游ID不假定跨响应全局唯一，本地ID不随重启重建。

模型可见最终assistant与清单属于同一日志提交；不得先确认assistant、再另行生成其本地配对身份。清单不代表执行意图，更不代表已派发。

~~~text
all_calls = committed_assistant_manifests(session, agent)
unsettled = all_calls - committed_primary_results
~~~

恢复以此集合为起点，不仅扫描tool/call意图或SQLite工具表。assistant已提交但首意图尚未写、A结果已写而B意图未写，都必须为未配对项补合法结果。

### 3.2 原子主响应槽

D：每个本地call_id在Journal/结算服务中拥有唯一primary-result槽；主响应event_id由该槽稳定登记。timeout、取消、真实回调、恢复器都调用settle_once，不能各自生成独立event_id后直接append tool/result。

| 槽状态 | 处理 |
| --- | --- |
| Empty | 结算仲裁者先合并已到达可信证据，再选择候选并转Settling |
| Settling(candidate,event_id) | 竞争者等待/登记附加证据；禁止补第二主响应 |
| Committed(primary_ref) | 返回同一主响应；后到真实结果只追加verification/evidence |
| Indeterminate(event_id) | 先向Journal对账，不能回到Empty让另一候选占槽 |

只有可以证明RejectedBeforeWrite且槽未提交时才可在同一仲裁域重新选择；已有outcome_unknown主响应不会因为迟到成功而被改写。恢复从日志重建槽，SQLite缓存只校对；发现两个历史主响应须隔离，不能任取一个冒充合法历史。

### 3.3 恢复分类

| 持久事实 | 行为 |
| --- | --- |
| assistant有调用、尚无意图/许可 | 在完整日志与派发门槛可证明未开始时，interrupted一次；不派发 |
| 有意图、无许可 | 同上；证据不完整/矛盾不能推断未执行 |
| 有许可、无确定结果 | unknown；未知非幂等效果先核验 |
| 确定真实结果已提交 | 沿用结果并修缓存；确定失败也可能已有部分效果 |
| 已有unknown主响应 | 保留效果保护，后续仅追加核验证据 |
| durable_wait尚未闭合（M5） | 已有结果优先；专用等待对账先于普通补响应 |

顺序：Journal先恢复到可理解边界→业务/outbox/索引对账→失效执行权隔离→调用全集及已有结果→durable_wait专用处理→其余未配对项settle_once→turn收尾→受控唤醒。恢复器不能把崩溃视为模型自然结束，不能运行模型/工具来“补全”证据。

### 3.4 最小故障门槛 R-01～R-03

- R-01：assistant提交后首意图前、A完成后B意图前、补响应中间崩溃；重复恢复后每项只有一个主响应，已发生效果不增加。
- R-02：真实完成和timeout/cancel同时到达的双向次序，以及主响应sync/ACK各切点；胜出者唯一，迟到证据不能改旧请求。
- R-03：unknown合成结果存在后多次重启，再得到核验；始终保留保护至核验成立，不重跑、不重复响应。

<a id="admission"></a>

## 4. 准入、单次Permit与真正副作用边界

### 4.1 两阶段准备与短期准入

1. 固定ValidatedPlan，完成硬校验、审批与意图；在不持准入元数据锁/SQLite事务时提交dispatch_ready，取得持久回执。
2. 进入短期AdmissionCoordinator，重新核查当前process_epoch、owner_generation、step/stop_mode、预算、工具可见性与有效权限；将单次Permit原子转换为StartedCall并实际启动已登记执行器/handle。
3. 若停止/撤权在持久化等待期间胜出，第二步拒绝。可以证明未实际开始时追加拒绝/未开始证据并按规则收尾；若随后崩溃只留下许可，则保守unknown，不猜测无效果。

Permit候选字段：permit_id、call_id、operation_id、plan_digest、process_epoch、owner_generation、step_id、审批引用、必要授权generation、期限。它是进程内一次性资格，不因日志、快照、缓存命中或重启重新生效。

execute若只是排队，不得返回Started。最终实际spawn/文件提交/外部调用前必须再次进入准入域，不能持旧Permit在队列末端自行开始。相同Permit重复消费必拒绝。工具结果去重命中也仍需校验当前读取权限，不能把业务幂等缓存当授权缓存。

### 4.2 控制与授权的线性化

D：短期准入协调器共同维护可见的控制/权限generation；不在其锁内做sync/网络await。Workspace admission与活动票据按固定顺序协调，避免归档看到空闲后又有新执行进入。

- stop/owner撤销先在准入域设置保守阻断/更新中的状态，再在锁外持久化必须持久的控制事实；提交失败或结果不明保持阻断，不返回“已持久停止”成功。确定边界模式后才恢复当前step允许的有限资格。
- M4 Grant只在内存生效：revoke在同一准入顺序中取消有效授权并增加generation，再记录审计；审计失败不能恢复Grant。撤销先线性化则新调用不启动，StartedCall先线性化则属于进行中。
- Grant撤销不自动取消已派发、参数未变的调用；立即取消/owner失效另按控制语义处理。默认step边界停止也不等于Grant撤销。
- 冻结的schema、审批或协议前缀不冻结执行权限。尚未派发的越权/已禁用工具拒绝；新请求不能为了保持旧schema而继续暴露已不可见工具。若协议保护无法合规切换，则阻断请求并给出原因。

### 4.3 批量脚本与内部子操作

一个脚本批次仍是一个tool_call_id，整批先校验/审批，一次根准入建立StartedCall，不能用子命令数增加失败计数。每个子项有稳定ordinal/内部operation引用及开始/结果证据，按顺序且至多启动一次。

已经开始的调用可按原Grant批准的**同一冻结计划**有界完成；其余独立工具调用必须检查最新Grant。批次内部启动下一子项仍核查owner、立即取消、预算和批次失败状态，不能借StartedCall越过这些约束或追加新命令。根Permit不重复消费；内部启动由已登记执行器在同一受控准入机制下推进，而非逃到任意后台队列。

文件校验/prepare阶段不得创建、截断、替换用户目标，也不得先读取未授权内容。纯计算或Harness私有、无业务效果的暂存须与工作区写入区分；工作区临时文件创建、最终发布和外部进程启动都在有效准入之后。

### 4.4 验证门槛 A-01～A-03

- A-01（M1）：许可sync等待、最后复核、执行器排队、真实启动之间插入stop/owner失效；一次Permit、真实效果计数和已开始状态一致。
- A-02（M1）：prepare阶段检查无目标创建/截断，参数变化必须重新校验/审批；批次中途停止/失败不重复已完成子项。
- A-03（M4）：Grant撤销与实际准入的双向竞争；撤销先到的新调用不启动，已有调用按原范围完成，不把该矩阵提前算作M1已交付。

<a id="model-send"></a>

### 4.5 所有模型请求的最终发送准入

工具准入不能代替模型发送准入。所有模型请求（主step、其传输重试、自动审批、L2、ProgressSummary，以及独立显式连接测试）都要有ModelOperationContext，说明目的、所属Agent或用户操作、request/attempt身份、冻结快照、控制/权限代际、预算和当前可见schema。

~~~text
ModelAdmission.claim_and_send(DurableSnapshot, AttemptContext, ReadyTransport)
    -> StartedModelRequest { attempt_id, controlled_handle }
     | NotSent { reason, snapshot_ref }
~~~

1. 内容校验、快照/资产持久化在准入锁外完成；准备成功或排队不等于发送。
2. 真正获得执行机会的传输worker在发送入口重新进入与stop/owner/权限变更相同的准入顺序，核对当前条件、登记受控handle并启动本次尝试；不能预先拿旧许可、等应用队列排完后无检查发送。
3. 准入线性化点是已就绪worker进入受控发送操作，不是网络成功/服务端收到的证明；全局元数据锁不等待DNS/HTTP/响应流。停止在该点前胜出则NotSent；该点后胜出则属进行中请求，尝试取消并按实际证据记录，不能保证服务端完全未接收。
4. 每次传输重试也重新准入；适配器/HTTP客户端不得用隐藏自动重发绕过这一检查。冻结请求内容/时钟不因拒绝发送被回改；需要新配置/新投影时显式创建合法的新请求，而非篡改旧快照。
5. 主step与必要审批在默认边界停止下仅可使用该step的有界完成资格；立即取消禁止尚未发送的请求。压缩/进度摘要是独立辅助目的，停止/预算阻断后不得新起或重试“最后一份摘要”。独立用户连接测试有自己的明确授权/预算上下文，不因此复活暂停的Agent。
6. 记录prepared/not_sent/send_started/finished或unknown等尝试事实；缺少send_started审计不证明没有发送，崩溃时保守对账。NotSent必须有当前执行者拒绝启动的确定证据，不能从旧缓存推断。

本门槛校验当前模型操作所需权限和当前schema可见性，不追溯改写过去已合法完成的读取或模型历史，也不把冻结快照当作权限凭据。

**A-04门槛**：首发/重试/审批请求在快照sync之后与队列末端的双向stop/owner/可见性竞争；M3补L2/进度摘要。断言停止先到的实际发送计数为0、无未授权schema外发；发送先到按可取消流处理，不改旧快照。分别测试默认边界、立即取消和预算阻断；这不是已运行的测试。

<a id="stop"></a>

## 5. 两级停止的状态与判定表

持久控制至少记录stop_mode=step_boundary/immediate、stop_after_step_id、reason、operation_id和revision。当前step资格还需要当前进程真实执行登记；磁盘step/start本身不证明执行仍在。

| 停止到达位置 | 默认step边界停止 | 立即取消 |
| --- | --- | --- |
| 尚无当前step | 不开始新step | 同左 |
| 当前step已开始、请求准备/流式中 | 当前step在其他闸门允许下有界完成；不开始下一step | 阻止尚未发送请求或中断流；半截输出不是可执行最终消息 |
| 当前step等待审批 | 仍需有效批准及截止时限，不能把停止当批准；随后完成本step或合成收尾 | 未开始调用不派发；审批迟到不能复活资格 |
| 当前step工具A进行中，B尚未派发 | A/B依既有顺序和闸门有界完成；脚本自身遇错停后续规则不变 | 尝试取消A；B不派发，按证据补响应 |
| 正在await（M5） | 只允许原等待解决并收尾，不启动下一模型请求 | 按专用等待规则收尾；不取消其他成员的独立运行 |
| 重启后只剩停止记录/旧Permit | 不恢复有限执行资格；先按证据对账，运行需用户恢复 | 同左，unknown保护不清除 |

can_start_step与can_wake遇用户停止均为false；can_dispatch_current_step仅能在原进程当前stop_after_step_id、有效owner及全部其他闸门下成立。预算、未知效果核验、权限硬拒绝、工作区禁用始终独立优先。模式从边界升级到立即后不能再降回“完成B”而不经显式恢复流程。

S-01门槛：上述每行分别验证默认/立即、重复停止、模式升级、审批拒绝/超时、预算耗尽以及重启；检查工具配对、效果计数、无额外step和无自动唤醒。

<a id="files"></a>

## 6. 文件读取、准备与条件发布

### 6.1 路径安全和条件写是两种性质

路径安全要求解析后的访问保持在允许根，拒绝设备/FIFO/逃逸；候选为经审查的目录能力/句柄后端，不能canonicalize后重新按原字符串open。条件写要求不静默覆盖本协调域内的新版本；安全句柄和普通rename本身都不提供按内容CAS。

~~~text
read_snapshot(AuthorizedRead) ->
    ReadSnapshot { root_ref, parent_identity, entry_identity, content_digest, content_ref }
prepare_write(ReadSnapshot | Absent, proposed_content) -> PreparedWrite
commit(PreparedWrite, ExpectedVersion | Absent, StartedCall) ->
    Applied { new_snapshot, evidence_ref }
  | Conflict { current_metadata }
  | RejectedBeforePublication { code }
  | OutcomeUnknown { verification_ref }
~~~

read_snapshot本身是受控读取，不能以“准备”为由先泄漏未授权内容。PreparedWrite固定目标、内容、预期版本及计划摘要；与审批绑定，不能事后换路径或字节。

### 6.2 Harness内同目标提交协调

- 同一真实父目录/目录项及已识别的文件别名进入共同协调域；不只按未经解析的路径字符串加锁。身份无法可靠判断时保守拒绝该模式或串行化，不假装别名不存在。
- 最终版本复核→发布在同一目标提交协调范围内；第二个Harness写者必须看到前者已发布的新状态并返回Conflict，不能先共同读旧digest再相互覆盖。
- 新建用no-clobber语义或经验证等效机制，不是“先exists检查再普通rename”。覆盖写在已验证父句柄中进行，发布前仍验证目标身份/预期版本。
- 发布前完成内容/大小/格式校验；临时文件sync→发布→必要目录sync→结果证据持久化。发布后sync/ACK失败不宣称未修改，使用OutcomeUnknown并核验。
- 同一operation重试先读取已确定结果/证据；不能把Conflict或未知结果自动转换为强制覆盖。

### 6.3 非合作外部写者的边界

命令、插件或外部编辑器可能绕过Harness文件提交协调。普通POSIX rename不是“若内容digest仍相同才替换”的原子操作；先check再rename不能彻底消除外部编辑器竞争。此处不承诺容器/全OS文件锁或自动约束shell。

文件后端必须报告condition_scope=coordinated_harness_writers等实际保证范围。已观测到外部变更则冲突拒绝；若调用所要求的安全模式必须覆盖非合作写者而平台无可验证原语，则明确unsupported/拒绝该模式，不降成“尽力CAS”。需要更强保证时另评审平台机制和用户取舍，不能偷偷扩大M1沙箱承诺。

### 6.4 F-01～F-04门槛

| 编号 | 输入/竞争 | 断言 |
| --- | --- | --- |
| F-01 | symlink/父目录替换、绝对/..、设备/FIFO、目标换身份 | 越界无访问/写效果，拒绝原因可诊断；末级O_NOFOLLOW不能单独代表全部安全 |
| F-02 | 两个Harness写者在最终复核/发布交错，含路径别名 | 一个成功后另一个Conflict，不覆盖受协调的新版本 |
| F-03 | 两个新建者竞争同名目标 | no-clobber，不能后者覆盖前者 |
| F-04 | 临时写失败、发布后sync/ACK失败、重复恢复 | 确定未提交才保原件结论；不明提交unknown，不自动重写 |

Linux x64-musl优先；Windows x64/MSVC、OpenHarmony ARM64-musl及定制rustc按[三目标矩阵](<../02-system-specification/platform-matrix-20261031.md>)单列验证。具体crate/内核/文件系统/权限语义未由target识别证明。P-06只证明朴素路径算法有反例，不能证明这里的替代实现正确。

<a id="api"></a>

## 7. M0/M1可信接入插件与业务API接缝

所有外部接入和认证由允许加载的可信插件负责；核心不直接监听HTTP/WS，不生成/校验/输出接入验证码。接入插件通过内部stdio桥登记逻辑客户，再转交通用业务envelope；核心依实际插件实例关联上下文并执行业务规则，不要求第二次身份校验。

| 接缝/草案方法 | 作用 | 约束 |
| --- | --- | --- |
| 内部client-open/client-close | 核心逻辑客户登记、关联与回收 | 默认4、至少1；同界面HTTP/WS共计1，重复登记幂等，插件退出清其占用 |
| 内部forward-request/reply/event | 可信插件转交请求、路由响应与事件 | 外部请求id、桥标签、ClientRef分开；普通业务内容不能伪装管理帧 |
| session.create/submit/stop/resume/events | 同一业务入口，载体无关 | operation_id/参数摘要/当前业务权限、停止与恢复规则不变 |
| 审批/资源/状态等既有业务方法 | 用户业务操作及查询 | 不携接入凭据或承载对象作为必需业务参数，资源按引用获取 |

HTTP/WS或SSH登录方法属于插件私有接入协议，旧auth.verify/auth.ws_handshake从核心方法表移出。客户端槽不是本稿前面的工具/模型真实执行Permit，后者的业务安全契约完整保留。

D：核心用小的进程内登记表共享max_clients=4；插件管理自己的认证态与物理连接归组。HTTP短连接/单个WS关闭不机械释放整个客户，退出/超时/插件退出应有界回收，正常1个名额可完成一界面的完整操作。请求/队列仍有基本限额，不恢复旧RPC调用数默认8的定义。

Linux 默认唯一预置 Rust WebUI 绑定 127.0.0.1，插件自己验证配置Token，核心不输出秘密；未显式 command 只发现 WebUI，缺失/不可执行明确失败，不回退其他 UI；[D-26](<../02-system-specification/spec-20261031.md#d-26>)、[D-27](<../02-system-specification/spec-20261031.md#d-27>)、[D-29](<../02-system-specification/spec-20261031.md#d-29>)、[D-30](<../02-system-specification/spec-20261031.md#d-30>)按当期切片验证；D-28仍M7/P2。本节给出设计验收条件；已运行的插件与网络测试见实施进度，接入实现差异见[协议说明](../04-plugin-api/api-transports-20261031.md#implementation-differences)。

首次必需接入插件未ready时按[ADR-075](<decision-records.md#adr-075>)非零退出：只完成必要存储对账/退出收尾，不派发自动模型/工具业务。首次ready不要求已有客户；初始化完成后的掉线不撤销已接纳业务。该门槛是本地启动阶段，不替代工具/模型真实执行Permit。

<a id="gates"></a>

## 8. 验证关口与交付顺序

下表列出核心契约的验证条件，适用于初次实现和后续回归；当前完成范围见[状态与待办](../01-functional-requirements/todo.md#status)。

| 关口 | 前置/所需实现 | 最低证据 |
| --- | --- | --- |
| G0 构建基准 | Rust1.95及固定候选依赖/features/notices，显式目标配置 | 按指定 Rust 工具链构建、运行测试与 lint；各目标按 PT 矩阵取证 |
| G1 插件接入 | 可信插件/内部桥/逻辑客户登记 | 核心无直接HTTP/WS与验证码；正式 WebUI Token/127.0.0.1、唯一预置入口、默认4/最小1、同UI不双计，D-26、D-27、D-29、D-30的M0/M1切片（D-28仍M7/P2） |
| G2 Journal屏障 | create/append/status/reconcile真实文件后端 | J-01～04，既有与新建日志分别故障注入 |
| G3 恢复与结算 | call manifest、settle_once、索引/业务outbox | R-01～03和D-01～03/10，重复恢复无重复效果/响应 |
| G4 准入与停止 | 当前owner登记、一次Permit、模型发送准入、停止模式 | A-01/02/04、S-01；M3补辅助模型请求，M4补A-03 |
| G5 文件后端 | 受控句柄、同目标协调、no-clobber、发布证据 | F-01～04；明确不承诺外部写者全局CAS |
| G6 协议续接 | 当期Chat adapter与ContinuationGuard | D-21～24适用部分、golden/模拟服务器；真实Provider另需授权 |
| G7 WebUI/导出 | 安全渲染、断线恢复、manifest/强引用 | D-17及D-11基础引用，浏览器无自动外发 |

顺序建议：M0存储/接入/配置骨架→M1纯投影与协议fixture→Journal/调用结算/准入→文件与命令→审批/UI/导出→隔离端到端→用户授权的真实S1。不得先开放真实副作用、以后再补持久门槛；也不要求先实现M4/M5业务。

实现前必须把本文件伪接口落实为编译可用的最小模块测试；文件系统、Provider、浏览器、定制平台与性能证据分别记录。静态检查确认编号/链接/基线，不证明本文件的状态机在并发和崩溃下已经正确。
