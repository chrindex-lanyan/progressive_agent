# Windows 命令执行与 Python 检测

**评估结论**　先让模型知道命令在哪里运行、该用哪种语法。Python 能简化结构化数据处理，对缺少程序、命令行转义错误和权限拒绝需要分别处理。建议把安装提示放在实际需要的地方。本文记录候选方案，尚未更改 PA 的启动行为。

## PA 现在做了什么

| 环节 | 已有行为 | 容易误解的地方 |
| --- | --- | --- |
| [发现执行器](../../src/tools/discovery.rs) | 显式配置优先。Windows 在 PATH 目录中查找 `python3.exe` 和 `python.exe`，跳过零字节占位文件，统一登记为 `python3` | 找到路径不代表成功运行过。只装了 `py` 启动器或仅有项目虚拟环境时，自动发现也可能漏掉 |
| [设置页检测](../../plugins/webui/static/views/harness-settings.mjs) | 可查看宿主执行器并刷新检测结果 | Windows 上的结果不能说明 SSH 主机装了什么。设置检测和已打开工作区的工具清单也可能来自不同时间 |
| [命令示例](../../src/prompts.rs) | 从声明的执行器中选一个示例，先找 Bash、sh、zsh，再看 pwsh、powershell、cmd 和 python3 | 这是示例优先级。它没有规定模型必须使用哪个执行器，也没有教模型何时适合用 Python |
| [命令参数](../../src/tools.rs) | Bash、sh、zsh 接受 `command` 脚本。PowerShell、Python 等使用 `args` 参数数组 | 混用 Bash 和 PowerShell 的变量、引号或启动参数，会在程序开始工作前失败 |

例如，当前工作区确实提供相应执行器时，两条调用都可以查看当前目录。Python 直接收到参数，不经过 PowerShell 的第二轮引号解析。

~~~json
{"executor":"pwsh","args":["-NoProfile","-Command","Get-Location"]}
~~~

~~~json
{"executor":"python3","args":["-c","import os; print(os.getcwd())"]}
~~~

## 其他项目如何处理

下表记录本次核对的源码版本。路径相对各自的仓库根目录。

| 项目 | 已核对的做法 | 源码入口 |
| --- | --- | --- |
| DSH `a27af8b272` | 单独提供 PowerShell 工具，优先寻找 PowerShell 7，按原生语法说明路径和环境变量。工作区依赖工具可查询随包提供的运行时。内部用代码编排工具与工作区是否安装 Python 分开处理 | `packages/shell/pwsh-local/src/resolve.ts`、`packages/shell/tool-pwsh/README.zh.md`、`packages/skill/tool-workspace-dependencies/README.md` |
| ZCode `82a618d4` | 先尊重显式配置，Windows 默认找 Git Bash，找不到时回退到 CMD。模型提示、策略判断与实际执行使用同一个 Shell 选择结果 | `apps/zcode-cli/packages/adapters/src/exec/bash-shell-provider.ts` |
| Codex `3f187e92b4` | 在 Windows 上优先查找 `pwsh`，再考虑 Windows PowerShell。专门处理 PowerShell 输出编码与启动参数 | `codex-rs/shell-command/src/shell_detect.rs`、`codex-rs/shell-command/src/powershell.rs` |
| Claude Code | [官方安装说明](https://code.claude.com/docs/en/setup)介绍 Windows 下的 Git Bash 和 PowerShell 选项。使用 Bash 的前提与 Python 安装分开 | 以公开安装文档为准 |

这几种做法可以组合。PA 已有统一的执行器接口，最值得借鉴的是让提示和实际执行使用同一份能力信息。没有足够证据说明这些项目普遍要求每个 Windows 用户先装 Python。

## 建议的最小改动

1. **先修正示例。** 只引用当前执行端已提供的执行器。Windows 优先展示可用的 `pwsh` 或 `powershell` 原生写法。读、搜、改文件优先用内置工具。需要处理 JSON、CSV、编码或复杂循环时，若有 `python3` 就直接传参数。具体示例放进帮助，仅在参数错误时按执行器给出纠正建议。
2. **复用启动检测。** Windows 本地未发现 Python 时，在「设置 → 工具」的检测结果旁给出可忽略的[安装指引](https://docs.python.org/3/using/windows.html)和刷新入口。仅使用 SSH 工作区时不提示安装本机 Python。已配置路径失效时显示该路径和修复方式。只找到 `py` 时说明仍需确认解释器。某些安装管理器可按需安装运行时，启动时不执行 `py` 或下载任何程序。
3. **按失败原因反馈。** 程序未找到才提示检查安装或 PATH。参数解析错误给一个正确调用。中文乱码先检查 PowerShell 的输出编码。权限或网络拒绝沿用原审批和诊断流程。选择 Python 不改变执行权限。

第一轮预计 1～2 个开发日，范围为示例、检测提示和回归测试。先用 Windows PowerShell 5.1、PowerShell 7 跑同一批中文路径、空格文件名和 JSON 任务，再决定是否需要统一设置子进程编码。暂不捆绑解释器或新增 Shell 工具。

## 验收

- 无 Python、仅 `py`、WindowsApps 占位、仅 `python.exe`、显式路径失效都能区分。发现阶段不执行外部脚本，刷新后可核对实际可用工具。
- Windows 连 Linux SSH 时，分别测试本机有而远端没有、远端有而本机没有。模型收到的示例只使用远端能力。
- 对同一批任务记录首次调用成功率，并把参数拒绝、程序非零退出、权限拒绝分别计数。若主要问题是引号或编码，优先修该环节。
