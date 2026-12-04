# TASKS-284: Audit findings: security concerns

Status: closed

## Description

Read-only security audit of the entire codebase at `HEAD` `cd8289f83615625f7686e4544b899a4c3dd72e8f`, verified against the standing invariants in `docs/adrs/0008-security-trust-boundaries.md` and `docs/adrs/0005-minimize-dependency-footprint.md`.

## Verdict

Found 1 High and 1 Medium issue in repository-open `commondir` validation (a Unicode whitespace parser differential against libgit2 1.9 bypassing `commondir` ownership/format/config preflight, plus a missing post-open `commondir` identity check closing the discovery-to-open TOCTOU window). All other ADR-0008 trust boundaries -- including Git config include masking (tested across 45 edge cases against linked libgit2 1.9), symlink/FIFO handling, C/cgo memory safety, subprocess/hook/signing boundaries, interactive terminal sanitization, and CI/release provenance -- verified clean.

## Findings

### High

1. **`commondir` pre-open ownership and config-safety bypass via Unicode whitespace parser differential** (`internal/git/repository_format_safety.go:316` `inspectResolvedRepositoryFormat`, `internal/git/native.go:534-555` `openValidatedNativeRepository`)
   - **Affected invariant**: ADR-0008 ("Validate repository ownership before untrusted reads" -- validate ownership of the resolved `commondir` target before reading `<commondir>/config`, and preflight repository configuration before `git_repository_open_ext`).
   - **Rationale & verified reproduction**: `inspectResolvedRepositoryFormat` trims `<gitdir>/commondir` using Go's Unicode-aware `strings.TrimSpace(string(common))`, which strips non-ASCII Unicode whitespace such as U+00A0 (NO-BREAK SPACE), U+2000..U+200A, and U+3000 from both ends. By contrast, libgit2 1.9's `git_repository_open_ext` trims only trailing ASCII `isspace` bytes (` `, `\t`, `\r`, `\n`, `\v`, `\f`) and preserves UTF-8 non-ASCII whitespace bytes (such as `\xc2\xa0`) as part of the path. Verified directly against the linked libgit2 1.9 library in `/tmp`: when `<gitdir>/commondir` contains `./safe\u00a0\n`, `<gitdir>/safe` is a benign decoy directory, and `<gitdir>/safe\u00a0` is a symlink pointing to an attacker-chosen foreign-owned Git directory outside `safe.directory`, Go strips `\u00a0` and validates ownership, format, and config includes on the decoy `<gitdir>/safe`, while `C.git_repository_open_ext` opens `<gitdir>/safe\u00a0` as `commondir` (libgit2 1.9 does not enforce `safe.directory` on `commondir`). Because `openValidatedNativeRepository` only re-verifies `C.git_repository_path(repo)` post-open and never checks `C.git_repository_commondir(repo)`, this deterministically bypasses `validateCommonDirOwnership`, SHA-1/reftable format validation, and FIFO/device/oversized `<commondir>/config` preflight.
   - **Recommended fix**:
     1. In `inspectResolvedRepositoryFormat` (`internal/git/repository_format_safety.go:316`), replace `strings.TrimSpace(string(common))` with trailing ASCII-only whitespace trimming (`strings.TrimRight(string(common), " \t\r\n\v\f")`) matching libgit2's `git_str_rtrim`, while continuing to reject empty or NUL-bearing values.
     2. Return the validated `(resolvedCommonDir string, commonDirInfo os.FileInfo)` from `validateCommonDirOwnership` / `inspectResolvedRepositoryFormat` / `validateRepositoryFormatAndConfig` (defaulting to `(validatedGitDir, validatedGitDirInfo)` when no `commondir` file is present), and after `C.git_repository_open_ext` in `openValidatedNativeRepository` (`internal/git/native.go:546-555`), verify `C.git_repository_commondir(repo)` matches `(validatedCommonDir, validatedCommonDirInfo)` via `verifyOpenedRepositoryGitDir`.

### Medium

2. **Discovery-to-open TOCTOU gap on `commondir` in `openValidatedNativeRepository`** (`internal/git/native.go:534-555` `openValidatedNativeRepository`, `verifyOpenedRepositoryGitDir`; `internal/git/repository_format_safety.go:282-335` `validateCommonDirOwnership`, `inspectResolvedRepositoryFormat`)
   - **Affected invariant**: ADR-0008 ("Validate repository ownership before untrusted reads") and the discovery-to-open identity invariant already enforced for `gitdir` (`internal/git/repository_format_safety_test.go:1935-2085`).
   - **Rationale & exploit scenario**: `openValidatedNativeRepository` closes the discovery-to-open TOCTOU window for `gitdir` by capturing `(validatedGitDir, validatedGitDirInfo)` before preflight and verifying `C.git_repository_path(repo)` via `verifyOpenedRepositoryGitDir` after `C.git_repository_open_ext`, but it does not retain or re-verify the identity of the validated `commondir`. In a shared or `safe.directory`-authorized checkout where another local user or process modifies `<validatedGitDir>/commondir` (or swaps a symlink it traverses) between `validateRepositoryFormatAndConfig` and `C.git_repository_open_ext`, `C.git_repository_path(repo)` still matches while `C.git_repository_commondir(repo)` resolves to an unvalidated foreign-owned directory.
   - **Recommended fix**: Enforce the same post-open identity verification on `C.git_repository_commondir(repo)` described in Finding 1, and add `beforeOpenRepositoryHook` regression tests in `internal/git/repository_format_safety_test.go` covering `commondir` creation, rewrite, and symlink swap between preflight and `git_repository_open_ext`.

## Key Security Boundaries Verified Clean

- **Git config include masking** (`internal/git/config_include_policy.go`, `internal/git/config_environment.go`): Verified across 45 edge-case inputs directly against linked libgit2 1.9 with 0 bypasses; `entry.include_depth == 0`, `0600` temp files, and redacted parser diagnostics enforced.
- **Symlink and FIFO TOCTOU handling** (`internal/state/`, `internal/store/`, `internal/config/config.go`, `internal/cli/`): Single-open `O_NOFOLLOW | O_NONBLOCK` + `fstat` regular-file verification and bounded reads used consistently.
- **C/cgo memory safety** (`internal/git/`, `internal/git/raw_tree.h`, `internal/git/utf8.h`): Zero `C.GoBytes`/`C.GoStringN` narrowing casts; checked copies, `SIZE_MAX` overflow guards, null/bounds checks, and NUL-byte rejections across all C helpers.
- **External processes, hooks, signing, and terminal sanitization** (`internal/cli/`, `internal/process/`, `internal/adapters/signing/`, `internal/terminal/`, `internal/tail/`): No shell evaluation, `--` separators, proper `core.hooksPath` empty-disable and `~` expansion, interactive TTY control/escape stripping, and strict title/artifact/YAML control-rune validation.
- **CI and release provenance** (`.github/workflows/`, `bin/`): Least-privilege permissions, `persist-credentials: false`, `gh actions-lock --verify`, SHA-256 verification on `dprint`, out-of-band GPG tag verification (`GOODSIG` + tag name), attestation verification with `--deny-self-hosted-runners`, and draft asset digest checks.

## Closed (2026-12-04T13:01:04Z)

Reviewed and split both approved findings into one focused task:

- `TASKS-289`: Validate commondir ASCII trimming and post-open identity in internal/git (Findings 1 and 2)

No findings rejected or deferred.
