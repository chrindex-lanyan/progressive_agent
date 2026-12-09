# 文档导航

按你的目的直达对应目录，不必从头通读全库：

- **安装、启动、配模型用起来** → 项目首页 [readme.md](../readme.md)。
- **源码构建、跑测试、停机备份与打包** → [开发、运维与发布指南](03-detailed-design/development.md)。
- **了解要做什么、当前进度与待修缺陷** → [1. 功能需求清单](#functional-requirements)。
- **核对完整规格、实体接口与实测基线** → [2. 系统规格需求](#system-specification)。
- **查阅模块实现细节、存储与压缩机制** → [3. 详细设计](#detailed-design)。
- **查阅插件协议、清单字段与 RPC 契约** → [4. 插件接口文档](#plugin-api)。
- **从零开发并接入外部工具/守护/模型插件** → [5. 插件适配指南](#plugin-adaptor-guide)。

---

<a id="functional-requirements"></a>

## 1. 功能需求清单（`01-functional-requirements/`）

聚焦用户场景、最小可用价值、当前交付进度与缺陷跟踪。

| 文档 | 内容 |
| --- | --- |
| [Progressive Agent 功能需求](01-functional-requirements/harness-functional-requirements.md) | 个人编码、持续开发、超长会话内存边界与按需扩展的使用场景及验收条件。 |
| [当前状态与待办](01-functional-requirements/todo.md) | 已可用能力、待补/冻结范围、真实端点验收门槛与开发目标板。 |
| [缺陷清单与修复进度](01-functional-requirements/defects.md) | 经对抗核验的缺陷台账、避坑提示、共享根因与修复路线图。 |

---

<a id="system-specification"></a>

## 2. 系统规格需求（`02-system-specification/`）

定义系统级 FR/NFR 条款、需求追溯、数据与业务接口全集、目标平台与验收实测基线。

| 文档 | 内容 |
| --- | --- |
| [需求规格（FR/NFR/TC）](02-system-specification/spec-20261031.md) | 完整产品与系统需求条款、非功能性约束与测试用例编号。 |
| [需求来源与用户确认](02-system-specification/traceability-20261031.md) | 原始需求来源与历次用户确认记录追溯。 |
| [需求到设计与验收覆盖表](02-system-specification/coverage-20261031.md) | 需求条款到架构设计及验收输入的映射矩阵。 |
| [数据、业务接口与事件参考](02-system-specification/requirements-reference.md) | 领域实体、核心业务 RPC 与持久事件参考字典。 |
| [平台矩阵与验证策略](02-system-specification/platform-matrix-20261031.md) | 目标平台范围、musl 静态发布策略与跨平台验证矩阵。 |
| [验证基线与门禁现状](02-system-specification/validation.md) | 可复跑验证命令、测试门禁口径与历史里程碑证据。 |
| [开发完成度与可用性核查](02-system-specification/harness-readiness-20261206.md) | 实机核查结果、完成状况、设计负担与试用边界。 |
| [长会话内存与响应实测](02-system-specification/harness-memory-and-latency.md) | 公开工作台入口的冷读、暖读、写后延迟与常驻内存基线。 |

---

<a id="detailed-design"></a>

## 3. 详细设计（`03-detailed-design/`）

覆盖总体架构、核心运行契约、子系统实现机制、架构决策（ADR）与开发运维手册。

| 文档 | 内容 |
| --- | --- |
| [总体与关键机制设计](03-detailed-design/design-20261031.md) | 整体系统分层、模块边界与核心运行机制设计。 |
| [M0/M1 核心契约设计](03-detailed-design/m0-m1-contracts-20261031.md) | 持久化、工具执行与崩溃恢复设计契约。 |
| [运行契约与实现接线](03-detailed-design/m1-contract.md) | 持久化（SQLite / JSONL）、资产清理、运行协调、审批核验、KB/团队接线与 RPC 索引。 |
| [会话交互与预算](03-detailed-design/sessions.md) | 本地权限模式、导航与滑动窗口、历史搜索与保留、跨会话授权、提示词、目标、后台作业、提问与自动化。 |
| [上下文治理设计](03-detailed-design/context-governance-20261031.md) | 协议感知的推理块保留与上下文治理设计。 |
| [上下文压缩实现](03-detailed-design/compaction.md) | L1 收益优先裁剪、自适应保留、L2 摘要预算、分语种词元门控与协议回传校准、回放不变量。 |
| [工作区工作台架构](03-detailed-design/workspace-host.md) | 多工作区工作台树、宿主级全局设置与工作区隔离架构。 |
| [工作区工具与沙箱](03-detailed-design/workspace-tools.md) | Linux `bwrap` 隔离、成果下载与文档预览解耦、图片/文档上传、SSH 工具、附加目录授权、AGENTS 与 Skills。 |
| [Harness 配置中心设计](03-detailed-design/harness-settings-20261102.md) | 设置中心需求、配置 API 与 WebUI 分工设计。 |
| [Provider 协议与能力边界](03-detailed-design/provider-notes.md) | DeepSeek / OpenAI Chat / Responses / Anthropic 四协议边界、视觉/思考续接与模型发现。 |
| [两级 KB 复用与停机备份](03-detailed-design/kb-reuse.md) | 工作区/全局两级知识库提案审核、内存授权、停机一致性备份与恢复。 |
| [团队分工与成员只读观测](03-detailed-design/team-observation.md) | 多 Agent 团队协作、完成通知、`team.member.observe` 分页观测与计量口径。 |
| [沙箱优先命令权限与审批](03-detailed-design/sandbox-approval-20261125.md) | 跨平台进程沙箱方案调研与命令审批模型设计。 |
| [Arapuca 0.2 评估报告](03-detailed-design/arapuca-evaluation-20261125.md) | 沙箱候选组件 Arapuca 0.2 的专项评估结论（暂不采用）。 |
| [架构决策记录（ADR）](03-detailed-design/decision-records.md) | 历次关键技术取舍、现行效力与替代关系。 |
| [开发、运维与发布指南](03-detailed-design/development.md) | 源码编译、多工作区运行、可选依赖配置、停机维护与备份、打包验收、本地测试与代码目录。 |
| [架构评审：过度防御与过度设计](03-detailed-design/architecture-review.md) | 全仓体检、核心安全 vs 过度防御 vs 过度设计三分类诊断与瘦身路线图。 |
| [Tier 3 战略瘦身蓝图](03-detailed-design/tier3-slimming-plan.md) | `S-3 → S-2 → S-1 → S-4` 分阶段工程瘦身、留删清单与迁移红线。 |
| [WebUI 审美与视觉重构蓝图](03-detailed-design/webui-aesthetic-plan.md) | WebUI 视觉诊断、零构建双主题设计系统与测试红线。 |

---

<a id="plugin-api"></a>

## 4. 插件接口文档（`04-plugin-api/`）

定义插件清单规范、配置 Schema、管理/托管 RPC 与四类运行时线协议。

| 文档 | 内容 |
| --- | --- |
| [插件接口参考（Plugin API Reference）](04-plugin-api/plugin-api-reference.md) | `plugin.json` 字段与硬限制、`provides` 能力声明、`config_schema` 子集、`plugin.*` / `workbench.plugin.*` 管理托管 RPC、以及 `tool.invoke` / `daemon` / `provider` / `ingress` 线协议总览。 |
| [接入协议：插件、业务 RPC 与客户端生命周期](04-plugin-api/api-transports-20261031.md) | Ingress 插件接入架构、业务 RPC 复用、客户端会话生命周期与可信反代配置。 |
| [托管入口：stdin 启动凭证与回环连接](04-plugin-api/managed-ingress-loopback.md) | Core Host 与托管 ingress 子进程的 `stdio` / `loopback` 传输选择与两阶段 HMAC-SHA256 双向认证握手契约。 |

---

<a id="plugin-adaptor-guide"></a>

## 5. 插件适配指南（`05-plugin-adaptor-guide/`）

面向插件开发者的端到端适配教程、可运行模板与验收清单。

| 文档 | 内容 |
| --- | --- |
| [插件适配实战指南](05-plugin-adaptor-guide/plugin-adaptor-guide.md) | 插件选型决策表、`tool`（oneshot）与 `daemon` 完整可运行 Python 模板、离线自测与 WebUI 预检安装、Provider/Ingress 适配要点、WebUI 展示解耦与可选 Python 3 venv 边界、上线前验收清单。 |

---

## 6. 文档维护约定

1. **单一真相源**：数据库 schema 版本以 [src/storage.rs](../src/storage.rs) 与 [m1-contract.md](03-detailed-design/m1-contract.md) 为准；项目进度在 [todo.md](01-functional-requirements/todo.md) 维护；待修缺陷在 [defects.md](01-functional-requirements/defects.md) 登记；构建运维命令在 [development.md](03-detailed-design/development.md) 维护；插件字段与 RPC 以 [plugin-api-reference.md](04-plugin-api/plugin-api-reference.md) 与对应 Rust 源码为准。其他文档只引用链接，不重复抄录数字。
2. **禁止堆砌过程流水**：不向 `docs/` 写入单次提交临时 memo 或 AI 执行回合日志，变更历史通过 `git log` 追溯。
3. **改完文档必跑检查**：执行 `python3 -B scripts/check_docs.py`，确认全部本地链接、锚点、GFM 表格和代码块均零错误通过。

<a id="pre-gitcode-history"></a>

### 查阅迁移前历史

本项目迁入 GitCode 时以当时的文件树重新建立提交历史。评审文档中的 **Wave 1 修复前审计快照** 指 2026-11-30 在旧仓库合并审计 PR #4 后的版本，而非 GitCode 首提交。

GitCode 克隆不包含旧 GitHub 提交。如果本地有包含旧历史的 `reference/progressive_agent`，可在当前仓库根目录离线查找原始快照：

~~~bash
git -C reference/progressive_agent log main --format='%h %as %s' --fixed-strings \
  --grep='Merge pull request #4 from chrindex-lanyan/fix/audit-20261126'
~~~

查找其他迁移前记录时，将 `--grep` 的值换成文档标注的提交主题或关键词，再核对日期。
