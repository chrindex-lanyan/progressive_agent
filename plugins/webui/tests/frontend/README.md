# WebUI 前端验证

在仓库根目录运行：

```sh
node --test plugins/webui/tests/frontend/*.test.mjs
```

使用 Node 原生 test runner 和 fake DOM，无 npm 安装或前端构建。当前共 91 个 `*.test.mjs` 测试文件（1,262 条用例），覆盖消息与 Markdown 渲染、RPC/事件对账、设置 CAS、标签与草稿、`/` 斜杠指令补全、工作区/会话模糊搜索与红黄绿连接状态圆点、恒星光谱思考深度条、审批弹窗与本会话记住、工作区文件树冷启动自动加载/PDF 与 Office（DOCX/PPTX/XLSX）只读预览/在线编辑、本地与远端交互式终端（`@xterm/xterm`）、服务商快速/自定义配置与插件动态门控、多插件管理、MCP 服务配置、团队只读成员观测、按需大黑板与自动续跑交互。`static-graph.test.mjs` 核对全部静态模块导入、HTML 引用与离线第三方预览资源均在编译资源白名单中。

切换设置页签时保留草稿。关闭设置时如有未保存的修改，确认后放弃全部设置草稿，取消则留在原页。消息、图片路径和会话提示词草稿按工作区和会话隔离。配置放弃保留独立进行中的团队与会话任务。真实布局、对话框 Escape/遮罩、取消注销及迟到响应由 Firefox smoke 覆盖，入口见[Firefox 浏览器烟测](../../../../docs/03-详细设计/开发运维与发布指南.md#firefox-smoke)。

权限与审批的真实浏览器定向用例（需 `chromium` 和 `firefox` 在 PATH）：

```sh
node --test plugins/webui/tests/frontend/permission.browser.mjs
```

使用独立临时浏览器配置和 loopback 静态页面，模拟工作台 RPC、审批详情和确认结果，不连接真实 Core 或模型。覆盖权限切换 CAS、取消无写入、完全权限警示、审批中禁用、审批来源展示与刷新恢复，以及旧版 Core 兼容夹具中的遗留设置回显场景（现行 Core 已按 [ADR-095](../../../../docs/03-详细设计/架构决策记录.md#adr-095) 退役全局 AI 自动审批）。

接入插件的独立 HTTP/资源、回环与工作台宿主测试分别位于 `../http.rs`、`../loopback.rs` 与 `../workbench_host.rs`，本插件的认证、stdio、超时和回收单元测试位于 `../unit/`。`webui` 是当前唯一预置接入插件；Core 的公共接入契约测试仍支持通过 `PA_TEST_INGRESS_EXECUTABLE` 环境变量覆盖，以验证自定义接入插件。
