# Kurode

> 零显存开销的跨平台 TUI 版 VSCode，为 AI CLI 时代打造。

Kurode 以纯 Rust 构建：`ratatui` 终端渲染、`ropey` 文本 Rope、`portable-pty`（Windows ConPTY / Unix PTY）与 `alacritty_terminal` VT 状态机。项目目标是在无 Electron / Chromium 的前提下提供完整 IDE 体验，并将 Claude Code、Codex、Kimi、OpenCode 等 AI CLI 作为右侧一等公民停靠区运行。

完整架构与里程碑见 [docs/DESIGN.md](docs/DESIGN.md)。

## 当前状态：Milestone 5 已完成

M1 / M1.5 建立了可运行的最小 IDE 闭环，M2 打通了编辑器 ↔ AI CLI 双向协同与双模审查，M3 补齐核心编辑体验，M4 加入异步 LSP 代码智能与内置 Lua 5.4 插件引擎，M5 完成 LSP 二期重度编辑能力、SSH/OSC 52 剪贴板与跨平台构建/性能验收：

- **VSCode 风格顶栏与三栏 IDE 骨架**：顶部 1 行菜单栏（`◆ Kurode` 品牌 + `File / Edit / Selection / View / Go / Terminal / Help` 下拉菜单、前进/后退、搜索框与右侧布局开关），下方为 Activity Bar、Explorer 文件树 / Source Control 侧栏、多标签代码编辑器、固定右侧的 AI CLI 停靠区、底部面板与状态栏；所有窗格分割线可鼠标拖拽调宽。窄终端下顶栏会响应式隐藏搜索框和部分菜单项，优先保留右侧布局按钮。欢迎页展示大号像素风 `KURODE` Logo、副标题与 4 条常用快捷键（宽屏两列、窄屏单列；窄终端 Logo 自动回退为单行字标）。
- **顶栏布局按钮与 AI Dock 收起恢复**：顶栏右侧常驻分屏、底栏（`▤`）、侧边栏（`◧`）、`AI`（AI Dock）四个按钮；收起 AI Dock 仅隐藏布局、保留所有 PTY 会话与标签页，顶栏按钮变为 `AI+`，随时点击（或 `Ctrl+Shift+B` / Dock 标题栏 `→`）恢复。顶栏菜单支持鼠标点击与 `↑/↓/Enter/Esc/←/→` 键盘操作。
- **VSCode 风格底部面板**：AI Dock 固定停靠右侧，不再与底部切换；底部面板由 `Ctrl+J` 或顶栏 `▤` 按钮展开/收起，内置 `Problems`、`Output`、`Terminal` 三个可点击标签页。Problems 展示 LSP 诊断（`Alt+E` 可直达）；Output 收集启动警告、LSP 状态/请求错误、Review 刷新错误、保存错误及 Git/Terminal 操作日志，支持滚轮、方向键、`PageUp/PageDown`、`Home/End` 滚动，点击内容聚焦，聚焦时 `Ctrl+K` 清空；底部面板聚焦时活动标签使用选区底色+下划线、分隔线/内容左侧显示 `▎`，状态栏显示 `OUTPUT FOCUS` / `PROBLEMS FOCUS` / `TERMINAL FOCUS` 胶囊，未聚焦时 Problems 选中行降为弱高亮；Terminal 懒启动系统 Shell，拥有独立尺寸/焦点/粘贴与按键路由，子进程退出后按 `Enter` 重启。
- **Source Control 面板与 Git Diff**：Activity Bar 新增 Git 图标切换左侧栏（Explorer / Git 图标切换，可折叠）；面板显示分支/上游与 ahead/behind、提交输入框与 `Commit` 按钮、`MERGE CHANGES` / `STAGED CHANGES` / `CHANGES` / `UNTRACKED` 分组（状态字母与 `+`/`−` 暂存/取消暂存按钮）、刷新按钮，以及无仓库/错误/干净态提示。鼠标与键盘操作：`Enter` / 点击文件行打开 Git Diff、`o` 打开源文件、`Space`/`s`（或点击 `+`/`−`）暂存/取消暂存、`m`/点击输入框聚焦提交信息、`r`/点击刷新按钮刷新、`Ctrl+Enter`/`Commit` 提交、`Esc` 退出提交输入或关闭 Diff；Git Diff 按分组使用对应基线（Staged: `HEAD`↔`Index`，Changes: `Index`↔`Working Tree`，Untracked: `Empty`↔`Working Tree`，Conflicts: `Ours`↔`Working Tree`），支持 `Unified`/`Split`、`Prev`/`Next`、`Open`、`Close`，标题显示 `+N −M` 增删统计与 `Stage`/`Unstage` 按钮（Git Diff 内也可按 `s` 暂存/取消暂存）；打开时状态栏显示 `Diff: <路径>` 与 `Git Diff: old → new` 上下文；二进制/非 UTF-8 文件给出提示，Review 的 Accept/Reject 操作在 Git Diff 模式下隐藏。
- **编辑能力**：文件树浏览与打开、Rope 文本缓冲、多标签（脏标记）、保存、撤销/重做、Unicode 字素光标移动、宽字符安全渲染、选中/拖拽选择、复制/剪切/粘贴、缩进/反缩进、Enter 自动缩进、CRLF 保留；未保存标签关闭保护。
- **真实嵌入式终端**：`portable-pty` 驱动 ConPTY / Unix PTY，`alacritty_terminal` 解析完整 VT 状态；支持 24-bit 颜色、宽字符、回滚历史、Alternate Screen、光标形状/显隐、OSC 10/11/12 颜色查询响应、模式感知 Bracketed Paste、Kitty 键盘协议协商、SGR 鼠标上报、进程退出提示，以及 OSC 9;4 进度与 OSC 133 Shell 状态（状态栏右侧与 Dock 标签显示迷你进度条/百分比、不确定状态或忙碌标记，纯快照驱动不新增定时器）。
- **AI Dock 与窗口适配**：多 PTY 标签页、`+` 预设选择浮层、已安装检测、默认预设不可用时自动回退 Shell、Windows `.cmd/.bat` shim 包装、PTY resize 30ms 尾缘防抖。
- **AI CLI 活跃状态灯**：在 PTY 输出流上维护轻量状态机——`●` Active（近期持续流式输出）、`◆` Attention（收到 BEL 或 OSC 9/99/777 通知，聚焦该标签后清除）、`○` Ready（空闲），实时显示在右侧 Dock 标签与状态栏。
- **`Ctrl+L` 智能上下文注入**：编辑器选区注入 `@rel/path:L起-L止 `（单行 `@rel/path:L行 `），无选区按 `editor.context_injection` 注入当前文件/行引用；Explorer 焦点注入选中文件或目录 `@rel/path/ `。通过当前 PTY 的 Bracketed Paste 写入（绝不自动回车），随后自动聚焦 AI Dock。
- **统一文件监听与 Diff 引擎**：`crates/review` 使用 `notify` 按 `review.debounce_ms` 防抖监听工作区（过滤 `.git`、`target`、`node_modules`），`similar` 计算行级 Hunk；`BaselineStore` 支持 `on_open` / `on_ai_active` / `git_head` 三种基线策略，并结合 libgit2 维护工作区 Git 状态。
- **可配置双模审查与运行期热切换**：按 `review.mode` 启动，`Alt+R` 在 `passive` / `interactive` 间热切换，状态栏显示当前模式与待审 Hunk 数。
  - `passive`：无脏编辑的文件静默热重载（尽量保留光标与滚动位）；有脏编辑时顶部弹出冲突横幅 `[Reload] [Diff] [Keep Mine]`；侧栏标出变更/待审文件，行号槽显示 `▎` 变更竖条；`Alt+D` 打开专用 Diff 视图（Unified / Side-by-Side 可切换、逐块跳转、单块回滚）。
  - `interactive`：外部改动自动挂入待审 Hunk 队列，编辑器内联渲染红色删除虚拟行与绿色新增块，顶部提供操作条；`Alt+Y` Accept Hunk（更新基线）、`Alt+N` Reject Hunk（还原基线并写回磁盘）、`Alt+]` / `Alt+[` 上下 Hunk、`Alt+Shift+Y` / `Alt+Shift+N` 整文件 Accept/Reject。
- **焦点路由与透明透传**：AI CLI 聚焦时仅拦截固定焦点逃逸键与 `config.toml` 中的 `escape_hatches`，其余按键按终端模式编码透传；`Ctrl+V` 读取系统剪贴板并以 Bracketed Paste 注入。审查快捷键在非 AI Dock 焦点生效，不干扰 CLI 内部输入。
- **Windows 进程树清理**：每个 ConPTY 子进程加入设置了 `KILL_ON_JOB_CLOSE` 的 Job Object，关闭标签/退出时回收全部孙进程；Unix 对直接子进程发送 `SIGHUP`，并对进程组按 `SIGTERM`→`SIGKILL` 升级清理（含忽略 `SIGHUP` 的子进程）。
- **Panic 终端恢复**：`main()` 最顶部安装全局 panic hook，在打印回溯前退出 Alternate Screen、关闭鼠标捕获与 Bracketed Paste、弹出 Kitty 键盘标志、显示光标、重置样式并退出 Raw Mode；正常退出走同一恢复流程。
- **Tree-sitter 增量语法高亮（8 种语言）**：`crates/syntax` 接入 tree-sitter 与 Rust、TypeScript/TSX、JavaScript/JSX、Python、C/C++、Markdown、JSON、TOML grammar；按公共前后缀计算 `InputEdit` 做增量重解析，只查询可见行范围；超过 64 KiB 的首次解析放到后台线程并通过通道回传，避免阻塞 16ms 渲染循环。高亮同时用于普通编辑器与行内审查渲染，并映射到 10 套内置主题完整的 `syntax.*` 色板。
- **异步 Quick Open 与全局搜索**：`crates/search` 使用 `ignore`（遵守 `.gitignore`，过滤 `.git`/`target`/`node_modules`）与 `nucleo-matcher` 后台扫描工作区、实时模糊排序并高亮匹配字符，支持 `:行号` 直接跳行；全局搜索使用 `ignore` 并行遍历 + `grep-regex` / `grep-searcher` 后台检索，支持纯文本/正则/大小写、按文件分组展示、结果上限保护与新查询取消旧任务。
- **命令面板**：`F1` / `Ctrl+Shift+P` 模糊筛选全部内置命令并显示快捷键提示（AI CLI 聚焦时也能唤出）；覆盖文件/标签、编辑/搜索、视图与分屏、主题直达、终端/AI、审查操作与行号模式切换等命令。
- **编辑器内查找与替换**：`Ctrl+F` / `Ctrl+H` 在编辑器顶部打开非阻塞浮动条，实时显示匹配计数、全部可见命中高亮与当前命中强高亮，支持 `Enter`/`F3`/`Shift+Enter`/`Shift+F3` 导航、大小写/正则切换；`Replace All` 通过一次连续文本编辑实现原子 Undo。
- **编辑器分屏**：`Ctrl+\` 始终打开右侧分屏（等价命令面板 `View: Split Editor Right`）；上下分屏通过命令面板 `View: Split Editor Down`，`View: Close Editor Split` 合并回单屏。两个 Editor Group 各自维护标签页、当前标签、滚动与光标；同一文件在两侧打开时编辑/保存跨组同步；关闭最后一个分屏标签自动合并回单屏。分屏分隔线可鼠标拖拽调整比例，点击任意分屏即聚焦，`Alt+方向键` 在侧栏、两个分屏与 AI Dock 间按空间方向流转。
- **鼠标交互增强**：编辑器支持双击选词、三击选整行、拖拽选区靠近边缘自动滚动（兼容语法高亮、宽字符/CJK 与行内审查）。
- **语言与 LSP 配置**：`config` 支持可选的 `<config_dir>/languages.toml`（与 `docs/DESIGN.md` 8.2 结构兼容，支持 `extensions`、`root_markers`、`lsp = { cmd, args }`、`fallbacks`、`language_ids` 覆盖及校验），核心内置 Rust（`rust-analyzer`）、TypeScript/JavaScript（`typescript-language-server --stdio`）、Python（`basedpyright-langserver --stdio` / `pyright-langserver --stdio`）；C/C++（`clangd`）与 CMake 改由捆绑扩展 manifest 提供，`languages.toml` 始终作为最高优先级覆盖层；`language_ids` 输入会规范化（trim、去前导点、key 小写）并校验 key 必须为 `*` 或已声明扩展、值不含空白，同一 overlay 中仅大小写不同的重复语言名会被拒绝且不部分修改配置。
- **捆绑扩展宿主与 C/C++ 语言包（切片 1）**：新增 `crates/extension`（`ExtensionManifest` / `ExtensionRegistry`，校验扩展 ID、激活事件、语言贡献与扩展名冲突）以及仓库顶层 `extensions/cpp`、`extensions/cmake` 两个编译进二进制的捆绑插件，manifest 通过 `include_str!` 嵌入、无需运行期扫描文件。启动时依次合并「核心内置语言 < 捆绑扩展贡献 < 用户 `languages.toml`」；`cpp` 扩展声明 `.c/.h/.cpp/.hpp/.cc/.cxx/.hh/.hxx/.inl`、clangd（`--background-index`）、根标记（`compile_commands.json` / `build/compile_commands.json` / `CMakeLists.txt` / `.clangd` / `compile_flags.txt`）与 `language_ids` 映射（`c`→`c`、`h`/`*`→`cpp`）。manifest 的 `activation` 仅接受非空且无首尾空白的 `onLanguage:<id>` / `onWorkspaceContains:<path>` 并拒绝重复项，语言贡献 id 需为小写合法 id。CMake 插件当前仅提供 manifest/激活声明，工程探测与构建任务留待后续切片。
- **C/C++ 导航与编辑闭环（切片 2）**：`.h` 默认按 C++ 归属；`Document` 在打开、`set_path`/`save_as`、clean replace 与 reload 时检查同目录同名兄弟文件（仅认普通文件，存在 `.c` 且无 `.cpp/.cc/.cxx/.C` 等 C++ 源时判为 C），`.inl` 归 C++；语法高亮/折叠随文档语言刷新，didOpen 会发送对应的 `c` / `cpp` languageId 并在 LSP restart 后保留，重载导致语言变化时重建语法状态并重开 LSP 文档。LSP 客户端补齐 `declaration` / `implementation` / `typeDefinition` 请求与 initialize 能力声明（`documentSymbol`、`formatting`、`rangeFormatting`、`references`、`workspace.symbol` 等）；App 复用命令面板浮层实现文档符号、工作区符号与引用选择器：`Ctrl+T` 工作区符号（多 server fan-out、取消旧请求、generation 丢弃过期响应、去重）、`Ctrl+Shift+O` 文档符号（层级缩进、输入过滤、Enter/点击跳转）、`Shift+F12` 引用；`Ctrl+Shift+I` 格式化文档、命令面板 `LSP: Format Selection` 格式化选区（UTF-16 range），格式化结果校验文档路径与 buffer revision，过期即丢弃，应用走现有 `WorkspaceEdit` 单步 Undo/分屏同步；`Ctrl+F12` 跳转声明，`Go to Implementation` / `Go to Type Definition` 通过命令面板调用。
- **异步 LSP 客户端（一期）**：`crates/lsp` 使用标准 JSON-RPC 2.0 `Content-Length` 帧与后台线程/Tokio 通道通信，UI 线程零阻塞；首次打开某语言文件时向上探测 `root_markers` 懒启动对应 Server，同一（语言, root）复用实例，退出时发送 `shutdown` / `exit` 并通过 Job Object/进程组回收子进程。支持 `initialize` / `initialized`、`didOpen` / `didChange` / `didSave` / `didClose`（递增版本号，同步分屏与外部热重载）、`publishDiagnostics`、`definition` 与 `hover`。找不到二进制仅在状态栏显示 `LSP: offline`。
- **诊断、Problems 与导航**：行号槽显示 `✖` / `⚠` / `ℹ` 诊断标志（不覆盖行内 Review/Git 竖条），出错行行尾渲染自动截断的虚拟摘要（Error > Warning > Info 优先级）；`Alt+E` 或命令面板 `View: Toggle Problems` 打开底部面板的 Problems 标签页，上下选择、点击或回车直达出错文件精确行列；`Ctrl+J` / 顶栏 `▤` / 命令面板 `View: Toggle Bottom Panel` 切换整个底部面板。状态栏显示 `✖/⚠` 计数与 `LSP: rust-analyzer` / `LSP: starting` / `LSP: offline`。
- **定义跳转与 Hover**：`F12` 或 `Ctrl+左键` 跳转定义（支持跨文件，LSP UTF-16 ↔ 编辑器字符列转换准确处理 CJK / Emoji），`Alt+-` / `Alt+=` 在全局跳转栈中后退/前进；`Ctrl+K Ctrl+I` 或命令面板 `LSP: Show Hover` 弹出轻量 Hover 浮层，按 `Esc`、移动光标或点击自动关闭，打开时不显示后台编辑器光标。
- **内置 Lua 5.4 插件引擎**：`crates/plugin` 使用 `mlua`（`lua54` + `vendored`）静态编入 Lua 5.4，扫描全局 `<config_dir>/plugins/*.lua` 与工作区 `.kurode/plugins/*.lua`。项目级插件默认不加载并提示，需执行命令面板 `Plugins: Trust Workspace Plugins`；每个插件运行在独立工作线程与 Lua VM 中，标准库/`ide` 表只读、跨插件隔离；脚本加载与回调受指令数 + 50ms 时间预算及主线程硬超时保护，超时（含卡在 C 函数中的插件）会放弃旧 VM 并按插件重建，弹出 Warn Toast；`Plugins: Reload All` 清空旧状态并热重载全部已授权插件。
- **`ide.*` API 与示例插件**：支持 `ide.register_command({ id, title, keybinding }, fn)`（兼容 `(id, opts, fn)` 与 `keymap` 写法）、`ide.on`（`on_open` / `on_save` / `on_diagnostics`）、`ide.buffer.path/text/selection/diagnostics`、`ide.pty.active/send(id, text, submit)`（`submit == false` 走模式感知 Bracketed Paste 且不追加回车）、`ide.ui.notify(message, level)`。回调只收集效果列表交回主循环执行。示例 `examples/plugins/send_diagnostics_to_ai.lua` 可将当前文件 LSP 诊断发送到活跃 AI CLI。
- **LSP 二期：补全、签名、重命名、Code Action**：
  - 自动补全（`textDocument/completion`）：`Ctrl+Space` 或输入 `.` / `::` 自动触发，光标附近渲染带 kind 图标/标签的补全浮层，支持实时模糊过滤、`Up/Down` 选择、`Tab/Enter` 采纳、`Esc` 取消；正确应用 `textEdit` 或 `insertText`，并剥离 `${1:name}` / `$0` 等 snippet 占位符。
  - 参数签名提示（`textDocument/signatureHelp`）：输入 `(` / `,` 或命令面板触发，在调用参数中展示轻量 1–2 行浮层并高亮 `activeParameter`，不抢占硬件光标。
  - 跨文件重命名（`textDocument/rename`）：`F2` 弹出重命名输入框（可选 `prepareRename`），确认后应用 `WorkspaceEdit`（兼容 `changes` 与 `documentChanges`）：已打开标签页原子应用为单步 Undo 并同步分屏与 LSP，未打开工作区文件安全写回且保持原有 LF/CRLF。
  - 快速修复（`textDocument/codeAction`）：`Ctrl+.` 基于光标/选区与对应诊断请求 Code Action，弹出列表（`quickfix` / `refactor`、`★` preferred）选择后应用其 `edit`。
  - 以上能力均注册进命令面板；浮层开启时自动管理硬件光标与按键路由，AI Dock 聚焦时按键仍透传给 PTY。
- **SSH 远程与 OSC 52 剪贴板**：本地优先使用 `arboard`；检测到 SSH 会话（`SSH_CONNECTION` / `SSH_TTY` 且无 `DISPLAY` / `WAYLAND_DISPLAY`）或原生剪贴板不可用时，通过 OSC 52（`ESC ]52;c;<base64>BEL`）写入宿主机终端剪贴板，长度受 `terminal.osc52_max_bytes` 保护（按 base64 编码后的载荷字节数计算；默认 100000，最大 10000000，设为 0 禁用），序列在 Ratatui 帧刷新后写出，不污染界面。AI CLI 子进程发起的 OSC 52 默认只写入内部剪贴板缓存，需显式设置 `terminal.allow_pty_clipboard = true` 才会改写宿主剪贴板（同样受 `terminal.osc52_max_bytes` 限制）。
- **异步审查刷新与后台状态**：文件监听事件在 UI 线程只处理变更文件本身；Explorer 文件树刷新与后台 Git 状态查询通过事件通道回传（带代际/视图状态校验），Source Control 状态在启动、保存、文件变更事件及暂存/提交/刷新操作时更新。交互式 Review 行内渲染按 hunk 构建紧凑段表，仅生成视口内的可见行。
- **LSP 稳定性增强**：所有 LSP 请求带 15 秒超时（超时回传 `RequestError` 并清理 pending）；关闭/替换补全、签名、Hover、Code Action 等浮层时发送 `$/cancelRequest`；响应/错误统一清理路由表。签名提示过滤无效项后正确映射 `activeSignature` / `activeParameter`。
- **配置健壮性与布局记忆**：`config.toml`、`languages.toml`、`themes/*.toml` 按文件独立降级——单个文件损坏只跳过该文件并提示，不再丢弃其余有效配置；`languages.toml` 只覆盖主 `lsp` 时保留内置 `fallbacks`；拖拽调整的侧栏/AI Dock/分屏比例写入 `<config_dir>/layout.toml` 并在下次启动恢复；`editor.auto_reload_clean_buffers = false` 时外部改动即使无本地脏改也弹冲突横幅；`editor.word_wrap = true` 目前仅提示不支持（保持不换行渲染）。
- **终端与鼠标细节**：支持传统 X10 鼠标上报（仅启用 `?1000/?1002` 而未启用 `?1006` 的 TUI）；浮层边框/标题/输入行等内部空白点击不再误关闭面板；小终端下命令面板/全局搜索自动隐藏或收紧布局避免边框重叠；控制字符宽度与渲染一致；全局 panic hook 对所有线程 panic 均先恢复宿主终端，后台线程 panic 在打印后中止进程。
- **跨平台构建与性能**：release profile 启用 `opt-level = "z"`、`lto = "thin"`、`codegen-units = 1`、`strip = true`；默认 Shell/PTY 启动延迟到首帧之后，冷启动（进程入口 → 首帧）本机实测约 7–15 ms；空闲 RSS 约 11 MB、空闲 CPU 0.00%。`.github/workflows/ci.yml` 覆盖 Windows / macOS / Ubuntu 的 fmt/clippy/test、Rust 1.91 MSRV check 与 Linux `x86_64-unknown-linux-musl` 静态构建（断言无动态解释器后运行 `--version`）及 tag 发布；`cargo build --release --bin kurode --example benchmark` 后运行 `cargo run --release --example benchmark -- target/release/kurode[.exe] .` 可复现冷启动/RSS/空闲 CPU 压测。
- **事件驱动渲染**：Tokio 单线程异步事件循环；`tokio::select!` 无事件不重绘，帧合并上限约 60fps（16ms 窗口），空闲无定时器。
- **配置与主题**：加载并校验 `config.toml`；内置 10 套 TrueColor 主题（Tokyo Night、Catppuccin Mocha、Kanagawa Wave、VSCode Dark+、Gruvbox Dark、Nord、Rosé Pine、Catppuccin Latte、Obsidian、Transparent）与 `themes/*.toml` 自定义 Token 覆盖；`Alt+T` 打开实时预览 Theme Picker；Nerd Font 图标与 ASCII 回退。Obsidian 主题采用近黑背景 + 电光蓝强调 + 暖琥珀高亮；Transparent 主题将主窗格与 PTY 默认背景设为 `Color::Reset`，直接透出终端自身背景色。Tokyo Night / Catppuccin Latte / Nord 的 `syntax.comment` 做了可读性校准；`Theme::muted_on(bg)` 在选中行、悬停行与 Diff 背景上自动补偿次要文字对比度至 ≥4.5:1。
- **状态栏与顶栏细节**：状态栏先预留右侧终端/焦点胶囊槽，左侧按优先级绘制并在空间不足时以 `…` 省略；焦点位于 AI Dock 或底部面板时显示对应 `AI / OUTPUT / PROBLEMS / TERMINAL / SCM COMMIT FOCUS` 胶囊；顶栏搜索框空间不足时退化为紧凑 `⌕` 图标按钮并保留命中区。

## 快速开始

要求：Rust 1.91+（stable）。

```bash
# 查看终端内效果（建议使用 Windows Terminal / WezTerm + Nerd Font）
cargo run --release -- .

# 打开指定工作区或文件
cargo run --release -- path/to/workspace
cargo run --release -- path/to/file.rs
```

首次启动会按 `config.toml` 的 `terminal.default_preset`（默认 `claude`）探测 PATH 中的命令；如果默认预设未安装，会自动回退到首个可用预设（优先 Shell）。也可以在右侧标签栏点击 `+` 选择任意已安装 AI CLI 或 Shell。

`crates/config` 另提供可选 `<config_dir>/keybindings.toml`（规则/预设解析校验）与工作区 `.kurode/workspace.toml`（多根工作区模型与路径校验）的基础 API；二者目前尚未接入主界面键位引擎与多根工作区。

### 用户配置目录

- Windows：`%APPDATA%\kurode\`
- Linux / macOS：`~/.config/kurode/`
- 开发/测试可通过环境变量 `KURODE_CONFIG_DIR` 覆盖。

主配置 `config.toml` 的字段与默认值见 [docs/DESIGN.md](docs/DESIGN.md) 第 8 节；当前支持 `[ui]`、`[editor]`、`[review]`、`[terminal]` 与 `[[terminal.presets]]`（预设可额外指定 `args = ["--flag"]`）。常用配置：

```toml
[editor]
line_numbers = "absolute"       # "absolute" | "relative"（也可在命令面板切换 View: Toggle Line Numbers）
context_injection = "line"      # "line"（无选区注入当前行 @path:L12）| "file"（注入整文件 @path）
auto_reload_clean_buffers = true # false 时外部改动即使缓冲无脏改也显示冲突横幅
# word_wrap 目前仅解析并在启动时提示尚未支持，渲染保持不换行

[review]
mode = "interactive"            # 启动模式，可在运行期用 Alt+R 热切换 "passive" | "interactive"
baseline_strategy = "on_ai_active"  # "on_open" | "on_ai_active" | "git_head"
debounce_ms = 80                # 工作区文件监听防抖窗口（10–2000ms）

[terminal]
osc52_max_bytes = 100000        # OSC 52 上限：base64 编码后的载荷字节数（默认 100000，最大 10000000，0 禁用）
allow_pty_clipboard = false     # 是否允许 AI CLI 子进程通过 OSC 52 写宿主剪贴板
cell_width_px = 8               # CSI 14 t 回报的单元格像素宽（1–64）
cell_height_px = 16             # CSI 14 t 回报的单元格像素高（1–64）
```

`baseline_strategy` 同时兼容连字符写法（`on-open` / `on-ai-active` / `git-head`）。文件监听会忽略 `.git`、`target` 与 `node_modules` 目录。

可选的 `languages.toml` 用于覆盖语言扩展名、根目录标记与 LSP 命令（未指定的字段保留内置默认值）：

```toml
[languages.rust]
extensions = ["rs"]
root_markers = ["Cargo.toml"]
lsp = { cmd = "rust-analyzer", args = [] }

[languages.python]
extensions = ["py", "pyi"]
root_markers = ["pyproject.toml", "pyrightconfig.json"]
lsp = { cmd = "basedpyright-langserver", args = ["--stdio"] }
fallbacks = [{ cmd = "pyright-langserver", args = ["--stdio"] }]
```

插件目录：全局插件放在 `<config_dir>/plugins/*.lua`；项目插件放在工作区 `.kurode/plugins/*.lua`，首次加载前需在命令面板执行 `Plugins: Trust Workspace Plugins`。最小示例（完整版见 `examples/plugins/send_diagnostics_to_ai.lua`）：

```lua
ide.register_command({
    id = "ai.fix_current_diagnostics",
    title = "AI: Send current file diagnostics to active CLI",
    keybinding = "Alt+Shift+D", -- 兼容 keymap = { keys = "..." }（scope 字段目前被忽略）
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
        ide.pty.send(pty.id, table.concat(lines, "\n"), false) -- Bracketed Paste，不自动回车
        ide.ui.notify("已将 " .. #diags .. " 条诊断发送至 " .. pty.name, "info")
    else
        ide.ui.notify("未找到活跃的 AI CLI 终端", "warn")
    end
end)
```

自定义主题放在 `<config_dir>/themes/<name>.toml`：

```toml
name = "ocean"
base = "tokyo-night"          # 可省略；自定义主题默认基于 tokyo-night

[colors]
"bg.editor" = "#0b1020"
"fg.accent" = "#7aa2f7"
"term.background" = "#0b1020"
"term.ansi.4" = "#5f87ff"
```

可用 Token 包括 `bg.*`、`fg.*`、`border.*`、`diff.*`、`diag.*`、`accent.*`、`term.foreground/background/cursor`、`term.ansi.0..15`，以及 M3 语法高亮色板 `syntax.keyword/string/comment/type/function/number/operator/constant/property/variable/attribute/heading`。10 套内置主题均已配好和谐的语法配色，自定义主题可按需覆盖；`bg.*` 与 `term.background` 等颜色 token 支持写 `"reset"` 表示透出终端默认背景（如 `base = "tokyo-night"` + `"bg.editor" = "reset"`）。配置、`languages.toml` 或主题文件非法时按文件独立降级：坏文件被跳过并汇总提示，其余有效配置与主题继续生效；若主题无法解析则回退 tokyo-night。拖拽调整的分栏比例保存在 `<config_dir>/layout.toml`。

## 键位

### 全局 / 窗格

| 快捷键 | 行为 |
| :--- | :--- |
| `Ctrl+Q` | 退出（AI CLI 聚焦时该键透传给子程序；先 `Alt+2` 切回编辑器再退出） |
| `Ctrl+Shift+P` / `F1` | 打开命令面板（模糊筛选全部内置命令并显示快捷键；AI CLI 聚焦时同样可用） |
| `Ctrl+P` / `Alt+P` | Quick Open：后台扫描工作区并模糊匹配文件，输入 `:行号` 可直接跳行 |
| `Ctrl+Shift+F` / `Alt+Shift+F` | 全局文本搜索（支持纯文本/正则/大小写、按文件分组、结果上限与取消） |
| `Ctrl+\` | 始终打开右侧分屏；上下分屏通过命令面板 `View: Split Editor Down` |
| `Alt+1` / `Alt+2` / `Alt+3` | 聚焦 Explorer / Editor / AI Dock |
| `Alt+Left/Right/Up/Down` | 按空间方向在侧栏、两个分屏 Editor 与 AI Dock 间切换焦点；在 AI CLI 中同样生效 |
| `Ctrl+B` | 折叠/展开左侧栏 |
| ``Ctrl+` `` | 聚焦 AI Dock；再次按下折叠并回到编辑器 |
| `Ctrl+Shift+B` | 收起 / 展开右侧 AI Dock（右侧栏）；AI CLI 聚焦时同样可用，收起后焦点回到编辑器；收起后 PTY 会话继续运行，可点击顶栏 `AI` 按钮恢复 |
| 顶栏菜单 / 按钮（鼠标） | 点击 `File / Edit / Selection / View / Go / Terminal / Help` 展开下拉命令菜单；点击搜索框打开 Quick Open；点击右侧按钮切换分屏、底部面板（`▤`）、侧边栏（`◧`）、AI Dock（`󰚩 AI`） |
| `Ctrl+J` | 展开/收起底部面板（`Problems` / `Output` / `Terminal` 标签页）；顶栏 `▤` 按钮等效 |
| `Ctrl+Shift+M` | AI Dock 单窗格临时最大化/还原 |
| 鼠标点击 Dock 标题栏按钮 | 收起右侧栏（`→`，仅折叠不关闭 PTY）、最大化、新建终端标签；顶栏 `AI` 按钮同样可收起/恢复 |
| 鼠标拖拽分割线 | 实时调整侧栏、AI Dock、分屏宽度/高度（30ms 防抖后同步 PTY 尺寸），松手后写入 `layout.toml` |
| 鼠标点击 Activity Bar 图标 | Explorer / Git（Source Control）切换左侧栏视图；再次点击当前图标折叠/展开侧栏 |
| 鼠标点击窗格 / 标签 | 切换焦点、文件、编辑器标签或终端标签 |

### 编辑器

| 快捷键 | 行为 |
| :--- | :--- |
| `Ctrl+S` | 保存当前文件 |
| `Ctrl+Z` / `Ctrl+Y` / `Ctrl+Shift+Z` | 撤销 / 重做 |
| `Ctrl+A` | 全选 |
| `Ctrl+C` / `Ctrl+X` / `Ctrl+V` | 复制 / 剪切 / 粘贴（系统剪贴板） |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | 下一个 / 上一个标签（非 AI Dock 焦点） |
| `Ctrl+W` | 关闭当前编辑器标签（有未保存修改时拒绝并提示）；关闭分屏最后一个标签时自动合并回单屏 |
| `Ctrl+F` / `Ctrl+H` | 打开编辑器内查找 / 替换浮动条 |
| `Enter` / `F3` / `Shift+Enter` / `Shift+F3` | 查找条内跳到下一个 / 上一个命中（替换字段内 `Enter` 为单次替换） |
| `Ctrl+Enter`（替换字段）/ `Alt+C` / `Alt+X` | 全部替换（单个原子 Undo 步骤） / 切换查找大小写敏感 / 切换正则 |
| `Tab` / `Shift+Tab` | 替换条内切换查找与替换输入框；编辑器内插入缩进 / 去除当前行缩进 |
| 方向键 / `Shift+方向键` | 移动光标 / 扩展选区 |
| `Ctrl+Left/Right` | 按词移动（可带 `Shift`） |
| `Home` / `End` / `Ctrl+Home` / `Ctrl+End` | 行首尾 / 文档首尾 |
| `PageUp` / `PageDown` | 翻页（可带 `Shift`） |
| `Enter` / `Backspace` / `Delete` | 换行（保留当前行缩进）/ 删除 |
| `Esc` | 清除选区；查找条打开时关闭查找条并回到编辑器 |
| 鼠标左键 / 拖拽 / 滚轮 | 定位光标、拖拽选择、滚动；`Shift+滚轮` 横向滚动 |
| 双击 / 三击 / 拖拽至边缘 | 选中光标处单词 / 选中整行；拖拽选区靠近编辑器边缘时自动滚动 |
| 拖拽分屏分隔线 / 点击分屏 | 调整两个 Editor Group 的比例；点击任意分屏即聚焦该组 |
| `F12` / `Ctrl+左键` | 跳转定义（跨文件打开并定位） |
| `Ctrl+F12` | 跳转声明（`textDocument/declaration`）；实现/类型定义跳转通过命令面板 `LSP: Go to Implementation` / `LSP: Go to Type Definition` |
| `Ctrl+T` | 工作区符号搜索（多 LSP 服务器聚合、实时过滤、Enter/点击跳转） |
| `Ctrl+Shift+O` | 当前文件文档符号（层级缩进、过滤、Enter/点击跳转） |
| `Shift+F12` | 查找引用（当前光标符号，结果列表可过滤并跳转） |
| `Ctrl+Shift+I` | 格式化当前文件（`LSP: Format Selection` 格式化选区，命令面板可用） |
| `Alt+-` / `Alt+=` | 在全局跳转栈中后退 / 前进 |
| `Ctrl+K` 然后 `Ctrl+I` | 请求并显示当前符号的 Hover 浮层（`Esc` 或移动光标关闭） |
| `Ctrl+Space` | 触发 LSP 自动补全（`Up/Down` 选择、`Tab/Enter` 采纳、`Esc` 取消；输入 `.` / `::` 也会自动触发） |
| `F2` | 重命名当前符号（支持跨文件 `WorkspaceEdit`，已打开标签页单步 Undo，未打开文件安全写回） |
| `Ctrl+.` | 请求并应用光标/选区诊断对应的 Code Action（快速修复 / 重构） |
| `(` / `,` | 在函数调用参数中自动请求并显示签名提示浮层（高亮当前参数） |
| `Alt+E` | 打开/切换到并聚焦底部面板的 Problems 标签页（`Up/Down` 选择，`Enter` 或点击跳转，`Esc` 收起面板） |

### 查找替换 / Quick Open / 全局搜索 / 命令面板

- **查找替换条**：显示实时匹配计数（如 `2/15`），高亮全部可见命中并强高亮当前命中；`Ctrl+F` 只读查找，`Ctrl+H` 进入替换模式，`Tab` 在查找与替换字段间切换，`Ctrl+V` 可粘贴剪贴板文本；`Replace All` 作为单个原子 Undo 步骤。
- **Quick Open**：`Up/Down` 选择、`Enter` 打开、`Esc` 取消；匹配字符高亮，输入 `path/file.rs:42` 打开并跳转到第 42 行；文件索引在后台扫描并遵守 `.gitignore`。
- **全局搜索**：输入即后台检索，结果按文件分组显示行号、列号与命中高亮；`Up/Down`（或鼠标点击）选择并 `Enter` 打开对应文件精确行列并选中命中；`Alt+C` 切换大小写、`Alt+X` 切换正则，也可点击 `Aa` / `.*` 按钮；`Esc` 关闭，新查询自动取消旧任务，结果有上限保护。
- **命令面板**：`Up/Down` 选择、`Enter` 执行、`Esc` 关闭；支持模糊筛选，覆盖文件/标签操作（`File: Save` / `File: Quit` / `File: Close Tab` / `File: Quick Open`、`Tab: Next Tab` / `Tab: Previous Tab`）、编辑与搜索（`Edit: Undo` / `Edit: Redo` / `Edit: Select All` / `Edit: Find in File` / `Edit: Replace in File`、`Search: Find in Files`）、视图与布局（`View: Toggle Sidebar`、`View: Focus Explorer` / `View: Focus Editor` / `View: Focus AI Dock`、`View: Focus / Collapse AI Dock`、`View: Toggle AI Dock`、`View: Toggle Maximize AI Dock`、`View: Toggle Bottom Panel`、`View: Toggle Problems`、`View: Split Editor Right` / `View: Split Editor Down` / `View: Close Editor Split`、`View: Toggle Line Numbers`）、主题（`Theme: Select Theme...` 与 10 套内置主题直达）、终端与 AI（`Terminal: New AI CLI Tab...`、`AI: Send Context to Active CLI`）、审查（`Review: Toggle Review Mode`、`Review: Open Diff View`、`Review: Toggle Diff Layout`、`Review: Accept Hunk` / `Review: Reject Hunk`、`Review: Next Hunk` / `Review: Previous Hunk`、`Review: Accept All Hunks` / `Review: Reject All Hunks`、`Review: Reset Baseline to HEAD`）、LSP（`LSP: Go to Definition`、`LSP: Go to Declaration`、`LSP: Go to Implementation`、`LSP: Go to Type Definition`、`LSP: Document Symbols`、`LSP: Workspace Symbols`、`LSP: Find References`、`LSP: Format Document`、`LSP: Format Selection`、`LSP: Restart Server`、`LSP: Show Hover`、`LSP: Trigger Completion`、`LSP: Signature Help`、`LSP: Rename Symbol`、`LSP: Code Actions`）、导航（`Navigation: Back` / `Navigation: Forward`）、插件（`Plugins: Reload All`、`Plugins: Trust Workspace Plugins`）以及所有 Lua 插件注册的命令。

### 代码智能（LSP）与 Lua 插件

- **按需启动**：只为已打开且配置了 LSP 的语言文件向上探测 `root_markers` 并懒启动本机语言服务器；未安装二进制时状态栏显示 `LSP: offline`，不弹窗打扰。`didChange` 采用 180ms 防抖，并在补全/签名/重命名/Code Action 等请求前自动 flush 最新内容。
- **诊断展示**：编辑器行号槽显示严重度图标，行尾显示当前行/出错行的虚拟摘要；状态栏显示当前文件或工作区计数（如 `✖ 2 ⚠ 1`）与 LSP 状态；Problems 面板按 `file:line` 列出并支持点击/回车跳转，打开面板聚焦时隐藏后台编辑器光标。
- **Hover 浮层**：轻量浮层展示类型/文档摘要，自动去掉 Markdown 代码围栏并截断过长内容；`Esc`、移动光标、按键或点击均会关闭。
- **补全 / 签名 / 重命名 / Code Action**：补全浮层支持 kind 图标与实时模糊过滤，采纳时正确应用 `textEdit` 或 `insertText` 并剥离 snippet 占位符；签名浮层高亮 `activeParameter` 且保留硬件光标；`F2` 重命名先可选调用 `prepareRename`，确认后对已打开文件原子应用为单步 Undo，对未打开文件保留原换行符写回；`Ctrl+.` Code Action 列表展示 `quickfix` / `refactor` 与 preferred 标记，选择后应用其 `WorkspaceEdit`。所有浮层点击外部、移动焦点或切换文件时自动关闭。
- **符号 / 引用 / 格式化 / 声明跳转**：`Ctrl+T` 工作区符号（聚合多个服务器结果并去重并在每个响应到达时刷新部分结果，输入即取消旧请求重新查询；全部失败显示 `Workspace symbol search failed`，部分失败提示一次且保留已得结果）、`Ctrl+Shift+O` 文档符号、`Shift+F12` 引用均复用可过滤选择器浮层（`↑↓` 选择、`Enter`/点击跳转、`Esc` 关闭）；切换文件、打开其它浮层或关闭 palette 会取消/丢弃迟到的引用、导航与符号响应；`Ctrl+F12` 跳转声明，实现/类型定义跳转在命令面板；`Ctrl+Shift+I` 格式化文档、命令面板 `LSP: Format Selection` 格式化选区，入口先取消旧格式化请求，结果校验路径、buffer revision 与 edit range/重叠合法性（非法 edit 报错不改文本），成功应用为单步 Undo 并刷新 Find 命中；无活动文档/无路径/无选区给出明确提示；Find 打开时不会触发这些新 LSP 快捷键；未安装/未启动 LSP 时给出明确 toast；单个 LSP server 离线不再取消其它 server 的在途请求。
- **插件热重载与信任**：工作区 `.kurode/plugins` 中的项目级插件默认拦截并提示信任，信任后当前会话内重载仍保持授权；全局插件自动加载。插件回调中的死循环会在预算耗尽时中止并弹出 Warn Toast，VM 仍可继续工作。

### Explorer

- `Up/Down/PageUp/PageDown/Home/End` 移动选择
- `Enter` 打开文件或展开/折叠目录
- `Right` 展开目录 / 打开文件，`Left` 折叠目录或回到父目录
- 鼠标单击文件打开、目录展开/折叠；点击 Activity Bar 的 Explorer / Git 图标切换侧栏视图并折叠/展开侧栏

### Source Control 与 Git Diff

- `Up/Down/PageUp/PageDown/Home/End` 在变更列表中移动选择；`Enter` / 点击文件行打开 Git Diff，`o` 打开源文件
- `Space` / `s` / 点击行尾 `+`/`−` 暂存或取消暂存当前文件
- `m` / 点击提交输入框聚焦提交信息（`Enter` 或 `Ctrl+Enter` 提交，`Esc` 退出输入）；列表区 `Ctrl+Enter` 提交已暂存改动（无可提交内容时提示）
- `r` / 点击标题栏刷新按钮刷新 Git 状态；面板显示无仓库、错误与干净工作区状态的提示
- 在 Git Diff 视图中：`Alt+V` / 标题栏 `Unified`/`Split` 切换布局，`Alt+]`/`Alt+[` 或 `Prev`/`Next` 跳转 Hunk，`s` 或标题栏 `Stage`/`Unstage` 按钮暂存/取消暂存当前文件，`o` / `Open` 打开源文件，`Esc` / `Close` 关闭；标题显示 `+N −M` 增删统计，状态栏显示 Diff 文件上下文；二进制与非 UTF-8 文件以提示代替文本 Diff，Review 的 Accept/Reject 操作在 Git 模式下不显示

### AI 协同与双模审查（焦点不在 AI Dock 时生效）

| 快捷键 | 行为 |
| :--- | :--- |
| `Ctrl+L` | 将当前选区 / 光标行 / 文件树选中路径作为 `@path[:Lx-Ly] ` 通过 Bracketed Paste 注入活跃 AI CLI（不自动回车），并自动聚焦 AI Dock |
| `Alt+R` | `passive` ↔ `interactive` 审查模式运行期热切换 |
| `Alt+Y` | Interactive 模式：Accept 当前 Hunk（把改动纳入基线，不改磁盘） |
| `Alt+N` | Reject 当前 Hunk（还原基线并写回磁盘；passive 模式下需先打开 Diff 视图） |
| `Alt+]` / `Alt+[` | 下一个 / 上一个 Hunk（循环）；在编辑器中会滚动到对应位置 |
| `Alt+Shift+Y` / `Alt+Shift+N` | 整文件 Accept / Reject 全部待审 Hunk |
| `Alt+D` | 为当前文件打开专用 Diff 视图 |
| `Alt+V` | 专用 Diff 视图在 Unified / Side-by-Side 之间切换 |
| `Alt+Shift+R` | 将当前文件的审查基线重置为 Git HEAD |
| `Esc` | 关闭当前专用 Diff 视图 |

交互细节补充：

- 冲突横幅 `[Reload] [Diff] [Keep Mine]`、内联操作条与 Diff 视图标题栏按钮均可鼠标点击。
- `passive` 模式：无本地未保存修改时静默热重载（保留光标与滚动位）；本地有未保存编辑时弹冲突横幅，Reload 拉取磁盘内容、Diff 打开对比、Keep Mine 保留本地编辑并清除横幅。
- `interactive` 模式：外部改动自动挂起 Hunk，在编辑器中插入红底删除线虚拟旧行与绿底新增块；右侧 Dock 标签与状态栏显示 `● / ◆ / ○` CLI 状态灯，状态栏同时显示 `Review: <模式> · N hunk(s)`。
- 自己的保存（`Ctrl+S`）会同步为新基线，不产生待审 Hunk；关闭文件最后一个标签时会清理该文件的审查状态。

### AI CLI PTY

- 焦点在 AI Dock 时，除以下 **Escape Hatches** 外所有按键均编码透传给子进程：
  - 固定：`Alt+Left/Right/Up/Down`、`Alt+1/2/3`、`Alt+T`、``Ctrl+` ``、``Ctrl+Shift+` ``（新建终端预设）、`Ctrl+Shift+B`、`Ctrl+Shift+M`、`Ctrl+J`、`F1`、`Ctrl+Shift+P`
  - 配置：`terminal.escape_hatches`（默认包含 `F1`、`Ctrl+Shift+P` 等，与固定列表合并）
- `Ctrl+C`、`Ctrl+D`、`Ctrl+Z`、`Esc`、`Tab`、`Shift+Tab`、`Shift+Enter` 等均直接发送给子进程；不会误触编辑器撤销、复制或退出。
- 例外：`Ctrl+V`（或 `Ctrl+Shift+V`）读取系统剪贴板并以 Bracketed Paste 注入当前 PTY；非 Alternate Screen 下 `Shift+PageUp/PageDown/End` 用于本地滚动回滚历史。
- 子进程启用 Kitty 键盘协议后，`Shift+Enter`、`Ctrl+Shift+<key>` 等以 CSI-u 编码透传。
- 子进程启用鼠标上报时，滚轮/点击/拖拽会转发给子进程（支持 SGR `?1006` 与传统 X10 编码）；按住 `Shift` 可用滚轮本地滚动历史。未启用鼠标上报时滚轮直接滚动本地回滚缓冲。
- 点击终端标签切换，点击 `+` 打开预设选择浮层；标签上的 `×` 或鼠标中键关闭终端标签并回收进程树。
- 子进程退出后保留输出并显示退出提示，可通过标签 `×` / 中键关闭。

### SSH / OSC 52 剪贴板

- 本地会话优先使用系统原生剪贴板（`arboard`）。
- 处于 SSH 会话（存在 `SSH_CONNECTION` / `SSH_TTY` 且无 `DISPLAY` / `WAYLAND_DISPLAY`）时跳过原生剪贴板，直接发送 OSC 52 序列给宿主机终端；非 SSH 会话但原生剪贴板失败时也会回退到 OSC 52。
- base64 编码后的载荷超过 `terminal.osc52_max_bytes`（0 表示禁用）时不发送并弹出 Warn Toast 提示；OSC 52 序列在 Ratatui 帧刷新后写出，不会弄脏界面。
- 子进程在 PTY 中输出的 OSC 52 默认只更新内部缓存，不会静默覆盖宿主剪贴板；需要时可在配置中设置 `terminal.allow_pty_clipboard = true`（原始文本与编码后载荷均受 `terminal.osc52_max_bytes` 限制）。

## Workspace 结构

```text
crates/
  app/      # 二进制入口、Tokio 事件循环、焦点路由、键位编码、剪贴板（arboard + OSC 52）、Panic 恢复
  core/     # Rope 文本缓冲、选区/撤销栈、Document、懒加载文件树、Action/Event
  ui/       # 布局引擎、可拖拽分隔线、主题、Nerd 图标、渲染与命中测试、浮层/Toast
  term/     # portable-pty 会话、alacritty_terminal 网格、Job Object、ConPTY 适配
  config/   # config.toml、languages.toml 与 themes/*.toml 加载、校验，以及 keybindings.toml / workspace.toml 配置模型基础
  review/   # 文件监听防抖、BaselineStore、similar Hunk Diff、Git 状态、Source Control 暂存/提交与双模审查引擎
  syntax/   # Tree-sitter 增量高亮（8 种语言 grammar、可见区查询、后台大文件解析）
  search/   # ignore + nucleo-matcher 模糊文件索引、grep-regex/searcher 并发全局搜索与取消
  lsp/      # JSON-RPC Content-Length 异步客户端、UTF-16/URI 转换、根探测懒启动、mock transport
  plugin/   # mlua Lua 5.4 宿主、ide.* API、插件信任/热重载、指令与时间预算护栏
  extension/ # 捆绑扩展契约：extension.toml manifest 解析校验与 ExtensionRegistry 语言合并
extensions/
  cpp/      # kurode-ext-cpp：C/C++ 语言贡献（clangd、root markers、language_ids）
  cmake/    # kurode-ext-cmake：CMake 工程/任务插件（当前仅 manifest 与激活声明）
examples/
  plugins/send_diagnostics_to_ai.lua  # 将当前文件 LSP 诊断发送到活跃 AI CLI 的示例插件
.cargo/
  config.toml                          # Linux MUSL 目标使用 musl-gcc 链接器
.github/
  workflows/ci.yml                     # Windows / macOS / Linux 测试、Linux MUSL 静态构建与 tag 发布
crates/app/examples/benchmark.rs       # 可复现的 release 冷启动 / RSS / 空闲 CPU 基准
```

## 开发与验证

### 跨平台构建

- **Windows MSVC**：安装 Rust stable 与 Visual Studio Build Tools（MSVC C++ 工具链）；`cargo build --release` 直接使用 MSVC 链接器。
- **Linux / macOS**：安装 C 编译器（`gcc`/`clang` 或 Xcode Command Line Tools）；`cargo build --release` 使用系统链接器。
- **Linux MUSL 静态构建**：在 Linux 主机或 CI 上安装 `musl-tools`、`pkg-config`、`build-essential`（Ubuntu/Debian：`sudo apt-get install -y musl-tools pkg-config build-essential`）。当前 vendored-libgit2、Lua 5.4 与 tree-sitter grammar 的 C 源码均通过 `cc` 编译并遵循 `CC_<target>`，不依赖系统 libgit2；若后续依赖引入 CMake 构建脚本，再安装 `cmake` 并确保其使用 `musl-gcc`：

```bash
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=musl-gcc \
LIBZ_SYS_STATIC=1 \
cargo build --release --target x86_64-unknown-linux-musl

# 断言静态链接（应显示 statically linked / static-pie linked；grep 无输出表示无 PT_INTERP）
file target/x86_64-unknown-linux-musl/release/kurode
readelf -l target/x86_64-unknown-linux-musl/release/kurode | grep INTERP
./target/x86_64-unknown-linux-musl/release/kurode --version
```

> `.cargo/config.toml` 已为 `x86_64-unknown-linux-musl` 指定 `musl-gcc` 链接器；上面的环境变量显式覆盖 C 编译、链接器与 zlib 静态构建。

### 检查与测试

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Linux 交叉编译检查：需先安装 x86_64-unknown-linux-gnu target 及可用的
# x86_64-linux-gnu-gcc 交叉 C 工具链（用于编译 bundled libgit2）
cargo check --workspace --target x86_64-unknown-linux-gnu
```

### 性能基准

```bash
# 先构建 release 二进制与 benchmark 示例，再对真实二进制做 PTY 压测
cargo build --release --bin kurode --example benchmark
cargo run --release --example benchmark -- target/release/kurode[.exe] .
```

基准程序输出 `binary`、`workspace`、`cold_start_ms`（进程入口 → 首帧，二进制经 `KURODE_STARTUP_MARK` 自报）、`pty_wall_start_ms`（含 PTY 启动开销）、`rss_mb`、`idle_window_s`、`idle_cpu_percent` 与 `result=PASS`；阈值要求冷启动 < 30 ms、RSS < 40 MB、空闲 CPU ≤ 0.5%（约 0%），任一超限时以非零状态退出并打印原因。

测试包含真实 PTY/ConPTY 集成验证：

- `kurode` 二进制在 ConPTY 中启动 -> 校验三栏布局/文件树/Shell 标签 -> 发送 `Ctrl+Q` 退出 -> 校验恢复序列与 Alternate Screen 状态。
- 以文件参数启动，验证编辑器打开文件、状态栏行列/语言与正常退出。
- 使用临时目录中的假 CLI shim（Windows 生成 `kurode-fake-ai.cmd`，Unix 生成可执行 shell 脚本）加入 `PATH`，并通过临时 `config.toml` 的 `FakeAI` 预设（`args = ["--version"]`）启动 `kurode`，校验输出渲染与 Windows `.cmd` shim 包装；不依赖本机安装真实 Claude Code / Codex / OpenCode。
- Panic 子进程真实进入 Raw Mode + Alternate Screen 后触发 panic，验证全局 hook 输出恢复序列并打印 panic。
- Windows Job Object 测试：会话启动嵌套子进程，drop 会话后验证孙进程被回收。
- 应用层测试：文件树/编辑/保存/撤销重做/多标签/脏标签保护、真实 Shell PTY 焦点路由与 Ctrl+Z 透传、鼠标拖拽调宽与 resize 防抖、终端标签管理、预设回退、主题回退、浮层命中、剪贴板、滚轮滚动。
- M2 测试：`ActivityTracker` / BEL / OSC 9/99 状态机与真实 PTY 活跃-通知-就绪转换；`Ctrl+L` 选区/单行/文件/目录格式化与真实 PTY 无回车粘贴；`notify` 防抖过滤冒烟、`similar` 多 Hunk 行级 Diff 与 CRLF/Unicode 边界；三种基线策略；`passive` 静默热重载与光标/滚动保留、脏冲突横幅及 `[Reload] [Diff] [Keep Mine]` 按钮点击；`interactive` Accept/Reject 落盘、整文件接受/拒绝、上下 Hunk 跳转；专用 Diff 视图 Unified / Side-by-Side 切换与单块回滚；真实 `WorkspaceWatcher` 到应用的端到端事件链路。
- M3 测试：`kurode-syntax` 覆盖 8 种语言高亮、增量更新、可见行查询与 UTF-8 编辑边界、大文件延迟后台解析；`kurode-search` 覆盖 Quick Open 模糊排序/匹配高亮/`:line`、`.gitignore` 与忽略目录过滤、全局搜索分组与选项、结果上限、预取消与异步 worker；应用层覆盖命令面板筛选/执行与 AI 终端焦点唤出、Quick Open 异步扫描与跳行、全局搜索流式结果/切换/精确打开、查找替换导航与原子 Replace All Undo、分屏同步编辑/焦点/分隔线拖拽/关闭合并、双击选词/三击选行/拖拽边缘自动滚动、增量语法与后台解析、以及普通与行内审查视图的语法/查找高亮渲染。
- M4 测试：`kurode-config` 覆盖 `languages.toml` 可选加载、覆盖合并与校验；`kurode-lsp` 覆盖 JSON-RPC `Content-Length` 分帧（含逐字节流）、UTF-16 ↔ 字符列（CJK/Emoji/组合字符）、Windows/Unix `file://` URI（盘符大小写、`%20`/`%3A`/非 ASCII、UNC、`\\?\` 剥离），并通过内存双工 mock LSP 端到端验证 `initialize` / `didOpen` / `didChange` / `didSave` / `didClose` / `publishDiagnostics` / `definition` / `hover` / `shutdown` / `exit`、按 root 复用与子目录 root 探测、Python fallback 与缺失二进制 offline 状态；`kurode-plugin` 覆盖全局/工作区扫描、信任拦截、命令注册（两种签名）、事件钩子、`ide.buffer.diagnostics()` + `ide.pty.send(..., false)` 效果收集、热重载、加载/回调死循环的时间与指令预算中止；`kurode-ui` 覆盖诊断槽图标、行尾摘要优先级、状态栏计数与 LSP 状态、Hover 浮层、Problems 面板命中区与布局；应用层覆盖 mock LSP 诊断/Problems 键盘与点击跳转（含 Emoji 后 UTF-16 列转换）、`Ctrl+K Ctrl+I` Hover 与自动关闭、`F12`/`Ctrl+左键` 跨文件定义与 `Alt+-`/`Alt+=` 历史栈、缺失二进制仅状态栏提示、分屏/外部同步 `didChange`/`didSave`/`didClose` 与 `shutdown`/`exit`、示例插件 `send_diagnostics_to_ai.lua` 端到端发送到真实 Shell PTY、`Plugins: Trust Workspace Plugins`、`Plugins: Reload All` 与 `on_open` / `on_save` 钩子。
- M5 测试：`kurode-lsp` 覆盖补全结果/`textEdit`/snippet 占位符剥离、签名提示（含 UTF-16 参数偏移与过滤后 active 索引映射）、`prepareRename`、`WorkspaceEdit`（`changes` 与 `documentChanges` 合并排序及版本解析）、Code Action 解析，mock LSP 端到端 `completion` / `signatureHelp` / `rename` / `codeAction` 请求与事件、请求超时与 `$/cancelRequest`、重启后旧 `Offline` 事件代际隔离；`kurode-ui` 覆盖补全浮层过滤/kind 图标/命中、签名浮层 active 参数高亮与硬件光标保留、重命名输入框、Code Action 列表与光标隐藏规则、宽字符续格样式、模态浮层隐藏后台光标、小终端浮层不重叠；`kurode-plugin` 覆盖 `pcall`/协程无法吞掉预算错误、Lua 内存上限、未知 `ide.on` 事件报错；`kurode-config` 覆盖按文件降级与 `fallbacks` 保留；`kurode-syntax` 覆盖过期后台解析拒绝与重试；`kurode-term` 覆盖快照缓存复用/失效与 OSC 9/99 去重；应用层覆盖补全模糊过滤与 `textEdit`/`insertText` 采纳、`.` / `::` / `(` / `,` 自动触发、签名参数跟踪、跨文件重命名（单步 Undo、分屏同步、CRLF 写回、越界路径/过期版本拒绝）、Code Action 键盘与点击应用、M5 命令面板注册与 AI Dock 透传、OSC 52 应用层排队/帧后写出与 SSH 探测、分屏 Undo 保留、关闭非活动终端、LSP 浮层跨焦点路由、Diff View 随标签关闭、粘贴模态优先级、查找缓存失效、AltGr 输入、旧式 X10 鼠标编码、浮层内部点击、`auto_reload_clean_buffers`、异步文件树刷新、布局偏好持久化；新增 Output 日志（LSP 状态/错误记录、滚动、聚焦、`Ctrl+K` 清空）、底部 Terminal（独立会话尺寸/焦点/输入与粘贴隔离）、Source Control 面板（Activity Bar 切换、分组/暂存/取消暂存/提交/刷新、分支/干净态/无仓库提示）与 Git Diff（HEAD↔Index、Index↔Working Tree、Unified/Split、Open/Close、隐藏 Review Accept/Reject）测试；新增 UI 回归测试覆盖 140/80/60/40 列状态栏无重叠与焦点/终端进度胶囊、底部面板焦点样式、主题对比度约束、Git Diff 增删统计与 Stage/Unstage（点击与 `s`）交互；新增扩展层测试覆盖 manifest 解析/冲突校验、捆绑插件注册与三层语言配置合并/覆盖、`language_ids` 映射、`.h` 兄弟源文件判定与语法语言联动、LSP declaration/implementation/typeDefinition 及 capabilities、文档/工作区符号与引用选择器、选区/整文件格式化与过期结果丢弃；release benchmark 可复现验证冷启动/RSS/空闲 CPU。

> 本机运行验证环境为 Windows 11 + ConPTY；Linux MUSL 静态构建由 `.github/workflows/ci.yml` 的 `linux-musl` job 使用 `musl-tools` + `musl-gcc`（并设置 `LIBZ_SYS_STATIC=1`）覆盖，构建后通过 `file` / `readelf` 断言静态链接并运行 `--version`（当前 Windows 开发机未安装 musl 交叉工具链，未能本地执行）。M2 新增的 `git2` 依赖启用 `vendored-libgit2`，通过 `cc` 编译 bundled libgit2（不使用系统 libgit2 或 CMake）；本机未安装 `x86_64-linux-gnu-gcc` 时 `cargo check --target x86_64-unknown-linux-gnu` 会在 `libgit2-sys` 的 C 编译阶段报错。

## License

MIT，见 [LICENSE](LICENSE)。
