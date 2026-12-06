# TASKS-309: Sanitize Pi session JSONL output, harden session opens, and fix non-ASCII hex escapes in config.rs

Status: merged
Topic: rust

## Description

Address Medium review findings in src/tail.rs, src/cli/workflow.rs, and src/config.rs:

1. **Sanitize all rendered JSONL fields (src/tail.rs):** Route toolName, unknown role names, and toolCall name through terminal::plain before printing to prevent terminal escape injection (ADR-0008).
2. **Fail-closed session file opens and header validation (src/tail.rs, src/cli/workflow.rs):** Open Pi session files with safe_fs::open_regular_file(..., true) (O_NOFOLLOW | O_NONBLOCK) instead of File::open in tail_session_file and build_status_report, and call validate_header before polling in build_status_report.
3. **Prevent UTF-8 slice panic on malformed hex escapes (src/config.rs):** In parse_hex_escape, verify s.as_bytes()[..width].iter().all(u8::is_ascii_hexdigit) before slicing &s[..width] so non-ASCII sequences like \x followed by multibyte UTF-8 return an error instead of panicking.

Verify with bin/check-format, bin/vet, and bin/test, adding unit tests for escape injection, symlinked/FIFO session files, and non-ASCII hex escapes.

## Merged (2026-12-06T19:17:50Z)

Merged into `rust` at `e31d5030da3a268354260d552b8acbfd43bba386`.
