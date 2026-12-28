# Provider 流式协议兼容性复核

本次复核针对 PA 通过兼容网关使用 Anthropic Messages 和 OpenAI Responses 的场景，重点检查有效回复被丢弃和重试提示滞留。以本地构造的事件序列和回环 HTTP 服务验证。缺少现场原始响应，不能把历史上所有空回复归因于同一问题。

## 结论与处理

| 级别 | 触发场景和影响 | 核对位置与处理 |
| --- | --- | --- |
| [Blocker] 已修复 | 兼容服务先在思考块起始帧给出签名，随后输出思考文字。原实现报 `continuation_thinking_after_signature`，整轮失败 | `src/providers/anthropic.rs:1518,1595,1619` 区分起始签名和最终签名增量。起始签名原样保留，若末尾再次提供则必须一致。仍拒绝冲突签名、重复最终帧和最终帧后追加思考 |
| [Blocker] 已修复 | `message_delta` 只带累计用量，随后网关返回过载错误。原实现先报 `missing_delta`，从而丢失可重试的过载分类 | `src/providers/anthropic.rs:1683` 只合并该帧用量，继续等待后续事件。仍要求完整内容块、停止原因和结束帧 |
| [Blocker] 已修复 | 新尝试已在输出，底部仍显示重试。连续失败时旧预览也可能提前消掉重试提示 | `plugins/webui/static/views/run-notices.mjs:105` 和 `workspace.mjs:821` 按运行、步骤和尝试标识区分预览与失败记录。收到新文字恢复运行显示，完整提交后才记录成功 |
| [Suggestion] 保留现状 | Responses 非流式正文缺少消息 ID 和注解 | `tests/unit/providers/responses.rs:1682` 覆盖 HTTP 200 的完整 JSON 回复，原实现在该测试中通过，无需生成虚构 ID。工具调用仍需能唯一匹配 |
| [Suggestion] 待样本 | 同一个思考块出现多段不同的签名增量。可能是分段传输，也可能是两个互相冲突的最终值 | `src/providers/anthropic.rs:1619` 暂保留拒绝。若能确认特定服务约定分段，优先在对应适配器合并，避免改变所有历史续接的解释 |

## 请求如何进入历史

1. `src/runtime/turn.rs:4117` 为同一请求快照的每次发送生成独立尝试标识，并记录额度和请求开始事件。
2. Anthropic 收集器按块索引合并思考、正文和工具参数，在 `message_stop` 检查块闭合和停止原因。官方[流式事件说明](https://platform.claude.com/docs/en/build-with-claude/streaming)描述的签名出现在思考块末尾。起始签名是兼容服务的另一种发送顺序。
3. Responses 收集器按[流式事件类型](https://developers.openai.com/api/reference/resources/responses/streaming-events)处理增量、完成项和终态。`src/providers/responses.rs:1524` 检查状态及错误，`src/providers/responses/continuation.rs:1320` 核对续接内容。终帧缺项时可以采用已完成项，只有文字碎片时不能推断工具调用。
4. `model.preview` 只供实时显示。只有完整成功的响应进入正常助手历史和工具调度。发生失败后，`src/providers/chat.rs:574` 负责分类，`src/runtime/retry.rs:63` 在总次数内处理空回复、一次性协议重试和临时网络错误。本次没有提高次数或改变压缩策略。

## 参考实现

以下路径相对 1 号开发虚拟机的 `reference/`。核对范围包括仓库可见的适配器、重试策略和测试，未对外部 SDK 内部行为作推断。

- DSH（`deepseek-harness`，`a27af8b272`）的 `packages/llm/llm-pi-ai/src/adapter.ts:151,487` 通过 pi-ai 发送请求，关闭内层重试。`stream.ts:192` 把正常停止但没有内容块归类为空回复。`packages/llm/llm/src/retry-policy.ts:20` 将空回复、无效工具参数、限流和临时传输错误列入默认重试范围。另一个原生 DeepSeek 适配器 `llm-deepseek/src/translate.ts:80,183` 拼接签名片段，并检查内容块与停止原因。
- ZCode（`82a618d4`）的 `apps/zcode-cli/packages/adapters/src/model/model-execution.ts:340` 在 AI SDK 之前加兼容处理。`anthropic-stream-compat.ts:315` 暂存起始签名，缺少签名增量时在块末尾补发，样例见 `tests/model-execution.test.ts:921`。`openai-responses-json-compat.ts:34` 为特定非流式 JSON 补齐 SDK 所需字段。`empty-completion-retry.ts:15` 单独限制空回复重试次数。
- PA 直接解析提供商事件。建议把确定等价的格式差异留在各自收集器里，避免把所有协议错误都放进网络重试队列。复测时应区分只有思考、终帧缺失、工具身份冲突和服务商主动报错。采样只需事件名、顺序、块类型、字段是否存在和错误码，不记录凭据、思考原文或签名。

## 本地复核命令

```sh
cargo test --locked -p progressive_agent --lib -- providers::anthropic:: providers::responses:: runtime::retry::
node --test plugins/webui/tests/frontend/turn-fold.test.mjs
```

重点用例为 `thinking_signature_at_start_allows_text_until_the_final_delta`、`stream_usage_only_updates_do_not_end_content_or_hide_failure` 和 `loopback_non_stream_json_response_and_gateway_error_are_handled`。
