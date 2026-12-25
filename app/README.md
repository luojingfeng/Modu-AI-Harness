# Modu App

Rust + GPUI 原生桌面客户端，复用现有 Modu harness。本轮默认真实连接，不再默认展示模拟回复。

## 启动

macOS 双击 `dist/Modu.app`。包内包含同源码版本 `modu-server`，打开后自动启动（已有服务可连接则复用），默认 `--approvals=ask`。默认端点为 `~/.modu/desktop/server-history-v1.sock`。上次退出留下的失效套接字会在确认无人监听后清理，再拉起包内服务；普通文件不会删除。关闭窗口不会停止独立服务或已运行的任务。

模型与密钥读取 harness 现有配置。设置页可新增或编辑自定义模型：名称、API 地址、模型 ID、协议、上下文窗口与认证。密钥遮罩显示且不会从服务端回读；同名覆盖须确认，保存成功后清除密钥编辑状态。按钮“保存并使用”会切换当前会话模型。未配置模型时显示错误，**不会回退到模拟模型**。首次使用请检查左侧项目，必要时“打开项目”。

```sh
cd app   # 仓库根目录下的 app/
cargo run --release --locked -- --workspace /absolute/project
# 连接自行启动的同版本服务，不自动启动/替换指定端点：
cargo run --release --locked -- --socket /absolute/modu.sock --workspace /absolute/project
```

仅开发验证时使用：
```sh
cargo run --release --locked -- --demo
cargo run --release --locked -- --render-qa --theme dark
cargo run --release --locked -- --smoke
```

`--render-qa` 是明确标注的 Markdown 样例，不代表真实执行。主题支持 `light|dark|system`。

## 界面与对话

- 232px 项目侧栏、限宽对话与输入区，详情默认收起；窄窗仍可切换/折叠侧栏。
- 系统原生字体、独立浅/深色语义灰阶，图标导航、鼠标悬停与键盘焦点反馈。
- 用户气泡，助手开放正文；标题、粗体、列表、引用、表格与可选择文本。
- Rust、Python、Bash、JavaScript、TypeScript、JSON 语法高亮；代码语言条与独立复制。
- 流式内容淡入、运行提示；设置可减少动态效果。计时器每秒检查活动状态，仅运行中的会话触发计时刷新。
- 底部状态栏显示本轮用时、开始/结束时间戳、token 用量、TODO 完成数与子 Agent 运行数；点击 TODO / Agents 展开详情。时间戳为本窗口收到事件的 UTC 时间，不代表服务端历史执行时间。
- TODO 接入服务端计划和 TUI 的计划输出；子 Agent 接入同源生命周期标记，显示任务、状态、用时和 token。断线或缺少结束事件显示“状态未知”，不推断成功；历史恢复暂不重建过去的子 Agent 时间线。
- 运行中的侧栏会话显示转圈标记（减少动效时显示静态标记）。会话关闭、历史列表移除和项目移除均需确认，不删除工作区文件；历史移除只隐藏 App 中的索引，保留 harness 原始日志。历史/项目支持撤销最近一次移除。
- 项目选择、独立会话草稿、模型选择、计划与文件快照清单、单次审批/拒绝、多选/单选问答。
- 输入区可选择推理强度；服务端确认实际档位。集中设置支持主题、背景配色、正文/代码字号、减少动效及默认推理强度。
- 设置分为「模型与服务 / 外观与阅读 / 推理与行为 / 连接与工作区」页签；模型页先列出配置，通过新增或编辑进入表单。
- 历史入口从服务端列出持久化会话，以新会话恢复上下文；64 个原始 turn 分页，单页最高 1 MiB。超长单条显式标注裁剪；原日志不改写。浏览旧页时禁止发送，回到最新后续聊。
- 详情的完整 Diff 显示工作区范围内暂存、未暂存和未跟踪文件，双行号、增删着色、展开全文及复制原始补丁。只读，不执行撤销；二进制明确提示。
- 会话正文缓存有界：16 个会话，每个256条/2MiB，单条64KiB尾部；虚拟列表支持回到最新。
- 默认 `⌘/Ctrl+Enter` 发送、Enter 换行；可在「设置 → 推理与行为 → 发送快捷键」改为 Enter 发送。Shift+Enter 始终换行，选择即时生效并自动保存；输入框提示与按钮提示同步更新。`⌘/Ctrl+B` 侧栏，`⌘/Ctrl+Shift+B` 详情，`⌘/Ctrl+N` 新会话。

## 安全与恢复边界

审批显示服务端理由与摘要；**服务端摘要可能截断参数，信息不足应拒绝并要求说明**。不会自动批准工具请求。

现协议没有实例 epoch/可靠重放。断线后旧会话保留为只读，**不会把旧数字 ID 重新用于新连接**；重连创建新会话，未发送草稿保留。断线不等于服务端任务已停止，请在原服务确认旧任务状态。可从历史入口另建恢复会话。

启动使用文件锁，持有者退出后自动释放，不会因为残留锁文件永远拒绝启动。已有服务可连接则复用，不杀已有服务。失效套接字会清理后重新拉起包内 `modu-server`。非套接字残留文件不会删除，并显示诊断。

## 构建与验证

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo build --release --locked
# 上级 harness 同源码先构建 cargo build --release -p modu-server
python3 scripts/package.py
python3 scripts/measure.py
```

`MODU_SERVER_BINARY` 可指定同版本 server 构建产物用于打包。macOS 包采用本地 ad-hoc 签名，未做公开签名、公证或发行。

Windows x64 交叉构建（在 macOS 上使用 mingw-w64）：
```sh
# 上级 harness（server / CLI / TUI）
cargo build --release --locked --target x86_64-pc-windows-gnu -p modu-server -p modu-cli -p modu-tui
# 桌面端（来自 modu app 目录）
cargo build --release --locked --target x86_64-pc-windows-gnu
python3 scripts/package-win.py   # NSIS 安装包 + portable zip，输出到 dist/windows/
```
Windows 端已包含 Named Pipe 服务端、自动拉起与进程清理；`vendor/gpui-pre-windows` 预置了 Shader 字节以支持无 Windows SDK 的交叉编译（见 `vendor/MODU-PATCHES.md`）。

真实 provider 验收（会消耗少量 token，创建临时测试项目；不改模型配置）：
```sh
cargo run --locked --no-default-features --example live_probe -- /path/to/test.sock
```
包含真实流式完成、Read 工具结果、越界 Write 审批拒绝及文件未变、流式中断。仅指向专用验收服务，不用于已有业务会话。

## 平台状态与未完成项

| 平台 | 状态 |
| --- | --- |
| macOS arm64 | 本轮原生窗口、真实模型、Release、本地打包已验证，见 QA |
| Windows x64 | 新增 Named Pipe 服务端与自动拉起；已交叉编译并在 Wine 下验证命名管道握手与 server 自动启动，Windows 真机 GUI/安装器仍待验收 |
| Linux | Unix IPC 路径存在；完整 GUI/X11/Wayland 与打包需原机验收 |

仍未完成 Diff 撤销/冲突合并视图、多 Agent 树、附件、拖动分栏、中文 IME 候选专项、完整读屏验收及三平台公开签名发布。Diff 超过 8 MiB、100000 行、单行 32 KiB 或 15 秒会明确报错，不冒充完整显示。仓库根 CI 的 `desktop app (macOS)` 任务运行本目录的 fmt、clippy 与测试；`ci/native.yml` 是尚未启用的三平台构建模板。

当前交付是 macOS 已验证版本和 Windows 交叉编译版本（未做 Microsoft 代码签名/公证）；Windows 版尚未在 Windows 真机完成 GUI 验收。`block 0.1.6` 上游 future-incompatibility 警告待依赖升级处理。

本轮证据：[ITERATION-2-RESULTS.md](qa/ITERATION-2-RESULTS.md)。`qa/PRODUCT-RESULTS.md` 和 `qa/RESULTS.md` 是此前阶段记录，不代表当前全部行为。
