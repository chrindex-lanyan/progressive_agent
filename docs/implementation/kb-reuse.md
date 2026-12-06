# 两级 KB 复用与停机恢复 v1

本文维护两级 KB 的提案、审核、复用和停机备份恢复契约。完整 KB/M4、真实 Provider 收益、工作区生命周期和平台交付由 [todo](todo.md) 跟踪；当前验证范围见[验证基线](validation.md)。


<a id="host-global-library"></a>

## 宿主共享的全局资料库

工作台在选定任何工作区之前即可从设置中心打开全局资料库。显式授予读取或写入后，分类、条目和搜索直接使用宿主保存的内容。工作区 A 与 B 的全局操作使用同一资料库，自己的笔记、模型授权和工作记录仍属于各自工作区。独立 Core 由本进程管理资料库。Firefox 验收从空宿主创建分类，在两个工作区分别读取同一分类，并验证只读授权的写入结果。

系统升级前，不同工作区可能各有一份名为 global 的旧库。先用仓库冷备工具取得宿主及来源备份，再用下列命令核对。每个来源各传一次 `--source-backup`。报告列出原标识和记录数，同名冲突同时列出双方的来源，条目另列正文摘要。需要生成候选数据库时追加 `--output 新目录`。复跑以已导入备份的摘要识别重复来源，实际切换点由操作者选择。[迁移工具](../../scripts/migrate_host_kb.py) · [冷备工具](../../scripts/offline_backup.py)

```text
python scripts/migrate_host_kb.py --host-backup HOST_BACKUP --source-backup WORKSPACE_A_BACKUP --source-backup WORKSPACE_B_BACKUP
```

## 提案、审核与后续复用

主模型的 KB 工具有 `kb.search`、`kb.item.get`、`kb.proposal.create`、`kb.category.list`、`kb.proposal.create_new`（当前运行时共 5 个；`kb.item.delete` 只在 `#[cfg(test)]` 的历史/测试路径保留，不是运行时模型工具），OpenAI-compatible wire 名称将点替换为下划线。模型新增和修改只创建 pending 提案，不能批准自己的修改；删除已有 active 条目只在历史/测试路径存在且须逐次人工确认，当前运行时模型没有删除工具；参数和边界见[模型工具契约](m1-contract.md#kb-model-tools)。成员开放读取（含分类分页）与已有、新建条目的待审提案；删除、审核和集合候选不开放。

1. `kb.proposal.create` 以已有 active item 的当前 revision 为 base；`kb.proposal.create_new` 先查询已有分类，再保存完整候选并预留新 UUID。两者均产生 `pending_review`；已有正文和 revision 不变，新条目在批准前不出现在正式检索中。
2. 用户通过 `kb.proposal.approve` 审核后，后续会话可检索并引用同一 item id 和新的当前 revision。重复 approve 同一提案不会重复创建或修改 item。
3. `kb.proposal.reject` 只改变提案状态，不改变 active 内容；被拒绝候选不能进入后续检索。
4. 修正仍走新的 pending 提案和审核。批准后，后续会话读取当前正文，而不是旧 revision。
5. 停用通过 `kb.item.update` 设置 item `status="draft"`；它不是 proposal candidate 的字段。停用后 `kb.item.get` 仍可按 id 审核正文，普通 active 搜索不再返回该 item。

复用验证覆盖初次提案、批准后复用、拒绝、再次修正与停用；loopback 证明协议和状态链，不能证明真实模型一定选择这些工具或带来质量收益。

## 两级范围与 Grant

- workspace KB 继续使用当前 workspace 边界。
- global KB 的分类/提案创建和批准需要 write Grant；global `kb.search` 与 `kb.item.get` 需要 read Grant。
- 未授予 read 时检索失败；授予后 search/get 成功；撤销后两者都返回 `kb_grant_denied`，不能由先前结果或缓存绕过。
- 有效 Grant 只在内存中。停机备份不包含、恢复也不会复活旧 read/write Grant；测试在恢复后的新 Core 上再次确认 global get 被拒绝。

Grant 操作在离开阻塞队列后重新检查客户端存活和停机状态，并与客户端关闭、接入插件退出、Core 清理共用注册锁。关闭先完成时，旧的排队请求不能再创建授权；授权先完成时，随后关闭会清理它。锁只覆盖进程内 Grant 操作，不包裹普通 KB 数据库读取或写入。

grant.list 只接受空对象，主体由 Core 的已认证客户端决定。响应保留 grants 活跃授权列表，并附带 history：version=1、retention=current_client_memory、limit=128、truncated 和 events。每个事件包含 event_id、action（granted/revoked）、occurred_at、actor 及原 Grant 的副本；事件按实际发生顺序倒序返回。重复授予已有权限、失败或重复撤销不新增记录。活跃授权与历史在同一把锁下读取，历史淘汰不影响仍有效的授权，权限检查只读取活跃列表。

记录最多保留当前客户端最近 128 条，超过时标明截断；客户端关闭、接入退出或 Core 关机同时清空授权与记录。记录不写数据库、备份或恢复文件，不是持久访问审计。WebUI 的“刷新授权与记录”只调用 grant.list，即使没有 global read Grant 也可查看本次登录的授权元数据，且不覆盖未保存的 KB 编辑内容。历史区展示操作者、创建者和时间，不能用于恢复权限；旧 Core 不提供 history 时隐藏，格式无效时清空并显示错误。跨窗口通知只标记记录待核对，不在浏览器伪造撤销事件；退出、重连及迟到响应沿用授权视图的清理边界。

WebUI 在当前窗口开始撤销 read Grant 时清空全局列表、摘要、详情、搜索、审计、关系/提案、导出和包含全局目标的合并缓存，也清空从原文复制到编辑表单的值。旧响应不得填回缓存；撤销请求结果不明时保持清空，须显式刷新授权状态，不自动重试。重新授予 read 后仍需显式读取正文；只有 write 被撤销时，仍有 read 授权的数据可保留。

授权列表响应绑定当前登录、连接和请求代次；退出后的迟到列表不恢复显示。重连清除旧授权视图及全局缓存，切换 scope/退出清除原文表单副本。服务端拒绝全局读取时同步清除相关视图；工作区自身的 create-only 合并预览仍可保留，update 模式保持用户选择而不会因撤权切成 create-only。已经发出的写入由 Core 按原准入处理，UI 保留未知结果的对账屏障；明确的 write Grant 前置拒绝不产生虚假的未知效果。

Core 成功撤销 Grant 后，通过独立的客户端事件通道发送 grant.revoked，参数仅含实际被撤销的 grant_id、scope 和 target。宿主按仍存活的客户端注册路由，WebUI 只向共享该登录 cookie 的窗口转发，不向其他客户端或接入插件广播。该事件不依赖当前选中的会话；收到 read 撤权后清空相关缓存并丢弃在途读取，write 撤权保留仍获读取授权的数据。通知先于本窗口撤权响应到达时仍保持写入按钮锁定，不重复发起撤权。

通知是可能丢失的失效提示。已加载授权或相关全局缓存的窗口复用 5 秒对账周期读取 grant.list；读取并发合并，未选会话也会核对。read Grant 消失或 ID 被替换时清空缓存，即使撤销后已重新授权也不能沿用旧正文。核对不改变用户尚未提交的编辑内容；授权读取失败则清空全局缓存，等待显式刷新。浏览器暂停或断网期间不承诺即时失效；重连会清空旧授权视图，Core 始终逐请求检查权限。

主会话的全局读取是隐式能力（`kb.model_global.implicit_read`），准入由工具表与会话生命周期决定，不继承上述客户端 Grant。`target=model_global_kb` 只接受 `scopes=["write"]`，绑定消费会话、工作区及签发客户端；显式 read 请求不创建授权或记录。WebUI 的“当前主会话的全局资料权限”授予、记录和撤销的是提案写入授权，授权不会启动运行。新增和修改只保存独立候选，批准前正式内容不变；撤销 write 只阻止新提交，不影响隐式读取，也不自动撤销已保存候选。工具、来源审计和重启边界见[读取契约](m1-contract.md#kb-model-global-read)与[写入契约](m1-contract.md#kb-model-global-write)。全局删除只在历史/测试路径保留；当前运行时模型没有删除工具，删除/归档由人在资料库逐条处理，授权不能替代本次确认。

同一数据目录内主模型的跨会话/跨工作区正文和工具文本产物读取、逐次人工确认、持久访问记录及派生上下文撤权边界另见[历史授权](sessions.md#history-grants)。其他附件、成员与完整工具范围仍由 R-04 跟踪；当前范围不代表完整 Grant 已完成。

<a id="offline-backup"></a>

## 停机备份与恢复

先正常停止 Core 并等待其进程退出，再执行备份或恢复。命令统一见[开发指南](../development.md#offline-backup)；工具为 [offline_backup.py](../../scripts/offline_backup.py)，测试为 [test_offline_backup.py](../../scripts/test_offline_backup.py)。

`backup` 在整个扫描和复制期间以 `LOCK_EX|LOCK_NB` 持有与 Core 相同的 `instance.lock`；锁忙、锁文件缺失或类型不安全时明确失败，不能忽略锁强行复制。SQLite 通过 Python sqlite3 backup API 生成一致的新数据库，包含尚未 checkpoint 的 WAL 数据，不直接复制 WAL/SHM/journal。

普通文件在复制前后检查类型、链接数、身份/元数据 stamp、大小和 SHA-256。源和备份均有文件数、单文件和总字节上限。输出路径必须不存在；工具先在同级私有 staging 目录写入，再以 rename 发布。所有新建目录（包括嵌套会话目录）为 0700，文件和 manifest 为 0600。

`verify`/`restore` 校验 manifest 格式、相对路径、文件 hash/bytes/count、额外文件、敏感名称、SQLite quick_check 和 `user_version`。路径按原始分量验证，拒绝点段或空段，不能用路径别名重复登记同一文件。未来 schema、路径穿越、symlink、hard-link、特殊文件、篡改和已存在输出均失败关闭；失败 staging 不发布为正式输出。

恢复使用 verify 返回的同一份清单快照，不在验证后重新读取路径和期望 hash；复制后仍核对该快照的 hash/bytes。创建、验证和恢复均执行文件数 10000、单文件 2 GiB、总文件 4 GiB 限制；manifest 另限 16 MiB。读取使用 O_NOFOLLOW/O_NONBLOCK、有界内容及普通文件前后身份校验，拒绝读取过程中增长或替换的文件；上限由程序定义，manifest 的 `limits` 仅是说明。

SSH 来源（schema 27 起，当前 schema 36）、调用、完成结果与审计按类型化闭包核验，保存文本供离线重放，不联网或恢复有效 SSH 授权。配置中私钥仅为引用，不包含私钥内容。SSH 边界见[只读契约](workspace-tools.md#ssh-readonly)。

备份纳入独立私有 `root-images/v1` 文件，核对类型化来源、调用、主结果、审计及文件长度/摘要的一致性。旧 `offline-backup/1` 仅接受 schema 不高于 25、且没有 RootImage 证据或私有命名空间的备份。schema >=25 的文档附件验证继续有效；Python 的附件语义与 journal 头核验不代替 Core 的通用 journal 重放。恢复不会恢复附加根图片的有效授权。图片授权、私有保留和导出边界见[附加根图片](workspace-tools.md#attached-root-images)。

## 保存内容与排除边界

资料库内容配额（默认工作区 100 MiB、全局 500 MiB）只统计内容行。`kb_audits`/`kb_ops` 是可裁剪的有界运营账本（每 scope 最近 1024 条审计；操作回执每 scope 最近 256 条且合计不超过 4 MiB，单条回执最多 64 KiB 有界投影），不占内容配额，也不阻塞内容写入、导出或清理；`kb.observe.summary.storage` 的 `estimated_bytes` 与 `ledger_bytes` 分开报告。账本随完整备份保存，恢复后继续按同一保留期裁剪。

资产保留和显式停机清理见[资产保留契约](m1-contract.md#asset-retention)。备份和导出不释放源引用；现有会话删除标记也保留可恢复历史。清理审计属于普通持久文件，随停机备份保存。[删除前记录核验](m1-contract.md#session-retention)已能比较完整会话记录与当前状态，但该 ZIP 不包含全部团队、作业和自动化业务数据，不能替代完整备份。同一只读入口也可核验完整备份与当前数据库、全部持久文件等价；通过不授予删除权；其他会话来源记录、KB/数据库提及和外部外键仍由同次依赖盘点保留阻断，schema 23 已提供独立计划确认后的单会话引用释放、删除回执和中断恢复；保留中的 KB 或其他会话来源仍不能被此入口解除。

manifest `format=2`，记录 `offline-backup/2` schema、SQLite `user_version`、每个文件的相对路径/SHA-256/bytes、排除项和可选配置文件 hash，不保存宿主绝对路径。当前支持到 storage schema 36（含 interactive、结构化问题/回答 operation、自动化记录、工作区生命周期/身份选择、会话释放回执、任务认领标记及团队投递/唤醒表）；升级 Core schema 时必须同步审查工具上限和迁移演练。恢复保留非交互标记、needs_input/late operation、自动化身份，以及工作区 UUID、lifecycle、revision、路径选择及回执，不据此恢复执行权。释放中的备份保留待清理状态，恢复后须重新预览并显式确认；完成释放后的备份不会重建已移除会话。

- 保存 SQLite、会话 journal、资产及其他必要的普通持久化文件；可选配置复制到备份的 `config/` 下。
- 排除 `credentials/`、`provider-credentials/`、`keys/`、`provider-keys/`、`ingress-token`、`.env`，以及 `*.key`、`*.pem`、`*.secret`、`*.token`。
- 排除 logs/tmp/transient exports、`instance.lock`、SQLite WAL/SHM/journal，以及源根目录由恢复保存的 `manifest.json`。该恢复凭据不再作为业务文件重复写入新备份；子目录中的同名文件仍保存。恢复后由 Core 重建锁和 WAL 侧文件。
- 因凭据被有意排除，恢复后必须重新提供 Provider key、接入 token 等秘密。不得把“进程可启动”写成“原凭据已恢复”。

排除规则只覆盖上述应用已知目录和名称，不扫描文件内容，也不保证识别任意自定义命名的秘密。演练必须核对 manifest 的 files/excluded；不要把额外秘密以非受控名称放进数据目录。

这是停机一致性备份，不是在线快照、异地容灾、加密备份或自动调度。备份内可能含会话和知识正文，仍应按敏感数据保护；0600 权限不代替加密、介质管理和访问控制。

## 恢复语义与 workspace 路径

Storage 以规范化绝对路径查找持久化的 UUID 选择；选择为归档身份时保持归档。数据目录可以恢复到新位置；若启动目录是此前未登记的副本路径，Core 会创建空身份，旧历史不会出现在当前列表。同路径的显式另建与原 UUID 选择由[身份入口](m1-contract.md#workspace-identity)处理，不隐式恢复或混合历史。

保留原 workspace 路径时可直接恢复数据目录；路径已经搬迁时，Linux 提供[显式停机重定位](m1-contract.md#workspace-relocation)，先将新主根绑定到原 UUID，再核对启动选择并启动 Core。该入口能在备份恢复后重建缺失的实例锁，保留会话/KB 关联，不搬动项目文件或恢复失效 Grant。重定位不表示旧运行会自动继续执行，需另行核验运行状态。

[工作区归档](m1-contract.md#workspace-lifecycle)使其 KB 保持只读，但不改写 KB-local 归档标记。恢复工作区后，原本独立归档的 KB 仍需单独恢复；全局 KB 的用户授权独立处理。涉及该工作区的待审/执行中/部分完成合并须先明确处理，不能利用归档绕过合并准入。

## 验证

备份与 KB 纵向测试入口见[开发指南](../development.md#verification)，重定位命令与回归见[路径重定位](../development.md#workspace-relocation)，最新结果见[验证基线](validation.md)。覆盖 WAL、排他锁、凭据排除、路径/hash/schema、清单替换、资源/FIFO 边界和失败不发布；恢复验证 KB/Grant、工作区生命周期和会话离线回放。真实复用收益、整理审核成本与跨范围内容处理等剩余范围由[todo](todo.md)跟踪。


<a id="open-ledgers"></a>

## 旧库在打开时清理操作账本

自 `232659f` 起，打开工作区或全局资料库会应用平时写入时的保留范围。每个活动作用域保留最近 1,024 个审计、最多 256 个一般幂等收据，一般收据另有 4 MiB 总量限制。待处理整理及其依赖的候选收据保留，归档的作用域跳过。较久的一般操作收据可能在重启时到期，查验历史成果应使用条目等持久实体。知识条目、正文、修订和提案继续按各自的规则保管。

在隔离的 Linux 工作台给两个作用域分别写入 10,000 个审计、4,096 个一般收据和一对受保护收据。通过真实 Core 与 WebUI 启动并请求资料库摘要，两个作用域均恢复到上述范围，第二次启动结果一致；另以归档作用域验证跳过。空库、有积压、再次打开到首次摘要分别用时 291、347、246 毫秒，各一次，原始记录在 `tmp/dev-batch-three-41g944uw/kb-startup-e2e/report.json`。

## Linux 工作台的宿主资料库与旧库迁移

工作台将全局资料保存在注册表目录的 `global-kb/storage.sqlite3`。已选工作区继续用原 `kb.*` 方法并显式提交 `scope:"global"`；当前工作区的 `scope:"workspace"` 数据仍在原库。没有打开工作区时，已认证的工作台客户端用 `workbench.grant.grant` 显式授予 `{"target":"global","scopes":["read","write"]}` 中所需权限，然后调用 `workbench.kb.category.list`、`workbench.kb.item.get` 或其他宿主内容方法。无工作区方法也要求 `scope:"global"`。宿主 Grant、各工作区的客户端 Grant 和模型会话来源授权分别按原身份核验。关闭连接或重启后需要重新授权。

工作区发起的合并从当前工作区读取来源，将新任务、经确认的目标及其收据写入宿主库。模型整理的请求正文、响应文件及预算归属原会话，候选与任务记录由宿主持久化，发布仍需用户确认。旧版工作区保存的合并任务可由原工作区的 `kb.merge.list` 和 `kb.merge.get` 读取；`legacy_target_read_only:true` 表示该计划针对旧全局库。要向当前共享库发布，应重新预览、保存和确认计划。

升级前，旧工作区的 global 数据分别保存在各自的 `storage.sqlite3`。要核对它们，先用本页的 `offline_backup.py backup` 分别备份已停机的各旧数据目录，以及新版工作台初始化过的专用 `global-kb` 目录。使用 `verify` 检查备份。以下命令从仓库根目录执行，所有路径代表操作者的备份副本。

```sh
python3 scripts/migrate_host_kb.py --host-backup /copies/host --source-backup /copies/A --source-backup /copies/B
python3 scripts/migrate_host_kb.py --host-backup /copies/host --source-backup /copies/A --source-backup /copies/B --output /staging/global-kb
```

第一条输出各库的物理校验和、原范围 ID、按表计数、旧工作区合并任务数量，以及同名分类、标签或条目的双方原 ID。两条同名正文还列出各自的内容哈希。出现冲突时退出码为 2，第二条也不会生成目标库。操作者可显式选择一整份来源重新生成一份候选，继续保存其余备份，或先在独立副本中人工处理冲突后重取备份。相同名称与相同字节均不会触发自动合并。

写入的目标必须是新目录。脚本保留分类、标签、条目、证据、关系、修订、提案及审计和操作回执的原记录 ID。空宿主采用唯一非空前身时保留其全局范围 ID；多个互不冲突的前身映射到宿主全局范围，原范围与备份指纹保存在迁移报告。与特定工作区绑定的历史合并任务、私有范围数据和会话日志继续留在原库及其备份。对装有同一备份收据的候选重跑会列出已导入来源。首次用新 Core 打开候选时按正常启动流程刷新派生索引。可先在隔离工作台对照原条目 ID、正文和搜索结果，确认后由操作者停机保全两端并选用经过验证的目录。
