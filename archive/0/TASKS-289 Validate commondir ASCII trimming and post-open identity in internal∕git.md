# TASKS-289: Validate commondir ASCII trimming and post-open identity in internal/git

Status: merged

## Description

Close both `commondir` validation gaps identified in the security audit (`TASKS-284`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`, upholding the repository ownership and pre-open admission invariants in `docs/adrs/0008-security-trust-boundaries.md`.

## Problem

1. **Unicode whitespace parser differential (`internal/git/repository_format_safety.go:316`, `inspectResolvedRepositoryFormat`)**: `<gitdir>/commondir` is trimmed with Go's Unicode-aware `strings.TrimSpace(string(common))`, which strips non-ASCII whitespace such as U+00A0 (NO-BREAK SPACE), U+2000..U+200A, and U+3000. By contrast, libgit2 1.9's `git_repository_open_ext` trims only trailing ASCII `isspace` bytes (` `, `\t`, `\r`, `\n`, `\v`, `\f`) and preserves UTF-8 non-ASCII whitespace in pathnames. A `commondir` file containing `./safe\u00a0\n` with a benign `<gitdir>/safe` decoy and a symlink `<gitdir>/safe\u00a0` pointing to a foreign-owned Git directory passes `validateCommonDirOwnership` and `validateRepositoryFormatAndConfig` on the decoy while libgit2 opens the unvalidated symlink target as `commondir`.
2. **Discovery-to-open TOCTOU gap (`internal/git/native.go:534-555`, `openValidatedNativeRepository`, `verifyOpenedRepositoryGitDir`)**: After `C.git_repository_open_ext`, `openValidatedNativeRepository` re-verifies `C.git_repository_path(repo)` against `(validatedGitDir, validatedGitDirInfo)`, but never checks `C.git_repository_commondir(repo)` against the `commondir` validated during preflight. If `<validatedGitDir>/commondir` or a symlink it traverses changes between `validateRepositoryFormatAndConfig` and `C.git_repository_open_ext`, `C.git_repository_commondir(repo)` can resolve to an unvalidated directory.

## Fix Approach

- In `internal/git/repository_format_safety.go` (`inspectResolvedRepositoryFormat`), trim `<gitdir>/commondir` using trailing ASCII whitespace only (`strings.TrimRight(string(common), " \t\r\n\v\f")`) to match libgit2's `git_str_rtrim`, while continuing to reject empty or NUL-bearing values.
- Return the validated `(resolvedCommonDir string, commonDirInfo os.FileInfo)` from `validateCommonDirOwnership`, `inspectResolvedRepositoryFormat`, and `validateRepositoryFormatAndConfig` (defaulting to `(validatedGitDir, validatedGitDirInfo)` when no `commondir` file exists).
- In `internal/git/native.go` (`openValidatedNativeRepository`), immediately after `C.git_repository_open_ext`, verify `C.git_repository_commondir(repo)` against `(validatedCommonDir, validatedCommonDirInfo)` via `verifyOpenedRepositoryGitDir`, closing the repository and failing closed on any mismatch.
- Add regression tests in `internal/git/repository_format_safety_test.go` covering:
  - Unicode whitespace (`U+00A0`) in `<gitdir>/commondir` pointing to a foreign-owned or invalid target alongside a benign decoy path.
  - `beforeOpenRepositoryHook` TOCTOU races creating, rewriting, or symlink-swapping `<validatedGitDir>/commondir` between preflight and `git_repository_open_ext`.

## Verification

- `go test -count=1 ./internal/git`
- `bin/test`, `bin/vet`, `bin/check-format`
