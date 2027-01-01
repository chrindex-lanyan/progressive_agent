# JavaScript 脚本工具评估

**提案，尚未接入 PA。** 本文基于 v0.2.41，供实现和审核脚本插件时使用。目标是让模型在 Windows、Linux 和 SSH 工作区用同一段 JavaScript 处理多份数据，只把必要结果送入上下文。[任务顺序和验收条件](todo.md)单独维护。

## 什么时候值得用脚本

例如要把多个模块的测试报告与构建日志关联，只返回失败用例和耗时。脚本可以就地读取、过滤、计算，再返回一张小表。若只是查找一处字符串，原生搜索通常更直接。构建、Git、测试以及依赖项目虚拟环境的操作继续使用命令。Linux 开发机已有 Bash 或 Python 时按任务选择。

| 方案 | 收益和代价 | 取舍 |
| --- | --- | --- |
| Rust 嵌入 QuickJS-NG | 可选择性注册宿主函数，两端共用 JS 语义。构建时需编译 C 源码 | 首选。通过 [rquickjs](https://docs.rs/rquickjs/0.15.0/rquickjs/) 绑定 Rust 函数 |
| 随包提供 Python | 标准库丰富。官方 [Windows x64 嵌入包 3.14.4](https://www.python.org/downloads/release/python-3144/) 约 11.5 MiB，尚不含额外依赖和 Linux 运行时 | 继续利用已有执行器，暂不随包分发 |
| 仅在 PA 主机执行脚本 | 少集成一端，但循环读远端文件可能产生大量 SSH 往返 | 多文件任务优先在工作区端完成 |

参考快照中，Codex 的 `code-mode-runtime`（`3f187e92b4`）按启用清单绑定工具，DSH 的 `ptc-runtime`（`a27af8b272`）区分程序执行与宿主函数，ZCode 的 `docs/preinstalled-tools/python.md`（`82a618d4`）将插件 Python 与用户环境分开。PA 首版只借鉴按需提供能力、就地处理结果和保留项目环境的做法。

## 一个工具，两个执行端

```text
模型提交代码
  └─ Core 核对本次工具清单、插件状态和权限，记录调用
      ├─ 本地工作区 → 内置 JS 插件进程 → 本地文件接口
      └─ SSH 工作区 → SSH 插件 → pa-helper → 远端文件接口
两端使用同一个 Rust 库 pa-js-runtime，向 Core 返回有限结果或明确错误。
```

**共享层。** 每次调用创建新的 JS 上下文。共享库负责执行异步函数体、注册 Rust 函数、执行中断、结果序列化和错误定位。文件、路径和系统信息由执行端提供。只暴露本次允许的操作。QuickJS-NG 的 [命令行标准库](https://quickjs-ng.github.io/quickjs/stdlib/)与引擎分开，首版不加载可执行进程或访问任意宿主路径的模块。

**本地。** 沿用[预置插件管理](../../src/plugin_registry.rs)和[插件调用流程](../../src/runtime/plugin_tools.rs)。普通插件能获得本地目录，目录本身无法限制文件访问。Rust 绑定应复用[现有文件读取逻辑](../../src/tools/backend/files.rs)的路径、权限、大小和编码语义。优先抽取两端确实需要的操作，避免第三套文件规则。

**SSH。** 普通工具插件拿不到远端目录。Core 仅为启用且来源可信的内置插件选择远端路径，经 [SSH 插件](../../plugins/ssh/src/lib.rs)发送整段代码。helper 在远端复用[读取](../../crates/pa-remote-helper/src/fs_ops.rs)与[搜索](../../crates/pa-remote-helper/src/search.rs)，不逐文件往返。优先验证由同一个 helper 二进制启动短生命周期子进程，主进程沿用[后台分发](../../crates/pa-remote-helper/src/linux.rs)处理心跳、取消和退出。无需另装 Node.js 或另发一份 JS 插件。沿用现有 helper 版本握手。断线时报告中断，不在本地同名目录重跑。

一次提交可以包含多次文件操作。只把脚本输入、必要审计信息、有限返回值和错误送回 Core。验收时同时测量模型输入量、实际 SSH 传输量和端到端耗时，避免把工具调用次数减少误当作性能提升。

## P0 · 只读能力和模型指引

以下名称是接口草案。沿用插件 ID `js`、工具名 `run`，预计模型看到 `plugin_js__run`。只要求 `code`，允许顶层 `await` 和 `return`。省略执行器、工作区地址和权限参数，由当前会话决定。

| 能力 | 首版范围 |
| --- | --- |
| JavaScript 原生 | 字符串、正则、数组、Map、Set、JSON、Date、Promise、TypedArray。最终返回可序列化的值 |
| `pa.fs` | 文本读取、目录列表、元数据、glob 匹配和内容搜索。分页或超限必须可见，避免拿部分内容做全量统计 |
| `pa.path` 和编码 | 按工作区平台处理路径，提供 UTF-8 和 Base64 转换 |
| `pa.system` | 执行端平台、架构、工作目录和时区等基本信息，不暴露宿主环境变量 |

### 工具、help 和 Skill 各写什么

常驻说明只交代运行环境、调用方式和查阅入口。示例文案如下。

> Run JavaScript in the current workspace. Use await and return. Read files with pa.fs. No Node.js APIs. Use help for examples.

调用 `help` 时传入 `{"names":["plugin_js__run"]}`。仅在[本次请求可见的工具](../../src/runtime/plan_tools.rs)中补充函数签名、返回值、部分结果和一段最小示例。核对各 Provider 实际使用的名称与参数，不修改已冻结的历史请求。

```js
const rows = []
for (const path of ["src/main.rs", "src/lib.rs"]) {
  const text = await pa.fs.readText(path)
  rows.push({ path, count: (text.match(/TODO/g) ?? []).length })
}
return rows
```

示例假设两份文件都可完整读取。读取失败或超过限制时指出文件和原因，不能默认为零。将来如提供 [Skill](../../src/runtime/skills.rs)，只放跨文件关联、日志聚合和工具选择示例。Skill 无需预先选中，也不授予权限。常驻说明、帮助、错误提示和 Skill 中的示例要在同一版本运行时验证。

### 权限、退出与恢复

- 注册和执行均沿用现有可见性。只读团队成员当前不提供插件工具，不能因首版只读而放开该限制。插件禁用后，两端都不能继续发起新调用。
- 限制执行时间、内存、调用栈和返回大小。JS 中断和正在执行的 Rust 文件操作需要分别响应取消。验收须覆盖死循环、超大结果、断线、超时及取消后的下一次调用。
- 目前[崩溃恢复](../../src/runtime/recovery.rs)可能把已启动、缺回执的普通插件归为结果未知。应从持久化的执行计划识别受信且确实只读的阶段，记为读取中断。不能凭工具名推断旧记录或将来的写入一定无副作用。

首版不提供直接写入、网络、Shell、npm、持久 REPL、通用插件反向调用或新的审批模式。

## P1 · 待评审的两项扩展

### 文件修改

建议先让 JS 计算修改方案，文件发布交给 Core。读取时由 Rust 绑定记录文件版本。现有[版本推断](../../src/runtime/tool_loop.rs)看不到脚本内部读取，保存前临时读取最新摘要会掩盖并发冲突。

1. 脚本返回有界的目标清单和内容或补丁。新增文件按创建处理，覆盖已有文件使用读取时的版本。超限或计划不完整时不发布。
2. Core 按原有[本地](../../src/tools/backend/files.rs)和[远端](../../src/workspace_backend/remote_tools.rs)文件操作逐项准备、授权和提交。生成方案不产生写入授权，权限模式不允许的修改不能提交。
3. 保留逐文件回执，区分已确认、失败、未知和未执行，不承诺跨文件事务。中途断线不自动重放。让[会话改动列表](../../plugins/webui/static/views/turn-changes.mjs)识别已确认的脚本写入并展示差异，不伪造模型调用。

### 网络数据输入

候选方案是预先声明所需 URL，由 PA 主机沿用 [web.read 的授权](../../src/runtime/web_read_tools.rs)和[网络访问逻辑](../../src/web_read.rs)，核对公开目标、重定向、代理、超时和取消。只向脚本传入已批准的有限结果。现有网页正文会经过提取与截断，需要完整 JSON 时应明确取得完整数据或返回不完整错误。

SSH 场景下把主机获取的数据送往远端是另一项数据传输。实施前需确定如何告知用户、何时允许传输。远端直接联网、动态 `fetch`、上传和外部写入另行讨论。沿用原有命令网络隔离，不向远端注入本机代理。

## 已验证的范围

独立样例采用 Rust 1.95.0、`rquickjs 0.15.0` 默认特性和 thin LTO。实测依赖 `rquickjs-sys 0.15.0` 的头文件标识 QuickJS-NG 0.18.0。实际选用的引擎版本应以依赖锁和源码为准。

| 目标 | 独立程序字节 | zlib 默认压缩字节 | 验证情况 |
| --- | ---: | ---: | --- |
| Windows x64 MSVC | 1,270,272 | 628,117 | 本机编译运行，12 次均触发中断，截止时间设为 30 ms |
| Linux x86_64 musl | 1,573,792 | 769,432 | Windows 交叉编译，Linux 虚拟机运行通过 |
| Linux ARM64 musl | 1,410,832 | 721,077 | 交叉编译和 ELF 架构检查通过，尚未执行 |

样例用 Rust 函数返回两段固定中文文本，JS 通过 `await` 读取，用正则统计 TODO，再经 Map 和 JSON 返回 2 和 1。Windows 从初始化到结果返回的中位数为 1.846 ms。中断测试仅检查无限循环能否停止。测试未覆盖真实文件、异步网络、SSH 工具调用或进程启动耗时。三个样例压缩后约 2.02 MiB，实际包增量需同配置对照测量。

默认上下文未提供 `process`、`require`、`fetch`、`Intl`、`TextEncoder` 和 `URL`。基础日期、Promise 和 Rust 函数绑定已验证。[运行时资源限制](https://docs.rs/rquickjs/0.15.0/rquickjs/struct.Runtime.html)应结合最终选用的分配器复测。

### 构建与交付

[预生成绑定](https://docs.rs/rquickjs/0.15.0/rquickjs/)覆盖三个目标，但 [cc-rs](https://docs.rs/cc/latest/cc/) 仍需编译引擎 C 源码。Windows 仅装 Rust 目标和 `rust-lld` 时，两种 musl 编译均因缺少 C 交叉编译器失败。样例用 Zig 0.14.1 提供 `zig cc -target <架构>-linux-musl` 和 `zig ar`，Rust 仍用 `rust-lld`。测试中需避免 cc-rs 追加 Zig 不接受的 Rust 目标三元组。这是构建端依赖，使用者无需安装 Zig。

下一步用实际 helper 验证目标专属构建参数，或由 Linux 构建节点提供同版本的预构建 helper。核对 [Windows 打包](../../scripts/pack_windows.py)、[Linux 打包](../../scripts/pack_release.py)、[桌面运行时清单](../../desktop/scripts/stage-runtime.py)和[可执行文件列表](../../desktop/shell-core/src/runtime.rs)。验证 Linux 桌面释放插件后可执行、两种 helper 均可部署，并补齐第三方许可清单。
