# TASKS-138: Sanitize interactive TTY output passed to glow and SSH signing diagnostics

Status: active

## Description

Split from TASKS-133 (Security audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Findings 3 and 4).

### Problem

Two interactive TTY output paths emit untrusted data without stripping terminal escape sequences, bypassing ADR-0008's interactive terminal boundary:

1. `renderMarkdown` (`internal/cli/render.go:17-41`, called by `internal/cli/command_show.go:44`) pipes raw task Markdown `content` directly to `glow -` when stdout is an interactive TTY and `--raw` is false (line 24), only calling `terminal.Plain(content)` on the fallback path when `glow` is missing or fails (line 37). `glow` passes raw OSC 52 and CSI escape sequences in Markdown verbatim to stdout.
2. `Adapter.verifySSH` (`internal/adapters/signing/signing.go:423-425`, wired to `streams.Err` at `internal/cli/merge.go:288`) writes the configured `gpg.ssh.revocationFile` path directly to `a.Diagnostic` without terminal sanitization, allowing a repository-controlled config value containing escape sequences to reach an interactive TTY stderr during `tasks merge` / `tasks run`.

### Fix Approach

- In `renderMarkdown` (`internal/cli/render.go:17-41`), apply `content = terminal.Plain(content)` immediately inside `if interactive {` before invoking `glow`, so both `glow` and the plain fallback receive sanitized Markdown while `--raw` and non-TTY piped output remain byte-for-byte unchanged.
- Sanitize diagnostic output written to an interactive TTY from `Adapter.verifySSH` (either by wrapping `Diagnostic` in a TTY-sanitizing `io.Writer` in `publishMerge` at `internal/cli/merge.go:288` or sanitizing with `terminal.Plain` when `a.Diagnostic` is a TTY).
- Add tests in `internal/cli/render_process_test.go` asserting that `glow` receives sanitized stdin on an interactive TTY (and that `--raw` / non-TTY remain unchanged), and add a test verifying `gpg.ssh.revocationFile` diagnostics are sanitized on an interactive TTY stderr.

### Verification

- `go test -race ./internal/cli -run 'TestRenderMarkdown|Test.*Signing|Test.*Revocation'`
- `go test -race ./internal/adapters/signing`
