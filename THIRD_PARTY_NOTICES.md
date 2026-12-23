# 第三方依赖许可

本项目自身采用 [MIT 许可证](LICENSE)。Rust 依赖版本锁定在 [Cargo.lock](Cargo.lock)，完整的第三方依赖清单与许可原文由 [scripts/license_inventory.py](scripts/license_inventory.py) 按需在本地生成，仓库与发布包中不直接存放数百份生成文件。

## 生成与校验

```bash
# 拉取 Cargo.lock 中锁定的全部依赖到本地缓存
cargo fetch --locked

# 生成完整许可清单与原文（默认输出到 target/license-inventory/）
python3 scripts/license_inventory.py

# 校验依赖清单与许可文本摘要是否一致
python3 scripts/license_inventory.py --check
```

更新依赖后重新执行上述步骤即可（桌面壳独立锁文件可用 `--manifest-dir desktop` 与 `--manifest-dir desktop/src-tauri`，详见 [desktop/README.md](desktop/README.md)）。遇到缺少许可原文的依赖时，脚本会报错退出以提醒补充。

## 导出归档

需要分发完整第三方许可材料时，可导出为单个压缩包（解压后内部相对链接可直接浏览）：

```bash
python3 scripts/license_inventory.py --export ./target/third-party-licenses.tar.gz

# 指定自定义输出目录
python3 scripts/license_inventory.py --output ./target/licenses-custom --export ./target/licenses-custom.tar.gz
```

## 发布包说明

[pack.sh](pack.sh) 与 [pack.ps1](pack.ps1) 构建的发布包均附带本项目的 `LICENSE` 与本文件；如需全部依赖的许可原文，在源码仓库中按上述命令生成或导出即可。

<a id="document-dependencies"></a>

## 补充说明

- **发布包遗漏许可文件的 crate**：脚本优先提取各 crate 自身携带的许可文件；对少数 crates.io 包内漏打许可文本的依赖，统一在 [third_party/license-overrides/index.json](third_party/license-overrides/index.json) 中通过上游提交链接与 SHA-256 补充原文。
- **内嵌前端库**：WebUI 静态资源内置以下开源库：
  - `KaTeX v0.16.47`（MIT，Copyright (c) 2013-2020 Khan Academy and other contributors，位于 `plugins/webui/static/vendor/katex.min.js`）
  - `@xterm/xterm v5.5.0` 与 `@xterm/addon-fit v0.10.0`（MIT，Copyright (c) The xterm.js authors，位于 `plugins/webui/static/vendor/xterm.js`、`plugins/webui/static/vendor/xterm.css`、`plugins/webui/static/vendor/addon-fit.js`）
  - `pdfjs-dist v4.10.38`（Apache-2.0，Copyright (c) Mozilla Foundation，位于 `plugins/webui/static/vendor/pdfjs/pdf.min.mjs`、`plugins/webui/static/vendor/pdfjs/pdf.worker.min.mjs`（取自上游 `legacy/build/`）及精简 CJK `plugins/webui/static/vendor/pdfjs/cmaps/*.bcmap`）
  - `JSZip v3.10.1`（MIT OR GPL-3.0-or-later，本仓库按 MIT 使用，Copyright (c) 2009-2016 Stuart Knightley, David Duponchel, Franz Buchinger, António Afonso，位于 `plugins/webui/static/vendor/office/jszip.min.mjs`）
  - `docx-preview v0.4.0`（Apache-2.0，Copyright (c) Volodymyr Baydalka，位于 `plugins/webui/static/vendor/office/docx-preview.min.mjs`）
  - `@aiden0z/pptx-renderer v1.2.4`（Apache-2.0，含其浏览器单文件构建中内嵌的 `Apache ECharts v6`（Apache-2.0）、`ZRender`（BSD-3-Clause，Copyright (c) 2013 Baidu Inc.）、`JSZip v3.10.1` + `pako`（MIT）与 `tslib`（0BSD，Copyright (c) Microsoft Corporation），位于 `plugins/webui/static/vendor/office/pptx-renderer.browser.mjs`，已附加针对 ECharts 气泡图 tooltip 文本转义、外链子资源阻断、图表颜色校验与中止清理的安全补丁）
- **其他组件**：生成清单覆盖 `Cargo.lock` 中的全部依赖（含 `ring` 等混合许可组件及其原始 `LICENSE` 文本）。若二次分发涉及 Rust 标准库、musl、SQLite、WebKitGTK/GTK 等系统运行库或工具链组件，请结合实际发行方式一并核对。
