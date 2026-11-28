# TASKS-91: Sanitize interactive TTY output and fix terminal.Plain escape terminator handling

Status: merged

## Description

Split from TASKS-83 (terminal escape sequence injection) and TASKS-84 (`terminal.Plain` `ESC ESC \` bug).

First, in `internal/terminal/plain.go:37-43`, inside state 4 (after reading `ESC` within an OSC/DCS/APC/PM/SOS string), any rune other than `\` resets state to 3, including a second `ESC` (`27`). As a result, `ESC ESC \` transitions `3 -> 4 -> 3` instead of staying in state 4, missing the String Terminator and swallowing all subsequent output.

Second, several interactive TTY output paths emit untrusted repository-controlled bytes without control/escape stripping:
- `renderMarkdown` (`internal/cli/render.go:33`) prints raw committed task Markdown to stdout when `glow` is absent or fails, allowing ANSI/CSI/OSC/DCS sequences (e.g., OSC 52 or tmux DCS passthrough) to execute in the terminal.
- `validArtifactName` (`internal/store/artifacts.go:22-26`) only rejects `/\\x00\n\r`, allowing ESC, BEL, and C0/C1 control characters that `printArtifacts` (`internal/cli/command_artifacts.go:65`) prints verbatim.
- `ValidTitle` (`internal/store/task.go:63-74`) allows C1 controls (`U+0080..U+009F`, such as 8-bit CSI/OSC), and `Store.Read` (`internal/store/task.go:195`) does not enforce `ValidTitle` on committed filenames.
- `WriteError` (`internal/cli/cli.go:212,224`), `statusTask` (`internal/cli/status.go:70-77`), `printTaskListing` (`internal/cli/command_listing.go:166`), `cleanupTask` (`internal/cli/command_cleanup.go:92-96`), `launch.go:218,292,300`, and `formatYAMLScalar` (`internal/cli/config.go:100-108,248-253`, missing C1 escapes) write untrusted paths, branch names, session fields, or error strings without stripping control sequences on TTYs.

## Steps

1. Fix `internal/terminal/plain.go:37-43` so receiving `ESC` (`27`) in state 4 keeps `state = 4` (`else if r != 27 { state = 3 }`), and check whether `terminal.Plain` also handles C1 8-bit control sequences (`U+0080..U+009F`) safely.
2. When writing to an interactive TTY (`terminal.IsTerminal`), sanitize non-`--raw` `renderMarkdown` fallback output with `terminal.Plain`, and sanitize `WriteError` and interactive diagnostic/path fields in `statusTask`, `printTaskListing`, `cleanupTask`, and `launch.go` (preserving raw/machine-readable output when piped or when `--raw`/`--json` is requested).
3. Tighten `validArtifactName` (`internal/store/artifacts.go:22-26`) and `ValidTitle` (`internal/store/task.go:63-74`) to reject all `unicode.IsControl(r)` runes (covering C0 and C1 controls), and reject or escape C1 controls in `internal/cli/config.go`.
4. Add unit and CLI regression tests covering `ESC ESC \` in `terminal.Plain`, TTY sanitization on `renderMarkdown` fallback and `WriteError`/listing/status/cleanup output, and control-character rejection in titles, artifact names, and config output.
5. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
