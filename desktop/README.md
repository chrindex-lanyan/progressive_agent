# Progressive Agent Desktop（Tauri 2）

桌面端是现有 WebUI 的交付壳，不重写、不 fork 前端。Core 和 WebUI 继续以
musl 构建为独立进程，Tauri 壳使用 glibc，通过 loopback HTTP/WS 与 Core
通信。

当前状态：**Phase 1 与 Phase 2 的单实例/托盘/崩溃重启代码已实现，并已通过假 pkg-config 的 `cargo check`/`cargo clippy` 类型核对；真实 WebKitGTK 运行和 AppImage 构建尚未验证**。决策见
[ADR-093](../docs/03-详细设计/架构决策记录.md#adr-093)，施工范围见
[桌面端实施方案](../docs/功能迭代待办/桌面端实施方案-2026-12-13.md)。

## 目录

```text
desktop/
    Cargo.toml              # shell-core workspace，不含 Tauri
    shell-core/             # 可无图形环境测试的纯 Rust 壳层逻辑
    src-tauri/              # Tauri 2 壳，独立 workspace/lockfile
    scripts/stage-runtime.sh
    runtime/                # 构建时暂存 Core/WebUI，二进制不入库
```

`desktop/Cargo.toml` 故意不把 `src-tauri` 列为 workspace member：Tauri 需要
WebKitGTK/GTK 头文件，而 `shell-core` 必须在无桌面依赖的构建机上也能跑测试。
Tauri 壳从 `desktop/src-tauri/` 单独构建。

## 已实现（Phase 1 + 部分 Phase 2）

- 数据目录解析：显式 `PA_DATA_DIR` → 已有 `~/.progressive-agent` →
  `XDG_STATE_HOME/progressive-agent` → `~/.local/state/progressive-agent`。
- 启动前探测 `instance.lock`；已有 Core 时显示提示并停止，不进入崩溃重启。
- runtime manifest 校验、SHA-256 校验，以及资源无执行位时复制到
  `$XDG_DATA_HOME/progressive-agent/desktop-runtime/<version>/`（0700/0755）。
- 选择空闲 loopback 端口；每次启动生成 32 字节随机 token，经
  `PA_DEBUG_UI_TOKEN` 注入，日志和 Debug 输出均不包含 token。
- Core 独立进程组启动，`PR_SET_PDEATHSIG=SIGTERM`；退出时 SIGTERM 进程组，
  超时 SIGKILL；正常退出和启动失败都会回收 Core。
- 单实例：第二次启动只显示/聚焦已有窗口，不启动第二个 Core
  （`tauri-plugin-single-instance`；Linux 依赖 DBus）。
- 托盘菜单：显示主窗口、打开日志目录、版本信息、退出；关闭窗口隐藏到托盘，
  只有托盘“退出”才停止 Core。托盘创建失败时保留普通关闭退出。
- Core 运行期意外退出时按 1s/2s/4s 重启，最多 3 次；耗尽后显示错误和日志
  入口，不无限循环。
- 轮询 `GET /healthz` 就绪后 `POST /api/login`，从 `Set-Cookie` 解析
  `pa_workbench_session`（工作台模式）或 `pa_session`（单工作区模式），通过
  `WebviewWindow::set_cookie` 按原 name/value 写入 HttpOnly/SameSite=Strict
  Cookie，再导航到
  `http://127.0.0.1:<port>/`。
- 主窗口只允许精确的 loopback origin；其他 HTTP(S) 链接交给 `xdg-open`；
  `file:`、`javascript:`、`data:` 等一律拒绝。
- `withGlobalTauri=false`，不注册任何 JS command；页面没有 Tauri IPC。
- 壳层日志写在数据目录的 `desktop.log`（0600，1 MiB 轮转）；Core 的
  stdout/stderr 分别写入 `core.stdout.log`/`core.stderr.log`（0600）。

## 尚未实现（Phase 2/3）

- 托盘完全不可见时（例如 GNOME 未启用 AppIndicator 扩展）的关闭确认；
  当前托盘创建成功就按“关闭到托盘”处理，需要在 Ubuntu 22.04 实测。
- `on_download` 原生保存对话框、外部导航失败时的可复制 URL 提示。
- 页面标题同步、文件选择/拖拽实测。
- `set_cookie` 失败时的 initialization-script 登录回退。
- 正式图标、`.desktop` 文件、许可证清单、AppImage 打包与验收。
- 桌面壳依赖的许可证清单（根仓库 `license_inventory.py` 只覆盖根锁文件）。

## 构建

构建 AppImage 推荐 Ubuntu 22.04（WebKitGTK 4.1 + 较低 glibc 基线）。安装
Tauri Linux 依赖（包名以 Ubuntu 22.04 为准）：

```bash
sudo apt install build-essential curl wget file libssl-dev \
  libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev \
  librsvg2-dev patchelf libfuse2
cargo install tauri-cli --version '^2' --locked
```

构建 musl Core/WebUI，再暂存 runtime：

```bash
cargo build --release --target x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl -p pa-webui --bin webui
desktop/scripts/stage-runtime.sh
```

构建壳：

```bash
cd desktop/src-tauri
cargo tauri build --bundles appimage
```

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

## 验证

无 Tauri 系统依赖的构建机可以运行：

```bash
cd desktop
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets -- -D warnings
```

`src-tauri` 已用临时假 `pkg-config` 完成 `cargo check --all-targets` 和
`cargo clippy --all-targets -- -D warnings`，用于捕获 Rust 类型/API 错误；
这不等于真实构建。WebKitGTK `set_cookie` 行为、托盘可见性、DBus 单实例、
AppImage 启动和进程回收必须在 Ubuntu 22.04（或等价 CI 容器）验证；当前
开发机缺少 `webkit2gtk-4.1`、GTK3、libsoup3 和 appindicator。
