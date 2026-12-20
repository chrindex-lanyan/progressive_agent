# Python DeepSeek Provider 示例插件

本目录保留使用 Python 3 标准库实现的 `provider` 插件参考示例，用于演示如何通过受限 stdio NDJSON JSON-RPC 2.0 协议对接 Progressive Agent Core 的 `provider.complete` 与 `web.search` 接口。

- **定位**：仅作为多语言插件开发参考示例，**不随发布包或桌面端打包**。
- **生产内置版本**：实际随主程序构建和分发的预置 DeepSeek 插件位于 [plugins/deepseek](../../../plugins/deepseek/plugin.json)（原生 Rust 二进制 `pa-provider-deepseek`，运行期无需 Python 3）。

## 本地离线测试

```bash
python3 -B -m unittest examples/plugins/python-deepseek/test_plugin.py -v
```
