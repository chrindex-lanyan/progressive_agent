# Progressive Agent Desktop (Tauri 2)

Progressive Agent 的桌面壳（支持 **Linux x86_64** 与 **Windows x64**）。壳层不重写 WebUI，只负责管理本地 Core/WebUI
进程、一次性 token 自动登录、单实例、托盘、崩溃重启、原生保存/错误对话框和发布打包
（Linux 为 AppImage，Windows 为便携 `.zip` 与可选 NSIS 安装包）。完整方案见
[桌面端实施方案](../docs/功能迭代待办/桌面端实施方案-2026-12-13.md) 与
[ADR-093](../docs/03-详细设计/架构决策记录.md#adr-093)。

## 目录结构

- `shell-core/`：纯 Rust 进程监督（Linux 进程组 + `PR_SET_PDEATHSIG`；Windows Win32 Job Object）、runtime manifest 校验、数据目录解析、实例锁探测、
  端口选择、token、登录解析、回退登录脚本、外链打开错误分类、导航/下载/标题策略与
  日志轮转。无图形库依赖，可直接 `cargo test`。
- `src-tauri/`：薄 Tauri 2 壳，独立 `Cargo.lock`，调用 `shell-core` 与平台原生对话框
  （Linux 复用 GTK3/WebKitGTK，Windows 使用 Win32 API 与 WebView2，均不注册任何 Tauri IPC 命令）。
- `runtime/`：打包前暂存 Core、WebUI、预置 DeepSeek 插件（`pa-provider-deepseek`）、可选的浏览器插件（`pa-browser`）、SSH 插件（含双架构 Linux `pa-helper`）、许可文件与 `runtime-manifest.json` 的目录
  （产物被 `.gitignore` 忽略，不提交到仓库）。
- `scripts/stage-runtime.sh`（Linux）与 `scripts/stage-runtime.py` / `scripts/stage-runtime.ps1`（Windows）：把构建产物复制到 `runtime/` 并原子生成 `runtime-manifest.json`。

## 已实现能力

- 启动参数：支持 `-c, --config <PATH>`（透传给 Core）、`-d, --data-dir <DIR>`
  （相对路径按调用方当前工作目录解析）、`-h, --help` 与 `-V, --version`。
- 数据目录解析：`--data-dir` → 显式 `PA_DATA_DIR` → `--config` 中的
  `[workspaces].data_dir`（须为绝对路径）/ 顶层 `data_dir`（相对路径按配置文件所在目录锚定）→
  Linux `~/.progressive-agent`（无 `HOME` 时回退 `XDG_STATE_HOME/progressive-agent`）；
  Windows `%USERPROFILE%\.progressive-agent`（无 `USERPROFILE`/`HOME` 时回退 `%LOCALAPPDATA%\progressive-agent`）。
- 启动前探测 `workspaces/registry.lock`（Linux / Windows 默认多工作区模式）、`registry.lock`
  （显式 `[workspaces]` 模式）和 `instance.lock`（单工作区模式），不创建锁文件；
  启动失败时按本次启动的 `core.stderr.log` 偏移识别锁冲突并直接提示退出，不进入崩溃重启。
- 启动 Core 时传入 `--no-ingress-overlay`（以及可选 `--config <ABS_PATH>`），防止已有浏览器模式保存的
  `ingress-settings.json` 覆盖桌面端分配的 loopback 端口与一次性 token。
- runtime manifest 校验、SHA-256 校验，以及资源无执行位时复制到
  `<data_dir>/desktop-runtime/<version>/`（默认 `~/.progressive-agent/desktop-runtime/<version>/`，0700 目录；
  仅 Core/WebUI/预置插件可执行文件设为 0755，其余文件 0644）；复用缓存前逐项核对与源 manifest 的
  SHA-256 一致，防止同版本重打包或缓存篡改沿用旧文件。
- 选择空闲 loopback 端口；每次启动生成 32 字节随机 token，经
  `PA_DEBUG_UI_TOKEN` 注入，日志和 Debug 输出均不包含 token。
- 进程树监督与退出回收：Linux 使用独立进程组 + `PR_SET_PDEATHSIG=SIGTERM`（退出时 SIGTERM 进程组、超时 SIGKILL）；Windows 使用 Win32 Job Object（`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`）并先通过关闭 Core 私有 stdin 触发优雅退出、超时再终止 Job。
- 单实例：第二次启动只恢复并聚焦已有窗口，不启动第二个 Core
  （`tauri-plugin-single-instance`；Linux 依赖 DBus，Windows 使用命名互斥体）；若二次启动传入了与当前实例不同的
  `--config` / `--data-dir`，会弹出明确提示，避免静默忽略参数。
- Linux 在每次关窗时先检查本进程的 GTK 托盘图标是否可见且已嵌入 X11 托盘。
  未检测到嵌入图标时，再通过会话 D-Bus 查询 `org.kde.StatusNotifierWatcher` 或
  `org.freedesktop.StatusNotifierWatcher` 的 `IsStatusNotifierHostRegistered` 属性，
  并以 `StatusNotifierHost-*` 名称作为回退。Windows 使用系统托盘图标。菜单提供显示主窗口、
  打开日志目录、版本信息和「退出应用（停止运行中的任务）」。Linux AppIndicator 点击通常展开菜单，菜单首项可唤起主窗口。
  桌面端启动时自动登录，工作台菜单不单独提供注销。桌面和浏览器登录在本次 WebUI 服务运行期间有效。
  空闲只回收 Core 连接，再次访问时自动建立连接。浏览器仍可主动退出。
  仅在检测到托盘宿主且 Core 未陷入致命错误时关闭窗口隐藏到托盘；若启动或恢复已彻底失败且无活动 Core，
  关闭窗口会直接退出进程，避免残留空壳阻塞后续单实例启动；无托盘宿主时弹出原生退出确认对话框。
  GNOME X11 上的 [Status Icons](https://extensions.gnome.org/extension/7332/status-icons/) 可接收传统托盘图标，无需额外安装 [AppIndicator](https://extensions.gnome.org/extension/615/appindicator-support/)。
  若窗口隐藏后扩展被禁用，可再次启动应用，单实例回调会尝试唤起原窗口。
- Core 运行期意外退出时按 1s/2s/4s 重启，最多 3 次；耗尽后自动唤起主窗口并弹出
  包含日志目录复制入口的原生错误对话框，不静默丢弃。
- 轮询 `GET /healthz`（仅 2xx 才解析就绪状态，忽略启动期 503）就绪后 `POST /api/login`，
  从 `Set-Cookie` 解析 `pa_workbench_session` 或 `pa_session`；Linux 上直接通过 WebKitGTK
  `CookieManager::add_cookie`、Windows 上通过 WebView2 `set_cookie` 写入并核对后再导航到
  `http://127.0.0.1:<port>/`（避免与异步导航竞态），失败时保留一次性同源
  `fetch('/api/login')` 回退（token 不进 URL、用后立即清零）。主窗口同时注册文档起始初始化脚本，
  在 loopback origin 首次加载 `theme.js` 前写入 `progressive-agent.ui-boot-hint`，消除冷启动短暂闪烁登录页。
- 主窗口导航、下载与窗口集成：
  - 只允许精确的 loopback origin；`on_navigation` 与 `on_new_window` 均拒绝新建窗口
    并将其他 HTTP(S) 链接交给系统默认应用打开（Linux `xdg-open`，Windows `ShellExecuteW`）；`file:`、`javascript:`、`data:` 一律拒绝。
  - 外链打开失败或非零退出时，弹出包含可复制 URL/路径的原生错误对话框。
  - `on_download` 校验应用同源或同源 `blob:`，弹出原生保存对话框（Linux `GtkFileChooserNative`，Windows 延迟 WebView2 下载 + Win32 `GetSaveFileNameW`；
    取消即中止下载，下载失败弹原生错误提示）。
  - 禁用 Tauri 拖拽拦截（让 HTML5 拖拽直达 WebUI）、启用剪贴板访问、同步 `document.title`
    到原生窗口标题。
  - 无边框窗口（`decorations(false)`，Linux 与 Windows 均启用）：WebUI 顶栏与启动/错误页（`frontend/index.html`）均充当自定义标题栏，提供
    拖拽与最小化/最大化/关闭按钮。Linux 通过 WebKit 脚本消息处理器、Windows 通过 WebView2 `WebMessageReceived` 接收 `minimize`、`toggle-maximize`、`close`、`drag` 四个窗口动作，不向页面开放 Tauri IPC。Linux 脚本处理器挂载失败时自动回退原生标题栏。
    Linux 桌面版可在「设置 → 系统」查看 WebGL 探测结果。点击「查看 WebKit 图形详情」时，桌面壳通过无参数的 `graphics-info` 打开独立的 `webkit://gpu` 窗口。「WebKit 原生 GL」显示诊断页的 `GL_RENDERER`，不会发送给 Core。WebKitGTK 2.40 使用通用表中的离屏探测值，后续稳定版读取渲染进程表，缺失时显示「无法确认」。例如 `llvmpipe` 表示此次检测的 GL 上下文使用 CPU，主窗口的合成设备可能不同。
- Linux 图形、图标与字体渲染：
  - AppImage 窗口与任务栏图标：Linux 启动时固定 GLib `prgname` / Wayland `app_id` 为 `progressive-agent-desktop`，并在 AppImage 环境（`APPDIR`/`APPIMAGE` 非空）自动在 `$XDG_DATA_HOME/applications/progressive-agent-desktop.desktop`（默认 `~/.local/share/applications/`）写入 `NoDisplay=true` 托管条目与 128×128 图标，使 GNOME / KDE Wayland 的任务栏、Dock 与 Alt-Tab 能正确匹配窗口图标（同时把 `tauri.conf.json` 默认窗口图标提升为 `128x128.png` 供 X11 使用）。若用户或 Gear Lever / AppImageLauncher 等工具已存在同名或含 `StartupWMClass=progressive-agent-desktop` 的外部 `.desktop` 条目，会自动避让不覆盖（并清理旧的托管隐藏条目）；可通过 `PA_DESKTOP_NO_DESKTOP_ENTRY=1` 关闭自动同步。
  - Linux 桌面沿用系统的 GTK 抗锯齿、字体微调与子像素顺序，保留 GNOME 的灰度设置，无需再设置 `PA_DESKTOP_PRESERVE_GTK_XFT=1`。可在 `desktop.log` 的 `linux font/display` 行查看启动时的显示器、Xft 和 FreeType 参数。
  - AppImage（`APPDIR` 非空）优先保留调用方在 `$APPDIR` 外配置的 `FONTCONFIG_PATH` 和 `FONTCONFIG_FILE`。若仅配置了外部路径，PA 会移除 AppRun 注入的内部配置文件变量。未指定外部配置时使用宿主机的 `/etc/fonts`。Linux 启动时若未指定 `FREETYPE_PROPERTIES`，默认启用 `cff:no-stem-darkening=0 autofitter:no-stem-darkening=0` 加深字体笔画。
  - Linux 桌面「设置 → 系统 → 图形模式」与托盘「图形模式…」共用 PA 数据目录下的 `desktop-graphics.json`。选择后立即保存，完全退出再启动生效。托盘使用独立 GTK 对话框，主窗口白屏时也能操作。
    - 自动模式检测到 NVIDIA DRM 驱动时使用兼容加速，其他环境沿用 WebKit 默认值。
    - 兼容加速设置 `WEBKIT_FORCE_DMABUF_RENDERER=1` 和 `WEBKIT_DMABUF_RENDERER_FORCE_SHM=1`，请求通过共享内存传递画面。实际合成策略请查看「系统」和 WebKit 诊断页。
    - 软件渲染设置 `WEBKIT_DISABLE_COMPOSITING_MODE=1` 和 `WEBKIT_SKIA_ENABLE_CPU_RENDERING=1`，关闭页面加速合成并请求 CPU 绘制。WebGL 有独立的渲染路径。
    - 显式设置 WebKit 渲染环境变量时优先使用外部设置，PA 不再叠加以上变量。
- `withGlobalTauri=false`，不注册任何 JS command；页面没有 Tauri IPC。
- 壳层日志写在数据目录的 `desktop.log`（0600，1 MiB 轮转）；Core 的
  stdout/stderr 分别写入 `core.stdout.log`/`core.stderr.log`（0600）。
- `tauri.conf.json` 已补齐 AppImage / `.desktop` 分类、描述、许可证、
  `createUpdaterArtifacts=false` 与 `bundleMediaFramework=false`；根仓库
  `scripts/license_inventory.py` 支持 `--manifest-dir desktop` 与
  `--manifest-dir desktop/src-tauri` 生成和核对桌面端依赖许可证清单。

## 实机验收关注项

- Linux AppImage 与 Windows 便携版 / NSIS 安装包在目标桌面环境上的实机交互核对：
  登录 cookie 写入与回退路径、托盘可见性、
  单实例恢复与冲突提示、原生下载/拖拽/剪贴板、无边框窗口控制与进程回收。
- GNOME 分别在 X11 仅启用 Status Icons、启用 AppIndicator 和无托盘三种环境验收。
  有托盘时，标题栏或任务栏关闭窗口后任务继续运行，托盘「显示主窗口」能恢复原窗口。
  无托盘时应询问是否退出，取消后窗口保留。托盘「退出应用」应停止 Core。
  在有 X11 托盘的 Linux 桌面上，从仓库根目录运行以下命令可单独验证无 D-Bus 宿主时的图标检测。

  ```sh
  GDK_BACKEND=x11 dbus-run-session -- cargo test --locked --manifest-path desktop/src-tauri/Cargo.toml --lib xembed_icon -- --ignored
  ```
- Ubuntu 22.04 较低 glibc 基线 AppImage 兼容构建复核。

## 构建

构建 AppImage 推荐 Ubuntu 22.04 或 Debian 12（WebKitGTK 4.1 + 较低 glibc 基线）。

### Windows x64 构建与打包（MSVC + WebView2）

前置依赖：

- Rust `1.95.0`（`x86_64-pc-windows-msvc`）与 Visual Studio Build Tools（MSVC C++ 工具链与 Windows SDK）
- 在仓库根目录安装两套纯 Rust Linux musl 目标（供 `pack.ps1` 用 `rust-lld` 原生交叉编译完整 `x86_64` + `aarch64` SSH `pa-helper`）：`rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl`
- Python `3.10+`
- Microsoft Edge WebView2 Runtime（Windows 11 默认自带）
- 可选：`cargo install tauri-cli --version '^2' --locked`（仅在需要 `--desktop-bundle nsis` 生成 NSIS 安装包时需要）

在仓库根目录执行统一打包入口（默认同时构建 WebUI `.zip` 与便携桌面 `.zip` 及 `.sha256`，并自动交叉编译内嵌 Linux `x86_64` / `aarch64` musl `pa-helper`）：

```powershell
.\pack.ps1                              # 同时构建 WebUI .zip 与便携桌面 .zip
.\pack.ps1 --package desktop            # 仅构建便携桌面 .zip
.\pack.ps1 --package desktop --desktop-bundle nsis   # 构建 NSIS 安装包（需 cargo-tauri）
.\pack.ps1 --linux-host <ssh-host>      # 本机构建 Windows + SSH 远端构建 Linux 并回传校验产物
.\pack.ps1 --linux-host <ssh-host> --linux-only      # 仅触发远端 Linux 构建并回传产物
```

也可通过环境变量 `PA_LINUX_BUILD_HOST`（可选 `PA_LINUX_BUILD_REPO`）指定默认 Linux 构建主机；远端构建在隔离临时目录执行并复用已有 Cargo 缓存，不修改远端工作区。

分步构建桌面端或调试运行（`.cargo/config.toml` 已不再硬编码单平台默认 `build.target`，Windows 可直接运行原生 `cargo` 命令；如需与 `pack.ps1` 共用 `target/x86_64-pc-windows-msvc` 缓存，可显式附加 `--target x86_64-pc-windows-msvc`）：

```powershell
cargo build --release --workspace --bins
desktop\scripts\stage-runtime.ps1
cargo build --release --manifest-path desktop\src-tauri\Cargo.toml
```

### Linux 完整系统依赖（一次性安装）

Debian 12 / Ubuntu 22.04+ 一次性安装桌面壳所需的全部 GTK3 / WebKitGTK 4.1 / libsoup3 / DBus / AppIndicator 与 AppImage 打包依赖：

```bash
sudo apt-get update && sudo apt-get install -y \
  build-essential pkg-config curl wget file \
  libssl-dev libdbus-1-dev \
  libglib2.0-dev libatk1.0-dev libcairo2-dev libpango1.0-dev libgdk-pixbuf-2.0-dev \
  libgtk-3-dev libsoup-3.0-dev libjavascriptcoregtk-4.1-dev libwebkit2gtk-4.1-dev \
  libayatana-appindicator3-dev librsvg2-dev \
  patchelf libfuse2
cargo install tauri-cli --version '^2' --locked
# 在仓库根目录安装两套 Linux musl 目标，使 ./pack.sh 的 WebUI 与 AppImage 完整携带 x86_64 + aarch64 SSH pa-helper：
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
```

全部依赖与 `pkg-config` 模块对照（与 `desktop/src-tauri/Cargo.lock` 中所有原生 `*-sys` crate 对应）：

| `pkg-config` 模块（`.pc`） | Debian / Ubuntu 开发包 | 对应 crate / 用途 |
| --- | --- | --- |
| `glib-2.0`, `gobject-2.0`, `gio-2.0` | `libglib2.0-dev` | `glib-sys` / `gobject-sys` / `gio-sys`（GLib 事件循环与会话 DBus 托盘探测） |
| `atk` | `libatk1.0-dev` | `atk-sys`（GTK3 无障碍接口） |
| `cairo`, `cairo-gobject` | `libcairo2-dev` | `cairo-sys-rs`（GTK3 渲染） |
| `pango` | `libpango1.0-dev` | `pango-sys`（GTK3 文本布局） |
| `gdk-pixbuf-2.0` | `libgdk-pixbuf-2.0-dev` | `gdk-pixbuf-sys`（窗口/托盘图标解码） |
| `gdk-3.0`, `gdk-x11-3.0`, `gtk+-3.0` | `libgtk-3-dev` | `gdk-sys` / `gdkx11-sys` / `gtk-sys`（主窗口、原生保存/确认对话框；同时拉入 X11/Wayland 头文件） |
| `libsoup-3.0` | `libsoup-3.0-dev` | `soup3-sys`（WebKitGTK 4.1 Cookie 写入） |
| `javascriptcoregtk-4.1` | `libjavascriptcoregtk-4.1-dev` | `javascriptcore-rs-sys`（WebKitGTK JS 引擎绑定） |
| `webkit2gtk-4.1` | `libwebkit2gtk-4.1-dev` | `webkit2gtk-sys`（内嵌 WebView 与原生下载处理） |
| `dbus-1` | `libdbus-1-dev` | `libdbus-sys`（`tauri-plugin-single-instance` 单实例 DBus 通信） |
| `ayatana-appindicator3-0.1` | `libayatana-appindicator3-dev` | `libappindicator-sys` / `tray-icon`（系统托盘） |
| — | `librsvg2-dev`, `libssl-dev`, `patchelf`, `libfuse2`, `pkg-config`, `build-essential`, `curl`, `wget`, `file` | AppImage 打包工具链（`tauri-bundler` / `linuxdeploy` / `appimagetool`） |

编译前可用 `pkg-config` 一次性核对全部 16 个 `.pc` 模块是否就绪（`./pack.sh` 构建桌面端前也会自动执行同等预检并一次性列出全部缺失项）：

```bash
pkg-config --exists \
  glib-2.0 gobject-2.0 gio-2.0 atk cairo cairo-gobject pango gdk-pixbuf-2.0 \
  gdk-3.0 gdk-x11-3.0 gtk+-3.0 libsoup-3.0 javascriptcoregtk-4.1 webkit2gtk-4.1 \
  dbus-1 ayatana-appindicator3-0.1 && echo "OK"
```

> 在容器或无 `/dev/fuse` 环境中打包 AppImage 时，可附加 `APPIMAGE_EXTRACT_AND_RUN=1 ./pack.sh`。

在仓库根目录直接运行统一打包入口（Linux 默认同时生成 WebUI `.tar.gz` 与桌面 `.AppImage` + `.sha256`）：

```bash
./pack.sh                       # 同时构建 WebUI .tar.gz 与桌面 .AppImage
./pack.sh --package desktop     # 仅构建桌面 .AppImage（+ .sha256）
./pack.sh --debug --package desktop
```

若需要分步手工构建 musl Core/WebUI 再暂存 runtime（传 `--target x86_64-unknown-linux-musl` 与 `./pack.sh` 共用 `target/x86_64-unknown-linux-musl` 缓存）：

```bash
cargo build --release --locked --target x86_64-unknown-linux-musl --workspace --bins
desktop/scripts/stage-runtime.sh
```

构建壳（Linux 桌面壳使用宿主 GNU 目标；与 `./pack.sh` 共用 `desktop/src-tauri/target/x86_64-unknown-linux-gnu` 缓存时可显式加 `--target x86_64-unknown-linux-gnu`）：

```bash
cd desktop/src-tauri
cargo tauri build --bundles appimage --target x86_64-unknown-linux-gnu
```

> **AppImage 打包偶发失败**：`linuxdeploy` 末尾的 `appimagetool` 在未提供 runtime 文件时每次都会联网下载 `AppImage/type2-runtime`，网络抖动会报 `failed to run linuxdeploy` / `Failed to download runtime`。`./pack.sh` 会优先复用持久缓存 `~/.cache/progressive-agent/appimage-runtime-<arch>`；缓存缺失时先尝试从 Tauri 缓存的 `~/.cache/tauri/linuxdeploy-plugin-appimage-x86_64/linuxdeploy-plugin-appimage.AppImage` 提取匹配架构的 type2 runtime，否则联网下载一次并写入缓存，后续打包离线复用，并通过 `APPIMAGETOOL_RUNTIME_FILE` 传给 `appimagetool`。手工执行上面的 `cargo tauri build` 时也可显式指定本地 runtime：
>
> ```bash
> APPIMAGETOOL_RUNTIME_FILE=/path/to/runtime-x86_64 cargo tauri build --bundles appimage
> ```

开发运行（不打包）：

```bash
desktop/scripts/stage-runtime.sh
cd desktop/src-tauri
cargo run
```

`PA_DESKTOP_RUNTIME_DIR` 可覆盖资源目录，便于从 `target/` 直接调试；例如：

```bash
PA_DESKTOP_RUNTIME_DIR="$PWD/../runtime" cargo run
```

发布流程不做应用内更新：退出应用，用新 AppImage 替换旧文件，再启动。
壳层不访问更新服务器，也不集成 updater。

## 命令行参数

桌面端可执行文件与 AppImage 支持按项目或环境指定配置文件和数据目录：

```bash
./release-vX.Y.Z-progressive_agent-desktop-x86_64.AppImage --help
./release-vX.Y.Z-progressive_agent-desktop-x86_64.AppImage \
  --config ./config/local.toml \
  --data-dir ./.progressive-agent
# Windows 便携版可执行文件同样支持 -c/--config 与 -d/--data-dir：
# .\progressive-agent-desktop.exe --data-dir D:\pa-data
```

- `-c, --config <PATH>`：指定 Core TOML 配置文件（支持相对路径，按调用方当前目录解析）。
- `-d, --data-dir <DIR>`：覆盖 Core 状态/数据目录（优先级高于 `PA_DATA_DIR` 与配置文件内 `data_dir`）。
- 若未传 `--data-dir` 且未设 `PA_DATA_DIR`，但传入了 `--config`，桌面端会沿用配置文件内的 `[workspaces].data_dir` 或 `data_dir`。

## 常见运行提示

- `Gtk-Message: Failed to load module "canberra-gtk-module"`：系统缺少可选的 GTK 声音事件模块，
  不影响界面与功能；需要消除警告时可安装 `libcanberra-gtk3-module`。
- 启动时出现 `nv_common_gbm_create_device failed`、`DRM_IOCTL_MODE_CREATE_DUMB failed` 或 `Failed to create GBM buffer of size ...`，可从托盘选择「图形模式… → 软件渲染」，再退出应用并重新启动。如托盘也不可用，退出后在 PA 数据目录（默认 `~/.progressive-agent`）将 `desktop-graphics.json` 设为 `{"mode":"software"}`。若提示环境变量优先，请先移除启动器中的 WebKit 渲染覆盖设置。

## 许可证清单

拉取锁文件缓存并在仓库根目录运行许可证清单生成：

```bash
cargo fetch --manifest-path desktop/Cargo.toml --locked
python3 scripts/license_inventory.py --manifest-dir desktop

cargo fetch --manifest-path desktop/src-tauri/Cargo.toml --locked
python3 scripts/license_inventory.py --manifest-dir desktop/src-tauri
```

## 验证

无 Tauri 系统依赖的构建机可以运行：

```bash
cd desktop
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets -- -D warnings
```

具备完整 Tauri 依赖的环境（Linux 安装上述 WebKitGTK/GTK3/AppIndicator 开发包，或 Windows MSVC 环境）可直接校验 `src-tauri`（`desktop/shell-core` 含 Linux 78 项 / Windows 68 项单元测试）：

```bash
cargo clippy --manifest-path desktop/src-tauri/Cargo.toml --all-targets -- -D warnings
```
