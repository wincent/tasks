# TASKS-88: Validate repository ownership before reading untrusted git config and remove redundant discovery

Status: active

## Description

Split from TASKS-83 (pre-open untrusted `.git` reads) and TASKS-81 (redundant `git_repository_discover` and `OpenCheckout` callers).

First, `openRepository` (`internal/git/native.go:274-325`) calls `configurationAdmissionContext` (`internal/git/config_context.go:18-39`) and `validateRepositoryFormat` (`internal/git/repository_format_safety.go:18-67`) before `C.git_repository_open_ext` runs libgit2's `safe.directory` repository-ownership check. `validateRepositoryFormat` reads `<gitdir>/commondir` with `os.ReadFile` (following symlinks) and opens `<commondir>/config` with `C.git_config_open_ondisk`, which follows `[include]` directives before ownership validation (leaking file existence and parse errors from victim-readable files like `/etc/passwd`, or risking FIFO/device hangs and OOM). `configurationAdmissionContext` similarly reads `<gitdir>/HEAD` via `os.ReadFile` without `O_NOFOLLOW`, `O_NONBLOCK`, regular-file, or size checks.

Second, every `git.Open` / `git.OpenCheckout` runs `C.git_repository_discover` three times on the same `path` (`native.go:305`, `discovery_policy.go:31`, `repository_format_safety.go:24`) before `git_repository_open_ext` (`native.go:322`), and several callers (`createCheckout` at `internal/cli/worktrees.go:351-364`, `createDetachedCheckout` at `internal/cli/worktrees.go:386-399`, `openCheckout`/`unchangedSource` at `internal/cli/merge.go:481-514`, and `RemoveWorktree` at `internal/git/remove.go:60-72`) call `git.Open` followed by separate `Paths()` and `Head()` calls instead of `git.OpenCheckout`.

## Steps

1. Read `HEAD`, `commondir`, and `config` in `configurationAdmissionContext` and `validateRepositoryFormat` using `os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK` with `f.Stat().Mode().IsRegular()` and a reasonable size bound.
2. Ensure `validateRepositoryFormat` does not follow `[include]` directives when inspecting `<commondir>/config` (e.g., parsing via `configurationParseFileRecords` with the `include_depth == 0` guard and redacted diagnostics) and enforce `safe.directory` ownership validation before inspecting untrusted repository config (or reject untrusted `commondir` escapes).
3. Pass the `gitdir` already discovered in `openRepository` (`internal/git/native.go:305`) into `validateBareDiscoveryPolicy` (`internal/git/discovery_policy.go:19-35`) and `validateRepositoryFormat` (`internal/git/repository_format_safety.go:18-49`) to eliminate redundant discovery walks.
4. Switch `createCheckout`, `createDetachedCheckout`, `openCheckout`/`unchangedSource`, and `RemoveWorktree` to `git.OpenCheckout` where appropriate.
5. Add regression tests confirming that an untrusted/unowned repository cannot trigger `[include]` parsing or FIFO/symlink reads prior to ownership validation, and verify existing discovery/format/ownership tests pass.
6. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
