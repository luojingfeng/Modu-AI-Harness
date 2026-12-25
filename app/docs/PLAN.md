# Modu App / GPUI validation

Baseline: harness main `5f042a029`. Implementation isolated in
`feat/modu-app-20260922`; the app now lives in `app/` of this repository.

## Scope

Build a runnable Rust GPUI desktop validation application with a Codex-inspired
three-pane layout, light/dark/system themes, multi-line CJK input, virtualized
conversation, stoppable streaming demo, and an explicit live IPC mode reusing
`modu-protocol`. No credentials are copied into UI storage. Demo data is labelled.
macOS, Windows and Linux are equal target platforms; local execution evidence is
limited to platforms actually available. A Windows client transport does not
make the existing Unix-only harness server Windows-compatible.

## Deliverables

1. Independent Cargo workspace and pinned GPUI Kit dependency / lockfile.
2. Bounded conversation state, theme persistence, event/session routing, tests.
3. Native UI: project/conversation navigation, composer, details tabs, theme switch,
   clipboard, split-pane controls, realistic demo and bounded long-history load.
4. IPC adapter: Unix socket / Windows named pipe, bounded channels, visible errors,
   live send/stop/approval, no silent retry of mutating requests.
5. Build/run/packaging guidance and platform validation matrix; macOS release
   launch, screenshots, memory observations and available functional checks.

## Verification

- `cargo test --no-default-features`: state and actual framed IPC behavior.
- `cargo fmt --check`; `cargo clippy --all-targets -- -D warnings`.
- `cargo build --release --locked` on each native target environment.
- Native UI: theme, input, send/stop, long-history scroll, panel toggles.
- Record cold/warm launch distinction and UI/server memory separately.
- Never report unexecuted Windows/Linux builds or IME behavior as passing.

No changes to existing harness strategy, permissions or protocol discriminants.
History pagination, handshake upgrades, full Diff editing and server Windows
port are follow-on integration work if the existing boundary cannot support them.
