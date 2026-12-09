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

更新依赖后再次执行 fetch → 生成 → check；不手工修改生成文本。缺少版权/许可原文或需人工复核的条目会使命令非零退出，不能当作完成。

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

生成器优先使用各 crate 发布包内的许可文件；仅对发布包遗漏文本的少数精确 name/version，使用 [third_party/license-overrides/index.json](<third_party/license-overrides/index.json>) 中经人工审核、固定提交 URL 与 SHA-256 绑定的补充原文。当前登记 `r-efi` 5.3.0/6.0.0、`selectors` 0.41.0（MPL-2.0）与 `winapi-i686-pc-windows-gnu`、`winapi-x86_64-pc-windows-gnu` 0.4.0；override 不替代 crate 已有文本，也不改变其 SPDX。其他依赖缺少可用的许可/版权原文时，生成或 `--check` 会非零退出并要求人工核对，不会把所有依赖改称 MIT。

本项目自身使用 [MIT](<LICENSE>)。Cargo 清单保守包含普通/dev/build registry 依赖（包含如 `ring` 0.17 等含混合 ISC/OpenSSL/BoringSSL/Apache-2.0 声明的原生加密组件，请保留生成器产出的原始 `LICENSE` 文本），不代表每项都链接到产物；Rust 标准库、musl、SQLite 及其他系统工具链组件的实际发行范围另行核对，不能从 Cargo 清单推定全覆盖。

<a id="document-dependencies"></a>

## 可选文档插件

文档插件的 Python 环境独立于 Cargo 库存，精确版本由 [requirements.txt](plugins/python-documents/requirements.txt) 固定。发布包只包含插件源码和依赖清单；不内嵌或自动安装以下包。操作者提供的环境、分发 wheel 内附带的本地库及其许可须一并保留，不能用 Cargo 库存覆盖它们。

| 包与已验证版本 | 包元数据的许可 | 直接/间接依赖 |
| --- | --- | --- |
| python-docx 1.2.0 | MIT | 直接 |
| openpyxl 3.1.5 | MIT | 直接 |
| python-pptx 1.0.2 | MIT | 直接 |
| pypdf 7.0.0 | BSD-3-Clause | 直接 |
| defusedxml 0.7.1 | PSFL（随包 PSF 许可文本） | 直接 |
| lxml 6.1.3 | BSD-3-Clause；随 wheel 的 libxml2/libxslt 等原文另列 | 间接 |
| Pillow 13.0.0 | MIT-CMU；随 wheel 的图像库原文另列 | 间接 |
| typing_extensions 4.16.0 | PSF-2.0 | 间接 |
| XlsxWriter 3.3.1 | BSD-2-Clause | 间接 |
| et-xmlfile 2.0.0 | MIT | 间接 |

以上为独立验收环境的元数据核对，不宣称逐项进入 Core 二进制，也不替代 wheel 所附许可与版权全文。更新版本须重新做格式/恶意输入/资源限制回归与许可核对；不能仅放宽握手版本检查。

PDF 页面预览另使用操作者提供的系统 bubblewrap、Python、Poppler GLib、PyGObject、Cairo/pycairo 及字体环境。发布包仅含本项目的渲染 worker 源码，不包含这些系统二进制、库或字体；其版本与许可不由上述 Cargo 或 Python wheel 清单覆盖。已验证版本及部署边界见源码仓库的 `docs/03-detailed-design/development.md`（“可选 PDF 预览环境”一节），实际系统包的许可与版权声明须随其分发方式保留。

Office 页面预览另需部署方提供 LibreOffice 外部运行时，配置见源码仓库的 `docs/03-detailed-design/development.md`（“可选 Office 预览环境”一节）。发布包不内嵌或自动下载 LibreOffice、配套系统库及字体。部署分发应保留各组件的许可与版权声明。
