# Progressive Agent 桌面端

桌面端把本机 PA 服务和 WebUI 放进同一个窗口。Windows 使用 WebView2，Linux 使用 WebKitGTK。模型配置、工作区和会话操作与浏览器版共用，首次使用请看[项目首页](../readme.md#install)。

## 启动与退出

| 需要做什么 | 操作 |
| --- | --- |
| 在 Windows 启动 | 完整解压便携包，运行 `progressive-agent-desktop.exe`。保留旁边的 `runtime` 目录 |
| 在 Linux 启动 | 给下载的 AppImage 添加执行权限，再运行它 |
| 恢复隐藏的窗口 | 在托盘点「显示主窗口」，或再次启动程序 |
| 切换版本、配置或数据目录 | 从托盘退出当前实例再启动。已有实例运行时再次启动通常只会恢复原窗口 |
| 查找日志 | 从托盘打开日志目录。先看 `desktop.log`，Core 启动失败时再看 `core.stderr.log` |

**关窗和退出的区别**　有可用托盘时，关窗会隐藏窗口，后台任务可以继续。没有可用托盘时，正常运行的窗口会询问是否退出。选择「退出应用」会停止 Core 和正在运行的任务。

## 命令行参数

不传参数时使用当前用户的默认数据目录。调试或复测可以指定独立目录，避免打开日常会话库。以下示例分别在解压目录和 AppImage 所在目录执行。

~~~powershell
.\progressive-agent-desktop.exe --data-dir "$HOME\pa-test-data"
~~~

~~~bash
# 把 vX.Y.Z 换成下载的版本
./release-vX.Y.Z-progressive_agent-desktop-x86_64.AppImage --data-dir "$HOME/pa-test-data"
~~~

`-c` 或 `--config` 指定 Core 的 TOML 配置。`-d` 或 `--data-dir` 优先于 `PA_DATA_DIR` 和配置文件。命令行相对路径从执行命令时的目录计算。`--help` 显示帮助，`--version` 显示版本。

## 常见运行提示

- **数据目录已被占用**　确认托盘中的旧实例或独立浏览器版已退出。两个实例不能同时管理同一个数据目录。
- **Linux 白屏、闪烁或颜色异常**　到「设置 → 系统 → 图形模式」选择兼容加速（SHM）或软件渲染。主窗口不可用时，从托盘修改。保存后完全退出再启动。
- **托盘也不可用**　退出 PA 后把数据目录中的 `desktop-graphics.json` 设为 `{"mode":"software"}`。如果界面提示环境变量优先，先检查启动器设置。
- **出现 `canberra-gtk-module` 警告**　这是 GTK 可选的声音事件模块。若界面其他功能正常，可以忽略。

## 构建

以下命令均从仓库根目录开始。只运行发布包的用户无需安装构建依赖。桌面端使用 Tauri 2，运行时需要同时打包 Core、WebUI 和插件。跨平台发布流程见[开发运维与发布指南](../docs/03-详细设计/开发运维与发布指南.md#pack-run)。

### Windows x64 构建与打包（MSVC + WebView2）

准备仓库指定的 Rust 工具链、Visual Studio Build Tools 的 C++ 工具及 Windows SDK、Python 3.10 以上和 WebView2 Runtime。以下两个 Rust 目标用于交叉编译 SSH 工作区的 Linux 助手。

~~~powershell
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
.\pack.ps1 --package desktop
~~~

便携 ZIP 和对应的 `.sha256` 放在仓库根目录。测试未打标签的提交时，使用干净的 Git 工作区，传入独立的预发布版本号，例如 `.\pack.ps1 --package desktop --rc-version 0.3.0-rc.1`。需要 NSIS 安装包时，先安装 Tauri CLI 2，再添加 `--desktop-bundle nsis`。

### Linux x86_64 构建与打包

建议用 Ubuntu 22.04 或 Debian 12 构建 AppImage。先按[系统依赖清单](构建与运行机制.md#linux-deps)安装开发库以及 Tauri CLI，再执行以下命令。

~~~bash
./pack.sh --package desktop
~~~

[分步构建和调试](构建与运行机制.md#debug) · [窗口、进程与图形设置](构建与运行机制.md#runtime) · [桌面运行时文件](runtime/README.md)

## 实机验收关注项

- Linux AppImage 与 Windows 便携版 / NSIS 安装包在目标桌面环境上的实机交互核对包括登录 cookie 写入与回退路径、托盘可见性、
  单实例恢复与冲突提示、原生下载/拖拽/剪贴板、无边框窗口控制与进程回收。
- GNOME 分别在 X11 仅启用 Status Icons、启用 AppIndicator 和无托盘三种环境验收。
  有托盘时，标题栏或任务栏关闭窗口后任务继续运行，托盘「显示主窗口」能恢复原窗口。
  无托盘时应询问是否退出，取消后窗口保留。托盘「退出应用」应停止 Core。
  在有 X11 托盘的 Linux 桌面上，从仓库根目录运行以下命令可单独验证无 D-Bus 宿主时的图标检测。

  ```sh
  GDK_BACKEND=x11 dbus-run-session -- cargo test --locked --manifest-path desktop/src-tauri/Cargo.toml --lib xembed_icon -- --ignored
  ```
- Ubuntu 22.04 较低 glibc 基线 AppImage 兼容构建复核。

## 许可证清单

拉取锁文件缓存并在仓库根目录运行许可证清单生成。

```bash
cargo fetch --manifest-path desktop/Cargo.toml --locked
python3 scripts/license_inventory.py --manifest-dir desktop

cargo fetch --manifest-path desktop/src-tauri/Cargo.toml --locked
python3 scripts/license_inventory.py --manifest-dir desktop/src-tauri
```

## 验证

无 Tauri 系统依赖的构建机可以运行以下检查。

```bash
cargo fmt --manifest-path desktop/Cargo.toml --all -- --check
cargo test --manifest-path desktop/Cargo.toml --locked
cargo clippy --manifest-path desktop/Cargo.toml --all-targets -- -D warnings
```

准备好 [Linux 桌面依赖](构建与运行机制.md#linux-deps)或 Windows MSVC 和 WebView2 环境后，可直接校验 `src-tauri`。

```bash
cargo clippy --manifest-path desktop/src-tauri/Cargo.toml --all-targets -- -D warnings
```
