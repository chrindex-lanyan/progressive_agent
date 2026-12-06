<a id="top"></a>

# 三目标平台、musl策略与验证矩阵

| 项目 | 内容 |
| --- | --- |
| 版本/状态 | Design Draft v0.8 配套；状态对账 2026-12-06，macOS 已退出支持范围，实现与目标验证分别记录 |
| 需求/决策 | [TC-05](<../requirement/spec-20261031.md#tc-05>)、[NFR-COMPAT-01](<../requirement/spec-20261031.md#nfr-compat-01>)、[Q-43](<../requirement/traceability-20261031.md#q-43>)、[ADR-065](<decision-records.md#adr-065>) |
| Rust基准 | 稳定Rust 1.95.0 / edition 2024；不要求追随最新rustc，定制编译器须单独核验 |
| 已取得证据 | Linux x86_64 GNU/musl 已有构建和回归，见[验证基线](../implementation/validation.md)；其他目标仍待各自验证。第 6 节保留早期观察范围 |

<a id="targets"></a>

## 1. 已确认的三个目标

| 平台ID | 平台/架构 | 上游Rust 1.95基准target | C运行库/ABI策略 | 当前项目验证状态 |
| --- | --- | --- | --- | --- |
| linux-x64-musl | Linux x64 | x86_64-unknown-linux-musl | Linux交付优先且按此musl目标验收；不以GNU产物替代 | 已实现并完成静态 PIE 核验、显式 RC 打包解包启动、Firefox 回归与可选文档/PDF 子集验收（详见[验证基线](../implementation/validation.md)）；真实 Provider 与 Office 转换另验 |
| windows-x64-msvc | Windows x64（用户已确认MSVC） | x86_64-pc-windows-msvc | 原生Windows/MSVC ABI；不是musl目标，也不默认改为GNU | 协议库和 WebUI 已在 Windows 原生构建，Core 与工作区工具仍需适配。[实测与估算](#windows-effort) |
| openharmony-arm64-musl | OpenHarmony ARM64 | aarch64-unknown-linux-ohos | OpenHarmony SDK提供的musl体系及OHOS专用ABI；不是通用ARM64 Linux-musl | 核心/工具后端的实际可用性待验证；Office 转换存在已知架构限制；SDK、部署形态及设备条件未确定 |

现行支持目标为 Linux x64-musl、Windows x64/MSVC 和 OpenHarmony ARM64-musl。保留Linux优先开发和M7完成完整跨平台验收的既定阶段，不要求M0/M1同时交付全部平台。Linux正式目标为musl；GNU宿主可以用于开发和辅助测试，但不能计作该目标交付。

定制SDK若使用不同的target-spec/发行命名，必须记录与此基准的映射、差异和实际ABI证据，不能静默替换为通用Linux-musl或放宽Rust兼容基准。最低OS版本、SDK/API版本、设备型号和发布打包方式尚待具体测试配置确定。

<a id="windows-effort"></a>

### Windows x64 原生验证与工作量

2026-12-06 在 Windows 主机对冻结源码 `03164a4` 执行原生构建。使用 Rust 1.95.0、Visual Studio 18 Community 的 MSVC 工具、Windows SDK 10.0.26100.0 和仓库锁定的离线依赖。`cargo build -p pa-plugin-protocol` 通过，`cargo build -p pa-webui --bin webui` 生成可执行文件。Core 的 `cargo check -p progressive_agent --bin progressive-agent` 已进入项目源码，报告五处错误，涉及非 Linux 后端缺少的三个接口，分别是`instruction_scopes`、`approval_command_cwds` 和 `confined_builtin_mutation_reason`。真实命令、版本和诊断在本机工作区 `tmp/dev-batch-three-41g944uw/windows/native-msvc.json`。本轮验证到编译与链接，完整工作台尚未在 Windows 运行。[Rust 的 Windows MSVC 目标](https://doc.rust-lang.org/rustc/platform-support/windows-msvc.html)

会话逻辑、模型协议、前端及嵌入式数据库可复用。当前工具宿主在非 Linux 选择返回 `unsupported_platform` 的后端。工作区 worker 的启动和交接也只在 Linux 实现。移植需要验证盘符与 UNC 路径、重解析点、目录授权、文件锁和替换，恢复后仍能按原权限访问。命令需要能运行项目测试、限制允许的文件与网络、按审批执行，并能在停止时回收子进程。多工作区还涉及同一用户下受鉴权的 Host/worker 通信。Windows 的 Job Object 可用于管理进程树，命名管道支持用安全描述符控制访问。两者各有独立的权限与行为需要验证。[工具后端](../../src/tools.rs) · [工作区启动](../../src/workbench_worker.rs) · [本地通信](../../src/workspaces/socket.rs) · [Windows 进程组](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects) · [Windows 命名管道权限](https://learn.microsoft.com/en-us/windows/win32/ipc/named-pipe-security-and-access-rights)

以下为一名熟悉本仓 Rust 和 Win32 的工程师的累计投入估算，包含相应层级的回归验证。

| 可交付结果 | 估算 |
| --- | --- |
| Core 在原生目标通过编译、链接并可启动诊断，工作区工具另验 | 1–3 人日 |
| 单工作区能在 WebUI 安全读写代码、按审批跑测试、停止进程树并重开项目。使用同一组单文件和跨文件任务验收 | 3–6 人周 |
| 多工作区、插件生命周期、发布包及接近 Linux 的日常开发体验 | 6–12 人周以上。原生命令隔离与可选文档转换的范围是主要变数 |

<a id="musl-policy"></a>

## 2. “能用musl尽量用musl”的边界

- Linux x64选择x86_64-unknown-linux-musl；OpenHarmony选择其专用musl体系target。Windows 采用原生 MSVC ABI，不以Linux二进制、WSL、容器或兼容层结果代替原生目标验收。
- musl优先不等于所有库完全静态。Rust1.95的[链接参考](<https://doc.rust-lang.org/1.95.0/reference/linkage.html>)区分C运行库静态/动态链接；具体模式要结合SDK与全部原生依赖检查。
- Linux-musl的C运行库静态链接是合理候选，但不得仅凭target名称宣布产物无动态依赖；要检查实际解释器/依赖库、DNS/TLS和线程等运行行为。
- Windows可单独评审静态CRT配置，但它不是musl；也不等于消除系统DLL依赖。不得把全局crt-static标志无差别应用于三个目标。
- Rust1.95的[OHOS基类](<https://raw.githubusercontent.com/rust-lang/rust/1.95.0/compiler/rustc_target/src/spec/base/linux_ohos.rs>)明确默认crt_static_default=false，并有特定线程局部存储（thread-local storage）配置；这些编译选项不直接证明线程或HTTPS能力。不得把OpenHarmony-musl写成默认完全静态单文件部署。

### 2.1 编译条件不能按名称猜测

本机Rust1.95的实际cfg观察如下；定制编译器仍需重取并比较。

| target | target_os | target_env | target_arch |
| --- | --- | --- | --- |
| x86_64-unknown-linux-musl | linux | musl | x86_64 |
| x86_64-pc-windows-msvc | windows | msvc | x86_64 |
| aarch64-unknown-linux-ohos | linux | ohos | aarch64 |

因此不能用target_os=linux就把OpenHarmony当桌面Linux，也不能仅用target_env=musl覆盖所有musl体系平台。PlatformBackend需要同时考虑目标ABI与实际能力探测；cfg(unix)不证明文件、锁、进程、权限或路径布局完全相同。

当前[ToolHost](../../src/tools.rs)的条件编译会选中 Linux 分支，是否满足 OHOS 的 ABI、文件和进程要求仍待 SDK 构建与实机验证，不能仅凭未测判为缺实现。[Office 转换器](../../plugins/webui/src/preview/converter.rs)则明确只启用 Linux x86_64，是已确认的组件适配缺口。完整范围仍须保留插件运行依赖。

<a id="prerequisites"></a>

## 3. 构建前提及有效配置

| 目标 | 需要具备/核对 | 不可用时的处理 |
| --- | --- | --- |
| Linux x64-musl | 对应rust-std，匹配目标的C编译/归档/链接环境，原生依赖实际musl兼容性 | 记录缺少组件/链接器/依赖；不能悄悄构建GNU后标通过 |
| Windows x64/MSVC | 对应rust-std，Windows SDK、MSVC兼容链接器/库和明确CRT策略 | 缺工具/库则未验证，不退到GNU/WSL冒充MSVC原生目标 |
| OpenHarmony ARM64 | 对应rust-std，与实际系统版本匹配的Public SDK、Clang/Clang++、sysroot、归档/链接工具及运行profile | 逐项诊断，不用普通Linux-musl工具链替代；部署条件不明则保持未验证 |

### 3.1 OpenHarmony SDK是独立前提

[Rust1.95官方OpenHarmony说明](<https://raw.githubusercontent.com/rust-lang/rust/1.95.0/src/doc/rustc/src/platform-support/openharmony.md>)提供的是工具链配置依据，不是本工程成功案例。

- Rust target为aarch64-unknown-linux-ohos；文档中的Clang参数为-target aarch64-linux-ohos，不能互换字符串。
- SDK wrapper示例还包含`--sysroot=<sdk>/native/sysroot`和-D__MUSL__。实际路径、工具版本和参数需要根据取得的SDK确定，不把示例路径写入可执行项目配置。
- 仅设置Cargo目标linker不保证C/C++依赖的build.rs使用正确CC/CXX/AR/sysroot；bundled SQLite及其他原生构建须逐项检查，禁止宿主CC混入目标对象。
- 官方文档的bootstrap cc/cxx配置用于从源码构建Rust工具链，不是所有Cargo依赖的通用配置；OHOS host Cargo的额外依赖也不自动成为每个交叉编译应用的依赖。
- Rustup发行列表包含该目标，只表示分发元数据；下载、安装、链接和设备运行仍是独立关口。

### 3.2 工具链配置与缺失目标条件

现有[工具链配置](<../../rust-toolchain.toml>)继续固定1.95.0，不添加会隐式安装所有目标标准库的targets列表。其余目标的 SDK/linker 路径未提供，不生成假定路径的项目级链接配置，也不修改全局默认工具链。

未来构建/CI必须显式指定--target，并分离产物目录；本地无--target的开发宿主构建可以保留，但不作为三目标验收。每份构建清单记录Rust完整版本/供应商修订、target/cfg、SDK/OS/API版本、CC/CXX/AR/linker实际路径/版本、sysroot、有效flags、锁文件及native依赖。记录实际生效值，不能只记录“曾传入某个环境变量”。

依赖下载、标准库安装和SDK准备需明确授权；可用缓存下优先离线构建。Rust1.95仍是兼容基准，不能为某个依赖方便而自动要求更新rustc。

<a id="runtime"></a>

## 4. 构建成功之后还需验证运行条件

### 4.1 平台后端覆盖

文件受控句柄/符号链接与reparse point、单实例锁、目录持久化、条件发布、argv、子进程树、取消/回收、权限及凭据文件保护，都按目标分别验证，复用[M0/M1关键契约](<m0-m1-contracts-20261031.md>)，不从Linux一次成功外推。

- Windows 需要原生路径、大小写/盘符/UNC/reparse point、ACL、占用文件替换与原生进程参数/回收。POSIX chmod不是Windows权限证据。
- OpenHarmony的内核/SDK/部署权限可能不同；不能假设openat2、任意fork/exec、信号或桌面路径布局可用。缺少原语时走已验证的安全后端或明确拒绝，不降低路径/派发安全要求。
- 交叉编译与模拟器/虚拟机结果标明环境范围；通用Linux/QEMU CPU测试不替代OpenHarmony实际OS/权限profile，调试shell成功也不等于应用沙箱成功。

### 4.2 OpenHarmony运行形态尚未确认

需要确定原生可执行程序/CLI、系统服务、普通HAP或其他集成形态，及设备类别、镜像/API、UID/权限、工作区可见/可写目录、可执行/动态装载与后台生命周期。

作为有版本的参考，[OpenHarmony6.0应用沙箱说明](<https://raw.githubusercontent.com/openharmony/docs/OpenHarmony-6.0-Release/en/application-dev/file-management/app-sandbox-directory.md>)区分应用视图和hdc shell系统视图；[子进程API说明](<https://raw.githubusercontent.com/openharmony/docs/OpenHarmony-6.0-Release/en/application-dev/reference/apis-ability-kit/js-apis-app-ability-childProcessManager.md>)有部署模型/设备/生命周期限制。它们不能被外推成所有OHOS系统进程统一禁止或支持fork/exec，也不把6.0擅自选为项目最低版本。

### 4.3 现有辅助服务与插件边界不自动改变

三目标不能被缩减成“只产出核心ELF/PE即可”。需验证核心与所选接入插件、页面分发和必要能力插件的实际组合；原生无构建WebUI、单Rust业务核心、受管理独立进程要求保留，不再固定Python静态服务为所有组合的必要进程。

- 不假定目标设备预装python3、shell、Node或文档处理库；逐项记录运行时来源/架构/ABI、依赖分发和启动权限。缺依赖可以按原规则诊断/禁用相关能力，但不能把已承诺功能重新标成可选或算作完成。
- OpenHarmony上静态服务的部署位置、可达性、Origin/TLS/认证及插件子进程可用性必须单独验证；未确定前不能宣称完整产品部署通过。
- 不因某个应用API仅能加载native library，就自动把核心/插件改成进程内动态库、Wasm或另一套业务后端。若原有进程模型在选定部署形态中无法成立，先登记冲突并请求确认架构调整。

<a id="verification"></a>

## 5. 三目标验收矩阵

| 测试组 | 需要观察的结果 | 当前证据 |
| --- | --- | --- |
| PT-01 target/ABI身份 | 实际Rust版本、target/cfg、对象格式/架构/加载器与目标匹配，无宿主混入 | Linux-musl 已完成目标构建与 `readelf` 静态 PIE 核验（无 `PT_INTERP`/`DT_NEEDED`）；其他目标待验证 |
| PT-02 依赖构建/链接 | 锁定依赖与features，原生CC/linker/sysroot正确，bundled SQLite/FTS5及TLS依赖逐目标构建 | Linux-musl 已有 --locked --offline 构建及 all-target Clippy/回归证据；其他目标待验证 |
| PT-03 启动与必要运行依赖 | 目标OS中核心+所选接入插件可用，认证/监听属于插件；静态UI/解释器按真实组合声明，客户容量及业务闭环验证 | Linux GNU 与 musl 显式 RC 均已完成解包启动与 Firefox 回归（见[验证基线](../implementation/validation.md)）；其他目标待验证 |
| PT-04 文件与恢复 | 目标权限/路径/锁/目录sync/条件写及J/R/F故障矩阵，无假持久或越界 | Linux GNU 全量及 musl 定向留存/恢复回归已有证据；完整目标故障矩阵与其他平台另验 |
| PT-05 执行与取消 | argv、无隐式shell、进程树/stdio/超时/停止/回收与实际权限profile一致 | Linux 工具与预览取消/回收已有回归；其他目标和部署权限形态待验证 |
| PT-06 发布清单 | OS/SDK/API/编译器修订、实际动态依赖、前提/限制、已测功能和回滚方式可追踪 | 随 R-09 取消，不再作为排期或阻塞条件；平台功能验收仍须声明实际环境与已测范围 |

M0/M1先完成Linux x64-musl当期闭环；其余平台及完整平台矩阵沿用M7跨平台出口，各功能仍按原里程碑交付。必须分别登记三目标状态，不能用一个平台、相同CPU或相同libc族的成功替代另一个。

<a id="observations"></a>

## 6. 2026-11-01 历史观察与目标条件

以下为 2026-11-01 的历史观察：当时官方 Rust1.95 能识别四个 target，发行列表包含它们，但实际只安装 x86_64-unknown-linux-gnu 标准库；该次未安装 SDK、交叉编译或运行目标机。此记录不代表当前状态；目前已安装 GNU/musl 标准库，Linux-musl 后续构建与回归见前表及[验证基线](../implementation/validation.md)。

先前Rust1.95骨架构建（历史细节见 Git）是GNU开发宿主、无第三方依赖、0个测试，保留其原结论，不重新标成Linux-musl或三目标通过。当前完整平台验收由[待办 X-01](../implementation/todo.md)跟踪，链接器、文件和进程等边界按 PT-01～05 分项验证。

待补输入：各目标实际OS版本与runner；Windows SDK；OpenHarmony的系统/SDK/API版本、设备类别、部署形态和权限profile；目标C/C++构建环境及必要Python/插件运行时。目标范围已确认，不等于这些条件已经具备。


### 接入架构更新（2026-11-01）

当前按[ADR-073](<decision-records.md#adr-073>)及[ADR-085](<decision-records.md#adr-085>)验证核心与所选接入插件的组合，核心不直接提供HTTP/WS。Linux默认正式 Rust WebUI 是唯一预置 Web UI；其他目标的插件运行时/依赖需实际验证。旧固定Python静态前端不是所有部署的必需组合：若所选插件/页面分发方式使用Python，它才是该组合的运行前提。核心业务用 Rust，并维持单一真源；不能只以无接口核心能编译判产品组合可用。
