# TASKS-198: Close repository discovery-to-open TOCTOU and symlink .git ownership gap in internal/git

Status: merged

## Description

Two small trust-boundary gaps exist during repository discovery and ownership validation in `internal/git`:

1. In `internal/git/native.go:322-352` (`openRepositoryWithPreOpenWork`), `C.git_repository_discover` resolves `gitdir` from `name`, preflight checks (ownership, `safe.bareRepository`, format, and config-include FIFO checks) validate that `gitdir`, and then `C.git_repository_open_ext(&repo, name, flags, ceiling)` re-discovers from the original `name` without verifying that the opened repository's `git_repository_path(repo)` matches the preflight-validated `gitdir`.
2. In `internal/git/repository_format_safety.go:106-127,242-265` (`pathOwnedByCurrentUser`, `validateRepositoryOwnership`), `repositoryPathOwnedByCurrentUser(dotGit)` uses `os.Stat(dotGit)`, which dereferences symlinks; a foreign-owned `.git` symlink pointing to a user-owned target passes the `dotGitOwned` check because `os.Stat` reports the target's UID rather than the symlink's UID.

## Fix Approach

- In `internal/git/repository_format_safety.go` (`validateRepositoryOwnership`), verify `os.Lstat` ownership on the `.git` marker itself (in addition to `os.Stat` ownership on resolved targets), rejecting foreign-owned `.git` symlinks unless covered by `safe.directory`.
- In `internal/git/native.go` (`openRepositoryWithPreOpenWork`), after `C.git_repository_open_ext` succeeds, compare `git_repository_path(repo)` against the preflight-validated `gitdir` (using `os.SameFile` / canonical path comparison) and close the handle and fail closed on mismatch.
- Add unit tests in `internal/git/repository_format_safety_test.go` covering foreign-owned `.git` symlinks (via the ownership hook) and post-open `gitdir` mismatch rejection.

## Verification

- Run `go test -race ./internal/git -run 'Test.*Ownership|Test.*Format|Test.*Open|Test.*Bare'`.
- Run `bin/vet` and `bin/check-format`.
