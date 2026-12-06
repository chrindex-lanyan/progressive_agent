# Progressive Agent

Progressive Agent 是运行在自己电脑上的个人 AI 编程与资料助理（Agent Harness）。你在浏览器里切换本地项目，让模型读代码、改文件、跑命令、查文档和记笔记。会话、文件变更审计和知识库保存在本地数据目录。使用远端模型时，Core 会把本次请求选入的对话、指令、工具结果或图片发送到配置的模型服务地址。

**当前定位（2026-12-06）**为 Linux x86_64 个人编码 RC。实际 Core 已完成单文件和跨文件修改、运行项目测试并回读结果，适合由操作者审阅的开发任务。已交付工作区管理、沙箱命令、知识库、导出回放和停机备份。长会话的常驻增长、真实供应商试用及其他平台的进度见[可用性核查](docs/implementation/harness-readiness-20261206.md)和[待办](docs/implementation/todo.md#goal-board)。

---

## 它适合干什么 / 现在还不适合干什么

| 维度 | 现在已经能用 | 暂时还不能 / 还在做 |
| --- | --- | --- |
| **日常写代码** | 读/写/编辑/搜索文件、`bwrap` 隔离跑 Bash 与后台命令、查看任务清单、上下文自动压缩（L1/L2）、按工作区管理多个项目 | Windows / OpenHarmony 后端尚未适配；无原生桌面客户端 |
| **接模型** | 支持 DeepSeek、OpenAI Chat、OpenAI Responses、Anthropic Messages 四种协议；支持多服务商切换、在线填 Key、模型发现、思考挡位、PNG/JPEG 读图 | 除受限 DeepSeek 实测外，其余模型协议目前主要靠本地模拟测试，尚未完成全量真实端点验收 |
| **文档与联网** | 可上传 PDF、DOCX、XLSX、PPTX 原件，点“下载到本机打开”即可交给操作者的系统应用；支持网页读取和 DeepSeek 搜索 | 内置页面预览和模型文档解析分别按需安装。[原件、查看与依赖](docs/implementation/workspace-tools.md#pdf-preview) |
| **知识库（KB）** | 工作区 + 全局两级资料库：分类、标签、全文检索、关系图、修订历史、提案人工审核、跨工作区整理合并与导出 | 团队成员对知识库的权限仍受限；无自动同步到云端 |
| **多 Agent 团队** | 可在会话内启用团队、建成员、点对点发消息、等待成员结果、只读查看成员子会话 | 成员仅限只读工具和提交 KB 待审提案（不能改文件或跑命令）；无通用跨重启 `await/sleep` |

---

## 1. 怎么快速跑起来

看你手头拿到的是**发布包**还是**源码**：

| 你的情况 | 直接看哪里 | 需要准备什么 |
| --- | --- | --- |
| 拿到编译好的 `.tar.gz` 发布包 | [安装与登录](#install) | Linux x86_64。执行 Bash、后台命令或项目测试时需系统 `bubblewrap`。DeepSeek 插件另需 Python 3 |
| 自己从源码编译运行 | [开发与打包指南](docs/development.md#source) | Rust 1.95.0、C 编译器（`build-essential`）、Python 3。运行上述编码命令时同样需 `bubblewrap` |
| 想管多个项目目录 | [多工作区工作台](docs/development.md#workbench-run) | 多工作区是 Linux 版的默认启动方式 |
| 遇到报错或想查已知 Bug | [常见问题](#troubleshooting) / [缺陷清单](docs/defects.md) | — |

<a id="install"></a>

## 2. 发布包：解压、启动、登录

### 2.1 解压并校验

把下面命令里的 `vX.Y.Z` 换成你实际拿到的版本号：

~~~bash
# 1. 创建安装目录并解压（不要解压到正在使用的旧版本目录里）
install -d "$HOME/.local/opt"
tar -xzf /你的路径/release-vX.Y.Z-progressive_agent-x86_64-unknown-linux-musl.tar.gz \
  -C "$HOME/.local/opt"

cd "$HOME/.local/opt/release-vX.Y.Z-progressive_agent"

# 2. 校验文件完整性
sha256sum -c SHA256SUMS

# 3. 检查默认配置（不会联网、不会启动服务）
./progressive-agent --check-config
~~~

<a id="login"></a>

### 2.2 启动并获取登录 Token

~~~bash
./progressive-agent
~~~

Linux 全新无配置工作台保存在 `$XDG_STATE_HOME/progressive-agent`，未设置时保存在 `$HOME/.local/state/progressive-agent`。下次从新版本目录启动，同一账号可以继续原会话。当前启动目录已经有 `.progressive-agent` 时继续使用它。若从旧版包示例或自备 TOML 升级，请先停止旧进程，给新版程序传入原配置的绝对路径，或通过 `PA_DATA_DIR` 指定原数据目录。

启动后终端会打印访问地址（默认 `http://127.0.0.1:8787`），用**同一台机器的浏览器**打开即可。

**登录 Token 从哪来？**（系统没有默认弱密码，也没有免登录模式）：

1. **你在前台终端直接启动，且只监听本机（`127.0.0.1` / `::1`）**：
   直接复制终端里打印的 `WebUI login token: ...` 填进登录框。这个临时 Token 不写磁盘，重启就会换新（别把带 Token 的终端录屏或发给别人）。
2. **后台运行、重定向输出、或改了非本机监听地址**：
   终端不会打印明文，只会打印 `token file: <路径>`（通常是 `<data_dir>/workspaces/ingress-token`，权限 `0600`）。到终端 `cat` 这个文件即可拿到 Token。
3. **想自己指定固定 Token**：
   启动前设置环境变量 `PA_DEBUG_UI_TOKEN`（至少 **32 个可打印 ASCII 字符**，例如 `openssl rand -hex 32`；太短会直接拒绝启动）。

登录后先点左栏「＋」选择项目目录，在该项目行点「＋」新建会话；按下一节配置模型后即可发送任务。终端按 `Ctrl+C` 关闭工作台。

---

<a id="models"></a>

## 3. 配置模型（推荐直接在网页里配）

### 3.1 在 WebUI 设置中心配置（最省事）

登录后，点页面右上角 **⚙ 菜单 → 设置 → 服务商与模型**：

1. 点「＋ 添加服务商」，选协议类型（见下表）、填 Base URL，点「发现模型」或手动加模型；
2. 填 API Key（三种方式任选其一）：
   - **直接粘贴**：Core 会把它写进 `<data_dir>/provider-keys/` 下权限 `0600` 的独立文件，页面和日志都不会再回显（注意：磁盘上是 `0600` 明文文件，未加密，需保护好目录权限）；
   - **环境变量引用**：只填变量名（如 `PA_PROVIDER_API_KEY`），运行时读取宿主环境；
   - **外部密钥文件**：填权限 `0600`、非符号链接的绝对路径。
3. 在顶部选好「默认服务商」和「默认模型」，点保存即可生效（配置存在 `<data_dir>/provider-catalog.json`，优先级高于 TOML；点「恢复服务端配置」可退回启动文件）。

### 3.2 四种模型协议速查

| 协议 profile | 接口路径 | 能力与现状说明 |
| --- | --- | --- |
| `deep_seek` | `POST base + /chat/completions` | 支持文本、工具、思考挡位；**不支持图片**。可开启内置 Python 3 DeepSeek 插件及独立网页搜索（`web.search`） |
| `open_ai` | `POST base + /chat/completions` | 兼容 OpenAI Chat 格式（Base URL 通常要带 `/v1`）；支持文本、工具、显式开启 PNG/JPEG 视觉与 `reasoning_effort` |
| `open_ai_responses` | `POST base + /responses` | 支持文本、工具、视觉与加密推理续接（可选动态工具与思考挡位续接开关）；暂不启用 `previous_response_id` |
| `anthropic_messages` | `POST base + /messages` | 使用 `x-api-key` 认证（不发 Bearer）；支持文本、工具、视觉与签名思考续接（自适应或手动预算 `>=1024`） |

> 协议之间**不会悄悄互相回退**；详细协议边界、兼容开关和思考续接规则见 [Provider 说明](docs/implementation/provider-notes.md)。

### 3.3 用配置文件启动（可选）

如果偏好 TOML，先将 `config/example.toml` 复制为 `config/local.toml`，将 `data_dir` 指向要继续使用的数据目录绝对路径，再取消注释 `[provider]`（单服务商）或 `[catalog]`（多服务商，二者只能选其一）：

~~~toml
[provider]
profile = "deep_seek"
base_url = "https://api.deepseek.com"
model = "deepseek-flash"
api_key_env = "PA_PROVIDER_API_KEY"
max_output_tokens = 4096
~~~

然后在启动 Core 的同一个终端注入 Key：

~~~bash
read -r -s -p 'Provider API key: ' PA_PROVIDER_API_KEY; echo
export PA_PROVIDER_API_KEY
./progressive-agent --config config/local.toml
~~~

完整配置示例和注释见 [config/example.toml](config/example.toml)。

---

## 4. 界面里有哪些主要功能

- **左侧栏（工作区树）**：点「＋」选择宿主机上的项目目录添加工作区；每个工作区行内的「＋」直接在该工作区新建会话，切换工作区互不串台、后台运行不会中断。
- **主对话区**：支持流式输出、停止/恢复、附加 PNG/JPEG 原图或 DOCX/XLSX/PPTX/PDF 文档（原件可直接下载；模型读取或编辑文档可按需安装解析工具）、在输入框下方切换当前会话的本地权限模式（`read-only` / 默认 `workspace-write` / `danger-full-access`）。
- **右侧「会话工具」**：一级标签为**模型、团队、目标、任务、授权**（附加目录 / SSH / 跨会话历史）；**审批、活动与后台作业、用量、历史搜索、会话管理、导出与回放、自动化、进度看板**收在「更多工具」里；需要你人工审批时，审批卡片会直接出现在聊天区。
- **右上角 ⚙ → 设置中心**：分 5 组 9 个标签（**通用设置**［默认团队开关、全局 AI 自动审批、全局系统时间/进度提醒］、**服务商与模型**、**接入插件**、**运行参数**［默认锁定防误改］、**提示词**、**工具**、**已归档工作区**、**资料库**、**系统**）；除「资料库」外均可无需打开工作区直接配置。

---

<a id="data"></a>

## 5. 数据位置、升级、卸载与导出校验

### 5.1 数据存在哪？强烈建议单独指定绝对路径

配置文件里的相对路径是相对于**配置文件所在目录**计算的（不是当前终端目录）。`config/example.toml` 默认把数据写在 `../.progressive-agent`（源码或安装目录旁边），且默认注释掉了 `workspace_dir`（Linux 上首次以空工作台启动，再由你在界面里添加项目目录）。

如果你希望以后升级版本时数据不跟着安装目录走，建议第一次启动前就建好独立数据目录（权限必须是 **`0700`**，太宽会被 Core 拒绝）并写绝对路径：

~~~bash
install -d -m 700 "$HOME/.local/share/progressive-agent"
~~~

~~~toml
data_dir = "/home/你的用户名/.local/share/progressive-agent"
~~~

> **路径长度硬限制**：Linux `Unix socket` 路径上限 107 字节，工作区 socket 会拼在 `<data_dir>/workspaces/workspaces.sock`（多 27 字节），所以 `data_dir` 路径尽量控制在 **80 字节以内**，否则启动会明确报错退出。

### 5.2 升级与卸载

- **升级**：`Ctrl+C` 停掉旧进程 → 停机备份 `data_dir`（见 [停机备份命令](docs/development.md#offline-backup)）→ 新包解压到**新目录** → 核对 `config/local.toml` → 跑 `--check-config` → 启动新版本。注意：旧二进制可能打不开升级后的新数据库 schema（当前 schema **36**），回退时要用升级前备份。
- **卸载**：本软件不写系统服务或注册表。停掉进程后直接删掉解压目录即可；如果 `data_dir` 放在外部目录，删程序不会删你的对话和知识库数据。

<a id="verify-export"></a>

### 5.3 离线校验导出的会话包

从 WebUI「会话工具 → 更多工具 → 导出与回放」导出的 ZIP 可以离线检验完整性（不启动服务、不联网）：

~~~bash
# 发布包目录执行（源码开发用 ./target/debug/progressive-agent）
./progressive-agent --verify-export ./session-export.zip
~~~

`full` 完整包会校验事件日志、资产哈希和冻结请求投影（v1–v4）；`metadata_only` 仅校验元数据摘要，不能用于精确回放。完整数据备份请用停机备份脚本，不要用单个会话导出代替。

---

<a id="troubleshooting"></a>

## 6. 常见问题

- **启动提示找不到 WebUI 插件**：发布包必须保持完整目录结构（保留 `plugins/webui/webui` 及执行权限）；源码启动需先跑 `cargo build --workspace --bins`。若老配置里写过旧版 `webui.sh`，删掉 `[ingress].command` 覆盖即可。
- **页面打不开或端口被占用**：看终端输出的实际监听地址；如 `8787` 被占，在 `config/local.toml` 的 `[ingress.config]` 改 `port = 8788` 后重启（`--check-config` 不检查端口占用）。
- **找不到登录 Token**：先看终端打印的是 `WebUI login token:` 还是 `token file:`；如果设置了 `PA_DEBUG_UI_TOKEN` 则用你设的值（不会回显）。连续输错 5 次（60 秒内）会触发 429 限速。
- **配置报错“未知字段”或校验失败**：先用同一二进制跑 `--check-config`，确认没混用旧版二进制或过期的配置字段（旧版 `runtime.auto_approve` / `runtime.approval_model` 已废除，全局 AI 审批已移到 WebUI 通用设置）。
- **UI 能打开但发不出消息**：示例配置默认没配模型；去右上角 ⚙ → 设置 → 服务商与模型，确认已启用服务商和模型、填好可用 Key 并保存。注意“测试连接”只发一次 `GET /models`，不代表推理和工具调用完全兼容。

<a id="remote-access"></a>

- **想从局域网或另一台电脑访问**：默认只绑 `127.0.0.1`。如要远端访问，可以把 `[ingress.config].bind` 改为 `0.0.0.0`（浏览器用服务器实际 IP 访问），**但程序本身不带 HTTPS/TLS**，严禁裸露在公网或不受信网络！必须前置 Nginx/Caddy 等 TLS 反向代理并配好防火墙（或直接走 SSH 端口转发 `ssh -L 8787:127.0.0.1:8787 ...`）。若需区分反代后的登录限速来源，按[可信反代配置](docs/design/api-transports-20261031.md#webui-trusted-proxies)显式设置 `trusted_proxies`；默认不信任代理头。

---

## 7. 深入文档导航

- **文档总入口**：[docs/README.md](docs/README.md)
- **已知缺陷清单（2026-11-30 全仓审计）**：[docs/defects.md](docs/defects.md)
- **当前进度与待办**：[docs/implementation/todo.md](docs/implementation/todo.md)
- **源码构建、测试、插件部署与打包**：[docs/development.md](docs/development.md)
- **验证基线与测试口径**：[docs/implementation/validation.md](docs/implementation/validation.md)
- **许可证**：项目本身采用 [MIT 许可证](LICENSE)，第三方组件说明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
