# Subagents (Task / TaskControl / RunWorkflow)

The model spawns subagents with `Task`, manages them with `TaskControl` (wait,
collect results, append messages, cancel), and dispatches a whole task DAG at
once with `RunWorkflow`. This page describes the behaviour since 0.4.19.

## Quota

| Setting | Counting |
|---|---|
| Interactive sessions (TUI, `modu-server` sessions, ACP, REPL) | Up to N subagents **running at the same time** per parent (`MODU_ROOT_SUBAGENTS`, default 3, max 32); a finished subagent frees its slot immediately |
| Production `modu-server job` protocol | Unchanged: up to N subagents **lifetime** per parent; finished slots are not returned |

- Nesting depth defaults to 2 levels and is adjustable in `/subagent`.
- The goal's independent reviewer is the harness's own helper: it does **not**
  take a `Task` slot and does not count as a running sibling.
- When no slot is free, `Task` fails with advice: wait for one to finish
  (`TaskControl wait_any`), reuse a finished one (`reuse_agent_id`), or do the
  work yourself. When background subagents hold every slot, `RunWorkflow`
  waits for a slot instead of failing immediately.

## Subagent types

`Task` has three extra parameters:

- `subagent_type`: the type name, default `general-purpose`.
- `model`: the model this subagent uses — a saved `/model` profile name, or a
  model id on the current endpoint.
- `effort`: reasoning effort.

Built-in types:

| Type | Description |
|---|---|
| `general-purpose` | Default; same tools as the parent |
| `Explore` | Read-only search: locate code and report paths and line numbers |
| `Plan` | Read-only architect: produce a step-by-step implementation plan, key files and trade-offs |

### Definition files

Markdown with a YAML frontmatter block. Files in `.claude/agents/*.md` are
also read:

```markdown
---
name: code-reviewer
description: Reviews a change for correctness problems. Use after editing code.
tools: Read, Grep, Glob, Bash
disallowedTools: mcp__github__delete_repo
model: fast          # /model profile name, model id, or inherit
effort: low
skills: rust-style
mcpServers: github
maxTurns: 40
readOnly: false
background: false
isolation: none      # or worktree
---
You are a careful reviewer…
```

- **Lookup order** (later entries override earlier ones with the same name):
  built-ins → `~/.claude/agents` → `~/.modu/agents` → project
  `.claude/agents` → project `.modu/agents`. Project directories are searched
  from the working directory up to the git root.
- **Tool names**: legacy alias names are translated to Modu's (`Grep`→`Search`,
  `LS`→`Glob`, `Agent`→`Task`, `TodoWrite`→`UpdatePlan`, `MultiEdit`→`Edit`).
  Forms such as `Bash(git:*)` keep only the tool name. `mcp__server` allows
  every tool of that server. `ToolSearch` is always kept.
- **model**:
  - first match against a saved `/model` profile name; a match uses that
    profile's endpoint and credentials;
  - aliases such as `sonnet`, `opus`, `haiku` map to a saved profile whose
    model name contains that word; if the current model already belongs to that
    family it is kept; if nothing matches, the parent's model is used and the
    reason is noted in the subagent's brief;
  - anything else is treated as a model id on the current endpoint and keeps
    sharing the parent's connection pool.
- The **body** goes at the top of the subagent's task brief as standing
  instructions; it does not replace the system prompt: the system prompt is a
  cache prefix shared by all subagents, and varying it per type would start
  every type from a cold cache.
- **skills** are preloaded into the brief; a skill that is not installed is
  noted without failing.
- Read-only types (`Explore`, `Plan`, `readOnly: true`) stay read-only; further
  parameters can only restrict, never lift that.
- `/agents` lists every type with its source, plus files that failed to parse
  and why.

## Background subagents

In interactive sessions a parent's turn can end while background subagents are
still running:

1. The end of the turn shows `[Background agents running: N · results arrive
   automatically when done]`; you can keep chatting about something else.
2. When a subagent finishes and the session is idle, the backend starts a turn
   by itself (`Event::AutoTurn`) and hands the result to the model. The
   transcript first shows `[Background agents finished · continuing]`, then the
   reply as usual.
3. If you are in the middle of another turn, the result is handed to the model
   before that turn ends instead of starting a new turn.

- Esc stops only the current turn; subagents already handed to the background
  keep running. `/new` (reset) and restoring another session still stop every
  subagent.
- The job protocol, goal turns and single-shot REPL runs still wait for all
  background subagents before delivering; the same holds for background shell
  tasks.

## Watching and managing them in the TUI

- **Strip and Ctrl+G panel**: one row per subagent; non-default types show the
  type name, e.g. `agent #1 · Explore  find the parser`.
- **Full-screen frame for one subagent**: select it in the panel and press
  Enter. Tool calls appear as cards; Edit/Write show diffs, with the same
  rendering as the main view.
- **Stop one subagent**: press `x` in the panel, or `x` / Ctrl+C in the
  full-screen frame. Only it and the subagents it spawned are stopped; the
  parent is told "cancelled by the user, do not restart on your own".
- **Approval and question boxes** name the asking subagent, e.g.
  `↳ from agent #2 · Explore  audit dependencies`.

## Persistence and restore

Interactive sessions store each subagent under `<session dir>/children/<id>/`:

- `meta.json`: type, model, success/failure, token counts, latest snapshot;
- `transcript.txt`: process text, at most 256 KB;
- `snap-*/`: the latest idle conversation snapshot.

After `/resume` restores a session:

- the Ctrl+G panel lists these subagents again, and the full-screen frame shows
  their process at the time;
- non-worktree subagents can be reused with `reuse_agent_id` or
  `TaskControl followup`; their conversation history is intact;
- worktree subagents are shown but cannot be reused, because their checkout
  handle cannot cross processes.

## Hooks

Configured in `~/.modu/hooks.json`. Only this user-level file is read; files
in a project are not, because hooks run arbitrary commands with your
permissions and a cloned repository must not be able to add hooks.

```json
{
  "SubagentStart": [{ "matcher": "Explore|Plan", "command": "notify-send started" }],
  "SubagentStop":  [{ "matcher": "*", "command": "./check.sh", "timeout": 120 }]
}
```

The nested hook shape
(`{"hooks": {"SubagentStop": [{"matcher": "*", "hooks": [{"type": "command", "command": "…"}]}]}}`)
is also accepted.

- The command receives a JSON object on stdin: `hook_event_name`, `agent_id`,
  `agent_type`, `topic`, `cwd`; plus `prompt` on start and `result` and `ok` on
  stop. Default timeout 60 seconds.
- **SubagentStart**:
  - exit code 0: stdout is appended to the subagent's task brief;
  - exit code 2: the subagent is not started; stderr is returned to the parent
    as the reason.
- **SubagentStop**: exit code 2, or `{"decision":"block","reason":"…"}` on
  stdout, makes the subagent continue with that reason. At most 3 times per
  task, so a hook cannot trap it in a loop.
- Any other failure (different exit code, timeout, command cannot start) is
  ignored: a broken hook must not break spawning subagents.

## Receipts

`Task` and `TaskControl` receipts gain `rounds`, `tool_calls` and `tokens`
fields (`elapsed_ms` is kept).

## Protocol 10

| Addition | Purpose |
|---|---|
| `Event::Subagent { update: SubagentUpdate }` | `Started / Text / ToolStarted / ToolFinished / Usage / Finished / Restored`, replacing the old `\u{1e}SA…` and `[subagent #N …]` marker lines embedded in text streams |
| `Op::CancelSubagent { agent }` | Stop one subagent |
| `ApprovalNeeded.agent`, `QuestionPrompt.agent` | Name the asking agent (`AgentTag`) |
| `Event::AutoTurn` | A turn started by the backend when a background subagent finishes |
| `Op::ListAgents` / `Event::AgentsListed` | `/agents` |

REPL, ACP and the job protocol have no structured events; subagent progress is
still shown with the legacy text marker lines.
