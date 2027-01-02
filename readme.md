<p align="center">
  <img src="plugins/webui/static/icon.svg" alt="Progressive Agent" width="84" height="84">
</p>

# Progressive Agent

[GitHub 仓库](https://github.com/chrindex-lanyan/progressive_agent) · [下载发布包](https://github.com/chrindex-lanyan/progressive_agent/releases) · [提交问题](https://github.com/chrindex-lanyan/progressive_agent/issues)

Progressive Agent（PA）是运行在自己电脑上的 AI 编程工作台。打开本地项目或通过 SSH 连接 Linux 项目后，你可以让模型查代码、改文件、跑测试，再逐项检查改动。

会话和工具记录保存在运行 PA 的机器上。推理时，PA 会把选入上下文的消息、代码片段和工具结果发给你选择的模型服务。

## 快速开始

<a id="install"></a>

### 选择安装包

从[发布页](https://github.com/chrindex-lanyan/progressive_agent/releases)选择一个包。初次使用推荐桌面版。

| 平台 | 下载文件名末尾 | 如何启动 |
| --- | --- | --- |
| Windows x64 桌面 | `desktop-windows-x86_64.zip` | 完整解压后运行 `progressive-agent-desktop.exe`，保留同级 `runtime` 目录。需要 WebView2 Runtime |
| Linux x86_64 桌面 | `desktop-x86_64.AppImage` | 给文件添加执行权限后打开。运行沙箱命令需要 `bubblewrap` |
| Windows x64 浏览器版 | `x86_64-pc-windows-msvc.zip` | 解压，在终端运行 `.\progressive-agent.exe` |
| Linux x86_64 浏览器版 | `x86_64-unknown-linux-musl.tar.gz` | [解压并校验](docs/使用指南.md#linux-webui)，在解压目录运行 `./progressive-agent` |

PA 本身无需 Python。自行编译请看[源码构建](docs/03-详细设计/开发运维与发布指南.md#source)或[桌面打包](desktop/README.md#构建)。

<a id="login"></a>

### 登录 WebUI

桌面版会自动登录。单独启动浏览器版时，打开终端打印的地址，默认是 `http://127.0.0.1:8787`。输入终端显示的 `WebUI login token`。如果显示 `token file`，从该文件取令牌。临时令牌会随服务重启而更换。

<a id="models"></a>

## 配置模型

打开 **设置 → 服务商与模型 → 快速添加**。从下面三种方式中选一种，添加模型后选为默认并保存。「发现模型」只查询候选列表，勾选后还要点「加入草稿」。

### 使用 ChatGPT 账号

选择 **OpenAI OAuth → 登录 ChatGPT**，按提示在[设备授权页](https://auth.openai.com/codex/device)输入本次设备码。授权成功后点「发现模型」。账号需要具备 Codex 访问权限。找不到入口时，先到「插件管理」检查 OpenAI OAuth 是否启用。

### 使用编程订阅

选择 MiniMax M Plan、千问 Token Plan、Kimi Code 或 OpenCode Go，填入订阅密钥并确认模型。插件使用套餐专用地址，失败时不会自动切到按量计费的接口。[套餐与账号说明](docs/使用指南.md#subscriptions)

选择 OpenAI OAuth、MiniMax M Plan 或 Kimi Code 模型后，点模型名旁的[订阅余量](docs/使用指南.md#subscription-quota)可查看各周期的剩余额度和重置时间。

### 使用 API 密钥或本地模型

选择匹配的模板，核对接口地址和模型名。需要密钥时，可粘贴密钥或在高级选项中指定环境变量名、密钥文件。连接本地 Ollama 时，请确认服务已启动。自建网关要选对[接口协议](docs/使用指南.md#protocols)。

## 第一次使用

1. 在左栏点 **＋**，添加项目根目录。代码在远端时，按[SSH 工作区说明](docs/使用指南.md#ssh)连接。
2. 点工作区旁的 **＋** 新建会话，检查输入框下的模型和权限。只想熟悉项目，可先选「只读」。
3. 发送「请读一下项目说明，告诉我程序从哪里启动、如何运行测试。先不要改文件。」展开工具步骤，查看模型实际读取了什么。
4. 需要修改时切换到「工作区内修改」，说明目标和验收方法。遇到审批，先确认执行机器、目录、命令和授权范围。

**命令在哪台机器执行？** 本地工作区使用本机环境，SSH 工作区使用远端账号。Linux 沙箱可以限制文件和网络访问。Windows 本地命令使用当前账号权限，PA 能回收进程树，不能提供同等的文件和网络隔离。[命令权限说明](docs/使用指南.md#permissions)

## WebUI 界面一览

| 想做什么 | 从哪里进入 |
| --- | --- |
| 保留原对话，尝试另一条思路 | 在已完成的回复下方或会话菜单中分叉 |
| 查看文件、差异或 Git 历史 | 右栏 → 工作区文件 |
| 查看上下文用量、压缩记录、审批、任务及后台作业 | 右栏 → 会话工具 → 概览 |
| 启用团队、查看子会话或编辑大黑板 | 右栏 → 会话工具 → 概览，展开对应项目 |
| 让新会话了解当前工作区的背景 | 工作区管理 → [工作区备忘](docs/使用指南.md#workspace-note) |
| 找到旧消息、管理或导出会话 | 右栏 → 会话工具 → 搜索或会话 |
| 手动运行命令、接管网页 | 右栏 → 终端或浏览器。浏览器需先在插件管理中启用 |

### 查看文件差异

「会话改动」按轮次展示模型通过文件工具成功写入的内容。「Git 变更」展示仓库的实际状态，包括你自己、终端和其他程序的修改。两处数字可能不同。[查看比较基准、暂存和提交步骤](docs/使用指南.md#changes)

### 在输入框添加图片和文本文件

可以粘贴、拖入或点 **＋** 选择文件。发送图片需要启用支持图片输入的模型。大段粘贴内容可能折叠为临时文本附件，发送前可以展开检查。[附件与草稿说明](docs/使用指南.md#attachments)

<a id="data"></a>

## 数据、维护与安全

默认数据目录为 Windows 的 `%USERPROFILE%\.progressive-agent` 或 Linux 的 `~/.progressive-agent`。升级前请从托盘退出桌面应用，或在终端按 `Ctrl+C` 停止服务，备份数据目录后再从新目录启动程序。[停机备份与恢复](docs/03-详细设计/停机恢复与数据持久设计.md)

<a id="verify-export"></a>

### 会话导出与资产清理

在「会话工具 → 会话 → 导出」保存 JSON、Markdown 或审计日志。完整恢复需要数据目录备份。[清理无引用的资产](docs/03-详细设计/开发运维与发布指南.md#asset-maintenance)

<a id="remote-access"></a>

### 远程访问安全

在本机操作远端代码，直接添加 SSH 工作区即可。若 PA 运行在另一台机器上，需要从浏览器访问它，请使用 [SSH 端口转发](docs/使用指南.md#web-access)。PA 默认只监听本机回环地址，请勿直接暴露到公网。

<a id="troubleshooting"></a>

## 常见问题

- **已登录但无法发送**　确认服务商和模型均已启用并保存。用新会话做一次实际问答，连通性测试无法证明所有模型能力可用。
- **SSH 里能看历史却不能跑命令**　检查连接状态、远端助手版本和远端 `bubblewrap`。历史记录保存在 PA 主机上，能打开历史不代表远端已经就绪。
- **Git 提示主机校验失败，或找不到 Python**　先核对实际执行机器。参见[执行环境排查](docs/使用指南.md#executors)和[其他常见问题](docs/使用指南.md#faq)。

## 文档导航与许可

[使用指南](docs/使用指南.md) · [文档索引](docs/README.md) · [开发与发布](docs/03-详细设计/开发运维与发布指南.md) · [插件开发](docs/05-插件适配指南/插件适配实战指南.md)

本项目采用 [MIT 许可证](LICENSE)，第三方组件许可声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
