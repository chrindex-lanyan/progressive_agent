# 上下文压缩实现：收益优先裁剪、自适应保留与 L2 预算

| 项目 | 内容 |
| --- | --- |
| 文档状态 | 现行实现说明，对应 A/B/C1/C2、小窗口输出预留修复与 D 的评估结论。 |
| 适用范围 | 主会话在发送前因硬预算、窗口或软压力触发的自动压缩，以及显式 `/compact`。 |
| 实现位置 | [`src/compaction.rs`](../../src/compaction.rs) 负责计划、覆盖、预算与校验；[`src/runtime/turn.rs`](../../src/runtime/turn.rs) 负责 Step 内冻结、摘要请求、重测、准入与快照发布。 |
| 相关文档 | [上下文治理设计](context-governance-20261031.md#l2-compact)、[会话交互与预算](sessions.md#metrics)、[验证基线](../02-system-specification/validation.md)。 |

本文说明一次主请求在发送前如何按 L1、L2 两级压缩：L1 只裁剪可替换的旧工具结果；L2 用有界模型摘要覆盖更老的一段连续历史。重点不是“发生过哪些提交”，而是当前代码为什么这样排序、怎样计算预算、哪些内容绝不能动，以及失败时请求会落到哪里。

## 1. 数据流：从 L1 计划到重建主请求

压缩发生在 Step 的固定边界。此时模型、窗口、输出上限、提示词、工具集和历史视图都已冻结；压缩只改变本次请求的投影，不改写原始事件。主流程可以概括为五步：

```text
冻结主视图与配置
  -> 初始 body 测量，判断硬门失败 / 软压力 / 手动压缩
  -> L1 计划并应用，重新测量 body
  -> 仍不满足（或需要继续压缩）时规划 L2 coverage
  -> 复用或新发一次摘要请求，应用摘要并重新测量
  -> 可选一次 C2 续接；通过准入后写入 plan + snapshot，再重建主请求
```

### 1.1 L1 计划

入口在 `RuntimeService::prepare_main_request_plan`。它先根据 `compaction` 设置建立主视图，计算初始请求体和硬门状态，再冻结一个 effective recent 保留条数。L1 由 `compaction::plan_l1` 生成：只考虑 `role=tool`、长度达到候选阈值、且不在保护集中的结果；计划完成后立即在内存视图上应用并重新测量，不修改持久历史。

如果 L1 后请求已经能进入硬门，且没有软压力或手动命令，流程直接结束，不调用摘要模型。若仍超硬门，或者原始请求本来能放下但已进入软压力、又或者用户显式执行 `/compact`，才进入 L2。

### 1.2 L2 计划与摘要请求

`prepare_l2` 用**已经应用 L1 的视图**和同一 effective recent 保留条数，选择最老的一段连续、工具配对闭合的历史作为 coverage。选择受最近的保留窗口、unknown 效果、工具调用/结果配对和摘要输入预算共同限制。

摘要输入有两种来源：

- 已有可验证候选：冻结请求体、模型选择、摘要配置和传输实例全部匹配时，直接读取已冻结的摘要 asset，不重新调用模型，也不消耗新的摘要额度。
- 没有可复用候选：按冻结的摘要配置新建一个 tool-free 请求，快照目的为 `context_summary`，输出一个受字段上限约束的 JSON 摘要。结果先写成 `context.summary.candidate`，只有后续主快照成功发布时，才追加 `context.summary` 的 `status=ok` 审计。

应用摘要后重新测量主请求。若仍不满足，C2 可能用首候选的 rendered summary 作为 prior 追加一次续接；否则进入窗口宽限、原样回退或阻断。

### 1.3 主请求重建与发布

只有主请求通过 `l2_admission` 或被明确允许的窗口 fallback 接纳后，运行时才构造 `Plan`、编码 plan bytes、写入 v4 主快照（携带 plan 与 summary asset 依赖），并在快照成功后追加摘要审计。发送阶段再根据冻结快照重建实际主请求。

失败路径按上下文区分：原始请求本来能发送时，手动压缩失败可回退未压缩请求并记录 `manual_compact_failed`；原始请求已超预算时，返回 `context_blocked` 或 `l2_summary_insufficient`，不会静默删除保护内容或伪造摘要。

## 2. A：L1 按可节省字节优先

### 2.1 候选和保护集

L1 的候选不是所有工具结果。一个结果要进入候选，至少要满足：

- 消息角色为 `tool`，且带有可校验的工具结果事实；
- 内容字节数达到 `candidate_threshold = max(l1_min_result_bytes, l1_preview_bytes + 512)`；
- 不在保护集：最近窗口、unknown 效果、已压缩目标、协议续接所需状态等；
- 截断后确实变小，且节省量达到 `min_savings_bytes`。

保护集的语义没有因为 A 改变。最近窗口、unknown 效果、未闭合工具配对、已压缩目标仍然拒绝 L1；工具调用/结果配对不完整时，整个变换不会被接受。

### 2.2 选择顺序

A 把“从历史开头取前 N 个”改为“先按收益排序，再按历史顺序输出”：

1. 扫描完整历史，计算每个合法候选的 `savings = 原字节 - 替换后字节` 与替换正文 SHA-256。
2. 当启用 L2 且历史存在同模型选择、同摘要配置的最新已应用 v4 主快照时，读取其 L2 覆盖前缀内的已应用 L1 transform 摘要映射（`plan_l1_with_pinned`），按三档确定性键 `(tier, Reverse(savings), index)` 排序：
   - `tier = 0`：单条原始内容字节数达到剩余摘要输入预算（`summary_input_budget - prior_summary_bytes - 512`），作为快速通道优先裁剪明显超大的单条工具结果；若因 JSON 双重转义、包装开销或并行多工具组导致固定 L1 仍无法通过硬门/恢复缩减，计划阶段自动回退一次纯收益 Top-K（`use_l2_pins = false`，且两轮合计新发 L2 摘要仍不超过 2 次），从源头杜绝固定项死锁；
   - `tier = 1`：命中最新 v4 L2 覆盖前缀且当前重新生成的替换正文 SHA-256 仍完全一致（若 `l1_preview_bytes` / 头尾比例等策略变更，摘要失配自动降回 `tier = 2`）；
   - `tier = 2`：其余候选（未启用 L2 或无匹配固定项时全部落入本档，与纯 `savings` 降序一致）。
3. 只保留前 `max_transforms` 个。配置值默认 64，范围为 1 到 64，代码中的绝对上限是 `MAX_TRANSFORMS = 64`。
4. 入选候选再按历史索引升序重排，按历史顺序生成 `PlanTransform`。
5. 未入选候选记录为 `max_transforms` 跳过原因；跳过列表受 64 条上限约束，截断前优先保留 `recent_window` / `unknown_effect` 保护项，再按历史索引升序输出。

这样做的直接效果是：当可裁剪结果超过上限时，大收益结果不会因为位置靠后而被小收益结果挤出；同时最终计划中的 transform 顺序仍与历史一致，便于 replay 和审计。

### 2.3 没有改变的部分

- `min_savings_bytes` 仍是硬门槛，不会为了凑满数量而接受负收益或零收益变换。
- `l1_preview_bytes`、头尾比例和截断算法没有改变。
- 最近窗口、unknown 效果、工具配对等保护没有放宽。
- plan 的确定性、编码校验和 replay 语义保持不变。

实现锚点：`0201b59`。对应回归是 `plan_l1_keeps_large_savings_when_candidates_exceed_max_transforms` 以及既有的确定性、保护和回放测试。

## 3. B：按输入预算自适应保留 recent 窗口

### 3.1 配置值只是上限

`l1_keep_recent_messages` 仍表示保留窗口的**配置上限**，不是每次都保留这么多条。运行时由统一的 `ContextBudget` 从有效总窗口扣除输出预留与固定信封得到严格可用输入预算：

```text
effective_window       = min(context_window, context_budget_tokens)   // 无显式 cap 时取 context_window
main_strict_limit      = max(0, effective_window - max_output_tokens - 256)
```

然后用 `effective_keep_recent_messages(messages, configured, main_strict_limit)` 计算本次冻结的实际保留条数。

### 3.2 计算过程

设配置值为 `C`，实际保留条数为 `K`：

```text
if effective_input_budget == 0 or C <= 2:
    K = C
else:
    byte_budget = floor(effective_input_budget * 16 / 100)
    从最新一条历史消息向旧遍历，每条按 serde_json 序列化后的字节数累计
    在不超过 C 的前提下，接受累计字节 <= byte_budget 的消息
    至少保留 2 条；第 2 条即使超过 byte_budget 也要保留
    K = min(C, max(2, 接受条数))
```

要点：

- “最近”按主视图的历史尾部计算，第一条 system 消息不参与计数。
- 单条消息的大小使用 `serde_json::to_vec` 的字节数，而不是字符数或 token 数。
- 16% 是 **main_strict_limit 的 16%**（已扣除 `max_output_tokens + 256`）。现有硬门以 1 byte 近似 1 token，因此这个比例在门禁口径下可近似视为字节预算；它不是模型的真实 tokenizer 计量。
- 硬下限是 2 条。即使前两条自身已经超过 16%，也会保留这两条，避免没有最近上下文。
- `K` 永远不会大于配置 `C`；自适应只会缩小窗口，不会放大。
- 预算为 0 时退回配置值，避免在不可用窗口上做无意义的收缩。

### 3.3 L1 与 L2 共享同一个值

冻结出的 `K` 在同一次压缩尝试中同时用于 L1 的保护集和 L2 的 coverage 计算。L2 计划中的 `keep_recent_messages` 与 `l1_keep_recent_messages` 都写这个 effective 值；只含 L1 的旧 plan 不新增字段，继续按原 schema 解码。

这避免了“L1 按自适应窗口保护，L2 却按旧配置覆盖最近消息”的不一致，也让旧 plan 的回放格式保持不变。实现锚点：`c5d3d0f`。

## 4. C1：L2 摘要输入预算与 wire 安全

### 4.1 绝对上限与动态预算

L2 摘要输入有一个绝对硬上限：

```text
L2_SUMMARY_INPUT_MAX_BYTES = 1 MiB = 1,048,576 bytes
```

真正用于本次计划的 canonical 输入预算是 `B`，由 `ContextBudget` 的有效总窗口 `W_eff = min(context_window, context_budget_tokens)` 与输出预留 `O` 计算：

```text
B = min(1 MiB, max(0, W_eff - O - 2048))
```

其中：

- `W_eff` 是当前有效总窗口（显式 `context_budget_tokens` 同时约束主请求与 L2 摘要请求）；
- `O` 是 `max_output_tokens`，必须在摘要请求中为输出留出的空间；
- 2048 bytes 是固定摘要提示、输入信封和边界余量的保守预留；
- 所有减法使用饱和减法，窗口小于输出预留和 2 KiB 时 `B = 0`。

`B = 0` 是合法的“本次不规划摘要”，不是计划损坏：`plan_l2_coverage_after` 返回 `None`，调用方按没有合法覆盖处理，不会发出空摘要或把负预算写成错误计划。

### 4.2 canonical coverage 使用 B

coverage 的字节计量使用 canonical 的历史投影（含固定摘要提示、条目和 prior summary），上限就是 `B`。这层计量不包含 Provider JSON 转义后的最终 wire 体积，因此还需要独立的 wire 检查。

### 4.3 wire 检查多预留输出

摘要请求在真正构建 body 后必须满足：

```text
body_bytes + O + 256 <= W_eff
```

这个检查同时用于两处：

- `l2_input`：在生成 `L2Input` 和请求摘要之前，构建实际摘要 body 后检查；
- `context_summary` 快照的最终准入：在冻结请求真正进入发送前再次检查。

256 bytes 是固定信封和边界余量；`O` 是输出预留。此前只检查 `body + 256 <= W`，没有为输出留空间；C1 后摘要请求不能把窗口全部占满而把输出挤出去。

### 4.4 配置没有改变

C1 没有改变摘要的 `provider_config` 生成方式：仍使用冻结模型、同一窗口和输出上限，关闭 thinking/effort 等推理开销，只让结构化摘要文本使用输出预算。候选复用仍要求快照、模型选择、provider config 和传输实例一致；因此 C1 不会让旧候选或旧 plan 因配置形状变化而失配。

实现锚点：`ef84309`。

## 5. C2：一次有界的 L2 续接重试

### 5.1 触发条件

首个**本次 Step 新生成**的摘要应用后，只有同时满足以下条件才考虑第二次摘要：

1. 应用首候选后主请求仍不满足严格硬门；
2. `after_bytes < before_body_bytes`，即首候选确实让请求变小；
3. 用首候选的 rendered summary 作为 prior，仍能规划出**新的、连续的合法 coverage end**；
4. 首摘要消耗后剩余请求额度 `remaining_requests >= 2`，即为第二次摘要和主请求各留一次。

复用的旧候选不触发 C2：只有本 Step 新发出的首摘要才具备“继续向前扩展”的资格。

### 5.2 追加一次 L2Extension

满足条件时，运行时以首候选的 summary 作为只读 prior，追加一个 `L2Extension`：

```text
L2Extension {
    previous_candidate_id,
    previous_covered,
    covered,
}
```

新 coverage 必须比首候选更宽，并且新摘要请求使用同一冻结配置、同一输入预算和同一保护集。第二次摘要成功后：

- 必须重新应用摘要并测量主请求；
- 只有 `second_bytes < after_bytes` 且 `l2_admission` 通过时才替换首候选；
- 否则保留首候选，继续走窗口 fallback 或 `l2_summary_insufficient`。

`l2_admission` 的通过包括严格硬门，以及声明窗口下满足“确实变小、未超过 1% 宽限上限”的 fallback。C2 不要求首候选一定落在 1% 宽限内，也不放宽主请求硬门。

### 5.3 上限和失败语义

- 每次 L2 尝试最多新发两次摘要：首摘要加一次续接；不存在第三次。
- 首摘要至少需要 2 次请求额度；续接在首摘要后再检查一次剩余额度，始终为主请求保留一次。
- 续接失败、输出非法、没有新的合法 end、或第二次没有更小/仍超准入，都保留首候选，不把未采纳的第二候选写入已应用计划；若最终阻断，在 `context_blocked` 的 `detail.l2.extension_retry` 中记录尝试结果。
- 存储错误、停止或 poisoned 状态仍向上传播，不会被伪装成可回退的摘要失败。

实现锚点：`8fd4dd2`。对应新增回归是四个 `ctx04` 用例，覆盖触发续接、额度不足、无新 end、续接失败四种路径。

## 6. D：硬门估算与“本轮不改”的证据

### 6.1 当前硬门

主请求的硬门是：

```text
body_bytes + O + 256 <= min(context_budget_tokens, context_window)
```

其中 `O` 是冻结请求的 `max_output_tokens`，`W_eff = min(context_budget_tokens, context_window)` 为统一有效总窗口（方案 A）：主请求硬门、L2 摘要输入/wire 检查、软压力字节阈值（`main_strict_limit` 的 90%，保证即使 `O >= 10% × window` 也先于硬门触发）、自适应 recent 保留预算、以及 `team_tools` 成员请求准入全部由 `compaction::ContextBudget` 单一派生。UTF-8 文本的 token 数不超过字节数，因此这个字节上界对 tokenizer 是保守安全的。运行时另有用于审计和计划记录的估算：

```text
estimate = body_bytes + O + 256
```

新发布的冻结计划在 `PlanGate.budget_tokens` 中直接记录 `W_eff`（不再额外加 `O`），使 `input_limit_bytes` 与 `main_strict_limit` 完全一致；L2 的 1% provider window fallback（仅当 `main_strict_limit > 0`、模型窗口已声明且摘要确实缩小时生效，上限为 `min(1% × window, 16 KiB)` 叠加在 `window - O - 256` 之上，同时受显式 cap 与 2 MiB wire 上限约束）使用计划格式 **v4**（`PLAN_FORMAT_VERSION_V4`），消除旧 v3 校验器在 `(window - O - 256, window - 256]` 区间的死区。历史 v1/v2/v3 计划继续按原契约只读解码与回放。

### 6.2 失败会话数据

D 阶段检查的失败会话是 `9f00100a-f9f5-48df-8183-4a770f8272ec`：

| 观察点 | 数据 |
| --- | --- |
| `seq4204` 的请求 body | 1,004,604 bytes |
| 同一观察点的 Provider prompt | 288,439（约 0.2871 body 比例） |
| `seq4213` 的请求 body | 1,015,996 bytes |
| 该会话的 1% window fallback 上限 | 1,009,744 bytes |
| `seq4213` 超出 fallback 上限 | 6,252 bytes |

同一批 682 个样本几乎全部来自 `deepseek-flash`；主请求的 Provider prompt/body 比例集中在 0.2631–0.2910。也就是说，按字节计的硬门在这批样本上明显比 Provider 的 prompt token 计量更保守，确实存在“实际还有空间但本地判定失败”的误拒。

### 6.3 为什么仍然不放宽

这些数据足以证明**存在误拒**，但不足以证明可以安全放宽：

- 样本几乎集中在单一 Provider/模型，不能外推到其他路由、窗口声明或 tokenizer；
- 0.2631–0.2910 是这批英文/代码样本的比例，CJK、JSON 转义、工具 schema 和图片投影可能显著改变字节/token 关系；
- 失败会话的 body 已超过 1% fallback，但不是真实的 Provider 溢出恢复样本；没有证明放宽后不会触发真实 400 或输出截断；
- 硬门同时承担预算保护和窗口准入责任，输出预留另计入 estimate 与 wire 检查；直接改成 `bytes/4` 或按样本比例缩放会把未知风险转成线上失败。

D 的“不直接放宽字节门”仍然有效：没有跨 Provider/CJK 的真实使用量，不能改用 provider usage 系数或固定 `bytes/4`。但本轮随后通过统一的 `ContextBudget` 收口了所有预算派生：主请求与 L2 摘要均在 `W_eff` 内预留 `max_output_tokens`，窗口 fallback 改为以 `window - O - 256` 为基线的计划格式 v4，避免大小输出预留下的死区或静默失效。下一步仍建议做 **shadow 遥测**：记录 body bytes、Provider prompt tokens、估算比例、模型/路由、窗口、输出预留、硬门/fallback 结果和最终发送结果（不记录正文或秘密），为以后是否引入 tokenizer 感知估算提供证据。

## 7. 冻结、回放与安全不变量

| 对象 | 必须保持的行为 |
| --- | --- |
| Step 配置 | 模型、窗口、输出上限、提示词、工具集、compaction 设置在 Step 边界冻结；摘要和主请求不能用压缩过程中变化的新配置替换旧值。 |
| L1/L2 计划 | plan 记录 before/after、gate、L1 transforms/skips、L2 coverage、保留条数和 summary 引用；发布前校验版本、范围、字节变化和保护集。 |
| 摘要候选 | 候选绑定 `request.snapshot`、请求 SHA-256、传输实例、模型选择和 provider config；扩展候选还绑定前一候选 ID 与前后 coverage。候选本身不是已应用状态。 |
| 快照与审计 | 只有主快照成功写入后，才追加 `context.summary(status=ok)`；审计只存 asset 引用、覆盖 ID、计数和 usage 等元数据，不内联摘要正文。 |
| replay/export | 先应用 L1，再按 post-L1 内容校验 L2 coverage digest 并替换摘要；校验 summary asset hash、coverage、插入位置、保留窗口和扩展链。旧 v1/v2/v3 plan 与旧投影按原契约回放。 |
| 工具配对 | 最近窗口中的 assistant `tool_calls` 必须与 tool 结果成组闭合；L1 不得拆开配对，L2 coverage 不得跨过未闭合调用。 |
| recent/unknown | recent 窗口、unknown 效果和未核验副作用结果不能被 L1 裁剪，也不能被 L2 覆盖。 |
| Provider 配置 | 摘要与主请求的 provider config 分开冻结；候选复用要求实际冻结配置完全一致，避免用旧摘要冒充新配置下的结果。 |
| 主请求额度 | 首摘要预留摘要请求加主请求；C2 续接再预留一次摘要加主请求；最多两次摘要，绝不耗尽主请求额度。 |

补充边界：

- 存在 opaque continuation、根图片投影或未知协议状态时，不进行会改变前缀的压缩；不能把“原文还在磁盘”当作可以重写历史前缀的理由。
- 摘要消息只作为 assistant 只读上下文注入，不带工具调用，不获得 user/system 权限，也不把摘要内容当作新的业务指令。
- `MetadataOnly` 导出不承诺精确回放；Full 导出和 replay 才核对 plan、资产和最终请求字节。

### 7.1 有界 Provider Overflow Recovery（结构化错误码）

文本请求的本地 UTF-8 字节硬门已保守覆盖常规超窗，但特殊 token、隐藏协议开销或非文本因素仍可能触发远端拒绝。共享错误分类器（`src/providers/chat.rs` 的 `classify_provider_error` 与 `inference_http_error`）与主循环（`src/runtime/runner.rs`、`src/runtime/turn.rs::snapshot_main_for_overflow`）提供**单步最多 1 次**有界恢复：

- **仅认结构化错误码**：对 HTTP `400` / `413` 最多有界读取 `4 KiB` JSON，仅当结构化 `code` / `type` 为 `context_length_exceeded` 或 `model_context_window_exceeded`（以及 Anthropic 流式 `stop_reason = "model_context_window_exceeded"`）时映射为不可重试的 `context_window_exceeded`。**绝不解析自由文本 `error.message`**，**绝不读取 `401` / `403` 响应体**，空 `413` 与普通 `400 invalid_request_error` 保持原样。
- **单步有界与回放不变量**：仅当 `compaction.enabled && (l1_enabled || l2_enabled)` 且至少剩余 1 次请求额度（新发 L2 摘要仍要求 `remaining_requests >= 2`）时尝试；不消费已由首快照提交的 `input_ids`（恢复快照写 `input_ids = []`）、不重复附加 `auxiliary` / `reminder`（`deliver_pending_wake` / `deliver_occurrence` 已将 `reminder.injected` 写入历史）、清空已随首快照 `model.request.started` 计入提醒状态的 `help_reminder`、不消费排队中的 `/compact`、不置 `context_blocked`；不改写原图或含 `provider_continuation` 载体的受保护历史；跳过同 `(run_id, step_id)` 已生成的相同 L2 候选以避免违反归档 `reused` 约束；仅当重建主请求体**严格小于**失败快照体时发布恢复快照、记录 `audit.note`（`action = "provider_overflow_recovery"`，关联 `failed_snapshot_event_id` 与 `recovery_snapshot_event_id`）并重发主请求一次；再次失败直接终止，不循环。
- **已知协议边界**：若部分 Anthropic / DeepSeek 兼容网关在 HTTP `400` 中仅返回 `type: "invalid_request_error"`、把超窗说明放在自由文本 `message` 中而无结构化错误码，本机制按设计不会盲目触发压缩恢复。

## 8. 测试证据与已知风险

### 8.1 已记录结果

| 范围 | 结果 | 说明 |
| --- | --- | --- |
| `l2_fallback` | 51/51 通过 | 含 256K/64K、500K/64K、软压力早于硬门回退、v4 死区单调性、`operator_cap` 约束 L2 摘要与旧宽前缀复用、C2 审计、L1-L2 前缀固定及结构化溢出恢复回归。 |
| `compaction::tests` | 30/30 通过 | 含 `ContextBudget`、v4 门禁单调性、v3 旧回放、L1 保护性 skip、3 档 `plan_l1_with_pinned` 固定与超大尾部抢占、自适应 keep 与 L2 预算/wire 校验。 |
| `providers::chat` / `anthropic_vertical` | 52/52 与 29/29 通过 | 含四协议 HTTP 400/413 结构化超窗映射、自由文本/空 413 负例、401/403 不读体、Anthropic 流式 `model_context_window_exceeded` 恢复与签名思考前缀保护。 |
| 格式与静态检查 | `cargo fmt --all -- --check`、`cargo clippy --offline --locked --workspace --all-targets -- -D warnings` 通过 | 全工作区零告警。 |

C2 新增的四个回归：

- `ctx04_strict_overflow_spends_one_extension_and_grows_coverage`：首摘要后仍超严格门，追加一次 extension，覆盖扩大且最终主请求通过。
- `ctx04_max_requests_two_sends_one_summary_without_an_extension`：额度只够一次摘要加主请求，不续接，保留首候选并进入不足语义。
- `ctx04_no_new_legal_end_keeps_the_first_candidate_for_window_fallback`：没有新的合法 coverage end，不发第二次，首候选走窗口 fallback。
- `ctx04_extension_failure_keeps_the_first_candidate_without_a_third_call`：第二次输出非法时保留首候选，不产生第三次调用。

### 8.2 C1 的测试调整

C1 曾把原本依赖多段 extension 的部分旧用例改为“复用已覆盖前缀”；统一 `ContextBudget` 后已重新补齐 fitting prefix 的手动 `/compact` 推进、软压力持续推进以及 L1 策略变更后回退旧 prefix 的三条 `ctx03` 回归。这个调整没有删除对扩展链的校验：`local_summary_wire_over_window_shrinks_a_carried_prefix_extension` 仍在 256K 窗口下产生真实的 carried-prefix extension，并新增“把 `previous_candidate_id` 篡改为自身”必须 replay 失败的断言；C2 又用 `ctx04_strict_overflow_spends_one_extension_and_grows_coverage` 覆盖了第二次扩展的 lineage 篡改。

### 8.3 已知风险与未覆盖

- **replay 的预算口径仍偏宽**：`projection::verify_l2_summary` 仍按 1 MiB 绝对上限检查摘要输入，没有按 plan 生成时的动态 `B` 重建并校验。正常冻结输入不会超过 1 MiB，但窗口缩小或未来改变 `B` 时，回放可能接受计划阶段不会选择的摘要输入。需要后续把动态预算写入并核对 replay，不能只依赖绝对上限。
- **没有真实 Provider 溢出恢复与 256K/64K 线上 E2E 样本**：结构化溢出恢复已具备本地 loopback / SSE 回归，但尚无真实线上端点 400、窗口拒绝与输出截断样本；且仅在自由文本 `message` 报告超窗（无结构化 `code`）的网关不会触发自动恢复。
- **没有 CJK/多路由 tokenizer 对照**：硬门仍按 1 byte 近似 1 token；D 的样本几乎全是 `deepseek-flash`，没有覆盖 CJK、不同协议、不同 tokenizer 或不同窗口声明的误拒率和安全边界。
- **文档同步**：`sessions.md` 已同步 C2 语义：一次 L2 尝试最多新发两次摘要（首摘要加一次续接），主请求额度仍始终预留；旧“每步一次摘要”的表述已删除。

## 9. 相关文档

- [上下文治理设计：L2 摘要与手动 /compact](context-governance-20261031.md#l2-compact)：设计目标、保护集和手动压缩语义。
- [会话交互与预算](sessions.md#metrics)：会话因本地上下文检查暂停后的恢复行为、候选复用和请求额度约束。
- [验证基线](../02-system-specification/validation.md)：历史门禁、离线/隔离验证口径和真实环境未覆盖范围。
