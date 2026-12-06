# 当前状态与待办

> 更新于 2026-12-07。按操作者可以完成的任务排期。产品验收条件见[功能需求](../requirement/harness-functional-requirements.md)，上轮试用证据见[可用性核查](harness-readiness-20261206.md)，缺陷逐项跟踪见[缺陷清单](../defects.md)。

---

<a id="status"></a>

## 1. 一眼看清现状

**Linux x86_64 可以开始有人监督的个人编码。** 单 Agent 首期选定的 20 项已经落地，从工作区选择、文件修改、项目测试到停止和恢复都可用。资料库和近期成员观测已经交付，两个工作区也能逐件交接原件。A 的一项 `file.read` 文本可由 B 的指定主会话在一次读取中分页取回并可撤销。当前已知 P0、P1 均为零。开放的 P2 为长会话工作集持续增长，团队和其他平台另有已冻结事项。真实模型在你项目上的交付质量、耗时与费用仍由实际使用决定。[功能与缺口](harness-readiness-20261206.md) · [长期增长和响应](harness-memory-and-latency.md#active-main-history)

<a id="goal-board"></a>

## 2. 持续开发目标板

本轮以 Linux 上能实际承担个人开发任务为目标。先补操作者能用的功能，修复正常任务可遇到的旧库问题，删除只有测试在使用的退役实现。超长会话同时考察常驻量的增长和响应时间。真实项目试用、所选模型的交付质量及费用由操作者亲自判断。

**检查的成本要与错误后果相称。** 持久写入要处理真实会遇到的中断、重试和并发。只读的会话用量估算使用会话范围、固定读取边界、普通文件大小和基本记录检查即可，避免每次显示一个近似值都重做整卷校验。评审重复检查时写明它能防住哪一种实际故障、用户会损失什么以及已有入口是否已经核对。长期内存的设计以当前任务的工作集为准，旧原文留在磁盘。性能判断区分系统页缓存、进程内解码对象和分配器空闲页，也核对响应。关键代码和原理见[Core 的内存取舍](harness-memory-and-latency.md#memory-approach)与[会话统计](sessions.md#disk-usage)。

上一轮集成版 `fada0be` 使用本机回环模型，经真实 Core 完成单文件修复与跨文件修改。两项任务的原测试、审批记录及回放均通过，合计 1.725 秒。完整浏览器回归通过 539 项检查，单项跨区模型读取及其他原件操作通过 64 项检查。原始报告在 `tmp/harness-baseline-step-mq9s725h/report.json`、`tmp/ui-smoke-webui-step-sibling-mq9s725h/report.json` 和 `tmp/active-core-window-mq9s725h/step-cross-six.log`。

最新功能版 `8367419` 的正式 Linux 静态包通过了实际解压、两个编码项目、四种模型协议、重启和会话存储估算。404 轮旧会话从原先的 73.46 MiB 日志小计修正为 295.81 MiB 总估算。同 worker 并发新建会话 18 毫秒。运行时也跳过了空输入消费，两个普通长回合各少做一次约 74 MiB 的读取。包和报告在 `tmp/musl-release-8367419/`，Linux 和 Windows 脚本、公开 RPC 及浏览器的本批证据在 `tmp/personal-linux-followup-dxv1lzsn/`。[启动与可用性](harness-readiness-20261206.md)

工作区通过 `ssh 9700x_vm` 进入，绝对根为 `/home/lanyan/gitcode/progressive_agent`，当前开发分支为 `devel-cxy-scripts`。接手先在该根核对 `git status --short --branch` 和 `git log -1 --oneline`，再按下表选择一个批次。`tmp/progressive-agent-handoff.md` 记录已决定的存量边界，随本机工作区保存。

前一批自 `03164a4` 起交付成员失败定位、用量、收件恢复、日常看板分页与旧资料库启动清理。以下计划以 `728105a` 为本批基线。

前批验证和保留的兼容样例见 `tmp/dev-batch-three-41g944uw/final-checks.json`。`4e0c65f` 是上一轮功能验收点，证据在 `tmp/linux-completion-8975w3_2/final-checks.json`。本轮性能和产品验证在 `tmp/active-core-window-mq9s725h/`、`tmp/active-context-pair-5b991or_/` 与 `tmp/runtime-view-wgxaet8u/REPORT.md`。

### 当前 Linux 交付计划

本轮基线 `728105a`。Linux 日常开发优先，Windows 原生移植、OpenHarmony 适配及 macOS 历史决定见平台矩阵。用户亲自做真实项目试用。并行实现以下实用功能，汇总复核后回到正式工作台验收。

| 工作 | 用户能验收的结果 | 首要参考 |
| --- | --- | --- |
| 原图与工具成果共享 | 已在两个托管工作区用独立 Firefox 登录分别核对 PNG、DOCX、XLSX、PPTX、PDF 和工具文本的逐件下载、撤销及审计。同区接收主模型可从历史工具读取指定文本，用 document.inspect 读指定文档；PNG、JPEG 只在紧随获准读取的视觉请求中带入原像素 | [原件来源](../../src/storage/workbench_assets.rs)、[视觉投影](../../src/projection/shared_images.rs)、[主会话选择](../../src/history_access/selected.rs)、`tmp/h07-asset-sharing-expttbgn/cross-six.json`、`tmp/h07-main-model-sgew/document-public.json` |
| 宿主共享资料库 | 空工作台及不同工作区已共享同一全局库。跨范围合并、模型整理、旧任务查询与同一范围配额已验收。合并版在两个旧冷备上验证原 ID、私有隔离、同名冲突和重复迁移 | [资料库与旧库](kb-reuse.md#host-global-library)、[迁移入口](../../scripts/migrate_host_kb.py)、`tmp/host-kb-share-3d49c40n/` |
| 活跃长会话 | 同一 404 轮来源恢复后第三轮峰值由 467 降至 280 MiB，三轮响应中位 9.23 → 8.49 秒。单独优化主快照写入又减少 17%–18% 写系统调用。跟踪同一个进程的长期增长与工具响应 | [恢复和对照](harness-memory-and-latency.md#active-main-history)、`tmp/active-context-pair-5b991or_/`、`tmp/active-core-window-mq9s725h/` |
| 查看当前会话的存储占用 | 已交付。打开或刷新时汇总日志、附件、工具成果、直接模型与运行资产。按会话去重，超大日志可显示下限。404 轮的正式包查询 280 毫秒，在普通 Firefox 两工作区和重复图片提交的真实文件上均已核对 | [用户需求](../requirement/harness-functional-requirements.md) · [统计口径](sessions.md#disk-usage) · [统计实现](../../src/storage/journal_usage.rs) · [会话工具](../../plugins/webui/static/app.mjs) |
| 遗留缺陷 | 归档列表和详情的保留期限、设置冲突标记、被新输入抢占的自动目标预算、插件协议输出、KB 比例均已有修复。切换已浏览聊天卡只读对应字节范围 | [缺陷台账](../defects.md)、[目标运行](../../src/runtime/runner.rs)、[预览读数](harness-memory-and-latency.md#switch-transcript-cards) |
| 验收与删减 | Linux 与 Windows 原生运行同一 `portable` 档。打包命令参数、归档内容与费用核对使用 Python 验证，不依赖 Bash。删除两个和已有包验收重合的用例。Linux 的进程、文件权限、SSH 与发布门禁仍在 Linux 上实跑 | [Python 验证入口](../../scripts/verify_local.py) · [功能需求](../requirement/harness-functional-requirements.md) |

2026-12-06，操作者明确授权这一条跨区模型路径。用户在 A 选择一项 `file.read` 文本成果并确认后，只有 B 的指定主会话可以在这一次逻辑读取中分页取回该成果。分页共用同次确认，保留源文件成果标识、字节范围、总长度和撤销能力。验收在两个真实托管 worker 上进行，核对后续页与原字节、撤销后的结果和两条会话的归属。

长程任务在累计第 389 轮出现的一处中断已修复。旧版对停库副本重复失败，新版连续完成 16 轮，累计 404 轮成功。同一份 306 轮历史的状态和非空聊天页已经逐项比过返回指纹，重复打开非空页约 2.2–2.4 毫秒。现行版本已在旧上限 4,096 条后推进到第二代检查点，并在重启后继续工作。相同活动量下的长程 RSS 趋势仍需跟踪。[状态与聊天页](harness-memory-and-latency.md#mixed-history-pages) [原会话续跑](harness-memory-and-latency.md#long-session-resume)

### 已验收的交付和接下来的工作

| 状态 | 操作者关心的事 | 验收结果或下一项可验证工作 |
| --- | --- | --- |
| 已交付 | A 选择一项 `file.read` 文本，B 的指定主模型在一次授权内接着读 | B 的主会话由回环模型驱动，实机上一轮读完 108,016 字节的 27 页。另一条授权在第 1 页后撤回，第 2 页未进入模型。两端来源、六类人工下载、第二登录和重启均已核对。`tmp/linux-completion-8975w3_2/cross-six-4e0c65f.log` |
| 已交付 | 对长会话生成可继续推进的摘要 | 已跨过原先固定的 4,096 条来源，第二代检查点重启后再跑 8 个真实文件工具回合。旧原文可按 ID 找回，导出的所有 29 份模型请求均可离线重建。[同库实测与边界](harness-memory-and-latency.md#rolling-checkpoints) |
| 已交付 | 对很大的会话尝试导出或查询旧导出编号 | 达到既有包上限后释放正文并继续核验。80 MiB 历史的首次峰值约 63 MiB，旧收据查询约 32 MiB，普通小包的字节和原有操作状态保持兼容。[正式构建对照](harness-memory-and-latency.md#bounded-session-export) |
| 持续跟踪，P2 | 活动窗口不变时的常驻增长和响应 | 已对齐主请求、原文件和近期窗口，比较 306、404 轮来源以及两个同时活动的工作区。过高的物理遍历次数仍会随日志变大而拖慢继续开发。整卷预检、快照、技能冻结与写入需按调用时点核对。[实测](harness-memory-and-latency.md#active-main-history) · [缺陷 RT-19](../defects.md#p2-def-rt-19-长任务持续写读时-core-的常驻内存增长) |
| 日常维护 | 批量修复，删除重复实现与自证检查 | 已删未用前端导出、重复入口及源码文案断言。最近一批图像、技能、自动化测试净减 18 行，真实浏览器四项行程完成 109 项检查。用原项目测试、真实浏览器交互、Rust 和跨平台 Python 门禁复核。[本批增减与验收](harness-readiness-20261206.md) |
| 操作者验收或另定范围 | 自有项目和真实模型的交付质量、返工和费用，专用产品 SSH，旧资料切换 | [真实试用条件](#real-acceptance-readiness)列出各自前置。团队扩权、跨区图像/文档模型读取和 Windows Core 见[后续功能](#next)，存量按[已决定的顺序](../tier3-slimming-plan.md)处理。 |

加入磁盘统计前的 `fada0be` 使用同一 64k 预算和一个 worker 连续完成 180 轮。第 30～180 轮空闲 RSS 由 131 增至 220 MiB，回合中位由 1.36 增至 2.18 秒，主请求一直在 10～46 条消息间。剩余目标是让 Core 工作集和读取量也随活动窗口收缩。同一 404 轮冻结库中，正常连续追加已能复用刚核验过的前缀。后两轮各少读 12 遍整卷，耗时从 8.05、8.17 秒降至 6.16、6.07 秒。继续用 180 轮同进程比较匿名内存和响应，并核对超出缓存预算后的长期走势。[六段实测及约束](harness-memory-and-latency.md#active-main-history)

进度与时钟检查的候选在 180 轮末点少用 19.05 MiB RSS，其中 18.35 MiB 来自文件驻留。两版匿名内存的增长几乎相同，候选最后 30 轮的中位响应从 2.18 增至 2.33 秒。已撤回这处改动。随后在超过既有 64 MiB 缓存预算的 404 轮来源单独核对大卷收据，交换两版先后顺序，两次均使回合中位耗时增加 20.7%，空闲匿名内存变化不足 0.5 MiB。这项候选也已撤回。[取舍依据](harness-memory-and-latency.md#active-main-history)

压缩预检与正式主快照各按当时的状态处理 `/compact`、技能和即时工具选择。处理普通回合时，已精简旧请求与摘要的来源列表、预算与团队模式读取、写快照前的技能核对以及每步指令/技能冻结。显式找回原文后会恢复对应运行的原始快照和前代检查点。下一次改动须以仍随日志增长的具体调用为依据，保留实际内容、来源及响应指标。[热路径与取舍](harness-memory-and-latency.md#active-main-history)

本批从 `d780e75` 的验收版本出发，改每次主请求实际在内存中保留哪些历史。以相同的普通文件工具任务对照不同的已冷历史规模，同时测完整回合延迟和空闲 RSS。分工和原始样本索引在 `tmp/active-core-window-mq9s725h/plan.md`。

前批的公开事件分页、冷启动、普通追加、状态投影和聊天窗证据集中在[内存与响应报告](harness-memory-and-latency.md)。成员用量和失败定位见[成员观测](team-observation.md#failure-and-usage)，原件和资料库见[会话约定](sessions.md)及[资料库迁移](kb-reuse.md#host-global-library)。较早的证据目录 `tmp/dev-batch-three-41g944uw/` 保留在本机。

### 每批执行约束

1. **禁止过度防御。** 在不可信输入、权限、磁盘完整性和外部协议边界检查。已有验证结果只在其有效范围内复用，删减重复核验时用原有损坏或撤权用例核对实际结果。
2. **禁止过度设计。** 从能复现的实际调用路径开始，优先用现有日志、游标、分页和核验机制。新增层、缓存、配置项或存储迁移须对应本批可观察的需求和失效边界。
3. **禁止过度测试。** 复用既有路径和夹具，新增检查只保护具体行为或已经复现的回归。权限、幂等、未知副作用、恢复完整性继续由能发现对应错误的用例验证。
4. **批量交付与子智能体分工。** 把可独立验证的改动分给实现、量测或文档子智能体，写入范围互不重叠。主会话接收路径、命令、结果及未覆盖范围。集中审查整批 diff 后统一跑受影响的门禁，通过后在开发分支本地提交，记录下批入口。
5. **保全用户已决定的行为。** 个人 Plan/Tasknode、默认会话黑板、显式轻量委派继续可用。Core 与 WebUI 分进程，保留鉴权、Host/worker 与工作区隔离。会话原文依来源显式读取，跨区授权、目标冻结及撤权在每次使用时生效。内存回收后仍可按原 ID 查回历史。
6. **验收环境与数据。** 当前批次使用自建合成库、回环服务与受控进程。真实模型或产品 SSH、旧数据迁改及入口退役各循已有授权和取舍，效果未知的工具调用保留原记录待核对。交接区分本次实测、已有证据、未验和冻结。
7. **控制长程增长，兼顾响应。** 约 1 GiB 是操作者对 Node.js Harness 的使用经验。Rust 的预算从实际工作负载确定。保持同一进程和相同活动窗口，持续追加消息和工具结果，按阶段记录唯一日志字节、RSS、峰值、空闲后的保留量、完整工具回合耗时和冷读、暖读、写后延迟。Linux 上分列匿名页与文件驻留页，再判断改动是否降低了持续增长。固定工作量下应逐步进入可解释的波动区间。真实增加的并发任务、待办事实和模型上下文分别记账。优先解决随总历史增长的占用和反复出现的等待，缓存须有明确的复用对象、失效条件与大小上限。

### 接手时打开哪些文件

以下路径相对 `/home/lanyan/gitcode/progressive_agent`。先确定入口和对应测试，再按符号查调用方。

| 用途 | 仓库相对路径 |
| --- | --- |
| 读产品目标、存量决定与历史证据 | [docs/requirement/harness-functional-requirements.md](../requirement/harness-functional-requirements.md) · [docs/architecture-review.md](../architecture-review.md) · [docs/tier3-slimming-plan.md](../tier3-slimming-plan.md) · [docs/implementation/harness-readiness-20261206.md](harness-readiness-20261206.md) · `tmp/progressive-agent-handoff.md` |
| 对照系统规格和原生平台 | [docs/requirement/spec-20261031.md](../requirement/spec-20261031.md) · [docs/design/platform-matrix-20261031.md](../design/platform-matrix-20261031.md#windows-effort) · [src/tools.rs](../../src/tools.rs) · [src/workbench_worker.rs](../../src/workbench_worker.rs) |
| 定位原图、文档授权和资料库账本 | [src/images.rs](../../src/images.rs) · [src/core/attachment_grants.rs](../../src/core/attachment_grants.rs) · [src/storage/attachment_grants.rs](../../src/storage/attachment_grants.rs) · [src/storage/kb_ledger.rs](../../src/storage/kb_ledger.rs) |
| 查功能契约、缺陷与验收方法 | [docs/implementation/sessions.md](sessions.md) · [docs/design/context-governance-20261031.md](../design/context-governance-20261031.md) · [docs/defects.md](../defects.md) · [docs/development.md](../development.md) |
| 查 Core 实际读写 | [src/core.rs](../../src/core.rs)（`session.events`） · [src/storage/journal.rs](../../src/storage/journal.rs)（`event_tail`、`event_page`） · [src/storage/journal_pages.rs](../../src/storage/journal_pages.rs)（按需读事件页、逐条核验） · [src/storage/journal_recovery.rs](../../src/storage/journal_recovery.rs)（启动核对与索引修复） · [src/storage.rs](../../src/storage.rs) · [src/storage/open.rs](../../src/storage/open.rs) · [src/runtime.rs](../../src/runtime.rs)（`hydrate`、`state_window`） · [src/runtime/recovery.rs](../../src/runtime/recovery.rs) · [src/exports.rs](../../src/exports.rs) |
| 查当前模型请求与工作台成员操作 | [src/runtime/runner.rs](../../src/runtime/runner.rs) · [src/context.rs](../../src/context.rs) · [src/storage/team_observation.rs](../../src/storage/team_observation.rs) · [plugins/webui/static/views/team-observer.mjs](../../plugins/webui/static/views/team-observer.mjs) · [成员观测与现有数据范围](team-observation.md#member-run-steps) |
| 重跑既有内存、延迟和正确性检查 | [tests/native_workspace_service.rs](../../tests/native_workspace_service.rs)（`benchmark_idle_session_observations`，默认测空闲观察延迟，可指定事件数测读窗内存） · [tests/unit/core/session_history.rs](../../tests/unit/core/session_history.rs) · [tests/unit/storage/observation.rs](../../tests/unit/storage/observation.rs) · [tests/unit/storage/journal_cache_budget.rs](../../tests/unit/storage/journal_cache_budget.rs) · [tests/unit/runtime/state_window.rs](../../tests/unit/runtime/state_window.rs) |
| 对照 DSH 的磁盘读路径 | 本机 `reference/deepseek-harness/`，源码版本 `841f76d3c5`。JSONL 的 `packages/session/session-persistence-jsonl/src/storage.ts` 在 `readCurrent` 中取整份事件再切片，读取实现在同包 `src/index.ts`。SQLite 的 `packages/session/session-persistence-sqlite/src/sqlite.ts` 调用同包 `resources/sql/store/events-in-range.sql` 读序号范围，同包 `src/cold.ts` 解码冷归档时累积事件。这里是源码观察，DSH 实际 RSS 尚未测量 |
| 执行功能与文档回归 | [scripts/harness_baseline.py](../../scripts/harness_baseline.py) · [scripts/cache_baseline.py](../../scripts/cache_baseline.py) · [scripts/browser_smoke_member_observation.py](../../scripts/browser_smoke_member_observation.py) · [scripts/browser_smoke_workbench.py](../../scripts/browser_smoke_workbench.py) · [scripts/check_docs.py](../../scripts/check_docs.py) |
| 读本机原始证据 | 启动与恢复 `tmp/core-recovery-20261206-jyd27ywr/summary.csv`，状态与预览 `tmp/core-observations-20261206-wuj7_okl/summary.csv`，成员历史 `tmp/member-history-20261206-_k2rxnq5/summary.json`。追加 `tmp/pa-append-414dc5e-measure/README.md`，状态暖读 `tmp/core-state-cache-20261206-n1l5_95c/`，聊天空轮询 `tmp/transcript-idle-20261206-ejoucsf1/`。持续混合任务与分配器证据在 `tmp/core-growth-20261206-ytirjztf/` 和 `tmp/core-heap-20261206-eggxv0i7/`。每批冻结版本和重跑方法随同目录保存 |

### 长会话的实测入口

| 操作 | 核查内容 |
| --- | --- |
| <a id="core-memory-evidence"></a>[公开事件分页](harness-memory-and-latency.md#core-memory-evidence) | 首次核验、重复翻页和游标 |
| <a id="core-recovery-evidence"></a>[工作台打开与运行时恢复](harness-memory-and-latency.md#core-recovery-evidence) | 五档工作负载、320 MiB 调试与发布构建 |
| <a id="read-path-evidence"></a>[状态页与单条正文](harness-memory-and-latency.md#read-path-evidence) | 冷读、暖读、写后、跨会话淘汰和来源核验 |
| <a id="transcript-idle-evidence"></a>[聊天记录](harness-memory-and-latency.md#transcript-idle-evidence) | 已到末尾的轮询与非空页的实际占用 |
| <a id="append-evidence"></a>[大卷追加与停止](harness-memory-and-latency.md#append-evidence) | 八次连续写、重放和实际停止延迟 |

工作区交接时曾复现存储锁延迟释放。`7565073` 让调度器在原停机时限内等正在执行的存储操作完成，再移交实例锁。最终产品提交 `cde166f` 的 Rust 格式、严格 Clippy、33 个测试目标均通过，共 2,893 项通过、原有 22 项忽略。前端 1,540 项、Python 脚本 554 项、DeepSeek 插件 9 项通过。成员旅程通过 24 项真实 Firefox 检查，两项固定编码任务均通过原测试、审批与回放核对。原始收据在 `tmp/final-rust-gates-cde166f/summary.json`、`tmp/final-nonrust-7dv3gyv0/summary.json` 和 `tmp/harness-baseline-final-7dv3gyv0/report.json`。脚本首轮有一项分组编码用例退出 5，同期正在重建产品。随后该场景连续四次通过，含完整套件，首次异常原因未复现。 另在可选文档的原生集成中发现旧必填字段断言。`c8dad47` 删除该处重复的结构检查，10 项原生文档集成和两项版本契约均已通过。 复跑入口在 `tmp/final-plugin-env-bb7wz7s9/root-schema-verification.json`。

### 上一批交付（分支基线）

工作区资料库入口和成员历史回翻已进入 WebUI。操作者读取默认黑板改为复用已核验的日志；模型执行与审计继续按原路径核验。自动派发直接处理存储结果，保留实际落库失败后释放运行名额及重试的验证。测试精简集中在硬编码工具总数、源码拼写和拼装启动函数语法树的断言。

同机 debug 构建中，创建 1、65、257 条仅改标题的历史，静置 1.1 秒，预热后每档读空黑板 12 次。日志有 257 条时，中位数从批前的 15.33 ms 降至 2.95 ms，同场个人计划分别为 3.73 ms 和 2.61 ms。刚写入便读同一规模的日志仍需完整核验，本批测得 12.71 ms。此处衡量重复观察的开销，未采样真实项目延迟。

本批代码位于开发分支 `7bbb509`。本机回归使用 Linux x86_64、临时工作区和回环模型。Rust workspace 全部 target 合计 2,892 项通过，22 项按原配置忽略。M1 的 15 项和 KB 端到端的 5 项均通过。前端 1,538 项、脚本 Python 560 项、DeepSeek 插件 9 项通过，Rust 格式与 Clippy 严格检查通过。

真实 Firefox 默认旅程通过 539 项检查。多工作区旅程从 B 的管理菜单打开资料库。成员旅程验证历史翻页和重连，黑板旅程验证模型写入与读回、操作者面板同步及切换会话。两项固定编码任务均完成。真实模型任务和产品 SSH 仍待第 5 节的条件。

---

## 3. 已经落地且可用的核心能力

<a id="workspace-workbench"></a>

### 3.1 Linux 多工作区工作台（W-01）

已迁入 Core 原生实现并完成无 GUI 与桌面 Firefox 回归（见 [工作台设计](../design/workspace-host.md)、[启动方式](../development.md#workbench-run)）：
- 普通 Linux 启动默认开工作台，无需改 TOML；未选工作区时只读列出摘要不预启 worker。
- 左栏按两级工作区树展示，顶层「＋」选目录登记、行内「＋」直接建默认标题会话；工作区归档移到设置中心「已归档工作区」，不再占左栏。
- 工作台「设置中心 → 通用设置」统一管理：新会话团队默认开关、全局 AI 自动审批开关（默认关闭）、全局自动提醒（系统时间、进度看板）。

### 3.2 单 Agent 编码与交互闭环（已完成的 20 项选定范围）

| 能力 | 已落地内容 | 详细契约 |
| --- | --- | --- |
| 界面与会话体验（U-01～04） | 亮/暗主题、滑动消息窗（320 条/3 MiB）、按需展开长预览、本地时区显示、个人任务栏、会话提示词覆盖/追加、对话目标工具栏与自动续跑 | [会话交互](sessions.md#navigation) |
| 本地工具与指令（H-01/02/04/05/06） | 分层 `AGENTS.md` 写前展示门、Skills 按需加载与敏感过滤、文件 `glob/search`、静态网页 `web.read`、Linux `bwrap` Bash 只读/可写隔离、前台长命令自动升后台作业与进程观察 | [工作区工具](workspace-tools.md) |
| 提问、预算与调度（H-10/13/14） | 结构化单选/多选/文本提问、跨续行与成员的会话累计预算、一次性/周期用户自动化 | [会话交互](sessions.md#questions) |
| 上下文与记忆（R-01/02、H-09） | 独立进度摘要、L1/L2 自动压缩与递进推进、压缩后有界召回、场景策略、两级 KB 提案审核与多源合并 | [KB 复用](kb-reuse.md) |
| 数据运维与安全（R-05/06/07、W-01） | 资产停机 GC、会话保留核验与显式退役、90 天归档逻辑保留期、停机备份恢复、工作区归档/重定位/多身份、附加目录独立授权 | [核心运行契约](m1-contract.md) |

<a id="session-goal-controls"></a>
<a id="feedback-20261123"></a>
<a id="audit-20261126-status"></a>

### 3.3 近期专项收口状态（2026-11-23～30）

- **已完成（离线/本地回归）**：主工作区主动读图（`UX-23-IMG`）、会话级思考挡位（`UX-23-THINK`）、Linux `bwrap` Bash 只读视图与可写工作区沙箱（`UX-23-EXEC`）、会话目标工具栏与续跑、工具调用可选短标题 V2、Provider 信任绑定 v2 / 自定义头纯 ENV 引用 / 双投影（`PC-004/005/006`）、附加根只读挂载保持（`TS-05`）、静态资源 gzip+ETag（`WEBUI-004` 传输层）、日志缓存 64 MiB 记账上限与活跃日志复用（`CORE-002/003`）、弹窗焦点陷阱与统一文案（`WDA-005/009`）、运行参数默认锁定、全局提醒、浏览器本地时区。
- **仍留待后续决策/实施**：
  - `CORE-005` 归档保留期产品细节：90 天窗口是否可配、`deleted` 回收站是否单独计时、工作区归档是否级联、是否提供延期归档（`DEF-CORE-01` 已于本轮修复）。
  - `UX-23-CACHE` 真实端点缓存命中率实测（离线分析脚本 `scripts/cache_baseline.py` 已就绪，待真实采样授权）。
  - `UX-23-SBX` 跨平台通用命令沙箱（需求保留，设计未决、排期未定、优先级低于跨平台适配；Arapuca 0.2 已评估暂不采用）。

---

<a id="team-member-observation"></a>
<a id="next"></a>
<a id="kb-remaining"></a>

## 4. 尚有实现缺口的功能（以及冻结边界）

<a id="review-20261117"></a>

> **冻结原则（2026-11-17 确认）**：团队执行扩权与 KB 成员高级扩展**继续冻结**，等待真实模型质量、耗时与费用数据达标后再决定是否继续投入。人工只读成员观测已开放，TO-02b 已交付双向分页与可恢复链接。

| 跟踪项 | 状态 | 已经有什么 | 还缺什么 |
| --- | --- | --- | --- |
| **团队只读观测（TO-02b / TO-03）** | 日常诊断已交付 | 历史可双向翻页并恢复链接，已在 Firefox 验收到 65,536 条。最近十次运行能定位步骤、任务派发和失败。父会话能显示去重登记、已记录重试、继承和缺失用量。[运行与整会话用量](team-observation.md#failure-and-usage) | 供应商内部重试次数、成员 TPS、缓存命中率及费用只在数据来源足以核对时扩展。真实模型表现由操作者验证 |
| **H-07 附件与成果 / R-04 完整授权** | 个人工作流已逐件验收 | 跨区人工下载原图、Office/PDF 和工具文本。同区主模型可读获准的文本、文档和视觉原图。两个独立 worker 之间可确认一项 `file.read` 文本，交由指定主模型在一次运行内依次读取。[一次授权的实际行为](sessions.md#managed-single-text) | 跨区主模型接收图像和文档、成员作为独立接收主体，均需各自确定范围 |
| **P-04 / H-15 完整多 Agent 团队** | 冻结扩展，已复核现有共享读与成员停止行为 | 成员只读工具（5–11 个）、自动/手动派发、受限重派、点对点消息（leader↔成员）与 `team.member.wait`、共享预算 | 成员写工具与通用审批、白名单外模型逐次确认、成员互发/广播、跨重启 `await/sleep` 与执行权恢复、成员暂停/修改/删除 |
| **H-08 会话检索 / P-03 完整 KB** | 主会话已齐，成员冻结 | 主会话检索、完整 KB 软件范围、成员只读 KB 与新建/修改待审提案 | 成员全文检索与成员历史模型读取；成员集合候选、成员审核与成员独立全局 KB 授权 |
| **R-08 SSH 远程工具** | 主会话已齐 | Linux 主会话显式授权的 `ssh.sources/read/list/exec/write`（`DEF-TOOL-01/02` 已修复） | 成员及后台作业 SSH 接入；远端 SSH 目录直接作为工作区主根（待决扩展，非首版缺陷） |
| **X-01 跨平台适配** | Linux 首发，原生移植分期 | Linux x86_64 GNU/musl。Windows x64/MSVC 已在本机编出插件协议库及 WebUI 可执行文件 | Windows Core、文件与命令工具、工作区 worker、插件和发布验收。OpenHarmony ARM64 仍待 SDK 与实机。macOS 已移出目标。[原生平台验证和工期](../design/platform-matrix-20261031.md#windows-effort) |
| **R-11 SSH Channel / X-02 Java Desktop** | 建议取消 / 极低优 | 仅有通用 RPC 与插件协议 | 入站 SSH Channel 接入；<a id="desktop-todo"></a>Java Swing / JRE 21 桌面端（固定放最后，待正式确认是否移出排期） |

---

<a id="real-acceptance-readiness"></a>

## 5. 已实现但缺真实验收的项目

真实模型和专用远端的验收由操作者安排。下表也记录了可选 Linux 预览已经走过的部署。

| 项目 | 跑真实测试前需要由操作者确认的条件 |
| --- | --- |
| **真实 Provider 固定任务与协议验收**（DeepSeek / OpenAI / Responses / Anthropic 思考与视觉、DeepSeek Search、R-03 M3 出口） | 专用测试账号与密钥引用（安全注入，不入仓库）、确认适用费率与**账号侧硬支出上限**证据、核对并批准版本 4 计划摘要（步骤见 [开发指南](../development.md#real-baseline-operator-checklist)） |
| **真实 SSH 目标验收**（`read/list/exec/write`） | 专用测试主机与账号、带外核验的主机公钥指纹、显式私钥路径 `identity_file`、允许目录与清理范围（不能拿开发机免密 SSH 冒充产品验收） |
| **可选 PDF 的 Core RPC** | 9 项渲染测试及 2 项真实 Core PNG RPC 已通过。后两项在系统 Python、bwrap 和 Poppler 25.03.0 齐备的临时 Debian UML Linux 环境运行。开发 VM 的裸系统仍需部署类型库。收据 `tmp/office-runtime-1et7cw1r/pdf-rpc.log` |
| **可选 Office 预览部署** | 真实 Core 已把输入 DOCX 及另存的 DOCX、XLSX、PPTX 转为 PNG。两项 Office RPC 在 CPU 原生临时 Debian 用户态分别用时 2.14 秒、6.00 秒，两个 PDF RPC 共 1.33 秒。普通使用的主机需要部署兼容 LibreOffice、Poppler 类型库并配置 `PA_OFFICE_PREVIEW_HOME`。[实际部署和边界](harness-readiness-20261206.md#optional-office-pdf) |

---

## 6. 暂停候选（有明确需求再重新选入）

以下能力按现状暂不排期：`H-03` MCP、`H-11` 会话分叉与撤销、`H-12` 非交互 CLI、`H-16` 模式与配置组合、`H-17` 浏览器操控、`H-18` 本地事件钩子、`H-05` 交互式 PTY、`H-14` 模型自动降级后备、`P-01` 高级续接扩展（Anthropic 签名前缀内变更 / Responses 同名工具变更）、`R-10` 通用 Provider 桥。`R-09`（CI/效果基线/发布流水线）已按用户决定取消。
