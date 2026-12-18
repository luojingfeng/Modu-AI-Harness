# MCP (Model Context Protocol)

Since 0.4.16 Modu ships a built-in MCP client. It implements MCP specification
2025-06-18 and also works with 2025-03-26 and 2024-11-05 servers.

## Configuration

Two files in the standard `mcpServers` JSON shape:

| Scope | Location | Default |
|---|---|---|
| User | `~/.modu/mcp.json` | Enabled |
| Project | The nearest `.mcp.json` walking up from the working directory (not `$HOME`) | **Off**; enable it once in `/mcp` |

Project servers start disabled: `.mcp.json` ships with the repository and
contains commands to execute.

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

- When `type` is omitted: a `url` means `http`, otherwise `stdio`.
- `${VAR}` and `${VAR:-default}` expand in command / args / env / url /
  headers. A server whose variable is unset with no default reports an error
  instead of starting with an empty value.
- Enable state lives separately in `~/.modu/mcp-state.json`; the two files
  above are never rewritten.

## Transports

- **stdio**: the child runs in its own process group; closing sends SIGTERM to
  the whole group and SIGKILL after 2 seconds. `/mcp` shows the last lines of
  stderr.
- **Streamable HTTP**: JSON and SSE responses, `Mcp-Session-Id`,
  `MCP-Protocol-Version`, GET server-push streams, and DELETE on close;
  reconnects up to 3 times after a drop.
- **HTTP+SSE (legacy)**: `endpoint` event plus POST.

## Authentication

- Servers configured with an `Authorization` header use it directly.
- Other remote servers use OAuth 2.1 per the MCP authorization spec: 401 →
  protected-resource metadata (RFC 9728) → authorization-server metadata
  (RFC 8414 / OpenID) → dynamic client registration (RFC 7591) → browser PKCE
  login (`resource` parameter, RFC 8707) → loopback callback.
- Tokens: stored in the macOS Keychain (service name `modu-mcp-oauth`) on
  macOS, and in `~/.modu/mcp-auth.json` (mode 0600) on other systems; refreshed
  automatically before they expire.
- A server that needs login shows `△ needs login` in `/mcp`; select it →
  Authenticate.

## Capabilities

| Capability | Usage |
|---|---|
| Tools | Registered as `mcp__<server>__<tool>`. Each call needs approval by default (the approval box shows the arguments); "allow for this session" is optional; yolo mode lets them through |
| Resources | Servers that provide resources expose the `ListMcpResources` / `ReadMcpResource` tools |
| Prompts | `/mcp__<server>__<prompt> args…` in the slash menu; arguments fill in declared order, the last one takes the rest of the text |
| Server instructions | The instructions returned by `initialize` are appended to the system prompt |
| Roots | The current working directory is returned |
| Elicitation | Asked through the question box (choice / text questions); Esc cancels |
| Sampling | Needs approval each time (optionally for the session) and generates with the current model |
| List changes | `list_changed` notifications refresh tools / prompts automatically |
| Cancellation | `notifications/cancelled` is sent when a turn is interrupted |

Subagents share the parent session's MCP servers. Read-only subagents and the
production `job` protocol do not load MCP. `mcpServers` passed by an ACP client
in `session/new` are used only for that session.

## /mcp

- `/mcp`: server list (✔ connected · ✘ failed · △ needs login · ◌ connecting ·
  ○ disabled). Enter opens one server: enable / disable, reconnect, log in,
  clear login, view tools and prompts. The list refreshes live with connection
  state.
- `/mcp enable|disable|reconnect|auth|logout <server>`: run the action
  directly.

## Environment variables

- `MODU_MCP_STARTUP_TIMEOUT_SECS` (default 30): connect and initialize timeout.
- `MODU_MCP_TOOL_TIMEOUT_SECS` (default 600): per tool-call timeout.
