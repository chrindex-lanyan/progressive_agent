# 架构评审：过度防御与过度设计诊断及瘦身路线图

> 评审基线：[Wave 1 修复前审计快照](../README.md#pre-gitcode-history)（2026-11-30）｜定位锚点：**本地单操作员 / 小工作区桌面 AI Agent**｜目标：把“真护城河”与“自伤型防御 / 收益失衡的重型设计”彻底分开，避免在过度设计上继续叠补丁。

## 1. 一句话结论与量化体检

**总评**：Progressive Agent 的底层安全底子非常扎实（Linux `bwrap` 隔离、`cap-std` 防软链逃逸、凭据不落日志、WAL 崩溃可恢复），但整体已经明显滑向**“把本地单人桌面工具当成多租户零信任银行核心 + 国防级信息流控制（IFC）系统来写”**。很多防线防的不是真实攻击者，而是“自己刚写出来的代码”和“正常升级的宿主机”，并且直接制造了 [缺陷清单](../01-functional-requirements/defects.md) 里近三分之一的高优 Bug。

### 全仓量化基线（源码 `.rs/.py/.js/.mjs/.css/.html/.sh`）

| 指标 | 当前实测值 | 直观感受 |
| --- | --- | --- |
| **总代码量** | **440,316 LOC**（717 文件） | 非测试生产代码 **218,623 LOC**；测试与验证脚本 **221,693 LOC**（超 58%） |
| **核心 Rust（`src/`）** | **159,162 LOC**（226 文件） | 存储层 `src/storage/` 独占 48,266 LOC（30.3%） |
| **次级能力占比** | **KB + 授权 98,255 LOC；Team 38,756 LOC** | 两个次级模块合计吃掉全仓约 **30%（~13.1 万行）**，远超核心对话循环 |
| **最大单文件** | `src/storage/kb.rs`（12,295）、`browser_smoke_webui.py`（9,995）、`src/storage/team.rs`（9,355）、`kb.mjs`（6,373）、`src/core.rs`（6,124） | 单体巨型文件维护摩擦极高 |
| **协议与数据面** | **67 张活表 / 36 步 Schema 迁移**；**209 个客户端 RPC**（总 220）；**180 个能力标识**；**153 个字符串错误码**；**4 套带版本号的独立设置子系统** | 远超同仓同步发包的单机应用合理复杂度 |

---

## 2. 七大维度三分类诊断（留什么 / 砍什么）

| 维度 | 必须保留（真护城河） | 过度防御（自伤型偏执，优先砍/放宽） | 过度设计（体量远超产品阶段） |
| --- | --- | --- | --- |
| **1. 存储与持久化** | SQLite WAL 事务、`0700`/`0600` 权限、写后 `fsync`、尾行截断隔离（`quarantine_tail`） | 启动 `reconcile()` 仍对所有历史会话重扫 JSONL 重算 SHA-256；[索引只修不一致的会话](#startup-event-index)，[已确认日志的重复同步已省去](#startup-journal-sync)。[稳定日志分页已消除重复扫描](#live-journal-pages)，短龄代际保护保留；下载边界单列于 [DEF-CORE-03 / 06](../01-functional-requirements/defects.md#def-core-06-download) | SQLite + 外部 JSONL 双权威源逼出两阶段账本、哈希链与 4,451 行停机物理删会话“核弹钥匙仪式”；只读列表里挂不释放 1 字节空间的 90 天逻辑归档清扫（直接引爆 `DEF-CORE-01`） |
| **2. Provider 与续接** | 有界 SSE 解析、超时重试隔离、多轮工具调用透传上游 `thinking`/`encrypted_content` | [Chat 发包不再重复物化请求](#chat-request-admission)，仍校验裸 JSON 与配置；`responses/anthropic` 续接用闭世界白名单拒收任何未知字段（上游一加新字段就炸） | 仅“回传思考块”就堆出 2,600+ LOC、7 套 `reasoning-v1..v7` 契约与 4 档 `profile_version`，同时衍生 `DEF-RT-02/03/05/06` 四连 P1 |
| **3. 沙箱、预览与 SSH** | Linux `bwrap` 无网只读隔离、`cap-std` 防软链逃逸、凭据路径保护、隔离文档解析 worker | 在已有无网 `bwrap` 沙箱里还写死 Poppler `"23.12.0"` 与 LibreOffice `26.8.2.2` + 40 位 git `buildid`（[converter.rs:123-124](../../plugins/webui/src/preview/converter.rs)），且 `safe_bundle_tree` 扫 25,000 文件并拒 `.so` 软链（引爆 `DEF-TOOL-07`）；把宿主机 `PATH` 当单路径查 `..` 误杀正常命令（[backend.rs:1012-1026](../../src/tools/backend.rs#L1012-L1026)）；保护集多处重复查锁 | 自研 SFTP v3 编解码 + 将每次 SSH 读取结果哈希绑定进跨会话污点图（3,694 LOC），曾触发 `DEF-KB-01`；现已[在写入消费方审计前拒绝传递](../../tests/unit/storage/history_access.rs#L715-L730) |
| **4. 知识库与历史授权** | Workspace / Global 两级笔记 + FTS5 全文搜索 + 模型改全局知识需人工确认 | 读取其他会话正文时，在存储锁内校验已记录的来源并[遍历间接依赖](../../src/storage/history_access.rs#L491-L553)；能否用直接授权替代，取决于[间接来源的授权规则](#history-grant-decision)；配额爆表后又造有损 JSON 裁剪器 `_pa_ledger`（引爆 `DEF-KB-02`） | 48 个 Rust 模块 + 6,373 行 `kb.mjs`：把本地笔记做成了带两套多阶段合并状态机、模型二次整理、关系图谱、3 张配额表的企业级 ETL 治理引擎 |
| **5. Team 多智能体** | 从主会话派生独立上下文子任务并汇总结果，支持取消与并发限额 | 为子成员用 SQLite 重抄了一套崩溃回放与工具许可状态机（`recover_team_dispatches_inner` 单函数 550 LOC），还套三阶段投递表与独立唤醒表 | 单进程单 SQLite 锁里硬造“带租约过期、UUID lock_token、乐观锁和审计历史的分布式黑板”（16 张表、9,355 行 `storage/team.rs`），LLM 自己都常忘锁协议 |
| **6. 协议与传输面** | Core/WebUI 分进程、HTTP/WS 鉴权、登录限流、工作区选区和有界消息 | 本地 IPC 帧上限 **1 MiB**；图片和文档各有 6 个上传 RPC，但[共用分块传输与暂存实现](#attachment-upload-transport)；拥塞及滞后的 WebSocket 行为见 `DEF-UI-02` | 同版发布仍有粒状能力旗标；协商另行审查。[现行接入](#separate-process-ingress-review)的控制面、业务路由和 worker 隔离不是同一段转发，不凭跳数判冗余 |
| **7. 验证与脚本** | 存储崩溃恢复、沙箱防逃逸、核心用户旅程端到端烟测 | 审计时烟测硬编码 `len(caps) == 142`、`expected_count = 147` 与 `schema == 35`，还为 9,995 行烟测脚本写了正则反查源码的“元测试”（直接引爆 `DEF-GATE-01/02`） | `scripts/` 目录高达 3.7 万行手写标准库 Python（含 9,995 行巨型单文件烟测、23 个拆分烟测、1,504 行自研许可证审计器） |

---

## 3. 缺陷与过度防御的直接因果对照

以下 [缺陷清单](../01-functional-requirements/defects.md) 中的问题，**靠“删减或放宽过度防御”就能根治，切忌再打补丁**：

- `DEF-GATE-02`（147 vs 149 能力计数必败） → [固定能力总数和源码字面量计数断言已移除](../01-functional-requirements/defects.md#已清零的全部-p022与-p11212)。把 180 个能力收敛为约 15 个模块开关是另一项兼容性取舍，不是本次修复。
- `DEF-CORE-01`（读列表偷写归档工作区） → 立刻从读路径摘除 90 天逻辑转态清扫；可评估是否完全去掉不释放磁盘的自动转态。
- [`DEF-CORE-03`](../01-functional-requirements/defects.md#def-core-03) / [`DEF-CORE-06`](../01-functional-requirements/defects.md#def-core-06)（下载重哈希与导出重复扫描） → 已验收。普通资产、文档 Grant 与[临时包下载](../01-functional-requirements/defects.md#def-core-06-download)共用分块校验；会话导出按一次经验证的日志捕获快照，锁外读取依赖，保留发布审计与离线校验。
- `DEF-RT-02` / `03` / `05` / `06`（思考与续接四连 P1） → 统一 `auxiliary_provider_config()`、成员剥离推理配置、删除二次默认解析；[Chat 发包复验不再重复构包](#chat-request-admission)。
- `DEF-TOOL-07`（Poppler / LibreOffice 版本锁死） → 取消精确补丁号与 git `buildid` 钉死，改为最低兼容版本 + 启动探测。
- `DEF-KB-02`（`_pa_ledger` 有损裁剪破坏整理恢复） → 弃用假装业务对象的有损 JSON 投影，恢复只存最小实体 ID。
- [`DEF-UI-02`](../01-functional-requirements/defects.md#def-ui-02) / `04` / `05` / `06` → 取消 WebSocket 一刀切断连、合并重复修订号校验与读写能力拆分。

---

## 4. 三阶瘦身与简化路线图（Subtraction Roadmap）

> 铁律：任何简化都**绝不削弱** `bwrap` 隔离、`cap-std` 工作区边界、凭据不外泄、HTTP Token 鉴权与 SQLite 事务完整性。

### Tier 1：零架构风险的高 ROI 止痛减法（建议与 Wave 1/2 缺陷修复同步做）

1. **放宽外部预览版本与库链接（已落实）**：[DEF-TOOL-07](../01-functional-requirements/defects.md) 已去除默认的 Poppler / LibreOffice 精确版本与 build ID 钉死。Office bundle 的配置扫描与预览前复核共用[同目录相对共享库链接规则](development.md#office-preview-plugin)，只读断网隔离不变；[Office 真机完整验收仍待测](../01-functional-requirements/todo.md#real-acceptance-readiness)。
2. **修复 `PATH` 误杀 & 放宽无网沙箱白名单（已落实）**：不再把宿主机 `PATH` 当单路径查 `..`。经验证的 Linux Bubblewrap 工作区沙箱接受[系统 Cargo 的 `test` / `build` / `check`](../../src/tools/backend/workspace_sandbox/linux.rs#L62-L76) 不写 `--offline`，显式 `--offline` / `--locked` 仍可用；[断网启动](../../src/tools/backend/workspace_sandbox/linux.rs#L104-L122)、[只读写入审批与无隔离的人审闸门](../../src/tools/backend/host.rs#L1043-L1084)及验证脚本的离线要求不变。
3. **按证据放宽上游续接 & 删除运行时双构包自审**：已兼容 [Anthropic 的普通工具直调附注及文本起始块的空引用](provider-notes.md#anthropic-continuation)，以及 [Responses 完成帧中 `output_text.logprobs` 和 `reasoning.content` 的 `null` 占位](provider-notes.md#responses-continuation)。其余新增字段须先用协议夹具证明可安全忽略或保真透传，不放宽签名、密文、工具路由及冻结载体校验。[Chat 发包前的整包重建和深比较已移除](#chat-request-admission)，裸 JSON 拒绝边界不变。
4. **解放启动 `reconcile()` 与日志读取**：[已确认日志不再重复同步](#startup-journal-sync)，[一致的事件索引不再重写](#startup-event-index)；[会话分页复用稳定的已验证日志](#live-journal-pages)，真实代际碰撞的防护保留。
5. **计数断言已清理，RPC 使用规范名**：不再按固定能力总数判定兼容性。[PR-0 仅删除 14 个重复拼写，保留规范方法和原有行为](tier3-slimming-plan.md#pr-0-compatibility)。

<a id="chat-request-admission"></a>

**Chat 发包校验（已落实）**：OpenAI Chat Completions / DeepSeek 的[裸 JSON 发包入口](../../src/providers/chat.rs#L1376-L1416)仍在传输前检查请求。构建和验证共用[顶层设置](../../src/providers/chat.rs#L991-L1064)、[工具规则](../../src/providers/chat.rs#L1605-L1637)与[消息遍历](../../src/providers/chat.rs#L1661-L1830)；验证只借用正文和工具数据，不构造第二份请求或深比较整包。配置匹配、图像大小和格式、工具结果配对、原始推理文本及实时许可检查保留；Responses / Anthropic 的续接判断不变。

[本地发包夹具](../../tests/unit/providers/chat.rs#L1057-L1111)在改动前后均确认超过 1 MiB 的冻结请求与实际 POST 逐字节一致；[裸请求夹具](../../tests/unit/providers/chat.rs#L443-L555)确认 15 类不规范改动在连接前仍被拒绝，辅助配置匹配时仍须通过传输许可。未引入额外协议类型或持久标记。

<a id="startup-journal-sync"></a>

**已确认日志的启动同步（已落实）**：[恢复路径](../../src/storage.rs#L789-L824)仍扫描并验证日志；仅当创建已完成、现有持久回执已覆盖扫描所得的完整尾部时，不再重开写句柄或重复一次文件和三级目录同步。[只读日志重开](../../tests/unit/storage/observation.rs#L131-L157)仍可读到原事件，[缺失索引](../../tests/unit/storage/observation.rs#L88-L129)仍可重建。无回执、未完成创建或未确认完整后缀仍先同步再提交；[脏尾隔离](../../src/storage.rs#L1987-L2007)保留隔离证据和截断的写屏障。Linux 临时库实测两个已确认日志每个少一次文件和三次目录 `fsync`；未确认完整后缀的四次同步不变，脏尾的隔离证据和截断仍做实际同步。

<a id="startup-event-index"></a>

**启动事件索引（已落实）**：[启动恢复](../../src/storage.rs#L848-L902)仍逐会话校验日志和跨日志事件 ID；[索引对照](../../src/storage/journal.rs#L1657-L1758)复用这次扫描，按序号逐行匹配事件 ID 和会话归属，不增加持久标记或第二份索引。干净重开 12 条索引记录时，[禁止该表增、删、改的回归](../../tests/unit/storage/observation.rs#L186-L213)仍通过，且日志只扫一次；[缺失索引](../../tests/unit/storage/observation.rs#L88-L129)和[同数错归属、坏序号、缓存孤儿行](../../tests/unit/storage/observation.rs#L215-L283)仍可恢复。真实跨日志冲突仍在[接受冲突日志尾之前拒绝启动](../../tests/unit/storage/observation.rs#L285-L321)，非索引外键错误也仍拒绝启动。回执、标题投影和日志尾恢复仍保留。

<a id="live-journal-pages"></a>

**稳定日志分页（已落实）**：[普通和有字节窗的前向页](../../src/core.rs#L4653-L4675)共用现有的[有界日志缓存](../../src/storage/journal.rs#L549-L646)，不改各模式的返回字段、游标或上限。稳定 Linux 日志的[四次同代际 RPC](../../tests/unit/core/session_history.rs#L348-L429)从四次完整扫描降为一次；后续页复用同一次完整验证，热读直接从[已提交标题位置](../../src/storage/journal.rs#L250-L335)核对当前标题，不再逐页重折叠。文件代际或回执不匹配时不走缓存，校验过程中确认变化则拒绝；文件被截断时即使游标已到尾部也须拒绝。[标题不符](../../tests/unit/storage/journal_cache.rs#L170-L234)仍失败，读缓存不会授权增量追加。

Linux 临时文件实验中，2,000 次快速等长写有 1,999 次前后代际元数据相同，故[短龄 `ctime` 保护](../../src/storage/journal.rs#L16-L38)不是可直接删除的冗余；近期代际、不适用或超出已有缓存预算仍走完整扫描。不新增持久化、缓存副本或协议字段；恢复、回放和显式物理读取不变，下载与[延后的单条预览切卡](../01-functional-requirements/defects.md)另计。

- **预期收益**：净减 **~2,000–3,500 LOC** 生产代码（+ 3,000–5,000 测试噪音），立刻消除升级宿主机/上游 API 必挂隐患，启动与长会话读取提速 10× 以上。

### Tier 2：中等结构收敛（低～中风险，大幅压低长期维护成本）

1. **按模块收敛能力协商**（`kb`、`team`、`ssh`、预览、`workbench` 等）：180 → ~15 是设计方向，不是验收数量。先[区分配套发包与跨版本兼容](#settings-capability-compatibility)，不凭同仓发布撤掉公开能力。[设置中心单次刷新](#settings-sync-tabs)、[服务商卡片](#provider-card-render-capabilities)、[技能列表](#skills-render-capabilities)和[工作区归档面板](#workspace-lifecycle-render-capabilities)已分别在一次刷新或渲染内合并重复判断，不跨次缓存；[自动化任务列表](#automation-list-focus)也重查能力，但状态未变时保留按钮和焦点。[通用能力按钮](#generic-capability-paint)只写入发生变化的属性。[接入设置的草稿与修订](#ingress-read-source)不跨读取来源复用。
2. **附件上传：当前保留分块协议**。现有分进程路径可以传送整件编码后超过单帧的附件。[容量与取舍](#attachment-upload-transport)比较放宽帧与临时文件句柄；不下线公开 RPC，不绕过进程边界。
3. **分进程接入：现有路径保留**。[接入审查](#separate-process-ingress-review)区分默认 stdio、可选 Loopback、显式子进程命令和工作区 socket；换载体不替代浏览器鉴权或工作区隔离。
4. **跨会话历史：按已定归属拆分发现与读取**。[模型可发现同区候选](sessions.md#history-source-discovery)并[读取经核验的直接原文](sessions.md#history-text-ownership)。候选和引用不转移任何正文或产物；显式授权视图保留[原来源检查](#history-grant-decision)。
5. **合并重复基建**：原生文件与文档工具的 `Protection` 检查已共用[锁外有效快照（DEF-TOOL-10）](../01-functional-requirements/defects.md#def-tool-10)；四套设置已[共用文件读写](#settings-overlay-file-io)，各自的版本与冲突策略保留；[许可证清单替代评估：当前不替换](development.md#license-generator-assessment)；按[核心用户旅程](#browser-smoke-journeys)分步拆分浏览器烟测。

<a id="history-grant-decision"></a>

**跨会话历史：直接授权是否覆盖间接来源？** 下表针对主模型的显式授权视图，不是同区原文直读，也不是操作者在界面搜索正文。完整规则见[现行授权契约](sessions.md#history-grants)。

| 场景 | 当前行为 |
| --- | --- |
| B 读过 A 的工具文本产物，C 想读 B 的正文 | C 除了读 B 正文，还须有读 A 产物的权限。读 A 正文不能替代；撤销 A 的产物权限后，C 后续使用已读内容也受限。见[同工作区回归](../../tests/unit/storage/session_artifacts.rs#L587-L627)。 |
| 本次读取涉及其他工作区的来源 | 每个外部来源每次新内容读取都须有人工确认；只列已授权来源元数据不消耗次数。用完一次不等于撤权，也不能据此再读下一页。见[逐次读取与撤权](../../tests/unit/history_access_cross_workspace.rs#L65-L101)。 |
| 来源会话含图片 | [用户直接提交的附图](../../src/projection.rs#L174-L190)本身不禁止引用正文；[正文读取](../../src/storage/session_history.rs#L295-L319)返回文字，不授予图片字节。模型用 `root.image.read` 读取的[主根或附加根图片](../../src/history_access.rs#L121-L139)不同：若来源链含已核实的这类图片、附加根文档或远程 SSH 依赖，显式授权视图也[不能跨会话读取](../../src/storage/history_access.rs#L660-L679)。 |

**已定方向，分步验收。** 同工作区最终不要求会话间显式授权；C 读 B 只读 B 的内容，显式写入 B 的文本才有对应副本，引用本身不转移原文。若要读 A 的原文，直接读 A；跨工作区仍须有明确授权。正常主请求按目标在[同区原文与显式授权视图](sessions.md#history-text-ownership)之间选择：一处授权不影响其他同区原文，原文审计只记实际来源，不生成 Grant。[来源目录](sessions.md#history-source-discovery)只展示该 Step 冻结且仍有效的正文 Grant 和额外的同区候选 ID，不承担正文校验。显式视图维持上表的传递检查，且只接纳已冻结的会话 Grant ID；同一有效跨区 Grant 的逐次人工确认不变。

[现有显式副本入口](sessions.md#history-explicit-copy)是把文字作为接收会话的新输入发送，不是读取、复制到剪贴板或传入源 ID。[RPC 到模型工具的回归](../../tests/unit/core/session_history.rs#L1071)区分只提交引用和另行提交原文：即使两处正文字节与指纹相同，读取仍以各自的会话和事件身份为准。

[授权面板](../../plugins/webui/static/index.html#L196-L199)说明同区原文不要求授权，而较宽正文与工具产物分别授权。[混合来源回归](../../tests/unit/runtime/history_access.rs#L700)证明较宽视图可以读取默认原文不包含的历史记录，因此不能把原文直读当作退役较宽视图的证据。[浏览器回归](../../scripts/browser_smoke_webui_cross_workspace.py)独立验收跨区逐次确认、认证撤权及 Provider 发送前阻断；不改变现有显式视图、产物或会话级授权范围。

兼容旧记录时，[审计只恢复来源依赖](../../tests/unit/storage/session_artifacts.rs#L707-L735)，不恢复有效授权；同工作区显式授予的会话级正文权限[另有持久登记](../../src/storage/history_access.rs#L28-L69)。[DEF-KB-04](../01-functional-requirements/defects.md#def-kb-04) 修复的是失败读取留下依赖的问题，不改变授权范围，也不退回最终检查已消耗的跨工作区读取次数。

<a id="settings-capability-compatibility"></a>

**能力协商的发布与兼容边界（以设置页为例）**

- **默认发行包**：[打包器](../../scripts/pack_release.py#L858-L888)核对 Core 与 WebUI 各自的 Cargo 目标，一次构建；两件[装入同一发行目录](../../scripts/pack_release.py#L949-L957)。[包版本](development.md#versioning)来自可达 Git 标签或显式 RC。操作者仍可[显式指定接入命令](../02-system-specification/spec-20261031.md#fr-sys-18)，不能据包名断言运行中的两端一定配套。三个模拟打包用例核对了[原生 WebUI 随包、目标归属正确](../../scripts/test_pack_release.py#L223-L246)及[缺 WebUI 不出包](../../scripts/test_pack_release.py#L190-L195)；它们不是[实际 RC 归档验收](development.md#rc-acceptance)。
- **设置页行为**：复用[默认 Firefox 的八个实测页签](#browser-smoke-harness-tabs)，只证明该开发二进制组合直连 Core。五个前端夹具另核对：[仅 Provider、仅 Harness 或两者均无](../../plugins/webui/tests/frontend/settings-center.test.mjs#L426-L460)时只读取可用域或不发请求；[工作台未开工作区](../../plugins/webui/tests/frontend/settings-center.test.mjs#L758-L789)时可走宿主发现，但资料库仍禁用；[宿主仅有读取、工作区仅有保存与重置](../../plugins/webui/tests/frontend/settings-center.test.mjs#L908-L925)时不得拼成可写域，工作区具备整组能力时[读写都走工作区](../../plugins/webui/tests/frontend/settings-center.test.mjs#L950-L981)。这些是模拟能力组合，不是真实旧版配对。
- **系统页协议明细**：[显示内容](../../plugins/webui/static/views/harness-settings.mjs#L1063-L1075)与[刷新判断](../../plugins/webui/static/views/settings.mjs#L907-L917)共用[同一份方法列表](../../plugins/webui/static/state.mjs#L51-L61)，不扫描整份能力公告。新增未知方法或未采用的域变化时，[已展开的明细保留原节点](../../plugins/webui/tests/frontend/settings-center.test.mjs#L877-L906)；实际少一个方法时更新，不从另一域补齐。这份列表不用于授权或选择 RPC。
- **取舍**：[未公告 Harness 能力须隐藏入口](../02-system-specification/spec-20261031.md#fr-sys-19)。可合并同一作用域内语义相同的前端判断；须保留只读与可写、宿主与工作区的区别。PA 未发布，按现行构件和真实配置验收，不为假想混版添加协商或把公告当成授权。改变现行公告或退役 RPC 仍须另有使用证据。

<a id="settings-host-capability-recovery"></a>

**手动重连恢复宿主公告。** 工作台启动时，`workbench.info` 一次失败不妨碍选择工作区；但普通 worker [不提供宿主的接入设置](../../tests/workbench_worker.rs#L821-L838)，所以不能用工作区的 `system.info` 补齐。现在[工作台手动重连](../../plugins/webui/static/app.mjs#L581-L588)无论有无选区都用不带工作区的 `workbench.info` 补读：无选区仍刷新目录，已选仍重新连接通知，直连不读宿主。只有[当前登录的最新有效公告](../../plugins/webui/static/app.mjs#L347-L372)才替换宿主集合；读取失败不等于能力撤回，也不把宿主公告并入工作区。没有新增自动写入、重放或权限。[定向回归](../../plugins/webui/tests/frontend/gui.test.mjs#L166-L269)覆盖首次 HTTP 502、恢复和有效空公告，以及会话切换、请求先后和退出重登。

隔离 Firefox 用生产静态页面和回环 RPC 夹具走同一条路径：首次公告读取返回 502，已选工作区时手动重连。改前「接入插件」仍隐藏；改后恢复，打开页签只发一次不带工作区的 `workbench.ingress.settings.get`。工作区、会话和未发送草稿保留，无写请求。这不是实连 Core 或混版验证。

<a id="settings-sync-tabs"></a>

**设置中心的单次能力刷新（已收敛）**：[页签列表](../../plugins/webui/static/views/settings.mjs#L2465-L2477)在一次同步刷新内只生成一次。[入口显示、Provider／资料库清理和导航渲染](../../plugins/webui/static/views/settings.mjs#L2682-L2729)共用这份结果。接入设置与插件状态共用一个页签，却不是同一项能力：[撤销 `plugin.status` 的回归](../../plugins/webui/tests/frontend/settings-center.test.mjs#L814-L841)确认接入页仍打开、原状态被清空，即使随后恢复能力，先前请求的迟到结果也不能重新显示；显式重读才能显示新状态。页签列表不跨刷新保存，[读、保存与重置](../../plugins/webui/static/views/settings.mjs#L2731-L2757)仍按当下能力判断。

在同一 Node 前端夹具中依次切换 11 组直连和工作台公告。前后入口、活动页、页签及面板的显隐、读写按钮状态一致，关闭弹窗时的每次刷新均为零 RPC。夹具统计的能力集合查询次数在直连完整配置下由 124 降为 84，宿主与工作区能力不完整且分属两端时由 69 降为 34；这是单次刷新的查询量，不是耗时或公开方法数。本项未改公告或宿主／工作区路由，未验证真实旧版配对。

<a id="provider-card-render-capabilities"></a>

**服务商目录：展示时共用判断，操作时重查。** [非空目录](../../plugins/webui/static/views/settings.mjs#L2045-L2055)每次渲染只判断一次模型发现能力、一次托管凭据能力，供所有卡片设置按钮、输入框和提示；空目录不查。两项仍独立，凭据判断保留原读取来源及响应后备。渲染结果不用于授权：[交互回归](../../plugins/webui/tests/frontend/settings.test.mjs#L1659-L1686)中，读取响应未单独声明凭据支持时，撤销两项公告后，旧控件不能打开或开始发现，也不能把输入或清除操作记入草稿；再次渲染反映新状态。

11 组合成前端场景中，改前改后的相关控件、文案与 RPC 一致。直连 32 张卡片时，单次渲染的凭据能力集合查询从 **96 次降为 1 次**，发现能力查询从 **32 次降为 1 次**；这是内存查询，不是网络请求或耗时。276 项相关前端测试通过。隔离 Firefox 连接新构建的 WebUI 和回环 Core，实测打开一张卡片，只读目录一次，没有设置写入、模型发现、推理或探测。未改变能力公告；未验证真实旧版配对。

<a id="provider-sync-redraw"></a>

**重连与发现能力同时变化时，服务商目录只重绘一次。** [设置同步](../../plugins/webui/static/views/settings.mjs#L2657-L2719)保留原来的重连处理：未保存的草稿仍在，重新读取前不能保存或重置；若模型发现不再可用，已打开的发现弹窗仍会关闭。变化只在于跳过同一次同步中的第二次整目录替换。[回归测试](../../plugins/webui/tests/frontend/settings.test.mjs#L1634-L1657)在旧版观测到两次替换，改后为一次。八组合成前端对照中，重连时无论开启还是关闭发现能力，目录替换均从两次降为一次；只变一项仍为一次，两项不变仍为零。草稿、控件状态和提示一致，同步未发 RPC。这不是浏览器耗时测量或旧版配对验证。

<a id="workspace-lifecycle-render-capabilities"></a>

**工作区归档面板：显示时共用，操作时重查。** [一次绘制](../../plugins/webui/static/views/workspace-lifecycle.mjs#L39-L61)内，面板、按钮和筛选控件共用管理能力判断；可选合并入口和说明共用可见性判断。完整面板对四项生命周期能力的集合查询从 28 次降到 4 次，合并可用性判断从 2 次降到 1 次。这是内存查询，不是 RPC 或耗时指标。只读状态查询仍不要求管理权限；[入口显示后撤销合并能力](../../plugins/webui/tests/frontend/workspace-lifecycle.test.mjs#L159-L174)，点击不会打开合并，直接归档仍可用。

10 组合成场景的控件、文案与 RPC 前后一致；同一 Core 分别配对改前、改后 WebUI，隔离 Firefox 的[归档恢复旅程](../../scripts/browser_smoke_workspace_lifecycle.py#L100-L236)均通过 29 项检查，4 张截图同名同序同尺寸，无模型请求或探测。不改变能力公告或服务端授权，不据此推断跨版本兼容。

**设置同步不再替换未变化的工作区身份卡片。** [身份列表](../../plugins/webui/static/views/workspace-lifecycle.mjs#L62-L72)只在容器、行数组和筛选条件都未变化时保留原节点，不复用权限判断。收到新列表时，[即使条数相同也会更新路径和修订号](../../plugins/webui/tests/frontend/workspace-lifecycle.test.mjs#L342-L353)。在 80 个身份、64 个活动项的合成目录中，一次数据不变的同步从新建 64 张卡片、替换整表 1 次降为两者均 0；这是 DOM 操作数，不是耗时。17 个前后对照步骤中显示内容、管理控件状态和 RPC 一致，包括切换筛选、更换容器、通知失效、权限撤销与重连。隔离 Firefox 的归档恢复与上一基线均通过 29 项检查。

[旧工作区目录编辑器](../01-functional-requirements/defects.md#def-ui-07-unused-workspace-asset)移除后，归档面板仍在查找两个不存在的下拉控件节点。现已删除这段选项生成代码，嵌入的 JS 模块减少 830 字节。按发行模板的实际 ID 对照，单次同步对这两个节点的查找从 2 次降为 0；身份卡片、筛选结果和 RPC 不变。[回归测试](../../plugins/webui/tests/frontend/workspace-lifecycle.test.mjs#L41-L60)改为核对当前身份的 ID 和路径，以及筛选往返不重读列表，不再为不存在的控件造节点。[工作台的宿主目录浏览](../../plugins/webui/static/workbench.mjs#L484-L495)和公开设置 RPC 均保留。

<a id="automation-list-focus"></a>

**自动化任务列表：无关重绘不再打断键盘操作。** 原先在列表中按 Tab 选中按钮后，[页面重绘](../../plugins/webui/static/app.mjs#L63)会替换所有任务行，焦点随之丢失。现在[面板](../../plugins/webui/static/automations.mjs#L45-L76)每次绘制都重新判断按钮是否可用；若仍是同一批记录、四种行操作的可用状态也没变，就保留原节点。显式刷新读到新记录仍会更新，切会话仍清空旧行和草稿。[回归测试](../../plugins/webui/tests/frontend/automations.test.mjs#L60-L88)覆盖撤销查看结果能力、操作进行中和修订冲突；显示状态不代替发请求时的能力检查。

隔离 Firefox 加载实际面板和 32 条只读样本：一次普通重绘从替换 32 行变为零替换，128 个按钮均保留，Tab 选中的按钮仍有焦点。面板的能力集合查询从 140 次降至 5 次，这是内存查询，不是网络请求。对照只读取两批样本，未启动 Core 调度器、创建任务或连接 Provider；不据此判断任务是否按时执行。真实 Core 调度后如何核对同一条完成记录，见[一次性自动化刷新读回](#browser-smoke-automation-reload)。

<a id="generic-capability-paint"></a>

**通用能力按钮：每次重查声明，只写变化的属性。** [通用绘制](../../plugins/webui/static/views/dom.mjs#L6-L17)每次遍历对同一能力只查一次，不跨次缓存。它按按钮当前的禁用状态和提示更新；首次仍显式写入空提示，以免继承父节点的提示。[回归测试](../../plugins/webui/tests/frontend/capability-controls.test.mjs#L17-L51)覆盖能力原地变动、新增按钮、更换能力标记和控件被其他视图改写。专属视图仍可进一步禁用按钮，例如已结束的作业不能再等待。

隔离 Firefox 对照包含 19 个模板控件和 64 条合成作业的 128 个按钮。状态未变时，通用遍历对能力集合的查询从 147 次降为 18 次，浏览器记录的 `disabled` / `title` 属性变更从 213 条降为 0；撤销、恢复等待能力时，每次只更新对应的 64 个按钮。这里计数的是通用遍历，不是整页耗时、网络请求或授权检查。

<a id="skills-render-capabilities"></a>

**已加载技能：显示时复用，点击时重查。** [目录的刷新按钮和提示](../../plugins/webui/static/views/harness-settings.mjs#L982-L1000)共用本次渲染的目录能力判断；[非空列表](../../plugins/webui/static/views/harness-settings.mjs#L932-L969)只查一次正文能力，空列表不查。[实际读取](../../plugins/webui/static/views/harness-settings.mjs#L1001-L1042)仍分开判断两种能力，且只认当前工作区。比如正文能力撤销后，即使点击[尚未重绘的按钮](../../plugins/webui/tests/frontend/harness-settings.test.mjs#L975-L1004)，也不会发正文 RPC；目录仍可用。

10 组合成前端场景对照中，文案、按钮状态和发出的 RPC 相同。一次渲染 64 条技能时，目录能力查询从 2 次降为 1 次，正文从 128 次降为 1 次；计数的是集合查询，不是网络请求或耗时。隔离 Firefox 用临时技能目录显示了三个条目：列目录一次，显式展开项目技能才读一次正文，收起不再读取；无模型请求或探测。配套默认 Firefox 与上轮基线的 530 项检查同序，99 张截图同名同序同尺寸（未比像素）。

**正文和在途请求只属于发起时的目录快照。** 成功刷新即使读到同一个技能 ID，也会使用新的正文与忙状态；会话代际、工作区或连接变化后，旧按钮和回执不再生效。[清空](../../plugins/webui/static/views/harness-settings.mjs#L1322-L1331)会移除隐藏区域里的正文、来源和选择摘要；同一上下文的普通关闭不清空快照。

以交接基线运行同一组断言，[清空后仍有正文](../../plugins/webui/tests/frontend/harness-settings.test.mjs#L812-L818)、[四组旧成功或失败响应](../../plugins/webui/tests/frontend/harness-settings.test.mjs#L821-L858)和[从 A 切到 B 再回 A 的旧按钮](../../plugins/webui/tests/frontend/harness-settings.test.mjs#L896-L930)均失败。修后使用可控 Promise 验证旧回执不能改变新正文、状态、忙标志或替换新按钮；另验[重连后无需等待旧目录](../../plugins/webui/tests/frontend/harness-settings.test.mjs#L860-L894)，以及[目录刷新失败保留有效快照](../../plugins/webui/tests/frontend/harness-settings.test.mjs#L932-L973)，同一技能请求去重、不同技能可并发。技能定向 11 项及前端全量 1,525 项通过。此次未重跑浏览器、未验证真实旧版组合或完整的在途撤权行为；没有更改公开能力或服务端授权。

<a id="ingress-read-source"></a>

**接入设置的草稿与修订属于读取来源**。工作台可以向宿主或当前工作区读取接入设置。两端的修订号不能互换：[来源变化或失去读取能力](../../plugins/webui/static/views/harness-settings.mjs#L1493-L1503)时，清除旧表单和修订。已发出的写请求不会因此撤回，但[共用的收发检查](../../plugins/webui/static/views/harness-settings.mjs#L1578-L1594)不让迟到回复重新填表，也不自动重试。只撤销同一来源的写能力时，保留草稿。这个边界不改变公开方法、修订比较规则或重连策略。

[设置中心夹具](../../plugins/webui/tests/frontend/settings-center.test.mjs#L989-L1056)验证两种变化：保留插件状态时撤销再恢复接入读取，只有显式重读会填表；从工作区切到宿主后，重读前保存与重置均为零 RPC，重读后两次操作分别使用宿主修订 17、18。[切换工作区后迟到的保存回复](../../plugins/webui/tests/frontend/ingress.test.mjs#L295-L312)即使早于页面刷新，也不能填入新工作区。这些切换在内存夹具中验证；配套新 WebUI 的默认 Firefox 旅程另验了 530 项检查与 99 张图的顺序和尺寸，未测试真实旧版组合。

<a id="attachment-upload-transport"></a>

**附件上传：现有传输为何保留分块**

- **帧不是文件。** [单图上限 1 MiB](../../src/images.rs#L15-L18)；文档须有可用校验器，[按配置公告单份上限](../../src/tools/backend/host.rs#L493-L496)，[最高 8 MiB](../../src/tools/backend/documents.rs#L10)。8 MiB 原文的 Base64 已有 11,184,812 字节，未计 JSON。当前[两类上传各公告六个方法](../../src/core.rs#L2655-L2688)，但只有 `chunk` 传正文；浏览器[按回执偏移逐块发送](../../plugins/webui/static/upload-drafts.mjs#L145-L170)，Core [共用块校验](../../src/image_uploads.rs#L198-L225)及[按所有者核对偏移和重传内容的暂存逻辑](../../src/image_uploads.rs#L462-L486)。提高帧上限不会自动取消 48 KiB 的原始块约定，也不会替代草稿恢复和取消。
- **实测的是临时上传，不是吞吐量。** 在仅回环的 Firefox 和真实 Core/WebUI 上选择 600×500 的 RGB PNG（900,638 字节，整图 Base64 为 1,200,852 字节，已超过 1 MiB）。19 个块的偏移和已收字节均连续；最大块的 Base64 为 65,536 字节。Core 完成校验后返回的 SHA-256 与原图相同，随后显式取消。选图至取消没有提交输入或生成持久资产，模型请求和探测均为零。此项不代替[断点恢复](#browser-smoke-image-upload-reload)、文档验证或 Office 验收。
- **替代方案的门槛。** 单份 8 MiB 文档的编码量能放进 16 MiB，但直接改[共享帧常量](../../crates/plugin-protocol/src/lib.rs#L9-L12)也会放宽 [HTTP 请求体](../../plugins/webui/src/transport.rs#L1535-L1539)和 [WebSocket 消息](../../plugins/webui/src/transport.rs#L1012-L1017)；若仅改[内部进程桥](../../src/host.rs#L699-L706)，浏览器入口仍有限制。临时文件句柄则要另行保证所有者与工作区绑定、取消及异常退出后的清理。保留进程桥时，先量出往返耗时或峰值内存瓶颈，再比较最小改法；不并建第二套上传路径。若实证需要调整分进程载体，须另验受影响入口的大附件原字节完整性、工作区归属和未提交隔离，不能以本次图片实测代替。

<a id="separate-process-ingress-review"></a>

**S-4 分进程接入审查：保留现有路径，不预设简化。** WebUI 与 Core 始终不同进程。先区分三件事：启动的是单工作区还是工作区宿主、宿主和受管子进程怎么通信、真正的业务 RPC 和事件走哪条路。**默认的 `stdio` 是载体默认值，不是单工作区默认值。**

| 入口 | 现行路径与用途 | 取舍 |
| --- | --- | --- |
| Linux 普通启动（受管 `stdio`） | [Core 默认启动工作区服务](../../src/main.rs#L316-L324)，就绪后[拉起 WebUI](../../src/main.rs#L876-L895)。stdin/stdout 用于子进程初始化、关停与存活监测；`/rpc` 和 `/ws` 的业务及订阅另走[私有工作区 socket](../../plugins/webui/src/transport.rs#L1551-L1643)，Core 区分宿主方法与需路由到工作区 worker 的请求。 | 保留默认载体和现有工作区路由；停 UI 不等于停 Core。 |
| 受管 `loopback`（显式启用） | [启动 TOML](../../config/example.toml#L180-L205)选择，覆盖设置不能改载体。stdin 只给该子进程一次性引导，之后使用[经双向认证的回环连接](../04-plugin-api/managed-ingress-loopback.md#传输选择与单一接口)，stdout/stderr 独立排空。在 Workbench 中只换子进程控制载体，私有业务 socket 不变；在独立单工作区中，业务 RPC 和事件也随所选载体传送。 | 保留。隔离 stdout 污染，已有合成子进程的噪声对照；不增加公网入口，不替代浏览器认证，握手失败不回落到 stdio。 |
| 显式 `[ingress].command` | 覆盖同一个受管入口所执行的程序，仍遵守当前初始化、超时与回收契约；不是第三种载体或外部 attach。默认选择发布包内或 Cargo 邻接的正式 WebUI；在单工作区，命令覆盖不自动授予[正式 WebUI 的 operator 身份](../../src/host.rs#L346-L391)。 | 保留[显式启动契约](../02-system-specification/spec-20261031.md#fr-sys-18)；没有任意语言、任意外部插件的使用/兼容证明。 |
| Linux `--headless` / 手动 Workbench | Core 不自动启动 WebUI；[同账号可单独启动 WebUI](development.md#workbench-run)，用 `--workbench-connect` 接入已运行的私有 socket，不读受管引导、不依附受管 UI 子进程的生命周期。`--workspace-rpc` 是[该 socket 的本地命令行客户端](../../src/main.rs#L912-L974)，不是 HTTP 服务。 | 保留独立启动、关闭及重连后的原工作区和会话；共享业务路径不等于共享启动监督。 |
| `--legacy-single-workspace` / 非 Linux 源码分支 | [同版单工作区](../../src/main.rs#L316-L335)不建工作区 socket，走[独立 Core 的受管入口](../../src/main.rs#L576-L588)：所选管道或认证回环同时承载控制、业务与事件。非 Linux 的无该标志普通启动，须有显式工作区目录、已有库或生效的工作区设置，才落入此拓扑；[多工作区及本地 socket 命令](../../src/main.rs#L977-L990)和[手动 WebUI 入口](../../plugins/webui/src/transport.rs#L1541-L1548)仅限 Linux。 | 保留现有分支，不把“旧”当作混版兼容。不外推平台承诺：[当前打包只支持 Linux](development.md#targets)，x86_64 GNU/musl 有记录，arm64 只有映射。 |

**启动错误要区分拓扑。** [独立单工作区](../../src/host.rs#L142-L151)首次 ingress 启动失败会返回错误；[Linux 工作区宿主](../../src/host.rs#L289-L342)已先提供本地服务，UI 失败后会报告、按预算重试，Core 不随之退出。不能把 [FR-SYS-18 的首次 ingress 失败要求](../02-system-specification/spec-20261031.md#fr-sys-18)跨拓扑写成现行行为；本次审查不改变任一种错误语义。`--legacy-single-workspace` 的[长帮助](../../src/main.rs#L36-L40)明确该标志只选单工作区拓扑，受管 ingress 的载体仍由 [`[ingress].transport`](../../config/example.toml#L180-L190) 配置。

**本次隔离补证。** 用同一个 Linux Core 调试构件、两份全新临时目录、同一不可解析的显式 ingress 命令、默认 stdio 和 `restart_attempts = 0`。单工作区退出码为 1、无工作区 socket；Linux 普通启动报 UI 启动失败后，在私有 socket 上仍返回空的 `workbench.list`，最终正常退出并回收 socket。未启动浏览器或工作区 worker，也不把这个用例当成业务恢复测试。

**不能随载体一起移除的职责。**

- **浏览器侧**：WebUI 校验登录 token 和限速；[单工作区](../../plugins/webui/src/transport.rs#L981-L1032)与[Workbench](../../plugins/webui/src/workbench.rs#L175-L330)的 `/rpc`、`/ws` 要有效会话，按现有规则校验提供的 Origin，按登录会话回收逻辑客户端。受管引导认证和私有 socket 权限都不能替代这层。
- **工作区侧**：[Core socket](../../src/workspaces/socket.rs#L18-L98)校验私有路径与对端 UID，[WebUI 也核验端点身份](../../plugins/webui/src/workbench_bridge.rs#L46-L98)；这是同一 OS 账号的信任边界，不是多租户认证。HTTP 的 `X-PA-Workspace` 与 WS 的 `workspace_id` 是路由键，不是授权凭证。Core 仍[校验宿主/工作区方法、工作区及会话归属](../../src/workspaces.rs#L927-L1106)，允许根及路径身份也不能挪给浏览器判断。宿主以私有管道启动和[单独回收绑定其工作区的 worker](../../src/workspaces/worker.rs#L134-L196)；这不是 ingress 控制管道。
- **生命周期**：保留帧、队列和在途上限，失败关闭待决请求并回收对应客户和子进程，不能自动重放效果未知的请求。单工作区两载体[共用初始化和有界帧](../../src/host.rs#L662-L720)及 WebUI 的[请求关联机制](../../plugins/webui/src/transport.rs#L294-L407)；Workbench 的[手动入口](../../plugins/webui/src/workbench.rs#L419-L495)和[受管入口](../../plugins/webui/src/transport.rs#L1628-L1643)已经复用同一业务服务。不为同一个协议重造桥，也不把职责不同的控制、选区、worker 管道算成重复实现。

<a id="managed-loopback-retirement"></a>

**沿用的证据与简化门禁（本批未改机制，未重跑历史矩阵）。**

| 已有证据 | 能证明／不能外推 |
| --- | --- |
| [受管回环 Linux 验收](../04-plugin-api/managed-ingress-loopback.md#本轮验收与剩余边界)、[真实单工作区两载体重启夹具](../../tests/plugin_restart.rs#L815-L823) | 合成进程的日志分离、握手出错不回落、第一方子进程限时退出；分进程的同版 HTTP 重启及原有 Linux 隔离 Firefox 证据。不是非 Linux、任意第三方后代或受管 Workbench 所有业务与失败组合。 |
| [受管 stdio 控制/业务分离](../../plugins/webui/tests/workbench_host.rs#L754-L830)、[断开本地客户端后真实 worker 仍运行](../../tests/native_workspace_service.rs#L1277-L1463) | 前者按假 Core 验证控制只走 stdio、业务走 socket；后者用真实宿主和两个合成工作区验证 native 客户断开后运行继续及重开同 ID；两者不能合算为真实浏览器的 worker 故障验收。 |
| [真实手动 WebUI 接假 Core](../../plugins/webui/tests/workbench_host.rs#L368-L566)、[手动启动与重连说明](development.md#workbench-run) | 校验 HTTP/WS、作用域及事件路由，已有手动重连用法；不覆盖真实 worker 故障。该缺口由下述同版场景独立验收。 |

<a id="manual-workbench-worker-fault"></a>

**手动 Workbench 的双工作区故障隔离。** Linux [聚焦 Firefox 旅程](../../scripts/browser_smoke_workbench_worker_fault.py)用 `--worker-fault` 启动临时 `--headless` Core、单独的 `webui --workbench-connect` 和两个真实 worker。两个会话各有一条请求到达回环模型，但尚未完成。按父进程、可执行文件、临时目录和工作区 ID 核对 A 的身份后，仅通过固定的 pidfd 终止 A。A 的查询报告 worker 不可用，且普通查询不会重新启动它。B 保持原 worker 和原运行 ID；故障前由 Firefox 页面另开的、无自动重连的认证 WebSocket 收到 B 的完成帧，并与 HTTP 返回的同一条持久事件逐项相等，界面显示 B 的答复。

显式重开 A 才创建新 worker；原工作区、会话、输入和模型请求快照仍在，原运行留下 `run.interrupted`（`process_restart`），没有重新提交或发起新请求。回环模型在整条旅程只收到 A、B 各一次 POST。该场景另查无登录的 HTTP 请求被拒、缺失/未知选区和用 B 查询 A 会话被拒；[脚本负例](../../scripts/test_browser_smoke_workbench_worker_fault.py)防止把身份歧义、PID 复用或 WebSocket 重连算作通过。不据此推断异源、旧登录退出后的连接、其他载体或平台等价；未改产品机制。

**当前不选任何拆桥或入口退役。** 有实际问题才选最小改动：若涉及受管载体，用同版合成子进程分别验证单工作区与 Workbench 的启动和业务路径、日志分离、初始化拒绝/不降级、关闭回收、断线不重发，并核对显式命令和 TOML 选择不被静默忽略。若涉及工作区 socket/worker，保留上述双工作区故障场景，按改动复验浏览器缺认证、异源、错/缺选区及登出后旧连接失效。待改变的是对外或部署行为时，先明确影响范围，再用该目标的同版构件验收；不以历史混版矩阵或假想外部客户端作为改动理由。

<a id="settings-overlay-file-io"></a>

**四套设置覆盖文件的 I/O（已落实）**：Harness、Ingress、Workspace 与 Provider 共用[私有读取、字节上限、原子发布及幂等重置](../../src/settings_file.rs#L39-L110)，生产实现净减 255 行。各自仍决定 JSON 迁移、修订冲突、损坏恢复和生效时机，不强套泛型存储层；[冲突回执清理](../01-functional-requirements/defects.md#p3-def-core-07-有效清理项3-项)保持延后。
- Provider 的[修订摘要](../../src/provider_settings.rs#L483-L534)以同一次读取并验证的原始字节为准，不重读或重序列化；发布后目录同步失败仍走[持久性不确定隔离](../../src/runtime/settings.rs#L322-L343)。[Workbench 独立覆盖文件](../../src/workspaces/settings.rs#L204-L249)保留其目录句柄、锁和发布保护。
- [Provider 临时目录回归](../../tests/unit/providers/settings.rs#L318-L339)验证重命名前失败不会修改目标或留下中间文件，[旧格式回归](../../tests/unit/providers/settings.rs#L163-L200)验证内存迁移不改原文件与修订摘要。四套保存、重置、拒绝输入及 CAS 的设置回归在收敛前后均通过。

<a id="browser-smoke-journeys"></a>

**浏览器烟测按旅程拆分（进行中）**：[Search Allow](../../scripts/browser_smoke_search_allow.py) 已单独拆出。[Provider 续接设置](../../scripts/browser_smoke_provider_continuation.py#L9-L58) 现独立承载 Responses 动态工具、思考挡位更新、未加密推理回放、能力矩阵和 Anthropic Thinking 五个既有模式；主脚本从 9,869 行降至 9,569 行，默认旅程仍[复用动态工具检查](../../scripts/browser_smoke_catalog_settings.py#L278)。[默认登录与首个会话](#browser-smoke-default-entry)、[对话与模型检查器布局](#browser-smoke-conversation-layout-journey)、[会话模型与提示词设置](#browser-smoke-session-model)、[默认目录设置](#browser-smoke-catalog-settings)、[历史／用量](#browser-smoke-history-usage)、[会话侧栏分页与深链](#browser-smoke-session-history)、[会话只读回放](#browser-smoke-session-replay-receipts)、[完整与脱敏会话导出](#browser-smoke-session-export-journey)、[人工审批与未知结果恢复](#browser-smoke-approval-recovery)、[技能重选与首轮冻结](#browser-smoke-skill-selection)、[Harness 设置](#browser-smoke-harness-settings-journey)、[可选设置深测](#browser-smoke-deep-settings-diagnostics)、[Team 只读概览](#browser-smoke-team-overview-journey)、[Team 初次入队与阻塞编辑](#browser-smoke-team-queue-admission-journey)、[Team 认领与忙拒绝](#browser-smoke-team-queue-claim-journey)、[Team 正向重新入队](#browser-smoke-team-redispatch-journey)、[Team 禁止状态回退](#browser-smoke-team-status-guard-journey)、[Team 438px 只读队列](#browser-smoke-team-narrow-journey)、[个人计划只读旅程](#browser-smoke-personal-plan-journey)、[Team 共享黑板](#browser-smoke-team-blackboard-journey)、[Team 空闲停止](#browser-smoke-team-idle-stop-journey)、[Team 438px 活动区](#browser-smoke-team-narrow-activity-journey)、[Team 自动终态（成功／503）](#browser-smoke-team-auto-terminal-journey)、[Team 显式成员工具与活动](#browser-smoke-team-member-tool-journey)、[消息唤醒与接续](#browser-smoke-team-message-wake-journey)、[工作区资料库基础旅程](#browser-smoke-kb-workspace-basics-journey)、[工作区资料库首条审核](#browser-smoke-kb-workspace-first-approval-journey)、[工作区资料库保存修订](#browser-smoke-kb-workspace-saved-revision-journey)、[工作区资料库显式拒绝](#browser-smoke-kb-workspace-rejection-journey)、[工作区资料库陈旧审批](#browser-smoke-kb-workspace-stale-approval-journey)、[工作区资料库首条证据审批](#browser-smoke-kb-workspace-first-evidence-journey)、[工作区资料库同 ID 证据修改审批](#browser-smoke-kb-workspace-evidence-modification-journey)、[工作区资料库省略证据的审批](#browser-smoke-kb-workspace-evidence-omission-journey)、[工作区资料库显式清空证据的审批](#browser-smoke-kb-workspace-evidence-clear-journey)、[清空后的标题恢复](#browser-smoke-kb-workspace-title-restore-journey)、[已拒绝提案的重选](#browser-smoke-kb-workspace-rejected-reselect-journey)、[公共审核取景](#browser-smoke-kb-review-layout-journey)、[空证据取景](#browser-smoke-kb-empty-evidence-layout-journey)、[标签列表取景](#browser-smoke-kb-tagged-list-layout-journey)、[分页、过滤与搜索](#browser-smoke-kb-filtered-search-journey)、[关联关系快照与分页](#browser-smoke-kb-incidents-journey)、[修订历史与元数据审计](#browser-smoke-kb-history-audit-journey)、[关系图与候选出边审批](#browser-smoke-kb-graph-relations-journey)、[合并任务的授权与终态](#browser-smoke-kb-merge-jobs-journey)、[资料库归档、只读与恢复](#browser-smoke-kb-workspace-archive-journey)、[保守合并更新](#browser-smoke-kb-conservative-update-journey)、[双标签页撤权与重新授权](#browser-smoke-kb-peer-grants-journey)、[插件状态只读刷新](#browser-smoke-plugin-status-read)、[显式重启与重新登录](#browser-smoke-plugin-restart)、[模型发现](#browser-smoke-model-discovery-journey)、[自动化任务](#browser-smoke-automation-journey)、[后台作业](#browser-smoke-jobs-journey)、[本地会话授权](#browser-smoke-session-grants-journey)、[全局资料库客户端授权](#browser-smoke-global-grants-journey)、[手动任务与完成通知](#browser-smoke-manual-task-journey)、[条目详情的置信度快照](#browser-smoke-kb-confidence-snapshot)及[资料库显式导出](#browser-smoke-kb-export-journey)也已拆出。窄屏实测分别见[修订历史与审计](#browser-smoke-kb-history-audit-width)、[关系图、边列表与编辑器](#browser-smoke-kb-graph-layout-width)和[合并任务](#browser-smoke-kb-merge-layout-width)。其余默认旅程仍待处理；不改产品、模式优先级、隔离夹具或 [WebUI 烟测约束](webui-aesthetic-plan.md#绝不可触碰的-4-条测试--烟测契约红线)。
- 同一套 Core/WebUI 二进制在隔离回环夹具上运行真实 Firefox，拆分前后五个模式均通过：105 项检查的名称与顺序、14 张截图的名称与尺寸、39 条设置与会话思考挡位 RPC 的顺序及归一化参数和回执一致。无模型请求或 Provider 探测；脚本请求的窄窗宽度为 438，实际窄屏截图宽 500 px，不把它视为 438 或 360 CSS px 的验证。

<a id="browser-smoke-default-orchestration"></a>

**默认旅程按需加载。** [Firefox 驱动](../../scripts/browser_smoke_webui.py#L349-L356)在选中默认流程或会话快跑时才加载[默认编排](../../scripts/browser_smoke_default_journey.py#L43-L450)。同批移动会话前缀、设置与用量、Team／资料库、重启与终检；共用的工作区资料库段也由本模式进入时加载。模式顺序、夹具、能力门、回执、检查点、布局和清理没有改变。上轮拆分时，干净解释器只导入驱动，烟测相关模块由 40 个降至 11 个；这是加载边界对照，不是浏览器耗时基准。搬迁前后编排 AST（规范化注入名和开关后）相同，专项分派和相关离线回归通过；沿用已有 Firefox 证据，不新增默认、专项或深测实跑。

<a id="browser-smoke-default-wiring-boundary"></a>

**默认夹具和能力终检不再从总入口传入。** [默认编排](../../scripts/browser_smoke_default_journey.py#L394-L424)直接使用[模型发现回环夹具](../../scripts/browser_smoke_model_discovery.py#L488-L562)和[能力合同](../../scripts/browser_smoke_capabilities.py#L91-L146)。两项只随实际流程加载；独立 SSH 元数据旅程仍使用同一存储 schema 判定，不建立 SSH 连接。主驱动 737→510 行，移动的 10 项声明及发现流程语法树相同；两条编排仅改接线。冷导入、离线能力反例和实际回环 GET／拒绝推理 POST 通过。能力、Office 待测状态、诊断、布局和收口不变；复用既有 Firefox 证据。

<a id="browser-smoke-shared-clients"></a>

**烟测客户端不反向加载入口。** WebUI、工作台和跨工作区旅程共用[浏览器适配器与观察器](../../scripts/browser_smoke_browser.py)；[独立鉴权 HTTP 客户端](../../scripts/browser_smoke_api.py)不加载浏览器适配器，可由自动化等旅程直接导入。跨工作区仅在执行入口时复用 WebUI 控制器。干净解释器中，仅导入自动化旅程加载的烟测模块从 15 个降至 6 个，不再加载任一主入口；工作台从 13 个降至 7 个，不再加载 WebUI 主入口。三个定义及其 JavaScript 保持原样；保留默认旅程原有源码判据并改查现模块。验证冷导入、入口交接和离线回归，复用既有 Firefox 证据。

<a id="browser-smoke-owned-firefox-cleanup"></a>

**只清理已确认归属的 Firefox 会话。** 默认烟测与[工作台](../../scripts/browser_smoke_workbench.py#L1075-L1084)共用[会话归属检查](../../scripts/browser_smoke.py#L1195-L1226)：PID 与规范化后的配置目录都相符，才允许向服务器发送会话删除。启动失败或归属不符时只断开本地连接，不读取页面诊断。清理前取消运行总计时器并屏蔽中断信号，只有已验证会话的远程关闭另设 3 秒上限。[工作台清理](../../scripts/browser_smoke_workbench.py#L1165-L1185)也复用[逐个反序停止](../../scripts/browser_smoke.py#L1229-L1236)：一个子进程停止报错，不跳过其余进程、本地模型服务或线程的回收，且最终仍报告失败。启动参数、成功旅程及成功报告不变；[离线回归](../../scripts/test_browser_smoke_ownership.py)使用替身验证失败边界，不启动浏览器。

<a id="browser-smoke-loopback-fixture-lifecycle"></a>

**回环烟测夹具在启动失败时也收口。** [默认入口](../../scripts/browser_smoke.py#L1330-L1336)、[Workbench](../../scripts/browser_smoke_workbench.py#L962-L974)和[可选模型发现](../../scripts/browser_smoke_default_journey.py#L394-L415)在启动服务线程前接管监听；模型发现仍由原能力门控制。[夹具收口](../../scripts/browser_smoke.py#L1239-L1282)保留 50/500 ms 的轮询间隔和 2/3 秒线程等待上限，改为通知退出后再关闭监听，不进入依赖服务循环已启动的阻塞式关闭。Workbench 即使首次配置写入失败，也先释放模型闸门，再清理自有进程和监听；清理错误另行记录，不替换启动、配置或旅程首因。[离线回归](../../scripts/test_browser_smoke_fixture_server.py)覆盖真实回环请求、启动失败/迟到、等待超时和双重失败；未重跑 Firefox，不改产品、真实 Provider 或运行时配置。

<a id="browser-smoke-owned-child-startup"></a>

**输出线程启动失败不遗留烟测子进程。** [共享启动器](../../scripts/browser_smoke.py#L136-L205)在创建子进程后、启动读取线程前将其登记到外层清理清单。默认入口和 [Workbench](../../scripts/browser_smoke_workbench.py#L978-L1017)都使用这一顺序；无法启动的线程不等待，已经读取的线程仍在关闭管道前等待退出。[跨工作区消费者](../../scripts/browser_smoke_webui_cross_workspace.py#L234-L252)和来源 Core 共用清单，[局部停止](../../scripts/browser_smoke_webui_cross_workspace.py#L365-L380)成功才移除，若被总超时中断则由外层最终回收。离线回归用一次性 Python 子进程验证原进程组和管道被回收，并用替身覆盖迟到线程及消费者停止中断；不改进程参数、授权、UI 或证据判据，不重跑 Firefox。

<a id="browser-smoke-core-journey-mode"></a>

**会话主路径快跑。** `PA_SMOKE_CORE_JOURNEY=1` 从同一个 Firefox 驱动走默认流程的登录、会话首发、历史和回放、导出、停止与恢复、会话设置、审批与未知结果恢复、桌面／窄屏对话与检查器检查，完成布局后、进入设置中心前核对最终 Provider 次数、夹具和页面／RPC 错误，再退出；复用默认的本地夹具、判定、采证与退出清理。报告标为 `core-conversation`、`boundaries.full_wiring: false`，不覆盖默认后缀和可选深测。不传开关时保留原完整流程和既有深测。用法见[开发文档](development.md#firefox-smoke)。

- 用[默认审批入口验收](#browser-smoke-default-approval-entry)的同一对二进制，仅跑一次隔离快跑：退出 0、耗时 20.46 秒，143 项检查对应留存完整报告的同一前缀（全程 537 项；仅快跑的两条终态核对改在布局后），8 张图的名称、顺序和尺寸一致（全程 99 张，未比较像素）。5 次本地模拟模型请求、1 次探测，页面与清理无错误。三项定向回归和集中复核通过；未重跑默认全程或深测，未修改产品。

<a id="browser-smoke-workspace-kb-mode"></a>

**工作区资料库快跑。** `PA_SMOKE_KB_JOURNEY=1` 独立登录后调用[与默认共用的资料库旅程](../../scripts/browser_smoke_kb_journey.py#L46-L191)：从条目编辑开始，经过详情分页、历史与审计，到关系图；审核、证据和候选出边审批按[实际声明的能力](#browser-smoke-kb-capability-fixtures)执行。报告标为 `workspace-kb`，在此结束；原[默认入口](../../scripts/browser_smoke_default_journey.py#L352-L358)取得同一图谱孙节点 ID 和选条目函数后，继续合并、归档、授权等后续检查。两种快跑的互斥、隔离启动和窄屏能力相同，不改产品能力或布局。用法见[开发文档](development.md#firefox-smoke)。

- 对照留存完整报告（537 项、99 图），用同一对 Core/WebUI 只运行一次隔离资料库快跑：约 42.58 秒、退出 0、116 项检查。其中 111 项对应默认第 305–415 项；第 41–73 张截图的名称、顺序及尺寸一致，未比较像素。主页面和清理均无错误，模型尝试与探测为零；常规授权列表读取照旧，无授权写入。不把此次运行算作默认全程、深测、旧 Core 或合并、归档、授权撤销及导出的验收。

[完整可选深测联跑](#browser-smoke-deep-integration)另在当前开发配对验收；它不是单独拆出的烟测模式，也不替代其他模式的验收。

**主会话进度汇报。** `PA_SMOKE_PROGRESS=1` 从[原分派位置](../../scripts/browser_smoke_webui.py#L292-L294)进入[独立旅程](../../scripts/browser_smoke_progress.py)。旧烟测在第一条人工汇报处超时：浏览器已读到修订 1，但测试仍在查找 `h4`。现在人工、模型及重载后的标题都从原可展开卡片摘要（`plugins/webui/static/progress.mjs`，该定期进展面板已在后续版本退役）读取；正文、时间和不生成图片节点的检查保留。
- 同一对 Core/WebUI 在隔离 Firefox 中对照：仅改正三处标题定位的旧入口与迁出后的旅程均按同一顺序通过 21 项检查，包括禁用后的模型输入、长回复向下分页、向上补读和折叠释放。两次均读到修订 3，有 4 个回环模型请求、0 次探测；当时跳转到相同片段，未证明浏览器换了文档。两张截图分别为 1440×914 和 500×914，不算 438 CSS px 验收。默认旅程和产品未改。
- **进度汇报的 438 CSS px 窄图。** [窄屏取景](../../scripts/browser_smoke_progress.py#L94-L103)核对原会话与人工汇报修订 3，并要求折叠摘要的标题和时间完整可见、未被遮挡；这里显示的是上次保存的汇报，不代表重新生成。PNG 从 500×914 校正为实测 **438×611**，桌面图仍为 1440×914。对照上一轮同版基线，21 项检查同名同序通过，仍为 4 次回环模型请求、0 次探测。隔离 Firefox 的 8 个负例均未通过新检查：旧检查也会拒绝多余图片，但会放过错误宽度、旧修订、错标题、空时间、隐藏时间、模态遮挡和已展开的摘要。

<a id="browser-smoke-progress-reload"></a>

**刷新后恢复的是哪一条进度汇报？** 同版隔离 Firefox 对照中，旧旅程的 21 项检查全绿，但文档时间原点未变，导航类型仍为 `navigate`。[真实刷新](../../scripts/browser_smoke_session_controls.py#L826-L847)后才安装新的观察器；[进度检查](../../scripts/browser_smoke_progress.py#L76-L93)要求恢复原会话，从成功读取的回执匹配保存时的事件 ID，并将人工修订 3 的标题、修订号和时间与卡片核对。实测新文档的导航类型为 `reload`；读回的汇报仍为禁用状态，未再次保存或提交消息，长回复也未重新预取。
- 两版 21 项检查同名同序；截图均为 1440×914、438×611，各 4 次回环模型请求、0 次探测。保留正确卡片、只改观察到的回执副本：缺失读取、其他会话请求、读取失败、旧修订、不同保存事件、错误作者、已启用及时间不符这 8 个反例均未通过新检查；旧检查在没有读取回执时仍会通过。未改产品或默认旅程。

<a id="browser-smoke-automation-reload"></a>

**一次性自动化刷新后读回的是同一次运行。** `PA_SMOKE_AUTOMATIONS=1` 的旧旅程通过了 17 项检查，但跳转到相同会话片段时，Firefox 的文档时间原点未变。列表虽然刷新了，页面显示的完成结果仍来自旧文档，未重新读取运行记录。现在[自动化旅程](../../scripts/browser_smoke_automations.py#L150-L165)先记录已完成的运行 ID，用[真实刷新](../../scripts/browser_smoke_session_controls.py#L826-L847)恢复原会话，再点击“刷新任务”和“查看结果”。前一次读取须返回同一个已结束、没有下次执行时间的一次性任务；后一次须只返回原来那条已完成的运行，且页面显示同一运行 ID。
- 同一对 Core/WebUI 在隔离 Firefox 中，改前改后均按相同顺序通过 17 项检查。新版的导航类型为 `reload`；只读回执与页面匹配，刷新前后回环模型请求数均为 1，随后原有周期任务使整轮达到 2 次，0 次探测。在保留正确页面的情况下，8 个列表反例和 9 个运行记录反例均未通过新检查，包括回执缺失、串会话、错误任务、仍有下次执行时间、重复或不同的运行。该轮窄图实测为 500×914，不算 438 CSS px 验收。

<a id="browser-smoke-automation-card-width"></a>

**自动化周期任务卡：438 CSS px 取景。** [窄图](../../scripts/browser_smoke_automations.py#L188-L200)对准列表中唯一留下的周期任务，而不是上方同名的编辑表单。按任务 ID 核对改名后的 `periodic edited`、暂停状态、60 秒间隔和可用的“查看结果”按钮；四者都须完整落在检查器可视区内，中心未被遮挡。实测 CSS 视口与 PNG 均为 **438×611**；桌面图仍为 1440×914。不要求编辑表单或运行详情同屏。
- 复用上一轮的 500×914 原图和同版二进制：17 项检查同名同序；重载后 14 次自动化 RPC 的顺序、归一化请求和关键回执一致，整轮仍为 2 次回环模型请求、0 次探测。9 个现场反例均未通过新检查：任务 ID、标题、状态或周期错误，按钮禁用、隐藏或被遮挡，多出一行或图片。旧检查只拒绝了多出的图片。

<a id="browser-smoke-automation-journey"></a>

**自动化烟测按需加载。** 只有 `PA_SMOKE_AUTOMATIONS=1` 选中[该分支](../../scripts/browser_smoke_webui.py#L295-L297)时，主驱动才加载[自动化旅程](../../scripts/browser_smoke_automations.py)。旅程接收观察器，不再接收未使用的工作区、下载目录、Core 句柄和临时目录。回环模型夹具仍由原入口管理；[一次性任务刷新](#browser-smoke-automation-reload)与[周期任务窄图](#browser-smoke-automation-card-width)沿用原验收口径。
- 主驱动从 3,207 行减至 3,105 行；这是职责迁移，不是删除功能。复用拆分前同一对 Core/WebUI 的隔离 Firefox 报告：17 项检查同名同序，重载后的 14 次自动化 RPC 顺序、归一化参数及关键回执一致；截图仍为 1440×914 和 438×611。两轮均为 2 次回环模型请求、0 次探测。

<a id="browser-smoke-automation-delete-receipt"></a>

**已完成的一次性自动化：取消不写入，确认只接受一笔删除回执。** [专项烟测](../../scripts/browser_smoke_automations.py#L61-L125)用可信点击打开同一张任务卡的 Firefox 原生确认框，要求完整文案说明删除不会停止已入队或运行中的任务。取消后两条定义都未变且没有删除 RPC；在刷新后的文档中只接受一笔从可信确认点击开始、匹配当前会话和一次性定义修订的 HTTP 200 回执，定义已删除、禁用，修订加一；截图后报告前再核对未出现迟发重复。独立认证客户端读回原样保留的周期定义和被删除任务原来的已完成运行；网页重新读到并只显示一条对应原运行 ID 的周期补跑记录。报告保留独立读回摘要，不另存原始响应。这里测试的是已完成任务，不声称验证排队或运行中的任务行为。

同一对 Core/WebUI 的隔离 Firefox 对照：把原生弹窗显示改成「删除此自动化？运行中的任务会立即停止。」后，旧烟测接受并实际删除，仍通过 17 项；新烟测拒绝该警告且未发删除 RPC。正常保留原 17 项顺序，新增取消检查；两张图仍为 1440×914 和 438×611，2 次回环模型请求、0 次探测。7 项定向测试通过。未改产品，也未跑默认、深测、真实服务或 Office。

<a id="browser-smoke-jobs-journey"></a>

**后台作业烟测按需加载。** 只有 `PA_SMOKE_JOBS=1` 的[原分支](../../scripts/browser_smoke_webui.py#L275-L277)选中时才加载[独立作业旅程](../../scripts/browser_smoke_jobs.py#L59)，主驱动净减 199 行。原人工审批、增量读取、有界等待、取消与回收、两条持久完成通知的读回保留。旧断言只要求宽度不超过 500 px，却把窄图报告为 438 px；原图实为 500×814。[现在](../../scripts/browser_smoke_jobs.py#L158-L167)用共享助手确认 **438 CSS px**，滚动至同一运行中作业，核对增量输出标题及等待、取消控件完整可见；截图与实测视口都为 **438×611**，随后恢复桌面。
- 使用同一对 Core/WebUI 的隔离 Firefox，对照原版与改后作业专项，共 28 项同名同序；三张图名称、顺序不变，两个桌面图仍为 1440×914。每轮一次等待返回「运行中、已到期」，一次取消返回「已取消、已回收」，对应各自作业；两条终态事件均确认已回收。均为七次回环模型请求、无探测，原有错误及清理检查通过。最终同时设置 `PA_SMOKE_JOBS=1` 与 `PA_SMOKE_DEEP=1`，仍只运行作业专项。校准仅用于带 Marionette 的烟测自有临时 Firefox；未另跑默认或深测，也未验收真实服务或旧 Core。

<a id="browser-smoke-job-operator-receipts"></a>

**后台作业：可信点击后的等待与取消各对应一笔回执。** [同一个检查](../../scripts/browser_smoke_jobs.py#L27-L56)不接受点击前的请求、重复请求或错会话／作业。限时等待必须以 5000 ms 请求和成功的运行中、已到期回执配对；第二个作业的取消必须读到用户取消、已结束且已回收，不能用再次取消终态的回执代替。独立认证客户端以 `job.status` 读回相同的会话、作业和状态，终止时间与取消回执一致；落盘报告保留摘要，不额外保存这两笔只读的原始结果。

同构件隔离 Firefox 的两个对照均使旧烟测误过、新烟测明确拒绝：一是更早的真实等待已到期，压下预期的可信点击处理；二是同一已回收作业的第二次取消也返回 HTTP 200，但不再请求取消。正常 28 项同名同序，三张图名称与尺寸不变（1440×914／438×611／1440×914），仍有两条各消费一次的终态通知、7 次回环模型请求和 0 次探测。8 项定向测试通过。只改烟测，不改产品、原审批边界或能力清单；未运行默认、深测、真实服务或 Office。

<a id="browser-smoke-session-grants-journey"></a>

**本地会话授权烟测按需加载。** `PA_SMOKE_SESSION_GRANTS=1` 的[原分支](../../scripts/browser_smoke_webui.py#L301-L303)加载[双标签页旅程](../../scripts/browser_smoke_session_grants.py#L203)，主驱动净减 371 行；历史正文、工具文本产物、附加根与文档/图像权限仍按原独立作用域测试。[历史、附加根](../../scripts/browser_smoke_session_grants.py#L247-L276)和[执行权限](../../scripts/browser_smoke_session_grants.py#L354-L360)的取景原请求 438 px，实际均为 500 px；现在核对同一授权面板的实际控件、命中位置及无横向溢出，CSS 视口和 PNG 均为 **438×611**。三张桌面图及原文档/图像三张窄图尺寸不变。
- 同一对 Core/WebUI 的隔离 Firefox 前后 78 项检查、9 张图同名同序；10 次授予、9 次显式撤销的作用域、对象和成功回执一致。改后[第二个标签页](../../scripts/browser_smoke_session_grants.py#L331-L336)不发授权写入，收到与前 3 笔确认撤销的授权 ID、接收会话相符的私有事件，保留已有草稿。重登录后的三种授权和记录均为空；两轮零模型请求、零探测。最终与 `PA_SMOKE_DEEP=1` 同开仍走会话授权，不另跑深测或默认。只验证隔离 UI，不改变[历史授权待决语义](#history-grant-decision)，不覆盖跨工作区或真实服务。

<a id="browser-smoke-global-grants-journey"></a>

**全局资料库客户端授权烟测按需加载。** `PA_SMOKE_GRANTS=1` 由[原分支](../../scripts/browser_smoke_webui.py#L307-L309)加载[独立旅程](../../scripts/browser_smoke_global_grants.py#L30)，主驱动净减 96 行。使用相同 Core/WebUI 构件的隔离 Firefox，保留原 30 项顺序（归一化临时 ID），新增副页窄屏检查。授予仍是一次请求中的读、写两项，按写→读分别撤销：副页收到同 ID 的事件，撤写保留草稿，撤读清空全局内容和草稿。重登录不继承授权或记录，两轮零会话、零模型请求、零探测。
- 旧断言可能采用点击之前的列表。[现在](../../scripts/browser_smoke_global_grants.py#L9-L27)只验原生点击边界后的第一条 `grant.list`：HTTP 200、无有效授权、四条历史与两笔原授权 ID 一致；[副页证据](../../scripts/browser_smoke_global_grants.py#L102-L126)在关页前采集，观察区间只见 `grant.list`，无资料库读取或授权写入。离线执行原、新断言，五种原来误过的陈旧、错配或非当前登录保留回执现被拒绝。
- [两张窄图](../../scripts/browser_smoke_global_grants.py#L108-L119)由 500×814 改成实测 **438×611**，核对可见的最新撤读记录及仍选中全局范围的清空态，两张桌面图尺寸不变。最终与 `PA_SMOKE_DEEP=1` 同开仍走该专项，不另跑默认或深测；只验证[当前登录的客户端授权](kb-reuse.md#两级范围与-grant)，不改产品、模型授权或跨客户端规则。

**会话活动状态与减少动态效果。** `PA_SMOKE_ACTIVITY_STATUS=1` 的[活动状态旅程](../../scripts/browser_smoke_session_controls.py#L866-L917)现归入会话控制模块。用同一对二进制对照，隔离 Firefox 在归并前后均通过相同的 11 项检查。打开、关闭活动面板并切换“减少动态效果”时，三次“运行中”观察读到同一运行编号；主状态栏均无 CSS 动画。回环回复完成后才点击停止，故此处验证的是已完成运行后的会话停止状态，不是中断进行中的请求。全程一次回环模型请求，未发起探测。

**发送失败提示是否来自刚才那次发送。** `PA_SMOKE_SEND_FAILURE=1` 的[回环 401 旅程](../../scripts/browser_smoke_session_controls.py#L965-L1013)先确认选中会话没有旧提示，再点击发送。WebUI 成功提交不等于模型请求成功：[回执检查](../../scripts/browser_smoke_session_controls.py#L920-L962)核对唯一提交的输入确实进入本轮请求快照，随后模型尝试返回 401，且失败运行的终结事件引用同一次尝试。检查器保持关闭，提示不显示服务商响应正文，队列没有残留输入；报告仅保存计数、状态码和关联结论。
- 同一对二进制下，隔离 Firefox 从 9 项检查增至 11 项，保留原检查顺序，两张截图同名同尺寸；每轮只发一次回环模型请求、无探测。旧提示断言在没有提交回执时仍会通过；新检查拒绝了缺少提交、串会话、串输入、串运行、串尝试、状态码不符等 11 组回执副本。不把夹具结果当作真实服务商认证测试。

**工作区归档与恢复。** `PA_SMOKE_WORKSPACE_LIFECYCLE=1` 现在从原分支加载[独立旅程](../../scripts/browser_smoke_workspace_lifecycle.py#L100-L236)。同一对二进制下，拆分前后隔离 Firefox 的 29 项检查同名同序，4 张截图同名同序同尺寸（窄图实际宽 500 px）。取消归档未写入；确认归档、恢复的回执均对应同一工作区和目录，修订依次为 1 → 2 → 3。恢复后项目文件和资料库分类保留，原会话可回放但仍停止，附加目录未重新授权。第二个标签页无需选中会话即可看到状态变化；全程只使用临时工作区，无模型请求或探测。

**归档侧栏的两张 438 CSS px 窄图。** 先在[归档前](../../scripts/browser_smoke_workspace_lifecycle.py#L128-L137)核对“先整理资料”和“归档当前工作区”同时可见、可用、无遮挡；再在[归档后](../../scripts/browser_smoke_workspace_lifecycle.py#L182-L195)核对已选归档筛选、当前身份的原 UUID 和修订 2。两张 PNG 都从 500×914 校正为 **438×611**，与各自实测视口一致，页面和侧栏无横向溢出。用同一对二进制复用上一基线，29 项检查同名同序通过，两张桌面图仍为 1440×914；无模型请求或探测。负例故意保留 500px 视口：原无横溢断言仍通过，新检查拒绝登记第一张窄图。只校正烟测取景，未改产品布局。

**恢复后的原会话：只读回放，不等于已重建快照。** [恢复旅程](../../scripts/browser_smoke_workspace_lifecycle.py#L219-L221)复用[默认会话的回放校验](#browser-smoke-session-replay-receipts)，只接受点击后唯一一笔属于原会话的成功回执。这个会话从未发过模型请求：回放结果的请求列表和页面上的快照行都为空，页面须显示“没有请求快照，未进行逐请求比对”。回执确认未访问网络、未调用工具，项目文件修改时间不变。旧检查会接受历史回执、错会话或空结果对象；对回执、界面与夹具构造的 23 个负例现在全部被拒绝。同一对二进制的隔离 Firefox 通过 32 项检查，保留原 29 项的顺序，4 张截图同名同序同尺寸，无模型请求或探测。

<a id="browser-smoke-workspace-lifecycle-receipts"></a>

**工作区归档与恢复：同一次原生确认、回执和独立读回。** [隔离旅程](../../scripts/browser_smoke_workspace_lifecycle.py#L57-L88)使用真实按钮和各自完整的原生警告；归档、恢复都先取消，取消窗口不能有生命周期写入，独立只读客户端须仍看到原状态。在[可信点击的捕获阶段](../../scripts/browser_smoke_browser.py#L115-L146)设置请求游标，拒绝早到写入；确认后各只允许一笔成功写入，绑定同一目录和工作区、不同操作 ID、预期修订及新修订（1 → 2 → 3）。需要手工恢复，由回执和原会话的停止状态分别检查。独立 `workspace.get` 与回执一致；[不选会话的副标签页](../../scripts/browser_smoke_workspace_lifecycle.py#L197-L226)自动读回同一工作区的两次新修订，且没有写入。这里不测重启后的恢复或通知投递次数。

同一对构件的正常 Firefox 路径通过 33 项，旧 32 项保序，新增恢复取消；四张截图同名同尺寸（桌面 1440×914、窄屏 438×611）。两种实跑反例均让旧判定退出 0、新判定拒绝：一是重复发送成功的恢复操作，两笔收到相同幂等回执；二是在按下鼠标时先发出唯一恢复请求，随后真实点击并接受弹框但不再发送。后者在提前采样的版本仍通过，改为可信点击采样后明确拒绝。12 项定向测试通过；保持临时项目文件、资料、原会话只读回放和附加目录撤权的原有检查。无模型尝试或探测；不改产品、授权策略、默认旅程或 Office。

<a id="browser-smoke-workbench-scoped-reload"></a>

**多工作区工作台：两处刷新都须换成新文档。** [原浏览器旅程](../../scripts/browser_smoke_workbench.py#L765-L793)先关闭 B 标签回到 A 会话，稍后在 A 改名。旧版两次导航到相同地址都通过，但文档时间原点没变，且旧文档本就带有 `reload` 类型。两处现在共享[真实刷新与读回](../../scripts/browser_smoke_workbench.py#L406-L467)，要求时间原点变化，恢复原完整地址、工作区、唯一选中的会话和已保存标题，不能靠标题或导航类型单独判定。

每次刷新前后分别鉴权读取 A、B 各自的会话状态和完整转录。A 的两条纯文本按事件 ID、序号、原始时间和未截断正文，与转录区全部直属行逐条核对；B 可以显示在侧栏，但不能被选中或混入 A 的消息。两个窗口内输入、已完成运行和转录不变，回环模型端点无新增请求。中间允许既有的 A 改名；改名后的标题可恢复，原消息与时间标签及 B 的读回仍一致。

同一对 Core/WebUI 二进制的隔离工作台 Firefox 通过原有七段及两次新文档检查。两种实跑反例分别把第二处换回同文档导航，或在正确 A 消息旁额外加入一条受控 B 工具卡；两者均被拒绝。另有 6 项定向单测。此项不改产品或历史授权，不宣称观察了文档启动前的所有 RPC，也不替代单工作区默认、完整深测或 Office。

<a id="browser-smoke-question-reload"></a>

**结构化问答：刷新后仍是原来的两张卡。** 旧烟测再次打开带 `#session` 的当前地址，Firefox 的文档时间原点未变，26 项检查却全部通过。[问答旅程](../../scripts/browser_smoke_questions.py)现在[显式刷新并核对新文档和选中的会话 ID](../../scripts/browser_smoke_session_controls.py#L826-L847)。在同一对二进制的隔离 Firefox 对照中，新文档的时间原点改变、导航类型为 `reload`；原多选问题保留原答复 ID，另一个待答问题仍可输入。新文档中只观察到随后显式触发的一次回答和一次取消，没有重复提交或审批。两轮的 26 项检查同名同序，每轮 5 次回环模型请求、零探测；未测跨标签页或绕过缓存的强制刷新。

`PA_SMOKE_QUESTIONS=1` 仍在原分支运行，关闭时不替代默认旅程。拆出问答函数后，主脚本从 3,374 行降到 3,171 行。复用上段真刷新后的基线：拆分后 26 项检查同名同序，五个问题的终态一致，两张截图同名同尺寸；窄图实测宽 500 px，不算 438 px 验收。

<a id="browser-smoke-question-width"></a>

**待答多选卡：只改变宽度的对照。** [问答窄图](../../scripts/browser_smoke_questions.py#L55-L81)保留旧图 814 CSS px 的高度，把实际宽度从 500 校正到 **438 px**；PNG 为 **438×814**。取景时仍选中原会话，待答卡的题头、首个可用且未选的复选框及其文字完整可见，中心均无遮挡；页面、对话滚动区和卡片均无横向溢出。保留 500 px 的反例通过了旧检查，却不能登记新窄图。同一对二进制的隔离 Firefox 保留原 26 项检查的名称和顺序，5 个问题终态一致，桌面图仍为 1440×914；5 次回环模型请求、零探测。

**短屏限制：** 同宽的 438×611 视口没有通过同屏检查。对话滚动区实高约 164 px，题头顶部到首项文字底部约 205 px，无法同时完整显示；本项不将短屏记为通过，也未修改产品布局。

<a id="browser-smoke-session-history"></a>

**会话侧栏分页与深链。** `PA_SMOKE_HISTORY=1` 单独运行[历史浏览旅程](../../scripts/browser_smoke_session_history.py)，由用户界面创建 103 个临时会话，验证首屏 100 条、按服务端游标追加 3 条、搜索首屏外的标题、切换会话链接，以及取消切换后保留草稿。此旅程不测试跨会话历史授权。

**刷新后恢复首屏外的会话。** 仅回环 Firefox 对照表明，再次导航到当前片段地址时，标题和输入框可以保持正确，文档却没有更换。现在[显式刷新并核对文档时间原点改变、导航类型为 `reload`](../../scripts/browser_smoke_session_controls.py#L826-L831)，再[比较刷新前后管理面板的会话 ID 和地址片段](../../scripts/browser_smoke_session_history.py#L176-L190)。实测两次均为同一个非空 ID，首屏均有 100 行且不含它，输入框与继续加载入口仍可用。同一对二进制下，完整历史旅程与拆分基线的 124 项检查同名同序，5 张截图同名同序同尺寸，零模型请求或探测。未测试绕过 HTTP 缓存的强制刷新，未比较截图像素，未重跑默认旅程。

**加载更多使用哪一个游标。** [历史旅程](../../scripts/browser_smoke_session_history.py#L220-L237)先点击刷新列表，再点击加载更多。在隔离 Firefox 中，同一空查询的首屏返回 100 条；续页请求的 `cursor` 与该首屏的 `next_cursor` 逐字相等。末页返回 3 条、无下一游标，侧栏共 103 行，选中的仍是原会话。只在回执副本中分别换掉游标、改换查询、把末页标为仍有下一页，旧检查均误过，新检查均拒绝。此轮历史旅程通过 125 项检查，未发起模型请求或探测。

<a id="browser-smoke-history-link-cancel"></a>

**取消会话深链切换：确实关闭原生确认，草稿留在原会话。** 旧历史烟测把 `window.confirm` 替换成直接返回 `false`，只核对最终页面。[现在的取消检查](../../scripts/browser_smoke_session_history.py#L118-L155)先在当前会话实际键入提示词草稿，再经片段地址查找另一个被筛选隐藏的会话。等待 Firefox 弹出正确的提示词丢弃确认并选择取消；原会话 ID、选中行、地址、编辑器原文及未保存标记均不变。仅接受导航后的一次目标 `session.get` 成功回执；没有对目标发出 `session.state`，也没有提示词写入。这里是页面发起的原生确认，不是浏览器的 `beforeunload` 弹框。

隔离 Firefox 的历史专项通过 126 项检查（增一项草稿前置检查），保留五张截图，零模型请求或探测。另用两个临时会话恢复旧的模拟确认：实际查找目标一次，旧页面断言仍通过，但新检查因未出现原生提示而拒绝。未改变产品、默认或可选深测，也未改变历史授权。

<a id="browser-smoke-workspace-history-search"></a>

**工作区正文搜索不是模型历史授权。** `PA_SMOKE_WORKSPACE_HISTORY=1` 在[独立旅程](../../scripts/browser_smoke_session_history.py#L274-L400)中用另一个会话搜索源会话的原文。旧脚本在准备源消息时等待人工批准，实际临时文件写入已由工作区策略放行；烟测改为核对该源会话的策略回执。用同一对二进制对照校准后的原入口与新入口，隔离 Firefox 的 26 项检查同名同序。五次搜索依次命中 **1、0、1、0、1** 条：初始可见，归档后仅在包含归档的筛选中可见，删除后即使选“全部”也不可见，显式恢复后重新可见。两次读取均对应同一源事件，原文与 SHA-256 一致；读取方没有切换会话，也没有授予模型历史访问权。[间接来源授权规则](#history-grant-decision)仍待决定。每轮准备源消息使用 3 次回环模型请求，搜索与读取未增加请求或探测。拆分前后两张截图分别同尺寸，当时的窄图实际宽 500 px。

**438 CSS px 下的工作区正文搜索。** [窄图](../../scripts/browser_smoke_session_history.py#L335-L346)现在以关键词输入框为取景点。实测视口与 PNG 同为 **438×611**：“当前工作区”“活动与已归档”、关键词和“搜索正文”按钮同屏可用，中心点未被遮挡；页面、检查器和历史面板均无横向溢出。旧断言在 500 px、范围或状态错误、关键词为空、按钮禁用、弹窗遮挡六种情况下都误过，新断言均拒绝。与拆分基线相比，26 项检查同名同序，桌面图仍为 1440×914；五次搜索和两次原文读取的结果未变。本次只校正烟测取景，未改产品布局。

<a id="browser-smoke-workspace-history-original-read"></a>

**两次工作区原文读取各有新回执。** 旧烟测只对照来源会话和散列，无法排除同文的另一条事件，或点击前已经存在的回执。[现在的检查](../../scripts/browser_smoke_session_history.py#L308-L333)在可信搜索点击、原文点击前分别记下请求位置，要求各窗口恰有一条成功的历史请求。活动态和归档态按各自筛选读取，核对命中项、按钮上的事件 UUID、读取请求与完整回执；两次读取的源会话、事件 UUID、序号及独立计算的 SHA-256 必须一致。

隔离 Firefox 通过 27 项（新增归档原文回执检查）；五次搜索仍依次命中 **1、0、1、0、1** 条。两笔读取使用不同请求 ID，读回同一事件。读取方未切换会话、提交模型输入或写入授权；源消息仍只用 3 次回环模型请求，零探测。桌面和窄图分别为 1440×914 与 438×611。离线负例覆盖旧回执、同源同文不同 UUID、错筛选、截断和重复请求。仅加强两次读取的烟测断言，不更改产品或模型历史授权。

<a id="browser-smoke-cross-workspace-pre-grant-search"></a>

**旧独立双工作区：授权前的正文搜索。** [独立烟测](../../scripts/browser_smoke_webui_cross_workspace.py#L197-L281)先在 A 的临时会话保留用户原文；停 A 后，用同一临时 DataDir、另一项目目录和不同端点启动 B。工作区 ID、会话归属和日志边界由独立的只读 Core 请求取得，不从搜索页反推。A 与 B 搜索同一用户正文关键词；A 的可信搜索和原文按钮各发出一个新请求，命中、所点事件与完整原文回执对应 A 的同一日志事件，序号、54 个 UTF-8 字节及 SHA-256 相符。在任何模型 Grant 写入前，[B 的门禁](../../scripts/browser_smoke_webui_cross_workspace.py#L153-L194)只收这次可信点击之后的新完整空页：仅扫描 B 自己的会话和日志边界，暂无续页，原文正文、引用、状态和读取按钮均空置或隐藏。两区搜索和原文读取没有新增模型、探测或授权写调用。

同一 Core/WebUI 配对的隔离 Firefox 通过 50 项；既有 Grant 后段 33 项同名同序，两张图仍为 1440×914 与 500×914（不算 438 CSS px 验收），全程仍只有 14 次回环模型请求、零探测。另让真实的 B 完整空页在点击前到达，再取消可信点击的默认动作：旧的“任一空回执”判定会通过，新门禁拒绝。8 项定向单测覆盖提前、重复、错范围、部分页、额外读取和残留正文等。这只验收现有用户搜索和 A 原文；不证明跨区直接原文拒绝，不改变后段 Grant 或[待决授权规则](#history-grant-decision)，未运行默认或深测。

<a id="browser-smoke-skill-selection"></a>

**技能重选与首轮冻结（H-02 子项）**。开启 `PA_SMOKE_SKILLS=1` 时，隔离 Firefox 在同一临时会话中依次发送四条技能命令：[拒绝歧义名称、选择项目来源、清除、再选同一项目](../../scripts/browser_smoke_skill_selection.py#L64-L106)。选择阶段不提交模型输入。随后的首条普通消息只提交一次；临时工作区的文件改写由现有策略放行，三次本地模型请求完成，未出现人工审批。旧脚本恰在等待这个不存在的批准按钮时超时。

[冻结断言](../../scripts/browser_smoke_skill_selection.py#L117-L137)要求快照引用**最后一次重选的事件**，不是首次选择、清除或快照自身的 ID。三个同名技能中，冻结正文只含项目版本 V1，散列与正文一致。临时项目清单改为 V2 后，实时目录显示新描述；再次读取的整份冻结快照保持不变。

[完整技能旅程](../../scripts/browser_smoke_skill_selection.py#L141-L261)现与选择、冻结检查同处一处；主驱动保留临时夹具设置和模式分派。[入口测试](../../scripts/test_browser_smoke_webui.py#L369-L390)直接调用分派：未设置或设为 `0` 走默认旅程，只有 `1` 进入技能旅程。归并后用同一对二进制复验，31 项检查同名同序，3 张截图同名同序同尺寸，模型夹具仍收到 3 次请求、零探测。未重跑完整默认旅程。

首轮冻结不证明设置面板只读；[首次打开与缓存重开](#browser-smoke-skill-panel-reads)单独验收。

<a id="browser-smoke-skill-panel-reads"></a>

**技能设置：首次打开与缓存重开（H-02 子项）**。旧烟测把整页的请求都算到设置面板，误计了此前四次技能命令和一次普通提交。现在[每次打开前记录请求位置](../../scripts/browser_smoke_harness_settings.py#L284-L304)，并[逐次核对实际发出的请求](../../scripts/browser_smoke_harness_settings.py#L307-L328)。隔离 Firefox 首次展开时，除两次设置读取外，恰有一次当前会话的 `session.skills` 成功回执，选择事件与前一步重选一致。普通关闭后在同一会话重开，显示相同的三个条目和项目技能的 V2 描述，没有再次请求技能目录。页面后台的会话轮询单独计数。两次都未读正文、提交工作或保存设置，也没有新增模型请求、探测或临时脚本标记。[显式点开正文的检查](#skills-render-capabilities)仍使用既有实证。

<a id="browser-smoke-skill-narrow-frames"></a>

**技能模式的两张 438 px 窄图（H-02 子项，已验收）**。上次烟测向 Firefox 请求 438 px 外窗，实际两张 PNG 都是 500×814。使用同一对 Core/WebUI 二进制，[在同一次窄屏会话中逐张取景](../../scripts/browser_smoke_harness_settings.py#L331-L354)：先在模型检查器中核对配置来源 `session.state.configuration`，再在缓存重开的技能设置中核对禁用项 `extra.team:hidden`。[每张截图](../../scripts/browser_smoke_viewport.py#L44-L62)都要求目标完整位于视口和自身滚动容器内、中心无遮挡、页面及容器无横向溢出，且 PNG 原始宽高与该帧实测值相符。

隔离 Firefox 的技能专用模式通过：两张窄图均为 **438×611**，恢复后的桌面图为 **1440×914**。配置来源所在区域可用宽与滚动宽均为 397 px；重开时只有后台状态读取，没有技能目录请求。三次模型请求均由本地夹具处理，探测为零。未改产品布局；本项不覆盖其他分辨率、旧版 Core 或真实 Provider。

<a id="browser-smoke-conversation-layout-journey"></a>

**对话与模型检查器布局（已拆出并校正窄屏取景）**：[主流程](../../scripts/browser_smoke_webui.py#L3121-L3129)在五次合成请求和一次探测结束后、默认设置之前进入[布局旅程](../../scripts/browser_smoke_conversation_layout.py#L6-L12)。旧 Firefox 收到 420×900 的外窗请求，两张窄图却都是 500×814。现在主对话和打开模型检查器的画面各自等待实际 CSS 宽度为 420，再用[同次实测宽高核对 PNG](../../scripts/browser_smoke_browser.py#L315-L323)；保留原有对话跟底，尺寸不符不登记，结束或失败均恢复桌面窗口。[回归测试](../../scripts/test_browser_smoke_webui.py#L738-L785)覆盖原生与受限窗口、两次独立测量、尺寸不符和异常还原。
- 同一对 Core/WebUI 二进制、仅回环的默认 Firefox：两张窄图的 CSS 视口与 PNG 均为 **420×611**。正文宽 383 px，按可用空间居中；页脚可用宽与滚动宽均为 392 px，六项指标均位于发送按钮旁，没有横向溢出。桌面两图仍为 1440×914，正文宽 752 px。[共同留白与阅读宽度](#browser-smoke-horizontal-spacing)、[页脚指标](#browser-smoke-composer-pulse)、模型控件可读和齿轮不遮挡字段的检查均保留。
- 对照前次报告，525 项检查同序通过，99 张图同名同序，只有这两张尺寸改变（未比像素）；当时设置中心的窄图仍是 500×814，见[后续独立校正](#browser-smoke-settings-layout-width)。全程 16 次合成模型请求（含一次预期 503）、两次探测，零页面或清理错误；未改产品布局，未连接真实 Provider。

<a id="browser-smoke-session-model"></a>

**默认会话模型与提示词设置**：[设置旅程](../../scripts/browser_smoke_session_model.py#L164-L216)在[会话恢复后、再次回放前](../../scripts/browser_smoke_default_journey.py#L96-L103)执行。原有四次重连分别核对覆盖草稿、已保存的覆盖正文、追加草稿、已保存的追加正文，当时的清除只验证了即时回执与界面。

[清除后第五次重连](../../scripts/browser_smoke_session_model.py#L50-L161)从同一会话已保存的追加修订出发。一次真实点击只发出一笔显式 `prompt:null`，回执是同一操作的新修订。只有在真实重连显示「已连接」后发起的 `session.state` 才算读回。响应须匹配清除修订、显式 `null`、清除后的模式及原继承来源，会话仍停止且无活动运行；编辑器显示空白和继承。旧请求的迟到响应和写回执本身都不算读回。[反例](../../scripts/test_browser_smoke_session_model.py#L37-L87)涵盖重复写、旧回执、错误会话、空字符串、旧来源和仍在运行。

隔离默认 Firefox 实测只发一笔清除，追加修订 6，回执和重连读回均为修订 7，来源为内置提示。536 项检查通过；除替换清除断言外，和上次 534 项的顺序一致，99 张截图文件名不变。设置阶段合成 POST 保持 3 次，显式探测才把 GET 从 0 增至 1。此旅程仍只重存 Legacy 默认模型，不证明切换模型、重启 Core 后读回或真实推理。

原窄图请求 420px，实际为 500×814。[追加编辑器取景](../../scripts/browser_smoke_session_model.py#L24-L47)现在检查追加模式和原文，将控件滚入检查器，按实测视口核对 PNG。隔离 Firefox 中两者均为 **420×611**，模式选择和编辑器完整可见；[错误尺寸回归](../../scripts/test_browser_smoke_webui.py#L1161-L1183)验证失败不登记窄图并恢复桌面。与上轮同二进制对照：530 项检查同序通过，99 张图同名同序，仅此图尺寸改变（未比像素）。设置阶段合成 POST 保持 3 次，只有显式探测使 GET 从 0 变为 1。

<a id="browser-smoke-catalog-settings"></a>

**默认目录设置旅程（已拆出）**：[调用点](../../scripts/browser_smoke_webui.py#L2659-L2661)仍在历史／用量之前。[目录旅程](../../scripts/browser_smoke_catalog_settings.py#L59-L331)保留草稿、丢弃、保存后重读、重置、动态工具和 Ingress 独立只读检查。Provider 三项设置能力只决定是否进入目录，不决定其他设置是否可用；原先从目录返回的能力快照现由[共享入口](#browser-smoke-settings-entry)读取。
- 无可选开关的隔离回环 Firefox，使用同一 Core/WebUI 二进制，拆分前后均完整通过 519 项（含目录 45 项），检查名称和顺序一致。只读留存的 14 条目录 RPC（Provider 七次读取、三次保存和两次重置；Ingress 两次读取、零写入）的顺序、归一化参数和回执一致。99 张截图的顺序、名称和尺寸一致；设置窄窗截图实测 500×814，不把请求的 420 px 当作实测宽度。目录结束处累计仍为五次合成模型 POST、一次探测 GET，目录操作没有新增；完整默认仍为 16 次合成尝试（含恰一次预期 503）、两次探测，零额外拒绝、流、页面或清理错误。52 项聚焦单测通过；深测和旧 Core 兼容性未在本切片验证。

<a id="browser-smoke-settings-entry"></a>

**默认直连设置入口（已修复）**：[能力路由](../../scripts/browser_smoke_catalog_settings.py#L12-L56)在打开对话框前，从当前连接成功的 `system.info` 读取能力；缺失或格式错误会报错，而不是当作空公告。没有可用设置域才要求共享入口隐藏并禁用。只有一个页签时检查选中且面板可见，不点击隐藏的导航；多页签时只切换已公告的页并等待关联面板可见。[Harness](../../scripts/browser_smoke_webui.py#L2742-L2747)使用同一快照，不依赖目录是否执行；后段在[可能重启换端点后](../../scripts/browser_smoke_webui.py#L3414-L3415)重新读取当前连接公告。
- [入口路由单测](../../scripts/test_browser_smoke_webui.py#L563-L624)覆盖九组能力以及损坏或缺失的公告。隔离 Firefox 另用当前开发组合，仅缩减页面收到的公告，实测仅 Harness、仅插件状态、仅资料库、仅归档和无设置域。仅 Harness 时读到 `harness.settings.get`；仅状态时读到 `plugin.status`，未出现接入设置读写。五组均无 Provider 目录读写、模型请求或探测；此处只验设置入口，不是旧 Core、Workbench 或缺能力的整轮兼容性测试。
- 未改产品、协议或运行模式。与上轮同一二进制的默认隔离 Firefox 报告相比，523 项检查同序通过，99 张截图名称、顺序和尺寸一致（未比像素），仍为八个设置页签、一次 Harness 保存和一次恢复。夹具记录 16 次合成模型请求（含一次预期 503）和 2 次探测，无页面或清理错误。

<a id="browser-smoke-settings-layout-width"></a>

**设置中心入口与页签的 420px 取景（已校正）**：[设置布局](../../scripts/browser_smoke_settings_layout.py#L14-L112)与对话共用[逐帧取景助手](../../scripts/browser_smoke_viewport.py#L8-L34)。设置中心打开时拍一张，随后按能力切换页签取图；不为第一张强行选择 Provider。每张窄图须满足弹窗在视口内、选中页签所关联的面板与正文可视区相交，且 PNG 宽高等于本次实测 CSS 视口。尺寸不符不登记，异常也恢复桌面；不据此推断长表单每个字段均可见。
- 同一对 Core/WebUI 二进制、仅回环的默认 Firefox 中，第 14–18 张图由 **500×814** 校正为 **420×611**。打开时保留的是接入页，随后四张分别为 Provider、运行时、资料库、接入。原 525 项检查同序通过，新增五项画面检查，共 530 项；99 张截图同名同序，另 94 张尺寸不变（未比像素）。仍为 16 次合成模型请求（含一次预期 503）、两次探测，无页面或清理错误。
- 用同一开发组合裁剪设置能力另验三种入口：仅插件状态、仅归档各拍两张 420×611，对应单页被选中、页签栏隐藏；无设置能力时不打开对话框、不拍图。三组均无模型请求或探测。此处不验旧 Core、Workbench；这些截图也不能证明[关闭设置后的菜单位置](#browser-smoke-settings-menu-width)。

<a id="browser-smoke-settings-menu-width"></a>

**关闭设置后，菜单按钮不遮挡输入区**：旧脚本拍完 420×611 的弹窗后又设置一次外窗宽度，Firefox 实际在 **500×814** 通过了菜单检查。[关窗后的菜单检查](../../scripts/browser_smoke_settings_layout.py#L19-L33)现在在关闭弹窗后复用同一个实测 420px 视口，不再重复调整窗口或固定等待。菜单按钮、输入表单和文本框须在视口内，按钮和文本框中心均能命中对应控件，菜单与表单不重叠，才记录 `settings_menu_viewport`。

仅运行设置布局段的隔离 Firefox：改前、改后均为 35 项同序检查，10 张 PNG 同名同序同尺寸；改后菜单实测 **420×611**。同一布局函数接收空页签时，不开弹窗、不截图，仍测得 420×611。保留 500px 宽，或在正确宽度把菜单移到输入区，两种反例都失败且不写成功尺寸，退出后均恢复桌面。15 项相关单测通过；未进入 Provider 目录操作，未发模型请求或探测，不据此验收整条默认旅程或旧 Core。

**布局脚本归属（task-127）**：[默认对话框](../../scripts/browser_smoke_settings_layout.py#L14-L112)和[表单对齐专测](#browser-smoke-form-alignment-width)现共用一个模块，但仍是两个独立入口。[默认入口](../../scripts/browser_smoke_catalog_settings.py#L40-L56)按能力选择页签并决定是否继续目录业务；[专测入口](../../scripts/browser_smoke_webui.py#L228-L229)只在显式开启时传入原观察器。三个函数体（含 JS）和运行依赖对照迁移前一致，19 项聚焦单测通过。

同一对二进制的隔离 Firefox 中，表单段 10 项同序通过，五档几何与两张 PNG 的名称、尺寸不变。试验性地从表单末页直接接默认段时，首个 Provider 页的滚动复位断言未通过；不把这次串联记作成功。按原前置条件从新会话只运行默认布局段，35 项检查和 10 张 PNG 的名称、顺序、尺寸与上轮一致，关窗后菜单仍为 420×611。未比像素，未进入目录写操作；两次均无模型请求或探测，未重跑整条默认旅程。

<a id="browser-smoke-settings-tab-scroll"></a>

**重选页签不等于切页（task-128）**：[产品的页签选择逻辑](../../plugins/webui/static/views/settings.mjs#L2604-L2612)对当前页直接返回，只有实际切页才让正文回到顶部。[布局烟测](../../scripts/browser_smoke_settings_layout.py#L72-L97)现在在点击前读取选中状态和实际滚动位置：重选必须保留原值，切换必须为零，不主动调整页面。上轮失败的串联路径用同一对二进制复验：Provider 重选为 **630→630px**，随后切到运行参数为 **630→0px**；其余六次切换后也均为零。42 项检查通过，仅重选项改名；12 张 PNG 名称、顺序、尺寸与两个原布局段一致（未比像素）。离线回放实测断言时，同页意外归零和切页残留偏移均被拒绝。未进入目录写操作，无模型请求或探测；不据此验收完整默认旅程。

<a id="browser-smoke-model-discovery-entry"></a>

**默认模型发现入口（已修复）**：[发现旅程](../../scripts/browser_smoke_default_journey.py#L394-L404)从当前连接读取能力。缺少 `provider.models.discover` 或缺少完整的直连 Provider 设置页时，[入口判断](../../scripts/browser_smoke_catalog_settings.py#L430-L457)分别记录原因，不创建发现夹具；其他设置页可见不能代替 Provider 页。条件满足后，找不到入口或目录卡片会让检查失败，不记作跳过。
- [路由回归](../../scripts/test_browser_smoke_webui.py#L659-L698)及隔离 Firefox 的七组入口验证覆盖了两类旧误判：公告发现但只有 Harness 设置；公告发现但 Provider 设置能力不全、只有 Ingress 页。四组跳过均没有触发 Provider 目录或发现调用。三组可进入场景分别验证只有 Provider 时不点隐藏导航、从 Ingress 关闭后重开、以及对话框仍停在 Ingress 时直接切页。七组均无模型请求或探测；这是当前开发组合的公告裁剪，不是旧 Core 或 Workbench 全程兼容性验证。
- 同一对 Core/WebUI 二进制的默认 Firefox 流程在重启并重新登录后通过。对照上轮，523 项检查同序、99 张截图同名同序同尺寸；发现报告仍是 5 次显式 RPC、草稿目标 4 次回环管理 GET、已保存目标另 1 次 GET，零推理 POST、零自动保存，目录与凭据文件未变。全程没有页面或清理错误。

<a id="browser-smoke-model-discovery-journey"></a>

**默认模型发现旅程（已拆出）**：[主流程](../../scripts/browser_smoke_default_journey.py#L392-L415)在重启后重读能力，只有[入口检查](#browser-smoke-model-discovery-entry)通过才启动临时回环服务，并在旅程退出时回收。[发现旅程](../../scripts/browser_smoke_model_discovery.py#L17-L476)分别验证已保存目标和一次性草稿凭据：候选须显式加入草稿，不触发保存；空结果、管理端错误和取消后迟到的结果仍分别检查。只有已保存目标实测的管理 GET 增量计入共享探测数。
- 同一对 Core/WebUI 二进制、仅回环的 Firefox 默认流程：拆分前后 525 项检查同序通过，99 张截图同名、同序、同尺寸（未比像素）；[候选窄图](#browser-smoke-model-discovery-width)仍为 438×611，桌面图为 1440×914。5 次显式发现 RPC 产生 1 次已保存目标 GET 和 4 次草稿 GET；零推理、零自动保存，目录和凭据文件未变。
- 单独运行[发现压力分支](../../scripts/browser_smoke_model_discovery.py#L322-L390)：七个慢页耗时 35.2 秒；另一次接近容量上限的合成响应为 1,012,466 字节，返回 736 个候选，报告为 981,910 字节，标明已截断，未超过 960 KiB。整段共 7 次显式 RPC、1 次已保存目标 GET 和 12 次草稿 GET，零推理。该结果验证发现调用的时间和容量边界，不验证大量候选的窄屏布局或真实 Provider。

<a id="browser-smoke-model-discovery-width"></a>

**模型发现候选的 438px 取景（已校正）**：上轮默认报告把请求的外窗宽度当作 438px 覆盖，但发现窄图实际是 500×814。[候选布局检查](../../scripts/browser_smoke_model_discovery.py#L199-L209)现在对准含长模型名的真实候选行，验证两条候选没有横向溢出、长行完整可见且未被遮挡。[共享取景助手](../../scripts/browser_smoke_kb_layout.py#L6-L18)使用同一次 CSS 视口宽高核对 PNG，独立弹窗不滚动背后的资料库页签；[回归测试](../../scripts/test_browser_smoke_webui.py#L50-L94)覆盖尺寸不符时不登记截图、失败时恢复桌面。
- 同一对二进制、仅回环的默认 Firefox 实测视口与新图均为 **438×611**，两条候选可见，长模型名完整换行。523 项检查同序通过，99 张截图同名同序，仅此图尺寸变化；桌面发现图仍为 1440×914（未要求像素一致）。发现仍为 5 次显式 RPC，零推理 POST、零自动保存；未启用发现压力模式，不据此推断大批候选的窄屏布局。

<a id="browser-smoke-kb-confidence-snapshot"></a>

**条目详情的置信度快照（已拆出）**：打开条目时，时间线应来自这次 `kb.item.get` 返回的修订，不应自动读取[分页历史](#browser-smoke-kb-history-audit-journey)。旧烟测会匹配点击前的同名回执，且只统计 `kb.revision.list`。[详情快照检查](../../scripts/browser_smoke_kb_history_audit.py#L454-L515)从点击时开始观察，核对本次请求、响应的工作区和条目 ID，再用返回的修订与界面逐行比对；本段出现任何 `kb.revision.*` 请求都不能通过。
- 隔离 Firefox 中，同一条目此前已有 9 次详情回执；本次新回执的 14 条修订与界面逐行吻合，未发起历史读取。与上轮相比，524 项检查同序通过，99 张截图同名同序同尺寸。32 组合成输入另验证了旧回执、错误 ID 或作用域不能冒充新详情，额外历史请求也不能漏报。这里只验默认详情快照，不代表完整历史或旧 Core 兼容性。
- **窄屏取景**：[置信度截图](../../scripts/browser_smoke_kb_history_audit.py#L516-L522)对准本次详情回执中最早的有效修订行，沿用共享助手核对实际视口与 PNG 尺寸。隔离 Firefox 原先请求 438px 却拍成 500×814；现为 **438×611**，首行完整可见，进入导出前已恢复桌面 1440×914。原 524 项检查同序保留，只新增修订行可见性检查；99 张截图同名同序，仅这张尺寸改变。

<a id="browser-smoke-kb-export-journey"></a>

**工作区资料库显式导出（已拆出）**：[导出旅程](../../scripts/browser_smoke_kb_export.py#L46)从读取导出选项开始，到下载核验、第二次显式导出并恢复桌面为止。主脚本净减 153 行；能力判断、[前置置信度快照检查](#browser-smoke-kb-confidence-snapshot)、[调用及缺能力时的跳过](../../scripts/browser_smoke_default_journey.py#L385-L391)仍在插件重启之前。
- 同一对二进制、仅回环的默认 Firefox 对照中，523 项检查同序通过，99 张截图同名、同序、同尺寸。用确认替身模拟的取消未发起导出；两次模拟确认生成不同的操作 ID 和导出 ID，均到达 `ready`。第一份下载与本次服务端临时 ZIP（`0600`）的字节和 SHA-256 一致，清单内七类 JSONL 的条数与摘要均吻合。拆分时的导出窄图实测为 500×814，而非请求的 438px。
- **导出就绪后的窄屏取景（已校正）**：[下载按钮检查](../../scripts/browser_smoke_kb_export.py#L176-L181)现在以实际 CSS 视口取景：按钮启用、完整可见，中心未被遮挡。默认 Firefox 中视口和 PNG 均为 **438×611**，随后恢复桌面 1440×914。原 523 项检查同序保留，新增这一项；99 张截图仍同名同序，仅导出窄图尺寸变化。该次取景不触发下载；两次导出均就绪，只下载第一份且一次取完。多页见[后续下载核验](#browser-smoke-kb-export-download-receipt)；不作完整备份验收。

<a id="browser-smoke-kb-export-native-confirm"></a>

**敏感归档导出：等待真实原生警告才允许确认。** 旧导出烟测用固定返回值替代弹框。[导出动作](../../scripts/browser_smoke_kb_export.py#L12-L17)只在真实点击导出按钮时[启用原生确认](../../scripts/browser_smoke_browser.py#L201-L229)，要求警告确实说明是当前工作区的敏感原文、临时归档且不是完整备份；[不匹配的弹框会取消而非接受](../../scripts/browser_smoke_browser.py#L231-L249)。选择取消没有发出启动请求，服务端和下载目录均未新增 ZIP。两次接受各收到一笔与本次工作区和操作 ID 匹配的成功回执，均就绪；仍只下载第一份，与服务端 ZIP 的字节及 SHA-256 一致。

隔离 Firefox 默认旅程通过 536 项检查；对照既有默认报告，忽略临时 ID 后同名同序，99 张图的名称、顺序和尺寸不变，仍为 16 次合成模型请求和 2 次探测。另用同一开发配对验证：固定返回取消仍满足旧检查，但新检查拒绝无弹框；实际出现的不相关确认也被取消，两者均未产生导出请求或新 ZIP。[离线回归](../../scripts/test_browser_smoke_kb_export.py)还拒绝重复启动和串范围／操作的回执。只验收工作区临时归档的启动确认，未改产品、授权或布局，不算全局导出、进行中取消、多页下载或备份恢复验收。

<a id="browser-smoke-kb-export-download-receipt"></a>

**敏感归档：必须在真实点击后读取同一份 ZIP。** 旧门禁只核对最终文件。在隔离 Firefox 中让第一份归档就绪时提前下载，再拦截真实按钮点击的页面处理；旧报告仍通过。新的[下载检查](../../scripts/browser_smoke_kb_export.py#L101-L126)在点击前拒绝任何资产请求或新文件，并用[可信点击游标](../../scripts/browser_smoke_browser.py#L115-L146)排除预检和点击之间的提前读取。[分块校验](../../scripts/browser_smoke_export_assets.py#L14-L39)要求每笔成功回执属于同一工作区、导出 ID、摘要及大小，偏移连续且最后一块才到 EOF。[观察器](../../scripts/browser_smoke_browser.py#L385-L391)只记解码长度，不把 ZIP 的 Base64 留在浏览器证据里，不改变页面收到的响应。

- 同样的提前下载反例改后在真实点击前被拒（退出 1）。聚焦 Firefox 用合成正文生成 78,747 字节 ZIP，按 **65,536＋13,211** 字节两页下载；正文逐字节还原，ZIP 与服务端文件及摘要一致，第二份归档就绪和取景后没有额外资产请求或下载。两次隔离探针及旧反例均无模型请求、探测、页面或清理错误。
- 同构件的默认 Firefox 退出 0，一页读完 11,936 字节。对照留存默认报告，原 537 项检查同序（归一化临时 ID），加两项下载约束共 539 项；99 张 PNG 同名、同序、同尺寸，导出窄图仍为 438×611。两次原生接受、一次取消、ZIP 清单核验及全程 16 次回环模型请求、2 次探测不变。11 项定向单测通过。仅验当前隔离工作区导出；未改产品，未运行完整深测、真实旧 Core、Office、全局导出或备份恢复。

<a id="browser-smoke-history-usage"></a>

**默认历史与用量旅程（已拆出）**：[历史与用量模块](../../scripts/browser_smoke_usage.py#L17-L82)在拆分时原样承载历史事件读取入口、只读用量和输入 `/compact` 的检查，主入口净减 80 行。[调用](../../scripts/browser_smoke_default_journey.py#L128-L131)仍在目录设置之后、Harness／Team 之前，复用相同夹具和计数回调；未公告用量的跳过、可选历史入口及产品行为均不变。
- 同一 Core/WebUI 二进制的默认隔离 Firefox 拆分前后均通过 519 项（本段 9 项）；归一化每次运行的临时会话／授权 ID 后，检查名称与顺序一致，99 张截图的顺序、名称及尺寸一致。只读观测同一会话的用量回执（2 次模型响应、其中 2 次缺用量）与界面相符，恰一次 `session.command` 返回 `queued=true`、`control_only=true`，不发 `session.submit`。本段前后累计均为 5 次合成 POST、1 次探测；完整默认仍为 16 次合成尝试（一次预期 503）、2 次探测，零页面或清理错误。52 项脚本单测通过，未验收深测或旧 Core。

<a id="browser-smoke-default-compact"></a>

**默认第二会话的 `/compact` 只排队。** 旧检查从整页观察记录取回执，六种合成样本可误过，包括旧回执、另一会话、重复成功和额外未决提交。[新检查](../../scripts/browser_smoke_usage.py#L85-L153)从原生发送点击到独立鉴权读回完成，只接受一笔当前会话的 `session.command` HTTP 200，不接受提前写或额外提交／控制。按[现有契约](../../src/core.rs#L3088-L3096)核对控制专用、首次排队且仍待执行；完整会话日志只新增一条 `manual_compact_requested`，输入、运行、持久及[瞬态停控](../../src/runtime.rs#L1517-L1526)均不变。[离线反例](../../scripts/test_browser_smoke_usage.py#L68-L126)还拒绝错归属审计、实际启动运行及任何额外模型尝试或探测。

首次隔离实测确认写入和日志，复核补齐瞬态停控后再验最终版。最终同构件 Firefox 中，点击前零笔、至读回结束一笔；日志 **27→28**，原有两条输入、两次运行不变，无活跃运行。该窗口新增模型尝试和探测均为零；全程仍 16 次回环模型尝试、2 次探测，无页面或清理错误。对照保留基线，537 项检查同名同序、99 张 PNG 同名同序同尺寸（未比像素）。只验收排队，不验收实际生成摘要或跨重启保留待执行状态；不改产品、权限、布局或深测。

<a id="browser-smoke-history-body-width"></a>

**会话历史正文的 438px 取景**：默认流程先搜索助手回复，再搜索用户输入；[读回校验](../../scripts/browser_smoke_session_history.py#L18-L115)核对原文（含首尾空白）及来源指纹。原窄图请求 438px，Firefox 实际保存的是 500×814。[历史正文取景](../../scripts/browser_smoke_usage.py#L156-L175)现在把同一段用户原文滚入检查器，核对内容、水平边界及可见位置，再用同次测量的视口宽高核对 PNG。尺寸不符不保存窄图、不登记视口，[回归测试](../../scripts/test_browser_smoke_webui.py#L1422-L1444)还验证了失败后恢复桌面。

复用上轮默认报告，相同二进制只跑一次改后 Firefox。第二张图的 CSS 视口与 PNG 均为 **438×611**，用户原文可见；桌面图仍为 1440×914。530 项检查同序通过，99 张图同名同序，仅第二张尺寸变化（未比较像素）。历史搜索和读回未新增模型调用；没有页面或清理错误。未改产品，未运行旧 Core、Office 或深测。

<a id="browser-smoke-default-session-actions"></a>

**默认会话操作：回执必须属于这次原生点击。** 历史搜索与原文读取各自在[目标点击发生时](../../scripts/browser_smoke_browser.py#L115-L146)开始计数。助手、用户各需一笔新搜索和一笔新读取；[校验](../../scripts/browser_smoke_session_history.py#L18-L115)把当前会话、关键词、点中的事件、非空 SHA-256 以及界面原文串起来。[回收站删除检查](../../scripts/browser_smoke_session_lifecycle.py#L40-L65)要求实际确认前没有任何会话生命周期写入，取消后独立读回的元数据不变；确认后只认本次会话的一笔成功删除，并与存储读回对账。失败或未完成的请求也计入窗口，保留恢复后不自动运行的检查。

[历史搜索](../../scripts/test_browser_smoke_webui.py#L842-L960)和[取消／确认删除](../../scripts/test_browser_smoke_webui.py#L1024-L1106)的离线回归覆盖旧回执、错主体、错事件、缺指纹、额外请求及实际点击前排队的写入。默认隔离 Firefox 完整通过 532 项检查，99 张图；历史正文窄图的 CSS 视口和 PNG 都是 **438×611**。两次搜索和两次读取未增加模型请求或探测；默认全程 16 次合成模型尝试、2 次探测、零页面错误。没有改产品或授权；没有重跑旧版 Core、Office 或完整深测。

<a id="browser-smoke-session-restore"></a>

**默认会话恢复：回执和读回必须属于这次恢复。** 原来归档、删除后恢复只检查界面回到活跃、仍显示停止及模型请求总数，无法证明是哪一次恢复。[恢复检查](../../scripts/browser_smoke_session_lifecycle.py#L68-L100)先独立读取同一会话的归档／删除状态，再从对应原生点击起要求恰一笔新的 `session.restore`。回执必须匹配会话和操作，修订只进一格，且明确仍需手动恢复运行；独立 `session.state` 须读到同一份元数据、持久与实际控制都为停止、没有活跃运行。保留界面断言和模型计数。

[离线回归](../../scripts/test_browser_smoke_webui.py#L1108-L1218)拒绝旧回执、点击前写入、不完整或重复请求、错会话、错误修订和实际控制未停止；不更改产品、授权或生命周期契约。

默认隔离 Firefox 通过 534 项检查、99 张图。两次都是同一会话的一笔 HTTP 200 新写入，操作 ID 各自与点击后的请求相符；归档后恢复修订 `1→2`，删除后恢复 `3→4`。两次独立读回均为活跃、仍停止、没有活动运行，生命周期操作期间模型计数不变。只验收现有默认配对下的两条恢复，不覆盖旧 Core、Office 或完整深测。

**默认归档也须证明是这次点击写入。** 原来只检查页面显示“已归档”并禁用输入；现在[复用恢复的同一套校验](../../scripts/browser_smoke_session_lifecycle.py#L68-L100)。从原生归档按钮点击开始只认一笔新的成功回执，核对会话与操作编号；独立读回必须与回执的元数据相同、修订只进一格，并确认仍停止、无活动运行。点击前的提前写入、重复回执和错会话都不能通过。

同一对 Core/WebUI 构件的隔离 Firefox 默认联跑通过 **537 项、99 张图**，相对旧默认只新增归档回执一项，旧检查同序、截图同名同序同尺寸（未比较像素）。点击前零生命周期写入，点击后恰一笔 HTTP 200，归档修订 **0→1**；随后取消删除检查及两次恢复检查仍通过。全程 16 次回环模型尝试、2 次探测，无清理错误；未重跑已有默认基线或深测，也未改产品或授权。

<a id="browser-smoke-default-session-lifecycle"></a>

**默认会话生命周期旅程（已拆出）**：[旅程入口](../../scripts/browser_smoke_session_lifecycle.py#L103-L129)仍在[空闲停止之后、模型设置和再次回放之前](../../scripts/browser_smoke_default_journey.py#L92-L103)。主流程只传第一会话和已绑定该会话的鉴权状态、元数据读回；旅程依次归档、重选并恢复、取消删除、确认删除、再恢复。四个原有校验函数和 17 条有序动作不变，主驱动净减 106 行；[离线交接测试](../../scripts/test_browser_smoke_webui.py#L2098-L2127)固定会话、读回和操作顺序。

沿用同一对 Core/WebUI 构件和保留基线，只跑一次改后隔离 Firefox。537 项检查同名同序（含生命周期及前后交接的 19 项），99 张 PNG 同名同序同尺寸（未比像素）。归档从点击前零写到本次一笔 HTTP 200、修订 `0→1`；取消删除不写，两次恢复均不启动运行。生命周期阶段合成模型 POST 累计仍为 3；全程 16 次回环模型尝试、2 次探测，无页面或清理错误。未改产品或权限，未运行全套深测。

<a id="browser-smoke-default-slash-stop"></a>

**默认空闲会话的 `/stop` 必须对应本次发送。** 原断言读取观察记录里的首条命令，仅比较输入 ID；用合成样本对照原断言，旧回执、错会话、旧回执加新未决命令、同 ID 原文变化均可误通过。[现行检查](../../scripts/browser_smoke_session_controls.py#L1035-L1109)从原生发送点击到下一次原生「立即停止」点击，要求恰一笔当前会话的成功 `session.command`，并核对原始空白、只控不入队、边界停止及无活动运行。点击前及窗口内的额外提交、停止或恢复也会被拒绝，包括独立读回后才出现的未决请求；「立即停止」按钮自身的写入不计入。

命令回执只含[待处理输入窗口](../../src/storage/business.rs#L323-L359)，完整历史由前后两次独立 `session.state` 逐行对账；首次试跑因混比这两种投影而误报，实际命令已成功。最终同构件隔离 Firefox 退出 0：写请求从 **0→1**、HTTP 200、待处理输入为 0，原有 1 条已消费输入和 1 次运行不变。确认期间累计仍为 3 次合成请求；整程 16 次合成尝试、2 次探测，无页面或清理错误。沿用保留基线，537 项检查同名同序、99 张图同名同序同尺寸。[离线回归](../../scripts/test_browser_smoke_webui.py#L1220-L1340)覆盖旧回执、迟到请求及读回不符；仅验收默认空闲路径，不改产品或立即停止语义。

<a id="browser-smoke-default-entry"></a>

**默认登录与首个会话就绪（已拆出）**：[入口](../../scripts/browser_smoke_default_entry.py#L64-L131)保留登录前安装观察、登录清空令牌、能力读回、顶部的唯一设置入口、侧栏新建和搜索互斥、草稿与焦点、活动面板及空队列的原有顺序。拆分时两次 Escape 仍是合成事件，后续见[实键验收](#browser-smoke-default-native-escape)。[主驱动](../../scripts/browser_smoke_default_journey.py#L73-L77)接回同一会话 ID，再用原独立鉴权客户端验首发。该次拆分搬移 53 行、33 条语句，展开后完整驱动解析树相同，主驱动净减 52 行；[交接回归](../../scripts/test_browser_smoke_default_entry.py#L14-L67)固定顺序及启动零模型／探测门禁，[原布局门禁](../../scripts/test_browser_smoke_webui.py#L143-L158)仍检查主驱动及拆出的模块。

沿用保留基线，同一对 Core/WebUI 构件只跑一次改后默认 Firefox。开场 16 项及相邻 2 项首发交接同序通过，首发仍属于同一会话：一条输入、一次完成运行（三次合成模型请求）。全程 537 项同名同序，99 张 PNG 同名同序同尺寸（未比像素），16 次回环模型尝试、2 次探测，无页面或清理错误。未改产品、权限、布局或可选模式。

<a id="browser-smoke-default-native-escape"></a>

**默认入口实键 Escape：关闭面板并归还焦点。** [烟测助手](../../scripts/browser_smoke_default_entry.py#L22-L61)不替用户重新聚焦：在开放面板内验证当前焦点，由 Marionette 原生按下和释放 Escape，先于产品处理器观察且只接受一笔可信、仍在原焦点的按键。菜单仍沿用原打开方式；[两处检查](../../scripts/browser_smoke_default_entry.py#L86-L114)要求面板关闭、展开属性复位，焦点分别回到菜单齿轮和搜索图标，搜索关闭后新建面板仍折叠且草稿逐字不变。[离线反例](../../scripts/test_browser_smoke_default_entry.py#L70-L140)拒绝缺失、合成、错目标及重复事件；安装、按键或取回报错时只尝试补清理，保留原错误，不重按键。

同构件隔离 Firefox 退出 0，实际记录菜单「设置」→「工作台菜单」、搜索输入→搜索图标。复用拆分后基线不重跑：开场 16 项及首发交接 2 项同序，启动零模型请求／探测，首发仍为同一会话一条输入、一次完成运行（3 次请求）；全程 537 项同名同序、99 张 PNG 同名同序同尺寸（未比像素）、16 次回环模型尝试、2 次探测，零页面或清理错误。仅修改默认入口的两处 Escape 烟测，不改产品、权限、布局或模式。

<a id="browser-smoke-default-first-send"></a>

**默认首发：从原生发送到唯一完成运行。** 旧断言只检查页面有匹配正文及工作区写入结果；保留样本的离线对照表明，缺失新提交回执、额外未决提交、错操作编号或额外用户行，都可令旧断言通过。[现行检查](../../scripts/browser_smoke_session_controls.py#L1112-L1183)先确认同一活跃会话尚无输入和运行，再从可信发送点击起，直到独立鉴权的状态与事件读回结束，只认一笔 `session.submit` HTTP 200，拒绝 `session.command`、提前写入或窗口内的额外写入。请求、排队回执、持久输入和唯一用户行保留相同的多行原文及首尾空白；回执和持久输入须匹配会话、输入 ID 和操作 ID。

[持久消费指针](../../src/storage/business.rs#L393-L426)指向已提交的 `request.snapshot` 事件，不是运行 ID。首跑曾因混比两种 ID 误报；修正后，独立读回以首个主请求快照将唯一输入关联到同一完成运行，后续两个主请求不再消费该输入。[离线回归](../../scripts/test_browser_smoke_webui.py#L1944-L2100)覆盖错绑、截断和窗口内外未决写入。最终同构件隔离 Firefox 退出 0：点击前后写入 **0→1**、原文 **94 个 UTF-8 字节**、1 条输入、1 个完成运行（3 次请求）。沿用保留基线，537 项检查同名同序，99 张 PNG 同名同序同尺寸（未比像素），整程 16 次回环模型尝试、2 次探测，零页面或清理错误。仅验收默认首次发送，不改产品或调用真实 Provider。

<a id="browser-smoke-session-replay-receipts"></a>

**默认两会话的只读回放**：旧检查只数页面上的“匹配：是”，再从整个 RPC 历史找最近的成功回放。实测仅留一笔旧回执、将首条事件重复三次，两条旧断言仍通过。当时的检查从每次点击前记录的位置起，只接受本次请求和回执都指向当前会话的成功回放。每一行按顺序核对快照事件 ID、重建 SHA-256 和匹配标记；另查回执中的原生布尔值、夹具的模型请求及探测计数、测试文件修改时间。

隔离 Firefox 实测四次：第一会话的三次回放各有三个快照，与同轮完整归档的离线回放逐行一致；第二会话的两个快照均不属于第一会话。另用 27 个反例验证旧回执、错会话、错行和夹具变更等不会被登记为成功。复用上轮基线及相同二进制，530 项检查同序通过，99 张图同名同序同尺寸（未比像素）。未改产品或归档协议，未测旧 Core 或真实 Provider。

<a id="browser-smoke-replay-journal"></a>

**只读回放与同会话冻结日志独立对账。** 先前的浏览器响应和所渲染的行可以同时出错：受控 Firefox 将第二会话的两条回放结果替换为同一条，旧烟测仍通过，Core 日志未改。[共用回放检查](../../scripts/browser_smoke_usage.py#L180-L278)从打开面板前记录观察窗，拒绝可信点击前发出的回放；从点击起直到独立读回结束只容许一笔本会话成功回执，正常后台刷新不受限制。另用独立鉴权客户端读取从序号 1 开始的完整夹具日志，拒绝截断，对照每条 `request.snapshot` 的事件 ID 和冻结 SHA-256，再核对页面可见的顺序、摘要与徽章；前后日志、项目文件字节及修改时间、回环请求计数不变。独立日志原文不落盘，只在报告附上回执、数量、游标及快照摘要。

- 初版在归档筛选后误把侧栏没有活跃会话行当作选错会话；改用[管理面板的当前会话 ID](../../plugins/webui/static/app.mjs#L515-L519)，实测此时侧栏确无该行。最终同构件会话快跑退出 0，四次分别匹配 **3／3／3／2** 条快照，四段日志各 **27／42／43／27** 条保持不变；相比留存对照，143 项检查及 8 张图同序同规格（未比像素），仍为 5 次回环模型请求、1 次探测。同一重复行反例不再通过，明确在独立日志对账处拒绝（退出 1）。
- [工作区恢复专项](../../scripts/browser_smoke_workspace_lifecycle.py#L213-L227)也使用共用门，退出 0，32 项检查／4 张图。会话有 1 条日志但无请求快照，页面呈现「没有请求快照，未进行逐请求比对」而非假匹配，零模型请求或探测。[定向回归](../../scripts/test_browser_smoke_usage.py#L133)检查错序、重复、错作用域、提前或多发、读回变化及等长文件改写。未改变产品、授权或布局；未重跑完整默认、深测、实际旧 Core 或 Office。

<a id="browser-smoke-session-export-journey"></a>

**默认会话的完整与脱敏导出**：过去页面显示“sha256 校验通过”与新 ZIP 通过离线验证是两项独立证据，没有证明校验的是同一份文件。[下载检查](../../scripts/browser_smoke_session_export.py#L29-L81)现在只接受点击后新出现的选项和构建回执；构建请求必须属于当前会话、所选模式和本次操作。先核对落盘文件名、字节数及 SHA-256，再交给 Core 离线验证。[完整包](../../scripts/browser_smoke_session_export.py#L90-L100)按顺序核对本次页面回放与离线重建的事件 ID、摘要和匹配标记；[脱敏包](../../scripts/browser_smoke_session_export.py#L103-L115)核对归档布局、不可回放、请求为空，并重新计算先前完整包的摘要。

隔离 Firefox 同一合成会话导出两次：本次完整包 58,341 字节，对应三条快照；脱敏包 2,252 字节，无可回放请求。两份归档均无执行授权。复用上轮基线和同一对二进制，530 项检查同序通过，99 张图同名同序同尺寸（未比像素）。[回归用例](../../scripts/test_browser_smoke_session_export.py)覆盖同名等长但内容不同的 ZIP、错误的快照顺序或内容，以及第二次导出改写第一份文件。未改产品或归档协议，不据此推断跨版本兼容、取消导出或从备份恢复。

<a id="browser-smoke-session-export-transfer"></a>

**两种会话归档绑定真实开始按钮和本次传输。** 旧游标在 WebDriver 等按钮之前取值；隔离 Firefox 中在这个间隙合成开始、拦截随后真实点击，旧烟测仍通过。改后的[会话导出检查](../../scripts/browser_smoke_session_export.py#L29-L81)在打开面板前记录请求和文件基线，选择选项期间不得构建、读资产或下载。真实点击后只接受一笔本会话、所选脱敏模式的构建；与[资料库敏感归档](#browser-smoke-kb-export-download-receipt)共用分块检查，按会话、导出编号及摘要／大小核对连续读取，最终到达 EOF。观察副本只留归档页长，普通会话资产的掩码处理不变。

- 同构件隔离 Firefox 中，初版修复拒绝同一提前启动反例（退出 1）；默认联跑退出 0，与留存基线的 539 项检查、99 张 PNG 同序同规格（归一临时 ID，未比像素），仍是 16 次回环模型请求、2 次探测。共用门也离线读过留存的两页资料库实测回执，未重跑该多页旅程。
- 复核补强了面板打开前的基线与离线校验后的摘要复查：多余请求、新文件或同路径等长换包均不能通过。只补跑最终会话快跑，退出 0，143 项／8 张图；完整包按 **49,152＋9,216** 字节两页传输，脱敏包 **2,253** 字节一页，双方均无执行授权，完整包三条快照仍匹配、脱敏包仍不可回放。18 项定向单测覆盖两类归档（最终重跑受修正影响的 7 项会话用例）。未改产品、授权或布局，未重跑完整默认或深测，也未验收真实旧 Core、Office、全局导出或备份恢复。

<a id="browser-smoke-harness-settings-journey"></a>

**默认 Harness 设置旅程（已拆出）**：拆分时将两处既有浏览器交互移到[设置模块](../../scripts/browser_smoke_harness_settings.py#L16-L281)，主入口净减 261 行。[能力门和读取／保存](../../scripts/browser_smoke_webui.py#L2822-L2829)仍在 Team 之前；[恢复、计数与报告](../../scripts/browser_smoke_webui.py#L3466-L3477)仍在资料库和接入检查之后。拆分时两段的断言、JS 字面量和截图参数保持一致（后续已修正[页签计数](#browser-smoke-harness-tabs)和[收起详情的验证](#browser-smoke-settings-collapse)）；不改显式跳过、产品或深测。[Team 披露单测](../../scripts/test_browser_smoke.py#L472-L480)仍覆盖主脚本与移出的代码。
- 同一 Core/WebUI 二进制的默认隔离 Firefox 前后各通过 519 项（Harness 早段 24 项、晚段含计数 3 项）；归一化每次的临时会话／授权 ID 后检查名称与顺序相同，99 张截图的顺序、名称与尺寸相同。八个实测页签、内置提示词与回执一致；一次读取及执行器发现后，以期望修订 0 保存到 1，晚段以期望修订 1 恢复到 0，运行参数与启动基线相同。保存和恢复两段均未新增合成模型请求或探测；默认全程仍为 16 次合成尝试（一次预期 503）、2 次探测，零页面或清理错误。拆分当时，预算与场景两张窄图实测 500×814；后续分别验收了[累计预算](#browser-smoke-cumulative-budget-width)与[保存后的场景设置](#browser-smoke-context-policy-width)。52 项脚本单测通过，未运行深测或旧 Core。

<a id="browser-smoke-deep-settings-diagnostics"></a>

**可选设置深测已拆出。** [主驱动](../../scripts/browser_smoke_webui.py#L2594)保留启用判断和跳过回执；仅在 `PA_SMOKE_DEEP=1` 时调用[独立旅程](../../scripts/browser_smoke_deep_settings.py#L19-L135)。主驱动从 4,215 行减到 4,053 行。把新函数展开回原处后，语法树一致，含原 JavaScript 字面量。12 组离线回放（未启用、成功、缺少修订及九阶段分别中断）的调用顺序和报告一致。隔离 Firefox 的受控阻塞仍退出 1；未重跑整轮深测。

**诊断回执不收集浏览器原文。** 两个重复采集器原先会把 URL、窗口句柄、原生弹框文字或驱动错误带入报告。现在[四个检查点共用同一采集器](../../scripts/browser_smoke_harness_settings.py#L393-L405)：只记固定标签、窗口数、是否实际关闭了弹框、设置对话框是否打开；探针失败也不收集异常正文。[阻塞回执](../../scripts/browser_smoke_deep_settings.py#L132-L135)只记 `blocked` 和固定阶段，不复制可能含表单值的操作描述。此约束限于这两个诊断出口，不代表其他日志和业务回执已审计。

[离线回归](../../scripts/test_browser_smoke_webui.py#L1022-L1078)覆盖探针异常及非布尔返回。四种受控中断中，旧版两个出口均出现合成标记，新版均无；隔离 Firefox 的原生确认框仍只被取消一次。**当时的完整深测未通过**：同一对 Core/WebUI 二进制上，旧版在等待设置保存时阻塞，新版记为 `harness conflict`，两次最终都在点击资料库页签时退出 1。[双窗口 Harness 冲突](#browser-smoke-deep-harness-conflict)在后续单独验收。未将已登记的检查条数当作通过数；默认模式复用既有基线，未重跑。

显式请求的深测被阻塞时，后续独立检查仍会执行。若它们成功，[WebUI 入口](../../scripts/browser_smoke_webui.py#L320-L323)恢复阻塞阶段并登记固定错误；[总入口](../../scripts/browser_smoke.py#L1393-L1396)保留失败结论，进程退出 1，不为这次阻塞额外采集异常原文、DOM 或截图。若后续检查本身失败，顶层仍报告后一次失败，原阻塞保留在 `deep` 字段。[回归用例](../../scripts/test_browser_smoke_webui.py#L1297-L1351)区分整段阻塞、单项能力跳过和未请求深测。

隔离 Firefox 中注入同一次阻塞，并让后一项独立检查通过：修订前报告成功、退出 0，修订后报告失败、退出 1。未请求深测和回放既有成功分项回执均退出 0；同时注入后段故障时退出 1，并保留后段原因。这里验证的是报告和退出码，不是整轮深测通过。

<a id="browser-smoke-deep-integration"></a>

**完整可选深测联跑（当前开发配对）。** 在脚本基线 `f4995d6` 上启用 `PA_SMOKE_DEEP=1`，复用本地 Core/WebUI 开发构件并启动隔离 Firefox ESR 153.8.0；Provider 仅用回环合成夹具。进程退出 **0**，606 项检查通过，保存 102 张截图，无清理错误。

- [可选设置分支](../../scripts/browser_smoke_deep_settings.py#L65-L135)未跳过或阻塞：两类设置冲突、Provider 默认项恢复、工具设置待重启、草稿保护、同会话重载、移动布局与同一审批的倒计时都走到断言；倒计时由 30 秒降到 28 秒。离页仍只确认 Firefox 的放行判断，不代表在真实弹框中选过“留下”。
- [停止后的三段](../../scripts/browser_smoke_webui.py#L2950-L2999)也在同一次运行完成：原操作重投不增加模型请求或探测，新的定向消息只唤醒一次，控制修订从 **1→2**，之后的直接用户输入另发一次请求。两张对应窄图实测均为 **438×611**。末尾计数为 **18** 次合成模型 POST（含预期 503）、**2** 次探测，无额外拒绝或流错误。

这次是现有隔离组合的联跑通过，不改写先前退出 1 的记录，也不代表旧版 Core、真实 Provider、产品 SSH、Office 或发布包验收。

<a id="browser-smoke-deep-draft-readback"></a>

**可选草稿守卫：确认丢弃后，读回同一份已保存设置。** 旧检查只要求重开后步数不等于草稿值，空值或其他错误值也可能通过。[新检查](../../scripts/browser_smoke_deep_settings.py#L188-L276)要求重开后恰一次新的成功读取，修订、有效步数和页面同时回到编辑前的值；全段不得发出保存或恢复请求。普通关闭和取消仍保留草稿。

聚焦隔离 Firefox 的真实启动值为 `0`（不限步数），初次运行暴露了烟测误拒零值。修后 [零值、旧回执、错值和额外写入的离线回归](../../scripts/test_browser_smoke_deep_settings.py#L171-L233)通过；Firefox 的 15 项检查也通过：取消仍显示草稿 `37`；初次读取和确认丢弃后的读取均返回修订 `0`、有效步数 `0`。无设置写入、模型请求或探测，不据此判定整轮深测或原生离页提醒通过。

**设置对话框：用真实 Escape 取代合成取消事件。** [烟测](../../scripts/browser_smoke_deep_settings.py#L221-L225)通过 Marionette 向关闭按钮发送 Escape，先验证对话框关闭，再重开并核对同一未保存草稿。[离线回归](../../scripts/test_browser_smoke_deep_settings.py#L125-L133)锁定这一次键盘操作及其后续检查。

单次聚焦隔离 Firefox 通过 14 项（含两项准备）。对话框打开时观测到一次可信 Escape 键事件和一次可信 `cancel`；按键前后重开的步数均为 `37`，均提示未保存。最终只在明确确认丢弃后恢复已保存的步数 `0` 和修订 `0`；零设置写入、模型尝试、探测和页面错误。仅验收对话框键盘路径，不将合成遮罩检查当作真实指针证据，也未验收浏览器离页提示或完整深测。

**设置对话框：在遮罩处验证真实指针。** 合成 `dialog.click()` 不能证明指针点到了遮罩，也不能代表边框。[新检查](../../scripts/browser_smoke_deep_settings.py#L139-L173)在打开的模态框左侧选取实测命中点，经 Marionette 点击，只有坐标、目标与本次预期相同的可信点击才算命中。[后续断言](../../scripts/browser_smoke_deep_settings.py#L226-L227)要求对话框仍打开、草稿值和未保存标记均不变；[离线回归](../../scripts/test_browser_smoke_deep_settings.py#L26-L51)还覆盖无命中点或无可信回执。

聚焦隔离 Firefox 通过 14 项（含两项准备）。在 1440×914 CSS 视口中，遮罩点 (80, 456) 位于对话框左沿 160 之外；同坐标合成事件被拒，真实主键点击被接受。点击后未保存草稿仍为 `37`；确认丢弃后读回修订 `0`、步数 `0`，零设置写入、模型尝试、探测或页面错误。未验收边框、离页提醒或完整深测。

<a id="browser-smoke-deep-draft-unload"></a>

**离页判断：有草稿时应提示，丢弃后可离页。** [可选烟测](../../scripts/browser_smoke_deep_settings.py#L175-L185)用 Firefox 自己的关闭前检查触发浏览器的 `beforeunload` 事件，不显示弹框，也不离开页面。它确认未保存草稿仍在时浏览器不允许静默离页，明确丢弃并读回原设置后才允许。[离线回归](../../scripts/test_browser_smoke_deep_settings.py#L144-L169)拒绝相反、缺失或类型不对的判断。

聚焦隔离 Firefox 通过 17 项（含两项准备）。两次检查在同一页面：未保存时，可信离页事件被页面阻止，仍显示草稿 `37`；确认丢弃后，可信离页事件未被阻止，读回修订 `0`、有效步数 `0`。没有设置写入、模型请求、探测或页面错误。该次使用的[非 BiDi Marionette](https://github.com/mozilla/gecko-dev/blob/master/remote/marionette/driver.sys.mjs#L426-L438)会自动接受真正的离页弹框；这 17 项只验收关闭前判断，不包含用户在原生弹框中选择“留下”或整轮可选深测。

<a id="browser-smoke-native-beforeunload-stay"></a>

**真正重载时，在 Firefox 原生离页弹框选择“留下”。** 另用[隔离启动器](../../scripts/browser_smoke.py#L1319-L1393)和 Firefox ESR 153.8.0 聚焦验收，20 项通过。该轮只在自有 Firefox 进程上启用回环 Remote Agent，创建带 `webSocketUrl` 的会话以保留弹框，仍由 Marionette 操作；Firefox 自己的弹框监听器只记录打开类型和关闭结果。真实键入步数 `37` 后调用 `location.reload()`，触发一次可信且被页面阻止的离页事件。Firefox 记录 `beforeunload` 打开、关闭时 `accepted: false`；地址、文档时间原点、打开的设置框和未保存草稿均不变。

随后只接受应用内独立的“放弃未保存的设置”确认。干净重载没有任何新弹框，产生同一地址的新文档（导航类型 `reload`），重新读取的已保存修订和有效步数仍是 `0`、`0`。前后各观测到一次 Harness 读取，未观测到设置写入或页面错误；合成模型请求和探测均为零。未改变产品或常规烟测；该轮未验收[原生弹框选择“离开”](#browser-smoke-native-beforeunload-leave)、关闭标签页或跨站导航。

<a id="browser-smoke-native-beforeunload-leave"></a>

**真正重载时，在 Firefox 原生离页弹框选择“离开”。** 在当前开发构件上复用[隔离启动器](../../scripts/browser_smoke.py#L1374-L1393)另测这一路径，Firefox ESR 153.8.0 通过 19 项。Remote Agent 同样只监听自有 Firefox 的回环端口。可信键入草稿 `37` 后直接请求重载，旧文档的唯一事件样本显示设置仍打开、草稿值和未保存标记仍在，可信 `beforeunload` 被页面阻止。浏览器弹框观察到 `beforeunload` 打开、`accepted: true` 关闭；没有应用内丢弃确认或第二个弹框。事件样本只用本标签页临时存储传过重载，读回后立即删除。
地址未变，文档时间原点已变，导航类型为 `reload`，设置框未自动重开。认证保留，主动重开后发出一次新的 Harness 读取，成功读回原已保存修订 `0` 和有效步数 `0`，并非草稿 `37`。旧页观测、离页事件样本和新页重新挂观察后的窗口内均未见设置写入或页面错误；回环夹具零模型请求、零探测。只验同址重载的原生接受分支，不重跑“留下”、完整默认或深测，也不涵盖关标签、跨站或常规烟测路径。

<a id="browser-smoke-deep-harness-conflict"></a>

**两个窗口编辑 Harness 运行参数**。旧深测直接改只读输入框，第二个窗口等不到可用的保存按钮。现在[冲突旅程](../../scripts/browser_smoke_harness_settings.py#L452)先核对两个窗口读到相同的锁定版本，再分别点击“解锁编辑”、展开高级参数、用键盘改值。第二个窗口只通过原窗口打开并完成认证；[退出时](../../scripts/browser_smoke_harness_settings.py#L408-L449)只关闭已识别的新窗口，再切回原窗口。不能唯一识别时不猜测，也不关闭候选窗口。

隔离 Firefox 实测：两窗从修订 0 开始；B 保存最大步数 35 得到修订 1；A 用旧修订提交 36，被 Core 以 `settings_revision_mismatch` 拒绝，草稿仍为 36。A 显式重读见到 35，再提交得到修订 2，最后经原生确认恢复到启动值和修订 0。A 的这四次操作没有重试或多余写入。聚焦运行没有模型请求或探测，B 内人为中断后也回到 A。[离线回归](../../scripts/test_browser_smoke_webui.py#L1081-L1184)覆盖认证或操作失败、窗口不唯一、关闭失败，以及版本读取诊断不会误报开窗或切页失败。未改产品的读写门禁。

当时同二进制的完整深测越过了 Harness 和 Provider 双窗口冲突检查，随后在 [Provider 默认值](#browser-smoke-deep-provider-defaults)阶段记为 `blocked`；外层继续到 Team 消息发送者选择器超时，进程退出 1。**完整深测未通过**，这些后续阶段不在本项验收范围。默认模式仍沿用先前通过的基线。

<a id="browser-smoke-deep-provider-defaults"></a>

**Provider 默认配置：区分服务端拒绝和页面提示。** 旧深测等页面显示内部码 `chat_vision_configuration`，实际 Core 已拒绝保存，WebUI 按设计只显示中文修正建议。现在[深测旅程](../../scripts/browser_smoke_catalog_settings.py#L613)通过表单声明并启用视觉能力；分别检查 RPC 的 `-32020 / chat_vision_configuration` 与页面的协议不支持提示。拒绝后仍是同一份草稿，没有自动重试、重新读取或误报其他窗口冲突。

隔离 Firefox 实测：纠正后沿用原修订保存；再先后切换默认模型、切回、切换默认服务商、切回。[每次保存](../../scripts/browser_smoke_catalog_settings.py#L591-L610)都只跟一次可编辑目录读取，两次回执的默认项和修订一致，下一次写用该修订。最后经原生确认恢复启动修订与默认项。聚焦测试共一次配置拒绝、五次成功保存和一次恢复，零模型请求或探测；默认值面板的窄窗实测和 PNG 均为 420×611。未更改产品校验或错误文案。

该项完成时，同二进制的完整深测已越过 `provider defaults`；当时停在[工具设置](#browser-smoke-deep-tools-restart)，外层随后在 Team 消息发送者选择器超时，退出 1。

<a id="browser-smoke-deep-tools-restart"></a>

**工具超时：保存不等于运行中生效。** 旧深测从工具页切到运行参数页后，点击了锁定的“恢复启动配置”，等不到原生确认框。[深测](../../scripts/browser_smoke_harness_settings.py#L538-L603)现在先验证切页后重启提示仍可见、恢复按钮仍禁用，再显式解锁。没有改产品门禁，也没有重启 Core。

隔离 Firefox 实测：取消保存后，草稿保留，未发写请求，磁盘上没有覆盖配置。确认保存后，修订从 0 到 1，磁盘超时为 **30001 ms**，Core 回执的运行中超时仍是 **300 ms**，仅工具设置待重启。取消恢复后，磁盘仍是修订 1，提示仍在；确认恢复才移除覆盖配置，页面与回执回到启动值 300 ms，修订归零，提示消失。

使用同一对二进制运行完整烟测并启用深测，可选分支从工具设置走到最后的审批倒计时（当时只比了 30 秒和 28 秒，未核对两次读数的[审批归属](#browser-smoke-approval-recovery)），不再记录 `deep.status=blocked`。**整轮仍未通过**：随后在 Team 消息发送者选择器超时，退出 1，原因见[停止会话的只读面板核查](#browser-smoke-stopped-team-readonly)。默认流程未改，复用上次 532 项、99 张图的绿色报告。

<a id="browser-smoke-deep-session-refresh"></a>

**桌面会话刷新：同名会话不能只靠标题识别，同一页跳转也不算重载。** 隔离 Firefox 中创建两个同名空会话，重新选中较早的一个并显式停止。旧深测再导航到当前会话片段，两项刷新检查都通过，但文档时间原点没变，导航类型仍是 `navigate`。[桌面和移动共用列表内会话的刷新检查](../../scripts/browser_smoke_session_controls.py#L826-L850)：只在新文档的导航类型为 `reload` 后重新安装观察器，并确认 URL、选中行和会话编号一致；桌面还在同一次检查中核对标题。

[控件回执](../../scripts/browser_smoke_session_controls.py#L853-L863)保留输入、停止、恢复、归档、还原和删除六项禁用状态；刷新后的值来自实际通过比较的那次采样。聚焦实测恢复到原来已停止的会话，六项均与刷新前一致；另一会话未被停止，两会话均未新增输入或运行。随后[移动布局](#browser-smoke-deep-mobile-viewport)在同一会话再次真刷新。另做两个反例：只跳到当前片段，或真刷新后让输入框的禁用状态不同，均未生成成功回执。测试没有模型请求或探测，不代表整轮深测通过。

<a id="browser-smoke-deep-mobile-viewport"></a>

**移动布局深测：报告页面实际获得的 CSS 像素，而不是浏览器外窗尺寸。** 旧检查四项均通过，但在同一对 Core/WebUI 二进制上复测，窄窗载入、设置和桌面缩窗实际都是 **500×814**，横屏是 **844×304**。现在[移动布局检查](../../scripts/browser_smoke_deep_settings.py#L180-L236)要求同一会话真正重载，且每个受检页面同时满足目标媒体查询和布局断言；[深测入口](../../scripts/browser_smoke_deep_settings.py#L168-L169)只在四项全过后登记实测尺寸。

隔离 Firefox 中，重载后对话和设置均为 **420×651**：侧栏收起，不盖住对话，设置对话框完整可见且正文可滚动。先恢复到 **1440×914** 并确认侧栏展开，再缩到 **420×611**；最后在 **844×390** 核对对话可用且无水平溢出，退出后恢复桌面。另将横屏限制为旧实测的 844×304，前三项仍通过，横屏检查按预期失败，未登记移动布局通过，仍恢复到 1440×914。两次均使用空会话，模型请求和探测为零。这里只验收两个 CSS 断点，不证明首次绘制、真机旋转、所有宽度或完整深测通过。

移动布局旅程现与调用它的设置深测放在一起。[共享视口工具](../../scripts/browser_smoke_viewport.py#L9-L71)不再反向加载会话控制；[个人计划](../../scripts/browser_smoke_session_controls.py#L799-L823)可以直接使用同一套取景和窗口恢复逻辑。同一对 Core/WebUI 的隔离 Firefox 聚焦复测中，8 项检查的顺序、各次视口尺寸及最终桌面尺寸均与既有报告相同，未发起模型请求或探测。

<a id="browser-smoke-stopped-team-readonly"></a>

**停止会话的 Team 面板只读；超时不是等待成员选项。** 上次整轮走到旧的停止后发送步骤，等待页面没有的发送者下拉框。[现行面板](../../plugins/webui/static/index.html#L109-L112)只有消息列表。使用同一对二进制单独核查：在隔离 Firefox 中创建临时团队并停止负责人会话，即使已公告消息唤醒能力，展开和刷新后也没有发送者、收件人、正文或发送按钮。该窗口内浏览器的 Team 调用只有 `team.get`、`team.message.list`；消息、输入、运行、模型尝试及探测均为零。

[前端回归](../../plugins/webui/tests/frontend/team-message-wake.test.mjs#L76-L91)现在用普通消息验证首次加载与刷新都只读，不再模拟已移除的发送表单。[烟测回执](../../scripts/browser_smoke_team_message_wake.py#L357-L376)保留 `ui_retry_scope` 字段，明确页面发送重试不适用；不把 Core 重复操作的幂等性算作页面重试。已对照既有默认报告及深测、无能力两种报告结构，未重跑整轮。**确认的是停点原因和报告范围，不是停止后的投递、恢复或窄屏已通过**；后续改动见[新定向消息的唤醒验收](#browser-smoke-stopped-team-fresh)。

<a id="browser-smoke-stopped-team-replay"></a>

**已消费的团队消息重投不能解除后来的显式停止。** [ADR-088](decision-records.md#adr-088) 区分新消息和旧消息：同队成员新发给负责人的定向消息，可以在本次 Stop 的修订上唤醒一次，权限仍是只读；用原操作编号重投没有这项资格。[深测](../../scripts/browser_smoke_team_message_wake.py#L302-L319)现在在点击停止后，由隔离夹具重投一次，不再从浏览器代发。[重投检查](../../scripts/browser_smoke_team_activity.py#L283-L330)先把列表收条与真正消费该输入的主请求快照对应起来，确认显式停止发生在消费之后，而且没有预算耗尽或人工审查干扰；随后核对原收条、消息、输入、运行、控制和会话事件均未变。

隔离 Firefox 聚焦实测：在停止修订 **1** 投递一条普通新消息，产生一次回环模型请求；消息消费后再次点击停止，修订为 **3**。按原编号重投，仍停在修订 **3**，消息、输入、运行各一条，队列为空，模型尝试和探测增量均为零。浏览器刷新只读到 `team.get`、`team.message.list`，没有代发或恢复。此结果不等于整轮深测通过：当时后续步骤仍使用已移除的表单，错误地预期**新**消息必须等手动恢复。

<a id="browser-smoke-stopped-team-fresh"></a>

**新到的定向消息可以唤醒已停止的负责人，不靠手动恢复。** [深测入口](../../scripts/browser_smoke_team_message_wake.py#L321-L325)改由隔离 Core 发送一条普通会议通知。接收方先前已显式停止；[恢复检查](../../scripts/browser_smoke_team_activity.py#L333-L365)要求下一版 `control.resume` 指向**这条消息**，不重置预算，且发生在消费该输入的主请求快照之前。旧输入和运行不变，仅新增一次输入、一次运行和一次模型尝试。[模型夹具](../../scripts/browser_smoke.py#L849-L874)检查本次消息的来源头、原文和受限工具集，只返回确认文本。浏览器通过会话重选和 Team 刷新查看原文、消费收条和空队列，不负责发送或恢复。

隔离 Firefox 聚焦实测：先让两条普通会议消息各自完成，点击停止（修订 **1**），再发第三条。只新增 **1** 次模型请求，恢复修订为 **2**；整次夹具共 3 次尝试、0 次探测，未连接真实 Provider。Team 卡片和会话正文显示同一条已消费通知，输入队列为空；两张既有窄屏图均为 438×611 的实测视口。这里只证明这条通知在两个位置可读，不覆盖其他窗口宽度或主动标记。这次没有重跑完整深测；下一条[直接用户输入](#browser-smoke-team-direct-followup)另行验收。

<a id="browser-smoke-team-direct-followup"></a>

**团队通知之后，用户在对话框里问会议地点，来源仍是用户。** 旧检查在点击前就已达到请求数门槛，历史消息的正文后缀也可能让夹具误判。[新检查](../../scripts/browser_smoke_team_activity.py#L368-L447)只认本次原生发送：用提交回执的操作编号和输入编号找到持久的 `user.message`，再核对消费它的主请求快照、同一运行的答复和页面上带“来源：用户输入”的原文。[普通输入的回执](../../src/journal.rs#L73-L81)默认省略来源字段，所以必须从日志事件正向确认，不能靠字段缺失推断。[模型夹具](../../scripts/browser_smoke.py#L875-L894)核对当次来源头和完整原文，只把 `file_write` 作为工具声明检查，回答会议地点，不调用工具。

隔离 Firefox 聚焦实测：一条普通团队通知先完成，随后一次原生用户提交新增 **1 个输入、1 次运行、1 次回环模型请求**。两个回合共 2 次尝试，0 次重试、探测或拒绝；本次答复的工具调用列表为空。旧输入、旧运行和会话控制未变。[深测报告字段](../../scripts/browser_smoke_team_message_wake.py#L340-L353)记录实测请求增量，不再填常数。此项不证明其他工具可执行，也不代替完整深测。

<a id="browser-smoke-team-message-wake-journey"></a>

**消息唤醒旅程（已拆出）。** [默认主驱动](../../scripts/browser_smoke_default_journey.py#L393-L428)仍先完成接入重启、模型发现和能力校验，再按原能力门[执行消息唤醒](../../scripts/browser_smoke_team_message_wake.py#L13-L379)。两次定向消息、可选深测中的停后重投／新投及直接用户接续仍在同一旅程，沿用 `PA_SMOKE_DEEP`；后续手动任务沿用这次创建的 Team、同一接入客户端和请求基线。主驱动净减 358 行，未新增模式，也未更改业务实现或隔离夹具。

更改后的隔离 Firefox 深测联跑通过 **606 项、102 张图**。以既有深测报告比对，归一临时 UUID 后检查同序，截图名称、顺序和尺寸一致（WebUI 构件相同，Core 不同）；同构件旧默认报告的 **536 项、99 张图**均按序出现，未另跑默认。停后重投仍无模型尝试或探测，新投与直接用户输入各一次回环请求；下一段手动任务在同一会话完成，两张窄图均为 **438×611**。全程 18 次夹具模型请求、2 次探测，未连接真实 Provider。

<a id="browser-smoke-harness-save-revision"></a>

**默认报告的保存修订**：旧报告把保存前的页面版本写进了 `saved_revision`。[保存检查](../../scripts/browser_smoke_harness_settings.py#L186-L202)现在只接受点击后发出的唯一一次保存：请求的预期版本须与保存前页面一致，成功回执须递增一版，保存后页面须显示该版本。[报告](../../scripts/browser_smoke_webui.py#L3470-L3477)沿用字符串字段，并另存请求编号、预期版本和回执版本，不复制设置正文。默认隔离 Firefox 实测从 0 保存到 1，报告为 `"1"`。与同二进制的前次报告相比，530 项检查同序通过，99 张 PNG 同名同序同尺寸（未比像素）。离线合成样本从 7 保存到 8；旧回执、重复或未完成请求、错误响应、版本不一致等 17 个反例均被拒绝。此处证明的是保存，不用保存回执推断恢复结果。

<a id="browser-smoke-form-alignment-width"></a>

**设置表单对齐专测**（`PA_SMOKE_FORM_ALIGNMENT=1`）：旧 Firefox 报告通过了全部 10 项检查，但请求 438px 和 360px 时，两个运行预算输入框所在的 CSS 视口实际为 500px 和 358px；标称 450px 的 Provider 开关截图也有 500×814。它们能说明当时的布局，不能证明标称断点。

[表单专测](../../scripts/browser_smoke_settings_layout.py#L115-L187)现在按实际 CSS 视口和媒体查询验收。同一套二进制下，1280、960、790px 的两个预算输入框顶边对齐，438、360px 则上下排列；五档都无横向溢出。Provider 开关在两个取景中均可见，[PNG 宽高与当帧实测值相同](../../scripts/browser_smoke_viewport.py#L45-L71)：桌面 1440×914，窄屏 **450×611**。在 Firefox 中故意保留旧的 500px 窗宽，新检查退出 1，未登记窄屏开关图。

改后专测保留原 10 项检查且同序通过，模型请求、尝试和探测均为零；18 项相关视口回归通过。只验证了表单对齐，未改产品布局，不据此验收完整浏览器旅程。

<a id="browser-smoke-cumulative-budget-width"></a>

**累计预算：两项上限同帧可读（438 CSS px）**。旧默认报告的视口和 PNG 宽度都是 500 px。[预算取景](../../scripts/browser_smoke_harness_settings.py#L373-L379)现在要求请求上限为 `1000000`、词元上限留空，两个输入框都在同一可见网格内、各自至少宽 160 px、中心无遮挡。页面、预算区和设置面板均无横向溢出；[截图](../../scripts/browser_smoke_viewport.py#L44-L62)保持滚动位置，只有 PNG 宽高与该帧实测值一致才登记。

同一对 Core/WebUI 二进制的隔离默认 Firefox 中，第 20 张图由 **500×814** 变为 **438×611**，预算桌面图仍为 **1440×914**。530 项检查同序通过，99 张图同名同序，其余 98 张尺寸不变（未比像素）。本项不改产品或预算执行逻辑；场景设置不在该次验收范围内。

<a id="browser-smoke-context-policy-width"></a>

**场景设置：保存后的两个字段同帧可读（438 CSS px）**。旧检查只看控件左右是否超出面板，视口宽至 500 px 也会通过。现在先从[成功的保存请求](../../scripts/browser_smoke_harness_settings.py#L203-L209)核对提交值与表单，再[对准两项控件](../../scripts/browser_smoke_harness_settings.py#L382-L388)：任务场景为 `document`（文档读写）、推理检查阈值为 `8192` 字节。[与预算图共用的检查](../../scripts/browser_smoke_harness_settings.py#L357-L370)要求两者各宽至少 160 px，在同一次取景中完整可见且中心无遮挡。

隔离默认 Firefox 第 245 项通过：第 22 张场景窄图由 **500×814** 变为 **438×611**，与该帧 CSS 视口一致；场景桌面图仍为 **1440×914**。复用同一对二进制和上次默认报告，530 项检查同序通过，99 张图同名同序，其余 98 张尺寸不变（未比像素）。本项未改场景策略或产品界面。

<a id="browser-smoke-team-overview-journey"></a>

**现行源码定位**：默认 Team 从[默认编排的设置能力门](../../scripts/browser_smoke_default_journey.py#L210-L227)进入。下文用可在该函数中查找的调用名对应专项实现；各段的净减行数、Firefox 计数和截图均为当次验收记录，不是本次重跑结果。

**默认 Team 只读概览与初次读取（已拆出）**：`exercise_team_overview` 检查首次能力／活动说明，`exercise_initial_team_reads` 检查显式查完成及刷新消息，均在[概览模块](../../scripts/browser_smoke_team_overview.py#L8-L113)。两段之间由主驱动创建并读回夹具成员；只有公告 `team.completion.list` 才检查相应活动说明并显式查完成。原拆分主入口净减 95 行。现行概览以 `system.info` 是否公告领取为准，同时核对 `system.info` 和 `team.get` 的 `queue_stealing`，不要求一定能领取。
- 同套 Core/WebUI 的隔离默认 Firefox 前后各通过 519 项（本段 5 项，其中 4 项移出）；归一化临时会话／授权 ID 后检查名称和顺序相同，99 张截图的名称、顺序和尺寸相同。浏览器同会话只发 7 次 Team 读取：初开、成员读回和消息刷新分别请求 `team.get`、`team.message.list`（`limit=100`），只有显式点击才请求一次 `team.completion.list`（`limit=50`）。完成和消息均是真实空数组；认证路径只创建一个临时成员并以相同 ID 读回。本段零新增模型尝试、探测和浏览器 Team 写入；完整默认仍为 16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未验收深测或旧 Core。

<a id="browser-smoke-team-queue-admission-journey"></a>

**默认 Team 初次入队与阻塞编辑（已拆出）**：[队列模块](../../scripts/browser_smoke_team_queue.py#L10-L45)的 `create_basic_team_task` 保存基础任务；只有公告 `team.completion.list` 才调用 `exercise_blocked_team_task` 首次保存并修订同一阻塞 auto 任务。[主驱动的 `check_idle_team_queue_task` 及分支](../../scripts/browser_smoke_default_journey.py#L229-L245)保留共享只读检查和实时计数。拆分时主入口净减 26 行，没有新增校验或兼容分支。
- 同一对 Core/WebUI 二进制的隔离默认 Firefox 前后各通过 519 项（本段 3 项）；归一化临时 ID 后，检查名称和顺序及 99 张截图的名称、顺序、尺寸一致。认证夹具按序保存三次：仅标题和描述得到无负责人的 `pending/manual`；显式首次保存 `blocked/auto`；以同 ID 和 `expected_revision=0` 更新、完全省略 `assignment_mode`，修订升至 1 并保留 `blocked/auto`。三次在同会话各发一次 `team.get` 和 `team.message.list`（`limit=100`）读回，无浏览器 Team 写入，无活跃派发、运行或完成记录，本段模型和探测计数不变。全程仍为 16 次合成尝试（一次预期 503）、2 次探测，零页面或清理错误；52 项脚本单测通过，未验收深测或旧 Core。

<a id="browser-smoke-team-queue-claim-journey"></a>

**默认 Team 认领与忙拒绝（已拆出）**：主驱动在公告 `team.task.claim_next` 时调用 [`exercise_team_queue_claim`](../../scripts/browser_smoke_team_queue.py#L48-L74)，把已有的阻塞任务回执（可为空）传给它。该函数核对首次认领、阻塞行未变、同参第二次忙拒绝及原生刷新，复用共享读回和实时计数。拆分时主入口净减 20 行，后续 redispatch、产品及深测未动。
- 同一对 Core/WebUI 的隔离默认 Firefox 前后各过 519 项（本段 2 项）；归一化临时 ID 后，检查名称、顺序与 99 张截图的名称、顺序、尺寸一致。两次认证 `team.task.claim_next` 参数完全相同：首次同 ID 从 `pending/manual` 修订 0 变为有负责人的 `in_progress/manual` 修订 1，界面读回「进行中」与负责人；第二次为 HTTP 200 内对应请求的 `-32020`，消息为 `team member already has an in-progress task`，没有 `result`。已有阻塞 auto 整行不动，拒绝前后完整任务数组相同。两次原生刷新合计 4 次同会话 Team 读取、零浏览器写入，派发、运行、完成与夹具计数均无增长。全程仍 16 次合成尝试（一次预期 503）、2 次探测，零页面或清理错误。52 项单测与四种能力组合的替身对照通过；未验收深测或旧 Core。

<a id="browser-smoke-team-claim-candidate"></a>

**停收领取候选的 Team 聚焦 Firefox 对照**：同源当前 Core、只停收该入口的临时 Core 和同一个 WebUI 可执行文件。两次都核实 Core 与 WebUI 为不同 PID，浏览器只读取当前会话；只在隔离认证夹具写入测试数据。当前构件的认领与忙拒绝不变。候选不公告领取，两处 `queue_stealing` 为 `false`，并在空闲成员有可领任务时对真实认证领取返回 `-32601`，原队列不变；默认步骤改由[同待办 ID 和当前修订显式指派](../../scripts/browser_smoke_team_queue.py#L77-L90)。
- 当前 24 项、候选 23 项通过。两边都读回同一任务、停止事件和空完成列表。当前的仅认领任务归还为无主 `pending`，修订 1→2；候选的显式指派仍是有主 `in_progress`，原修订 1，且没有归还消息。两个样本均无模型请求或探测。全接线的脚本单测仍要求 `team.task.save`，不再要求领取公告。完整默认旅程在进入 Team 前的审批详情检查超时，未改基线同样复现；此次只验收 Team 子段，不算完整默认旅程或实际切换。

<a id="browser-smoke-team-redispatch-journey"></a>

**默认 Team 正向重新入队（已拆出）**：公告 `team.task.redispatch` 时，[`exercise_team_queue_redispatch`](../../scripts/browser_smoke_team_queue.py#L93-L115)通过 `team.task.save` 两次保存无历史手动任务，并只读刷新；未公告则由主驱动检查旧 Core 的本地拒绝。拆分时主入口净减 19 行，旧 Core 分支、后续状态拒绝矩阵及深测未改。[源码合同](../../scripts/test_browser_smoke.py#L440-L461)分别检查主驱动的能力／旧 Core 分支和队列模块的三条正向断言。
- 同一对 Core/WebUI 的隔离默认 Firefox 前后各过 519 项（本段 2 项）；归一化临时 ID 后，检查名称、顺序和 99 张截图的名称、顺序、尺寸一致。两次真实认证 `team.task.save` 分别创建无主 `blocked/manual` 修订 0，以及用同 ID 和 `expected_revision=0` 变为 `pending/manual` 修订 1；没有确认凭据、`force` 或执行请求。原生队列同一行从「阻塞」到「待处理」，其负责人、原文和其他任务不变。两次刷新共 4 条同会话 Team 读取、零浏览器写入，无派发、运行、完成或本段模型／探测增量。全程仍 16 次合成尝试（一次预期 503）、2 次探测，零页面或清理错误；52 项脚本单测通过。未验收旧 Core 或深测。

<a id="browser-smoke-team-status-guard-journey"></a>

**默认 Team 禁止状态回退（已拆出）**：主驱动在 redispatch 分支之后调用 [`exercise_team_queue_forbidden_transitions`](../../scripts/browser_smoke_team_queue.py#L118-L155)。复用已有认领或显式指派；没有可复用任务时准备夹具。始终从三种状态核对六次拒绝、三次只读刷新。拆分时主入口净减 31 行，两条[源码断言](../../scripts/test_browser_smoke.py#L451-L461)改为检查队列模块；正向重新入队、旧 Core 分支、后续窄屏及深测未改。
- 同一对 Core/WebUI 上，原提交快照与拆分版的隔离默认 Firefox 各过 519 项（本段 3 项）；归一化临时 ID 后，检查名称与顺序、99 张截图的名称／顺序／尺寸相同，后续队列图实测 438×611。认证夹具只新建 `completed`、`cancelled` 两行，`in_progress` 复用已有认领；每种状态以原 ID、修订分别尝试 `pending`、`blocked`，六次均为对应 JSON-RPC 的 `-32020`、`team_task_redispatch_denied`／`status_not_blocked`，无 `result`。每组两次尝试前的真实列表与原生刷新读回的完整队列相同；三次刷新共 6 条同会话 Team 读取、零浏览器写入，活动与本段模型／探测计数不增。全程仍 16 次合成尝试（一次预期 503）、2 次探测，零页面或清理错误；52 项单测通过。
- 原提交首次已通过矩阵与 438px 检查，后来在知识库候选关系点击遇到失效节点；未改该路径，独立快照复跑完整通过，矩阵观测相同。无认领能力的分支仅作替身对照，未验收旧 Core 或深测。

<a id="browser-smoke-team-narrow-journey"></a>

**默认 Team 438px 只读队列（已拆出）**：[`exercise_narrow_team_queue`](../../scripts/browser_smoke_team_queue.py#L158-L186)读回阻塞任务，断言实际 CSS 宽度及卡片边界，保留滚动截图。拆分时主入口净减 27 行；两条[源码断言](../../scripts/test_browser_smoke.py#L451-L461)随实现迁移，个人计划、后续 Team 窄屏和深测未改。现行校准与恢复见下段。

- 同一套 Core/WebUI 前后各通过 519 项（本段 2 项）；归一化临时 ID 后，检查名称和顺序以及 99 张截图的名称、顺序和尺寸一致。实际 CSS 视口为 438×611，页面、抽屉、卡片的可视宽分别为 438、429、396 px，且各自等于滚动宽；阻塞卡片完整可见，无横向溢出。438×611 截图保留滚动，随后恢复桌面实际视口 1440×914 和原缩放。同会话唯一一次认证 `team.task.list` 与原生刷新读到同一完整队列；页面只发 `team.get` 和 `team.message.list`，无写入、无活动，本段模型请求、尝试和探测计数不变。全程 16 次合成尝试（含一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未验收旧 Core 或深测。

<a id="browser-smoke-team-viewport-restore"></a>

**Team 窄屏取景失败后恢复桌面**：[只读队列](#browser-smoke-team-narrow-journey)、[空闲活动](#browser-smoke-team-narrow-activity-journey)和主驱动内的[卡片回调 `capture_narrow_team_cards`](../../scripts/browser_smoke_default_journey.py#L301-L339)都用 [`narrow_viewport`](../../scripts/browser_smoke_viewport.py#L30-L42)。它调用 [`Browser.set_narrow_viewport`](../../scripts/browser_smoke_browser.py#L43-L55)校准实际 CSS 宽度；退出时按需还原缩放，即使还原报错也尝试恢复 1440×1000 外窗。修复前，前两处取景失败会跳过恢复，卡片批次在设置窄屏或还原缩放时报错也可能留下窄窗；修复不把失败取景记为通过。

[故障回归](../../scripts/test_browser_smoke_webui.py#L1008-L1038)分别中断队列读取和活动布局检查，验证原异常传出、缩放与桌面窗口均还原。卡片回调另经离线故障注入。复用同二进制的前次默认报告，隔离 Firefox 的 530 项检查同序通过，99 张 PNG 同名同序同尺寸，其中 9 张 Team 窄图均为 438×611（未比像素）。本项只改烟测，不改 Team 派发或产品布局。

<a id="browser-smoke-personal-plan-journey"></a>

**默认个人计划只读旅程。** [会话控制模块](../../scripts/browser_smoke_session_controls.py#L780-L823)检查任务页与页首条是否来自同一会话快照、提醒信息是否只读，以及未公告读取能力时的提示。[主驱动的调用顺序](../../scripts/browser_smoke_default_journey.py#L288-L299)是窄屏队列、`exercise_personal_plan`、共享黑板，再按能力进入空闲停止和活动区；个人计划接收同一能力快照。[源码合同](../../scripts/test_browser_smoke_webui.py#L121-L135)保留个人计划和活动各自的原生标签入口，也继续禁止旧控件。

- **拆分时的基线**：同一套 Core/WebUI 的隔离 Firefox 前后各通过 519 项（本段 4 项）；归一化临时 ID 后，检查名称和顺序、99 张截图的名称、顺序和尺寸一致。当前会话已有的 `session.plan.get` 回执为修订 0、0 项、提醒周期 600 秒；任务页显示空态，页首条隐藏，原生展开可见只读提醒。进入、展开、截图均未新增 RPC 或合成模型／探测请求。实际视口及图片为桌面 1440×914、窄屏 500×814（请求 438px，不等于实测）；页面、抽屉、面板均无横向溢出，随后恢复桌面。全程 16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测及 12 项既有计划视图单测通过；能力缺失分支另做等价步骤对照，未运行旧 Core 或深测。

- **窄图改为实测 438 CSS px**：[取景检查](../../scripts/browser_smoke_session_controls.py#L802-L823)把抽屉内已展开的提醒周期与所选会话的成功回执核对，再保存同一视口。隔离 Firefox 聚焦实测：当前配套显示「提醒周期：600 秒」，视口与 PNG 均为 438×611，无横向溢出，截图后恢复桌面。另用三种模拟回执验证：未公告能力时显示「未提供」且不读计划；已公告但缺周期字段时显示「不可得（旧 Core）」，值为 `null` 时显示「未记录」。四组均无计划写入、模型请求或探测。本次只运行个人计划片段，未重跑完整默认旅程，也未运行旧 Core。

<a id="browser-smoke-team-blackboard-journey"></a>

**默认 Team 共享黑板（已拆出）**：[`exercise_team_blackboard`](../../scripts/browser_smoke_team_blackboard.py#L8-L94)在拆分时原样承载隔离夹具的持锁写入、原生只读刷新／历史查询、前后对账和释放锁，主入口净减 75 行。主驱动在个人计划之后、空闲成员停止之前调用；专项内依 `team.board.history` 决定查历史还是核对禁用状态；不改变产品、协议或 [DEF-RT-15／DEF-RT-18 的既有状态](../01-functional-requirements/defects.md#23-runtimeprovider-协议上下文压缩与团队def-rt)。早期的只读修复与能力缺失实测见[原验收](#browser-smoke-team-blackboard-read)。

- 同一套 Core/WebUI 的隔离 Firefox 前后各通过 519 项（黑板 3 项）；归一化临时 ID 后，检查顺序、99 张截图的名称、顺序和尺寸一致。浏览器只发同会话的 `team.get`、`team.message.list` 和一次按 key 的 `team.board.history`，同一条目的修订 1 正文和修订 2 相对链接与认证回执一致；无写入、无链接目标请求。查询前后锁、条目、队列和活动不变；隔离客户端释放后，下一次既有读回确认为零锁且条目、队列和活动未变（锁数 1→1→0）。本段无模型／探测增量，全程 16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；有无历史能力的脚本分支用替身对照，未运行旧 Core 或深测。

<a id="browser-smoke-team-blackboard-passive-reads"></a>

**黑板观察窗口的后台只读同步（已修复）**：三份较早的默认 Firefox 失败记录均在成功的黑板历史请求后采集到同一批[会话后台对账](../../plugins/webui/static/events.mjs#L208-L249)读请求。旧断言使用全页 RPC 切片，这些读请求一旦进入窗口便使其失败。[现只读断言](../../scripts/browser_smoke_team_blackboard.py#L72-L88)在原 Team 读方法之外，仅额外接纳这 10 个明确只读方法；不按命名前缀或后缀放行，不忽略非 Team 写入或未知方法。`ssh.connections.list` 只列举[本地已配置元数据](../../src/core.rs#L2277-L2285)，不建立连接。历史仍须公告能力、按会话及 key 精确核对；原生刷新、资源计时的 `/rpc` 和零相对链接加载、前后快照及锁释放检查均保留。未改产品、夹具、超时或 DEF-RT-15／18 的状态。

- 聚焦回环 Firefox 通过原生黑板三项：观测到 5 条同会话 Team 只读 RPC 与 12 条同期后台读，按 key 的历史只读一次；无相对链接目标请求、模型请求、探测或页面错误。独立读回确认条目、队列、活动不变，锁数 `1→1→0`。同一快照上两版都接受干净读；重放两个较早失败记录中一致的 52 条方法记录（10 种后台只读），只有新版通过。黑板写入、获取锁、`session.submit`、未知 `.get`、未公告的历史调用以及相对链接资源六种反例仍拒绝。重放及负例只替换断言读取的临时遥测，不额外发 RPC 或请求资源。

- 用同一套隔离 Core/WebUI 按原入口运行默认 Firefox，一次通过全部 519 项；与既有通过基线相比，99 张截图的名称、顺序和尺寸一致。黑板仍为第 265–267 项，前后个人计划、空闲停止及后续资料库审批和证据检查均通过；保存修订仍为 438×611。全程 16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过，未运行旧 Core 或深测。

<a id="browser-smoke-team-idle-stop-journey"></a>

**默认 Team 空闲停止（已拆出）**：主驱动在公告 `team.completion.list` 时要求 `team.member.stop`，调用 [`exercise_idle_team_stop`](../../scripts/browser_smoke_team_activity.py#L9-L99)。失效后的自动读回与完成空态不变；仅认领任务按[原验收](#browser-smoke-team-idle-stop)归还，而显式指派原样保留。停止后的任务、队列及浏览器活动快照都供[既有 438px 检查](#browser-smoke-team-narrow-activity)使用。不触及[延后的成员暂停／更新／删除](../01-functional-requirements/defects.md#23-runtimeprovider-协议上下文压缩与团队def-rt)。

- 同一套 Core/WebUI 的隔离 Firefox 前后各通过 519 项（本段 2 项）；归一化临时 ID 后，检查名称与顺序、99 张截图的名称／顺序／尺寸一致。隔离客户端只停止一次同会话空闲成员，成员修订加一；同一手动任务修订 1→2，从进行中归还为无主待处理，其他行（含阻塞 auto）完全不变，恰一条已交付的归还系统消息。浏览器收到同成员的 `completion/stopped` 失效通知，不含 run／task／dispatch ID，随后自动读取；显式历史和认证前后读回均为空，没有持久 completion 或浏览器写入。下游桌面 1440×914、窄屏 438×611 的原检查和截图保持不变。本段无模型／探测增量；全程 16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过，未实跑旧 Core 或深测。

<a id="browser-smoke-team-narrow-activity-journey"></a>

**默认 Team 438px 活动区（已拆出）**：[`exercise_narrow_team_activity`](../../scripts/browser_smoke_team_activity.py#L102-L155)在同一能力分支消费停止回执，核对只读活动说明、完成空态、两种派发标签及持久快照，拍摄桌面／窄屏截图；窄屏共用[视口校准与恢复](#browser-smoke-team-viewport-restore)。拆分时主入口净减 52 行，后续卡片及自动派发未改。既有阈值与反例见[原验收](#browser-smoke-team-narrow-activity)，不改产品、协议或布局红线。

- 同一套 Core/WebUI 的隔离 Firefox 前后各通过 519 项；归一化临时 ID 后，检查名称和顺序、99 张截图的名称／顺序／尺寸一致。实际 CSS 视口为 438×611，页面、抽屉、活动区和任务区的可视宽等于各自滚动宽（438／429／397／397 px）；原生滚动逐项检查只读说明、`assignment manual`、`assignment auto` 和完成空态。空态与同会话既有 `limit=50` 的 HTTP 200 空回执一致。窄图 438×611 保留滚动，随后恢复 1440×914 的实际桌面视口和原缩放。布局段浏览器零 RPC；隔离客户端唯一一次 `team.get` 读回同样的 5 条队列及活动，无模型／探测增量。全程 16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过，未实跑旧 Core 或深测。

<a id="browser-smoke-team-auto-member-journey"></a>

**默认 Team 自动派发专用成员准备（已拆出）**：[主驱动](../../scripts/browser_smoke_default_journey.py#L341-L344)确认 `team.completion.list` 能力后，[配对旅程](#browser-smoke-team-auto-terminal-journey)先确认活动观察器可用，再调用 [`exercise_auto_terminal_member`](../../scripts/browser_smoke_team_auto_dispatch.py#L19-L38)。该函数只创建一次成员，调用传入的 `read_fixture_team_member` 原生刷新，再与持久成员列表对账；将创建回执、成员 ID 和视图交回后续自动任务。拆分时主入口净减 15 行，后续保存、派发、成功／503 结算及[原修复](#browser-smoke-team-auto-member)的产品语义未改。

- 同一套 Core/WebUI 的隔离 Firefox 前后各通过 519 项；归一化临时 ID 后，检查顺序及 99 张截图的名称、顺序和尺寸一致。本段认证夹具在同会话只创建一次，成员数 2→3，原生卡片按创建回执和独立列表对账同一 ID／修订 0、名称、上下文及「活跃／空闲」。浏览器只发成功的 `team.get` 与 `team.message.list`，没有写入或 `team.activity` 帧；原成员、负责人、5 条任务及原活动不变，`limit=50` 的完成回执为空。后续成功与预期 503 均继续使用该次创建的同一成员。本段无模型／探测增量；全程 16 次合成尝试（含一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未运行旧 Core 或深测。

<a id="browser-smoke-team-auto-admission-journey"></a>

**默认 Team 共享自动任务准入（已拆出）**：[首次成功](#browser-smoke-team-ready-auto)和[预期 503](#browser-smoke-team-auto-failure-admission)都调用 [`save_ready_auto_task`](../../scripts/browser_smoke_team_auto_dispatch.py#L41-L69)：认证保存后用主驱动传入的 `check_team_queue_task` 刷新原生队列，核对同会话和其他行。读回可为初始待处理、同成员认领或各自终态。拆分时主入口净减 27 行，两次的合成应答准备、能力门和后续结算未改。

- 沿用原提交的隔离默认报告，迁移后用同一套 Core/WebUI 实跑无额外插桩的 Firefox；前后各通过 519 项（准入两项），归一化临时 ID 后检查顺序及 99 张截图的名称、顺序、尺寸一致。两条任务各恰一次认证保存，HTTP 200 且 ID 对账，同会话内回执都为 `auto`／无依赖、无主待处理、修订 0；实际原生刷新按各自 ID 读到「已完成」和「阻塞」、修订 2。队列 5→6→7，其他行和先前成功记录不变；浏览器只读。两条持久完成记录分别为 `completed` 与 `failed`，同一专用成员、不同 run。全程 16 次合成尝试（含恰一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过，未运行旧 Core 或深测。

<a id="browser-smoke-team-auto-success-journey"></a>

**默认 Team 自动派发成功终态读回（已拆出）**：`exercise_auto_success_readback` 接续[成功准入](#browser-smoke-team-ready-auto)，[等待成员及负责人通知、刷新读回](../../scripts/browser_smoke_team_auto_dispatch.py#L72-L105)，并[交回预期修订、计数、run ID 和两份浏览器快照](../../scripts/browser_smoke_team_auto_dispatch.py#L193-L217)。拆分时主入口净减 137 行，原选择器、JavaScript 字面量、断言与[源码合同](../../scripts/test_browser_smoke.py#L809-L833)保留；[后续 438px 卡片](#browser-smoke-team-auto-narrow-journey)、计数报表和[受控 503](#browser-smoke-team-auto-failure-admission)顺序未改。

- 同一套隔离 Core/WebUI 的默认 Firefox 前后各通过 519 项（本段连续 4 项）；临时 ID 归一化后，检查顺序和 99 张截图的名称、顺序、尺寸一致。原生队列对账同任务从无主待处理修订 0 到无主已完成修订 2；一条派发和一条完成事件共享同会话、任务、成员、run 与派发 ID。显式 `team.completion.list(limit=50)` 返回 HTTP 200、唯一完成行，和 `team.get` 的近期完成完全一致，摘要及通知 ID 对账，已无活动派发或运行。合成成员与只读负责人通知各一次，没有重复派发、浏览器写入或新增探测；到此累计 7 次合成请求和 1 次探测。后续成功三图仍为 438×611；默认整程共 16 次合成尝试（含一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过，未运行旧 Core 或深测。

<a id="browser-smoke-team-auto-narrow-journey"></a>

**默认 Team 成功／503 的 438px 终态卡片（已拆出）**：[成功](#browser-smoke-team-auto-terminal-width)和[503](#browser-smoke-team-auto-failure-width)在各自结算后各调用一次 [`check_narrow_team_terminal_cards`](../../scripts/browser_smoke_team_auto_dispatch.py#L220-L269)，核对任务、近期活动和持久完成卡片，再用[共享卡片回调](#browser-smoke-team-viewport-restore)检查几何、保留滚动截图。拆分时主入口净减 46 行；现行[成员工具卡片](#browser-smoke-team-member-tool-journey)也复用该回调，不在终态助手内。原断言、只读回查及通知仅保存并排队的[源码合同](../../scripts/test_browser_smoke.py#L813-L825)保留，不改产品、协议或结算。

- 沿用原提交的隔离默认报告，迁移后以同一 Core/WebUI 实跑默认 Firefox，前后各通过 519 项（终态卡片 6 项）；99 张截图的名称、顺序和尺寸一致。成功与 503 各三张实为 438×611；页面、抽屉和卡片的可用／滚动宽度分别为 438/438、429/429、396/396，保留滚动后恢复桌面视口。原生终态卡片与同会话任务、run、近期及持久完成、通知 ID 对账；失败仍显示「阻塞」与 `http / http_status`，文案只证明通知已保存并排队。两段布局均零浏览器 Team RPC；既有认证 `team.get` 与 `team.completion.list(limit=50)` 回查确认持久队列、活动和完成不变，无模型／探测增量。成员工具图也保持 438×611；整程 16 次合成尝试（含一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过，未运行旧 Core 或深测。

<a id="browser-smoke-team-auto-failure-readback-journey"></a>

**默认 Team 受控 503 终态读回（已拆出）**：`exercise_auto_failure_readback` 接在[隔离准入](#browser-smoke-team-auto-failure-admission)之后，[等待第 8／9 次合成请求并原生刷新](../../scripts/browser_smoke_team_auto_dispatch.py#L272-L300)，在结算前后核对唯一失败完成，[交回预期修订、两组读取回执及 completion／run／dispatch 证据](../../scripts/browser_smoke_team_auto_dispatch.py#L491-L493)。拆分时主入口净减 211 行，桌面和 [438px 卡片](#browser-smoke-team-auto-failure-width)、后续计数与证据写盘未动；保留所有断言和 95 个字符串字面量，仅调整两条[源码合同](../../scripts/test_browser_smoke.py#L813-L825)的检查位置。未改产品、协议或夹具。

- 沿用同一套隔离 Core/WebUI 的基线，迁移后完整默认 Firefox 通过 519 项（本段 4 项），与基线的检查顺序及 99 张截图名称、顺序、尺寸一致。保存为无主 `pending` 修订 0；结算前后，按同 Team／会话发出的两对独立 `team.get` 与 `team.completion.list(limit=50)` 均为 HTTP 200，实见无主 `blocked` 修订 2、同一唯一 `failed` 行（`http / http_status`）和不变的先前成功行。失败行、通知 ID 与同任务／成员／run 的唯一派发及完成事件对账，无活动运行或重复认领、调用。预期 503 恰一次，并核实第 9 次请求是领导只读通知；到此仍为 9 次合成尝试、1 次探测，失败三图维持 438×611。全程 16 次合成尝试、2 次探测，无页面或清理错误。首跑同段读回也通过，之后在未改动的资料库关系按钮报 `StaleElementException`（已过 400 项）；用新隔离目录重跑通过，未改该流程。52 项脚本单测通过，未运行旧 Core 或深测。

<a id="browser-smoke-team-auto-terminal-journey"></a>

**默认 Team 自动终态配对旅程（已收拢）**：[主驱动](../../scripts/browser_smoke_default_journey.py#L341-L350)保留能力门和共享取景回调；[配对助手](../../scripts/browser_smoke_team_auto_dispatch.py#L496-L889)按原顺序串起[成员准备](#browser-smoke-team-auto-member-journey)、[准入](#browser-smoke-team-auto-admission-journey)、[成功](#browser-smoke-team-auto-success-journey)、[受控 503](#browser-smoke-team-auto-failure-readback-journey)和[两组窄卡](#browser-smoke-team-auto-narrow-journey)。在接入插件重启清空浏览器观察记录前，[写盘并复读](../../scripts/browser_smoke_team_auto_dispatch.py#L767-L829)两组原始回执和事件，再把同一成员和累计九次模型请求交给下一段成员工具。主驱动净减 374 行，不改产品、夹具或报告结构。

- 同构件的改后隔离默认 Firefox 退出 0。与保留基线对账（未重跑基线），归一化临时 ID 后 537 项检查同名同序，99 张图同名同序同尺寸，自动终态六张窄图仍为 438×611。两笔认证保存均为 HTTP 200、无主 `pending` 修订 0；两条任务分别无主 `completed`／`blocked` 修订 2，各一条派发和完成，同一成员、不同任务和运行。独立只读回执与持久完成及通知 ID 对账；ID 只证明保存并排队，第 7／9 次请求另核对合成只读通知，不声称实际送达。全程 16 次合成尝试（恰一次预期 503）、2 次探测，无页面或清理错误；190 项脚本测试通过、1 项跳过。未运行旧 Core 或深测。

<a id="browser-smoke-team-member-tool-journey"></a>

**默认 Team 显式成员工具与活动（已拆出）**：[主驱动](../../scripts/browser_smoke_default_journey.py#L346-L353)在受控 503 之后、资料库之前，只有同时公告 `team.member.tools` 和 `team.completion.list` 才打开 Team 面板并调用 [`exercise_member_tools`](../../scripts/browser_smoke_team_activity.py#L158-L165)。该函数核对认证调用和只读活动，拍摄[桌面与 438px 卡片并交回累计模型请求数](../../scripts/browser_smoke_team_activity.py#L271-L280)；面板能力门有[源码合同](../../scripts/test_browser_smoke.py#L553-L561)。拆分时主入口净减 117 行，窄屏回调及计数器仍共用；未新建夹具或报告结构，不改产品或协议。

- 同一套隔离 Core/WebUI 的完整默认 Firefox 前后各通过 519 项（本段连续 4 项）；99 张截图的名称、顺序与尺寸一致。同 Team／会话里仍仅有一次认证 `team.member.invoke(tools: true)`：第 10／11 次合成请求，回执为同一专用成员的 2 步、2 次请求、1 个工具；新 run 无任务或派发绑定，只有一条无通知的持久完成，之前的成功／503 完成及队列不变。同 run 的 `file.read` 只显示 `result / effect=none` 等元数据，不显示文件名、正文或写控件。浏览器只读；本段前后各观察到 3 次 `team.get`，[异步跟随的消息列表](../../plugins/webui/static/views/team.mjs#L745-L771)分别观察到 3 次和 2 次，拆分前同一源码已有两种计数。窄屏图仍为 438×611，布局期间零浏览器 Team RPC。累计到本段为 11 次合成请求、1 次探测；整程 16 次尝试（恰一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；不增加资料库写入验收，未运行旧 Core 或深测。

<a id="browser-smoke-kb-workspace-basics-journey"></a>

**默认工作区资料库基础旅程（已拆出）**：[基础助手](../../scripts/browser_smoke_kb_workspace.py#L10-L94)原样承载原生资料库首读、分类创建／CAS 改名／空父级移动、标签创建与条目创建／打开／更新，主入口净减 81 行。[调用点](../../scripts/browser_smoke_webui.py#L3842)仍紧接 Team，原样把分类／标签 ID 交还[后续列表及搜索](#browser-smoke-kb-filtered-search-journey)。不动审核、全局资料库和按需加载场景，不加夹具、校验层或兼容模式；不改产品与 [S-2 的 KB 保留范围](tier3-slimming-plan.md)。

- 同一套 Core/WebUI 的完整默认 Firefox 前后各通过 519 项（本段连续 6 项），99 张截图的名称、顺序和尺寸一致。后续审核、分类／标签过滤及按标签搜索仍通过。聚焦回环前后各通过 9 项（含 3 项准备）；归一化临时 ID 后，37 条工作区 KB RPC 的方法、顺序与参数一致，均为 HTTP 200，只有原 6 次写请求。同一分类按实际 CAS 回执修订 `1→2→3`（移动请求指定空父级，分类原已在根）；创建条目省略 `confidence`，读回默认 `0.5`，提交未改内容的更新后修订仍为 `1`。原生页面显示标签名，编辑字段和写请求仍使用同一标签 UUID；三次独立认证只读确认分类、标签及条目与浏览器回执一致。聚焦无合成模型请求、探测、页面或清理错误；完整默认仍为 16 次合成尝试（含一次预期 503）及 2 次探测。52 项脚本单测通过，未运行旧 Core 或深测。

<a id="browser-smoke-kb-workspace-first-approval-journey"></a>

**默认工作区资料库首条审核（已拆出）**：[首条提案助手](../../scripts/browser_smoke_kb_workspace.py#L97-L157)原样承载队列读回、正文候选差异和原生批准，主入口净减 58 行。[能力门和原计数基线](../../scripts/browser_smoke_webui.py#L3848-L3852)留在原位；助手交还同一条目 ID，后面的[关系审批](#browser-smoke-kb-graph-relations-journey)继续用它。[修订详情](#browser-smoke-kb-workspace-saved-revision-journey)、[显式拒绝](#browser-smoke-kb-workspace-rejection-journey)、[陈旧审批](#browser-smoke-kb-workspace-stale-approval-journey)和证据等仍按原顺序运行。未增加校验、夹具或兼容分支，不改产品或人工审核边界。

- 同一套隔离 Core/WebUI 的默认 Firefox 前后各通过 519 项（本段连续 8 项）；99 张截图的名称、顺序和尺寸一致，后续保存的修订详情、拒绝、陈旧审批及关系仍通过。两次聚焦各通过 17 项（含 9 项准备）；审核窗口仅有工作区的 `kb.proposal.create` 和 `kb.proposal.approve`，均为 HTTP 200。创建用 `base_revision=1`，只提交正文候选，不发 `expected_revision` 或 `candidate_digest`；独立认证读回确认待审时 active 条目完整不变，审核区渲染当前与候选正文。原生点击按提案 `expected_revision=1` 批准，独立读回与浏览器回执相符：同一 active 条目 `1→2`，提案 `pending_review→approved`、`applied_revision=2`，Core 摘要不变；页面状态与编辑字段读回新值，无额外 `kb.item.update`。聚焦无模型请求或探测；整程仍为 16 次合成尝试（含一次预期 503）、2 次探测，前后均无页面或清理错误。52 项脚本单测通过；未运行旧 Core 或深测。

<a id="browser-smoke-kb-workspace-saved-revision-journey"></a>

**默认工作区资料库保存修订（已拆出）**：[保存修订助手](../../scripts/browser_smoke_kb_workspace.py#L160-L216)在拆分时原样承载显式打开、按指纹读取原文、窄屏截图、尺寸恢复与关闭清屏，主入口净减 29 行。[调用点](../../scripts/browser_smoke_webui.py#L3834-L3838)仍在原能力门内，介于首条批准和拒绝候选之间。保留[保存变更与批准版本引用契约](m1-contract.md#kb-revision-detail)；拆分未合并批准与历史，也未改产品、夹具或截图参数。

- 同一套隔离 Core/WebUI 的完整默认 Firefox 前后各通过 519 项（本段连续 5 项），99 张截图的名称、顺序和尺寸一致。两次聚焦各通过 22 项（含 17 项准备）：闲置无读取，点历史行仅发一次工作区 `kb.revision.get`，显式点原文才发一次 `kb.revision.content`，均为 HTTP 200，独立认证读回与浏览器回执一致。所选修订 `seq=2` 显示保存的正文前后值和同一提案的 `applied_version_reference`，保留「不能据此认定」提示；原文用同一记录 ID 与指纹，请求从 `offset=0` 开始，实收 91 字节、`eof=true`，重算 SHA-256 一致。关闭恢复桌面窗口并清空内容，条目和提案全过程不变。窄屏检查和 PNG 实际为 500 CSS px、500×814、无水平溢出；虽曾请求 438px，此处的拆分对照不计作 [真实 438px 验收](#browser-smoke-kb-saved-revision-438)。聚焦零模型请求和探测；整程仍为 16 次合成尝试（一次预期 503）、2 次探测，前后无页面或清理错误。52 项脚本单测通过，未运行旧 Core 或深测。

<a id="browser-smoke-kb-saved-revision-438"></a>

**保存修订的真实 438px 取景（已修正）**：[本段取景](../../scripts/browser_smoke_kb_workspace.py#L187-L216)共用 Team 已有的 [Firefox 视口校准](../../scripts/browser_smoke_browser.py#L43-L55)；直接请求 438px 被 Headless Firefox 钳到 500px 时，584px 外窗配合 4/3 的浏览器缩放得到实际 438 CSS px。分别滚动到保存的正文差异与原文，验证两处可读、页面与详情无横溢；[保留原文滚位的 PNG](../../scripts/browser_smoke_browser.py#L299-L323)用实际视口核对字节头。退出恢复桌面并关闭清空，此过程不读写资料库。不改产品 CSS、协议或[布局红线](webui-aesthetic-plan.md#绝不可触碰的-4-条测试--烟测契约红线)。

- 同一套隔离 Core/WebUI 的完整默认 Firefox 前后各通过 519 项，99 张截图的名称和顺序一致；只有本段第 312 项检查和对应 PNG 的尺寸有意改变（500×814 → 438×611），已验收的 Team 窄屏及后续旅程不变。聚焦通过 22 项：`matchMedia` 验证实际 438 CSS px，正文差异与 91 字节原文各在可读的滚位，无横溢；截图保留原文滚位，预期宽度错误设为 500px 时拒绝落图。取景与关闭零新增 KB RPC；先前显式详情／原文读取仍各一次，独立读回确认两次回执、条目和提案未变。恢复 1440×914 的实际桌面视口，关闭清空。聚焦零模型请求和探测；整程仍为 16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过，未运行旧 Core 或深测。

<a id="browser-smoke-kb-workspace-rejection-journey"></a>

**默认工作区资料库显式拒绝（已拆出）**：[拒绝助手](../../scripts/browser_smoke_kb_workspace.py#L219-L247)保留原正文候选、显式刷新和选择待审卡片、按提案修订拒绝与 active 条目回读，主入口净减 26 行。[调用](../../scripts/browser_smoke_webui.py#L3834-L3838)仍在原能力门内，使用原更新计数基线，在保存修订之后、[陈旧审批](#browser-smoke-kb-workspace-stale-approval-journey)之前。保留[候选与拒绝不产生正式修订](m1-contract.md#kb-revision-history)的边界；不改产品、协议、夹具或断言，后续审批和证据仍按原序。

- 同一套隔离 Core/WebUI 的完整默认 Firefox 前后各通过 519 项，99 张截图的名称、顺序和尺寸一致；显式拒绝仍是第 314 项，前序 438×611 修订取景及后面的外部编辑、陈旧审批和证据门均通过。两次聚焦各有 5 条工作区浏览器 RPC，依次为创建、刷新列表、读取提案、读取条目、拒绝，均为 HTTP 200；只有创建与拒绝写入。创建按 `base_revision=2` 仅提交正文候选；原生拒绝发送同一新提案 ID、`expected_revision=1` 和用户原因，待审提案修订 `1→2`、状态 `rejected`、`applied_revision` 为空。每侧 11 次独立认证读取证实待审和拒绝后同一 active 条目（正文、修订 `2`）、两条正式历史及先前批准提案逐字段不变。待审卡片与拒绝后详情按原页面读回，无额外 `kb.item.update`，聚焦无模型请求或探测。完整首跑在未改动的 Team 黑板断言处提前超时；聚焦退出后在独立目录串行复验通过，不修改前置断言。完整通过的运行仍为 16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过，未运行旧 Core 或深测。

<a id="browser-smoke-kb-workspace-stale-approval-journey"></a>

**默认工作区资料库陈旧审批（已拆出）**：[陈旧审批助手](../../scripts/browser_smoke_kb_workspace.py#L250-L283)原样承载创建第三条正文候选、显式更新 active 条目、原生批准冲突及要求重新读取的检查，主入口净减 31 行。[调用](../../scripts/browser_smoke_webui.py#L3833-L3838)仍在原 `kb.proposals` 能力门内，紧接显式拒绝并使用同一计数基线。主入口仍检查[证据能力门](../../scripts/browser_smoke_webui.py#L3839-L3846)，[首条证据助手](#browser-smoke-kb-workspace-first-evidence-journey)在门内重读并拒绝同一待审提案；不改变[提案修订与 active 基准的 CAS 契约](m1-contract.md#kb-proposals)、产品、夹具、等待或断言。

- 两次隔离 Firefox 在各自原始流程均通过外部编辑与陈旧审批两条内建检查。规范化临时 ID 和时间后，三次写尝试的顺序、参数与回执一致：创建同一条目的正文待审候选（`base_revision=2`），更新 active（`expected_revision=2`），再原生点击批准（提案 `expected_revision=1`）。三次均为 HTTP 200，最后一次返回 JSON-RPC `kb_proposal_base_mismatch`、`current_revision=3`，无成功结果或重试。每侧 19 次独立认证只读确认 active 及正式历史 `2→3` 只来自显式编辑，失败后标题、正文和历史不变，候选仍待审（base 2／rev 1），前序已批准、已拒绝提案不变。页面提示重新读取并禁用批准，重读入口仍可用；聚焦未做后续清理，无模型请求或探测。采证脚本的附加点击计数和后台只读分类各有误报，保留其失败报告，前后对照使用原始回执和快照。

- 同一套隔离 Core/WebUI 的完整默认 Firefox 与既有基线各通过 519 项，99 张截图的名称、顺序和尺寸一致，保存修订仍为 438×611。第 315–316 项仍位于显式拒绝与第 317 项证据能力门之间；后续原生重读、拒绝清理与证据新增、修改、省略、清空均通过。两次完整尝试停在更早的 [Team 黑板观察检查](#browser-smoke-team-blackboard-passive-reads)；最终复验仍运行原判定，且仅在失败时采样的诊断未触发。成功的完整运行仍为 16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未运行旧 Core 或深测。

<a id="browser-smoke-kb-workspace-first-evidence-journey"></a>

**默认工作区资料库首条证据审批（已拆出）**：[首条证据助手](../../scripts/browser_smoke_kb_workspace.py#L286-L317)原样承载重读并拒绝陈旧待审提案、添加一条不带 ID 的证据候选、原生批准，主入口净减 29 行。[`kb.proposals` 下的证据能力检查与分支](../../scripts/browser_smoke_webui.py#L3842-L3849)仍根据 `kb.observe.summary.proposal_candidate_fields` 决定入口；未公告时仍走原有分支。后续[同 ID 修改审批](#browser-smoke-kb-workspace-evidence-modification-journey)、[省略证据审批](#browser-smoke-kb-workspace-evidence-omission-journey)、[显式清空审批](#browser-smoke-kb-workspace-evidence-clear-journey)、[恢复标题与桌面取景](#browser-smoke-kb-workspace-title-restore-journey)及[重选已拒绝记录](#browser-smoke-kb-workspace-rejected-reselect-journey)已另行拆出。保留[证据候选由原生审批应用、ID 由 Core 分配](m1-contract.md#kb-proposals)的边界；不改产品、S-2、夹具、等待或校验。

- 同一套隔离 Core/WebUI 的聚焦前后各通过两条目标检查。各有一次原生浏览器重读及 17 次独立认证读取：同一陈旧候选仍为 base 2／rev 1／待审，随后按提案修订拒绝为 rev 2，未应用。目标阶段只有 `kb.proposal.reject → kb.proposal.create → kb.proposal.approve` 三次写入，均为 HTTP 200；无 `kb.item.update` 或直接证据写入。创建以 active 修订 3 为基准，仅提交一行 `kind`、`locator`、`excerpt`、`captured_at`（固定采集时间），不带证据 ID。拒绝与候选待审期间 active 和三条正式历史不变；原生批准后 Core 给唯一证据行分配 UUID，批准回执与独立回读一致，active 仅 `3→4` 并新增一条正式历史。两侧归一化回执和五阶段快照一致，无模型请求、探测、页面或清理错误。

- 完整默认 Firefox 对照复用同一 Core/WebUI 的已通过基线，前后各通过 519 项，99 张截图的名称、顺序和尺寸一致。首条证据仍为第 318–319 项，第 317 项能力门与第 320–333 项下游断言均通过，Team 黑板读取覆盖也不变。保存修订截图仍为 438×611；当时证据编辑器窄屏 PNG 为 500×814（[随后校正](#browser-smoke-kb-evidence-editor-438)），桌面 PNG 为 1440×914。合成夹具仍为 16 次尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未运行旧 Core 或深测。

<a id="browser-smoke-kb-evidence-editor-438"></a>

**已填充证据编辑器的真实 438px 取景**：[本段](../../scripts/browser_smoke_kb_workspace.py#L327-L348)复用[Firefox 视口校准](../../scripts/browser_smoke_browser.py#L43-L55)，通过 `innerWidth` 和 `matchMedia` 验证实际为 438 CSS px。在设置面板内将已填充行的控件区居中，检查四个表单控件都在可见区域内，主文档、面板和编辑器无横溢；[截图](../../scripts/browser_smoke_browser.py#L299-L323)保留滚位并用实测视口核对 PNG 头，随后恢复桌面。只修这一张已填充编辑器的窄屏取景，不动另外两张资料库窄屏图、候选的提交／审批、产品 CSS 或[视觉红线](webui-aesthetic-plan.md#绝不可触碰的-4-条测试--烟测契约红线)。

- 同一套隔离 Core/WebUI 的聚焦前后各通过 28 项（27 项准备、1 项目标）。旧检查虽通过，实测视口及 PNG 同为 500×814，精确 438px 媒体查询不成立。一次校准后按整行居中的试跑测到 438 CSS px，但最后一格被面板底边裁切，检查正确拒绝且未写图。改为居中控件区后，取景实测为 438×611、精确媒体查询成立，四个控件横向无裁切、纵向均在面板范围内，截图前后滚位不变。11 个受控断言反例（含旧宽度、横溢与实测裁切）均被拒绝。
- 两侧均恢复 1440×914 和缩放 1，同一行仍保留只改 locator 的四个草稿值。每侧四次独立认证读回确认 active 修订 4 的 Core 证据 ID、原 locator 和四条正式历史均不变。取景段无浏览器 `kb.*` 调用；聚焦无模型请求、探测、页面或清理错误。

- 完整默认 Firefox 与同二进制的已通过基线各为 519 项、99 张截图，检查及图名顺序不变。第 320 项现在真正覆盖 438px；只有已填充编辑器这一张 PNG 从 500×814 改为 438×611。保存修订仍为 438×611，后续证据和评审详情两张窄屏图仍为 500×814；原证据能力、同 ID 修改／审批、省略、清空及后续读回均通过。合成夹具 16 次尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未运行旧 Core 或深测。

<a id="browser-smoke-kb-workspace-evidence-modification-journey"></a>

**默认工作区资料库同 ID 证据修改审批（已拆出）**：[修改助手](../../scripts/browser_smoke_kb_workspace.py#L320-L367)原样承载修改同一证据行的 locator、两张编辑器截图和桌面恢复、创建待审候选与原生批准，主入口净减 50 行。[调用](../../scripts/browser_smoke_webui.py#L3835-L3848)仍在 `kb.proposals` 及 evidence 两层能力门内，紧接首条证据批准。保留[真实 438px 取景](#browser-smoke-kb-evidence-editor-438)及[已有证据 ID 必须属于目标、批准前不改 active 的契约](m1-contract.md#kb-proposals)。两条缺能力分支、后续[省略证据审批](#browser-smoke-kb-workspace-evidence-omission-journey)、[显式清空审批](#browser-smoke-kb-workspace-evidence-clear-journey)及恢复标题／重选行为保持原样；不改产品、S-2、夹具或断言。

- 固定同一 Core/WebUI 的两次隔离 Firefox 各通过 30 项（27 项准备、3 项目标）。桌面 PNG 为 1440×914，窄屏实测为 438 CSS px／PNG 438×611；四控件完整可见且取图不改变滚位，恢复 1440×914、缩放 1 后仍是同一行草稿。取景无浏览器 `kb.*` 请求。
- 两侧各 10 次独立认证读回。浏览器仅原生创建和批准两次 KB 写入，均为 HTTP 200，无直接证据写入或 `kb.item.update`。创建以 active 修订 4 为基准，提交仅含一行证据的候选，保留 Core 原 ID、只改 locator；待审时 active 与四条历史不变。按提案 `expected_revision=1` 原生批准后，同一提案修订 2／`applied_revision=5`，active `4→5`，原行所有其他字段保留；仅新增一条只含证据变更的正式修订，旧历史逐字段不变。归一化临时 ID、时间及绑定 ID 的摘要后，前后回执和快照一致；无模型请求、探测、页面或清理错误。

- 完整默认 Firefox 复用同一 Core/WebUI 的已通过基线，前后各 519 项、99 张 PNG；检查和图名顺序、尺寸一致。目标仍是第 320–322 项，证据编辑器与保存修订仍为 438×611；第 317 项能力门、后续第 323–333 项及 Team 黑板读取均按原序通过。合成夹具 16 次尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未运行旧 Core 或深测。

<a id="browser-smoke-kb-workspace-evidence-omission-journey"></a>

**默认工作区资料库省略证据审批（已拆出）**：[省略证据助手](../../scripts/browser_smoke_kb_workspace.py#L370-L387)原样承载改标题、创建不带 `evidence` 的候选、原生批准与生效证据保留检查，主入口净减 15 行。[调用](../../scripts/browser_smoke_webui.py#L3837-L3851)仍在原 `kb.proposals` 和证据两层能力门内，紧接同 ID 修改批准；随后执行[显式空数组清空](#browser-smoke-kb-workspace-evidence-clear-journey)、[标题恢复](#browser-smoke-kb-workspace-title-restore-journey)和[重选](#browser-smoke-kb-workspace-rejected-reselect-journey)；后续窄屏流程仍在主入口。保留[省略字段不改证据、`[]` 才清空的契约](m1-contract.md#kb-proposals)；不改产品、能力降级、等待、夹具或截图。

- 固定同一 Core/WebUI 的聚焦前后各完成 32 条原有烟测检查（30 条准备、2 条目标），每侧 10 次独立认证读取。浏览器只有原生创建和批准两次资料库写入，均为 HTTP 200。创建指定生效修订 5，候选只有 `title`，不含 `evidence`（也未传 `[]` 或 `null`），待审不改生效条目与五条正式历史。按 `expected_revision=1` 批准后，同一提案为修订 2、`applied_revision=6`；同一条目 `5→6`，只新增一条标题变更历史，原历史和整个证据行（含 Core ID、locator 与时间）不变，无直接证据或条目写入。
- 待审和批准后的页面均明确提示「未提供 evidence 字段；保留 active 证据 1 条」。改前的采证器误把它当成不该有的卡片而退出失败，保留原报告并离线按实际文案重验原始数据；改后退出 0。前后归一化后的请求、回执及快照一致，前置 438×611 窄屏和 1440×914 桌面取景不变，无模型请求、探测、页面或清理错误。共享构建路径变更后，改后从同哈希的两个封存副本运行，没有混用不同代际的结果。

- 完整默认 Firefox 与已通过的同哈希基线各为 519 项、99 张 PNG；检查、图名、顺序和尺寸一致。目标仍为第 323–324 项；前置真实 438×611 取景、后续显式清空及第 325–333 项按原序通过。合成夹具 16 次尝试（一次预期 503）、2 次探测，无页面或清理错误。旧对照器初次仍看共享构建路径，改为核验封存路径后只离线重比工件，未重跑浏览器。52 项脚本单测和文档检查通过；未运行旧 Core 或深测。

<a id="browser-smoke-kb-workspace-evidence-clear-journey"></a>

**默认工作区资料库显式清空证据审批（已拆出）**：[清空证据助手](../../scripts/browser_smoke_kb_workspace.py#L390-L408)原样承载启用候选、移除唯一草稿行、创建显式 `evidence: []` 的候选、原生批准与生效证据清空检查，主入口净减 16 行。[调用](../../scripts/browser_smoke_webui.py#L3837-L3852)仍在原两层能力门内，紧接省略证据的批准。随后是[标题恢复及桌面取景](#browser-smoke-kb-workspace-title-restore-journey)和[重选已拒绝记录](#browser-smoke-kb-workspace-rejected-reselect-journey)。保持[字段省略保留证据、显式空数组只在批准后清空](m1-contract.md#kb-proposals)的区别；不改产品、能力缺失分支、夹具、等待或断言。

- 同哈希 Core/WebUI 的两次隔离 Firefox（网络命名空间仅有回环）各通过 34 项（32 项准备、两项目标），各有 10 次独立认证读取。浏览器从候选草稿中移除带既有 Core ID 的唯一一行后，仅发出 `kb.proposal.create` 与 `kb.proposal.approve` 两次成功写入（HTTP 200），无直接证据或条目写入。创建以同一条目的修订 6 为基准，候选只有 `evidence: []`；待审时页面显示将移除一条证据，但生效条目与原六条正式历史保持不变。原生批准按 `expected_revision=1` 提交，同一提案变为修订 2、`applied_revision=7`；生效条目 `6→7`、证据清空，页面显示「无 evidence」。独立读回与回执一致，只新增一条记录证据清空的正式修订，旧历史及其余业务字段不变。两侧归一化对照一致，无模型请求、探测、页面或清理错误。

- 完整默认 Firefox 复用同哈希的已通过基线，前后各 519 项、99 张 PNG；归一化临时会话和授权 ID 后，检查、图名、顺序和尺寸一致。目标为第 325–326 项，之前省略证据与后续第 327–333 项仍按原序通过；已填充证据编辑器与保存修订仍为 438×611。合成夹具 16 次尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未运行旧 Core 或深测。

<a id="browser-smoke-kb-workspace-title-restore-journey"></a>

**默认工作区资料库清空证据后恢复标题（已拆出）**：[标题恢复助手](../../scripts/browser_smoke_kb_workspace.py#L411-L420)原样承载清空审批后以原生更新把同一条目的标题恢复为 `Smoke knowledge item external`、等待空证据回执，并打开空证据候选区取原桌面图；主入口净减 7 行。[调用](../../scripts/browser_smoke_webui.py#L3837-L3853)保留两层能力门，紧接清空审批。[重选已拒绝记录](#browser-smoke-kb-workspace-rejected-reselect-journey)紧随其后，窄屏、列表和搜索仍在主入口。不加检查，不改产品、夹具、等待或截图参数。

- 两次同哈希、仅回环的隔离 Firefox 均完成 34 项原有准备检查和原有回执等待，本段未增加 `ui.check`。每侧独立认证读取 6 次；浏览器仅有一次原生 `kb.item.update` 写入（HTTP 200）和 6 次原有读取。写入对同一条目发送 `expected_revision=7`，表单其余字段取原值，标签按原 UUID 提交，不带证据字段。读回与回执一致，同条目 `7→8`、证据仍为空，清空提案及原七条历史不变；只新增一条 `changed.title` 正式历史。没有证据或提案写入，也无模型请求、探测、页面或清理错误。

- 两张原桌面 PNG 实测均为 1440×914，可见恢复后的历史标题、active 证据 0 条、启用的空候选及添加／重置按钮；紧随截图的 DOM 和后续稳定状态均为空，图未做像素级比对。完整默认 Firefox 对照前后各 519 项、99 张 PNG，检查和图名、顺序、尺寸一致；第 326 项清空和之后第 327–333 项（含列表筛选和实际搜索命中）按原序通过。合成夹具 16 次尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未运行旧 Core 或深测。

<a id="browser-smoke-kb-workspace-rejected-reselect-journey"></a>

**默认工作区资料库重选已拒绝提案（已拆出）**：[重选助手](../../scripts/browser_smoke_kb_workspace.py#L423-L432)原样承载切到「已拒绝」、打开先前发生生效修订冲突、随后显式拒绝的同一已存提案，以及原有列表和候选正文差异等待；主入口净减 7 行。[调用](../../scripts/browser_smoke_webui.py#L3837-L3854)仍在两层能力门内，紧接标题恢复及桌面取景。当次拆分未动后续[审核](#browser-smoke-kb-review-438)和[证据布局](../../scripts/browser_smoke_webui.py#L3870-L3882)、列表、搜索或缺能力分支；不改产品、夹具、等待或截图。

- 两次同哈希、仅回环的隔离 Firefox 各完成 34 项准备检查和原有两次等待；重选只发出 `kb.proposal.list(status=rejected)` → `kb.proposal.get` → `kb.item.get`（均为 workspace、HTTP 200），没有写入、新 `ui.check` 或新取景。每侧前后各 5 次独立认证读确认：打开的是此前显式拒绝的同一提案（rev 2、base 2，未生效），两条拒绝记录及列表、active rev 8 的标题／正文／空证据和 8 条正式历史均逐字段不变。正文差异已写入详情 DOM，批准／拒绝禁用；审核父区仍折叠，可见性由后续公共段验证。无模型请求、探测、页面或清理错误。

- 完整默认 Firefox 前后各 519 项、99 张 PNG，检查顺序、截图名称顺序及尺寸一致（未做像素比对）；第 326–333 项按原序通过，含第 328 项的正文差异可见且可达、第 333 项的搜索命中。当时审核详情 PNG 为 500×814（[随后单独校正](#browser-smoke-kb-review-438)）；填充证据编辑器与正式修订详情仍为 438×611。合成夹具 16 次尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未运行旧 Core 或深测。

<a id="browser-smoke-kb-review-438"></a>

**工作区资料库审核队列与详情的真实 438px 取景（已校正）**：[公共审核段](#browser-smoke-kb-review-layout-journey)复用[既有 Firefox 视口校准](../../scripts/browser_smoke_browser.py#L43-L55)。两条原检查现在要求 `innerWidth` 和精确媒体查询都为 438 CSS px；在设置面板内分别定位同一已拒绝提案的队列卡片与正文差异，保留无横溢检查。PNG 保留滚位，与实测视口校对；退出该段后恢复后续证据和条目取景使用的原窄窗。不改产品 CSS、能力门、读写或[视觉红线](webui-aesthetic-plan.md#绝不可触碰的-4-条测试--烟测契约红线)。

- 同哈希、仅回环的聚焦 Firefox 前后各通过 34 项准备检查及原 2 项目标检查。旧检查虽通过，两张图和实际视口均为 500×814，精确媒体查询不成立；改后两图均为 438×611，目标卡片及当前／候选正文均在设置面板可见范围内，中心命中且截图不改变滚位。将视口恢复为 500×814 后，两条新断言都拒绝。桌面图仍为 1440×914。

- 两次有效运行的布局段无浏览器 RPC、模型请求、探测、页面或清理错误。每侧在布局前后各 5 次独立认证读回；两条拒绝记录及列表、active rev 8 条目和 8 条正式历史逐字段不变。

- 同一套隔离 Core/WebUI 的完整默认 Firefox 前后各通过 519 项检查、生成 99 张 PNG；检查与图名的顺序一致，仅这两张 PNG 的尺寸从 500×814 变为 438×611。证据取景及第 329–333 项（含列表和搜索）保持原口径。首跑已通过本段和后续搜索，随后在未改动的关系清空步骤遇到按钮元素失效；保留原报告，原样复跑完整通过。复跑仍为 16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过，未运行旧 Core 或深测。

<a id="browser-smoke-kb-viewport-handoff"></a>

**资料库取景结束后恢复哪种窗口**：[审核队列和详情](../../scripts/browser_smoke_kb_workspace.py#L435-L474)拍完后要把 **438×900 外窗**交给[空证据视图](../../scripts/browser_smoke_kb_workspace.py#L477-L504)，后者拍完才恢复 **1440×1000 桌面外窗**。保存修订、证据编辑器、标签列表和[设置弹窗取景助手](../../scripts/browser_smoke_kb_layout.py#L6-L18)也都返回桌面。六处现共用[同一段清理](../../scripts/browser_smoke_viewport.py#L30-L42)：进入窄屏或还原缩放失败时，仍尝试设置各自的退出外窗。外窗尺寸不当作截图的 CSS 尺寸。

[回归用例](../../scripts/test_browser_smoke_webui.py#L983-L1018)覆盖原生窄宽、Firefox 钳制后的缩放，以及准备、检查和缩放还原三个失败点。复用同二进制的前次默认报告：530 项检查同序通过，99 张 PNG 同名同序同尺寸（未比像素）。本次覆盖的六张工作区窄图仍为 438×611；当时另一张普通标签图仍是 500×814，不算作 438px 验收；后来单独[校正了编辑器取景](#browser-smoke-kb-tagged-editor)。未改产品、审批或搜索行为。

<a id="browser-smoke-kb-review-layout-journey"></a>

**默认工作区资料库公共审核取景（已拆出）**：[审核布局助手](../../scripts/browser_smoke_kb_workspace.py#L435-L474)原样承载打开审核区、桌面图、真正 438 CSS px 的队列／所选提案差异两项检查和两张窄图，以及[恢复缩放和原窄窗](#browser-smoke-kb-viewport-handoff)。主入口净减 42 行；[原位调用](../../scripts/browser_smoke_webui.py#L3368)仍在两个能力分支之后、[候选证据布局](#browser-smoke-kb-empty-evidence-layout-journey)之前，不改后续列表、搜索或旧 Core 分支。复用[原校准](#browser-smoke-kb-review-438)，不增加检查、不改断言字面量、产品或隔离夹具。

- 复用同哈希、仅回环的拆分前聚焦原件，对照实际助手：两侧各 34 项准备及原两项检查，三图名称、顺序和尺寸一致。同一已拒绝提案的卡片及当前／候选正文可见，截图保留各自滚位，正文最大坐标差约 0.30 CSS px；结束恢复 500×814 的原窄窗。布局前后各五次独立认证读回，两条拒绝记录、列表、active rev 8 条目及 8 条历史均逐字段不变。

- 改后聚焦首跑通过两项布局检查，但与一批 13 个非资料库只读请求重叠，原始记录保留；未见资料库或写请求。观测器等原生对账完成再取样，未禁用轮询或事件流；有效对照的布局段无浏览器 RPC、模型、探测、页面或清理错误。不改真实助手的等待。

- 同一套封存 Core/WebUI 的完整默认 Firefox 前后各通过 519 项；99 张 PNG 的名称、顺序和尺寸一致（不作像素比对）。第 327–328 项保持原位，两张审核窄图仍为 438×611，桌面审核图仍为 1440×914；第 326 项及后续第 329–333 项（含列表和搜索）按原序通过，当时后续的[空证据窄图](#browser-smoke-kb-empty-evidence-438)仍为 500×814。16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未运行旧 Core 或深测。

<a id="browser-smoke-kb-empty-evidence-438"></a>

**工作区资料库空证据候选的真实 438px 取景（已校正）**：[审核之后的空态取景](#browser-smoke-kb-empty-evidence-layout-journey)复用[既有 Firefox 视口校准](../../scripts/browser_smoke_browser.py#L43-L55)，按实测尺寸截图并保留滚位，再恢复后续桌面取景。保留原检查和图名，验证无横溢，以及空草稿行和启用、添加、重置三个原生控件在面板内可见、可达。沿用上游已判明的能力：不支持时要求编辑器隐藏，不做空态几何检查。不改产品、能力门、已填充编辑器、审核或条目列表取景。

- 同哈希、仅回环的聚焦 Firefox 前后各通过 34 项准备、2 项审核取景和原 1 项空态检查。旧检查在实际 500×814、空态尚不可见时也通过，随后的 PNG 仍为 500×814；新版在实际 438 CSS px 且精确媒体查询匹配时通过，空行及控件中心均命中，PNG 为 438×611，截图未改变滚位。两侧均恢复 1440×914。新版拒绝 500px、支持时隐藏／缺空行／禁用添加和不支持却可见；受控的隐藏分支通过，不等同于旧 Core 全流程验收。

- 实际取景及认证读回区间无浏览器 RPC，前后各五次独立读回确认同一拒绝提案、active rev 8 与空证据、8 条历史不变，无合成模型或探测。新版只在后续反例观测阶段记录到 13 条非资料库后台只读请求，无写入、页面或清理错误。

- 同一组封存二进制的完整默认 Firefox 前后各通过 519 项、99 张 PNG；检查和图名的顺序一致，仅本张 PNG 尺寸从 500×814 改为 438×611。第 329 项仍在原位，前后第 326–333 项均通过，其余图片尺寸不变（不做像素比对）。16 次合成尝试（一次预期 503）、2 次探测。52 项脚本单测通过；未运行旧 Core、深测或 Office。

<a id="browser-smoke-kb-empty-evidence-layout-journey"></a>

**默认工作区资料库空证据取景（已拆出）**：[空证据布局助手](../../scripts/browser_smoke_kb_workspace.py#L477-L504)原样承载已验收的 438 CSS px 检查、保留滚位的同名截图与桌面复位。主入口净减 30 行；[原位调用](../../scripts/browser_smoke_webui.py#L3368-L3371)沿用上游能力判断的结果，仍紧接公共审核取景，下一张桌面图前的等待留在原入口。未改检查字面量、后续条目列表和搜索、产品或隔离夹具。

- 复用同哈希、仅回环的拆分前聚焦原件，改后直接调用真实助手。两侧各通过 34 项准备、2 项审核和原 1 项空态检查；实测与 PNG 均为 438×611，空草稿行及三个控件可见、可达且无横溢，各自截图前后滚位相同，均恢复 1440×914。五个反例及“不支持且隐藏”的受控对照结果一致，注入检查失败后也恢复视口；不等同于旧 Core 全流程验证。

- 每侧前后各五次认证读回，两条拒绝记录、列表、active rev 8 空证据条目及 8 条历史逐字段不变。无资料库浏览器请求、写入、模型或探测；同序列的 13 条非资料库后台只读在旧版落在反例区间、新版落在取景观测区间，未暂停轮询或过滤请求。无页面或清理错误。

- 同一组封存二进制的完整默认 Firefox 前后各通过 519 项，99 张 PNG 名称、顺序和尺寸一致（不比较像素）；第 329 项及前后第 326–333 项保持原位。16 次合成尝试（一次预期 503）、2 次探测。52 项脚本单测通过；未运行旧 Core、深测或 Office。

<a id="browser-smoke-kb-tagged-editor"></a>

**条目标签编辑器不是标签列表。** 旧的桌面、窄屏 `*-dialog-kb-tagged.png` 都停在上一段的候选证据和修订处，窄图实际为 500×814。[编辑器取景](../../scripts/browser_smoke_kb_workspace.py#L590-L604)现在滚到已选条目的原生标签输入框；分别在 1440 和 438 CSS px 校验本次创建的标签 UUID、关联标签文字、面板内位置和中心命中，再保留滚位截取实测大小的 PNG。取景不发资料库 RPC，不重做名称转 UUID、[标签列表](#browser-smoke-kb-tagged-list-438)或[过滤与搜索](#browser-smoke-kb-filtered-search-journey)。

同一组二进制、仅回环的默认 Firefox 对照：原 530 项检查同序通过，只在列表检查前加入桌面和窄屏两项。99 张图同名同序，只有本张窄图变为 438×611；桌面仍为 1440×914。目视可见窄屏显示完整 UUID，桌面原生框仅显示前段，两处均按输入值核对全文。离线对两条实际断言各验一个正例、13 个反例（含错误 UUID、标签遮挡和 500px 钳制）。未改产品样式；不作旧 Core 或 Office 验收。

<a id="browser-smoke-kb-tagged-list-438"></a>

**工作区资料库标签列表的真实 438px 取景（已校正）**：[窄屏列表段](../../scripts/browser_smoke_kb_workspace.py#L513-L537)复用[既有 Firefox 视口校准](../../scripts/browser_smoke_browser.py#L43-L55)，用一项检查把已选条目 ID 绑定到[原生列表卡片](../../plugins/webui/static/views/kb.mjs#L790-L813)，验证标题、标签名和「打开详情」在面板内可见、可达且无横溢。保留滚位，按实测尺寸核对同名 PNG，再恢复桌面。两张桌面图、另一张非列表标签窄图及后续分页、过滤和搜索原样保留；不为取景点击条目，不改产品或[视觉红线](webui-aesthetic-plan.md#绝不可触碰的-4-条测试--烟测契约红线)。

- 同哈希、仅回环 Firefox 聚焦原样前后对照，原 37 项准备及前置检查均通过。旧列表取景实际为 500×814，精确 438px 媒体查询不匹配；改后仅新增该布局检查，卡片、标题、普通标签名和按钮都在面板内且中心命中，实测与 PNG 均为 438×611，截图不改滚位。两侧都恢复 1440×914；新断言拒绝 500px、缺标签和详情按钮不可达三个反例，受控失败后仍正常复位。

- 每侧布局前后各四次独立认证读回：同一条目的 active rev 8、列表行、标签记录和 8 条历史逐字段一致。两侧目标取景区间都没有浏览器 RPC；保留区间外观测的 13／26 条非资料库后台只读，不作过滤。聚焦无模型、探测、页面或清理错误。

- 同一组封存二进制的完整默认 Firefox 为 519→520 项，唯一变化是在第 330 项加入列表布局；原审核和空证据检查仍在第 326–329 项，原分页、标签和分类过滤及搜索依次在第 331–334 项。99 张 PNG 的名称、顺序一致，仅列表窄图由 500×814 变为 438×611（不作像素比对）；另一张标签窄图仍为 500×814。16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；不作为旧 Core、Office 或深测验收。

<a id="browser-smoke-kb-tagged-list-layout-journey"></a>

**默认工作区资料库标签列表取景（已拆出）**：[列表助手](../../scripts/browser_smoke_kb_workspace.py#L507-L537)原样承载桌面列表图、既有的真实 438px 检查和列表窄图，再恢复桌面。主入口净减 33 行；[原位调用](../../scripts/browser_smoke_webui.py#L3885-L3888)仍在两张非列表取景之后，分页前等待留在主入口。未增断言、重试或兼容层，不改列表数据、产品、隔离夹具或后续过滤和搜索。

- 复用上一轮完成校正后的同哈希、仅回环 Firefox 聚焦原件，改后直接调用真实助手。两侧各通过 38 项检查、产出 12 张图；桌面列表和窄屏列表仍为 1440×914、438×611，另一张非列表标签窄图仍是 500×814。原生列表卡片的 ID 对应所选条目，标题、标签和「打开详情」可见、可达且无横溢。两侧的两次列表截图均不改各自滚位，恢复 1440×914；500px、缺标签和详情按钮不可达三个反例仍被拒绝，受控失败也复位。

- 每侧前后各四次独立认证读回，同一条目的 active rev 8、列表条目、标签及 8 条历史逐字段不变。新版从助手入口到窗口复位没有浏览器 RPC；存档的旧版从桌面截图前采样到复位也为零，更早的桌面整理未取样。保留两侧外围各 26 条同序列的非资料库后台只读请求；未连接实际 SSH、无模型尝试、探测或页面及清理错误。

- 同一组封存二进制的完整默认 Firefox 两侧均通过 520 项；仅归一化临时会话及授权 ID 后，检查、99 张 PNG 的名称、顺序和尺寸一致（不比较像素）。第 330 项及前后第 326–334 项保持原位，16 次合成尝试（一次预期 503）、2 次探测，无页面或清理错误。52 项脚本单测通过；未运行旧 Core、Office 或深测。

<a id="browser-smoke-kb-filtered-search-journey"></a>

**默认工作区资料库分页、过滤与搜索**：[资料库烟测模块](../../scripts/browser_smoke_kb_workspace.py#L540-L586)验证每页条数、标签与分类过滤，以及按标签搜索。[主入口](../../scripts/browser_smoke_webui.py#L3376-L3379)在列表取景恢复桌面后运行这四项检查，然后才建立图谱夹具。

最初从主入口拆出这段旅程时，仅回环的 Firefox 对照中，两版均依次发出三次 `kb.item.list`（每页 10 条、加标签 ID、保留标签并加分类 ID）和一次 `kb.search`。每侧在操作前后分别读回条目、列表、标签、分类与历史，五份结果逐值不变。当时的默认报告为 520 项、99 图。

后来用内存夹具复现了旧断言的误报：操作后没有新 RPC，只保留历史成功记录，四项仍全部通过。现在每次操作只接受观测起点后的一条列表或搜索请求；核对方法、过滤条件、成功回执中的条目 ID 与标题、页面卡片以及首尾页按钮。四组正确回执通过，62 个反例均被拒绝，包括无新回执、重复回执、错标签、错误响应和页面不符。

复用上一份默认 Firefox 报告，同一组封存二进制只跑一次改后旅程。第 336–339 项仍为上述四项；归一化临时 ID 后，全部 530 项检查同序，99 张截图同名、同序、同尺寸（未比较像素），无页面或清理错误。97 项烟测脚本单测通过。未改产品或 RPC，未运行旧 Core、Office 或深测。

<a id="browser-smoke-kb-incidents-journey"></a>

**默认工作区资料库关联关系**：[快照场景](../../scripts/browser_smoke_kb_incidents.py#L12-L166)打开有三条关系的条目，对照详情快照和显式查询中的方向与排序。[分页场景](../../scripts/browser_smoke_kb_incidents.py#L169-L344)用 21 条关系验证跨页、按逻辑方向过滤，以及另一个标签页写入后如何清空旧页并重新读取。[主入口](../../scripts/browser_smoke_webui.py#L3952-L3955)按原顺序调用这两段；后续历史修订与图谱浏览仍使用原有的三个条目 ID。

复用上一版默认 Firefox 报告，整批只跑一次改后默认旅程。两版第 335–358 项均通过：三条直接关系的角色与顺序吻合；21 条关系分为 20＋1 两页；筛选入边得到 14 条；同伴写入后旧页清空、翻页禁用，显式刷新从第一页重读。RPC 次数由原断言在操作窗口内核对，结束页证据不是整段调用日志。

本段七张截图中，三张桌面图为 1440×914，四张窄图为 500×814；请求宽度 438 不作为实测覆盖。52 项相关脚本单测通过，未运行 Office、旧 Core 或深测。

<a id="browser-smoke-kb-history-audit-width"></a>

**修订历史与审计的 438px 取景**：旧默认 Firefox 报告将审计详情标为 `narrow_438: true`，但修订历史第二页、审计列表第一页、按 actor 筛选的列表及单条审计详情四张 PNG 原件均为 500×814。设置浏览器外窗宽度不能证明页面或截图宽度。这里的四张图与上节的关联关系截图不是同一批。

[共享取景代码](../../scripts/browser_smoke_viewport.py#L44-L62)现在要求 CSS 视口恰为 438px，并在截取当前视口前检查目标未被裁切或遮挡。只有 PNG 两维与当次 DOM 实测一致才登记截图；审计详情的布尔标志也来自这次测量。

复用旧报告，只跑一次改后默认 Firefox。四张新图均为 **438×611**，分别看得见保留的第 21–22 条修订、第 1/2 页审计列表、已填写的 actor 精确筛选框，以及详情中 digest 覆盖范围的说明。520 项检查同序通过，99 张图的名称和顺序一致，其他 95 张尺寸不变（未比像素）。53 项脚本单测通过，包括[旧尺寸 PNG 被拒绝后仍恢复桌面](../../scripts/test_browser_smoke_webui.py#L72-L94)。未改产品或能力门，未运行旧 Core、Office 或深测。

<a id="browser-smoke-kb-history-audit-journey"></a>

**默认工作区资料库修订历史与元数据审计**：[默认旅程](../../scripts/browser_smoke_kb_history_audit.py#L12-L40)的[调用位置](../../scripts/browser_smoke_kb_journey.py#L167-L173)在关联关系分页后、图谱浏览前。它先从条目详情的 20 条修订快照翻到最早修订，验证缺失的历史正文不会用当前正文补齐，再返回原快照。此处使用界面操作产生的修订，不调用[超大修订专用夹具](../../scripts/browser_smoke_kb_history.py)。

审计按 Core 声明的能力分支：无 `kb.audit.list` 时检查区域隐藏且不发查询；有该能力时显式读取 21 条关系审计，按 20＋1 分页。已创建提案夹具且支持 actor 筛选时，用实际提案审计行的 actor 验证精确匹配、未知值空页和组合条件；已创建夹具且支持 `kb.audit.get` 时，验证只有打开、重载才读取单条详情，刷新列表会关闭详情。四张窄屏图继续使用[上述实测取景](#browser-smoke-kb-history-audit-width)。

拆分后只跑一次隔离 Firefox：第 359–385 项覆盖本旅程，第 386 项进入图谱。按实测 actor 单独筛选返回 20 行，未知 actor 返回 0 行，加 `proposal.create` 后返回 7 行；显式打开和重载共发出两次详情读取，不支持的关系行零读取。未声明审计能力的路径仅核对分支与断言等价，未运行旧 Core。

复用上轮默认报告作为对照。只归一化检查名中的临时 ID 后，520 项名称及顺序一致；99 张 PNG 的名称、顺序和尺寸也一致（不比像素），其中本段八张为第 60–67 张。两版均无页面或清理错误。53 项相关脚本单测通过，未运行 Office 或深测。

<a id="browser-smoke-kb-graph-layout-width"></a>

**关系图、边列表与候选编辑器的窄屏取景**：旧默认报告第 70、71、73 张 PNG 均为 500×814。图谱两项检查只核对当时视口是否横溢，编辑器检查虽标注 `438px`，也没有断言实际宽度。旧编辑器图能看到关系类型和方向，但本次修改的 `process_note` 在可见区域下方。三张图不能作为 438px 的证据。与[修订历史和审计](#browser-smoke-kb-history-audit-width)一样，验收以 CSS 视口和截图原件为准，而非浏览器外窗宽度。

[图谱取景](../../scripts/browser_smoke_kb_graph_relations.py#L92-L124)分别对准有节点和箭头的 SVG、显示存储端点和逻辑方向的反向关系卡；[编辑器取景](../../scripts/browser_smoke_kb_graph_relations.py#L220-L235)对准已修改的字段，并检查该行八个具名字段均未横向越界，不要求八个字段在一屏内同时可见。

复用上轮报告，只跑一次改后隔离 Firefox。三张原图均为 **438×611**：图中能辨认根、子、孙三个节点和箭头；反向边卡同时显示存储方向 `Graph grand → Graph child` 和相反的逻辑方向；编辑器可读到修改值 `Smoke relation process modified`。520 项检查同序通过，99 张图同名同序，其他 96 张尺寸不变（未比像素）。54 项相关脚本单测通过，无页面或清理错误。仅改烟测，未运行旧 Core、Office 或深测。

<a id="browser-smoke-kb-graph-relations-journey"></a>

**默认工作区关系图与候选出边审批**：[共用编排](../../scripts/browser_smoke_kb_journey.py#L171-L191)在修订审计之后、合并预览之前依次调用两个助手，净减 255 行。[图谱浏览](../../scripts/browser_smoke_kb_graph_relations.py#L13-L137)先查一层，变更类型过滤时清掉旧图但不自动请求，再显式查两层；核对拓扑边界、存储方向与 SVG 箭头，点击孙节点会打开同一工作区的条目并清图。

提案读取 `kb.proposals`、审核 `kb.review` 与 `kb.observe.summary` 的候选字段 `relations` 均满足时才调用[出边审批](../../scripts/browser_smoke_kb_graph_relations.py#L162-L301)。能力判断留在调用处，以免在未启用提案时提前读取尚未赋值的条目 ID。新建边由 Core 分配 ID，同 ID 修改保留创建时间；省略出边集合时保留原边，显式空集合则只移除出边、保留入边。审批后恢复条目标题，再进入合并。未声明该字段时仍检查编辑器隐藏、基础列表可用且提案不含 `relations`；对应的[前端兼容用例](../../plugins/webui/tests/frontend/workspace-team-kb.test.mjs#L3301-L3312)不依赖旧 Core 二进制。

初版能通过默认 Firefox，但在未绑定条目 ID 的调用样例中，尚未检查能力就抛出 `UnboundLocalError`。调整后，无提案能力、或有提案但不支持关系字段，两种样例都进入原回退；两项均支持时才调用审批助手。这里验证的是调用顺序，不是旧 Core 整程。

最终版与上轮隔离报告对照：本段为第 386–403 项检查、第 68–73 张截图；三张桌面图均为 1440×914，三张窄图仍为 438×611。全程 520 项检查同序通过；99 张 PNG 的名称、顺序与尺寸一致（未比像素），无页面或清理错误。54 项相关单测通过。未改产品，未运行旧 Core、Office 或深测。

**候选关系重绘同步**：[修改和清空](../../scripts/browser_smoke_kb_graph_relations.py#L140-L159)在原生启用编辑器后，等待同一工作区端点的新 `kb.item.get` 成功、状态已刷新且对应关系行显示该版本。清空使用该草稿行的唯一标识和原生点击回执，不操作第一张碰巧出现的卡，也不重试点击。列表回填的数字版本与已解码但还未应用的回执都不能通过[回归门](../../scripts/test_browser_smoke_kb_graph_relations.py)。

- 同一对二进制、仅回环的聚焦 Firefox 对照中，延迟交付原端点响应：旧代码执行清空时捕获的按钮被真实重绘替换，出现 `StaleElementException`，未产生清空提案。修改后分别延迟修改和清空的响应，旧行均仍显示版本 1，直到真正重绘为 3、4 才继续；只有一次可信移除点击。原四种审批、九项检查和两张取景（1440×914、438×611）保持，最终保留一条入边、无出边，未直写关系（原入边夹具除外）。无模型请求、探测、页面或清理错误。复用既有完整默认报告，未重跑完整默认、旧 Core 或深测。

<a id="browser-smoke-kb-capability-fixtures"></a>

**审核夹具按能力准入。** 用同一对 Core/WebUI 二进制做隔离 Firefox 对照，只在浏览器交付响应前裁剪能力声明，不调整实际 RPC 或授权。旧编排在已验证审核区隐藏后，仍等待不存在的 438 CSS px 审核卡片，15 秒超时。现在只有同时支持提案读取和审核才创建夹具并执行审核取景；缺失夹具的提案审计单独标记跳过，保留独立的关系审计分页。

| 浏览器收到的声明 | 检查 / PNG | 实测 |
| --- | ---: | --- |
| 无提案读取和审核 | 70 / 19 | 审核区隐藏，零提案 RPC；基础条目、图谱和关系审计 20＋1 分页通过 |
| 有提案读取、无审核 | 70 / 19 | 队列可读，审批及拒绝控件隐藏且禁用；仅发一次提案列表读取，关系审计仍通过 |
| 支持审核、无证据字段 | 108 / 30 | 证据编辑器隐藏，用已拒绝的过期提案完成 438px 审核取景；出边审批和提案审计仍通过 |
| 完整声明 | 116 / 33 | 与保留的资料库快跑报告对照：检查名归一化临时 ID 后同序，PNG 名称及尺寸同序，提案写请求的操作、原因及回执同序 |

两项单测覆盖六组能力组合及有无提案审计夹具。四次修复后运行均无页面或清理错误、无模型请求或探测。未改产品，未重跑完整默认、旧 Core 二进制、Office 或深测。

<a id="browser-smoke-kb-merge-jobs-journey"></a>

**默认工作区合并任务的授权与终态**：[合并旅程](../../scripts/browser_smoke_kb_workspace_merge.py#L12-L226)从无授权预览开始，分别验证缺少读权限不能生成计划、缺少写权限不能应用。第一份计划应用并完成，第二份按当前修订取消；撤回读权限后列表请求被拒、任务详情缓存清空；重新授权并刷新列表不会自动读取详情，显式打开才取回同一取消任务及其计划摘要。[主入口](../../scripts/browser_smoke_webui.py#L3969-L3974)只接收后续要用的源摘要和取消任务 ID，净减 228 行。删去两次无人使用的浏览器读取：预览条目数和生成计划前的请求数。

旧的终态禁重检查只统计成功回执，额外的失败或未决请求也会通过。[新断言](../../scripts/browser_smoke_kb_workspace_merge.py#L111-L120)按[请求序列化时的记录](../../scripts/browser_smoke_webui.py#L361-L388)比较重触发前后的全部 `kb.merge.apply` 数量，仍要求恰一次成功、按钮禁用且应用单元数大于零，与[已有前端用例](../../plugins/webui/tests/frontend/workspace-team-kb.test.mjs#L1553-L1564)一致。用实际断言对照八组样例，新增失败或未决请求均由原先的通过变为拒绝。

复用上轮报告，只跑一次改后隔离 Firefox。本段第 404–419 项检查通过，第 420 项进入资料库归档。第 74–81 张截图依次是计划、完成、取消和列表读回的桌面与窄窗视图：桌面原图 1440×914，窄图实际 500×814，不能当作 438 CSS px 的覆盖。全程 520 项检查同序通过，99 张 PNG 的名称、顺序和尺寸均与基线相同（未比对像素）。54 项相关单测通过。未改动产品代码，未运行旧 Core 或 Office。

<a id="browser-smoke-kb-merge-layout-width"></a>

**合并任务的 438px 取景**：上轮四张窄图实为 500×814；其中计划图只拍到授权说明和来源设置，没有拍到计划单元。现在四处都用[共享取景助手](../../scripts/browser_smoke_viewport.py#L44-L62)核对 CSS 视口、目标的可见范围和 PNG 的实际宽高。[计划图](../../scripts/browser_smoke_kb_workspace_merge.py#L60-L64)对准含来源和计划目标的单元；完成与取消图分别对准对应任务 ID 的终态。重新授权后，[列表图](../../scripts/browser_smoke_kb_workspace_merge.py#L198-L225)对准显式打开的那张卡，并核对详情仍是同一取消任务，不依赖列表顺序。

复用上轮报告，仅跑一次改后隔离 Firefox。第 75、77、79、81 张原图均为 **438×611**：计划单元可读到 `source_ref` 和计划 `target_id`；完成任务显示 `applied 40`，取消任务显示 `skipped 40`；重新授权后，列表卡显示同一取消任务的 ID 和“打开任务”按钮。新增第 410 项完成态窄窗检查，原 520 项仍同序通过。99 张图名称、顺序不变，其他 95 张尺寸不变（未比像素）；54 项脚本单测通过，无页面或清理错误。未改产品，未运行旧 Core 或 Office。

<a id="browser-smoke-kb-workspace-archive-journey"></a>

**工作区资料库归档、只读与恢复**：[主入口](../../scripts/browser_smoke_webui.py#L2622-L2625)在合并任务完成后调用[归档旅程](../../scripts/browser_smoke_kb_archive.py#L17-L66)。归档针对当前资料库，不改变工作区生命周期。归档后仍可读，恢复后重新开放写入；两步均要求本次操作恰有一次请求，并校验确认参数、操作 ID 和 Core 回执。有审计能力时，从各自点击后的回执和界面读回 `scope.archive`、`scope.restore` 两行范围元数据，条目 ID 为空；[未声明审计能力时跳过](../../scripts/browser_smoke_kb_archive.py#L149-L184)，不报告为通过。未声明归档能力时保留控件隐藏且不发送归档或恢复请求的检查。

旧断言会接受归档前的预览、列表和详情回执，刷新详情也可能误认其他任务。[四个读操作](../../scripts/browser_smoke_kb_archive.py#L67-L108)现在各从点击前的请求索引开始等待；打开和刷新均核对请求与响应的任务 ID、已取消状态，并检查无新增计划、应用或取消请求。对四个实际等待回调执行 16 个离线场景，原先 10 个误通过，改后全部符合预期。[共享助手的脚本单测](../../scripts/test_browser_smoke_kb_export.py#L44-L63)另验证即使点击失败或等不到弹框，浏览器的确认函数也会还原。

复用上轮基线，仅运行一次改后隔离 Firefox。第 421–427 项覆盖归档至恢复审计；第 83 张[归档窄图](../../scripts/browser_smoke_kb_archive.py#L109-L125)从 500×814 修正为 **438×611**，只读提示和可点击的恢复按钮同时完整可见。438 CSS px 与 PNG 宽高均实测，不再固定填报。521 项检查、99 张图的名称和顺序均未变，其他 98 张尺寸未变（未比像素），无页面或清理错误。54 项脚本单测和 15 项同版前端归档测试通过；前端用本机 Node 单进程执行，未运行旧 Core 或 Office。

**归档与恢复不再自动同意。** 两个动作与[敏感归档导出](#browser-smoke-kb-export-native-confirm)共用[原生确认助手](../../scripts/browser_smoke_browser.py#L201-L229)，移除横跨归档、只读检查和恢复的无条件同意替身。真实按钮分别等到各自的完整警告才接受；各自只允许一个 HTTP 200 回执，回执须匹配 workspace 和本次操作 ID。回读、审计、无能力分支和窄屏检查保留。

- 同一套临时 Core/WebUI 和隔离 Firefox 中执行旧版的原断言：它在不显示原生弹框的情况下仍通过并归档一次。用固定返回拒绝的替身制造无弹框时，新版不把它计作确认，且这次未写入；真正取消归档或恢复也不发送生命周期写入，界面状态不变。四次按钮点击均为可信事件，探针没有模型请求或探测。
- 改后默认隔离 Firefox 通过 536 项，对照留存报告，归一化临时 ID 后顺序一致，99 张截图同名同序同尺寸，归档窄图仍为 438×611。既有导出的原生取消一次、确认两次与 ZIP 校验保留；默认全程仍为 16 次合成模型请求、2 次探测。两轮 Core 构件不同，此处是报告结构比对，不是同构件重跑。未改产品或权限，不算整个工作区生命周期、全局资料库或旧 Core 验收。

<a id="browser-smoke-kb-conservative-update-journey"></a>

**工作区资料库的保守合并更新**：[主入口](../../scripts/browser_smoke_webui.py#L3970-L3977)在归档恢复后调用更新旅程，随后仍由第二个真实标签页读回同一条正文并验证撤权。普通预览原本只等历史成功次数达到三次，即使本次点击没有回复也可能通过。[新的等待](../../scripts/browser_smoke_kb_workspace_merge.py#L234-L252)只取点击后发出的第一条对应方法请求，等这条请求成功后才核对参数和回执。普通预览不传更新参数，来源摘要应与初始值相同；[显式启用后的预览和计划](../../scripts/browser_smoke_kb_workspace_merge.py#L294-L327)则使用变更后的来源摘要，并核对 Core 给出的历史目标 ID 和基础修订号。

[应用与读回](../../scripts/browser_smoke_kb_workspace_merge.py#L356-L385)要求确认、任务 ID 和计划摘要与本次计划相符；目标 ID 不变，修订号只加一，更新后的正文同时保留目标原有与来源新增的两条证据。浏览器在整个合并过程中均不得提交条目映射。

旧窄图只拍到计划摘要和整理表单；旧断言也能把不同卡片上的动作与修订号拼成一次通过。[新取景](../../scripts/browser_smoke_kb_workspace_merge.py#L332-L355)按来源 ID 找到对应条目，在同一卡片核对保守更新动作、来源及历史目标 ID、精确基础修订号。离线执行实际断言：分散在两行、错类型、错来源、错目标、错修订号及三个前缀误配共八个反例，由误通过变为拒绝。首次集成实测也发现，Firefox 对可见的行内标题返回零 `clientWidth`；改用标题与卡片的实际边界后，聚焦 Firefox 接受完整标题、拒绝越界标题。

复用上轮基线和同一套 Core/WebUI 二进制。修正后的隔离 Firefox 通过第 428–436 项；第 438 项在第二个标签页读到更新后的正文，随后的撤权检查通过。第 86 张窄图从 500×814 改为实测 **438×611**，原图中同一张待更新条目卡可读到两个完整 ID 和 `base_target_revision 2`（修订号来自该次回执，不是固定值）。全程 521 项检查同序通过，99 张图名称和顺序不变，其他 98 张尺寸未变（未比像素）；54 项脚本单测通过，无页面或清理错误。未改产品，未运行旧 Core 或 Office。

<a id="browser-smoke-kb-peer-grants-journey"></a>

**资料库双标签页撤权与重新授权**：[主入口](../../scripts/browser_smoke_webui.py#L3971-L3978)在保守合并更新后打开第二个真实标签页。[副页](../../scripts/browser_smoke_kb_peer_grants.py#L29-L65)读到更新后的正文并输入未保存的编辑。主页面撤销选中的全局读授权；副页收到同一授权 ID 的通知。两页共用同一清空断言：仍在全局范围，摘要回到“尚未读取。”，旧条目不再显示，详情隐藏，JSON、标题和正文字段清空。副页未发出授权或撤权请求，撤权期间夹具的模型请求数未增加；这不等于测量了所有内部缓存。

[重新授权](../../scripts/browser_smoke_kb_peer_grants.py#L85-L110)只接受本次点击的成功回执，且随后的授权列表必须包含回执中的同一全局读授权 ID。正文在显式刷新前仍为空，刷新读回全局条目后才写入报告。用新旧实际断言离线比较六组回执：正常顺序两者都通过；只有旧列表、授权仍待回执、缺少列表读回、列表 ID 不同、列表早于授权这五种情况，旧断言会误通过，新断言均拒绝。

复用上轮报告和二进制，仅跑一次改后隔离 Firefox。第 88 张副页窄图能同时看到“全局”和“尚未读取。”；顶部仍是先前的“已读取条目详情。”状态文案，不能把它当作撤权通知的证据。第 90 张主页窄图能看到剩余的写授权和“授权 global 读取”按钮。[两张窄图](../../scripts/browser_smoke_kb_peer_grants.py#L66-L84)均从 500×814 校正为实测 **438×611**。新增第 443、445 项取景检查，原 521 项仍同序通过；99 张图名称和顺序不变，其余 97 张尺寸不变（未比像素）。54 项脚本单测通过，无页面或清理错误。未改产品，未运行旧 Core 或 Office。

<a id="browser-smoke-model-binding"></a>

**模型绑定烟测（已对齐）**：[默认 WebUI](../../scripts/browser_smoke_webui.py#L2839-L2845)和[工作台](../../scripts/browser_smoke_workbench.py#L458-L462)改按[现有显示契约](../../plugins/webui/tests/frontend/model-binding.test.mjs#L43-L80)验证可见模型名与 `title` 中的服务商、请求模型和内部 ID，不再要求可见文案为 `provider / model`。保留选择器、就绪、[保存后持久化及合成请求核验](../../scripts/browser_smoke_workbench.py#L485-L508)；不改产品显示。
- 回环 Firefox 证实原脚本两入口均停在旧绑定断言；修后默认入口通过绑定与就绪、工作台通过默认模型绑定。单次聚焦诊断仅隔离原有用量断言，实测工作台默认与备用模型、保存后内部 ID 和两次合成请求的模型名均正确。完整默认烟测当时停在[提示词输入竞态](#browser-smoke-prompt-input)，工作台当时停在用量数值展示断言；后续见[工作台用量来源验收](#browser-smoke-workbench-usage-provenance)。

<a id="browser-smoke-workbench-usage-provenance"></a>

**工作台用量来源烟测（已对齐）**：[原入口](../../scripts/browser_smoke_workbench.py#L453-L469)按[现有用量渲染](../../plugins/webui/static/views/usage.mjs#L249-L272)核对 `最大输出 25.6万（256,000）（模型声明）`，同时要求缩写、精确值和来源。保留 Core 预算数值及来源、人工上限未设置、上下文来源、禁止显示协议枚举的检查；不改产品或[默认 WebUI 用量烟测](#browser-smoke-usage-counts)。
- 使用同一 Core/WebUI 二进制的隔离回环 Firefox：改前工作台原入口在该断言处超时；改后通过用量检查，并完成同一流程的默认模型、备用模型持久化及各自合成请求。当时随后停在新建工作台的行内「+」显示校验；[该独立停点已验收](#browser-smoke-workbench-row-plus)。

<a id="browser-smoke-workbench-row-plus"></a>

**工作台行内「+」新会话烟测（已对齐）**：空工作台尚无已知模型配置时，[既有 WebUI](../../plugins/webui/static/app.mjs#L45-L58)以 `新会话 HH:MM:SS` 作为首次创建的本地默认标题，而已知模型已配置时留空、保留 Core 的 `Untitled` 及模型命名路径。[烟测](../../scripts/browser_smoke_workbench.py#L398-L418)只在[空工作台的首次点击](../../scripts/browser_smoke_workbench.py#L605-L614)要求时间标题，其余三个调用仍要求 `Untitled`。保持正确的工作区路由、可用输入框、无独立创建表单，以及恰一个新会话；比较该会话的 Core 标题与 DOM 原文，不接受任意非空标题。
- 同一 Core/WebUI 二进制上的隔离 Firefox 观测确认，旧断言的工作区和输入框条件已满足，唯一持久新会话的时间标题与可见标题一致。修后原入口退出码 0，完整通过工作区行内新建、失败重试、会话/工具作用域及归档。聚焦断言的三个正例、九个反例通过；不改标题产品逻辑、夹具或超时。

<a id="browser-smoke-prompt-input"></a>

**提示词输入烟测（已修复）**：会话恢复对账后，输入控件可能仍短暂禁用。[键入助手](../../scripts/browser_smoke_browser.py#L251-L259)只复用原有有界等待，等元素启用后按原文发送 WebDriver 键入，不要求文件选择控件有可见布局盒。[顺序回归](../../scripts/test_browser_smoke_webui.py#L24-L45)在旧助手上会因抢先键入失败；不改产品、既有断言或视觉边界。
- 未加诊断的回环 Firefox 默认入口通过 12 项提示词相关检查，覆盖重连保留草稿、原文与尾空格、追加生效来源、清除恢复继承；三次 `session.prompt.set` 参数与回执逐字核对，未触发额外模型请求或探测。窄屏截图实测宽 500 px。当时完整默认入口随后停在[旧桌面对齐断言](#browser-smoke-horizontal-spacing)，未到目录设置段。
- 已启用视觉的临时回环夹具通过原生 PNG 选择及原字节摘要检查，未发送消息或模型请求。当时完整上传模式仍停在[未启用视觉的拒绝检查](#browser-smoke-inactive-image-submit)，聚焦选择不等于完整上传旅程通过。

<a id="browser-smoke-inactive-image-submit"></a>

**视觉未启用的图片提交（已验收）**：[烟测关口](../../scripts/browser_smoke_images.py#L579-L594)分别验证[界面通用失败提示](../../plugins/webui/static/rpc.mjs#L87-L113)与[Core 精确拒绝](../../src/runtime/controls.rs#L225-L239)：激活前恰一次 `session.submit`，HTTP 200、JSON-RPC `-32602`，原因为 `selected model has not activated image input`，无成功回执或模型调用。提交的正文和单张图片路径必须与输入框内保留的原值均一致。只改此只读判定，显式激活、零模型请求和上传检查不变。
- 同一 Core/WebUI 二进制的隔离 Firefox 中，旧版上传在此误报；真实拒绝、正文与图片草稿均已存在。修后两种图片模式都通过拒绝检查与显式激活；路径图片模式完整通过 15 项，保留重试操作 ID，预览和下载仍使用原字节，仅一次合成模型请求。
- 当时本地上传随后停在[旧能力徽标与选择器检查](#browser-smoke-image-upload-picker)（已通过 7 项），尚未发起上传 RPC。

<a id="browser-smoke-image-upload-picker"></a>

**本地图片上传的能力与选择器（已验收）**：[烟测](../../scripts/browser_smoke_images.py#L277-L284)从已观测到的最近一次成功 `system.info` 回执核对[Core 公告的 7 项能力](../../src/core.rs#L2655-L2671)，并要求原生文件选择器可见且启用。只改这一处只读判定，不恢复已移除的徽标，不额外请求或复制产品的上传限制和视觉启用逻辑。
- 同一 Core/WebUI 二进制的隔离 Firefox 实测：旧检查因找不到徽标误报；即使能力齐全，激活前选择器仍禁用，显式激活后可见且启用。22 个受控对照通过，逐个缺能力及未启用视觉时，实际前端逻辑均不读文件或发起上传。
- 当时未加诊断的上传旅程通过 17 项，包含无效文件拒绝和真实分块上传取消，随后在[首次重载的图片附件入口](#browser-smoke-image-upload-reload)等待超时；尚未显式查询临时上传，无模型调用。

<a id="browser-smoke-image-upload-reload"></a>

**首次重载后打开图片附件（已验收）**：[上传烟测](../../scripts/browser_smoke_images.py#L365-L398)用 WebDriver 原生刷新替代带会话片段的同 URL 导航。旧版隔离 Firefox 的文档时间原点不变，已展开的附件区被旧点击折叠。修后同一会话片段加载新文档（导航类型 `reload`），视觉仍启用，附件区从折叠状态经原有两次原生点击打开；不改超时、产品或其它重载。
- 当时检查到同一会话的 `receiving` 上传（已接收 49,152 字节），丢弃后列表为空；尚未把每条回执都绑定到对应的原生点击。此后由[未提交图片恢复](#browser-smoke-image-recovery-receipts)补上。
- 当时未加诊断的上传旅程通过 24 项，PNG/JPEG 就绪且混合草稿对账通过；后续[混合图片入队](#browser-smoke-mixed-image-run)得到三图回执，但未触发模型请求。

<a id="browser-smoke-image-recovery-receipts"></a>

**未提交图片恢复须由原生点击触发（已验收）。** [上传旅程](../../scripts/browser_smoke_images.py#L316-L402)从选择待中断的 PNG 前开始观察：只允许发起上传并接收首片；扣住首片回包，原生取消只作用于该上传，放回回包后显式查询为空。随后同一客户端用两个直接夹具请求创建另一笔只收到首片的记录，单独核对实际回执；应用在这段不能代发请求。

首次真实刷新后从重新安装观察器开始，显式查看、丢弃和再查看分别绑定到唯一的[原生点击及成功回执](../../scripts/browser_smoke_images.py#L172-L206)。列表由空到一条再归空；唯一记录绑定原会话、记录 ID 和 SHA-256，状态为 `receiving`，已接收 49,152 / 73,944 字节。两个窗口均拒绝额外图片上传、提交、会话命令及资产调用，读回无输入、运行或持久图，合成模型无请求或探测。此项不覆盖首段选择前、刷新到观察器重装间隙或已就绪图片的采用。

隔离 Firefox 对照：提前触发真实列表查询并压下随后的原生点击，旧脚本仍通过 31 项；新脚本在提交前拒绝。把提前查询放到第一段选图也被拒绝，两次均无模型请求或探测。正常路径通过 **33 项**，原有检查顺序不变，桌面和窄图仍为 1440×914、438×686；只有后来显式提交的 1 次合成模型请求，持久化的三张图与原件逐字节一致，两份下载也各自匹配原件。13 项图片单测通过；共用夹具读回另以主模型读图模式通过 6 项（该模式本身有 2 次回环请求）。不改产品，不重跑默认、完整深测或 Office。

<a id="browser-smoke-uploaded-document-download"></a>

**已提交文档：从真实刷新到原件落盘。** `PA_SMOKE_DOCUMENT_UPLOADS=1` 的旧前置从已经为空的页面徽标寻找能力，尽管 Core 的 `system.info` 已公告全部八项。改为[核对实际能力回执](../../scripts/browser_smoke_document_uploads.py#L235-L243)后，仍实测出第二个问题：同地址导航没有重建文档，旧附件区域状态导致后续按钮不可见。现用[共享真实刷新](../../scripts/browser_smoke_document_uploads.py#L334-L345)，恢复同一会话和四张附件卡，已删除的临时上传原件不用于下载；重新装观察器到四张附件卡恢复的检查窗口，没有资产读取或文档分页。

[原件下载门禁](../../scripts/browser_smoke_document_uploads.py#L351-L398)对每张卡分别记录可信“准备下载”和“下载”点击。前者只准发出当前会话中该次已接纳资产的连续完整分块，观察副本只留解码长度，不记 Base64；链接就绪和取景不能提前落盘。后者必须新增唯一预期文件、逐字节匹配原件，保存与关闭链接不再读取或预览。隔离 Firefox 本次四份合成原件各一块（36,762／5,358／29,365／1,040 字节），总计 33 项，校准后的旧 29 项仍同序；桌面和窄图均同名同尺寸（1440×914／500×914），仍是 6 次回环模型请求、零探测。

同配对对照中，先真实保存 DOCX、再取消预期可信点击，旧断言仍通过；新版在预期保存点击前就明确拒绝。7 项定向单测含多页控制、旧回执、跨会话、截断及同名旧文件等。本次只改独立烟测；不把真实单页覆盖外推为多页浏览器验收，未运行 PDF 或 Office 预览、默认或整轮深测。

<a id="browser-smoke-mixed-image-run"></a>

**混合图片入队后的运行（已验收）**：旧回环同一输入入队后未消费，唯一运行以 `context_input_budget_exceeded` 失败。审计记录请求体为 137,169 字节，加上[输入估算的固定 256](../../src/runtime/turn.rs#L645-L660) 超过 131,072；并非用户停止或待权限复核。[临时夹具](../../scripts/browser_smoke.py#L1067-L1069)仅在 `PA_SMOKE_IMAGE_UPLOADS=1` 时把输入预算设为 163,840，沿用[旧式合成模型窗口的派生](../../src/config.rs#L495-L506)。默认与单张模式生成的配置逐字节不变；不改 Core 门控、原图或下游断言。
- 同一 Core/WebUI 二进制的隔离 Firefox 中，唯一运行完成、无待执行输入；合成模型恰一次收到路径 PNG、上传 PNG、上传 JPEG（387、73,944、334 字节），完整摘要与持久消息一致。无重试、探测或额外模型请求。
- 当时原样上传通过 26 项，随后停在[预览前第二次重载](#browser-smoke-upload-preview-reload)；同 URL 导航保留了原文档和附件区的展开状态。

<a id="browser-smoke-upload-preview-reload"></a>

**原图预览前的第二次真实刷新（已验收）**：[上传烟测](../../scripts/browser_smoke_images.py#L468-L483)只将第二处同 URL 导航换成 WebDriver 原生刷新。实测文档时间原点变化、导航类型 `reload`、恢复同一会话片段，附件区自然折叠。原文件删除或改写后仍见三张图的原始元数据，显式预览前没有图片读取、上传列表或新提交。
- [原有显式预览与下载](../../scripts/browser_smoke_images.py#L484-L517)不变：PNG 分两块、JPEG 一块读取；两个下载的完整 SHA-256 与持久原图一致。重载和预览没有新增模型请求，整段只有一次回环模型请求，无重试、探测或页面错误。
- 同一 Core/WebUI 二进制的 `PA_SMOKE_IMAGE_UPLOADS=1` 原样及只读观测均退出 0，完整通过 31 项。原有预览布局断言通过，桌面实测 1440×914，窄屏实测 500×914（请求 438 px，不计作真 438 px 覆盖）；产品、首次刷新和布局断言未改。

<a id="browser-smoke-upload-preview-width"></a>

**上传原图预览的 438 CSS px 窄图。** [先前上传验收](#browser-smoke-upload-preview-reload)的窄图实际为 500×914：旧检查允许宽度不超过 500px，截图还会重新设置外窗。[取景检查](../../scripts/browser_smoke_images.py#L234-L268)现在保留原来的 1000px 外窗高度，校准宽度，在同一张消息卡片上检查展开的原图、下载链接和关闭按钮，再保留滚位并按实测视口核对 PNG。

隔离 Firefox 的桌面图为 **1440×914**，窄图为 **438×686**。窄图中三个目标都完整落在会话可视区内，中心可命中，无水平溢出；两张截图前后滚位均未变，下载前已恢复桌面。另在 **438×611** 实测：会话可视区仅高 144px，图片和控件共需 170px，检查拒绝且没有登记窄图通过。短屏不计作通过。

原样上传模式与只读观测均按原顺序通过 31 项检查；两份下载仍与上传原字节一致。每次只有 1 次回环模型请求，无探测。本项不改产品，也不代表单路径图片模式或完整默认烟测重新验收。

<a id="browser-smoke-path-preview-width"></a>

**工作区路径原图：在 438px 窄窗内收起预览。** 先前路径图片模式的 15 项检查都通过，但窄图实为 500×914，且截图后才检查图片右边缘。[路径旅程](../../scripts/browser_smoke_images.py#L617-L642)现在按原消息的事件 ID、图片路径和下载文件名选中预览，与[上传模式](#browser-smoke-upload-preview-width)共用取景检查。区别在于：上传模式恢复桌面后下载，路径模式则在窄窗内点击「收起图片」并读回历史，然后才恢复桌面。

隔离 Firefox 实测：桌面 **1440×914**，窄屏 **438×686**，PNG 与各自 CSS 视口一致。160×96 原图、下载链接和关闭按钮均完整可见，中心可命中；截图未改变滚位。窄窗关闭前后的两条消息事件 ID 相同，没有再次读取图片。工作区文件虽已改写，下载仍与原来的 387 字节逐字节一致。路径模式 15 项同名同序通过，只有一次回环模型请求，无探测。[离线回归](../../scripts/test_browser_smoke_images.py#L58-L93)另验证关闭后历史检查失败也会复位。未重跑上传、默认或完整深测，不把其他高度算作已覆盖。

<a id="browser-smoke-horizontal-spacing"></a>

**会话横向对齐烟测（已修复）**：[对齐检查](../../scripts/browser_smoke_conversation_layout.py#L14-L35)把标题、输入、控件与滚动区内容左沿的共同留白，和正文在内容区内居中、最大 [47rem 阅读宽度](webui-aesthetic-plan.md#3-核心界面区块改造要点)分开核验；扣除滚动条占用与内边距，各保留 1 px 容差，不改产品布局或其他断言。
- 回环 Firefox 中，旧桌面断言误报正文左沿 481.5 px 与共同左沿 319 px 不同；修后未加诊断的默认入口通过 1440 px 桌面对齐。聚焦实测同一断言也通过 500 px 窄屏（请求 420 px），正文宽度分别为 752 / 460 px；控件偏移、正文偏移或正文宽度单独多出 2 px 均被拒绝。夹具仍为五次合成模型请求、一次探测，无拒绝或流错误。
- 当时完整默认入口随后停在[会话指标旧断言](#browser-smoke-composer-pulse)，未到目录设置段。

<a id="browser-smoke-composer-pulse"></a>

**会话指标烟测（已修复）**：[页脚检查](../../scripts/browser_smoke_conversation_layout.py#L49-L77)按[现有契约](../../plugins/webui/tests/frontend/usage.test.mjs#L358-L380)核验六项指标都在输入区页脚内、不遮挡发送按钮，保留四行上限和 1 px 容差。轮次仍与活动页的持久运行数对照，仍检查六项有值、步数为整数及 TPS/上下文说明。不改页面、布局或活动/模型控件的后续检查。
- 未加诊断的默认回环 Firefox 通过 1440 px 桌面和实际 500 px 窄屏（请求 420 px）；指标实测宽 372 / 394 px，无内部溢出，距发送按钮均为 8 px，轮次均与 2 条持久运行记录相符。聚焦运行用 540 px 窗口、150% 缩放得到实测 360 CSS px；指标分两行、仍距发送按钮 8 px，页脚与页面都无水平溢出。九个反例均被检出，包括移入活动页、隐藏、2 px 遮挡或溢出、五行及数值/说明错误。夹具仍为五次合成模型请求、一次探测，无拒绝或流错误。
- 当时完整默认入口进入目录设置并验证了草稿和密钥清除，随后停在[设置中心滚动检查](#browser-smoke-settings-scroll)。

<a id="browser-smoke-settings-scroll"></a>

**设置中心滚动作用域（已修复）**：保存回读和切换/收起时的复位[定位设置中心自身滚动区](../../plugins/webui/static/views/settings.mjs#L904-L905)。默认及深度烟测同样只测实际滚动区；[记录写后实测位置](../../scripts/browser_smoke_browser.py#L179-L183)，再与[重开位置精确比较](../../scripts/browser_smoke_catalog_settings.py#L204-L220)，不把 Firefox 亚像素量化当作位置变化。不改重开、草稿或密钥处理。
- 修前真实 Firefox 证实全局选择器命中[关闭的团队观察弹窗](../../plugins/webui/static/index.html#L229-L231)，读写结果都是 0；在真正的设置区写入 120，写后和重开后实测均为 119.933 px。[回读重绘回归](../../plugins/webui/tests/frontend/settings.test.mjs#L1562-L1586)和[收起复位回归](../../plugins/webui/tests/frontend/settings.test.mjs#L1982-L1996)均修前失败、修后通过。
- 重建 WebUI 后，原样默认回环 Firefox 通过八个桌面/实际 500 px 窄屏页签复位检查，以及目录草稿、放弃确认、保存回读、重置、动态工具和 Ingress 表单检查。聚焦实测切页从 317 px 回到 0，保存回读保持 120 px，重开位置变化和窄屏滚动区多出 2 px 均被检出。夹具仍为五次合成模型请求、一次探测，无拒绝或流错误。
- 当时完整默认入口随后停在[用量页旧只读断言](#browser-smoke-read-only-usage)。

<a id="browser-smoke-read-only-usage"></a>

**用量面板只读烟测（已修复）**：[只读断言](../../scripts/browser_smoke_usage.py#L24-L37)只允许指向本面板估算 `note` 的现有 `type=button` 说明控件，仍拒绝表单和其它控件；保留主体/空态、警告 `status` 与模型/探测计数。不改产品或默认步骤顺序。
- 未加诊断的回环 Firefox 越过只读门禁，并通过用量压缩投影和键入 `/compact` 仅排队控制指令的检查；夹具仍为五次合成模型请求、一次探测，无拒绝或流错误。聚焦实测原生点击展开、Escape 仅关闭说明，观察到新增 RPC 为零；额外按钮、输入、空表单、提交按钮类型、错误关联目标五个反例均被拒绝，缺用量空态仍通过。
- 当时完整默认入口随后停在[用量计数旧断言](#browser-smoke-usage-counts)。

<a id="browser-smoke-usage-counts"></a>

**用量响应计数烟测（已修复）**：[计数断言](../../scripts/browser_smoke_usage.py#L48-L70)以选中会话最新成功的 `session.state` 为准，逐项比较 `requests`、`missing_usage` 与当前标签和数值，保留[万级缩写与括号内精确值](../../plugins/webui/tests/frontend/usage.test.mjs#L453-L461)。该会话未返回用量且面板主体隐藏时仍明确跳过；不会用其他会话或该会话的旧回执补值，不改产品和已验证的只读路径。
- 聚焦回环 Firefox 读到真正的 Core 回执 `2 / 2`，页面为「模型响应：2」和「缺少可用用量数据 的响应：2」；旧正则误拒后者的空格。十二个临时诊断符合预期，包括任一计数或标签错误、仅有其他会话回执、被较新的回执替换、缺失数据时跳过，以及万元级缩写和精确值分别出错。诊断没有发出额外 RPC，数据和 DOM 在同一检查内还原。
- 未加诊断的默认回环 Firefox 通过计数、指标可读、零页面/RPC 错误和累计用量，共通过 218 项；`/compact` 仍只排队，不增加请求。夹具总计五次合成模型请求、一次探测，无拒绝或流错误。当时随后停在 [Harness 设置页签旧断言](#browser-smoke-harness-tabs)；工作台最大输出及来源是另一项，不在此改动。

<a id="browser-smoke-harness-tabs"></a>

**Harness 设置页签烟测（已修复）**：[默认直连 Core 的断言](../../scripts/browser_smoke_harness_settings.py#L8-L22)使用[共享入口读取的公告](#browser-smoke-settings-entry)，按[现有页签规则](../../plugins/webui/static/views/settings.mjs#L2465-L2516)核对具名、可用页签，不将 Team 或工作区设置公告当作独立页签，也不把 Workbench 宿主的通用页计入。保留未公告 Harness 能力时跳过、对话框已打开、`aria-selected` 和非凭据面板不出现密码框的边界；不改产品或步骤。
- 回环 Firefox 实测有八个可用页签：服务商与模型、接入插件、运行参数、提示词、工具、已归档工作区、资料库、系统；通用页隐藏并禁用，旧公式却要求 10 个。十六个受控对照符合预期，包括同数目错页签、重复 ID、错误暴露或禁用、错误选中状态、密码框、仅 `plugin.status` 的接入页与不全的归档/资料库能力组。诊断后还原页面和只读回执副本，未新增 RPC。
- 原样默认回环 Firefox 共通过 226 项，越过页签、Harness 读取无写入和系统页只读检查；仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。当时随后停在[系统页保存／恢复说明旧断言](#browser-smoke-harness-semantics)。
- **报告计数**：旧报告把 `harness_settings.tabs` 固定写成 `6`。现在只有具名页签、禁用及选中状态、密码框检查全部通过，才把同一份 DOM 的可见页签数交给[报告](../../scripts/browser_smoke_webui.py#L3931-L3939)，不再查询页面。隔离 Firefox 的第 220 项返回整数 `8`；与上轮报告相比，Harness 其余字段相同（一次保存、一次恢复），523 项检查同序通过，99 张截图的名称、顺序和尺寸不变。离线执行原断言另验证四页和五页均按实计数，同数错页签、双选或出现密码框仍会失败；这些变体不是旧 Core 实测。

<a id="browser-smoke-settings-collapse"></a>

**设置「收起详情」**：原断言只检查点击后的关闭状态。[工具页](../../scripts/browser_smoke_harness_settings.py#L150-L162)现在先展开执行器并记录可见正文的 ID，再核对同一正文已隐藏、所有卡片的按钮均报收起。[资料库页](../../scripts/browser_smoke_harness_settings.py#L248-L266)先打开使用说明；点击后，普通详情均已关闭，外层「资料库」与内层「授权」仍各自唯一选中，关联面板可见，授权面板仍展开。此操作不点击授权按钮。另在离线 Firefox 合成页面运行同一资料库断言：正常折叠通过；说明未收起、内层失选或双选、外层指错面板、授权面板关闭或隐藏，六种情况均未通过。

复用同一 Core/WebUI 组合和上次默认报告；隔离 Firefox 的第 232、448 项通过。全程 523 项同序、99 张图的名称与尺寸不变，Harness 仍只保存一次、恢复一次。夹具仍为 16 次模拟模型请求、2 次探测，无页面或清理错误；未比较像素，未改产品。

<a id="browser-smoke-harness-semantics"></a>

**系统页保存／恢复说明烟测（已修复）**：[断言](../../scripts/browser_smoke_harness_settings.py#L89-L101)核对可见系统页与最新成功的 `harness.settings.get`：`full_replace` 对应完整替换运行参数、系统提示和工具设置，`restore_startup_baseline` 对应重新使用启动时的 TOML 和环境变量；`overridden` 对应具名覆盖项或无覆盖。不把协议枚举当作页面文案，不改产品和读写顺序，也不新增 RPC。
- 隔离回环 Firefox 实测修订 `0`、覆盖项 `[]`，页面为「相对启动基线已覆盖：无（当前设置与启动配置一致）」和当前[保存／恢复说明](../../plugins/webui/static/views/harness-settings.mjs#L1080-L1084)；旧断言仍要求「全量替换」和 `reset`。16 个受控对照符合预期，含回执缺失、语义错误或互换、错覆盖名和面板隐藏，也确认后续失败回执不替代成功回执、非空覆盖按名称比对；实际 DOM 和观察副本均还原。
- 当时原样默认 Firefox 共通过 232 项，越过系统说明、执行器折叠和检测、添加时采用发现结果及数值边界。随后在锁定状态下选择运行场景超时，尚无 Harness 保存或恢复；该交互见[运行参数解锁烟测](#browser-smoke-runtime-unlock)。

<a id="browser-smoke-runtime-unlock"></a>

**运行参数解锁烟测（已修复）**：[首次读取](../../scripts/browser_smoke_harness_settings.py#L30-L45)核对运行参数可读、字段与写按钮仍锁定、无 Harness 写入；回到运行页时，[保存](../../scripts/browser_smoke_harness_settings.py#L175-L214)与[恢复](../../scripts/browser_smoke_harness_settings.py#L269-L281)都先验证仍锁定，再原生点击「解锁编辑」。保留原场景、类型、保存回执和恢复启动配置断言，不改产品锁、协议或夹具。
- 原样默认回环 Firefox 通过 239 项，包括 `document` 场景选择、带 `expected_revision=0` 且无凭据的唯一 Harness 保存、保存回执修订 `1`、表单一致和窄屏检查。随后停在[提示词注入说明旧断言](#browser-smoke-prompt-injection)，未到晚段恢复。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。
- 聚焦回环 Firefox 复用同一默认读取、保存、恢复语句，通过 15 项。显式重新读取确认保存修订 `1` 的运行参数、场景、阈值和预算；切页后重新锁定，解锁后以 `expected_revision=1` 恢复，再读取确认修订 `0`、`source=config`、无覆盖及初始值。共一次保存、一次恢复，零模型请求、探测或页面错误。后续默认实跑见[目录设置拆分对照](#browser-smoke-catalog-settings)。

<a id="browser-smoke-prompt-injection"></a>

**提示词页注入说明烟测（已修复）**：[断言](../../scripts/browser_smoke_harness_settings.py#L217-L236)使用现有原生展开路径，将可见、非空的内置提示正文逐字与最新成功 Harness 设置回执比对；保留 `tool_schemas`、`system_context_v1` 和全局／工作区按钮检查。核对[现行说明](../../plugins/webui/static/views/harness-settings.mjs#L663-L672)中 Core 每次请求注入工具定义和当前上下文、本页不编辑、重建或授权工具，不再匹配「工具 schema」。不改产品或业务读写顺序，与[会话提示词输入](#browser-smoke-prompt-input)分开验收。
- 聚焦回环 Firefox 使用真实 `harness.settings.get`，展开后的 717 字符正文与修订 `0` 回执一致。改前旧断言仍拒绝；修改后 21 个受控对照符合预期，包括关闭或隐藏、正文不符、回执或页面能力缺失、注入方／频次／授权边界错误及丢失按钮；后续失败回执不覆盖成功值。对照还原观察副本和 DOM，没有新增业务写入、模型请求、探测或页面错误。
- 原样默认回环 Firefox 通过 242 项，包括提示词页、无旧工作区选择入口、设置中心不含 Team。随后停在[会话 Team 能力与队列语义断言](#browser-smoke-team-capabilities)，完整默认和晚段恢复未到达，目录拆分对照仍待验收。夹具仍为五次合成模型请求、一次探测，零拒绝、流错误或页面错误。

<a id="browser-smoke-team-capabilities"></a>

**会话 Team 能力与队列烟测（已修复）**：[断言](../../scripts/browser_smoke_team_overview.py#L8-L45)原生展开「使用说明」，保留 `team.get` 和 `system.info` 的能力一致性、队列抢单及个人计划分离检查。分别验证 `await` 和通用唤醒不可用，完成通知只覆盖自动派发的终态，不保证激活或执行。保留可读的任务列表和黑板，检查面板未暴露旧保存／认领按钮；不改[任务 RPC 与队列合同](m1-contract.md#team-current)、产品或后续业务步骤。
- 隔离回环 Firefox 实测能力相符，旧断言既匹配已失效的合并文案，又要求现行只读面板没有的写控件。修后 24 个受控对照符合预期，包括两侧单边公告、错误执行保证、关闭或隐藏、个人计划混入、缺任务列表/黑板、旧写按钮重现。观察副本与 DOM 均还原；打开 Team 只见 `team.get` 和 `team.message.list`，展开说明不增 RPC，无模型请求、探测或页面错误。
- 当时原样默认回环 Firefox 通过 243 项，进入活动区后因旧 assignment 编辑控件断言读取空节点而停止；见下方[活动区与派发标签烟测](#browser-smoke-team-activity)。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。原有[Core 队列集成测试](../../tests/team_invoke.rs#L576-L614)验证保存、领取、忙成员拒绝及不可抢已领任务；未改 RPC 覆盖。

<a id="browser-smoke-team-activity"></a>

**Team 活动区与派发标签烟测（已修复）**：[断言](../../scripts/browser_smoke_team_overview.py#L46-L76)仅在 `system.info` 公告 `team.completion.list` 时原生展开活动区，核对[快照来源、完成记录显式入口和派发说明](../../plugins/webui/static/views/team.mjs#L409-L425)：`auto_dispatch` 对应最新成功 `team.get`，是否执行由 Core coordinator 决定，展开不读取完成列表。以[现有任务行](../../plugins/webui/static/views/team.mjs#L503-L529)和回执逐 ID 比对，只显示 `manual`／`auto` 或未知值提示；无字段不造标签，空列表不造任务，不恢复编辑器或改变任何产品／RPC 行为。
- 聚焦回环 Firefox 通过 10 项，新会话显示活动快照和真实空任务列表，展开前后均只有 `team.get`、`team.message.list`。单独由回环夹具预置一条 `manual` 待办后读回正确标签；23 个受控判定涵盖关闭／隐藏、误导性派发说明、自动读、缺失／错误标签和旧编辑器，观察副本与 DOM 均还原。最后原生点击[显式读取](../../scripts/browser_smoke_team_overview.py#L79-L93)，仅对当前会话发一次 `limit=50` 请求，返回 `[]` 并展示如实空态；无浏览器 Team 写入、模型请求或页面错误。
- 当时原样默认回环 Firefox 通过 244 项，越过活动区后等待已移除的 `#settings-team-member-name` 超时，见[成员只读展示烟测](#browser-smoke-team-member-read)。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-member-read"></a>

**Team 成员只读展示烟测（已修复）**：[成员夹具](../../scripts/browser_smoke_webui.py#L3286-L3291)复用已有认证回环与[共享只读断言](../../scripts/browser_smoke_webui.py#L3198-L3231)，仅在当前临时会话通过 `team.member.create` 创建一次。需要时原生展开[现行成员区](../../plugins/webui/static/index.html#L87-L91)并刷新：将 `team.get` 的请求、响应和团队根会话与夹具会话比对，再以创建回执 ID 核对可见成员的姓名及上下文。没有旧创建表单，也没有浏览器创建请求；不改产品、RPC 或已通过的活动区和显式完成读取。
- 聚焦回环 Firefox 通过 8 项：创建前无成员，刷新后显示负责人与同 ID 的 `Smoke member`；独立 `team.member.list` 读回该成员，另一临时会话仍为空。18 个受控判定核对会话／成员错配、卡片缺失或关闭、旧表单和浏览器写入，观察副本与 DOM 均还原。浏览器的 Team 请求只有两轮 `team.get`／`team.message.list` 和一次显式完成读取，无模型请求或页面错误；原有[Core 创建与持久化回归](../../tests/team_invoke.rs#L286-L315)通过。
- 当时原样默认回环 Firefox 通过 246 项，越过成员与显式完成记录读取，随后报 `JavascriptException`；聚焦原语句确认是已移除的 `#settings-team-message-sender` 导致 `s is null`，未发消息请求。见[消息只读刷新烟测](#browser-smoke-team-messages-read)。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-messages-read"></a>

**Team 消息只读刷新烟测（已修复）**：[默认步骤](../../scripts/browser_smoke_team_overview.py#L94-L113)原生展开[消息列表](../../plugins/webui/static/index.html#L109-L112)并刷新，要求当前会话新发 `team.message.list`、`limit=100` 和直接数组回执；核对真实空态或逐条可见正文，不出现旧发送表单，不发浏览器发送或成员调用。Core [拒绝无收件人发送](../../src/storage/team.rs#L1883-L1933)，合法的成员投递可能[启动成员](../../src/runtime/team_coordinator.rs#L163-L188)，所以不在活跃的默认会话加夹具写入或改停止状态。
- 聚焦回环 Firefox 通过 10 项、16 个受控判定。消息为空时一次显式刷新返回 `[]`，显示「暂无团队消息」。另确认同一临时会话已停止且不再恢复，隔离客户端仅发一条负责人→已有成员消息；落库 ID、显式发送者、收件人及正文与回执一致。消息通知只引起一次只读刷新；再原生刷新，显示 `worker-directed` 路由、正文与「已收（不代表已处理）」，无注入或消费凭据。负责人输入不变，无成员运行、模型请求或页面错误。既有[Core 投递回归](../../tests/team_vertical.rs#L1006-L1069)和[前端消息路由回归](../../plugins/webui/tests/frontend/team-message-wake.test.mjs#L59-L108)通过。
- 当时原样默认回环 Firefox 通过 247 项，越过消息刷新后在旧基础任务表单等待 `#settings-team-task-subject` 超时，见[基础任务只读烟测](#browser-smoke-team-basic-queue)。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-basic-queue"></a>

**Team 基础任务只读烟测（已修复）**：[默认步骤](../../scripts/browser_smoke_team_queue.py#L9-L18)与[共享队列断言](../../scripts/browser_smoke_webui.py#L3238-L3275)复用认证回环夹具在同一临时会话保存一次，只提供标题和描述，核对 [Core 默认值](../../src/storage/team.rs#L2762-L2808)：`pending`、`manual`、优先级 `0`、无负责人；[自动派发只接收 `auto`](../../src/storage/team.rs#L7745-L7754)。原生打开任务区（如果已收起）并刷新，比对 `team.get` 会话、团队、任务 ID／修订及可见标题、描述和待处理状态，不恢复保存或认领界面，也不改产品／RPC。
- 聚焦回环 Firefox 通过 10 项、23 个受控判定。初始任务列表为空；用真实回执 ID 对上可见的「待处理」和 `assignment manual`，独立 `team.task.list` 读回同一行、另一临时会话仍为空。自动派发可用，但负责人输入不变、无派发／成员运行／完成记录；浏览器不发保存、认领、调用，无模型请求或页面错误。受控对照覆盖错会话、错误任务或字段、卡片缺失／隐藏和意外写入，[既有 Core 回归](../../tests/team_invoke.rs#L863-L889)仍区分省略派发字段与显式 opt-in。
- 当时原样默认回环 Firefox 通过 248 项，越过基础手动任务后停在[阻塞 auto 的首次保存](#browser-smoke-team-blocked-auto)旧表单；不是基础队列回归。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-blocked-auto"></a>

**Team 阻塞 auto 首次保存烟测（已修复）**：[首次保存](../../scripts/browser_smoke_team_queue.py#L21-L31)用同会话隔离 Core 一次提交 `status=blocked` 与 `assignment_mode=auto`，从不先写成 pending。[候选筛选](../../src/storage/team.rs#L7425-L7433)与[事务准入](../../src/storage/team.rs#L7705-L7713)都要求 pending 才能自动派发。复用[基础队列读回](../../scripts/browser_smoke_webui.py#L3238-L3275)，用原生刷新后的新 `team.get` 对账 ID／修订、可见「阻塞」及 `assignment auto`，同时验证 coordinator 可用但没有派发、运行、完成或新增模型尝试。不恢复写控件，不改产品或 RPC。
- 聚焦回环 Firefox 通过 7 项和 25 个受控判定。首次回执为 `blocked/auto`、修订 0、无负责人；独立 `team.task.list` 读回同一行，基础待办不变、另一会话仍为空。原生展开和刷新只发读请求；活动成员可用但负责人输入不变，派发／运行／完成均为零，无模型尝试或页面错误。反例覆盖旧或错会话回执、状态／标签错误、隐藏行、意外浏览器写入及非空活动；[Core 手动准入回归](../../tests/team_invoke.rs#L3610-L3634)仍覆盖阻塞 auto 不可按手动路径执行。
- 当时原样默认回环 Firefox 通过 249 项，越过阻塞 auto 创建；[编辑保留旧步骤](#browser-smoke-team-auto-edit)接着访问已移除的 `#settings-team-task-assignment-mode`，以 `JavascriptException` 停止。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-auto-edit"></a>

**Team 阻塞任务编辑保留烟测（已修复）**：[默认更新](../../scripts/browser_smoke_team_queue.py#L33-L44)用首次保存的同一任务 ID 和 `expected_revision`，显式保持 `status=blocked`，完全省略 `assignment_mode`。[Core](../../src/storage/team.rs#L2788-L2800)从事务中的原任务保留派发方式，按[修订检查和更新](../../src/storage/team.rs#L2903-L2927)推进一版。复用原生队列刷新与阻塞活动断言：回执、同一会话的最新快照和可见「阻塞」／`assignment auto` 一致，无派发、运行、完成或模型尝试。不恢复编辑器，不改产品或 RPC。
- 聚焦回环 Firefox 通过 8 项，另验证 15 个浏览器对照和 4 个回执反例。真实请求的 `task` 对象只含 ID、标题、描述和 `blocked` 状态，修订由 0 到 1；同一 ID／团队仍为 `blocked/auto`、无负责人。带旧修订的隔离对照被 Core 拒绝，独立 `team.task.list` 读回未变，基础待办和另一会话未受影响。浏览器原生刷新只读，负责人输入、活动和模型尝试无变化；[已有存储修订回归](../../tests/team_vertical.rs#L100-L151)仍通过。
- 当时原样默认回环 Firefox 通过 250 项，越过该更新后在[首次显式认领烟测](#browser-smoke-team-first-claim)的旧成员下拉框报错，未发认领。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-first-claim"></a>

**Team 首次显式队列认领烟测（已修复）**：[默认步骤](../../scripts/browser_smoke_team_queue.py#L47-L57)复用同会话的手动待办及活跃成员，由隔离客户端以 `session_id`／`member_id` 仅发一次 `team.task.claim_next`。[Core 认领事务](../../src/storage/team.rs#L3216-L3248)将无主 `pending/manual` 改为 `in_progress/manual`、设负责人并增加修订，不启动成员。复用队列读回与无活动断言，原生刷新核对同 ID／修订和可见「进行中」与[负责人](../../plugins/webui/static/views/team.mjs#L509-L531)，阻塞 `auto` 任务整行不变，不恢复写控件或改 RPC。
- 聚焦回环 Firefox 通过 9 项、19 个浏览器对照和 4 个回执反例。认证夹具实际发一次认领；任务修订由 0 到 1，独立 `team.task.list` 返回同一任务和负责人，另一会话仍为空。原生展开和刷新只发读请求；负责人输入不变，无派发、成员运行、完成、模型尝试或页面错误。缺失或错配的负责人、旧修订、隐藏负责人行和浏览器意外写入均被拒绝；[Core 队列回归](../../tests/team_vertical.rs#L599-L652)仍通过。
- 当时原样默认回环 Firefox 通过 251 项，越过首次认领后在[第二次认领忙拒绝](#browser-smoke-team-busy-claim)的旧按钮超时，未发第二次认领。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-busy-claim"></a>

**Team 第二次认领忙拒绝烟测（已修复）**：[默认步骤](../../scripts/browser_smoke_team_queue.py#L58-L73)由同一认证隔离客户端以相同会话／成员再发一次，匹配 HTTP 200 内的 JSON-RPC 版本和请求 ID，要求无 `result`、[CONFLICT `-32020`](../../crates/plugin-protocol/src/lib.rs#L16)及 [Core 的已有进行中任务原因](../../src/storage/team.rs#L3149-L3157)。不以任意拒绝、空结果或页面文案冒充冲突；原生刷新仍显示首次任务的同 ID／修订／负责人，并比较完整队列不变，不恢复写控件或改 RPC。
- 聚焦回环 Firefox 通过 10 项，另有 14 个错误回执对照、7 个队列对照。两次真实请求参数相同：首次成功，第二次只返回 `team member already has an in-progress task`。独立 `team.task.list` 对上拒绝前后队列，首次任务仍为 `in_progress/manual`、修订 1，阻塞 auto 不变，另一会话为空。原生刷新只发读请求，不合成错误提示；负责人输入、派发／运行／完成和模型尝试均无变化。[Core 忙拒绝及不可抢回归](../../tests/team_invoke.rs#L587-L614)通过。
- 当时原样默认回环 Firefox 通过 252 项且越过忙拒绝，随后在[正向重新入队](#browser-smoke-team-redispatch-admission)的旧创建表单超时。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-redispatch-admission"></a>

**Team 无历史手动任务首次重新入队烟测（已修复）**：[默认步骤](../../scripts/browser_smoke_team_queue.py#L92-L114)仍由[入口能力门](../../scripts/browser_smoke_webui.py#L3321-L3336)检查 `team.task.redispatch`；先用同一隔离会话的认证客户端创建无主 `blocked/manual`，再以同 ID、`expected_revision` 和 `status=pending` 保存。没有确认凭据、`force` 或执行请求，也不合成已移除的弹窗。[Core 对无历史、无活动的任务准许入队](../../src/storage/team.rs#L625-L651)；这不是失败后重派，不改变产品或公开协议。
- 聚焦回环 Firefox 通过 7 项，两次真实保存的精确请求与回执对上独立 `team.task.list`：同 ID 从修订 0 的「阻塞」到修订 1 的「待处理」，保留 `manual`、无负责人及原有内容。已有阻塞 auto 整行不变，另一会话仍为空；两次原生刷新只发读请求，负责人输入不变，派发、运行、完成及模型尝试为零。[Core 无历史转移回归](../../tests/unit/storage/tests.rs#L6577-L6594)和 52 项 Python 烟测测试通过。
- 当时原样默认回环 Firefox 通过 254 项，越过正向重新入队；接着在[禁止状态回退矩阵](#browser-smoke-team-status-guard)准备 `completed` 夹具时卡在旧表单，未到拒绝断言。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-status-guard"></a>

**Team 禁止状态回退烟测（已修复）**：[同一准入矩阵](../../scripts/browser_smoke_team_queue.py#L117-L154)在隔离会话准备 `completed`／`cancelled` 手动任务，复用已有负责人但无执行的 `in_progress` 认领任务，以原 ID 和当前修订各尝试 `pending`／`blocked`。逐一核对相关 JSON-RPC 2.0 回执，无 `result`，[Core `CONFLICT` 和结构化原因](../../src/storage/team.rs#L604-L613)必须是 `team_task_redispatch_denied`／`status_not_blocked`。复用原生只读刷新与完整列表对账，不模拟旧编辑器或客户端拒绝文案，不改产品或协议。
- 聚焦回环 Firefox 通过 8 项。六个真实请求均返回同一原因；独立 `team.task.list` 在每次拒绝后与请求前完全一致，同状态、ID、负责人和修订；三次原生刷新仅发读请求，已有阻塞 auto、其他会话及负责人输入不变。无派发、运行、完成、模型尝试或页面错误。10 个回执反例（含版本／ID 不符、泛冲突、旧修订、附带 `result`、错误子原因）均被拒绝；52 项 Python 测试通过，[既有 Core 六种组合回归](../../tests/unit/storage/tests.rs#L6452-L6555)无需改动。
- 当时原样默认回环 Firefox 通过 257 项，越过六种状态拒绝；随后停在[438px 窄屏烟测](#browser-smoke-team-narrow-read)的旧编辑器开启步骤：阻塞任务仍可读，但卡片已无旧编辑按钮。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-narrow-read"></a>

**438px Team 阻塞任务只读烟测（已修复）**：[默认窄屏步骤](../../scripts/browser_smoke_team_queue.py#L158-L186)复用已存的阻塞任务与[现行只读卡片](../../plugins/webui/static/views/team.mjs#L506-L535)。原生导航、刷新后对账同会话任务列表，校验状态、派发标签和可见的 ID／修订，而非打开已退役的编辑器。无头 Firefox 将请求的 438px 窗口钳到 500px 时，只在本次独占回环 Firefox 校准缩放，断言实际 CSS 宽度严格等于 438，再捕获画面并恢复桌面设置。不改产品、协议或个人任务步骤。
- 聚焦回环 Firefox 通过 7 项，实际 CSS 视口 438px，页面／抽屉／卡片的可视宽度与滚动宽度分别为 438／438、429／429、396／396，卡片完整落在抽屉内，截图 438×611。五类反例均拒绝：较宽视口、隐藏卡片、卡片溢出、隐藏 ID／修订、错误修订。一次原生刷新仅发 `team.get`／`team.message.list`；独立队列读取、活动及领导会话输入不变，无派发、运行、完成、模型尝试或探测。52 项 Python 烟测测试通过。
- 当时原样默认回环 Firefox 通过 263 项，越过实际 438px 卡片及未改动的个人计划检查；停在[共享黑板的旧获取锁步骤](#browser-smoke-team-blackboard-read)，未进入黑板写入。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-blackboard-read"></a>

**Team 共享黑板只读烟测（已修复）**：[默认步骤](../../scripts/browser_smoke_team_blackboard.py#L8-L94)只在隔离夹具中持锁准备同一条目的修订 1（正文）和修订 2（合成相对链接），遵循 [Core 的正文／链接互斥合同](../../src/storage/team.rs#L3429-L3447)。Firefox 原生打开[现行只读面板](../../plugins/webui/static/index.html#L113-L121)并刷新，核对当前会话的条目、修订、锁展示和不可点击的相对链接；[历史按钮](../../plugins/webui/static/views/team.mjs#L796-L807)仅在能力存在时用当前会话和 key 查询，页面历史与独立回执完全一致。不改产品界面、协议或锁规则。
- 聚焦回环 Firefox 通过 9 项：展开、刷新和查看历史都是原生点击，浏览器仅发 `team.get`、`team.message.list`、`team.board.history`，相对链接目标零请求。查询前后现有租约、队列、历史、条目和活动不变，隔离客户端随后释放本轮夹具锁；另一会话仍为空，零模型尝试、探测或页面错误。7 个反例均拒绝，含错会话／key、写控件、可点击链接、错误历史、额外写 RPC 和目标资源加载。仅从能力回执移除历史能力的对照也通过 9 项：按钮禁用且不发历史请求。52 项 Python 烟测测试及[既有 Core 黑板租约回归](../../tests/team_vertical.rs#L163-L251)通过。
- 当时原样默认回环 Firefox 通过 266 项并完成黑板检查，随后停在[空闲成员停止的旧确认步骤](#browser-smoke-team-idle-stop)：[现行成员卡](../../plugins/webui/static/views/team.mjs#L295-L341)没有旧停止按钮，未发 `team.member.stop`。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-idle-stop"></a>

**Team 空闲成员停止后的只读观察烟测（已修复）**：[默认步骤](../../scripts/browser_smoke_team_activity.py#L8-L98)用认证隔离夹具只停止一次当前会话内无活动 run／dispatch 的成员。[Core 既有规则](../../src/storage/team.rs#L1749-L1849)归还该成员的仅认领任务：同 ID 从 `in_progress` 变为 `pending`，负责人清空、修订加一，并写归还原因；已阻塞 auto 和其他任务不变。验证浏览器自动读取而非打开旧停止确认；`completion/stopped` 广播只是[失效通知](../../plugins/webui/static/views/team.mjs#L691-L710)，不等于新增持久 completion。不改 Core、产品或公开协议。
- 聚焦回环 Firefox 通过 7 项。一次真实停止使成员从 `active` 变 `stopped`，手动任务修订 1→2，独立读回恰一条归还系统消息、阻塞 auto／同会话另一认领行及其他会话不变。收到一个无 run／task／dispatch ID 的同会话通知，自动刷新后页面反映停止与归还状态；原生点击读取完成历史仍为空。浏览器只发 `team.get`／`team.message.list`／`team.completion.list`，零新增模型尝试、探测或页面错误。六个受控反例均拒绝，含错会话、带 run 的通知、旧修订／负责人、伪造完成行和浏览器停止调用。52 项 Python 测试和[仅认领归还](../../tests/unit/storage/tests.rs#L5849-L5917)／[停止通知](../../tests/unit/core/team_observation.rs#L142-L180)两项既有 Rust 回归通过。
- 当时原样默认回环 Firefox 通过 268 项并越过空闲停止，随后在[窄屏活动与派发标签烟测](#browser-smoke-team-narrow-activity)读取已移除的分配表单时失败；旧截图实际是 500×814。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-narrow-activity"></a>

**438px Team 活动、完成空态与派发标签烟测（已修复）**：[默认步骤](../../scripts/browser_smoke_team_activity.py#L102-L155)复用[阻塞卡片的视口校准](../../scripts/browser_smoke_browser.py#L43-L55)，校验真实 438px CSS 视口。分别滚动到[现行只读活动面板](../../plugins/webui/static/index.html#L95-L107)、同会话任务的 `assignment manual`／`assignment auto` 标签与完成空态，逐个验证可读且无横向溢出；任务按持久 ID 与 `team.get` 对账，空态须与成功返回空列表的 `team.completion.list` 一致。不恢复旧分配表单，不改产品或协议。
- 聚焦回环 Firefox 通过 6 项：页面／抽屉／两个区块的可视与滚动宽度为 438／438、429／429、397／397，保留完成区滚动位置的截图为 438×611，随后恢复桌面视口。7 个反例均拒绝，含宽屏、关闭活动区、不可见空态／标签、错误标签、横向溢出及错会话。布局检查期间浏览器无 Team RPC，队列、活动、领导会话输入及其他会话不变，无模型尝试、探测或页面错误。52 项 Python 烟测测试通过。
- 当时原样默认回环 Firefox 通过 269 项，阻塞卡片和活动区截图均为 438×611；下一处[自动派发专用成员准备](#browser-smoke-team-auto-member)等待已移除的 `#settings-team-member-name`，尚未创建该成员或启动 auto 派发。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-auto-member"></a>

**自动派发专用成员准备烟测（已修复）**：[默认步骤](../../scripts/browser_smoke_team_auto_dispatch.py#L19-L38)只在当前隔离会话由认证夹具经 `team.member.create` 创建一次，使用专用名称与上下文；复用[现行成员区的原生只读刷新](#browser-smoke-team-member-read)。对账创建回执、独立 `team.member.list` 和新 `team.get` 中的会话及同 ID／修订，实际卡片同时展示「活跃」和「活动：空闲」，后者须与无活动 run／dispatch 的 [Core 投影](../../src/storage/team.rs#L8593-L8615)一致。未恢复创建表单，未改产品、协议或后续自动派发旅程。
- 聚焦回环 Firefox 通过 6 项；浏览器只发同会话的 `team.get`／`team.message.list`，无 Team 活动事件，原有成员、队列、领导会话输入及另一临时会话不变，持久完成列表仍空，无模型尝试、探测或页面错误。13 个反例均拒绝，含旧快照、错会话或成员、错误上下文、停止／忙状态、空闲却带 run 或 dispatch、徽标错误或隐藏、成员区关闭及浏览器调用成员。52 项 Python 烟测测试通过。
- 当时原样默认回环 Firefox 通过 270 项，读回专用成员 `active`／`idle`、修订 0；随后在[首次就绪 auto 任务](#browser-smoke-team-ready-auto)读取已移除的 `#settings-team-task-status` 时出现 `s is null`，未提交自动任务或启动派发。仍为五次合成模型请求、一次探测，无拒绝、流错误或页面错误。

<a id="browser-smoke-team-ready-auto"></a>

**首次就绪 auto 任务准入烟测（已修复）**：[默认步骤](../../scripts/browser_smoke_team_auto_dispatch.py#L525-L538)先配置回环合成响应，再由[认证隔离夹具](../../scripts/browser_smoke_team_auto_dispatch.py#L41-L69)向同会话提交一次 `team.task.save`，显式设置 `auto` 和空依赖，省略状态和负责人。按 HTTP／JSON-RPC ID 对账真实回执（`pending`、修订 0、无主）；[原生队列刷新](../../scripts/browser_smoke_default_journey.py#L167-L208)按同 Team、同会话及任务 ID 对账当前卡片。考虑 [Core 在保存后通知协调器](../../src/core.rs#L3829-L3837)，读回可仍为初始态，也可已由专用成员接手（修订 1），或已成功完成并清空负责人（修订 2）。其他任务不变，浏览器只发同会话读取，不恢复表单或显式 invoke；[后续成功快照](#browser-smoke-team-auto-success-journey)沿用真实夹具回执，不改产品或协议。
- 聚焦回环 Firefox 通过 8 项：暂缓合成响应时同 ID 页面实见「进行中」与预期负责人，释放后读回「已完成」。11 个受控反例均拒绝，含错会话／ID、依赖或分配错误、旧修订、错负责人、隐藏卡片和浏览器写入。仅一次保存、一次派发／run、一次完成；两次回环模型请求（成员执行和领导只读通知），无探测、拒绝、流错误或页面错误。52 项 Python 烟测测试通过。
- 当时原样默认回环 Firefox 通过 277 项，首次刷新已读回修订 2，并验证成员执行、领导只读通知和唯一持久完成记录。七次合成模型尝试、一次探测，无拒绝、流错误或页面错误；随后在[受控 503 的第二条自动任务](#browser-smoke-team-auto-failure-admission)触及已移除的状态控件，尚未提交或触发 503。

<a id="browser-smoke-team-auto-failure-admission"></a>

**受控 503 的第二条自动任务准入烟测（已修复）**：[默认步骤](../../scripts/browser_smoke_team_auto_dispatch.py#L606-L626)先为同一专用成员配置受控 503，再复用[首条任务的认证保存和原生读回](../../scripts/browser_smoke_team_auto_dispatch.py#L41-L69)，只提交一次第二条 `auto` 任务。真实回执为无主 `pending`、修订 0、空依赖；同 Team／会话及同 ID 的卡片可已认领（同成员，修订 1），或按 [Core 失败规则](../../src/storage/team.rs#L6702-L6720)已阻塞（无主，修订 2），不接受成功完成或错误修订。其他任务含先前成功行保持不变，浏览器只发同会话读取；[持久烟测证据](../../scripts/browser_smoke_team_auto_dispatch.py#L767-L829)仍使用真实回执。未改产品、协议或后续失败结算。
- 聚焦回环 Firefox 通过 8 项：暂缓一次受控响应时实见「进行中」及负责人，释放真实回环 503 后实见同 ID「阻塞」且无主。12 个受控反例均拒绝，含错 Team／会话／ID、成功态替代失败态、错误修订或负责人、隐藏卡片以及浏览器写入。第二条恰一次保存、一次派发／run、一次持久失败完成；首条成功记录与其他会话不变。两条任务共四次回环模型尝试（各自的成员执行与领导只读通知），无探测、拒绝、流错误或页面错误。52 项 Python 烟测测试通过。
- 当时原样默认回环 Firefox 通过 288 项：第二条首次刷新时已阻塞、修订 2；原失败结算、唯一失败完成、早先成功记录及两次领导只读通知均通过，九次合成模型尝试含恰一次预期 503，另有一次探测，无额外拒绝、流错误、页面或清理错误。下一实际停点是已移除的成员工具复选框（见[现行显式调用与只读活动烟测](#browser-smoke-team-member-tools)），15 秒断言超时，未进入显式成员调用；晚段恢复、完整默认和目录拆分对照仍未验收。

<a id="browser-smoke-team-auto-terminal-width"></a>

**真实 438px 的成功任务、近期活动及持久完成卡片（已修复）**：旧断言允许至 500px，截图实为 500×814。现行[成功步骤](../../scripts/browser_smoke_team_auto_dispatch.py#L554-L558)复用[共用终态对账、校准及逐卡验收](#browser-smoke-team-auto-narrow-journey)，用原生披露和滚动分别实见同一任务、run 与持久完成／通知 ID；核对真实摘要，通知文案仅证明已保存并排队。检查完整卡片可见、页面／抽屉／披露／列表／卡片无横向溢出、PNG 与实际视口同尺寸，并恢复桌面宽度。只改验收，不改产品、协议或 503 结算。
- 聚焦回环 Firefox 通过 10 项，拒绝 1440px、500px 及 12 个错误卡片或布局对照（含错 ID、隐藏文本、横溢、披露折叠、过度宣称通知已送达及混入写控件）。三张 PNG 实为 438×611；页面、抽屉和卡片的可用／滚动宽度分别为 438/438、429/429、396/396。布局期间零浏览器 Team RPC、无附加派发或调用；独立检查任务、活动、持久完成、领导会话和对照会话均不变。准备该终态共两次合成模型尝试。52 项 Python 烟测测试通过。
- 当时原样默认回环 Firefox 通过 290 项，成功三图均为 438×611；九次合成模型尝试（含一次预期 503）及一次探测，无额外拒绝、流错误、页面或清理错误。当时失败三图仍为 500×814，现已[独立验收](#browser-smoke-team-auto-failure-width)。实际停点仍是已移除的成员工具复选框（见[现行显式调用与只读活动烟测](#browser-smoke-team-member-tools)），未进入显式成员调用；晚段恢复、完整默认和目录拆分对照尚未验收。

<a id="browser-smoke-team-auto-failure-width"></a>

**真实 438px 的 503 失败任务、近期活动及持久完成卡片（已修复）**：旧断言允许至 500px，三图实为 500×814。[失败步骤](../../scripts/browser_smoke_team_auto_dispatch.py#L655-L658)复用[同一终态对账与逐卡几何检查](#browser-smoke-team-auto-narrow-journey)。用同会话的 `team.get` 与 `team.completion.list` 对账同一任务、run、持久完成和通知 ID；实见「阻塞」、无主／修订、失败摘要以及 `http / http_status`。完整卡片可见且无横向溢出；通知只证明保存并入队。只改验收，不改产品、协议或既有 503 结算。
- 聚焦回环 Firefox 通过 9 项，拒绝桌面宽度、500px 及 17 个卡片／布局反例（含错状态／ID／负责人、HTTP 提示错误或隐藏、错误通知声明和写控件）。三张 PNG 均为 438×611，且恢复桌面宽度；布局期间零浏览器 Team 请求，独立读回确认队列、活动、持久完成、负责人对话和对照会话均不变。准备夹具共四次合成模型尝试，其中恰一次预期 503、零探测。52 项 Python 烟测单测通过。
- 无可选模式开关的原样默认回环 Firefox **完整通过 519 项**（退出码 0；失败段四个宽松检查改为三个逐卡片检查）。成功与失败共六图均为 438×611，两个布局段均无新增浏览器 Team 请求。全程 16 次合成模型尝试（含恰一次预期 503）和两次探测，无额外拒绝、流或页面错误。[成员工具活动卡片](#browser-smoke-team-member-tool-width)已另行验收；[目录设置拆分前后对照](#browser-smoke-catalog-settings)已通过；深测仍未验收。

<a id="browser-smoke-team-member-tools"></a>

**显式成员工具循环与只读活动烟测（已修复）**：[默认入口](../../scripts/browser_smoke_default_journey.py#L346-L353)保留工具／完成读取能力门，[工具旅程](../../scripts/browser_smoke_team_activity.py#L151-L273)先用现行面板和同会话 `team.get` 对账专用成员及工具能力，再由既有认证夹具恰一次显式调用 `team.member.invoke(tools: true)`。不恢复已移除的控件。真实回执是同成员的已完成工具 run（2 step、2 request、1 tool）；该[无任务绑定的运行仍保存一条完成行](../../src/storage/team.rs#L6956-L6991)，本例没有通知 ID。原生刷新[近期成员工具](../../plugins/webui/static/views/team.mjs#L202-L242)，同 run 的 `file.read` 只显示 `result`／`effect=none` 等元数据，不显示文件名、正文或写控件。既有队列及成功／503 完成记录不变。Firefox 只验证 [KB 待审核提案工具登记合同](../../scripts/browser_smoke.py#L283-L314)和现行文案，不声称在浏览器执行提案或审批；实际提案行为由[另有的 Rust 集成用例](../../tests/team_tools.rs#L3334-L3373)覆盖。
- 聚焦回环 Firefox 通过 7 项；15 个浏览器反例（含错会话／run、过期读取、写副作用、隐私字段、隐藏卡片及错误批准文案）均拒绝，另有两种缺能力分支完全跳过调用。独立读回确认恰一次调用、一条持久只读工具记录和一条无通知完成，文件、既有队列和完成、KB 提案队列、负责人对话正文及对照会话均不变。两次合成模型尝试，另有一次回环探测；无拒绝、流错误或页面错误。52 项 Python 烟测测试通过。
- 当时原样默认回环 Firefox 通过 444 项，越过整个资料库段，随后在[插件真实状态旧断言](#browser-smoke-plugin-status-read)等待 15 秒超时。共 11 次合成模型尝试（含原有一次受控 503）及一次探测，无额外拒绝、流错误、页面或清理错误，未到晚段恢复。

<a id="browser-smoke-team-member-tool-width"></a>

**真实 438px 的近期成员工具卡片（已修复）**：旧窄图实为 500×814，且画面落在完成列表。[现行窄屏步骤](../../scripts/browser_smoke_team_activity.py#L272-L279)复用[成功／失败卡片的校准、定位和保留滚动截图](../../scripts/browser_smoke_webui.py#L3389-L3436)，在「近期成员工具」实见同次 `team.get` 的 `file.read`、成员／run／步号、`result` 和 `effect=none`；与桌面共用[元数据断言](../../scripts/browser_smoke_team_activity.py#L211-L220)，不显示参数、文件正文或写控件。只改烟测，不改产品，也不重复验收显式调用或 503 结算。
- 聚焦回环 Firefox 通过 8 项，拒绝 1440px、500px 和 18 个卡片／布局反例（含错成员或 run、文件名／正文泄露、裁切、横溢和写控件）。PNG 实为 438×611、完整卡片可读，恢复桌面；布局无新增浏览器 Team 请求、模型尝试或探测。独立读回队列、活动、完成列表、负责人对话、对照会话和夹具文件均不变。夹具仅一次既有成员调用、两次合成模型尝试和一次布局前探测；52 项 Python 烟测单测通过。
- 原样默认回环 Firefox **完整通过 519 项**（退出码 0）：规范化生成的会话／授权 ID 后只替换了这条检查；工具卡片及成功／失败六图均为 438×611，既有六图的布局指标不变。全程 16 次合成尝试（恰一次预期 503）、两次探测，无额外拒绝、流或页面错误。[目录设置拆分前后对照](#browser-smoke-catalog-settings)已通过；深测仍待。

<a id="browser-smoke-plugin-status-read"></a>

**插件真实状态只读烟测（已修复）**：旧断言在「全部折叠」后仍按恰有两个按钮判断，而[只读披露](../../plugins/webui/static/index.html#L408)还包含说明按钮。[现行只读旅程](../../scripts/browser_smoke_catalog_settings.py#L334-L427)原生展开、核对并关闭说明，再点击刷新；对账该次点击唯一成功的空参 `plugin.status` 回执，核对当前阶段、同一实例、Core 脱敏后的地址／认证标签和失败空态。重启入口仅在 Core 公告能力时可见，并由最新快照决定是否可用；本段不点重启，也不发送接入配置写入或其他生命周期请求。不改产品、协议或后续场景。
- 聚焦隔离回环 Firefox 通过 6 项，14 个受控反例均拒绝（含过期或错误回执、旧实例、隐藏披露、无权重启、额外操作及含私密成分的地址／认证标签）。独立读回证明实例、阶段和接入配置不变。另用四种浏览器响应对照核实未公告状态、未公告重启、快照禁止重启和「运行中 → 失败」清除旧地址；它们只验证页面，不代表 Core 实际重启或失败。聚焦均零模型调用、探测或页面错误；52 项 Python 烟测单测通过。
- 当时原样默认回环 Firefox 通过 449 项。插件为「运行中」，实测显式刷新恰一次；接着通过[晚段 Harness 解锁与恢复](../../scripts/browser_smoke_harness_settings.py#L269-L281)，共一次保存和一次恢复，未增加模型调用或探测。全程 11 次合成模型尝试（含既有一次受控 503）及一次探测，无额外拒绝、流错误或页面错误；随后停在[审批历史事实断言](#browser-smoke-approval-history-facts)。

- **默认旅程拆分与能力修正**：[主入口](../../scripts/browser_smoke_webui.py#L3929-L3932)在折叠设置后调用既有接入设置模块，再恢复 Harness 配置。[产品页签](../../plugins/webui/static/views/settings.mjs#L2465-L2474)在能读接入配置或能读插件状态时都会出现，但旧烟测只认前者。现在该步骤在仅有 `plugin.status` 时也打开说明并显式刷新，不允许夹带接入配置请求；只有 `ingress.settings.get` 时只检查“不支持”，两者皆无则不进入、不写结果。[分支单测](../../scripts/test_browser_smoke_webui.py#L612-L656)覆盖四种能力组合，并验证仅有状态能力时夹带接入配置读取、或显式刷新时夹带重启动作都会使检查失败；这些分支并未用旧 Core 或工作台实测。
- 复用上轮报告和同一套二进制；改后隔离 Firefox 的第 449、450 项核对说明与状态。该段仅观测到一次显式 `plugin.status` 读取，返回的运行中实例 ID 与晚段重启前的实例一致。全程 523 项检查同序通过，99 张图名称、顺序和尺寸不变（未比像素），无页面或清理错误。56 项相关脚本单测通过；未改产品，未运行 Office。

<a id="browser-smoke-plugin-restart"></a>

**显式重启与重新登录（已验收）**：[主流程](../../scripts/browser_smoke_default_journey.py#L392-L398)用重启旅程返回的地址继续。缺少状态或重启能力时保留原地址、不操作页面；两项均有时，必须从旧实例实际重启到新实例，不能把“请求已接受”当作“新实例运行中”。

- [旧页请求核对](../../scripts/browser_smoke_catalog_settings.py#L460-L546)：点击前记录位置，取消后须为零次；确认后一直观察到旧通知连接断开、Core 公布新地址，即将离开旧页时才核对。期间必须恰有一条 `plugin.restart`，参数只能是 `{confirm:true}`，同一请求须收到 HTTP 200 和 `accepted:true`。旧检查只数成功响应，会漏掉同次操作中额外失败或未返回的请求；[回归用例](../../scripts/test_browser_smoke_webui.py#L709-L727)覆盖这两类反例和缺能力回退。
- [新页](../../scripts/browser_smoke_catalog_settings.py#L548-L588)须重新登录，读取不同的实例 ID，并核对设置页已渲染该实例的运行状态、重启按钮未禁用；不要求详情默认展开。仅回环的默认 Firefox 实测取消 0 次、确认 1 次，四个后续夹具沿用新地址。对照同一对二进制的上轮报告，525 项检查只对调了旧页提示与最终计数的顺序；99 张图同名、同序、尺寸相同（未比像素），无页面或清理错误。未改产品重启行为，不代表旧 Core 或 Workbench 的重启验收。

<a id="browser-smoke-approval-history-facts"></a>

**审批历史公开事实烟测（已修复）**：旧晚段断言仍依赖已经不存在的 `.approval-summary`。原样报告实际仍有本会话、同 ID 的人工批准记录。把事实核对并入[已有的原生历史披露](../../scripts/browser_smoke_approval_recovery.py#L41-L84)，不再晚段重复进入：用成功 Core 回执定位同一历史卡；折叠标题可见操作、来源和结果，展开可见风险／来源／状态／工具，但不读取操作详情或显示裸审批 JSON。保留现有一次显式 `approval.inspect`，核对请求和回执的会话、审批 ID 与可见备注，结案记录不可再次允许。只改烟测及文档。
- 聚焦隔离回环 Firefox 通过 10 项：空会话诚实显示无记录，有记录时只读展示「运行命令 · 人工审批 · 已允许」和「风险：仅人工 · 来源：人工审批 · 状态：已允许 · 工具：command.execute」。20 个受控反例均拒绝，含错会话／审批 ID、隐藏事实、提前读取、裸 JSON、重复读取和重授权；独立读回确认已保存审批、待核验记录和命令标记文件不变。准备记录只用一次合成模型尝试，历史查看无额外模型、探测或审批写入。52 项 Python 烟测单测通过。
- 当时原样默认回环 Firefox 通过 500 项，越过审批、会话散列、晚段 Harness 恢复和服务商模型发现，随后停在[直接消息唤醒的专用成员准备](#browser-smoke-message-wake-sender)。11 次合成模型尝试（含原有受控 503）、两次探测，无额外拒绝、流错误或页面错误。

<a id="browser-smoke-approval-recovery"></a>

**第二会话：人工审批与未知结果恢复**。[默认旅程](../../scripts/browser_smoke_webui.py#L1044-L1046)使用第二会话自己的审批记录；[人工允许](../../scripts/browser_smoke_approval_recovery.py#L231-L259)只授权这次夹具命令。超时后保留原始未知结果。[取消确认不留记录；接受确认也不代表命令成功](#browser-smoke-native-unknown-acknowledgement)：此时模型请求仍是四次，只有显式恢复后才发出第五次。恢复后原命令标记的内容和修改时间均未变。[审批历史的披露边界](#browser-smoke-approval-history-facts)不变。

过去默认和深测都会为倒计时读两次页面、固定等待 2.2 秒，但只有深测检查读数。现在[只在深测采样](../../scripts/browser_smoke_approval_recovery.py#L10-L26)，默认不读也不等；[两条分支的单测](../../scripts/test_browser_smoke_approval_recovery.py)验证了这一差别，不代表全套深测已运行。除采样以外，拆分前后按调用次序展开的 68 条语句相同（归一会话作用域与报告对象后）。复用相同二进制和上轮基线，隔离默认 Firefox 的 530 项检查同序通过，99 张截图同名同序同尺寸，未比像素；没有改产品授权或恢复行为。

**倒计时必须属于同一条待审批。** 在仅回环的 Firefox 中使用产品审批视图和合成记录：将待审批 A 换成 B、保持截止时间不变，旧检查仍把“剩余 30 秒 → 28 秒”算作通过。现在两次采样都须在预期会话的待审批区找到唯一一条记录；[判定](../../scripts/browser_smoke_approval_recovery.py#L29-L38)要求审批标识、截止时间相同且秒数下降，成功回执仍只有两次读数。同一条审批自然走时通过；换审批、改截止时间、换会话、移入历史和出现两条候选均未登记成功。未发送审批决定或模型请求，未重跑整轮深测。

<a id="browser-smoke-default-approval-entry"></a>

**默认审批入口：第二会话必须来自本次原生新建。** 原先只看列表数量和标题，无法把新会话与当前点击对上。[审批入口](../../scripts/browser_smoke_approval_recovery.py#L263-L363)从创建点击前观察到独立鉴权读回结束。点击前另用不筛生命周期的完整列表确认只有第一会话，避免把复用操作编号的幂等回执当成新建；新建、提交、运行控制、生命周期或审批决定在点击前均未观测到写入，点击后这组方法中仅有一笔 HTTP 200 `session.create`。所选行及 URL 的会话 ID 必须等于返回记录；新会话空闲、无输入或运行，完整日志只有一条序号 `1` 的 `session.created`，其操作编号与[创建请求](../../src/storage.rs#L588-L610)对上。第一会话的元数据、输入、运行和持久／生效停控不变，才把新会话交给原审批旅程。

首次实测后，独立复核用旧操作编号重放复现漏判；补上点击前列表后，只跑一次修正版默认 Firefox，不重跑保留基线。入口未新增回环模型请求或探测，随后审批与 `/compact` 的会话 ID 都与新建回执一致。对照保留基线，537 项检查同名同序，99 张 PNG 同名同序同尺寸（未比像素）；全程仍为 16 次合成模型尝试、2 次探测，未发现页面或清理错误。[定向测试](../../scripts/test_browser_smoke_approval_recovery.py#L208-L344)覆盖已存在会话的重放、截断列表、提前或额外写入、未决回执、错会话／事件和意外副作用。只改烟测，不改变产品创建、审批权限、模式或布局，也不据此验收深测。

<a id="browser-smoke-native-unknown-acknowledgement"></a>

**未知工具结果：原生取消不改变状态，接受只保留「未知」。** [确认检查](../../scripts/browser_smoke_approval_recovery.py#L87-L180)复用 Firefox 原生确认助手，不再用定时脚本点击。两次均核对同一工具及主结果序号的完整警告；取消窗口只读回同一条待核验项，不发核验写入或停止请求。独立鉴权读回也确认核验列表、输入、活动运行、持久与生效控制均不变。

接受后直到独立读回结束，恰有一笔新 `tool.verification.acknowledge` HTTP 200：会话、调用、主结果和操作 ID 一致，持久记录是 `acknowledged_unknown`，唯一新核验输入尚未消费，会话仍停止。缺失现代回执字段不得由旧字段补齐；[合成用例](../../scripts/test_browser_smoke_approval_recovery.py#L58-L206)保留对完整旧形状的检查，不代表旧 Core 已实跑。原断言离线可将其他核验方法、HTTP 失败或错操作误计为通过。

最终同构件隔离 Firefox 退出 0，与保留基线的 537 项检查、99 张 PNG 同名同序同尺寸（未比像素）。取消零写、接受一笔；模型累计仍为四次，显式恢复才发出第五次，原未知结论和命令标记未变。整程 16 次回环模型尝试、2 次探测，无页面或清理错误。只验收默认确认，不改产品、权限或恢复运行语义，不外推到深测。

<a id="browser-smoke-message-wake-sender"></a>

**直接消息唤醒的专用发送成员准备（已修复）**：旧表单在新会话已选中后仍等待移除的成员输入。[现行准备](../../scripts/browser_smoke_webui.py#L8826-L8872)用原生创建回执绑定新空闲会话，认证夹具跟随已验证的当前隔离接入端点，恰一次 `team.member.create`（首次同时由 Core 建队并指定负责人）。复用[共享成员断言](../../scripts/browser_smoke_webui.py#L3198-L3231)原生刷新同作用域，对账实际成员 ID、修订与「活跃／空闲」、Team、负责人和直接消息唤醒能力，不推断 `await` 或通用自动唤醒。[发送前原有会话读回](../../scripts/browser_smoke_webui.py#L8958-L8973)进一步确认输入与运行均为空，模型与探测计数不变；不恢复旧表单或改后续发送。
- 聚焦隔离回环 Firefox 通过 8 项，19 个受控反例均拒绝（含旧或失败回执、跨会话、隐藏或旧修订成员、活动中、写请求和错误负责人）。受控缺能力窗口不创建会话或成员。独立读回一个发送者、同一负责人及 Team；对照会话不变，无队列、消息、派发、运行、完成、模型、探测或页面错误。浏览器 Team 请求只有 `team.get` 与 `team.message.list`。52 项 Python 烟测单测通过。
- 当时原样默认回环 Firefox 通过 503 项，实际在重启后的新接入端点完成准备，原生读回同会话的成员和负责人，发送前输入与运行均为空。模型仍为 11 次合成尝试（含既有受控 503），两次探测，无额外拒绝、流错误或页面错误。随后停在[首条空闲会话消息的旧发送控件](#browser-smoke-message-wake-first-idle-send)。完整默认及目录设置拆分前后对照仍待。

<a id="browser-smoke-message-wake-first-idle-send"></a>

**首条空闲会话的直接消息唤醒（已修复）**：旧发送器已移除；[首条验收](../../scripts/browser_smoke_webui.py#L9077-L9097)复用[发送和原生读回](../../scripts/browser_smoke_webui.py#L8981-L9075)，用同一认证隔离夹具恰一次发送给当前空闲会话的负责人，回执核对发送成员、负责人、Team、原文和 `operation_id = message_id`。不把「已收」当成模型消费：完整状态把同 ID 的 `team_message` 输入连到唯一完成运行的主请求快照，本地模拟模型独立核对原文和只读工具权限。原生团队刷新只读回同一消息及其消费标记；对话显示同 ID、原文与「非用户，只读分诊」，待处理队列清空并显示同一运行。未恢复写控件，也不借用[已验收的停止会话投递](#browser-smoke-team-messages-read)。
- 聚焦隔离回环 Firefox 通过 11 项，21 个受控反例全部拒绝（含错会话、错来源／身份、缺少消费关联、错误队列或运行、隐藏内容、浏览器写入）。认证夹具恰发一次，实际只有一次合成模型尝试、零探测；模型请求中的消息 ID 与持久记录相同，对照会话不变。52 项 Python 烟测单测通过。
- 当时原样默认回环 Firefox 达到 506 项，在接入端点重启后真实通过首条唤醒。本切片新增一次本地模拟模型 POST；全程 12 次合成模型尝试（含既有受控 503），两次探测，零额外拒绝、流错误与页面错误。随后停在[第二条独立消息](#browser-smoke-message-wake-second-send)，默认全程与目录设置拆分前后对照仍待。

<a id="browser-smoke-message-wake-second-send"></a>

**第二条独立消息的只读拒写（已修复）**：旧的第二次发送仍等待已移除的控件。[现行验收](../../scripts/browser_smoke_webui.py#L9099-L9162)复用首条路径，在同一会话首次运行自然结束后再显式发送一次，第二个 `operation_id` 与新的消息、输入、运行对账，首条持久输入与运行不变。两个主请求中只有第一个消费第二条输入；既有本地模拟夹具核对后续收到的确是拒绝。Core 的同 ID 结果为 `denied`、`effect: none`，没有工具意图或启动、审批、未知结果核验或标记文件。原生团队列表与对话保留两条原文和团队来源；从对话展开同一拒绝，活动显示两个运行、零待处理。未恢复写控件或改变产品协议。
- 聚焦隔离 Firefox 通过 15 项，36 个受控反例均被拒绝：含错会话／个人来源、首条被抹去、错消费关联、隐藏拒绝、错误效果及审批或核验提示。共 3 次合成模型尝试（首条 1 次，第二条 2 次）、零探测；对照会话、首条证据和夹具业务文件不变，独立文件对账仅排除 Core 自有状态目录。52 项 Python 烟测单测通过。
- 当时原样默认回环 Firefox 达到 510 项，在重启后的隔离接入端点通过两次唤醒和第二条的真实拒绝。全程 14 次合成模型尝试（含既有受控 503）、两次探测，零额外拒绝、流错误或页面错误。随后停在[手动任务专用成员准备](#browser-smoke-manual-task-member)；默认全程与目录设置拆分前后对照仍待，深测、停止、重试及手动完成未验证。

<a id="browser-smoke-manual-task-journey"></a>

**手动任务与完成通知的默认旅程（已拆出）**：[主流程](../../scripts/browser_smoke_webui.py#L4977-L4993)仍按手动调用能力入场，沿用消息唤醒已核实的会话、Team 和重启后的认证端点。[手动任务旅程](../../scripts/browser_smoke_team_manual_task.py#L9-L242)从准备成员到读回完成通知；成员创建、任务保存和显式调用由隔离夹具各写一次，浏览器只读。成员和任务准入均不新增模型请求，实际调用与负责人的只读唤醒各一次，不触发派发或重试。
- 同一对 Core/WebUI 二进制、仅回环 Firefox：对照上一次默认报告，525 项检查同序通过，99 张截图同名同序同尺寸（未比像素）。[观察器](../../scripts/browser_smoke_team_manual_task.py#L120-L164)读回唯一运行和两条未截断消息；窄图对准带同一运行和任务 ID 的卡片，CSS 视口与 PNG 同为 **438×611**，桌面图为 1440×914。
- [完成读回](../../scripts/browser_smoke_team_manual_task.py#L165-L242)确认任务修订 0→1、负责人清空。留存的完成行、输入事件与负责人请求快照关联同一通知。全程 16 次合成模型尝试（含一次预期 503）、两次探测，零页面或清理错误。本次不覆盖深测、旧 Core 混版或真实 Provider。

<a id="browser-smoke-manual-task-member"></a>

**手动任务专用成员准备（已修复）**：旧烟测仍等已移除的成员输入。[现行准备](../../scripts/browser_smoke_team_manual_task.py#L17-L62)保留手动任务调用能力边界，在两次唤醒后的同一已选空闲会话，用重启后已确认的认证隔离夹具恰一次 `team.member.create`。[共享原生 Team 只读刷新](../../scripts/browser_smoke_webui.py#L3209-L3242)对账新成员 ID、修订、名称／上下文和「活跃／空闲」。独立读回确认只新增该成员及其空闲投影，Team 修订恰增一；Team 身份、负责人、其他成员、任务、消息、输入、运行及完成记录均不变。未恢复写控件，也未改手动任务保存、调用或完成唤醒。
- 聚焦隔离回环 Firefox 通过 7 项，16 个受控反例均被拒绝（含旧或失败回执、错作用域、隐藏或旧修订成员、忙碌以及浏览器写入）。缺能力时跳过，错选会话时在写入前拒绝；对照会话及已有手动任务、已消费消息和运行不变。浏览器 Team 请求只有 `team.get` 与 `team.message.list`；准备本身新增零模型请求、零探测。52 项 Python 烟测单测通过。
- 当时原样默认回环 Firefox 通过 512 项，在接入端点重启后原生读回同一 Team 的新成员（成员修订 0，Team 修订 2）。全程仍为 14 次合成模型尝试（含既有受控 503）、两次探测，无额外拒绝、流错误或页面错误。随后停在[手动任务准入保存](#browser-smoke-manual-task-admission)；完整默认及目录设置拆分前后对照仍待。

<a id="browser-smoke-manual-task-admission"></a>

**手动任务准入保存（已修复）**：不再操作已移除的分配表单。[现行步骤](../../scripts/browser_smoke_team_manual_task.py#L64-L95)用同一认证隔离夹具恰一次 `team.task.save`，把任务保存为已准备成员所有的 `in_progress`。标题不变，描述首尾留白不裁剪，沿用二者之间的空行；[Core](../../src/storage/team.rs#L2754-L2808)默认为 `manual`、工具关闭。复用[共享队列断言](../../scripts/browser_smoke_webui.py#L3244-L3281)，在原生刷新后用同会话 `team.get` 对账 ID、修订 0、可见「进行中」、`assignment manual`、负责人及描述原文。独立任务列表与回执一致，只增这一行和一版 Team 修订；其他任务、成员、活动、消息、输入、运行、完成均不变。这只是保存，不发起调用、派发或完成唤醒，也不恢复产品编辑器。
- 聚焦回环 Firefox 通过 9 项，22 个受控反例均拒绝，包括跨会话／错 ID、旧修订、隐藏或被裁剪留白的描述、错归属／状态、旧表单与浏览器写入。对照 Team 的同名任务和本会话已有任务、已消费消息及运行均不变；缺能力时跳过。浏览器只读 `team.get`、`team.message.list`，保存本身新增零模型请求、零探测。52 项 Python 烟测单测通过。
- 当时原样默认回环 Firefox 走过 514 项检查，在接入端点重启后读回同一 Team／成员的手动任务（任务修订 0、Team 修订 3）。全程仍为 14 次合成模型尝试（含既有受控 503）、两次探测，无额外拒绝、流错误或页面错误。[手动调用入口](#browser-smoke-manual-task-invoke)是下一停点；完整默认与目录拆分前后对照仍待。

<a id="browser-smoke-manual-task-invoke"></a>

**已准入手动任务的显式调用（已修复）**：不再等已移除的成员/任务调用控件。[显式调用](../../scripts/browser_smoke_team_manual_task.py#L97-L119)保留能力门，在重启后的同一认证隔离接入处重读 `team.get`，核对当前会话与准入时的同一任务、修订和成员。恰一次发送 `team.member.invoke`，使用精确 canonical 输入、`tools=false`，不把本地修订对账当作 [Core 权限或 RPC 参数](m1-contract.md#team-manual-task)。真实回执绑定同一 Team／成员／任务／run，`attempt=1`、`dispatch_id=null`，仅单轮文本。
- [原生「查看子会话」](../../plugins/webui/static/views/team.mjs#L331-L338)以新 `team.member.observe` [读回](../../scripts/browser_smoke_team_manual_task.py#L121-L164)唯一已完成运行，核对可见 run／任务 ID、无派发、原样输入和回复；浏览器只读且没有恢复调用面板。原 438px 验收改为真实的成员观察布局，复用现有视口校准。
- 聚焦回环 Firefox 通过 11 项、拒绝 23 个受控反例，包括错作用域／ID、重复运行、派发、裁剪输入、隐藏证据、浏览器调用及恢复旧控件。错选真实对照会话及陈旧修订在发调用前拒绝；独立读回同一运行，对照 Team 不变。窄屏截图实测 438×611；模型增量为一次成员请求和一次独立的自动负责人唤醒，零新增探测。52 项 Python 烟测单测通过。
- 无可选模式开关的原样默认回环 Firefox **完整通过 520 项**（退出码 0），在接入重启后验收同一成员／任务的唯一运行，窄屏截图实测也是 438×611。[原有后续检查](../../scripts/browser_smoke_team_manual_task.py#L165-L242)验证任务完成、负责人解除、修订 0→1，完成通知与被负责人消费的持久输入同 ID。成员请求与自动只读唤醒各一次，无重试；全程 16 次合成模型尝试（含既有受控 503）、两次探测，无额外拒绝、流或页面错误。没有下一处默认超时；[失败卡片](#browser-smoke-team-auto-failure-width)已另行验收；[成员工具活动卡片](#browser-smoke-team-member-tool-width)也已另行验收；[目录设置拆分前后对照](#browser-smoke-catalog-settings)已通过；深测仍未验收。

- **预期收益**：净减 **~15,000–25,000 LOC** 生产代码（含测试脚本约 **~40,000+ LOC**），RPC 降至 ~120 以内。

### Tier 3：战略级瘦身（需产品方向拍板，把全仓从 44 万行压回 ~18–22 万行）

| 选项 | 减法做法 | 预计减重 | 权衡代价（需你确认） |
| --- | --- | --- | --- |
| **S-1 存储单源化** | 取消外部 JSONL 双写，SQLite `events` 表成为唯一权威源，按需导出 JSONL，废除两阶段账本与停机“核弹删会话” | 生产 ~1.0–1.4 万行；测试 ~1.8 万行 | 旧 `data_dir` 需一次性迁移脚本；不能直接用 `cat` 看裸 `.jsonl` |
| **S-2 KB 回归轻量笔记** | 保留 Workspace/Global 笔记 + FTS5 + 分类标签 + 写入确认；砍掉两套合并状态机、模型整理、图谱与 3 张配额表 | 生产 ~2.0 万行（含 `kb.mjs`）；测试 ~3.5 万行；RPC -40 | 若仍需多人合并治理则保留；即使决定退役，也须先证明[旧证据、关系和审核记录可逐项读回](tier3-slimming-plan.md#s2-kb-preservation)，不能只验搜索命中 |
| **S-3 Team 降维为 Subagent** | 砍掉黑板租约锁、DAG 抢单、三阶段投递与独立协调器；保留轻量 `subagent.run()` 复用主 Runtime | 生产 ~1.2–1.4 万行；测试 ~1.4 万行；RPC -25 | 需确认放弃并发黑板抢单，并决定如何处置[旧队列、在途运行和未消费通知](tier3-slimming-plan.md#s3-team-retirement)；保留旧表不等于可以安全重启旧协调器 |
| **S-4 分进程接入** | 保留独立 WebUI 和 Core；[对照现有机制的用途和故障证据](#separate-process-ingress-review)，不预先抽象或移除桥 | 不预估；本批只审查 | 只有具体问题和同版验证支持时，才做不改变鉴权、选区与进程隔离的最小改动 |
