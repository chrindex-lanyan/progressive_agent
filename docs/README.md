# 文档导航

找文档按你的角色走，别从头啃设计稿：

- **只想安装、启动、配模型用起来** → 先看项目首页 [README](../readme.md)。
- **准备改代码、跑测试、配插件或打包** → 看 [开发与运维指南](03-detailed-design/development.md)。
- **想知道现在做到哪了、还有哪些坑要修** → 先看 [持续开发目标板与待办](01-functional-requirements/todo.md#goal-board) 和 [缺陷清单](01-functional-requirements/defects.md)。
- **需要查具体接口、安全边界、协议细节** → 查下面对应的“运行契约”。

## 1. 日常必看（核心入口）

| 文档 | 讲什么 |
| --- | --- |
| [项目 README](../readme.md) | 这是什么、能干嘛/不能干嘛、发布包安装登录、模型配置、常见问题。 |
| [开发与运维指南](03-detailed-design/development.md) | 源码编译、多工作区启动、可选文档/预览插件环境、停机维护与备份、打包验收、本地测试与代码目录。 |
| [Harness 功能需求](01-functional-requirements/harness-functional-requirements.md) | 按个人编码、长期项目和可选扩展说明使用场景及验收条件。 |
| [开发分支可用性核查（2026-12-06）](02-system-specification/harness-readiness-20261206.md) | 当前提交的实机结果、完成状况、测试与设计负担、试用边界。 |
| [长会话的内存与响应实测](02-system-specification/harness-memory-and-latency.md) | 公开工作台入口的冷读、暖读、写后延迟及内存，列明构建、规模与未覆盖路径。 |
| [当前状态与待办](01-functional-requirements/todo.md) | 哪些功能已可用、哪些待补/冻结、真实端点验收门槛与下一步排期。 |
| [缺陷清单与修复方案](01-functional-requirements/defects.md) | 经二次对抗核验的 63 条有效缺陷、避坑提示、共享根因与 Wave 1–3 修复路线图。 |
| [架构评审：过度防御与过度设计](03-detailed-design/architecture-review.md) | 全仓 44 万行量化体检、7 大维度三分类诊断（核心安全 vs 过度防御 vs 过度设计）与三阶瘦身方案。 |
| [Tier 3 战略瘦身蓝图](03-detailed-design/tier3-slimming-plan.md) | `S-3 → S-2 → S-1 → S-4` 12 个分阶段 PR、留删清单、离线零损迁移器与安全红线设计。 |
| [WebUI 审美重构蓝图](03-detailed-design/webui-aesthetic-plan.md) | WebUI 9 大审美痛点诊断、Alabaster & Obsidian 零构建双主题设计系统与测试红线。 |
| [验证基线](02-system-specification/validation.md) | 迁移前的门禁实测、可复跑验证命令与历史里程碑证据（区分模拟与真实环境）。 |

## 2. 运行契约（查实现细节与边界）

| 文档 | 唯一维护内容 |
| --- | --- |
| [核心运行契约](03-detailed-design/m1-contract.md) | 持久化（SQLite schema 36 / JSONL v2）、资产清理与工作区运维、运行协调、审批核验、KB/团队接线、RPC 方法索引。 |
| [会话交互与预算](03-detailed-design/sessions.md) | 本地权限模式、界面导航与滑动窗口、历史搜索与 90 天逻辑保留、跨会话授权、提示词、进度/目标、后台作业、提问、累计预算与自动化。 |
| [上下文压缩实现](03-detailed-design/compaction.md) | L1 收益优先裁剪、自适应最近窗口、L2 动态摘要预算与一次续接、硬门估算、冻结/回放不变量。 |
| [工作区工具与沙箱](03-detailed-design/workspace-tools.md) | Linux Bash `bwrap` 隔离、成果下载与 PDF/Office 预览、图片/文档上传、SSH 远程工具、附加目录授权、文件搜索、AGENTS 与 Skills。 |
| [Provider 协议说明](03-detailed-design/provider-notes.md) | 四种协议（DeepSeek / OpenAI Chat / Responses / Anthropic）、视觉与思考续接边界、模型发现与 DeepSeek 预置插件。 |
| [KB 复用与停机备份](03-detailed-design/kb-reuse.md) | 两级资料库提案审核、内存授权、停机一致性备份/恢复限制。 |
| [托管接入与回环传输](04-plugin-api/managed-ingress-loopback.md) | Core 与 WebUI 子进程的 `stdio` / `loopback` 双向认证握手契约。 |
| [团队成员只读观测](03-detailed-design/team-observation.md) | `team.member.observe` 子会话只读分页与实时刷新契约。 |

## 3. 需求与架构设计（背景与目标）

| 文档 | 内容 |
| --- | --- |
| [需求规格](02-system-specification/spec-20261031.md) · [需求来源](02-system-specification/traceability-20261031.md) | 原始产品需求（FR/NFR/TC/场景）及用户确认记录。 |
| [总体设计](03-detailed-design/design-20261031.md) · [M0/M1 核心契约](03-detailed-design/m0-m1-contracts-20261031.md) | 整体架构、模块边界、持久化与崩溃恢复设计目标。 |
| [接口与数据参考](02-system-specification/requirements-reference.md) · [接入协议](04-plugin-api/api-transports-20261031.md) | 实体、RPC/事件参考与插件接入分层设计。 |
| [工作区工作台](03-detailed-design/workspace-host.md) · [配置中心](03-detailed-design/harness-settings-20261102.md) | 多工作区树、全局设置（团队默认/AI 审批/自动提醒）与设置中心分工。 |
| [上下文治理](03-detailed-design/context-governance-20261031.md) · [平台矩阵](02-system-specification/platform-matrix-20261031.md) · [覆盖表](02-system-specification/coverage-20261031.md) | 协议感知的推理保留/压缩设计、三目标平台策略与需求覆盖映射。 |
| [沙箱与审批调研](03-detailed-design/sandbox-approval-20261125.md) · [Arapuca 评估](03-detailed-design/arapuca-evaluation-20261125.md) | 跨平台进程沙箱候选方案调研与 Arapuca 0.2 评估结论（暂不采用）。 |
| [架构决策记录（ADR）](03-detailed-design/decision-records.md) | 历次关键技术取舍、当前效力与替代关系。 |

## 4. 文档维护约定（防再次腐烂）

1. **单一真相源**：数据库 schema 版本以 `src/storage.rs` 与 [m1-contract.md](03-detailed-design/m1-contract.md) 为准；项目进度只在 [todo.md](01-functional-requirements/todo.md) 维护；待修问题只在 [defects.md](01-functional-requirements/defects.md) 登记；命令只在 [development.md](03-detailed-design/development.md) 维护。其他文档只引用链接，不复制数字。
2. **禁止再堆过程流水**：不再向 `docs/` 写入单次提交审查 memo、AI 执行回合日志、未提交工作树临时报告或指向未入库目录的链接；当前仓库的变更通过 `git log` 追溯。
3. **改完文档必跑检查**：执行 `python3 -B scripts/check_docs.py`，确认所有本地链接、锚点、表格和代码块全部通过。

<a id="pre-gitcode-history"></a>

### 查阅迁移前历史

本项目迁入 GitCode 时以当时的文件树重新建立提交历史。评审文档中的 **Wave 1 修复前审计快照** 指 2026-11-30 在旧仓库合并审计 PR #4 后的版本，不是 GitCode 首提交。

GitCode 克隆不包含旧 GitHub 提交。如果本地有包含旧历史的 `reference/progressive_agent`，可在当前仓库根目录离线查找原始快照：

~~~bash
git -C reference/progressive_agent log main --format='%h %as %s' --fixed-strings \
  --grep='Merge pull request #4 from chrindex-lanyan/fix/audit-20261126'
~~~

查找其他迁移前记录时，将 `--grep` 的值换成文档标注的提交主题或关键词，再核对日期。
