# TASKS-249: Eliminate redundant RequireLocalHistory, Paths, and EvalSymlinks calls on CLI startup and repository open

Status: merged

## Description

From `TASKS-227` (finding #7, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`). Scheduled after `TASKS-241` cleans `internal/git/config_environment.go` and `internal/git/repository_format_safety.go`.

1. On every non-`init` CLI command (`list`, `search`, `show`, `status`, `check`, `create`, `comment`, `close`, `archive`, etc.), `cli.Run` (`internal/cli/cli.go:245,274-284`) calls `git.Open(cwd)` (discarding `Paths`) and `store.LoadConfig(repo)` (which already validates `refs/heads/tasks` via `repo.Reference`). Immediately afterward, `withTaskStore` and `withTasks` (`internal/cli/command_store.go:74,95-106,198-210`) re-call `store.RequireLocalHistory(repo)` (redundant `repo.Reference` + `configuration.apply` witness re-read) and `repo.Paths()` (another `configuration.apply` witness re-read) right before `store.Inspect` or `store.MetadataSignatures` calls `repo.PathsAndWorktrees()`.
2. Inside `openValidatedNativeRepository` (`internal/git/native.go:485,501-525`, called on every `Open`, `OpenCheckout`, `InspectCheckout`, and per worktree in `InspectCheckouts`), `filepath.EvalSymlinks(gitdir)` executes four separate times before `git_repository_open_ext` (`repositoryGitDirIdentity`, `validateRepositoryOwnership`, `configurationAdmissionContext`, and `inspectRepositoryFormat`), issuing dozens of redundant per-component `lstat` syscalls per repository open.

## Fix Approach

- In `cli.Run` (`internal/cli/cli.go`), use `git.OpenCheckout(cwd)` to capture `Paths` during initial open and propagate `Paths` into command invocation state so `withTaskStore` and `withTasks` (`internal/cli/command_store.go`) skip the redundant `store.RequireLocalHistory` (already verified by `LoadConfig`) and redundant `repo.Paths()` calls while preserving identical behavior for commands that do not load config or open their own repo.
- In `openValidatedNativeRepository` (`internal/git/native.go`), pass the already-resolved `validatedGitDir` (and resolved `workdir`) into `validateRepositoryOwnership`, `configurationAdmissionContext`, and `inspectRepositoryFormat` so `EvalSymlinks` runs once before open, while keeping the post-open `verifyOpenedRepositoryGitDir` TOCTOU race check intact (`docs/adrs/0008-security-trust-boundaries.md`).
- Add/update tests in `internal/git/config_cache_optimization_test.go` and `internal/cli/` verifying unchanged error/security behavior and reduced config/open work.

## Verification

- Run `go test -race -count=1 ./internal/git ./internal/cli -run 'Test.*ConfigCache|Test.*Open|Test.*Inspect|Test.*Ownership|Test.*Format|Test.*List|Test.*Show|Test.*Status'`.
- Run `bin/vet` and `bin/check-format`.
