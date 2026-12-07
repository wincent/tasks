# TASKS-324: Fix tasks tail EPIPE hang, partial lines, UTF-8/malformed records, header TOCTOU, NO_COLOR, C1 stripping, and ActivityTracker phrasing

Status: merged
Topic: rust

## Description

Bring `src/tail.rs` and `cmd_tail` (`src/cli/mod.rs:1340-1405`) into full behavioral and output parity with Go (`internal/tail/*`, `internal/cli/command_tail.go`, `internal/cli/task_session.go`) while preserving Rust's intentional full ANSI/OSC stripping in `safe_text`.

## Scope & Required Changes

- **EPIPE infinite hang (`src/tail.rs:927-981`)**: Propagate `Write` and `flush` errors on `out` instead of discarding them with `let _ = ...`, and return `Ok(())` cleanly on `io::ErrorKind::BrokenPipe` so `tasks tail 1 | head -n 1` exits 0 immediately instead of hanging forever.
- **Partial JSONL line buffering (`src/tail.rs:914-923, 942, 968-980`)**: Buffer incomplete trailing bytes without `\n` in a `pending` buffer during both initial history scan and live follow, decoding a line only once `\n` is received (matching Go `internal/tail/follow.go:180-217`).
- **Per-line raw-byte UTF-8 handling & malformed diagnostics (`src/tail.rs:126, 904-980`)**: Read raw bytes via `read_until(b'\n', ...)` instead of `read_line` in both `tail_session_file` and `ActivityTracker::poll_at`. Validate UTF-8 per record; emit `tasks tail: skipping malformed session record at line N\n` (tracking physical line number across skipped history) to stderr for malformed/non-UTF-8 records inside the window or live stream rather than aborting or silently dropping them.
- **Bounded initial history memory (`src/tail.rs:912-924`)**: Replace full-file `Vec<String>` buffering with a fixed 40-slot byte-offset ring buffer (`scanHistoryWindow`) and a single seek to the window start.
- **Single-open header validation & banner order (`src/cli/mod.rs:1378-1404`, `src/tail.rs:893-909`)**: Open the session file once, require a trailing `\n` on the header line, and validate the header BEFORE printing the `Following <path> (Ctrl-C stops the viewer)` banner to stderr. Prefix header errors with `open saved Pi session <base>: <reason>` and pass the validated open `File` + `FileIdentity` into `tail_session_file`.
- **`NO_COLOR=""` on PTY (`src/cli/mod.rs:1395`)**: Compute tail ANSI coloring using `NO_COLOR` presence (`ctx.no_color.is_none()`), matching Go `os.LookupEnv("NO_COLOR")` and `terminal::color_enabled`.
- **Complete C1 string introducer sanitization (`src/tail.rs:507, 714`)**: Trigger `terminal::plain` for all 8-bit C1 string/CSI introducers (`0x90`, `0x98`, `0x9b`, `0x9d`, `0x9e`, `0x9f`) in addition to `0x1b` (or call `terminal::plain` unconditionally).
- **Legacy session pointer & error wording (`src/cli/mod.rs:1346-1386`, `src/tail.rs:955-963`)**: Support legacy `session-<sha256>.launch` fallback when `claim-<N>.json` has no `session_file` or is absent (Go `internal/cli/task_session.go:152-182`). Align truncation/replacement wording (`; restart \`tasks tail\` to inspect it`) and active-inference error wrapper (`cannot infer active task; use \`tasks tail NUMBER\`: ...`).
- **Remove undocumented `--no-follow` flag (`src/cli/args.rs:719`, `src/cli/mod.rs:1394`)**: Remove `--no-follow` from `tail`'s `CommandSpec` so `tasks tail --no-follow` exits 2 matching Go (and `help tail`).
- **`ActivityTracker` parity (`src/tail.rs:146-352, 444-476`)**: Align all 8 event descriptions with Go (`internal/tail/activity.go:142-357`): `Starting session...`, `Sent prompt.` (never exposing prompt text), `Thinking...`, `Running <names>...` / `Running ?...`, `Finished <name>.` / `Finished ?.`, `Compacted session.`, `Switched model to <provider>/<modelId>.`. Check `block["type"] == "text"` in `content_first_line`, match Go's Unix-ms numeric timestamp decoding, and align `truth()` handling.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add tests covering broken-pipe early exit, split/partial startup & live writes, invalid UTF-8 & malformed JSONL line numbering/warnings, invalid header without premature banner, `NO_COLOR=""` PTY output, C1 DCS/OSC stripping, legacy `.launch` fallback, `--no-follow` rejection, and all 8 `ActivityTracker` event types.

## Merged (2026-12-07T09:57:02Z)

Merged into `rust` at `432e9bbe5da3fdee9300e9fe872f787932b9c950`.
