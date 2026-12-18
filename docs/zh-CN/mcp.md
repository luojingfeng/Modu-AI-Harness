# MCP（Model Context Protocol）

Modu 0.4.16 起内置 MCP 客户端，支持 MCP 规范 2025-06-18（同时兼容 2025-03-26 与 2024-11-05 的服务器）。

## 配置

两个文件，均采用标准的 `mcpServers` JSON 格式：

| 范围 | 位置 | 默认 |
|---|---|---|
| 用户 | `~/.modu/mcp.json` | 启用 |
| 项目 | 从工作目录往上最近的 `.mcp.json`（不含 `$HOME`） | **关闭**，需在 `/mcp` 里手动启用一次 |

项目服务器默认关闭：`.mcp.json` 随仓库下发，里面写的是要执行的命令。

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "."],
      "env": { "LOG_LEVEL": "warn" }
    },
    "github": {
      "type": "http",
      "url": "https://mcp.example.com/github"
    },
    "internal": {
      "type": "http",
      "url": "https://mcp.example.com/mcp",
      "headers": { "Authorization": "Bearer ${INTERNAL_MCP_TOKEN}" }
    },
    "legacy": { "type": "sse", "url": "http://localhost:9000/sse" },
    "fixed-client": {
      "type": "http",
      "url": "https://mcp.example.org/mcp",
      "oauth": { "clientId": "abc", "scope": "read write", "callbackPort": 8765 }
    }
  }
}
```

- `type` 省略时：有 `url` 视为 `http`，否则 `stdio`。
- `${VAR}` 与 `${VAR:-默认值}` 在 command / args / env / url / headers 里展开；变量未设置且无默认值时该服务器报错，不会带着空值启动。
- 启用状态单独存在 `~/.modu/mcp-state.json`，不改动上面两个文件。

## 传输

- **stdio**：子进程独立进程组，关闭时整组 SIGTERM，2 秒后 SIGKILL；`/mcp` 里显示 stderr 最后几行。
- **Streamable HTTP**：JSON 与 SSE 两种响应、`Mcp-Session-Id`、`MCP-Protocol-Version`、GET 服务端推送流、结束时 DELETE 会话；断线自动重连 3 次。
- **HTTP+SSE（旧版）**：`endpoint` 事件 + POST。

## 认证

- 配置里写了 `Authorization` 头的服务器直接使用该头。
- 其余远程服务器按 MCP 授权规范走 OAuth 2.1：401 → 受保护资源元数据（RFC 9728）→ 授权服务器元数据（RFC 8414 / OpenID）→ 动态客户端注册（RFC 7591）→ 浏览器 PKCE 登录（`resource` 参数，RFC 8707）→ 本机回环端口回调。
- 令牌：macOS 存钥匙串（服务名 `modu-mcp-oauth`），其他系统存 `~/.modu/mcp-auth.json`（0600）；过期前自动刷新。
- 需要登录的服务器在 `/mcp` 里显示 `△ needs login`，选它 → Authenticate。

## 功能

| 能力 | 用法 |
|---|---|
| 工具 | 注册为 `mcp__<服务器>__<工具>`；默认每次调用需批准（批准框里显示参数），可选「本会话允许」，yolo 下直接放行 |
| 资源 | 有服务器提供资源时出现 `ListMcpResources` / `ReadMcpResource` 两个工具 |
| 提示词 | 斜杠菜单里的 `/mcp__<服务器>__<提示词> 参数…`，参数按声明顺序填，最后一个吃掉剩余文字 |
| 服务器说明 | `initialize` 返回的 instructions 附在系统提示后面 |
| Roots | 返回当前工作目录 |
| Elicitation | 用提问框询问（选择题 / 文本题），Esc 取消 |
| Sampling | 每次需批准（可选本会话允许），用当前模型生成 |
| 列表变化 | `list_changed` 通知后自动刷新工具 / 提示词 |
| 取消 | 回合被打断时向服务器发 `notifications/cancelled` |

子代理共用父会话的 MCP 服务器；只读子代理与生产 `job` 协议不加载 MCP。ACP 客户端在 `session/new` 里传的 `mcpServers` 只在该会话内使用。

## /mcp

- `/mcp`：服务器列表（✔ 已连接 · ✘ 失败 · △ 需要登录 · ◌ 连接中 · ○ 已关闭），回车进入单个服务器：启用 / 关闭、重连、登录、清除登录、查看工具与提示词。列表随连接状态实时刷新。
- `/mcp enable|disable|reconnect|auth|logout <服务器>`：直接执行。

## 环境变量

- `MODU_MCP_STARTUP_TIMEOUT_SECS`（默认 30）：连接与初始化超时。
- `MODU_MCP_TOOL_TIMEOUT_SECS`（默认 600）：单次工具调用超时。
