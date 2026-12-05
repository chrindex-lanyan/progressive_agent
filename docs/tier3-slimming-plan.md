# Tier 3 战略瘦身可执行工程蓝图（`S-1`～`S-4`）

> 规划基线：[Wave 1 修复前审计快照](README.md#pre-gitcode-history)（总代码 440,316 LOC、67 张 SQLite 活表 / 36 步迁移、209 客户端 RPC / 220 总 RPC、180 能力标识）。
> 本蓝图与 [架构评审：过度防御与过度设计](architecture-review.md) 配套，给出可独立验收的批次；零数据丢失是放行条件，代码回退不等于[存储回退](#s1-offline-cutover)。`PR-0` 是主线前置；[分进程接入审查](<#s4-process-boundary>)独立验收。

---

## 1. 主线依赖与独立接入审查

Team 与存储主线按 `S-3 → S-2 → S-1` 推进；不把接入审查绑在存储实现之后：

1. **先 `S-3`（把个人计划、子代理与共享黑板从旧 Team 分开）**：先验证无损抽离个人 Plan/Tasknode，再验收轻量子代理；默认大黑板单独验收。只有三项均通过且满足[旧 Team 保全门禁](<#s3-team-retirement>)，才考虑退役已被替代并获准移除的功能。后续 `S-2`、`S-1` 以实际还在用的存储依赖为准，不假定某批 Team 表一定会删。
2. **再 `S-2`（KB 瘦身）**：`kb_quota.rs` 在 16 张 KB 表上挂了 **50 个 SQLite Trigger**，`kb_organization` 耦合内容寻址资产。先做 `S-2` 可把 KB 表从 21 张压到 9 张、Trigger 归零，再定义 `S-1` 的干净基线 Schema。
3. **再 `S-1`（会话存储）**：先核实裸 JSONL 的实际消费者和开发期数据场景，确保按需导出。当前仍会在打开工作区时扫描日志（[事件索引修复](architecture-review.md#startup-event-index)与[已确认日志的同步](architecture-review.md#startup-journal-sync)已收敛）；是否改为 SQLite 单源按[离线门禁](<#s1-offline-cutover>)和使用证据决定。
4. **独立 `S-4`（分进程接入）**：包括默认启动在内，WebUI 与 Core 始终分别运行。不依赖 SQLite 单源，也不以合并进程为目标；只根据[现行路径及故障边界](architecture-review.md#separate-process-ingress-review)判断是否需要最小简化。

---

## 2. 四大举措精确留删与工程设计

### 2.1 `S-3`：保留个人计划和默认大黑板，以轻量子代理承接新委派

**已确定保留和替代的边界，不是删除授权。** 不按表、RPC 或文件数量预设删减；不改变 UI/Core 分进程、鉴权与工作区隔离。

- **个人 Plan/Tasknode 必留（`PR-1`）**。[计划表和条目](<../src/storage/open.rs#L242-L257>)直接归属会话，与 Team 任务、派发无关。[类型和校验](<../src/plan.rs>)及[存储实现](<../src/storage/plan.rs>)已从 Team 抽离，不换表、不改行为。保留模型工具 `task.plan.get/set`、[`session.plan.get`、`tasknode.list` 和提醒配置](<../src/core.rs#L3905-L3924>)的现有契约，节点顺序、依赖、修订、阻塞和完成字段、事件及旧数据都须等价。保留[自停续唤醒](<../src/storage/tasknode.rs#L65-L113>)及[提醒 occurrence](<../src/storage/open.rs#L315-L329>)已有的去重标识，不用计划修订替代它们。复用[工具持久化与修订冲突用例](<../tests/unit/runtime/plan_tools.rs#L115-L252>)和[个人计划只读旅程](<architecture-review.md#browser-smoke-personal-plan-journey>)，只补抽离影响的覆盖，不恢复旧读名。
- **默认大黑板必留（与子代理分开验收）**。内建模型工具绑定当前运行会话；独立 WebUI 标签用已鉴权、已选区的 RPC 只读同一份 Core 数据，不要求启用 Team 或安装可选插件。[旧黑板三表](<../src/storage/open.rs#L205-L241>)按 Team 存储，与成员、历史及租约关联；[读口](<../src/storage/team.rs#L3238-L3255>)先找 Team，[写口](<../src/storage/team.rs#L3374-L3454>)可创建 Team 且要求租约。因此只复用键/文本校验、修订冲突保护与[安全的只读展示方式](<architecture-review.md#browser-smoke-team-blackboard-journey>)，不套用 Team 身份、快照或租约。先验收文本写入、后续读回、重启后可读及标签同步；切会话或工作区清掉旧板内容，不越权，不自动解引用链接，也不创建 Team 或 leader。旧板条目、历史、租约及归属原样保留：用合成旧数据验证 PA 板不自动混读、同键新写不改旧记录。保持 [WebUI 红线](<webui-aesthetic-plan.md>)；不复制旧历史，不因展示新增 WebUI 写权限。
  - 新板以[已校验会话日志](<../src/storage/blackboard.rs>)内的 `blackboard.updated` 为唯一来源，不新增表或迁移；[工具及只读契约](<implementation/sessions.md#默认大黑板>)独立于旧 Team。读不到新能力时不回退旧板。写入新事件后不以旧 Core 直接打开该会话作为回退办法；若需回退，先保全日志与新旧两份板的证据，不删除未知事件。
  - [隔离 Firefox 旅程](<../scripts/browser_smoke_blackboard.py>)核对写入生效时模型轮次尚未结束、只读页与鉴权 RPC 展示同一条目、模型随后读回以及 A → B → A 切换。该旅程只启动一个临时工作区；另用 Rust 两个隔离工作区验证越权读取拒绝，前端定向用例覆盖换工作区、删除与迟到响应。
- **轻量子代理只承接新的显式委派（`PR-2`）**。正常主轮可在冻结工具集中调用 [`subagent.run`（模型名 `subagent_run`）](<../src/runtime/subagent.rs>)，业务参数为 `task`（非空、最多 8192 UTF-8 字节）。一次调用占用父轮的一个工具槽，使用冻结模型发起一次请求，共用该轮请求、时间和会话累计预算。子请求只有固定系统提示和显式任务，不继承父轮历史、工具、授权或续传状态；不向消息只读轮或不含此工具的旧冻结前缀开放。
  - 在父会话现有 [`session.events`](<../src/core.rs#L4649-L4686>) 中，按 `call_id` 关联 `tool.intent`、`tool.started` 和 `tool.result`。成功回执中 `result.untrusted_text` 是最多 16384 UTF-8 字节的不可信文本，不当作子工具调用执行。没有新会话、队列、RPC 或 Team 记录。
  - 父会话立即停止会取消等待；边界停止不准入新的子请求。接受回复前复查停控和权限；中断或未知回复不交付正文。重启时已开始但未结清的槽位走现有未知效果复核，不重发，也不移交旧 Team。
- **保留不绑定任务的旧具名成员直接调用。** 已确认继续接受认证客户端的 `team.member.invoke`（`task_id` 缺省或为 `null`）。[同一成员可延续自己的独立问答](<../tests/team_invoke.rs#L319-L377>)；显式 `tools: true` 仍可按现有配置和权限使用[受限工具](<../tests/team_tools.rs#L811-L875>)。两者均不能用[父轮的一次性文本委派](<../tests/unit/runtime/subagent_run.rs#L45-L78>)替换。保留当前的模型选择、上下文、准入、结果与停控，不新增 WebUI 写入口或工具权限。
- **保留绑定待办的手工执行及原待办结算。** 该分支与上一分支[共用 `team.member.invoke`](<../src/core.rs#L3933-L3953>)，但仅在[独立能力 `team.member.task_invoke` 就绪](<../tests/team_invoke.rs#L3369-L3433>)时接收 `task_id`；绑定分支未就绪不影响无任务调用。至少保留一条合法的手工受理和指派路径，使已指派的 `manual` 待办按[现有准入](<implementation/m1-contract.md#team-manual-task>)由当时受指派的成员执行，保持鉴权、工作区和 `tools` 权限不变。切换复验须按原待办 ID 核对：[成功转 `completed`](<../tests/team_invoke.rs#L3435-L3455>)、[失败转 `blocked`](<../tests/team_invoke.rs#L3471-L3541>)，各清空属主、修订只增一次并留下唯一完成记录；该运行没有派发记录，不重跑有执行史的原手工待办。已指派任务的改派与唤醒策略另定。
- **保留新自动待办的受理和首次派发。** 认证客户端可用 `team.task.save` [显式新建 `assignment_mode=auto`](<../tests/team_invoke.rs#L863-L949>)，或按当前修订将[符合准入、从未执行的手工待办转入自动队列](<../tests/team_invoke.rs#L4318-L4374>)；保留默认手工和现有指派路径，不因保存手工待办就自动运行。保持现行鉴权、作用域、工具权限、停止、预算和复核限制；前置任务完成且同队有合格空闲成员时，才[按既有调度首次派发](<../tests/team_invoke.rs#L986-L1070>)，以原待办 ID 关联派发、运行和完成记录。轻量子代理不接管这条队列。首次派发与下条重派分开验收；切换时如何处置已入队任务及完成唤醒策略另定。
- **保留明确拒绝后的受限显式重派。** 认证客户端仍经 `team.task.save` 按同一待办 ID 和当前修订显式重新入队。仅限已失败的无工具 `auto` 待办，运行和完成记录能证实发送前拒绝或 HTTP 401，且仍满足[现有准入](<implementation/m1-contract.md#team-redispatch>)；最多再尝试一次，不自动重派。保持现有鉴权、工作区隔离、停止、预算和复核限制，不新增 WebUI 写入口或工具权限，不转交轻量子代理。
  - 切换须分别复验[已受理但尚未派发](<../tests/team_invoke.rs#L4137-L4316>)和[条件就绪后最多派发一次 `attempt=2`](<../tests/team_invoke.rs#L1075-L1245>)，保留原运行、派发、完成及已有通知回执，不以新任务 ID 代替。`team.task.redispatch` 是能力公告，不代表已派发或调度就绪；结果未知不重派，切换时已受理项的处置不随本决定。
- **验收通过后，仅停收新的“领取下一条”。** [`team.task.claim_next`](<../src/core.rs#L3845-L3851>)只给同队空闲成员从无主手工待办中领取下一条合规任务，不启动执行。保留认证客户端经 `team.task.save` 按原 ID 和当前修订显式指派无主手工待办，再单独调用上文的绑定执行。此决定不涉及更换已指派任务的负责人，也不授权释放、取消或转交已认领的任务。
  - 切换须证实：即使有可领任务，认证客户端的新认领请求也被明确拒绝，任务负责人、修订和认领标记不变，不产生派发、运行或完成记录；[`system.info` 的方法列表](<../src/core.rs#L2543-L2549>)以及 [`system.info`](<../src/core.rs#L2780-L2796>)、[`team.get`](<../src/core.rs#L3688-L3700>)的 `queue_stealing` 字段都须与实际入口一致。同时按原 ID 复验显式指派不启动执行、绑定调用仍能结算。不新增 WebUI 写入口，不改变鉴权或工作区隔离。
- **退役候选，仅限已被替代且获准的主动行为（`PR-3`）**。其他改派、定向投递与通知唤醒等需逐项确认；承载已保留行为的协调器及关联入口，未经等价验收不得拆除。保留主会话的停止、预算和复核门槛，以及历史、结果、消费证据和必要的只读回查；不能因停用主动行为就丢弃旧工作。个人计划、轻量替代、默认大黑板都通过后，才可按下列门禁验收退役。

<a id="s3-team-retirement"></a>

**PR-3 切换与回退（已做同版合成演练；未放行）。** 只用隔离合成夹具。协调器[停机超时](<../src/runtime/team_coordinator.rs#L119-L142>)可能留下活动记录；旧恢复会将某些运行记为 [`orphaned`、关联任务转无主 `blocked`](<../tests/team_invoke.rs#L1839-L1855>)。进程已停不等于工作已结清；恢复状态也不证明工具没产生效果。

| 决策点 | 放行条件；不满足则不切换 |
| --- | --- |
| 冻结入口，核对旧工作 | 阻断获准退役的分支接收新工作，复验已决定保留的分支在切换后仍可使用。按工作区、会话和原 ID 清点[待派发、手工指派、仅认领](<../src/team_dispatch.rs#L25-L65>)、在途派发/成员运行、阻塞待处置；区分只认领与已有执行证据。逐项证实已结清，或有操作者批准且能按原 ID 读回的保全处置。结果或[工具效果未知](<../src/storage/team.rs#L7999-L8028>)时不重放，不擅自取消、迁移或把旧任务交给新子代理。 |
| 核对结果、定向消息和通知 | 保留任务、运行、原结果与完成记录的关联。按[现有回执](<../src/storage/team_delivery.rs#L575-L624>)分别查成员侧的注入记录（`run_id`、`injected_at`）和主会话侧输入的消费标记（`consumed_by`）；不能用消息已入队推定已消费。夹具须覆盖[结束记录已保存、通知失败或未消费](<../tests/team_invoke.rs#L3185-L3239>)以及[停控、预算或复核阻止唤醒](<../tests/team_invoke.rs#L2869-L2924>)。 |
| 回退并重新启用旧协调器 | 先停新路径，按原 ID 对账切换后谁接手、哪些已执行或消费、哪些仍待处理，再决定能否启用旧协调器。[现行启动先恢复再启动](<../src/host.rs#L148-L151>)；就绪后[重新扫描、唤醒，部分读取错误会折为空结果](<../src/core.rs#L1233-L1268>)，零唤醒不证明零积压。有缺项、重复风险或效果未知就保留两端、保持停用；代码回退或保留旧表都不能代替对账。 |

**旧的仅认领项：保留归属，未结清不切换。** 这只适用于切换前已受理的手工队列认领：按工作区、会话、队伍和原待办 ID 核对，持久认领标记须与队伍和当前负责人匹配，且能确认从未执行。先冻结相关入口、对账在途请求，再从一致的停写冷副本核对任务状态、负责人、修订、认领标记与原运行／派发／完成记录。保留原待办和归属，不因切换释放、改派或执行。仍有未结清的认领、证据有缺项或无法分清是否已执行，就不切换；不能用一次普通启动来清账。没有匹配标记的显式指派、有执行史或效果未知的任务均不适用此处置；不能仅凭 `in_progress` 或观察窗口为空来分类。

**对账时不能用的捷径。** `team.mode.set(false)` 不是停写开关。它不会关闭[任务保存／认领](<../src/core.rs#L3830-L3851>)、[直接调用成员](<../src/core.rs#L3933-L3953>)或[定向消息与唤醒](<../src/core.rs#L3763-L3803>)；隐藏 WebUI 标签或仅关闭协调器也不能代替封住这些入口。先确认入口停止接新工作，并核对已通过准入的[在途请求批次](<../src/core.rs#L1971-L2044>)，再按工作区、会话和原 ID 保存停机前证据；[整个 Core 的停机](<../src/core.rs#L1414-L1423>)也不保证所有活动都已结清。不要用正常启动来做只读盘点：恢复本身会[将原派发标为孤儿并释放相关成员的板锁](<../src/storage/team.rs#L7735-L7817>)；[认领另按原记录核对](<../src/storage/team.rs#L1694-L1730>)，只释放标记匹配且没有运行或派发记录的认领，不将手工指派或有执行史的任务退回待认领。即使协调器不运行，[主 runtime 激活](<../src/runtime.rs#L1842-L1865>)仍会扫描未消费输入。

**收条不是结果。** 任务、派发、成员运行、结果／完成、工具意图与效果应按原 ID 相互核对。`delivered` 只说明消息已记录；成员侧用[底层按消息 ID 的读查](<../src/storage/team_delivery.rs#L437-L512>)区分尚未绑定、已绑定但未注入，以及 `run_id / injected_at` 均有记录。后两种在启动扫描中都不属于未绑定消息；[公开消息回执](<../src/storage/team_delivery.rs#L602-L624>)也不会透出尚未注入的绑定，不能靠它判定是否可重投。主会话侧按 `input_id → consumed_by` 核对[已提交的请求快照](<../src/storage/business.rs#L393-L437>)，不能推定服务商成功响应。带 `limit` 的[消息](<../src/core.rs#L3805-L3828>)、[完成列表](<../src/core.rs#L3609-L3621>)不覆盖整份积压；要核对的是停写时所有待办与保留记录，不是某个 UI 窗口或只含聊天的导出。缺少可对应的证据、查询失败或不清楚是否有切换后的新写时，不启用执行路径，也不以旧快照覆盖。

**本轮合成验收。**
- [停机、回读、再启用夹具](<../tests/team_invoke.rs#L3806-L4008>)用同一临时库和回环模型，按原 ID 核对四类任务：手工指派原样保留、仅认领项回到手工队列、在途项保留原派发／运行与一条孤儿完成记录并转为无主 `blocked`、已明确未执行的自动项仍待派发。未就绪时无新增派发或请求。启用后只执行夹具明确纳入的未启动项并消费其完成通知，旧孤儿仍只有一次派发和原完成记录。另有[无 runtime 读回](<../tests/team_invoke.rs#L1592-L1691>)与[停机超时](<../src/runtime/team_coordinator.rs#L1201-L1330>)的独立对照。
- [绑定后、未注入即停机的夹具](<../tests/unit/storage/team_tools.rs#L2862-L2910>)按原消息和运行 ID 读出 `orphaned`、无注入回执，且启动扫描不再选择该消息；未重新绑定或补发。[工具恢复夹具](<../tests/unit/storage/team_tools.rs#L2846-L2860>)区分只读 KB 的 `interrupted/none` 与已开始且无回执的文件工具 `unknown`，不重跑工具。[实时投递](<../tests/team_tools.rs#L4230-L4324>)只进入后续请求，不改写已发出的请求。
- [自动完成通知](<../tests/team_invoke.rs#L3032-L3095>)和[手工完成通知](<../tests/team_invoke.rs#L3185-L3239>)在唤醒失败后仍落盘、未消费；确认输入后重送的是唤醒提示，不是原成员运行。[旧消息和通知不解除新的停控](<../tests/team_invoke.rs#L2800-L2867>)；[新鲜定向消息也不能解除预算限制或待复核](<../tests/team_invoke.rs#L2869-L2924>)。`injected_at` 和 `consumed_by` 证明纳入持久请求，不等于远端收到或执行。
- [不启动协调器的对照](<../tests/team_invoke.rs#L4013-L4135>)中，同版 Core 完成恢复并激活 runtime，`system.info` 公告 `auto_dispatch=false`、`task_invoke=true`。认证客户端先保存无主手工待办，再经 `team.task.save` 用原 ID 和匹配修订指派；保存未写认领标记，未产生派发、运行、完成或模型请求。随后独立绑定执行，原 ID 结算并只留一条完成记录，没有派发记录。同一保存入口仍接受新的 `auto` 待办；它保持 `pending`，手工完成通知仍被主运行时消费。本对照只验证按 ID 指派、手工执行和既有受理边界，不证明已关闭 `claim_next`、停止自动受理或停止唤醒。
- [单独停收新领取的隔离对照](<../tests/team_invoke.rs#L4507-L4668>)使用同一测试比较当前 Core 和从同源临时副本编译的候选。当前构件对同队空闲成员确实能领取合规待办；候选对同样的认证请求返回 `-32601`，同批读请求仍成功。旧认领按原 ID 读回，负责人、修订及标记不变；可领项与另一会话的任务不变，未新增派发、运行、完成或模型请求。不同时修正两个 `queue_stealing` 字段会被该对照抓住；完整候选保留字段但均报 `false`，并撤下方法公告。
  - 候选的 41 项适用用例通过（两项依赖旧入口领取成功的用例仍在当前构件通过），包括按 ID 指派和手工结算、首次自动派发、明确拒绝后的受限重派及未知结果不重派。只关闭了临时候选的领取入口。旧认领夹具没有跑启动恢复；[独立 Core](<../src/host.rs#L148-L151>)和[工作区 worker](<../src/workbench_worker.rs#L470-L477>)正常启动仍会恢复，可能释放仅认领项。未验收实际升级、在途请求收敛或[仍假定可领取的浏览器烟测](<../scripts/browser_smoke_team_overview.py#L23-L29>)。
- [失败后显式入队的对照](<../tests/team_invoke.rs#L4137-L4316>)使用临时库和回环模型，首个无工具请求收到明确的 401，失败完成通知已消费。同版 Core 重开后不启动协调器：虽是 `auto_dispatch=false`，仍公告 `team.task.redispatch`，认证客户端可经 `team.task.save` 用原 ID 和匹配修订将合格的失败项转回 `pending`。再次停机恢复后，该项仍是候选，原 `attempt=1`、运行、派发、完成记录和通知的 `consumed_by` 均未改变，未发第二次请求。切换清点须区分从未执行的首次派发与已有失败记录、已显式受理的再次尝试；`pending` 不能代替执行授权。此对照只验证受理与保全，不覆盖第二次实际执行或结果未知的请求。
- [未知响应的重派对照](<../tests/team_invoke.rs#L4376-L4505>)让回环服务收到唯一的成员请求后不返回响应头。旧准入仅凭齐全的 `failed` 记录就接为 `pending`；收紧后，保存、候选扫描和派发事务均拒绝。模拟旧准入已写入 `pending` 的临时记录，恢复仅将原项转回 `blocked`，保留原运行、派发和完成记录；再次恢复不再改写，不发第二次成员请求。此修复只落实未知结果不重放，不决定切换时其他已受理项如何处置。

**观察窗口不能替代保全对账。** `team.member.observe` 的[游标只翻成员消息](<../src/storage/team_observation.rs#L14-L23>)；[运行和工具各只显示最近十项](<../src/storage/team_observation.rs#L244-L305>)，工具效果和完整结果不在该观察回执里。旧 ID 不出现在页面，不代表该运行不存在或可以补跑。[会话记录 ZIP](implementation/kb-reuse.md#保存内容与排除边界)也不包含全部团队业务状态；保全要用[完整停机备份](implementation/kb-reuse.md#offline-backup)，在新目录用原归属和 ID 对账。

[同版冷备回归](<../tests/unit/core/team_observation.rs#L471-L473>)只在当前 Core 的临时库造合成历史。确认一条旧成员运行与工具不在观察窗口后，释放源库持有者，以现有工具备份、恢复到全新目录；不启动恢复库，直接只读按原工作区、会话和 ID 对账旧运行、完成记录及工具证据。运行仍是 `failed`，完成记录仍是 `orphaned`，工具效果仍是 `unknown` 且无结果。备份成功既不授予执行权，也不证明切换后没有新写入。

[仅认领与显式指派的冷备对照](<../tests/unit/core/team_observation.rs#L677-L679>)复用同一离线备份流程。两个手工待办都为有主的 `in_progress`；按原归属和 ID 只读核对，队列认领仍有与队伍、负责人匹配的原标记，显式指派没有该标记。两者的负责人、修订均未变，且没有关联运行、派发或完成记录。这里只证明能区分这两种记录、冷备能保全证据；没有释放或执行任务，也没有运行启动恢复或验收切换门禁的实际执行。

**仍不放行。** 阻断新“领取下一条”只在隔离候选验证，旧仅认领项只验收了冷备保全，不是既有服务的切换／回退验收。实际冻结入口、在途请求结清、正常启动恢复的影响和不同入口完整按原 ID 对账尚未验收。已明确保留无任务直接调用、按 ID 的手工指派与绑定执行，以及新自动待办的受理、首次派发和明确拒绝后的受限显式重派。其他改派、双向投递与完成唤醒，以及切换时除上述仅认领项外的已受理记录如何处置，仍需逐项确认。决定和复验之前，不停用、不删入口或旧表，不将旧工作交给新子代理，也不启动仍有未知项的旧路径。

### 2.2 `S-2`：KB 回归轻量双层笔记 + FTS5 + 人工审批写入（21 表 + 50 Trigger → 9 表、0 Trigger）

- **坚定保留**：Workspace / Global 双作用域、分类树、标签、笔记 CRUD + 修订历史、受控工作区导入（`cap-std` + `protected_paths`）、SQLite FTS5 全文搜索、模型读 + **模型写经人工审核确认**（`kb_change_proposals`）、单作用域简单导出。
- **拟退役（未批准）**：须先通过 PR-0 和 S-3，由操作者决定是否放弃复杂合并、整理、图谱与配额。拟删 37 个 Rust 模块（两套 `kb_merge*` 合并状态机、`kb_organization` 模型整理、`relation_graph`/`relation_query`/`evidence_links`、`kb_quota` 3 表与 50 Trigger、`kb_ledger` `_pa_ledger` 有损裁剪器与 `kb_audits`/`kb_ops`）；12 个前端 `kb-merge-*.mjs`/`kb-organization.mjs`/`kb-review-relations.mjs`；58 个重型测试/烟测文件；将 `src/storage/kb.rs`（12,295 → ~2,400 LOC）、`src/kb.rs`（4,573 → ~1,500 LOC）与 `kb.mjs`（6,373 → ~1,600 LOC）大幅瘦身。
- **拟议的新笔记格式与配额**：
  - 放宽 `kb_items` 三要素（`process`/`structure`/`relation_summary`）非空硬约束，新笔记只需 `title + body`，旧列原样保留；
  - 配额改用简单单条文本上限（1 MiB）+ 单 Scope 条目数上限（`COUNT(*)`），彻底清零 50 个 Trigger。

<a id="s2-kb-preservation"></a>

**PR-5：何时可以删除旧证据和关系表？** 仅在 PR-4 通过后，用隔离的合成旧库演练下表；不拿用户库做测试。现有夹具中[草稿直接持有证据](../tests/unit/kb_merge_candidates.rs#L188-L200)，且[恢复的草稿可按 ID 读取，但普通搜索不返回](../tests/kb_tools_vertical.rs#L1589-L1600)。只遍历活跃笔记会漏项；搜索命中也不能证明关系可恢复。下列条件尚待迁移实现验证。

| 验收项 | 放行条件；不满足则保留旧库、不删表 |
| --- | --- |
| 原文与引用 | 在一致的停写快照中，按 workspace 身份和 global 分开清点。按[旧表定义](../src/kb.rs#L227-L264)逐字段核对证据、关系及两者的关联，包括证据的所属条目与来源、关系两端和方向。不得遗漏无关联证据的关系，或把同文不同 ID 合为一条。草稿、归档条目和不能折叠的记录须有可逐项读回的去处；保留条目/提案的[状态与独立归档标志](../tests/kb_export.rs#L788-L797)，不为可搜索而恢复可见。 |
| 正文与检索 | 只把获准折叠的正式证据作为 Markdown 附录追加到所属笔记；保留原正文，重跑不重复追加或增加修订。重建 FTS5 后，应可见的附录能搜到，草稿和未获批候选不进入普通搜索，作用域不串读。超出新上限或对账不符则停止，不截断。 |
| 修订与审批 | 保留历史修订、[候选原文与审核结果](../tests/kb_export.rs#L583-L616)；不能把待审或已拒候选写入正式正文。正文改变时须记录新修订，不能改写旧提案的基线以绕过[审批时的版本检查](../src/storage/kb.rs#L4194-L4214)。仍引用旧证据或关系的待审提案须有可验证的审核路径，否则不删表。 |
| 留底与回退 | 私有 `kb-legacy-relations-backup.json`（`0600`）保存结构化原记录及关联，留在原访问边界内，核对来源、摘要并读回比对；它和[单作用域资料导出](../tests/kb_export.rs#L507-L515)都不是整库回滚。切换前先把[完整停机备份](implementation/kb-reuse.md#offline-backup)恢复到新目录，核对源库身份、切换点和上述数据。中断演练须证明发布前不改源、重跑不重复；发布后仅在能证明无新写时才可回切。已有新写或写入情况未知时，保留两端并停写，不以旧备份覆盖。 |

### 2.3 `S-1`：存储单源化（SQLite `events` 唯一权威源，退役外部 JSONL 双写）

- **直接删除**：9 个 Rust 存储文件——`src/storage/{journal,backup_verification,retirement_files,session_dependencies,session_retention,session_retirement,session_retirement_group,archive_retention,history_index}.rs`（共 5,455 LOC）及 18 个关联测试/基线脚本（~7,425 LOC）；`src/storage.rs` 与 `open.rs`、`retention.rs`、`lifecycle.rs`、`session_history.rs` 大幅坍缩；`operations`、`journal_heads`、`event_index`、`business_audits`、`verification_aliases` 全部退役。
- **干净的 `events` 表与单事务不变量**：
  - `events(session_id, seq, event_id UNIQUE, schema_version, type, impact, created_at, payload_json, checksum, visible_role, visible_text)` 使用 `PRIMARY KEY (session_id, seq) WITHOUT ROWID` 聚簇索引（游标分页纯 B-Tree 顺序扫描 `O(log N + K)`），配 `events_fts`（FTS5 trigram）替代内存 `history_index`。
  - `session.create` 与 `archive/delete/restore` 在单个 SQLite `IMMEDIATE` 事务内原子写入元数据与事件，**永不存在两阶段中间态**；物理删除仅对 `lifecycle='deleted'` 且无活动运行的会话执行 `DELETE FROM sessions WHERE id=?1`（`ON DELETE CASCADE`），孤儿资产通过 `--asset-gc` 扫描 SQLite 引用清理。
  - **导出 100% 向前兼容**：`bundle.rs` 改为从 SQLite 流式生成 ZIP 内 `events.jsonl`，`--verify-export` 格式零变化；另提供 `progressive-agent export-jsonl` 供随时命令行查看裸 JSONL。

<a id="s1-offline-cutover"></a>

**S-1 离线切换与回退门禁（拟议，未放行）**。只有 PR-0 放行、S-3 和 S-2 完成，且操作者确认裸 JSONL 使用方、停机窗口和恢复方案后，才进入 S-1。当前[数据库版本为 36](../src/storage.rs#L37-L39)，[停机备份](implementation/kb-reuse.md#offline-backup)使用 `offline-backup/2`；它们不提供 v100 迁移或反向转换。

- **哪些旧库能迁？** PR-7 拟将 `v23..=v36` 转为 v100。新目录初始化与打开原生 v100 不属于迁移。对已有旧库，未来的打开路径只为经夹具验收的源版本提示 `migrate-storage`；范围外（含 `v1..=v22`）、无法识别或损坏的库原样保留，不自动升级，也不提示运行不适用的命令。
- **何时能切换？** 停机并取得与 Core 相同的独占锁；目录换名期间也不得让新写入者打开任一目录。`--dry-run` 只读，不调用会[建文件、启用 WAL 并迁移 schema](../src/storage/open.rs#L1261-L1298)的正常打开路径。正式迁移在同一文件系统的私有 staging（`0700`）中构造新库，不就地改源。
- **怎样证明迁全了？** 除 `integrity_check`、`foreign_key_check` 和逐表计数外，须核对保留数据的逻辑内容（含已提交但未 checkpoint 的 WAL）、每个会话的完整事件序列及校验值、资产引用及文件摘要。尾行损坏或任何不符均报告并停止，不截断源文件。全部通过才可原子发布，保留能核对身份、**实际源版本**和切换点的原库；切换中断若不能确认哪个目录已生效，两边都不开放写入。

| 切换状态 | 无损回退条件 |
| --- | --- |
| 发布前失败 | 旧库仍为权威；不以未发布的 staging 替换它。 |
| 已发布，仍在停写窗口 | 确认两端停机、原库身份及切换点吻合，并证明新库自发布后无持久写入，再保留新目录、用匹配的旧版恢复原库。“没有用户操作”不是证明。 |
| 新库已有持久写入，或写入情况未知 | **禁止用旧快照覆盖新库**。保留两端、停写；只能采用已验证能保留新增数据的恢复方案。仅改元数据时事件数和末条事件也可能不变；它们不能证明可回退，`git revert` 也不会回退数据。 |

开放 v100 写入前，必须用合成夹具验证其完整备份能恢复到新目录；若这依赖 PR-9 的 `offline-backup/3`，PR-8 保持离线，不按上线验收。会话导出可验证兼容性，但[不能代替完整备份](implementation/kb-reuse.md#保存内容与排除边界)。夹具通过也不构成真实库迁移授权。

<a id="s4-process-boundary"></a>

### 2.4 `S-4`：审查现行分进程接入

- **硬边界**：包括 Linux 默认工作台在内，WebUI 与 Core 始终不同进程。保留浏览器 HTTP/WS 鉴权、工作区选区与权限、Host 和工作区 worker 的隔离，以及有界传输与断线后的未知结果处置。
- **审查 `task-15`**：[现行接入矩阵](architecture-review.md#separate-process-ingress-review)区分启动拓扑、受管载体、子进程命令以及私有工作区 socket。相同对外 RPC 不表示内部职责相同；不将 Linux 的隔离验证外推为其他平台或任意外部插件的运行承诺。
- **条件后续 `task-16`**：只有记录了实际重复、故障或维护成本，才选一项可独立验收的改动；针对受影响入口验证启动、鉴权、选区、断线/恢复，保留未获准改变的配置与入口。不安排 `CoreBackend` 或新桥作为前置，也不设计假想的混版兼容。
- **仅留档**：原 `PR-10` 预设嵌入抽象已被上述审查取代；原 `PR-11` 单进程内嵌和依赖该方案的 `PR-12` 拆桥已否决，不领取、不作为完成或回退方案。

---

## 3. 独立批次与 Go/No-Go 门禁

<a id="pr-0-compatibility"></a>

**PR-0 的决定：保留行为，只删除第二种拼写。** PA 尚未发布，操作者已批准退役 13 个 Team 短名和个人计划短名 `plan.get`，不保留历史兼容入口。固定能力总数的断言[已清理](defects.md#已清零的全部-p022与-p11212)；[烟测](../scripts/browser_smoke_capabilities.py#L90-L146)仍校验存储版本、必需能力和重复项。

调用方只需改 JSON-RPC 的 `method`：原 Team 短名加 `team.` 前缀（如 `member.invoke` → `team.member.invoke`）；读个人计划改用 `session.plan.get`，`tasknode.list` 仍可读取同一计划。参数、权限和结果不变；旧名返回 `-32601`（方法不存在）。

**退役前的冻结取证。** 以下 `stdio`、受管 Loopback、手动 Workbench 与混版记录中的方法名、请求和结果均为当时构件的实测，不是当前调用示例或外部版本支持承诺。

**当时配套构件的实测边界。** 在隔离的单工作区兼容模式，原生 WebUI 经[鉴权 HTTP 入口](../plugins/webui/src/transport.rs#L979-L996)和 `stdio` 桥接 Core：14 个短名均不在 `system.info` 能力表，但 `member.list`、`message.list`、`task.list`、`board.list`、`board.history` 和 `plan.get` 仍可在认证后调用。六组短名和规范名的 JSON 结果一致，`params: {}` 均返回 `-32602`；`plan.get`、`session.plan.get` 和 `tasknode.list` 读到同一份初始空计划。未登录调用 `plan.get` 返回 HTTP 401。

这次只读对照用规范名准备停控临时会话的成员、消息、手动任务与黑板历史，模型请求与探测均为零；它没有覆盖旧写名。

<a id="pr-0-managed-loopback-read"></a>

**Linux 单工作区受管 Loopback 补证。** 同一对 Core/WebUI 构件用 `transport = "loopback"` 启动；按[宿主](../src/host.rs#L645-L698)和 [WebUI](../plugins/webui/src/transport.rs#L1551-L1578)的回环分支承载业务 RPC。实测前后从自有两进程的套接字确认同一对已建立的 IPv4 回环连接，与 WebUI HTTP 监听分开。经鉴权 HTTP 重用上述六组只读夹具：短名与规范名的完整 JSON 结果一致，12 笔空参数请求均为 HTTP 200、JSON-RPC `-32602`（无 `result`）。三个读计划名仍返回同一份初始空计划，14 个短名均不公告；匿名 `plan.get` 仍是 HTTP 401。

仅用规范名准备停控合成会话，未调用旧写名；读前后均无主会话输入、运行或活动轮次。整个夹具的模型请求与探测为零，临时数据已清理。未重跑 `stdio`，也不覆盖回环上的非空计划、旧写名、握手失败、重启、托管工作台或混版。

**工作台多工作区补证。** 在同一隔离 Core Host 的两个临时 Worker 工作区（A、B），同一已登录客户端经[工作台 WebUI HTTP 入口](../plugins/webui/src/workbench.rs#L248-L283)调用 `plan.get` 和 `session.plan.get`：选择会话所属工作区时，两个方法均返回该会话的同一份初始空计划；双向互换 `X-PA-Workspace` 时，均返回 HTTP 200、JSON-RPC `-32021`（无 `result`）；用 A 的会话 ID 省略选区头时，均返回 HTTP 400。本次只验证这对 RPC 的选区行为，未覆盖多工作区的 `tasknode.list` 与其他短名。

<a id="pr-0-nonempty-plan"></a>

**非空个人计划补证。** 沿用同一对构件和单工作区鉴权 HTTP／`stdio` 入口，在隔离会话用一次合成主轮执行 `task.plan.get` 和 [`task.plan.set`](../src/runtime/plan_tools.rs#L943-L969)，按读到的修订 0 保存两项计划。确认该轮完成并停控后，另一鉴权客户端用 [`plan.get`、`session.plan.get`、`tasknode.list`](../src/core.rs#L3918-L3924) 各读一次：均为 HTTP 200，完整 JSON 结果都等于工具写入收条（修订 1）。两项顺序和依赖关系、`done` 的完成时间、`blocked` 的等待条件、正文换行与首尾留白均保留，并有两条对应的 `tasknode.updated` 事件。

读前后核对的单条输入、单条已完成运行、停控状态与 29 条会话事件均不变，Team 任务仍为空。三次回环模型请求都用于准备夹具，读取期间未新增模型请求或探测，临时数据已清理。未验证跨重启或多工作区的非空计划，也未重跑空计划基线。

<a id="pr-0-loopback-nonempty-plan"></a>

**受管 Loopback 上的非空个人计划补证。** 同一对构件在隔离单工作区用回环业务桥提供鉴权 HTTP。合成会话 A 用一次主轮执行 `task.plan.get`／`task.plan.set`，按修订 0 写入两项计划并完成主轮；会话 B 不提交输入、不写计划。两者停控后，另一个鉴权客户端用 `plan.get`、`session.plan.get` 和 `tasknode.list` 分别交替查 A、B。六笔均为 HTTP 200：A 的三份完整 JSON 都等于本轮工具写入收条（修订 1），B 的三份都为 B 自己的初始空计划（修订 0）。[存储按会话 ID 读取计划和节点](../src/storage/plan.rs#L53-L89)。

A 的两项顺序、依赖、`done` 完成时间、`blocked` 等待条件和正文留白原样保留，两条 `tasknode.updated` 事件与写入收条相符。查询前后 A 的一条输入、一次已完成运行和 29 条会话事件不变；B 无输入或运行，两条会话事件不变；两边都无在途运行或 Team 任务。自有回环连接前后相同。三次本地模型请求只用于准备 A，读取阶段未新增请求或探测；临时数据已清理，未重跑 `stdio` 或早先的回环矩阵。本次不覆盖重启、多工作区非空计划或混版。

<a id="pr-0-workbench-nonempty-plan"></a>

**手动 Workbench 上的多工作区非空计划补证。** 沿用同一对构件；WebUI 用 `--workbench-connect` 连接自有 Core Host 的私有 Unix 套接字，这不是[受管 Loopback 握手](architecture-review.md#managed-loopback-retirement)。两个 Worker 各有一个合成会话，只有 A 通过计划工具把两项计划从修订 0 写到 1，B 保持修订 0 的空计划。两会话停控后，另一鉴权客户端用 `plan.get`、`session.plan.get` 和 `tasknode.list` 查询：六笔正确选区均为 HTTP 200，A 的完整 JSON 等于本轮工具写入收条，B 的完整 JSON 等于 B 自己的初始空计划。

再用三种读名分别双向错配 `X-PA-Workspace` 与会话 ID：六笔均为 HTTP 200、JSON-RPC `-32021`（`session not found`，无 `result`）；用 A 的会话 ID 调 `tasknode.list` 而省略选区头，返回 HTTP 400。两边的停控状态、输入、运行、Team 任务以及完整会话事件页（A 29 条、B 2 条）前后不变。三次本地模型请求只为准备 A，查询未新增请求或探测。私有套接字和两 Worker 在查询前后没有变更，退出后确认两 Worker 均已结束并清理夹具。未重跑空计划矩阵，不覆盖受管 Workbench 启动、其他短名或混版，也不构成退役批准。

<a id="pr-0-mixed-loopback-plan"></a>

**混版补证：较新 Core 搭配历史 WebUI，只验计划读取。** 从本地祖先提交 `63175e0` 的源码按锁文件离线重建 WebUI，与上述冻结 Core 放入隔离的[同级安装布局](../src/host.rs#L359-L391)。在 Linux 单工作区用 `transport = "loopback"` 启动。自有 Core 与历史 WebUI 子进程之间是同一对已建立的回环连接，和 HTTP 监听分开；从该监听获取的 `/static/app.mjs` 与历史提交的嵌入资源字节一致，且摘要不同于当前资源。

用一次合成主轮经计划工具从修订 0 写入两项计划，再停控。另一鉴权客户端经历史 WebUI 调 `plan.get`、`session.plan.get`、`tasknode.list`，三笔均为 HTTP 200，完整 JSON 都等于当轮工具写入收条（修订 1）；节点依赖、阻塞字段、完成时间和留白原样保留，两条对应节点更新事件可查。读取前后这一条输入、一次已完成运行、停控与 29 条会话事件不变。三次本地模型请求只用于准备，读取未新增请求或探测；私有运行夹具已清理。只验证该配对和三个读名，不覆盖反向搭配、浏览器交互、混版写短名或外部客户端。

<a id="pr-0-reverse-mixed-loopback-plan"></a>

**反向混版：历史 Core 搭配冻结的较新 WebUI，只验计划读取。** 从同一个本地祖先提交 `63175e0` 按锁文件离线重建 Core，与较新 WebUI 放入私有同级目录，在 Linux 单工作区通过受管 Loopback 启动。自有 Core 与 WebUI 子进程之间的回环 TCP 连接前后相同，并与 HTTP 监听分开。该监听实际返回的 `/static/app.mjs` 与较新源码逐字一致，与历史资源不同。

同样在一次合成主轮用工具写入两项计划并停控；另一鉴权客户端经较新 WebUI 分别调 `plan.get`、`session.plan.get` 和 `tasknode.list`。三笔均为 HTTP 200，完整 JSON 都等于历史 Core 在该轮给出的写入收条（修订 1）。节点状态、依赖、完成时间、阻塞条件、正文留白和两条对应节点更新事件均保留。读取前后一条输入、一次已完成运行、停控及 29 条会话事件不变；三次本地模型请求只用于准备，查询未新增请求或探测，私有运行夹具已清理。未重跑正向配对，也不覆盖混版写短名、浏览器交互或真实部署。

<a id="pr-0-mixed-browser-personal-plan"></a>

**反向混版的 Firefox 个人计划旅程。** 沿用[历史 Core `63175e0` 与冻结的较新 WebUI](#pr-0-reverse-mixed-loopback-plan)，不重跑三读名 HTTP 矩阵。在同一类隔离 Linux 单工作区中，确认受管 Loopback 的自有 TCP 连接前后相同。用新的合成会话写入两项计划并停控；隔离 Firefox 通过原生登录和会话选择打开该会话。浏览器看到 `session.plan.get` 和 `tasknode.list` 已公告、`plan.get` 未公告；此次只发出两次 `session.plan.get` 计划请求，均为 HTTP 200，完整结果均等于该会话的工具写入收条，没有回退读名或计划写入。

按[既有个人计划入口](architecture-review.md#browser-smoke-personal-plan-journey)原生展开摘要、任务页和提醒，两个列表都按顺序显示同两项（已完成、阻塞）；详情保留原文留白、依赖与阻塞说明，并显示完成时间、修订 1 和 600 秒的只读提醒周期。浏览前后同一条输入、一次已完成运行、停控状态、空 Team 任务与 29 条完整会话事件均不变；三次本地模型请求仅用于造数，浏览时无新增请求或探测，临时夹具已清理。只验证该配对的这一条浏览器路径，不覆盖较新 Core 搭配历史 WebUI 的浏览器旅程、缺少规范能力、混版写短名或真实部署；外部依赖未知，退役仍待操作者确认，S-3 不放行。

<a id="pr-0-mixed-browser-plan-switch"></a>

**较新 Core + 历史 WebUI 的 Firefox 会话切换。** 在隔离单工作区用[正向混版构件](#pr-0-mixed-loopback-plan)启动受管 Loopback，自有 TCP 连接前后相同，不重跑三读名矩阵。先将合成会话 A 写入两项计划（修订 1）并停控，B 停控且无输入，保留初始空计划。Firefox 原生按 A → B → A 选择会话，本次三段分别观测到 2／1／1 次 `session.plan.get`，均为 HTTP 200。A 的完整结果等于工具收条，B 的完整结果是本会话的修订 0 空计划；未发旧读名、替代读名或计划写入。

从 A 已展开的摘要、任务和提醒切到 B 后，20 次 DOM 取样（5 次在 B 回执到达前，15 次在空态渲染后）均无 A 的计划行或修订残留；回执到达前原摘要已关闭、修订清空、提醒区域隐藏。回 A 后两个列表恢复原顺序和状态。浏览前后两个会话均停控，完整事件页分别为 29／2 条，输入、运行和空 Team 任务均不变；三次本地模型请求只用于准备，无浏览新增请求或探测，临时夹具已清理。只覆盖这次同工作区切换，不覆盖强制迟到回执、另一方向切换或混版写入；两种配对的浏览器个例不构成外部兼容保证，退役仍待操作者确认，S-3 不放行。

<a id="pr-0-board-write-compatibility"></a>

**黑板写短名补证。** 沿用同一对 Core/WebUI 构件，经上述单工作区鉴权 HTTP 和 `stdio` 桥，在一个停控的合成会话内，分别用 `board.acquire`、`board.put`、`board.release` 及其 `team.` 规范名编辑两个新键。两组各 8 笔（4 次成功、4 次拒绝，均为 HTTP 200）。[存储读回](../src/storage/team.rs#L3238-L3275)经另一个鉴权客户端确认，同一条目修订从 1 到 2，历史只留下「创建／更新」两条，正文的换行和首尾空白不变，释放后读不到活动锁。

持锁重复申请、提交旧修订、释放后用原锁令牌重写均返回 `-32020`；错令牌释放返回 `-32021`。旧修订冲突报告当前修订 1；四种拒绝均无 `result`，独立读回确认黑板、锁和对应历史不变。三个短名仍不公告；操作前后读回均为停控、无输入和运行。模型请求与探测为零，临时数据已清理。

<a id="pr-0-loopback-board-lease"></a>

**受管 Loopback 上的黑板共享锁补证。** 在同构件的 Linux 单工作区回环业务桥和停控合成会话中，用旧 `board.acquire` 取锁、规范 `team.board.put` 首写、规范 `team.board.release` 释放；另一个新键交换两套写名。两组的锁令牌在各自键内跨写名可用，[Core 派发](../src/core.rs#L3858-L3896)不区分入口拼写。两组各 8 笔，均为 HTTP 200：每组 4 次成功，保存同一条目至修订 2，独立鉴权客户端读回各两条创建／更新历史，正文换行和首尾空白不变。

每组 4 次拒绝均无 `result`：重复取锁、旧修订写入、释放后持原令牌按当前修订写入返回 `-32020`；错令牌释放返回 `-32021`。旧修订冲突报告当前修订 1；所核对的黑板、活动锁和对应历史在每次拒绝前后相同。最终有两条记录，没有活动锁，主会话仍停控且无输入或运行。自有回环连接前后相同，模型请求和探测为零，临时数据已清理。未重跑 `stdio` 或早先的回环矩阵，未验证令牌跨键、自然过期、并发、重启或托管工作台。

<a id="pr-0-message-write-retry"></a>

**消息旧写名重投补证。** 同一对构件和同一隔离 HTTP／`stdio` 入口，仅验证已停控的合成会话中负责人发给普通成员的消息。用两个新业务操作编号，分别以 `message.send` 首发、`team.message.send` 重投，以及反向操作。原样跨名重投都返回同一完整收条；同一编号只给正文多加一个尾空格，两次均返回 HTTP 200、JSON-RPC `-32020`（`team_message_operation_reused`，无 `result`）。

另一个鉴权客户端按会话和收件人分别读回：两次首发各新增一条，重投和拒绝均不改变条目或原文。停控标记不变，会话状态无主会话输入或运行，消息列表无注入或消费收条；模型请求和探测为零，临时数据已清理。未核对内部通知、成员运行或投递队列表，也不覆盖成员发给负责人的唤醒、并发重投或跨重启。

<a id="pr-0-loopback-message-retry"></a>

**受管 Loopback 上的消息重投补证。** 同一对构件改走上述 Linux 单工作区回环业务桥，确认自有连接在六笔请求前后相同。仍只在停控合成会话，由负责人向普通成员发消息。用 `message.send` 首发、`team.message.send` 原样重投，再换用新操作编号反向做一组；两次重投均返回原完整收条。每组再以各自的原操作编号给正文追加一个尾空格，均返回 HTTP 200、`-32020`（`team_message_operation_reused`，无 `result`），符合[存储的原文对照](../src/storage/team.rs#L1912-L1952)。

另一鉴权客户端分别按会话和收件人读回，条数为 `0→1→1→1` 和 `1→2→2→2`，两条原文的换行和首尾空白不变。仍为停控，主会话无输入或运行，消息列表无注入或消费收条；零模型请求和探测，临时数据已清理。没有重跑 `stdio` 基线或回环只读矩阵，不覆盖断线后的自动重试、并发、跨重启、内部分发或其他写短名。

<a id="pr-0-task-save-revision"></a>

**任务旧写名修订保护补证。** 沿用同一对构件和隔离鉴权 HTTP／`stdio` 入口，在停控合成会话中，用扁平参数的 `task.save` 创建修订 0 的手动、未指派任务，指定一个前置任务和写路径范围。用嵌套 `task` 的 `team.task.save` 更新时，顶层 `expected_revision: 0` 优先于任务内的 `revision: 1`，保存为修订 1。随后省略 `expected_revision` 的旧写名以回显修订 1 更新，保存为修订 2。

在修订 1 和 2 时分别用旧名和规范名提交过期的 `expected_revision`：即使任务字段 `revision` 回显当前值，要求清除依赖的更新也被拒绝（HTTP 200、JSON-RPC `-32020`，含正确的任务 ID 和当前修订，无 `result`）。五笔目标保存中三次成功、两次拒绝；另一鉴权客户端逐笔读回修订 `0→1→1→2→2`。局部更新保留说明原文、前置依赖和写路径范围；两次拒绝前后完整任务列表不变。主会话仍停控、无输入和运行，模型请求及探测为零，临时数据已清理。只验证这两种参数形状和有效整数修订，不覆盖并发保存、任务分发或内部通知。

<a id="pr-0-loopback-task-revision"></a>

**受管 Loopback 上的双编辑者任务保存补证。** 在同构件的 Linux 单工作区回环业务桥中，两个独立鉴权客户端每组先读同一任务列表。第一组同读修订 0，A 用扁平 `task.save` 先改标题，B 用嵌套 `team.task.save` 提交仍基于修订 0 的草稿；第二组同读修订 1，由 B 的规范名先改标题，A 用旧名提交仍基于修订 1 的草稿。过期草稿均试图清除前置依赖、改写说明和写路径。四笔保存均为 HTTP 200，两次先写成功，两次过期保存均由[修订检查](../src/storage/team.rs#L2589-L2601)拒绝为 `-32020`（无 `result`），报告同一任务 ID 和当前修订 1、2。

第三个鉴权客户端逐笔读回 `1→1→2→2`，每次拒绝前后完整任务列表相同，前置依赖、带换行和留白的说明及写路径保留。主会话仍停控、无输入或运行；自有回环连接前后相同，模型请求和探测为零，临时数据已清理。这是顺序提交的过期草稿保护，不是并发写入、跨重启或任务分发验收；未重跑 `stdio` 或早先的回环矩阵。

<a id="pr-0-member-stop-claim"></a>

**空闲成员停止旧写名补证。** 沿用同一对构件，经隔离单工作区的鉴权 HTTP／`stdio` 入口，在两个停控合成会话 A、B 各准备一个空闲成员和一项已认领、未运行的手动任务。用 `member.stop` 和 `team.member.stop` 分别将 A 的会话 ID 与 B 的成员 ID 配对，均返回 HTTP 200、JSON-RPC `-32021`（`team member not found`，无 `result`）。另一鉴权客户端读回两队的成员、任务、消息和活动，均不变。

随后用旧写名停止正确配对的 A 成员：成员修订从 0 到 1，原任务修订从 1 到 2，由 `in_progress` 退回无主 `pending`，只新增一条说明归还原因的系统消息。规范名原样重试返回同一成员回执，未再次改修订或写消息；四笔请求每次读回，B 都保留原认领。两队均无在途运行或派发，持久完成列表为空；主会话保持停控、无输入和运行，模型请求及探测为零，临时数据已清理。本次没有重跑[规范名的浏览器停止烟测](architecture-review.md#browser-smoke-team-idle-stop)，也不验证活动成员取消、黑板锁、投递队列或事件通知。

<a id="pr-0-loopback-idle-stop"></a>

**受管 Loopback 上的空闲成员停止补证。** 在同构件的 Linux 单工作区回环业务桥中，两个停控合成会话各有一名未运行的成员和一项已认领手动任务。把 A 会话与 B 成员错配，再把 B 会话与 A 成员错配；每种配对分别用 `member.stop` 和 `team.member.stop`，四笔均返回 HTTP 200、`-32021`（`team member not found`，无 `result`）。[存储按会话对应的队查成员](../src/storage/team.rs#L1335-L1360)；另一鉴权客户端逐笔读回，两队的成员、任务、消息和活动均不变。

随后用旧名正确停止 A 的成员，用规范名正确停止 B 的成员；每次只将本队那项认领退回无主 `pending`，成员修订 `0→1`、任务修订 `1→2`，只写入一条对应归还原因的系统消息，另一队快照不变。每次均换另一写名原样重试，完整回执、修订、任务和消息数不再变化。八笔均为 HTTP 200；未见在途成员运行或派发，完成列表为空，主会话仍停控且无输入或运行。自有回环连接前后相同，模型请求及探测为零，临时数据已清理；未重跑 `stdio` 或早先的回环矩阵。本次不验证其他工作区、活动成员取消、重启或内部通知。

<a id="pr-0-member-create-admission"></a>

**成员创建旧写名补证。** 沿用同一对构件，经隔离单工作区的鉴权 HTTP／`stdio` 入口，在一个停控、尚未建队的合成会话对照两种写名。旧 `member.create` 用 `member_name`／`persona`，规范 `team.member.create` 用 `name`／`context`。两种写名各请求一次 `role: "leader"`，均返回 JSON-RPC `-32602`（`created team members must use role member`，无 `result`）；另一鉴权客户端确认会话仍无 Team 和成员。

旧名以 `role: "worker"` 成功创建一个普通 `member`，规范名以 `role: "member"` 创建另一个，同队、均为 `active`、成员修订均为 0；建队后始终只有一个内置负责人。用另一写名提交已占用的名字和不同的上下文，两次均返回 `-32020`（`team member name already exists`，无 `result`）；完整名单、负责人和队修订不变。六笔均为 HTTP 200，独立读回复核两个成功成员的上下文（含换行、制表符和首尾空白）原样保存。主会话仍停控、无输入或运行；模型请求与探测为零，临时数据已清理。只验证这两种参数形状下的角色与顺序重名行为，不涉及成员上限、模型选择或并发创建。

<a id="pr-0-loopback-member-create"></a>

**受管 Loopback 上的成员创建补证。** 同一对构件在隔离单工作区通过回环业务桥提供鉴权 HTTP。两个停控合成会话最初都无 Team：A 用旧 `member.create`（`member_name`／`persona`），B 用规范 `team.member.create`（`name`／`context`），各请求一次 `role: "leader"`，均返回 `-32602`（`created team members must use role member`，无 `result`）；逐笔读回确认两个会话仍未建队。

A 以 `role: "worker"`、B 以 `role: "member"` 各提交**完全相同的名字**和各自不同的上下文。两个独立 Team 各只增加一个内置负责人和一个普通 `active` 成员，队修订为 1、普通成员修订为 0；上下文（含换行、制表符和首尾留白）原样读回。再各用另一写名在本队提交同名和对方的上下文，均返回 `-32020`（`team member name already exists`，无 `result`）。[存储仅在当前会话对应的队内查重](../src/storage/team.rs#L1288-L1298)；另一鉴权客户端逐笔核对，两次成功未影响对方会话，两次重名拒绝未改变任一队。

六笔均为 HTTP 200；主会话仍停控且无输入或运行，未新增任务、消息或成员运行活动。自有回环连接前后相同，模型请求和探测为零，临时数据已清理；未重跑 `stdio` 或早先的回环矩阵。本次只验证同一工作区内的顺序同名创建，不覆盖名字归一化、并发、成员上限或模型选择。

<a id="pr-0-member-invoke-history"></a>

**成员调用旧写名补证。** 沿用同一对构件，经隔离单工作区的鉴权 HTTP／`stdio` 入口，对同一个合成普通成员先用 `member.invoke`（`message`，省略 `tools`），再用 `team.member.invoke`（`input`，显式 `tools: false`）。两次均不带 `task_id`，分别完成一个 `single_turn`，各发一次回环模型夹具请求且不提供工具。第二次请求接续第一次的原始问答，夹具逐条核对两轮上下文和输入，保留换行及留白。

另一鉴权客户端按同一成员读回两条已完成运行、四条原始问答消息和两条完成记录，运行均无任务或派发关联。父会话未停控、自动 Team 关闭，全程无主会话输入或运行。随后用规范名停止该成员，再用两种调用名分别对已停成员发起请求，均返回 JSON-RPC `-32020`（`team member is stopped`，无 `result`），未新增模型请求，也未改动成员历史、运行或完成记录。四笔调用均为 HTTP 200，全程只有两次回环模型请求、零探测，已清理临时数据。本次不覆盖任务关联调用、工具循环、运行中取消或失败重试。

<a id="pr-0-loopback-member-invoke"></a>

**受管 Loopback 上的成员调用补证。** 同一对构件改走隔离单工作区的回环业务桥，按与 `stdio` 补证相反的顺序，对同一名普通成员先用 `team.member.invoke`（`input`、`tools: false`），再用 `member.invoke`（`message`，省略 `tools`）。两轮均为不关联任务或派发的 `single_turn`，各发一次本地 SSE 模型夹具请求，未暴露工具。第二轮完整接续第一轮原始问答；夹具逐项核对成员上下文及两轮消息，换行、制表符与首尾留白未变。[两种写名共用调用分支](../src/core.rs#L3925-L3967)。

另一鉴权客户端逐轮读回，最终有两条已完成运行、四条原始问答消息和两条分别对应运行的完成记录。父会话未停控，自动 Team 关闭，父会话无输入或运行。用规范名停止该空闲成员后，两种调用名各试一次，均返回 `-32020`（`team member is stopped`，无 `result`），完整所选快照不变，未新增夹具请求。

四笔调用均为 HTTP 200；自有回环连接前后相同，只有两次本地模型请求，零探测，临时数据已清理，未重跑 `stdio` 或早先的回环矩阵。本次不验证任务关联、工具循环、在途取消或失败重试。

至此，14 个短名在同构件、单工作区的鉴权 HTTP 下，已有 `stdio` 和受管 Loopback 两种入口各自的受控实测场景；三种读计划名在两种入口均已对照各自夹具的非空写入收条。这些场景不覆盖所有请求形状；混版仅补证[较新 Core 搭历史 WebUI](#pr-0-mixed-loopback-plan)与[历史 Core 搭较新 WebUI](#pr-0-reverse-mixed-loopback-plan)各一次计划读取，其他混版路径与外部客户端依赖仍未知。

**PR-0 验收门禁（不以历史取证替代）：** 逐一验收这 14 个短名返回 JSON-RPC `-32601`，规范 `team.*` 行为不变，`session.plan.get` 和 `tasknode.list` 仍能读取同一计划；再执行下表的全仓检查。

| 阶段 | 批次 | 范围 | Go / No-Go 验收门禁 | 回滚方式 |
| --- | --- | --- | --- | --- |
| 前置 | `PR-0` | 能力计数断言已清理；仅退役 14 个重复拼写 | 先满足[短名退役门禁](#pr-0-compatibility)，再要求 `cargo test --workspace` 和脚本单测全绿 | 单独回退短名退役提交，保留已验收的烟测修复 |
| `S-3` | `PR-1` | 无损抽离个人 Plan/Tasknode，避开 Team 运行和数据退役 | 现有 plan/tasknode 用例通过，合成旧计划的读写、修订冲突、提醒与事件零行为变化；不改 schema 或 RPC | `git revert`；不改数据布局 |
| `S-3` | `PR-2` | 新工作的轻量子代理路径，不接手旧 Team 队列 | 用[隔离、预算与回执](<../tests/unit/runtime/subagent_run.rs>)、[停止边界](<../tests/unit/runtime/subagent_stop.rs>)和原槽位恢复夹具验收；不重发未知请求 | 先停父会话并保留回执。不自动切给旧协调器；写入 `subagent` 预算用途后，不用不认识该用途的旧构建打开会话，也不删改事件来回退 |
| `S-3` | 默认大黑板 | 同批交付内建模型工具和独立于 Team 的 WebUI 标签 | 普通会话无 Team 或可选插件即能写、重读，标签读同一板；切会话/工作区不串，读不触发运行或文件访问，旧黑板原样可读 | 保留两套数据；不以旧数据覆盖新写 |
| `S-3` | `PR-3` | `PR-1`、`PR-2` 与默认大黑板验收后，只退役已获准且已有替代的主动入口 | 用隔离夹具演练[在途切换与回退](<#s3-team-retirement>)；验证被退役入口不再接单或唤醒，且保留路径仍可读回。区分可执行入口、[历史 DDL](<../src/storage/open.rs#L231-L241>)和保全所需的只读代码，不要求表名零匹配；执行受影响门禁及全仓 Rust、前端回归 | 保留旧数据；必须通过回退门禁才能重新启动协调器 |
| `S-2` | `PR-4` | 删除 KB 两套合并状态机与模型整理（27 Rust + 11 JS + 40+ 测试） | 笔记/分类/标签/提案/FTS5 测试全绿 | `git revert` |
| `S-2` | `PR-5` | 通过验收后退役图谱、证据表与配额 Trigger，放宽三要素约束 | 合成旧库通过[逐项对账、幂等折叠与恢复演练](#s2-kb-preservation)，再验 FTS5 可见性与配额 Trigger 归零 | 依停写切换点及新写情况决定能否回切；结构化留底不能替代整库恢复 |
| `S-2` | `PR-6` | 精简 `storage/kb.rs`、`src/kb.rs`、`kb.mjs` 与 `kb_export.rs`，退役 `kb_audits`/`kb_ops` | WebUI 创建/搜索/审批提案/导出端到端烟测全绿 | `git revert` |
| `S-1` | `PR-7` | 新增离线迁移器，不改日常打开路径 | 仅用合成旧库：逐版覆盖拟支持的 `v23..=v36`，保留复杂 v36 夹具；低于下界、未知版本、持锁、损坏及 staging 不等价均拒绝发布。验 `--dry-run` 零写入、切换前中断不改源库、迁移前后导出一致且 `--verify-export` 通过 | 撤回新增命令；不触动源库 |
| `S-1` | `PR-8` | `Storage` 切换至 `v100` SQLite `events` 单源 + `events_fts` | 夹具演练发布中断、停写回切；新库仅改元数据、新增事件、写入情况未知时均须拒绝旧快照回退。保留写中崩溃恢复、1 万事件分页 <5ms、打开工作区 <10ms 门禁 | 按[切换状态](#s1-offline-cutover)处置，不覆盖新写 |
| `S-1` | `PR-9` | 退役旧双写文件，升级 `offline-backup/3`，新增 `export-jsonl` / `--purge-session` | 分别验证 v100 完整备份往返、旧备份兼容路径、`--asset-gc` 不误删活跃附件及全仓回归 | `git revert` 只回退代码，不能还原已清理的数据；数据恢复须用经验证的备份 |
| `S-4`（独立） | `task-15` | 核实现行分进程机制和取舍 | [源码、配置与测试逐入口对照](architecture-review.md#separate-process-ingress-review)，区分已证实、未覆盖与未来假设；不改产品 | 仅文档，无运行或数据切换 |
| `S-4`（条件后续） | `task-16` | 仅按实证做一项最小简化，当前不选改动 | 有明确问题和受影响入口，按[退役门槛](architecture-review.md#managed-loopback-retirement)定向验收并保证 UI/Core 分进程；没有证据则不实施 | 回退该改动或恢复原启动配置，不改数据 |

---

## 4. 量化目标（Before → After）

下表保留主线原方案估算，不是验收数量。`S-3` 以[保留、替代和切换条件](<#s3-team-retirement>)验收；`S-4` 不设进程数、行数或能力数量目标。

| 指标 | 规划基线 | `S-3` 后 | `S-2` 后 | `S-1` 后 |
| --- | ---: | ---: | ---: | ---: |
| **生产代码（Rust + WebUI JS）** | ~218,600 | ~201,500 | ~177,000 | ~164,000 |
| **测试与脚本（`tests/` + `webui/tests/` + `scripts/`）** | ~221,700 | ~203,000 | ~178,000 | ~166,000 |
| **SQLite 活表数（含 FTS 虚表）** | **67**（+50 Trigger） | **51** | **39**（0 Trigger） | **~33–34** |
| **客户端 RPC（总 RPC）** | **209**（220） | ~182 | ~140 | ~135 |
| **能力标识（`system.info`）** | **180** | ~155 | ~110 | ~105 |

---

## 5. 不可妥协的安全与数据不变量清单（全程红线）

无论推进到哪一步，以下 6 条底线**绝对不可退让**：

1. **沙箱与路径隔离**：Linux `bwrap`（`--unshare-all --unshare-net --unshare-pid --die-with-parent`）、`cap-std` 防软链逃逸、工作区 `allowed_roots` 与 `dev/ino` 校验、`Protection` 凭据路径隔离全程保持原标准。
2. **凭据与认证安全**：凭据绝不落 SQLite/日志/前端 DOM；WebUI 保留 HTTP Token 常时间比对、`HttpOnly/SameSite=Strict` Cookie、Origin/Host 防 CSRF、严格 CSP 与登录限流。
3. **写操作审批边界**：危险工具、工作区外操作、SSH 与模型修改全局 KB 依然必须经显式人工确认或明确授权。
4. **崩溃原子性与权限**：SQLite `WAL + synchronous=FULL + foreign_keys=ON`，数据目录 `0700`、库文件 `0600`、独占 `instance.lock`。
5. **存量数据零丢失**：只发布经验证等价的迁移结果；未支持的旧库原样保留。旧快照不含切换后的新写；是否能恢复旧库以 [S-1 离线切换门禁](#s1-offline-cutover)为准。
6. **导出兼容**：`session.export` 产出的标准 ZIP 与 `--verify-export` 验签机制全程向前兼容。
