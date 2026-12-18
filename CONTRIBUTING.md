# Contributing to Modu AI Harness

Thanks for your interest in improving Modu! This guide covers the development
loop and what we expect from contributions.

## Development setup

- Rust **1.98.1** or newer (install via [rustup](https://rustup.rs)).
- macOS or Linux.
- Build and test:

```sh
cargo build
cargo test --workspace --no-fail-fast
```

Some tests are `#[ignore]`d on purpose (rendering snapshot dumps) and some
sandbox tests only run on macOS.

## Before opening a pull request

Run the same checks as CI:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --no-fail-fast
```

Keep changes focused:

- One logical change per pull request; avoid unrelated refactors.
- Add or update tests for behaviour changes.
- Update the docs under `docs/` (and `docs/zh-CN/` when a user-facing guide
  changes) when behaviour or configuration changes.
- Use clear commit messages; imperative subject lines are preferred.

## Reporting bugs and requesting features

Use the GitHub issue templates. For a bug report, include:

- your operating system and Rust version (`rustc --version`);
- the Modu version (shown in the TUI / `modu --help` output);
- model protocol in use (Anthropic, OpenAI Chat, Responses) — **never paste
  API keys**;
- steps to reproduce, expected and actual behaviour;
- relevant logs or transcript excerpts with secrets removed.

For security vulnerabilities, do **not** open a public issue — follow
[SECURITY.md](SECURITY.md).

## Pull request process

1. Fork the repository and create a branch from `main`.
2. Make your change with tests and docs.
3. Ensure CI is green on your pull request.
4. A maintainer will review; please respond to feedback in a timely manner.

## License

By contributing, you agree that your contributions are licensed under the
[PolyForm Noncommercial License 1.0.0](LICENSE), that you have the right to
submit them, and that you grant the maintainer a perpetual, worldwide,
royalty-free license to use, sublicense and distribute your contributions,
including under commercial terms. See
[COMMERCIAL-LICENSE.md](COMMERCIAL-LICENSE.md).

## Code of conduct

All participation is governed by our [Code of Conduct](CODE_OF_CONDUCT.md).
