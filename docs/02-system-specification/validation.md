# 验证基线与门禁现状

> 本页记录迁入 GitCode 前的实测结果，包括 Wave 1 修复后的门禁和更早的里程碑验收。历史“全绿”不代表当前提交已通过；本地回环模拟（loopback）通过也不等于真实线上模型可用。

---

<a id="wave-1-validation-20261130"></a>

## 1. 迁移前门禁实测（2026-11-30，Wave 1 / Tier 1 / WebUI 审美落地后）

下表为当时本机实际执行结果（环境：Linux x86_64、Rust `1.95.0`、Node `v24.22.1`、Python `3.13.5`，`cargo fetch --locked` 补齐离线缓存后离线复验）：

| 检查项 | 实际结果 | 说明 |
| --- | --- | --- |
| `python3 -B scripts/check_docs.py` | **通过** | 已扩展覆盖 `THIRD_PARTY_NOTICES.md` 与前端验证 README；32 份 Markdown、2,900+ 本地链接与锚点全绿 |
| `cargo fmt --all -- --check` | **通过** | 全工作区 0 diff |
| `cargo clippy --offline --locked --workspace --all-targets -- -D warnings` | **通过** | 覆盖 `progressive_agent`、`pa-plugin-protocol`、`pa-webui` 及全部测试目标，0 告警 / 0 错误 |
| `cargo test --offline --locked`（核心分域与集成） | **核心全绿** | `pa-plugin-protocol` 4/4、`pa-webui` 45/45、`providers/compaction/recall/storage::team` 354/354、`storage::kb/kb::tests` 326/326、`runtime::` 676/676（仅 2 项沙箱 `nobody` uid 限制的既有 `document_tests` 除外）、Wave 1 定向单测 78/78、`team_invoke`/`team_tools`/`team_vertical`/`session_retention`/`kb_proposal`/`kb_merge` 110/110 |
| `node --test plugins/webui/tests/frontend/*.test.mjs` + `scripts/test_ui_rendering.js` | **1,475 通过 / 0 失败** | 含 WebUI Phase 1+2 审美重构后新增 8 项回归用例，零 CSS/边界/WCAG 回归 |
| `python3 -B -W error::SyntaxWarning -m unittest discover -s scripts -p 'test_*.py'` | **307 通过 / 0 失败 / 0 错误** | 5 跳过；`DEF-GATE-01/02/03/04/05/06/08` 已修复；`test_offline_backup` 在 `-W error::ResourceWarning` 下 47/47 通过（含新增 schema 36 往返）；`python-deepseek` 9/9 + `python-documents` 零依赖预检 3/3 通过 |
| 真实 Provider / 真实 SSH / 跨平台 | **未执行（0 次）** | 尚缺专用测试账号、硬支出限额与测试目标授权 |

> **如何本地复跑**：标准命令和分层验证脚本见 [开发指南 → 本地验证](../03-detailed-design/development.md#checks)。

如需追溯这一阶段的代码，在[旧仓库](../README.md#pre-gitcode-history)按提交主题关键词 `resolve Wave 1 defects, polish WebUI aesthetics and refresh docs` 和 `address post-commit review findings` 查找。

---

## 2. 近期历史验收快照（仅供参考，不替代当前门禁）

以下保留关键里程碑的离线/隔离验收口径，便于核对各项能力曾经验证到什么程度。原始临时日志与截图未入库，重跑对应命令可验证当前代码行为。

<a id="idle-session-observation-20261130"></a>
<a id="core003-cache-budget-20261128"></a>
<a id="provider-contract-v2-20261128"></a>
<a id="webui-gzip-20261128"></a>
<a id="attached-root-readonly-20261128"></a>
<a id="approved-six-gates-20261128"></a>
<a id="tool-title-v2-20261128"></a>
<a id="job-task-layout-20261128"></a>
<a id="ta004-blackboard-measurement-20261128"></a>
<a id="core-webui-perf-sol-20261128"></a>
<a id="core-webui-perf-phase2-plan-20261128"></a>
<a id="offline-performance-baseline-20261128"></a>

### 2.1 2026-11-28 ～ 2026-11-30 核心硬化与性能收口（旧仓库 PR #1–#4，隔离/合成环境）

下表前两项可按提交主题在[旧仓库](../README.md#pre-gitcode-history)追溯：活跃回合、Bash、技能与 Markdown 对应 `reduce active session work`、`close audit gaps in Bash, skills and Markdown`；空闲会话日志复用对应 `reuse verified journals for live session reads`。

| 主题 | 已验证内容（离线/隔离合成夹具） | 已知边界 |
| --- | --- | --- |
| **活跃回合、Bash 沙箱、技能与 Markdown** | Rust 分批去重 2,722 通过 / 22 忽略，前端 1,467 通过；合成 3,600 事件 release worker 单回合 CPU 中位数 2,450 ms → 1,335 ms（-45.5%）；离线 Chromium 复核 Markdown 结构与 1,600 节点压力 | 合成负载不外推线上 CPU/RSS；本轮审计新发现若干残余缺陷见 [缺陷清单](../01-functional-requirements/defects.md) |
| **空闲会话日志复用** | 12.6 MiB 合成日志连续三条观测 RPC（`session.state`/`events`/`transcript`）后续轮中位数从 1,074.9 ms 降至 6.6 ms（可运行 `cargo test --offline --locked -p progressive_agent --test native_workspace_service benchmark_idle_session_observations -- --ignored --nocapture` 复验） | 依赖 Linux 文件代次稳定；非浏览器帧时间 |
| **日志缓存 64 MiB 预算与边界**（`CORE-003`） | 四条目 LRU + 默认 64 MiB 记账上限，0 禁用、超大日志绕过缓存；15 项缓存预算用例 + 12 项篡改注入用例通过 | 是记账估算，不是进程 RSS 硬上限 |
| **WebUI 静态资源 gzip + ETag**（`WEBUI-004`） | 同一二进制冷取 HTML 闭包正文由 1,658,019 B 降至 456,243 B（-72.5%），热取 72/73 命中 304；`pa-webui` 45 项通过 | 当时 74 个 HTTP 请求未合包；后续通过[低频视图按需加载](../01-functional-requirements/defects.md#def-ui-03)缩小首屏模块范围 |
| **Provider v2 信任与纯 ENV 请求头** | `pa-search-trust-v2` 绑定端点与传输引用；静态自定义头直接拒绝；双投影回读闸门与分阶段提示通过前端单测与桌面/窄屏检查 | 未测真实线上网关 |
| **附加根只读挂载与工具标题 V2** | `TS-05` 真实 `bwrap` 验证只读挂载拒写、可写对照通过；标题 V2 仅主命令/后台作业保留可选 32 字短说明，不阻断合法调用 | 真实模型成本与可读性净收益未实测 |
| **后台作业通知与流式局部刷新** | 正常结束作业的终态通知与去重通过 Firefox `PA_SMOKE_JOBS=1`（28 项）；流式预览局部刷新在 12 帧夹具中将转录重排和控制区重建由 12 降至 0 | [临界交接回归](../01-functional-requirements/defects.md#def-rt-18-foreground-job-notice)验证前台终态不重复入队、后台通知仍唤醒模型 |
| **团队黑板容量量测**（`TA-004`） | 离线证实 16 条满额文本（或 3 条高转义文本）响应超过 1 MiB 帧上限 | 仅复现确认，尚未实现分页（[DEF-RT-15](../01-functional-requirements/defects.md)） |

---

<a id="workspace-native-core-linux"></a>
<a id="workspace-tree-linux"></a>
<a id="session-ux-loopback"></a>
<a id="team-observation-live"></a>
<a id="feedback-history-first-paint"></a>
<a id="运行中会话设置上下文和标题"></a>
<a id="r-08-ssh-write-验收"></a>
<a id="m3-exit"></a>

### 2.2 功能里程碑历史证据（Linux + Loopback / 合成 Provider）

| 里程碑 | 历史已验证范围 | 边界提醒 |
| --- | --- | --- |
| **Linux 原生多工作区工作台** | 无 GUI CLI 登记/列出/新建会话与重启保留；桌面 Firefox 实点添加 A/B 工作区、行内新建、草稿/运行隔离、双标签与归档恢复 | 仅 Linux；真实桌面原生目录选择器未做 |
| **会话交互专项**（目标 / 思考 / 主动读图 / 首屏 / 成员观测） | Firefox + 合成 Provider 验证目标编辑/暂停/续跑/双页冲突、思考挡位切换继承、主工作区读图与删源回放、20,000 条消息滑动窗口、成员只读子会话分页与断线重连 | 均未连真实 Provider |
| **R-03 M3 出口与 R-08 SSH 软件回归** | 文本 L1/L2、受保护续接压缩阻断、提醒/工具/恢复/限频组合；SSH `read/list/exec/write` 授权、主机密钥核对、原子写与离线备份均通过软件夹具回归 | 真实模型端点与真实 SSH 服务器未验；审计发现的 `ssh.exec` 两项 P1（[DEF-TOOL-01/02](../01-functional-requirements/defects.md)）已于本轮修复并补齐回归单测 |

---

<a id="linux-validation-handoff"></a>
<a id="near-term-acceptance-handoff"></a>
<a id="linux-gnu-firefox-runtime"></a>
<a id="linux-gnu-packaged-runtime"></a>
<a id="linux-musl-runtime"></a>
<a id="linux-musl-packaged-runtime"></a>
<a id="linux-gnu-documents-runtime"></a>
<a id="linux-musl-documents-runtime"></a>
<a id="linux-packaged-fixed-task-recheck"></a>
<a id="baseline"></a>
<a id="real-provider-public-contract"></a>

### 2.3 Linux 打包、文档插件与基线验收记录

| 范围 | 历史结果（早期 2026-11-21～25 交付批次） | 当前注意 |
| --- | --- | --- |
| **Linux x86_64 GNU / musl 显式 RC 归档** | 均完成打包、`readelf` 核验（musl 静态 PIE 无 `PT_INTERP`/`DT_NEEDED`；GNU 依赖 `GLIBC_2.34`）、解包启动、固定双任务模拟基线与 Firefox 回归 | 对应早期提交快照，后续 schema 已升至 36；[DEF-GATE-01/02/05](../01-functional-requirements/defects.md) 已于本轮修复，发布前需按当前提交重新打包验收 |
| **可选文档插件与 PDF 预览** | 在 Linux x86_64（Python + Poppler 23.12.0 + `bwrap`）下完成文档插件测试、PDF worker 测试、WebUI 展示引擎及已登录的成果/上传浏览器专项 | 本轮已放宽 Poppler / LibreOffice 固定版本与 build ID 锁死（`DEF-TOOL-07`），但本机仍未配置 `PA_OFFICE_PREVIEW_HOME` LibreOffice 运行环境，Office 预览完整链路尚未真机实跑 |
| **受限真实 DeepSeek S1** | 早期对 Core 原生传输执行过一次受限实连（管理 GET、单段对话、重启与重置） | 不覆盖 DeepSeek Python 插件、Search、其余 3 种协议、长任务质量或费用基线 |
| **真实固定任务基线准备** | 已核对公开模型与费率口径，完成版本 4 离线预检与本地模拟执行器验证 | 真实账号授权、硬支出限额与真实执行均为 **0 次**；操作步骤见 [开发指南](../03-detailed-design/development.md#real-baseline-operator-checklist) |
