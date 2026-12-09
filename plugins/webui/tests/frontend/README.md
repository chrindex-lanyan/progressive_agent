# WebUI 前端验证

在仓库根目录运行：

```sh
node --test plugins/webui/tests/frontend/*.test.mjs
```

使用 Node 原生 test runner 和 fake DOM，无 npm 安装或前端构建。覆盖消息渲染、RPC/事件、设置 CAS、标签与草稿、Provider 发现、团队和资料库交互。`static-graph.test.mjs` 核对静态模块导入及 HTML 引用均在编译资源白名单中。

设置切换、关闭与重开保留普通草稿，并清空未保存的 API Key；显式放弃先确认，取消确认保留草稿。配置放弃保留独立进行中的团队/资料库工作。真实布局、对话框 Escape/遮罩、取消注销及迟到响应由 Firefox smoke 覆盖，入口见[开发指南](../../../../docs/03-detailed-design/development.md#checks)。

权限与审批的真实浏览器定向用例（需 `chromium` 和 `firefox` 在 PATH）：

```sh
node --test plugins/webui/tests/frontend/permission.browser.mjs
```

使用独立临时浏览器配置和 loopback 静态页面，模拟工作台 RPC、审批详情和确认结果，不连接真实 Core 或模型。覆盖权限切换 CAS、取消无写入、完全权限警示、审批中禁用、三种审批来源和刷新恢复，以及未打开工作区时保存全局 AI 自动审批、进入工作区后恢复。

接入插件的独立 HTTP/资源测试在 `../http.rs`，本插件的认证、stdio、超时和回收测试在 `../unit/`。Core 的公共接入契约可通过 `PA_TEST_INGRESS_EXECUTABLE` 验证两个插件。
