# 开发、运维与发布指南

本指南面向**从源码运行、本地开发调试、部署可选插件、做停机数据维护或打包发布**的开发者。默认所有命令在**仓库根目录**执行，临时文件统一放工作区 `tmp/`（不要使用系统 `/tmp/`）。

如果你只是想用现成的发布包，直接看项目首页 [README](../../readme.md)。

| 想干什么 | 直达 |
| --- | --- |
| 编译并从源码启动 | [源码构建与启动](#source)、[多工作区启动](#workbench-run) |
| 配环境变量与缓存预算 | [配置层级与环境变量](#environment)、[日志缓存预算](#journal-cache-budget) |
| 装可选文档/PDF/Office 预览插件 | [文档插件](#document-plugin)、[PDF 预览](#pdf-preview-plugin)、[Office 预览](#office-preview-plugin) |
| 停机备份、清理资产、重定位工作区 | [停机备份](#offline-backup)、[资产清理](#asset-maintenance)、[会话退役](#session-retention)、[工作区重定位/选身份](#workspace-relocation) |
| 跑本地测试与验证 | [验证与测试命令](#checks)、[测试文件定位](#test-map) |
| 打稳定包 / RC 包并验收 | [打包与发布](#versioning)、[第三方许可](#licenses) |
| 看代码分层与目录分工 | [代码结构](#code-layout) |

---

<a id="source"></a>

## 1. 源码构建与启动

### 1.1 环境要求

- **Rust**：仓库通过 [rust-toolchain.toml](../../rust-toolchain.toml) 固定 `1.95.0`（edition 2024）。打 Linux 静态 release 包还需 `x86_64-unknown-linux-musl` target 和 `musl-tools`。
- **C 编译器**：SQLite 是 `bundled` 编译进二进制的，需要 `build-essential`（gcc/cc）。
- **Python 3**：用于运行维护/验收脚本及可选 DeepSeek 插件（纯标准库）。
- **Node.js**（仅前端单测需要）：用于运行 `plugins/webui/tests/frontend/*.test.mjs`（原生测试器，无 `npm install`）。

Debian/Ubuntu 安装示例：

~~~bash
sudo apt-get update && sudo apt-get install -y git build-essential musl-tools bubblewrap
rustup toolchain install 1.95.0
rustup target add x86_64-unknown-linux-musl --toolchain 1.95.0
# 提前缓存依赖以便离线构建
cargo fetch --locked
~~~

Bash、项目测试和后台命令从 `/usr/bin/bwrap` 启动。运行账号需要能创建非特权用户命名空间，系统 bubblewrap 需要支持 `--ro-bind-fd` 与 `--disable-userns`。可以用 `/usr/bin/bwrap --help` 核对这两个参数。只启动工作台或使用普通文件工具可按需准备这项运行依赖。[命令工具实现](../../src/tools/backend/workspace_sandbox/linux.rs)

> 不要把本机 `musl-gcc` 强行设为 Rust 最终链接器，保持 [.cargo/config.toml](../../.cargo/config.toml) 默认配置即可。

### 1.2 仓库里的插件分工

- `crates/plugin-protocol/`：Core 与接入插件共用的 JSON-RPC 线协议和回环握手库。
- `plugins/webui/`：**唯一预置 Web UI**（Rust 实现，原生 HTML/CSS/JS 编译时嵌入二进制，运行时不依赖 Python 或 Node）。
- `plugins/python-deepseek/`：Python 3 标准库实现的 DeepSeek 模型传输与网页搜索插件。
- `plugins/python-documents/`：可选 DOCX/XLSX/PPTX/PDF 解析与编辑插件（独立虚拟环境 + `bwrap` 隔离）。
- `plugins/python-pdf-preview/` & `plugins/python-office-preview/`：可选单页预览 worker（由 WebUI 插件调用，Office worker 源码编入 WebUI）。

### 1.3 编译并启动 Debug Core

~~~bash
mkdir -p tmp
TMPDIR="$PWD/tmp" cargo build --workspace --locked --bins
cp -n config/example.toml config/local.toml

./target/debug/progressive-agent --check-config --config config/local.toml
./target/debug/progressive-agent --config config/local.toml
~~~

Core 会自动在同一 Cargo target 目录下找 `webui` 可执行文件；找不到或启动失败会直接非零退出（不会静默无界面）。需要构建 musl release 二进制时：

~~~bash
TMPDIR="$PWD/tmp" cargo build --workspace --release --locked --bins --target x86_64-unknown-linux-musl
~~~

---

<a id="workbench-run"></a>

## 2. Linux 多工作区工作台启动

Linux 下普通启动**默认启用多工作区**，不需要配 `[workspaces]`，也不强制需要 TOML：

~~~bash
/绝对路径/progressive-agent
~~~

- **无配置的数据位置**：当前启动目录已有 `.progressive-agent` 时继续使用它。新工作台保存在绝对 `XDG_STATE_HOME` 下的 `progressive-agent`，否则使用 `$HOME/.local/state/progressive-agent`。服务环境未提供这两个绝对目录时沿用原本地位置。显式 TOML 或 `PA_DATA_DIR` 按其配置定位。
- **首次启动（未配 `workspace_dir` 且数据目录无旧绑定）**：以空工作台启动，不会擅自把当前 shell 目录当项目登记。你在浏览器左栏点「＋」浏览并确认添加项目目录（默认允许浏览当前运行账号的家目录）。
- **已有旧工作区或显式 `workspace_dir`**：原样复用旧库与原 UUID，不复制、不改绑；默认数据目录中的服务商配置会共享给后续新增的工作区。
- **自定义可浏览目录**：在 TOML 中配置 `[workspaces]` 的 `data_dir` 与 `allowed_roots`（注意：显式注册表会把 `--config` 所在目录整体列为受保护路径，`allowed_roots` 不能落在里面）。

### 无界面（Headless）运行与稍后接入 WebUI

~~~bash
# 1. 仅启动 Core 宿主，不自动拉起 WebUI
/绝对路径/progressive-agent --headless

# 2. 另开同账号终端，通过私有 UDS socket 查工作区（默认 .progressive-agent/workspaces/workspaces.sock）
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"workbench.request","params":{"request":{"jsonrpc":"2.0","id":1,"method":"workbench.list","params":{}}}}' \
  | /绝对路径/progressive-agent --workspace-rpc "$PWD/.progressive-agent/workspaces/workspaces.sock"

# 3. 稍后手动连上 WebUI（Token 须 >= 32 个可打印 ASCII 字符）
read -rsp "输入工作台登录 token: " PA_DEBUG_UI_TOKEN; echo
export PA_DEBUG_UI_TOKEN
/绝对路径/webui --workbench-connect "$PWD/.progressive-agent/workspaces/workspaces.sock" --port 8790
~~~

关掉 WebUI 不会停掉 Core，重连后会看到同一批工作区和运行中会话。旧单工作区兼容入口为 `--legacy-single-workspace`（不用于 Linux 日常启动）；它不指定传输，受管插件仍按[启动配置](../../config/example.toml#L187-L190)选择 stdio 或回环。手动接入默认不信任代理头；在满足[反代部署约束](../04-plugin-api/api-transports-20261031.md#webui-trusted-proxies)时，可用 `--trusted-proxy IP` 为登录限速指定可信代理，参数可重复。

---

<a id="environment"></a>

## 3. 配置优先级、环境变量与部署硬限制

### 3.1 优先级与环境变量白名单

优先级从低到高：**内置默认 < 启动 TOML < 环境变量白名单 < 在线设置文件（overlay） < 允许的会话级设置**。相对路径统一以**配置文件所在目录**为基准（无配置文件时以当前工作目录为基准）。

支持的环境变量白名单（只有列出的名字会生效）：
- 基础：`PA_DATA_DIR`、`PA_WORKSPACE_DIR`、`PA_MAX_CLIENTS`、`PA_LOG_LEVEL`
- 运行时：`PA_RUNTIME_MAX_STEPS`、`PA_RUNTIME_MAX_TOOL_CALLS`、`PA_RUNTIME_MAX_MODEL_REQUESTS`、`PA_RUNTIME_MAX_TURN_SECONDS`、`PA_RUNTIME_CONTEXT_BUDGET_TOKENS`、`PA_RUNTIME_APPROVAL_TIMEOUT_SECONDS`
- 提示词：`PA_PROMPT_GLOBAL`、`PA_PROMPT_WORKSPACE`
- 模型：`PA_PROVIDER_PROFILE`、`PA_PROVIDER_BASE_URL`、`PA_PROVIDER_MODEL`、`PA_PROVIDER_API_KEY_ENV`、`PA_PROVIDER_CONNECT_TIMEOUT_MS`、`PA_PROVIDER_IDLE_TIMEOUT_MS`、`PA_PROVIDER_TOTAL_TIMEOUT_MS`、`PA_MODEL_PROVIDER`、`PA_MODEL_ID`（后二者须成对出现，不能与旧 `PA_PROVIDER_*` 或 `[provider]` 混用）
- 其他：`PA_INGRESS_CONFIG_JSON`（<=64 KiB JSON 对象）、`PA_EXPORTS_TTL_SECONDS`、`PA_STORAGE_JOURNAL_CACHE_MAX_BYTES`

> `PA_PROVIDER_API_KEY` 和 `PA_DEBUG_UI_TOKEN` 是**密钥值**不是配置项，`--check-config` 不会读取它们。WebUI 保存的在线配置分别落在 `<data_dir>/harness-settings.json` 与 `<data_dir>/provider-catalog.json`；工作台全局设置（团队默认、全局 `ai_approval`、全局自动提醒）落在宿主注册表目录的 `global-settings.json`，不在 TOML 或 ENV 中配置。

### 3.2 两条启动硬限制

1. **Socket 路径 107 字节上限**：Linux `sockaddr_un` 限制 socket 路径最长 107 字节。隐式布局下 `data_dir` 最多 **80 字节**，显式 `[workspaces].data_dir` 最多 **91 字节**；超限启动即报错退出。
2. **模型最小上下文窗口**：按默认工具集与提示词，首条主请求体约 40 KB（保守按 1 字节≈1 token 估算约 42K token）；声明上下文窗口过小的模型会在首请求前直接报 `context_window_exceeded`。

<a id="journal-cache-budget"></a>

### 3.3 会话日志缓存预算（`storage.journal_cache_max_bytes`）

每工作区的 `Storage` 默认最多为已校验的事件集合记账 64 MiB（`67108864` 字节），最多缓存 4 个会话。用 `PA_STORAGE_JOURNAL_CACHE_MAX_BYTES` 覆盖预算，设为 `0` 可关闭缓存。`session.state` 窗口借用已为本代日志完成核验的整卷缓存。如果没有现成的读取证明，状态请求逐条核验并只提取所需事实。序列化文件大小可能远小于解码所需内存。每个工作区可额外保留最近一份精简状态投影，其序列化内容最多取 512 KiB 与配置预算两者的较小值。稳定文件、创建记录、标题、回执和提交链仍相符时，界面可直接复用投影。控制、运行、输入和审批另按当前状态读取。刚写完、缓存已关闭、投影超过上限或显式请求完整状态时，沿用逐条读取。业务记录、SQL 结果、在途请求和分配器还会影响整个进程的峰值。[状态页与单条正文实测](../02-system-specification/harness-memory-and-latency.md#read-path-evidence) · [工作台启动实测](../02-system-specification/harness-memory-and-latency.md#core-recovery-evidence)

当一份已解码的日志超过缓存预算，后续普通追加可复用最近一次超限判断。它只保存会话 ID 和当时的文件大小。日志缩小或切换会话后按实际情况重新判断，所有追加仍核验提交身份和回执。[普通大卷追加实测](../02-system-specification/harness-memory-and-latency.md#append-evidence)

工作台对已读到末尾的 `session.transcript` 轮询可复用公开分页的核验结果，并保留空页的游标。[聊天空轮询实测](../02-system-specification/harness-memory-and-latency.md#transcript-idle-evidence)

公开的 `session.events` 最近页与游标页在首次读取时逐条核验日志，只保留所选页的事件正文。启用缓存时，最近一次读取还会留下该页的两个字节位置。如果文件和提交回执保持稳定，重读该页或顺序翻页可从这些位置读取。跳往较远的游标可能要读取较长的前缀。持续追加的会话会改变文件版本，在文件重新稳定前，追读可能反复扫描整卷。[公开事件分页的复测方法与数字](../02-system-specification/harness-memory-and-latency.md#core-memory-evidence)

---

## 4. 可选插件环境（文档解析与页面预览）

以下三个环境全都是**按需配置**——不装不影响 Core、代码工具和 WebUI 正常使用；装了但 `bwrap` 沙箱不可用时会明确报不可用，绝不降级成无沙箱直接解析。

<a id="document-plugin"></a>

### 4.1 文档插件（DOCX / XLSX / PPTX / PDF 读取、上传校验与副本写入）

- 模型要解析或编辑 DOCX、XLSX、PPTX 或 PDF 时，用运行模型工具的账号执行 `python3 scripts/setup_documents.py tools`，检查依赖清单后确认。默认虚拟环境为 `~/.local/share/progressive-agent/document-tools`。显式的 `tools.document_python` 优先。以下是手工建立隔离开发环境的等价方式。[依赖清单](../../plugins/python-documents/requirements.txt)
- 强制要求 `/usr/bin/bwrap`（root 所有、非符号链接、无 setuid/setgid、不可组/他人写入）与非特权 user/mount/net/PID namespace；虚拟环境解释器底层的真实 Python 须位于 `/usr` 下。

~~~bash
mkdir -p tmp
python3 -m venv tmp/document-plugin-env
TMPDIR="$PWD/tmp" tmp/document-plugin-env/bin/python -m pip install --only-binary=:all: \
  -r plugins/python-documents/requirements.txt

# 启用方式：在 config/local.toml 的 [tools] 下设置
# document_python = "/绝对路径/tmp/document-plugin-env/bin/python"

# 运行插件与 Core 组合测试（默认标记 ignored，必须显式 --include-ignored）
TMPDIR="$PWD/tmp" tmp/document-plugin-env/bin/python -B plugins/python-documents/test_plugin.py
TMPDIR="$PWD/tmp" tmp/document-plugin-env/bin/python -B plugins/python-documents/test_plugin.py --fixtures tmp/document-fixtures
TMPDIR="$PWD/tmp" PA_DOCUMENT_TEST_PYTHON="$PWD/tmp/document-plugin-env/bin/python" \
  PA_DOCUMENT_TEST_FIXTURES="$PWD/tmp/document-fixtures" \
  cargo test --offline --locked --workspace --all-targets -- --include-ignored --test-threads=2
~~~

<a id="pdf-preview-plugin"></a>

### 4.2 PDF 单页预览

- 默认从 WebUI 点原件交给本机系统应用打开。仅需要内置逐页预览时，在运行 WebUI 的 Linux 主机执行 `python3 scripts/setup_documents.py pdf`。该命令先列出将安装的组件，确认才执行。Debian 系支持 apt；其他发行版可按提示选对应软件包。
- 需要系统安装 PyGObject、Cairo/pycairo、字体和 **Poppler GLib `23.12.0` 或更高版本**（默认不再固定补丁版本，见 [DEF-TOOL-07](../01-functional-requirements/defects.md)）。 系统解释器须能加载 Poppler 的 GObject 类型库。本机 Debian 对应的包为 `gir1.2-poppler-0.18`。

~~~bash
TMPDIR="$PWD/tmp" /usr/bin/python3 -I -B plugins/python-pdf-preview/test_plugin.py
cargo test --offline --locked -p pa-webui --lib preview
~~~

<a id="office-preview-plugin"></a>

### 4.3 Office 单页预览（DOCX / XLSX / PPTX）

- 内置 Office 页面预览在 WebUI 主机上复用 PDF 渲染，并使用 LibreOffice 26.8.2 或更新版本。Debian 系运行 `python3 scripts/setup_documents.py office` 并确认后可使用标准 `/usr/lib/libreoffice` 安装。采用自备安装时设置 `PA_OFFICE_PREVIEW_HOME`。宿主管理的 WebUI 还需在 `[ingress].env_allowlist` 加入同名变量，再重启。显式的版本或 build ID 限制也通过该名单传入。共享工作台可用管理员管理的 `/opt` 或 `/usr/local` 下的安装。
- bundle 中的 `.so` / `.so.*` 可使用同目录的相对链接（可串联，最终须是普通文件）。绝对路径、跨目录或损坏的链接，以及可执行文件入口和配置的软链仍不接受。
- 详细边界与限额见 [文档与预览契约](workspace-tools.md#documents)。

---

## 5. 停机数据维护（备份、清理、重定位与身份选择）

> **铁律**：下面所有维护命令都必须**先停掉 Core 并确认进程已退出**。预览（不带 `--*-apply`）是只读的，核对返回的 `plan_id` 后再带上 `--*-apply PLAN_SHA256` 执行。离线命令按当前程序支持的数据库格式读取，不执行数据库迁移。

<a id="offline-backup"></a>

### 5.1 停机备份与恢复

备份会持有 `instance.lock` 并用 SQLite 在线备份 API 安全拷贝（含 WAL），默认**自动排除密钥、Token、临时导出和日志**，所以恢复后需要重新填模型 Key 和登录 Token。输出目录必须尚不存在。详见 [备份契约](kb-reuse.md#offline-backup)。

~~~bash
python3 -B scripts/offline_backup.py backup  --data-dir DATA --output NEW_BACKUP [--config FILE]
python3 -B scripts/offline_backup.py verify  --backup NEW_BACKUP
python3 -B scripts/offline_backup.py restore --backup NEW_BACKUP --output NEW_DATA
python3 -B scripts/offline_backup.py verify  --backup NEW_DATA
~~~

<a id="asset-maintenance"></a>

### 5.2 离线资产清理（Asset GC）

清理没有被任何会话/数据库/回放引用的孤儿资产，可选加上 `--asset-gc-debug-before <UTC_RFC3339>` 回收过期的请求诊断副本（不删会话本身）。详见 [资产保留契约](m1-contract.md#asset-retention)。

~~~bash
./target/debug/progressive-agent --asset-gc /绝对路径/data
./target/debug/progressive-agent --asset-gc /绝对路径/data --asset-gc-apply PLAN_SHA256
# 附带清理旧诊断副本：
./target/debug/progressive-agent --asset-gc /绝对路径/data --asset-gc-debug-before 2026-06-01T00:00:00Z
~~~

<a id="session-retention"></a>

### 5.3 会话保留核验与显式物理释放（退役）

删除标记（回收站）只是逻辑隐藏；要真正物理清理会话数据，必须先停机，提供该会话的完整导出 ZIP（单会话）或当前等价完整备份（单会话或 2–16 个互依会话组），核验无外部引用后显式执行。详见 [会话保留契约](m1-contract.md#session-retention)。

~~~bash
# 1. 预览核验（检查 checks_passed、blockers、retirement_available）
./target/debug/progressive-agent --session-retention /绝对路径/data \
  --session-id SESSION_UUID --full-backup /绝对路径/backup

# 2. 确认无误后执行物理释放（共享资产仍需另跑 --asset-gc）
./target/debug/progressive-agent --session-retention /绝对路径/data \
  --session-id SESSION_UUID --full-backup /绝对路径/backup \
  --session-retention-apply PLAN_SHA256
~~~

<a id="workspace-relocation"></a>

### 5.4 工作区路径搬迁（重定位）

项目文件夹搬家后，用此命令把旧工作区 UUID 绑定到新目录路径（不搬文件，也不改 TOML/`workspace-settings.json`，重定位后记得同步检查启动配置）。详见 [重定位契约](m1-contract.md#workspace-relocation)。

~~~bash
./target/debug/progressive-agent --workspace-relocate /绝对路径/data
./target/debug/progressive-agent --workspace-relocate /绝对路径/data \
  --workspace-id WORKSPACE_UUID --workspace-root /绝对路径/新项目目录
./target/debug/progressive-agent --workspace-relocate /绝对路径/data \
  --workspace-id WORKSPACE_UUID --workspace-root /绝对路径/新项目目录 \
  --workspace-relocate-apply PLAN_SHA256
~~~

<a id="workspace-identity"></a>

### 5.5 同一路径新建或切换工作区身份

一个目录路径下最多同时有一个 `active` 工作区身份，但可保留多个已归档身份。可在停机状态下为已归档路径另建全新身份，或切回查看旧归档身份。详见 [身份契约](m1-contract.md#workspace-identity)。

~~~bash
./target/debug/progressive-agent --workspace-identities /绝对路径/data
./target/debug/progressive-agent --workspace-identities /绝对路径/data --workspace-new-root /绝对路径/project
./target/debug/progressive-agent --workspace-identities /绝对路径/data --workspace-select-id WORKSPACE_UUID
# 确认预览后追加 --workspace-identity-apply PLAN_SHA256 执行
~~~

---

<a id="versioning"></a>
<a id="pack-run"></a>

## 6. 打包与发布验收

[pack.sh](../../pack.sh) 仅支持 Linux，支持两种版本通道（脚本不会创建或修改 Git tag）：

| 通道 | 命令示例 | 规则 |
| --- | --- | --- |
| **稳定发布** | `./pack.sh linux x86_64` | 从 HEAD 最近可达的 Git tag 取版本号（没有 tag 会失败）；要求精确快照请确保工作树干净且 `HEAD == tag`（核对 `MANIFEST.json` 中 `exact_tag_source=true`、`dirty=false`） |
| **显式 RC** | `./pack.sh linux-musl x86_64 --rc-version 0.2.0-rc.1` | 须为不带 `v` 的 prerelease 版本号且工作树干净；不是 GA |
| **本地调试包** | `./pack.sh --debug` | 仅用于本地调试，目录带 `-debug`，**切勿对外发布** |

<a id="artifacts"></a>

### 6.1 产物清单与覆盖保护

默认在仓库根目录生成解压目录和 `.tar.gz` 归档（如 `release-v1.2.3-progressive_agent/` 与 `release-v1.2.3-progressive_agent-x86_64-unknown-linux-musl.tar.gz`），已有同名文件时拒绝覆盖；可设 `PACK_OUT_DIR=/新目录` 指定输出位置（相对路径按当前 shell 目录解析）。

包内固定包含：`progressive-agent`、`plugins/webui/webui`、`plugins/python-deepseek/`、`plugins/python-documents/`、`plugins/python-pdf-preview/`、`config/example.toml`、`LICENSE`、`THIRD_PARTY_NOTICES.md`、`Cargo.lock`、`MANIFEST.json`、`SHA256SUMS` 与生成的使用说明（`python-office-preview` 源码已编译嵌入 Core）。不包含任何本地配置、会话数据或密钥。

<a id="targets"></a>

### 6.2 目标平台边界

- `./pack.sh linux x86_64`（默认 `x86_64-unknown-linux-musl`）与 `./pack.sh linux-gnu amd64`（`x86_64-unknown-linux-gnu`）已实测；
- `./pack.sh linux-musl arm64` 仅做了目标映射，需自备交叉工具链并实机验收；Windows x64/MSVC 与 OpenHarmony 仍待原生打包验收。

<a id="rc-acceptance"></a>

### 6.3 打包自测与 RC 归档验收

~~~bash
python3 -B scripts/test_pack_release.py

# 对打好的 RC 归档做独立验收（输出目录须为空且权限 <= 0700，不联网、不读真密钥）
install -d -m 700 tmp/rc-acceptance
TMPDIR="$PWD/tmp" python3 -B scripts/release_rc_acceptance.py \
  --archive /绝对路径/release-v0.2.0-rc.1-progressive_agent-x86_64-unknown-linux-musl.tar.gz \
  --output tmp/rc-acceptance \
  --expected-head "$(git rev-parse HEAD)" \
  --expected-version v0.2.0-rc.1
# GNU 包另加 --expected-target x86_64-unknown-linux-gnu
~~~

---

<a id="checks"></a>
<a id="verification"></a>

## 7. 本地验证与测试命令

### 7.1 一键分层入口（推荐）

通用验证可以从 Linux 或 Windows 原生终端启动。在仓库根目录运行 `python -B scripts/verify_local.py --profile portable`。Linux 上的解释器也可写作 `python3`。这条命令检查文档、全部前端行为、静态渲染、验证工具和 DeepSeek 插件的本机回环协议。加 `--profile browser` 会在同一条命令中运行浏览器夹具的交互回归。这些断言可在两个平台运行。需要 Linux pidfd、进程组或 Unix 定时器的用例在 Linux 验收，验证真实工作台仍需 Firefox 与本机 Core。两端均以 Python 和 Node 26 实跑。Linux Core、工作区子进程、真实 Firefox 的端到端验收仍使用下面的 Linux 入口。若从另一台机器操作，SSH 可直接运行工作区内的 Python 命令。[验证入口](../../scripts/verify_local.py)

~~~bash
TMPDIR="$PWD/tmp" python3 -B scripts/verify_local.py --profile fast      # fmt + clippy(-D warnings) + check_docs
TMPDIR="$PWD/tmp" python3 -B scripts/verify_local.py --profile unit      # Rust、WebUI（含静态渲染）、Python（含 DeepSeek 插件）
TMPDIR="$PWD/tmp" python3 -B scripts/verify_local.py --profile browser   # 浏览器烟测脚本自身单测（不启 Firefox）
TMPDIR="$PWD/tmp" python3 -B scripts/verify_local.py --profile optional  # Rust 含 ignored + PDF worker 测试
TMPDIR="$PWD/tmp" python3 -B scripts/verify_local.py --profile all       # 合并以上四档，重叠用例只跑一次
~~~

`--profile` 可重复传入，`--dry-run` 只打印命令。同一计划选了 `unit` 时，Python 脚本发现已覆盖 `browser` 的全部单测，不再独立启动；`optional` 只补跑 Rust 中标记为 `#[ignore]` 的用例，PDF worker 照常运行。单独选择各档的行为不变；`browser` 不启动 Firefox。以下两个 Python 插件单测档**只在显式选择时运行**，不随 `optional` 或 `all` 自动启用。

- `optional-docs`：用已安装依赖的[文档插件虚拟环境](#document-plugin)运行。
- `optional-office`：需要 Linux `bwrap`、已验证的 LibreOffice bundle、装有 `pypdf` 的 Python，以及原件和编辑件测试夹具（`original.*`、`edited.*`，各有 DOCX、XLSX、PPTX）。bundle 和夹具目录都必须在当前仓库的 `tmp/` 下。

~~~bash
TMPDIR="$PWD/tmp" tmp/document-plugin-env/bin/python -B scripts/verify_local.py --profile optional-docs

# 以下 Bundle 和夹具目录须先准备好；示例复用装有 pypdf 的文档虚拟环境。
TMPDIR="$PWD/tmp" PA_OFFICE_PREVIEW_BUNDLE="$PWD/tmp/office-bundle" \
  PA_OFFICE_PREVIEW_FIXTURES="$PWD/tmp/office-fixtures" \
  tmp/document-plugin-env/bin/python -B scripts/verify_local.py --profile optional-office
~~~

> 迁移前审计时，浏览器烟测仍按 schema 35 校验，而 Core 已升至 36（`DEF-GATE-01`）。Wave 1 已修复此问题，见[门禁实测](../02-system-specification/validation.md#wave-1-validation-20261130)。

### 7.2 常用单项命令

~~~bash
# Rust 格式、静态检查与测试（Linux GNU 默认；musl 另加 --target x86_64-unknown-linux-musl）
TMPDIR="$PWD/tmp" cargo fmt --all -- --check
TMPDIR="$PWD/tmp" cargo clippy --offline --locked --workspace --all-targets -- -D warnings
TMPDIR="$PWD/tmp" cargo test --offline --locked --workspace --all-targets -- --test-threads=2

# 前端、Python 脚本、DeepSeek 插件与文档检查
node --test plugins/webui/tests/frontend/*.test.mjs
TMPDIR="$PWD/tmp" python3 -B -m unittest discover -s scripts -p 'test_*.py'
TMPDIR="$PWD/tmp" python3 -B -m unittest discover -s plugins/python-deepseek -p 'test_*.py'
TMPDIR="$PWD/tmp" python3 -B scripts/check_docs.py
~~~

<a id="firefox-smoke"></a>

### 7.3 真实 Firefox 浏览器烟测（Loopback 模拟模型）

需本机有 Firefox 及装了 `marionette_driver` 的 Python 环境（下以 `tmp/browser-venv/bin/python` 示意），并先构建好 `target/debug/progressive-agent` 与 `target/debug/webui`：

~~~bash
# 同批只改会话主路径：一次运行登录与首发、停控/回放/导出、审批恢复、对话布局
TMPDIR="$PWD/tmp" PA_SMOKE_CORE_JOURNEY=1 tmp/browser-venv/bin/python -B scripts/browser_smoke_webui.py \
  --core target/debug/progressive-agent --ingress target/debug/webui --output tmp/ui-smoke-webui-core

# 同批只改工作区资料库编辑、审核、证据、分页、审计或图谱
TMPDIR="$PWD/tmp" PA_SMOKE_KB_JOURNEY=1 tmp/browser-venv/bin/python -B scripts/browser_smoke_webui.py \
  --core target/debug/progressive-agent --ingress target/debug/webui --output tmp/ui-smoke-webui-kb

# 默认完整 WebUI 流程（跨域、共享入口或发布相关验证按影响选用）
TMPDIR="$PWD/tmp" tmp/browser-venv/bin/python -B scripts/browser_smoke_webui.py \
  --core target/debug/progressive-agent --ingress target/debug/webui --output tmp/ui-smoke-webui-default

# 多工作区工作台（加 --headless-only 可免 Firefox 只测无 GUI 核心流程）
TMPDIR="$PWD/tmp" tmp/browser-venv/bin/python -B scripts/browser_smoke_workbench.py
~~~

[会话主路径快跑](architecture-review.md#browser-smoke-core-journey-mode)使用默认流程的同一前缀，报告标为 `journey: core-conversation`。它不验证设置中心、用量面板、Team、资料库、模型发现或重启。

[工作区资料库快跑](architecture-review.md#browser-smoke-workspace-kb-mode)使用默认流程中的条目、审核、证据、查询分页、审计及关系图段，报告标为 `journey: workspace-kb`。它不覆盖合并、归档、授权撤销、导出，也不生成会话回复。

两种快跑均不替代完整或深测，不能彼此混用，也不能叠加其他场景、可选能力预期或 Office 转换器配置；既有传输和超时选项可用。先攒齐同一验收目标下的改动，批末按风险选择所需旅程。只改离线编排且能证明行为等价时，优先用定向回归和仍有效的实跑证据，不逐个小改启动浏览器。若同一批已用相同构件跑过覆盖目标旅程的默认流程，不再另跑快跑。

专项场景通过环境变量切换（均走本地模拟 Provider，不发真实网络请求），常用开关：`PA_SMOKE_SESSION_GOAL=1`、`PA_SMOKE_SESSION_THINKING=1`、`PA_SMOKE_PRIMARY_IMAGE=1`、`PA_SMOKE_ARTIFACTS=1`、`PA_SMOKE_IMAGE_UPLOADS=1`、`PA_SMOKE_DOCUMENT_UPLOADS=1`、`PA_SMOKE_INPUT_DOCUMENT_PREVIEWS=1`、`PA_SMOKE_OFFICE_PREVIEW=1`、`PA_SMOKE_JOBS=1`、`PA_SMOKE_AUTOMATIONS=1`、`PA_SMOKE_QUESTIONS=1`、`PA_SMOKE_MEMBER_OBSERVATION=1`。

### 7.4 Harness 固定任务基线与离线缓存分析

<a id="固定任务耗时"></a>
<a id="真实基线离线预检"></a>
<a id="real-baseline-operator-checklist"></a>
<a id="real-baseline-billing"></a>
<a id="cache-baseline-offline"></a>

- **本地模拟基线**（2 项固定任务，loopback，不消耗真实 API）：
  ~~~bash
  TMPDIR="$PWD/tmp" python3 -B scripts/test_harness_baseline.py
  TMPDIR="$PWD/tmp" python3 -B scripts/harness_baseline.py --output tmp/harness-baseline-local
  ~~~
  报告分别记录单任务墙钟耗时（`timing.task_wall_elapsed_ms` 与分阶段 `phases_ms`）和整组墙钟耗时（`timing.suite_wall_elapsed_ms`），不把子阶段之和冒充整组实测。
- **真实模型基线（强审批门禁，防误烧钱）**：
  1. 准备版本 4 无凭据计划 JSON（含 `manifest_sha256`、`core_sha256`/`webui_sha256`、每任务预算、费率及操作者核对的账号硬支出上限证据摘要），先计算待核对摘要：`sha256sum scripts/baseline_tasks.json target/debug/progressive-agent target/debug/webui`。
  2. **离线预检**（不读 Key、不联网）：
     ~~~bash
     PA_BASELINE_REAL_AUTHORIZED="$APPROVED_PLAN_SHA256" \
       python3 -B scripts/harness_baseline.py --mode real --authorize-real --preflight \
       --real-plan "$BASELINE_PLAN"
     ~~~
  3. **正式执行**（须确认专用账号、硬限额与账单归属后，再不回显地注入 `PA_BASELINE_PROVIDER_KEY` 和 `PA_BASELINE_REAL_ACCOUNT_REF`，把 `--preflight` 换为 `--execute-real`；同一计划摘要在工作区账本 `tmp/harness-real-approvals/` 中只能执行一次，同账号标签加锁防并发）。
  4. **离线账单对账**：拿到账单后用 `scripts/reconcile_baseline_cost.py --report ... --receipt ... --reviewed-receipt-sha256 ... --output ...` 生成独立对账侧文件，核对实付金额与账号硬限额。
- **离线缓存命中率分析**：对 `full` 会话导出 ZIP 运行 `python3 -B scripts/cache_baseline.py --binary target/debug/progressive-agent --source recorded "$PRIVATE_EXPORT_ZIP"`，按冷启动、稳定轮次、时钟边界和压缩后分组统计前缀稳定性与命中率（不联网、不输出会话正文）。

<a id="test-map"></a>

### 7.5 测试文件速查

| 测试范围 | 位置 |
| --- | --- |
| 单元测试（挂载为模块 `cfg(test)`） | `tests/unit/{storage,runtime,providers,tools,core,exports}/` 及 `tests/unit/kb*.rs` |
| 端到端集成测试 | `tests/m1_application.rs`、`tests/native_workspace_service.rs`、`tests/workbench_worker.rs`、`tests/core_ingress.rs`、`tests/plugin_{stdio,restart}.rs`、`tests/m2_*_settings.rs`、`tests/team_*.rs`、`tests/kb_*.rs`、`tests/{asset_gc,session_retention,workspace_relocation,workspace_identity}.rs` |
| WebUI 后端与前端测试 | `plugins/webui/tests/{http,loopback,workbench_host}.rs`、`plugins/webui/tests/unit/`、`plugins/webui/tests/frontend/*.test.mjs` |
| 插件与运维脚本测试 | `plugins/python-*/test_plugin.py`、`scripts/test_*.py` |

---

<a id="licenses"></a>

## 8. 第三方许可材料

发布包带本项目 [LICENSE](../../LICENSE) 和 [THIRD_PARTY_NOTICES.md](../../THIRD_PARTY_NOTICES.md)，不预置几百份第三方原文。需要生成或导出完整第三方许可材料时在源码根目录执行：

~~~bash
cargo fetch --locked
python3 scripts/license_inventory.py
python3 scripts/license_inventory.py --check
python3 scripts/license_inventory.py --export target/third-party-licenses.tar.gz
~~~

<a id="license-generator-assessment"></a>

### 8.1 生成器替代评估

**当前不替换，也不维护第二套发布材料流程。** 现有[生成器](../../scripts/license_inventory.py#L11-L31)不只做 SPDX 许可策略判定：它按锁定的离线 resolve 图覆盖普通、开发和构建 registry 依赖，保留逐包原文、精确版本的审核来源与 SHA-256，提供[只读校验](../../scripts/license_inventory.py#L1330-L1406)和[校验后不覆盖导出](../../scripts/license_inventory.py#L1422-L1458)。[发布清单](../../scripts/pack_release.py#L1191-L1200)继续指向这一个生成入口。

| 候选 | 能交付的材料 | 与现有交付的差异 |
| --- | --- | --- |
| `cargo-about` | [JSON／Handlebars 许可报告](https://embarkstudios.github.io/cargo-about/cli/generate/output.html)，含许可证文本和依赖归属 | [按配置优先级满足 SPDX 表达式](https://embarkstudios.github.io/cargo-about/cli/generate/config.html#the-accepted-field)，如 `MIT OR Apache-2.0` 可只取一个；[离线模式](https://embarkstudios.github.io/cargo-about/cli/generate/index.html#--offline)不会获取外部仓库原文。报告不能直接替代逐包保存的原文与本地审核补充；公开 CLI 未提供等价的只读校验与防覆盖归档。 |
| `cargo-deny` | [许可策略检查](https://embarkstudios.github.io/cargo-deny/checks/licenses/index.html)和[依赖许可列表](https://embarkstudios.github.io/cargo-deny/cli/list.html) | 可识别或检查许可表达式，但列表不交付逐包原文字节、来源与摘要索引，也不校验或导出当前材料。 |

本次用真实锁定图离线生成并复查：292 个 registry 依赖、492 份原文、5 项已审核补充，待人工复核为零；归档中 494 个文件与清单及摘要一致。51 项库存与打包回归通过（含[锁定图](../../scripts/test_license_inventory.py#L512-L564)和[发布契约](../../scripts/test_pack_release.py#L140-L163)）。候选比较基于公开 CLI 契约，未安装或运行候选。

重新评估前，须有固定版本、可离线获取的单一替代流程，在同一锁定图上交付等价的原文、审核来源、只读校验与防覆盖归档，并保持发布清单契约；能删除旧实现且净减维护成本才替换。

---

<a id="code-layout"></a>

## 9. 代码架构与目录分工

一句话架构：**Core 管全部业务状态、模型、工具与持久化；WebUI 只是受信任的接入外壳，绝不碰数据库、日志文件或 API Key**。

依赖单向流动：`main / config` → `Host / Workspaces` → `Core` → `Runtime / Exports / KB` → `Storage / Tools / Providers` → `Wire / Journal / plugin-protocol`。

| 目录 / 文件 | 负责什么 |
| --- | --- |
| `src/main.rs`、`src/config.rs` | CLI 入口（普通启动、headless、离线维护子命令）与配置加载/校验 |
| `src/workspaces.rs`、`src/workspaces/`、`src/workbench_worker.rs` | Linux 多工作区宿主（私有 UDS）、worker 子进程管理与全局设置 |
| `src/host.rs`、`src/host_loopback.rs` | 托管接入插件（WebUI）的 stdio / 认证回环桥接、背压与重启回收 |
| `src/core.rs`、`src/core/` | 全部 208 个业务 RPC 分发、客户端会话登记、能力声明（`system.info`） |
| `src/runtime.rs`、`src/runtime/` | Agent 主循环（turn/step）、工具批次、审批、恢复、目标、自动化、进度、团队协调 |
| `src/storage.rs`、`src/storage/`、`src/journal.rs` | 单写者 `instance.lock`、SQLite（schema 37）+ 每会话 JSONL（v2）+ 不可变资产、离线维护 |
| `src/providers/`、`src/provider_settings.rs` | DeepSeek / OpenAI Chat / Responses / Anthropic 四协议适配、SSE 流、续接与模型发现 |
| `src/compaction.rs`、`src/projection.rs`、`src/bundle.rs`、`src/exports.rs` | L1/L2 上下文压缩、纯冻结回放、Full/Metadata 导出包构建与零信任校验 |
| `src/tools.rs`、`src/tools/`、`src/web_read.rs`、`src/remote_ssh.rs`、`plugins/webui/src/preview/` | 文件/编辑/搜索/命令、`bwrap` 工作区沙箱、静态网页读取、SSH 工具与文档/页面预览桥 |
| `src/kb.rs`、`src/kb/`、`src/history_access.rs`、`src/history_access/` | 工作区/全局两级知识库、提案合并与跨会话/附加根内存授权 |
| `plugins/webui/` | 唯一预置 WebUI（Rust HTTP/WS 服务 + 75 个嵌入的原生静态前端文件，无构建链） |
| `crates/plugin-protocol/` | 共享 JSON-RPC 2.0 协议定义与回环 HMAC 握手（1 MiB 单帧、64 批项上限） |

> 接入层硬约束：单帧 ≤ 1 MiB、单批 ≤ 64 项、全局待写/在途 ≤ 128、每 WS 并发 RPC ≤ 16、普通请求超时 30 s（作业等待/停止/Office 预览 40 s，模型发现 155 s）；实时推送可能丢失，前端必须按 `seq` 分页对账。
