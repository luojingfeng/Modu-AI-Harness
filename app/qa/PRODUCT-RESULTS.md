# 2026-09-22 产品化改造验收

环境：macOS 27 arm64，Rust 1.98.1；harness 基线 `c6b7ec259`。
App 是未提交目录；最终源文件与产物哈希记录于 `PRODUCT-SHA256SUMS`。

## 实际服务与模型

使用原有 active DeepSeek / deepseek-flash 配置，没有改写模型配置或复制密钥。
`examples/live_probe.rs` 经桌面 transport 连接实际 `modu-server`，不是 mock provider。

1. 收到7个真实 Delta 与 TurnComplete，4048输入 / 8输出 tokens。
2. 模型调用 Read 读取临时项目随机标记，回复匹配；服务端 GetWindow 确认存在工具结果。
3. 请求写入专门创建的越界测试文件，收到 ApprovalNeeded；明确 Deny，文件原文保持不变。
4. 实际 provider 输出开始后发送 Interrupt，收到 Interrupted。

日志：`live-probe.log`（本地证据，git忽略）。测试仅拒绝审批，没有通过此探针验证“允许本次”的文件写入。

原生 GUI：默认启动包内同版本 server，端点 `~/.modu/desktop/server.sock`，权限0600。
真实窗口从中文任务输入发送，收到“Modu 真实服务连接成功”、Rust代码与Markdown表格，并恢复完成状态。
截图：`product-live-server.png`。代码复制按钮点击后，系统剪贴板核对为返回的完整 Rust 源码。

专用服务重启：终止本轮 `/tmp/modu-live-delivery-20260922.sock` 测试server；窗口明确断线并将旧会话只读归档。
启动同端点新server，点击重连，创建新会话发送请求，收到 `RECONNECTED_OK` 并完成。
截图：`product-disconnect.png` / `product-reconnect.png`。不是恢复旧会话或补齐离线历史。

## 界面验收

- 原生浅/深色、Markdown标题/列表/引用/表格/Rust高亮、代码复制实际观察。
- 232px侧栏，720px正文，744px输入区，右侧详情默认收起。
- “外观与连接”提供主题与减少动态效果；流式正文淡入与忙碌指示使用GPUI渲染。
- `product-dark.png` / `product-light.png` 为显式 `--render-qa` 样例，不伪装真实回复。
- 窄窗布局与文本换行作为独立回归检查，最终结果见本文件末尾补充。
- 中文Unicode赋值与显示已核验，不等同于候选窗/IME全流程测试。

## 构建、行为与性能

已执行：`cargo test --locked`（15个核心测试+3个渲染结构测试），`cargo clippy --locked --all-targets -- -D warnings`，Release构建。
测试覆盖UTF8缓存边界、会话隔离、断线归档、项目重试绑定、真实帧收发、启动锁竞争与未知端点保护。
Windows x64 MSVC、Linux x64 `cargo check --locked --no-default-features --target …` 均通过，仅证明核心可编译。

`python3 scripts/measure.py` 固定冒烟包含模拟发送/停止/主题/20,000样本输入：退出0，峰值119.14MiB，55次采样，首渲染请求135ms。
这是UI进程RSS，非首帧、非严格冷启动、非长期上限，不含独立server与单独GPU分配。
明细 `product-measurement.json`，对应最终14px正文版本。

### 窄窗复查

760×650窗口保留侧栏时，正文按480px测量，用户气泡扣除内边距；标题、中文段落、引用和表格可见，输入区保持固定。截图 `product-narrow.png`。
混合粗体/行内代码的一行仍比表格右边缘多约12px，但没有越出窗口；此细节尚未达到逐像素统一，不将结构测试等同于完整视觉回归。

## 审查修正

独立审查后修正：项目切换失败仍修改UI作用域；错误0重连漏归档；隐藏操作错误；窄窗失去侧栏入口；重试会话绑定到错误项目；自动重连绕过16会话上限。
并发启动新增独占锁与inode所有权检查。未修改业务项目文件，未自动批准工具请求。

## 必须保留的发布限制

Windows server尚未移植；Windows/Linux完整GUI未原机验收；没有公开签名、公证、安装器及远端CI通过记录。
历史恢复、完整Diff、Agent树、附件、拖动分栏、读屏/IME专项与长时间压力测试仍未完成。
协议缺少版本/实例握手及可靠重放，只连接同版本可信本地服务。server提供的审批摘要可能被截断。
上游 `block 0.1.6` future-incompatibility警告仍存在，自有代码严格Clippy通过。
因此本轮是macOS可运行改进交付，不是三平台正式发行完成声明。
