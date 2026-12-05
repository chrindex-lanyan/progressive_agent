# 当前状态与待办

> 更新于 2026-12-06。按操作者可以完成的任务排期。产品验收条件见[功能需求](../requirement/harness-functional-requirements.md)，上轮试用证据见[可用性核查](harness-readiness-20261206.md)，缺陷逐项跟踪见[缺陷清单](../defects.md)。

---

<a id="status"></a>

## 1. 一眼看清现状

**Linux x86_64 上已可用于有人监督的个人编码。** 可以从多工作区入口选项目，让主 Agent 改文件、跑测试、审批并回看结果。单文件和跨文件固定任务都已用真实程序和回环模型走通。将它用作主力工具，还要用真实常用模型核实成功率、返工、用时与费用；发布到其他平台另需实机验收。

<a id="goal-board"></a>

## 2. 持续开发目标板

本轮首先解决超长会话让 Core 随整份历史增长的内存占用。个人编码工作台应支持累计数十亿至百亿 token 的会话，日常操作只在内存中保有当次所需窗口，较早正文按需从磁盘读取。真实模型任务的交付质量、返工及费用仍是升级为日常主力的另一项验收。[产品需求](../requirement/harness-functional-requirements.md#long-session-memory)

工作区通过 `ssh 9700x_vm` 进入，绝对根为 `/home/lanyan/gitcode/progressive_agent`，当前开发分支为 `devel-cxy-scripts`。接手先在该根核对 `git status --short --branch` 和 `git log -1 --oneline`，再按下表选择一个批次。`tmp/progressive-agent-handoff.md` 记录已决定的存量边界，随本机工作区保存。

### 批次与验收

| 优先与依赖 | 交付目标 | 完成标准 |
| --- | --- | --- |
| **首批，已验收公开事件分页** | Core 的 `session.events` 最近页与游标窗口从磁盘分段取数，保留已提交日志的核验 | 在 4 / 80 MiB 的停写会话核对事件、游标和页界，检查窗口外损坏并测量请求期峰值。稳定后重读相邻页的读取量约为 0.51 MiB。见[条件、实测和复跑方法](#core-memory-evidence) |
| **内存后续** | 分开处理打开 worker 时的恢复与索引、`session.transcript`、`session.state`、追加事件、模型续跑与上下文构建，以及完整导出/回放 | 先在读多写少和大量小事件两类历史上定位最大的常驻或瞬时分配，按实测影响推进。逐入口验证窗口边界、跨会话总占用、恢复与导出的原有结果。每次注明仍需全量保留或扫描的路径 |
| **可并行的一批界面功能** | 有工作区时从设置中心直达全局资料库，成员只读观测支持可恢复深链接（TO-02b），核对宿主设置同步 | 两个工作区验证读写授权与草稿。刷新链接后回到原会话、成员与页面。零工作区能修改宿主配置，两个已开工作区读回同版设置。成员长历史另测首屏与堆。TO-03 的逐运行步骤、重试和缺失口径另外验收。[成员观测](team-observation.md) · [工作台设计](../design/workspace-host.md) |
| **待确定数据与权限** | 全局资料库由宿主共享、零工作区可编辑。图片及工具成果逐资产授权、跨区附件与成员主体授权（H-07 / R-04） | 在隔离副本确认同名条目归属和冲突处置后，再做两工作区一致读写和冷恢复。附件逐资产核对来源、目标、撤权及已存副本。扩大历史正文可见范围前确认哪些资料能再次送给模型 |
| **按已知影响修复** | 4 项 P2。RT-16 的派发跳过原因可单独呈现。RT-14 的成员收件可能在发送失败时丢失、RT-15 的旧 Team 黑板响应超帧，联动 S-3 取舍，KB-06 的旧账本启动裁剪联动 S-2 | 从实际收件结果、帧内可达内容、UI 原因或账本界限验证对应项。5 组共 9 个 P3 保持各自原状态。[逐项缺陷](../defects.md) |
| **依外部授权验收** | 真实模型固定编码任务及协议与缓存采样、产品 SSH 专用目标验收、可选 Office 转换 | 有专用账号、费用上限或目标授权后跑同组任务，记录补丁、原测试、耗时、返工和费用。SSH 核对范围、写入和撤权。Office 在目标环境验证。[验收条件](#real-acceptance-readiness) |
| **存量决策按 S-3 → S-2 → S-1** | S-3 确定停写时未消费通知和在途工作的归属，S-2 盘点复杂 KB 功能及旧库，S-1 盘点直接读 JSONL 的实际消费者 | S-3 按原 ID 验证保全与回退，再决定是否停止新领取。S-2 保留双作用域与人工审核。S-1 保留按需导出、验证冷恢复。各阶段的切换须满足各自放行条件。[Tier 3 蓝图](../tier3-slimming-plan.md) |
| **独立或冻结** | S-4 按现行分进程接入独立核对。公开协议样本、能力协商、会话历史授权、浏览器专项按新证据推进 | 用可复现的调用或真实界面结果验收。成员写权与通用审批、独立 KB 权限、成员/后台 SSH、远端主根和多平台按[完整范围](#next)排期。归档保留细则见第 3.3 节，暂停及取消项见第 6 节 |

<a id="core-memory-evidence"></a>

### 公开事件分页的内存验收与实测

产品提交 `5ea3ce9` 将公开事件页改为边核验边取页。在批前版本 `cc7d56a`，首次读取可先将整份日志解码为事件集合，再截取应答。含尾页、游标与日志完整性的 20 项针对性回归，以及真实 Firefox 的 143 项 Core 专项检查已通过。 本批全仓 Rust 测试通过 2,892 项，22 项默认忽略。格式、严格 Clippy 和文档链接检查均通过。

- **功能边界。** `tail: true` 返回最近一页，前向请求从字符串 `after_seq` 所指的已读位置继续。沿用各自的条数限制。最近页和 `window: true` 的前向页沿用 512 KiB 的选页预算，首条合法大事件可独占一页。显式未开启窗口的前向客户端沿用原条数与游标合同。
- **常驻与临时预算。** 现行单个 `Storage` 的已核验日志缓存默认合计 64 MiB、最多 4 份。首批读取事件正文所需的临时内存应限于选中页、当前已限长的记录及必要缓冲。后续用同一 worker 多会话和多 worker 同时读的两组场景核算缓存、索引及运行时占用，给出每进程及活动进程合计的预算，验证切换后回收旧窗口。
- **固定夹具。** 在独立临时工作区用 `Storage::append` 写入 16 或 320 条各含 256 KiB 正文的 `audit.note`，另有一条创建事件。两档均停写并等文件版本稳定，再分别启动旧、新工作进程。每次请求上限为 32 条，逐次核对最近页、`after_seq="1"` 的前向页、同页重读与下一页的正文、序号及游标。每页选中一条大事件。
- **读数方法。** 工作进程就绪时先记 Linux `VmRSS` 和启动至今的 `VmHWM`。每次 RPC 前向 `/proc/<pid>/clear_refs` 写 `5` 重置该进程的高水位，随后记录读前 RSS 与读后高水位，两者之差为这次请求新增的 RSS。用 `/proc/<pid>/io` 的 `rchar` 差衡量进程收到的读取字节，其中可包含操作系统页缓存命中。两档首次尾页新增 RSS 的差暂以 16 MiB 为调查线，这是固定夹具的工程选择。

**工作台实测，2026-12-06。** 用 `b1867a8` 的同一基准程序分别启动 `cc7d56a` 和 `5ea3ce9` 的 Linux 调试构建。下表旧版在左，新版在右，内存单位为 KiB。

| 唯一日志字节（含创建事件） | 工作进程就绪时 RSS | 启动至就绪的峰值 | 首次尾页新增 RSS |
| --- | ---: | ---: | ---: |
| 4,200,024 B（17 条） | 57,756 → 60,196 | 58,928 → 61,336 | 6,388 → 1,340 |
| 83,988,306 B（321 条） | 196,392 → 197,608 | 216,480 → 218,012 | 1,736 → 2,084 |

两档候选版新增 RSS 相差 744 KiB，低于本夹具的 16 MiB 调查线。相同旧版 80 MiB 首次尾页在前一轮曾增加 84,904 KiB，本轮只增加 1,736 KiB。分配器可能复用启动时已驻留的内存，RSS 增量单独无法测出一次请求分配了多少正文。独立的 `--legacy-single-workspace` 入口也观察到旧版读取约 84 MB 时 RSS 只增约 2 MiB。

80 MiB 的首次尾页在两版都读取 83,988,612 B，耗时约 2.64 秒。其后的靠前游标、同页重读和下一页，旧版每次读 83,988,630 B，耗时 2.56–2.72 秒，新版每次读 532,804 B，耗时 19.49–21.56 毫秒。4 MiB 小卷在旧版可留在完整缓存中，原热读只计 324 B，新版按页读 532,804 B。文件持续追加、文件版本尚不稳定、跨会话轮换或跳到很深的游标时，仍可能反复扫描整卷或较长前缀。大量小事件、多会话总预算及累计数十亿至百亿 token 的会话仍待实测。

同一份物理日志分别从两个版本读回。两种规模各四次请求，8 组完整应答（含正文、ID 和游标）的 SHA-256 全部一致。另一独立工作进程在约 80 MiB 的稳定日志上连续读同一页 128 次，所有应答散列相同。第 64、96、128 次的 RSS 为 204,852、205,116、205,116 KiB，这三次高水位都为 206,116 KiB，停读三秒后 RSS 仍为 205,116 KiB。这个读数描述重复访问后半段的占用，长期运行仍待单独验收。本机同一实测目录保存了 `legacy-{before,final}-{16,320}.json` 和 `hot-128.json`。

在仓库根运行以下命令。对比旧版时仍用含此基准的工作树，将 `PA_BENCH_CORE` 指向单独保留的旧版可执行文件。此次原始日志在本机 `tmp/core-memory-20261206-k5f4wvlu/final-{before,after}-{16,320}.log`。 同目录保留复核用的冻结程序、夹具与原始读数，共占磁盘约 465 MiB。

```bash
cargo build --offline --locked -p progressive_agent --bin progressive-agent
for notes in 16 320
do
    TMPDIR="$PWD/tmp" PA_BENCH_WINDOW_NOTES="$notes" \
        PA_BENCH_CORE="$PWD/target/debug/progressive-agent" \
        cargo test --offline --locked -p progressive_agent --test native_workspace_service \
        benchmark_idle_session_observations -- --ignored --exact --nocapture --test-threads=1
done
```

**下一批先处理打开存储。** 临时探针在独立进程中仅调用 `Storage::open`。4,199,904 B 和 83,987,274 B 两份日志的进程起始 RSS 均为 3,460 KiB，打开时峰值分别为 13,056 和 92,580 KiB，返回后 RSS 为 8,752 和 9,172 KiB（168 毫秒、2.54 秒）。本机 `tmp/core-memory-20261206-k5f4wvlu/storage-open-{16,320}.log` 保留原始结果。

worker 在 `src/main.rs` 打开 `Storage` 时，`src/storage/open.rs::open_with_workspace_id` 调用 `reconcile`。其中 `src/storage.rs::finish_operation_journal` 调用 `scan_journal_controlled` 收集整卷事件正文，`reconcile` 另保留所有会话已见事件 ID。接着对已完整提交的普通会话流式核对回执、标题和派生索引，分别复测打开存储与运行时恢复的高水位。复用 `tests/unit/storage/observation.rs` 验证缺失或错归属的索引可修复、同一事件 ID 跨会话重用会在推进回执前被拒绝。沿用创建恢复、持久化屏障和未确认残尾的隔离行为。在同一 4/80 MiB 夹具复测存储打开峰值，另用大量小事件检查 ID 占用。`src/runtime/recovery.rs::recover` 随后仍有完整历史读取，单列其占用与停止、审批、未决调用的恢复结果。

### 每批执行约束

1. **禁止过度防御。** 在不可信输入、权限、磁盘完整性和外部协议边界检查。已有验证结果只在其有效范围内复用，删减重复核验时用原有损坏或撤权用例核对实际结果。
2. **禁止过度设计。** 从能复现的实际调用路径开始，优先用现有日志、游标、分页和核验机制。新增层、缓存、配置项或存储迁移须对应本批可观察的需求和失效边界。
3. **禁止过度测试。** 复用既有路径和夹具，新增检查只保护具体行为或已经复现的回归。权限、幂等、未知副作用、恢复完整性继续由能发现对应错误的用例验证。
4. **批量交付与子智能体分工。** 把可独立验证的改动分给实现、量测或文档子智能体，写入范围互不重叠。主会话接收路径、命令、结果及未覆盖范围。集中审查整批 diff 后统一跑受影响的门禁，通过后在开发分支本地提交，记录下批入口。
5. **保全用户已决定的行为。** 个人 Plan/Tasknode、默认会话黑板、显式轻量委派继续可用。Core 与 WebUI 分进程，保留鉴权、Host/worker 与工作区隔离。会话原文依来源显式读取，跨区授权、目标冻结及撤权在每次使用时生效。内存回收后仍可按原 ID 查回历史。
6. **验收环境与数据。** 当前批次使用自建合成库、回环服务与受控进程。真实模型或产品 SSH、旧数据迁改及入口退役各循已有授权和取舍，效果未知的工具调用保留原记录待核对。交接区分本次实测、已有证据、未验和冻结。

### 接手时打开哪些文件

以下路径相对 `/home/lanyan/gitcode/progressive_agent`。先确定入口和对应测试，再按符号查调用方。

| 用途 | 仓库相对路径 |
| --- | --- |
| 读产品目标、存量决定与历史证据 | [docs/requirement/harness-functional-requirements.md](../requirement/harness-functional-requirements.md) · [docs/tier3-slimming-plan.md](../tier3-slimming-plan.md) · [docs/implementation/harness-readiness-20261206.md](harness-readiness-20261206.md) · `tmp/progressive-agent-handoff.md` |
| 查功能契约、缺陷与验收方法 | [docs/implementation/sessions.md](sessions.md) · [docs/design/context-governance-20261031.md](../design/context-governance-20261031.md) · [docs/defects.md](../defects.md) · [docs/development.md](../development.md) |
| 查 Core 实际读写 | [src/core.rs](../../src/core.rs)（`session.events`） · [src/storage/journal.rs](../../src/storage/journal.rs)（`event_tail`、`event_page`） · [src/storage/journal_pages.rs](../../src/storage/journal_pages.rs)（按需读事件页） · [src/storage.rs](../../src/storage.rs) · [src/storage/open.rs](../../src/storage/open.rs) · [src/runtime.rs](../../src/runtime.rs)（`hydrate`、`state_window`） · [src/runtime/recovery.rs](../../src/runtime/recovery.rs) · [src/exports.rs](../../src/exports.rs) |
| 重跑既有内存、延迟和正确性检查 | [tests/native_workspace_service.rs](../../tests/native_workspace_service.rs)（`benchmark_idle_session_observations`，默认测空闲观察延迟，可指定事件数测读窗内存） · [tests/unit/core/session_history.rs](../../tests/unit/core/session_history.rs) · [tests/unit/storage/observation.rs](../../tests/unit/storage/observation.rs) · [tests/unit/storage/journal_cache_budget.rs](../../tests/unit/storage/journal_cache_budget.rs) · [tests/unit/runtime/state_window.rs](../../tests/unit/runtime/state_window.rs) |
| 对照 DSH 的磁盘读路径 | 本机 `reference/deepseek-harness/`，源码版本 `841f76d3c5`。JSONL 的 `packages/session/session-persistence-jsonl/src/storage.ts` 在 `readCurrent` 中取整份事件再切片，读取实现在同包 `src/index.ts`。SQLite 的 `packages/session/session-persistence-sqlite/src/sqlite.ts` 调用同包 `resources/sql/store/events-in-range.sql` 读序号范围，同包 `src/cold.ts` 解码冷归档时累积事件。这里是源码观察，DSH 实际 RSS 尚未测量 |
| 执行功能与文档回归 | [scripts/harness_baseline.py](../../scripts/harness_baseline.py) · [scripts/cache_baseline.py](../../scripts/cache_baseline.py) · [scripts/browser_smoke_member_observation.py](../../scripts/browser_smoke_member_observation.py) · [scripts/check_docs.py](../../scripts/check_docs.py) |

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

> **冻结原则（2026-11-17 确认）**：团队执行扩权与 KB 成员高级扩展**继续冻结**，等待真实模型质量、耗时与费用数据达标后再决定是否继续投入。人工只读成员观测已开放，TO-02b 的双向分页也已交付。

| 跟踪项 | 状态 | 已经有什么 | 还缺什么 |
| --- | --- | --- | --- |
| **团队只读观测（TO-02b / TO-03）** | 进行中 | `team.member.observe` 双向分页只读查看与实时刷新 | 可恢复深链接、长历史首屏延迟及堆占用（TO-02b）、逐步骤精细计量与覆盖率（TO-03） |
| **H-07 附件与成果 / R-04 完整授权** | 部分实现 | 主工作区图片/四格式文档上传、解析、编辑副本、PDF/Office 预览、附加根文档/图片、同工作区单文档跨会话下载、跨工作区正文/文本产物授权 | 图片与工具成果逐资产跨会话授权、模型直接读取已授权附件、成员主体授权、跨工作区附件 |
| **P-04 / H-15 完整多 Agent 团队** | 冻结扩展 | 成员只读工具（5–11 个）、自动/手动派发、受限重派、点对点消息（leader↔成员）与 `team.member.wait`、共享预算 | 成员写工具与通用审批、白名单外模型逐次确认、成员互发/广播、跨重启 `await/sleep` 与执行权恢复、成员暂停/修改/删除 |
| **H-08 会话检索 / P-03 完整 KB** | 主会话已齐，成员冻结 | 主会话检索、完整 KB 软件范围、成员只读 KB 与新建/修改待审提案 | 成员全文检索与成员历史模型读取；成员集合候选、成员审核与成员独立全局 KB 授权 |
| **R-08 SSH 远程工具** | 主会话已齐 | Linux 主会话显式授权的 `ssh.sources/read/list/exec/write`（`DEF-TOOL-01/02` 已修复） | 成员及后台作业 SSH 接入；远端 SSH 目录直接作为工作区主根（待决扩展，非首版缺陷） |
| **X-01 跨平台适配** | 长期后置 | Linux x86_64 GNU/musl | Windows x64/MSVC、macOS ARM64、OpenHarmony ARM64（Office 转换器明确仅支持 Linux x86_64，其余待实机与 SDK 适配） |
| **R-11 SSH Channel / X-02 Java Desktop** | 建议取消 / 极低优 | 仅有通用 RPC 与插件协议 | 入站 SSH Channel 接入；<a id="desktop-todo"></a>Java Swing / JRE 21 桌面端（固定放最后，待正式确认是否移出排期） |

---

<a id="real-acceptance-readiness"></a>

## 5. 已实现但缺真实验收的项目

以下功能已有完整代码与本地模拟回归，**不是缺代码，而是缺外部真实环境验证**：

| 项目 | 跑真实测试前需要由操作者确认的条件 |
| --- | --- |
| **真实 Provider 固定任务与协议验收**（DeepSeek / OpenAI / Responses / Anthropic 思考与视觉、DeepSeek Search、R-03 M3 出口） | 专用测试账号与密钥引用（安全注入，不入仓库）、确认适用费率与**账号侧硬支出上限**证据、核对并批准版本 4 计划摘要（步骤见 [开发指南](../development.md#real-baseline-operator-checklist)） |
| **真实 SSH 目标验收**（`read/list/exec/write`） | 专用测试主机与账号、带外核验的主机公钥指纹、显式私钥路径 `identity_file`、允许目录与清理范围（不能拿开发机免密 SSH 冒充产品验收） |
| **可选 Office 预览完整验收** | 在目标 Linux x86_64 环境部署兼容版本 LibreOffice（`>= 26.8.2`）并配置 `PA_OFFICE_PREVIEW_HOME` |

---

## 6. 暂停候选（有明确需求再重新选入）

以下能力按现状暂不排期：`H-03` MCP、`H-11` 会话分叉与撤销、`H-12` 非交互 CLI、`H-16` 模式与配置组合、`H-17` 浏览器操控、`H-18` 本地事件钩子、`H-05` 交互式 PTY、`H-14` 模型自动降级后备、`P-01` 高级续接扩展（Anthropic 签名前缀内变更 / Responses 同名工具变更）、`R-10` 通用 Provider 桥。`R-09`（CI/效果基线/发布流水线）已按用户决定取消。
