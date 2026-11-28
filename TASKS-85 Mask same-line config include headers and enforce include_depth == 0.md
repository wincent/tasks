# TASKS-85: Mask same-line config include headers and enforce include_depth == 0

Status: active

## Description

Split from TASKS-83.

`configurationWithoutIncludes` in `internal/git/config_include_policy.go:370-427` only masks `[include]` and `[includeIf ...]` section headers when `lineStart` is true. Both Git and libgit2 1.9 accept consecutive section headers on the same line (for example `[a][include]` or `[a] [include]`). Such headers pass unmasked into `configurationParseInclude` (`internal/git/config_environment.go:623-672`), where `git_config_add_file_ondisk` expands them natively against `<TMPDIR>/task-config-capture-XXXXXX/config`. Relative includes such as `path = ../pwn.cfg` then resolve inside `$TMPDIR`, allowing local config injection on shared `/tmp` hosts and bypassing `configurationFileCapture` witness recording, cache freshness checks (`canReuseCached`), and frozen command-include snapshots.

## Steps

1. Update `configurationWithoutIncludes` (`internal/git/config_include_policy.go:370-427`) to track closing `]` of section headers outside quotes and comments so section headers immediately following another section header on the same line are also masked.
2. Add a fail-closed defense-in-depth check in `configurationParseInclude` (`internal/git/config_environment.go:650-670`) asserting that every entry yielded by `git_config_next` has `entry.include_depth == 0`, returning an error if libgit2 expanded any include natively.
3. Add regression tests covering same-line consecutive section headers (`[a][include]`, `[a] [includeIf ...]`, quoted subsection containing `]`, and comment handling) verifying that relative includes do not resolve against `$TMPDIR` and are handled through the repository include policy.
4. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
