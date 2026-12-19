# Kurode — TUI 版 VSCode 架构设计方案

> [!NOTE]
> 本文档基于需求访谈（`/grill-me`）中确认的 10 项核心架构决策编写，旨在打造一个**零显存占用、原生兼容 AI 时代 TUI CLI、具备完整 VSCode 交互体验与 Lua 可扩展能力**的跨平台终端 IDE。

---

## 1. 项目愿景与核心决策汇总

### 1.1 核心痛点解决
1. **彻底告别 Electron/Chromium 显存与内存膨胀**：纯 Rust 原生终端渲染，不启动 GPU 合成器与浏览器内核。性能指标目标：**0 MB 显存占用**、**15–40 MB 常驻内存**、**< 30 ms 冷启动**、空闲静默期 **0% CPU**。
2. **重塑 IDE 与 AI TUI CLI 的协作关系**：外部 AI CLI（`claude`、`codex`、`agy`、`kimi`、`opencode`）不再是塞在底部小角落的附属终端，而是作为右侧一等公民停靠区，与原生代码编辑器之间建立上下文注入、文件热重载与 Diff 审查闭环。

### 1.2 核心设计决策总表

| 维度 | 已确认方案 | 核心收益 |
| :--- | :--- | :--- |
| **产品定位** | 完整编辑器优先的 TUI 版 VSCode + 内置 AI CLI 终端 | 真正替代日常编码工作流，而非单纯的终端多路复用器 |
| **运行平台** | 跨平台优先（Windows 本地 ConPTY + Linux / WSL / SSH 远程） | 本地日常主力 + 远程服务器单二进制直接开箱使用 |
| **核心技术栈** | Rust（`ratatui` + `ropey` + `tree-sitter` + `portable-pty` + `alacritty_terminal`） | 单二进制分发、极低资源占用、编辑/PTY/搜索生态最成熟 |
| **AI CLI 融合** | 通用 PTY + IDE 双向桥接（`@file:line` 注入 + 变更热感知 + 状态指示） | 不绑定单一模型厂商，同时兼容所有主流 TUI Agent |
| **变更审查模式** | 统一 Diff 引擎驱动，**可配置切换** `passive`（轻量无侵入）与 `interactive`（强交互 Accept/Reject） | 兼顾日常高速迭代与高风险重构的逐块精审需求 |
| **键位与鼠标** | 完整 VSCode 非模态键位 + 全鼠标交互 + AI PTY 焦点透明透传 | 零迁移成本保留 VSCode 肌肉记忆，同时不与 AI CLI 按键打架 |
| **主界面布局** | VSCode 经典三栏槽位 + 可拖拽调整 + 一键折叠 + 右侧 AI CLI 停靠区 | 空间利用率高，代码对比与 Agent 对话并行不遮挡 |
| **代码智能** | 一期 Tree-sitter（8 语言）+ LSP 基础（诊断 / F12 跳转 / Hover）；二期补全弹窗 / 签名提示 / Rename / CodeAction（均已实现） | 首版快速交付核心可用能力，二期平滑补齐重度编写体验 |
| **扩展机制** | 一期内置静态编译 Lua 5.4 引擎（`mlua` `vendored`） | 零外部依赖，开箱支持自定义命令、事件钩子与热重载扩展 |
| **视觉与主题** | 内置 10 套 24-bit TrueColor 主题（默认 Tokyo Night，含 Obsidian / Transparent）+ Nerd Font 图标与 ASCII 回退 | 在 Windows Terminal / WezTerm 下呈现精致现代桌面级观感，Transparent 可透出终端自身背景 |

---

## 2. 系统总体架构与 Cargo Workspace 模块拆分

### 2.1 总体数据流与控制面架构

```mermaid
flowchart TD
    IO["Terminal I/O (crossterm: Win32 / Kitty Protocol / Mouse)"] --> Loop["Main Tokio Event Loop & Focus Router"]
    Loop --> Bus["Unified Action & Event Bus"]

    Bus --> Editor["crates/core: Editor Core (ropey, selection, undo stack)"]
    Bus --> UI["crates/ui: Layout & Renderer (ratatui, Tokyo Night, Nerd Font)"]
    Bus --> Term["crates/term: Embedded PTY Engine (portable-pty + alacritty_terminal)"]
    Bus --> Review["crates/review: Unified Review & Diff Engine (notify + similar + git2)"]
    Bus --> Intel["crates/syntax & lsp: Tree-sitter + Async LSP Client"]
    Bus --> Plugin["crates/plugin: Lua 5.4 Host (mlua vendored)"]

    Editor --> UI
    Term -- "Dirty Frame / OSC / Output Rate" --> Loop
    Term -- "Disk Writes Detected" --> Review
    Review -- "Reload / Conflict / Hunk Queue" --> Editor
    Review -- "Gutter / Diff Hunks" --> UI
    Intel -- "Highlight Spans / Diagnostics / Hover" --> UI
    Plugin -- "Commands / Keymaps / Status Segments / Hooks" --> Bus
```

### 2.2 Cargo Workspace 核心 Crate 与捆绑扩展职责

| Crate 路径 | 核心依赖 | 职责边界 |
| :--- | :--- | :--- |
| `crates/app` | `tokio`, `crossterm`, `clap` | 二进制入口（`kurode [path]`）、主异步事件循环、输入焦点路由器、渲染帧节流（最高 60fps）、Panic Hook 终端现场恢复 |
| `crates/core` | `ropey`, `unicode-segmentation` | Rope 文本缓冲（O(log N) 大文件编辑）、选区与撤销/重做栈、逻辑行/视口映射、`Action`/`Event` 核心枚举（多光标为后续规划） |
| `crates/ui` | `ratatui`, `unicode-width`, `kurode-config`, `kurode-review` | VSCode 风格布局引擎（顶栏/菜单、Activity Bar、侧边栏、编辑区与分屏、右侧 AI Dock、底部面板、状态栏、可拖拽分割线与折叠状态）、主题 Token 渲染器、Nerd Font 图标表、顶栏/菜单/底栏/Problems/Output/Terminal/Diff/Review 渲染器与命中测试，以及浮层组件（Command Palette / Quick Open / Find & Replace / Hover / Completion / Signature / Rename / Code Action / Toast） |
| `crates/term` | `portable-pty`, `alacritty_terminal` | 嵌入式 PTY 进程管理、完整 VT 状态机解析、多终端标签会话管理、Bracketed Paste 注入、PTY 输出活跃度/响铃状态机 |
| `crates/syntax` | `tree-sitter` + 8 grammars | 增量语法树维护、高亮查询（`highlights.scm`）、代码块/括号/缩进辅助信息 |
| `crates/lsp` | `tokio`, `serde_json`, `crossbeam-channel` | 基于后台线程/Tokio 通道的异步 JSON-RPC 2.0 LSP 客户端；自实现请求/响应/通知类型（未依赖 `lsp-types`）；按根目录与语言懒启动本机 Server；管理 `didOpen`/`didChange`/`didSave`/`didClose`、`publishDiagnostics`、`definition`、`hover`、`completion`、`signatureHelp`、`rename`、`codeAction` |
| `crates/review` | `notify`, `similar`, `git2` | 防抖文件系统监听器、项目级基线快照仓库（`BaselineStore`）、基于 `similar` 的默认行级 Hunk Diff 计算、面向 `passive`/`interactive` 的统一审查状态机 |
| `crates/search` | `ignore`, `nucleo-matcher`, `grep-regex`, `grep-searcher` | 尊重 `.gitignore` 的极速模糊文件查找（`Ctrl+P`）与 ripgrep 内核级全局正则搜索（`Ctrl+Shift+F`） |
| `crates/plugin` | `mlua` (`lua54`, `vendored`) | 静态内置 Lua 5.4 宿主、暴露 `ide.*` API、插件发现与热重载、事件钩子派发与执行预算护栏 |
| `crates/config` | `toml`, `serde`, `dirs` | 启动时加载并校验 `config.toml`、可选 `languages.toml` 与 `themes/*.toml`，单个文件损坏时独立降级并汇总警告；支持在给定基础语言矩阵上叠加用户覆盖（`load_from_dir_with_base` / `load_languages_with_base`）；另提供可选 `keybindings.toml`（规则/预设解析校验）与 `.kurode/workspace.toml`（多根工作区模型/路径校验）基础 API，尚未接入主界面键位引擎或多根工作区；不包含配置热重载（当前无此功能） |
| `crates/extension` | `kurode-config`, `serde`, `toml`, `thiserror` | 捆绑扩展契约：`extension.toml` manifest 解析校验、扩展 ID/激活事件/语言贡献校验、`ExtensionRegistry` 注册与语言矩阵合并；不含 UI/I/O 运行时 |
| `extensions/cpp` | `kurode-extension` | C/C++ 捆绑插件：manifest 嵌入（`include_str!`），贡献 `cpp` 语言、clangd 服务器、根标记与 `language_ids` 映射 |
| `extensions/cmake` | `kurode-extension` | CMake 捆绑插件骨架：当前仅 manifest 与激活事件声明，工程探测/构建任务在后续切片实现 |

### 2.3 关键技术选型论证：为什么嵌入式终端选择 `alacritty_terminal` 而非轻量 `vt100`？

现代 AI TUI CLI（如 Claude Code、Codex、OpenCode）本质上是重度全屏/流式富文本终端应用，它们大量使用以下特性，轻量 `vt100` crate 在这些场景下极易出现花屏、错位或按键失灵：
1. **DEC 2026 同步输出（Synchronized Output）**：AI CLI 在高频流式重绘 Markdown 卡片和 Diff 块时依赖 `CSI ? 2026 h/l` 避免半帧撕裂。
2. **24-bit TrueColor 与丰富属性**：下划线样式（curly underline）、斜体、半透明色块与背景高亮。
3. **严格宽字符（CJK / Nerd Font / Emoji）与 Grapheme 网格对齐**：中英文混排或 Agent 状态图标宽度偏差 1 列会导致整个右侧框线错位。
4. **Alternate Screen、Scrollback 与光标形状**：全屏 TUI 与普通 Shell 历史回滚区的无缝切换及光标形态透传。
5. **双向终端查询响应**：子程序会向终端发送 `DA1`/`DSR`/`OSC 10/11`（探测背景深浅色以自动匹配亮暗主题），只有完整状态机才能正确应答，确保 AI CLI 自动识别暗色主题。

底层 PTY 统一使用 `portable-pty` 封装 **Windows ConPTY** 与 **Unix PTY**，使上层终端会话代码 100% 跨平台一致。

---

## 3. 界面布局与高颜值视觉规范

### 3.1 VSCode 经典三栏槽位 + 右侧一等公民 AI CLI 区

```text
| ◆ Kurode  File Edit Selection View Go Terminal Help   ← →  ⌕ Search files (Ctrl+P)   ◫  ▤  ◧  󰚩 AI           |
+--+----------------------+--------------------------------------------+---------------------------------------+
|  | EXPLORER          << | main.rs x | review.rs ● | diff: core.rs   | [Claude ●] [Codex ○] [Agy] [Kimi] [+]  |
|[]| v src/               |--------------------------------------------+---------------------------------------+
|  |   v crates/          |  12 | pub struct ReviewEngine {            | > Explain @crates/review/src/lib.rs:  |
|Q |     M app.rs         |  13 |     mode: ReviewMode,                |   L12-L24 and suggest hunk batching.  |
|  |     + review.rs      |  14 |+    baselines: BaselineStore,        |                                       |
|Y |     - legacy.rs      |  15 |     watcher: DebouncedWatcher,       | ● Thinking...                         |
|  |   > config.toml      |  16 |~    hunks: Vec<PendingHunk>,         |                                       |
|! |                      |  17 | }                                    | ┌─ Plan ────────────────────────────┐ |
|  |                      |  18 |                                      | │ 1. Add SnapshotKey by canonical   │ |
|  |                      |  19 | impl ReviewEngine {                  | │    path                           │ |
|  |                      |  20 |     // [Alt+Y Accept] [Alt+N Reject] | │ 2. Emit HunkUpdated event         │ |
|  |                      |  21 |     pub fn apply_hunk(&mut self) {   | └───────────────────────────────────┘ |
|  |                      |  22 |         ...                          |                                       |
|  |                      |  23 |     }                                | > _                                   |
+--+----------------------+--------------------------------------------+---------------------------------------+
|  | Problems (3) | Output | Terminal                                                           Ctrl+J         |
|  | ✖ src/main.rs:42  mismatched types                                                 (LSP diagnostics)      |
+--+-----------------------------------------------------------------------------------------------------------+
| main* | UTF-8 | Rust | Ln 16, Col 12 | LSP: rust-analyzer | Review: Interactive (3 hunks) | AI: Claude ●     |
+--------------------------------------------------------------------------------------------------------------+
```

**布局特性：**
- **顶部菜单栏（VSCode 风格）**：最顶部 1 行顶栏，左侧 `◆ Kurode` 品牌与 `File / Edit / Selection / View / Go / Terminal / Help` 下拉菜单（支持鼠标点击与方向键/Enter/Esc 导航）；中间提供后退/前进与搜索框（点击打开 Quick Open）；右侧布局按钮可一键切换分屏、底部面板（`▤`）、侧边栏（`◧`）与 AI Dock（`󰚩 AI`）。窄终端下顶栏会响应式隐藏搜索框和部分菜单项，优先保留右侧布局按钮；搜索框空间不足以完整显示占位文案时退化为紧凑 `⌕` 图标按钮并保留 `TopSearch` 命中区。AI Dock 最大化时顶栏仍保留；收起时按钮显示 `AI+`，可直接恢复停靠区。
- **左侧活动栏 + 侧边栏**：活动栏提供 Explorer 与 Git（Source Control）图标及底部 Theme Picker 入口；Explorer 图标切换到文件树（带 Git 状态着色与待审标记），Git 图标切换到 Source Control 面板，再次点击当前图标可折叠/展开侧栏，`Ctrl+B` 一键折叠/展开；`crates/config` 的多根工作区模型尚未接入主界面。全局搜索为覆盖式浮层（`Ctrl+Shift+F` / `Alt+Shift+F`）。
- **底部面板（VSCode 风格）**：`Ctrl+J` 或顶栏 `▤` 按钮展开/收起，位于工作区底部（Activity Bar 右侧），内置 `Problems` / `Output` / `Terminal` 三个可点击标签页：Problems 展示 LSP 诊断（`Alt+E` 直达）；Output 收集启动警告、LSP 状态/请求错误、Review 刷新错误、保存错误与 Git/Terminal 操作日志，支持滚轮/方向键/`PageUp`/`PageDown`/`Home`/`End` 滚动、点击内容聚焦、聚焦时 `Ctrl+K` 清空；聚焦时活动标签使用选区底色+下划线、分隔线高亮并显示左侧 `▎`，未聚焦时 Problems 选中行降为弱高亮；状态栏右侧槽优先预留，焦点位于 AI Dock 或底部面板时显示对应 `AI / OUTPUT / PROBLEMS / TERMINAL / SCM COMMIT FOCUS` 胶囊，左侧按优先级截断并以 `…` 结束；Terminal 懒启动系统 Shell，拥有独立尺寸/焦点/粘贴/按键路由，退出后按 `Enter` 重启。
- **中间多标签代码/Diff 区**：支持右侧分屏（`Ctrl+\`，等价 `View: Split Editor Right`）与上下分屏（命令面板 `View: Split Editor Down`）、未保存圆点标记、行号槽 Git 变更竖条（`▎` 新增/修改/删除）与行内 LSP 报错标记。
- **右侧 AI CLI 停靠区**：固定停靠右侧（`ai_dock_position` 已移除，旧配置中的该键会被忽略；`Ctrl+J` 仅控制底部面板），由 Kurode 绘制会话管理标题栏、PTY 会话标签与收起/展开/最大化/新建控制；会话运行时，其余内容直接渲染 PTY 快照，由各 AI CLI 自行负责内部界面与交互。支持收起/展开（`Ctrl+Shift+B`、顶栏 `AI` 按钮或 Dock 标题栏 `→`；收起仅隐藏布局、PTY 会话保持运行，焦点回到编辑器）以及单窗格临时全屏最大化（`Ctrl+Shift+M`）。空会话时由 Kurode 显示通用启动提示。终端快照中的 OSC 9;4 进度与 OSC 133 命令运行状态会渲染到状态栏右侧终端槽与 Dock 标签（迷你进度条/百分比、不确定状态或忙碌标记），由快照缓存驱动、不新增定时器。
- **欢迎页**：无打开标签时展示大号像素风 `KURODE` 双色块状 Logo、副标题与 4 条常用快捷键（`Ctrl+P` Quick Open、`F1` Command Palette、`Ctrl+L` Send Context to AI、`Ctrl+B` Toggle Sidebar）；宽屏排列为两列，窄屏回退为单列，Logo 在不足 53 列时回退为单行字标。
- **鼠标拖拽调宽**：所有窗格分割线支持鼠标左键按下拖拽实时调宽，并记住用户各栏百分比偏好。

### 3.2 主题与 Nerd Font 视觉系统

- **内置 10 套高颜值主题（24-bit TrueColor）**：
  - **`tokyo-night`（默认）**：深邃夜空底色（`#1a1b26`）、柔和面板对比（`#16161e`）、高可读青蓝/紫高亮与低刺眼 Diff 背景色（新增 `#1f2d28` / 删除 `#2d1f26`）。
  - **`catppuccin-mocha`**：温润 Mocha 炭黑底色（`#1e1e2e`）、马卡龙语义色阶，长时间盯代码视觉疲劳更低。
  - 其余内置：`kanagawa-wave`、`vscode-dark-plus`、`gruvbox-dark`、`nord`、`rose-pine`、`catppuccin-latte`（亮色）。
  - **`obsidian`**：近黑底色（`#0a0a0a`）+ 电光蓝强调（`#6c9cff`）+ 暖琥珀高亮（`#ff9d2e`）。
  - **`transparent`**：主窗格背景与 PTY 默认背景均为 `Color::Reset`，直接使用终端自身背景色；选区/Diff 仍保留语义高亮。自定义主题 token 也支持写 `"reset"`。
- **主题扩展**：支持通过 `<config_dir>/themes/<name>.toml`（Windows 为 `%APPDATA%\kurode\themes\`）定义完整语义 Token（`bg.editor`、`bg.sidebar`、`bg.panel`、`fg.muted`、`border.focused`、`diff.added_bg`、`diff.removed_bg`、`diag.error` 等），AI CLI 子终端的背景色同步通过 `OSC 11` 查询响应保持一体感。Tokyo Night / Catppuccin Latte / Nord 的 `syntax.comment` 已校准到可读范围；`Theme::muted_on(bg)` 针对实际背景（选中/悬停/Diff 行）将 `fg.muted` 自动补偿至 ≥4.5:1，用于 SCM 行次要文字、Problems 选中行标记、补全/命令面板提示、全局搜索结果与内联 Diff 行号。
- **Nerd Font 状态图标约定**：
  - 文件类型图标：按扩展名与特殊文件名（`Cargo.toml`、`package.json`、`Dockerfile` 等）映射 Nerd Font glyph。
  - AI Agent 标签状态徽标：
    - `●`（高亮动态色）：**Active** — PTY 近期持续有字节流输出（AI 正在思考或生成代码）。
    - `◆`（琥珀警示色）：**Attention** — 检测到终端响铃（BEL）或 OSC 9/99/777 通知，聚焦该标签后清除。
    - `○`（静默灰）：**Ready** — 空闲待命。

---

## 4. 键位体系、鼠标交互与 PTY 透明透传协议

### 4.1 跨平台现代键盘协议支持

1. **Windows 本地**：`crossterm` 原生读取 Win32 Console Input Records，**天然无损区分** `Ctrl+Shift+P`、`Ctrl+Shift+F`、`Shift+方向键`、`Ctrl+Enter`、`Ctrl+Tab` 等完整修饰键组合。
2. **Linux / macOS / 现代 SSH 客户端**（Windows Terminal、WezTerm、Kitty、Ghostty、Alacritty）：Unix 下默认不探测 Kitty Keyboard Protocol（避免 `supports_keyboard_enhancement` 阻塞冷启动或卡住无头 PTY）；仅当显式设置环境变量 `KURODE_KEYBOARD_ENHANCEMENT=1`（也接受 `true` / `yes` / `on`）时才在启动时下发 `PushKeyboardEnhancementFlags`（开启 `DISAMBIGUATE_ESCAPE_CODES | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS`），并在退出及 Panic 时自动 `PopKeyboardEnhancementFlags`。
3. **老旧终端 / 精简 SSH 降级回退**：针对无法解析 `Ctrl+Shift+*` 的旧终端环境，关键全局命令默认同时保留无冲突替代键（例如 `F1` 打开命令面板、`Alt+P` 快速打开文件、`Alt+Shift+F` 全局搜索、`Alt+-`/`Alt+=` 导航后退/前进）。

### 4.2 焦点隔离与 AI PTY 透明透传规则

终端 IDE 最容易翻车的地方在于「编辑器快捷键误杀嵌入式 CLI 操作」。本架构采用**严格焦点路由**：

- **焦点在编辑器 / 侧边栏 / 浮层**：按 VSCode 键位表处理一切操作；支持完整鼠标交互（单击定位光标、双击选词、三击选行、拖拽选区、滚轮平滑滚动、标签栏中键关闭、`Ctrl+左键` 跳转定义）。
- **焦点在嵌入式 AI CLI PTY**：
  - 除下表列出的**全局焦点逃逸键（Escape Hatches）**外，**100% 按键原样编码透传给子 PTY**：
    - 固定逃逸键：`Alt+Left/Right/Up/Down`、`Alt+1/2/3`、`Alt+T`、``Ctrl+` ``、``Ctrl+Shift+` ``（新建终端预设）、`Ctrl+Shift+B`、`Ctrl+Shift+M`、`Ctrl+J`、`F1`、`Ctrl+Shift+P`，与 `terminal.escape_hatches` 合并。
    - `Ctrl+C` → 直接给 AI CLI 发中断信号（编辑器内 `Ctrl+C` 复制选区；AI Dock 内没有 `Ctrl+Shift+C` 复制快捷键）。
    - `Esc`、`Tab`、`Shift+Tab`、`Ctrl+D`、`Ctrl+R`、`Shift+Enter`（多行输入）原封不动透传给 Claude Code / Codex 等 TUI。
    - `Ctrl+V`（或 `Ctrl+Shift+V`）→ 截获系统剪贴板文本，包裹为 Bracketed Paste（`\x1b[200~...\x1b[201~`）安全写入 PTY，避免粘贴多行提示词误触发送。
    - 鼠标左键拖拽 → 子进程未启用鼠标上报时选择 PTY 文本并在松开时自动复制到剪贴板（SSH 下走 OSC 52）；子进程启用鼠标上报时鼠标事件转发给子进程，滚轮滚动本地回滚历史或透传，按住 `Shift+滚轮` 强制本地滚动。
  - **鼠标点击编辑器/侧边栏任意区域**：立刻无摩擦切出焦点，无需记任何快捷键。

### 4.3 核心快捷键默认映射表

| 分类 | 快捷键 | 回退键 | 行为说明 |
| :--- | :--- | :--- | :--- |
| **全局/命令** | `Ctrl+Shift+P` | `F1` | 打开命令面板（Fuzzy 搜索全部 Action 与 Lua 命令） |
| **导航** | `Ctrl+P` | `Alt+P` | Quick Open 模糊搜索打开工作区文件 |
| **搜索** | `Ctrl+F` / `Ctrl+H` | - | 文件内查找 / 替换（支持正则与大小写切换） |
| **全局搜索** | `Ctrl+Shift+F` | `Alt+Shift+F` | 打开全局内容搜索浮层（纯文本/正则/大小写、按文件分组） |
| **编辑** | `Ctrl+S` / `Ctrl+Z` / `Ctrl+Y` | - | 保存 / 撤销 / 重做（`Ctrl+Shift+Z` 兼容） |
| **多光标/行操作** | `Ctrl+D` | - | *规划中*：选中下一个相同词（当前版本未实现）；`Alt+Up/Down` 仅用于空间焦点切换 |
| **布局与折叠** | `Ctrl+B` / `Ctrl+Shift+B` / ``Ctrl+` `` / `Ctrl+J` / `Ctrl+Shift+M` | - | 折叠左侧边栏 / 收起或展开右侧 AI Dock / 聚焦或折叠 AI 终端区 / 展开或收起底部面板（Problems/Output/Terminal） / 最大化 AI Dock |
| **焦点逃逸** | `Alt+Left/Right/Up/Down` | `Alt+1/2/3` | 跨窗格切换焦点（即使在 AI PTY 内部也生效）；`Alt+T` 打开 Theme Picker |
| **AI 协同** | `Ctrl+L` | - | 将当前选区（`@rel/path:L10-L42`）或文件树选中路径注入活跃 AI CLI 输入框 |
| **LSP** | `F12` / `Ctrl+F12` / `Ctrl+T` / `Ctrl+Shift+O` / `Shift+F12` / `Ctrl+Shift+I` / `Alt+-` / `Alt+=` / `Ctrl+K Ctrl+I` / `Ctrl+Space` / `F2` / `Ctrl+.` / `Alt+E` | `Ctrl+Click` | 跳转定义 / 跳转声明 / 工作区符号 / 文档符号 / 查找引用 / 格式化文档（选区格式化经命令面板） / 导航后退、前进 / Hover / 自动补全 / 重命名 / Code Action / Problems 面板 |
| **审查模式** | `Alt+Y` / `Alt+N` / `Alt+]` / `Alt+[` / `Alt+Shift+Y` / `Alt+Shift+N` / `Alt+D` / `Alt+V` / `Alt+Shift+R` | - | Interactive 模式下 Accept/Reject Hunk、上下跳转、整文件 Accept/Reject；Diff 视图与布局切换；重置基线到 Git HEAD |
| **Source Control / Git Diff** | `Up/Down/PageUp/PageDown/Home/End` / `Enter` / `o` / `Space` 或 `s` / `m` / `r` / `Ctrl+Enter` / `Esc` | - | 列表导航 / 打开 Git Diff / 打开源文件 / 暂存或取消暂存（Git Diff 内 `s` 或标题栏 `Stage`/`Unstage` 同效） / 聚焦提交信息 / 刷新 / 提交 / 退出输入或关闭 Diff；Git Diff 标题栏显示 `+N −M` 统计并提供 `Unified`/`Split`、`Prev`/`Next`、`Open`、`Close` |

---

## 5. AI CLI 双向桥接与可配置双模审查引擎

### 5.1 编辑器 ↔ AI CLI 协同完整闭环

```mermaid
sequenceDiagram
    participant User as 用户 / 编辑器
    participant Term as crates/term (AI CLI PTY)
    participant FS as 磁盘文件 & notify Watcher
    participant Rev as crates/review (Diff Engine)
    participant Buf as 编辑器 Buffer & UI

    User->>Term: 按 Ctrl+L 发送选中范围
    Term-->>Term: Bracketed Paste 写入 "@src/main.rs:L24-L40 " (不自动回车)
    User->>Term: 补全指令并回车执行
    Note over Term: 状态灯切换为 ● Active
    Term->>FS: AI CLI 直接读写修改项目文件
    FS->>Rev: notify 防抖事件 (80ms 合并批次)
    Rev->>Rev: 对比 BaselineStore 计算 Hunk Diff
    alt mode = "passive" (轻量无侵入)
        Rev->>Buf: 无脏编辑则静默热重载；有脏编辑弹冲突横幅 [Reload|Diff|Keep]
        Rev->>Buf: 更新文件树 Git 标点与行号槽竖条
    else mode = "interactive" (强交互审查)
        Rev->>Buf: 热重载内容并挂载待审 Hunk 队列
        Buf->>User: 行内渲染红色删除虚线行 + 绿色新增块 + [Alt+Y Accept / Alt+N Reject]
    end
```

### 5.2 内置 AI CLI 预设与智能上下文注入

默认在右侧停靠区顶部提供 `+` 新建按钮（也可用 `Ctrl+Shift+\`` 打开预设选择浮层），开箱内置 6 个预设（自动探测本机 `PATH` 中已安装的命令并灰显/禁用未安装项）：
- **`claude`**（Claude Code）、**`codex`**（OpenAI Codex CLI）、**`agy`**（Antigravity CLI）、**`kimi`**（Kimi Code CLI）、**`opencode`**（OpenCode）、**`shell`**（Windows 自动选 `pwsh`/`powershell`，Unix 自动读 `$SHELL`）。

**`Ctrl+L` 智能上下文注入规范**：
1. **单文件选中行范围**：若当前聚焦在代码编辑器且有选区，注入 `@relative/path/to/file.rs:L12-L38 `（末尾带空格，且**绝不自动追加回车**，让用户可以继续补充自然语言指令或连续多次 `Ctrl+L` 拼接多个上下文片段）。
2. **仅光标无选区**：注入 `@relative/path/to/file.rs:L12 `（或整个文件 `@relative/path/to/file.rs `，通过配置项决定）。
3. **焦点在文件树**：注入选中文件或目录的 `@relative/path/ `。
4. **焦点自动流转**：注入完成后自动将键盘焦点切入当前活跃的 AI CLI 标签页输入框，输入即走。

### 5.3 统一 Diff 引擎与可配置双模审查（`passive` vs `interactive`）

底层 `crates/review` 维护统一的两层核心抽象，使两种审查模式共享一套底层基线与 Diff 计算，**启动模式由 `config.toml` 指定，运行期可用 `Alt+R` 或命令面板 `Review: Toggle Review Mode` 热切换**：

- **`BaselineStore`**：记录每个活跃文件的「审查基线快照」。基线在文件首次打开时建立；当 AI CLI 状态从 `Ready` 跳变为 `Active` 时自动锁定一轮批量快照周期（也可手工执行 `Review: Reset Baseline to HEAD`）。
- **`HunkDiff` 计算**：使用 `similar` 的默认行级 diff 计算「当前磁盘内容」相对「基线快照」的精确行级变更块（`Hunk`）。

| 能力对比 | `passive` 模式（轻量无侵入） | `interactive` 模式（强交互 Accept/Reject） |
| :--- | :--- | :--- |
| **热重载策略** | 本地无未保存修改时**静默热重载**光标位置不变；有未保存修改时顶部弹出非阻塞横幅：`[Reload] [Diff] [Keep Mine]` | 文件被外部改动后自动更新内容并将变更块自动推入待审查列表；有脏冲突时同样弹冲突选择 |
| **编辑器内视觉** | 仅在行号槽显示轻量化 Git 变更竖条（绿增/蓝改/红删三角形），不破坏代码行排版 | **行内 Hunk 审查渲染**：在变更处直接插入虚拟旧代码行（暗红删除线）与新代码绿底高亮，顶部浮出极简操作条 |
| **回滚与确认** | 随时点击侧边栏文件打开专用 Diff 视图（`Unified` / `Side-by-Side` 可切），支持逐块跳转和 `Reject` | 无需离开当前文件：按 `Alt+Y` 确认该块（更新基线）、`Alt+N` 拒绝该块（精确还原回基线并写回磁盘），状态栏实时显示剩余 `N hunks` |
| **适用场景** | 高速 Vibe Coding、完全信任 Agent 跑通全流程 | 核心模块重构、敏感业务逻辑修改、需要逐行把关审查 |

### 5.4 Source Control 面板与 Git Diff

- **面板（Activity Bar Git 图标切换的左侧栏 Source Control 视图）**：由 `crates/review::scm`（libgit2）读取仓库状态，展示当前分支/上游与 ahead/behind、提交信息输入框与 `Commit` 按钮（仅提交已暂存更改）、`MERGE CHANGES` / `STAGED CHANGES` / `CHANGES` / `UNTRACKED` 分组、状态字母（`A/M/D/R/T/U/!`）与 `+`/`−` 暂存/取消暂存按钮、刷新按钮，以及无仓库/错误/干净工作区提示。
- **键盘与鼠标**：`Enter` 或点击文件行打开 Git Diff，`o` 打开源文件，`Space`/`s` 或点击 `+`/`−` 暂存/取消暂存，`m` 或点击输入框聚焦提交信息（`Esc` 退出，`Enter`/`Ctrl+Enter` 提交），`r` 或点击刷新按钮刷新，`Ctrl+Enter` 在列表区提交。
- **Git Diff 基线**：按分组选择两侧内容——Staged 为 `HEAD`↔`Index`，Changes 为 `Index`↔`Working Tree`，Untracked 为 `Empty`↔`Working Tree`，Conflicts 为 `Ours`↔`Working Tree`；标题显示各 hunk 汇总的 `+N −M` 增删统计，支持 `Unified` / `Split`、`Prev` / `Next`、`Open`、`Close` 以及 `Stage`/`Unstage` 按钮（Staged 组为 `Unstage`，其余为 `Stage`；Editor 焦点下按 `s` 等效，窄宽度放不下时按钮不绘制也不注册命中）；打开期间状态栏首段显示 `Diff: <相对路径>` 与 `Git Diff: old → new`，不显示被覆盖标签页的 `Ln/Col`；二进制或非 UTF-8 文件给出提示；该视图隐藏 Review 的 Accept/Reject 操作（`Alt+Y`/`Alt+N` 等 Review 动作在此模式下提示改用 Source Control）。

---

## 6. 代码智能：Tree-sitter 与分阶段 LSP 架构

### 6.1 一期内置语言与工具链矩阵

| 语言 | Tree-sitter Grammar | 默认 LSP Server 命令 | 根目录探测标记（Root Marker） |
| :--- | :--- | :--- | :--- |
| **Rust** | `tree-sitter-rust` | `rust-analyzer` | `Cargo.toml` |
| **TypeScript / TSX** | `tree-sitter-typescript` | `typescript-language-server --stdio` | `tsconfig.json`, `package.json` |
| **JavaScript / JSX** | `tree-sitter-javascript` | `typescript-language-server --stdio` | `package.json`, `jsconfig.json` |
| **Python** | `tree-sitter-python` | `basedpyright-langserver --stdio` / `pyright-langserver --stdio` | `pyproject.toml`, `pyrightconfig.json`, `.venv` |
| **C / C++** | `tree-sitter-c`, `tree-sitter-cpp` | `clangd` | `compile_commands.json`, `build/compile_commands.json`, `CMakeLists.txt`, `.clangd`, `compile_flags.txt` |
| **Markdown** | `tree-sitter-md` | *（仅语法高亮，可选 marksman）* | — |
| **JSON** | `tree-sitter-json` | *（仅语法高亮）* | — |
| **TOML** | `tree-sitter-toml-ng` | *（仅语法高亮，可选 taplo）* | — |

### 6.2 分阶段能力演进路线

- **一期（核心可用，M4 已实现）**：
  - **Tree-sitter 增量高亮**：编辑按键在微秒级局部重解析语法树，大文件零卡顿。
  - **LSP 诊断系统**：实时接收 `textDocument/publishDiagnostics`，在行号槽显示 Error/Warning/Info 图标、行尾展示虚拟诊断摘要、底部面板的 `Problems` 标签页可通过 `Alt+E` 展开并点击/回车直达出错行。
  - **定义跳转与悬停**：`F12` 或 `Ctrl+左键` 发起 `textDocument/definition`，维护全局跳转栈（`Alt+-` 后退 / `Alt+=` 前进）；`Ctrl+K Ctrl+I` 或命令面板触发 `textDocument/hover` Markdown 浮层。
  - **按需懒启动**：打开对应语言文件时才拉起对应 Language Server，不预先占满内存；找不到本机 Server 二进制时仅在状态栏显示 `LSP: offline`，绝不弹窗打扰；`didChange` 180ms 防抖，命令面板提供 `LSP: Restart Server`。
- **二期（重度编写补齐，M5 已实现）**：
  - 基于同一套异步 `crates/lsp` 连接与文档版本号同步管线，已实现：`textDocument/completion`（`Ctrl+Space` 或输入 `.` / `::` 自动触发，自动补全浮层 + 实时模糊过滤 + snippet 占位符剥离）、`signatureHelp`（输入 `(` / `,` 或命令面板触发，高亮 `activeParameter`）、`rename`（跨文件 `F2` 重命名，兼容 `changes` / `documentChanges`，已打开标签单步 Undo、未打开文件保留 LF/CRLF 写回）与 `codeAction`（`Ctrl+.` 快速修复/重构，标记 preferred）。所有请求带 15 秒超时并在关闭浮层时发送 `$/cancelRequest`。
- **当前增强（扩展切片 1/2 已实现）**：
  - **语言与声明/实现跳转**：`textDocument/declaration`（`Ctrl+F12`）、`textDocument/implementation` 与 `textDocument/typeDefinition`（命令面板）；initialize capabilities 已声明 `documentSymbol`、`formatting`、`rangeFormatting`、`references`、`declaration`、`implementation`、`typeDefinition` 与 `workspace.symbol`。
  - **符号与引用选择器**：`Ctrl+Shift+O` 文档符号（层级展平、模糊过滤）、`Ctrl+T` 工作区符号（`workspace/symbol` 多 server fan-out，新查询取消旧请求，generation 丢弃过期响应，按路径/位置/名称去重；每个响应到达即刷新部分候选，全部完成后标记状态，全失败显示 `Workspace symbol search failed`，部分失败聚合提示一次）与 `Shift+F12` 引用（去重列表）；均复用命令面板浮层，Enter/点击跳转并进入导航历史。迟到响应必须仍匹配当前活动文件且无其它浮层/菜单才生效；关闭或切换 palette 按模式取消 DocumentSymbol/Reference/WorkspaceSymbols pending，迟到错误不再 toast。
  - **格式化**：`Ctrl+Shift+I` 整文件格式化与命令面板 `LSP: Format Selection` 选区格式化；入口先取消在途 Formatting/RangeFormatting，无活动文档/无路径/无选区分别给出明确提示；发送前 flush `didChange`，结果校验活动文件路径、buffer revision、edit 范围合法性与不重叠，过期/切换文件丢弃，非法 edit 报 `Formatting failed: invalid edit range` 且不改文本；空 edits 提示 `Already formatted`，合法非空但应用 0 条提示 `edits could not be applied`；成功编辑走 `WorkspaceEdit` 单步 Undo 并同步分屏/LSP，若 Find 打开则重算命中。Find 模式下仅放行布局/全局浮层等白名单 chord，不触发新增 LSP 编辑快捷键。
  - **LSP 生命周期**：任一 `ServerState::Offline` 只记录日志，不再全局取消其它 server 的 pending 或无条件标记工作区符号不可用；离线 server 自身的 pending 由 supervisor 的 `RequestError`/超时清理。didOpen 对 `.h` 使用文档解析出的 `c`/`cpp` languageId 覆盖，`restart_for_path` 保留已记录文档的 languageId。
  - **边界**：保存时格式化、头文件/源文件快速切换（clangd `switchSourceHeader`）、clang-format 兜底、call hierarchy / inlay hints、CMake 工程探测与构建任务尚未实现，留待后续切片。

---

## 7. 一期内置 Lua 插件引擎（`mlua`）设计

### 7.1 架构与安全隔离

采用 `mlua`（启用 `lua54` + `vendored` 特性），将 Lua 5.4 运行时静态编译进单二进制，**无需用户本机安装 Lua**。

- **插件加载路径**：自动扫描全局配置目录 `<config_dir>/plugins/*.lua`（Windows 为 `%APPDATA%\kurode\plugins\`）与当前项目工作区 `.kurode/plugins/*.lua`；项目级插件默认不加载并弹出提示，需在命令面板执行 `Plugins: Trust Workspace Plugins` 授权（当前会话内 `Plugins: Reload All` 保持授权）。
- **零阻塞主循环**：Lua 脚本运行在受控的回调调度器中，所有对编辑器缓冲、PTY、UI 的修改统一记录为 `PluginEffect` 效果列表，待 Lua 回调返回后由主循环应用；同时内置单次钩子超时/指令数上限保护（如 50ms 预算），防止死循环插件卡死 UI 渲染。
- **支持热重载**：在命令面板执行 `Plugins: Reload All` 即刻重载全部 Lua 文件，右侧的 AI CLI 帮你写完扩展脚本后可秒级生效测试。

### 7.2 核心 `ide.*` API 暴露面

| 命名空间 | 已实现接口 | 说明 |
| :--- | :--- | :--- |
| `ide.register_command` | `ide.register_command({ id, title, keybinding }, fn)` 或 `(id, opts, fn)` | 注册到命令面板，可选配默认快捷键 |
| `ide.on` | `ide.on("on_open" \| "file_open" \| "on_save" \| "file_saved" \| "on_diagnostics" \| "diagnostics", fn)` | 订阅生命周期与诊断事件；未知事件名会返回 Lua 错误 |
| `ide.buffer` | `path()`, `text()`, `selection()`, `diagnostics()` | 读取当前编辑器缓冲、选区与 LSP 诊断 |
| `ide.pty` | `active()`, `send(id, text, submit)` | 查询活跃 AI CLI 标签页并注入文本/回车（`submit = false` 走 Bracketed Paste） |
| `ide.ui` | `notify(message, level)` | 弹出 Info / Warn / Error Toast |

> 规划中但当前版本尚未暴露的接口：`ide.keymap`、`ide.config`、`ide.ui.popup` / `status_segment`、`ide.buffer.current()` / `line()` / `replace_range()`、`ide.pty.list()` / `spawn()`，以及 `external_change` / `pty_state` / `review_hunk` 事件。`ide.register_command` 兼容 `keymap = { scope = ..., keys = "..." }` 写法，但 `scope` 字段目前被忽略，快捷键在非 AI Dock 焦点下全局生效。

### 7.3 插件示例：一键把当前文件的全部 LSP 报错发给 AI CLI 修复

```lua
-- Example Kurode plugin: send the active file's LSP diagnostics to the
-- active AI CLI terminal (bracketed paste, no automatic submit).
--
-- Copy to `<config_dir>/plugins/` or `<workspace>/.kurode/plugins/` and run
-- `Plugins: Reload All` in the command palette (workspace plugins also need
-- `Plugins: Trust Workspace Plugins`).

ide.register_command({
    id = "ai.fix_current_diagnostics",
    title = "AI: Send current file diagnostics to active CLI",
    keybinding = "Alt+Shift+D",
}, function()
    local path = ide.buffer.path()
    local diags = ide.buffer.diagnostics()
    if not path or #diags == 0 then
        ide.ui.notify("当前文件没有 LSP 诊断错误", "info")
        return
    end

    local lines = { string.format("请修复 @%s 中的以下编译/静态检查问题：", path) }
    for _, d in ipairs(diags) do
        table.insert(lines, string.format("- L%d [%s]: %s", d.line, d.severity, d.message))
    end

    local pty = ide.pty.active()
    if pty then
        ide.pty.send(pty.id, table.concat(lines, "\n"), false)
        ide.ui.notify("已将 " .. #diags .. " 条诊断发送至 " .. pty.name, "info")
    else
        ide.ui.notify("未找到活跃的 AI CLI 终端", "warn")
    end
end)
```

---

## 8. 配置体系示例

### 8.1 主配置 `config.toml`

配置目录记为 `<config_dir>`：Windows 为 `%APPDATA%\kurode\`，Linux / macOS 为 `~/.config/kurode/`，开发/测试可用环境变量 `KURODE_CONFIG_DIR` 覆盖。`config.toml`、`languages.toml`、`themes/*.toml` 均位于该目录下。

```toml
[ui]
theme = "tokyo-night"          # 可选: 内置主题名（含 obsidian / transparent）| 自定义主题名
icons = "nerd-font"            # 强依赖 Nerd Font 图标呈现最佳观感
sidebar_width_percent = 20
ai_dock_size_percent = 36
# ai_dock_position 已移除：旧配置中的该键会被忽略，AI Dock 固定停靠右侧

[editor]
tab_size = 4
insert_spaces = true
line_numbers = "absolute"      # "absolute" | "relative"
word_wrap = false              # 目前仅解析并在启动时提示尚未支持，渲染保持不换行
auto_reload_clean_buffers = true
context_injection = "line"     # "line" | "file"（Ctrl+L 无选区时注入内容）

[review]
mode = "interactive"           # 启动模式，运行期可用 Alt+R 热切换: "passive" | "interactive"
baseline_strategy = "on_ai_active" # "on_open" | "on_ai_active" | "git_head"
debounce_ms = 80

[terminal]
# 与内置固定逃逸键合并；固定键包括 Alt+方向键、Alt+1/2/3、Alt+T、Ctrl+`、
# Ctrl+Shift+`、Ctrl+Shift+B、Ctrl+Shift+M、Ctrl+J、F1、Ctrl+Shift+P
escape_hatches = ["Alt+Left", "Alt+Right", "Alt+Up", "Alt+Down", "Ctrl+`", "Ctrl+Shift+P", "F1"]
scrollback_lines = 10000
osc52_max_bytes = 100000       # OSC 52 上限：base64 编码后的载荷字节数（默认 100000，最大 10000000，0 禁用）
cell_width_px = 8              # CSI 14 t 回报的单元格像素宽（1–64）
cell_height_px = 16            # CSI 14 t 回报的单元格像素高（1–64）
allow_pty_clipboard = false    # 是否允许 PTY 子进程通过 OSC 52 改写宿主剪贴板
default_preset = "claude"

[[terminal.presets]]
name = "Claude"
cmd = "claude"
icon = "󰚩"

[[terminal.presets]]
name = "Codex"
cmd = "codex"
icon = ""

[[terminal.presets]]
name = "Agy"
cmd = "agy"
icon = "󰀘"

[[terminal.presets]]
name = "Kimi"
cmd = "kimi"
icon = "󰧑"

[[terminal.presets]]
name = "OpenCode"
cmd = "opencode"
icon = ""

[[terminal.presets]]
name = "Shell"
cmd = "auto"                   # Windows -> pwsh/powershell, Unix -> $SHELL
icon = ""
```

### 8.2 语言与 LSP 配置 `<config_dir>/languages.toml`

```toml
[languages.rust]
extensions = ["rs"]
root_markers = ["Cargo.toml"]
lsp = { cmd = "rust-analyzer", args = [] }

[languages.typescript]
extensions = ["ts", "tsx", "mts"]
root_markers = ["tsconfig.json", "package.json"]
lsp = { cmd = "typescript-language-server", args = ["--stdio"] }

[languages.python]
extensions = ["py", "pyi"]
root_markers = ["pyproject.toml", "pyrightconfig.json"]
lsp = { cmd = "basedpyright-langserver", args = ["--stdio"] }

[languages.cpp] # 覆盖捆绑扩展 extensions/cpp/extension.toml 的默认贡献
extensions = ["c", "h", "cpp", "hpp", "cc", "cxx", "hh", "hxx", "inl"]
root_markers = ["compile_commands.json", "build/compile_commands.json", "CMakeLists.txt", ".clangd", "compile_flags.txt"]
lsp = { cmd = "clangd", args = ["--background-index"] }

[languages.cpp.language_ids]
"*" = "cpp"
"c" = "c"
"h" = "cpp"
```

说明：C/C++ 不再写死在 `LanguagesConfig::builtin()`，默认值来自捆绑扩展 `extensions/cpp/extension.toml`；`languages.toml` 在其上覆盖，且 `language_ids` 支持按扩展名与 `"*"` 映射 LSP `languageId`。

### 8.3 键位与多根工作区配置基础

- `<config_dir>/keybindings.toml`：支持 `[[keybindings]]`（`key`、`command`、可选 `when`/`args`）与内置 `preset`（`vscode` / `vim` / `helix`）的解析、校验、去重与合并规则，相关 API 位于 `crates/config::keybindings`。
- 工作区 `.kurode/workspace.toml`：支持 `name`、`[[folders]]`（`path`、可选 `name`）、`roots` 与 `settings` 的模型解析、路径规范化及空/重复/缺失目录提示，相关 API 位于 `crates/config::workspace`。
- 两者目前仅作为配置模型/基础 API 提供，尚未接入主界面键位引擎与多根工作区；`config.toml` 等仍无运行期配置热重载。

### 8.4 捆绑扩展与 C/C++ 语言包（切片 1/2）

- **目录与装配**：
  - `crates/extension` 定义 `ExtensionManifest`、`LanguageContribution`、`LspServerContribution`、`ExtensionRegistry`；`register_source` 解析并校验 manifest，重复 ID 或语言贡献冲突（含扩展名重复）在临时副本校验，失败不部分登记；`languages_config()` 以 `LanguagesConfig::builtin()` 为底合并所有扩展贡献。
  - `extensions/cpp`（package `kurode-ext-cpp`）与 `extensions/cmake`（`kurode-ext-cmake`）是编译进二进制的捆绑仓库插件，manifest 用 `include_str!` 嵌入，无运行期目录扫描；`crates/app` 为组合根，显式注册两份 manifest，并将合并结果传给 `load_from_dir_with_base`，最后叠加用户 `languages.toml`。
  - `crates/config` 新增 `load_languages_with_base` / `load_from_dir_with_base`，`languages.toml` 解析失败回退到传入的 base；旧 `load_from_dir`/`load_languages` 继续用 `LanguagesConfig::builtin()`。
- **C/C++ 语言归属与头文件上下文**：`.c` → C；`.cpp/.cc/.cxx/.hpp/.hh/.hxx/.inl` 与默认 `.h` → C++。`Document` 在打开、`set_path`/`save_as`、`replace_normalized_clean`（覆盖外部自动重载与冲突 Reload）时刷新同目录同 stem 兄弟源文件判定：通过目录项精确匹配 + `fs::metadata().is_file()` 确认普通文件（过滤目录/断链/权限错误），候选 C 源为 `.c`、C++ 源为 `.cpp/.cc/.cxx/.C/.CPP/.CC/.CXX`；存在 C 源且不存在任何 C++ 源时 `language_override = Some(C)`，否则保持 C++。`Document::language()` 优先返回 override；`SyntaxLanguage::from_document` 基于 `document.language()`；App 的 `Tab::invalidate_syntax` 在语言变化时重建 `SyntaxState`，重载后若语言变化则重开 LSP 文档以刷新 languageId。
- **LSP 语言 ID**：`lsp_language_id(language_key, path, language_ids)` 先查扩展名小写键、再查 `"*"`，最后保留 rust/python/typescript/javascript 通用回退；cpp/c/h 特判已移除，C/C++ 映射完全由 `extensions/cpp/extension.toml` 声明。`LanguageConfig.language_ids` 在 overlay 时规范化（key trim、去前导点、小写，value trim）并拒绝空值/含空白值/规范化后重复 key；`validate()` 要求 key 为 `"*"` 或该语言已声明的扩展并保持规范形式。App 打开 `.h` 时以 `Document::language()` 解析结果调用 `LspManager::document_opened_with_language_id`（C→`c`、C++→`cpp`），LSP 重启时保留已跟踪文档的该值。
- **扩展校验**：`LanguagesConfig::overlay` 返回 `Result`，同一 overlay 内大小写/空白规范化后重复的语言键报错且不部分修改 self；manifest `activation` 仅允许 `onLanguage:` / `onWorkspaceContains:` 前缀、payload 非空且无首尾空白、拒绝重复；语言贡献 id 必须为小写合法 id。
- **当前插件范围**：`extensions/cmake` 只有 manifest 与激活事件，CMake 探测/Configure/Build/编译数据库提供器与 Task Runner 留待后续切片；`crates/plugin` 的 Lua 脚本引擎保持不变，两者概念独立（Extension＝语言/工具贡献，Lua Plugin＝命令/钩子脚本）。

---

## 9. 跨平台工程难点与规避方案

1. **Windows ConPTY 坑点与生命周期管理**：
   - **Resize 竞态**：拖拽分隔线时会高频产生列宽变化，对子 PTY 发送 `resize()` 做 `30ms` 尾缘防抖，避免 ConPTY 重排缓冲区导致行文字被截断重复。
   - **孤儿进程清理**：Windows 下必须持有 ConPTY `MasterPty` 句柄与子进程 Job Object，确保应用正常退出或异常退出时彻底回收所有嵌套子进程（如 Claude Code 衍生的子命令）。
2. **中英文混排、Nerd Font 与 Grapheme 宽度对齐**：
   - 编辑器文本行与自研表格全部按 Unicode Grapheme Cluster 切分，结合 `unicode-width` 与 Nerd Font 私用区（PUA）图标的终端双倍/单倍宽度修正表进行列坐标计算，确保鼠标点击选区与光标定位严丝合缝。
3. **SSH 远程剪贴板兼容**：
   - 本地优先使用 `arboard` 读写系统原生剪贴板；检测到处于 SSH 会话（`SSH_CONNECTION`/`SSH_TTY` 非空且无 `DISPLAY`/`WAYLAND_DISPLAY`）时跳过原生剪贴板，写入自动通过 **OSC 52**（`\x1b]52;c;<base64>\x07`）发送给宿主机终端；非 SSH 会话但原生剪贴板失败时同样回退 OSC 52。
   - base64 编码后的载荷超过 `terminal.osc52_max_bytes`（默认 100000，最大 10000000，0 禁用）时不发送并提示；OSC 52 序列在 Ratatui 帧刷新后写出，不污染界面。PTY 子进程发起的 OSC 52 默认只写入内部剪贴板缓存，仅在 `terminal.allow_pty_clipboard = true` 时才改写宿主剪贴板（原始文本与编码后载荷均受 `terminal.osc52_max_bytes` 限制）。
   - 支持 `x86_64-unknown-linux-musl` 静态构建（`vendored-libgit2` + `LIBZ_SYS_STATIC=1` + `musl-gcc`），零依赖直接丢到任意 Linux 服务器即开即用。
4. **零空闲功耗与防闪烁渲染**：
   - 主事件循环采用纯异步 `tokio::select!` 事件驱动，**无事件不重绘**（静止时 CPU 接近 0%）。
   - 当 AI CLI 高速吐出代码流时，PTY 解析线程更新内存网格并置 `dirty = true`，渲染器以 `16ms`（60fps）窗口合并多次字节块批量绘制一帧，既丝滑又防止 CPU 飙高。
5. **Panic 终端现场安全恢复**：
   - 在 `main()` 最顶部安装全局 `std::panic::set_hook`，任何未捕获 panic（含后台线程）发生前强制执行：退出 Alternate Screen、禁用 Mouse Capture、禁用 Bracketed Paste、Pop Kitty Keyboard Flags、显示光标、重置 SGR 并退出 Raw Mode，再打印清晰回溯；后台线程 panic 打印后中止进程，主线程 panic 继续正常退出，绝对不让用户终端卡死在乱码状态。

---

## 10. 分阶段里程碑路线图（Milestones 1–5）

| 里程碑 | 阶段目标 | 核心交付模块 | 验收标准（Definition of Done） |
| :--- | :--- | :--- | :--- |
| **M1：骨架与最小闭环** | 跑通三栏 IDE 骨架与真正在内部运行的 AI CLI | `app`、`core`、`ui`、`term`、`config` | 可执行 `kurode .` 打开三栏布局；文件树浏览并打开文件进行编辑/保存/多标签/撤销重做；右侧 ConPTY/PTY 标签页可流畅运行 Claude Code / Codex / Shell 且焦点切换、透传、拖拽调宽正常；Panic 不弄脏终端 |
| **M2：AI 协同与双模审查** | 打通编辑器 ↔ AI CLI 双向联动闭环 | `review` + `term` 状态机 + `ui` Diff 视图 | `Ctrl+L` 可将 `@file:line` 注入 CLI；右侧标签显示 `●/◆/○` 状态；`passive` 模式静默热重载无冲突文件；`interactive` 模式可在编辑器内用 `Alt+Y`/`Alt+N` 逐块 Accept/Reject AI 改动；两模式支持运行期热切换 |
| **M3：核心编辑体验拉满** | 达到主力日常看代码/改代码的手感 | `syntax`、`search`、`ui` 浮层 | 8 种语言 Tree-sitter 高亮就绪；`Ctrl+P` 模糊开文件、`Ctrl+Shift+F` 全局搜索、`Ctrl+Shift+P` 命令面板、`Ctrl+F/H` 查找替换、水平/垂直分屏与完整鼠标拖拽选区上线 |
| **M4：代码智能与 Lua 生态** | 补齐静态检查、定义跳转与可扩展脚本能力 | `lsp`（一期）、`plugin`（`mlua`） | 打开 Rust/TS/Python/C++ 自动懒启动本机 LSP，展示诊断图标/行尾摘要与底部 Problems 面板（`Alt+E`），支持 `F12` 跳转定义、`Ctrl+K Ctrl+I` Hover 与导航历史；内置 Lua 5.4 加载示例扩展，支持工作区插件信任（`Plugins: Trust Workspace Plugins`）、热重载（`Plugins: Reload All`）与预算护栏 |
| **M5：跨平台打磨与二期增强** | 性能压测、SSH 远程打通与补全体验升级 | 跨平台测试、`lsp`（二期）、主题与剪贴板 | 验证 Linux MUSL 静态编译（断言静态链接）+ SSH + OSC 52 剪贴板（SSH 探测、`osc52_max_bytes` 上限、`allow_pty_clipboard` 默认关闭）；实测内存 < 40 MB、冷启动 < 30 ms、空闲 CPU ~0%（benchmark 非零退出保护）；LSP 二期上线自动补全弹窗（`Ctrl+Space` / `.` / `::`）、签名提示（`(` / `,`）、`F2` 跨文件重命名与 `Ctrl+.` Code Action；新增 Obsidian / Transparent 主题与 `Ctrl+Shift+B` 收起 Dock |
