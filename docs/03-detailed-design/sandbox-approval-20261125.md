<a id="top"></a>

# 沙箱优先的命令权限与审批设计

| 项目 | 内容 |
| --- | --- |
| 文档状态 | 2026-11-26 复核后改为**未决调研/设计提案**：沙箱是需求项，但设计未决、排期未定，优先级低于既定平台适配。具体后端、排期和验收仍待评审；本文不构成施工承诺。 |
| 需求依据 | [FR-SANDBOX-01](<../02-system-specification/spec-20261031.md#fr-sandbox-01>)、[NFR-COMPAT-01](<../02-system-specification/spec-20261031.md#nfr-compat-01>)、[ADR-019](<decision-records.md#adr-019>)、[UX-23-EXEC](../01-functional-requirements/todo.md#feedback-20261123)、[ADR-087](<decision-records.md#adr-087>)（未决提议） |
| 当前实现 | Linux x64 已有窄范围 bwrap 命令白名单；Windows、macOS 和 OpenHarmony 尚无对应后端。见[工作区工具](workspace-tools.md#workspace-command-sandbox)。 |
| 调研对象 | DSH 源码 checkout `4b399c39a6`，工作区路径 `reference/deepseek-harness`。 |
| 结论 | 沙箱方向有证据，但当前**不排期**；现行边界仍是审批加路径校验。命令工具与平台后端解耦、失败关闭、原生文件/搜索工具是候选设计原则，不是已批准的近期施工。 |

> 本文把“沙箱”定义为**限制子进程文件影响的操作系统边界**，把“审批”定义为**是否允许该调用继续的决策**。两者相关但不能互相替代：沙箱成功不等于用户授权，AI 允许也不能覆盖核心策略的 Manual 或硬拒绝。

> **当前决定（2026-11-26）**：沙箱保留为需求项（[FR-SANDBOX-01](../02-system-specification/spec-20261031.md#fr-sandbox-01)），但设计未决、排期未定，优先级低于 [NFR-COMPAT-01](../02-system-specification/spec-20261031.md#nfr-compat-01) 四目标平台适配。本文后续的 T0/T1、后端建议、阶段和验收均为技术备选，不是排期或交付承诺；Arapuca 评估完成也不触发试点。

<a id="conclusion"></a>

本文包含 11 月的多平台方案对照。2026-12-06 决定将 macOS 移出支持计划，现行适配范围见[平台矩阵](../02-system-specification/platform-matrix-20261031.md#targets)。

## 1. 结论与需要纠正的判断

### 1.1 结论

当前体验“卡手”的主因不是模型偏爱 shell，也不是 AI 审批没有开启，而是：

1. 命令安全主要靠**命令形状白名单**判断；`bash -lc` 这种任意脚本不在白名单内，直接被定为 `Risk::Manual`；
2. `Manual` 在审批路由中优先于 AI，因此这类命令**从未进入 AI 评审**；
3. `file.search` 只支持字面量、区分大小写搜索，模型遇到正则、多条件搜索或需要组合读取时只能退回 shell；
4. 沙箱本来可以处理“不透明脚本”，但当前实现没有把任意 `bash -lc` 纳入隔离候选。

DSH 的默认体验顺滑，主要来自**原生文件/搜索工具 + 任意 bash 的 OS 沙箱 + `workspace-write/ask` 权限预设**。DSH 的 Auto review 是默认关闭的实验层，不是默认行为。

### 1.2 需要纠正的早期判断

此前有结论把问题主要归为“模型应改用 `file_search` / `file_read`”或“工具调用方式不够好”。本次审计表明该判断不完整：

- 工具选择和提示词确实是放大因素；
- 但决定审批路由的是**沙箱候选是否命中**；
- 对于截图中的 `bash -lc`，即使模型完全遵守“优先文件工具”的指导，只要它需要正则、组合读取或构建命令，仍然会被判为 `Manual`；
- 因此根因应记录为“**静态命令分析替代了 OS 沙箱**”，而不是“AI 审批配置错误”。

<a id="evidence"></a>

## 2. 调研证据

### 2.1 当前会话的量化结果

统计对象为会话 `9f00100a-f9f5-48df-8183-4a770f8272ec`（工作区 `andren`）的只读事件日志。

| 指标 | 结果 |
| --- | --- |
| `command.execute` 调用 | 49 次 |
| 其中 `bash -lc` | 49 次，全部 |
| 只读检查（grep、sed、nl、ls、find、git status 等） | 约 33 次 |
| Git 只读 | 3 次 |
| 构建/测试 | 6 次 |
| 直接编译 | 3 次 |
| 安装/网络操作 | 4 次 |
| 审批评估 | 80 次 |
| 规则放行 | 31 次 |
| 人工路由 | 49 次（含 2 次格式异常升级） |
| AI 决策 | **0 次** |
| 审批请求 | 51 次，50 次已决 |

这张表的重点是 **AI 决策为 0**。当前实现中 AI 审批本身没有失败；它根本没有获得这条命令的评审资格。

### 2.2 当前代码路径

截图所在调用的大致路径：

1. [`workspace_sandbox::scope`](../../src/tools/backend/workspace_sandbox.rs) 只接受少数精确程序/参数形状，例如 `git --version`、`cargo test --offline`、`make`、`ninja`、`git status` 和仅含内建命令的简单 `bash -c`；
2. `bash -lc 'grep ... | head'` 不在候选中，返回 `None`；
3. [`command_risks`](../../src/tools/backend.rs) 因脚本不透明加入 `command_opaque_interpreter`；
4. [`plan_policy`](../../src/tools/backend.rs) 因没有沙箱范围加入 `command_without_os_sandbox`，计划变成 `Risk::Manual`；
5. [`prepared_approval_route`](../../src/runtime/tool_loop.rs) 的第一条分支直接返回 `Human("core_manual_policy")`，在 `eligible_review()` 之前结束。

当前 [`file.search`](../../src/tools.rs) 的描述明确写着：

> Search literal UTF-8 (Allow), case-sensitive.

因此 `grep -n "a\|b"`、`grep -E`、`nl | sed` 这类组合不能由现有搜索工具等价完成。模型退回 shell 是当前工具表达力下的合理选择。

需要区分的是：当前 `file.write` / `file.edit` 在 `workspace-write` 下已经有 `workspace_builtin_policy` 规则放行；本次痛点不在普通文件修改，而在**命令**和**正则搜索**。

### 2.3 DSH 的默认组合

DSH 的默认组合参考 `deepseek-harness` 的 `packages/bundle/base/cordis.patch.yml`：

- `sandbox-policy` 默认 `workspace-write`；
- `bash-sandbox` 挂载 bwrap/Landlock/Seatbelt 后端；
- `tool-fs` 提供 `read`、`read_image`、`write`、`edit`；
- `tool-fs-search` 提供 `glob`、`grep`；
- `user-approval` 默认 `ask`；
- `experimental/auto-review` 默认关闭。

| 维度 | DSH 默认 | 调研时现状（2026-11-25；Linux 后续已落地 Bash 沙箱，见[现行契约](workspace-tools.md#workspace-command-sandbox)） |
| --- | --- | --- |
| 文件/搜索 | 原生 `read`/`write`/`edit`/`glob`/`grep`，grep 支持正则 | 有 `file.read/write/edit/glob/search`，search 仅字面量、区分大小写 |
| 任意 shell | `bash -c` 统一经 bwrap/Landlock/Seatbelt 约束 | 调研时仅白名单程序/argv；Linux 现已支持 `bash -c/-lc` 只读视图与可写工作区隔离 |
| 权限入口 | `read-only`/`workspace-write`/`danger-full-access` + `ask` | 会话权限模式 + 每个调用审批路由 |
| 审批摩擦 | 沙箱内直接执行；越界拒绝才升权 | 调研时未命中候选即人工；Linux 普通 Bash 现按会话模式走隔离规则 |
| AI 审批 | Auto review 实验层、默认关闭 | AI 仅 `Ask`；Manual 在 AI 前直通 |
| 跨平台 | bwrap/Landlock、Windows ACL、Seatbelt 后端 | Linux bwrap；Windows/macOS 未实现 |

DSH 的 `packages/shell/bash-sandbox` 对每一条 Bash 命令执行文件访问限制：

- `read-only`：任何位置都不可写；
- `workspace-write`：工作区、私有临时目录和显式额外根可写；
- `danger-full-access`：不限制；
- 没有 runner 时失败，不静默无隔离执行；
- 只有实际发生沙箱拒绝时，模型才可以用更宽模式和 `justification` 重试一次，这一次才进入审批。

DSH 的 `packages/fs/tool-fs-search` 中 `grep` 使用 ripgrep 正则，`glob` 发现文件；`packages/fs/tool-fs` 的 `read` 带行号分页，写入和编辑在文件沙箱内执行。DSH 的系统提示明确要求：

```text
Use the grep tool — not shell grep or rg.
Use the glob tool — not shell find.
```

### 2.4 现有 bwrap 原型

为了区分“技术不可行”和“策略未选择”，本次用当前主机已有的 `/usr/bin/bwrap` 做了只读原型：

1. 只读挂载 `andren` 到 `/workspace`；
2. 清空环境、隔离 PID/网络/IPC/UTS，挂载只读系统目录；
3. 执行 `bash -lc 'grep -R "sendmsg(" -n src | head -3'`。

结果正常返回预期匹配，退出码为 0；没有写宿主，也没有访问网络。

这说明 bwrap 已经能承载任意只读脚本。当前问题不是“Linux 做不到”，而是命令候选没有把这类脚本交给 bwrap。构建命令还需要额外处理依赖和输出目录，见 §5.2。

<a id="requirements"></a>

## 3. 需求

以下编号是本文的设计提案编号，不替代正式 FR。接受后再并入 [FR-SANDBOX-01](<../02-system-specification/spec-20261031.md#fr-sandbox-01>) 或登记新 FR。

| ID | 需求 | 验收要点 |
| --- | --- | --- |
| SBX-R-01 | 命令安全边界必须来自操作系统隔离，而不是以命令文本白名单作为唯一安全证明。 | 未知形状的 `bash -lc` 在隔离成功时可按规则执行；不能仅因“不透明”直接 Manual。 |
| SBX-R-02 | `read-only` 和 `workspace-write` 模式下支持任意命令字符串，而不是只支持固定程序/argv。 | `grep`、`sed`、`nl`、`find`、`git status`、构建脚本均能进入对应后端；不需要为每种工具写白名单。 |
| SBX-R-03 | `workspace-write` 只允许写工作区、私有临时目录和显式额外根；不得隐式挂载宿主 `/tmp`、`/home`、`/etc`、`/var` 或数据目录。 | 越界写入被拒绝；路径规范化、符号链接和挂载检查在启动前完成。 |
| SBX-R-04 | 沙箱不可用、预检失败或后端无法确认执行时必须失败关闭，禁止无隔离降级到宿主。 | 缺少 runner、userns 被禁、ACL 失败均返回明确错误或转人工，不执行宿主命令。 |
| SBX-R-05 | 模型工具 schema 必须平台中立；不得暴露 `bwrap`、`sandbox-exec`、`icacls`、`job object` 等后端参数。 | 后端由部署/能力探测选择；模型只看到模式、范围和必要的升权字段。 |
| SBX-R-06 | 沙箱事实与审批决策分离；AI 不得覆盖 Manual、硬拒绝或核心策略。 | `Risk::Manual` 永不进入 AI；AI 只处理符合资格的 `Ask`；规则放行不得显示成“AI 已批准”。 |
| SBX-R-07 | 跨平台后端必须具备能力探测、强制程度报告和稳定拒绝分类。 | Linux、Windows 11、macOS 分别报告 `full`/`partial`/`unsupported`；未知保持未知。 |
| SBX-R-08 | 审计与 UI 必须显示后端、模式、强制程度、拒绝和审批来源。 | 模型结果、审批卡片、历史记录都可区分“沙箱放行”“AI 评审”“人工审批”“未发起 AI”。 |
| SBX-R-09 | 依赖、构建输出和网络必须显式配置，不能靠宽挂载或宽网络解决。 | 额外只读/可写根有路径检查；网络是独立能力；`sudo`、`apt`、安装类操作默认人工。 |
| SBX-R-10 | 原生文件/搜索工具必须达到替代 shell 的基本能力；命令工具保持简单、可组合。 | `grep` 正则、`glob`、行号分页读取、可选多文件补丁；模型不必为常规检查拼长 shell。 |
| SBX-R-11 | 隔离执行不得引入明显性能退化、进程泄漏或取消不可回收。 | 每次调用的准备/启动延迟有上限；取消、超时、进程树回收、临时目录清理有回归。 |
| SBX-R-12 | 保持现有文件工具、CAS、审计和回放契约；迁移不能削弱现有安全测试。 | `file.read/write/edit` 路径与 SHA 语义不变；`Manual` 不覆盖测试保持通过。 |

<a id="design"></a>

## 4. 设计

### 4.1 分层

```text
模型工具层
  file.read / file.write / file.edit / file.search / shell / command.execute
        |
策略层
  mode: read-only / workspace-write / danger-full-access
  plan risk: allow / ask / manual
  approval: rule / ai / human / deny
        |
沙箱抽象层
  SandboxBackend: probe / prepare / wrap / classify / cleanup
        |
平台后端
  Linux: bwrap / Landlock / seccomp
  Windows 11: restricted token + Low IL + ACL + Job Object
  macOS: Seatbelt (sandbox-exec)
```

沙箱层是**执行边界**；策略层是**是否允许执行**。工具层不感知平台后端。

### 4.2 概念接口

以下是待实现的设计接口，不是已编译 Rust API：

```rust
enum SandboxMode {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

struct ConfinementRequest {
    session: SessionId,
    mode: SandboxMode,
    workspace_root: CanonicalPath,
    cwd: CanonicalPath,
    extra_read_roots: Vec<CanonicalPath>,
    extra_write_roots: Vec<CanonicalPath>,
    private_temp: bool,
    network: NetworkPolicy,
    env_allowlist: Vec<String>,
}

struct Confinement {
    backend: BackendId,
    mode: SandboxMode,
    enforcement: Enforcement, // full | partial | unsupported
    workspace_root: CanonicalPath,
    private_temp: Option<CanonicalPath>,
    facts: SandboxFacts,
}

enum SandboxOutcome {
    Executed,
    Denied { reason: String },
    RunnerFailed { reason: String },
    Unavailable { reason: String },
    Unknown { reason: String },
}

trait SandboxBackend {
    fn probe(&self) -> SandboxCapabilities;
    fn prepare(&self, request: ConfinementRequest) -> Result<Confinement, SandboxError>;
    fn wrap(&self, confinement: &Confinement, argv: &[OsString]) -> Result<CommandSpec, SandboxError>;
    fn classify(&self, result: &RunResult) -> SandboxOutcome;
    fn cleanup(&self, confinement: &Confinement);
}
```

设计要求：

- `prepare` 负责路径规范化、符号链接检查、挂载/ACL/临时目录准备；失败即失败关闭；
- `wrap` 可以返回 argv 前缀（Linux/macOS）或受限进程句柄（Windows），模型不可见；
- `classify` 必须区分**策略拒绝**、**runner 损坏**、**后端不可用**和**命令自身失败**；
- 每个结果携带 `SandboxFacts`，至少包含 backend、mode、enforcement、denied、reason；
- `cleanup` 对 Windows ACL/临时目录是必需步骤，不能只依赖进程退出。

### 4.3 审批路由矩阵

| 情况 | 路由 |
| --- | --- |
| 计划是 `Manual` 或核心硬拒绝 | 人工或直接拒绝；**永不给 AI**。 |
| 读操作、沙箱成功准备、范围在 `read-only` | `Allow` 或规则放行，不调用 AI。 |
| 命令不透明但沙箱成功准备，影响限于 `read-only`/`workspace-write` | 规则放行或 `Ask`；不再因“不透明”直接 Manual。 |
| 命令需要网络、安装、越界写入或未配置的依赖根 | 人工；或先拒绝并提示配置，不能隐式扩大范围。 |
| 符合条件的 `Ask`，AI 审批开启 | AI；`allow/normal` 放行，`high_risk/uncertain` 转人工，明确 `deny/policy_denied` 直接拒绝。 |
| AI 输出无效、请求失败、超时 | 人工并记录原因；连续格式异常按既有规则升级。 |
| 沙箱后端不可用或预检失败 | `read-only` 拒绝；`workspace-write` 转人工；绝不宿主降级。 |
| 用户显式请求更宽 `sandbox_permissions` | 一次人工确认；只对完全相同的命令/范围有效。 |

`Manual` 的语义保持不变：沙箱扩张只能改变**计划为何种风险**，不能改变**Manual 不可被 AI 覆盖**的审批规则。

### 4.4 模式、路径和范围

| 模式 | 写范围 | 读范围 | 网络 | 默认审批 |
| --- | --- | --- | --- | --- |
| `read-only` | 无（少数设备节点除外） | 工作区、系统运行时和显式只读根 | 默认关闭 | 沙箱放行，不调用 AI |
| `workspace-write` | 工作区、私有临时目录、显式可写根 | 同 read-only，加显式依赖根 | 默认关闭，按需显式开启 | 沙箱放行；构建可按规则放行 |
| `danger-full-access` | 宿主可见范围 | 宿主可见范围 | 不限制 | 仅显式选择，强提示与审计 |

规则：

- 工作区根、cwd 和额外根都必须规范化；符号链接在启动前解析并复核；
- 不把宿主 `/tmp` 直接作为可写根；私有临时目录由后端创建并在结束后清理；
- 构建依赖需要额外根时，优先**只读挂载**；需要写构建产物时，优先工作区内的构建目录；
- 网络是独立能力，不能因为“构建需要”自动放宽；安装/联网默认人工；
- 现有 build-profile 白名单保留为**快速路径和纵深防御**，但不再是唯一安全边界；
- 若未来排期，候选顺序是先以**只读范围**执行未知命令；写入被拒绝后才提示升级，再允许经过预检的工作区构建。这里只描述技术依赖，不构成 T0/T1 排期。

### 4.5 平台后端矩阵

| 平台 | 主后端 | 候选/回退 | 文件写强制 | 已知边界 |
| --- | --- | --- | --- | --- |
| Linux x64（含 musl 目标） | bubblewrap（bwrap） | Landlock + seccomp（无 userns 时） | `full`（bwrap 挂载） | bwrap 依赖 userns 且是宿主依赖；musl/容器/受限内核可能不可用；网络由 netns 控制。 |
| Windows 11 x64/MSVC | restricted token + Low IL + ACL + Job Object | AppContainer（更强、可选） | `partial` | 读侧不限制；硬链接、AppContainer ACL、父目录删除权限需要专门处理。 |
| macOS arm64 | Seatbelt `sandbox-exec` + SBPL | 无官方任意 CLI 替代；不可用则失败关闭 | 文件写可强制，读取/网络视 profile | `sandbox-exec` 已弃用但仍可用；App Sandbox 不适合任意 CLI。 |
| OpenHarmony/其他 | 未支持 | 显式 `unsupported` | 未知 | 不假设 Linux 路径、argv、fork/exec 或 bwrap 可用；失败关闭。 |

平台实现细节见 §5。

### 4.6 模型工具面

建议把“平台后端”和“命令工具形状”分开：

- 模型只使用一个平台中立的命令工具（可为现有 `command.execute` 的简化别名，例如 `shell`），参数为 `command`、`workdir`、`timeout_ms`、`run_in_background` 和通用 `sandbox_permissions` / `justification`；
- `sandbox_permissions` 只能表达 `read-only`、`workspace-write`、`danger-full-access` 的相对升权，不能携带 bwrap/ACL/SBPL 参数；
- 升权只在**实际沙箱拒绝后**允许一次；理由必填；审批绑定完全相同的命令和范围；
- 保留结构化 `command.execute` 作为内部/高级接口，但模型提示优先使用简单命令工具和原生文件工具；
- 不把“配置了某个 Linux 可执行文件”当作跨平台能力；执行器发现和探测由宿主完成。

### 4.7 原生文件与搜索工具

沙箱解决“执行安全”，工具解决“模型不必用 shell”：

| 能力 | 目标 |
| --- | --- |
| `grep` | 支持正则、alternation、大小写策略、include 过滤、分组行号和 bounded spill；优先替代 shell grep/rg。 |
| `glob` | 路径发现，包含必要的隐藏/忽略语义；排除 VCS 元数据。 |
| `read` | 行号分页、字节/行范围、元数据；替代 cat/nl/sed 读取。 |
| `write` / `edit` | 保持原子写、CAS、read-before-edit 语义；工作区写继续受现有规则/沙箱约束。 |
| `apply_patch` | 可选多文件补丁；需整份预检、逐文件版本校验和失败边界，不能因为方便而降低 CAS。 |

系统提示建议采用 DSH 式明确指令：

```text
Use the grep tool — not shell grep or rg.
Use the glob tool — not shell find.
```

但提示只是辅助；真正的改善来自工具能力和沙箱边界。

### 4.8 审计与 UI

每次命令结果至少记录：

```json
{
  "sandbox": {
    "backend": "bwrap",
    "mode": "read-only",
    "enforcement": "full",
    "denied": false,
    "reason": null
  }
}
```

审批历史应能区分：

- `规则判定 · 已允许`：沙箱/策略规则放行；
- `AI 评审 · 已允许 / 已拒绝 / 转人工`：AI 实际参与；
- `人工审批 · 未发起 AI 评审 · 核心策略要求人工审批`：Manual 直通；
- `沙箱拒绝 · 未执行`：策略拒绝，不是命令失败。

当前前端已经能区分规则、AI、人工三种来源；需要补充的是**沙箱事实**和 pending 卡片上“AI 未发起”的显式说明。

<a id="technology"></a>

## 5. 跨平台技术措施

### 5.1 Linux

候选机制：

| 机制 | 能力 | 优点 | 限制 |
| --- | --- | --- | --- |
| bubblewrap | 用户/挂载/PID/网络等命名空间 | 成熟、无需 root、可限制任意命令的文件影响；现有原型已验证 | 依赖 unprivileged userns；容器/受限内核可能禁止；启动有开销。 |
| Landlock | 文件系统 LSM | 无需 userns，内核原生，适合只读/工作区写回退 | 仅文件影响；需要内核支持（约 5.13+）；没有网络隔离；ABI 能力需探测。 |
| seccomp | syscall 过滤 | 可限制危险系统调用 | 不是路径沙箱；策略复杂；误杀工具链风险高。 |
| 容器 | 完整隔离 | 边界强 | 体积/启动/部署重；不适合每条命令；跨平台不一致。 |

建议：

1. **bwrap 为主**，保留现有挂载基础，增加任意 `bash -lc` 的 `read-only`/`workspace-write` profile；
2. **Landlock 作为无 userns 环境的回退**，只声明文件写能力，不能宣称网络隔离；
3. seccomp 只作为可选的纵深防御，不作为唯一边界；
4. 继续使用 `--unshare-net` 或显式网络策略；构建需要网络时单独确认；
5. 现有精确命令白名单保留为快速路径，但安全判断改为“沙箱是否成功准备”；
6. Linux musl 产物不假定宿主一定有 bwrap：先探测系统 bwrap，缺失时使用 Rust 内的 Landlock 后端；两者都不可用则失败关闭。bwrap 是宿主依赖，不把它静态打包进 musl 核心作为唯一方案。

### 5.2 Linux 构建依赖与输出

本次会话的构建命令使用 `/tmp/andren-deps` 和 `/tmp/andren-build`。直接套用“私有 tmpfs”会导致依赖不可见、产物消失，因此需要：

- 额外只读根：例如 `sandbox_read_roots`，`prepare` 时规范化并检查目录/挂载/符号链接；
- 额外可写根：只允许显式构建目录，或要求构建输出到工作区内；
- 不把整个宿主 `/tmp` 挂进去；
- 依赖根不存在时给出明确诊断，而不是退回人工宿主执行；
- `sudo`、`apt`、`dnf`、`brew install` 等仍人工。

### 5.3 Windows 11

候选机制：

| 机制 | 能力 | 优点 | 限制 |
| --- | --- | --- | --- |
| restricted token + Low IL + ACL + Job Object | 写限制、进程树回收 | 与开发工具兼容性较好；DSH 已有生产化参考 | 读侧不限制；硬链接、父目录删除权限、ACL 清理复杂；`partial`。 |
| AppContainer / LowBox | 文件、注册表、网络默认拒绝 | 边界更强；适合不可信命令 | 兼容性差；需要能力 SID 和 ACL；对编译器/工具链可能需要大量授权。 |
| Windows Sandbox / 容器 | 完整环境隔离 | 边界强 | 重、启动慢、不适合逐命令；系统版本/部署要求高。 |
| Job Object 单独使用 | 进程树/资源 | 易用 | 不是文件/网络沙箱，不能单独作为安全边界。 |

建议：

- 首选 **restricted token + Low IL + ACL + Job Object**，参考 DSH 的 `sandbox-windows-acl` 机制；
- 对需要更强边界的命令，提供可选的 **AppContainer** profile，但不作为默认；
- 使用 Rust 的 `windows`/`windows-sys` 调用 Win32 API；不依赖外部 `icacls` 或 PowerShell 脚本；
- ACL 授权必须可撤销、可重放、失败关闭；处理 reparse point、UNC、盘符大小写、父目录删除权限和硬链接；
- 每次进程放入 `KILL_ON_JOB_CLOSE` Job Object，确保取消/超时回收整个进程树；
- 在 Windows 11 x64/MSVC 真机上验证，不把 Linux/WSL 结果当作 Windows 证据。

### 5.4 macOS

候选机制：

| 机制 | 能力 | 优点 | 限制 |
| --- | --- | --- | --- |
| Seatbelt `sandbox-exec` + SBPL | 文件写、读、网络等策略 | 系统自带；可约束任意 CLI；DSH/其他工具采用 | 官方已弃用；无正式替代；SBPL 非公开稳定 API；需每次探测。 |
| App Sandbox | 签名应用容器 | 官方支持 | 面向 .app/entitlements，不适合任意开发 CLI。 |
| 虚拟机/容器 | 完整隔离 | 边界强 | 重、跨工具链不便。 |

建议：

- 使用 `sandbox-exec` 生成最小 SBPL：默认允许读取/执行，拒绝 `file-write*`，仅允许工作区、私有临时目录和显式根；
- 启动前探测 `sandbox-exec` 和 profile 是否被内核接受；缺失/拒绝则失败关闭或转人工；
- 处理 `/private/tmp` 与 `/tmp` 的规范化差异、符号链接和大小写；
- 网络策略独立声明；不要默认宣称已隔离网络；
- 记录“已弃用、仍可用”的平台事实，避免把 macOS 结果外推到未来版本；
- 在 Apple Silicon 真实机器上验证，不能用 Linux 交叉结果替代。

### 5.5 现成跨平台封装候选

“有没有跨平台沙箱”要分三层看：

1. **单一 OS 原语**：没有。Linux 的 bwrap/Landlock、Windows 的 AppContainer/ACL、macOS 的 Seatbelt 是不同机制，不能用一个系统调用覆盖三平台。
2. **统一抽象 + 平台后端**：有，DSH 就是这样做的；本文的 `SandboxBackend` 也是同一思路。
3. **第三方跨平台封装库/产品**：有候选，但需要区分“提供统一 API”与“已经过本项目安全审计”。

截至 2026-11-25 最接近本需求的是 [Arapuca](https://github.com/LeGambiArt/arapuca)：一个 Rust 库/CLI，声明支持 Linux、macOS、Windows，Apache-2.0，失败关闭。

| 候选 | 覆盖 | 机制（项目自述） | 对当前项目的意义 | 主要风险 |
| --- | --- | --- | --- | --- |
| Arapuca | Linux/macOS/Windows | Linux：Landlock + seccomp + cgroups v2 + 网络/PID namespace；macOS：Seatbelt；Windows：AppContainer + Job Object + restricted token | 可作为统一封装后端，减少三平台自研量；有 Rust API、C FFI、CLI | 0.x、项目较新（2026-04 创建，v0.2.9 于 2026-10）；Git-only、未上 crates.io；安全关键依赖需独立审计；Linux 走 Landlock 而非 bwrap，和现有挂载路径不同 |
| gaol | Linux/macOS/Windows | OS 级进程沙箱 | 早期的 Rust 跨平台尝试 | 维护/审计成熟度不足，不能直接作为生产依赖 |
| Chromium Sandbox | Linux/macOS/Windows | Linux namespaces+seccomp；macOS Seatbelt；Windows restricted token/job | 工业级参考实现 | C++、与 Chromium 进程模型耦合，不是 Rust drop-in；接入成本高 |
| microsandbox | 主要是 microVM/Linux guest | KVM microVM | 更强隔离的备选 | 重、启动/镜像成本高，不适合逐条本地命令；跨平台宿主能力需核实 |
| Wasmtime/WASI | 跨平台 | WebAssembly 能力沙箱 | 适合 PTC/WASM 程序 | 不能运行 g++/cmake 等原生构建工具；不能替代 OS 进程沙箱 |

Arapuca 的具体资料：

- 许可证 Apache-2.0；Rust 1.85+；Linux 5.13+；macOS 需要 `sandbox-exec`；Windows 10+ 64-bit；
- README 声明 fail-closed，并提供 Linux/macOS/Windows 发布资产与 cosign 签名；
- Linux 侧是 Landlock/seccomp/cgroups，不是 bwrap；因此不能把现有 bwrap profile 直接视为同一种后端；
- 它有路径 allowlist、网络 namespace/proxy、PTY、审计事件等能力，和本文所需的 `read-only`/`workspace-write` 语义接近；
- 但它是**第三方 0.x 安全组件**，不能仅凭 README 宣称生产可用；必须做源码审计、依赖审计、三平台原生测试和逃逸测试。

结论：

- **有跨平台封装候选，但没有“拿来即用且已证明安全”的跨平台沙箱。**
- Arapuca 已作为 **S0 调研/审计对象**评估；它能减少未来三平台自研量，但当前未通过本项目的采用门槛，**不触发试点或集成**；
- 未来若明确排期，可保留 §5.1～§5.4 的自研后端路线，或按评估报告的门槛重新评审 Arapuca；
- 无论采用哪种，模型 schema、审批语义、失败关闭和审计事实仍由本项目控制，不能把第三方库当成安全证明或权限来源。

**S0 评估结果（2026-11-25）**：已完成对本地 `reference/arapuca` HEAD `f1f9574` 的源码、测试、CI、平台分支和供应链审计。结论为**暂不采用为生产依赖**：Linux 测试质量较好，但存在非三大平台 `Other` 后端无 OS 隔离、Linux 部分 Landlock 继续执行、Windows 默认网络语义不一致、Strict 拒绝构建所需 chmod，以及 Windows/macOS 缺 CI 端到端证据等阻断项。详见 [Arapuca 0.2 评估报告](arapuca-evaluation-20261125.md)。该结论不触发 S1、试点或集成；沙箱整体仍按下文“未排期”处理。

### 5.6 跨平台统一规则

1. **能力探测优先于配置猜测**：启动/会话创建时探测后端、模式、enforcement、拒绝方言；
2. **模型 schema 不含平台 CLI**：只暴露 `read-only`/`workspace-write`/`danger-full-access` 和通用升权字段；
3. **失败关闭**：探测失败、runner 损坏、ACL/SBPL 准备失败都不降级宿主；
4. **统一结果词汇**：`denied`、`runner_failed`、`unavailable`、`unknown` 不与命令非零退出混淆；
5. **路径与编码**：使用平台原生路径 API；Windows 处理 UNC/大小写/reparse，macOS 处理 `/private` 别名，Linux 处理符号链接/挂载；
6. **测试矩阵**：Linux x64 为当前必测；Windows 11 x64/MSVC 和 macOS arm64 至少完成能力探测、只读、工作区写、越界拒绝和清理；没有证据就不宣称支持。

### 5.7 OpenHarmony 和其他目标

- 不假设 bwrap、`sandbox-exec`、ACL、fork/exec、`/proc` 或 Linux 路径布局可用；
- 后端返回 `unsupported` 时，策略转人工或拒绝，不能静默执行；
- 现有 [平台矩阵](../02-system-specification/platform-matrix-20261031.md) 的四目标约束不变；沙箱设计先覆盖 Linux/Windows/macOS，OpenHarmony 单独验证。

<a id="quickjs"></a>

## 6. QuickJS-NG 专项评估

### 6.1 它能解决什么，不能解决什么

QuickJS-NG 是一个可嵌入的 JavaScript 引擎，可以作为模型生成程序的执行基底，用于类似 DSH `run_code` / PTC 的**工具编排**：

- 模型写一段 JS，调用宿主提供的 `tools.*` 绑定，减少多轮 shell 管道；
- 引擎本身可限制内存、栈和执行时间，适合运行模型生成的小程序；
- 但它**不是 OS 沙箱**：它不能限制宿主绑定背后的文件、网络或子进程；安全边界仍必须由 bwrap/ACL/Seatbelt 提供。

因此：

- 不能用 QuickJS 替代沙箱；
- 不能用 QuickJS 决定审批（审批策略应保持 Rust 类型化）；
- 可以用它作为“减少复杂 shell、批量调用工具”的 PTC 层，前提是宿主绑定严格白名单。

### 6.2 Rust 绑定与跨平台

公开资料（实施前需在目标 CI 复核版本）：

- [`rquickjs`](https://github.com/delskayn/rquickjs) 是 QuickJS-NG 的高层 Rust 绑定，提供安全封装和异步集成；
- [`libquickjs-ng-sys`](https://crates.io/crates/libquickjs-ng-sys) 提供 FFI/嵌入式绑定；
- [QuickJS-NG 支持平台](https://quickjs-ng.github.io/quickjs/supported_platforms/) 声明 Linux（glibc/musl）、macOS 11+、Windows 7+/VS 2022/Clang；
- [`rquickjs` crates.io](https://crates.io/crates/rquickjs) 当前版本需锁定并复核 MSRV/构建特性；
- 另有纯 Rust 的 [`sandbolt`](https://crates.io/crates/sandbolt)（QuickJS-NG 移植）作为候选，但成熟度/维护性需单独评估。

潜在收益：

- 不引入 Node 运行时，跨平台二进制更容易控制；
- 启动快、体积小，适合每次工具编排；
- 可为 `run_code` 提供统一跨平台执行层。

成本与风险：

- 需要 C11/CMake 或内嵌 C 源构建；Windows MSVC、macOS Clang、Linux musl 都要独立验证；
- FFI/`unsafe` 与引擎安全边界需要审计；
- 宿主绑定若暴露文件/命令能力，必须逐个白名单，不能把宿主对象直接注入；
- 引擎超时/内存上限不等于进程/文件隔离；
- 版本升级、异步 Promise、取消和栈/堆限制需要测试；
- 二进制体积和符号/调试信息需要评估。

### 6.3 结论

**暂不把 QuickJS-NG 列入关键路径。** 在沙箱未决、未排期期间，不把 QuickJS-NG 作为替代方案；如果后续决定增加 PTC/`run_code`，再以 `rquickjs`/`libquickjs-ng-sys` 做跨平台 spike，并以“宿主绑定白名单 + OS 沙箱”双边界设计。QuickJS 不能成为“用 JS 绕过 shell 审批”的理由。

<a id="phases"></a>

## 7. 候选技术顺序（未排期）

以下 T0～T3 是**技术依赖分组，不是需求优先级、里程碑或排期承诺**；整体低于既定平台适配，未获排期前不启动。S0 已完成的 Arapuca 评估也不触发后续步骤。

| 技术分组 | 内容 | 目标/出口 |
| --- | --- | --- |
| T0 | 任意**只读**命令进入 OS 沙箱；`bash -lc` 不再因不透明直接 Manual | 当前会话约 33 次只读检查 + 3 次 Git 只读是主要收益；具体命令按只读运行，缺少系统挂载/依赖时显式失败，不退回宿主；越界写拒绝。 |
| T1 | `workspace-write` 任意命令、构建依赖/输出根、私有临时目录 | 覆盖当前约 9 次构建/编译；`sudo`/`apt` 仍人工。 |
| T1 | `grep` 正则/大小写/include、`glob`、行号读取；提示“用 grep/glob 不用 shell” | 减少 shell 搜索和分段读取；不依赖正则沙箱。 |
| T2 | 简单 `shell` 工具、通用 `sandbox_permissions`、`apply_patch`、终端/PTY | 改善模型工具形状和多文件编辑；不改变安全边界。 |
| T2 | 沙箱事实 UI、pending AI 未发起说明、必要的 AI advisory | 让用户知道“谁批准/谁未参与”；AI 不获得 Manual 覆盖权。 |
| T3 | QuickJS-NG/PTC 评估与实现（可选） | 减少复杂编排；仍以 OS 沙箱为执行边界。 |

技术调研顺序（每步都以“能否失败关闭”为门槛，不以演示成功代替安全证据）：

| 顺序 | 调研/原型 | 产物 | 通过条件 |
| --- | --- | --- | --- |
| S0 | Arapuca 等跨平台封装的源码/依赖/许可/三平台行为审计 | 已完成：暂不采用报告（不启动集成 spike） | 评估发现非三大平台 fail-open、Linux 部分 Landlock、Windows 网络语义和构建 profile 等阻断项；保留为条件性候选，不触发 S1。 |
| S1 | Linux 任意只读 `bash -lc` 的 bwrap profile | 可重复的只读/越界拒绝/失败关闭测试 | 系统工具可用；写入被拒；bwrap 缺失时不宿主回退。 |
| S2 | Linux 工作区写 + 额外只读依赖根/构建输出根 | 构建/测试原型与路径检查 | 依赖可见、产物保留、越界写拒绝；不宽挂 `/tmp`。 |
| S3 | Windows 11 restricted token/ACL 与 AppContainer 对比 | Windows 11 x64/MSVC 原型与兼容性记录 | 只读/工作区写、父目录删除、Job Object 回收、ACL 清理；不宣称读隔离。 |
| S4 | macOS Seatbelt profile | arm64 原型与 `sandbox-exec` 能力探测 | 只读/工作区写、`/private/tmp` 处理、缺失失败关闭；记录弃用风险。 |
| S5 | `grep` 正则/大小写/include 与输出预算 | 工具 schema/测试/性能数据 | 覆盖常见 `grep -n`/`grep -E` 场景，超限有界，不引入 ReDoS。 |
| S6 | QuickJS-NG `rquickjs` 跨平台 spike（可选） | MSVC/macOS/musl 构建与最小 PTC 绑定 | 无文件/网络默认能力；超时/中断可控；不以引擎边界代替 OS 沙箱。 |

不建议的顺序：

- 先给 Manual 加 AI 预审：只增加延迟和误导，不减少人工审批；
- 先加一个没有沙箱的简单 `bash` 工具：会把更多命令送进 Manual；
- 先照搬 DSH Auto review 的 Full access 放行：与当前安全模型冲突。

<a id="acceptance"></a>

## 8. 验收

### 8.1 未来排期后的最小验收（示例，不是当前承诺）

1. `bash -lc 'grep ...'` 在 `workspace-write` 下以只读沙箱执行，审批记录为规则放行（不再 `core_manual_policy`），不调用 AI；
2. `bash -lc 'printf x > ../outside'` 被沙箱拒绝，宿主没有写入，结果为 `denied` 而不是命令失败；
3. bwrap/Seatbelt/ACL 不可用时，`read-only` 拒绝，`workspace-write` 转人工；不得宿主降级；
4. `sudo`、`apt`、网络安装仍人工；
5. 现有 `file.read/write/edit` 的 CAS、路径、审计和回放回归通过；
6. `Manual`、硬拒绝永不被 AI 覆盖的测试保持不变；
7. 审计/UI 显示 backend、mode、enforcement、denied，以及“AI 未发起”或“AI 决策”；
8. 模型 schema 不含任何平台 CLI 参数。

### 8.2 跨平台验收

| 平台 | 最小证据 | 未达成时的状态 |
| --- | --- | --- |
| Linux x64 | bwrap 只读/工作区写、越界拒绝、不可用失败关闭、进程回收 | 当前只读原型通过，尚非产品验收 |
| Windows 11 x64/MSVC | 受限令牌 + ACL 工作区写/只读、父目录删除边界、Job Object 回收、ACL 清理 | 未实现，标 `unsupported`/人工 |
| macOS arm64 | `sandbox-exec` profile 只读/工作区写、越界拒绝、`/private/tmp` 规范化、缺失失败关闭 | 未实现，标 `unsupported`/人工 |

不以 Linux、WSL、QEMU 或交叉编译结果替代 Windows/macOS 原生证据。

<a id="open-questions"></a>

## 9. 待研究问题

1. Linux 目标环境是否普遍允许 unprivileged userns；bwrap 不可用时 Landlock ABI/写范围/网络策略如何降级；
2. Windows 11 上 restricted token + ACL 对 MSVC、Git、CMake、xmake、杀毒/EDR 的实际兼容性；AppContainer 是否值得作为可选强模式；
3. macOS `sandbox-exec` 在目标最低版本是否仍可用；SBPL 网络/读策略的工具链兼容性；
4. 额外依赖根/构建输出根的配置模型与 UI；如何避免把宿主 `/tmp` 变成侧信道；
5. 沙箱准备/启动的性能预算；批量命令是否复用准备结果；
6. 取消/超时/进程树回收在三个平台的一致性；
7. `grep` 正则引擎选择（Rust `regex`、ripgrep 子进程或内置引擎）及 ReDoS/输出预算；
8. `apply_patch` 的跨文件事务/CAS 边界；
9. QuickJS-NG 的 MSVC/macOS/musl 构建矩阵、二进制体积与安全审计；
10. 审批 UI 如何表达 `full`/`partial`/`unsupported`，避免把“部分强制”误报为完整沙箱。

<a id="references"></a>

## 10. 参考

当前实现：

- [`src/tools/backend/workspace_sandbox.rs`](../../src/tools/backend/workspace_sandbox.rs)：当前窄范围 bwrap profile；
- [`src/tools/backend.rs`](../../src/tools/backend.rs)：计划风险、规则放行和拒绝原因；
- [`src/runtime/tool_loop.rs`](../../src/runtime/tool_loop.rs)：Manual 先于 AI 的路由；
- [`src/tools.rs`](../../src/tools.rs)：工具 schema、字面量 `file.search`；
- [工作区工具](workspace-tools.md#workspace-command-sandbox)：当前命令隔离契约；
- [待办 UX-23-EXEC](../01-functional-requirements/todo.md#feedback-20261123)：当前已有窄范围隔离的排期状态。

DSH（外部参考实现 `deepseek-harness` 模块对照）：

- `packages/bundle/base/cordis.patch.yml`：默认 `workspace-write`、`ask`、bash 和原生工具；
- `packages/shell/tool-bash`：bash 工具、后台 job、升权；
- `packages/shell/bash-sandbox`：任意 bash 的文件沙箱；
- `packages/fs/tool-fs`：read/write/edit/apply_patch；
- `packages/fs/tool-fs-search`：glob/grep 正则；
- `packages/fs/fs-sandbox`：工作区文件写围栏；
- `packages/interaction/permission-presets`：沙箱与审批的预设组合；
- `packages/experimental/auto-review`：实验性、默认关闭的逐调用审查；
- `packages/sandbox/sandbox-local`：bwrap/Landlock/Seatbelt 后端；
- `packages/sandbox/sandbox-windows-acl`：Windows restricted token/ACL 机制。

外部资料：

- [Bubblewrap](https://github.com/containers/bubblewrap)
- [Linux Landlock](https://docs.kernel.org/userspace-api/landlock.html)
- [Arapuca（跨平台 Rust 进程沙箱候选）](https://github.com/LeGambiArt/arapuca)
- [Arapuca releases](https://github.com/LeGambiArt/arapuca/releases)
- [Gaol（早期跨平台 Rust 沙箱）](https://gitlab.redox-os.org/njskalski/gaol)
- [Chromium Sandbox](https://chromium.googlesource.com/chromium/src/sandbox/)
- [`microsandbox`](https://crates.io/crates/microsandbox)
- [Wasmtime](https://wasmtime.dev/)
- [Windows AppContainer 隔离](https://learn.microsoft.com/en-us/windows/win32/secauthz/appcontainer-isolation)
- [Windows restricted tokens](https://learn.microsoft.com/en-us/windows/win32/secauthz/restricted-tokens)
- [Windows Job Objects](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)
- [Apple App Sandbox](https://developer.apple.com/documentation/security/app_sandbox)
- [QuickJS-NG 支持平台](https://quickjs-ng.github.io/quickjs/supported_platforms/)
- [`rquickjs`](https://github.com/delskayn/rquickjs)
- [`libquickjs-ng-sys`](https://crates.io/crates/libquickjs-ng-sys)
- [`rquickjs` crates.io](https://crates.io/crates/rquickjs)
- [`sandbolt`](https://crates.io/crates/sandbolt)
