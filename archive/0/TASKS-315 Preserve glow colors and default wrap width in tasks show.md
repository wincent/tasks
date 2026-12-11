# TASKS-315: Preserve glow colors and default wrap width in tasks show

Status: merged
Topic: rust

## Description

Fix TTY glow invocation in cmd_show (src/cli/mod.rs:483-498) to match Go main's renderMarkdown behavior (internal/cli/render.go):

1. **Preserve colors:** Spawn glow with stdout and stderr inherited directly from the terminal (instead of run_captured, which pipes stdout so glow sees isatty(stdout) == 0 and strips ANSI colors), while still piping sanitized terminal::plain(&task.content) into glow's stdin.
2. **Preserve default wrap width:** Invoke plain `glow -` without passing `-w <terminal_columns>` so glow uses its own default/configured wrap width.
3. **Preserve failure diagnostics and fallback:** If glow is not on PATH, print sanitized Markdown directly; if glow runs and exits non-zero, emit a sanitized warning to stderr (`tasks: glow failed (...); showing raw Markdown`) and fall back to printing the sanitized Markdown (preserving cancellation behavior if interrupted).

Verify with bin/check-format, bin/vet, bin/test, and a test verifying glow receives stdin without -w and inherits stdout (or falls back cleanly when glow fails/is missing).

## Merged (2026-12-06T14:34:58Z)

Merged into `rust` at `5d78e0ff4fc2e7af4820651e0fa335f6da93d3a7`.
