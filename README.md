# Modu AI Harness

[![CI](https://github.com/luojingfeng/Modu-AI-Harness/actions/workflows/ci.yml/badge.svg)](https://github.com/luojingfeng/Modu-AI-Harness/actions/workflows/ci.yml)
[![License: PolyForm Noncommercial 1.0.0](https://img.shields.io/badge/license-PolyForm--Noncommercial--1.0.0-orange.svg)](LICENSE)
[![Rust 1.98.1+](https://img.shields.io/badge/rust-1.98.1%2B-orange.svg)](Cargo.toml)

**English** | [简体中文](#简体中文) · [README.zh-CN.md](README.zh-CN.md)

Modu AI Harness is a Rust runtime for autonomous coding agents, built around
three goals: **low memory use, high concurrency, and low latency**. It drives
a tool-using agent against Anthropic- and OpenAI-compatible model endpoints
and ships a full-featured terminal UI, a multi-session client/server mode,
subagents, an independent goal-review loop, and a built-in MCP client.

**Modu AI Harness is the foundation harness of
[MODU AI · 墨斗智建](https://moduai.com.cn/)**, an AI platform for engineering
drawing quantity takeoff and quantity-price management. Main features: AI
drawing understanding and CAD quantity takeoff (MODU AI WEB, browser-based bid
takeoff), and planned BIM auto-modeling, construction-drawing budgeting,
settlement, quota pricing and cost estimation with autonomous computer
operation (MODU AI PRO). Published results and the 2026 roadmap are on the
[official website](https://moduai.com.cn/).

> Status: pre-1.0 (`0.5.x`), under active development. Internal crate APIs and
> the `modu-server` wire protocol may change between minor versions.

## Highlights

- **One binary or client/server.** `modu` starts a TUI with an in-process
  backend. For several sessions or clients sharing one host, run
  `modu-server serve` (owns credentials and tools) and connect one or more
  `modu-tui` clients over a Unix socket.
- **Model providers.** Anthropic Messages, OpenAI Chat Completions and OpenAI
  Responses (SSE or WebSocket, subscription login). Profiles live in
  `~/.modu/models.json`; `/pool` configures failover across API keys and
  models. Network-class failures are retried with exponential backoff.
- **Built-in tools.** `Read`, `ReadMany`, `Search`, `Glob`, `CodeIntel`,
  `Write`, `Edit` (with diffs and snapshots for `/undo`), `Bash`, `Process`
  (background shells, process-group cleanup), `WebSearch`, `WebFetch`
  (SSRF-protected), `Task` / `TaskControl` / `RunWorkflow` (subagents and task
  DAGs), `UpdatePlan`, `RunActions`, `Verify`, `ToolSearch`, `AskQuestion`,
  `Skill`, and MCP tools.
- **Permission layer.** File writes and commands are confined to the
  workspace and sandbox; anything out of bounds asks for approval (once,
  for the session, or deny), with `/yolo` as an explicit escape hatch.
- **Goal loop.** `/goal <objective>` runs execute → independent review rounds
  until the goal is met or stalled; `/research <question>` adds a sourced
  research method. See [docs/goal.md](docs/goal.md).
- **Subagents.** Typed definitions (built-in `general-purpose`, `Explore`,
  `Plan`, plus Markdown definitions), per-child model and effort, concurrent
  quota, background continuation, optional worktree isolation, persisted
  transcripts and hooks. See [docs/subagents.md](docs/subagents.md).
- **MCP client.** stdio, Streamable HTTP, and legacy HTTP+SSE transports;
  OAuth 2.1 with PKCE; tools, resources, prompts, roots, elicitation and
  sampling. Project MCP servers are off until enabled. See
  [docs/mcp.md](docs/mcp.md).
- **Context engineering.** Prompt-cache-friendly prefixes (stable tool table,
  deterministic system prompt, append-only deferred tools), automatic context
  compaction, and per-session usage/cache accounting.
- **Sessions.** Append-only session logs, resume, `/undo` file restore, and
  persisted subagent transcripts.
- **ACP server.** Implements the Agent Client Protocol so editors and external
  orchestrators can drive the agent.
- **Desktop app.** `app/` holds the native GPUI desktop client (`modu-app`),
  which connects to `modu-server` over a local socket and reuses the same model
  profiles, projects and permission settings. See [app/README.md](app/README.md).

## Benchmark

The **v0.1.0** benchmark published on the Modu website compares the harness
with other coding agents on startup time, release size, per-session memory and
100-concurrent-session memory. The 100-session values for **modu** and
**jcode** are measured; rows marked *estimated* are estimates. Startup time is
not model inference speed, and cache hit rate is not measured here.

| # | Agent | Stack | Startup (s) | Release size | Memory per session (MiB) | 100 concurrent |
|---:|---|---|---:|---:|---:|---:|
| 1 | **modu 0.1.0** | Rust | 0.011 | 3.87 MB | 5.97 | 0.59 GiB (measured) |
| 2 | jcode 0.84.0 | Rust | 0.038 | 144.0 MB | 32.3 | 3.14 GiB (measured) |
| 3 | goose 1.45.0 | Rust | 0.065 | 250.3 MB | 175.3 | 15.4 GiB (estimated) |
| 4 | codex 0.155.1 | Rust | 0.120 | 218.2 MB | 312.6 | 31.2 GiB (estimated) |
| 5 | grok 1.0.34 | Rust | 0.192 | 136.4 MB | 177.8 | 13.2 GiB (estimated) |
| 6 | claude 2.1.278 | Bun/JS | 0.345 | 207.6 MB | 327.1 | 23.8 GiB (estimated) |
| 7 | dsh 0.1.5-rc.2 | TypeScript | 0.482 | 288 MB | 187.6 | 13.7 GiB (estimated) |
| 8 | qwen 0.24.1 | TypeScript | 1.047 | 119.3 MB | 478.6 | 22.3 GiB (estimated) |
| 9 | opencode 1.18.31 | TS on Bun | 1.381 | 137.8 MB | 278.2 | 39.2 GiB (estimated) |
| 10 | pi 0.85.1 | TypeScript | 1.800 | 20.9 MB | 225.4 | 12.1 GiB (estimated) |
| — | cursor-agent | Native | not measurable | 168.7 MB | — | — |

See [docs/benchmark.md](docs/benchmark.md) for the caveats, the
relative-to-modu multiples and the original tables.

## Repository layout

| Path | Role |
|---|---|
| `crates/core` | Zero-I/O agent logic: history, compaction, cache accounting, permissions, goal/loop state machines, swarm, task graph, skills |
| `crates/protocol` | `Op` / `Event` message model and frame codec |
| `crates/provider` | Streaming HTTP clients and SSE/WebSocket parsers for Anthropic, OpenAI Chat and Responses protocols |
| `crates/tools` | Tool implementations, sandbox and permission checks, snapshots, diffing, process-tree management |
| `crates/cli` | Agent driver (`modu_cli`), model profiles, skills, hooks, MCP client, persistence, ACP server; ships the `modu` binary |
| `crates/server` | Session host over a Unix socket; ships the `modu-server` binary |
| `crates/tui` | Terminal UI (ratatui/crossterm); ships the `modu-tui` binary |
| `crates/xtask` | Memory benchmark probes (`mem-probe`, `mem-live`) |
| `app` | Native GPUI desktop client (`modu-app`), a separate Cargo workspace that reuses `modu-protocol` |

## Requirements

- Rust **1.98.1** or newer (edition 2024).
- macOS or Linux. Unix domain sockets and POSIX process control are required;
  Windows is not supported yet.
- Network access to an Anthropic- or OpenAI-compatible model endpoint.

## Quick start

Build the three binaries:

```sh
cargo build --release -p modu-cli -p modu-server -p modu-tui
# binaries: target/release/modu, target/release/modu-server, target/release/modu-tui
```

Point Modu at a model. The easiest way is the interactive form inside the
TUI (`/model setup`), which saves a profile to `~/.modu/models.json`. You can
also use environment variables:

```sh
export ANTHROPIC_BASE_URL=https://api.deepseek.com/anthropic   # or any compatible endpoint
export ANTHROPIC_API_KEY=your-api-key-here                                # MODU_API_KEY also works
export ANTHROPIC_MODEL=deepseek-flash                          # MODU_MODEL also works
```

The protocol is inferred from the base URL (a path containing `anthropic`
means the Anthropic Messages API, anything else OpenAI Chat Completions).
Set `MODU_PROTOCOL=anthropic|openai|responses` to choose explicitly.
Defaults can also be persisted in `~/.modu/config.toml` (keys map to
`MODU_*` environment variables).

Run the TUI:

```sh
./target/release/modu              # TUI with an in-process backend
./target/release/modu --repl       # line-oriented REPL
./target/release/modu --yolo       # approve every permission request for this run
./target/release/modu resume       # pick a saved conversation (`resume <id>` to resume one)
./target/release/modu --continue   # resume the latest saved conversation
```

Or run the split client/server mode, e.g. to share one host between several
terminals:

```sh
./target/release/modu-server serve            # owns credentials, tools and sessions
./target/release/modu-tui                     # multi-tab client over a Unix socket
```

`modu-server serve [socket] [--approvals=auto|ask] [--yolo]` — with
`--approvals=auto` (default), an approval request with no client attached is
auto-allowed and logged; `--approvals=ask` denies it instead.

### Desktop app

`app/` is a separate Cargo workspace so the desktop (GPUI) dependencies do not
enter the harness default build. Build `modu-server` from the repository root
first, then run the native client:

```sh
cd app
cargo run --release --locked -- --workspace /absolute/project
```

See [app/README.md](app/README.md) for packaging, platform status and
validation details.

## Configuration and project files

| What | Where |
|---|---|
| Model profiles | `~/.modu/models.json` (managed by `/model setup`) |
| Global defaults | `~/.modu/config.toml`, environment variables (`MODU_*`) |
| UI preferences | `~/.modu/ui.json` |
| Project instructions | `MODU.md`, walking up from the working directory (also reads `CLAUDE.md`); global `~/.modu/MODU.md` |
| Skills | `.modu/skills/<name>/SKILL.md`, `~/.modu/skills/…` (also reads `.claude/skills`, `.agents/skills`) |
| MCP servers | `~/.modu/mcp.json`, project `.mcp.json` (off until enabled in `/mcp`) |
| Subagent types | `~/.modu/agents/*.md`, `.modu/agents/*.md` (also reads `.claude/agents`) |
| Subagent hooks | `~/.modu/hooks.json` (user-level only) |
| Sessions and logs | `~/.modu/sessions/` |

## Common slash commands

| Command | Effect |
|---|---|
| `/model`, `/model setup` | Switch profiles or add/edit a profile (endpoint, protocol, model id, key) |
| `/effort [off\|low\|medium\|high\|xhigh\|max]` | Reasoning effort for the current model (`Shift+Tab` cycles) |
| `/goal <objective>` | Run execute → independent review rounds until done; `/goal resume`, `/goal restart`, `/goal discard` |
| `/research <question>` | Sourced research loop |
| `/agents`, `/subagent` | Inspect subagent types and limits |
| `/mcp` | MCP server status, enable/disable, log in, reconnect |
| `/undo` | Restore a file the agent changed |
| `/session` (`/resume`) | Pick a saved conversation |
| `/compact`, `/autocompact <tokens>` | Context compaction |
| `/transcript`, `/verbose`, `/collapse` | Transcript detail (`Ctrl+O` toggles) |
| `/yolo` | Toggle all permission approvals |
| `/pool`, `/pool setup` | Failover pools across API/model combinations |
| `/skills`, `/todo`, `/queue`, `/theme`, `/vim-mode`, `/help` | Skills, TODO strip, queued messages, theme, vim keys, help |

## Documentation

- [docs/benchmark.md](docs/benchmark.md) — v0.1.0 benchmark vs other coding agents *(中文: [docs/zh-CN/benchmark.md](docs/zh-CN/benchmark.md))*
- [docs/goal.md](docs/goal.md) — `/goal` and `/research` loops *(中文: [docs/zh-CN/goal.md](docs/zh-CN/goal.md))*
- [docs/mcp.md](docs/mcp.md) — MCP client configuration, transports, auth and capabilities *(中文: [docs/zh-CN/mcp.md](docs/zh-CN/mcp.md))*
- [docs/subagents.md](docs/subagents.md) — subagent quota, types, background mode, hooks *(中文: [docs/zh-CN/subagents.md](docs/zh-CN/subagents.md))*
- [app/README.md](app/README.md) — native GPUI desktop client: features, packaging and platform status
- [docs/designs/architecture-v0.1.md](docs/designs/architecture-v0.1.md) — architecture overview
- [docs/designs/tui-design.md](docs/designs/tui-design.md) — TUI design constraints

## Development

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --no-fail-fast
```

The desktop client is a separate workspace and has its own checks:

```sh
cd app
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

A few tests are intentionally `#[ignore]`d (for example rendering snapshot
dumps) and some sandbox tests only run on macOS.

## Contributing

Issues and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md)
and the [Code of Conduct](CODE_OF_CONDUCT.md). Please report security problems
privately as described in [SECURITY.md](SECURITY.md).

## License

**Free for non-commercial use** under the
[PolyForm Noncommercial License 1.0.0](LICENSE).

**Commercial use requires a commercial license** — prior written authorization
from the copyright holder. See [COMMERCIAL-LICENSE.md](COMMERCIAL-LICENSE.md).

By contributing, you agree that your contributions are licensed under the
PolyForm Noncommercial License 1.0.0, and you grant the maintainer a
perpetual, worldwide, royalty-free license to use, sublicense and distribute
your contributions, including under commercial terms.

---

# 简体中文

[English](#modu-ai-harness) | **简体中文** · [独立中文 README](README.zh-CN.md)

Modu AI Harness 是一个用 Rust 编写的自主编程代理运行时，围绕三个目标设计：
**低内存占用、高并发、低延迟**。它可驱动带工具的代理对接 Anthropic 与
OpenAI 兼容的模型端点，并提供功能完整的终端界面、多会话客户端/服务端
模式、子代理、独立审查的 `/goal` 循环，以及内置 MCP 客户端。

**Modu AI Harness 是 [MODU AI · 墨斗智建](https://moduai.com.cn/) 的底座 harness**。
墨斗智建是面向工程图纸算量与量价管理的 AI 平台：主要功能包括 CAD 图纸 AI 识图与工程量
计算（MODU AI WEB，浏览器即用的投标测算），以及规划中的 BIM 自动建模、施工图预算、
工程结算、定额计价、成本测算与电脑自主操作（MODU AI PRO）。已公布成果与 2026 年路线图
见官网。

> 状态：pre-1.0（`0.5.x`），仍在活跃开发。内部 crate API 与 `modu-server`
> 线协议可能在小版本间变化。

## 特性一览

- **单进程或客户端/服务端。** `modu` 直接启动带内置后端的 TUI；如需一台主机
  上多个会话、多个客户端共享，用 `modu-server serve` 持有凭据与工具，再连接一个
  或多个 `modu-tui`（Unix socket）。
- **模型协议。** 支持 Anthropic Messages、OpenAI Chat Completions 与 OpenAI
  Responses（SSE 或 WebSocket，支持订阅登录）。模型档案存在
  `~/.modu/models.json`，`/pool` 可配置跨 API 与模型组合的故障转移。网络类失败会
  指数退避自动重试。
- **内置工具。** `Read`、`ReadMany`、`Search`、`Glob`、`CodeIntel`、`Write`、
  `Edit`（带 diff 与快照，可 `/undo`）、`Bash`、`Process`（后台 shell、进程组
  清理）、`WebSearch`、`WebFetch`（SSRF 防护）、`Task` / `TaskControl` /
  `RunWorkflow`（子代理与任务 DAG）、`UpdatePlan`、`RunActions`、`Verify`、
  `ToolSearch`、`AskQuestion`、`Skill`，以及 MCP 工具。
- **权限层。** 文件写入与命令限制在工作区与沙箱内；越界操作会请求批准（仅一次、
  本会话允许或拒绝），`/yolo` 是显式的逃生口。
- **目标循环。** `/goal <目标>` 按“执行 → 独立审查”一轮轮推进，直到达成或停滞；
  `/research <问题>` 附加带来源引用的研究方法。见 [docs/zh-CN/goal.md](docs/zh-CN/goal.md)。
- **子代理。** 内置类型（`general-purpose`、`Explore`、`Plan`）与 Markdown 自定义
  定义，可指定子代理的模型与推理强度，支持并发名额、后台续跑、可选 worktree
  隔离、记录落盘与 hooks。见 [docs/zh-CN/subagents.md](docs/zh-CN/subagents.md)。
- **MCP 客户端。** stdio、Streamable HTTP 与旧版 HTTP+SSE 传输；OAuth 2.1 +
  PKCE；工具、资源、提示词、roots、elicitation 与 sampling。项目级 MCP 服务器
  默认关闭，需在 `/mcp` 手动启用。见 [docs/zh-CN/mcp.md](docs/zh-CN/mcp.md)。
- **上下文工程。** 面向提示缓存的稳定前缀（工具表稳定、系统提示确定、延迟加载
  工具只追加），自动上下文压缩，以及按会话统计用量与缓存命中。
- **会话。** 追加式会话日志、恢复会话、`/undo` 恢复文件、子代理过程落盘。
- **ACP 服务端。** 实现 Agent Client Protocol，可被编辑器或外部编排器驱动。
- **桌面客户端。** `app/` 提供 Rust + GPUI 原生桌面客户端（`modu-app`），通过本地套接字连接
  `modu-server`，复用同一套模型档案、项目与权限配置。见 [app/README.md](app/README.md)。

## 对比数据（Benchmark）

以下为墨斗智建官网公布的 **v0.1.0 基准**：Modu AI Harness 与其他编程代理在启动耗时、
发布体积、单会话内存与 100 并发内存上的对比。100 并发中 **modu** 与 **jcode**
为实测，标注“推算”的为估算值；启动耗时不代表模型推理速度，本基准未包含缓存命中率测试。

| # | Agent | 技术栈 | 启动（s） | 发布体积 | 单会话（MiB） | 100 并发 |
|---:|---|---|---:|---:|---:|---:|
| 1 | **modu 0.1.0** | Rust | 0.011 | 3.87 MB | 5.97 | 0.59 GiB（实测） |
| 2 | jcode 0.84.0 | Rust | 0.038 | 144.0 MB | 32.3 | 3.14 GiB（实测） |
| 3 | goose 1.45.0 | Rust | 0.065 | 250.3 MB | 175.3 | 15.4 GiB（推算） |
| 4 | codex 0.155.1 | Rust | 0.120 | 218.2 MB | 312.6 | 31.2 GiB（推算） |
| 5 | grok 1.0.34 | Rust | 0.192 | 136.4 MB | 177.8 | 13.2 GiB（推算） |
| 6 | claude 2.1.278 | Bun/JS | 0.345 | 207.6 MB | 327.1 | 23.8 GiB（推算） |
| 7 | dsh 0.1.5-rc.2 | TypeScript | 0.482 | 288 MB | 187.6 | 13.7 GiB（推算） |
| 8 | qwen 0.24.1 | TypeScript | 1.047 | 119.3 MB | 478.6 | 22.3 GiB（推算） |
| 9 | opencode 1.18.31 | TS on Bun | 1.381 | 137.8 MB | 278.2 | 39.2 GiB（推算） |
| 10 | pi 0.85.1 | TypeScript | 1.800 | 20.9 MB | 225.4 | 12.1 GiB（推算） |
| — | cursor-agent | 原生 | 无法测量 | 168.7 MB | — | — |

完整口径说明、相对 modu 的倍数表与原表图片见
[docs/zh-CN/benchmark.md](docs/zh-CN/benchmark.md)。

## 仓库结构

| 目录 | 职责 |
|---|---|
| `crates/core` | 零 I/O 的代理逻辑：历史、压缩、缓存计费、权限、goal/loop 状态机、swarm、任务图、技能 |
| `crates/protocol` | `Op` / `Event` 消息模型与帧编解码 |
| `crates/provider` | Anthropic、OpenAI Chat 与 Responses 协议的流式 HTTP 客户端与 SSE/WebSocket 解析 |
| `crates/tools` | 工具实现、沙箱与权限检查、快照、diff、进程树管理 |
| `crates/cli` | 代理驱动（`modu_cli`）、模型档案、技能、hooks、MCP 客户端、持久化、ACP 服务端；产出 `modu` 可执行文件 |
| `crates/server` | 基于 Unix socket 的会话宿主；产出 `modu-server` |
| `crates/tui` | 终端界面（ratatui/crossterm）；产出 `modu-tui` |
| `crates/xtask` | 内存基准探针（`mem-probe`、`mem-live`） |
| `app` | 原生 GPUI 桌面客户端（`modu-app`），独立 Cargo workspace，复用 `modu-protocol` |

## 环境要求

- Rust **1.98.1** 及以上（edition 2024）。
- macOS 或 Linux。依赖 Unix domain socket 与 POSIX 进程控制，暂不支持 Windows。
- 可访问 Anthropic 或 OpenAI 兼容模型端点的网络。

## 快速开始

构建三个可执行文件：

```sh
cargo build --release -p modu-cli -p modu-server -p modu-tui
# 产物：target/release/modu、target/release/modu-server、target/release/modu-tui
```

配置模型端点。最省事的是在 TUI 里执行 `/model setup`，它会把档案保存到
`~/.modu/models.json`；也可以直接用环境变量：

```sh
export ANTHROPIC_BASE_URL=https://api.deepseek.com/anthropic   # 或任意兼容端点
export ANTHROPIC_API_KEY=your-api-key-here                                # 也可用 MODU_API_KEY
export ANTHROPIC_MODEL=deepseek-flash                          # 也可用 MODU_MODEL
```

协议默认按 base URL 推断（路径含 `anthropic` 视为 Anthropic Messages，其余视为
OpenAI Chat Completions）；可用 `MODU_PROTOCOL=anthropic|openai|responses` 显式
指定。默认值也可写入 `~/.modu/config.toml`（键名对应 `MODU_*` 环境变量）。

启动 TUI：

```sh
./target/release/modu              # TUI（内置后端）
./target/release/modu --repl       # 行式 REPL
./target/release/modu --yolo       # 本次运行自动批准所有权限请求
./target/release/modu resume       # 选择并恢复一个已保存的会话（resume <id> 直接恢复）
./target/release/modu --continue   # 恢复最近一次会话
```

或使用客户端/服务端拆分模式（例如多个终端共享同一宿主）：

```sh
./target/release/modu-server serve            # 持有凭据、工具与会话
./target/release/modu-tui                     # 通过 Unix socket 连接的多标签客户端
```

`modu-server serve [socket] [--approvals=auto|ask] [--yolo]`：`--approvals=auto`
（默认）表示无人连接时自动放行本应请求批准的操作并记录日志；`--approvals=ask`
则改为拒绝并记录。

### 桌面客户端

`app/` 是独立的 Cargo workspace，桌面端（GPUI）依赖不会进入 harness 默认构建。
先在仓库根目录构建 `modu-server`，再运行原生客户端：

```sh
cd app
cargo run --release --locked -- --workspace /absolute/project
```

打包、平台状态与验证细节见 [app/README.md](app/README.md)。

## 配置与项目文件

| 内容 | 位置 |
|---|---|
| 模型档案 | `~/.modu/models.json`（由 `/model setup` 管理） |
| 全局默认值 | `~/.modu/config.toml`、环境变量（`MODU_*`） |
| 界面偏好 | `~/.modu/ui.json` |
| 项目指令 | 自工作目录向上查找 `MODU.md`（同时读取 `CLAUDE.md`）；全局 `~/.modu/MODU.md` |
| 技能 | `.modu/skills/<name>/SKILL.md`、`~/.modu/skills/…`（同时读取 `.claude/skills`、`.agents/skills`） |
| MCP 服务器 | `~/.modu/mcp.json`、项目 `.mcp.json`（默认关闭，需在 `/mcp` 启用） |
| 子代理类型 | `~/.modu/agents/*.md`、`.modu/agents/*.md`（同时读取 `.claude/agents`） |
| 子代理 hooks | `~/.modu/hooks.json`（仅读取用户级文件） |
| 会话与日志 | `~/.modu/sessions/` |

## 常用斜杠命令

| 命令 | 作用 |
|---|---|
| `/model`、`/model setup` | 切换模型档案，或新增/编辑档案（端点、协议、模型 id、密钥） |
| `/effort [off\|low\|medium\|high\|xhigh\|max]` | 设置当前模型的推理强度（`Shift+Tab` 循环切换） |
| `/goal <目标>` | 执行 → 独立审查循环直到达成；另有 `/goal resume`、`/goal restart`、`/goal discard` |
| `/research <问题>` | 带来源引用的研究循环 |
| `/agents`、`/subagent` | 查看子代理类型与名额限制 |
| `/mcp` | MCP 服务器状态、启用/关闭、登录、重连 |
| `/undo` | 恢复被代理修改过的文件 |
| `/session`（`/resume`） | 选择已保存的会话 |
| `/compact`、`/autocompact <tokens>` | 上下文压缩 |
| `/transcript`、`/verbose`、`/collapse` | 切换转录显示粒度（`Ctrl+O` 切换） |
| `/yolo` | 切换是否自动批准全部权限请求 |
| `/pool`、`/pool setup` | 配置跨 API/模型组合的故障转移池 |
| `/skills`、`/todo`、`/queue`、`/theme`、`/vim-mode`、`/help` | 技能、TODO 条、排队消息、主题、vim 键、帮助 |

## 文档

- [docs/zh-CN/benchmark.md](docs/zh-CN/benchmark.md) — v0.1.0 与其他编程代理的对比基准（英文：[docs/benchmark.md](docs/benchmark.md)）
- [docs/zh-CN/goal.md](docs/zh-CN/goal.md) — `/goal` 与 `/research` 循环（英文：[docs/goal.md](docs/goal.md)）
- [docs/zh-CN/mcp.md](docs/zh-CN/mcp.md) — MCP 客户端配置、传输、认证与能力（英文：[docs/mcp.md](docs/mcp.md)）
- [docs/zh-CN/subagents.md](docs/zh-CN/subagents.md) — 子代理名额、类型、后台模式、hooks（英文：[docs/subagents.md](docs/subagents.md)）
- [app/README.md](app/README.md) — 原生 GPUI 桌面客户端：功能、打包与平台状态
- [docs/designs/architecture-v0.1.md](docs/designs/architecture-v0.1.md) — 架构总览
- [docs/designs/tui-design.md](docs/designs/tui-design.md) — TUI 设计约束

## 开发

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --no-fail-fast
```

桌面客户端是独立 workspace，单独执行检查：

```sh
cd app
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

少数测试刻意标为 `#[ignore]`（例如渲染截图转储），部分沙箱测试仅在 macOS 运行。

## 参与贡献

欢迎提交 issue 与 pull request。请阅读 [CONTRIBUTING.md](CONTRIBUTING.md) 与
[行为准则](CODE_OF_CONDUCT.md)；安全问题请按 [SECURITY.md](SECURITY.md) 私下报告。

## 许可证

**非商业使用免费**：适用 [PolyForm Noncommercial License 1.0.0](LICENSE)。

**商业使用必须取得授权**：商业使用须获得版权持有人的事先书面授权（商业许可）。
详见 [COMMERCIAL-LICENSE.md](COMMERCIAL-LICENSE.md)。

提交贡献即表示你同意贡献按 PolyForm Noncommercial License 1.0.0 许可，并授予维护者
永久、全球、免费的许可，以使用、再许可和分发你的贡献（包括商业条款）。
