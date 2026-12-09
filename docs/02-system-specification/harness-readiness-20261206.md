# Progressive Agent 开发完成度与可用性核查

**Linux x86_64 的个人编码主线已经可用，适合由操作者审阅修改、批准操作并核对项目测试。** 核查基于 `9700x_vm:/home/lanyan/gitcode/progressive_agent` 的 `devel-cxy-scripts` 分支，初次核查为 2026-12-06，rc.2 整批验收及存储与性能复核为 2026-12-07。单文件和跨文件任务均穿过实际 Core、WebUI、文件工具与原项目测试。模型回复使用回环服务。真实模型在操作者项目上的交付质量、返工和费用由实际使用判断。

Linux 工作台、单 Agent 首期选定的 20 项和主会话资料库均已交付。计划、任务、审批、文件与命令、停止与恢复可以在同一个项目里一起使用。A 授权的一项工具文本可由 B 的指定主会话连续读取 27 页，第一页后可撤回剩余页。当前缺陷台账的 P0、P1 均为零，仍开放的 P2 是长会话的内存增长和响应。团队扩权与下一平台的范围在目标板单列。[选定的日常功能](../01-functional-requirements/todo.md#workspace-workbench) · [尚有实现缺口的功能](../01-functional-requirements/todo.md#next) · [缺陷台账](../01-functional-requirements/defects.md)

### 2026-12-07 rc.2 最终整批验收

当前最终候选是 Linux x86_64 musl 归档 `release-v0.2.0-rc.2-progressive_agent-x86_64-unknown-linux-musl.tar.gz`，位于 `tmp/musl-release-8dbb3b5/`，SHA-256 `5a3f4337d19a0238f4b6f71387f36a19b3ac136c5faeb8f0e7a90928eaa81ec1`。归档清单记录产品 HEAD `8dbb3b5`、`dirty=false`、目标 `x86_64-unknown-linux-musl`、版本 `v0.2.0-rc.2`。

整批结果：`cargo fmt` 与严格 Clippy 退出码均为 0；全量 `cargo test --locked --workspace --all-targets --no-fail-fast` 执行 33/33 个目标，2,896 项通过、0 失败、17 项忽略，耗时约 818 秒。归档上的四协议回环验收通过，8 个会话重启恢复；两项固定编码任务 2/2 通过；默认 Firefox 旅程 539 项检查、99 张非空截图、页面脚本错误 0；跨区专项 12 项检查通过，once/ten_minutes/active 各读 2 页，deny 0 页。原始收据在 `tmp/final-rust-20261207/`、`tmp/final-release-8dbb3b5/`、`tmp/harness-baseline-rc2/`、`tmp/final-firefox-8dbb3b5/`，逐项索引见 `tmp/final-release-8dbb3b5/handoff-checks.json`。

Rust 收据记录的仓库 HEAD 是 `71481bf`，但工作树只改了 `src/runtime/tool_loop.rs`、`tests/unit/images.rs`、`tests/unit/runtime/skills.rs` 三处；这同一工作树随后提交为 `3935ae4`（图片测试更新）和 `8dbb3b5`（Skills 边界修复）。所以收据里的 `head` 不是归档 head，归档及四协议报告以 `8dbb3b5` 为准，不能把两者混为一个提交。

旧候选 `2fd8754`/`v0.2.0-rc.1` 的全量 Rust 首轮仅覆盖 7/33 个目标：2,619 项通过、2 项失败、13 项忽略，随后 26 个目标因 fail-fast 跳过。失败是过期图片路径测试和 extra skill root 被普通 `file.read` 绕过。修复前它不能作为最终全量通过版本。旧包的成功收据仍在：归档 `tmp/musl-release-2fd8754/`、四协议 `tmp/final-acceptance-2fd8754/rc-run2-report.json`、编码 `tmp/final-acceptance-2fd8754/coding-run3-report.json` 与 `tmp/harness-baseline-r1/report.json`、Firefox/跨区 `tmp/final-firefox-2fd8754/`，首轮 Rust 失败日志 `tmp/final-rust-2fd8754/`。`rc-run1` 因 Core 启动失败退出 1，不是四协议结果。

### 2026-12-07 rc.1 迁移时的版本（历史，不含修复）

旧候选产品源码 `2fd8754` 已生成静态 Linux RC。主会话支持依完整路径读外部普通文件，跨区会话正文可由操作者选单次或十分钟。两种授权已通过双工作区的开发构建 Firefox 旅程。该 RC 已过格式、严格 Clippy 和跨平台脚本检查。四协议、两项编码和默认 Firefox 后来在旧包上通过（编码成功收据在 `tmp/final-acceptance-2fd8754/coding-run3-report.json` 与 `tmp/harness-baseline-r1/report.json`，均记录仓库 head `71481bf`；该提交在 `2fd` 上只多文档，产品代码相同），但全量 Rust 首轮失败，且不含 `3935ae4`、`8dbb3b5` 修复；下面保存该时点的历史判断，不代表 rc.2。当前包、收据及恢复命令见 `tmp/progressive-agent-handoff.md` 和 `tmp/final-release-8dbb3b5/handoff-checks.json`。

<a id="current-linux-batch"></a>

以下“本轮 Linux 交付”“这批功能能完成什么”“本批的功能增长与删减”和“批量验收”保存 `b78ae0a`、`4e0c65f` 等此前基线的历史证据，不是 rc.2 的新增验收；rc.2 的结论只看上一节。

## 本轮 Linux 交付

开发分支交付的 Linux x86_64 静态包基于 `b78ae0a`，归档大小 22,835,434 字节，SHA-256 为 `9695bfaf47d7fe5b7f32f35ba5bb161aee4aeb3b3be6b9f3ea87a9c1d7f16bfc`。解压后的 Core、WebUI 通过四协议回环验收和两项编码任务。完整 Firefox 工作台通过 539 项检查，保存 99 张截图，页面 JavaScript 错误为零。发布包与验收收据见 `tmp/musl-release-b78ae0a/`，浏览器原始记录见 `tmp/ui-smoke-webui-personal-final-98xnv5dy-default-release/`。

Linux 整批 Rust 回归在 33 个目标通过 2,894 项，17 项依赖可选环境或按项目设置跳过。格式检查和严格 Clippy 通过。前端 1,536 项和 Python 脚本 544 项通过。Linux、Windows 分别用正常入口跑通 portable 和 browser 两个脚本配置。Windows 验证范围为配套脚本。上述默认回归另有已装依赖和完全无文档插件两种实际工作流证据。

| 操作者可做的事 | 正常工作流的验证 |
| --- | --- |
| 在干净安装里打开文档 | 只有 Core 和 WebUI 的独立包，从新会话发送真实 PDF 后在 Firefox 一键下载。下载文件与上传原件的 1,040 字节完全一致，全程没有调用预览或安装程序。另一组公开 RPC 逐种收下并取回 PDF、DOCX、XLSX、PPTX。`tmp/ui-smoke-webui-bare-document-g47gjadu/report.json`、`tmp/document-original-0nvg71ei/originals-rpc.json` |
| 在 WebUI 内翻页 | 在 Linux 上使用 Debian LibreOffice 26.8.3.1、Poppler 与独立 WebUI，从两工作区的真实原件生成七张 PNG，实际翻过 PDF 和 XLSX 的第二页。待处理的上传 DOCX 在查看后仍未被模型消费。另一工作区不能借用该定位。纯 Core 只提供来源和原件。`tmp/office-debian-followup-ek9fwzdj/VIEWER-E2E.md` |
| 看懂成员任务和用量 | 成员运行可见准备至回执的时间、已报 token、成对的缓存命中和输入数。费用界面显示有价小计及覆盖，数据不足时有明确标记。真实回环及 Firefox 分别验证有值、已报零和缺报。`tmp/personal-web-final-98xnv5dy/RESULTS.json`。[分工操作图](../03-detailed-design/team-observation.md#team-workflow) |
| 用模型修项目并验证 | 本地固定响应模型实际运行项目原测试、读到失败断言、读取当前源文件、做最小编辑，再执行同一测试并读到成功。测试文件字节不变，跨文件修改另有独立任务。`tmp/personal-edit-test-4q271epd/revised-two-tasks.json` |

同一静态包从已有 404 轮的工作区恢复，再完成 16 轮真实文件读取。Core 末点空闲 RSS 为 50.9 MiB，进程高水位为 235.7 MiB。每轮仍花约 8.67 秒、逻辑读 2.14 GiB，RT-19 继续跟踪这一负担。[活动峰值、空闲与响应](harness-memory-and-latency.md#musl-long-session)

从上一轮基线 `9396e7b` 到交付包 `b78ae0a`，90 个文件合计新增 1,653 行、删除 3,659 行，净减 2,006 行。统计使用 `git diff --find-renames --shortstat`，覆盖该阶段的代码、脚本和文档。此前多个阶段累计的分支规模另见下文。

普通文件写入保留版本冲突检查、同步落盘及发布文件身份核对，取消每次写完再将完整文件读入内存。删除三个只有测试调用的团队辅助函数、未用的模拟工作区和重复检查源码写法的断言。多次预览期间的并发、取消与展示子进程由 WebUI 管理。Core 的旧渲染调度，以及上传前启动 Python 通读整份文档的私有操作，均已移除。

## 这批功能能完成什么

| 用户操作 | 已经走通的路径 | 直接证据 |
| --- | --- | --- |
| 在工作区修改并验证代码 | 解压 `b78ae0a` 的 Linux 静态包，用回环模型实际完成单文件修复和跨文件修改。单文件任务先运行原项目测试，读到失败后修改源文件并重跑同一测试。两个任务合计 1.784 秒。四种模型协议均收到工具结果，重启恢复八个会话，回放未增加网络请求 | `tmp/musl-release-b78ae0a/coding-report.json`、`tmp/musl-release-b78ae0a/rc-acceptance.json` |
| 选择模型、调用工具、审批和恢复 | 支持 DeepSeek、OpenAI Chat、Responses 和 Anthropic Messages 的会话配置与协议。本地回环验证了工具、批准与拒绝、停止、断线重连和重放。在自有项目比较各服务商的实际质量、时延与费用由操作者完成 | [功能需求](../01-functional-requirements/harness-functional-requirements.md) · [协议与真实验收](../01-functional-requirements/todo.md#real-acceptance-readiness) |
| 查看会话用了多少磁盘 | 在会话管理中展开或刷新，分别查看日志、附件与工具成果、直接运行资产和估算合计。正式包在真实 404 轮来源上用 280 毫秒返回 295.81 MiB。其中日志 73.46 MiB，直接运行资产 222.35 MiB。扫描中在同一 worker 新建会话用时 18 毫秒。Firefox 的 A、B 两会话分别显示 128,402 和 253,541 字节对应的 MiB 档，图片重复提交只计一次 | [统计口径](../03-detailed-design/sessions.md#disk-usage) · `tmp/personal-linux-followup-dxv1lzsn/public-404.json`、`tmp/musl-release-8367419/disk-usage-report.json` |
| 多工作区组织资料 | 空工作台能授权并新建全局分类，A 和 B 能读同一记录。由 A 向宿主发布的条目可从 B 读取，A 的私有资料仍归 A。已有旧库可先在两个冷备副本核对 ID、检索、名称冲突及再次迁移的结果 | `tmp/linux-completion-8975w3_2/kb-workbench-browser-pair.log`、`tmp/linux-completion-8975w3_2/migration-verified.json`、`tmp/host-kb-share-3d49c40n/` |
| 在两个工作区之间交接原件 | 独立 worker 之间，操作者可把 PNG、真实工具文本及 DOCX、XLSX、PPTX、PDF 原件逐个交给指定接收会话。六项下载的字节与来源一致。另在一次授权内，B 的主模型连续读完 A 选中的 108,016 字节工具文本，共 27 页。中途撤销阻止下一页及之后的回放重建。同区主模型可从源文档读取正文，取所选 PNG/JPEG 的实际像素。后续普通回合只保留读过哪件的记录 | `tmp/linux-completion-8975w3_2/cross-six-4e0c65f.log`、`tmp/h07-main-model-sgew/public.json`、`tmp/h07-main-model-sgew/document-public.json` |
| 继续一个长任务 | 同条件 306 个真实工具回合的末点空闲 RSS 为 1,226 → 388 MiB，峰值为 1,311 → 395 MiB，全程回合中位为 1.617 → 1.670 秒。第 118～306 轮仍增加约 1.36 MiB/轮。在约 45 MiB 历史上来回打开两张已读聊天卡，每次从约 48 MB、1.7 秒降为约 25 KB、3～4 毫秒 | [内存与响应实测](harness-memory-and-latency.md#serialized-runtime-store) · [聊天卡实测](harness-memory-and-latency.md#switch-transcript-cards) |
| 跨多轮摘要继续工作、核对较早的原文 | 旧上限后的同一会话继续完成 32 个文件工具回合，正常回合中位 1.05 秒。另一份会话重启后继续使用第二代检查点。检查点两侧的原文逐字节匹配，导出离线重建 29/29 份请求 | [多代续接与原文实测](harness-memory-and-latency.md#rolling-checkpoints) |
| 保持任务连续、诊断失败 | 人工输入抢占自动目标轮次时退回预算，后续请求也移除该次自动提示。归档会话在列表和详情展示同一保留期限。个人计划、默认会话黑板和显式轻量委派仍可使用，成员失败可从父会话定位到具体步骤 | [目标与缺陷](../01-functional-requirements/defects.md) · [成员诊断与用量](../03-detailed-design/team-observation.md#failure-and-usage) |

上一批 `8367419` 的 Linux x86_64 musl 静态候选包在虚拟机 `tmp/musl-release-8367419/`，归档 SHA-256 为 `69116f5560ba38dac8fcb96705c9607de2001add69868812a32506b8633018f6`。解压后运行 `./progressive-agent --config config/example.toml`。实际包已验收单文件和跨文件修改、四种协议、八会话重启和存储统计。报告在同目录。未使用真实供应商账号。

最终静态包在正式 Firefox 完成 539 项检查，99 张截图均落盘，页面脚本错误为零。普通两工作区在展开前没有统计调用，展开与刷新各发一次。跨区六种原件专项通过 64 项，含同一次授权内读完 27 页和中途撤销的行为。同一产品提交的 Rust 全工作区共 2,903 项通过、22 项标记忽略，格式检查和 Clippy 通过。Linux Python 共有 544 项通过。原生 Windows 从同一提交运行 `portable` 和 `browser` 两档，6 步通过，308 项浏览器脚本用例中 11 项依赖 Linux 环境。发布命令的参数、归档校验和费用核对已纳入跨平台 Python 档。完整 Linux 主机门禁涉及 Unix 账号、私有文件权限、进程和备份锁，随 Linux 构建验收。[本机验证入口](../../scripts/verify_local.py)

此前 `6fcdbb4` 的 GNU 构建通过 Rust 2,902 项（22 项标记忽略）、Clippy、格式检查与正式 Firefox 539 项检查，99 张截图均落盘，页面错误为零。两工作区原件与模型授权专项通过 64 项，Linux Python 546 项通过。Windows x64 也从同一验收脚本版本运行两个跨平台档位，6 步通过，其中浏览器脚本 308 项、11 项 Linux 专属跳过。完整浏览器首次复跑在含 `disk-mq9s725h` 的临时路径误认出密钥前缀，已修复验收脚本的词边界并在同样的路径复跑通过。收据在 `tmp/ui-smoke-webui-disk-mq9s725h-f/report.json` 和 `tmp/active-core-window-mq9s725h/final-checks.json`。

## 本批的功能增长与删减

截至 `4e0c65f`，开发分支与 `main` 的共同起点是 `63175e0`，开发分支独有 514 个提交。按 `git diff --no-renames --numstat` 将路径互斥归类。表中“本批”从 `728105a` 起，源码中的内联测试计入实现，迁移和离线备份计入运维。

| 相对范围 | 产品、前端、构建与运维 | 测试与验收 | 文档 | 总净增 |
| --- | ---: | ---: | ---: | ---: |
| `main...4e0c65f` | +14,653 / −5,609 | +35,028 / −12,163 | +2,979 / −321 | 34,567 行 |
| `728105a...4e0c65f` | +5,405 / −1,026 | +1,506 / −438 | +255 / −75 | 5,627 行 |

全分支的测试与验收净增 22,865 行，占总净增 66.1%。本批测试与验收净增 1,068 行，占 19.0%。目前增量最大的三个测试文件中，浏览器夹具曾重复检查问题卡源代码里的 18 段文案或语句，已删除这一整组 25 行。真实 Firefox 仍覆盖提问、双击、刷新、超时、停止和 438 像素窄屏。另两组主要覆盖团队任务归还与独立 Core 的冷恢复，直接断言运行或持久化结果，予以保留。原始路径统计为 `tmp/linux-completion-8975w3_2/change-size-4e0c65f.json`。

删除了只供断言调用的前端导出和未用字段表，并将五份成员控制的重复判定合并。旧数据库降版夹具复用同一份表和索引清理，修复了版本升级后出现的真实验收错误。Firefox 的用量核查改为对照 Core 返回的请求数。`afe27dd` 删去 8 个只检查源码、文案或脚本拼写的测试，共 208 行。各自对应的真实浏览器操作继续参与验收。分享面板也复用同一个文本资格判断来生成和刷新按钮。压缩期间也已删去一次整份消息深拷贝，并在等待摘要前释放已核验的历史。[缺陷与修复](../01-functional-requirements/defects.md) · [压缩期间的在途占用](harness-memory-and-latency.md#compaction-in-flight)

已有 388 个成功回合的会话曾在生成下一份摘要后停住。修复后从该停库副本又连续运行了 16 个真实文件工具回合，原会话累计 404 次成功，并保留了失败记录。末点空闲 RSS 为 436 MiB，末 8 轮耗时中位数约 9.6 秒。[长会话续跑](harness-memory-and-latency.md#long-session-resume)

### 批量验收

Linux 集成版 `4e0c65f` 的 33 个 Rust 测试目标共 2,901 项通过，22 项按各自条件跳过。Rustfmt、严格 Clippy、1,545 项前端检查及 546 项 Python 脚本检查通过。优化构建生成 Core 和 WebUI，两个二进制的指纹在 `tmp/linux-completion-8975w3_2/release-4e0c65f/manifest.json`。

默认 Firefox 在原 180 秒门限内用时 109.976 秒，完成 539 项检查、99 张截图，页面错误为零。两工作区的 64 项原件与模型检查通过，TXT、PNG、DOCX、XLSX、PPTX、PDF 原件均可下载。终止工作区 A 的 worker 后，A 在显式重开时标出中断原因，B 原有进程、运行和 WebSocket 继续完成任务。完整行程见 `tmp/ui-smoke-webui-linux-final-delivery-8975w3_2/report.json`。此前 `88a56c6` 曾在并行编译时触到总时限，同版独立复跑用时 118.536 秒并完成全部检查，两个原始结果均保留。

Windows 原生运行同一 `portable`、`browser` 验收入口，六个步骤全部通过。浏览器脚本 308 项中，297 项实际在 Windows 运行，11 项需要 Linux。Linux 另以真实 Firefox 在 450 和 438 CSS 像素宽度下完成 SSH 授权面板的确认、授予及撤销，没有发出 SSH 连接或模型请求。Windows 原生 Core 的移植和实机验收见[平台矩阵](platform-matrix-20261031.md#windows-effort)。

导出超出单包容量的 80 MiB 会话时，公开操作的峰值从 129 降为 63 MiB，耗时中位数从 274 降为 241 毫秒。重启后只查询一个旧导出编号，峰值从 112 降为 32 MiB。普通小包仍能逐字节还原。[导出占用与耗时](harness-memory-and-latency.md#bounded-session-export)

<a id="optional-office-pdf"></a>

### Linux 的 PDF 和 Office 实际预览

当前版本在操作者设备上通过 WebUI 打开图片、下载文档原件。选择内置预览时，WebUI 向 Core 取得所属会话的原件，再交给 PDF 或 Office 展示插件。两工作区的实际验收包括上传的 PDF 和 DOCX、工具写出的 DOCX、XLSX、PPTX，以及 PDF、XLSX 的第二页。共返回七张可解码的 PNG。安装使用 Debian LibreOffice 26.8.3.1 与 Poppler。查看待处理文档后模型输入仍在队列中。结果见 `tmp/office-debian-followup-ek9fwzdj/VIEWER-E2E.md`。

只用本机应用打开原件时，用户按浏览器设置选择直接打开或从下载列表打开。WebUI 的可选展示和独立文档工具的模型解析分别安装。早期 `b34a769` 将渲染放在 Core 的记录保留在 `tmp/office-runtime-1et7cw1r/native-debian/native-results.json`。[部署与用途](../03-detailed-design/development.md#pdf-preview-plugin)

## 还有哪些影响使用的事项

- 本次静态包在 404 轮旧会话上继续完成 16 轮真实文件读取。较早的持续任务样本覆盖同一进程 180 轮。普通回合仍会反复扫描历史，数十亿至百亿 token 的长期增长与响应仍待证实。[正式包的工作集和响应](harness-memory-and-latency.md#musl-long-session)
- 两个独立 worker 之间已经能人工交接附件，也能交给指定主模型一份 `file.read` 文本。一次确认后，回环模型在 B 的一个主会话回合内读完 108,016 字节的 27 页。跨区视觉原件、文档原件及成员接收者属于另外的范围。[已交付的逐件读取](../03-detailed-design/sessions.md#managed-single-text)
- 真实模型编码质量和产品 SSH 的专用目标需要操作者使用。可选 PDF 和 Office 预览现由 WebUI 调用展示插件。系统应用打开原件无需安装这些依赖。[部署验证](#optional-office-pdf)
- 若要停用旧 Team 入口或替换旧数据库，先确定现有通知与任务的处置。S-3、S-2、S-1 各阶段的切换与产品日常试用分别推进。支持平台当前以 Linux 为先，Windows 原生 Core 和 OpenHarmony 在后续矩阵中跟踪。

产品需求、当前缺口及重要路径请分别查阅[功能需求](../01-functional-requirements/harness-functional-requirements.md)、[持续开发目标板](../01-functional-requirements/todo.md#goal-board)、[缺陷清单](../01-functional-requirements/defects.md)和[平台矩阵](platform-matrix-20261031.md#targets)。

## 本轮收尾与删减

`fada0be` 通过 Rust 33 组共 2,902 项、Clippy、两个回环编码任务、Linux 原生 Firefox 539 项检查（99 张截图）以及两工作区共享原件 64 项检查。关闭了重复读取分页文本长度、重复传递“是否末页”的实现，知识库收尾只归并本轮工具事实。原有的技能异常 manifest 恢复用例改走真实读取入口。Windows 本机已用同一份跨平台 Python 入口运行 `portable` 与 `browser` 两档。

普通主请求精简、授权撤销和找回原文有单独的业务对照。逐条回盘恢复旧用户和工具正文的候选，每回合多读 53–70 MiB，已经撤回。另一项进度与时钟改动让总 RSS 降了约 19 MiB，其中约 18 MiB 是文件驻留差异。匿名内存增长相近、末段响应偏慢，该改动也已撤回。从上一轮文档 `d780e75` 到本次实现和定向用例这一段，`src/` 新增 360 行、删除 89 行，`tests/` 新增 117 行、删除 2 行。两组均按文件路径统计。新增用例覆盖原快照祖先、显式回忆、有效选择身份和大卷原子追加。此前已删的 233 行重复检查仍见本页前批记录。

另一次全分支抽查保留了原有 133 项 Python 用例，清理图像、技能设置与自动化测试中对 JavaScript 拼写的重复断言，3 个测试文件净减 18 行。实际 Firefox 还发现原图分享专项仍点击旧授权按钮。修复后，接收者经“仅授权下载”取得原件，撤权后再次请求被拒绝。图像上传、路径原图、技能和自动化四个行程共通过 109 项检查，保存 9 张截图。收据在 `tmp/test-behavior-dedup-v6i8fpni/selected-receipts.json`。

`fada0be` 从 36 轮继续运行到 180 轮，模型请求仍在相近范围，末点 RSS 220 MiB，最近 30 轮中位用时 2.18 秒。到这一步，工具回合仍然能完成，工作集上限尚待验证。首次浏览器组合把 WebUI 放在另一发布目录，按已安装程序身份的规则，审批检查收到 `approval inspection unavailable`。把相同二进制置于正式同目录布局后，全套浏览器验收通过。Linux 的 Bash/后台命令需要系统 bubblewrap。对话和审计存本地，选入远端模型请求的内容会发给配置的服务商。[Linux 开发指南](../03-detailed-design/development.md#source) · [内存及响应](harness-memory-and-latency.md#active-main-history)

## 原始核查与历次复核

以下保存 `ce2c9e0` 首次审查和其后补验的原始依据。当前可用范围和待办见上文。

<details>
<summary>展开历史基线、增长统计、已修复问题与复跑命令</summary>

### 首次核查时的分支和功能

工作区为 `9700x_vm:~/gitcode/progressive_agent`。先读了 `tmp/progressive-agent-handoff.md`，核对时工作树干净。在这个仓库里，本地和远端的 `main` 均为 `63175e0`，开发分支本地和远端均为 `ce2c9e0`。合并基点就是 `63175e0`，开发分支领先 388 个提交。`R47/60` 是上一轮自动开发任务的停点，用它计算产品完成率会误判。

| 使用或开发范围 | 当前状态 | 判断依据和剩余条件 |
| --- | --- | --- |
| 选项目、建会话、工具编程、停控与结果核对 | **已可试用** | 本次实跑单文件、跨文件和两个浏览器入口。原生启动、会话隔离、搜索编辑、后台命令、停止、回放及导出有当前提交证据 |
| 模型接入与日常任务质量 | **接入已实现，真实效果待验** | DeepSeek、OpenAI Chat、OpenAI Responses、Anthropic Messages 有适配器。历史受限 DeepSeek 实连覆盖管理、单段对话和重启。真实账号固定任务、长任务质量、人工返工与费用无可用基线 |
| 个人计划、会话黑板、显式轻量委派 | **替代所需的三项能力已落地** | 个人计划脱离 Team 实现 `2de2bcb`，默认大黑板 `c6fc60d`，单次文本委派 `b512b25`。前两项沿用仓内实现和既验旅程，子代理本次另跑 6 项。14 个重复 RPC 名称已在 `ff529cb` 退役 |
| 会话历史与权限 | **主要切片已落实，完整议题开放** | 同工作区直接拥有的原文、显式副本和跨区按来源冻结及撤权已有实现与历史验收。会话级宽正文、工具产物和附件有不同权限；更改其可见性仍需产品决定 |
| 旧 Team 及其退役（S-3 / PR-3） | **现行协作可用，切换未放行** | 具名调用、手工指派、收发消息等仍服务现行行为。新领取 `team.task.claim_next` 仍有实际分派入口。候选只演练过拒绝新领取；停写、在途收敛、按原 ID 全量盘点、存量处置及无损回退尚未整体验收 |
| 资料库与存储（S-2 / S-1） | **现有功能在用，两项重构待前置** | 双作用域资料库、修订、检索、提案审批、导出及停机备份均有实现。复杂合并等功能的去留、旧库处置和 SQLite 单源化仍待决定。当时 schema 36，蓝图中的 v100 属于提案 |
| WebUI / Core 接入（S-4） | **分进程保留，独立审查已做** | 默认受管接入、手动工作台和隔离 worker 有不同职责。已否决单进程内嵌。真实 Firefox 本次验证重连、切换工作区和受管启动 |
| 其它交付范围 | **按使用场景分开验收** | Linux 上有图片、可选文档插件和显式授权的 SSH 工具。历史报告区分了插件环境、回环和真实目标。其余平台、成员工具扩权、通用跨重启等待等仍属后续或冻结范围 |

产品侧的验收条件见[功能需求](../01-functional-requirements/harness-functional-requirements.md)。各阶段的保留约定及依赖见 [Tier 3 蓝图](../03-detailed-design/tier3-slimming-plan.md)，模型实连边界见[历史验证记录](validation.md#baseline)。

### 首次核查的现场结果

先从开发工作区离线构建 Core 与 WebUI。测试只使用临时项目、合成输入和回环服务。Firefox 使用独立配置目录，测试时安装的 Marionette 驱动位于临时 Python 环境。

| 检查 | 本次观察 | 结论边界 |
| --- | --- | --- |
| 固定编码任务 | **2/2**。单文件改 `calc.py`，跨文件改 `greeting.py` 和 `app.py`。分别通过夹具运行的 1 项和 2 项原测试，测试文件保持原样，额外改动为空。分别有 2 和 3 次模型请求；回放未调用工具或模型 | 真 Core、真 WebUI HTTP 接入、真文件、真 Python 测试；模型回复由脚本预设。这两项衡量执行链 |
| 默认原生 Firefox 旅程 | **退出 0，539 项检查，99 张截图**。16 次回环模型请求、2 次探测。包括首发、审批回执、效果未知的命令经人工核对、停止保持、导出、KB、Team 以及重连 | R37 卡住的审批详情在本次通过，完整旅程末尾的操作者能力检查也通过。先前缺 7 项的报告不能当作当前阻塞；旧失败的原因未作归因。可选深测未启用 |
| 多工作区 Firefox 旅程 | **退出 0**。空工作台登记目录、行内建会话、切换与重载、保留对端会话、工具作用域和归档通过；默认受管入口与手动接入都实际启动 | 覆盖日常工作台入口及隔离。开发机 SSH 连接与产品远程工具验收各自独立 |
| Rust 启动与 M1 应用集成 | 启动 **5/5**；M1 **14/15**。通过搜索定位→读→编辑→核验→导出、项目指令、后台命令、立即停止、缺密钥等。失败项在首轮工具全集断言处中止 | 该条“读写审批、回放与重启”组合用例当前为红。其他路径验证了实际审批，不足以宣布这条用例已通过 |
| 轻量子代理 | **6/6**。单次委派、工具与历史隔离、预算上限、停止和失败不重试均通过 | 限父会话显式委派，不证明旧 Team 可以切换 |
| Workbench 测试脚本自检 | 定向重现 **1 个错误**，`SyntaxError: 'return' outside function` | 错在测试组装的 Python 语法树；同一提交真实多工作区 Firefox 旅程通过 |

两份机器报告位于本工作区的 `tmp/harness-baseline-20261206-013531-659b8dfc/report.json` 和 `tmp/ui-smoke-webui-readiness-20261206/report.json`。它们属于可清理的临时证据。报告中的程序提交和实测结果记在本文中。此次没有执行全仓门禁、发布包、多平台、真实 Provider、产品 SSH 或真实数据迁移验收。

### 最初核查的增量与测试成本

以下为本仓 `main...ce2c9e0` 的文件差异，一共 306 个文件、增加 40,705 行、删除 14,693 行，净增 26,012 行。按路径互斥归类，拆文件搬过去的代码也会计入增删。

| 相对 main 的变化 | 文件 | 新增行 | 删除行 | 净增行 |
| --- | ---: | ---: | ---: | ---: |
| 实现目录（含内联测试） | 104 | 6,112 | 3,333 | 2,779 |
| 测试目录与命名测试文件 | 122 | 17,323 | 1,171 | 16,152 |
| 浏览器夹具、基线与验收脚本 | 61 | 15,084 | 9,969 | 5,115 |
| 文档 | 18 | 2,181 | 219 | 1,962 |
| 其它运维脚本 | 1 | 5 | 1 | 4 |
| **合计** | **306** | **40,705** | **14,693** | **26,012** |

测试与验证脚本占新增行的 **79.6%**，占净增长的 **81.8%**。主浏览器驱动在这个差异里删了 9,620 行，部分代码移到专项文件，因此净增长更适合说明长期维护成本。统计口径为 `git diff --no-renames --numstat main...ce2c9e0`，测试含各级 `tests/` 与命名测试文件，验收含 `scripts/browser_smoke*`、基线、验收和检查脚本。行数不能给出可安全删除的比例。

R38 至 R47 的十个提交更集中。新增 1,949 行中有 **1,916 行（98.3%）在测试目录**，其余为 28 行文档、5 行离线备份脚本。较早的分支改动也有直接的运行收益，例如会话翻页复用已核验日志（`82ff5e1`），自动派发在存储锁外准备模型（`7d56ba5`）。最近十个提交中也有实际修复，例如 `d0ecd13` 修正了合法 Team 事件在冷备核验时被误拒。其余反例说明切换前哪些状态要保全，仍然没有决定旧通知应如何处置，也没有关闭现行领取入口。

从 `f8856be` 到本轮实现提交 `cde166f`，实现与前端静态资源（含源码内测试）增 2,139 行、删 795 行，测试与验收脚本增 548 行、删 143 行。按 `git diff --no-renames --numstat f8856be cde166f` 逐文件统计，文档另计。这个批次交付了启动与恢复、按需读写、工作台资料库入口和成员运行详情。实际清理了两个退役烟测桩及对应包装测试，并删除三条已由 Firefox 真实操作覆盖的源码文本断言。新加的回归覆盖实际遇到的锁释放、索引修复、缓存越界及快速翻页停更。

### 当时发现的问题与处置

1. **[Blocker] M1 核心回归被完整工具清单挡住。** 模拟模型的首轮断言列死了 33 个工具。当前合法多出的 6 个是轻量委派、大黑板读写和 3 个历史工具，导致模拟服务先失败，后续读写与重启断言失去覆盖。把本用例的前置断言收窄到读写所需工具；权限及禁止工具的断言留在相应角色的测试中。修复后按原名重跑并走到重启后断言。阻断范围是合并前的 M1 验收。[首个失败断言](https://gitcode.com/chrindex/progressive_agent/blob/ce2c9e0a3280e23103eaf76ada6df697f23b2717/tests/m1_application.rs#L742)
2. **[Blocker] 清理测试能在执行被测行为前失败。** 测试从 Workbench 启动函数取两个 AST 语句，连异常处理和清理块拼成模块，再编译执行。函数体的 `return` 一旦落入这个模块，断言连一次都运行不到。让该测试通过已有进程和会话清理入口观察“关闭失败仍释放模型，陌生 Firefox 不被关闭”，去掉截取函数体的依赖。同类测试还直接断言源码缩进和分支拼写，这些是最先可以精简的对象。阻断范围是 Python 验收脚本。[语法树切片](https://gitcode.com/chrindex/progressive_agent/blob/ce2c9e0a3280e23103eaf76ada6df697f23b2717/scripts/test_browser_smoke_ownership.py#L169) · [源码文本断言](https://gitcode.com/chrindex/progressive_agent/blob/ce2c9e0a3280e23103eaf76ada6df697f23b2717/scripts/test_browser_smoke_webui.py#L709)
3. **[Suggestion] 普通黑板读取随无关历史增长。** 已登录的操作者读同一块空板，存储层仍扫描并核验整份会话日志，再重建板内容。在同一临时会话中只改标题，历史为 1、65、257 条时，读板 RPC 中位数分别为 **3.08、5.05、11.58 ms**；交错读取同一会话的个人计划为 **2.54、2.63、3.32 ms**。每档预热后各取 12 次，debug 构建、零模型请求。这说明重复工作可测，尚无生产延迟分布。需要优化时，先复用同一日志边界内已核验的历史或读结果，沿用现有失效条件、修订冲突和冷启动核验。[读板入口](../../src/core.rs#L3919) · [整段历史投影](../../src/storage/blackboard.rs#L63) · [日志扫描](../../src/storage/journal.rs#L1438)
4. **[Suggestion] Team 的退役验收已经占用了产品迭代。** 显式文本委派实际只需父任务、一次受控请求和一条结果；具名成员、旧队列、租约和恢复仍有各自语义。当前仅恢复函数就跨约 550 行，新的领取也仍可正常调用。继续添加单状态反例无法自行确定存量处置。保留已验收证据，将下一项 S-3 工作限定为能实际改变切换决定的一项，例如确认停写时未消费旧通知的去向；普通试用可用现行行为继续。KB 高级合并与双写迁移同样应由实际消费者和数据保全要求决定。[轻量调用](../../src/runtime/subagent.rs#L35) · [Team 恢复](../../src/storage/team.rs#L7564) · [仍然生效的领取入口](../../src/core.rs#L3845)
5. **[Suggestion] 进度文档存在相互冲突的基线。** 旧待办摘要仍写 21 个 P2 并列出“单进程化”，同一提交的缺陷总表列的是 4 个 P2、5 组共 9 个 P3 子项；分进程已经明确保留。缺陷表的 P0/P1 为零是清单记录，未覆盖本次跑红的测试。排期时用缺陷逐项状态、实际旅程和已定的产品边界；旧总数及已否决提案应从进行中队列剔出。[旧摘要](../01-functional-requirements/todo.md#status) · [缺陷逐项表](../01-functional-requirements/defects.md) · [分进程决定](../03-detailed-design/tier3-slimming-plan.md#s4-process-boundary)

旧架构评审中的两个过度防御例子已有修正。当前命令环境对 `PATH` 单独处理，LibreOffice 校验已改为兼容版本下限和有效构建标识。继续照旧清单拆除这些保护会重复处理已经解决的问题。[命令环境](../../src/tools/backend.rs#L1016) · [预览器版本判断](../../plugins/webui/src/preview/converter.rs)

**值得保留的测试有明确后果。** 工作区隔离失效会改错仓库；重复回放未知命令会再产生一次副作用；用切换后的旧备份回退会覆盖真实新写。对应的端到端、权限和恢复用例各自保护不同结果。此次证据足以定位脆弱测试和重复核验，无法支持批量删测试、放宽审批或按代码量砍功能。

上述 M1 清单与 Python 语法树切片已修复。其后的 M1 用例、脚本门禁和真实 Firefox 旅程已通过，普通黑板读取也已复用核验结果。本节保留当时核查依据。当前执行顺序及复跑入口见[持续开发目标板](../01-functional-requirements/todo.md#goal-board)。

### 首次核查的复跑入口

以下命令对应本次核查提交 `ce2c9e0`。后续实现和当前队列见[当前状态与待办](../01-functional-requirements/todo.md#status)。Firefox 两项使用已安装 `marionette_driver` 的 Python 解释器；仓库驱动自行创建隔离数据、端口和浏览器配置。固定任务使用 loopback 模式。

~~~bash
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_NET_OFFLINE=true CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
cargo build --offline --locked -j 2 -p progressive_agent -p pa-webui --bins
python3 -B scripts/harness_baseline.py --mode loopback
cargo test --locked -j 2 -p progressive_agent --test default_workspace_startup --test m1_application -- --test-threads=1
cargo test --locked -j 2 -p progressive_agent --lib subagent -- --test-threads=1
(cd scripts && python3 -B -m unittest test_browser_smoke_ownership.LauncherCleanupWiringTests.test_workbench_mismatch_and_failed_stop_still_close_model)
TMPDIR="$PWD/tmp" python3 -B scripts/browser_smoke_webui.py --core target/debug/progressive-agent --ingress target/debug/webui --firefox /usr/bin/firefox
TMPDIR="$PWD/tmp" python3 -B scripts/browser_smoke_workbench.py --core target/debug/progressive-agent --webui target/debug/webui --firefox /usr/bin/firefox
~~~

</details>
