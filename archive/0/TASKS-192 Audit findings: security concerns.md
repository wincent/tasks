# TASKS-192: Audit findings: security concerns

Status: closed

## Description

Read-only security audit of the codebase (`cmd/`, `internal/` Go and C/cgo, `bin/`, `.github/workflows/`, and `docs/adrs/`) at `HEAD` `5addfd8fbd20a665b9542a3c3b8a57617da80045`.

The codebase demonstrates a strong defensive security posture with disciplined trust-boundary engineering (ADR-0002, ADR-0007, ADR-0008, ADR-0012). No Critical or High vulnerabilities were identified. Found 2 Medium and 5 Low concrete, verified security or trust-boundary gaps.

- Critical: 0
- High: 0
- Medium: 2
- Low: 5

## Medium Severity

### M-1. Unbounded `os.ReadFile` in `config.Load` blocks on FIFOs, allows OOM on special devices, and diverges from ADR-0007/ADR-0008

- **Location**: `internal/config/config.go:39-55` (`Load`), called via `internal/cli/config.go:16-25` (`loadUserConfig`) by `tasks config`, `tasks run`, `tasks go`, and `tasks pi`.
- **Rationale**: `config.Load` reads `$XDG_CONFIG_HOME/tasks/config.yml` (or `~/.config/tasks/config.yml`) with plain `os.ReadFile(path)` (`internal/config/config.go:44`), without `O_NONBLOCK`, without verifying `file.Stat().Mode().IsRegular()`, and without a size bound. If the resolved path is a FIFO, `tasks config`, `tasks run`, `tasks go`, or `tasks pi` hangs indefinitely; if it is a character device such as `/dev/zero` or an oversized file, `os.ReadFile` reads unbounded memory until OOM. Additionally, `docs/adrs/0007-two-tier-configuration-model.md` states that both `.tasks.yml` and `config.yml` "Reject ... non-regular files (such as symlinks)" and `docs/adrs/0008-security-trust-boundaries.md` requires single-open `O_NOFOLLOW | O_NONBLOCK` regular-file readers, whereas `internal/config/config_test.go:582` explicitly tests that a symlink to a valid `config.yml` loads cleanly.
- **Recommended fix**: Open the config file with `os.OpenFile(path, os.O_RDONLY|syscall.O_NONBLOCK, 0)` (adding `syscall.O_NOFOLLOW` if enforcing ADR-0007's symlink prohibition strictly, or intentionally omitting `O_NOFOLLOW` to support dotfile symlinks and updating ADR-0007 to match `internal/git`'s `openConfigurationFile(path, false)` semantics for XDG/global Git config). Immediately `fstat` the opened descriptor to require `info.Mode().IsRegular()`, cap reads with `io.LimitReader` (for example, 1 MiB) and reject oversized files, and add unit tests covering FIFOs, directories, devices/oversized inputs, and the chosen symlink policy.

### M-2. Raw `os.ReadFile` after external hooks, editors, and SSH signer bypasses ADR-0008 regular-file guarantees

- **Locations**:
  - `internal/cli/merge.go:436-447` (`buildMerge`)
  - `internal/cli/editor.go:149-155` (`editorBody`) and `internal/cli/editor.go:213-219` (`editTask`)
  - `internal/adapters/signing/signing.go:235-244` (`Adapter.Sign`)
- **Rationale**: In `buildMerge`, `tasks` writes `MERGE_MSG` into `<commondir>/worktrees/task-merge-.../MERGE_MSG`, invokes external `prepare-commit-msg` and `commit-msg` hooks, and then reads `messagePath` back via `os.ReadFile(messagePath)` (`internal/cli/merge.go:447`) while holding both `merge.lock` and the task lock. Similarly, `editorBody` (`editor.go:152`) and `editTask` (`editor.go:216`) read temporary draft files with `os.ReadFile` after an unlocked external editor returns, and `Adapter.Sign` (`signing.go:241`) reads `path + ".sig"` with `os.ReadFile` after `ssh-keygen` runs. Unlike `state.ReadRegular`, `os.ReadFile` follows symlinks and blocks on FIFOs. If a misbehaving hook/editor/tool or concurrent local writer replaces `MERGE_MSG` or a draft file with a symlink to a sensitive local file, `tasks` reads the target file and embeds its contents into a Git merge commit message or committed task record on `refs/heads/tasks`; replacing it with a FIFO stalls the command indefinitely (and in `buildMerge`, holds `merge.lock` and the task lock).
- **Recommended fix**: Replace `os.ReadFile` at all four sites with `state.ReadRegular` (which opens once with `O_NOFOLLOW | O_NONBLOCK` and verifies `IsRegular()` on the opened descriptor). For `Adapter.Sign`, optionally also apply an upper size bound on the `.sig` file before parsing armor.

## Low Severity

### L-1. Discovery-to-open TOCTOU and symlink-dereferencing `.git` ownership check in `internal/git`

- **Locations**:
  - `internal/git/native.go:322-352` (`openRepositoryWithPreOpenWork`)
  - `internal/git/repository_format_safety.go:106-127` (`pathOwnedByCurrentUser`) and `internal/git/repository_format_safety.go:242-265` (`validateRepositoryOwnership`)
- **Rationale**: First, `openRepositoryWithPreOpenWork` discovers `gitdir` from `name` via `C.git_repository_discover` (`native.go:322`), runs ownership, `safe.bareRepository`, format, and config-include FIFO preflight checks against that discovered `gitdir`, and then calls `C.git_repository_open_ext(&repo, name, flags, ceiling)` (`native.go:349`) using the original `name` without verifying that the opened repository matches the preflighted `gitdir`. A concurrent local process with write access to the directory tree can swap a symlink or `.git` marker between lines 322 and 349 so `git_repository_open_ext` opens a different repository that bypassed `safe.bareRepository`, SHA-256 format, or config-FIFO preflighting. Second, in `validateRepositoryOwnership` (`repository_format_safety.go:258`), `repositoryPathOwnedByCurrentUser(dotGit)` calls `os.Stat(dotGit)` (`repository_format_safety.go:106`), which dereferences symlinks; in a shared/group-writable directory owned by the current user, a foreign-owned `.git` symlink pointing to a user-owned target passes the `dotGitOwned` check because `os.Stat` reports the target's UID rather than the symlink's UID.
- **Recommended fix**: Check `os.Lstat` ownership on the `.git` marker itself (in addition to `os.Stat` on resolved targets) in `validateRepositoryOwnership`. After `C.git_repository_open_ext` succeeds in `openRepositoryWithPreOpenWork`, verify via `os.SameFile` / canonical path comparison that `git_repository_path(repo)` matches the preflight-validated `gitdir`, closing the handle and failing closed on mismatch.

### L-2. Lent lock file descriptors pass unnecessary `O_RDWR` write capability to spawned `pi` and `tasks sh` child processes

- **Locations**:
  - `internal/state/lock.go:26-40` (`openLock`) and `internal/state/lock.go:108-124` (`Lock.Lend`)
  - `internal/cli/launch.go:210-223` (`runLaunchTask`)
  - `internal/cli/command_sh.go:75-85` (`shellTask`)
- **Rationale**: `openLock` opens `.git/tasks/*.lock` files with `os.O_CREATE|os.O_RDWR|syscall.O_NOFOLLOW|syscall.O_NONBLOCK` (`lock.go:27`), and `Lock.Lend()` duplicates the same open file description (`syscall.Dup`) and passes it to child processes via `ExtraFiles` (fds 3/4 in `launch.go:223` for `pi`, fd 3 in `command_sh.go:84` for `tasks sh`). Even when a spawned `pi` process runs inside a path-based filesystem sandbox restricting writes to `.git/tasks/`, an already-open `O_RDWR` file descriptor lets the child write arbitrary bytes to or truncate the lock file. On both supported platforms (`darwin` and `linux`), `flock(2)` supports both `LOCK_EX` and `LOCK_SH` on `O_RDONLY` file descriptors.
- **Recommended fix**: Open lock files in `openLock` with `os.O_CREATE|os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK` (mode `0600`) so lent lock descriptors carry read/flock capability without write or truncate permission.

### L-3. Native-to-Go slices in `history_paths.go` and `sparse.go` bypass `copyNativeBytes` and `math.MaxInt` bounds checks

- **Locations**:
  - `internal/git/history_paths.go:727-729` (`Repository.HistoryPathsUnsorted`)
  - `internal/git/sparse.go:752,756` (`planSparseIndexWithDiff`) and `internal/git/sparse.go:811-813` (`withSparseMergeFlags`)
- **Rationale**: ADR-0008 requires routing native buffer copies through bounds-checked helpers (`copyNativeBytes`) that verify sizes against `math.MaxInt` and non-nil pointers. Unlike `internal/git/inspect.go:689-700,893-902` and `internal/git/index.go:346-358`, `HistoryPathsUnsorted` casts `C.size_t` values `outCount` and `outLen` directly with `int(outCount)` and `unsafe.Slice((*byte)(unsafe.Pointer(outData)), int(outLen))` without checking `outData != nil` or `<= C.size_t(math.MaxInt)`. Likewise, `planSparseIndexWithDiff` and `withSparseMergeFlags` cast `diff.count`, `item.path_len`, and `candidates.count` directly to `int` for `unsafe.Slice`/`unsafe.String`. While not practically reachable before OOM on 64-bit platforms, it violates the ADR-0008 cgo boundary invariant and would allow integer narrowing/negative slice lengths on 32-bit builds.
- **Recommended fix**: Use `copyNativeBytes(unsafe.Pointer(outData), uint64(outLen), "historical paths")` in `HistoryPathsUnsorted` and validate `outCount`, `diff.count`, `item.path_len`, and `candidates.count` against `C.size_t(math.MaxInt)` (and non-nil pointers when count > 0) before creating `unsafe.Slice`/`unsafe.String`.

### L-4. Unbounded C stack recursion in `task_walk_changed_merge_attrs` on deeply nested Git trees

- **Location**: `internal/git/merge_integration.go:67-135` (`task_walk_changed_merge_attrs`), invoked via `Repository.MergeWouldKeepTree` / `Repository.BranchMergeWouldKeepTree` during `tasks cleanup`.
- **Rationale**: When `tasks cleanup` checks effective-merge eligibility for a branch whose tip is not a direct ancestor of its destination, `task_check_changed_merge_attrs` recursively walks changed subtrees in C (`merge_integration.go:114`) without a depth limit (unlike `task_history_visit_subtree` in `internal/git/history_paths.go:479`, which is depth-bounded). An untrusted repository containing a deeply nested changed directory hierarchy (tens of thousands of levels) can exhaust the cgo OS thread stack and crash the process with `SIGSEGV`.
- **Recommended fix**: Enforce an explicit maximum tree depth (for example, 2048 or 4096 matching Git's `max_allowed_tree_depth`) and return a `GIT_ERROR` error when exceeded, or replace recursion with an explicit heap-allocated traversal stack.

### L-5. Unpinned npm transitive installation of `dprint` in PR CI workflow

- **Location**: `.github/workflows/ci.yml:34-37` (`Install dprint`).
- **Rationale**: While GitHub Actions are SHA-pinned via `.github/workflows/actions.lock` and Go modules are verified via `go.sum` and `go mod verify`, the `checks` job installs `dprint@0.65.0` via `npm install --global --prefix "$RUNNER_TEMP/dprint" dprint@0.65.0` without an integrity checksum, lockfile, or `--ignore-scripts`. Impact is limited because `ci.yml` runs with `permissions: contents: read`, `persist-credentials: false`, and no release secrets or OIDC attestation permissions.
- **Recommended fix**: Download the pinned `dprint` release archive directly and verify its SHA-256 checksum (or install with a committed lockfile and integrity verification plus `--ignore-scripts`).

## Areas Audited with No Actionable Vulnerabilities Found

- Release pipeline and provenance verification (`.github/workflows/release.yml`, `bin/check-release-tag`, `bin/package-release`, `bin/publish-release`, `bin/render-release-notes`, `bin/check-changelog`): Top-level `permissions: {}`, strict job privilege separation, `actions.lock` commit pinning, `GOODSIG`-only GPG verification + signed tag name check + `main` reachability + main-branch CI verification, SLSA attestation verification with `--deny-self-hosted-runners`, draft asset SHA-256 verification before publish, and no GitHub Actions expression injection.
- Git configuration include masking, environment hardening, and bare discovery (`internal/git/config_include_policy.go`, `config_environment.go`, `config_hasconfig.go`, `config_parameters.go`, `environment.go`, `discovery_policy.go`): Command-scope `safe.directory` rejected before open/init, ambient `GIT_DIR`/`GIT_WORK_TREE`/`GIT_CONFIG_GLOBAL` etc. blocked, `[include]`/`[includeIf]` masked before native parsing with `include_depth != 0` fail-closed checks and redacted parser errors, and `safe.bareRepository=explicit` enforced.
- Cryptographic signing and merge signature verification (`internal/adapters/signing/signing.go`): No shell invocation for `gpg.ssh.defaultKeyCommand` (`splitCommand` passes argv directly to `exec.Command`), strict `GOODSIG` + exclusive status + `MinimumTrust` enforcement, detached verification (`--verify path -`), and `0600` temp files in `0700` temp directories.
- Path, filename, artifact, and worktree boundaries (`internal/store/*`, `internal/cli/command_artifacts.go`, `internal/cli/worktrees.go`, `internal/git/remove.go`): Strict rejection of `/`, `\`, `..`, `.git`, `.gitattributes`, NUL, and C0/C1 control characters in titles, artifact names, and topic branches; `O_NOFOLLOW` directory/file checks in `store` and `state`; atomic rollback on archive/rename; CAS ref transactions.
- Terminal control-sequence sanitization (`internal/terminal/plain.go`, `internal/tail/render.go`, `internal/cli/render.go`): C0/C1 control characters and 7-bit/8-bit escape sequences stripped on interactive TTY paths while preserving raw output when piped or when `--raw`/`--json` is requested.
- Native C hot paths (`internal/git/encoding.go`, `index.go`, `inspect.go`, `config_environment.go`, `history_lookup.go`, `merge_driver_safety.go`): Checked allocation arithmetic, clean error-path deallocation, Darwin `libiconv` mutex serialization, and zero `C.GoBytes` 32-bit narrowing casts.

## Audit Verification

- Audited revision: `5addfd8fbd20a665b9542a3c3b8a57617da80045` (clean working tree, read-only static audit).
- Inspected all tracked non-test source files (`cmd/`, `internal/` Go and C/cgo, `bin/`, `.github/workflows/`, `docs/adrs/`) and cross-checked relevant security/policy tests.
- Automated tests (`bin/test`) were not executed as part of this static audit.

## Closed (2026-12-02T10:28:14Z)

Split all findings from this security audit into focused implementation tasks:

- `TASKS-196`: Harden config.Load against FIFOs, special devices, and oversized files (finding M-1)
- `TASKS-197`: Use state.ReadRegular after external hooks, editors, and SSH signing (finding M-2)
- `TASKS-198`: Close repository discovery-to-open TOCTOU and symlink .git ownership gap in internal/git (finding L-1)
- `TASKS-199`: Open task lock files O_RDONLY so lent descriptors cannot write or truncate lock files (finding L-2)
- `TASKS-200`: Harden internal/git cgo slice bounds checks and tree-walk recursion depth (findings L-3 and L-4)
- `TASKS-201`: Pin dprint installation in CI workflow with SHA-256 verification (finding L-5)

No findings were rejected or deferred.
