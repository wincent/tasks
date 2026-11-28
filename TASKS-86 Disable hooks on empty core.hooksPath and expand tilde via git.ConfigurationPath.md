# TASKS-86: Disable hooks on empty core.hooksPath and expand tilde via git.ConfigurationPath

Status: merged

## Description

Split from TASKS-83 and TASKS-84 (deduplicated).

In Git, setting `core.hooksPath` to an empty string (`git config --global core.hooksPath ""` or `-c core.hooksPath=`) disables hook execution completely. In `internal/cli/hooks.go:19-36`, `repo.Config("core.hookspath")` returns `"", nil` rather than `git.NotFound`; `!filepath.IsAbs("")` then evaluates to true and `filepath.Join(paths.WorkDir, "")` resolves to `paths.WorkDir`. As a result, `tasks` (`run`, `pi`, `go`, `merge`) looks up and executes files named `post-checkout`, `pre-merge-commit`, `prepare-commit-msg`, `commit-msg`, or `post-merge` at the repository working-tree root. Additionally, line 26 only checks `strings.HasPrefix(directory, "~/")`, so `core.hooksPath="~"` without a trailing slash resolves to `<WorkDir>/~` instead of `$HOME`, and `~user/...` syntax is not expanded.

## Steps

1. Update `hook()` in `internal/cli/hooks.go:19-36` to return `nil` immediately when `core.hookspath` is explicitly configured to the empty string `""`, matching Git's hook-disable semantics.
2. Expand tilde-prefixed `core.hooksPath` values via `git.ConfigurationPath` (handling `"~"`, `"~/..."`, and user tilde expansion consistently with Git) before resolving non-empty relative paths against `paths.WorkDir`.
3. Add regression tests confirming that `core.hooksPath=""` does not execute repository-root or `.git/hooks` files, and that `core.hooksPath="~"` and `core.hooksPath="~/..."` resolve against the user's home directory rather than `<WorkDir>`.
4. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
