# Progressive Agent 缺陷清单与修复进度

> 审计基线：[Wave 1 修复前审计快照](../README.md#pre-gitcode-history)（2026-11-30）｜当前状态：**Wave 1（2 P0 + 12 P1）+ 高优 P2（22 项）+ WebUI 审美重构与 5 项前端缺陷已全部落地并验证**；下表仅统计**当前仍未修复**的残余项（`P0: 0 / P1: 0`）。

## 1. 当前未修复缺陷总览

| 域 | P0（门禁/阻断） | P1（高优功能/数据/挂死） | P2（中优缺陷/性能/体验） | P3（有效清理项） | 剩余合计 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1. 构建、脚本与验证门禁 | 0 | 0 | 0 | 0 | 0 |
| 2. Core、存储与 Workbench | 0 | 0 | 0 | 1 组（1 项） | 1 |
| 3. Runtime、Provider 与团队 | 0 | 0 | 1 | 1 组（2 项） | 2 |
| 4. 工具、沙箱、SSH 与预览插件 | 0 | 0 | 0 | 0 | 0 |
| 5. KB、历史授权与 WebUI | 0 | 0 | 0 | 0 | 0 |
| **合计** | **0** | **0** | **1** | **2 组（3 项）** | **3** |

两组 P3 共三条记录仍保留原编号。其中一条是未复现普通故障的持锁 panic 观察，两条是冻结的团队扩展。当前 Linux 的修复排期只剩已实测的 P2 RT-19，真实试用和可选部署单独记录。

> 标有 `［减法优先］` 或与 Tier 3 战略瘦身重叠的项，请先对照 [架构评审：过度防御与过度设计](../03-detailed-design/architecture-review.md) 与 [Tier 3 战略瘦身蓝图](../03-detailed-design/tier3-slimming-plan.md)，避免为即将退役的模块（如 KB 合并/重型 Team/JSONL 双写）做无效返工。

---

## 2. 剩余未修复缺陷（Wave 2 / Wave 3 候选）

### 2.1 构建与验证脚本（`DEF-GATE`）

当前没有待修的构建与冒烟门禁缺陷。

---

### 2.2 Core、存储持久化、Workbench 与接入传输（`DEF-CORE`）

<a id="p3-def-core-07-有效清理项3-项"></a>

#### `[P3] DEF-CORE-07` 工作台内部锁（已评估观察项）
工作台的内部进程表和注册表还有 `Mutex::lock().unwrap()`。当前记录的是持锁代码 panic 后的进程恢复取舍，没有在普通使用中复现数据丢失。任何后续改动须给出具体持锁调用和恢复语义。在正式 Firefox 中终止活动工作区 A 的 worker 后，A 显式重开才恢复为已中断。B 原有进程、运行和 WebSocket 一直工作，两方的模型各只收到一次发送。已复查注册表落盘顺序和持锁区，未找到普通输入可触发的持锁 panic。现有恢复语义与 8 项定向检查见本机 `tmp/workbench-p3-check-lxw8qhkj/results.md`。

---

### 2.3 Runtime、Provider 协议、上下文压缩与团队（`DEF-RT`）

#### `[P2] DEF-RT-19` 长任务持续写读时 Core 的常驻内存增长

本轮组合修复后，404 轮旧会话的两个暖文件读取回合从 8.15、8.43 秒降至 7.01、7.14 秒，三轮峰值均约 227 MiB。每轮约 1.95 GiB 逻辑读取仍值得改进，十亿级实际使用的持续增长也待验证。[两包同机对照](../02-system-specification/harness-memory-and-latency.md#bounded-active-rows)

正式 Linux 静态包从 404 轮历史续做 16 轮。末点空闲匿名内存约 22 MiB，运行峰值约 205 MiB，每轮逻辑读取中位数仍达 2.14 GiB，耗时中位数 8.67 秒。下一步优先减少普通文件工具回合的重复历史读取，同时观察驻留峰值。[正式包的同进程实测](../02-system-specification/harness-memory-and-latency.md#musl-long-session)

相同的 306 个真实工具回合上，固定存储线程后，最后一次空闲 RSS 由 1,226 降至 388 MiB，峰值由 1,311 降至 395 MiB。最后 60 回合平均用时由 5.15 降至 5.00 秒。第 118 至 306 轮的平均增量仍有 1.36 MiB/轮。旧的 4,096 条来源上限导致普通运行中断，已用可连续推进的检查点修复。旧上限后的新一组固定负载运行了 32 轮，第 1 至 32 轮空闲 RSS 从 106 增到 129 MiB。后续以普通请求的磁盘读取与更长同负载曲线检验平台期。[新旧二进制、原文和重放核对](../02-system-specification/harness-memory-and-latency.md#rolling-checkpoints)[完整测量与边界](../02-system-specification/harness-memory-and-latency.md#serialized-runtime-store)

同一份 404 轮来源恢复后，精简活动请求读取使末轮峰值和空闲读数降至约 280 MiB，回合中位约 8.49 秒。已复核模型请求、工具原文及两个工作区并发查询。原始大卷每回合仍可逻辑读取约 3.1 GiB，持续增长与用时继续跟踪。[恢复后的成对测量](../02-system-specification/harness-memory-and-latency.md#active-main-history) 磁盘统计加入前的 `fada0be` 另以固定规模的主请求工作窗口连续完成 180 轮，阶段空闲 RSS 为 131、145、160、176、198、220 MiB，逻辑读取中位由 307 升至 610 MiB/回合。在两组交换顺序的 404 轮来源对照中，仅把超预算大卷的单事件查询改为逐条核验使响应中位均增加 20.7%，匿名驻留变化不足 0.5 MiB，候选已撤回。此缺陷保持开放。

在实际 404 轮副本上，普通连续追加复用刚核过的前缀，每个普通回合从 38 次整卷遍历降到 26 次，约 8.1 秒降到 6.1 秒。新的 32 轮记录中，第 8～32 轮的空闲匿名驻留为 253.5 → 273.5 MiB，活动模型请求也在增长。一个独立的 8＋8 轮取样里，glibc 空闲堆块增加 5.26 MiB，活跃分配上界只增加约 0.03 MiB。下一处值得追踪的是每回合随旧历史增长的临时解码和重复扫描。这里不设进程 RSS 的固定数字。[内存增长、查询计划与响应](../02-system-specification/harness-memory-and-latency.md#memory-approach)

最近两档主请求等价的回合用时为 0.70 与 1.16 秒，复用普通请求的冻结摘要减少了重复工作。404 轮大卷的另一项正文裁剪慢约 5%，匿名峰值相同，已撤回。该卷闲置时的空闲分配器块与活跃分配相差很大。[同负载结果与诊断口径](../02-system-specification/harness-memory-and-latency.md#same-active-work)

#### `[P3] DEF-RT-18` 冻结的团队候选（2 项）
`TA-005` 是黑板共享读锁，`TA-006` 是成员暂停、更新和删除。默认个人黑板和现有成员观测继续验收。成员执行扩展与存量处置仍见[协作保留范围](../03-detailed-design/tier3-slimming-plan.md#s3-team-retirement)。

---

### 2.4 工具、沙箱与插件（`DEF-TOOL`）

#### `DEF-TOOL-11` 文档协议输出已修复
文档插件为 JSONL 协议保留独立输出，底层库直接写 fd 1 的诊断进入 stderr。原生输出回归和真实格式用例共 51 项通过。[文档插件](../../plugins/python-documents/run.py)

---

### 2.5 KB、历史授权与 WebUI（`DEF-KB` / `DEF-UI`）

#### `DEF-UI-07` 容量显示已修复
全局或工作区库及合并预览均显示精确字节数和最多四位有效数字的比例。实际配额、合并行为和退休取舍沿用现有契约。[容量显示](../../plugins/webui/static/views/kb.mjs)

---

## 3. 本轮已修复并验证记录（2026-11-30）

### 2026-12-07 rc.2 修复与测试维护

- **`DEF-TOOL-12`（P1，extra skill root 普通读取越界）已修复。** `97db1ac` 引入的边界把 `runtime.skills.extra_dirs` 当作可直接读取的目录，普通 `file.read`/`document.inspect` 可用工作区外绝对路径读取技能正文或资源，绕过 `skill.read` 的资源门禁。`8dbb3b5` 在 `src/runtime/tool_loop.rs` 的读取准备前增加根检查：先比较请求路径的词法前缀，再比较请求路径与根的 canonical 路径，覆盖根内路径、根内符号链接指向根外、根外符号链接指向根内三种情况，命中返回 `sensitive_path_denied`；未把根注册进全局 `ToolHost`，也未改变 user/project skill 根。回归用例 `extra_skill_roots_do_not_authorize_ordinary_reads_through_symlinks`（`tests/unit/runtime/skills.rs`）用两组哨兵正文确认两类链接读取都失败且不泄露内容。影响是关闭外部读取越界；其余工作区外普通文件仍按原路径读取，全量 Rust 33/33 目标通过。[修复提交](https://gitcode.com/chrindex/progressive_agent/commit/8dbb3b5) · [Skills 边界](../03-detailed-design/workspace-tools.md#skills)
- **测试维护，不是产品缺陷：过期图片路径用例。** 产品已接受显式本机绝对路径，但旧单元测试仍要求拒绝 `/a.png`。`3935ae4` 只把该合法值移入正向集合，并继续拒绝 `../`、`./`、`//`、`a/`、反斜杠、`C:/`、控制字符和空路径；未改 `src/images.rs` 的产品逻辑。它属于测试与现状对齐，不应当作独立产品修复或安全修复。[图片路径边界](../03-detailed-design/provider-notes.md#image-input)
- 首轮全量 Rust 在修复前只执行 7/33 个目标，2,619 项通过、2 项失败、13 项忽略；失败即上述两个用例。26 个目标因 fail-fast 跳过，修复后以 `--no-fail-fast` 重跑 33/33，结果 2,896 通过、0 失败、17 忽略。首轮日志和退出码保留在 `tmp/final-rust-2fd8754/`，修复后收据在 `tmp/final-rust-20261207/`。

### 2026-12-06 Linux 日常开发入口与数据读取

- **超限导出及旧收据查询已修复。** 80 MiB 历史超出单包格式后按原限额结束，Core 的峰值由 129 降至 63 MiB。正常小包和旧收据状态均通过公开入口核对。[导出实测](../02-system-specification/harness-memory-and-latency.md#bounded-session-export)
- **长会话摘要中断已修复。** 旧版在第 389 次运行生成摘要后超出自身的计划保存上限。用同一停库的独立副本复现后，`b96ebd4` 又完成了 16 次带文件读取的运行。常驻增长与响应问题继续记在 RT-19。[停库和续跑实测](../02-system-specification/harness-memory-and-latency.md#long-session-resume)

- 会话列表和详情返回一致的归档时间和保留截止日。设置并发保存冲突返回实际修订标记，可供重新读取和保存使用。[会话生命周期](../../src/storage/lifecycle.rs) · [接入设置](../../src/core.rs)
- 在自动目标快照与发出模型请求间提交新输入，会退回尚未执行的轮次。后续人工请求不携带已抢占的目标提示。原快照保留供审计及回放。[目标运行](../../src/runtime/runner.rs) · [回归](../../tests/unit/runtime/goal.rs)
- 两张实际聊天卡交替重读，重复读取量由每次约 48.4 MB 降至 25.5 KB。全量核验继续保护变化的日志。[实测](../02-system-specification/harness-memory-and-latency.md#switch-transcript-cards)
- 前端移除仅用于测试的便利函数、无调用方的字段表和重复源代码断言。五处能力判断共用同一比较逻辑，相关 188 项原有行为回归通过。[前端入口](../../plugins/webui/static/views/team.mjs)

### 2026-12-06 成员收件、团队黑板和资料库启动

- **DEF-RT-14 已修复。** `edbf79d` 只释放能证实未发送的成员收件。保留原运行绑定可避免预算或截止条件不变时自行循环派发。新任务能领取这些消息。用户停止、已经送出和发送结果未知的消息保留各自语义。核心拒发回归和五条公开回环场景通过。跨账本提交时遇到进程中断仍按持久证据恢复。[收件存储](../../src/storage/team_delivery.rs)
- **DEF-RT-15 已修复。** 团队看板和修订列表可按可传输的页返回；含转义的 UTF-8 正文按实际编码计数。原本合计 1,180,914 和 1,573,813 字节的板和历史，现由实际 worker 管道分成三页、四页返回，最大行 395,376 字节。入口包括工作台汇总、板列表和历史。旧客户端的 65 个短键和 66 条短修订仍一次返回；跨页的重复版本按记录身份读全。普通工作台 Firefox 在 96 个任务挤占帧时也能打开首板。个人会话黑板有独立入口。[看板分页实现](../../src/storage/team.rs)
- **DEF-KB-06 已修复。** `232659f` 在打开工作区和全局资料库时沿用现有写入保留规则。两个作用域各从 10,000 个审计和 4,096 个一般操作收据裁至 1,024 和 256，待处理整理及其候选收据都能读回。归档范围有独立回归。[启动与积压验证](../03-detailed-design/kb-reuse.md#open-ledgers)

### 已清零的全部 P0（2/2）与 P1（12/12）
- **`DEF-GATE-01` / `DEF-GATE-02`（P0）**：同步 `FULL_WIRING_STORAGE_SCHEMA = 36`；补齐 17 项固定能力并**删除硬编码 `expected_count = 147` 魔数与源码字面量计数断言**。
- **`DEF-RT-01`（P1，全 5 处 / 4 文件）**：`approval.rs`、`runner.rs`、`runtime.rs`、`history_access.rs`（2 处）均在取锁/读条件前完成 `tokio::pin! + enable()`，补齐 5 项确定性竞态回归测试。
- **`DEF-RT-02`（P1）**：`auto_approval` 与 `context_summary` 共用 `l2_summary_provider_config()`（同步修正 `system_message_for_context` 回放参数）；仅清零 `responses_dynamic_tools` 与 `responses_configuration_updates`，完整守住 `projection.rs:1494` 旧会话 L2 回放契约。独立的 [Chat 发包校验减量](../03-detailed-design/architecture-review.md#chat-request-admission)仍要求与对应的主辅生成配置匹配。
- **`DEF-RT-03`（P1）**：统一空闲/运行中 `SetThinkingLevel` 构包预检（复用冻结前缀并附合成 user 边界防误杀），补齐 Responses 关→开思考的冻结拦截。
- **`DEF-RT-04`（P1）**：`recall.rs:274` 统一改用 `compaction::supports_plan_format` 支持 plan v3 宽限快照召回。
- **`DEF-RT-05`（P1）**：新增 `member_history_compatible_model`，保留团队成员 Run 1 思考往返契约，在 Run 2+/消息唤醒存在纯文本 assistant 历史时自动剥离推理/续接开关。
- **`DEF-RT-06`（P1）**：`ProviderRegistry` 抽离 `resolve_resolved()` 消除 `resolve_with_thinking` 多余默认挡位校验，同时维持 `Arc::ptr_eq` 缓存契约。
- **`DEF-RT-07`（P1）**：团队自动派发候选与 CAS 事务 SQL 及 `member_send_allowed` 全部对齐 `user_stopped || budget_exhausted || needs_review`。
- **`DEF-CORE-01`（P1）**：彻底移除 `session.list.page` 只读查询中的写清扫；修复亚秒级 `remaining_days >= 1` 与 256 队头饿死；迁移至活动工作区后台调度并走 `RuntimeService::lifecycle` 围栏。
- **`DEF-KB-01`（P1）**：`read_session_history` 显式拦截 `dependency.is_remote_ssh()`，防止跨会话写入非法审计永久锁死消费会话。
- **`DEF-KB-02`（P1）**：`kb.merge.candidate.organize.plan` 持久化最小精确恢复结构；`operation_check` 遇截断回执不再伪造返回业务 JSON，改为显式返回 `kb_operation_receipt_truncated` 与实体 ID 供安全重载。
- **`DEF-TOOL-01` / `DEF-TOOL-02`（P1）**：`ssh.exec` 新增 UTF-8 字符边界安全截断 `decode_capped_utf8` 与 64 KiB 包装预算收缩，并将 `ssh_tools::publish` 超限降级提前至 `validate_result()` 之前。

### 已同步修复的 22 项 P2、5 项 P3 与文档门禁
- **门禁与脚本（5 P2 + 2 P3）**：`DEF-GATE-03`（7 处 `SyntaxWarning` 转义 + 编译门禁）、`DEF-GATE-04`（9 处 SQLite 连接关闭 + schema 36 往返用例，0 ResourceWarning）、`DEF-GATE-05`（更新发布包 README）、`DEF-GATE-06`（RC 清单补 3 个 Python 插件文件）、`DEF-GATE-08`（清理死路径 + `Cargo.toml` 补 `crates/plugin-protocol` + 统一 `zeroize = "=1.9.1"`）、`DEF-GATE-09`（`check_docs.py` 纳入 `THIRD_PARTY_NOTICES.md` 与前端验证 README + 修正 `harness_baseline.py` 注释）。
- **Runtime / KB / 工具与预览（12 P2 + 2 P3）**：`DEF-RT-09`（`automation_tick` 单会话错误隔离）、`DEF-RT-10`（`self.remaining()` 纳入 `not_sent` 预算结算）、`DEF-RT-12`（修复忙成员统计前误剔除排除任务）、`DEF-RT-13`（校验技能前置并移除生产路径 `manual_started`）、`DEF-KB-03`（补齐 `require_workspace_active()` + 10 处 SQL 统一 `w.lifecycle != 'active'`）、`DEF-TOOL-03/04`（`inspect_pdf` 有界防炸弹与几何校验、`preflight_zip` 统一 64 KiB 分块与宏/加密拦截）、`DEF-TOOL-05/06/07`（拆分 `trusted_bwrap` 与允许 `/usr` 软链的 `trusted_system_python` 且全禁 `0o6022`、双向拒绝工作区/数据目录重叠、取消 Poppler `23.12.0` 与 LibreOffice 40 位 git `buildid` 精确锁死并补 `available()` 真实探测）、`DEF-TOOL-08`（`Fsetstat & 0o0777` + 非撤权 1s 清理 `.pa-*.tmp`）、`DEF-TOOL-09`（统一 `abort_before_publish` 并修正 `binary_publication.rs:55`）、`DEF-TOOL-11`（免除宿主机 `PATH ..` 误杀 + `BashReceipt` 重试 `EINTR`）。
- **WebUI 审美重构与前端修复（5 P2 + 1 P3）**：完成 Alabaster & Obsidian 零构建双主题纯 CSS 重塑（清零 `styles.css` 全部硬编码冷蓝与 `DEF-UI-09` 深色 KB SVG 不可读），同步修复 `DEF-UI-04`（Harness 失败关闭 CAS）、`DEF-UI-05`（重置双重校验运行参数锁）、`DEF-UI-06`（拆工作区读写能力并消首帧横幅闪烁）、`DEF-UI-08`（无刷新/切工作区登录页闪烁）、`DEF-UI-07`（4 处 `setText` 改用 `status()` 修复技能状态着色）。
- **文档门禁与误报清理**：清理 14 份过期文档、修正 20 处断链与 `THIRD_PARTY_NOTICES.md`，剔除 5 项经核实为误报或过度防御噪音的条目（`deleted` 逻辑回收站可读、`journal_cache_max_bytes` 上限、`PC-002`、`python-deepseek` 重复头名校验、`RpcError deny_unknown_fields`）。

### Wave 2：Runtime 与上下文压缩

#### `[P2] DEF-RT-16` 自动派发跳过原因已能在工作台查看

- **已修复并验证（运行时子项）**：无工具自动派发[在落库前、存储锁外准备模型](../../src/runtime/team_coordinator.rs#L755-L778)，准备期间若目录换版就重新选人；成功冻结的模型在发送时不重新解析旧凭证，仍走[原发送门禁](../../src/runtime/team.rs#L604-L656)。[回环回归](../../tests/unit/runtime/mod.rs#L5281-L5434)验证撤下的候选没有运行记录，已落库的候选在目录换版并清理测试凭证后仍只发送一次，按同一任务、派发和运行结算。
- `414dc5e` 将已脱敏的实际原因、任务 ID 与成员 ID 接入 `team.get.activity`。当前 worker 合计保留 32 条，按原因新增或改变的顺序展示；相同会话、任务、成员的相同原因合并，重启后清空。
- 真实 Firefox 收到 `dispatch_skip` 后重新读取团队，显示成员及 `configuration/unknown_provider`。当时任务仍为 pending，派发、运行、完成及模型请求均为零。真实 Core 回归还核实修正模型选择后才产生首次尝试。本机浏览器结果在 `tmp/ui-smoke-webui-rt16-worker-skip/report.json`。[现有派发用例](../../tests/team_invoke.rs) · [活动面板](../../plugins/webui/static/views/team.mjs)


<a id="def-rt-08"></a>

- **`DEF-RT-08`（P2，`PC-003`）**：四种原生协议的[流内错误](../../src/providers/chat.rs#L506-L538)和 [HTTP 429](../../src/providers/chat.rs#L548-L592)共用额度标记白名单。429 仅以完整且不超过 4 KiB 的 JSON 判定明确额度耗尽；超限、未知或未读完仍按状态重试，既有诊断字段不变，不记录或回显正文。
  - [流内回归](../../tests/unit/runtime/mod.rs#L2308-L2387)与 [HTTP 429 回归](../../tests/unit/runtime/mod.rs#L2389-L2430)核对请求次数、冻结请求和审计脱敏；[四协议与边界用例](../../tests/unit/providers/chat.rs#L1014-L1153)另覆盖分块超限、截断、时限与取消。见[请求与回放契约](../03-detailed-design/m1-contract.md#replay)。

<a id="def-rt-11"></a>

- **`DEF-RT-11`（P2）**：协调器的[自动派发候选](../../src/runtime/team_coordinator.rs#L631-L665)和[定向收件候选](../../src/runtime/team_coordinator.rs#L169-L191)均在释放工作区 `Storage` 锁后查询凭据、构建客户端。自动派发仍按原顺序选首个可用成员，候选失败不产生派发、运行或尝试记录；写入前的模型复查、事务准入与收件绑定不变。[合成凭据回归](../../src/runtime/team_coordinator.rs#L1136-L1244)覆盖两条路径和候选回退，不发送模型请求。不涉及 `DEF-RT-16` 的目录竞态或跳过原因展示，不改变 S-3 的投递与唤醒取舍。

<a id="def-rt-17"></a>

- **`DEF-RT-17`（P2）**：L2 摘要保持原有输入上限、请求额度和冻结回放格式，三个行为均已验收。
  - [摘要推进](../../src/runtime/turn.rs#L1284-L1330)支持从已验证前缀手动扩展或在旧摘要仍有软压力时自动扩展。[回环回归](../../tests/unit/runtime/l2_fallback.rs#L847-L860)验证压力解除后只复用旧摘要。
  - [候选扫描](../../src/runtime/turn.rs#L1221-L1270)遇到视图不兼容时继续检查较早候选，仍传播存储错误。[L1 切换回归](../../tests/unit/runtime/l2_fallback.rs#L862-L999)验证重新摘要并恢复主请求。
  - [请求预算](../../src/runtime/turn.rs#L1098-L1173)使用包含转义的实际请求体和原窗口余量，只在[已有合法边界](../../src/compaction.rs#L887-L1018)中收缩。[初始及递进回归](../../tests/unit/runtime/l2_fallback.rs#L170-L302)验证最大可发送前缀、精确复用和冻结导出；[无合法边界回归](../../tests/unit/runtime/l2_fallback.rs#L110-L168)保持回落或暂停。

<a id="def-rt-18-sse-comment"></a>

- **`DEF-RT-18`（P3，SSE 注释）**：[共享解码器](../../src/providers/sse.rs#L222-L232)只对以 `:` 开头、原本就会被丢弃的注释内容跳过 UTF-8 校验；仍按原行长上限和结束符处理，非注释行仍严格校验。[分片回归](../../tests/unit/providers/sse.rs#L119-L144)覆盖坏编码注释、后续坏数据即时拒绝与注释行超限；[回环回复回归](../../tests/unit/providers/chat.rs#L944-L975)确认遇到坏编码心跳仍交付正文与用量。

<a id="def-rt-18-discovery-cap"></a>

- **`DEF-RT-18`（P3，模型发现条数）**：[页内去重](../../src/providers/discovery.rs#L381-L407)只在遇到额外的唯一模型时按条数标截断；[Anthropic 翻页](../../src/providers/discovery.rs#L341-L361)在满额且上游声明还有后页时标截断，不多发 GET。[单页回归](../../tests/unit/providers/discovery.rs#L1072-L1096)和[分页回归](../../tests/unit/providers/discovery.rs#L921-L944)确认确切的 1024 条、尾端重复项、超额及满额但仍有后页的区别。原有字节、页数与安全边界不变，见[发现限额](../03-detailed-design/provider-notes.md#model-discovery-limits)。

<a id="def-rt-18-question-deadline"></a>

- **`DEF-RT-18`（P3，提问截止）**：[回答](../../src/runtime/questions.rs#L466-L486)取得 Store 锁后只判定一次截止时间；已接受的回答[交付](../../src/runtime/questions.rs#L390-L421)时仍核对活动等待者，不再用时钟推翻之前的判定。[截止前后两侧回归](../../tests/unit/runtime/questions.rs#L217-L338)确认晚于截止提交不持久化答案，截止前已提交的答案仍返回 `effective=true` 并以同一 `answer_id` 交给模型。见[结构化提问契约](../03-detailed-design/sessions.md#questions)。

<a id="def-rt-18-foreground-job-notice"></a>

- **`DEF-RT-18`（P3，前台作业通知）**：[作业结算](../../src/jobs.rs#L702-L734)复用前台回执分支：终态走原前台工具结果时，不再写入 `job_completion` 或额外唤醒会话。[临界交接回归](../../src/jobs.rs#L1321-L1381)确认终态、审计和完整输出仍保留；[Runtime 回环](../../tests/unit/runtime/job_notifications.rs#L6-L80)确认后台交接后仍由完成通知实际唤醒模型，命令不重跑。见[作业契约](../03-detailed-design/sessions.md#jobs)。

<a id="def-rt-18-member-message-effect"></a>

- **`DEF-RT-18`（P3，成员发信审计）**：[成员发信](../../src/runtime/team_tools.rs#L1034-L1038)在准备阶段记录 `effect=unknown`，不把待确认的写入标为 `none`。[回环回归](../../tests/team_tools.rs#L4552-L4695)读取同一调用的持久准备态和 `result/confirmed`，并按同一 ID 确认消息进入只读主请求。发送权限、确定失败的 `none` 和停止唤醒边界不变，见[发信契约](../03-detailed-design/m1-contract.md#team-p2p)。

### Wave 2：KB 与历史授权

<a id="def-kb-04"></a>

- **`DEF-KB-04`（P2）**：历史来源[预检](../../src/history_access/cross_workspace.rs#L198-L214)只验证；[最终准入](../../src/history_access/cross_workspace.rs#L219-L250)复用同一校验，审计确认提交后才登记依赖。既有依赖、撤权检查与跨工作区额度消耗时机不变，见[历史授权契约](../03-detailed-design/sessions.md#history-grants)。
  - [传递授权回归](../../tests/unit/storage/history_access.rs#L135-L147)确认成功前的失败读取不污染会话，撤销未消费来源不阻断后续请求；[临时库回执故障](../../tests/unit/storage/history_access_cross_workspace.rs#L367-L388)确认审计未确认不新增内存依赖，也不退回单次授权。

<a id="def-kb-05"></a>

- **`DEF-KB-05`（P2，`KB-002`）**：`grant.grant` 对 `model_global_kb` [只接受 `scopes=["write"]`](../../src/core.rs#L2253-L2260)，删除无效读授权和它的来源计数分支。原 RPC、能力标识、客户端授权和历史审计格式不变，见[读取](../03-detailed-design/m1-contract.md#kb-model-global-read)和[提案写入](../03-detailed-design/m1-contract.md#kb-model-global-write)契约。
  - [RPC 回归](../../tests/unit/core/kb_model_global.rs#L65-L122)核对拒绝的请求不产生授权或变更记录，仍可授予写入；[隐式读取](../../tests/unit/kb_model_global.rs#L32)和[提案审核](../../tests/unit/kb_model_global_write.rs#L46)回归覆盖读取范围和审计、显式写入与待审语义。现行 [WebUI 回归](../../plugins/webui/tests/frontend/kb-model-grants.test.mjs#L147-L167)已验证隐式读取时不显示读授权，未改 UI。

- **`DEF-KB-07`（P2，`KB-008`）**：三个归档与审核行为已验证，见[接口契约](../03-detailed-design/m1-contract.md#归档合并与导出)。
  - [历史查询回归](../../tests/unit/kb_revision_query.rs#L99)确认归档遵守 `revision_retention`，重复归档不再产生修订。
  - 条目归档与提案创建[共用待审判定](../../src/storage/kb.rs#L2999-L3012)；[双作用域回归](../../tests/unit/kb.rs#L8813)确认有未归档待审提案时返回 `kb_proposal_pending`，条目、提案、审计不变，处理后可归档。
  - [提案审批](../../src/storage/kb.rs#L4196-L4204)区分遗留已归档与缺失目标。[临时库](../../tests/unit/kb.rs#L8929)确认前者返回 `kb_item_archived` 且不写入，仍可拒绝；后者和[已批准回放](../../tests/unit/kb.rs#L8903-L8908)维持原行为。[WebUI 回归](../../plugins/webui/tests/frontend/workspace-team-kb.test.mjs#L688)确认中文提示、拒绝可用且不自动重试。
- **`DEF-KB-08`（P2，`KB-010/011`）**：[条目](../../src/storage/kb.rs#L11991-L12033)和[变更提案](../../src/storage/kb.rs#L12191-L12231)快照透传已有 `archived` 布尔值，保留独立的 `status` 和原有导出范围。[Core 下载回归](../../tests/kb_export.rs#L753)确认同一条目和提案归档前为 `false`、归档后仍在 ZIP 中且为 `true`；[导出契约](../03-detailed-design/m1-contract.md#kb-export)已明确此字段。

<a id="def-kb-09"></a>

- **`DEF-KB-09`（P2）**：旧版 `kb.merge.apply` 在[单元保存点](../../src/storage/kb.rs#L5793-L5864)释放前复用[同一字节配额判定](../../src/storage/kb_quota.rs#L303-L329)。拒绝时回滚本单元的全部写入，同一事务仅记录任务 `partial` 与单元失败码；原文本上限、已提交单元和普通写入的配额规则不变。
  - [临时库回归](../../tests/unit/kb_merge_groups.rs#L478-L536)确认全局目标或工作区来源满额均返回并保存 `kb_storage_quota_exceeded`，目标内容、修订、证据与用量不变，取消并恢复额度后可重新规划应用。继续沿用[合并契约](../03-detailed-design/m1-contract.md#kb-merge)；[S-2 的合并与配额退役](../03-detailed-design/tier3-slimming-plan.md#22-s-2kb-回归轻量双层笔记--fts5--人工审批写入21-表--50-trigger--9-表0-trigger)仍按原计划取舍。

<a id="def-ui-07-retired-kb-help-names"></a>

- **`DEF-UI-07`（P3，已退役 KB 模型工具名）**：仅从[运行时旧帮助参数白名单](../../src/runtime.rs#L2910-L2955)移除 `kb_item_delete`、`kb_global_item_delete`，不再把它们当成可查帮助的名称。继续保留[历史回放身份核验](../../src/runtime.rs#L2668-L2678)所用映射及操作者 `kb.item.delete` RPC；[模型能力边界](../03-detailed-design/m1-contract.md#kb-model-tools)不变。
  - [帮助参数回归](../../tests/unit/runtime/kb_tools.rs#L132-L159)确认未知名称被拒绝、查阅有效 KB 工具帮助和两条历史映射不变。[模型回归](../../tests/unit/runtime/kb_model_delete.rs#L3-L57)仍禁止模型直接删除，[人工 RPC 回归](../../tests/unit/kb_item_delete.rs#L11-L82)仍能删除临时条目并幂等回放。

<a id="def-ui-07-search-score"></a>

- **`DEF-UI-07`（P3，KB 搜索分值）**：[搜索卡片](../../plugins/webui/static/views/kb.mjs#L4543-L4557)最多显示 4 位有效数字，保留负号、零值和小分值；缺值显示 `—`。[点击搜索回归](../../plugins/webui/tests/frontend/kb-confidence.test.mjs#L613-L625)验证只改变显示，不改 Core 分值或结果顺序。容量和合并百分比单独待 `S-2` 取舍。

<a id="def-ui-07-kb-draft-reset-feedback"></a>

- **`DEF-UI-07`（P3，KB 草稿清空提示）**：[证据](../../plugins/webui/static/views/kb.mjs#L836-L839)与[关系](../../plugins/webui/static/views/kb.mjs#L1078-L1083)仍无条件重置，但只在该草稿有未提交编辑时显示清空提示。[条目切换](../../plugins/webui/static/views/kb.mjs#L5130-L5172)保留读前失效、读后重新绑定和实际丢弃的提示，关系图不再显示草稿反馈。
  - [回归](../../plugins/webui/tests/frontend/workspace-team-kb.test.mjs#L3077-L3120)和隔离 Firefox 验证首次打开、已启用但未编辑、删空证据行和修改关系后切换；切换仅读取，不提交提案、不改 active 记录。

<a id="def-ui-07-kb-team-local-time"></a>

- **`DEF-UI-07`（P3，KB 与 Team 时间）**：[条目证据卡](../../plugins/webui/static/views/kb.mjs#L2821-L2825)、[提案证据差异](../../plugins/webui/static/views/kb.mjs#L1028-L1033)和[团队消息注入回执](../../plugins/webui/static/views/team.mjs#L362-L368)复用[既有本地时间格式](../../plugins/webui/static/time.mjs#L6-L15)。只改有效时间的显示，保留缺值和旧值回退、原始证据编辑值及未注入状态。
  - [证据卡和编辑器](../../plugins/webui/tests/frontend/workspace-team-kb.test.mjs#L2789-L2816)、[提案差异](../../plugins/webui/tests/frontend/workspace-team-kb.test.mjs#L2881-L2908)和[消息回执](../../plugins/webui/tests/frontend/team-message-wake.test.mjs#L93-L108)的非 UTC 回归覆盖显示、编辑原值和未注入不显示。修订时间原已本地化，不改待 `S-2` 取舍的合并视图。

### Wave 2：Core 会话与 Workbench

- **`DEF-CORE-02`（P2）**：停止／恢复、生命周期、会话设置、工具核验与自动化结果复用现有状态窗口，含状态的通知同样不带完整输入或运行历史。保留旧 `session.state` 查询及各操作回执字段。[真实 Workbench worker 回归](../../tests/native_workspace_service.rs#L1467)用 12 条共 1,152 KiB 的合法排队输入复现旧停止回执 `-32041`，修复后停止、订阅和归档回读均通过，未开启模型运行。

<a id="def-core-03"></a>

- **`DEF-CORE-03`（P2）**：普通资产与文档 Grant 共用[锁外分块校验](../../src/storage/assets.rs#L395-L526)。首次或文件版本变化时流式验证全件，命中后只读并验证覆盖本页的块。缓存不授予访问权限；临时导出另见 [DEF-CORE-06](#def-core-06)。

<a id="def-core-03-assets"></a>

  - **普通会话资产**：[锁内授权与返回前复查](../../src/core.rs#L3484-L3507)仍保护会话和文档归属。[RPC 回归](../../tests/unit/core/asset_request.rs#L72)覆盖多个不对齐页、原有游标及 EOF、稳定文件只全验一次、缓存不授予新权限、同尺寸损坏拒绝交付。
  - **文档 Grant**：[下载](../../src/core/attachment_grants.rs#L141-L223)锁外读取原件，交付前重查同一授权、两端生命周期及登录。续页通过[既有事件索引](../../src/storage/journal.rs#L1043-L1095)定位审计；在支持文件版本复用且命中时只核对该条记录，日志变化或未命中仍完整验证。保留同登录 `download_id`、首次单次耐久审计和精确消费绑定（[契约](../03-detailed-design/sessions.md#session-document-grants)）。[RPC 回归](../../tests/unit/core/operator_session_controls.rs#L78)重组跨块文件并验证撤权；[日志回归](../../tests/unit/storage/committed_boundary.rs#L529-L576)验证锚点复用、追加后回退和损坏拒绝。

- **`DEF-CORE-04`（P2）**：两层 Workbench [共用输出编码](../../src/workbench_worker.rs#L630)，超过 1 MiB 的回执返回 `-32041`，仅当错误帧装不下原 `id` 时降为 `null`。超限会话通知在原客户端及工作区路由上换成已有的轻量 `session.state` 提示，保留真实的生命周期与修订，不改变队列滞后处理。真实 UDS 回归覆盖[两层回执](../../tests/native_workspace_service.rs#L1549)和[两层通知](../../tests/native_workspace_service.rs#L1596-L1605)超限，同一连接可继续收取事件和读状态；[WebUI 对账用例](../../plugins/webui/tests/frontend/events.test.mjs#L109)确认提示触发读窗而非重连。

- **`DEF-CORE-05`（P2）**：`workbench.sessions.page` 冷读的[分页上界与页面](../../src/storage/session_search.rs#L99-L144)使用同一已提交条件；[真实 UDS 回归](../../tests/native_workspace_service.rs#L1102-L1125)确认首屏后提交的末尾会话只在重查时可见。首次读快照仅将 `SQLITE_READONLY_RECOVERY` 转为既有的打开提示；[WAL 回归](../../tests/native_workspace_service.rs#L1181)确认冷读不会启动 worker 或改写 WAL，正常打开后可读回会话和已提交数据。[侧文件检查](../../src/storage/open.rs#L1351-L1358)不再重复读取元数据，保留普通文件、单链接和私有权限检查；[冷读回归](../../tests/unit/storage/tests.rs#L3373-L3441)覆盖写端正常关闭移除侧文件、拒绝目录及多链接文件。

<a id="def-core-06"></a>

- **`DEF-CORE-06` 会话导出构建（P2）**：[操作号检查与一致性快照](../../src/exports.rs#L1173-L1214)复用一次经验证的日志；元数据和状态仍在同一锁窗读取，构建则在锁外读取同工作区的内容寻址依赖。缺失或损坏的必需依赖仍拒绝，取消与发布前独立耐久审计不变。[并发回归](../../tests/unit/exports/tests.rs#L282-L381)实测构建前仅一次物理扫描、持锁追加方不阻塞必需资产读取；验过的 ZIP 包含原件，不包含快照截止点后的追加。

<a id="def-core-06-download"></a>

- **`DEF-CORE-06` 临时导出下载（P2）**：会话与 KB [共用缓存](../../src/exports.rs#L308-L405)，写入时生成内存分块摘要；下载核对私有文件身份、长度和版本，只读取并校验本页所需的块。作用域、过期、审计和响应不变。[会话回归](../../tests/unit/exports/tests.rs#L835)覆盖跨块字节、EOF、离线校验与同尺寸变化拒绝；[KB RPC 回归](../../tests/kb_export.rs#L814)覆盖分页、作用域与主体。

- **`DEF-CORE-07`（P3，通用 Host 回退）**：[通用 Host 写出](../../src/host.rs#L885-L906)复用 `DEF-CORE-04` 的[协议回退编码](../../crates/plugin-protocol/src/lib.rs#L115-L132)。超限回执返回 `-32041`；仅当错误帧放不下原 `id` 时置为 `null`。[内存管道回归](../../tests/unit/host.rs#L902)确认错误帧可在原有上限下解码、超限通知照旧跳过，下一条正常回执仍可读。

<a id="def-core-07-recent-events"></a>

- **`DEF-CORE-07`（P3，近期事件缓存）**：[替换与淘汰](../../src/storage/journal.rs#L224-L247)均扣减条目入缓存时计入的编码字节，淘汰不再重新序列化。条数与字节上限不变，未命中仍走原有日志验证。[临时存储回归](../../tests/unit/storage/committed_boundary.rs#L493-L525)重复记入同一已提交事件，两条仍在预算内的事件都保留，字节不累加，读取另一条无需扫描日志。

<a id="def-core-07-retirement-schema"></a>

- **`DEF-CORE-07`（P3，退役版本提示）**：[预检](../../src/storage/session_retention.rs#L107-L111)与[单会话退役](../../src/storage/session_retirement.rs#L665-L674)的拒绝提示使用原校验的 `DATABASE_SCHEMA_VERSION`，不再写死上限 24。[临时存储回归](../../tests/unit/storage/session_retirement.rs#L652-L688)确认低版本仍拒绝，两条提示均说明实际支持范围与不执行迁移，数据库和会话日志字节不变。[原有边界回归](../../tests/unit/storage/session_retirement.rs#L691-L747)覆盖 schema 22 只读预览与 schema 23 的退役支持。

### Wave 2：原生文件与文档工具

<a id="def-tool-10"></a>

- **`DEF-TOOL-10`（P2）**：[文件与文档路径解析](../../src/tools/backend.rs#L846-L876)和[目录扫描准入](../../src/tools/backend/files.rs#L233-L253)共用[有效保护快照](../../src/tools/backend/protection.rs#L163-L185)。保留原引用及登记目标，锁外解析当前凭据引用；`file.list`、`file.glob`、`file.search` 各自在一次扫描内复用快照，不逐条重新解析。原有句柄核验、工作区边界和 OS 沙箱不变。
  - [临时工作区回归](../../tests/unit/tools/tests.rs#L273-L324)确认引用变更后拒绝已准备的文件读取和文档预检，查询仅返回普通文件，不读取受保护内容。[目录准入回归](../../tests/unit/tools/tests.rs#L326-L355)确认受保护的扫描起点不会被枚举。

<a id="def-tool-11-reservation-pairs"></a>

- **`DEF-TOOL-11`（P3，凭据预留路径对）**：[私有 worker 预留帧](../../src/workbench_worker/credential_frame.rs#L33-L92)保留相同的字节格式和限额，内部直接解码为原引用与登记目标的路径对。[Provider 校验](../../src/provider_settings.rs#L199-L235)和 [ToolHost 登记](../../src/tools/backend/protection.rs#L206-L220)借用对切片，不再打平后切块；原排序去重、[有效保护快照](#def-tool-10)及拒绝边界不变。
  - [帧回归](../../src/workbench_worker/credential_frame.rs#L98-L148)核验原字节、非 UTF-8 路径与后续 RPC 不被吞读；[本地 worker 回归](../../tests/native_workspace_service.rs#L240-L432)确认允许已预留引用，拒绝迟到引用，并保护原引用和登记目标两侧。

<a id="def-tool-11-skill-name"></a>

- **`DEF-TOOL-11`（P3，技能名边界）**：[共用名称校验](../../src/skills.rs#L455-L461)拒绝恰好为 `.` 或 `..` 的技能名，选择器与禁用 ID 使用同一规则。来源别名、目录扫描及资源边界不变；[配置注释](../../src/skills.rs#L32-L35)说明额外技能根要求绝对路径以及启动配置的相对路径锚定。
  - [临时目录回归](../../tests/unit/skills.rs#L68-L92)确认这两个名称在裸名、限定名和禁用 ID 中均被拒绝，`release.notes` 仍能加载并读取。详见[本地 Skills](../03-detailed-design/workspace-tools.md#skills)。

### Wave 2：本地命令隔离

<a id="def-tool-11-sandbox-probe"></a>

- **`DEF-TOOL-11`（P3，沙箱探测）**：[按范围探测](../../src/tools/backend/workspace_sandbox/linux.rs#L191-L237)复用实际 Bash 启动回执，隔离 Bash 验证 `--ro-bind-data`，只读视图另验 `--ro-bind-fd`；非 Bash 不依赖回执。[预检](../../src/tools/backend/workspace_sandbox/linux.rs#L240-L294)只缓存成功，本次失败仍拒绝，后续可重探；固定启动器、期限与回收不变。详见[本地命令隔离](../03-detailed-design/workspace-tools.md#workspace-command-sandbox)。
  - [探测回归](../../src/tools/backend/workspace_sandbox/linux.rs#L313-L370)覆盖挂载选项分离、启动失败、非零退出与无回执后重新探测，以及成功后复用结果。[批执行回归](../../tests/unit/tools/bash_sandbox.rs#L151-L192)覆盖隔离不可用时拒绝只读和可写 Bash。

### Wave 2：SSH 诊断

<a id="def-tool-11-ssh-exec-logging"></a>

- **`DEF-TOOL-11`（P3，SSH Exec 诊断）**：[SSH 启动参数](../../src/tools/backend/ssh_readonly.rs#L373-L425)仅对 `ssh.exec` 使用 `LogLevel=ERROR`，错误仍经原有有界 `stderr` 返回。SFTP 保持 `QUIET`；授权、主机密钥核验和结果契约不变。
  - [本地 Exec 夹具](../../tests/unit/tools/ssh_readonly.rs#L408-L445)核验只传错误日志级别且错误诊断和退出码进入结果；[SFTP 夹具](../../tests/unit/tools/ssh_readonly.rs#L314-L406)继续核验静默级别与固定参数。未连接真实 SSH 目标。

### Wave 2：WebUI 登录

<a id="def-ui-01"></a>

- **`DEF-UI-01` 反代来源子项（P2）**：单工作区和 Workbench [共用限速来源解析](../../plugins/webui/src/transport.rs#L671-L703)。默认按实际 TCP 对端；显式信任代理后，按可信代理链确认的客户端分别计数，成功只清除本来源记录。依赖与边界见[反代部署说明](../04-plugin-api/api-transports-20261031.md#webui-trusted-proxies)。
  - [单工作区 HTTP 回归](../../plugins/webui/tests/http.rs#L531-L581)与 [Workbench 回归](../../plugins/webui/tests/workbench_host.rs#L910-L957)确认同代理下另一来源能登录、原来源仍返回 429；Workbench 关闭信任时仍按 TCP 对端共享限速。[来源解析回归](../../plugins/webui/tests/unit/mod.rs#L61-L98)确认未知对端、冲突或无效转发头不能改变限速键。

<a id="def-ui-01-capacity"></a>

- **`DEF-UI-01` 满表保护子项（P2）**：两个登录入口的[共用限速器](../../plugins/webui/src/login_limiter.rs#L54-L83)先清除过期项，满表只替换未锁定的最早记录。全部锁定时，新来源在 Token 校验前收到原有的 429，`Retry-After` 按最早到期窗口计算。窗口、并发预留和成功清零不变，见[登录契约](../04-plugin-api/api-transports-20261031.md#implementation-differences)。
  - [容量回归](../../plugins/webui/tests/unit/mod.rs#L241-L275)覆盖在混合状态下保留旧锁、全锁定时拒绝新来源和窗口到期后恢复；[HTTP 回归](../../plugins/webui/tests/http.rs#L545-L558)确认原有 429 与重试提示不回显 Token。

### Wave 2：WebUI 窗口边界

<a id="def-ui-07-coop"></a>

- **`DEF-UI-07`（P3，同源窗口边界）**：单工作区和 Workbench 的[共用响应中间件](../../plugins/webui/src/transport.rs#L733-L758)设置 `Cross-Origin-Opener-Policy: same-origin`，切断跨源 opener 关系。CSP、同源 Token 登录及页内预览不变，[外链](../../plugins/webui/static/renderers/safe.mjs#L120)仍使用 `noopener noreferrer`。
  - [单工作区 HTTP 回归](../../plugins/webui/tests/http.rs#L262-L273)和 [Workbench 回归](../../plugins/webui/tests/workbench_host.rs#L368-L412)覆盖页面响应头和各自登录路径。隔离 Firefox 从另一回环来源打开单工作区 WebUI，确认 opener 被断开、仍能登录且刷新不丢会话。

### Wave 2：WebUI 设置

<a id="def-ui-07-clean-settings"></a>

- **`DEF-UI-07`（P3，未改草稿禁保存）**：[设置中心](../../plugins/webui/static/views/settings.mjs#L1056-L1074)按可提交改动启停保存。改回已读值、保存并回读后重新禁用；锁定的运行参数草稿不会让其他无修改的 Harness 页签可保存。凭据变更、明确的持久设置修复、重新读取和恢复启动配置仍可操作，RPC 不变。
  - [设置中心回归](../../plugins/webui/tests/frontend/settings-center.test.mjs#L127-L157)和[隔离 Firefox 旅程](../../scripts/browser_smoke_settings_loading.py#L26-L79)验证真实编辑、撤回及仅一次实际保存；重新读取显示已持久化的值。

<a id="def-ui-07-unused-workspace-asset"></a>

- **`DEF-UI-07`（P3，无消费者的旧工作区设置模块）**：从 WebUI 移除未被引用的旧目录编辑器及其嵌入；[HTTP 回归](../../plugins/webui/tests/http.rs#L382-L400)确认旧静态网址返回 `404`。嵌入净减 10,159 字节，启动依赖不变；隔离 Firefox 仍可读到当前工作区目录并刷新管理状态，不请求旧模块。
  - 保留[旧独立 Core 配置 RPC](../02-system-specification/requirements-reference.md#api-workspace)；[临时 Core 回归](../../tests/m2_harness_settings.rs#L1166)仍验证保存和恢复只在重启后生效。[设置中心回归](../../plugins/webui/tests/frontend/settings-center.test.mjs#L643-L651)仍确认仅声明旧能力时不会露出可写设置。

### Wave 2：WebUI 实时连接

<a id="def-ui-02"></a>

- **`DEF-UI-02`（P2）**：单工作区与 Workbench 共用 [WebSocket 循环](../../plugins/webui/src/transport.rs#L1071-L1157)，保持鉴权、真正断线、会话失效和停机的关闭规则。
  - **请求级错误与满载**：按原 ID 返回净化后的 JSON-RPC 错误，有效通知不回包；每连接仍最多 16 个在途请求帧，超限帧不转发。[单请求回归](../../plugins/webui/tests/workbench_host.rs#L567)与[满载回归](../../plugins/webui/tests/workbench_host.rs#L638)验证其他请求和事件不丢连接。
  - **广播滞后**：[原生回归](../../plugins/webui/tests/workbench_host.rs#L714)验证窗口保留 256 条，客户端先收到 `events.lagged`（`params.skipped` 为跳过条数），再收保留的事件。[浏览器对账](../../plugins/webui/static/events.mjs#L367-L372)按当前工作区和会话重读持久状态，不重连、不用通知推进游标。
  - **批总超时**：两种接入的 HTTP/WS [桥接等待](../../plugins/webui/src/transport.rs#L952-L976)保留逐项预算相加，批次封顶 300 秒，单项预算不变。[暂停时钟回归](../../plugins/webui/tests/unit/mod.rs#L748)验证原批只转发一次、超时后可读回；超时不取消 Core 执行或回滚写入。批次[不承诺事务](../02-system-specification/spec-20261031.md#fr-sys-13)，写请求超时应先核对再决定是否重试。
  - **退出清理**：保留已有待处理 RPC 清理。Workbench [订阅](../../plugins/webui/src/workbench_bridge.rs#L18-L44)在最后一个 WebUI 监听退出时移除本地通道，订阅被拒绝也会清理，不再等下次订阅扫表。[配对 socket 回归](../../plugins/webui/src/workbench_bridge.rs#L308)验证空通道释放；[原生多标签回归](../../plugins/webui/tests/workbench_host.rs#L480-L523)验证同工作区的其他标签仍收事件、HTTP 登录保持。Core 私有连接与上游订阅仍按登录管理，不随单个 WebSocket 退出。

<a id="def-ui-07-submit-timeout"></a>

- **`DEF-UI-07`（P3，发送超时横幅）**：[对账](../../plugins/webui/static/actions.mjs#L381-L392)读到同一 `input_operation_id` 的持久用户消息后，只清除该发送留下的超时横幅；[记录先到](../../plugins/webui/static/actions.mjs#L129-L135)也不会被迟到的超时提示覆盖。其他操作的错误与附件发送的核对规则不变。
  - [回归](../../plugins/webui/tests/frontend/operation-feedback.test.mjs#L52-L99)覆盖两种抵达顺序、同内容但不同操作标识的消息、文案相同的其他超时，以及已确认后另一操作报错的情况。隔离 Firefox 丢弃一次成功入队的回执，恢复后持久消息仅出现一条，原草稿和旧横幅清除，未重复提交。

### Wave 2：WebUI 消息渲染

<a id="def-ui-07-loose-ordered-list"></a>

- **`DEF-UI-07`（P3，松散有序列表）**：[列表栈](../../plugins/webui/static/renderers/safe.mjs#L224-L243)记住各层下一个显示编号；空行后的连续编号复用同一列表，显式跳号仍开始新列表。[回归](../../plugins/webui/tests/frontend/markdown-fences.test.mjs#L138-L163)覆盖嵌套、围栏归属和原有重启行为。原文、纯 DOM 渲染和预算不变。

<a id="def-ui-07-tab-fence"></a>

- **`DEF-UI-07`（P3，Tab 缩进围栏）**：[缩进扫描和围栏](../../plugins/webui/static/renderers/safe.mjs#L146-L174)统一按四列 Tab 停靠位判断归属；只剥离结构缩进，保留未被剥离的 Tab，消息原文不变。[回归](../../plugins/webui/tests/frontend/markdown-fences.test.mjs#L73-L109)覆盖混合缩进、嵌套、标记后 Tab、不吞后续项和根层边界。隔离 Firefox 重载持久回复后结构和代码文本保持一致；纯 DOM、节点预算与 CSP 不变。

### Wave 2：WebUI 首屏

<a id="def-ui-03"></a>

- **`DEF-UI-03`（P2，`WEBUI-004`）**：团队、资料库和设置中心低频视图均改为首次可见时原生导入。下列数字为各阶段同场景的独立前后对照；不改变 [WebUI 指南](../03-detailed-design/webui-aesthetic-plan.md)约定的主题顺序、CSP 和资产白名单，不添加构建链。
  - **团队**：[团队面板](../../plugins/webui/static/app.mjs#L487-L501)首次可见才原生导入视图与观察模块。[隔离 Firefox 回归](../../scripts/browser_smoke_team_loading.py)同口径下，打开团队前同源静态资源请求从 73 降到 71，解码后少 65,962 字节；首次和再次打开均读取当前会话，不重复下载。主题顺序、CSP 与资产白名单不变。
  - **资料库**：[设置中心](../../plugins/webui/static/views/settings.mjs#L968-L996)仅在打开资料库标签或从工作区进入合并选项时载入视图。[隔离 Firefox 回归](../../scripts/browser_smoke_kb_loading.py)同口径下，打开资料库前同源静态资源请求从 71 降到 54，解码后少 533,914 字节；16 个资料库视图模块首开前均不下载，再次打开不重复请求。首次进入合并可读取工作区资料，返回仍可直接归档，未提交的草稿保留；[前端回归](../../plugins/webui/tests/frontend/settings-center.test.mjs)还覆盖了加载中关闭及后台授权回读和撤销。
  - **设置中心**：[运行参数、提示词、工具、系统和接入插件配置](../../plugins/webui/static/views/settings.mjs#L2561-L2600)首次进入任一相关页时载入共享模块；实时插件状态仅在进入接入插件页时载入。默认服务商、通用设置、设置菜单与工作区生命周期保持同步可用。[隔离 Firefox 回归](../../scripts/browser_smoke_settings_loading.py)的冷启动同源静态请求从 54 降到 51，解码后少 107,847 字节；运行参数首次进入仍锁定，切页保留草稿，显式保存使用已读版本且可重新读取。首次打开插件可读配置和实时状态，不写入、不重启；重开不重复下载。

### Wave 2：验证入口补齐

- `DEF-GATE-09` 已在 `8ae0fdf` 收口。两个已退役的模型删除资料库冒烟模块仅由各自的重复测试导入，已一并移除。两条公开命令对旧环境开关的启动前拒绝仍由同一个参数化用例覆盖，产品对删除工具的授权继续由现有 Core 用例验证。

- **`DEF-GATE-07`（P2）**：`unit` 现覆盖 WebUI 静态渲染和零额外依赖的 DeepSeek 插件单测。文档与 Office 插件使用独立的 `optional-docs` / `optional-office` 档。已验证调度规则及缺少前置条件时的失败行为；`optional-docs` 已在 Linux x86_64 / Python 3.13.5 的锁定依赖环境通过 50 项单测，[Core 沙箱内的 PDF 选页、旋转与回读](../../tests/unit/tools/documents.rs#L862-L953)也已通过。Office **待测**（需 LibreOffice 捆绑包和测试夹具）。见[分层验证命令](../03-detailed-design/development.md#checks)。
