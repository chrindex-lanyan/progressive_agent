# 桌面运行时暂存目录

[暂存脚本](../scripts/stage-runtime.py)在打包前把 Core、WebUI 和选定的插件复制到这里，生成 `runtime-manifest.json`。目录内容随平台和插件选择变化。Windows 可执行文件带 `.exe` 后缀。

~~~text
runtime/
  progressive-agent
  plugins/
    webui/webui
    ssh/plugin.json
    ssh/pa-workspace-ssh
    ssh/helpers/x86_64/pa-helper
    ssh/helpers/aarch64/pa-helper
  runtime-manifest.json
~~~

示例只列出主程序、WebUI 和带两种 Linux 助手的 SSH 插件。请以实际清单为准。桌面端启动时按清单核对运行时文件的 SHA-256。重新编译后请重新[暂存或打包](../README.md#构建)。生成的二进制和清单无需提交。
