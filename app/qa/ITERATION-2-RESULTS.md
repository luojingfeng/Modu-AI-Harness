# 第二轮验收 · 2026-09-22

范围：混排边距、历史恢复、完整文本 Diff、推理强度、集中设置、自定义模型。

## 实现与验证

- GPUI 原生中文/行内代码混排：修复上下文 shaping 度量；480px 容器首行从 492.32593px 降至 478.43488px。vendor inline flow 8 项回归通过；探针已删除，细节见 `vendor/MODU-PATCHES.md`。
- App `cargo test --all-targets`：32 个库测试 + 4 个 GUI 模块测试通过；严格 Clippy 通过。包含真实临时 Git 仓库的 7 个 Diff 测试、分页裁剪/游标、只读恢复门控、自定义模型校验。
- protocol/server `cargo test -p modu-protocol -p modu-server --lib`：20 + 35 项通过。CLI 模型 15 项测试通过；默认 feature CLI check/Clippy 通过。
- 历史真实 provider：创建 → 分页 → 恢复续聊 → 专用 server 重启 → 再恢复并正确回忆测试标记，最终 6 turn。见 `history-probe.log`。Resume 创建续聊日志，不改写源日志。
- 推理 off/high 获服务端确认及档位映射；这证明协议生效，不推断模型内部隐藏推理。
- 原生窗口：历史 6 turn 恢复可见；真实 Git fixture 显示暂存/未暂存/重命名/删除/二进制状态，源码增删与双行号、全文展开、复制原始补丁已核对。
- 设置浅/深色、背景、字号生效并持久化；自定义模型表单原生可见，AX 密钥字段为 secure text field、值 redacted。没有在用户真实配置中创建假模型或覆盖密钥。
- 自定义模型保存由既有 SaveModel 服务端执行；临时 store 验证保存切换、0600 文件权限及空密钥保留。额外回归覆盖不同 origin/认证变更拒绝且磁盘、内存和 agent 不变。

## 安全审查修复

1. 保存成功只接受匹配会话/名称的回执；UseModel 与 SaveModel 串行。协议缺少请求 ID，遇到无法归属错误后禁用模型修改，提示重新打开 App，避免延迟回执误确认下一次保存。
2. 空密钥复用在服务端保存锁内再次校验真实 store 的 auth mode 和 URL origin，不能仅信任前端缓存。
3. 成功后替换密钥输入实体，清除 Undo；错误不回显后端潜在敏感内容。

## 截图

- `iteration2-model-list.png` / `iteration2-model-add.png`：最新四分类页签、模型列表与独立新增面板，原生点击确认页面切换；截图之后仅改善新模型密钥 placeholder 文案。
- `iteration2-models.png`：模型设置。
- `iteration2-appearance-light.png` / `iteration2-appearance-dark.png`：外观设置（加入模型分组前的同一外观组件）。
- `iteration2-diff.png`：真实仓库 Diff。

## 明确边界

历史页 64 个 raw turn / 1 MiB，超长单条显示裁剪提示；原日志保留。Diff 文本超过 8 MiB、100000 行、单行 32 KiB、15 秒会报错，二进制及 combined conflict 不伪装成文本补丁；本轮不做撤销与冲突编辑。

macOS 原生验证；Windows harness server 移植、Linux 完整 GUI 与三平台发行签名仍未完成。旧版 performance 测量不代表本轮最终包；`block 0.1.6` 上游 future-incompatibility 警告仍存在。

交付状态以 `ITERATION-2-SHA256SUMS` 指纹为准；未提交、推送或覆盖已有业务进程。
