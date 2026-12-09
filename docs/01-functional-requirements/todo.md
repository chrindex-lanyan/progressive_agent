# 当前状态与待办

> 更新于 2026-12-07（rc.2 收口）。按操作者可以完成的任务排期。产品验收条件见[功能需求](harness-functional-requirements.md)，上轮试用证据见[可用性核查](../02-system-specification/harness-readiness-20261206.md)，缺陷逐项跟踪见[缺陷清单](defects.md)。

---

<a id="status"></a>

## 1. 一眼看清现状

**Linux x86_64 可以开始有人监督的个人编码，rc.2 已完成整批交付验收。** 单 Agent 首期选定的 20 项已经落地，从工作区选择、文件修改、项目测试到停止和恢复都可用。资料库和近期成员观测已经交付，两个工作区也能逐件交接原件。A 的一项 `file.read` 文本可由 B 的指定主会话在一次读取中分页取回并可撤销。当前已知 P0、P1 均为零；开放的 P2 仍为 RT-19，团队和其他平台另有已冻结事项。rc.2 产品 HEAD 为 `8dbb3b5`，全量 Rust 33/33 目标 2,896 通过/0 失败/17 忽略，四协议、两项编码、默认 Firefox 539 项和跨区 12 项均通过；旧 `2fd8754` 的 rc.1 首轮 Rust 失败，不能与 rc.2 混写。真实模型在你项目上的交付质量、耗时与费用仍由实际使用决定。[当前整批验收](../02-system-specification/harness-readiness-20261206.md#2026-12-07-rc2-最终整批验收) · [长期增长和响应](../02-system-specification/harness-memory-and-latency.md#active-main-history)

<a id="goal-board"></a>

## 2. 持续开发目标板

本轮以 Linux 个人编码为目标。在 `ssh 9700x_vm` 的 `/home/lanyan/gitcode/progressive_agent`、`devel-cxy-scripts` 分支开发。先核对 `tmp/progressive-agent-handoff.md` 与本表，再按用户操作成批实现、审查和验收。主线包括文件修改、测试、重启续做和得到可使用的成果。真实项目和真实模型的交付质量、耗时及费用由操作者试用。

### 当前 Linux 交付计划

| 状态 | 操作者能做什么 | 当前证据与后续工作 |
| --- | --- | --- |
| 已交付 | 让模型改项目并验证 | 同一主会话运行原项目测试，读到退出 1 和断言，读取并修改源文件，再运行同一测试读到退出 0。固定双任务另一项覆盖跨文件修改。原项目测试字节保持一致。`tmp/personal-edit-test-4q271epd/revised-two-tasks.json` |
| 已交付 | 直接在自己的设备打开原件 | 只有 Core/WebUI 的新会话也能收下原件。四格式分别核对原字节、正确后缀与 MIME，裸包 Firefox 实际下载 PDF。浏览器按用户设置在本机打开；切会话取消迟到下载。图片查看沿用浏览器。[附件操作](../03-detailed-design/sessions.md#attachment-workflow) |
| 已在 WebUI 验收 | 在 WebUI 内按需看一页文档 | WebUI 与展示插件负责选文件、翻页和渲染，依赖经操作者确认安装。Core 负责原件身份、所属会话、访问权限及分页字节。模型解析或编辑文档使用独立文档工具。发布包内 `scripts/setup_documents.py` 分为 `pdf`、`office` 和 `tools` 三种用途。 |
| 已交付 | 在工作区之间交接一件成果 | 六类原件可由接收者下载。同区主模型可按需读所选材料；用户批准的一项跨区 `file.read` 文本可供指定主模型一次分页读完，撤回后停止后续读取。模型请求读取另一工作区的会话上下文列入下方计划。[授权边界](../03-detailed-design/sessions.md#managed-single-text) |
| 已交付，真实供应商表现待试用 | 给成员分工并查看结果 | 主会话派任务，成员做事、发消息、交结果，主会话验收；任务板和等待按需使用。用量显示数值及覆盖，缺数据时标明缺失。真实模型表现列入第 5 节。[操作图与 DSH 对照](../03-detailed-design/team-observation.md#team-workflow) |
| 已交付 | 查看会话磁盘占用 | 会话工具按需估算日志、附件与直接模型/运行资产。404 轮旧会话约 295.81 MiB，正式包查询约 280 毫秒。超时返回已扫描下界。[统计口径](../03-detailed-design/sessions.md#disk-usage) |
| 已交付 | 共用宿主资料库与各自的私有资料 | 两个工作区与两套旧库副本已核对记录身份和迁移结果。存量生产库的迁移时点由操作者决定。[资料库](../03-detailed-design/kb-reuse.md#host-global-library) |
| 继续跟踪 RT-19 | 在同一 Core 里长期续做 | 旧版 404 轮正式包的 16 轮真实文件读取仍每轮逻辑读约 2.14 GiB、耗时中位 8.67 秒，这是优化前基线。2026-12-07 只读审计把约 26 次整卷读取拆成追加 6 次、主历史 4 次、收据/输入消费 5 次、其它 visitor 9 次，并撤回“删除 settle existing”候选。本批不实施优化，下一步先在当前 HEAD 用 1 个普通回合插桩确认次数，再选最小点查询。[审计结论](../02-system-specification/harness-memory-and-latency.md#rt19-20261207) |

### 本轮交付与接手顺序

本轮产品 `8dbb3b5` 已生成 rc.2 归档并完成整批验收：全量 Rust 33/33、四协议/8 会话恢复、编码 2/2、默认 Firefox 539/99/0、跨区 12 项。旧的 `2fd8754` rc.1 归档保留为历史候选，其四协议/编码/浏览器收据仍在，但全量 Rust 首轮 2,619/2/13、只跑了 7/33 目标，不具最终资格，也不含两处修复。当前收据、SHA 和复跑命令见 `tmp/progressive-agent-handoff.md` 与 `tmp/final-release-8dbb3b5/handoff-checks.json`；旧的 `tmp/run-working-set-linf1ff6/handoff-checks.json` 只描述 2fd，不得复用为新包历史。

- **H-07 / R-04 跨区会话读取。** 接收会话按来源工作区和会话发起申请。操作者看到来源与读方，自己选“仅这一次”或“10 分钟内无需再次确认”。单次操作可以连续翻页；十分钟内同一读方可向同一来源发起多次独立读取，期限届满后再次申请。验收覆盖连续翻页、第二次独立读取、到期和另一接收会话。
- **已交付的普通文件读取。** 两个真实工作区已核对外部文本、DOCX 和显式提交的 PNG 的实际模型输入，9/9 场景通过。证据在 `tmp/known-file-route-9anzw2of/final-ksymdtcb.json`。[操作与边界](../03-detailed-design/workspace-tools.md#ordinary-file-reference) 普通单文件路径沿文件工具读取，包括工作区外的普通文件。`runtime.skills.extra_dirs` 是例外：普通 `file.read`/`document.inspect` 只要在词法或 canonical 路径上命中这些技能根，就返回 `sensitive_path_denied`，不能借绝对路径读取技能资源。操作系统权限、凭据目录和 Core 私有数据的保护继续生效。URL 沿已有网页读取和联网设置处理。文件引用本身无需再申请跨会话授权，文件格式由相应工具处理。

- 用已落盘的运行 ID 和未完成索引定位当前运行。重启只结算待审批；任务和模型只查询尚未消费的输入与这些输入的附件。长队列和旧版本的全量导出继续按各自入口核对。代码在 `src/storage/business.rs`、`src/storage/input_documents.rs`、`src/runtime/recovery.rs`。静态包对照和当前批次的原始结果在 `tmp/run-working-set-linf1ff6/`。
- 新用户从发行目录无参启动，用同一账号跨版本继续工作。已有本地工作台、显式配置和数据路径分别核对。启动代码在 `src/main.rs`，发行说明由 `scripts/pack_release.py` 生成。[安装与选择项目](../../readme.md)

### 已验收的交付和接下来的工作

上一批完整验收的静态包源码为 `b78ae0a`，位于 `tmp/musl-release-b78ae0a/`；它保留为历史基线，不是本轮 rc.2。当前 rc.2 静态包源码为 `8dbb3b5`，位于 `tmp/musl-release-8dbb3b5/`，四协议、两个编码任务、默认 Firefox 和跨区专项均已在包内程序上通过。[rc.2 验收](../02-system-specification/harness-readiness-20261206.md#2026-12-07-rc2-最终整批验收) · [历史批次](../02-system-specification/harness-readiness-20261206.md#current-linux-batch)

下一批集中于 RT-19 中耗时最多的历史重建，以及真实使用反馈指出的工作流缺口。2026-12-07 的只读审计只做定位，本批不实施优化；下一步先用一个普通回合在当前 HEAD 插桩确认整卷次数，再评估仅 `settle_inner`、仅 `publication.is_none()` 的专用点查询。收尾核对的两遍读取各约 0.18 秒，压缩预判和正式快照之间允许用户更换技能；两处沿用现有语义。[定位与数据](../02-system-specification/harness-memory-and-latency.md#musl-long-session) · [审计结论](../02-system-specification/harness-memory-and-latency.md#rt19-20261207)

基本检查服务于防止误写、丢更新和错发资料。文件写入保留旧版本冲突处理和落盘同步，正常写完的文件按已同步的 inode 和长度确认。只读的磁盘估算使用固定读取范围和普通文件大小。

DSH 的参考副本位于 `reference/deepseek-harness/`。对照 `packages/subagent/`、`packages/team/`、`packages/deliverables/tool-present/` 和 `packages/client/file-upload/` 时区分共享工作目录与独立工作区。已取消成员互发、团队广播、入站 SSH Channel 和 Java Desktop。主会话与单名成员可双向通信，出站 SSH 工具继续可用。Windows 原生 Core 后置，macOS 已从目标平台移除。

### 每批执行约束

1. **禁止过度防御。** 在不可信输入、权限、磁盘完整性和外部协议边界检查。已有验证结果只在其有效范围内复用，删减重复核验时用原有损坏或撤权用例核对实际结果。
2. **禁止过度设计。** 从能复现的实际调用路径开始，优先用现有日志、游标、分页和核验机制。新增层、缓存、配置项或存储迁移须对应本批可观察的需求和失效边界。
3. **禁止过度测试。** 复用既有路径和夹具，新增检查只保护具体行为或已经复现的回归。权限、幂等、未知副作用、恢复完整性继续由能发现对应错误的用例验证。
4. **批量交付与子智能体分工。** 把可独立验证的改动分给实现、量测或文档子智能体，写入范围互不重叠。主会话接收路径、命令、结果及未覆盖范围。集中审查整批 diff 后统一跑受影响的门禁，通过后在开发分支本地提交，记录下批入口。
5. **保全用户已决定的行为。** 个人 Plan/Tasknode、默认会话黑板、显式轻量委派继续可用。Core 与 WebUI 分进程，保留鉴权、Host/worker 与工作区隔离。会话原文依来源显式读取，跨区授权、目标冻结及撤权在每次使用时生效。内存回收后仍可按原 ID 查回历史。
6. **验收环境与数据。** 当前批次使用自建合成库、回环服务与受控进程。真实模型或产品 SSH、旧数据迁改及入口退役各循已有授权和取舍，效果未知的工具调用保留原记录待核对。交接区分本次实测、已有证据、未验和冻结。
7. **控制长程增长，兼顾响应。** 约 1 GiB 是操作者对 Node.js Harness 的使用经验。Rust 的预算从实际工作负载确定。保持同一进程和相同活动窗口，持续追加消息和工具结果，按阶段记录唯一日志字节、RSS、峰值、空闲后的保留量、完整工具回合耗时和冷读、暖读、写后延迟。Linux 上分列匿名页与文件驻留页，再判断改动是否降低了持续增长。固定工作量下应逐步进入可解释的波动区间。真实增加的并发任务、待办事实和模型上下文分别记账。优先解决随总历史增长的占用和反复出现的等待，缓存须有明确的复用对象、失效条件与大小上限。

从 Rust 所有者和释放点解释观测结果，记录仍被引用的对象、集合容量和分配器可复用的页。[析构、页缓存与增长判定](../02-system-specification/harness-memory-and-latency.md#drop-and-growth)

### 接手时打开哪些文件

以下路径相对 `/home/lanyan/gitcode/progressive_agent`。先确定入口和对应测试，再按符号查调用方。

| 用途 | 仓库相对路径 |
| --- | --- |
| 读产品目标、存量决定与历史证据 | [docs/requirement/harness-functional-requirements.md](harness-functional-requirements.md) · [docs/architecture-review.md](../03-detailed-design/architecture-review.md) · [docs/tier3-slimming-plan.md](../03-detailed-design/tier3-slimming-plan.md) · [docs/implementation/harness-readiness-20261206.md](../02-system-specification/harness-readiness-20261206.md) · `tmp/progressive-agent-handoff.md` |
| 对照系统规格和原生平台 | [docs/requirement/spec-20261031.md](../02-system-specification/spec-20261031.md) · [docs/design/platform-matrix-20261031.md](../02-system-specification/platform-matrix-20261031.md#windows-effort) · [src/tools.rs](../../src/tools.rs) · [src/workbench_worker.rs](../../src/workbench_worker.rs) |
| 定位原图、文档授权和资料库账本 | [src/images.rs](../../src/images.rs) · [src/core/attachment_grants.rs](../../src/core/attachment_grants.rs) · [src/storage/attachment_grants.rs](../../src/storage/attachment_grants.rs) · [src/storage/kb_ledger.rs](../../src/storage/kb_ledger.rs) |
| 查功能契约、缺陷与验收方法 | [docs/implementation/sessions.md](../03-detailed-design/sessions.md) · [docs/design/context-governance-20261031.md](../03-detailed-design/context-governance-20261031.md) · [docs/defects.md](defects.md) · [docs/development.md](../03-detailed-design/development.md) |
| 查 Core 实际读写 | [src/core.rs](../../src/core.rs)（`session.events`） · [src/storage/journal.rs](../../src/storage/journal.rs)（`event_tail`、`event_page`） · [src/storage/journal_pages.rs](../../src/storage/journal_pages.rs)（按需读事件页、逐条核验） · [src/storage/journal_recovery.rs](../../src/storage/journal_recovery.rs)（启动核对与索引修复） · [src/storage.rs](../../src/storage.rs) · [src/storage/open.rs](../../src/storage/open.rs) · [src/runtime.rs](../../src/runtime.rs)（`hydrate`、`state_window`） · [src/runtime/recovery.rs](../../src/runtime/recovery.rs) · [src/exports.rs](../../src/exports.rs) |
| 查当前模型请求与工作台成员操作 | [src/runtime/runner.rs](../../src/runtime/runner.rs) · [src/context.rs](../../src/context.rs) · [src/storage/team_observation.rs](../../src/storage/team_observation.rs) · [plugins/webui/static/views/team-observer.mjs](../../plugins/webui/static/views/team-observer.mjs) · [成员观测与现有数据范围](../03-detailed-design/team-observation.md#member-run-steps) |
| 重跑既有内存、延迟和正确性检查 | [tests/native_workspace_service.rs](../../tests/native_workspace_service.rs)（`benchmark_idle_session_observations`，默认测空闲观察延迟，可指定事件数测读窗内存） · [tests/unit/core/session_history.rs](../../tests/unit/core/session_history.rs) · [tests/unit/storage/observation.rs](../../tests/unit/storage/observation.rs) · [tests/unit/storage/journal_cache_budget.rs](../../tests/unit/storage/journal_cache_budget.rs) · [tests/unit/runtime/state_window.rs](../../tests/unit/runtime/state_window.rs) |
| 对照 DSH 的磁盘读路径 | 本机 `reference/deepseek-harness/`，源码版本 `841f76d3c5`。JSONL 的 `packages/session/session-persistence-jsonl/src/storage.ts` 在 `readCurrent` 中取整份事件再切片，读取实现在同包 `src/index.ts`。SQLite 的 `packages/session/session-persistence-sqlite/src/sqlite.ts` 调用同包 `resources/sql/store/events-in-range.sql` 读序号范围，同包 `src/cold.ts` 解码冷归档时累积事件。这里是源码观察，DSH 实际 RSS 尚未测量 |
| 执行功能与文档回归 | [scripts/harness_baseline.py](../../scripts/harness_baseline.py) · [scripts/cache_baseline.py](../../scripts/cache_baseline.py) · [scripts/browser_smoke_member_observation.py](../../scripts/browser_smoke_member_observation.py) · [scripts/browser_smoke_workbench.py](../../scripts/browser_smoke_workbench.py) · [scripts/check_docs.py](../../scripts/check_docs.py) |
| 读本机原始证据 | 启动与恢复 `tmp/core-recovery-20261206-jyd27ywr/summary.csv`，状态与预览 `tmp/core-observations-20261206-wuj7_okl/summary.csv`，成员历史 `tmp/member-history-20261206-_k2rxnq5/summary.json`。追加 `tmp/pa-append-414dc5e-measure/README.md`，状态暖读 `tmp/core-state-cache-20261206-n1l5_95c/`，聊天空轮询 `tmp/transcript-idle-20261206-ejoucsf1/`。持续混合任务与分配器证据在 `tmp/core-growth-20261206-ytirjztf/` 和 `tmp/core-heap-20261206-eggxv0i7/`。每批冻结版本和重跑方法随同目录保存 |

### 长会话的实测入口

| 操作 | 核查内容 |
| --- | --- |
| <a id="core-memory-evidence"></a>[公开事件分页](../02-system-specification/harness-memory-and-latency.md#core-memory-evidence) | 首次核验、重复翻页和游标 |
| <a id="core-recovery-evidence"></a>[工作台打开与运行时恢复](../02-system-specification/harness-memory-and-latency.md#core-recovery-evidence) | 五档工作负载、320 MiB 调试与发布构建 |
| <a id="read-path-evidence"></a>[状态页与单条正文](../02-system-specification/harness-memory-and-latency.md#read-path-evidence) | 冷读、暖读、写后、跨会话淘汰和来源核验 |
| <a id="transcript-idle-evidence"></a>[聊天记录](../02-system-specification/harness-memory-and-latency.md#transcript-idle-evidence) | 已到末尾的轮询与非空页的实际占用 |
| <a id="append-evidence"></a>[大卷追加与停止](../02-system-specification/harness-memory-and-latency.md#append-evidence) | 八次连续写、重放和实际停止延迟 |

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

已迁入 Core 原生实现并完成无 GUI 与桌面 Firefox 回归（见 [工作台设计](../03-detailed-design/workspace-host.md)、[启动方式](../03-detailed-design/development.md#workbench-run)）：
- 普通 Linux 启动默认开工作台，无需改 TOML；未选工作区时只读列出摘要不预启 worker。
- 左栏按两级工作区树展示，顶层「＋」选目录登记、行内「＋」直接建默认标题会话；工作区归档移到设置中心「已归档工作区」，不再占左栏。
- 工作台「设置中心 → 通用设置」统一管理：新会话团队默认开关、全局 AI 自动审批开关（默认关闭）、全局自动提醒（系统时间、进度看板）。

### 3.2 单 Agent 编码与交互闭环（已完成的 20 项选定范围）

| 能力 | 已落地内容 | 详细契约 |
| --- | --- | --- |
| 界面与会话体验（U-01～04） | 亮/暗主题、滑动消息窗（320 条/3 MiB）、按需展开长预览、本地时区显示、个人任务栏、会话提示词覆盖/追加、对话目标工具栏与自动续跑 | [会话交互](../03-detailed-design/sessions.md#navigation) |
| 本地工具与指令（H-01/02/04/05/06） | 分层 `AGENTS.md` 写前展示门、Skills 按需加载与敏感过滤、文件 `glob/search`、静态网页 `web.read`、Linux `bwrap` Bash 只读/可写隔离、前台长命令自动升后台作业与进程观察 | [工作区工具](../03-detailed-design/workspace-tools.md) |
| 提问、预算与调度（H-10/13/14） | 结构化单选/多选/文本提问、跨续行与成员的会话累计预算、一次性/周期用户自动化 | [会话交互](../03-detailed-design/sessions.md#questions) |
| 上下文与记忆（R-01/02、H-09） | 独立进度摘要、L1/L2 自动压缩与递进推进、压缩后有界召回、场景策略、两级 KB 提案审核与多源合并 | [KB 复用](../03-detailed-design/kb-reuse.md) |
| 数据运维与安全（R-05/06/07、W-01） | 资产停机 GC、会话保留核验与显式退役、90 天归档逻辑保留期、停机备份恢复、工作区归档/重定位/多身份、附加目录独立授权 | [核心运行契约](../03-detailed-design/m1-contract.md) |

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

## 4. 当前能力与暂未排期的扩展

<a id="review-20261117"></a>

> **冻结原则（2026-11-17 确认）**：团队执行扩权与 KB 成员高级扩展**继续冻结**，等待真实模型质量、耗时与费用数据达标后再决定是否继续投入。人工只读成员观测已开放，TO-02b 已交付双向分页与可恢复链接。

| 跟踪项 | 状态 | 当前可用的操作 | 后置范围 |
| --- | --- | --- | --- |
| **H-07 附件与成果 / R-04 授权** | 跨区上下文与普通外部文件已实现，最终包旅程待验 | 操作者可下载所选原件，指定主会话可取回已获准的单件文本。[附件操作及 DSH 对照](../03-detailed-design/sessions.md#attachment-workflow) | 接收会话提出上下文读取后由操作者选择单次或十分钟。可直接使用的文件引用沿普通工具处理 |
| **P-04 / H-15 多 Agent 团队** | 基本分工已交付，扩展当前冻结 | 主会话派任务，成员读取材料、回消息、交结果，主会话整合并验收。并行、任务板和等待按实际需要使用。[操作图与 DSH 对照](../03-detailed-design/team-observation.md#team-workflow) | 成员直接改文件、跨重启继续执行及成员生命周期管理仍是独立候选。现有只读派发不依赖这些扩展 |
| **H-08 会话检索 / P-03 完整 KB** | 主会话已齐，成员冻结 | 主会话检索、完整 KB 软件范围、成员只读 KB 与新建/修改待审提案 | 成员全文检索与成员历史模型读取；成员集合候选、成员审核与成员独立全局 KB 授权 |
| **R-08 SSH 远程工具** | 主会话已齐 | Linux 主会话显式授权的 `ssh.sources/read/list/exec/write`（`DEF-TOOL-01/02` 已修复） | 成员及后台作业 SSH 接入；远端 SSH 目录直接作为工作区主根（待决扩展，非首版缺陷） |
| **X-01 跨平台适配** | Linux 首发，原生移植分期 | Linux x86_64 GNU/musl。Windows x64/MSVC 已在本机编出插件协议库及 WebUI 可执行文件 | Windows Core、文件与命令工具、工作区 worker、插件和发布验收。OpenHarmony ARM64 仍待 SDK 与实机。macOS 已移出目标。[原生平台验证和工期](../02-system-specification/platform-matrix-20261031.md#windows-effort) |

---

<a id="real-acceptance-readiness"></a>

## 5. 已实现但缺真实验收的项目

真实模型和专用远端的验收由操作者安排。内置文档预览的依赖属于选用时的部署事项。

| 项目 | 跑真实测试前需要由操作者确认的条件 |
| --- | --- |
| **团队只读观测（TO-02b / TO-03）** | 历史分页、运行定位和用量覆盖已实现。真实供应商返回哪些字段就核对哪些；缺失显示数据缺失，已报告的 0 仍为 0。[成员用量](../03-detailed-design/team-observation.md#failure-and-usage) |
| **真实 Provider 固定任务与协议验收**（DeepSeek / OpenAI / Responses / Anthropic 思考与视觉、DeepSeek Search、R-03 M3 出口） | 专用测试账号与密钥引用（安全注入，不入仓库）、确认适用费率与**账号侧硬支出上限**证据、核对并批准版本 4 计划摘要（步骤见 [开发指南](../03-detailed-design/development.md#real-baseline-operator-checklist)） |
| **真实 SSH 目标验收**（`read/list/exec/write`） | 专用测试主机与账号、带外核验的主机公钥指纹、显式私钥路径 `identity_file`、允许目录与清理范围（不能拿开发机免密 SSH 冒充产品验收） |

---

<a id="desktop-todo"></a>

**已取消。** 2026-12-07 已确认取消 `R-11` 入站 SSH Channel 和 `X-02` Java Swing / JRE 桌面端。普通工作台继续通过 WebUI 进入，出站 `ssh.read/list/exec/write` 仍属已有工具。

## 6. 暂停候选（有明确需求再重新选入）

以下能力按现状暂不排期：`H-03` MCP、`H-11` 会话分叉与撤销、`H-12` 非交互 CLI、`H-16` 模式与配置组合、`H-17` 浏览器操控、`H-18` 本地事件钩子、`H-05` 交互式 PTY、`H-14` 模型自动降级后备、`P-01` 高级续接扩展（Anthropic 签名前缀内变更 / Responses 同名工具变更）、`R-10` 通用 Provider 桥。`R-09`（CI/效果基线/发布流水线）已按用户决定取消。
