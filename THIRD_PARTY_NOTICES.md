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
- **内嵌字体**：WebUI 静态资源内置以下未修改字体：
  - `HarmonyOS Sans SC`（Regular / Medium / Bold，Copyright 2021 Huawei Device Co., Ltd.，遵循 HarmonyOS Sans Fonts License Agreement，原始字体与完整许可协议位于 [plugins/webui/fonts/HarmonyOS_Sans_SC/LICENSE.txt](plugins/webui/fonts/HarmonyOS_Sans_SC/LICENSE.txt)）
  - `Noto Sans Mono`（Hinted Regular / Bold，Copyright 2015 Google Inc. All Rights Reserved.，SIL Open Font License 1.1，原始字体与完整许可协议位于 [plugins/webui/fonts/Noto_Sans_Mono/LICENSE](plugins/webui/fonts/Noto_Sans_Mono/LICENSE)）
- **其他组件**：生成清单覆盖 `Cargo.lock` 中的全部依赖（含 `ring` 等混合许可组件及其原始 `LICENSE` 文本）。若二次分发涉及 Rust 标准库、musl、SQLite、WebKitGTK/GTK 等系统运行库或工具链组件，请结合实际发行方式一并核对。

## HarmonyOS Sans Fonts License Agreement

```text
License Notice
Copyright 2021 Huawei Device Co., Ltd.
HarmonyOS Sans Fonts Software is licensed under HarmonyOS Sans Fonts License Agreement.

--------------------------------------------------------------------------------
HarmonyOS Sans Fonts License Agreement

THIS HARMONYOS SANS FONTS LICENSE AGREEMENT ("AGREEMENT") IS A LEGAL AGREEMENT BETWEEN YOU (EITHER A SINGLE INDIVIDUAL, OR SINGLE LEGAL ENTITY) AND HUAWEI DEVICE CO., LTD.( "LICENSOR")FOR THE USE OF THE HARMONYOS SANS FONTS ACCOMPANYING THIS AGREEMENT.BY DOWNLOADING,COPYING OR OTHERWISE USING HARMONYOS SANS FONTS YOU INDICATE THAT YOU AGREE TO BE BOUND BY ALL OF THE TERMS OF THIS AGREEMENT. IF YOU DO NOT AGREE TO THE TERMS OF THIS AGREEMENT, YOU MAY NOT DOWNLOAD, COPY OR OTHERWISE USE THE HARMONYOS SANS FONTS, AND YOU SHALL PROMPTLY DESTROY AND DELETE ALL THE HARMONYOS SANS FONTS.

1.Definition  
"HarmonyOS Sans Fonts" shall mean the collection of fonts software components provided by Licensor under this Agreement and clearly marked as "HarmonyOS¬ Sans".

"YOU" shall mean an individual or legal entity exercising permissions granted by this Agreement. 

2.GRANT OF LICENSE

Subject to the terms and conditions of this Agreement, Licensor hereby grant YOU a non-transferable, non-exclusive, royalty-free, revocable, worldwide copyright license to use,copy, merge, embed, bundle, redistribute and/or sell unmodified copies of HarmonyOS Sans Fonts with any software except for fonts software，subject to the  following conditions:
1)YOU shall make a prominent notice in the software to state that HarmonyOS Sans Fonts are used. 
2)YOU may not make any modifications to HarmonyOS Sans Fonts or any of their individual components. 
3)Neither HarmonyOS Sans Fonts nor any of their individual components may be redistributed or sold in a stand-alone base. This limitation does not apply to any work created by using HarmonyOS Sans Fonts. You can freely distribute or sell your work, such as materials, logos, application software etc. created by using HarmonyOS Sans Fonts.
4)YOU shall retain the copyright notice and this Agreement in any copies of HarmonyOS Sans Fonts.

3.Termination
This Agreement will be automatically terminated if YOU breach any of this Agreement.

4.NO WARRANTY
YOU AGREE THAT THE HARMONYOS SANS FONTS ARE PROVIDED BY LICENSOR ON AN "AS IS" BASIS. LICENSOR MAKES NO WARRANTY, EXPRESSED OR IMPLIED OR STATUTORY, WITH RESPECT TO ANY OF THE HARMONYOS SANS FONTS, INCLUDING WITHOUT LIMITATION, ANY IMPLIED WARRANTIES OF MERCHANTABILITY, SATISFACTORY QUALITY, FITNESS FOR A PARTICULAR PURPOSE OR NON-INFRINGEMENT.

5.NO LIABILITY

IN NO EVENT SHALL LICENSOR BE LIABLE FOR ANY DIRECT OR INDIRECT, SPECIAL, INCIDENTAL OR CONSEQUENTIAL DAMAGES (INCLUDING WITHOUT LIMITATION, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) ARISING IN ANY WAY OUT OF THE USE OF OR INABILITY TO USE HARMONYOS SANS FONTS, WHETHER UNDER THEORY OF CONTRACT, TORT (INCLUDING NEGLIGENCE), STRICT LIABILITY OR OTHER LEGAL THEORY, EVEN IF LICENSOR HAS BEEN ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

YOU EXPRESSLY ASSUME ALL LIABILITIES AND RISKS FOR USE OF HARMONYOS SANS FONTS. SHOULD THE HARMONYOS SANS FONTS PROVE DEFECTIVE, YOU ASSUME THE ENTIRE COST OF ALL NECESSARY SERVICING, REPAIR OR CORRECTION.
```

## SIL Open Font License 1.1 (Noto Sans Mono)

```text
Copyright 2015 Google Inc. All Rights Reserved.

This Font Software is licensed under the SIL Open Font License,
Version 1.1.

This license is copied below, and is also available with a FAQ at:
http://scripts.sil.org/OFL

-----------------------------------------------------------
SIL OPEN FONT LICENSE Version 1.1 - 26 February 2007
-----------------------------------------------------------

PREAMBLE
The goals of the Open Font License (OFL) are to stimulate worldwide
development of collaborative font projects, to support the font
creation efforts of academic and linguistic communities, and to
provide a free and open framework in which fonts may be shared and
improved in partnership with others.

The OFL allows the licensed fonts to be used, studied, modified and
redistributed freely as long as they are not sold by themselves. The
fonts, including any derivative works, can be bundled, embedded,
redistributed and/or sold with any software provided that any reserved
names are not used by derivative works. The fonts and derivatives,
however, cannot be released under any other type of license. The
requirement for fonts to remain under this license does not apply to
any document created using the fonts or their derivatives.

DEFINITIONS
"Font Software" refers to the set of files released by the Copyright
Holder(s) under this license and clearly marked as such. This may
include source files, build scripts and documentation.

"Reserved Font Name" refers to any names specified as such after the
copyright statement(s).

"Original Version" refers to the collection of Font Software
components as distributed by the Copyright Holder(s).

"Modified Version" refers to any derivative made by adding to,
deleting, or substituting -- in part or in whole -- any of the
components of the Original Version, by changing formats or by porting
the Font Software to a new environment.

"Author" refers to any designer, engineer, programmer, technical
writer or other person who contributed to the Font Software.

PERMISSION & CONDITIONS
Permission is hereby granted, free of charge, to any person obtaining
a copy of the Font Software, to use, study, copy, merge, embed,
modify, redistribute, and sell modified and unmodified copies of the
Font Software, subject to the following conditions:

1) Neither the Font Software nor any of its individual components, in
Original or Modified Versions, may be sold by itself.

2) Original or Modified Versions of the Font Software may be bundled,
redistributed and/or sold with any software, provided that each copy
contains the above copyright notice and this license. These can be
included either as stand-alone text files, human-readable headers or
in the appropriate machine-readable metadata fields within text or
binary files as long as those fields can be easily viewed by the user.

3) No Modified Version of the Font Software may use the Reserved Font
Name(s) unless explicit written permission is granted by the
corresponding Copyright Holder. This restriction only applies to the
primary font name as presented to the users.

4) The name(s) of the Copyright Holder(s) or the Author(s) of the Font
Software shall not be used to promote, endorse or advertise any
Modified Version, except to acknowledge the contribution(s) of the
Copyright Holder(s) and the Author(s) or with their explicit written
permission.

5) The Font Software, modified or unmodified, in part or in whole,
must be distributed entirely under this license, and must not be
distributed under any other license. The requirement for fonts to
remain under this license does not apply to any document created using
the Font Software.

TERMINATION
This license becomes null and void if any of the above conditions are
not met.

DISCLAIMER
THE FONT SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO ANY WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT
OF COPYRIGHT, PATENT, TRADEMARK, OR OTHER RIGHT. IN NO EVENT SHALL THE
COPYRIGHT HOLDER BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
INCLUDING ANY GENERAL, SPECIAL, INDIRECT, INCIDENTAL, OR CONSEQUENTIAL
DAMAGES, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF THE USE OR INABILITY TO USE THE FONT SOFTWARE OR FROM
OTHER DEALINGS IN THE FONT SOFTWARE.
```
