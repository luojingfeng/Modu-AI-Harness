# Branding and status iteration — 2026-09-22

Implemented Modu AI Harness display name, theme-aware transparent logo, black-gradient macOS app icon, local conversation/catalog removal, sidebar activity indicator, elapsed time and UTC receipt timestamps, TODO and subagent status panels.

Verification on macOS arm64:

- `cargo test --locked --lib`: 40 passed.
- `cargo clippy --locked --all-targets -- -D warnings`: passed.
- `cargo check --locked --bin modu-app` and `cargo build --release --locked`: passed.
- `python3 scripts/package.py` and `codesign --verify --deep --strict dist/Modu.app`: passed (ad-hoc signature).
- Alpha-channel comparison of light and dark PNG assets: zero differing pixels. Dark-theme asset uses user-approved RGB inversion; alpha is unchanged.
- Native packaged window inspected in both themes: correct title and logo, sidebar spinner, elapsed time, Agents panel with running/completed states. UI used the explicitly marked `--status-qa` fixture; this is not a live-provider end-to-end test.

Limits: removal paths covered by core regression tests, not a complete GUI deletion matrix. TODO panel interaction, historical agent replay, Windows/Linux native icon packaging and full platform QA remain unverified. Existing upstream `block 0.1.6` future-compatibility warning persists. Existing live user app is not closed or overwritten; new bundle delivered alongside it as `Modu AI Harness.app`.
