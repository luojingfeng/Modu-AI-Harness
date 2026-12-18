# /goal and /research

`/goal <objective>` makes the agent work round after round until an independent
review judges the objective achieved. `/research <question>` runs the same loop
with a research method and a delivery rule: every key conclusion must cite its
source.

## Each round

1. **Execute**: the agent works with its tools until it stops on its own.
2. **Independent review** (default since 0.4.18): a separate read-only subagent
   starts with fresh context and receives only
   - the objective and the TODO list (an unfinished item counts as unfinished
     unless it really is unnecessary);
   - the tool calls that were executed and their **real output** (the latest
     40, with a length cap);
   - the executor's own summary, explicitly labelled "a claim, not evidence";
   - Read / ReadMany / Search / Glob, so it can open the deliverables and check
     them in person.

   It ends with one line:
   `GOAL_STATUS: complete | incomplete - … | blocked - … | failed - …`.
   The parser takes the **last** verdict line and ignores Markdown decoration
   such as bold, backticks and blockquotes. `MODU_GOAL_REVIEWER=inline`
   restores the old inline review (same history, no tool calls). The reviewer
   does not count against the `Task` subagent quota (since 0.4.19). If the
   subagent cannot be created (for example, audit evidence is unavailable), the
   loop falls back to the inline review automatically.
3. The transcript shows one verdict line: `⎿ Review: incomplete — what is
   missing`. When the verdict is incomplete, the next round's instruction
   carries the gaps the review named.

## When it stops

| Situation | Outcome | Checkpoint |
|---|---|---|
| The review says complete | Done | Removed |
| The review says blocked / failed | Stop and state why | Kept |
| `MODU_GOAL_STALL_ROUNDS` (default 3) consecutive rounds without progress: no file changed, no TODO item completed, and the review asks for the same thing again | Stop as blocked | Kept |
| The review gives no verdict 3 rounds in a row | Stop as blocked | Kept |
| The request fails (non-retryable error such as 400 / 401 / context overflow) | Error, with a hint that the goal can be resumed | Kept |
| `MODU_GOAL_MAX_ITERATIONS` / `MODU_GOAL_TIMEOUT_SECS` / `MODU_GOAL_ITERATION_TIMEOUT_SECS` / `MODU_GOAL_TIME_BUDGET_SECS` / `MODU_GOAL_TOKEN_BUDGET` | Stop | Kept |
| The user presses Esc twice | Cancelled | Kept |

By default there is **no round limit and no time limit**; the only gate that is
on by default is stall detection. Every stop reason is shown as a `⎿` notice
line in the default view.

`MODU_GOAL_TOKEN_BUDGET` counts uncached input + cache writes + output, and
excludes cache reads: every request re-reads the whole context, so counting
cache reads would make a few rounds look like millions of tokens.

## Checkpoints and commands

- One checkpoint per session, stored next to the session log
  (`<log>.goal.json`). `/resume` carries it over with the session: after the
  process is killed, restore the session first, then `/goal resume`.
- `/goal resume`: continue from the last progress (rounds and budget restart
  for this run).
- Entering the **same** objective as an unfinished goal counts as resuming, and
  the UI hints that `/goal restart` starts over.
- Entering a **different** objective reports that the old unfinished goal is
  replaced.
- `/goal restart <objective>`: discard the checkpoint and start from scratch.
- `/goal discard`: discard only the checkpoint.

## Replay

Prompts that a goal writes into history (each round's execution instruction,
the review instruction, the handoff when the context is rotated) carry internal
markers, so reconnecting or restoring a session does not show them as user
messages; the opening prompt is shown as the `/goal …` / `/research …` command
the user originally typed.
