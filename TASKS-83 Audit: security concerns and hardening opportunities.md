# TASKS-83: Audit: security concerns and hardening opportunities

Status: closed

## Description

Codebase-wide security audit of tracked production code (`cmd/tasks/`, `internal/`, `bin/`, and `.github/workflows/`) conducted against `main` (`0bf94ea`). Findings below were verified against actual source code, callers, and empirical checks where applicable.

## High

### 1. Config include-masking bypass allows relative includes to escape into `$TMPDIR` and bypasses include/cache policies

- References: `internal/git/config_include_policy.go:370-427` (`configurationWithoutIncludes`), `internal/git/config_environment.go:623-672` (`configurationParseInclude`)
- Impact: `configurationWithoutIncludes` only renames `[include]` and `[includeIf ...]` section headers when `lineStart` is true, assuming a section header always starts a new line. Both Git and libgit2 1.9 accept consecutive section headers on the same line (such as `[a][include]` or `[a] [include]`). When a config file contains a same-line include header, `configurationWithoutIncludes` leaves it unmasked and `configurationParseInclude` passes it directly to libgit2's `git_config_add_file_ondisk` via a temporary file at `<TMPDIR>/task-config-capture-XXXXXX/config`. Empirically verified: a relative include like `path = ../pwn.cfg` resolves against `$TMPDIR` instead of the real config file's directory, allowing another local user on a multi-user host with a shared `/tmp` to plant `/tmp/pwn.cfg` and inject arbitrary Git configuration (`core.hooksPath`, `gpg.program`, `gpg.ssh.defaultKeyCommand`) for arbitrary code execution. In addition, natively expanded includes bypass `configurationFileCapture` witness recording (causing stale cache hits in `canReuseCached`), bypass frozen command-include snapshots, and evaluate `gitdir:./` against `$TMPDIR`.
- Remediation: Update `configurationWithoutIncludes` to track section-header closing `]` (outside quotes and comments) so section headers immediately following another section header on the same line are also masked. As a fail-closed defense-in-depth invariant, assert in `configurationParseInclude` (`internal/git/config_environment.go:650-670`) that every entry yielded by `git_config_next` has `entry.include_depth == 0`, rejecting the parse if libgit2 expanded any include natively.

### 2. Empty `core.hooksPath=""` executes files from the repository working-tree root instead of disabling hooks

- References: `internal/cli/hooks.go:19-35` (`hook`)
- Impact: In Git, setting `core.hooksPath` to an empty string (`git config --global core.hooksPath ""` or `-c core.hooksPath=`) disables hook execution completely (neither `.git/hooks/*` nor working-tree files run). In `internal/cli/hooks.go:19-34`, `repo.Config("core.hookspath")` returns `"", nil` rather than `git.NotFound`; `!filepath.IsAbs("")` then evaluates to true and `filepath.Join(paths.WorkDir, "")` resolves to `paths.WorkDir`. When a user or automated environment explicitly sets `core.hooksPath=""` to disable hooks before running `tasks` (`run`, `pi`, `go`, `merge`) in an untrusted repository, `tasks` instead executes any executable file named `post-checkout`, `pre-merge-commit`, `prepare-commit-msg`, `commit-msg`, or `post-merge` at the repository root, resulting in arbitrary code execution. Additionally, `core.hooksPath="~"` (without a trailing slash) misses `strings.HasPrefix(directory, "~/")` and resolves to `<WorkDir>/~/<hook>` inside the repository instead of `$HOME/<hook>`, and `~user/...` syntax is not expanded.
- Remediation: Return `nil` immediately in `hook()` when `core.hookspath` is configured as the empty string (matching Git's hook-disable semantics). Expand tilde-prefixed `core.hooksPath` values via `git.ConfigurationPath` (or handle both exact `"~"` and `"~/"` with `streams.userHomeDir()`) before resolving non-empty relative paths against `paths.WorkDir`.

## Medium

### 3. Pre-open repository format and admission checks read untrusted `.git` files and follow `[include]` before `safe.directory` ownership validation

- References: `internal/git/native.go:274-296` (`openRepository`), `internal/git/repository_format_safety.go:19-67` (`validateRepositoryFormat`), `internal/git/config_context.go:18-39` (`configurationAdmissionContext`)
- Impact: `openRepository` calls `configurationAdmissionContext` and `validateRepositoryFormat` before `C.git_repository_open_ext` runs libgit2's `safe.directory` repository-ownership check. `validateRepositoryFormat` reads `<gitdir>/commondir` with `os.ReadFile` (following symlinks and trusting an untrusted repo's `commondir` pointer) and opens `<commondir>/config` with `C.git_config_open_ondisk`, which parses `.git/config` and follows `[include]` directives. Empirically verified: a repository whose `.git/config` contains `[include] path = /etc/passwd` causes `tasks` to open and parse `/etc/passwd` before ownership validation and return libgit2's raw parse error (`in /etc/passwd:11`). On a multi-user host or shared directory, an attacker-owned `.git` directory that `safe.directory` would reject can probe victim-readable files (leaking existence and line-level parse diagnostics) or hang/OOM `tasks` by pointing `HEAD`, `commondir`, or `[include]` at a FIFO or `/dev/zero`. `configurationAdmissionContext` similarly calls `os.ReadFile` on `<gitdir>/HEAD` without `O_NOFOLLOW`, `O_NONBLOCK`, regular-file, or size checks.
- Remediation: Read `HEAD`, `commondir`, and `config` using `O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK` with `f.Stat().Mode().IsRegular()` and a reasonable size bound. In `validateRepositoryFormat`, parse `<commondir>/config` without following `[include]` directives (for example via `configurationParseFileRecords` with the `include_depth == 0` guard and redacted diagnostics) and reject `commondir` paths that escape or traverse symlinks unexpectedly, or enforce ownership validation before inspecting repository config.

### 4. Terminal escape sequence injection via unsanitized task content, artifact filenames, and interactive CLI output

- References: `internal/cli/render.go:33` (`renderMarkdown`), `internal/store/artifacts.go:22-26` (`validArtifactName`), `internal/cli/command_artifacts.go:65` (`printArtifacts`), `internal/store/task.go:63-74,195` (`ValidTitle`, `Read`), `internal/cli/cli.go:212,224` (`WriteError`), `internal/cli/status.go:70-77` (`statusTask`), `internal/cli/command_listing.go:166` (`printTaskListing`), `internal/cli/command_cleanup.go:92-96` (`cleanupTask`), `internal/cli/launch.go:218,292,300`, `internal/cli/config.go:100-108,248-253`
- Impact: Although `presentation.paint` and `tail.Safe` strip control characters, several interactive TTY output paths emit untrusted repository-controlled bytes verbatim. First, `tasks show` (`renderMarkdown` at `internal/cli/render.go:33`) prints raw committed task Markdown to stdout when `glow` is absent or fails, allowing ANSI/CSI/OSC/DCS sequences (including OSC 52 clipboard writes, spoofed prompts, or tmux DCS passthrough `\x1bPtmux;...`) in a task body to execute in the user's terminal. Second, `validArtifactName` (`internal/store/artifacts.go:22-26`) only rejects `/\\\x00\n\r`, permitting ESC (`\x1b`), BEL (`\x07`), and C0/C1 control characters in artifact filenames that `printArtifacts` writes raw to stdout/stderr. Third, `ValidTitle` rejects `< 32` and `127` but allows C1 controls (`U+0080..U+009F`, such as 8-bit CSI `\u009b` and OSC `\u009d`), and `Store.Read` does not enforce `ValidTitle` on committed filenames. Fourth, `WriteError`, `statusTask`, `printTaskListing`, `cleanupTask`, `launch.go`, and `formatYAMLScalar` (`config.go`, missing C1 escapes) write paths, branch names, session fields, or error strings without stripping control/escape sequences when writing to a terminal.
- Remediation: When writing to an interactive TTY (`terminal.IsTerminal`), sanitize non-`--raw` `renderMarkdown` fallback output with `terminal.Plain`, and sanitize `WriteError` and interactive diagnostic/path fields with `terminal.Plain` or `withoutControls`. Tighten `validArtifactName` and `ValidTitle` to reject all `unicode.IsControl(r)` runes (covering both C0 and C1 controls), and reject or escape C1 controls (`U+0080..U+009F`) in `internal/cli/config.go`.

## Low

### 5. Unchecked 64-bit-to-`C.int` size casts in `C.GoBytes` calls across cgo/libgit2 helpers

- References: `internal/git/operation_safety.go:296` (`validateIndexContent`), `internal/git/sparse.go:255` (`sparseCheckClean`), `internal/git/commit_signing.go:62,107-108` (`CommitBuffer`, `ExtractCommitSignature`)
- Impact: Unlike `Repository.Blob` (`internal/git/inspect.go:293-297`), which explicitly bounds-checks `git_blob_rawsize` before copying via `unsafe.Slice`, these four sites cast 64-bit `git_object_size_t` / `size_t` values directly to 32-bit signed `C.int` for `C.GoBytes`. On objects or filtered buffers >= 2 GiB, `C.int` overflows to a negative length (panicking the Go runtime), and at >= 4 GiB wraps to a small positive length, silently truncating the bytes passed to `validateEncodingContent` or `git_odb_hash`.
- Remediation: Extract a shared bounds-checked native byte-copy helper (checking against `math.MaxInt` and copying via `unsafe.Slice`, matching `internal/git/inspect.go:293-297`) and use it at all four call sites.

### 6. Release workflow uses mutable action tags without verifying `actions.lock` at release time

- References: `.github/workflows/release.yml:27,63,69,92,98,117,128`, `.github/workflows/ci.yml:17,24,27`
- Impact: `ci.yml` verifies `.github/workflows/actions.lock` on pull requests and pushes to `main`, but GitHub Actions does not enforce `actions.lock` natively when `release.yml` runs on a later tag push. Because `release.yml` references actions by mutable version tags (`@v7.0.1`, `@v4.2.2`, `@v8.0.2`, etc.) and does not re-verify `actions.lock`, an upstream tag retargeted between a passing `main` CI run and a later release tag push would execute inside `release.yml` with `id-token: write`, `attestations: write`, and `contents: write`. (Similarly, `ci.yml` installs `github/gh-actions-lock` by mutable tag `--pin v0.5.0`.)
- Remediation: Pin all `uses:` action references in `.github/workflows/release.yml` and `.github/workflows/ci.yml` directly to immutable 40-character commit SHAs (retaining `# vX.Y.Z` version comments for readability).

### 7. `os.Lstat` followed by `os.ReadFile`/`os.OpenFile` TOCTOU symlink windows in regular-file helpers

- References: `internal/store/commit.go:54-68` (`regularContents`), `internal/cli/command_artifacts.go:122-130` (`saveArtifacts`), `internal/cli/cleanup_branches.go:118-126` (`readBranchReservation`), `internal/store/bootstrap.go:71-86` (`ignoreCheckoutAt`), `internal/git/sparse.go:93-103` (`readSparsePolicy`), `internal/git/operation_safety.go:265-277` (`validateWorktreeContentWithValidation`)
- Impact: These helpers check `os.Lstat` + `info.Mode().IsRegular()` and then perform a separate `os.ReadFile` or `os.OpenFile` without `syscall.O_NOFOLLOW|syscall.O_NONBLOCK`. A concurrent local process (including an agent subprocess running inside a worktree) can swap a checked path for a symlink or FIFO between `Lstat` and `Open`, allowing unintended file reads, appending `/tasks/` to a symlink target in `ignoreCheckoutAt`, or blocking on a FIFO.
- Remediation: Consolidate regular-file reads onto a shared `os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)` + `f.Stat().Mode().IsRegular()` helper (matching `openRegular` in `internal/cli/task_session.go:79` and `validateIndexFormat` in `internal/git/index_format.go:18`), and add `syscall.O_NOFOLLOW` to `os.OpenFile` in `ignoreCheckoutAt`.

## Closed (2026-11-28T17:38:29Z)

Split all 7 security findings into prioritized, actionable tasks (deduplicating the empty `core.hooksPath` overlap with TASKS-84 and pairing overlapping files with TASKS-81/TASKS-84):

- TASKS-85: Mask same-line config include headers and enforce include_depth == 0
- TASKS-86: Disable hooks on empty core.hooksPath and expand tilde via git.ConfigurationPath
- TASKS-88: Validate repository ownership before reading untrusted git config and remove redundant discovery
- TASKS-89: Pin GitHub Actions workflow references to immutable commit SHAs
- TASKS-91: Sanitize interactive TTY output and fix terminal.Plain escape terminator handling
- TASKS-97: Check working-tree-encoding attribute before reading blobs or files and bounds-check C.GoBytes copies
- TASKS-105: Eliminate Lstat-to-Open TOCTOU symlink windows in regular-file helpers
