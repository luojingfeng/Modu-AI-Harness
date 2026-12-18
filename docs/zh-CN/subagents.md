# 子代理（Task / TaskControl / RunWorkflow）

模型用 `Task` 派子代理，用 `TaskControl` 管理它们（等待、取结果、追加消息、取消），用 `RunWorkflow` 一次派一张任务 DAG。本文说明 0.4.19 起的行为。

## 名额

| 场景 | 计法 |
|---|---|
| 交互会话（TUI、`modu-server` 会话、ACP、REPL） | 每个父代理**同时在跑**的子代理最多 N 个（`MODU_ROOT_SUBAGENTS`，默认 3，上限 32）；跑完的立即让出名额 |
| 生产 `modu-server job` 协议 | 不变：每个父代理**累计**最多派 N 个，跑完不退还 |

- 嵌套深度默认 2 层，`/subagent` 里可调。
- goal 的独立审查员是 harness 自己的助手，**不占** `Task` 名额，也不算正在跑的兄弟。
- 名额满时 `Task` 报错并提示：等一个跑完（`TaskControl wait_any`）、复用已完成的（`reuse_agent_id`），或自己做。`RunWorkflow` 遇到名额被后台子代理占满时会等名额空出来，不再直接失败。

## 子代理类型

`Task` 多了三个参数：

- `subagent_type`：类型名，默认 `general-purpose`。
- `model`：这个子代理用的模型——`/model` 里存过的档案名，或当前端点上的模型 id。
- `effort`：推理强度。

内置类型：

| 类型 | 说明 |
|---|---|
| `general-purpose` | 默认，工具与父代理相同 |
| `Explore` | 只读搜索：定位代码、给出路径和行号 |
| `Plan` | 只读架构师：给出分步实施计划、关键文件和取舍 |

### 定义文件

Markdown 加一段 YAML frontmatter（同时读取 `.claude/agents/*.md`）：

```markdown
---
name: code-reviewer
description: 审查一次改动里的正确性问题。改完代码后使用。
tools: Read, Grep, Glob, Bash
disallowedTools: mcp__github__delete_repo
model: fast          # /model 档案名、模型 id，或 inherit
effort: low
skills: rust-style
mcpServers: github
maxTurns: 40
readOnly: false
background: false
isolation: none      # 或 worktree
---
你是一个仔细的审查者……
```

- **查找顺序**（后面的覆盖前面的同名定义）：内置 → `~/.claude/agents` → `~/.modu/agents` → 项目 `.claude/agents` → 项目 `.modu/agents`。项目目录从工作目录一直往上找到 git 根。
- **工具名**：下列旧别名会自动换成 Modu 的工具名（`Grep`→`Search`，`LS`→`Glob`，`Agent`→`Task`，`TodoWrite`→`UpdatePlan`，`MultiEdit`→`Edit`）。`Bash(git:*)` 这类写法只取工具名。`mcp__server` 表示放行这个服务器的全部工具。`ToolSearch` 始终保留。
- **model**：
  - 先按 `/model` 里存过的档案名匹配，匹配上就用那个档案的端点和凭据；
  - `sonnet`、`opus`、`haiku` 这类别名，会映射到模型名里含这个词的已存档案；当前模型已经属于这一族就不换；都找不到时沿用父代理的模型，并在子代理的任务说明里注明原因；
  - 其他写法当作当前端点上的模型 id，并继续共用父代理的连接池。
- **正文**写进子代理任务说明的开头，作为常驻指令，而不是替换系统提示：系统提示是所有子代理共享的缓存前缀，按类型换会让每个类型都从冷缓存开始。
- **skills** 会预载到任务说明里；没装的 skill 会注明，不会报错。
- 只读类型（`Explore`、`Plan`、`readOnly: true`）始终只读，参数只能加限制，不能解除。
- `/agents` 列出所有类型和它们的来源，以及解析失败的文件和原因。

## 后台子代理

交互会话里，父代理的回合可以在后台子代理还在跑的时候结束：

1. 回合末尾显示 `[Background agents running: N · results arrive automatically when done]`，你可以继续聊别的。
2. 子代理跑完、会话空闲时，后端自己开一轮（`Event::AutoTurn`），把结果交给模型处理。转录里先出一行 `[Background agents finished · continuing]`，然后照常输出回复。
3. 如果这时你正在跑另一轮，结果在那一轮结束前交给模型，不另开一轮。

- 按 Esc 只停当前这一轮，之前交给后台的子代理继续跑。`/new`（重置）和恢复别的会话仍然会停掉全部子代理。
- job 协议、goal 回合、REPL 单次执行仍会等后台子代理全部跑完才交付；后台 shell 任务也一样。

## 在 TUI 里看和管

- **条带和 Ctrl+G 面板**：每个子代理一行，非默认类型会显示类型名，例如 `agent #1 · Explore  找解析器`。
- **单个子代理的全屏框**：在面板里选中后按回车打开。工具调用显示成卡片，Edit/Write 显示 diff，和主视图用同一套渲染。
- **停掉一个子代理**：在面板里按 `x`，或在全屏框里按 `x` / Ctrl+C。只停它和它派出的子代理，父代理会收到"已被用户取消，不要自行重启"。
- **审批框和提问框**会写明是哪个子代理在要，例如 `↳ from agent #2 · Explore  审计依赖`。

## 落盘与恢复

交互会话把每个子代理的记录存在 `<会话目录>/children/<id>/` 下：

- `meta.json`：类型、模型、成败、token 数、最新快照；
- `transcript.txt`：过程文本，最多 256 KB；
- `snap-*/`：最新的空闲对话快照。

`/resume` 恢复会话后：

- Ctrl+G 面板会重新列出这些子代理，全屏框里能看到当时的过程；
- 非 worktree 的子代理可以继续用 `reuse_agent_id` 或 `TaskControl followup` 复用，对话历史还在；
- worktree 子代理只显示、不能复用，因为它的检出句柄跨不过进程。

## Hooks

在 `~/.modu/hooks.json` 里配置。只读这一个用户级文件：项目里的文件不读，因为 hook 用你的权限执行任意命令，克隆下来的仓库不能给你加 hook。

```json
{
  "SubagentStart": [{ "matcher": "Explore|Plan", "command": "notify-send started" }],
  "SubagentStop":  [{ "matcher": "*", "command": "./check.sh", "timeout": 120 }]
}
```

嵌套写法（`{"hooks": {"SubagentStop": [{"matcher": "*", "hooks": [{"type": "command", "command": "…"}]}]}}`）也能读。

- 命令通过 stdin 收到一个 JSON：`hook_event_name`、`agent_id`、`agent_type`、`topic`、`cwd`；start 时还有 `prompt`，stop 时还有 `result` 和 `ok`。默认超时 60 秒。
- **SubagentStart**：
  - 退出码 0：stdout 里的内容追加到子代理的任务说明；
  - 退出码 2：不启动这个子代理，stderr 作为原因返回给父代理。
- **SubagentStop**：退出码 2，或 stdout 输出 `{"decision":"block","reason":"…"}` 时，子代理会带着这个原因继续干。同一个任务最多 3 次，防止 hook 把它卡死在循环里。
- 其他失败（别的退出码、超时、命令起不来）一律忽略：hook 坏了不能影响派子代理。

## 回执

`Task` 和 `TaskControl` 的回执新增 `rounds`、`tool_calls`、`tokens` 三个字段（原有的 `elapsed_ms` 保留）。

## 协议 10

| 新增 | 用途 |
|---|---|
| `Event::Subagent { update: SubagentUpdate }` | `Started / Text / ToolStarted / ToolFinished / Usage / Finished / Restored`，取代以前夹在文本流里的 `\u{1e}SA…` 和 `[subagent #N …]` 标记行 |
| `Op::CancelSubagent { agent }` | 停掉一个子代理 |
| `ApprovalNeeded.agent`、`QuestionPrompt.agent` | 写明发起者（`AgentTag`） |
| `Event::AutoTurn` | 后台子代理完成后由后端发起的一轮 |
| `Op::ListAgents` / `Event::AgentsListed` | `/agents` |

REPL、ACP 和 job 协议没有结构化事件，子代理进度仍以旧的文本标记行显示。
