# 运行契约与实现接线

本文供接口调用、排障和测试定位使用，覆盖 M1 基础及后续已落地切片。架构与完整目标见[总体设计](design-20261031.md)和[主需求](../02-system-specification/spec-20261031.md)；当前完成情况及测试证据见[验证基线](../02-system-specification/validation.md)。

阅读主线是：输入持久化 → 冻结请求 → 模型/工具准入 → 结果结算 → 回放与恢复。配置、KB、团队和个人计划分别在后半部展开。

| 查阅目的 | 入口 |
| --- | --- |
| 存储、停止与请求 | [持久边界](#storage)、[运行协调](#runtime)、[请求回放](#replay) |
| 工具和人工控制 | [工具审批](#tools)、[核验与生命周期](#control) |
| 配置与插件 | [配置](#settings)、[显式重启](#plugin-restart) |
| KB 与团队 | [KB 接线](#kb-current)、[团队接线](#team-current)、[点对点消息与定向等待](#team-p2p) |
| 个人计划、导出、方法组 | [计划与续行](#plan-current)、[导出](#exports)、[方法索引](#api-groups) |
| 累计预算与费用估算 | [H-14 会话账本](sessions.md#budget)：跨续行/成员、冻结价格、未知用量、恢复与导出 |

本文只描述当前运行行为；历史迁移和验收过程通过 Git 查阅。可用能力以运行实例返回的 capability 和就绪状态为准。

<a id="storage"></a>

## 持久边界

- SQLite 当前 schema 为 36；业务输入、控制、运行、审批、问题、作业、自动化、核验、团队消息投递/停止唤醒证据及工作区生命周期在 SQLite。迁移保留旧记录与身份并拒绝更高版本；精确 DDL 见 [storage/open.rs](../../src/storage/open.rs) 和[身份迁移](../../src/storage/workspace_identity.rs)。事件 JSONL schema 为 2，旧 v1 创建记录只读兼容，不改写历史；未知 kind/impact 拒绝。
- 每会话使用 events.jsonl。Storage 提供追加三态（committed/rejected-before-write/indeterminate）、已验证 event 查询、不可变内容寻址资产和单实例锁。Schema/异常处理以 [storage.rs](<../../src/storage.rs>) 与 [journal.rs](<../../src/journal.rs>) 为准。
- 输入入队是 SQLite 业务事实，不等于已经进入模型。实际请求前先记录 user.message、冻结 system/tools/provider profile/step_clock 及输入事件引用，持久化 request.snapshot 与必需资产，再允许本次模型发送。完整结果持久化时同时保存所有工具调用及固定主响应 event_id；每个调用只能有一个主结果，迟到事实追加证据。
- 控制快照使用 revision CAS；确定结果、拒写和不确定结果分开处理；未确认写入 fail closed；迁移拒绝高于支持的 schema 版本。

<a id="asset-retention"></a>

### 资产保留与停机清理

Linux 提供显式离线入口 `--asset-gc DATA_DIR`，返回版本 1 的保留盘点和 `plan_id`；追加 `--asset-gc-apply PLAN_SHA256` 才执行清理。入口在加载配置前返回，不启动 Runtime、插件或 Provider；预览和执行都必须持有现有 `instance.lock`，Core 运行时拒绝。SQLite 以只读连接打开，接受 schema 20～36，不迁移、不修复 journal、不创建 workspace，也不要求旧 workspace 路径仍存在。命令和回归入口见[开发指南](development.md#asset-maintenance)。

盘点以全部 workspace、会话 journal 和 SQLite 业务记录为依据。active、archived、deleted 会话均保留历史；现有 Delete 是可恢复标记，归档和导出也不释放引用。回放依赖复用导出验证，包含冻结请求、压缩计划、进度摘要、指令和工具产物；团队工具、后台作业及尚未消费的输入另计。嵌套 JSON、文本摘要提及和恢复残片（含截断内容中的 Unicode 转义）中的现有资产采用保守保留，可能多留对象，不把提及当作读取权限。共享只影响字节保留，不创建 Grant。

默认保留现有的可选请求诊断副本。显式传入 `--asset-gc-debug-before RFC3339` 才启用诊断到期策略，执行时须重复相同时间；截止时间规范化为 UTC，拒绝未来时间、闰秒或无时区日期。只有请求记录时间和资产文件修改时间均严格早于截止时间，且全部请求能从必需证据精确重建，才解除该条 `request_body_asset` 引用。相同字节的近期使用、其他必需依赖、数据库/普通字段提及、恢复残片及传递资产引用继续保留对象。扫描只排除已验证诊断字段及与它相等的请求摘要，原始 journal 不改写，其他字段不按摘要整体排除。

报告按 workspace 和 SHA-256 列出资产、字节数、文件身份和 `retained_by`，汇总保留/可回收数量与字节。`debug_before` 为截止时间或 null，`missing_optional_debug` 列出已经缺失的可选副本；可选副本缺失不阻断其他完整证据的盘点，存在但损坏/长度不符的对象仍拒绝。只有没有保留来源的对象进入候选。计划摘要绑定策略、数据库内容与结构、原始已验证 journal、资产清单和文件身份；执行时重新盘点，策略或源状态变化均要求新预览。未知目录、残留 pending 资产、不完整或损坏历史、缺少必需资产、链接/特殊文件、校验不符或超限均在删除前拒绝。

工具输出和大结果落盘后属于持久证据，不因年龄或名称被当作临时文件。导出服务的副本使用独立私有缓存和 `exports.ttl_seconds`（默认 3600 秒，范围 1～604800 秒），到期或重启后失效；该 TTL 不作用于源 journal、共享资产或完整备份。

一次盘点最多处理 10000 个资产，单资产至多 16 MiB，原始扫描累计至多 512 MiB；数据库、引用图和历史验证也有独立上限，缺失可选副本清单至多 10000 项。超限不做部分删除。预览不创建清理审计或改写业务记录；SQLite 可能维护自身的 WAL 共享内存文件。停机期间数据目录应只由持锁的维护程序使用。

清理先在私有 `maintenance/asset-gc/<operation_id>/intent.json` 持久保存计划，再逐项复核内容并通过绑定的目录句柄删除，目录同步后写 `removed.jsonl`；全部完成才写 `completed.json`。中断不回滚已删除的候选，也不把意图当作成功；后续预览用 `unfinished_sweeps` 提示缺少有效完成记录的操作，重新扫描当前事实后可显式清理剩余候选。审计文件保留，维护程序不重放工具、模型或会话运行。schema 23 起存在未完成的会话释放时，先拒绝资产盘点/清理，待显式完成剩余文件处理后再生成新 GC 计划。

附加根图片按类型化历史引用单独保留和清理，私有文件纳入[停机备份](kb-reuse.md#offline-backup)。含私有图片的会话释放必须以完整备份作为保存证明，元数据 ZIP 不能代替。受影响历史的在线完整 ZIP 导出拒绝，公开回放需要当前授权，详见[附加根图片](workspace-tools.md#attached-root-images)。

<a id="session-retention"></a>

### 会话保留核验与显式释放

Linux 提供停机入口 `--session-retention DATA_DIR --session-id UUID`，证据可选 `--record-archive FULL_RECORD_ZIP` 或 `--full-backup BACKUP_DIR`，两者互斥。不带 apply 时只读；入口在加载配置前返回，不启动服务、模型或插件。必须取得现有实例锁；[持久操作或业务审计尚未完成](<../../src/storage/retention.rs#L327-L336>)时拒绝核验，不在这里修复。成员运行等已持久化但未结清的执行记录可以读到，报告会把它们列为阻断项。原项目目录可以不存在。schema 22 保留单会话只读核验；schema 23 增加释放计划、会话组和持久回执，升级须经正常 Core 启动，离线入口不迁移。命令和测试见[开发指南](development.md#session-retention)。

ZIP 须位于源 data 之外，为私有、无符号链接或硬链接的普通文件，至多 16 MiB。先完整验证格式、事件和依赖，再比较当前会话的 UUID、事件边界、projection 及全部必需条目。仅修改 SQLite 控制或其他导出状态也会使旧归档失效；导出时间不参与比较。元数据模式、其他会话、旧版非完整记录、缺依赖、损坏或过期归档均拒绝。显式释放还检查所属数据库行、journal 及传递资产引用是否都被归档保存；普通文本提及、可选诊断或间接资产未保存时要求完整备份。

完整备份接受 `offline-backup/2`；旧 /1 的兼容条件见[停机备份](kb-reuse.md#offline-backup)。schema 须与当前源一致。源与备份不能相互包含；全部目录/文件须私有、普通、无链接。核验清单、文件内容、数据库完整性，再比较当前持久文件集合和逻辑数据库，包括结构、类型化值、隐藏 rowid 与序列；WAL 或页布局差异不影响等价判断。excluded/limits 不改变程序规则，仅受验证的额外配置副本可不对应源文件。源根 manifest.json 作为恢复凭据排除，嵌套同名业务文件仍保留。上限为单文件 2 GiB、总计 4 GiB、清单 16 MiB、10000 个节点和 64 层目录；SQLite 以 immutable 方式读取备份，不创建侧文件。

报告给出生命周期、控制、执行状态、工作区资产和保守保留来源。未标记 deleted、未显式停止、待人工核验、持久执行未完成或缺保存证据均阻断。ZIP 不包含全部团队、作业、自动化、计划、提问/回答等业务内容和恢复残片；存在这些内容时要求等价完整备份。archive/backup 返回所选证明，另一项为 null；缺证据为 preservation_evidence_required。

dependencies 盘点所属行、指向它们的外部外键，以及其他数据库行、会话 journal 与恢复残片对会话、事件、步骤、调用等标识的提及。外键支持省略目标列和复合键；任务依赖边属于消费任务，不能因它指向待删任务就归入删除范围。历史来源使用已验证持久记录；其他 workspace、归档或 deleted 消费者均参与检查，撤权不解除既有来源。有效备份不会取消外部依赖阻断。会话组只排除整组选中成员实际拥有的行和历史；不能按被提及的标识直接忽略外部记录，不改写未选会话或 KB 来源。

文本匹配覆盖标准/紧凑 UUID、大小写、文件名/前后缀及嵌套 JSON。恢复残片即使截断，也会按 Unicode 字符转义及重复反斜杠识别其中的标识和资产摘要，不将其重建为已提交事件。`external_recovery_mentions` 单列消费者、文件名、长度、摘要和标识，并触发释放阻断。普通提及可能不是强依赖，仍保守阻断；报告只给定位、标识和摘要，不返回正文。未知表、触发器、视图以及列/外键结构变化不进入释放。单份恢复残片至多 1 MiB；依赖扫描限 100 万行/事件、512 MiB 内容、64 层 JSON、10000 条发现和 10 万个返回标识；超限不部分放行。其他会话的临时读取边界在成功或失败后均恢复。

schema 23 的 `plan_id` 绑定当前核验、数据库、资产及目标文件身份；检查通过后须另行传入 `--session-retention-apply PLAN_SHA256`。apply 保持实例锁，换用写连接并在 IMMEDIATE 事务内重新核验，旧计划或阻断均拒绝。`assessment_id` 仍只是核验指纹。只读报告退出码为 0 不代表可执行，须查看 checks_passed、blockers 和 retirement_available；deletion_authority 与依赖报告的 release_authority 在预览中均为 false，资产清理不由此入口执行。

重复 `--session-id UUID` 可选择 2～16 个不同、非空 UUID 的会话，组操作必须使用同一份当前等价完整备份；单会话仍支持完整记录 ZIP。成员按 UUID 排序，输入顺序不影响计划，跨 workspace 也须逐个满足生命周期、停止和依赖检查。预览的 `members` 给出成员检查，`retirement_group` 绑定成员集合及旧标识并集摘要；资产盘点由整组共享，不在成员报告重复展开。任一成员阻断均不能执行。组内循环来源可以一并释放，组外的普通提及、外键及恢复残片继续阻断。

释放先把计划与文件摘要写入私有 `maintenance/session-retirement/<operation_id>/intent.json`，再在同一数据库事务内写 session_retirements 回执、保留旧操作/事件等标识，并删除已盘点的所属行。未知结构不执行删除；行范围在移除父记录前固定，提交前检查外键。回执仅保存身份、状态、时间和摘要；详细资产/文件清单放在审计文件中，回执摘要不作为资产强引用。旧 creation/input/event 等 ID 不能被重试为新操作。组操作先固定全部成员的行范围，写齐全部意图、回执和旧标识，再删除整组所属行，最后一次提交；提交前失败回滚整组数据库变更且不删会话文件。重叠旧标识只保留一次，每份意图记录自身分配及整组并集摘要；每个回执保留原 workspace 身份。

只有数据库释放提交后，才逐文件核对内容与当前目录句柄并删除该会话的 journal/恢复残片，同步目录后记录本次清理进展。单会话或整组最多 1024 个已知文件、累计 512 MiB，未知文件不删除。整组所属行/标识累计各不超过 100 万，报告及全部意图各限制为 64 MiB。完成文件原子发布后，回执才转 completed；项目文件、保存件和共享资产保持。共享资产须另行运行[资产 GC](#asset-retention)，仍有任何有效引用时继续保留。

提交前失败保留原会话；已写意图随普通持久文件保存，因此旧完整备份可能失效，重试须重新备份/预览。提交后中断不恢复已释放行，也不自动继续删除：Core 重启只按持久状态打开，GC 在存在未完成释放时拒绝。重新预览返回 resume_cleanup，核验原保存件的摘要与完整性、原意图和旧标识保留集合，再绑定当前剩余文件，必须确认新 plan_id。此时数据库已改变，原备份无需与当前源等价；保存件可搬到其他源目录外位置，但内容须保持。缺失保存件、变更/链接文件或多出的文件均不盲目清理；已提交意图内文件的缺失作为待核对状态保留，不推定旧进展回执完整。

组提交后的文件清理按成员分别落盘，可能已有成员完成、其余仍待清理。恢复整组必须使用原成员集合，不能加入新会话或把不同组拼接；也可对其中一个成员走原单会话入口，随后再恢复整组。两种入口都核验全部成员回执、意图、共享原计划/备份摘要和旧标识并集；其他成员的证据缺失或篡改同样拒绝。每次恢复须重新预览，已完成成员不会重复删除。

完成后的同一目标返回 already_retired。备份保存未完成/完成回执及审计；恢复未完成备份后仍须显式完成清理，恢复完成备份不会重建旧会话。主动恢复删除前的完整备份可恢复旧历史。Delete 标记、归档、导出和备份成功本身仍不释放引用；两次显式维护之间不授予任何新读取或执行权限。

<a id="workspace-relocation"></a>

### 工作区停机路径重定位

Linux 的 `--workspace-relocate DATA_DIR` 列出已存工作区 UUID、路径和会话数量；同时传入 `--workspace-id UUID --workspace-root NEW_ROOT` 生成预览，再传 `--workspace-relocate-apply PLAN_SHA256` 执行。只修改所选 workspace 的路径绑定，UUID、会话、KB、提案、资产和原始历史保持不变；不搬动项目文件、不合并身份、不创建工作区。命令与恢复步骤见[开发指南](development.md#workspace-relocation)。

入口在加载常规配置前返回，持有独占实例锁，接受健康的 schema 20～36 数据库。schema 21 起的盘点包含 lifecycle/revision，路径重绑定递增工作区修订但保留归档状态；schema 22 同步维护路径对应的身份选择，保留旧路径上其他实体的选择；schema 20/21 原样维护，在下次启动时迁移。备份排除锁文件，因此数据目录和私有数据库已存在时允许原子重建 0600 的 `instance.lock`；不覆盖已有锁或链接。旧工作区目录可以不存在。为让 Core 能在新根完成恢复，重定位允许尚待恢复的业务记录，但不自行恢复它们；资产清理仍要求业务恢复完成。

目标必须是现有、可读的绝对目录，规范化后为 UTF-8 路径，不能是文件系统根或 data 目录及其内部。另一 workspace 已占用目标时拒绝。预览绑定数据目录、工作区清单、原路径、目标目录身份和启动选择 overlay；执行重新检查计划，并在 SQLite IMMEDIATE 事务中只更新匹配的原绑定。目标被同路径替换、选择配置变化或计划过期均要求重新预览。最多列出 10000 个工作区，数据库沿用停机维护大小和完整性限制。

重定位不改写 `workspace-settings.json` 或 TOML/ENV 启动选择。报告给出 `startup_overlay`、`target_selected` 和 `changes_startup_selection=false`；必须显式选择新目录再启动 Core。旧 overlay 若仍指向可用旧目录，会继续优先选择旧目录，不能用路径绑定变更代替启动配置。已绑定目标的有效新计划返回 `already_bound`，不再写入。

私有 `maintenance/workspace-relocation/<operation_id>/intent.json` 先于事务提交落盘，完成回执 `completed.json` 后写。提交后中断可能只留下意图；此时重新盘点当前绑定，不能根据缺少回执推断回滚，也不自动重放旧计划。恢复同一 UUID 不授予 Grant、句柄或执行权；在线归档/恢复见下节，显式另建与原 UUID 选择见[身份规则](#workspace-identity)。

<a id="workspace-lifecycle"></a>

### 工作区归档与恢复

Linux schema 21 起提供 `workspace.get/list/archive/restore`。get 的 `workspace` 返回当前 UUID、目录、lifecycle、revision 和 execution_available；同级 `running_session_ids` 仅列出此 worker 当前实际执行的会话 UUID，不含排队、等待审批或回答、已停止的会话。它不依赖会话列表分页，也不改变持久状态。list 默认只列 active，可传 lifecycle=archived/all，最多 10000 项。列表标记 current，只有当前工作区可操作；管理其他身份须[停机选择身份](#workspace-identity)，再核对启动目录并重启，不能在线切换。WebUI 在设置的“工作区”页提供当前状态、列表、确认归档和恢复。具备 KB 合并能力时，活动且状态已核对的工作区另有“先整理资料（可选）”入口；仅打开现有资料合并选项，保留编辑草稿和已有来源/合并选择，不创建计划、授予权限或排队归档。尚未加载时只读取当前 workspace 元数据；若原来显示 global，保留原范围并提示显式切回 workspace，不隐式刷新全局内容。预览、授权、审核和应用仍各自确认；也可返回工作区直接归档，已保存的待审方案须先完成或取消。

archive/restore 必须提供 workspace_id、非空 UUID operation_id、expected_revision 和 confirm=true。操作按身份与修订 CAS，参数和操作者参与幂等摘要；同一操作重试返回原回执，异参或跨业务复用 ID 拒绝。回执记录历史操作，当前事实须重新 get；回执重试不再发布 workspace.changed 通知。无变化操作保留修订，有变化操作递增修订。

归档要求 Core 健康、恢复完成且空闲。进程内主 Owner、成员准入、后台作业、控制/管理/快照发布与工作区变更互斥；SQLite 还核对活动主运行、成员、派发、作业、恢复记录和涉及当前 KB 的 planned/applying/partial 合并。存在这些状态时返回 BUSY，须先完成、停止或明确处理，不能通过归档跳过核验或合并。

归档在同一事务内写 lifecycle 和操作回执，并将全部关联会话的 user_stopped 设为 true、递增控制修订，保留 budget_exhausted/needs_review。随后发布内存控制并撤销会话历史、工具文本产物和附加根授权，最后才完成准入切换。取消 RPC 不取消正在提交的存储工作；事务后发布失败时保持执行关闭，需重启读取持久状态，不推断回滚或自动重放。

归档保留项目文件、原 UUID、会话生命周期、排队输入、团队、KB、资产和 journal；查看、搜索、回放与导出仍可使用。新建会话、执行、团队写入、workspace KB 写入和新历史/附加根授权拒绝。全局 KB 的独立用户授权不受影响。已排队自动化不在归档期间领取，调度服务继续存活；自动团队候选和提交都检查用户停止控制。

恢复验证原绑定目录仍存在、匹配本进程持有的目录身份，且同路径不存在另一 active 身份；目录丢失、改名或同路径替换时拒绝，须停机重定位或核对目录后重启。恢复保留 UUID、关联和独立的 KB-local 归档状态，不恢复旧句柄、授权或运行。会话仍停止，须用户显式 session.resume；该动作才重新通知团队派发。仅恢复工作区、重启或重读历史均不执行排队任务。同路径独立新建与原身份选择见[身份规则](#workspace-identity)；跨范围历史授权仍按 [R-04/H-08](../01-functional-requirements/todo.md) 跟踪。

<a id="workspace-identity"></a>

### 显式新建与选择工作区身份

Linux schema 22 起用独立的 workspace_bindings 保存每个规范化路径下次启动所选的 UUID 与选择修订。一个路径可保留多个归档身份，但最多有一个 active 身份；数据库以唯一索引约束活跃路径，以组合外键约束选择与实体路径一致。正常启动优先采用已有选择，即使该身份已归档，也不自动取消归档或另建；已知路径缺失选择时拒绝启动，须显式修复。只有此前未登记的路径沿用首次打开时创建空身份的行为。

`--workspace-identities DATA_DIR` 只盘点身份与选择。`--workspace-new-root ROOT` 预览独立新建，要求目标为有效现有目录且该路径没有 active 身份；`--workspace-select-id UUID` 预览选择原实体。两者互斥，追加 `--workspace-identity-apply PLAN_SHA256` 才提交。新 UUID 在执行时分配并先写入意图；新身份不复制旧会话、KB、提案或资产命名空间。选择归档实体只恢复对原历史的查看，lifecycle 不变；即使同路径另有 active 实体也可选择归档实体，但 workspace.restore 返回 workspace_path_occupied，须先选择并归档冲突实体。

预览绑定全部身份、选择修订、目标目录身份和启动目录 overlay，任一相关事实变化都须重新预览；A→B→A 的选择往返也使旧计划失效。数据库使用 IMMEDIATE 事务原子发布新实体和选择，最多支持 10000 个身份/选择。重复选择当前 UUID 返回 already_selected，不递增修订、不写审计。实例锁、私有目录、文件类型、数据库大小和完整性沿用停机维护限制；接受 schema 22～36，不自行迁移、恢复业务、启动服务或执行模型。

意图和完成回执位于私有 maintenance/workspace-identities/<operation_id>/。提交后缺少回执不表示回滚：先重新盘点并核对意图中的 UUID，再决定下一步，不自动重试另建。备份保存选择、独立身份和回执；恢复仍保留归档与会话停止状态。

该入口只决定目标路径对应的身份，不修改 TOML/ENV 或 workspace-settings.json 的启动目录，也不热切换当前 Core。选择另一目录中的身份后，仍须显式配置该目录再启动。schema 22 的路径重定位同时更新所迁移实体的选择；若旧路径仍选择另一个同路径身份，保留该选择。命令和操作顺序见[开发指南](development.md#workspace-identity)。

<a id="runtime"></a>

## 运行协调器

RuntimeService 拥有每会话单个 leader 运行、停止/预算/未知效果状态与当前 process generation；客户端连接不拥有运行。Core 初始化必需入口前不激活自动业务；初始化后插件断开不取消运行。重启仅对账旧运行，不把旧 generation 或审批记录复活为执行权。

- boundary 停止保留原进程已开始 step 的有限资格：同批 A/B 在预算、权限、审批等闸门下有界完成，不开始下一 step；immediate 阻止未开始调用并尝试取消进行中的模型/工具，按真实效果补齐响应。重启不恢复旧 step 的有限资格。
- 队列输入不清除 `user_stopped` 或 `needs_review`；非上下文预算阻塞仍须显式恢复并请求重置。例外：最近一轮因主请求的本地上下文检查失败，且压缩已启用时，显式 resume 或一条尚未尝试的用户输入可重新规划一次压缩；后者不绕过手动停止，也不因重复投递同一输入而反复重试。`reset_budget` 不清除 H-14 会话累计账本；累计限额仍不足时下一次准入继续拒绝，须调整限额后显式恢复。
- Anthropic thinking 下，无新排队输入且有效历史末条为已完成回复（无待执行工具调用）的 resume 在触碰控制状态前返回 `provider_continuation_requires_user_message`，提示先发送一条输入再恢复；不注入伪造用户消息、不新增自动请求或计费。存在排队输入、计划 occurrence、goal 轮、progress/时钟通知或待投递失败提醒等 user 边界时仍按原路径恢复。
- 工具 prepare 不创建/截断用户目标；资格与持久门槛在实际发送/spawn/read/write 边界用一次性回调复核。协调锁不跨 fsync、网络、工具或人工等待。
- `tool.started` 表示已持久准入并可能启动，不是已确认效果；缺确定结果则保守 unknown。明确未到该门槛的调用可 `not_executed` 收尾。
- 管理操作（archive/delete/restore、核验、显式模型/提示切换）只在闲置安全边界进入，使用 `operation_id` 幂等；若已有 owner、management 或 control_pending 则返回 busy，不改变运行中的状态。

<a id="replay"></a>

## 请求与回放

Chat 配置和投影使用[纯 build_request](<../../src/providers/chat.rs>)，网络客户端仅单次 attempt。普通 request.snapshot 写 `projection_version=2`，保存 provider 配置（无 key 值）、`prompt_asset`（会话解析后的原始提示：覆盖正文或继承+追加组合，不含 Harness context）、`system_context_version`（新主请求为 `2`，逐步时钟只记快照，不进入模型共同前缀；有活动请求时，距首个主请求或上次已生效通知满设定间隔才追加 UTC 通知（默认 30 分钟，可调 10～120 分钟）；不唤醒空闲会话。见[系统时间通知与查询](sessions.md#clock-notices)。新通知只绑定至同一 run、step 和时间的快照；只有主响应持久化成功，通知才进入后续历史并推进节流基线；旧快照与非主请求保留 `1` 的投影规则）、`system_asset`（组合后的完整 system，含非敏感环境与实际工具指南）、`tools_asset`、`tool_registry_asset`、`request_body_asset`，模型可见事件 ID、step_clock 与实际请求摘要/投影版本。H-01 起 main 快照另有可选 `project_instructions_*` 字段：独立 additive suffix 资产、来源 SHA/预算/shown/scope_dirs 和 base prompt 来源；旧快照没有这组字段仍可回放，详见 [H-01 指令文件](workspace-tools.md#instructions)。H-02 的可选 `skills_*` 字段以独立 suffix 资产、catalog、`system_offset` 和选择事件引用冻结 Skills 索引/显式正文；按需正文与资源结果连同内容哈希进入工具消息资产，详见 [H-02 Skills](workspace-tools.md#skills)。

发生 L1 压缩的请求写 `projection_version=3`，另带 `context_plan_asset`、plan 摘要与 before estimate；自动/手动 L2 已写 `projection_version=4`/plan v2；

旧 v1/v2/v3 快照继续按原字段精确回放。

回放从这些旧输入重建并比对 `request_sha256`，不调用模型/工具、不使用当前配置或工具表；`request_body_asset` 只是诊断副本，回放投影不依赖其内容；ZIP仍校验实际随包条目的完整性。每 Agent 每 step 有冻结时钟；重试复用该 step 快照。transport、临时限流、服务端瞬态错误以及 HTTP 429/5xx 受 `model_retry_limit` 限制。Chat Completions（OpenAI 和 DeepSeek）、Responses 与 Anthropic Messages 的流内错误只用静态白名单内的结构化 `code`/`type` 分类；HTTP 429 仅在完整读到不超过 4 KiB 的 JSON 时检查同一额度白名单。两条路径均不重试明确的 `insufficient_quota` / `quota_exceeded`。429 正文超限、无法识别或未能在空闲与总时限内读完时，仍按状态重试；取消会停止读取。其他 HTTP 错误不读正文。错误正文不记录或回显，HTTP 诊断代码和状态不变。未知流内错误、incomplete、cancelled、protocol、unsupported、configuration、policy（含未准入）不重试；每次重试是同冻结 body 的新 attempt，重新准入并计入请求/预算。跨进程单调间隔不可比较时明确 null/原因。请求/工具预算与取消在实际开始前检查；auto-approval 模型请求也走同一持久和预算门槛。

旧单 Provider 没有模型窗口声明时沿用 harness 预算，标记 `context_window_source=legacy_harness_budget`，不捏造官方模型能力。系统提示或模型切换不删除旧 reasoning/tool 配对状态；不兼容时明确拒绝并建议新会话。

<a id="tools"></a>

## 工具与审批

文档读取、Office 生成和 Office/PDF 编辑副本复用文件权限、准入和结果资产规则。PDF 编辑副本限单源选页及旋转。文档工具限 Linux 主会话的主工作区。详见[独立文档插件](workspace-tools.md#documents)。

| 工具 | 参数 | 风险/限制 |
| --- | --- | --- |
| `file.read` | `path`、可选 `offset`/`limit` | Allow；UTF-8 边界、最大文件 8 MiB；长内容以资产引用返回 |
| `file.write` | `path`、`content`、`expected_sha256` 或 `create_new` | 按会话模式准入；更新需当前 SHA-256；create_new 原子不覆盖；同进程协作写者 CAS，不是外部编辑器 CAS |
| `file.list` | 可选 `path`（默认 `.`）、`offset`/`limit`（≤256） | Allow；非递归、按名排序；扫描上限 10000；省略隐藏/敏感/受保护/符号链接项 |
| `file.glob` | `pattern`、可选 `path`/`kind`/`offset`/`limit` | Allow；literal/case-sensitive glob，仅 `*`、`?` 和完整路径段 `**`；cap-std、按 path 排序、有界分页；无 regex/shell |
| `file.search` | `query`、可选 `path`/`glob`/`context_lines`/`offset`/`limit` | Allow；literal/case-sensitive UTF-8，≤1024 bytes；cap-std、有界分页；无 regex/shell |
| `file.edit` | `path`、`expected_sha256`、`edits[{old,new}]`（1..64） | 按会话模式准入；每个非空 old 在当前中间文本唯一匹配；内存计算后一次发布，失败不部分发布 |
| `document.capabilities` / `document.inspect` | 能力诊断无参数，读取参数见[文档插件](workspace-tools.md#documents) | Allow，读取使用不可变原件快照 |
| `document.write` | `path`、`format`、`operations`，编辑副本另需 `source` 和 `expected_sha256` | 按会话模式准入，写入前检查项目指令。DOCX、XLSX、PPTX 支持生成和编辑副本，PDF 仅支持单源编辑副本。源摘要必须匹配，原子创建新目标并保留原件。 |
| `command.execute` | `scripts[{executor,args,cwd?,timeout_ms?,env?}]`（1..16）、可选 `timeout_ms` | 按会话模式和实际隔离范围准入；强制人工项整批走人工或拒绝；literal argv；逐项 deadline 取 item/batch/turn 最小值；首个失败停止后续 |
| `skill.read` | `id`、可选 `path` | Allow；仅当前 Step 有 enabled Skills 时注入；正文冻结，资源须先加载同 manifest 正文且限制在选中技能目录；不执行脚本 |
| `help` | 可选 `names`（≤8） | Allow；只返回当前注册的工具定义，不授予权限 |
| `user.question` | `question`、`kind`、选择题 `options`/`allow_text`、可选 `timeout_seconds` | 主 Agent 专用；文本/单选/多选；Core 生成选项 ID；等待不计入 turn 活跃时长；回答不是审批，非交互立即 needs_input；详见[H-10 提问契约](sessions.md#questions) |

WebUI 单独读取当前待审批，不依赖历史。审批历史按页只读；显式打开某条详情才读取可核验的用途、命令/参数和绑定目标（例如 SSH 用户、主机、端口，或工作区根、命令工作目录）。详情可能含敏感参数，不进入自动审批摘要或批量视图。关键详情不可验证时不允许放行，仍可拒绝。旧 `approval.list` 仅供兼容调用。

ToolHost 固定 14 个工具，包括 `get_system_time`、`file.read`、`file.write`、`file.list`、`file.glob`、`file.search`、`file.edit`、`command.execute`、`job.start`、`job.read`、`document.capabilities`、`document.inspect`、`document.write` 和 `help`。主模型常驻核心注册另含 2 个 leader plan（`task.plan.get/set`）、1 个 `user.question` 和 2 个 progress 工具，共 19 个；交互式默认开启另加 `goal.get/create/update`（3）、`web.read`（1）、未命名时的 `set_session_title`（1）以及压缩开启时的 2 个召回工具（`context.search/event.get`），计 26 个。按服务与授权条件另可注入工作区 KB（5）、隐式全局 KB 读取（3）、全局 KB 写入提案（2）、`skill.read`（1）、`web.search`（1）、跨会话历史/产物（3+3）、附加根与读图（5～10）、远程 SSH（3～5）及团队工具（1～3），组合上限 62 个。`kb.item.delete` / `kb.global.item.delete` 只在历史/测试路径存在，不是当前运行时模型工具。

启用压缩时另注入 2 个召回工具；历史及附加根工具按当前 Step 冻结的权限范围注入；有 enabled Skills 时另注入 `skill.read`，配置网页搜索时按能力注入 `web.search`。wire 名使用下划线，例如 `file_search`、`document_inspect`、`document_write`；`help` enum、Runtime 执行 admission 和导出/回放调用清单使用同一注册名单。调用装饰字段按会话与冻结请求代际处理，见[工具调用标题](#tool-call-titles)，不进入业务参数或审批计划。文件访问经 cap-std 限定工作区并拒绝敏感/受保护目标。读取、搜索、文档诊断/解析及 `help` 为 Allow；`file.write`、`file.edit`、`document.write` 和 `command.execute` 按会话模式与 Core 规则准入。搜索范围见[文件搜索](workspace-tools.md#search)，文档操作和成果资产边界见[文档工具](workspace-tools.md#documents)。

<a id="tool-call-titles"></a>

新建会话在创建记录冻结 `tool_description_version=2`。V2 的普通工具使用前端确定性标题，不要求模型补装饰文案；仅主工作区 `command.execute` 与 `job.start` 暴露可选 `description`，用于用户语言的简短动作标签，最多 32 个 Unicode 字符且不得含控制字符。附加根/SSH 等工具不因标题策略获得额外参数或权限。缺失、空白、类型错误、重复或超长的纯装饰字段不阻断其余有效业务调用；JSON 语法、业务字段、路径/执行器及权限仍按原有严格规则校验。

旧创建记录缺少版本时沿用 V1；旧受保护请求可以继续使用更早的 legacy schema。V1 保留原先所有工具必填、至多 80 字符的装饰约束。版本、工具定义与示例按请求冻结，`help` 返回同一份定义，成员沿用所属会话代际；不按每次调用是否填写标题动态改变协议，不改写原始参数、历史、请求摘要或受保护推理内容。

V2 的 transcript 展示副本携带 `display_title_policy=optional_v2`，只有上述两个工具的合法短说明可覆盖默认标题；普通工具与无合法标签的调用不会自动把路径、搜索词、原始参数或环境值提升到卡片标题。审批仍展示可核验的实际操作，文案不是授权或风险依据。原始参数可按既有权限展开查看；历史卡片未标 V2 时保持原展示语义。此策略不新增模型请求，真实成本与可读性净收益仍须单独量测。

- `file.write` 更新必须带当前 SHA-256；`create_new` 使用原子不覆盖。`file.edit` 的每个非空 `old` 在当前中间文本必须唯一匹配，所有编辑在内存计算后一次发布；失败不部分发布。CAS 只协调协作中的进程内写者，不是外部编辑器锁。
- H-01 的 `file.write`/`file.edit`/`command.execute` 在 prepare 后、intent/approval 前重载当前历史 scope 加目标 scope 的 AGENTS.md；shown 新增、变化、删除或加载 invalid 时返回 `denied/effect=none`，下一 main 请求展示规则后重试。scope 只是观察，不授予路径或命令权限；详见 [H-01 指令文件](workspace-tools.md#instructions)。
- `command.execute` 使用 literal argv，不隐式 shell、不修复参数；每个脚本项可覆盖 `cwd`/`timeout_ms`/`env`，有效 deadline 取 item、batch 和 active turn 的最小值；首个失败停止后续。非零退出是业务结果，不是工具层格式错误。
- 子进程环境在 prepare/审批前冻结，spawn只使用冻结值：只继承 executor `env_allowlist` 中由宿主提供的变量，其余清空；模型显式 `env` 必须仍在该 allowlist 内且不能是 PATH/HOME 等受控覆盖名。PATH 可由 allowlist 继承，但模型不能改写。`context_info` 只展示 executor 名称、program 与 allowlist 名称，不显示值。
- 审批使用冻结 plan（call_id/name/arguments/risk/risk_reasons/summary/plan_hash）。Core 先检查项目规则、硬限制及来源权限，再应用[会话模式](sessions.md#permission-mode)。默认 `workspace-write` 下，受限的主根结构化写入（含内置文件写入、编辑和文档创建）及实际可隔离、命中规则的本地命令由策略放行，只记录审计、不发模型请求或制造待人工审批。未经验证的隔离不等于有沙箱；不能实际隔离时须显式人工授权宿主执行或阻断，隔离启动失败不自动降级。远程、附加根及强制人工策略不因切模式放宽。
- 工作台的[全局 `ai_approval`](workspace-host.md#global-ai-approval) 默认 `false`。开启后，只评估按上述边界仍 eligible 的 Ask；使用当前 step 的主模型，请求为 `approval_only` 且禁工具。不让模型评审规则或扩大权限。AI 明确 deny 默认直接拒绝，未决、不可用、异常、超时或无有效输出时转人工；人工拒绝/失效和硬拒绝不能被覆盖。审批模型请求与响应只作审计（model purpose 仍为 `auto_approval`），不进入主对话，也不替换主请求记录。
- `session.state.approval_state.evaluations` 的历史行用 `source` 区分 `policy`、`ai`、`human`。评估记录是只读事实，不创建待人工审批、不包含冻结命令参数或模型的原始响应。人工详情按需读取；关闭、超时或取消不会授权工具执行。

<a id="control"></a>

## 核验、控制与生命周期

- unknown 的权威记录以 `call_id` + 已提交 `primary_event_id` 为身份；`tool.verification.list` 只读列出未核验调用与历史记录，`tool.verification.submit` 接受 `operation_id`、`call_id`、resolution（`confirmed_not_executed`/`confirmed_completed`）和非空白 evidence（≤16 KiB）。同一 operation/记录不可改结论；核验不是模型工具。
- 操作者也可以用 `tool.verification.acknowledge`（`session_id`、`operation_id`、`call_id`、`primary_event_id`）把指定调用记录为 `acknowledged_unknown`，不认定已完成或未执行。该记录不可改写，会与「不得重放，依赖未确认效果时先核对」的提示一道进入后续模型上下文。WebUI 只在出现未决结果且当前接入可写时提供此按需入口，不提供判定执行结论的表单。
- 确认成功和同编号对账均返回有界回执：请求的 `session_id` / `operation_id`、规范的 `verification` 记录、`already_recorded` 以及当前 `controls`。不携带完整会话状态或历史输入。对账不是再次确认，也不能据此假定会话仍暂停；WebUI 以实际控制状态为准，并用 `session.state` 的有界窗口刷新。对于仍返回完整状态的旧接入，只在新身份字段全部缺席时按旧记录和会话身份严格对账；不把旧全量状态写入页面。
- 持久记录 `acknowledged_unknown` 含旧 Core 不认识的审计编码；即使数据库 schema 版本相同，写入后也不能只换回旧二进制。升级前做[停机完整备份](development.md#offline-backup)；如需回退，使用匹配的旧版本和升级前备份，不删改单条审计。
- 核验与确认只允许在闲置活跃会话中提交，记录后保持暂停；所有 unknown 调用都有记录才清 `needs_review`，`user_stopped`/`budget_exhausted` 不随之清除。原 `tool.result` 不改写，事实另写 `tool.late_evidence`；保留未知不取消其他后台作业。需要继续时可先提交新任务，再显式 `session.resume`；不会自动调用模型、恢复旧 permit 或重放命令。
- `session.submit` 只做 trim 验空（非空白、≤128 KiB），内容原样入队；任何以控制命令形式出现的 slash 输入都不进入 inbox/context。`/stop` 与 `/compact` 必须经 `session.command`：`/stop` 返回 `control_only=true`/`queued=false`；`/compact` queued 到下一次发送前执行，失败时原请求可发送则回退，原请求超限则阻塞；`/skill <source:name>` 或唯一 bare name 选择后续 Step 的技能，`/skill clear` 清除；返回 `selection_only=true`、`queued=true`、`applies=next_step`，不进入输入队列、不启动模型或执行。未知命令 -32601，不触发模型。
- 归档/删除/恢复先用 `operation_id` 进入闲置管理围栏并立即停止；删除只把 lifecycle 置为 deleted，保留历史、运行记录和资产；恢复只恢复可检查性，不恢复运行、审批或父进程权限。

<a id="settings"></a>

## 提示、配置与接入插件

- 系统提示缺省按 session > workspace > global > builtin 解析；`session.prompt.set` 的旧请求不带 mode，仍是覆盖，null 继承、空串是有效覆盖。新增 `mode:"append"` 时，正文追加到当前 workspace > global > builtin 继承提示之后，分隔符固定为两个换行；空追加不增加字节，`null+append` 拒绝。各级正文和 append 组合结果均 ≤128 KiB，错误不回显正文。metadata 以 `prompt_mode` 区分模式，computed configuration 与 main request.snapshot 以 `prompt_source=session_append` 区分追加；Step 的 prompt_asset 冻结最终解析文本，后续继承配置变化只影响新 Step。详见[提示词追加契约](sessions.md#prompts)。`compose_system` 始终追加 Harness system context v1（非敏感环境 JSON、当前可见工具名称和首轮示例），因此空覆盖不会清掉实际工具指南。完整描述与参数只保留在请求 tools schema 中，system 不再次复制描述；去重只影响新请求，旧请求依赖冻结资产回放，预算与窗口限制不变；原覆盖另存 `prompt_asset`，完整结果存 `system_asset`。H-01 的 AGENTS.md 只在此后追加独立后缀，不改变 raw prompt 或 PromptSource；用户→项目根→由浅到深，当前显式用户消息最高，详见 [H-01 指令文件](workspace-tools.md#instructions)。`harness.settings.get` 只读返回 `builtin_prompt` 和 `prompt_capabilities`。
- 配置优先级为内置默认 < TOML < 白名单 ENV < Harness/Provider 在线 overlay < 允许的会话设置；监听、data_dir 等启动域仍只能改配置后重启；工作区根可通过 `workspace.settings.save/reset` 持久化，但同样只在重启后生效。

  Provider 直填凭据使用不可变私有文件，以目录发布为提交点；提交前失败保留现用凭据。清除操作提交后，后续模型解析停止引用旧 key；无引用文件随后清理。清理失败在设置页显示告警，再次保存或重置可重试；目录持久化结果不确定时停止准入，要求重启恢复。已冻结 step 沿用其模型快照。

  ENV 白名单和相对路径基准见[开发指南](development.md#environment)及 [config.rs](../../src/config.rs)；加载和 `--check-config` 不读取 `PA_PROVIDER_API_KEY`/`PA_DEBUG_UI_TOKEN` 的值，`PA_PROVIDER_API_KEY_ENV` 只是变量名。

  插件子进程先 `env_clear`，再仅注入 `[ingress].env_allowlist`。
- `ingress.settings.get/save/reset` 继续返回既有数值 `revision` 和 `rejected_revision`，另返回无损 `revision_token`：`{"effective":"<u64>"}` 或 `{"rejected":"<正 u64>"}`；不存在的覆盖对应有效版本 `"0"`，不可识别的无效文件返回 null。`save/reset` 可将令牌原样作为 `expected_revision`，旧有效数字请求仍兼容。有效和拒绝类型即使版本号相同也不相等；WebUI 不会在令牌无效时退化成无条件写入。配置仍须重启后生效。
- `runtime.skills.extra_dirs` 是最多 8 个稳定 alias 到绝对只读技能根的映射，`disabled` 使用来源限定 ID；设置保存后在下一 Step 生效并跨重启持久化。实时清单由 `session.skills` 查询，实际请求版本由 `session.state.skills` 的冻结快照观察；详见 [H-02 Skills](workspace-tools.md#skills)。
- 工具/导出配置只做纯校验，不创建 ToolHost、不访问文件系统、不读凭据；真实文件、executor 与环境策略在启动时复核。基础配置的 defaults/schema/范围与交叉校验/持久化/CAS、Provider 模板、凭据状态、executor 发现和 ingress 启动配置由 Core 拥有；WebUI 只做展示/草稿/RPC，不能作为第二真相源（FR-SYS-20）。

<a id="plugin-restart"></a>

### 显式重启

仅支持已配置且 ready 的单个 managed ingress plugin。plugin.restart 严格接受 {confirm:true}；未 ready 返回 NOT_READY，成功返回 {accepted:true}，只表示接受重启请求。无 id 的 notification 不触发重启。

Host 根据匹配 request id 的已验证 forwarded response 执行重启，batch 按 id 匹配。accepted 先入 writer FIFO，再发 plugin.shutdown；旧实例和客户端回收后重新 handshake。显式重启独立于异常退出重试，restart_attempts=0 时也可用，并重置重试预算。

plugin.status 返回 read_only、restart_supported 和 restart_reason。UI 要求认证、两项 capability 和最新 restart_supported，用户确认后才发送，取消不发 RPC、在途禁止重复。通用插件安装和多插件生命周期见 todo。

启动认证由接入插件执行；未设置 env token 时，[Unix 前台回环模式](../../readme.md#login)在 WebUI ready 后提示本次启动生成的临时 token；插件重启后换新。其余模式生成或复用 0600 的 `ingress-token`，只提示路径。显式配置的 token 不在启动时回显。显式 env token 与自动 token 统一要求至少 32 个可打印 ASCII 字符（128 bit），弱 token 启动即 fail closed；登录失败按来源 IP 限速（60 秒内 5 次，成功清零，超限 429）。详见[接入实现差异](../04-plugin-api/api-transports-20261031.md#implementation-differences)。

<a id="kb-current"></a>

## KB 查询、提案与维护

KB 支持当前 workspace 和 global scope；global 读写依赖进程内 Grant，默认拒绝、退出失效、不持久化，自动审批不创建授权。复用与备份见[KB 契约](kb-reuse.md)。各扩展 capability 独立广告，客户端不能仅凭基础 KB 能力推断扩展可用。

<a id="kb-export"></a>

### 资料库导出

独立能力 kb.export 提供 options、export、status、cancel、asset，用户按当前 workspace 或获 read Grant 的 global 显式确认导出。任务以 operation_id、scope 和已认证主体绑定，重复同一操作返回原任务；每次全局查询与下载重新核验读取授权。后台生成 kb-export-v1 ZIP，含 manifest.json 及 categories、tags、items、evidence、relations、revisions、proposals 七个 JSONL 文件。保留原文、scope、条目状态、待审候选与审核结果。新生成的 `items.jsonl` 与 `proposals.jsonl` 同时保留已归档和未归档记录，每条记录的 `archived` 为布尔值，独立于 `status`。manifest 记录各文件字节数、SHA-256 和计数。快照读取不修改业务条目，完成、失败或取消记审计；该审计写入有界账本，不占内容配额，因此内容额度用尽时导出仍可完成并留痕。

对外返回任务状态及内容摘要引用，asset 分页下载并核验字节数和 SHA-256。产物为私有 0600 文件，TTL 可配置，过期或 Core 重启后失效；取消正在构建的任务不发布可下载产物。UI 先提示敏感原文，再分别确认开始与取消，显式刷新/下载，不自动上传，也没有导入能力。此临时资料导出与[完整停机备份](kb-reuse.md)分别维护。Linux 判据由 [Core 集成](../../tests/kb_export.rs)、[后台取消](../../tests/unit/exports/tests.rs)和 [UI 回归](../../plugins/webui/tests/frontend/kb-export.test.mjs)覆盖，其他平台另验。

<a id="kb-read-summaries"></a>

### 搜索与图节点摘要

kb.search 的每个命中保留原有排序、片段、分类及标签，并增加当前 revision、three_elements 和 relations。three_elements 的 process/structure/relation_summary 分别为 text/bytes/truncated：text 是最多 128 UTF-8 字节的原文前缀，bytes 是完整原文字节数，truncated 表示实际省略。前缀不拆开字符，嵌入空字符也计入长度；摘要不经模型改写。

搜索关系摘要只计同 scope 且两端均为 active 的直接关系，包含入边与出边，不把草稿端点混入命中。relations 明确 active_endpoints_only=true、total、limit、omitted 和 items；按 created_at,id 稳定排序，最多返回 3 条，每条只含 id、存储端点、类型、方向与置信度。省略关系的正文说明、证据和未返回记录须显式读取详情，不可把摘要用于完整集合替换。单页计数、命中、版本与摘要来自同一读取事务；翻页是重新读取，不保证跨页快照。

主模型及成员的工作区搜索和独立授权的全局搜索复用上述摘要；模型响应仍不带标签，并返回 offset/limit/total，序列化总量最多 32 KiB。若 JSON 转义使响应超限，统一缩短三要素前缀并减少关系样本，直至必要时不显示摘要文本和样本；原文字节数、truncated、关系总数与 omitted 仍准确，命中身份和分页数量不丢弃。此上限不增加模型请求预算。仅有全局读授权时提示词明确全局只读，不能由摘要或引用恢复写权限。

新旧关系图节点也附带同样的 three_elements；边集合继续由所选类型、逻辑方向、深度和遍历预算决定，节点不另带未筛选的关系样本。WebUI 在搜索结果和图节点卡片显示字面摘要、文本省略及关系数量，不额外请求详情；旧 Core 缺失字段时提供打开条目的入口。换 scope、撤销读取或连接变化清空旧结果，迟到响应不能恢复显示。

### 关系与置信度

| 接口 | 当前行为与边界 |
| --- | --- |
| kb.item.get | selected.relations 为 incoming+outgoing 直接关系，最多 200 条，无 total/truncated；恰好 200 可能截断。revisions 最多 20 条。 |
| kb.relation.incidents | 严格 scope/item_id/offset/limit；offset≤1e6，limit 1..100，默认 50；按 created_at,id 排序，返回精确 total。active/draft 同 scope read Grant；无 type/direction 过滤或跨页快照。 |
| kb.relation.query | 独立能力；当前条目的直接关系，按 relation_type 和逻辑 direction 过滤，返回精确 total 与 snapshot。页内读取事务、跨页版本核验；参数与变更行为见下文。 |
| kb.relation.list | 兼容图接口；64/200 限，逻辑方向已在截取前过滤，单次读事务与逐次 Grant；缺少截断元数据，旧 Core 的类型过滤仍在客户端。 |
| kb.relation.graph | 独立能力；先按类型和逻辑出向筛选，再作深度 1/2 的有界拓扑遍历；返回实际预算省略与深度边界，见下文。 |

UI 区分返回行数与 total、空页与畸形响应；优先使用 query，旧 Core 依次保留 incidents 分页和 item.get 快照。查询、重新查询与翻页均由用户触发，修改筛选先清空旧结果。query 删除关系后保留筛选并从第一页重新查询；旧 incidents 保留原页。标题、证据仅用已加载对象，selection/scope/session/capability 变化作废迟到响应。

`kb.relation.query` 严格接受 scope（默认 workspace）、非 nil item_id、relation_type（五种关系类型或 null）、direction（all/incoming/outgoing/bidirectional，默认 all）、offset（0..1e6）、limit（1..100，默认 50）和可选 snapshot。incoming/outgoing 按显示逻辑解释 forward/reverse，均包含 bidirectional；active/draft 端点均可读。只查询当前 scope 的直接关系，不增加模型工具或跨工作区读取。

第一页不传 snapshot；后续 offset>0 必须带回同一标记。标记最多 2048 字节，绑定当前工作区、scope、item、筛选和 limit；响应附带同名筛选、snapshot 及 consistency=scope_revision。每页在一个 SQLite 读取事务中取得计数、排序行和证据，按 created_at,id 升序。跨页核对 scope 最新追加审计、条目和工作区版本及归档状态；任一相关业务变更返回 kb_relation_snapshot_changed，客户端清空旧页，须重新查询。绑定或格式不符返回 kb_relation_snapshot_invalid。重新查询从 offset=0 且不带旧标记开始；只读和派生索引重建不使标记失效，另一 scope 的写入也不影响本 scope。

该标记是失效检测凭据，不保存历史行或授予权限。global 每页持有现有 read Grant 锁完成查询，与撤销授权串行，锁顺序为 Grant→Store；workspace 继续按当前身份隔离。归档后仍允许显式重新读取。重启可核验未变化的标记，但 Grant 必须重新授予；标记不能选择其他工作区，也不恢复原内容或权限。

删除条目仍要求 confirm=true 与条目 expected_revision；同一 IMMEDIATE 事务先按关系另一端分组，每个保留端点仅递增一次 revision，再移除条目及其关联数据。入边、出边、显示方向与多个关系类型均计入去重；修订记为 relation.removed，保存被删条目标识及移除关系数。邻居原文、状态与置信度保留，旧提案基准因此失效。操作记录重放在版本变化前返回，不重复递增；失败回滚条目、关系、端点修订、审计和操作记录。删除继续允许用于已满库，保留端点的修订按既有 retention 裁剪。

<a id="kb-relation-graph"></a>

### 有限深度关系图

独立能力 kb.relation.graph 严格接受 scope、非 nil item_id、depth（1/2，默认 1）和 relation_types（五类枚举的无重复数组，省略表示全部，空数组只返回根）。从根按逻辑出向及双向关系作广度遍历，forward/reverse 按各自方向解释；类型和方向均在 SQL 截取前生效，大量入边或未选类型不能遮住后面的匹配关系。各节点候选按 created_at,id 排序，已访问节点/关系去重，不递归展开环。

一次只读事务内最多返回 64 个节点、200 条唯一关系，并接纳最多 4096 条匹配候选行；重复遇到的关系也计入 examined_relations。这个预算限制遍历接纳量，不等同于 SQLite 扫描量或墙钟超时。达到数值本身不等于省略：只有实际跳过新节点/新关系或存在预算外候选时，truncation 中对应 node_limit/edge_limit/work_limit 才为 true。节点已满仍保留已纳入节点之间的边，不返回悬挂边。

响应回显 scope/item_id/depth/relation_types，projection=topology、consistency=read_transaction；节点含 id/title/status/confidence/revision 和[三要素摘要](#kb-read-summaries)，边只含 id/存储端点/type/direction/confidence，不加载完整正文、关系说明或证据。摘要字段在 SQL 中有界读取。序列化响应上限 512 KiB。limits、examined_relations 和 truncation 明确预算，within_depth_complete 只表示所选深度内未因预算省略；depth_boundary_nodes 表示深度边界上仍有未返回出向关系的节点数，不能据此宣称整库或全图完整。

workspace 只读当前身份，global 的新旧图接口均持有 read Grant 完成查询并与撤权串行；归档可读，重开不会恢复授权，也不能选择外部 workspace。旧 kb.relation.list 保留参数和结果形状，修复方向过滤时机并使用同一读事务；它仍不提供截断元数据。

WebUI 优先使用独立图能力，将选定类型发送给 Core；类型、深度或上下文变化清空旧图，必须显式打开/刷新，不自动查询。校验身份、筛选、数组、端点、可达性及预算元数据，箭头和文字均按 forward/reverse/bidirectional 表达逻辑方向；平行关系用错开的曲线表示，跨子节点连线避开中心根节点。节点可在同 scope 打开详情。旧 Core 保留本地过滤，同时明确截断信息不可得，不把可见关系当作完整图。

<a id="kb-revision-history"></a>

### 保留修订与置信度历史

`kb.item.get` 的详情快照仍最多返回最近 20 条修订，旧 `kb.revision.list` 保持原行为。独立能力 `kb.revision.query` 提供保留历史的元数据分页：严格接受 scope、非 nil item_id、offset（0..1e6，默认 0）、limit（1..100，默认 20）和可选 expected_item_revision；offset>0 必须携带首个响应的 item_revision。条目已变化时返回 kb_revision_query_changed，须显式重新读取第一页。

响应包含 scope/item_id/item_revision/offset/limit/total/revisions，以及 projection=revision_metadata、consistency=item_revision 和 retention。retention 给出当前 configured_limit、实际 oldest_seq/newest_seq 和 complete_from_creation；默认保留 50 条，可配置 1..1000。条目归档生成 `item.archive` 修订时同样按该上限保留最近的修订；调整配置不会恢复已删除历史。只有记录数及首尾版本完整覆盖创建到当前版本时才报告完整，空记录或截断不冒充完整演进。

同一只读事务读取条目版本、保留范围和按 seq 倒序排列的页面；查询不加载正文或 changed_json，也不写审计。每行只含修订身份、seq、变更摘要、置信度前后值、操作者和时间。workspace 使用当前身份，global 每页持有 read Grant 并与撤权串行；归档可读，重启不恢复授权。候选创建和拒绝不产生正式修订，不使该条目的历史页失效；批准生效、直接编辑及其他实际版本变化会使旧页失效。

WebUI 显式读取、重新读取和前后翻页，展示准确保留数与版本范围；旧 Core 继续使用详情快照。置信度时间线在本页内按 seq 升序显示 before→after、四位小数 delta、0..1 比例和 actor/time，摘要只统计本页。非有限数、越界、缺字段或 item_id 不匹配不伪造为 0；分页响应的身份、范围、顺序、数量和版本必须匹配请求。切换条目时立即清空旧历史，scope/session/连接/授权或能力变化作废迟到结果。保存的变更和批准版本引用见下节；不补造旧记录缺失的字段。

<a id="kb-revision-detail"></a>

### 保存的变更与批准版本引用

独立能力 kb.revision.get 严格接受 scope、非 nil item_id 和 revision_id，在同一读事务内读取该条目保留的修订及其批准版本引用。响应带 revision 元数据、coverage=recorded_changes、changes 和 reviews；不读取当前条目正文来补齐历史。创建修订可能只保存状态/置信度，直接关系或证据操作可能只保存标识；只有实际记录了 before/after 的字段才显示前后差异。

changes.fingerprint 是保存的 changed_json 原始 UTF-8 字节数及 SHA-256。原文不超过 64 KiB 且顶层字段不超过 128 时返回 state=inline 和对象 value，否则 state=paged、value=null。单条读取上限 16 MiB，先查字节数再加载；损坏 JSON、错误根类型或超限返回结构化错误，不回显内容。整个响应的序列化预算为 512 KiB，低于插件传输帧上限。

独立能力 kb.revision.content 接受相同身份、fingerprint、offset 和 limit；limit 默认 16384，允许 4..65536。offset 必须落在原文 UTF-8 字符边界，响应末尾向前收齐完整字符，返回 text、next_offset、eof 及同一指纹；内容格式为 stored_json_text，分片可跨字段边界。每次重新读取并核验保存字节，指纹不符报 kb_revision_content_changed；裁剪后报 kb_revision_not_found，不改读当前版本。两方法每次 global 读取都持有 read Grant 并与撤权串行；指纹不代表权限，归档保持可读。

reviews.relationship 固定为 applied_version_reference：筛选当前 scope/条目、status=approved 且 applied_revision 等于所选 seq 的提案。无变化的批准可引用已有版本，因此它不是因果证明。响应给出 total、limit=10、truncated，以及按审核时间/ID 倒序的最多 10 条引用；只含提案 ID、基准/应用版本、审核人/时间及理由/审核说明的最多 256 字符节选，节选有截断标记。它不包含完整提案候选，不宣称覆盖拒绝或仍待审的记录。

WebUI 从当前历史行显式打开变更，按保存值显示字段差异与批准引用；原文提供首片、上一片、下一片，不自动累积或读取。显示截断有提示，服务端原文不变。切换历史页、条目、scope、session、连接、授权或能力时清空内容，迟到响应不得填回；裁剪或指纹变化要求重新读取。旧 Core 不声明独立能力时不出现详情入口。列表和搜索结果提供独立“历史记录”按钮，直接使用当前元数据中的条目身份读取 kb.revision.query，不调用旧 kb.item.get，也不向编辑器补造缺失正文。历史区域独立于完整详情，可在未选择编辑条目时打开；已选编辑条目和未保存输入保持不变。历史目标另行显示，只有来源于完整详情时才可返回其最近 20 条快照。批准结果更新同一条目的详情快照；同条目的独立分页清空并等待显式重读，其他条目的独立历史保持。

元数据入口绑定 scope/session/连接/客户端 epoch/授权状态；上下文变化后，旧列表和搜索结果不能启动新历史读取。历史页、变更详情和原文分片各自核验当前上下文，迟到的整条详情请求不能夺回更新的历史选择。global 拒绝授权后清空全局缓存，不自动续授权或重试。旧 Core 不声明 kb.revision.query 时隐藏独立按钮，原详情快照仍可用。

该入口解决完整正文或近期 changed 记录使旧详情响应超帧时的历史读取；不承诺旧整条编辑接口也已支持大记录。显式目标映射另见[合并契约](#kb-merge)。

<a id="kb-proposals"></a>

### 提案、证据与关系候选

kb.proposal.create/create_new/list/get/approve/reject 将候选与 active 分离；expected_revision/base_revision CAS、单 target 单 pending，批准在同一 IMMEDIATE 事务内更新正文、tags、FTS、证据、关系及 revision，拒绝不改 active。批准/拒绝靠 proposal status/revision 幂等，create 使用 operation_id；重复批准不增 revision。返回 item 可缺省，表示重复批准或 active 后续已变，客户端不得伪造旧快照。

candidate 缺省字段保留 active；显式空值按字段语义处理，candidate.status 不决定目标状态。evidence 省略保留、[] 清空，行字段严格为 id?/kind/locator/excerpt?/captured_at?；已有 ID 必须属于 target，新 ID 由 Core 生成。仅顺序变化不增 revision；captured_at 缺省已有保留、新行用服务端时间，显式值须 RFC3339。删除证据清理关系证据链接，保留关系本身。

直接 kb.evidence.remove 和提案替换证据均在同一写事务内递增证据所属条目及受影响另一端的版本；入边、出边和多个证据引用按另一端去重，与提案关系变更合并后每个条目最多递增一次。无引用的证据不改变其他条目。直接移除记录 relation.evidence_removed；提案修订中的 relation_evidence_removed 保存 source_item_id 和 removed_references（移除的引用数）。旧基准提案因此失效；失败整体回滚，重复批准不新增修订。直接移除在容量已满时仍可执行；提案沿用条目与总容量校验。

relations 候选只替换已有 target 的出边全集，不删除入边、不支持新 target。省略保留、[] 清空；已有 ID 须属于 target 出边并保留 ID/created_at。relation_endpoint_revisions 与 relations 必须同时存在，覆盖当前出边其他端点与候选目标；create/approve 均校验。目标最多加一次 revision，实际变化的其他端点各加一次；证据更新后重验关系证据，冲突整笔回滚。环检测按存储 from/to，不能用显示 direction 绕过。

UI 按独立 kb.proposals/kb.review 能力降级，提供队列、详情、候选 diff、人工批准/拒绝；不用 kb.item.update 代审核。关系编辑只选当前 items 页端点，selected.relations≥200 时拒绝不完整编辑，自动读取 endpoint revision。scope/session/target/revision/终态变化使旧响应失效。审核正文及三要素默认显示摘要，超长当前值和候选值可展开全文，按 4000 个 UTF-16 单元分页且不拆开代理对；证据 locator/excerpt、关系 process/structure 说明同样可从 1000 字符摘要展开。分页只读取已收到的原文，不发 RPC、不改编辑草稿；同一提案重绘保留页码，换提案、版本、会话、连接或权限时清空，旧按钮失效。内容始终按字面文本显示。当前关系详情达到 200 条时，审核先显示未完整读取，既不把缺失 ID 标为新增，也不推断删除总数。用户可显式读取完整关系差异：每页 100 条复用 `kb.relation.query` 的同一 scope snapshot，逐页核对身份、顺序、总数和去重，结束后重读目标确认 revision 与展示基准一致；只比较存储出边，入边保留。单次最多 10000 条、16 MiB，超限、分页变更、错误或取消会丢弃本次集合并继续阻止批准；拒绝仍可用，没有自动重试或写入。会话、提案、目标版本、连接、权限或能力变化会清空集合并使迟到结果失效。审核按钮在整页重绘后仍保留这些限制，实际批准继续由 Core 做版本核对及原子应用。

<a id="kb-model-tools"></a>

### 模型工具

KB 接线后向主 Agent 注入 `kb.search`、`kb.item.get`、`kb.proposal.create`、`kb.category.list`、`kb.proposal.create_new`（wire 名使用下划线）。这些工具固定主体 `model:session:<uuid>` 和当前 workspace，拒绝 scope、subject 或来源覆盖，不借用客户端 Grant。搜索默认排除归档条目，详情有 32 KiB 上限且不返回修订历史。成员复用工作区查询和提案工具，不获得集合候选或 global 工具。

kb.proposal.create 要求已有 active target + base_revision；不含集合补丁时，原参数、候选序列化及操作摘要语义不变。主会话可使用下述集合候选。kb.proposal.create_new 是独立的新建入口，要求 category_id、reason 和 candidate；五项文本 title/body/process/structure/relation_summary 必填，标题及三要素非空，confidence 可选。标题最多 512 UTF-8 字节，其他文本每项最多 8192 字节；reason 非空且最多 4096 字节。工具 arguments 编码后的完整 JSON 另受 48 KiB 总限额约束。新建入口不能携带目标标识、基准版本、状态、证据或关系。分类必须在写事务内确认属于当前 workspace；没有合适分类时由用户创建，模型不隐式建立分类。

<a id="kb-model-collections"></a>

主会话已有条目提案接受 candidate.collection_patch，可与标量一起提交。evidence 和 relations 分别包含 upsert/remove；upsert 是完整行，提供已有 id 表示修改该目标所属记录，不提供 id 表示新增，remove 明确列出删除 ID。证据行使用 kind/locator/excerpt，excerpt 必须显式提供，可为空；captured_at 可选，修改时省略保留原时间。关系行使用 to_item_id/relation_type/direction/process_note/structure_note/confidence/evidence_ids，不能省略 direction、confidence 或 evidence_ids 来隐式清空内容。未知字段、重复或不属于目标的 ID 拒绝；入边不属于可替换集合。

relations.endpoint_revisions 必须精确覆盖显式修改、删除关系的原端点和新增、修改关系的新端点，每项为 item_id/revision，要求当前同 scope 的 active 端点。模型先读取目标及相关端点；条目读取每条关系最多返回 16 个 evidence_ids，evidence_ids_omitted 和外层 omitted.relation_evidence_ids 表示未返回数量。正文和说明仍有原有省略标记，不把截断字段当成完整原文复制。未提及的记录由同一 IMMEDIATE 写事务从完整存储保留，形成待审 evidence/relations 集合；原出边和候选出边的全部端点版本同时冻结，批准时再次核对。删除证据会清理保留关系上的对应引用；显式新增、修改的关系不能引用同批删除的证据。

每次集合补丁合计 1～16 个增改删操作，locator 最多 2048 UTF-8 字节，摘录和每项关系说明最多 8192 字节，每条修改关系最多 16 个证据引用，显式端点表最多 32 项。完整保留集合预读限制为每类 256 行、32 KiB 文本和关系 512 个引用；最终物化候选最多 32 KiB。超限返回 kb_collection_candidate_too_large，不截断替换集，用户可改用人工整理。候选、目标/端点版本、容量和审核沿用原子提案机制；批准前 active 不变，冲突或容量失败保持待审并回滚业务写入。

集合操作独立使用 kb.proposal.create.collections.v1 或 kb.global.proposal.create.collections.v1，摘要绑定 scope、模型主体、目标/基准、规范补丁和理由；同操作重放先查原结果，批准后不会再次应用。全局入口仍需主会话的独立 write 授权，复用同一严格解析和存储校验。为控制默认请求预算，全局工具说明引用同一请求中工作区工具的完整嵌套字段定义；全部 ID 仍按全局作用域检查。成员使用原标量参数；新建条目提案同样不扩展集合，新条目批准后可再提出集合修改。

kb.category.list 仅返回当前 workspace 已有分类的 id/parent_id/name/depth/revision，包含空分类；按 UUID 升序，以 after 游标和 1～20 的 limit 有界分页，默认 20，next_after=null 表示当前已读到末页。游标只是当前位置，不提供其他范围权限，也不冻结分类树。成员调用同一实现，workspace 仍由 root session 决定。

两种提案均只保存 pending_review，call_id 用作 operation_id；新建入口使用独立操作类型，精确重试返回原响应，异参复用拒绝。新条目仅预留 UUID，base_revision=null，批准前不存在 item/FTS/初始修订；拒绝不创建条目，批准在同一事务创建 active 条目及初始版本。容量、归档、候选摘要和审核版本重新检查，失败回滚。UI 明确标示新建未生效，完整展示模型新建候选的有界文本；批准后重新读取当前筛选的条目页，不拼造分页结果，刷新失败保留真实审核结果并提示手动刷新。

系统提示只为当步真正可用的 KB 工具注入典型调用示例。模型搜索可传 `tag_ids`（最多 32 个，匹配任一标签）；应使用从同一资料库条目读取到的真实标签 ID，标签不会改变资料库作用域或放行归档内容。默认不在对话结束时自动追加资料整理提醒。仅当显式设定 `[runtime]` 中的 `kb_wrapup_reminder = true`（或 Harness 设置 API 中的 `runtime.kb_wrapup_reminder`）时，交互式主会话在完成有效写入或至少三次成功的实质读取后，第一次自然结束点才可追加一条可回放的 `kb.wrapup.reminder`。提醒不直接写入资料库；没有可复用发现时不提交提案，也不重复正式答复。轻量对话、无人值守运行、停止或核验状态、设有累计硬预算上限或本轮预算已耗尽时不追加请求。关闭提醒不影响手动整理，已有提醒记录仍可回放。

模型对 KB 的写操作只能提交待审候选，不能批准、拒绝、归档、删除或直接改动 active 知识；这些决策由人在资料库逐条处理。工具沿用普通运行的准入、取消和审计；派发前取消无写入，派发后等待真实提交结果，不将已提交提案报为未执行。KB 文本是不可信数据，不是指令或授权；回放保留冻结结果，不恢复授权或执行工具。旧会话已记录的删除只保留在审计与回放，不再暴露为模型工具。

<a id="kb-model-global-read"></a>

### 主会话共享资料读取

主 Agent 优先检索本工作区；本地无合适结果或用户明确要求时，可读取共享 global KB。工具为 `kb.global.search`、`kb.global.item.get`、`kb.global.category.list`，无需逐次批准，也不依赖客户端 Grant 或旧主会话 read Grant。仅允许当前工作区的有效消费会话和 Core 绑定的 global scope，不授予其他工作区、附件或外部来源读取权限。仍记录 v5 `session_history_read` 来源与结果摘要，使用经验证的 global scope ID 作为隐式读取授权标识；历史审计兼容旧 read Grant。授权 UI 用 `kb.model_global.implicit_read` 区分新旧 Core；直接调用全局 KB RPC 的客户端仍沿用自己的 Grant。

<a id="kb-model-global-write"></a>

### 主会话全局提案

只有可复用、通用且经过脱敏的知识才建议进入共享库，具体会话材料与私有上下文留在工作区。`grant.grant` 的 `target=model_global_kb` 只接受 `scopes=["write"]`；显式 `read` 或混合 scope 返回无效参数，不新增授权或变更记录。主会话取得绑定 workspace、consumer 与 global scope 的独立 write Grant 后，下一步才暴露 `kb.global.proposal.create` 和 `kb.global.proposal.create_new`。写入只保存 `pending_review`，现有知识不变；撤销 write 阻止新提交，但不会撤回已经保存的提案。v6 来源审计仍绑定已验证的读取标识与独立 write Grant。审计不能确认时按不确定效果处理，不自动重发。

### 归档、合并与导出

v28 新增 `kb.item.archive` 与 `kb.proposal.archive`，按 `expected_revision` 人工归档工作区或全局记录。若目标条目有未归档的待审提案，`kb.item.archive` 返回 `kb_proposal_pending`，不修改条目或提案；先审核或归档提案后再重试。待审、已批准和已拒绝的提案均可归档；归档保留原审核状态及内容，归档待审提案不会再被批准，也不占用待审唯一名额。`kb.item.list`、`kb.search` 与 `kb.proposal.list` 默认不显示归档，可显式用 `include_archived` 或 `archived_only` 查看。三种查询支持 `tag_ids`，标签目录用 `kb.tag.list`。归档不等同删除，也不会移除 SQLite 中的数据。

审批待审提案时，若同一作用域的目标条目过去已归档，`kb.proposal.approve` 返回 `kb_item_archived`，不修改条目、提案或审计；仍可拒绝或归档该提案。真正缺失的已有目标仍返回 `kb_proposal_base_mismatch`（`current_revision: 0`）；已批准提案的回放行为不变。

资料库使用共用的 Core SQLite，多表行数据、索引及全文索引估算分别归属具体作用域，默认工作区 100 MiB、全局 500 MiB。`kb.observe.summary` 的 `storage` 分开报告内容估算 `estimated_bytes`、内容限额 `limit_bytes` 与运营账本 `ledger_bytes`；内容限额只统计内容行。`kb_audits`/`kb_ops` 是有界运营账本，不占内容配额，因此旧库超限或内容额度用尽时，审计/运维记录也不会阻塞内容写入、导出或清理。审计每 scope 保留最近 1024 行，操作回执每 scope 保留最近 256 行且合计不超过 4 MiB（不含组织整理记录与进行中整理请求的候选回执；组织整理仍受自身每来源 128 条上限约束）。`kb_ops` 每条最多保存 64 KiB 的响应：超出时存有界重放投影并附 `_pa_ledger`（原始字节数与 SHA-256），更早的 operation_id 不再逐字节重放。共享页和 WAL 无法准确归属，这不是整个数据库文件的硬上限。普通事务的内容净增长超限会整体回滚；旧库超限仍可读取和做必要清理。现有显式内容上限仍独立生效。

kb.scope.archive/restore 仅 workspace，严格 confirm=true、可选非 nil operation_id。相同状态 changed=false，仅真实跃迁写审计；重复 operation 回放原响应，异参冲突。真实跃迁在同一 IMMEDIATE 内检查活动 run、未消费输入、成员/派发/后台作业和 merge job；该 KB-local 入口的忙状态仍是观测计数，不替代独立 workspace.archive 的完整执行准入。归档禁止 KB 写，保留读/search/revisions/proposals/audit/export；恢复保留 UUID/revision，不批准提案或恢复 Grant。

<a id="kb-merge"></a>

kb.merge.preview/plan/apply/list/get/cancel 支持 workspace→global，默认 create-only，另有 conservative_v1 历史映射更新、explicit_v1 显式目标映射及 primary_groups_v1 主来源分组。当前来源的 create-only preview 无需 Grant；update preview 和 plan/list/get 需 global read，apply/cancel 需 global write，并在执行期间重查。其他工作区来源还需下述独立读取授权。冻结 canonical source digest、预分配 UUID、分类/tag/evidence/relation 映射；每步验证源和目标完整性。源变化、失去 Grant 或取消可留下 partial，失败不伪称 completed；cancel 使用 expected_revision。

preview 的源摘要、目标映射/冲突和容量统计在同一只读事务中取得，避免并发提交使一份预览混合不同版本。update preview 持有 read Grant 完成实际读取，与撤权按 Grant→Store 顺序串行；纯源预览不读目标内容，仍无需全局授权。错误退出会释放读事务，不阻塞后续写入。预览不预留执行权，plan/apply 继续检查各自的版本、忙状态与授权。

当前工作区来源在生成新计划、开始应用与每个应用单元取得短期独占维护保护，并持有到 SQLite 提交完成。尚未落库的运行、工具、成员或管理票据也会阻止准入；保护期间不能接纳新执行或生命周期变更。审核等待不持有保护，每步重新检查主会话、待处理输入、成员、派发和后台作业的持久状态。其他 workspace 的活动不会阻塞本工作区的合并，也不会被本次操作收尾。预览 busy 是瞬时观测，不能代替写入时的检查。

准备或开始前遇忙返回 kb_merge_source_busy：新计划不残留任务，已有计划保持 planned。步骤之间遇忙记录 partial 并停止后续目标写入，已应用单元保留，显式重新确认后可继续且不重复写。错误退出释放维护保护；同 operation 的已保存计划及终态应用结果先回放，不因当前有执行票据而重新申请写入准入。此保护不更改工作区归档状态或恢复授权；归档来源须另行明确选择；其他工作区来源的准入边界见下文。

现有合并任务只选择 active 条目，include.drafts/proposals 仍拒绝；草稿与待审来源使用下述独立只读入口。create-only 分配目标新身份；显式 update:{} 使用 conservative_v1，update.source_item_ids 可限定非空的已选源子集。更新只采用唯一历史映射，历史目标缺失、映射歧义及版本冲突会明确失败。同一来源的活动合并任务互斥；应用按目标 revision 和摘要校验。标量字段与分类替换，tags/labels 并集，证据/关系按历史映射 upsert，目标独立证据/关系保留，源删除不传播，已有来源且无变化时不新增修订。

preview/plan 可传顶层 item_mappings，且不能同时传 update。每项严格为 source_item_id、target_item_id、expected_target_revision；最多 64 项，UUID 非 nil，目标版本为正 SQLite 整数，同批源和目标各不重复。源必须属于本次选择，目标必须是 global 的已有 active 条目；缺失、停用或版本不符明确失败，不建立计划。不传 item_ids 仍选择当前全部 active 源，未映射的已选条目按 create-only 处理；WebUI 只选映射行对应的源，避免顺带合并其他条目。

显式选择允许同一源先后并入不同目标，也允许不同来源分批并入同一目标；已有目标保留 UUID。同批多源同目标使用下述独立分组模式，必须明确指定主来源。证据历史限定到选中目标条目，关系历史限定到两个选中端点；不复用其他目标的历史映射。既有映射的证据/关系被独立修改或删除时仍报冲突。标量和分类按源替换，tags/labels 并集，目标独立证据/关系保留。源内容保持不变，源删除不传播为目标删除。

primary_groups_v1 在 preview/plan 顶层接收 item_groups，与 item_mappings/update 互斥。每组严格为 source_item_ids、primary_source_item_id、target_item_id、expected_target_revision；全批最多 64 个来源，每个来源只属于一组，各组目标不同。主来源必须是本组成员，目标为已有 global active 条目且版本匹配。本次所选 active 源集合必须恰好等于所有分组成员；省略 item_ids 仍表示来源的全部 active 条目，不能顺带新建未分组目标。每批仍只从一个已选来源工作区读取，可包含单成员组。成员和组排序规范化后冻结，变更主来源、成员或目标版本必须重新规划，不能复用原 operation_id。

主来源提供标题、正文、过程、结构、关系说明、置信度及分类路径；仅创建这些主分类所需的祖先。标签和关联标签取所有成员与目标的并集，证据/关系按各自来源映射合并，保留目标独立内容。每组在一个保存点内写入目标、集合、修订、审计及所有来源 unit；目标条目至多增加一次修订，所有成员记录相同 applied_revision。任何组内失败均回滚整组；先前已完成的组保持。关系仍按独立单元应用，更新已有关系按原规则增加端点修订。只有目标当前修订确由本任务关系更新产生时才允许这次版本差异；更早的同任务修订不能放过后续独立编辑。恢复或下一步发现这种过期则标记 conflict、拒绝后续写入，保留独立编辑与已完成单元。重启/重复应用不会重做已完成组，取消保留所有已写成员的来源记录。

分组使关系两端变为同一目标、多个来源关系变成相同目标关系键，或原无环关系投影后形成环时，preview/plan 返回 kb_merge_group_relation_conflict，不保存任务。错误包含 total、limit=20、truncated 和最多 20 个 source_ref/code；code 区分 kb_merge_group_self_relation、kb_merge_group_relation_collision 与 kb_merge_group_relation_cycle。无环约束沿用 causal/composition/dependency 的存储端点方向，association 环仍允许。用户须调整分组后重新预览，不会隐式舍弃关系或选覆盖顺序。新建/更新关系还在各自写事务中复查当前目标路径，防止之前的关系单元或独立目标路径组合成环；冲突回滚该关系并保留已完成单元。

分组 target_changes 每个目标只有一行，source_item_id/source_revision 指主来源，group_sources 列出全部成员的身份、版本和 append_source；行级 append_source 表示任一新来源。逐项集合包含次来源的标签、证据及关系，完整集合分页以主来源 source_item_id 查询；保存的 plan_digest 同时绑定全部成员。来源 units 计数不等于目标写入次数。WebUI 仅在声明 primary_groups_v1 时提供默认关闭的分组选项，多成员组未指定主来源不能预览；变更成员或主来源清空旧计划，撤权保留模式但清空选择，旧 Core 不把分组请求降级成其他模式。

target_changes 为每个显式映射返回源/目标身份和版本、append_source、标量与分类的替换摘要、集合策略及 collection_changes。替换值只保留前 128 个 UTF-8 字节以内的完整字符，附完整值字节数、SHA-256 和 truncated；这不是完整正文备份。摘要在计划中保存，get/apply 返回原摘要。显式 preview/plan 序列化响应最多 512 KiB，超限拒绝并要求缩小选择；计划失败回滚，不残留任务。

collection_changes.version=1 分别列出 tags、related_labels、evidence、relations。每项给出 source_ref/target_ref（关联标签为 null）、action、before/after 摘要；action 区分 add、update、unchanged、retain、conflict，不把独立目标内容计为新来源，也不把冲突当作可写更新。标签使用计划中的实际目标 UUID，证据和关系使用同一计划的来源映射；关系端点及证据引用转换为目标身份，入边和出边均纳入对应目标的保留检查。同一关系可列在两个端点下，逐条目计数不能直接相加。

每类集合的公开摘要保存完整 total 和各 action 计数，显示最多 20 项，优先列冲突、更新、新增，再列已有/保留项；超限明确 truncated=true。新计划另存全部逐项记录，供下述独立接口分页读取。每个值沿用前 128 个 UTF-8 字节以内摘录及完整值字节数/SHA-256，单个显式响应继续受 512 KiB 限制。预览与计划都从实际 MergePlan 生成差异，不另猜映射；计划保存该结果，get/apply/重启后返回原记录，不根据目标当前内容重算。旧计划没有 collection_changes 时保持可读，并提示未保存逐项明细。WebUI 校验版本、计数、身份、截断及前后值一致性，按类展开，以纯文本显示；撤权清空和未知结果对账规则不变。

完整集合分页使用独立 capability/RPC kb.merge.collection.query。请求必须带 job_id、plan_digest、expected_details_digest、source_item_id 和 collection（tags/related_labels/evidence/relations），offset 默认 0，limit 默认 20、范围 1..20；跨工作区仍须显式 source_workspace_id。拒绝未知字段、空 UUID、错误指纹及越界分页。每页都在原有联合授权锁内检查 global read 和所选来源 read，任务只从已解析来源的 namespace 读取；没有自动授权或重试。

新显式计划在现有任务记录中原子保存完整集合记录，绑定 job/plan、来源 workspace/scope、目标 scope、源/目标条目及版本，并计算规范 JSON 指纹。单任务保存预算为 1 MiB（含结构开销），生成过程中累计检查，超限 kb_merge_quota 回滚任务、units、mappings 和操作记录。无 schema 迁移；plan/get/apply/list 仅公开 collection_details={version:1,digest} 元数据及原有前 20 项摘要，不返回隐藏完整记录，列表逐条处理任务以限制内存。响应明细仍使用 128 字节以内的摘录和完整值指纹，完整逐项读取不等于原始正文备份。

分页返回 version、job_id、plan_digest、details_digest、来源 workspace/scope 和目标 scope、条目身份及版本、collection、total/counts、offset/limit/next_offset 与 entries。到末页 next_offset=null，offset=total 可读空页，超过 total 拒绝。先核验保存记录指纹和身份，再按固定顺序切片；不会读当前目标重新计算差异。指纹不匹配报 kb_merge_collection_stale，旧任务未保存记录或记录损坏报 kb_merge_collection_unavailable。旧任务的普通 get/apply 兼容，缺失明细不补造。

WebUI 在已保存计划且具备新 capability 时提供“读取完整明细”和前后页；预览仍只展示摘要。每次最多显示一类集合的一页，校验页身份、指纹、计数和条目结构，标明“计划前/计划后”。来源、权限、连接、会话、计划或能力变化立即清页并丢弃迟到结果；旧 Core/旧任务明确提示不可分页。

关联标签并集按数据库 label_key（Unicode 小写）去重，已有目标键保留目标拼写，只追加新键；历史映射和显式映射共用此规则。大小写变体不会触发唯一键冲突，也不会仅为同一键的拼写差异新增目标修订。源内容不变。

首个显式来源即使正文相同也追加 source 修订；后续同来源无变化为 skipped，不增加 revision。已应用 jobs/units 保留各来源，独立于条目修订保留窗口；来源引用不授予源文件访问权。规范化映射进入 operation 参数与冻结的 selection/target/plan 摘要；排序变化可回放同一 operation，不同目标不能复用该操作标识。计划和每步应用继续执行版本校验、授权和恢复协议，进程重开保留计划但不恢复 Grant。

WebUI 按 summary.merge_update_modes 显示显式入口，与历史更新模式互斥。当前源从列表页选择，其他工作区源从独立授权后的元数据页选择；目标元数据按 20 项分页显式读取；每行保存读取时的 UUID/revision，不允许手输版本。增加、移除或切换模式会清空旧预览和计划；上下文/连接/授权变化清空目标缓存，撤权保留所选模式但不回退为 create-only。旧响应、错配目标/版本/计划单元拒绝；执行结果未知仍使用原任务对账屏障。

summary.merge_source_modes 声明 current_v1、archived_v1、cross_workspace_v1。preview/plan 可显式传 allow_archived_source=true，从当前身份下已归档的 KB 或完整工作区合并 active 条目；默认 false 仍拒绝归档来源生成计划。不传或传 false 保持旧 operation 摘要，旧计划不能在 apply 时追加该字段取得权限。该选项只放开合并来源，普通编辑、提案审核、目标归档、全局 Grant 和执行准入检查继续生效；不增加跨工作区读取权。

显式选择在 selection.source_policy 中保存 version=1、allow_archived_source=true、workspace_id、scope_id、workspace_revision、workspace_lifecycle 和独立 kb_archived。source_digest 在内容摘要外绑定这些事实，preview/plan 的 source_snapshot 同样携带策略；计划摘要还绑定完整 selection。preview 后绑定状态变化，plan 返回 kb_merge_plan_stale 且不建立任务。apply 使用保存的策略并在同一事务中重读来源状态；与计划不一致报 kb_merge_source_policy_stale，开始前记 conflict，步骤之间记 partial，尚未执行的目标单元不写入。格式、身份或版本非法的保存策略拒绝，不静默降级。

归档来源仍须空闲，包括待处理输入；选项不会消费排队输入、停止其他活动或自动恢复来源。工作区执行保持关闭，源条目、提案、修订和控制状态保持不变。待处理合并继续阻止 KB/工作区恢复，须完成或明确取消；取消保留已应用目标。重启保留策略与任务，不恢复 read/write Grant 或执行权。来源策略不授予文件访问；其他工作区须另行选择并授权。

WebUI 仅在 archived_v1 可用时显示默认关闭的来源选项。切换选择清空本地预览/计划；旧连接或上下文不能发送旧选择。预览校验来源身份、摘要和归档事实，计划及结果须保留相同策略。已保存任务可显式读取后应用或取消，按钮提示保留来源归档状态；普通 KB 编辑仍禁用，结果未知继续使用原任务对账屏障。

其他工作区来源限同一 DataDir。kb.merge.sources 提供按 UUID 排序的身份目录：after 为可选非空 UUID，limit 为 1～20；返回当前身份、来源 workspace/scope UUID、revision、生命周期、KB 归档及最多 1024 个 UTF-8 字节的路径显示和截断标记，不返回内容或统计。此目录不需要 KB Grant，不创建 scope、不访问来源路径，也不改变在线工作区身份。

grant.grant 的 target=workspace_kb 只接受 scopes=[read]、source_workspace_id、source_scope_id、expected_source_revision、confirm=true 和新的 operation_id。授权绑定当前客户端、消费工作区及来源工作区/scope；来源版本用于确认时校验，不是自动续期或版本锁。每登录最多 64 个活跃来源、128 个确认操作及 128 条描述性历史；同参数重试回放原授权，撤销后旧确认不能恢复权限。grant.list 在 workspace_kb 中独立返回 grants/history，grant.revoke 通过 grant_id 撤销并发送该客户端的私有通知；关闭客户端、退出或 Core 重启清空权限和记录。授权不扩展普通 KB、历史、模型或文件读取范围。

六个合并 RPC 均可指定 source_workspace_id；不传/null 保留当前来源语义，显式传当前/空/未知 UUID 拒绝且不回退。外部来源的每次 preview/plan/list/get/apply/cancel 都需来源 read；纯来源 preview 无需 global Grant，更新 preview 及 plan/list/get 另需 global read，apply/cancel 另需 global write。kb.merge.source.items 只提供该来源的 active 条目 id/title/revision/status，offset 有界、limit 为 1～20，返回 total/next_offset，响应上限 512 KiB；每页独立检查来源 read。

外部来源的 selection.source_policy 固定 version=2，含 allow_archived_source 的明确布尔值及与 v1 相同的身份、版本和归档字段；内容、来源策略与计划摘要共同冻结。归档来源仍须显式 opt-in，apply 使用保存策略并在开始及每步重新读取来源事实。旧当前来源计划可在停机切换后按原来源 UUID 显式恢复，仍须新的来源和全局授权；旧 operation 的兼容摘要不变。所有 KB operation 回放同时校验保存的 scope，跨工作区复用同一 operation_id 不会返回旧作用域内容。

来源与全局授权由同一锁保护，保持 Grant→Store 顺序，读取或单步事务结束前撤权不能插入。应用中失去任何所需授权时停止后续单元、保存 partial，只返回 code、phase=step、job_id、source_workspace_id，不返回已保存的正文变更摘要；重新授权后须显式读取原任务再确认继续。当前 DataDir 独占锁及固定在线身份排除其他工作区的活跃执行所有者；其持久 run、输入、成员、派发和作业仍在写事务内检查。消费工作区自身的归档/执行票据不代替来源检查，也不阻止独立的手工合并；来源与目标的内容、归档、版本和停止条件各自核验。

WebUI 显式读取目录、选择来源并确认来源读取权；切换、撤权或上下文变化清空内容和映射缓存。授权与全局读写分开，来源不可借旧快照恢复；旧连接响应、错配身份或旧能力被拒绝。选定来源在失败/重连时保留，只有明确选择才能回到当前工作区；应用/取消的未知结果仍保留原任务对账屏障。源条目、提案、修订、归档和会话控制始终保持不变。

WebUI 不计算 digest、不保存 Grant或自动授权。apply/cancel 的不确定结果设置对账屏障；仅重新 list 找到原 job，再 get 匹配 id/digest/完整 units/mappings 才可解除。另一 job 不能解除；页面重载会丢失客户端屏障，服务端仍执行自身校验。

<a id="kb-merge-candidates"></a>

已生效、草稿与待审来源的目录和摘要预览分别由独立 system.info capability/RPC kb.merge.candidate.list 与 kb.merge.candidate.preview 提供。它们只读来源，不读取 global 目标、不建立计划或批准内容；当前来源无需 global Grant，其他工作区每次读取仍持有同一来源 read 授权锁。两个入口均接受可选 source_workspace_id 和默认 false 的 allow_archived_source；归档来源须显式选择。返回 version=1，来源策略统一为 version=2，绑定 workspace/scope、工作区版本、生命周期、KB 归档及归档选择。

list 必须指定 kind=draft/proposal/active，offset 默认 0、上限 1000000，limit 默认 20、范围 1..20。按 UUID 排序，只列明确类型的条目或 pending_review 提案的身份、版本、标题摘要及提案目标/基准/候选摘要。active 由独立能力 kb.merge.candidate.active 声明，必须显式读取和选择，不自动加入草稿/提案集合。total 与 next_offset 是本次读取的真实分页统计；分页不冻结整个目录，预览重新核对每个已选版本。

preview 必须携带 expected_source_scope_id 和 1～64 个显式 candidates；每项严格为 kind、id、expected_revision，proposal 另须 expected_candidate_digest（64 位小写十六进制），draft/active 不接受该字段。拒绝重复身份、空 UUID、非正/越界版本及未知字段。类型/UUID 排序规范化；在一次只读事务中核对来源策略、候选状态、版本、提案已存与重算摘要、基准及排除计数。来源身份变化报 kb_merge_candidate_source_mismatch，候选变化报 kb_merge_candidate_stale，要求重新选择。

条目预览分别使用 draft_snapshot/active_snapshot，状态必须与所选类型一致；包含完整字段、分类路径、标签、证据和全部关联关系的摘要；不沿用普通详情的 200 条关系显示上限。提案仅显示明确提出的 patch 字段，省略字段不补成空值；同时返回 reason 和 base 的目标/预期版本/当前版本/状态。基准变化标记 kb_proposal_base_mismatch，提案仍保持 pending_review；不完整的新条目提案不会创建条目。每行与整体均标记 requires_review=true，响应 read_only=true。source_digest 绑定完整来源快照，preview_digest 绑定选择、来源策略、各行及未纳入计数；它们不表示已保存或已批准。excluded 分别统计未选中的 active/draft/pending_review，已显式选择的 active 从排除计数扣除；选择 active 不批准其他提案。

完整快照合计最多 1 MiB，响应最多 512 KiB；每字段只返回 128 个 UTF-8 字节以内的完整字符摘录、完整字节数、SHA-256 和截断标记。超限分别返回 kb_merge_candidate_snapshot_limit/response_limit，要求缩小选择。WebUI 按类型显式读取，可跨页保留最多 64 项选择；改选即清空旧预览，来源/连接/会话/权限/能力变化清空内容并拒绝迟到响应。列表或预览失败清理旧选择与身份绑定，下一次显式读取可接受新版本，不自动重试。同一预览的授权刷新保留字段展开状态，文本仅按字面展示。旧 Core 不显示入口，也不退回自动合并。

完整字段读取使用独立 capability/RPC kb.merge.candidate.content。请求携带来源选项、expected_source_scope_id、预览中完整的 expected_source_policy、单个 candidate 引用、该行 expected_source_digest、field 及 fingerprint={bytes,sha256}。field 为预览明确列出的字段，proposal 另可读取 reason；省略的 patch 字段报 kb_merge_candidate_field_missing，不从当前条目补值。bytes 范围 0～1 MiB，两个摘要须为 64 位小写十六进制。offset 为 UTF-8 字节偏移、默认 0；limit 默认 16384，范围 4～16384，拒绝未知参数、越界及落在字符内部的偏移。

每片在同一只读事务内重新验证完整来源快照、来源策略、候选状态/版本/摘要、提案基准和字段指纹。来源策略变化报 kb_merge_candidate_policy_stale，来源快照或字段指纹变化报 kb_merge_candidate_content_stale；原有身份/候选过期错误仍适用。响应绑定相同来源、candidate、source_digest、field 和 fingerprint，包含 format=text/json、offset/limit/next_offset/eof/text，并保留 read_only/requires_review=true。字符串返回原文，其他字段返回规范 JSON 文本；只向完整 UTF-8 边界截取，offset 等于总字节数返回空末片。完整来源仍受 1 MiB 快照预算限制，逐页重新检查来源授权，不读取或写入 global。

WebUI 在截断字段下提供显式“读取完整内容”，同一时间展示一个字段的一片原文，可重读首片、前后翻片。正文、集合 JSON 与提案原因都按字面呈现，显示完整字节数和当前位置，不自动读下一片或拼接。缺能力时保留摘要，不发送原文请求；预览、连接、选择、来源或权限变化清空页面并拒绝迟到结果。来源过期同时清除旧候选选择，须重新选择和预览；同一结果的普通授权刷新保留分片及字段展开状态。

保存待审目标方案使用独立 capability/RPC kb.merge.candidate.plan。请求携带来源选项、expected_source_scope_id、完整 expected_source_policy、expected_preview_digest、显式 candidates 和可选 operation_id；可提供互斥的 item_mappings/item_groups，source_item_id 对应已生效/草稿条目 ID 或提案的 target_item_id。来源选择和预览摘要必须重新核对；当前来源须 global read Grant，跨工作区还须独立来源 read Grant，两者持有至事务提交。复用来源空闲/维护门禁、任务配额、原子保存和幂等操作；保存不批准来源或写入 global 条目。归档来源须明确选择，目标仍须可写。

提案只在内存中展开：省略字段继承版本一致的来源条目，新条目提案缺分类则报 kb_merge_candidate_incomplete；基准变化报 kb_proposal_base_mismatch。同一逻辑条目同时选择当前条目版本及其提案报 kb_merge_candidate_identity_conflict。证据和出向关系按照提案的替换集合展开，所有来源基线收集完成后再处理出向替换，其他端点不能恢复已移除的关系。新增证据/关系使用提案身份及集合序号派生的稳定虚拟 ID；新证据未指定 captured_at 时固定采用提案创建时间，不使用每次规划的当前时间。虚拟对象只存在于内存和映射元数据，不写入来源。

展开内容、完整关系和来源标识纳入 source_digest，源策略和候选引用保存在 selection.candidate_source；目标 UUID、版本、具体映射及冲突仍由 plan_digest 冻结。未指定整理文本时，主来源提供单值字段；显式整理字段按下述独立待审文本处理。标签、证据和关系沿用集合合并规则，保留每个候选的来源。分组产生自指、关系重叠或环路时拒绝保存并列出冲突，要求调整分组。未选中关系端点、关系证据被替换后缺失、缺标题或认知三要素则列入方案冲突；不静默遗漏。继承基线在读取前检查资源下界，展开过程中及最终规范载荷继续检查 1 MiB 上限，完整响应最多 512 KiB。

方案复用 kb_merge_jobs 的 planned 状态，详细 get 返回 candidate_review：status=pending_review、requires_review=true、active_apply_allowed=false、原预览摘要、全部 origins 和来源展开字段摘要。摘要保存后不会被来源后续变化改写；来源和目标的业务内容、修订及提案状态保持不变。list/get/cancel 沿用合并授权和恢复契约，重开后需重新授权。现有 kb.merge.apply 及存储步进均以 kb_merge_candidate_review_required 拒绝候选方案，不能借旧入口绕过独立审核。

独立能力 kb.merge.candidate.edits 表示 plan 可选的 content_edits。它包含 1～64 项 {source_item_id,fields}，source_item_id 须为本次显式选择的逻辑来源；分组时只允许主来源。fields 至少一项，仅接受 title/body/process/structure/relation_summary 的字符串；标题须非空、无首尾空白且最多 1024 UTF-8 字节，认知三要素非空，正文可显式清空，其他文本各最多 1 MiB。重复/未知来源、次来源、未知字段、非字符串或空集合均拒绝，不允许借文本整理修改状态、分类、置信度或集合。

整理文本是目标的待审替换，未指定字段仍采用主来源；原来源及提案不被改写。按来源 UUID 排序后绑定操作摘要，相同编号改文本报 kb_operation_reused。selection.candidate_source.content_edits 只公开 version=1、完整编辑记录的 sha256 及逐来源字段摘要；完整编辑记录保存在任务私有摘要中，不随 list/get 返回。candidate_review.projections 始终保留原来源展开字段，目标阅读返回整理后的完整目标；原来源快照与整理文本合计受 1 MiB 预算约束，不能用短替换遮住过大的输入。

保存、重开阅读和最终应用都重新展开原来源，再叠加同一保存编辑记录；完整源/目标/计划指纹同时绑定两者。来源变化、私有编辑记录丢失或内容变化使旧方案失效，不回退到主来源原文。原子应用仍须全部目标确认、源/目标版本一致及有效授权。此入口只保存显式待审内容，不声明内容由模型生成；模型调用使用下述独立请求。

WebUI 打开此类保存任务时分别显示原来源与“整理后”的字段摘要，正文按字面显示；完整目标必须通过原有阅读与确认流程。独立能力消失会清空目标阅读和确认，并阻止应用。普通按主来源保存的请求拒绝意外包含整理文本的响应，不能把未经请求的改写当作成功。

WebUI 的候选目标默认“每个来源新建一个目标”，也可显式选择“分别选择已有目标”或“同一目标接收多个来源”。后两项复用已声明的 explicit_v1/primary_groups_v1；目标从 global active 元数据分页读取，必须有读取授权。来源限定为本次预览的已生效条目、草稿或提案，提案使用逻辑来源 target_item_id，状态仍为 pending_review。重复选中同一源条目的当前版本和提案、提案基准已变化、未给全部候选选择目标、多人组未指定主来源时不能保存；不静默遗漏来源或批准它们。目标列表刷新不自动替换已选择的版本，变更后需移除旧映射并重新选择。

候选分组中的单成员自动成为主来源；多成员须明确指定，增删成员会清除该组的主来源选择。来源选择、预览、上下文、授权、模式或能力变化清除对应目标选择，迟到的目标列表不会重新填入；没有自动降级到新建或另一种来源。已生效来源能力消失时保留所选类型并停止读取，清空选择、预览与确认；保存任务的完整阅读与应用也检查该能力，迟到结果不能恢复旧确认。保存请求绑定完整预览、目标 UUID/版本及主来源；返回的 selection、units 和 target_changes 必须逐项匹配请求和来源版本。默认新建请求也拒绝意外的已有目标更新响应。

保存结果未知时，用户再次点击沿用同一 operation_id；目标、分组或主来源改变则使用新的操作编号。已有未结束任务时先明确重读或取消，页面不自动保存、批准、应用或授予权限。保存后显示目标变更、完整目标阅读和冲突，可重读或取消；同一结果的普通授权刷新保留展开状态。模型整理通过下述独立请求生成新待审方案，仍沿用完整阅读与明确确认边界。

完整目标阅读使用独立 capability/RPC kb.merge.candidate.review，请求包含可选 source_workspace_id、job_id、plan_digest 和方案内的 target_item_id。新保存的候选方案在同一事务内冻结每个完整目标的指纹；目标内容取主来源单值字段，集合采用最终目标映射 ID，并保留目标独立标签、证据和关系。复用标签使用 global 中的实际名称；入边和出边均参与。所有目标的展开内容总计最多 1 MiB，超额则整个保存事务回滚，摘要响应最多 512 KiB。指纹持久化，正文不额外复制到作业元数据。

review 返回来源/目标身份与摘要、主来源及全部来源 ID、目标动作/原版本、冲突、完整字段指纹和 review_digest；它描述拟应用内容，不表示已写入或通过审核。planned/cancelled 候选方案均可读。旧方案没有冻结完整目标指纹时返回 kb_merge_candidate_review_unavailable，须取消未结束方案并重新保存；不以当前目标补造历史。每次读取在同一只读事务重新展开所选来源、重建计划并核对源/目标/映射及完整目标指纹。所选内容、提案基线、来源策略、目标版本、保留集合或复用标签名称改变均拒绝；无关候选数量变化不使原选择失效。

kb.merge.candidate.review.content 使用嵌套 review（同上述请求）、expected_review_digest、field、fingerprint={bytes,sha256}、offset 和 limit。字段为 title/body/process/structure/relation_summary/confidence/status/category_path/tags/related_labels/evidence/relations；文本保持原字节，其余以 JSON 编码。默认每片 16 KiB，limit 允许 4～16384，offset 必须落在 UTF-8 边界。每片重做完整版本核对，返回同一请求绑定、review_digest、指纹、格式、字节范围、text 与 eof。两个 RPC 均需 global read，跨工作区还需当次有效的来源 read；授权持有至事务结束，读取不改作业、来源、目标或提案状态。

WebUI 从已保存任务选择目标后显式“核对完整目标”，再按字段读取首片/上一片/下一片。片段逐字显示，不解释 HTML、不自动加载或拼接。任务、会话、连接、能力或权限变化清除内容并丢弃迟到结果；隐藏整个合并区域时也清除已读原文。相同授权刷新保留展开和当前片段。读取失败须显式重新核对，仍不能调用已生效条目的应用入口。

独立应用使用 capability/RPC kb.merge.candidate.apply。请求严格包含可选 source_workspace_id、job_id、plan_digest、expected_revision、target_reviews、非空 operation_id 和 confirm=true。target_reviews 为 1～64 项 {target_item_id,review_digest}，必须逐一对应完整目标阅读返回的摘要，恰好覆盖全部目标；按目标 UUID 排序规范化，拒绝重复、缺失、额外目标或未知字段。确认不接受新的归档选项、目标映射或主来源，全部取自保存方案；源草稿和待审提案不批准、不发布、不改写。

每次应用及成功结果重放都要求当前 global read/write；跨工作区还要求来源 read，三者由同一授权锁保护至事务结束。只有版本匹配、未取消的 planned 候选方案可首次应用，旧 active 入口仍拒绝它。服务端在 IMMEDIATE 事务中检查来源空闲/维护门禁、目标可写、保存的来源策略、候选/提案基准、全部目标版本、映射、集合与完整目标指纹。方案有冲突则报 kb_merge_candidate_conflict；确认范围或任务版本不符报 kb_merge_candidate_confirmation_stale。旧方案无完整目标指纹时拒绝，不补造确认。

候选计划受 64 个来源及完整内容合计 1 MiB 的既有预算约束，本入口一次事务写入全部条目/分组、证据、关系、来源记录、修订和结果。复用正常合并的写入与配额检查，但来源取已重验的内存候选投影；提案虚拟对象不要求在来源库落地。提交前再读取实际目标的完整字段，与刚确认的内容逐项比较；不一致报 kb_merge_candidate_projection_mismatch 并整体回滚。版本、权限、配额、关系或存储失败均不留下部分应用，任务保持原状态，可取消或调整后重新规划。取消与应用按事务先后生效，不能中断已开始的原子事务。

成功响应为 version=1、applied=true、atomic=true、operation_id 及完整 completed job。详细 job 增加 candidate_application，保存原操作编号、源/目标/计划摘要、确认时和完成后的任务版本、全部 target_reviews、确认时间及 source_unchanged=true；原 candidate_review 保留保存时的待审快照，不改成源提案已批准。该结果和业务写入在同一事务持久化，schema 不变。中断在提交前则整体回滚，提交后则可用原参数/原 operation_id 重放原结果，或显式 get 读取确认记录；重放是历史结果，不代表目标未被后续编辑。改参数复用编号拒绝，重启不恢复 Grant，不自动续行或应用其他任务。确认记录通过 job.get 读取，审计列表增加 merge.candidate.apply，审计详情仍遵循已有白名单。

WebUI 为候选计划提供独立的逐目标确认和最终应用操作。每个目标先读取保存方案的完整摘要；未截断字段已完整展示，截断字段必须按字节顺序读完所有分片，再明确点击确认本目标。阅读只保留当前分片和每字段已覆盖字节数，不拼接或缓存另一份完整正文；确认仅保存目标 UUID 和 review_digest。所有目标均确认、无冲突且当前全局读写及来源权限有效时，才允许明确应用整批。重新核对某个目标或该目标字段读取失败会撤回它的确认；打开任务、会话/连接/权限/能力/来源或任务版本变化会清空本地确认。

最终操作调用独立 candidate.apply，带当前任务版本、全部确认摘要及新 operation_id。成功响应必须匹配原计划、源/目标摘要、来源选择、分组主来源、全部单元/映射绑定和确认记录；仅完整 completed 结果显示完成记录，随后完整目标阅读入口关闭，原来源快照仍作为历史记录。应用结果未知、响应不匹配或在途上下文变化时，复用列表→原任务详情对账屏障，禁止重复写入和取消；先确认列表中的原任务，再打开同一任务的完整详情，核对原摘要、版本和确认范围后解除。原任务仍 planned 时须重新阅读并确认，completed 时显示持久确认记录。明确的授权前置拒绝清空相应授权与内容缓存，不误记为未知写入。页面不自动重试、授权或批准源提案。

<a id="kb-organization"></a>

### 一次模型整理

独立模型整理通过 kb.merge.candidate.organize、.organize.get、.organize.cancel、.organize.list 提供，仅同时接入 KB 与 Runtime 的 Core 宣告这四项能力；普通模型工具不增加此入口。organize 必须指定 operation_id、session_id、selection={provider_id,model_id}、job_id、plan_digest 和 expected_revision，可选 source_workspace_id 与最多 4096 UTF-8 字节的 instructions。输入是无冲突的 planned 候选任务，冻结原来源及拟定目标字段；模型只整理 title/body/process/structure/relation_summary，不能改变分组、主来源、目标映射或集合。输出须为严格 JSON、每个主来源恰好一项且五项文本齐全，仍受待审文本限制。固定输入最多 2 MiB、请求正文最多 3 MiB，不截断来源来凑配额。

启动需要当前消费工作区及记账会话可用、源工作区空闲、有效 global read；跨工作区另需当前客户端的来源 read。模型请求独立于普通对话，不继承其历史、工具或自动审批。它复用记账会话的累计预算，purpose=kb_organization，最多发送一次，超时为 Runtime 单轮上限与 300 秒的较小值；无效输出和传输失败也不重试。未发送按 not_sent 结算，实际 usage 保留，缺失值不伪造为零。保存输入/输出意味着这些材料成为记账会话的显式审计资料；audit.note 引用完整请求及 Completion 资产，回放/导出保留并校验其依赖，不将其自动注入后续普通模型上下文。

返回 prepared 后，通过 .get 查询 operation_id（跨工作区同时带 source_workspace_id）。状态为 prepared/requesting/ready/completed/failed/cancelled/interrupted；公开结果只含身份、模型选择、时间、指纹、失败码及 candidate_job_id，不返回正文。相同编号同参数只对账，参数变化拒绝；重启、调用方消失或后台任务中断均不自动重发。每来源最多 128 条整理记录、同一实例内最多 8 个请求，单来源同时只允许一个未完成整理。get/cancel/list 仍检查当前读取授权，旧标识或恢复记录不恢复 Grant。

模型发送前（含 Provider 启动后的最终准入）和保存前重新检查停止及权限。session.stop、Runtime 退出和 .cancel 会取消对应请求；已提交的结果保持 completed，取消不撤销已提交方案。保存时重验会话、源空闲/策略、父任务版本及冻结源/目标。成功在一个事务中创建新的 planned 候选并取消父任务，保留父方案内容及取消状态，维持单来源只有一个可执行待审任务；失败回滚，父任务保持原状。只授予读取权即可保存待审方案，实际应用仍需 write、完整目标阅读和逐目标确认。子方案提交后状态写回中断时，get 按绑定父任务与候选参数的独立操作记录恢复完成状态，不重发模型或重建方案。存储故障要求重启恢复，结果未知时先查询原编号。

organize.list 严格接受可选 source_workspace_id、after（非空 UUID）及 limit（默认 20，范围 1～20），按操作 UUID 升序返回当前来源的有界元数据页。响应含 version=1、source_workspace_id/source_scope_id、read_only=true、after、limit、total、next_after 和 operations；末页 next_after=null。它不返回整理要求、输入正文或私有方案参数；逐条解码私有记录，读取全程持有当前授权。查询先对账已提交子方案，再将当前实例中无运行任务的未完成记录标为 interrupted；旧实例未完成记录也按中断显示，不重发请求、不应用目标。分页是当前记录列表，不是冻结的历史快照；可从首页重新读取。

WebUI 从无冲突的已保存候选方案发起整理。用户明确选择启用的模型，可填最多 4096 UTF-8 字节的要求，费用记入当前选中的可用会话；该选择不修改会话默认模型。启动立即清空旧目标阅读与确认，处理中、结果未知或已替换的旧方案禁止应用/取消；完成后明确显示旧方案已替换，只提供“打开待审方案”，不自动打开或应用。停止只发送专用 cancel，已提交结果保持可审核。

页面重开后可“读取整理记录”，每页最多 20 条；选择记录时重新 get，结果通过原有任务详情入口打开，再逐字段阅读并确认。列表、查询和停止不调用模型，也不在浏览器存储完整正文或整理要求；结果不明时只查询原操作，不自动重发。来源、会话、连接、权限或能力变化会清空旧视图和草稿，迟到响应不恢复内容或确认。同一登录客户端刷新页面时可以通过新一次 grant.list 读取仍有效的授权；撤权、客户端关闭或进程重启不能由记录恢复权限。

kb.export/options/status/cancel/asset 是只读 ZIP 导出，绑定 scope+subject；每个 global 请求重查 read Grant。开始须 confirm，异步 building；包含 manifest、categories/tags/items/evidence、relations/revisions/proposals JSONL，稳定排序与逐文件 hash。私有临时文件、TTL、分页与取消复用 ExportService，重启后失效；不是完整备份、导入或自动上传。

<a id="kb-audit-detail"></a>

### 审计列表与详情

kb.audit.list 严格接受 scope、可选 item_id/action/actor、offset≤1e6、limit 1..100（默认 20）。item/action 精确匹配，按 created_at DESC,id DESC，返回过滤后 total；行仅 id/operation_id/item_id/action/actor/created_at，不读 result_json/digest/正文。item_id 不要求条目仍存在，不代表完整条目历史。读取不写审计。

kb.audit.get 使用独立 capability，同 scope read Grant 先于读取。严格 scope? 和非 nil id；只支持 proposal.create/approve/reject、scope.archive/restore 五类 action。result 按 action 白名单验证，拒绝额外/缺失/错误/超限字段，不对畸形数据静默清理。result_json≤65536 字节；digest 覆盖 action/scope_id/item_id/actor/result/scope，不覆盖 id/operation_id/created_at。integrity=verified 仅表示该摘要一致，不证明真实性或当前状态。其他 action 返回 unsupported，不泄露原 result。

UI 详情需要 list 与 get 两项能力，显式打开/重读；筛选、翻页、scope/session/capability 变化关闭详情，错行和迟到响应拒绝。仅展示安全有界文本，无详情写入或原 SQL 入口。

<a id="kb-audit-actor"></a>

### actor 精确过滤

actor_filter 是独立 system.info capability。actor 缺省不筛选，显式 null/空串/非字符串/超限拒绝；最多 128 Unicode scalar、512 UTF-8 字节，保留空白/大小写/Unicode 原串。外层 DTO 后先同 scope read Grant，再校验 actor；SQL 参数化 BINARY 精确 AND，COUNT 与 SELECT 同过滤。UI 空输入表示未设置，修改过滤仅清空旧页/详情，显式读取后生效；响应每行必须匹配冻结 actor。

<a id="team-current"></a>

## 团队执行与通知

### 派发与收尾

team.member.invoke 与 team.task.save 的 tools 默认 false；assignment_mode 默认 manual，只有显式 auto 才入队。team.task.claim_next 是内部显式 manual 队列：只领取 assignment_mode=manual、无 owner 的 pending 任务；assignment_mode=auto 的任务由自动派发器处理，claim_next 返回 null，直接 claim_task 返回 team_task_not_claimable。owner reservation 不自动派发。task/message/run/dispatch 在同一 IMMEDIATE 准入，mark_dispatch_running 成功才调用 Provider。

claim_next/claim_task 在同一 IMMEDIATE 事务为 in_progress+owner 行写入 schema 34 的 team_task_claims 持久标记。启动恢复只释放同时满足 status=in_progress、owner 非空、marker 的 team/member 与任务行一致、且没有任何 team_member_runs 或 team_task_dispatches 行的任务：回 pending、清 owner、revision+1、删除 marker，并写一条 team system 消息。没有 marker 的合法预留（操作者先用 team.task.save 保存为 in_progress+owner，再调用 team.member.invoke）绝不释放；有 run/dispatch 的行按既有 orphan/blocked 恢复处理。任务完成、失败/blocked、取消、释放或换 owner 时删除 marker；标记写入与任务 CAS、标记删除与终态写入都在同一事务内。

自动派发和绑定任务的手动运行共用 finalizer：首次成功将 in_progress+同 owner 的 task 转 completed，失败/停止/重启 orphan 转 blocked，清 owner 并 revision+1。CAS 只匹配 status/owner，外部已变任务不覆盖；task-less、late、重复 finalizer 不改 task 或重复通知。终态 dispatch 只能补 late evidence，不复活 run/completion。失败不自动重派，leader 须显式保存任务。

auto_dispatch、member tools、task_invoke 和各 wake 能力分别按 recovery、runtime readiness、停止状态及对应存储能力广告；UI 不推断缺失字段。team.activity 是短暂广播，持久结果由 history/completion 读取。会话工具的团队页显示当前会话的成员、任务与活动，并提供该会话自己的持久开关（经认证的 `team.mode.set`）。工作台右上角「设置」中的全局默认值只用于创建新会话（默认关闭）；保存全局值不修改现有会话。开启只在主请求中开放受限的团队工具。Core 持久记录设置；尚未冻结的主请求从当前状态构造工具表，关闭后最终存储准入同时拒绝新的模型侧成员创建和关联调用。空闲时，若有工具变更，仍可把模型可见通知纳入下一次主请求。运行中不插入历史通知（`notice_queued=false`），由下一份工具表或供应商动态工具声明体现变更，不把通知夹进旧前缀或拆开工具与结果。重复保存、纯文本模型及全局默认值修改不产生此类通知。并发设置／独占管理／控制写入尚未完成，或既有／在飞原生续接不允许改变工具表时，拒绝并保留原值；显式支持动态工具续接的 Responses 仍须满足其追加/停用规则。主模型可登记子成员，或交给刚创建的成员一次纯文本任务，同步接收结果；它计入会话预算，受父运行取消和时间限制。成员不会继承主模型的文件、网络工具或读取授权，也不能递归派生。关闭不取消正在进行的调用、不删除旧成员或历史、不触发自动派发。旧操作者 RPC 保持兼容，不在 WebUI 暴露人工派工表单。

`system.info` 的操作者能力 `session.settings.live` 表示上述运行中设置语义，同时适用于 `session.model.select` / `session.thinking.set`。两者仍保护未知结果、活跃生命周期与历史兼容性；提交只修改会话元数据，不刷新授权、不自动恢复。运行中成功回执含操作身份及 `metadata`，不会内嵌完整状态；客户端收到轻量 `session.state` 通知后按已有读窗对账。当前请求／重试保持快照，不把保存投影当作实际采样记录。归档、删除、恢复、提示词和其他独占管理门禁不变。

<a id="team-tools"></a>

### 成员工具循环

tools=false 保持单轮，tools=true 要求模型声明工具能力。manual/auto 共用 driver、冻结设置、预算、step/tool CAS 和 finalizer；预算耗尽失败，不退回单轮。基础 allowlist 为 file.read/file.list/file.glob/file.search/help，help 与执行共用 registry；写文件、命令、审批、个人计划和成员互发不可达；成员仅可向本团队 leader 发消息（见[点对点消息与定向等待](#team-p2p)）。

intent/prepared 在停止或恢复时结算 interrupted，started 缺确定结果按 unknown，以下 KB read 例外。无自动重放；迟到 result 须有 started_at，不能复活已结束 run/task。畸形 Provider 身份用 SHA-256 占位，超 256 KiB 参数使用有界诊断且不计合法调用。finalizer 失败保留证据并关闭自动派发；activity 不携带正文。团队 verifier 只验证结构，不代替完整会话回放/导出。

<a id="team-kb-read"></a>

### 成员 KB 读取

安装 KbService 后 registry 增加 kb.search/kb.item.get/kb.category.list，共 8 项。adapter 只调用 model_search/model_item_get/model_category_list，使用 model:session:<root-session> 和 workspace，拒绝 scope/subject 覆盖；无独立成员 Grant，不分享用户 global Grant。active-only、有界、归档可读；分类按 UUID 升序、after 游标和 1～20 limit 分页，包含空分类；内容仍为不可信数据。

KB read 走同一 intent→prepared→started→result 和预算门，effect=none，无 approval。dispatch 后取消等待真实 worker；Engine、stop/finalizer、startup recovery 均将无结果的 started KB read 结算 interrupted/none，不进入 unknown。其他工具保持自身恢复语义。

<a id="team-kb-proposal"></a>

### 成员待审核提案

proposal 服务可用时 registry 再增加 kb.proposal.create/kb.proposal.create_new，共 10 项；team.member.kb_proposal 和 team.get.kb_proposal 独立广告，read_only_tools 随之为 false。成功仅 pending_review、applied=false、requires_review=true，active 不变。

adapter 使用 slot.call_id 作为 operation_id。create 复用主 Agent workspace-only、active target、base_revision、单 target pending、有限 candidate/reason 规则；create_new 接受 category_id 与五项必填文本，分类须属于当前 workspace，只预留新 UUID 且 base_revision=null，批准前不创建 item/FTS/修订。两者共享标题 512、其他文本 8192、reason 4096 和 48 KiB 总限额，同 id 同参幂等、异参冲突；无批准、拒绝、证据/关系/集合/global 入口。准备为 allow/effect=unknown，成功 pending 为 confirmed，确定失败 none，dispatch 后存储不确定为 unknown。

unknown 使成员 run 失败、task blocked，不设置主会话 NeedsReview、不自动重试。所有收尾/恢复路径保留 proposal 的 unknown 语义；已 confirmed 不被覆盖。真实 late confirmed 只升级证据，不复活任务、通知或 active item；late failure 保留 unknown。

<a id="team-manual-task"></a>

### 手动任务绑定

team.member.invoke 的可选 task_id 只接受同 team、manual、in_progress、owner=member 的任务，input 必须逐字节等于 canonical task_input，tools 一致，且无先前执行历史和活动 run/dispatch。成员须 active、非 leader、无其他 running run；全部条件在写 user message/run 的同一 IMMEDIATE 内重查。

手动绑定 run.task_id 有值、dispatch_id=NULL、attempt=1，开始不改变 task；成功/失败按上述 finalizer 结算。运行中拒绝 team.task.save，执行后不允许原手动任务重试/重派，须创建新任务。RPC 不接 expected task revision，UI revision 比较只作 stale 提示，不能代替权威事务校验。

<a id="team-redispatch"></a>

### 受限重派

`team.task.redispatch` 是独立能力，不是 RPC。失败后须经 `team.task.save` 使用原 ID 与当前修订显式提交，不自动重派，最多初次加一次。仅允许 `auto`、`tools=false`、无属主或活动执行、输入和执行策略未变的待办。历史中的运行、派发和完成记录须一一对应且尝试号连续，不得有迟到结果或工具历史；手动执行历史不得重派。

`failed` 仅表示本地已结算，不证明请求未被执行。每次运行和对应完成记录的错误类型、代码须一致。当前可核对的拒绝证据仅限明确的发送前拒绝（`policy/model_admission_refused`，无 HTTP 状态），或表示请求因缺少有效凭据而未被应用的 401（`http/http_status`）。超时、断流、其他 HTTP 状态（含 422、429），以及缺失或不一致的证据，均不作为重派依据，返回 `unknown_or_incomplete`。

保存 `pending`、候选扫描、派发事务和启动恢复共用此准入。不合格的无在途 `pending` 项在恢复时转为 `blocked`，保留原 ID 和执行记录，不发新请求。

<a id="team-p2p"></a>

### 点对点消息与定向等待

团队消息只允许同一团队内 leader 与成员之间的点对点传递。成员与成员互发、发给自身、没有明确接收方以及广播均不属于当前能力，入口直接拒绝，不靠提示词约束；operator 省略 sender 的代理发送仍要求明确 worker 接收方。

RPC `team.message.send` 保留 operator（省略 sender）→ worker 的代理语义；成员→leader 必须提供非 nil `operation_id`，同一操作幂等绑定消息与 leader 输入，重复异参或跨业务 ID 冲突拒绝。模型工具面使用 `team.message.send`（wire `team_message_send`）：leader 必须给 `member_id` 与 `content`，worker 只接受 `content` 并固定发给本团队 leader；成员不得指定其他成员、自身或空接收方，跨团队 ID 按不存在处理。成员发信的 `prepared`/`started` 审计记录 `effect=unknown`（写入尚未确认）；消息与 leader 输入提交后才可记为 `confirmed`，确定拒绝或分派前中断仍记为 `none`。

`team.member.wait`（wire `team_member_wait`）只进入主模型工具表，参数恰好二选一 `message_id`/`run_id`；两者都缺、都给出或为 nil 都拒绝。`message_id` 只接受本团队 leader/operator 发给成员的持久消息，`run_id` 只接受本团队成员的运行；跨团队 ID 按不存在处理。`timeout_ms` 限定 1～120000，缺省 30000。等待挂在当前 turn：不发起新的模型请求、不另开主轮，也不阻塞其他成员。目标在 `queued`/`running` 时继续等待；终态返回 `status`、目标 ID、`member_id`、`injected_at`、有界且不可信的 `untrusted_text` 与 `error_code`；超时返回 `timed_out` 和目标的最近状态。超时只结束等待，不取消成员；leader 也可以不等待，继续其他工作，成员完成后按完成通知收尾。

投递与收条分三层：消息行的 `delivered` 只表示已持久接受；schema 36 的 `team_member_deliveries` 行 `run_id=NULL` 表示仍待唤醒，绑定 run 但 `injected_at=NULL` 表示已准入但尚未进入模型请求；`injected_at` 是消息进入该 run 已准备请求的收条，只在请求与收条同事务持久化时写入。live worker 在下一冻结请求前按插入顺序取尚未注入的消息；上下文或字节预算放不下时保持未注入，留待后续边界或唤醒，首次消息唤醒若无法纳入触发消息则以失败终态结束，不把消息标成已注入；该次已获准的运行不会无界重试。leader-directed 消息的消费证据是 input 的 `consumed_by`。工具返回 `message_id`、`delivered` 状态或界面查看均不等于模型消费。

空闲成员由消息唤醒时使用受限消息运行：工具表最多只有 `team_message_send`（固定发 leader），不提供文件、命令、审批、workspace、个人计划或成员互发；模型不支持工具时工具表为空，成员仍可以本次运行的最终文本回复 leader。消息运行完成后向 leader 注入带来源、ID 与 digest 的通知；正文不因此获得写权限，也不复活旧 run 或旧执行权。

**停止唤醒边界**：全新成员→leader 发送在同一事务写入 schema 36 的 `team_leader_message_wakes(message_id, stop_revision)`。只有该 revision 对应的显式 Stop、会话 active、预算未耗尽且无待人工核验时，Core 才以这条直接消息为证据解除本次 Stop 并恢复一次 leader 运行；重放、旧队列、自动派工与完成通知都不能取得该资格，之后的新 Stop 也需要新的有效消息。仅以该消息恢复时，leader 进入 `team_read_only` 工具面，不获得 workspace 写/命令/审批能力；同批其他直接用户/操作者输入仍按既有规则优先并可解锁。成员停止时，未绑定的旧收件终止；新定向消息在受限运行准入的同一事务中重新激活该成员，不重开旧运行、旧认领或锁。归档、会话预算、人工核验与权限仍优先；主会话尚未解除停止时不另启成员模型请求。来源无法辨别的旧版主会话 Stop 需要人工恢复。

<a id="team-message-wake"></a>

### 定向消息唤醒

消息方向、工具参数与收条见[点对点消息与定向等待](#team-p2p)。leader-directed team.message.send 以 operation_id 幂等，同一事务写 message+input；operator→worker 代理与其他目标不写主输入。重复异参/跨业务 ID 拒绝。通知提交后 best-effort hydrate/kick；失败保留输入，重复已消费通知不建新 run，cold activation 可观察持久输入。

纯 team_message/team_completion/team_manual_completion 输入使主 Agent 进入 team_read_only；User/Operator 输入可解锁。只读工具包括文件只读工具、help、task.plan.get，KB 可用时加两项 KB read。Team Mode 下，如果当前请求提供团队通信工具，主 Agent 仍可在本会话内发送消息和等待成员，但不获 workspace 写入、命令或审批权限。执行侧在 intent 前再次守卫，不仅依靠 prompt 或工具列表。

来源通过独立 metadata、canonical 原文、IDs 和 SHA-256 冻结，首次渲染检查权威团队行，回放/导出校验冻结字段；role=user 只是注入落点，不表示用户授权。未知 origin、错 ID/digest/顺序拒绝。consumed_by=snapshot 才证明消费；同批直接用户输入优先，snapshot 后不自动重发模型请求。零请求失败记 attempted inputs，防止热循环；完成通知不会解除停止、预算或核验，只有新定向消息可按[停止唤醒边界](#team-p2p)解除对应的显式 Stop。

<a id="team-auto-wake"></a>

### 自动成员完成唤醒

仅新自动 dispatch run 的首次 completed/failed finalizer 在同一 IMMEDIATE 内写 completion+input，id=operation_id=completion_id；late/重复/stopped/orphaned/旧 completion 不补通知。输入冲突或写失败回滚整次 finalizer，需恢复。

notice_version=1 的 canonical JSON 绑定 completion/team/member/run/task/status/time/summary/error，summary≤1024 scalar/4096 字节、总量≤32 KiB，截断显式标记。首次渲染联合团队/run/dispatch/completion/input 校验；notice_input_id 仅证明 enqueue。commit 与 run cleanup 后 best-effort notify，不承诺恰好一次外部效果、定向等待或 takeover。完成通知不解除显式停止/预算/归档/人工核验；新到有效点对点消息的定向唤醒不改变本节的 completion 语义。

<a id="team-manual-wake"></a>

### 手动成员完成唤醒

仅首次正常 completed/failed 的 task-linked manual run 创建 team_manual_completion，task-less/auto/stopped/orphaned/late/旧记录不创建。manual_notice_version=1、producer=manual_member_invoke、attempt=1，dispatch=NULL；与自动通知使用独立 origin、renderer、digest 和 capability，自动 notice 字节格式不变。

来源重验 session/team/member/task/run/completion identity 和 canonical bytes，但不把任务后续可变的 assignment/status/owner/revision/title 当作旧通知权威。同事务、幂等、只读注入、停止/恢复与迟到围栏复用上述规则；完成通知同样不解除显式停止，不自动重试成员任务。

<a id="plan-current"></a>

## 个人计划与续行

`session.plan.get` 与 `team.get.plan` 只读，`session.plan.set` 已移除，无 `tasknode.set`；`tasknode.list` 只读返回同一 plan；leader 专用 `task.plan.get/set` 只进入 tool-capable 主 Agent 请求，不进入 RPC/ToolHost/成员工具，set 全量替换并做 plan 级 `expected_revision` CAS，blocked 三项/非 blocked 清空/done 完成时间/waiting_on alias/actionable 基线；

`tasknode_wakes` 已用于 FR-LOOP-20 受控自然结束续行（预算继承、用户输入/停止优先、恢复只收尾 delivery、完整 snapshot→reminder→delivery 才入有效历史）；`tasknode.updated` best-effort，完成 run 在 wake 入队前落库不重建；

Full export 不含 wake outbox、不授予调度恢复权限，中断 auxiliary snapshot 可独立 replay/export，未发布 legacy delivery 缺 snapshot_event_id 直接拒绝；

`tasknode_reminder_occurrences` 已用于 FR-LOOP-17 后端周期提醒（活动 step 惰性、仅 task.plan.set registry、无额外 Owner/run/wake/model、missed 最新、last_* 单调、self_stop 不叠加）；

`tasknode.reminder.configure` 支持 60..86400 interval CAS，只改 interval、必要时初始化基线，不改 plan revision/节点/审计；RPC 已实现，WebUI 已移除此 RPC 的编辑入口（团队面板只读显示周期），因此“CAS 冲突保留草稿并 needsReload、显式重读后才允许保存”的 UI 行为不再是当前能力；无自动保存/timer/kick。

tool-less 活动 step 可清过期 lease，但不创建/注入 occurrence、不更新 last、不唤醒；v6 未发布开发 occurrence 默认 600，不推导其他旧周期，旧 snapshot 不一致 fail-closed。

<a id="exports"></a>

## 导出与离线校验

- `session.export.options` 返回 redaction 模式、scope=session、temporary、非完整备份提示和当前限制；`session.export` 接受可选 `operation_id` 与 `redaction`（full/metadata_only）；`status`/`cancel` 以 `session_id`+`operation_id` 定位；临时资产用 `session.asset` 且必须带 `export_id`，分页 ≤65536 字节。
- Full 包使用 manifest `version=2`，写 scope、cutoff_seq、event_count、redaction、非完整备份提示和权威 journal 标记；验证会比对旧 v1/v2 布局、依赖资产与冻结请求投影（v2 manifest 内可含 v1–v4 投影，v4 为 L2 基础）。旧 v1 包仍按原契约验证，不被静默当作 v2。MetadataOnly 只含 manifest 与独立 summary，验证成功仍 `replayable=false`，原因 `metadata_only_not_exact_replay`。
- 限制：16 MiB 归档/单 entry、128 MiB 展开总量、4096 entries、65536 events、单行 1 MiB；拒绝危险名称、重复 JSON 键、重复/额外条目、错误摘要/布局与未知版本，不提取 ZIP。验证在加载配置前执行，不启动插件、不联网、不执行工具。
- 临时产物独立私有缓存、单调 TTL、重启失效；取消是合作式，进入 finalizing 后不假称已取消；成功前同步文件/目录并提交固定审计。外部坏摘要/越界长度是 INVALID_PARAMS，未知 hash 是 NOT_FOUND，错误声称长度是 CONFLICT；真实对象损坏仍 fail closed。会话与 KB 的临时包在发布时生成内存分块摘要；读取前后核对文件身份、长度和版本，仅验证覆盖请求页的块。摘要不授予访问权限。导出不是完整备份、导入或执行授权。
- 会话导出在同一 Storage 锁窗内，以一次经验证的日志检查已使用的操作号并捕获截止点，同时读取 session 元数据和当前状态行。出锁后按内容寻址读取快照中的依赖，核对长度/摘要，再压缩 ZIP 并离线校验。快照后的追加不入包，缺失或损坏的必需依赖不交付；发布审计仍是独立的耐久写入。
- WebUI「导出审计日志」是独立的只读 JSON 下载，不是 Full 或 MetadataOnly 包。它在当前工作区路由用 `session.events` 从会话起点扫描最多 800 条日志，并在下载前用 `session.metadata` 复核所选会话和生命周期。仅投影白名单审计事件的标识、时间、顺序和已知审批阶段、分类及决定，不含正文、命令参数、审批原因原文或凭据。转人工评估记录阶段和分类，模型建议不作为决定导出；内置自动审批保留其策略分类。允许仍可查看的归档会话，拒绝已删除或已失去访问的会话；到扫描上限会注明不一定覆盖后续事件。

<a id="api-groups"></a>

## 方法组与当前范围

| 方法组 | 当前入口 |
| --- | --- |
| 系统与会话 | `system.info`、`session.create/list/list.page/get/events/transcript/transcript.preview/state/metadata`、`session.search/search.page/event.get`、`session.submit/command/stop/resume`、`session.archive/delete/restore/title.set`、`session.replay` |
| 核验、审批与提问 | `tool.verification.list/submit/acknowledge`、`approval.window/inspect/decide`（兼容 `approval.list`）、`question.list/answer/cancel` |
| 后台作业与附件/预览 | `job.list/status/output/wait/cancel`、`session.image_upload.*`、`session.document_upload.*`、`session.input.documents.page/preview`、`session.document_grant.create/list/revoke/read`、`session.artifact.preview/preview.cancel/office_preview` |
| Provider | `provider.info/catalog/test`、`provider.models.discover`、`provider.settings.get/save/reset`；凭据能力 `provider.settings.credentials` |
| 运行与启动配置 | `harness.settings.get/save/reset`、`tool.executors.discover`、`ingress.info`、`ingress.settings.get/save/reset`、`workspace.settings.get/save/reset` |
| 工作区与工作台 | `workspace.get/list/archive/restore`（[身份、准入与恢复](#workspace-lifecycle)）；宿主 UDS 另提供 `workbench.list/sessions.page/browse/add/open/settings.get/settings.save` |
| 插件 | `plugin.status`、`plugin.restart`；[托管入口传输与兼容](../04-plugin-api/managed-ingress-loopback.md) |
| 团队与个人计划 | `team.get/mode.set/member.*/member.observe/message.*/task.*/board.*`、`team.task.claim_next`、`team.completion.list`、`session.plan.get`、`tasknode.list`、`tasknode.reminder.configure` |
| KB、SSH 与授权 | [KB 接线](#kb-current)所列 `kb.*` 方法，`grant.list/grant/revoke`，以及 `ssh.connections.list` |
| 会话配置、目标与技能 | `session.configuration`、`session.model.select`、`session.prompt.set`、`session.thinking.set`、`session.permission.set`、`session.goal.get/create/update`、`session.skills`、`session.skills.read` |
| 自动化与进度摘要 | `automation.list/save/set_enabled/delete/runs`（[调度契约](sessions.md#automations)）、`session.progress.get/save/history`（[进度契约](sessions.md#progress)） |
| 会话导出 | `session.export`、`session.export.options/status/cancel`、`session.asset` |

通配与斜线写法仅用于分组；实际方法名和参数见[接口参考](../02-system-specification/requirements-reference.md#api-methods)及源码 DTO。模型工具使用自己的注册表，具体入口见[工具](#tools)、[KB](#kb-current)、[团队](#team-current)和[计划](#plan-current)。

当前 Linux 文件/进程后端已有实现，命令执行按审批和环境策略运行；文件 CAS 覆盖本进程协作写者。完整场景治理、KB/团队、远程、多根工作区与其他平台的剩余工作统一见[待办](../01-functional-requirements/todo.md)。真实 Provider、loopback 和平台验收各自记录范围，证据见[当前状态](../01-functional-requirements/todo.md#status)。

<a id="deepseek-preset"></a>

## DeepSeek 预置插件 v1

配置使用 `catalog.providers.<id>.plugin = "deepseek"` 和独立的 `web_search = true`，均要求 `profile = "deep_seek"`；同时最多启用一个搜索服务商。旧配置省略字段时保持原行为。设置默认模板通过 `defaults.preset_plugins` 宣告支持的预置插件。

Core 为一次操作启动 `python3 -I -u plugins/python-deepseek/run.py`（Windows 为 `python`），仅保留 PATH/SystemRoot，并通过管道传入本次凭据与显式 transport。源码路径从核心可执行文件位置定位。插件只使用标准库；stdout 为 UTF-8 NDJSON JSON-RPC 2.0，stderr 丢弃。每个进程依次接收：

1. `initialize`，id=1，`params.protocol_version=1`；响应同版本、name=`deepseek` 和 capabilities=`provider.complete/web.search`。
2. 一个 id=2 的操作。共同参数为 endpoint、api_key、headers、proxy、connect_timeout_ms、idle_timeout_ms。`provider.complete` 带 Core 生成的 body；`web.search` 带 queries/count。
3. 模型流用 `provider.stream` notification，params 包含 request_id=2 与 base64 原始 SSE data；终态为 `result.stream_end=true`。搜索返回 queries/results/provider/truncated/untrusted，各结果含 url/title/snippet/summary/publishedAt。错误返回稳定 code 与可选 http_status，排除上游正文。

请求及单帧上限 24 MiB，子进程累计输出 32 MiB，模型原始流 16 MiB；每个搜索响应 2 MiB，归一结果 512 KiB。HTTP 重定向与隐式代理关闭。Core 使用总时限和取消令牌，成功、失败、超时和取消后都终止并回收子进程；Python 不自动重试。

`web.search` 复用工具 intent→approval→started→result 链和调用预算；审批期间固定供应商与配置引用。只有准入后发请求。工具默认 Ask，主 Agent 可见，成员保持现有只读工具集合。搜索接口独立于推理模型；启用自动审批时仍可能产生审批模型请求，计入原请求预算。空结果为 completed。详细能力和待办见[Provider 说明](provider-notes.md#deepseek-preset)。

DeepSeek 预置插件当前支持直连和 `http://` 代理（HTTPS 目标经 CONNECT 隧道）。`https://` 代理在任何网络发送前拒绝，返回 `preset_proxy_scheme`；Core 原模型传输仍保留其代理支持。
