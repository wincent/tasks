# TASKS-172: Reject C0 and C1 control characters in topics, .tasks.yml escapes, and user config YAML escapes

Status: active

## Description

Split from TASKS-168 (Security audit round 2 of `HEAD` `f28492b94c5299685c3a235d61279297cedba175`, Findings 2 and 3).

### Problem

Two input-validation paths allow control characters past raw-line checks:

1. `store.ValidTopic` (`internal/store/task.go:352`, used by `parseTopicHeader` at `:174` and `ValidTargetBranch` at `internal/store/prefix.go:32`) relies on `git.ValidBranchName` (libgit2 `git_branch_name_is_valid`), which rejects ASCII C0 and DEL but accepts UTF-8 C1 control characters (`U+0080`-`U+009F`, such as `U+009B` 8-bit CSI and `U+009D`/`U+009C` 8-bit OSC/ST). In addition, `store.parseConfig` (`internal/store/prefix.go:48`) checks `unicode.IsControl(r)` only before `parseConfigDoubleQuoted` (`:207`) decodes `\xNN`, `\uNNNN`, and `\UNNNNNNNN` escapes, allowing `.tasks.yml` or a task's `Topic:` header to cause `tasks` to create a local Git branch containing C1 control bytes.
2. `config.Parse` (`internal/config/config.go:240`) checks `unicode.IsControl(r)` only on raw lines before `parseDoubleQuoted` (`:570`) decodes `\a`, `\b`, `\v`, `\f`, `\e`, `\xNN`, `\uNNNN`, and `\UNNNNNNNN`. Neither `validateAliasName` (`:388-404`) nor the alias value check (`:335-343`) rejects decoded C0/C1 control runes, bypassing ADR-0008's control-character rejection invariant for parsed user config.

### Fix Approach

- Reject any rune where `unicode.IsControl(r)` is true inside `store.ValidTopic` (`internal/store/task.go:352`), which protects `parseTopicHeader`, `ValidTargetBranch`, and `--topic` CLI validation in one place.
- Check decoded keys and values for `unicode.IsControl(r)` after unescaping in `store.parseConfig` (`internal/store/prefix.go`).
- Check `unicode.IsControl(r)` on decoded alias keys in `validateAliasName` (`internal/config/config.go:388-404`) and on decoded alias values in `config.Parse` (`internal/config/config.go:335-343`).
- Add regression tests in `internal/store/prefix_test.go`, `internal/store/topics_test.go`, and `internal/config/config_test.go` covering raw UTF-8 and `\e`/`\x1b`/`\u009b`/`\u009d`/`\a`/`\x7f` escapes.

### Verification

- `go test -race ./internal/store ./internal/config`
