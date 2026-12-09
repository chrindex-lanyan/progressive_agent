# 插件接口文档（Plugin API Reference）

Progressive Agent 通过**本地清单（`plugin.json`）+ 独立子进程 + JSON-RPC 2.0** 托管和调用插件。本文面向需要查阅协议契约的 Core 维护者与外部插件作者，汇总插件清单规范、能力声明、配置 Schema、管理/托管 RPC 以及四类运行时线协议的权威定义。

> 若需从零编写并接入一个可运行插件，请配合阅读[插件适配指南](../05-plugin-adaptor-guide/plugin-adaptor-guide.md)。

---

## 1. 架构定位与职责边界

### 1.1 结构：三类插件与核心组件

Core 严格收敛插件类型为以下三类（定义见 [src/plugin_registry.rs](../../src/plugin_registry.rs)），拒绝未知类型（如已废除的 `preview`）：

| `kind` | 定位 | 典型实例 | 是否允许 `display_aware: true` |
| --- | --- | --- | --- |
| `ingress` | **接入与展示层**：承载操作者前端、鉴权与文件/结果可视化渲染，经 JSON-RPC 桥接 Core | 内置 `webui`（[plugins/webui](../../plugins/webui/Cargo.toml)） | 是 |
| `provider` | **模型与搜索协议适配**：将 Core 请求转发到外部模型/搜索服务，由 Core 持有凭据、重试与超时控制 | [python-deepseek](../../plugins/python-deepseek/plugin.json) | 否（强制 `false`） |
| `tool` | **面向模型的纯工具**：向主模型暴露结构化工具（如文档解析、领域查询、外部系统集成） | [python-documents](../../plugins/python-documents/plugin.json) | 否（强制 `false`） |

**核心红线 — 展示解耦**：Core 与非 `ingress` 插件对界面渲染、文档页面排版或图片显示完全无感知。Core 最多按文件后缀名提供纯静态媒体类型标注（`classify_media_by_extension`），所有界面预览与编辑职责归接入层（例如 WebUI 的纯 Rust/JS 查看器与可选专用 Python 3 venv）。

```text
                       ┌───────────────────────────────────────────────┐
                       │                 Core / Host                   │
  浏览器 / 客户端 ◄────┼──► Host (Ingress 托管) ◄── stdio / loopback ──┼──► 内置 WebUI (受保护)
                       │         │                                     │
                       │    PluginRegistry (<data_dir>/plugins/)       │
                       │    - registry.json (0600, 原子写, CAS)         │
                       │    - <id>/config.json (0600, 密钥读取脱敏)     │
                       │         │                                     │
                       │    PluginSupervisor                           │
                       │    ├── daemon 进程托管 (bootstrap / ready / 日志环)
                       │    └── oneshot 工具路由 (tool.invoke, setpgid 超时回收)
                       └───────────────────────────────────────────────┘
```

### 1.2 过程与关系

1. **安装与持久化**：外部插件目录经 `plugin.inspect` 预检通过后，由 `plugin.install` 写入 `<data_dir>/plugins/registry.json`（权限 `0600`，临时文件原子替换），并记录 `plugin.json` 的 SHA-256 摘要。
2. **独立配置**：每个插件的用户配置保存在 `<data_dir>/plugins/<id>/config.json`（`0600`），写入时按清单中的 `config_schema` 强校验；读回时 `secret: true` 字段一律脱敏为占位状态，不会把明文密钥返给前端。
3. **热协调**：在托管模式（`supervised: true`）下，执行 `install / uninstall / enable / disable / update / config.set` 后，`PluginSupervisor` 自动对目标插件执行协调（重启变更后的 `daemon` 或更新 `oneshot` 规格），不再要求重启整个 Core。内置 `webui` 受保护，始终由 [src/host.rs](../../src/host.rs) 独立托管。

---

## 2. 插件清单规范（`plugin.json`）

插件源码目录根路径必须包含 UTF-8 编码的 `plugin.json`（大小上限 **256 KiB**；系统最多同时安装 **64** 个插件）。

### 2.1 顶层字段定义

| 字段 | 类型 | 必填 | 默认值 | 校验与硬限制 |
| --- | --- | --- | --- | --- |
| `id` | `string` | 是 | — | 仅限小写字母、数字、`-`、`_`，首字符须为字母或数字，长度 `1..=64`；不可使用保留 ID `webui` |
| `name` | `string` | 是 | — | 展示/逻辑名，非空、无控制字符 |
| `version` | `string` | 是 | — | 版本字符串（推荐 SemVer，如 `"0.1.0"`） |
| `kind` | `string` | 是 | — | 仅允许 `"ingress"`、`"provider"`、`"tool"` |
| `title` | `string` | 否 | `name` | 面向界面的友好标题 |
| `description` | `string` | 否 | — | 简短功能描述 |
| `platform` | `string[]` | 否 | 全平台 | 声明支持的平台列表（如 `["linux", "windows"]`） |
| `command` | `string` | 是 | — | 可执行文件名或路径；以 `./` 或 `../` 开头时按插件源码目录 `source_dir` 显式解析 |
| `args` | `string[]` | 否 | `[]` | 启动参数数组，最多 **128** 项，单项 ≤ **4096 B**，直接透传不经 Shell |
| `env_allowlist` | `string[]` | 否 | `[]` | 允许从宿主继承的环境变量名白名单，最多 **64** 项（其余环境变量在子进程启动前经 `env_clear()` 全部清空） |
| `capabilities` | `string[]` | 否 | `[]` | 插件能力标识标签，最多 **64** 项 |
| `lifecycle` | `string` | 否 | `"daemon"` | `"daemon"`（常驻后台进程）或 `"oneshot"`（按次请求拉起） |
| `autostart` | `boolean` | 否 | `true` | `daemon` 插件随 Core 启动自动拉起（`oneshot` 忽略） |
| `restart_policy` | `string` | 否 | `"on_failure"` | `"on_failure"`（非零退出重试）、`"never"`（不自动重启）、`"always"`（任何意外退出均重试） |
| `max_restart_attempts` | `integer` | 否 | `3` | 连续崩溃最大重启次数，范围 `0..=20`；耗尽后进入终态 `failed` |
| `shutdown_timeout_ms` | `integer` | 否 | `3000` | 停止时 `SIGTERM` 到 `SIGKILL` 的等待上限，范围 `100..=30000` ms |
| `startup_grace_ms` | `integer` | 否 | `250` | 无显式 `plugin.ready` 时，存活超过该时长即视为 `running`，范围 `0..=30000` ms |
| `config_schema` | `object` | 否 | — | 插件独立配置 JSON Schema 子集（见 [2.3 节](#config-schema)），WebUI 据此自动生成表单 |
| `provides` | `object` | 否 | 空声明 | 声明提供的模型工具、媒体类型与模型服务商（见 [2.2 节](#provides-schema)） |

<a id="provides-schema"></a>

### 2.2 能力声明（`provides`）与工具命名规则

`provides` 让 Core 与前端在不执行插件代码的前提下了解其能力边界，并通过 `capabilities.manifest` 汇总暴露：

```json
{
  "provides": {
    "display_aware": false,
    "media_types": [".pdf", ".docx"],
    "tools": [
      {
        "name": "extract_summary",
        "description": "提取目标文件的结构化摘要。",
        "parameters": {
          "type": "object",
          "properties": {
            "path": { "type": "string" }
          },
          "required": ["path"],
          "additionalProperties": false
        },
        "read_only": true,
        "timeout_ms": 30000,
        "builtin_backed": false
      }
    ],
    "providers": [
      {
        "id": "my-gateway",
        "protocol": "open_ai",
        "default_base_url": "https://api.example.com/v1",
        "supports_web_search": false
      }
    ]
  }
}
```

- **`tools`**（最多 **32** 项，单条 `parameters` Schema ≤ **16 KiB**）：
  - `name`：仅限小写字母、数字和 `_`，首字符须为小写字母，长度 `1..=64`。
  - **线工具名（`wire_name`）**：Core 自动分配无冲突名称 `plugin_<sanitized_id>__<tool_name>`（`id` 中非字母数字字符替换为 `_`，例如插件 `my-tools` 的 `lookup` 映射为 `plugin_my_tools__lookup`）。
  - `read_only`（默认 `false`）：`false` 表示可能产生外部写入或副作用；在只读（`read-only`）会话中会被策略直接拦截（`plugin_tool_write_blocked_read_only`），失败时记为 `effect: "unknown"`。
  - `timeout_ms`（默认 `30000`，范围 `100..=120000`）：单次调用超时上限。
  - `builtin_backed`（默认 `false`）：设为 `true` 时表示该工具仅用于文档化 Core 已内置路由的 worker（如 `python-documents`），不会重复向模型注册 `plugin_<id>__<name>`。
- **`media_types`**（最多 **64** 项）：声明可处理的扩展名或媒体类型（如 `".pdf"`）。
- **`providers`**（最多 **8** 项）：`protocol` 仅限 `"deep_seek"`、`"open_ai"`、`"open_ai_responses"`、`"anthropic_messages"`、`"custom"`。
- **`display_aware`**（默认 `false`）：仅 `kind == "ingress"` 允许设为 `true`；`tool` / `provider` 设为 `true` 会在清单校验阶段被拒绝。

<a id="config-schema"></a>

### 2.3 配置 Schema 子集（`config_schema`）

Core 在 `plugin.inspect` 与 `plugin.config.set` 时校验配置，支持以下确定性 JSON Schema 子集（最多 **64** 个属性，单份配置文件 ≤ **256 KiB**）：

- 顶层：`type` 必须为 `"object"`，必须包含 `properties` 对象，可选 `required`（字符串数组）与 `additionalProperties`（布尔值）。
- 属性类型（`type`）：`"string"`、`"integer"`、`"number"`、`"boolean"`、`"array"`（数组元素目前仅支持 `"items": {"type": "string"}`，最多 **256** 项，单项 ≤ **4096 B**）。
- 属性约束：可选 `title`、`description`、`default`、`enum`（`1..=64` 项）、`minimum` / `maximum`、`minLength` / `maxLength`。
- 密钥标记：`"secret": true` 仅允许用于 `type: "string"`。保存后在 `plugin.config.get` 中永不返回明文（仅返回是否已设置标记）；后续 `plugin.config.set` 未传该字段时保留原密钥，传 `clear_secrets: ["api_key"]` 时显式清除。

---

## 3. Core 插件管理与托管 RPC

所有插件管理接口在独立 Core 模式下使用 `plugin.*` / `capabilities.manifest`，在多工作台 Host 模式下同步提供 `workbench.plugin.*` / `workbench.capabilities.manifest`（行为与参数一致，见 [src/plugin_registry.rs](../../src/plugin_registry.rs) 与 [src/plugin_supervisor.rs](../../src/plugin_supervisor.rs)）。

### 3.1 RPC 方法索引

| 方法（独立 Core / 工作台 Host） | 关键参数 | 说明与并发控制 |
| --- | --- | --- |
| `plugin.list` / `workbench.plugin.list` | `{}` | 列出已安装插件（含内置受保护 `webui`）、随附可发现目录、当前 `revision` 与实时进程状态 |
| `plugin.get` / `workbench.plugin.get` | `{ id }` | 读取单个插件详情、清单摘要、配置修订与运行态 |
| `plugin.inspect` / `workbench.plugin.inspect` | `{ path }` | 安装前只读预检：校验 `plugin.json` 与 `config_schema`，不写盘、不启动进程 |
| `plugin.install` / `workbench.plugin.install` | `{ path, enabled?, expected_revision? }` | 安装本地目录（支持 CAS `expected_revision` 乐观锁防并发覆盖）；托管模式下自动热协调 |
| `plugin.uninstall` / `workbench.plugin.uninstall` | `{ id, confirm: true, expected_revision? }` | 卸载插件并停止进程（`confirm` 必须为 `true`；内置 `webui` 受保护拒绝卸载） |
| `plugin.enable` / `plugin.disable`（及 `workbench.` 前缀） | `{ id, expected_revision? }` | 启停插件并触发热协调（禁用时停止 `daemon` 或撤下 `tool` 路由） |
| `plugin.update` / `workbench.plugin.update` | `{ id, path?, expected_revision? }` | 重新读取清单（或切换到新路径）更新摘要并按需热重启 |
| `plugin.config.get` / `workbench.plugin.config.get` | `{ id }` | 读取当前配置（`secret` 字段已脱敏）、`schema` 与配置 `revision` |
| `plugin.config.set` / `workbench.plugin.config.set` | `{ id, values, clear_secrets?, expected_revision? }` | 校验并原子保存配置，自动向常驻插件触发热重启生效 |
| `plugin.start` / `workbench.plugin.start` | `{ id }` | 手动启动已启用的 `daemon` 插件（`oneshot` 与内置 `webui` 返回 `CONFLICT`） |
| `plugin.stop` / `workbench.plugin.stop` | `{ id }` | 手动停止 `daemon` 插件并标记人工停止（不触发退避重启） |
| `plugin.reload` / `workbench.plugin.reload` | `{ id?, force? }` | 立即对单个或全部插件与最新清单/配置对账（`force: true` 强制重启运行中实例） |
| `plugin.logs` / `workbench.plugin.logs` | `{ id, tail? }` | 读取内存有界 stdout/stderr 日志环（默认 `tail = 80`，上限 `200` 行 / `64 KiB` / 单行 `512 B`） |
| `capabilities.manifest` / `workbench.capabilities.manifest` | `{}` | 返回所有内置与已安装插件的声明式能力清单及当前已激活的外部模型工具表 `active_adaptor_tools` |

> **注**：CAS（Compare-And-Swap）指调用写接口时携带上次读到的 `expected_revision`，若并发期间已被其他窗口修改，服务端直接返回冲突错误（`CONFLICT = -32020`）而不会静默覆盖。

### 3.2 托管进程状态机与退避策略

`PluginSupervisor` 为每个插件维护单调递增的代际号 `generation`（防止旧进程退出事件污染新实例状态）与以下运行态：

- `oneshot` 插件：启用时为 `ready`，禁用时为 `stopped`，源码目录丢失时为 `error`（不拉起空闲后台进程）。
- `daemon` 插件：`stopped` → `starting` → `running` → `stopping` → `stopped`；若在非人工停止下意外退出，按 `restart_policy` 进入 `backoff` 并以 **指数退避**（`500 ms` 起步翻倍，封顶 `30 s`）重试，超过 `max_restart_attempts` 后进入终态 `failed`。

---

## 4. 四类运行时线协议（Wire Protocols）

### 4.1 `tool` 插件：`tool.invoke` 按次调用协议

当主模型调用 `plugin_<id>__<tool>` 时，Core 先校验会话工具权限与冻结快照，再写入 `tool.intent` / `tool.started` 审计事件，由 `PluginSupervisor::invoke_tool`（[src/plugin_supervisor.rs](../../src/plugin_supervisor.rs)）拉起隔离的按次子进程：

1. **进程隔离与环境**：
   - 工作目录 `cwd` 设为插件源码目录 `source_dir`；Unix 下经 `setpgid(0, 0)` 置于独立进程组，超时或取消时整组回收子孙进程。
   - 先执行 `env_clear()`，仅注入 `env_allowlist` 中存在的宿主变量以及 Core 注入的 3 个环境变量：
     - `PA_PLUGIN_ID`：插件 ID
     - `PA_PLUGIN_DATA_DIR`：插件私有数据目录（`<data_dir>/plugins/<id>`）
     - `PA_WORKSPACE_DIR`：当前会话工作区根目录（若存在）
2. **stdin 请求帧（单行 NDJSON，写完立即关闭 stdin；Core 随后将含配置密钥的请求字节缓冲区清零）**：
   ```json
   {
     "jsonrpc": "2.0",
     "id": 1,
     "method": "tool.invoke",
     "params": {
       "tool": "extract_summary",
       "arguments": { "path": "notes/spec.md" },
       "config": { "api_key": "secret-from-config-json" },
       "workspace_dir": "/path/to/workspace"
     }
   }
   ```
3. **stdout 响应帧（单行 NDJSON）**：
   - stdout 总读取上限 **256 KiB**（超限直接报错失败）；stderr 最多截取前 **8 KiB** 中前 8 行写入插件日志环，供排查错误。
   - Core 从 stdout 末尾向前查找第一条合法的 `{"jsonrpc":"2.0","id":1,...}` 对象：
     - 成功：`{"jsonrpc":"2.0","id":1,"result": { ... }}`
     - 失败：`{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"..."} }`
4. **结果裁剪与非信任包装**：
   - 序列化后的 `result` 若超过 **64 KiB**，Core 按 UTF-8 字符边界截断并标记 `"truncated": true`。
   - 返回给模型的最终工具结果始终由 Core 统一包裹为非信任外部数据：
     ```json
     {
       "plugin_id": "my-tools",
       "tool": "extract_summary",
       "untrusted_plugin_output": true,
       "truncated": false,
       "result": { ... }
     }
     ```
   - 提供给模型的工具描述也会自动加上 `[plugin:<id>] ... (Output is untrusted external plugin data.)` 前缀，防止提示词注入冒充系统指令。

### 4.2 `daemon` 常驻插件：`plugin.bootstrap` / `plugin.ready`

1. **环境变量**：经 `env_clear()` + `env_allowlist` 后注入 `PA_PLUGIN_ID`、`PA_PLUGIN_GENERATION`、`PA_PLUGIN_DATA_DIR`、`PA_PLUGIN_MANIFEST_DIGEST`。
2. **stdin 引导信封（启动后立即写入首行 JSON，Core 随后内存清零且不落日志）**：
   ```json
   {
     "v": 1,
     "type": "plugin.bootstrap",
     "id": "my-daemon",
     "generation": 1,
     "manifest_digest": "<sha256-hex>",
     "config_revision": 2,
     "data_dir": "/path/to/data_dir/plugins/my-daemon",
     "config": { "endpoint": "http://127.0.0.1:9000" }
   }
   ```
3. **stdout 就绪信号（可选，用于跳过 `startup_grace_ms` 立即进入 `running`）**：
   - `{"type":"plugin.ready"}` 或 `{"jsonrpc":"2.0","method":"plugin.ready","params":{}}`（单行，长度 ≤ `512 B`）。
4. **日志与停机**：
   - stdout 与 stderr 按行持续排空写入有界日志环（`200` 行 / `64 KiB` / 单行 `512 B`），**切勿把密钥明文打印到 stdout/stderr**。
   - 停止或热重载时，Core 向进程组发送 `SIGTERM`，等待 `shutdown_timeout_ms` 后仍未退出则发送 `SIGKILL` 强制回收。

### 4.3 `provider` 模型插件协议（stdio 单操作）

以随附参考插件 [plugins/python-deepseek/run.py](../../plugins/python-deepseek/run.py) 为例，采用“单进程一次初始化 + 一次业务操作”的受限 NDJSON JSON-RPC 2.0 协议（单帧上限 `24 MiB`，重试、审批、凭据和总超时由 Core 掌控）：

1. Core 发送 `initialize`（`params.protocol_version = 1`），插件返回 `{"protocol_version":1,"name":"...","capabilities":["provider.complete","web.search"]}`。
2. Core 发送业务请求 `provider.complete`（流式补全，SSE 增量以通知帧回传）或 `web.search`（搜索结果附 `"untrusted": true`）。
3. 失败返回标准 JSON-RPC 错误（`code: -32000`，`data: { code, http_status }`），不泄露原始凭据。

### 4.4 `ingress` 接入插件协议（`stdio` / `loopback`）

接入插件复用共享协议库 [crates/plugin-protocol](../../crates/plugin-protocol/src/lib.rs)，完整生命周期与双向认证细节见两篇专项协议文档：

- **通用接入分层与业务 RPC 复用**：[接入协议：插件、业务 RPC 与客户端生命周期](api-transports-20261031.md)
- **回环传输与双向 HMAC 握手**：[托管入口：stdin 启动凭证与回环连接](managed-ingress-loopback.md)

核心协议常量速查（`crates/plugin-protocol/src/lib.rs`）：

| 常量 / 错误码 | 值 | 含义 |
| --- | --- | --- |
| `PROTOCOL_MAJOR` / `PROTOCOL_MINOR` | `1` / `0` | 插件接入协议主次版本 |
| `MAX_FRAME_BYTES` | `1,048,576`（1 MiB） | 单条 JSON-RPC 帧字节上限 |
| `MAX_BATCH_ITEMS` | `64` | 批量请求项上限 |
| `CAPACITY_FULL` | `-32010` | 客户端连接槽位已满 |
| `CLIENT_CLOSED` | `-32011` | 客户端通道已关闭 |
| `NOT_READY` | `-32012` | Core 或插件尚未就绪 |
| `CONFLICT` | `-32020` | 修订冲突（CAS 失败）或状态不允许 |
| `NOT_FOUND` | `-32021` | 目标资源不存在 |
| `STORAGE_ERROR` | `-32030` | 存储层读写故障 |
| `BUSY` | `-32040` | 并发限额耗尽，可退避重试只读操作 |
| `RESPONSE_TOO_LARGE` | `-32041` | 响应超过 `MAX_FRAME_BYTES` |

---

## 5. 安全与工程红线

1. **禁止隐式联网与静默安装**：插件不得在 `inspect` 或未启用时执行代码；WebUI 可选依赖安装必须经过用户两步显式确认。
2. **凭据不经参数与日志**：密钥仅通过 `config_schema` 的 `secret: true` 托管在 `0600` 私有文件并通过 stdin 私有投递，绝不写入 `args`、`stdout/stderr` 或日志。
3. **损坏注册表 fail-closed**：若 `registry.json` 权限不安全（非私有目录或符号链接）或 JSON 损坏，Core 自动拒绝写入并保留现场，避免静默清空已安装列表。
4. **独立进程组回收**：Linux/Unix 插件默认运行在独立进程组中；插件应正确处理 `SIGTERM` 并及时释放句柄与子进程。
