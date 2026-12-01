# TASKS-144: Reject raw C0 and C1 control characters in blank lines and comments of .tasks.yml

Status: active

## Description

Split from TASKS-134 (Correctness bugs audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 7).

### Problem

ADR-0007 specifies that both `.tasks.yml` and user `config.yml` reject raw C0/C1 control characters. `internal/config/config.go:203-210` checks `r != '\t' && unicode.IsControl(r)` on every line before skipping blank or comment lines, whereas `store.parseConfig` (`internal/store/prefix.go:38-53`) checks only `utf8.Valid(data)` and skips blank lines, comment lines, and inline comment tails without checking for raw control characters (such as NUL, ESC, or C1 controls).

### Fix Approach

- In `store.parseConfig` (`internal/store/prefix.go:38-53`), strip at most one trailing `'\r'` per line and reject any rune satisfying `r != '\t' && unicode.IsControl(r)` before blank/comment skipping, matching `internal/config/config.go:203-210`.
- Add unit tests in `internal/store/prefix_test.go` covering raw C0/C1 control characters in blank lines, full-line comments, and inline comments while confirming `\t` and CRLF line endings remain accepted.

### Verification

- `go test -race ./internal/store -run 'Test.*Config|Test.*Prefix'`
