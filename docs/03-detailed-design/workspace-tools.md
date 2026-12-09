# 工作区文件、文档、项目指令与 Skills

## 适用范围

本文维护 Linux 本地工作区的文档与成果、附加根、搜索、AGENTS.md 和 Skills 运行契约。它们复用 Core 的准入、快照和回放；附加根授权提供对指定目录的列举、搜索或执行能力。主会话还可读取已知完整路径的普通文件。平台适配和完整 Team 能力见[todo](../01-functional-requirements/todo.md)；基础文件/命令工具见[核心运行契约](m1-contract.md#tools)。

<a id="ordinary-file-reference"></a>

### 按已知路径读取单个文件

主会话可把已知的完整本机路径交给 `file.read` 或 `document.inspect`，即使文件位于另一个项目目录。相对路径仍以当前工作区为基准。显式提交的 PNG/JPEG 可沿已有图片输入进入视觉请求。读取由 Core 运行账户完成，凭据目录和私有会话存储继续受保护。对单个文件的读取只打开该文件；目录列举、写入和命令各走已有入口。公开 URL 可直接交给 [网页读取](#web-read)，沿宿主的联网和审批设置处理。所有工作区外路径在打开前都会核对词法与规范化路径、受保护路径快照和句柄位置，不是任意读取授权。`runtime.skills.extra_dirs` 是普通读取的明确例外：这些根只为 `skill.read` 提供资源，`file.read` 和 `document.inspect` 不能借工作区外绝对路径读取其内容；词法路径或规范化路径落在根内、以及根内/根外符号链接跨过边界时，返回 `sensitive_path_denied`。其余外部普通文件仍按上述路径读取。

本机两个工作区的回环模型试验核对了真实文本、DOCX 正文和 PNG 像素，普通读取均无需跨区审批。`.ssh` 及两个临时 Core 私有库均被拦下。原始结果在 `tmp/known-file-route-9anzw2of/final-ksymdtcb.json`。[文件读取实现](../../src/tools/backend/host.rs)

<a id="workspace-command-sandbox"></a>

## 本地命令隔离与数据目录配置

Linux 本地 `command.execute` 和 `job.start` 只有实际隔离成功准备且命中 Core 的规则时，才按默认 `workspace-write` 策略直接放行，不询问 AI。固定系统信息查询可使用仅运行时隔离，不挂载项目；构建候选须匹配已注册的执行器和受限 argv 形状，预检后才挂载项目或明确选定的子目录。构建仍可执行项目内任意代码、修改挂载的可写路径。隔离使用只读系统运行目录和私有临时空间，不继承宿主环境或网络；依赖须事先准备。 可写模式应只用于信任的工作区：项目代码和根 `.git` 的配置、钩子都能被修改，隔离不做恶意代码识别，也不会回滚已发生的修改。个别脚本不能隔离时不能把整批当作已隔离；`workspace-write` 需要明确人工批准宿主权限或阻断，`read-only` 不会退回宿主执行。已经按隔离计划放行却不能启动时失败，不自动改用直接执行。

本地主工作区内，注册为 `/usr/bin/bash` 的执行器以精确的 `-c SCRIPT` 或 `-lc SCRIPT` 运行时，由会话模式确定实际挂载，而不是猜测脚本文本会不会写入。两个隔离模式均不接收额外环境（允许的 PATH 也会替换），使用私有 `/tmp`、HOME 和只属于该 PID 命名空间的 `/proc`（工具通过 `/proc/self/exe` 解析安装目录；不暴露宿主进程），不访问宿主网络。私有 procfs 也是 ASan/LSan 等运行时读取 `/proc/<pid>/task` 的依赖；缺失时 LeakSanitizer 会以 `Can't open /proc/.../task` 或 ptrace 提示失败，而不是真的被 ptrace 策略拦截。

| 会话模式 | 普通 Bash 的工作区边界 |
| --- | --- |
| `read-only` | 过滤后的只读视图，只挂载检查通过的顶层文件及子树。省略 Git 元数据、保护路径所在入口、顶层符号链接、含敏感项、多链接文件、特殊对象或子挂载的入口。不是完整 checkout，不承诺可运行 `git status`。 |
| `workspace-write` | 通过检查的主工作区作为可写挂载；生成、改名、构建和清理不按命令名字逐项放行。普通 checkout 的根 `.git` 是工作区的一部分，同样可写并接受树检查。工作树的外部 gitdir 不会随之挂载。若整根因保护项或布局不能挂载，可为明确传入且单独通过检查的子目录使用仅 `cwd` 可写的范围；父目录和兄弟目录不会挂载。 |

整根挂载时项目根是 `/workspace`；仅 `cwd` 可写时该目录是 `/workspace`。工具 `cwd` 用工作区相对路径，脚本从当前目录使用相对路径；原生文件工具仍以主工作区根为基点。根扫描达到自身时限时，仍可在原调用期限内独立核验显式子目录。无法验证所选边界、只读视图过滤掉所选 `cwd`、或 bwrap 不可用时直接返回实际错误；不会用只读挂载冒充可写执行，也不会改走无隔离的宿主命令。只读视图需要 bwrap `--ro-bind-fd`（[上游 0.10.0](https://github.com/containers/bubblewrap/blob/v0.10.0/bubblewrap.c) 已提供，按实际能力探测），可写 Bash 不依赖这一只读视图选项。 两种隔离 Bash 都用固定探针验证 `--ro-bind-data` 挂入的启动回执。预检只缓存成功；本次探测失败不放行该隔离计划，后续调用可重新探测。

单独注册的 Git、Make、Ninja、Cargo 执行器、旧的无显式模式、附加根及 `danger-full-access` 保持各自原有范围和审批。范围检查有并发、时间和数量上限，启动前重新检查。`command.execute` 和 `job.start` 的隔离 Bash 均用独立启动回执；收到回执后普通非零退出及已确认输出作为业务失败交回模型。无回执为 `workspace_sandbox_execution_unconfirmed`，信号与退出值无法区分为 `workspace_sandbox_exit_status_ambiguous`；超时、开始后的取消、输出或回收未确认仍按未知效果处理。不为其它既有隔离范围加此回执要求。

若 `data_dir`、配置、暂存区或其它受保护路径和项目树重叠，需要挂载整根的候选不能获得隔离放行；Core 不靠在可写绑定上叠加同名挂载来藏这些目录。项目内保留缺省的 `.progressive-agent` 时，检查根目录可用原生文件工具，或由操作者选择 `read-only`；写入可指定独立通过检查的子目录。可把 `workspace_dir` 与 `data_dir` 配置为不相交的绝对路径（如 `/srv/projects/my-app` 与 `/srv/agent-data/my-app`），并将配置、暂存区和登记的凭据放在项目外；这只是隔离前提，不保证所有命令可用。已有安装先停机并备份后再按部署流程迁移数据；修改配置本身不会搬迁存储。

可写 Bash 预检遇到保护路径重叠或所选范围内不支持的 Git 元数据，分别返回 `workspace_sandbox_protected_workspace_overlap` 或 `workspace_sandbox_bash_git_metadata_unsupported`，并附 `result.preflight.ordinal`（从 0 起算的脚本位置）与 `hint`。整批无执行效果，不创建 intent 或待审批记录；独立注册的原生执行器保留原有审批规则。

凭据引用在独立启动、托管启动及 Provider 保存/重置前复核，不读取凭据内容。登记保留原绝对路径、当时的解析目标；沙箱启动再解析原路径并排除原地址、新旧目标，不能复核就不启动。允许预留具有可解析祖先的普通缺失叶子，不把悬空别名当成缺失文件。已暴露的工作区及该 Core 在途的附加根不能通过设置变成凭据目录；原路径和解析目标均在已隔离的私有数据目录内时例外。托管 worker 只接受父工作台启动时预留且未改指的外部 Provider 引用，或私有数据目录内的引用；路径不能含 `..`，也不能在共享数据目录内的 Workbench 注册表中。单独重启 worker 不会增加预留。新增外部引用时，应把文件置于所有工作区之外，在工作台的基础配置或隐式共享 Provider 覆盖中声明后重启整个工作台。显式工作台原有的逐 worker 外部引用若未在基础配置预留，升级前可改用环境变量或私有托管密钥；这两种方式仍支持热更新。

`file.edit` 只在完整编辑列表能按顺序精确应用时才发布。旧文本未匹配或存在多个匹配时，回执标明从 1 起算的 `edit_number` 和 `published:false`。用 `file.read` 重新读目标，取当前 SHA-256，再提交全部编辑；不需要为此改用宿主 Bash。

部署边界：这是用于限制模型工具常见误操作的工作区隔离，不是恶意软件防护产品。可写范围内的文件（含纳入该范围的 Git 配置与钩子）可以被修改；只把可信、愿意让模型改动的 checkout 设为可写范围。宿主用户之后在宿主环境信任或执行项目代码、钩子，是另一个信任决定。Core 假定宿主不会在校验与执行期间向绑定目录注入私有文件、硬链接、socket 或子挂载，不承诺扫描源码内容识别秘密，也不把私有数据放进工作区再依赖屏蔽。

<a id="artifact-delivery"></a>

## 会话成果下载

主会话工具结果下可准备并下载已保存的成果：document.inspect 的 DOCX/XLSX/PPTX/PDF 原件、document.write 生成的 Office 成品和 PDF 编辑副本、file.read 的保存片段，以及 command.execute 的保存输出。文件工具仅在产生资产时显示入口；选定范围、输出截断和命令完成状态仍以原工具结果为准。下载读取不可变资产，不重新读取工作区路径，源文件修改或页面重载后仍是执行时的版本。

Core 在 session.transcript 的完整消息上生成 artifact_display（version=1、tool、items），再截断正文预览；消息已转存资产时同样有效。仅接纳匹配 intent/started 的主结果及规范化顶层 artifacts，排除用户/模型文本、嵌套引用、成员和迟到结果。每个结果最多 128 个引用，单资产最多 16 MiB。下载名由 Core 生成，未知类型使用 .bin；文档来源路径仅显示。

WebUI 从成果卡或会话附件卡取得选中原件。PDF、DOCX、XLSX、PPTX 点“下载到本机打开”，WebUI 分页取回并核对完整文件，再把带有原格式和扩展名的下载交给操作者的浏览器。浏览器可按本机设置用默认程序打开，也可从下载列表打开。此操作无需文档解析库、Poppler 或 LibreOffice。文本仍可预览前 32 KiB。切换会话、退出或取消时释放浏览器对象。

下载和页面预览面向已登录操作者。[模型历史产物读取](sessions.md#history-grants)继续受独立授权及文本范围限制。[会话文档](sessions.md#document-input)的上传原件可独立下载，也可按配置[预览页面](#input-document-previews)。附加根文档可在主会话[独立授权解析](#attached-root-documents)。附加根图片见[独立图片授权](#attached-root-images)；文档和图片的成员与跨会话授权仍在 H-07。

<a id="pdf-preview"></a>

### PDF 页面预览

渲染依赖就绪时，活动主会话的 PDF 成果卡提供“预览 PDF”，每次显示一页，支持前后页和页码跳转。读取执行时保存的不可变 PDF，不重新打开工作区路径。Office 文件另有可选页面预览。预览用于查看页面，不保证与其他阅读器完全一致；完整内容以下载原件为准。

WebUI 在已认证的工作区连接上处理 `session.artifact.preview`、`session.artifact.office_preview`、`session.input.documents.preview` 和取消。WebUI 向同一工作区 Core 调用 `session.document.source`，用会话和上传文档 ID 或工具事件及成果序号确认所选原件，再用 `session.asset` 分页取得字节。Core 提供的来源信息为摘要、字节数与媒体类型。图片查看也由 WebUI 使用普通资产读取完成。

WebUI 调用独立的 Python 展示 worker，向浏览器返回所选页的 PNG，包含原件与页码、总页数、尺寸和结果摘要。展示完成前再次确认选中的来源仍可读取。页面图只存在于此次查看中。模型理解图片、模型读写文档和操作者查看原件分别使用各自的接口。

| 边界 | 当前限制 |
| --- | --- |
| 输入与页面 | PDF 最多 8 MiB、1000 页；每次渲染一页 |
| 图片 | 最长边 1600 像素、150 万像素、PNG 512 KiB；白底、等比缩放，每点最多 2 像素 |
| 执行 | PDF 成果请求期限 10 秒，Office 和上传文档请求最多 32 秒。每个有效浏览器登录同时处理一个预览，一个 WebUI 进程同时处理两个。转换和渲染子进程沿用各自的资源限额。 |
| 并发 | 全局 2 个、每逻辑客户端 1 个；忙时立即返回，不排队、不自动重试 |
| 协议 | 不接受批量调用或通知；小 JSON 请求头后传有界原始 PDF，PNG 回复小于接入帧上限 |

请求绑定浏览器登录、工作区与选中的会话。换页、切会话、退出或关闭卡片时清除旧页面并取消待处理的任务。WebUI 为先到的取消最多保留 10 秒，每个登录至多 4 条。进行中的任务在展示子进程结束后释放名额。

Linux 的 WebUI 使用系统 Python 和 bubblewrap 启动按页渲染的展示 worker，仅向其提供所需运行目录、字体与选中原件。普通 Core 启动和纯 Core 的 `system.info` 完全独立于展示依赖。WebUI 只在来源读取可用且相应展示插件就绪时向浏览器公布内置预览。

<a id="office-preview"></a>

### Office 页面预览

部署可选转换器后，活动主会话的 DOCX、XLSX、PPTX 成果卡可显式预览一页。预览由格式转换生成，排版、字体和分页可能与原文件不同，完整内容可下载原件。转换失败时仍可下载。

WebUI 的 `session.artifact.office_preview` 复用选中成果的会话、事件、序号和原件摘要。DOCX、XLSX 和 PPTX 的类型从对应原件确定。读取内容和参数由既有文档操作保存；浏览器可以选择页号。

可选的 LibreOffice 转换器在独立进程中生成中间 PDF，PDF worker 再生成 PNG。中间文件只用于本次显示。用 `python3 scripts/setup_documents.py office` 可查看主机安装计划并决定是否执行。[可选依赖](development.md#office-preview-plugin)

<a id="image-uploads"></a>

## 原图上传契约

已登录操作者可在活动主会话暂存本机静态 PNG/JPEG。入口、继续上传及查看已提交原图见[会话原图](sessions.md#image-input)，模型激活和历史请求限额见[原图协议](provider-notes.md#image-input)。Core 通过 `system.info` 声明 `session.input.image_uploads`、以下六个 RPC 与 `image_upload_limits` v1。此能力独立于旧工作区路径原图入口。

| RPC | 参数与结果 |
| --- | --- |
| `session.image_upload.begin` | `session_id`、客户端生成的非空 `upload_id` UUID、`bytes` 和原图小写十六进制 `sha256`。同一绑定与摘要的重复请求返回现有状态。 |
| `session.image_upload.chunk` | `session_id`、`upload_id`、`offset`、`data_base64`。从字节 0 连续发送，分片为 1～49152 个原始字节，使用标准 Base64。已接收的同一段相同字节可重传，偏移冲突返回当前 `received`。 |
| `session.image_upload.finish` | `session_id`、`upload_id`。核对原长和摘要，完整解码静态原图，返回状态。 |
| `session.image_upload.status` | `session_id`、`upload_id`。读取当前状态。 |
| `session.image_upload.cancel` | `session_id`、`upload_id`。返回 `cancelled` 和 `state`（`cancelled`、`submitting` 或 `unavailable`）。已认领提交的图片不能取消。 |
| `session.image_upload.list` | 空对象。返回 `uploads`，只包含本 Core 当前逻辑客户端的状态记录，可跨该客户端的会话。 |

状态记录包含 `session_id`、`upload_id`、`state`、`received`、`bytes`、`sha256`、`expires_in_ms`。状态为 `receiving`、`validating`、`ready` 或 `submitting`。后两种另含 `media_type`、`width`、`height`。列表只返回元数据。容量不足返回 `image_upload_busy`，图片无效返回 `image_upload_invalid`，偏移冲突返回 `image_upload_offset_conflict`。不存在、过期或不属于请求会话与逻辑客户端的记录统一返回 `image_upload_unavailable`。

上传每张最多 1 MiB，边长最多 4096 像素。每逻辑客户端最多 4 张、合计 4 MiB，Core 的图片和文档暂存共用全局 32 件、合计 32 MiB 的额度。未认领的暂存自开始起最多 600 秒，请求即时判断过期，后台定期清理。图片和文档 FINISH 与含上传项的提交共享两个执行名额，旧纯路径提交沿用已有解码限制。取消防迟到标记至多保留 10 秒，与活动记录合计每逻辑客户端最多 8 条、全局 64 条。仅新 BEGIN 扫描已保留的输入记录防止重用已消费 ID，开销随保留历史及其图片条目线性增长。重复 BEGIN 命中当前暂存时直接返回状态。

暂存不写会话资产，也不触发模型。只有接受 `session.submit` 才持久保存原字节和对应来源。已有操作结果按会话、操作 ID、原文和有序来源核对，已接受的重试可在暂存消失后返回原入队记录。未提交的暂存受会话及工作区生命周期约束，注销或 Core 退出会清除。入队记录、回放和导出沿用[原图协议](provider-notes.md#image-input)。

<a id="document-uploads"></a>

## 文档上传契约

已登录操作者可在活动 Linux 主会话暂存本机 DOCX、XLSX、PPTX 或 PDF 原件。每次最多提交 2 份，每份最多 8 MiB，且受 `tools.max_file_bytes` 约束。同一逻辑客户端的未提交文档共用 2 份、16 MiB 的额度，图片仍有其独立的每客户端上限。两类共用[全局暂存及执行额度](#image-uploads)。暂存从开始起最多 600 秒，注销、会话归档或 Core 退出后不能继续使用。

Linux Core 在运行时可接收附件时声明 `session.input.document_uploads`、上传限额及六个 `session.document_upload.*` 操作。完成暂存时核对大小、摘要和声明的容器类型。PDF 识别文件头，Office 识别 ZIP 内容类型表和相应格式的主文件名。暂存原件不启动 Python，也不解压或解析全部内容。模型需要读取已消费或已获准的文档时，文档工具插件按所选范围解析，并报告实际遇到的格式错误。

显式 `session.submit` 随非空原文提交有序的 `documents: [{upload_id}]`，可同次提交路径图片和已就绪的上传图片。Core 一次认领整批附件，原文、附件元数据及原件一并接受。认领后的取消返回正在提交。只有已确认该操作未被接受的明确拒绝才允许重新编辑并使用仍就绪的草稿。遇到传输中断、通用错误或结果不明时，以相同 `operation_id`、完整原文及原有顺序重试。已接受的操作不依赖暂存继续存在。上传和 FINISH 自身不会创建输入或持久资产。已接受文档的独立分页与下载见[会话文档](sessions.md#document-input)。

<a id="input-document-previews"></a>

## 上传文档页面预览

已登录操作者可在当前活动主会话对已接受的上传原件显式请求一页 PNG。待消费附件可在“会话文档”列表预览，已消费附件也可从对话卡预览。上传暂存尚未提交时没有预览入口。会话或工作区归档后仍可下载已保存的原件，页面预览需要活动状态。预览无需 Provider，不授予模型、成员或其他会话读取权。

`session.input.documents.preview` 接收 `preview_id`、`session_id`、`document_id`、`expected_sha256` 和从 1 起算的 `page`。WebUI 通过 Core 的 `session.document.source` 确认原件属于当前会话，再按页读取原件字节，交给相应的展示插件。WebUI 返回同一文档 ID、原件摘要以及 PNG 的页号、页数、尺寸、长度和摘要。渲染器就绪时，浏览器收到的 `system.info` 才列出该方法及 `input_document_preview` v1。仅 PDF 时格式为 `["pdf"]`；启用 Office 后为 `["pdf","docx","xlsx","pptx"]`。

上传原件和工具成果的查看共用每个登录 1 个、每个 WebUI 进程 2 个运行名额及 `session.artifact.preview.cancel`。上传文档一次请求最多 32 秒，源最多 8 MiB，PNG 最多 512 KiB。关闭、切换来源或退出时界面释放临时页面。原件可继续下载。[分页与限制](#pdf-preview)

<a id="documents"></a>

## 文档插件

Linux 主会话提供 `document.capabilities`、`document.inspect` 和 `document.write`。`document.capabilities` 返回各格式的操作可用性、依赖版本及限额。DOCX、XLSX、PPTX 在相应依赖就绪时支持读取、生成和编辑副本。PDF 在依赖就绪时支持读取和单源编辑副本，`generate` 为 false。这些文档工具限定主工作区和主 Agent。[附加根解析](#attached-root-documents)使用单独的工具与授权。Core 使用受限文件句柄读取工作区快照，路径读取沿用 Allow、指令范围、一次性准入、敏感及受保护路径、链接及硬链接和变化检测。附件读取绑定同一主会话的已消费输入和原件，经过一次性准入后复核。插件只接收字节和解析参数。

| 格式 | 已接通的读取 | 局部选择 | 明确限制 |
| --- | --- | --- | --- |
| docx | 正文段落与表格，保持顶层块顺序 | start/limit 选择正文块，1 起算 | 不含页眉页脚、批注、修订、嵌入对象或排版；合并单元格按网格重复，嵌套表格不展开 |
| xlsx | 工作表、行列、存储值与公式原文 | sheet、start/limit、column_start/column_limit | 不重算公式、不把缓存值当本次计算、不加载外部工作簿；行数依赖生产者的维度元数据 |
| pptx | 幻灯片文字、组合形状和表格 | start/limit 选择幻灯片 | 不含备注、图表、SmartArt、媒体、动画或视觉渲染 |
| PDF | 文本、页面尺寸与旋转 | start/limit 选择页 | 拒绝加密文件；不做 OCR、表格推断、表单/附件处理、脚本执行或渲染；空文字页可能是扫描件 |

`format` 必填，格式为 `docx`、`xlsx`、`pptx` 或 `pdf`。工作区读取提供 `path`。启用[文档附件来源](provider-notes.md#document-input)的主会话可改用 `document_id`，两者必须且只能提供一个。start 默认 1，limit 默认 10，PDF 最多 10 页，其余最多 64 单位。XLSX 默认第 1 表、第 1 列起 16 列，最多 100 表和每次 64 列；行范围至 1048576，其他格式总单位至 10000。可传 expected_sha256 绑定此前读到的版本，文件改变返回 conflict，不能拿旧块位置继续读取新版本。

结果包含 `source` 的 SHA-256、字节数及媒体类型，并按来源附 `path` 或 `document_id`，另有 `unit`、`total_units`、`units`、`next_start`、`structure` 和 `limitations`。文字均为不可信数据；单个文本最多 16384 UTF-8 字节，截断标记 text_truncated。分页只在完整单位之间切分；单个单位超出预算返回 document_output_limit，不返回无法前进的空游标。按路径读取的原件同时保存为不可变的顶层工具成果，可从[成果入口下载](#artifact-delivery)。按 `document_id` 读取复用输入时保存的原件，仍从[会话文档](sessions.md#document-input)下载。两种原件均随完整导出、重开恢复和保留盘点保存。

### 生成和编辑副本

`document.write` 执行前检查写入目标及可选源路径的项目指令，按会话模式和 Core 策略一次性准入。必填参数为 `path`、`format` 和 `operations`。格式为 `docx`、`xlsx`、`pptx` 或 `pdf`。Office 生成时省略源字段。编辑副本必须同时提供一个 `source` 和 `expected_sha256`，后者是源文件 SHA-256 的 64 个小写十六进制字符。PDF 仅支持单源编辑副本。源版本不符或目标已存在时返回冲突。目标须为与源不同的新路径，Core 原子发布新文件并保留原件。结果返回目标路径、格式、字节数、SHA-256、操作数和限制说明。生成件成为顶层 `tool.result.artifacts` 的不可变会话资产，供操作者[下载](#artifact-delivery)。

操作按数组顺序执行，未知字段会被拒绝。位置序号从 1 开始，`shape` 使用 `document.inspect` 返回的形状 ID。

| 格式 | 操作及字段 | 范围 |
| --- | --- | --- |
| DOCX | `append_paragraph(text, style?)`、`append_table(rows)`、`replace_paragraph(index, text)`、`set_table_cell(index, row, column, text)` | 样式限 Normal、Title、Heading 1～3。表格为 1～64 行、1～64 列的矩形字符串数组。正文块索引含表格，与读取一致。替换段落保留段落级样式，替换文字会丢失原有文字运行的格式。 |
| XLSX | `add_sheet(name)`、`rename_sheet(sheet, name)`、`set_cell(sheet, row, column, value)`、`set_formula(sheet, row, column, formula)` | 新簿含 `Sheet`。表名最多 31 字符，拒绝非法字符和不区分大小写的重名。最多 100 表、1048576 行、16384 列。值接受字符串、有限数字、布尔值或 null。以等号开头的字符串仍为文本，公式须显式设置并以等号开头。 |
| PPTX | `add_slide(title, text)`、`replace_text(slide, shape, text)` | 新幻灯片使用标题和正文文本框。替换目标须为有文本框的形状，表格及组合形状本身不可替换。替换文字会丢失原有文字运行的格式。 |
| PDF | `select_pages(pages)`、`rotate_pages(pages, degrees)` | `pages` 为当前文档中从 1 起算、非空且无重复的页号数组。选页按数组顺序保留页面，省略其余页面。旋转在现有角度上顺时针增加 90、180 或 270 度。后续操作使用变更后的页序。 |

~~~json
{"path":"report.docx","format":"docx","operations":[{"op":"append_paragraph","text":"项目进展","style":"Heading 1"}]}
~~~

~~~json
{"path":"budget-reviewed.xlsx","format":"xlsx","source":"budget.xlsx","expected_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","operations":[{"op":"set_cell","sheet":1,"row":1,"column":1,"value":"=预算"},{"op":"set_formula","sheet":1,"row":2,"column":1,"formula":"=1+2"}]}
~~~

示例中的摘要须替换为源文件实测摘要。Office 库往返序列化可能改变格式、遗漏不支持的特性。写入工具不验证排版。已保存的成品可按配置[预览页面](#office-preview)。XLSX 公式仅保存原文，重命名工作表时不更新公式引用，缓存值和外部工作簿链接可能丢失。

PDF 编辑副本以页面内容、所需资源和几何信息重建页树，省略注解、链接、交互表单、签名、附件、书签和文档级元数据。写入工具提供选页和旋转结果，不做 OCR、排版验证或通用 PDF 消毒。已保存的成品可另行[预览页面](#pdf-preview)。

### 插件边界与限额

源文件和写入成品各自限于 `tools.max_file_bytes` 与 8 MiB 的较小值。Core 可见结果限于 `tools.max_output_bytes` 与 256 KiB 的较小值。写入接受 1～128 项操作，紧凑 JSON 操作数组最多 256 KiB，文本每项最多 16384 UTF-8 字节，拒绝 XML 非法字符。DOCX 正文与 PPTX 幻灯片各限 10000 单位。Office 输入和生成件均检查 ZIP，最多 2048 项、总解压 32 MiB、单项 8 MiB。拒绝异常成员路径、重复项、加密或不支持的压缩、VBA 和含 DTD 或实体的 XML。PDF 拒绝加密源文件。编辑源及成品最多各 10000 页，交叉引用最多 100000 条，页树最多 20000 个子项、深度 64。单页内容流最多 8 MiB，编辑回读累计最多 32 MiB。PDF 读取和编辑均禁用外部 JBIG2 解码器。

Core 冻结最多 65536 字节的插件源码及摘要、解释器路径和身份，并通过固定的 `/usr/bin/bwrap` 在独立 user/mount/net/PID 命名空间中运行：只读挂载 `/usr` 与 `/etc/ld.so.cache`、私有可写 `/tmp`、只读根，不挂载工作区或用户目录，清空环境并以 stdio JSON-RPC v1 通信。每次操作独立握手，协议错误或越界结果失败关闭。写入回复以 Base64 承载二进制，Core 发布前校验编码、长度、SHA-256 及对应格式的容器边界。Office 检查 ZIP 容器和关键成员；PDF 检查文件头、startxref 指向和文件尾，此检查不代替 PDF 解析。固定版本 pypdf 严格重开 PDF 成品，核对页数和旋转角度并检查页面尺寸有效。插件从读入到序列化均在内存中处理，XLSX 适配器将工作表 XML 写入内存以避开 openpyxl 默认的临时文件。插件进程另限 512 MiB 地址空间、20 秒 CPU、64 个文件描述符和零文件写入大小。Core 按工具与 Run 的较早期限取消并回收进程。解释器和第三方解析库属于操作者信任的代码，但**被解析的文档始终是不可信输入**：命名空间隔离不消除解析器自身漏洞，也不把文档内容变成可信数据；资源限额与沙箱叠加使用，`document.inspect` 的 Allow 只表示 Core 侧读取受工作区约束，不代表信任文档。`/usr/bin/bwrap` 缺失、非 root 所有、组或其他用户可写、启动探测失败或运行中身份变化时返回 `document_sandbox_unavailable`，绝不回退为无沙箱执行。

插件依赖与 Core 二进制分离，运行时不安装。默认使用发现的系统 Python。可将 `tools.document_python` 指向虚拟环境的绝对可执行路径，重启后生效。沙箱要求解释器位于 `/usr` 下，或为标准虚拟环境（`bin/` 旁有 `pyvenv.cfg` 且实际解释器位于 `/usr`）；该虚拟环境根只读挂载进沙箱。其他位置的独立解释器返回 `document_python_unsupported` 并失败关闭。缺依赖、导入失败或版本不符会禁用受影响格式的操作并给出诊断。部署与 Python 插件测试命令见[开发指南](development.md#document-plugin)。实现参考官方 [python-docx 块读取](https://python-docx.readthedocs.io/en/latest/api/document.html)、[openpyxl 读取选项](https://openpyxl.readthedocs.io/en/stable/api/openpyxl.reader.excel.html)、[python-pptx 表格](https://python-pptx.readthedocs.io/en/latest/user/table.html)、[pypdf 文本提取](https://pypdf.readthedocs.io/en/latest/user/extract-text.html)和 [defusedxml](https://pypi.org/project/defusedxml/)。

<a id="ssh-readonly"></a>

## SSH 远程工具：只读、执行与写入

Linux 活动主会话可通过系统 OpenSSH 使用 `ssh.sources`、`ssh.read`、`ssh.list`；连接显式设置 `allow_execute=true` 且会话获得 `read_execute` 授权时，还可使用 `ssh.exec`。连接以 `authorization_scope=account_readwrite` 显式开启 `allow_write=true` 且会话获得 `write` 授权时，还可使用 `ssh.write`。首次授权引入 SSH 工具时沿用现有保护前缀兼容检查，可能拒绝在旧保护历史中增加工具；不强行修改冻结前缀。成员及后台不继承权限。当前范围提供只读文本、单层目录列表、单条非交互命令和单文件写入；目录创建/删除、成员、后台及透明挂载不在范围内。路径为显式绝对 POSIX 路径，不展开变量、波浪号或 glob。

启动配置示例（替换全部占位值后使用；主机密钥必须预先带外核对，指纹须与公钥匹配）：

~~~toml
[ssh]
ssh_program = "/usr/bin/ssh"

[ssh.connections.archive]
host = "archive.example"
port = 22
user = "reader"
identity_file = "/home/core/.ssh/archive_key"
host_key_type = "ssh-ed25519"
host_key_base64 = "<已核对的主机公钥 Base64>"
host_key_sha256 = "SHA256:<已核对的主机公钥指纹>"
authorization_scope = "account_readonly"
# 执行与写入是独立 opt-in；写入还要求 authorization_scope = "account_readwrite"。
allow_execute = false
allow_write = false
~~~

`identity_file` 仅为 Core 主机本地私钥引用，不是上传给浏览器或模型的凭据。固定连接配置与 Grant 分开，WebUI 的显式授权和撤销不修改连接配置。

操作者在启动配置中指定连接 ID、主机、端口、账号、私钥文件引用及带外核实的固定主机密钥和指纹；不自动探测、接受新主机密钥或读取远端项目指令。连接配置不授予访问权。当前会话须显式授予独立 SSH 读取权限；`allow_execute=true` 的连接须同时授予读取与执行权限，`allow_write=true` 的连接须授予读取与写入权限，默认无 Grant；两者同时开启时使用 `read_execute_write`。`authorization_scope=account_readonly` 明确授权该远端账号可读的全部路径，`account_readwrite` 才允许 `ssh.write`；客户端不提供额外子目录沙箱。收窄账号范围须由服务端权限或专用账号实现。`allow_execute` 只增加 `ssh.exec`，`allow_write` 只增加 `ssh.write`；任一开关变化都会改变 `configuration_sha256` 并使旧 Grant 失效。

`ssh.sources` 只列当前有效授权的安全来源元数据，不连接远端，正常风险为 Allow；现有强制人工策略仍可升格。read/list 参数仅含 `connection_id`、`path`，exec 参数仅含 `connection_id`、`command`，write 参数含 `connection_id`、`path`、`content` 及可选 `create_new`，不能覆盖连接或 SSH 选项。远程操作仍走强制人工策略；会话权限模式及 AI 审批不放宽远程边界，Grant 不替代操作审批。exec/write 不因 read 授权自动开放，也不因连接开关自动授予。实际开始前、读取和完成边界检查原授权及生命周期；撤权后重新授权不能复活已排队的旧操作。已消费来源成为当前会话的历史依赖，撤权阻止后续模型发送；同配置的显式重授可恢复历史使用，重启不恢复有效 SSH 授权。

每次调用建立独立连接，连接期限 5 秒、read/list 总执行期限 10 秒、exec/write 总执行期限 120 秒，并服从更早的 Run 期限。read 仅接受完整 UTF-8 普通文本，源文件最多 64 KiB，不静默截断。list 只列一层，最多 256 项，截断明确标记。exec 无 TTY、stdin 关闭，单条命令按原样交给远端登录 shell（本地不做 shell 展开），stdout 最多 48 KiB、stderr 最多 8 KiB，超出明确标记截断；非零退出码按完成结果返回 `exit_code`，不是传输失败；输出不是合法 UTF-8 时失败关闭。write 只接受完整 UTF-8 文本，最多 64 KiB，拒绝 NUL；默认创建同目录随机临时文件，写入并关闭后才用 `posix-rename@openssh.com` 原子替换目标，保留原普通文件权限；`create_new=true` 以 `O_EXCL` 新建，已存在则拒绝。目标是目录、符号链接或临时文件重命名失败时失败关闭并尽力清理临时文件；不提供 fsync、目录创建/删除或跨文件系统保证。四种操作完整序列化结果（含来源元数据及外层包装）仍受 64 KiB 输出上限约束；文件本身恰好达到 64 KiB 不保证结果可容纳。远端内容、属性与命令输出属于不可信输入，不把属性前后比较当作原子快照或子根隔离证明。

私钥配置只保存引用，批准后在真实开始边界检查并冻结私有凭据；私钥内容和连接中的敏感参数不进入结果或历史。SFTP 保持 `LogLevel=QUIET`，其原始 stderr 不进入结果或历史；`ssh.exec` 使用 `LogLevel=ERROR`，客户端错误诊断与远端 stderr 共用原有输出上限。已保存文本、命令输出、写入内容及类型化来源参与审计、回放、保留与备份；exec 与 write 效果记为 write，审计方法分别为 `ssh.exec` 与 `ssh.write`，命令输出和写入内容可能包含敏感信息，历史与备份按同等敏感级别保护；离线回放不联网。存储兼容上界为 schema 36，SSH 来源与完成记录按类型化闭包核验，备份仍使用 offline-backup/2。实际验收见[验证基线](../02-system-specification/validation.md)；未进行真实目标或真实 Provider 验收。调用取消后持有工作区租约直至本地进程真正退出；不自动重试。

<a id="attached-roots"></a>

## 附加根与独立权限

W-01 交付 Linux 同一 workspace 内、绑定一个 active 主会话的临时附加目录。主根、普通相对路径及普通命令默认 cwd 不变；附加工具必须显式选择 root_id。附加根不热切换 workspace，不继承到成员或后台作业。其他平台随 X-01，SSH 随 R-08，跨 workspace 历史和完整成员权限随 R-04/P-04。

Core 提供 grant.workspace_roots。用户在当前会话的权限面板输入 Core 主机绝对路径，选择只读或读写。执行命令、解析文档和读取图片在高级选项中分别授权，默认关闭。grant.grant 接受 target=workspace_root、scopes、consumer_session_id、root_path 和可选布尔位 document_read、image_read；scopes 必须含 read，可独立加入 write、execute，拒绝重复、未知范围/字段、其他主体、非 active 会话和关闭客户端。document_read、image_read 省略时为 false，显式 null 拒绝。解析和图片权限均参与授予的幂等判断，原普通读权限保持独立。创建者取当前认证客户端；文件检查在工作者执行，提交前重新检查客户端和会话生命周期代次。

| scopes | 授权记录 scope | 可用操作 |
| --- | --- | --- |
| ["read"] | read | 读取、列举、glob、search。 |
| ["read","write"] | read_write | 以上操作及文件写入、编辑；不授权命令。 |
| ["read","execute"] | read_execute | 读取与命令；不授权 file.write/edit。命令本身可能修改文件。 |
| ["read","write","execute"] | read_write_execute | 以上七种工具；不授权后台作业或成员。 |

root_path 最多 4096 UTF-8 字节，拒绝控制字符、反斜杠、父目录跳转和文件系统根。规范化后，目录不能与主根、受保护目录/配置或同会话其他活跃附加根重叠。独立 cap-std Dir 继承主 ToolHost 的保护路径、链接/硬链接/特殊文件检查与条件写规则；prepare 内再次检查操作范围，错误分发和自动审批都不能扩大 Grant。命令沿用风险审批、超时和子进程清理；执行目录不是进程级文件系统或网络沙箱，UI 明确说明这一边界。附加根命令不继承主会话权限模式，始终需要人工审批。已核验的只读型 OS 沙箱候选（`printf`、`pwd`、受限内建调用的 `bash -c` 等）保持只读项目挂载，不再因 legacy 路径提升为可写；写候选仍按原规则使用可写挂载，不能据此把所有 execute 授权解释为只读。主工作区 mode 缺省的 legacy 行为不变。审批摘要按实际冻结 scope 披露 `with writable project mount` 数量；沙箱不可用不获得自动放行，已经冻结为隔离的计划启动失败不自动转为宿主执行。验证见[TS-05 验收](../02-system-specification/validation.md#attached-root-readonly-20261128)。

| 接口 | 当前行为 |
| --- | --- |
| grant.list | workspace_roots 返回 version=4、target、scope=explicit、当前客户端 grants 和 history。活跃授予及变更记录均明确 scope、document_read 和 image_read。WebUI 兼容 version=2/3 列表；旧 version=2 的文档权限、旧 version=2/3 的图片权限按关闭展示。 |
| grant.revoke | 只接受 grant_id，仅创建客户端可撤销；grant.revoked 私有通知同客户端窗口。 |
| root.sources | 返回当前主会话根的 root_id、规范化路径、有效 scopes、document_read 和 image_read；不提供 Grant ID 或创建者。 |
| root.file.read/list/glob/search | 沿用基础读取/列举/搜索参数，加必填 root_id，相对路径在选定根内解析。 |
| root.file.write/edit | 沿用 create_new、expected_sha256 和编辑匹配检查；通过指令门后走附加根的人工审批、条件发布和效果审计。 |
| root.document.inspect | 单独授权解析相对路径下的 DOCX、XLSX、PPTX 或 PDF，详见[附加根文档](#attached-root-documents)。 |
| root.command.execute | 沿用 scripts、受信执行器和单项 cwd；默认 cwd 为选定附加根，必须有独立 execute 授权。 |

wire 名为 root_sources、root_file_read、root_file_write、root_file_edit、root_command_execute 等。Step 分别冻结文件读取、文档解析、写入和执行 schema；help 与调用仍检查当前权限。新授权若引入未展示的根规则，先拒绝操作，下一 Step 展示。实际读写/进程启动边界同锁检查全部已读依赖和目标操作权限，并绑定准备时的目录句柄；撤销再授予同一路径不会复活旧排队操作。

附加根读取在准备和执行首次查找元数据前核对同一授予和目录句柄。等待权限检查后再次检查取消与截止。撤销后再授同一路径，旧请求不能读取元数据。

只读文件执行从调度前计时最多 2 秒，准备阶段元数据检查另计；写入/命令复用剩余 Run 时间和主工具限制。单文件上限为主配置与 4 MiB 的较小值，输出上限为主配置与 64 KiB 的较小值，预览最多 8 KiB。超预算读取明确失败；效果操作若结果 JSON 超过 64 KiB，省略文字预览并记录原结果指纹/大小，保留真实 status/effect 和产物，不能把已经发生的修改报告成无效果。

<a id="attached-root-documents"></a>

### 附加根文档解析

活动 Linux 主会话的操作者可在会话权限面板的附加目录高级选项里勾选“允许解析文档”。普通文件读取授权不包含此项。模型调用 `root.document.inspect`（wire `root_document_inspect`），提交 `root_id`、根内相对 `path` 和 `format`，可带与主根检查一致的分页、工作表、列和 `expected_sha256` 参数。附加根文档写入、成员使用及跨会话传递仍未开放。保护续接沿用已冻结工具定义的约束。

Core 先读取有界快照，再使用现有文档解析器。读取窗口最多 2 秒，包含排队与 SHA 核对。解析另有最多 20 秒窗口，两者均受 Run 剩余时间约束。原件上限为配置与 4 MiB 的较小值，结果含来源元数据，最多为配置与 64 KiB 的较小值。来源包含 `root_id`、相对 `path`、`sha256`、`bytes` 和 `media_type`。会话只持久化解析结果及来源审计。需要下载或保留完整原件时，请显式导入。

准备、读文件、解析和发布均核对同一授予绑定。撤销后，普通读取权限或同路径新授予都不能使旧操作继续。已成功发布的内容保留独立的文档来源依赖，后续模型请求、压缩与恢复仍须有效的文档授权。审计成功后才发布结果。

只读授权不自动加载附加根 AGENTS。write 或 execute 授权会从对应目录句柄加载根与已观察目录的 AGENTS.md；不重新按绝对路径打开根，不重复加载用户文件。每根最多 8 个目录观察；总计最多 8 个来源、32 KiB 正文，单文件 16 KiB，渲染后最多 64 KiB。每根按最近使用裁剪预算不足的历史目录，当前操作目标不能被裁掉；跨根总预算不足时拒绝请求。缺失文件不贡献规则，非法、链接、冲突或不可表示的目标失败关闭。

主根和各附加根分别冻结来源、目录、指纹与正文；附加部分明确只作用于对应 root_id，不能覆盖其他根或 Core 权限。写入/命令先检查主指令及目标根完整规则，新增、变更或删除的规则必须在下一请求展示；审批完成后再检查一次，等待期间的规则变更不能借旧审批执行。静态规则检查不提供对外部编辑器的文件租约，目标文件仍独立依赖 CAS/身份验证。拒绝结果中展示的新规则也先落盘来源审计，目录观察单独存放，不能混入主根目录列表。

每客户端最多 16 个活跃根 Grant，每接收会话最多 8 个不同根；与会话来源合计最多 32 条累计权限依赖。相同客户端、接收会话、规范化根及 scope 重复授予幂等；不同范围须分别撤销。最近 128 条变更仅留在当前登录内存，历史只持描述字段，不保留目录句柄。切换会话、断开或登出清除路径和权限选择；刷新保留草稿，迟到响应不能更改其他会话。

客户端关闭、Ingress/Core 退出、会话归档/删除或工作区归档清除授权。工作区恢复不恢复 Grant 或句柄。撤销阻止新准入，已准入操作可能完成，撤销不回滚修改。结果与产物发布前写入 audit.note/action=session_history_read、version=3；root.instructions 记录冻结或拒绝展示的规则来源，根工具记录实际 Grant、run/step/call、方法和结果指纹。旧版本遇到未知审计方法失败关闭。root_id 是 workspace＋规范化路径的逻辑身份，不是权限或目录句柄身份。

有效 Grant 和句柄不持久化。重启仅恢复来源依赖；重新显式授予 read 才能继续使用旧内容，继续写入或执行还需相应权限。主请求、压缩/审批/重试及新工具都检查依赖；其他会话读取含根内容的历史，也必须为接收会话单独授权该根。请求保存独立的 root_instructions 版本、资产、SHA-256 和 system 字节偏移；回放/完整导出验证作用域、预算、原审计及精确字节，不读取当前规则文件、不恢复权限。共同规则见[跨会话授权](sessions.md#history-grants)。

<a id="attached-root-images"></a>

## 附加根图片

Linux 当前活动主会话在模型支持工具及视觉时使用 `root.image.read({root_id,path})`，只接受附加根相对 PNG/JPEG 路径。成员、后台、跨会话及跨工作区不在范围内。Chat Completions、Responses 和 Anthropic Messages 使用现有视觉投影。

`image_read` 是独立、默认关闭的 workspace_root 布尔授权；read/`document_read` 不代替它。`workspace_roots` v4 明示该位，旧 v2/v3 按关闭处理。撤权使用确切 `grant_id`。显式授权后不增加 Ask，但保留意图、开始、结果与强制来源审计。读取绑定原授权对象，撤权再授权不能复活排队的旧读取。

源文件最多 min(tools.max_file_bytes, 1 MiB)，每边最多 4096 像素。规范化为无元数据 RGB/RGBA8 PNG，保留 alpha，不缩放或旋转，16 位样本取高八位，输出最多 1 MiB。原文件不变、原字节仅暂存。副本存入独立私有 `root-images/v1` 命名空间，不进入普通 CAS/AssetRef。来源、属主、调用、主结果、审计及摘要必须一致；孤立审计不产生可读副本。

首版只允许持久模型响应中的唯一工具槽，有兄弟调用时在源 I/O 前拒绝。发布前使用当前冻结模型、主前缀及完整未压缩历史，计入历史图片和有效辅助输入，经真实协议构造器检查整体图片及上下文限制。默认每次输入预算 1048576 tokens；保守按序列化 JSON 的 UTF-8 字节数加 256 余量估算，取输入预算与模型输入窗口的较小值。输出上限单独计算，不从这个输入预算扣除。预算、数量或请求大小超限时提示缩小图片或新建会话；完整性校验、授权、撤权或生命周期检查失败时明确拒绝。预算或请求图片预检失败不发布资产、成功图片结果或图片依赖。不为下一步预留上下文；后续输入与设置变化仍经正常准入。

同主会话后续轮次复用保存副本。撤权阻止继续发送与在线回放；重开、恢复备份和普通授权不恢复权限，同根同主会话显式重授 `image_read` 才能恢复使用。工具调用/结果组保持完整且排除摘要输入，经过验证的类型化投影在构建协议请求时添加图片，不新增持久用户消息。

公开 `session.replay` 在私有读取前和交付前检查当前同属主授权，不创建或消耗 Grant，仅返回核验元数据。普通历史、下载、成果及导出不暴露 Core 生成的原始或 base64 图片。受影响截止点的在线完整导出拒绝，改用元数据导出；此前已完成导出不含该副本。特权停机完整性核验和备份可验证私有字节，不恢复附加根图片的有效授权。撤权保留历史证据；私有 GC 按类型化引用独立维护，见[备份契约](kb-reuse.md#offline-backup)。

实验性 `responses_configuration_updates=true` 拒绝附加根图片发现、执行及已有图片历史的配置切换；默认 Responses 视觉仍在范围内。真实端点测试与本地协议验收分别记录。

<a id="search"></a>

## 文件搜索

模型名称为 file_glob/file_search，canonical 名称为 file.glob/file.search；ToolHost、主 Agent 和只读成员共用 schema、Help、边界及导出映射，不依赖外部 rg 或 shell。

| 工具 | 参数 | 结果 |
| --- | --- | --- |
| file.glob | pattern 必填，path 默认 `.`，kind=file/directory；offset 0..10000，limit 1..256（默认 100） | 按 path 排序的 entries(path,kind)。 |
| file.search | query 必填，path 默认 `.`，可选 glob；context_lines 0..3（默认 2），offset 0..10000，limit 1..100（默认 20） | 按 path,line 排序；行号从 1 起，byte_offset 从 0 起，byte_length 按 UTF-8；每行仅第一处匹配，附 before/after。 |

pattern 仅支持 `*`、`?` 和完整路径段 `**`，区分大小写；不支持正则、brace、字符类和转义。query 为单行 literal UTF-8，拒绝空串/NUL/CR/LF；pattern/query 各最多 1024 字节。有效 UTF-8 且无 NUL 即视为文本，LF 分行并去掉 CRLF 的 CR。

分页返回 next_offset、has_more、truncated、ordering、snapshot=false；每次重新扫描，不提供跨页一致快照。扫描截断时 has_more=false 不证明目录已扫描完；空结果为 completed。行/上下文每条最多 1024 字节并标记 text_truncated。

| 资源 | 每次调用上限 |
| --- | --- |
| 递归深度/目录项 | 64 层 / 10000 项 |
| 打开文件/读取总量 | 2000 个 / 64 MiB |
| 收集匹配 | 10000 个 |
| 单文件/响应 | tools.max_file_bytes / tools.max_output_bytes；超出响应预算缩页并明确截断。 |

cap-std Dir 限制起始目录、递归和重开。显式隐藏/受保护路径拒绝；递归遇到隐藏/敏感/链接/特殊文件及非文本/超大文件按规则省略，不泄露链接目标或绝对路径。已枚举文件重读前消失、改变类型/Stamp，或目录身份不一致则 conflict；非预期 I/O 错误不冒充空结果。准备、准入、遍历与读取均检查取消/deadline，Risk::Allow/effect=none。Stamp 不是可对抗保留全部元数据的外部写入者锁。

<a id="web-read"></a>

## 显式 URL 网页读取

Linux 活动主会话的工具模型可调用 `web.read({"url":"https://example.org/page?q=public"})`，wire 名为 `web_read`。参数为闭合对象，唯一字段 `url`，拒绝未知或重复键。规范化前后 URL 都最多 2,048 UTF-8 字节。查询保留于规范化地址，片段移除。WebUI 审批列表和推送摘要不展开查询；操作者显式打开当前会话的人工审批详情时，才在审批界面以文本显示完整地址。工具结果和会话历史仍记录实际地址。调用要求本步冻结的工具集实际包含该工具。Chat Completions、Responses 和 Anthropic Messages 使用同一规则。Responses 或 Anthropic 已有受保护续接保持原冻结工具集，旧前缀猜测 wire 名会被拒绝。成员会话及审批专用请求拒绝该工具。

网页读取走 Ask 流程。开启[全局 `ai_approval`](workspace-host.md#global-ai-approval)后，仅仍符合条件的 Ask 由当步主模型评估；关闭、未决或触发独立人工策略时进入人工审批。[搜索供应商授权](provider-notes.md#deepseek-preset)仅作用于搜索。持久意图、批准和一次性实际准入沿用工具日志。实际准入前没有 DNS 解析或网络请求，回放只使用已持久化事件。读取期限取准入后 10 秒和当前回合截止中较早者。

| 边界 | 规则 |
| --- | --- |
| 地址与重定向 | 仅接受公网 HTTP/HTTPS 绝对 URL 和协议默认端口。拒绝用户信息、空白、控制字符、反斜线、单标签主机和非公网地址。DNS 回答含任一非公网地址则整组拒绝，连接只用已核对地址并保留 TLS 主机名。301/302/303/307/308 最多跟随三次，限定同一规范化源。跨源目标须另行显式请求。 |
| 请求与内容 | 发出单页请求，禁用认证、代理、Cookie、自动重试和解压缩。仅接受 HTTP 200、单个 HTML 或纯文本 Content-Type、UTF-8 和 identity 内容编码。缺省字符集按 UTF-8，非法字节拒绝。完整实体最多 1 MiB。HTML 采用静态 HTML5 提取，脚本、样式和子资源不执行或请求。 |
| 结果与来源 | 正文最多 32 KiB UTF-8，标题可空，标题或正文发生截断时置位。结果记录请求 URL、最终 URL、UTC 读取时间、媒体类型、HTTP 状态和完整实体 SHA-256。结果标记 `untrusted=true`，页面文字只作外部证据。失败使用稳定诊断码，可附 HTTP 状态。 |
| 停止与期限 | 停止或超时取消网络操作并拒绝发布完成结果。已经运行的 DNS 或解析阻塞任务继续占用其进程内并发名额，直到任务实际退出。 |

<a id="instructions"></a>

## 项目与用户指令

来源顺序为 `$HOME/.agents/AGENTS.md` → 有效 workspace 根 AGENTS.md → 已观察目录从浅到深的 AGENTS.md。workspace 是 ToolHost 根，不假定 Git 根；不递归扫描全部文件。用户根在启动时捕获，测试不继承真实 HOME；状态展示逻辑来源，不暴露宿主绝对路径。用户当次明确指令仍优先，文件内容不改变 Core 权限。

scope 只来自 ToolHost prepared 文件/目录/cwd 事实；历史按最近使用保留最多 8 个非根目录，超来源/正文预算裁剪最远历史项。写入/命令当前目标受保护，不能为腾空间丢弃。只读工具可省略不可安全表示的目录观察；写入/命令遇到同类目标在 intent 前拒绝。

| 资源 | 上限 |
| --- | --- |
| 单文件/聚合正文 | 16 KiB / 32 KiB UTF-8 |
| 非根 scope/来源 | 各 8；来源数包含用户和根文件 |
| scope 路径/用户 label | 4096 / 256 字节 |

缺文件/目录是正常空来源；超限、非 UTF-8/NUL、链接/特殊文件、权限/I/O、路径或身份变化使整次加载 invalid，不注入部分正文或沿用旧结果。目录能力句柄、O_NOFOLLOW/O_NONBLOCK、/proc/self/fd 路径及前后 dev/ino/mode/nlink/size/mtime/ctime 校验用于失败关闭。当前非 Linux/不支持 libc 返回 unsupported_platform。

每个 main Step 冻结 sources、shown(path→SHA-256)、scope_dirs、预算、suffix 资产和 system_offset。基础提示词来源及 prompt_asset 不受 AGENTS 改写；suffix 追加到完整 system。后续磁盘变化只影响新 Step。各来源独立校验，不承诺跨目录原子版本点，也不在审批期间锁住文件。

file.write/file.edit/command.execute 在 intent/审批前重载冻结 scopes + 当前 prepared 目标。shown 完全相同才继续原审批；新增/修改/删除返回 denied/effect=none、project_instructions_required，可在下一请求展示后重试；加载 invalid 返回 project_instructions_unavailable，须先修复。拒绝不创建 intent/started/approval，不计格式失败。该门不把命令变成 OS sandbox。

`project_instructions_version/asset/sha256/project_instructions` 四字段全缺表示旧快照未记录；出现任一则必须齐全、version=1、purpose=main，并校验来源顺序/摘要/预算、base_prompt_source 和 system_offset 的精确字节。state 取最后 main 快照，replay/export 使用冻结资产，不重读当前文件。

<a id="skills"></a>

## 本地 Skills

来源为 `$HOME/.agents/skills`、workspace/.agents/skills 和 runtime.skills.extra_dirs 的命名绝对根。仅扫描直接 `<name>/SKILL.md`；根重叠诊断并省略重复根。ID 为 user:name、project:name、extra.alias:name；bare name 仅在唯一时可用，同名返回候选，不暗中选择优先级。

runtime.skills.disabled 使用限定 ID；extra_dirs 最多 8 个。name/alias 最多 64 字节，允许 ASCII 字母、数字、点、下划线、连字符，但技能名不能恰好为 `.` 或 `..`；路径不含控制字符。启动配置相对 extra 路径以配置文件目录锚定，运行 API 要求绝对路径。配置更新只影响下一 Step。

| 资源 | 上限 |
| --- | --- |
| 每根目录项/有效技能 | 256 / 32 |
| 单个 SKILL.md/聚合 | 32 KiB / 512 KiB |
| 索引/单次资源 | 16 KiB / 32 KiB |
| selector/description/资源路径 | 256 / 128 / 4096 字节 |
| diagnostics、disabled、歧义候选 | 各 256 项 |

SKILL.md 可含 `---` frontmatter；name 若提供须等于目录名，description 缺省取正文首条有效文本并规范化截断。正文为包含 frontmatter 的原始 UTF-8 字节；NUL、未闭合 frontmatter、超限和链接/特殊文件拒绝。坏 entry 产生有界诊断，不阻断其他合法 entry；达到全局上限停止吸收。诊断不授予读取或执行权。

每个 main Step 冻结短索引、catalog、disabled、diagnostics 和可选显式正文。索引按来源/alias/name/ID 排序，只含元数据；未选择的正文和资源不进入 prompt。`/skill <限定ID或唯一名>`、`/skill clear` 经 session.command 写 audit-only skill.selection，对下一份未提交的主快照生效，不改写已有快照，也不启动模型/脚本。主快照追加使用同一份已验证日志前缀比较最新物理选择事件；碰到并发选择变更，可在同一个 Step 内重冻一次。若已准入摘要模型、已处理手工压缩或再次变更，则以 `skill_selection_changed` 结束本次尝试，不发布旧快照或消费待处理输入。最新选择损坏时清除并诊断，不回退到旧选择。

session.skills 为只读 RPC（操作员界面用）；模型工具 skill_read（canonical skill.read）只在 Step 有有效 entry 且模型支持工具时暴露。参数 id 必填，path 缺省或 SKILL.md 读取冻结正文，其他 path 读取技能内资源；返回 id/source/name/manifest_sha256/path/sha256/bytes/content，effect=none。

操作员侧另有两个只读 RPC，都不执行脚本、不扩权、不改变 /skill 选择：session.skills 在原有 catalog 之外返回 sources（每项 source/label/path/state，state 为 available、missing 或 invalid；拿不到绝对路径的来源直接省略），session.skills.read 接受 session_id 与 id，返回同一 SkillContent 形状的 content。两者都从当前 live 设置重新加载目录，不改写会话历史或冻结快照；WebUI 的「运行参数 → 技能」只把它们当只读快照展示。

资源读取须当前显式选择同版本正文，或历史已有同 ID + manifest 摘要的成功正文读取；否则 skill_body_required。资源重新打开检查目录与 manifest，版本变化返回 skill_changed；Step 内首次成功读取按 ID/path 缓存冻结字节。资源路径拒绝绝对路径、反斜杠、空/点/父目录和敏感段，不跟随链接，只接受有界普通 UTF-8 文件。普通 `file.read` 和 `document.inspect` 不因 extra root 获得访问权：只要请求路径词法上位于根内，或请求路径的 canonical 路径位于根本身或根的 canonical 路径内，就在读取前返回 `sensitive_path_denied`。这覆盖根内符号链接指向根外、根外符号链接指向根内的双向别名；检查以当前 Step 冻结的 extra_dirs 为范围，不改变 user/project skill 根或普通外部文件读取。脚本仍走原命令审批。

`skills_version/asset/sha256/skills` 四字段全缺兼容旧快照，部分字段拒绝。wrapper 绑定 catalog、system_offset、selection_event_id；选择引用须是快照前最新合法选择。回放校验 suffix 精确偏移、元数据/正文 hash 和工具结果资格；bundle 另绑定同 Step catalog、模型 call slot 与 snapshot < response < intent < result 顺序。孤立结果、无正文资格资源和错配结果 ID 均拒绝。损坏历史正文不授予资格，可重新合法读取恢复。

state 展示最后 main 冻结结果；live catalog 与 frozen 状态分开。WebUI 的选择/清除和设置保存复用已有 RPC/CAS，按 session/epoch 丢弃迟到响应。当前不实现自动执行脚本、通用插件安装或完整跨平台支持。

## 验证

源码入口为 [ToolHost](../../src/tools/backend/host.rs)、[指令加载器](../../src/instructions.rs)、[Skills 加载器](../../src/skills.rs) 及对应 runtime 模块；命令和纵向测试映射见[开发指南](development.md#verification)。验证须覆盖路径/链接/竞态、上限与取消、写前规则展示、同版本正文/资源资格、真实 Core 与成员调用、恢复/回放/full export。实际结果见[验证基线](../02-system-specification/validation.md)。
