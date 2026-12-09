# 插件适配指南（Plugin Adaptor Guide）

本文面向希望为 Progressive Agent 扩展外部工具、后台能力、模型服务商或接入端的开发者。全文遵循“先选型 → 最小可运行示例 → 安装调试 → 验收上线”的主线，所有字段与命令均与当前代码实现一致。

> 完整字段表、硬限制与线协议定义请参阅[插件接口文档](../04-plugin-api/plugin-api-reference.md)。

---

## 1. 适配前选型：该写哪类插件？

在动笔写代码前，先按场景对照下表，避免写错扩展点：

| 你想实现的能力 | 推荐方案 | 原因 |
| --- | --- | --- |
| 让模型调用外部 CLI、数据库只读查询、工单系统、专用文件解析 | **编写 `tool` + `oneshot` 插件**（最推荐） | 按需拉起、无常驻内存开销、天然带超时与进程组回收、WebUI 自动生成配置表单 |
| 需要常驻内存索引、本地文件监听或长连接队列 | **编写 `daemon` 插件** | 由 `PluginSupervisor` 托管生命周期、热重载、指数退避与有界日志查看 |
| 接入 OpenAI / Anthropic 兼容的新模型服务商 | **无需写插件** | 直接在 WebUI「设置 → 服务商与模型」点一键模板配置即可 |
| 接入非标准模型网关或自定义搜索后端 | **编写 `provider` 插件** | 参考 [plugins/python-deepseek](../../plugins/python-deepseek/run.py)，由 Core 接管凭据、重试与审批 |
| 接入新的交互终端（自定义桌面端、CLI、IM 桥） | **编写 `ingress` 插件** | 基于 [pa-plugin-protocol](../../crates/plugin-protocol/src/lib.rs) 实现 `stdio` 或 `loopback` 接入 |
| 给 WebUI 增加某种文件的页面可视化渲染 | **不要写成 Core 插件** | Core 严格拒绝 `preview` 类型与非 `ingress` 的 `display_aware: true`；渲染归 WebUI 原生 JS 或可选 Python venv（见[第 5 节](#webui-display-decoupling)） |

---

## 2. 实战一：10 分钟适配一个 `tool` 插件（按次调用）

下面演示编写一个名为 `text-stats` 的只读工具插件：模型传入工作区内相对路径，插件统计文件的行数、字数与 SHA-256 摘要并返回结构化结果。

### 2.1 目录结构

```text
/home/你的用户名/pa-plugins/text-stats/
├── plugin.json
└── run.py
```

### 2.2 编写清单 `plugin.json`

```json
{
  "id": "text-stats",
  "name": "text-stats",
  "title": "文本统计工具",
  "version": "0.1.0",
  "kind": "tool",
  "lifecycle": "oneshot",
  "description": "统计工作区文本文件的行数、词数与 SHA-256 摘要。",
  "platform": ["linux"],
  "command": "python3",
  "args": ["run.py"],
  "env_allowlist": ["PATH"],
  "capabilities": ["tool.invoke"],
  "config_schema": {
    "type": "object",
    "additionalProperties": false,
    "properties": {
      "max_bytes": {
        "type": "integer",
        "title": "单文件读取上限（字节）",
        "description": "超过该大小时拒绝读取，避免内存膨胀。",
        "minimum": 1024,
        "maximum": 10485760,
        "default": 1048576
      }
    }
  },
  "provides": {
    "display_aware": false,
    "media_types": [".txt", ".md", ".log"],
    "tools": [
      {
        "name": "file_stats",
        "description": "统计工作区内指定文本文件的行数、字符数、字节数与 SHA-256。",
        "parameters": {
          "type": "object",
          "properties": {
            "path": {
              "type": "string",
              "description": "相对于当前工作区根目录的文件路径。"
            }
          },
          "required": ["path"],
          "additionalProperties": false
        },
        "read_only": true,
        "timeout_ms": 10000,
        "builtin_backed": false
      }
    ],
    "providers": []
  }
}
```

> 关键点：`builtin_backed` 必须为 `false`（或省略），Core 才会把它自动注册为主模型可见的 `plugin_text_stats__file_stats` 工具。

### 2.3 编写入口脚本 `run.py`

```python
#!/usr/bin/env python3
"""Minimal Progressive Agent oneshot tool plugin (NDJSON JSON-RPC 2.0)."""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sys


def reply(req_id, *, result=None, error=None) -> None:
    frame = {"jsonrpc": "2.0", "id": req_id}
    if error is not None:
        frame["error"] = error
    else:
        frame["result"] = result
    sys.stdout.write(json.dumps(frame, ensure_ascii=False, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def resolve_confined(workspace_dir: str, rel_path: str) -> Path:
    root = Path(workspace_dir).resolve(strict=True)
    candidate = (root / rel_path).resolve(strict=True)
    # 防止 ../ 或符号链接逃逸出工作区根目录
    candidate.relative_to(root)
    if not candidate.is_file():
        raise ValueError("target is not a regular file")
    return candidate


def main() -> int:
    raw = sys.stdin.readline()
    if not raw:
        return 1
    req = json.loads(raw)
    req_id = req.get("id", 1)
    if req.get("method") != "tool.invoke":
        reply(req_id, error={"code": -32601, "message": "unsupported method"})
        return 1

    params = req.get("params") or {}
    tool = params.get("tool")
    args = params.get("arguments") or {}
    config = params.get("config") or {}
    workspace_dir = params.get("workspace_dir")

    if tool != "file_stats":
        reply(req_id, error={"code": -32601, "message": f"unknown tool: {tool}"})
        return 1
    if not workspace_dir or not isinstance(args.get("path"), str):
        reply(req_id, error={"code": -32602, "message": "missing workspace_dir or path"})
        return 1

    try:
        target = resolve_confined(workspace_dir, args["path"])
        max_bytes = int(config.get("max_bytes", 1048576))
        data = target.read_bytes()
        if len(data) > max_bytes:
            raise ValueError(f"file exceeds max_bytes ({len(data)} > {max_bytes})")
        text = data.decode("utf-8", errors="replace")
        reply(
            req_id,
            result={
                "path": args["path"],
                "bytes": len(data),
                "lines": text.count("\n") + (0 if not text or text.endswith("\n") else 1),
                "chars": len(text),
                "sha256": hashlib.sha256(data).hexdigest(),
            },
        )
        return 0
    except Exception as exc:
        # 调试日志写 stderr，切勿污染 stdout 协议流
        print(f"[text-stats] error: {exc}", file=sys.stderr)
        reply(req_id, error={"code": -32000, "message": str(exc)})
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
```

### 2.4 离线自测（不启动 Core）

先在命令行直接模拟 Core 投递一帧 `tool.invoke`，确认输出为单行合法 JSON-RPC 2.0 响应且不混入调试日志：

```bash
printf '{"jsonrpc":"2.0","id":1,"method":"tool.invoke","params":{"tool":"file_stats","arguments":{"path":"readme.md"},"config":{"max_bytes":1048576},"workspace_dir":"%s"}}\n' "$PWD" \
  | python3 /home/你的用户名/pa-plugins/text-stats/run.py
```

预期 stdout 输出类似：

```json
{"jsonrpc":"2.0","id":1,"result":{"path":"readme.md","bytes":12345,"lines":210,"chars":5600,"sha256":"..."}}
```

### 2.5 安装、配置与验证

1. **在 WebUI 安装**：打开右上角 **⚙ → 设置 → 插件管理**，填入插件目录绝对路径 `/home/你的用户名/pa-plugins/text-stats`，点击 **预检** 核对清单摘要与声明工具，再点 **安装**。
2. **自动配置表单**：点开 `text-stats` 详情，WebUI 已根据 `config_schema` 自动渲染「单文件读取上限（字节）」表单（含范围校验与默认值）。修改保存后会即时热生效，无需重启 Core。
3. **模型调用验证**：在任意会话向模型提问“用 `file_stats` 统计 `readme.md` 的行数和哈希”，模型即可调用 `plugin_text_stats__file_stats`，结果会经 Core 包装 `untrusted_plugin_output: true` 回传给模型，并在聊天区显示结构化工具卡。

---

## 3. 实战二：适配 `daemon` 常驻插件

若插件需要维持长驻状态（如后台索引器或事件转发器），将 `lifecycle` 设为 `"daemon"`，并实现以下 3 步契约：

1. **读取首行私有引导配置**：启动后从 `stdin` 读入第一行 `plugin.bootstrap` JSON，从中获取 `config`（含密钥）、`data_dir` 与 `generation`，切勿将 `config` 打印到日志。
2. **尽快发送就绪信号**：初始化完成后向 `stdout` 写一行 `{"type":"plugin.ready"}` 并 `flush()`，Core 会立刻将状态由 `starting` 置为 `running`（同时清零退避重试计数）。
3. **响应 `SIGTERM` 优雅退出**：监听 `SIGTERM`，关闭句柄与子线程并在 `shutdown_timeout_ms`（默认 3 秒）内退出，避免被 `SIGKILL` 强杀。

最小 Python 骨架：

```python
#!/usr/bin/env python3
import json, signal, sys, time

stop = False

def on_term(_sig, _frame):
    global stop
    stop = True

signal.signal(signal.SIGTERM, on_term)
bootstrap = json.loads(sys.stdin.readline())
# TODO: 使用 bootstrap["config"] 和 bootstrap["data_dir"] 初始化服务
sys.stdout.write('{"type":"plugin.ready"}\n')
sys.stdout.flush()

while not stop:
    time.sleep(0.5)
print("graceful shutdown complete", file=sys.stderr, flush=True)
```

排障方式：在 WebUI「设置 → 插件管理 → 选中插件 → 运行日志」或调用 `plugin.logs` RPC 查看最近 200 行 stdout/stderr 日志环，检查状态是 `running`、`backoff` 还是 `failed`（耗尽 `max_restart_attempts`）。

---

## 4. 实战三：适配 `provider` 与 `ingress` 插件

### 4.1 `provider` 模型协议插件

- 建议先阅读随附实现 [plugins/python-deepseek/run.py](../../plugins/python-deepseek/run.py) 与 [plugins/python-deepseek/plugin.json](../../plugins/python-deepseek/plugin.json)。
- 适配要点：
  1. `kind` 设为 `"provider"`、`lifecycle` 设为 `"oneshot"`、`provides.display_aware` 必须为 `false`。
  2. 实现两帧顺序协议：先处理 `initialize`（`protocol_version: 1`），再处理单次 `provider.complete` 或 `web.search` 后退出。
  3. 严禁自动跟随 HTTP 重定向（防 SSRF/凭据泄漏）、严禁隐式读取环境变量代理（仅使用 Core 下发的 `proxy` 参数）、严禁在报错消息中回显 `api_key` 或上游原始敏感响应体。

### 4.2 `ingress` 接入插件（自定义前端/桥接）

- 直接依赖工作区协议 crate [crates/plugin-protocol](../../crates/plugin-protocol/src/lib.rs)（若使用其他语言，按 [接入协议](../04-plugin-api/api-transports-20261031.md) 实现 JSON-RPC 2.0 帧读写）。
- 必须同时支持两种载体之一或全部：
  - `stdio`（默认）：NDJSON 走标准输入/输出，所有自身日志强制写 `stderr`。
  - `loopback`（当环境变量 `PA_INGRESS_TRANSPORT=loopback` 时）：从 `stdin` 读入 512 B 以内的引导 JSON `{"port","instance","nonce"}`，直连 `127.0.0.1:<port>` 并完成两阶段 HMAC-SHA256 双向证明，再在同一连接上接收 `plugin.initialize` 并返回 `PluginReady`（详参见 [managed-ingress-loopback.md](../04-plugin-api/managed-ingress-loopback.md)）。
- 完整参考实现见 [plugins/webui/src/main.rs](../../plugins/webui/src/main.rs) 与 [plugins/webui/src/transport.rs](../../plugins/webui/src/transport.rs)。

---

<a id="webui-display-decoupling"></a>

## 5. WebUI 展示解耦与可选 Python 3 venv 边界

Progressive Agent 明确划分了**模型能力**与**界面展示**两条链路：

1. **纯 Rust/JS 原生优先（零 Python 依赖）**：
   - 工作区文件浏览、搜索、新建、SHA-256 CAS 编辑、25+ 语言语法高亮、Markdown 渲染与常见图片（PNG/JPEG/WebP/GIF/BMP/ICO/AVIF/SVG）预览全部由 WebUI 纯 Rust/JS 内置提供。
2. **可选按需 WebUI 专用 Python 3 venv**：
   - 当且仅当某些桌面文档格式（目前为 **PDF / DOCX / XLSX / PPTX**）无法用纯 Rust/JS 完成页内文本/表格提取时，WebUI 通过 [plugins/webui/src/venv.rs](../../plugins/webui/src/venv.rs) 提供**按需独立 venv 管理器**。
   - **硬约束**：WebUI 启动时不探测 Python、不自动建 venv、不后台联网装包；只有在用户主动打开 PDF/Office 预览或点击「工作区文件 → 扩展」时才按需检测，并在显式二次确认后仅安装白名单包组（`pdf` / `office`）；宿主缺少 `python3` 时优雅降级，基础浏览/编辑/图片预览不受任何影响。
3. **模型文档工具独立成插件**：
   - 模型读写 PDF/Office 走独立工具插件 [plugins/python-documents](../../plugins/python-documents/plugin.json)，与 WebUI 页内展示完全解耦。

---

## 6. 插件适配上线验收清单

提交或发布外部插件前，请逐项核对：

- [ ] **清单合法**：经 `plugin.inspect` 预检通过；`id` 无冲突；非 `ingress` 插件未声明 `display_aware: true`。
- [ ] **工作区隔离**：涉及文件读写时严格校验 `resolve().relative_to(workspace_root)`，拒绝 `..` 路径穿越与符号链接逃逸。
- [ ] **只读/写入诚实声明**：任何会写文件、发外部修改请求或改状态的工具，`read_only` 必须为 `false`。
- [ ] **密钥零泄漏**：所有密钥字段在 `config_schema` 标 `"secret": true`；绝不写入 `stdout`、`stderr` 或错误文本。
- [ ] **协议帧干净**：`stdout` 仅输出合法 NDJSON 协议帧；所有调试/诊断日志一律写 `stderr`；单次工具输出控制在 64 KiB 以内（stdout 总量 ≤ 256 KiB）。
- [ ] **超时与退出**：合理设置 `timeout_ms`；`daemon` 插件在收到 `SIGTERM` 后能在 `shutdown_timeout_ms` 内退出且不留孤儿进程。
- [ ] **离线测试**：附带独立离线测试脚本（参考 [plugins/python-documents/test_plugin.py](../../plugins/python-documents/test_plugin.py)），覆盖正常调用、非法参数、路径越权和边界截断。
