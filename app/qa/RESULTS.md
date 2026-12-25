# Modu App 验证记录

日期：2026-09-22。机器：macOS 27 arm64，Rust 1.98.1。
Harness 基线：`5f042a029`。App：新增独立 workspace，源文件清单及 SHA-256
见同目录 `SHA256SUMS`；本轮未提交 App 源码或推送远端。

## 已执行

| 检查 | 结果 |
|---|---|
| `cargo fmt --all --check` | 通过 |
| `cargo test --locked --no-default-features` | 6 通过，0 失败、0 忽略 |
| `cargo clippy --locked --all-targets -- -D warnings` | 通过；上游 future-incompat 提示另列 |
| `cargo build --locked --release` | macOS arm64 通过，二进制约 18 MiB |
| Windows x64 `cargo check --no-default-features` | 通过，包含 Named Pipe 客户端 |
| Linux x64 `cargo check --no-default-features` | 通过，包含 Unix socket 客户端 |
| `scripts/package.py` | macOS `.app`，ad-hoc 签名成功 |
| 原生窗口明暗主题 | 已打开并检查两种主题，窗口标题栏同步 |
| 中文输入与发送 | 通过 AX 文本写入、按钮发送后，观察到中文消息及回复 |
| 真实 harness 链路 | GUI 与 IPC 探针均收到 `MODU_DESKTOP_OK · 中文协议联调成功` |
| 停止 / 长历史 | 自动冒烟完成停止及 20,000 次插入，剩余 256 条、40,448 bytes 正文 |

联调使用本地 HTTP 夹具 + 真实 `modu-server`，不是远程模型质量测试，也未调用外部
模型或运行模型生成的文件修改。`live-harness.png` 记录 GUI 收到真实服务转发的回复；
`light.png` / `dark.png` 为最终布局截图。

## 性能观察

最终 `scripts/measure.py`：退出码 0，首次渲染请求 147ms，59 次 RSS 采样，峰值
120.75 MiB。测试包含模拟输出、停止、深色切换与 20,000 条消息插入。结果见
`measurement.json`。此前未受控的首次冒烟记录为 740ms；两者不能当作严格冷/热
启动对照。仅测 UI 进程 RSS，未将 GPU 独立分配或 harness 计入，也不是首帧上屏
或 P95 输入/滚动延迟。空闲 CPU 曾观察到 0.1%，未做长期平均达标声明。

## 审查与修复

独立只读审查发现并修复：断线错误清空运行/审批状态；非致命操作错误错误终止
当前回合；创建会话失败未显示且无法重试。非致命错误有可运行回归测试，审查复核
未发现声明的同版本/同服务实例验证范围内的新阻断项。

## 未验证 / 未完成

- Windows/Linux 完整 GUI 原生编译、链接、运行、安装包与驱动兼容。
- Windows harness 服务端：现有 server 依赖 Unix socket，客户端适配不替代服务端移植。
- 中文 IME 候选窗、多显示器 DPI、Wayland/X11、完整无障碍、严格冷启动、帧耗时分位数。
- 断线无损恢复：当前服务无事件重放与实例标识；不能安全跨服务端重启复用 ID。
- 全量历史分页、Diff 操作、多 Agent 面板等产品能力详见 README。
- 上游 `block 0.1.6` 有 future-incompatibility 警告；本项目严格 Clippy 通过不表示
  上游依赖不存在未来兼容问题。

三平台 CI 模板仅存于 `ci/native.yml`，未启用、未推送、未声称远端验证成功。
