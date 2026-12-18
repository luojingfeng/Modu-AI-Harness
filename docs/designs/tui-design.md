# Modu TUI design

> Date: 2026-09-18 | Direction: **lowest memory + intuitively friendly UX** (the two do not conflict; it depends on the trade-offs below)

## Design goals

| Metric | Target | Key property |
|------|------|----------|
| TUI process memory | **< 6 MB** (10 tabs) | Proportional to **visible tab count**, **independent of session total** |
| Input echo | < 16 ms | Local optimistic render, do not wait for a server round-trip |
| Streaming output | No dropped frames | Event-driven + same-frame coalescing |
| Long-history scroll | Smooth | Windowed materialization, do not materialize all history |
| Reading while output streams | Viewport does not move | The position is a **place in the buffer**, not an offset from the end |

**"Independent of session total" is the most important property**: with 100 running sessions, the TUI should not eat more memory than with 1 session.

## 1. Process model: thin client + single-process multi-tab

```
modu-server (the single source of truth for session state)
   ↑ IPC, subscription (independent subscription per tab)
TUI process (the only renderer, holds no session state)
   ├─ tab 1  ← visible, subscribed to the token stream
   ├─ tab 2  ← background, status events only
   └─ tab N
```

**Decision: the TUI process does not hold session state, only viewport state.**

Comparing three shapes:

| Shape | 10-session memory | Problem |
|------|------------|------|
| One terminal window per session (one process each) | ~100 MB+ | Renderer/runtime ×N, linear growth |
| One process per session + shared modu-server | ~60 MB | Still ×N |
| **Single TUI process, multi-tab** (chosen) | **< 6 MB** | Renderer, stylesheet, input state exist once |

Keep `modu-tui` for multi-display, but it is **not the default**.

## 2. Render pipeline (the core of saving memory)

### 2.1 Render on the TUI side; the server only sends data
If the server cached render results, a 100-session render cache would necessarily explode. The server only stores **raw messages**; the TUI only renders in the **visible region**. That is the dividing principle of the whole pipeline.

### 2.2 Windowed rendering + virtual scroll
Only materialize **visible lines ± one screen**.
- Fetch API: `get_window(session_id, line_range) -> message-block slice`
- Long messages (over one screen) default to folded "first 20 lines + ⋯ N more lines"; only the visible part is rendered when expanded
- Scroll position and expand state belong to **tab state** (~KB), not session state

### 2.3 Event-driven redraw + same-frame coalescing
- **No event, no redraw** (no idle 60 fps polling)
- Multiple token chunks arriving in the same frame window **merge into one redraw**, cap 60 fps
- ratatui double-buffer diff: only changed cells are written as terminal sequences (this is ratatui's strength; we benefit directly)

### 2.4 Two-phase rendering of streaming output
| Phase | Strategy |
|------|------|
| Stream in progress | Fast plaintext append, **no syntax highlight** |
| After a paragraph completes | Highlight the **visible region** once; discard when it leaves the viewport |

Highlighting while streaming is a common performance trap: every token re-highlights the whole stretch, exploding both CPU and allocations.

### 2.5 Do not introduce tree-sitter
tree-sitter per-language grammars resident hundreds of KB to several MB, in direct conflict with "extreme memory".
**Use instead**: lightweight keyword regex + diff colouring (diff colouring is a hard need; keyword highlight is nice-to-have).
If high-precision highlight is later needed, make it a **feature off by default**.

### 2.6 Background tabs do not receive the token stream
Background tabs only receive **status events** (running / complete / error / idle), not tokens. Windowed history is fetched only when switching back to that tab.
Two wins: save IPC bandwidth, and save memory.

## 3. Memory budget

| Component | Budget |
|------|------|
| Process base (light tokio runtime + ratatui + crossterm) | ~5 MB |
| Terminal double frame buffer (200×60 cells) | ~40 KB |
| Per tab, **viewport state** (scroll anchor + input draft + fold mode) | ~4 KB |
| Per tab, **line buffer** (cap 5000 rows × ~32 B metadata + text) | ~160 KB |
| Visible-region render line cache (±1 screen) | ~60 KB |
| Input-line editing state | ~2 KB |
| **Total (8 tabs)** | **< 6 MB** |

The two per-tab rows are deliberately separate. ~4 KB is the *viewport* budget and
stays flat; the line buffer is the one that scales, and it is bounded by the 5000-row
cap rather than by session length — a ten-hour session and a fresh one cost the same.

`Row` metadata is ~32 B (text + kind + owning turn) against 24 B for a bare `String`.
That is +40 KB per tab, +320 KB across 8 tabs, paid so that a line's **kind** is a
property of the buffer instead of a function of where the user has scrolled to — see
`crates/tui/src/transcript.rs` for what that fixed.

The visible-region render line cache was specified in v1 and **first actually built**
here: `ui::viewport_rows` lays out whole blocks — backwards from the newest when
following, **forwards from the anchor** when the reader has scrolled back — and returns
exactly `height` lines. Nothing accumulates across frames, so peak cost is one screen
plus one block's overflow, and the parked case never lays out anything above the
viewport: being parked at the top of a full buffer costs the same as being parked at
the bottom.

The scroll position is a **place** (`transcript::ScrollAnchor`: a source row plus a
display-row offset into its block), not a count of rows back from the end. An offset
from the end is renumbered by every row that arrives below it, so a reader parked
mid-reply used to drift upward on their own while the model kept writing; it also
cannot survive the line-buffer cap dropping old lines.

## 4. UX that cannot be sacrificed to save memory

1. **Zero-latency input**: keypresses render locally immediately (optimistic update), wait for the server to confirm asynchronously
2. **Streaming in real time**: refresh as tokens arrive (same-frame coalescing, not batching)
3. **Background tabs are not silent**: the tab bar uses status icons — `⏳` running / `✓` complete / `✗` error / `💤` idle
4. **Drafts are kept**: switching tabs does not drop uncommitted input
5. **Inline diff**: keep the inline-diff mode for every edit
6. **Large output auto-folds**, expandable by key
7. **Scroll position is remembered**: leave and come back, the viewport stays

## 5. Degradation path (one core, three frontends)

| Command | Shape | Memory | Scenario |
|------|------|------|------|
| **`modu`** | **TUI (default)** | < 6 MB | Daily interaction |
| `modu --repl` | Pure line-mode REPL | < 1 MB | Scripts, remote SSH |
| `modu --sessions` / `--continue` | List, or resume the last | Lowest | Picking up where you left off |
| `modu-server serve` + `modu-tui` | Session host + multi-tab client | < 6 MB | Several sessions at once |

`modu` picks its shape from the terminal: a TTY gets the TUI, a pipe or
`--repl` gets the REPL. That is why the plain name is the one to teach — the
shapes never needed separate commands, and the two-process pair exists only so
several clients can share one set of sessions.

Both frontends depend only on the `protocol` crate — that is the direct payoff of `core` having zero IO deps and `protocol` being its own crate.

## 6. Still open

1. Relayout strategy on terminal size change (SIGWINCH)
2. Mouse support: whether to capture by default (capturing mouse events steals the terminal's native select-copy)
3. Whether to support split screen (two sessions on one screen) — increases viewport-state complexity; suggest v0.2
