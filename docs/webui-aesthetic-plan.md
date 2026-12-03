# WebUI 审美诊断与视觉重构蓝图

> 审计范围：`plugins/webui/static/` 全部 HTML/CSS/核心视图、`plugins/webui/src/{transport,assets}.rs`、`plugins/webui/tests/frontend/*.test.mjs` 与 `scripts/browser_smoke*.py`。
> 硬约束：**零 npm / 零构建链**、`assets.rs` 零新增条目、**CSP 零放宽**（无外链字体、无内联样式）、**前端单测与 Firefox 烟测零回归**。
> 实施状态：**Phase 1（Alabaster & Obsidian 纯 CSS 重塑）与 Phase 2（无闪烁启动引导、技能状态着色与空态/控件精修）均已落地实现**；下文核心令牌表已与实装 [plugins/webui/static/theme.css](../plugins/webui/static/theme.css) 精确同步。

---

## 1. 为什么现在看起来审美不够好？（9 大实证病根）

当前 WebUI 功能完整，但视觉上呈现明显的**“四层历史补丁叠罗汉 + 后台管理表单思维”**：

1. **四层 CSS 叠加 + 泥土褐与硬编码冷蓝打架**：[styles.css](../plugins/webui/static/styles.css) 先后叠了 4 轮覆盖规则（第 1 行 ~7KB 旧冷蓝压缩样式 → 111–174 → 347–431 → 639–861），再被 [theme.css:2-77](../plugins/webui/static/theme.css#L2-L77) 刷成偏浑浊的暖米/泥土棕（`--canvas:#f2eae2`、`--blue:#854423`）；但大量硬编码冷蓝穿透漏出（侧栏焦点环 `#547db6`、思考区竖线 `#cbd8e9`、附件折叠 `#ccd7e6/#edf3fc`、冷海军蓝阴影 `#1f2e4350`）。
2. **KB 关系图深色模式几乎不可读（`DEF-UI-09`）**：[styles.css:225-237](../plugins/webui/static/styles.css#L225-L237) 硬编码亮色画布与 `#334155` 文字，在深色画布 `#302c29` 上对比度崩塌。
3. **表面阶梯扁平 + 重线框“盒子套盒子”**：[theme.css:104-109](../plugins/webui/static/theme.css#L104-L109) 让顶栏、对话区、侧栏卡片、弹窗、模型卡全用同一 `--card-bg` 配厚重实线边框（`--line-strong:#c1ad9b`）；几乎所有次级按钮都是实心褐色带框方砖；设置中心里出现 **5 层边框嵌套**；`.field-help-panel`（`styles.css:724`）竟用 `border:1px solid currentColor` 显得刺眼。
4. **排版缺编辑级秩序**：系统字体栈缺 `-apple-system`/`Noto Sans CJK SC` 与 `ui-monospace`/`JetBrains Mono`；多处辅助文字跌至 `9.5–11px`（中文糊成一团）；Markdown 缺少 `ul/ol`、`blockquote`、`hr` 与精细表格样式；消息最大宽 `900px` 超出黄金阅读宽且 `fit-content` 导致右侧锯齿参差。
5. **对话区“旧气泡 + 常态绿牌徽章墙”噪音太重**：无事发生时顶栏常驻 36 位完整 UUID + 4 个带框徽章（含“无待审批”“无待回答问题”）；AI 助手回复和工具调用都套着重边框卡片，每条消息头再挂重框时间戳 `.badge`，阅读割裂。
6. **输入区松散、主次失衡**：`#composer-input` 与下方 6 项遥测数字 + 权限框 + 发送按钮挤在同一行，中屏易折行；上下叠 4 道全宽硬分割线。
7. **顶栏偏高（60px）空旷，左侧工作区树层级偏弱**：缩进仅 `11px+7px`，`.workbench-current` 裸露悬浮像调试输出。
8. **登录页单薄、空态重复打架、焦点环粗硬、动效被一刀切阉割**：无会话时 `#workbench-main-empty` 与 `#transcript-empty` 同时出现；`theme.css:83` 让鼠标点击输入框也弹出分离粗外框；`theme.css:86` 全局 `button { transition: none; }` 导致交互毫无触感。
9. **显性体验缺陷**：已登录刷新与切工作区必闪登录页（`DEF-UI-08`）；`harness-settings.mjs:1004-1023` 向 2 参 `setText()` 误传第 3 参样式导致技能加载状态永不着色。

---

## 2. 目标视觉气质与设计系统（Alabaster & Obsidian）

- **定位**：**冷静、精密、耐读的桌面级本地 AI 工作台**（对标 Claude Desktop 的阅读呼吸感 + Linear/Cursor 的精密克制；**拒绝廉价 AI 紫蓝渐变与玻璃拟态**）。
- **视觉原则**：
  1. **92% 纯净中性灰阶 + 6% 克制强调色 + 2% 低饱和语义色**；用 **3 级表面明度阶梯** + 低透明度 `rgba` 微边界取代厚重实线框。
  2. **高对比主按钮**：浅色用深石墨 `#18181b`（配白字）、深色用暖象牙 `#f0f0f3`（配深字）；交互强调色选用克制岩板靛蓝 `#2b548f` / `#82acec`（若偏爱暖调品牌记忆，仅换 3 个强调令牌为低饱和赤陶 `#a34824` / `#e3926b` 即可）。
  3. **保留并精修浅/深双主题**：项目已有无闪烁 `theme.js`/`theme.css` 与单测基础设施，双主题零额外架构成本。

### 核心设计令牌速览（保留现有变量别名，100% 向后兼容）

| 令牌 | 浅色（Alabaster 默认） | 深色（Obsidian 夜间） | 用途 |
| --- | --- | --- | --- |
| `--canvas` | `#f4f4f2` | `#111113` | 顶栏、左侧导航、Settings 侧栏底层 |
| `--paper` | `#ffffff` | `#161618` | 中央主对话画布 |
| `--soft` | `#f7f7f5` | `#1f1f23` | 工具执行轨迹、折叠区、次级面板、表头 |
| `--card-bg` | `#ffffff` | `#1c1c20` | 浮层弹窗、右侧内嵌卡片 |
| `--user-bubble` | `#f3f3ef` | `#232328` | 用户消息轻胶囊底 |
| `--text-strong` / `--text` / `--muted-strong` / `--muted` | `#111113` / `#1f2024` / `#41444d` / `#636670` | `#f4f4f6` / `#e4e4e7` / `#c0c0ca` / `#9292a0` | 3 级文字对比度（主文 ≥15:1，弱文 ≥5:1） |
| `--line-soft` / `--line` / `--line-strong` | `rgba(17, 17, 19, 0.06)` / `rgba(17, 17, 19, 0.1)` / `#cfcfd6` | `rgba(255, 255, 255, 0.065)` / `rgba(255, 255, 255, 0.105)` / `#3c3c45` | 极细透明微边界与卡片轮廓 |
| `--blue-fill` / `--fill-hover` / `--on-fill` | `#18181b` / `#2c2c32` / `#fafafa` | `#f0f0f3` / `#dcdce2` / `#141416` | 主操作按钮（发送 / 登录 / 保存） |
| `--blue` / `--tint` / `--focus-ring` | `#2b548f` / `#edf2f8` / `rgba(43, 84, 143, 0.22)` | `#82acec` / `#1c2533` / `rgba(130, 172, 236, 0.28)` | 链接、选中态、运行态、柔和内联聚焦晕 |
| `--code-bg` / `--code-text` | `#1b1d23` / `#e6e9ef` | `#101115` / `#e4e7ee` | 柔和深石板代码块 |
| 排版与布局 | `--topbar-h: 48px`；`--measure-chat: 47rem`（752px）；正文字号 `15px / 行高 1.68`；淘汰 `<11.5px` 模糊中文；离线完整中英/等宽字体栈 | 同左 | 提升长文与代码阅读舒适度 |

---

## 3. 核心界面区块改造要点

1. **顶栏与左侧工作区树**：顶栏由 `60px` 收敛至 `48px` 并与左侧 `var(--canvas)` 融为一体；`#sidebar-toggle`/`#app-menu-btn` 改为无框 Ghost 图标（严格保持 `34×34px`）；连接状态改为带 6px 圆点的安静胶囊；工作区树加大缩进与细竖导引线，选中项用柔和 `--tint` 替代硬外框。
2. **中央对话主舞台（最大观感跃升）**：
   - 全消息流收敛至居中 `47rem`（752px）黄金阅读脊柱；
   - **AI 助手回复 `.msg-row.msg-assistant` 彻底去掉外框与阴影**，化作干净的文档流式阅读体验；
   - 用户消息保留轻盈右对齐胶囊（去粗蓝竖条）；消息头时间戳退为安静眉注（保留安全溯源 `.badge.source` 醒目标记）；
   - 补全 Markdown `ul/ol/blockquote/hr/table` 精细排版与深石板圆角代码块；
   - 思考块用语义中性灰竖线替代硬编码冷蓝；工具调用卡转为轻巧的「执行轨迹行（Execution Trace Row）」；
   - 聊天顶栏常态“无待审批/无待回答”绿牌大幅降噪，仅在 `.is-warn`/`.is-error` 时提亮。
3. **底部输入区与停靠栏**：输入框配圆角轻阴影 + 柔和 `3px` focus ring（替代生硬分离 outline）；遥测数字降噪为精致 `tabular-nums` 微字；发送按钮用深石墨/亮象牙稳住视觉重心；审批停靠栏改用克制 `--warn-bg` 与清晰内嵌卡。
4. **右侧检查栏与设置中心**：Inspector 恢复次级底色拉开层次，顶部 5 标签升级为 **Segmented Control（分段控制器）**；Settings Center 打破 5 层边框套娃（外卡白底、内块 `--soft`、`<fieldset>` 改顶分隔线），修复 `.field-help-panel` 与 KB SVG 双主题变量。
5. **登录页、空态与微动效**：登录卡改为精致 `400px` 浮层 + 深石墨几何徽章；鼠标点击用柔和 focus ring、键盘保留高对比 `:focus-visible`；Phase 2 通过瞬时 `data-theme-switching` 恢复全站 `110ms` 顺滑交互手感。

---

## 4. 分阶段实施路线与测试安全红线

### Phase 1：纯 CSS 重塑（0 JS / 0 HTML 改动，带来 ~75–80% 整体观感跃升）
- **仅改 2 个文件**：[plugins/webui/static/styles.css](../plugins/webui/static/styles.css) 与 [plugins/webui/static/theme.css](../plugins/webui/static/theme.css)。
- 清理 `styles.css` 四层历史覆盖与全部硬编码冷蓝色（含修复 `DEF-UI-09` KB SVG 深色不可读），落地 Alabaster & Obsidian 双主题令牌及上述全部视觉改造。

### Phase 2：轻度 HTML / JS 体验收尾
1. 修复 [harness-settings.mjs:1004-1023](../plugins/webui/static/views/harness-settings.mjs#L1004) 4 处 `setText` 改用 `status()`（恢复技能状态配色）。
2. 修复 `DEF-UI-08`：在阻塞加载的 `theme.js` 读取纯 UI 提示用 `sessionStorage` 标记消除刷新/切工作区闪现登录页（附 1500ms 防白屏兜底）。
3. 联动修复 `DEF-UI-06`（消除登录后“新建会话”闪烁）并在 `theme.js` 加瞬时 `data-theme-switching` 解除 `button { transition: none; }`。
4. 协同互斥 `#workbench-main-empty` 与 `#transcript-empty` 避免重复空态；可选为代码块补纯 DOM 头部（语言名 + 复制按钮）。

### 绝不可触碰的 4 条测试 / 烟测契约红线

> 实施 Phase 1 / Phase 2 时**必须逐条核验**以下约束（尤其是第 1 条 CSS 字面量正则，任何自动格式化给 `{` 前加空格都会直接打挂单测！）：

1. **CSS 文件字面量正则（极易踩坑）**：
   - `workbench.test.mjs:522-525`：`styles.css` **必须精确匹配** `/\.workbench-filter\{/`（花括号前**无空格**），且严禁出现 `workbench-tabs`、`workbench-archived-list`、`#session-nav-panel`、`session-nav-retention`。
   - `usage.test.mjs:375-380`：`styles.css` **必须精确匹配** `/\.session-pulse\{display:flex;[^}]*flex-wrap:wrap/`、`/\.composer-controls>\.composer-footer\{[^}]*flex:1 1 28rem;min-width:0/`、`/\.composer-footer>\.session-pulse\{flex:1 1 0;justify-content:center\}/`，且严禁匹配 `/#activity-details \.session-pulse/` 与 `/#activity-content\{[^}]*height:/`。
2. **`<head>` 顺序与主题键**：`theme.test.mjs:34` 锁死 `<script src="/static/theme.js"></script><link rel="stylesheet" href="/static/styles.css"><link rel="stylesheet" href="/static/theme.css"><script type="module" src="/static/app.mjs">`——不得增删 CSS 文件或改序；保留 `progressive-agent.theme`、`data-theme` 与 `#theme-preference`。
3. **关键像素几何与相对位置**：
   - `#sidebar-toggle` 与 `#app-menu-btn` 必须均为 **`34px × 34px`（±1px）**；
   - `.composer-attachment-bar` 与 `#send-btn` 等高（±1px），与 `#composer-permission-mode` 垂直居中对齐（±1.5px）；
   - `#pending-approval-dock` 紧邻 `#composer-form` 下方（`dock.top >= composer.bottom - 1`）；
   - `#sidebar-resizer`/`#inspector-resizer` 维持 `--sidebar-width: 280px`、`--inspector-width: 360px` 复位；
   - `#settings-compaction-l1-enabled` 保持原生正方形复选框（`|w - h| <= 1`），`.settings-grid-aligned` 保持 `subgrid` 对齐；
   - 全断点（`1440px`～`360px`）零水平溢出，`#chat-meta` 保持 `animationName === 'none'` 且宽 `>= 160px`。[移动布局深测](architecture-review.md#browser-smoke-deep-mobile-viewport)只覆盖其中两个断点，不代替全断点验收。
4. **CSP 与资产白名单**：不新增外链/内联样式、不改 `transport.rs` CSP、`assets.rs` 零新增条目。
