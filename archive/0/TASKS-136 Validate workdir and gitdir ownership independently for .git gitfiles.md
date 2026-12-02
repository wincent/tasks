# TASKS-136: Validate workdir and gitdir ownership independently for .git gitfiles

Status: merged

## Description

Split from TASKS-133 (Security audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Finding 1).

### Problem

`validateRepositoryOwnership` (`internal/git/repository_format_safety.go:202-231`, called from `openRepository` at `internal/git/native.go:327`) collects both `gitdir` and `workdir` into a single `allowCandidates` slice and returns `nil` if `safeDirectoryAllows(values, allowCandidates...)` matches any one candidate.

When `safe.directory` allows a workspace (for example `/shared/*` or `/shared/repo`) and `/shared/repo/.git` is a gitfile (`gitdir: /foreign/otheruser/evil-gitdir`) pointing to a foreign-owned Git directory outside `safe.directory`, `validateRepositoryOwnership` admits the open because `workdir` matches `safe.directory`. `openRepository` then reads `HEAD`, `commondir`, and `config` from the foreign gitdir (inserting it into `sharedConfigurationParses`) before `C.git_repository_open_ext` runs. Conversely, an allowed `gitdir` admits an unowned `workdir` outside `safe.directory`. By contrast, `validateCommonDirOwnership` (`internal/git/repository_format_safety.go:233-264`) already prevents `safe.directory` on a worktree parent from authorizing a `commondir` escape.

### Fix Approach

- Update `validateRepositoryOwnership` in `internal/git/repository_format_safety.go:202-231` to evaluate ownership and `safe.directory` authorization independently for `workdir` (including `workdir/.git`) and for `gitdir`.
- Only allow `workdir` to authorize `gitdir` when `gitdir` resolves to `filepath.Join(workdir, ".git")` (the standard embedded `.git` directory).
- Whenever `gitdir` is a separate directory resolved via a `.git` gitfile, require `gitdir` itself to be owned by the current user or explicitly permitted by `safe.directory` (using the same resolved-path plus parent-if-`.git` candidate logic as `validateCommonDirOwnership`).
- Likewise, require an unowned `workdir` to be permitted by `safe.directory` itself rather than via `gitdir`.
- Add regression tests in `internal/git/repository_format_safety_test.go` alongside `TestCommondirEscapeToForeignOwnedDirectoryRejected` covering both gitfile escape directions.

### Verification

- `go test -race ./internal/git -run 'Test.*Ownership|Test.*SafeDirectory|TestCommondirEscape'`
- `go test ./internal/git`
