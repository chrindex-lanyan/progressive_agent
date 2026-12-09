<a id="top"></a>

# 接入协议：插件、业务 RPC 与客户端生命周期

2026-12-07 已取消独立入站 SSH Channel。下文保留当时的接入比较。当前操作入口为 WebUI，出站 SSH 文件及命令工具独立提供。[当前产品范围](../01-functional-requirements/todo.md#desktop-todo)

本文说明客户端如何进入 Core、请求如何转交，以及认证、连接和业务状态如何分工。业务契约依据[主需求](../02-system-specification/spec-20261031.md)；当前方法与载荷见[接口参考](../02-system-specification/requirements-reference.md#api-methods)，实现接线见[运行契约](../03-detailed-design/m1-contract.md)。

| 项目 | 现行约定 |
| --- | --- |
| 使用形态 | 个人、单用户、单 Core；可有多个界面连接 |
| 正式入口 | Linux Rust WebUI，默认 `127.0.0.1`；唯一预置 Web UI |
| 接入分责 | 插件负责监听、认证和外部协议；Core 负责客户端容量、业务规则与数据 |
| 客户端容量 | 全部接入插件共享总上限，默认 4，最小 1；按逻辑客户端计数 |
| 内部桥 | 受管理子进程通过 stdio 或[动态回环连接](managed-ingress-loopback.md)传输同一 NDJSON JSON-RPC；数据结构见[独立协议定义](../../crates/plugin-protocol/src/lib.rs) |
| 后续承载 | SSH Channel 仍为 M7/按需的低优先级能力；实际支持范围由所选插件声明 |

<a id="personal-scope"></a>

## 1. 系统边界

一个 Core 管理 Agent、工具、任务和数据。接入插件是用户选择加载的可信程序，负责自己的外部认证；Core 依据可信客户上下文执行参数校验、作用域、审批、Grant、停止、预算与幂等规则。

默认使用场景为本人主机、虚拟机或家庭局域网。多租户、企业身份平台和集群高可用沿用主需求的非目标范围。

<a id="layers"></a>

## 2. 请求经过哪些层

~~~text
浏览器/客户端
    ↓ 所选插件的外部协议与认证
接入插件（HTTP/WS；后续可扩展 SSH Channel 等）
    ↓ 受管理 stdio 或认证回环：客户登记、请求、响应、事件
Core 插件宿主 / 内部桥 / 客户端登记
    ↓ 通用业务 RPC
Runtime / 工具治理 / 团队 / KB / 持久化
~~~

| 层 | 责任 |
| --- | --- |
| 外部客户端 | 按插件协议登录，发起业务操作，展示响应与事件 |
| 接入插件 | 监听与分帧、认证、逻辑客户归组、断连报告、外部消息转换 |
| 插件宿主与内部桥 | 管理插件实例，登记客户，关联请求与响应，回收实例资源 |
| Core 业务服务 | 校验业务权限与状态，处理会话/任务/工具，提交数据和结果 |

入站 HTTP/WS、静态页面、健康路由及文件传输由插件或明确的静态服务提供。Core 的出站 Provider HTTP/HTTPS 属于模型适配，使用独立的配置与生命周期。

<a id="core-contract"></a>

## 3. 消息与请求关联

外部承载统一映射为 [JSON-RPC 2.0](https://www.jsonrpc.org/specification) 业务 envelope。业务 `method/params/result/error` 及事件语义保持一致，插件完成 HTTP、WS 或 SSH 的编码转换。

内部 stdio 每行是一个完整 JSON 值；HTTP/WS 插件先组装完整 UTF-8 JSON 消息，再转交 Core。当前帧上限 1 MiB、batch 上限 64 项，见 [独立协议定义](../../crates/plugin-protocol/src/lib.rs)。底层 read 或 frame 片段由对应承载层组装。

| 标识 | 用途与寿命 |
| --- | --- |
| 外部 JSON-RPC `id` | 关联一次客户端请求及响应 |
| 内部请求标识 | 关联桥接请求，隔离不同客户使用的相同外部 `id` |
| `ClientRef` | 宿主登记的逻辑客户身份，在当前实例生命周期内有效 |
| session/run/job/resource ID | 稳定业务身份，可在重连后查询 |
| `operation_id` | 对采用该契约的操作提供幂等身份，与业务参数摘要一起核验 |

内部控制消息与外部业务 payload 分属独立协议域。宿主从受管理通道识别插件实例，已登记客户才能转交业务；关闭或过期引用会被拒绝。业务参数中的同名身份字段只按普通输入处理。

调用方按以下规则处理结果：

- notification 没有 RPC 响应；需要确认接纳的操作使用带 `id` 请求或稳定业务身份查询。
- batch 中各请求独立处理，事务和顺序由具体业务方法约定。
- 网络中断后先查询实际状态；重试时沿用该方法规定的幂等身份。
- 分页、revision、业务错误、取消和资源引用都在 JSON 契约中表达。
- Provider headers/base URL、搜索 URL 和文件路径仍按各自领域规则校验。

具体方法以 `system.info.capabilities` 和当前 DTO 为准。`rpc.` 标准保留前缀限协议用途，方法扩展按实际功能逐项冻结。

<a id="internal-bridge"></a>

### 3.1 托管插件内部桥

stdio 和动态回环均使用 UTF-8 NDJSON；回环用独立通道承载 RPC，stdout/stderr 分开排空。Core 将 `plugin_instance` 绑定到实际受管理的启动实例。两种载体共用同一初始化契约，不做应用协议版本协商。桥接方法如下：

| 方向/方法 | params | result |
| --- | --- | --- |
| Core → plugin.initialize | plugin_instance、max_clients、core_version、opaque config | plugin_type=access、endpoint、authentication |
| 插件 → core.status | 空对象 | ready、version、protocol、max_clients、active_clients |
| 插件 → client.open | key（插件内部逻辑客户键） | client_ref |
| 插件 → client.close | client_ref | released；重复关闭为false |
| 插件 → rpc.dispatch | client_ref、request（原业务envelope/batch） | response（业务envelope/batch，notification为null） |
| Core → core.event（通知） | client_ref、event（完整业务通知） | 无 |
| Core → plugin.shutdown | 空对象 | 空对象；随后退出 |

Workbench Ready 后的业务 RPC 通过独立私有桥。托管控制通道只监督并排空协议允许的请求、通知与回应，不转发业务；非协议帧、解码错误和 EOF 按通道失败处理。

桥请求ID与外部业务ID分开。cookie、配置Token与客户key各自独立；Core的ClientRef只用于路由/计数。字段定义以[wire.rs](<../../src/wire.rs>)为准。

### 3.2 HTTP/WS 插件路由

| 入口 | 行为 |
| --- | --- |
| GET / | 内置原生正式 WebUI，无 CDN 或前端构建链 |
| GET /healthz、GET /version | 最小公开状态/版本，不含路径、凭据或客户细节 |
| POST /api/login | JSON token；验证后登记客户，设置HttpOnly、SameSite=Strict的pa_session cookie |
| POST /api/logout | 注销当前插件会话并回收Core客户引用；重复请求幂等 |
| POST /rpc | cookie认证后转交业务JSON-RPC；纯notification返回204 |
| GET /ws | 同cookie共享客户，按完整WS消息转交请求与通知 |

出现 Origin 时必须与 Host 同源。同一登录会话的 HTTP 与 WS 共享客户名额；单个 HTTP 请求或 WS 结束后，会话继续保留，退出、空闲过期或插件退出时回收。

<a id="lifecycle"></a>

## 4. 启动、断连与业务生命周期

| 时点 | Core 的动作 |
| --- | --- |
| 选择入口 | 按显式配置或入口发现规则选择必需插件；发现规则见 [README](../../readme.md) |
| 首次入口 ready 之前 | 完成必要存储恢复与对账，等待插件初始化；自动模型/工具派发保持关闭 |
| 必需插件初始化失败 | 报错，清理本次自有资源，非零退出 |
| 首次入口 ready 之后 | 按当前权限、预算和控制状态开放业务；客户端数量可以为零 |
| 运行中连接或插件退出 | 回收对应客户及接入资源；已接纳业务继续按自身控制规则结算 |
| Core 重启 | 重新登记客户、恢复业务事实，再按证据和当前准入条件决定后续动作 |

持久会话事件按 `seq` 补拉；临时流式增量以最终提交结果为准。团队和 KB 从 SQLite 状态与 revision 查询。终态、审批和任务状态必须有查询入口，推送负责及时显示。

<a id="resources"></a>

## 5. 附件与产物

Core 返回任务或资源引用及必要元数据，插件负责实际上传、下载和分块传输。引用用于定位；Core 在读取时检查业务范围、授权、TTL 与资产依赖。

HTTP 插件可绑定专用 POST 下载接口，SSH 插件可使用自己的通道。当前字段与大小限制由对应资源方法定义，后续附件能力按 [FR-HAR-07](../02-system-specification/spec-20261031.md#fr-har-07)交付。

<a id="bindings"></a>

## 6. 认证与凭据

接入插件执行外部认证，Core 根据插件传入的客户上下文执行业务规则。插件自己的登录方法与 Core 业务方法分别维护。HTTP 请求和 WS 通道可共享同一插件登录会话，具体 Cookie/Token 封装由插件定义。

配置 Token 缺失、为空或无效时，插件拒绝业务接入；接入秘密不进入 URL、应用日志、模型上下文或通用启动摘要。预置 WebUI 的自动凭据另有仅面向操作者的终端提示，见下文。具体条款见 [FR-SYS-12](../02-system-specification/spec-20261031.md#fr-sys-12)、[15](../02-system-specification/spec-20261031.md#fr-sys-15)和 [18](../02-system-specification/spec-20261031.md#fr-sys-18)。

<a id="implementation-differences"></a>

### 6.1 预置 WebUI 的自动登录凭据

[Host](../../src/host.rs) 启动托管预置 WebUI 时，通过子进程环境提供登录 token。未设置指定的环境变量时：[Unix 前台回环模式](../../readme.md#login)每次生成不落盘的 token，即使有旧文件也不用它；只有初始启动和收到 ready 时都仍在控制终端前台、三个标准流都是终端，且实际绑定仍是回环，才在父进程 stderr 独立提示 token。配置必须显式给数字回环地址，不信任主机名解析。其余模式沿用私有 `ingress-token`（Unix 权限 0600），只提示文件路径。如果启动时符合前台条件、但就绪时已失去资格或写终端失败，Host 将插件实际使用的 token 保存为回退文件，再提示路径。显式 `PA_DEBUG_UI_TOKEN` 不回显，弱值（少于 32 个可打印 ASCII 字符等）启动时拒绝；外部认证仍由插件校验。

WebUI `/api/login`（含 workbench 宿主登录）按来源 IP 限制失败次数：同一来源 60 秒窗口内最多 5 次失败，成功后清零，超限返回 429 且不校验、不回显 token。限速表满时先回收已过期记录，再优先替换最早的未锁定记录；若所有记录都仍锁定，新来源同样收到 429，`Retry-After` 按最早到期窗口计算。普通、结构化及重定向日志不应包含 token；终端记录或共享不在此保证范围内。验证时应分别检查认证分责、凭据提供方式、输出行为和限速。

<a id="webui-trusted-proxies"></a>

### 6.2 TLS 反代后的登录限速

`trusted_proxies` 默认是空列表，WebUI 只按 TCP 对端 IP 限速，不接受转发头中的来源。仅当可信 TLS 反代的共享出口需要区分客户端时，才在托管 WebUI 的 `[ingress.config]` 中配置 `trusted_proxies = ["192.0.2.10"]`（地址为示例，填写 WebUI 实际看到的代理 IP）。列表的每一项须是单个数字 IPv4 或 IPv6 地址，不接受主机名或网段；手动接入 Workbench 时可重复指定 `--trusted-proxy IP`。

仅当 TCP 对端已明确列入名单，WebUI 才读取单个 `X-Forwarded-For` 字段。从右向左跳过已受信的代理 IP，以遇到的第一个非代理 IP 作为限速键，不读更左侧的值。缺头、重复字段、查找途中遇到无效地址或未找到非代理 IP 时，仍按 TCP 对端限速。只改变失败计数与成功清零的来源，不改变 Token 校验、Origin 检查或 Cookie。

入口代理必须按实际连接重建 `X-Forwarded-For`，不能保留客户端提交的值；后续受信代理将实际对端追加到同一个字段。名单中的地址只能用于受控代理的连接，不应和其他可直连 WebUI 的客户端共用（包括同机进程共用回环地址的情况）。WebUI 本身不终止 TLS。

<a id="concurrency"></a>

## 7. 逻辑客户端容量

Core 为所有接入插件维护统一的进程内登记表。配置值为有限正整数，默认 4、最小 1；非法值须报错，无效变更保留原有效配置。

| 情况 | 计数与回收规则 |
| --- | --- |
| 同一界面的 HTTP 请求和 WS 通道 | 共享一个插件逻辑会话，占 1 个名额 |
| 同一操作者的不同客户端会话 | 分别计数，即使使用相同 Token |
| 同一客户键重复登记或重连 | 按插件定义幂等关联 |
| 新客户超过上限 | 拒绝新增客户，保留已有客户的服务 |
| 退出、断联/空闲超时 | 按插件明确的生命周期释放名额 |
| 插件退出 | Core 回收该实例名下的全部客户 |
| Core 重启 | 客户重新登记，旧引用失效 |

插件负责物理连接归组与开始/结束报告。单个 HTTP 短连接结束、单条 WS 关闭是否结束整个逻辑会话，由插件结合仍活跃连接判断。上限为 1 时，一个界面的登录、查询、HTTP/WS 和停止操作应完整可用。

内部握手、关闭与清理消息独立于外部客户名额。请求大小、队列和后台执行另有资源上限。旧 `api.max_concurrent_calls=8` 候选已被本节的逻辑客户口径取代。

<a id="webui-entry"></a>

## 8. Linux 入口与部署

正式入口是 Rust WebUI：源码位于独立 crate `plugins/webui/`，发布包位于 `plugins/webui/webui`。它是唯一预置 Web UI，未显式设置 `[ingress].command` 时只发现发布包的 `plugins/webui/webui` 或源码 target 的 `webui`；不发现或回退 debug-ui。WebUI 缺失、不可执行或首次启动失败时核心明确非零退出，不静默无界面。默认监听 `127.0.0.1`，页面保持原生 HTML/CSS/JavaScript，无前端构建链。公共部分仅限协议类型与接口契约，插件不依赖 Core crate、Core 源文件或其他插件实现。

局域网部署需显式配置 bind，并由部署层提供 TLS、防火墙与访问控制。启动状态应清楚显示插件名、实际端点、绑定范围、认证方式和客户上限；凭据输出差异见 §6.1。静态分发只包含公开页面资源，工作区、配置、数据和日志保存在私有目录。

<a id="ssh-plugin"></a>

## 9. 后续承载

SSH Channel、UDS 和管道可由插件实现，各自声明平台、依赖和认证方式。现阶段通过配置与重启切换入口，采用受管理子进程 stdio 连接 Core。

SSH Channel 接入与 M6 SSH 远程工作区工具分别验收。HTTP-over-SSH 是 HTTP 插件的部署组合；独立 SSH Channel 能力需要真实通道到业务 RPC 的转换。浏览器使用 SSH 时还需相应客户端或桥接界面。

<a id="ssh-security"></a>

### 9.1 插件信任边界

允许加载的插件按可信程序处理。进程分离用于生命周期管理，业务范围仍由 Core 的参数校验、文件权限、角色、审批、预算和幂等规则控制。三目标验收覆盖 Core 与所选接入插件的实际组合。

<a id="verification"></a>

## 10. 验收索引

| 编号 | 场景 | 验收重点 |
| --- | --- | --- |
| IN-01 | Core 启动与插件加载 | 外部业务统一经插件，必需入口失败时完成退出收尾 |
| IN-02 | 正式入口、配置与网络 | 默认回环、认证拒绝路径、凭据输出与目标条款逐项对账 |
| IN-03 | 默认 4、合法 1、非法值、超额客户 | 总量、归组和拒绝行为一致 |
| IN-04 | 重连、退出、超时、插件退出、重启 | 名额幂等回收，业务按自身生命周期处理 |
| IN-05 | 桥接与业务请求 | 相同外部 id 隔离，过期客户及伪造管理帧拒绝 |
| RPC-01 | HTTP/WS 与测试桥 | 相同业务 schema、错误与效果 |
| RPC-02 | 断线、重试、事件与资源 | 幂等身份、seq/revision、终态查询与作用域正确 |
| SSH-01 | 实际 SSH Channel 插件 | 独立通道转换与生命周期，M7/按需验证 |

IN-01～05、RPC-01 对应 M0/M1；RPC-02 随业务阶段验证，SSH-01 保持原后续阶段。具体测试入口见[开发指南](../03-detailed-design/development.md#test-map)，当前范围见[状态与待办](../01-functional-requirements/todo.md#status)。

<a id="deployment-checks"></a>

### 10.1 部署检查

- LD-01：业务统一经插件，核心业务层与外部认证分责清楚。
- LD-02：默认回环、认证失败路径、实际输出与目标凭据要求逐项对账。
- LD-03：默认 4/有效 1、超额拒绝、同界面归组、退出与重启回收。
- LD-04：RPC/事件完整转交，断线后业务状态可查、写操作按幂等规则处理。


<a id="rejected-bindings"></a>

## 附：承载选型历史

过去讨论过 Core 直接监听 UDS、匿名管道和 HTTP/WS。现行方案统一交给接入插件；历史否决仅适用于当时的 Core 选型，插件仍可选用相应承载。决策演进见 [ADR-072](../03-detailed-design/decision-records.md#adr-072) 与 [ADR-073](../03-detailed-design/decision-records.md#adr-073)。
