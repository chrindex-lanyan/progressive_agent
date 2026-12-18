# 第三方依赖许可

本文件是维护指引，不是全部依赖的许可证正文。依赖版本由 [Cargo.lock](<Cargo.lock>) 固定；完整声明、索引和原始许可文本由[本地生成脚本](<scripts/license_inventory.py>)生成，不提交几百份生成文件，也不需要 GitHub CI/CD。

## 生成与更新

~~~bash
# 首次使用或更新依赖后，先准备锁定依赖的完整本地缓存
cargo fetch --locked

# 离线生成；默认输出到被Git忽略的target/license-inventory/
python3 scripts/license_inventory.py

# 核对锁文件、依赖集合和全部许可文本摘要，不写文件
python3 scripts/license_inventory.py --check
~~~

更新依赖后再次执行 fetch → 生成 → check；不手工修改生成文本（桌面壳独立锁文件可用 `--manifest-dir desktop` 与 `--manifest-dir desktop/src-tauri`，详见 [desktop/README.md](desktop/README.md)）。缺少版权/许可原文或需人工复核的条目会使命令非零退出，不能当作完成。

## 单文件导出

~~~bash
python3 scripts/license_inventory.py --export ./target/third-party-licenses.tar.gz

# 也可指定生成目录
python3 scripts/license_inventory.py --output ./target/licenses-custom --export ./target/licenses-custom.tar.gz
~~~

导出归档只包含当前索引的声明、索引和原始文本，不混入旧缓存残留；保留生成目录，不覆盖已有导出文件。解压后的相对链接仍有效。

## 发布打包

[pack.sh](<pack.sh>) 不再执行 cargo fetch，也不会把自动生成的第三方许可材料放进发布包；发布包只带本项目 LICENSE 与本说明。需要完整清单、索引和原文时，在源码仓库按上面的命令生成或导出，不依赖仓库根目录预置几百个文件。

## 缺少许可文本的依赖

生成器优先使用各 crate 发布包内的许可文件；仅对发布包遗漏文本的少数精确 name/version，使用 [third_party/license-overrides/index.json](<third_party/license-overrides/index.json>) 中经人工审核、固定提交 URL 与 SHA-256 绑定的补充原文。当前共登记 10 项补充：`delegate` 0.13.5、`pageant` 0.2.5、`r-efi` 5.3.0/6.0.0、`russh` 0.66.1、`russh-cryptovec` 0.66.0、`russh-util` 0.66.0、`selectors` 0.41.0（MPL-2.0）以及 `winapi-i686-pc-windows-gnu`、`winapi-x86_64-pc-windows-gnu` 0.4.0；override 不替代 crate 已有文本，也不改变其 SPDX。其他依赖缺少可用的许可/版权原文时，生成或 `--check` 会非零退出并要求人工核对，不会把所有依赖改称 MIT。

WebUI 静态资源还内嵌了单文件第三方前端库 `KaTeX v0.16.47`（MIT 许可，Copyright (c) 2013-2020 Khan Academy and other contributors，随 `plugins/webui/static/vendor/katex.min.js` 打包进 `webui` 二进制）。

本项目自身使用 [MIT](<LICENSE>)。Cargo 清单保守包含普通/dev/build registry 依赖（包含如 `ring` 0.17 等含混合 ISC/OpenSSL/BoringSSL/Apache-2.0 声明的原生加密组件，请保留生成器产出的原始 `LICENSE` 文本），不代表每项都链接到产物；Rust 标准库、musl、SQLite 及其他系统工具链组件的实际发行范围另行核对，不能从 Cargo 清单推定全覆盖。

<a id="document-dependencies"></a>

