# Progressive Agent

Progressive Agent 是运行在自己电脑上的个人 AI 编程与资料助理（Agent Harness）。你在浏览器中管理本地项目目录，让模型读代码、改文件、跑命令、查文档和沉淀笔记；会话历史、审计记录与知识库全部保存在本地数据目录。使用远端模型时，Core 仅把当前请求选入的对话、指令、工具结果或图片发送到你配置的模型服务地址。

**当前定位（2026-12-09）**：Linux x86_64 个人编码 RC。已交付多工作区工作台、Linux `bubblewrap` 沙箱命令、WebUI 原生文件空间与语法高亮编辑器、分语种词元估算 + 协议回传校准的上下文压缩（L1/L2）、两级知识库、多 Agent 团队观测、清单驱动的多插件进程托管与热重载、离线导出回放及停机备份。当前进展与实测边界见[可用性核查](docs/02-system-specification/harness-readiness-20261206.md)与[状态与待办](docs/01-functional-requirements/todo.md#goal-board)。

---

## 能力与边界速览

| 维度 | 当前已可用 | 当前边界 / 计划中 |
| --- | --- | --- |
| **日常写代码** | 读/写/编辑/搜索文件、`bwrap` 隔离 Bash 与后台命令、个人任务计划与会话大黑板、分语种词元门控 + 协议 `prompt_tokens` 校准的自动上下文压缩（L1/L2）、多工作区并行隔离 | Windows / OpenHarmony 后端尚未适配；无原生桌面客户端 |
| **接模型** | 支持 DeepSeek、OpenAI Chat、OpenAI Responses、Anthropic Messages 四种协议；提供一键常用服务商模板（DeepSeek / OpenAI / Responses / Anthropic / OpenRouter / 本地 Ollama）、在线托管 Key、内联连通性测试、模型发现、思考挡位与 PNG/JPEG 读图 | 除 DeepSeek 实测外，其余模型协议目前主要靠本地模拟测试，尚未完成全量真实端点验收 |
| **文件空间与文档** | 右侧独立「工作区文件」Space 纯 Rust/JS 内置：文件树筛选、25+ 语言代码高亮查看与实时高亮编辑（SHA-256 CAS 防冲突）、Markdown 渲染、常见图片（含 SVG）原生缩放预览（**零 Python 依赖**）；PDF/DOCX/XLSX/PPTX 原件可下载到本机打开，页内文本提取按需使用独立 WebUI Python 3 venv（默认不建不装） | 模型读写文档需按需启用随附 `python-documents` 工具插件；详参见[工作区工具](docs/03-detailed-design/workspace-tools.md#pdf-preview) |
| **插件扩展** | 本地 `plugin.json` 清单安装预检、启停、更新、卸载、JSON Schema 自动配置表单（密钥脱敏）、`daemon` 进程托管/热重载与有界日志环；开放 `tool` / `provider` / `ingress` 三类适配接口，Core 与非 UI 插件保持展示解耦 | 外部工具隔离依赖独立进程组与工作区约束，尚无通用跨平台内核级沙箱；详参见[插件接口文档](docs/04-plugin-api/plugin-api-reference.md)与[插件适配指南](docs/05-plugin-adaptor-guide/plugin-adaptor-guide.md) |
| **知识库（KB）与团队** | 工作区 + 全局两级资料库（分类、标签、检索、关系图、修订历史、提案人工审核、跨工作区合并与导出）；多 Agent 团队成员派发、点对点消息、只读子会话观测与完成通知 | 团队成员仅限只读工具和提交 KB 待审提案；无云端同步与跨重启通用 `await/sleep` |

---

## 1. 快速开始入口

| 你的目标 | 直接看这里 | 环境前提 |
| --- | --- | --- |
| 使用编译好的 `.tar.gz` 发布包 | [发布包安装与登录](#install) | Linux x86_64；跑 Bash/后台命令需系统 `bubblewrap`；DeepSeek / 文档插件另需 Python 3 |
| 从源码编译与本地开发 | [开发、运维与发布指南](docs/03-detailed-design/development.md#source) | Rust 1.95.0、C 编译器（`build-essential`）、Python 3；跑沙箱命令需 `bubblewrap` |
| 同时管理多个项目目录 | [多工作区工作台](docs/03-detailed-design/development.md#workbench-run) | 多工作区是 Linux 版的默认启动拓扑 |
| 编写或接入外部插件 | [插件适配指南](docs/05-plugin-adaptor-guide/plugin-adaptor-guide.md) | 可用任意语言（Python / Rust / Node 等）实现 NDJSON JSON-RPC 2.0 |
| 排查报错或查已知问题 | [常见问题](#troubleshooting) / [已知缺陷清单](docs/01-functional-requirements/defects.md) | — |

<a id="install"></a>

## 2. 发布包：解压、启动、登录

### 2.1 解压并校验

将下面命令中的 `vX.Y.Z` 替换为实际版本号：

~~~bash
# 1. 解压到独立目录（不要覆盖正在运行的旧版本目录）
install -d "$HOME/.local/opt"
tar -xzf /你的路径/release-vX.Y.Z-progressive_agent-x86_64-unknown-linux-musl.tar.gz \
  -C "$HOME/.local/opt"

cd "$HOME/.local/opt/release-vX.Y.Z-progressive_agent"

# 2. 校验文件完整性
sha256sum -c SHA256SUMS

# 3. 离线检查配置（不联网、不启动服务）
./progressive-agent --check-config
~~~

<a id="login"></a>

### 2.2 启动并获取登录 Token

~~~bash
./progressive-agent
~~~

Linux 全新无配置启动默认把数据保存在 `$XDG_STATE_HOME/progressive-agent`（未设置时为 `$HOME/.local/state/progressive-agent`）。当前目录已存在 `.progressive-agent` 时沿用它。从旧版目录或自定义 TOML 升级前请先停掉旧进程，传入原配置绝对路径或设置 `PA_DATA_DIR`。

启动后终端打印访问地址（默认 `http://127.0.0.1:8787`），用浏览器打开即可。系统**没有默认弱密码或免登录模式**，登录 Token 获取方式如下：

1. **前台终端启动且仅监听本机（`127.0.0.1` / `::1`）**：直接复制终端输出的 `WebUI login token: ...`（临时令牌不落盘，重启即换新）。
2. **后台运行、重定向输出或监听非本机地址**：终端仅打印 `token file: <路径>`（通常为 `<data_dir>/workspaces/ingress-token`，权限 `0600`），用 `cat` 读取即可。
3. **固定自定义 Token**：启动前导出环境变量 `PA_DEBUG_UI_TOKEN`（至少 **32 个可打印 ASCII 字符**，如 `openssl rand -hex 32`）。

登录后点左侧栏「工作区」旁 **＋** 选择项目目录，再在项目行点 **＋** 新建会话；按下一节配置模型后即可开始任务。终端按 `Ctrl+C` 优雅停止。

---

<a id="models"></a>

## 3. 配置模型

### 3.1 在 WebUI 设置中心配置（推荐）

点击页面右上角 **⚙ → 设置 → 服务商与模型**：

1. 点击上方**一键服务商模板**（DeepSeek / OpenAI / OpenAI Responses / Anthropic / OpenRouter / 本地 Ollama）或「＋ 添加服务商」，确认 Base URL 并点「发现模型」或手动添加模型；
2. 配置 API 密钥（三选一）：
   - **直接粘贴**：保存到 `<data_dir>/provider-keys/` 下 `0600` 私有文件，页面和日志永不回显（注意磁盘为 `0600` 明文，需保护目录权限）；
   - **环境变量引用**：仅填变量名（如 `PA_PROVIDER_API_KEY`）；
   - **外部密钥文件**：填权限 `0600`、非符号链接的绝对路径。
3. 选好「默认服务商」与「默认模型」并保存，点击卡片上的「测试连接」可即时验证管理接口连通性（配置写入 `<data_dir>/provider-catalog.json`，优先级高于 TOML；点「恢复服务端配置」可回退）。

### 3.2 四种模型协议速查

| 协议 profile | 接口路径 | 能力与边界 |
| --- | --- | --- |
| `deep_seek` | `POST base + /chat/completions` | 支持文本、工具、思考挡位；**不支持图片**。可开启内置 Python 3 DeepSeek 插件与网页搜索（`web.search`） |
| `open_ai` | `POST base + /chat/completions` | 兼容 OpenAI Chat 格式（Base URL 通常带 `/v1`）；支持文本、工具、显式开启 PNG/JPEG 视觉与 `reasoning_effort` |
| `open_ai_responses` | `POST base + /responses` | 支持文本、工具、视觉与加密推理续接（可选动态工具与挡位续接开关）；暂不启用 `previous_response_id` |
| `anthropic_messages` | `POST base + /messages` | 使用 `x-api-key` 认证（不发 Bearer）；支持文本、工具、视觉与签名思考续接（自适应或手动预算 `>= 1024`） |

> 协议之间**不会静默互相回退**；详细协议边界、兼容开关与思考续接规则见 [Provider 说明](docs/03-detailed-design/provider-notes.md)。

### 3.3 使用 TOML 配置文件（可选）

复制 [config/example.toml](config/example.toml) 为 `config/local.toml`，指定 `data_dir` 绝对路径，并取消注释 `[provider]`（单服务商）或 `[catalog]`（多服务商，二选一）：

~~~toml
[provider]
profile = "deep_seek"
base_url = "https://api.deepseek.com"
model = "deepseek-flash"
api_key_env = "PA_PROVIDER_API_KEY"
max_output_tokens = 4096
~~~

在同一终端注入环境变量并启动：

~~~bash
read -r -s -p 'Provider API key: ' PA_PROVIDER_API_KEY; echo
export PA_PROVIDER_API_KEY
./progressive-agent --config config/local.toml
~~~

---

## 4. WebUI 功能布局

- **左侧栏（工作区树与会话导航）**：管理多个隔离的项目目录、按状态筛选/搜索会话，会话行 `⋯` 菜单支持复制 ID、归档与停止。
- **主对话区**：
  - 清晰的轮次分割线、单行对齐的思考/工具卡片（右侧直接显示耗时，展开默认展示人可读命令/Diff 视图并支持一键切「原始 JSON」）；
  - 已回答的历史提问自动按时间正序折叠收纳，待回答与待审批高亮置底；右下角提供浮动 `↑`/`↓` 历史导航；
  - 底部为与正文等宽的居中卡片化个人任务条与一体化输入卡（底栏集成权限模式 `read-only` / `workspace-write` / `danger-full-access`、一键模型/思考挡位选择、附件入口、圆形发送钮及底行紧凑遥测与环形上下文占比）。
- **右侧独立双 Space**：
  - **会话工具**：一级 5 标签为 **任务 / 目标 / 大黑板 / 团队 / 用量**（含 token 口径预计压缩触发与可折叠压缩记录）；次级 5 标签收在「更多」下：**运行**（活动与后台作业）/ **授权**（附加目录、SSH、跨会话历史）/ **搜索** / **自动化** / **会话**（系统提示、诊断、存储占用、会话管理与导出回放）。定期进展（`progress`）已退役，旧会话保留只读回放。
  - **工作区文件**：纯 Rust/JS 文件树、搜索过滤、25+ 语言代码语法高亮查看与实时高亮编辑（带行号同步、Tab 缩进与 SHA-256 CAS 冲突保护）、Markdown 预览、图片原生缩放预览，以及按需可选的 PDF/Office 文本提取扩展（WebUI 专用 Python 3 venv）。
- **设置中心（右上角 ⚙）**：涵盖 **通用设置**（默认团队开关、全局 AI 审批、系统时间提醒）、**服务商与模型**、**插件管理**（安装预检、启停、热重载、Schema 自动表单与运行日志）、**运行参数**（默认锁定防误改）、**提示词**、**工具**、**已归档工作区**、**资料库**、**系统**；支持浅色（Latte Indigo）与深色（Mocha Lavender）双主题。

---

<a id="data"></a>

## 5. 数据位置、升级、卸载与导出校验

### 5.1 数据目录

Linux 无参数启动默认写入当前账号状态目录（见[启动说明](#login)）；在「设置 → 系统」中可随时核对当前运行 Core 的实际目录。自定义 TOML 中的相对路径基于配置文件所在目录解析。Linux 工作台 Unix socket 位于数据目录下，当前路径格式限制 `data_dir` 不超过 **80 字节**，权限须为当前用户私有 `0700`。

### 5.2 升级与卸载

- **升级**：先 `Ctrl+C` 停止旧版并执行停机备份，解压新版到独立目录后沿用原工作台目录或原 TOML 启动（先跑 `--check-config` 校验）；降级需恢复升级前备份，详见[停机备份](docs/03-detailed-design/development.md#offline-backup)。
- **卸载**：确认数据目录位置；若 `.progressive-agent` 位于旧解压目录内请先备份再删除程序目录，账号状态目录内的数据可按需保留。

<a id="verify-export"></a>

### 5.3 离线校验导出的会话包

从 WebUI「会话工具 → 更多 → 会话 → 导出与回放」导出的 ZIP 可完全离线校验（不启动服务、不联网）：

~~~bash
# 发布包目录执行（源码开发使用 ./target/debug/progressive-agent）
./progressive-agent --verify-export ./session-export.zip
~~~

`full` 完整包校验事件日志、资产哈希与冻结请求投影（兼容 `v1–v7` 计划格式）；`metadata_only` 仅校验元数据摘要，不可用于精确回放。整库备份请使用停机备份，不要用单个会话导出替代。

---

<a id="troubleshooting"></a>

## 6. 常见问题

- **启动提示找不到 WebUI 插件**：发布包须保留完整目录结构（含 `plugins/webui/webui` 及可执行权限）；源码运行需先执行 `cargo build --workspace --bins`。若旧配置中保留了过期 `webui.sh`，删除 `[ingress].command` 覆盖即可。
- **端口被占用或页面打不开**：查看终端输出的实际监听地址；如 `8787` 被占，可在 `config/local.toml` 的 `[ingress.config]` 修改 `port` 后重启（`--check-config` 不检测端口占用）。
- **找不到登录 Token**：核对终端打印的是 `WebUI login token:` 还是 `token file:`；若设置了 `PA_DEBUG_UI_TOKEN` 则使用该值（不回显）。60 秒内输错 5 次会触发 429 限流。
- **配置校验报“未知字段”**：用同一二进制执行 `--check-config` 确认未混用旧版二进制或已废除字段（如旧版 `runtime.auto_approve` / `runtime.approval_model` 已移至 WebUI 通用设置）。
- **页面正常但无法发送消息**：默认示例配置未预置模型；前往 **⚙ → 设置 → 服务商与模型** 启用服务商与模型、填好可用 Key 并保存。注意「测试连接」只验证管理接口，不保证流式推理与工具调用完全兼容。

<a id="remote-access"></a>

- **局域网或远程访问**：默认仅绑定 `127.0.0.1`。若改为 `0.0.0.0`，**程序本身不提供 HTTPS/TLS**，严禁裸露在公网或不受信网络——务必前置 Nginx/Caddy 等 TLS 反向代理并配好防火墙，或优先使用 SSH 端口转发（`ssh -L 8787:127.0.0.1:8787 ...`）。反代场景下若需按真实来源做登录限流，按[可信反代配置](docs/04-plugin-api/api-transports-20261031.md#webui-trusted-proxies)显式设置 `trusted_proxies`。

---

## 7. 文档目录导航

文档库已按 5 大主题重新整理，总索引见 [docs/README.md](docs/README.md)：

| 目录 | 主题 | 代表文档 |
| --- | --- | --- |
| `docs/01-functional-requirements/` | **功能需求清单** | [核心功能需求](docs/01-functional-requirements/harness-functional-requirements.md) · [状态与待办](docs/01-functional-requirements/todo.md) · [缺陷清单](docs/01-functional-requirements/defects.md) |
| `docs/02-system-specification/` | **系统规格需求** | [系统需求规格](docs/02-system-specification/spec-20261031.md) · [接口与数据参考](docs/02-system-specification/requirements-reference.md) · [平台矩阵](docs/02-system-specification/platform-matrix-20261031.md) · [验证基线](docs/02-system-specification/validation.md) |
| `docs/03-detailed-design/` | **详细设计** | [总体设计](docs/03-detailed-design/design-20261031.md) · [核心运行契约](docs/03-detailed-design/m1-contract.md) · [上下文压缩](docs/03-detailed-design/compaction.md) · [会话交互](docs/03-detailed-design/sessions.md) · [开发与运维](docs/03-detailed-design/development.md) |
| `docs/04-plugin-api/` | **插件接口文档** | [插件接口参考](docs/04-plugin-api/plugin-api-reference.md) · [接入协议](docs/04-plugin-api/api-transports-20261031.md) · [托管回环握手](docs/04-plugin-api/managed-ingress-loopback.md) |
| `docs/05-plugin-adaptor-guide/` | **插件适配指南** | [插件适配实战指南](docs/05-plugin-adaptor-guide/plugin-adaptor-guide.md) |

- **许可证**：项目采用 [MIT 许可证](LICENSE)，第三方组件与依赖许可声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
