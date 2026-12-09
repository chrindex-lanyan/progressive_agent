# Arapuca 0.2 评估报告

> 状态：S0 评估完成。建议**暂不采用为生产依赖**，保留为参考实现和条件性候选。沙箱整体仍是需求项，设计未决、排期未定，优先级低于四目标平台适配；本报告不触发试点或集成。
> 评估对象：`arapuca` 源码快照（HEAD `f1f9574`，2026-11-24，上游 [github.com/LeGambiArt/arapuca](https://github.com/LeGambiArt/arapuca)）；最新 release tag 为 `v0.2.9`（2026-10-14），HEAD 比 tag 多 69 个提交。
> 评估日期：2026-11-25；2026-11-26 按用户复核补充“未排期”定位。
> 关联：[沙箱优先的命令权限与审批设计](sandbox-approval-20261125.md)、[ADR-087](decision-records.md#adr-087)、[UX-23-SBX](../01-functional-requirements/todo.md#feedback-20261123)。

## 1. 结论

### 1.1 一句话结论

Arapuca 是当前最接近“统一跨平台进程沙箱”的 Rust 候选，Linux 侧的实现和测试质量明显高于普通 0.x 项目；但**它还不是本项目可以直接作为唯一安全边界采用的依赖**。

### 1.2 建议

| 问题 | 结论 |
| --- | --- |
| 是否现在直接采用 Arapuca 作为生产依赖？ | **否**。 |
| 是否继续把它作为候选？ | **是**，作为 S0 参考实现和条件性候选。 |
| 是否可以用它做 Linux 只读原型？ | 技术上可以，但当前没有沙箱排期；不得据此启动实现或集成。 |
| 是否可以用它替代我们的审批/权限语义？ | **不能**。沙箱事实、失败关闭和审批分离必须由本项目控制。 |
| 是否现在投入受控 S0 试点？ | **否**。沙箱优先级低于多平台适配；只有未来明确排期后才讨论，且必须带 go/no-go 门槛。 |

### 1.3 阻断性原因

按严重度排序：

1. **非三大平台 fail-open**：在 OpenHarmony 等未支持平台，库会返回一个“仅环境过滤”的 `Other` 后端，启动命令时没有 OS 隔离；`available()` 虽返回错误，但 `launch()` 不强制检查。
2. **Linux 旧内核接受部分 Landlock**：ABI < 3 时 `Truncate` 等权限没有被强制，库只记录 warning 并继续执行，不满足本项目的失败关闭要求。
3. **网络语义不统一**：Linux Strict 和 macOS Strict 默认阻断网络；Windows 在默认 `use_netns=false` 时反而授予 `internetClient` 能力，跨平台“默认断网”不能靠同一个配置字段保证。
4. **Strict 与构建命令冲突**：Strict 默认拒绝 chmod/chown 等元数据修改，连可写目录里的 `chmod` 都会 EPERM；未来 workspace-write 要支持构建/测试命令，必须另做 profile 拆分和工具链验证。
5. **Windows/macOS 的原生证据不足**：Linux 有完整集成测试；Windows 在 CI 只跑单元测试，没有端到端沙箱测试；macOS 有集成测试文件但 CI 未运行。当前不能据此宣称 Windows 11/macOS 生产可用。

这些不是“代码写得差”，而是**产品语义和安全证据还不满足本项目的采用门槛**。

## 2. 评估范围与方法

### 2.1 评估对象

| 项目 | 值 |
| --- | --- |
| 仓库 | `https://github.com/LeGambiArt/arapuca` |
| 本地路径 | `reference/arapuca`（符号链接到 `/home/lanyan/git_responsitory/arapuca`） |
| HEAD | `f1f95746f10ba4eb09f5a2a515f57c6fec78662f` |
| HEAD 日期 | 2026-11-24 |
| 最新 tag | `v0.2.9`，2026-10-14 |
| HEAD 相对 tag | 多 69 个提交 |
| 语言/版次 | Rust 2024 edition，`Cargo.toml` 版本 0.2.9 |
| 许可证 | Apache-2.0 |
| 规模 | `src/` 约 38,753 行；`tests/` 约 10,120 行；约 1,300 处 `unsafe` 行（含 FFI/syscall 封装） |
| 发布方式 | Git-only；`publish = false`；未在 crates.io 发布 |

HEAD 与 tag 的差异很重要：`v0.2.9` 之后的提交包含 seccomp 元数据默认拒绝、PID namespace init/reap、信号作用域、socket domain allowlist 等安全相关改动。**如果评估 tag 而不是 HEAD，结论会更差；如果采用，必须锁 HEAD 或等一个包含这些修复的正式版本。**

### 2.2 实际执行

在 Linux 6.12 x86_64、glibc 2.41、Rust 1.100 上执行：

| 检查 | 结果 |
| --- | --- |
| `cargo fmt --check` | 通过。 |
| `cargo clippy --locked -- -D warnings` | 通过；只有 `nix` 未使用依赖的 manifest warning。 |
| `cargo clippy --locked --all-targets -- -D warnings` | 失败：测试代码有 9 个 lint 错误；CI 的 `make check` 不覆盖所有 test target。 |
| `cargo test --locked --release`（默认 feature） | 25 个 test binary、707 项通过、2 项按环境过滤、0 失败。 |
| 其中 Linux 集成套件 | 9 个套件、97 项通过、0 跳过。 |
| `cargo test --locked --release --features serde` | 487 项通过、1 项失败（FFI NULL audit callback 测试）；serde feature 不在 CI 主路径。 |
| 真实 CLI 探针 | `bash -lc`、只读 grep、Strict/Baseline 的 chmod、网络 socket 均做了实际运行。 |

环境依赖导致的两个非安全失败：

- `etc_containers_enumerable_by_default`：本机没有 `/etc/containers`，测试环境假设不成立；
- `seccomp_baseline_blocks_ptrace`：本机没有安装 `strace`。

另外，首次全量测试在 `fs_metadata_chmod_denied_in_strict` 失败，是因为本机 `umask 002` 让测试文件初始权限为 0664，而测试硬编码期望 0644；`umask 022` 下通过。这暴露的是**测试假设问题**，不是沙箱放行 chmod。报告不把它列为安全缺陷，但说明测试对 CI 环境有隐含依赖。

### 2.3 未执行的部分

- 没有 Windows 11 真机，因此没有运行 AppContainer/Job Object 的端到端测试；
- 没有 macOS 真机，因此没有运行 `sandbox-exec` 的端到端测试；
- 没有做第三方渗透测试、模糊测试或独立密码学/内核审计；
- 没有对全部 38k 行做逐行证明，只做了架构、关键路径、测试、平台分支和发布链的审计。

## 3. Arapuca 是什么

Arapuca 提供 Rust 库、C FFI 和 CLI，核心抽象是同步的 `Sandbox` trait：

```rust
pub trait Sandbox: Send + Sync {
    fn launch(&self, cfg: &Config, cmd: &str, args: &[&str])
        -> Result<Process>;
    fn available(&self) -> Result<()>;
    fn netns_available(&self) -> bool;
    fn cgroups_available(&self) -> bool;
}
```

平台机制（项目自述，已与源码交叉核对）：

| 平台 | 机制 | 备注 |
| --- | --- | --- |
| Linux | Landlock + seccomp BPF + cgroups v2 + network/PID/user namespace | 需要 `arapuca` wrapper 应用 Landlock/seccomp/rlimit；网络隔离还依赖 `unshare`。 |
| macOS | Seatbelt `sandbox-exec` 的 deny-default profile | `sandbox-exec` 已被 Apple 弃用但仍可用；wrapper 主要补 rlimit。 |
| Windows | AppContainer + Job Object + process mitigation | 64 位；AppContainer 始终启用；需要逐路径 ACL 授权。 |
| 其他 Unix | `Other` 降级后端 | 仅环境过滤和 fd 处理，**没有 OS 隔离**；`available()` 报错，但 `launch()` 仍可执行。 |

Linux 侧的能力与本项目需求表面接近：

- `read_paths` / `write_paths` 路径允许列表；
- `read-only` 可通过空 `write_paths` 表达；
- `workspace-write` 可通过工作区写路径 + 私有临时目录表达；
- 可选网络 namespace、代理桥、PID namespace、审计事件；
- 显式 `available()`/`netns_available()` 能力探测。

但它不是“把我们的 bwrap profile 换一个函数名”那么简单，差异集中在第 4、5 节。

## 4. 安全与失败关闭分析

### 4.1 做得好的地方

- Linux x86_64/aarch64 上，wrapper 缺失会拒绝启动，而不是悄悄在宿主执行；见 `src/platform/linux.rs` 的 wrapper 分支。
- Landlock `NotEnforced` 会返回错误；不是所有失败都降级。
- Windows 代码已移除“restricted token-only”回退，AppContainer 创建失败会返回错误；这比“看似成功、实际无隔离”更安全。
- macOS 找不到 `sandbox-exec` 会报错，不会静默改走宿主。
- 环境变量过滤、fd 白名单、AuditSink、wrapper 审计行校验、集成测试里的 skip 计数，都是认真做的工程细节。
- Linux 集成测试确实启动进程并验证拒绝，不只是单元测试 mock。

这些是 Arapuca 值得作为参考实现的原因。

### 4.2 阻断项

#### A. 未支持平台会 fail-open

`src/platform/other.rs` 的 `Other::launch()`：

- 只做 task ID/workdir 校验、环境过滤、fd 处理和 `setsid`；
- 不应用 Landlock、seccomp、网络隔离、ACL 或 Seatbelt；
- `Other::available()` 返回 `Err`，但 `launch()` 不调用 `available()`；
- `platform::new()` 在非 Linux/macOS/Windows 平台返回 `Ok(Other)`。

这意味着调用方如果只调用 `new()` + `launch()`，在 OpenHarmony 等目标上会得到一个**看似成功的无沙箱进程**。本项目明确要求 OpenHarmony 等目标在不可用时返回 `unsupported` 或转人工，不能静默执行。这是当前最严重的采用阻断项。

即使我们只在 Linux/Windows/macOS 使用，也必须在适配层强制拒绝 `Other`，并推动上游改成“构造即失败”或“launch 必检 available”；不能依赖调用方自觉。

#### B. Linux 旧内核接受部分 Landlock

`src/landlock.rs` 在 `restrict_self()` 后：

- `FullyEnforced` 返回 `Ok`；
- `PartiallyEnforced` 只记录 missing rights 的 warning，仍返回 `Ok`；
- 只有 `NotEnforced` 返回错误。

在 Landlock ABI 1/2（约 Linux 5.13–6.1）上，`Truncate` 等权限没有被强制。对于本项目“失败关闭、只读就是只读”的要求，这不能接受：旧内核上可能出现“文件写被拒但 truncate 仍生效”的边界缺口。

采用条件应是：

- 至少要求 ABI 3（`Truncate` 可强制）；若要启用 abstract Unix socket scope，则要求 ABI 6；
- 或者由适配层在启动前读取 ABI，低于门槛直接拒绝/转人工；
- 不能在 `PartiallyEnforced` 时继续运行并只打日志。

#### C. 网络语义跨平台不一致

源码事实：

| 平台 | 默认网络行为 | 依据 |
| --- | --- | --- |
| Linux Strict | 阻断 `AF_INET`/`AF_INET6` socket | `src/seccomp.rs` 的 strict 规则 |
| Linux `use_netns=true` | 无直接 IP，走 namespace/代理 | `src/platform/linux.rs`、`src/netns.rs` |
| macOS Strict | Seatbelt 默认拒绝网络 | `src/platform/darwin/mod.rs` 的 `allow_network` |
| Windows 默认 `use_netns=false` | **授予 `internetClient` 能力，网络可用** | `src/platform/windows.rs` 第 200–222 行 |
| Windows `use_netns=true` | 不授予 `internetClient` | 同一分支 |

也就是说，Arapuca 的“网络关闭”不是平台中立字段：

- Linux 用 `SeccompProfile::Strict` 或 `use_netns`；
- macOS 用 `SeccompProfile::Strict` 且没有 proxy；
- Windows 要用 `use_netns=true` 来抑制 capability。

这与本项目“模型只见平台中立网络策略、宿主负责映射”的设计方向冲突。适配层可以强制在 Windows 上把 `network=deny` 映射为 `use_netns=true`，但这是“知道平台内情”的补丁，不是库自身保证；必须单独测试，不能按 Linux 结果外推。

同时，README 的 “The sandboxed process has zero direct IP access” 是全局表述，但 Windows 默认分支并不成立；这属于文档过度概括。

#### D. Strict 默认拒绝 chmod，和构建命令冲突

`Profile::effective_deny_fs_metadata()` 在 `SeccompProfile::Strict` 下默认为 true，拒绝 chmod/chown/xattr 等元数据修改；注释明确说“包括可写路径”。

实际探针：

```text
arapuca run -v <tmp> -- sh -c 'echo x > "$TMPDIR/f"; chmod 600 "$TMPDIR/f"'
# chmod: Operation not permitted
# rc=1
```

同一命令加 `--seccomp baseline` 后 chmod 成功。

这对“只读检查”是优点，但未来 workspace-write 的构建/测试会受现实影响：大量构建脚本、安装脚本、测试夹具会 chmod。Arapuca 的 README 说 Strict 面向 “scripts, build tools, agents”，但代码行为与这句话不一致。

可选路线：

- 只读用 Strict；
- 工作区写用 Baseline（允许 chmod），再通过 network namespace / 显式策略阻断网络；
- 但 Baseline 在 macOS 上默认允许网络，Windows 的网络又由另一个字段控制；需要三平台分别验证，不能只改一个枚举。

这不是不能解决，而是**不能把 Arapuca 的默认 profile 直接当成我们的 workspace-write**。

#### E. Windows 证据不足且兼容性风险高

- `tests/run.rs` 明确 `#![cfg(target_os = "linux")]`，没有 Windows 集成测试；
- CI 的 `check-windows` 只跑 `make check`，而 `make check` 是 fmt + clippy + `cargo test --lib`，不启动真实沙箱进程；
- README 仍写“restricted token fallback when AppContainer inactive”，但 `src/platform/windows.rs` 的注释明确说该 fallback 已移除，代码中也找不到 `CreateRestrictedToken`；
- AppContainer 对注册表、DLL、工具链的兼容性天然较差，README 自己就提示 LPAC 会破坏部分二进制；没有 Win11 真机测试，不能判断 g++/cmake/cargo/git 是否可用。

因此，Arapuca 的 Windows 支持目前是“有实现、有编译、有单元测试”，不是“有生产证据”。对本项目来说，Windows 是四目标之一，不能靠推断。

#### F. macOS 证据不足且依赖已弃用 API

- `tests/darwin.rs` 存在，但 CI 的 `check-macos` 只跑 `make check`，没有运行 `test-integration`；
- 运行时依赖 `sandbox-exec`，源码注释自己写明 Apple 已弃用，只在 macOS 15 上仍可用；
- 没有 Apple Silicon 真机的端到端证据。

这不妨碍它作为候选，但“支持 macOS”目前只能算设计/编译支持，不能算生产验收。

### 4.3 条件性风险

#### G. wrapper 查找可走 PATH

`src/env.rs` 的 `wrapper_path()` 先找当前可执行文件附近，再遍历 `PATH` 找 `arapuca`。在 Linux 上，如果 wrapper 不在预期位置、而 PATH 中有一个同名程序，库会执行它；只有部分模式使用 `PinnedWrapper` 做版本/能力检查，普通启动没有全局哈希或签名校验。

采用时必须：

- 把 wrapper 与主程序一起安装/打包，固定绝对路径；
- 或在构建时把 wrapper 作为受控资源校验，禁止 PATH 回退；
- 或者使用 Arapuca 的 selfexec/嵌入路径（需要确认 Rust API 的可用性）。

#### H. 构建环境被过度裁剪

`minimal_env()` 只保留 `HOME`、`TMPDIR`、`PATH`、`LANG`；`filter_caller_env()` 还主动丢弃 `CARGO_HOME`、`GIT_CONFIG_*`、`OPENSSL_CONF`、代理变量等。

实际探针中，即使调用方传入 `CARGO_HOME`，沙箱内也看不到；`HOME` 被改成临时目录。对 cargo/rustup、git、部分 C++ 工具链，这意味着缓存、配置、证书路径都可能找不到。

可以在命令内部用 shell 重新 `export`，但这要求我们的 runner 注入受控环境，且不能让模型任意覆盖安全变量。**这不是安全漏洞，是集成成本**；不做验证就接，表现为“构建莫名失败”。

#### I. `allow_exec=false` 不是强执行限制

`src/landlock.rs` 自己写明：ELF interpreter grant 造成 `ld.so /bin/sh` 绕过；`dlopen()` 也不受 Landlock Execute 限制。README 顶部“cannot be bypassed from userspace”是过度承诺。

本项目要允许任意构建命令，本来就需要 `allow_exec=true`，所以不直接依赖这条限制；但如果未来要做“只允许特定可执行文件”，不能把 Arapuca 的 `allow_exec=false` 当强边界。

#### J. 可用性探测不完整

Linux `available()` 只检查 `unshare --version`，不检查 wrapper、Landlock ABI、seccomp、cgroup 或 userns 实际可用性。适配层不能把它当完整 preflight，必须自己跑能力探测和一次最小启动验证。

### 4.4 安全结论

Arapuca 的 Linux 核心设计是认真的，失败关闭在“wrapper 缺失/NotEnforced”这些关键点上也确实存在；但它**不是一个在所有平台、所有配置下都失败关闭的库**。对本项目来说，最危险的不是已知的 Linux 限制，而是“默认配置看起来安全、在另一个平台/另一个内核上却不是”的语义差异。

## 5. 与本项目需求的适配度

| 需求 | 结论 | 说明 |
| --- | --- | --- |
| 任意只读命令进入 OS 沙箱 | **条件可用** | Linux 实测 `bash -lc` 可行，但默认只读根不含 `/etc`，`/etc/profile` 会被拒；需显式加 `/etc:ro` 并设置 cwd。 |
| workspace-write 构建/测试 | **条件可用，风险高** | Strict 拒绝 chmod；需切 Baseline，但 macOS/Windows 网络语义不同；需完整构建矩阵验证。 |
| 默认网络关闭 | **Linux/macOS 可，Windows 需适配** | Windows 默认 `use_netns=false` 会授予网络；必须显式映射并真机验证。 |
| 失败关闭 | **未达标** | 非三大平台 fail-open；Linux 部分 Landlock 只告警；旧内核不满足。 |
| 跨平台统一语义 | **未达标** | 配置字段是平台相关的；需要本项目适配层重新定义网络/profile。 |
| 模型 schema 平台中立 | **库不负责** | 可用，但必须由我们的 `SandboxBackend` 封装，不能把 `Profile` 直接暴露给模型。 |
| 审计事实 | **可对接** | 有 AuditSink/事件，但需要映射到本项目的 `sandbox` 结果和审批记录；库不提供审批语义。 |
| 不写死 Linux CLI | **库 API 可用** | Rust API 不暴露 bwrap 参数；但 Linux 仍依赖 `arapuca` wrapper 和 `unshare`，部署要打包。 |
| OpenHarmony 等目标 | **未达标** | `Other` 降级无 OS 隔离，必须拒绝。 |
| 供应链/可维护性 | **不足** | 0.x、Git-only、年轻项目、单一主要维护者；需 vendor/pin/审计。 |

### 5.1 `bash -lc` 的具体验证

默认运行：

```text
arapuca run -v <workspace>:ro -- /bin/bash -lc 'grep ...'
# /bin/bash: /etc/profile: Permission denied
```

显式加入 `/etc` 只读根后：

```text
arapuca run -v /etc:ro -v <workspace>:ro -- \
  /bin/bash -lc 'cd "$0"; grep -R ...' <workspace>
# 正常返回匹配，退出码 0
```

结论：Arapuca 技术上能覆盖“任意只读 `bash -lc`”的候选场景，但**必须由我们定义系统只读根集合，并处理登录 shell 初始化文件**；不能假设库默认值能直接替代 bwrap 的挂载视图。该探针只证明可行性，不构成当前排期或采用决定。

### 5.2 API 集成成本

如果采用 Rust 库，需要：

- 把异步命令执行包在阻塞线程/任务里（`Sandbox::launch` 是同步的）；
- 把 `Process` 的生命周期、stdio、PTY、超时、取消映射到现有 job/terminal 管理；
- 自己实现平台能力探测和 `Other` 拒绝；
- 自己做网络策略映射、构建 profile、wrapper 安装/校验；
- 自己把 AuditSink 事件映射到现有审计和 UI。

这不是“加一个依赖”级别的接入，属于一个独立后端项目。Arapuca 的 C FFI 不降低这个成本，因为我们本身是 Rust 项目。

## 6. 供应链与成熟度

| 维度 | 事实 | 评价 |
| --- | --- | --- |
| 版本 | 0.2.9；HEAD 在 tag 后 69 个提交 | 版本未收敛；安全修复尚未进入正式 release。 |
| 发布 | GitHub Releases 有 Linux/macOS/Windows 资产、SHA256、cosign bundle | 发布工程做得不错；但 tag 本身是 lightweight tag，不能只靠 tag 验证。 |
| 包管理 | `publish = false`；crates.io 未发布 | 只能 Git/vendor；没有 crates.io 的版本与校验链。 |
| 维护者 | 主要贡献者 `sergio-correia`（426 commits）；组织 `LeGambiArt`；20 stars、7 forks | 年轻、集中；没有看到独立安全团队或长期支持承诺。 |
| 社区 | 2 个 open issue/PR；主要是增强和安装脚本 | 不是大量生产用户验证过的项目。 |
| 依赖 | 默认依赖较小；CI 有 cargo-deny（advisories/licenses/bans/sources）每周运行 | 依赖策略合理；但本次没有独立复跑 advisory 数据库。 |
| 安全流程 | 未看到 `SECURITY.md`、CHANGELOG 或 CVE 响应流程 | 安全关键依赖需要我们自己建立监控和响应。 |
| 文档一致性 | README 有“zero direct IP”“restricted token fallback”等与代码不完全一致的表述 | 不能把 README 当安全证明；本次审计已发现具体反例。 |
| 许可证 | Apache-2.0 | 与本项目许可证兼容；分发时保留 LICENSE，当前未见 NOTICE 文件。 |

### 6.1 评分（仅用于相对比较）

| 维度 | 分数（5 分制） | 理由 |
| --- | --- | --- |
| Linux 隔离实现 | 4 | Landlock/seccomp/namespace 组合完整，集成测试强。 |
| macOS 实现 | 3 | 设计合理，但无 CI 集成、依赖弃用 API。 |
| Windows 实现 | 2 | AppContainer 设计强，无端到端证据，兼容性未知。 |
| 跨平台语义一致性 | 2 | 网络/profile/平台字段不一致。 |
| 失败关闭 | 2 | 关键路径有，但 Other 和部分 Landlock 不满足。 |
| 测试与 CI | 4（Linux）/ 2（跨平台） | Linux 认真；Windows/macOS 缺集成。 |
| API 集成成本 | 3 | 可用，但同步、平台字段、env/构建适配多。 |
| 供应链成熟度 | 2 | 0.x、Git-only、年轻、集中维护。 |
| **总体** | **约 2.7/5，条件性候选** | 值得审计，不建议现在作为唯一生产边界。 |

## 7. 决策与建议

### 7.1 决策

**当前版本不作为生产依赖采用。**

更准确地说：

- 不采用 Arapuca 作为本项目的**唯一**沙箱安全边界；
- 不把 Arapuca 的 `Profile` 直接暴露为模型工具参数；
- 不让 Arapuca 的默认值决定“网络是否关闭”“是否允许 chmod”“是否在 OpenHarmony 执行”；
- 可以把它作为 `SandboxBackend` 的候选实现、测试 oracle 和设计参考。

### 7.2 如果仍要走 Arapuca 路线，必须先过这些门

以下门槛只在未来明确排期并决定试点时使用；当前不启动 1–2 周试点。任何一项不通过，就回退自研后端。

| 门槛 | 必须证明 |
| --- | --- |
| G1 失败关闭 | `Other`/未支持平台在构造或 launch 时直接失败；Linux ABI < 3 拒绝；`PartiallyEnforced` 不再静默继续。 |
| G2 网络 | Linux/macOS/Windows 三平台“默认断网”行为一致；Windows 真机证明没有 `internetClient` 泄漏；代理模式单独测。 |
| G3 构建 | 同一 workspace-write profile 下，`bash -lc`、`g++`、`cmake`、`cargo`、`git`、脚本 chmod 至少各有一个真实用例；失败要给出明确诊断。 |
| G4 平台证据 | Windows 11 x64/MSVC 与 macOS arm64 真机完成：只读、工作区写、越界拒绝、网络拒绝、取消/清理。 |
| G5 wrapper | wrapper 与主程序一起打包、固定路径/校验，禁止 PATH 劫持；升级/卸载可回滚。 |
| G6 供应链 | 锁 commit、vendor 源码、核对 cosign/SHA256、依赖与许可证审计；建立上游安全监控和 fork 维护方案。 |
| G7 审计/审批 | AuditSink 事件映射到本项目 `sandbox` 事实；Manual/硬拒绝不被 AI 或沙箱成功覆盖；错误分类可区分 `denied`/`runner_failed`/`unavailable`。 |

### 7.3 推荐路线

1. **当前先完成四目标平台适配**，沙箱保持需求项/未决/未排期；不启动沙箱实现，也不因本报告启动 Arapuca 试点。
2. **保留 Arapuca 作为跨平台候选和测试参考**；把它的 Landlock/seccomp/Windows AppContainer 设计、测试用例和失败关闭点作为未来设计的对照，而不是当前依赖。
3. **如果未来平台适配稳定且明确排期**，再按 7.2 的门槛做受控试点；通过后把 Arapuca 包在 `SandboxBackend` 内，作为后端之一，而不是权限来源。
4. **无论是否采用 Arapuca，都保持本项目自己的模型 schema、审批语义、审计事实和平台能力词汇。**

### 7.4 什么情况下可以改为“采用”

只有同时满足以下条件，才建议把 Arapuca 升级为生产依赖：

- 上游或我们的 fork 修复了 Other fail-open 和部分 Landlock 继续执行；
- 三平台都有原生端到端证据，而不只是编译/单测；
- 网络、profile、构建兼容性有统一适配层和回归测试；
- wrapper 供应链、版本锁定、漏洞响应有明确 owner；
- 本项目完成一次真实会话的只读/工作区写验收，且没有 Manual 绕过或误放行。

在此之前，Arapuca 的准确定位是：**最值得继续审计的跨平台沙箱候选，但不是已经证明可用的安全边界。**

## 8. 复现与证据

### 8.1 构建与测试

```bash
cd reference/arapuca
export PATH="$HOME/.cargo/bin:$PATH"
umask 022
cargo fmt --check
cargo clippy --locked -- -D warnings
cargo test --locked --release -- \
  --skip etc_containers_enumerable_by_default \
  --skip seccomp_baseline_blocks_ptrace
./scripts/run-integration-tests.sh
```

### 8.2 关键 CLI 探针

```bash
B=reference/arapuca/target/release/arapuca

# Strict 下 chmod 被拒
$B run -v /tmp/arapuca-probe -- \
  /bin/sh -c 'echo x > "$TMPDIR/f"; chmod 600 "$TMPDIR/f"; echo rc=$?'

# Baseline 下 chmod 被允许
$B run --seccomp baseline -v /tmp/arapuca-probe -- \
  /bin/sh -c 'echo x > "$TMPDIR/f"; chmod 600 "$TMPDIR/f"; echo rc=$?'

# 默认 bash -lc 会因 /etc/profile 被拒
$B run -v <workspace>:ro -- /bin/bash -lc 'grep ...'

# 显式加入 /etc 后可运行
$B run -v /etc:ro -v <workspace>:ro -- \
  /bin/bash -lc 'cd "$0"; grep ...' <workspace>
```

### 8.3 本地源码定位

| 事实 | 位置 |
| --- | --- |
| 未支持平台降级执行 | `src/platform/other.rs` 的 `Other::launch` |
| 部分 Landlock 继续执行 | `src/landlock.rs` 的 `PartiallyEnforced` 分支 |
| Windows 默认授予网络 | `src/platform/windows.rs` 的 `internetClient` 分支 |
| Strict 元数据拒绝默认 | `src/profile.rs` 的 `effective_deny_fs_metadata` |
| wrapper PATH 查找 | `src/env.rs` 的 `wrapper_path` |
| minimal env | `src/env.rs` 的 `minimal_env` |
| Windows CI 只跑单元测试 | `.github/workflows/ci.yaml` 的 `check-windows` |
| macOS CI 未跑集成 | `.github/workflows/ci.yaml` 的 `check-macos` |
| Linux 集成套件 | `scripts/run-integration-tests.sh` |
| FFI serde 测试失败 | `src/ffi.rs` 的 `audit_callback_null_rejected_and_fn_accepted` |

## 9. 外部资料

- [Arapuca 仓库](https://github.com/LeGambiArt/arapuca)
- [Arapuca v0.2.9 release](https://github.com/LeGambiArt/arapuca/releases/tag/v0.2.9)
- [Arapuca CI](https://github.com/LeGambiArt/arapuca/blob/main/.github/workflows/ci.yaml)
- [Linux Landlock](https://docs.kernel.org/userspace-api/landlock.html)
- [Bubblewrap](https://github.com/containers/bubblewrap)
- [Apple sandbox-exec 弃用说明（历史资料）](https://developer.apple.com/documentation/security/app_sandbox)
- [Chromium Sandbox](https://chromium.googlesource.com/chromium/src/sandbox/)
