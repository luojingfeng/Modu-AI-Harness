# Modu native text patch

Base: `gpui-base 0.6.6` from crates.io, Apache-2.0 (license retained).
Local dependency override is limited to this crate. Do not edit the Cargo
registry cache: clean installs must receive the same implementation.

## InlineFlow mixed-font wrapping

`src/text/node.rs::Paragraph::should_render_inline_flow` routes paragraphs
containing inline code to `InlineFlow`. Unlike ordinary `Inline`, that flow
previously measured ordinary spans with `LineWrapper` body-font character
advances, while painting used `text_runs` including bold and platform font
fallback. Only spans with a changed font family were measured by shaping.
Thus a line could fit during wrapping but overflow when painted. Changing
container width, padding, or body font size did not fix that disagreement.

`src/text/inline_flow.rs::push_text_wrap_fragments` now shapes all segments
using the same highlights, font family, weight, size scale and code padding
as painting. Each font-size segment is shaped **once with its full context**;
word/grapheme advances are differences of `LineLayout::x_for_index`, not sums
of independently shaped words. The latter still disagreed with native
CoreText contextual punctuation/kerning and overflowed the real window.
Unicode word boundaries remain preferred; oversized words use
grapheme boundaries. Inline-code background and selection remain native.
Native text-system shaping caches remain in use; no second Markdown parser,
per-frame history parsing, or extra dependency is introduced.

Regression tests:

- `bold_cjk_flow_uses_shaped_metrics_before_wrapping`: deterministic font
  fixture makes bold glyphs 50% wider, reproducing the under-measurement.
- `mixed_bold_code_and_unicode_flow_preserves_text_without_overflow`: four
  font sizes × four widths; checks bounded layout and lossless UTF-8 text.
- Existing `text::inline_flow::tests` retain code, images and object cases.

Validation on 2026-09-22:

- Controlled negative: restoring the upstream wrapping function makes the
  bold CJK regression fail, reporting 30px shaped width in a 25px constraint.
- All eight `text::inline_flow::tests` passed with the patch.
- Real macOS native GUI, deterministic `--qa-narrow` 760×650 window, 14px
  body text and 480px content constraint: independently shaped words yielded
  **492.32593px** first-row width. Full-context advances yield **478.43488px**,
  with next row 104.31908px, both inside the 480px constraint.
- Native inline-code allocation is 85.12635px = 81.12635px glyph advance +
  4px intended horizontal padding. Thus this was not repaired by hiding
  overflow or adding arbitrary padding.
- Diagnostic probes only matched the built-in fixture and emitted numeric
  layout data. They have been removed from the deliverable source.

Run from the desktop workspace:

```sh
cargo test --manifest-path vendor/gpui-base/Cargo.toml --lib text::inline_flow::tests --features test-support --target-dir target
```

The vendored manifest includes an empty `[workspace]` solely to isolate its
upstream tests from the enclosing harness workspace. Its lockfile belongs
to these standalone tests; application resolution uses the app lockfile.

## Upgrading

1. Check upstream for an equivalent mixed-font wrapping fix.
2. Compare this one production function plus the two regression tests.
3. Run tests above and desktop checks; visually verify 760px and 1280px
   windows in both themes, inline code/bold/CJK, and changed font sizes.
4. Remove the override only after both regression and visual checks pass.

This document describes the patch and test procedure, not an assertion that
every platform or test has passed; actual results belong in `qa/RESULTS.md`.

## gpui-pre-windows prebuilt shaders for cross-compilation

`gpui-pre-windows 0.3.6` (Apache-2.0, full crate retained under
`vendor/gpui-pre-windows`) compiles its HLSL shaders with `fxc.exe` in
`build.rs`, but gates that code on the host's `target_os`, so a macOS release
build never produces `OUT_DIR/shaders_bytes.rs` even when targeting Windows.
The vendored copy ships the 18 DXBC shader blobs compiled with Microsoft's
`d3dcompiler_47.dll` (`vs_4_1`/`ps_4_1`, `/O3`, same entry points/constants as
upstream) in `shaders_bytes.rs`; `build.rs` copies that file into `OUT_DIR`
for Windows targets. No shader source or renderer code was changed.
