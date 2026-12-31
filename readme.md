<p align="center">
  <img src="plugins/webui/static/icon.svg" alt="Progressive Agent" width="84" height="84">
</p>

# Progressive Agent

[GitHub 仓库](https://github.com/chrindex-lanyan/progressive_agent) · [下载发布包](https://github.com/chrindex-lanyan/progressive_agent/releases) · [提交问题](https://github.com/chrindex-lanyan/progressive_agent/issues)

Progressive Agent 是运行在自己电脑上的极简个人 AI 编程工作台（Harness）。你在浏览器中管理多个本地代码项目，让大模型在受控沙箱里读代码、改文件、跑命令；对话历史、工具回执与审计日志全部留在本地，仅将当前请求选入的上下文发往你配置的模型服务。

> **适用范围**：支持 **Linux x86_64** 与 **Windows x64 (MSVC)** 个人开发（OpenHarmony 尚未适配）。默认以纯净单模型模式运行，团队协作与大黑板按需开启。完整范围见[功能需求清单](docs/01-功能需求清单/功能需求清单.md)与[目标平台与验证矩阵](docs/02-系统规格需求/目标平台与验证矩阵.md)。

---

## 核心特性

- **精简工具 + 沙箱隔离**：内置核心文件、搜索与命令工具；Linux 下命令与后台作业默认在 `bubblewrap`（`bwrap`）沙箱中执行（主会话和团队成员均可申请单次人工审批的沙箱外执行），Windows 下通过规范工作区边界、重解析点拒绝、人工审批与 Win32 Job Object 进程树回收保障可控执行；支持只读、工作区可写与完全访问三级权限，以及按工具来源审批与低风险只读操作本会话记住授权。
- **长会话自动压缩**：结合语种词元估算与模型返回的真实用量，自动触发分层上下文压缩并保留原文召回能力，降低长任务超窗中断风险。
- **浏览器与网页工具**　可在插件管理中启用「浏览器」，在会话右栏预览已授权站点、接管操作和交回模型。Windows 桌面默认嵌入 WebView2，Linux 使用 PA 主机上的 Chromium、Chrome 或 Edge。插件使用独立临时配置，缺少浏览器时可在插件管理中查看安装指引。启用支持网页提取的 DeepSeek 搜索服务后，可逐次确认将公开网址发给该服务。直接读取网页仍可单独使用。
- **本地与 SSH 远端多工作区**：默认以多工作区工作台启动（同时提供 Linux AppImage 与 Windows 便携版 Tauri 2 桌面端），支持本地项目与 SSH 远端 Linux 工作区（内置 `pa-helper` + `@xterm/xterm` 交互终端）；侧边栏带红/黄/绿连接状态指示，远端断连或本地目录缺失均不卡死界面；会话中途可自由切换模型、思考档位与工作模式，未命名会话支持上下文外自动补全标题。
- **多协议模型接入**：原生支持 DeepSeek、OpenAI Chat、OpenAI Responses 与 Anthropic Messages 四种协议，内置一键服务商模板、模型发现、连通性测试、多模态图片输入与工具图片回传；支持在通用设置中为服务商、网页读取和 HTTP MCP 选择直连、手动、自动或系统代理，并指定内网域名绕过代理。
- **原生 WebUI 与文件空间**：纯 Rust / JS 实现，零 Python 运行依赖；右侧内置 30+ 语言代码高亮查看/编辑、Markdown、图片，以及 PDF / DOCX / XLSX / PPTX 页内高保真只读预览，支持深浅双主题。
- **按需团队、MCP 与插件扩展**：会话内可按需开启**多智能体团队**（派发多个子智能体并行协作，附只读观测页）与**大黑板草稿纸**（默认开启，支持工作台与会话两级开关）；内置 MCP 客户端（stdio + Streamable HTTP/SSE）与本地 `plugin.json` 清单驱动的插件托管、热重载与日志查看。

---

## 快速开始

**环境前提**：
- **Linux x86_64**：运行沙箱命令需安装 `bubblewrap`；WebUI、SSH 远程工作区与内置 DeepSeek 插件均为原生 Rust 二进制，运行期无需 Python 3。
- **Windows x64**：支持原生 MSVC 构建与便携桌面端（依赖系统内置 WebView2 Runtime）；从源码构建需 Rust `1.95.0`、MSVC Build Tools 与 Python 3（仅用于打包脚本）。

<a id="install"></a>

### 方式 A：使用发布包

- **Linux**：提供 **桌面版 AppImage**（`release-vX.Y.Z-progressive_agent-desktop-x86_64.AppImage`，校验 `.sha256` 后直接运行）与 **WebUI 压缩包**（`.tar.gz`）。
- **Windows x64**：提供 **便携桌面版**（`release-vX.Y.Z-progressive_agent-desktop-windows-x86_64.zip`，解压后直接运行 `progressive-agent-desktop.exe`）与 **WebUI 压缩包**（`release-vX.Y.Z-progressive_agent-x86_64-pc-windows-msvc.zip`，解压后运行 `.\progressive-agent.exe`）。

使用 Linux WebUI 压缩包时，将下面命令中的 `vX.Y.Z` 替换为实际版本号：

~~~bash
# 1. 解压到独立目录（不要覆盖运行中的旧版本）
install -d "$HOME/.local/opt"
tar -xzf /你的路径/release-vX.Y.Z-progressive_agent-x86_64-unknown-linux-musl.tar.gz   -C "$HOME/.local/opt"
cd "$HOME/.local/opt/release-vX.Y.Z-progressive_agent"

# 2. 校验完整性与配置
sha256sum -c SHA256SUMS
./progressive-agent --check-config

# 3. 启动服务
./progressive-agent
~~~

### 方式 B：从源码运行

首次获取源码时，在终端执行以下命令。

~~~sh
git clone https://github.com/chrindex-lanyan/progressive_agent.git
cd progressive_agent
~~~

需要 Rust `1.95.0`、C 编译器（`build-essential`）与 `bubblewrap`（完整开发、测试与打包说明见[开发运维与发布指南](docs/03-详细设计/开发运维与发布指南.md#source)）：

~~~bash
# 1. 编译 Core 与内置 WebUI 二进制（Linux musl，与发布包共用缓存）
cargo build --workspace --locked --target x86_64-unknown-linux-musl --bins

# 2. 复制并校验本地配置
cp -n config/example.toml config/local.toml
./target/x86_64-unknown-linux-musl/debug/progressive-agent --check-config --config config/local.toml

# 3. 启动服务
./target/x86_64-unknown-linux-musl/debug/progressive-agent --config config/local.toml
~~~

Windows x64（PowerShell）源码编译或一键打包（`.\pack.ps1`）：

~~~powershell
cargo build --workspace --locked --target x86_64-pc-windows-msvc --bins
.\target\x86_64-pc-windows-msvc\debug\progressive-agent.exe
# 或直接构建发布包（WebUI .zip + 便携桌面 .zip）：
.\pack.ps1
~~~

<a id="login"></a>

### 登录 WebUI

启动后，用浏览器打开终端打印的地址（默认 `http://127.0.0.1:8787`）。系统**不提供免登录模式**，登录 Token 按启动方式获取：

1. **本机前台启动**：直接复制终端输出的 `WebUI login token: ...`（临时令牌不落盘，重启即换新）。
2. **后台启动或非本机监听**：读取终端提示的 `token file` 路径（通常为 `<data_dir>/workspaces/ingress-token`，权限 `0600`）。
3. **固定自定义 Token**：启动前导出环境变量 `PA_DEBUG_UI_TOKEN`（至少 **32 个可打印 ASCII 字符**，例如 `openssl rand -hex 32`）。

登录后，在左侧栏点 **＋** 添加项目目录，再点击项目旁的 **＋** 新建会话；配好模型即可开始。终端按 `Ctrl+C` 优雅停止。

---

<a id="models"></a>

## 配置模型

### 在 WebUI 中配置（推荐）

点击页面右上角 **⚙ → 服务商与模型**：

1. 点击上方**快速添加**模板（DeepSeek / OpenAI / OpenAI Responses / Anthropic / OpenRouter / 本地 Ollama）或「自定义服务商」，确认 Base URL 后点「发现模型」或手动填写模型名（标准协议服务商的地址与密钥均在此页统一管理）。
2. 选择一种 API 密钥方式：
   - **直接粘贴**：保存到 `<data_dir>/provider-keys/` 下 `0600` 私有文件（页面与日志永不回显）。
   - **环境变量**：仅填写环境变量名（如 `PA_PROVIDER_API_KEY`）。
   - **外部密钥文件**：填写权限 `0600`、非符号链接的绝对路径。
3. 选定默认服务商与模型并保存，点击「测试连接」验证接口连通性（配置写入 `<data_dir>/provider-catalog.json`，优先级高于 TOML，可随时恢复服务端配置）。

### 使用 ChatGPT 账号

在 **服务商与模型 → 快速添加 → OpenAI OAuth** 中选择「登录 ChatGPT」。打开 [OpenAI 设备授权页](https://auth.openai.com/codex/device)，输入本次登录显示的设备码。登录后点击「发现模型」，选择模型并保存。若未看到入口，请检查「插件管理」中是否已启用 OpenAI OAuth。

- 需要账号具备 Codex 访问权限。若设备登录不可用，请检查 ChatGPT 安全设置或工作区管理员的策略，见 [OpenAI 登录说明](https://developers.openai.com/codex/auth/)。
- 凭据由 PA 主机上的插件保管。SSH 工作区也使用该主机的登录状态。退出登录会移除本机该账号的凭据，所有引用它的服务商都需重新登录。删除服务商配置不会注销账号。
- 此插件按账号的模型目录自动选择 Codex Responses 或 Responses Lite。首次接入或切换账号后，请先执行「发现模型」。原有 OpenAI API 密钥配置可继续使用。

### 使用编程订阅

在 **设置 → 服务商与模型 → 快速添加** 选择套餐，粘贴该套餐签发的订阅密钥，核对模型名后保存。页面预填一个可编辑的模型。点击「发现模型」可勾选候选并加入草稿，也可手动添加。查询不会触发推理，模型使用权限以套餐为准。找不到入口时请检查插件管理中的「编程订阅」。

- [MiniMax M Plan](https://platform.minimax.cn/docs/m-plan/other-tools) 使用国内站订阅密钥，预填 `MiniMax-M4`。通过[平台模型列表](https://platform.minimax.cn/docs/api-reference/models/anthropic/list-models)查询候选。
- [千问 Token Plan](https://platform.qianwenai.com/docs/token-plan/token-plan-permissions-and-usage) 使用千问 AI 平台套餐，预填 `qwen4-max`。仅在套餐允许的交互式编程场景使用。
- [Kimi Code](https://www.kimi.com/code/docs/third-party-tools/claude-code.html) 使用会员订阅密钥，预填 `k3.2-flash`。
- [OpenCode Go](https://opencode.ai/docs/console/go/) 使用 Go 端点，预填 `minimax-m4`（100 万上下文）。发现时只列出[公开目录](https://opencode.ai/inference/go/v1/models)中支持 Go Messages 地址的模型，查询无需密钥。旧配置如使用 `kimi-k3`，请手动改选支持 Messages 的模型。

插件使用固定的套餐地址。请求失败时不会改用按量计费的端点。首次验证建议在新会话中让模型读取一个小文件，接着追问文件内容，重开会话后再继续，核对工具结果仅回填一次。

### 支持的模型协议

| 协议 `profile` | 接口路径 | 能力与说明 |
| --- | --- | --- |
| `deep_seek` | `POST base + /chat/completions` | 支持文本、工具与思考档位；内置预置 Rust 插件 `pa-provider-deepseek` 提供插件传输与网页搜索、网页提取（不支持图片） |
| `open_ai` | `POST base + /chat/completions` | OpenAI Chat 兼容格式（Base URL 通常带 `/v1`）；支持视觉与 `reasoning_effort` |
| `open_ai_responses` | `POST base + /responses` | 支持文本、工具、视觉与加密推理续接（暂不启用 `previous_response_id`） |
| `anthropic_messages` | `POST base + /messages` | 使用 `x-api-key` 认证；支持视觉与签名思考续接 |

> 协议之间不会静默互相回退；除 DeepSeek 外，其余协议目前主要经本地模拟测试验证。详参见[模型服务商协议适配说明](docs/03-详细设计/模型服务商协议适配说明.md)。

<details>
<summary>使用 TOML 配置文件配置模型（可选）</summary>

复制 [config/example.toml](config/example.toml) 为 `config/local.toml`，设置绝对路径 `data_dir`，取消注释 `[provider]`（单服务商）或 `[catalog]`（多服务商，二选一）：

~~~toml
[provider]
profile = "deep_seek"
base_url = "https://api.deepseek.com"
model = "deepseek-flash"
api_key_env = "PA_PROVIDER_API_KEY"
max_output_tokens = 128000
~~~

在同一终端注入密钥后启动：

~~~bash
read -r -s -p 'Provider API key: ' PA_PROVIDER_API_KEY; echo
export PA_PROVIDER_API_KEY
./progressive-agent --config config/local.toml
~~~

</details>

---

## WebUI 界面一览

| 区域 | 主要功能 |
| --- | --- |
| **左侧栏** | 管理本地/SSH 远端多工作区与会话树（点击展开/收拢、不区分大小写模糊搜索工作区名/会话标题/会话 ID、红/黄/绿连接状态点、待审批圆点提醒，会话行菜单支持修改标题、复制 ID、归档与停止） |
| **中间对话区** | 流式输出、可折叠思考/工具卡（带耗时与可读命令/Diff 视图，可切原始 JSON）、审批与提问收纳、底部一体化输入栏（`/` 指令与 Skill 自动补全、权限模式、模型与恒星光谱思考强度条、图片上传与用量遥测） |
| **右侧 · 会话工具** | 用量与运行、任务清单（含自动续跑控制）、历史搜索、按需团队（含只读子智能体会话页）、大黑板草稿纸、会话管理与导出 |
| **右侧 · 工作区文件** | 会话改动、Git 变更、文件树与筛选、30+ 语言代码高亮查看与实时编辑、Markdown 与图片缩放预览、PDF/DOCX/XLSX/PPTX 页内只读预览（空预览默认收起以扩大文件树空间） |
| **右侧 · 终端** | 基于 `@xterm/xterm` 的交互式终端，支持本地工作区（Linux PTY / Windows ConPTY）与远端 SSH 工作区 |
| **右侧 · 浏览器** | 网页预览、人工接管和交还 |
| **设置中心（⚙）** | 通用设置（含全局网络代理与团队/大黑板全局开关）、服务商与模型、插件管理（安装预检、启停、热重载与运行日志）、MCP 服务、运行参数、提示词、工具、已归档工作区、系统状态与关于 |

### 查看文件差异

- **会话改动**　展开对话中的「本轮改动」并点文件，或在「工作区文件 → 会话改动」选择已加载的轮次。页签数字默认跟随最近有改动的一轮，选中轮次或文件后显示所选轮次的文件数。`1+` 表示这轮记录只加载了一部分，目前已确认至少 1 个文件。列表保留在上方，下方可切换「差异」与「当前文件」。查看历史改动无需 Git，当前文件读取磁盘上的版本。
- **改动归属**　仅收录已确认成功的文件编辑和写入。历史记录只有替换片段时，行号相对片段起点。无法还原旧版本时显示写入内容。命令、终端和其他程序写入的文件，可从 Git 变更中查看。
- **Git 变更**　在工作区所在机器安装 Git，直接打开含独立 `.git` 目录的仓库根目录。SSH 工作区使用远端 Git，需要配套的 SSH 插件和助手。点击刷新获取最新状态。Git 记录可能包含其他人的修改。
  - **工作区变更**　按未暂存、已暂存和未跟踪分组。文件数按路径去重，增删行分别累加已暂存、未暂存的文本改动。未跟踪文件只计文件数，点开可看内容。
  - **暂存与取消暂存**　在文件行右侧点加号暂存整个文件，点减号取消暂存，保留磁盘上的修改。重命名按新旧路径一起处理。
  - **提交**　点「提交…」核对分支及全部已暂存文件，包括筛选隐藏的项目。进入确认页时，当前文件会切回已暂存差异。可逐个核对，填写说明后确认。只提交核对过的版本，未暂存的修改保留。分支或暂存内容有变时需重新核对。遇到提交钩子、签名要求、合并冲突或文件过滤器时，请在终端处理。SSH 写入途中断连后，先核对远端状态和历史。
  - **提交历史**　即使工作区已干净，也可以从当前分支历史选择提交，查看当时的文件差异。首次提交从空目录比较，合并提交与第一父提交比较。点「当前文件」查看磁盘上的最新内容。
  - **分支对比**　选择本地分支或已缓存的远端跟踪分支。例如在功能分支选择 `main`，可查看两者从共同祖先到当前提交的累计差异。对比不含未提交改动，也不联网更新分支。
  - **文件历史**　在目录预览或差异工具栏点历史图标，按当前路径查看影响它的提交。选择提交后直接显示差异。点路径旁的关闭按钮恢复全部提交。历史从当前 HEAD 查询。在 Git 变更中查看已暂存的重命名时，历史按钮会查询提交前的旧路径。
  - **筛选与跳转**　会话改动和 Git 列表可按路径筛选，左右箭头在筛选结果中切换文件，上下箭头在文件内跳转。当前会话运行结束后自动刷新可见的 Git 列表，侧栏隐藏时延迟到再次打开。

### 在输入框添加图片和文本文件

在输入框按 **Ctrl+V** 粘贴截图或文件，也可以拖入文件或点 **＋** 选择。Linux 桌面版从文件管理器粘贴时，会列出本机文件供确认，每次最多 4 个。普通浏览器如果只提供文件路径，请点 **＋** 选择原文件。

- 图片支持 PNG、JPEG，每张最多 1 MiB、每边最多 4096 像素。工作区图片和本机上传合计最多 4 张。请在支持图片的模型上勾选「激活视觉能力」，保存后附上文字说明发送。
- 在输入框末尾粘贴至少 2,000 个字符或 20 行文字时，会生成临时 `.txt` 附件。点文件名可预览、下载或转为正文，点 **×** 移除。在正文中间粘贴或替换选中文字时，仍直接插入原文。
- 临时附件随会话草稿保存，不写入项目目录。发送时，文件名和完整内容会附在正文后。手动选择的 UTF-8 文本文件仍直接插入正文。正文与文本附件合计最多 128 KiB。
- 聊天记录中你发送的长消息默认显示前 4 行，点 **展开全文** 查看其余内容。折叠只影响显示。
- 明确拒收时可以直接修改草稿、移除图片并重发。若显示「发送结果待核对」，请先点「核对上次发送」，避免重复提交。

---

<a id="data"></a>

## 数据、维护与安全

### 数据目录与升级

- 本地安装与运行数据统一存放在用户家目录下的 `~/.progressive-agent`（Windows 为 `%USERPROFILE%\.progressive-agent`，桌面端提取的运行时缓存也收纳在其下的 `desktop-runtime/<version>/`）；未设置 `HOME`/`USERPROFILE` 时才回退到 `$XDG_STATE_HOME/progressive-agent` 或 `%LOCALAPPDATA%\progressive-agent`。无参数启动时，若当前目录存在 `config/default.toml` 会自动加载它（默认不写死 `data_dir`，直接使用 `~/.progressive-agent`）；没有配置文件且当前目录已有历史 `.progressive-agent` 时会继续沿用。如需隔离实例，可通过 `--data-dir`、`PA_DATA_DIR` 或 TOML 中的 `data_dir` 显式指定。实际路径可在 **⚙ → 系统** 查看。
- 远程 SSH 工作区的 `pa-helper` 安装在远端用户家目录下的 `~/.progressive-agent-server/helper/<version>/pa-helper`，与远端本机可能存在的 `~/.progressive-agent` 明确分离。
- Linux 上因 Unix Socket 路径格式限制，`data_dir` 不得超过 **80 字节**，且目录权限须为 `0700`；Windows 多工作区通信使用 `127.0.0.1` 随机环回端口 + 256-bit 随机令牌握手，不受 Unix Socket 路径长度限制。
- 升级前先 `Ctrl+C` 停止旧进程并备份数据目录，再解压新版到独立目录启动；详见[停机备份与维护](docs/03-详细设计/开发运维与发布指南.md#offline-backup)。

<a id="verify-export"></a>

### 会话导出与资产清理

- 在 WebUI **会话工具 → 会话 → 导出** 可一键导出可读的 **JSON** 或 **Markdown** 对话记录，并支持单独导出 JSON 审计日志。
- 导出按启动时的快照逐条读取，后续新增的消息会在下一次导出中出现。JSON 和 Markdown 单份仍限制为 16 MiB。
- 停机后可通过以下命令扫描并回收未被引用的孤儿资产：

~~~bash
./progressive-agent --asset-gc /绝对路径/data                  # 仅预览
./progressive-agent --asset-gc /绝对路径/data --asset-gc-apply # 确认删除
~~~

<a id="remote-access"></a>

### 远程访问安全

默认仅绑定 `127.0.0.1`。**本程序不内置 HTTPS/TLS**，远程使用优先通过 SSH 端口转发：

~~~bash
ssh -L 8787:127.0.0.1:8787 user@your-host
~~~

如需绑定 `0.0.0.0`，严禁直接暴露公网，务必前置 Nginx/Caddy 等 TLS 反向代理并配好防火墙；反代场景下若需按真实来源 IP 做登录限流，按[可信反代配置](docs/04-插件接口文档/接入传输协议与客户端生命周期.md#webui-trusted-proxies)显式配置 `trusted_proxies`。

---

<a id="troubleshooting"></a>

## 常见问题

- **已经允许联网，Git 仍报 SSH 主机校验失败**　请先核对仓库地址和主机指纹。若工作区所在机器的账号已配好 SSH 信任和访问权限，可让主智能体只为剩余命令申请「仅本次在宿主执行」。SSH 工作区使用远端账号。批准后命令可使用该账号的文件和网络权限，请核对执行位置和完整命令。参见[命令授权说明](docs/03-详细设计/工作区工具与沙箱隔离设计.md#workspace-command-sandbox)。
- **提示找不到 WebUI 插件**：发布包请保留完整目录结构（确认 `plugins/webui/webui` 有可执行权限）；源码运行需先执行 `cargo build --workspace --bins`。若旧配置覆盖了失效的 `[ingress].command`，删除该覆盖即可。
- **端口被占用或页面打不开**：核对终端打印的实际监听地址；若 `8787` 被占，在 `config/local.toml` 的 `[ingress.config]` 修改 `port` 后重启（`--check-config` 不检测端口占用）。
- **找不到登录 Token 或提示 429**：核对终端输出的是 `WebUI login token:` 还是 `token file:`；若设置了 `PA_DEBUG_UI_TOKEN` 则直接使用该值（不回显）。60 秒内输错 5 次会触发 429 限流。
- **配置校验报“未知字段”**：用当前版本二进制执行 `--check-config`，排查是否残留已废除配置项。
- **页面正常但无法发送消息**：默认示例配置未启用模型，请前往 **⚙ → 服务商与模型** 填写有效 Key、启用模型并保存（注：「测试连接」仅验证管理接口连通性）。

---

## 文档导航与许可

文档总索引见 [docs/README.md](docs/README.md)：

| 目录 | 主题 | 推荐入口 |
| --- | --- | --- |
| `docs/01-功能需求清单/` | 功能需求 | [功能需求清单](docs/01-功能需求清单/功能需求清单.md) |
| `docs/02-系统规格需求/` | 系统规格 | [系统需求规格说明书](docs/02-系统规格需求/系统需求规格说明书.md) · [数据模型与业务接口参考](docs/02-系统规格需求/数据模型与业务接口参考.md) · [目标平台与验证矩阵](docs/02-系统规格需求/目标平台与验证矩阵.md) |
| `docs/03-详细设计/` | 架构与运维 | [总体架构与关键机制设计](docs/03-详细设计/总体架构与关键机制设计.md) · [上下文压缩设计](docs/03-详细设计/上下文压缩设计.md) · [开发运维与发布指南](docs/03-详细设计/开发运维与发布指南.md) |
| `docs/04-插件接口文档/` | 插件协议 | [插件接口参考](docs/04-插件接口文档/插件接口参考.md) · [接入传输协议与客户端生命周期](docs/04-插件接口文档/接入传输协议与客户端生命周期.md) |
| `docs/05-插件适配指南/` | 插件开发 | [插件适配实战指南](docs/05-插件适配指南/插件适配实战指南.md) |

本项目采用 [MIT 许可证](LICENSE)，第三方组件许可声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
