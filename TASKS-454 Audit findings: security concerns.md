# TASKS-454: Audit findings: security concerns

Status: closed

## Description

- **Audited commit**: `55e1ca0953b0b2fa67491daac9321424a455da28`
- **Rust MSRV**: `1.100.1` (`edition = "2024"`, verified in `Cargo.toml`)
- **Standing invariants**: `docs/adrs/0008-security-trust-boundaries.md`, `docs/adrs/0014-unsafe-rust-posture.md`, `docs/adrs/0005-minimize-dependency-footprint.md`
- **Overall posture**: Strong baseline. All `#![deny(unsafe_code)]` boundaries, `// SAFETY:` invariants, async-signal-safety guarantees, minimal-dependency constraints, external filter/merge-driver refusals, and TTY sanitization invariants hold well. Six concrete, verified hardening gaps were identified (3 medium-severity warnings, 1 low/defense-in-depth warning, 2 informational/low-impact items), all fixable in-tree without adding dependencies.

---

## Actionable Findings

### Medium (Warning)

#### 1. Unpreflighted `core.excludesFile`, `core.attributesFile`, `<commondir>/info/exclude`, and `<commondir>/info/attributes` handed to blocking/unbounded `gix` file opens
- **Location**: `src/discovery.rs:1615-1695`, `src/discovery.rs:1765-1865` (`open_fail_closed`, `build_gix_config_from_records`); also `src/discovery.rs:2008-2051` (`prospective_worktree_config`) and `src/transactions.rs:741-783` (`evaluate_branch_config`)
- **Rationale**: `open_fail_closed` preflights `<commondir>/config`, `config.worktree`, and every `[include]`/`[includeIf]` target through `safe_fs::read_bounded_regular_file` (`O_NONBLOCK`, `O_NOFOLLOW` for local/worktree scopes, 8 MiB cap). However, `build_gix_config_from_records` passes `core.excludesFile` and `core.attributesFile` verbatim (after `~` expansion) into `gix::config::File`, and never preflights those targets or `<commondir>/info/exclude` and `<commondir>/info/attributes`. Verified in `gix 0.91.0` (`gix-attributes-0.38.0/src/search/attributes.rs:38`, `gix-ignore-0.25.0/src/search.rs:57-68`, `gix-glob/src/search/pattern.rs:49-68`), `repo.attributes_only(...)` and `repo.excludes(...)` open these paths with `follow_symlinks = true` via plain blocking `std::fs::File::open` and unbounded `read_to_end`. A hostile checkout (e.g., extracted archive or `safe.directory`-approved repo) pointing `core.excludesFile` / `core.attributesFile` or `.git/info/{exclude,attributes}` at a FIFO, `/dev/zero`, or an oversized file will block indefinitely or OOM during status, merge, worktree checkout, or task commit preflight, bypassing ADR-0008's non-blocking bounded regular-file boundary.
- **Recommended fix**: Before returning `OpenedRepository` from `open_fail_closed` (and before applying `build_gix_config_from_records` in `merge_would_keep_tree` / `evaluate_branch_config`), preflight the effective `core.excludesFile` and `core.attributesFile` values (stripping any `:(optional)` prefix, ignoring `NotFound`, using `no_follow = matches!(rec.scope, ConfigScope::Local | ConfigScope::Worktree)` and `MAX_CONFIG_BYTES`) as well as `<commondir>/info/exclude` and `<commondir>/info/attributes` (`no_follow = true`, `MAX_CONFIG_BYTES`, ignoring `NotFound`) via `safe_fs::read_bounded_regular_file`. Add integration tests with FIFO and oversized targets in `tests/integration/discovery.rs`.

#### 2. Path-based parent-directory symlink TOCTOU in `TaskStore::sync_checked_out_worktree_spec` (`u.create_only == false`) and `install_alias_rename`
- **Location**: `src/store/commit.rs:560-569` (`sync_checked_out_worktree_spec`), `src/store/commit.rs:720-748` (`ensure_worktree_parent_dirs`), `src/store/commit.rs:975-1101` (`install_alias_rename`)
- **Rationale**: For `u.create_only == true`, `sync_checked_out_worktree_spec` uses `safe_fs::write_worktree_file_durable`, which traverses parent directories via `openat(O_DIRECTORY | O_NOFOLLOW)` and creates the file via `openat(O_CREAT | O_EXCL | O_NOFOLLOW)`. For `u.create_only == false` (used by `commit_changes`, `commit_status_for_topic`, `commit_task_update`, and non-alias `rename_task`), it instead calls path-based `ensure_worktree_parent_dirs` (`fs::symlink_metadata` + `fs::create_dir`) followed by path-based `batch.atomic_write` / `batch.atomic_write_with_mode` (`src/state.rs:485-544`, which only checks the leaf parent via `symlink_metadata` before `OpenOptions::create_new` + `fs::rename`). Likewise, `install_alias_rename` performs `OpenOptions::create_new`, `fs::hard_link`, `fs::symlink_metadata`, and `fs::remove_file` on raw paths (`root.join(...)`). Because preflight (`preflight_worktree_parents` at line 270) runs before external GPG/SSH signing (`create_tasks_commit` at line 478), swapping an intermediate directory inside `tasks/` to a symlink causes writes, hard links, or unlinks to escape the worktree. (Leaf symlink replacement at `u.path` is already safe and tested in `src/store/commit.rs:1259-1302`; the gap is intermediate parent-directory traversal.)
- **Recommended fix**: Add minimal `renameat` (and `linkat` for `install_alias_rename`) wrappers in `src/sys/fs.rs` and expose a directory-FD-anchored atomic-replace helper in `src/safe_fs.rs` (walk parents via `openat_dir_nofollow`, create temp file via `openat_create_excl_nofollow`, `set_permissions`/`sync_all`, `renameat` within the verified `parent_fd`, `fsync` the parent directory FD). Use it for `u.create_only == false` in `sync_checked_out_worktree_spec`, and anchor `install_alias_rename` on a verified `parent_fd` without adding dependencies.

#### 3. `open_dir_checked` drops the `O_NOFOLLOW` directory FD before `symlink_metadata("<dir>/.")` and `fs::read_dir`
- **Location**: `src/inspect.rs:550-633` (`check_readable_path_directories`), `src/inspect.rs:639-713` (`open_dir_checked`, `visit_readable_dir`)
- **Rationale**: `open_dir_checked` opens `path` with `O_DIRECTORY | O_NONBLOCK | O_NOFOLLOW`, immediately drops the descriptor (`drop(dir)` at line 649), and then calls path-based `fs::symlink_metadata(path.join("."))` (line 651). `visit_readable_dir` then calls path-based `fs::read_dir(&full)` (line 674) and recurses by joining raw paths (`root.join(rel)`). `check_readable_path_directories` likewise uses `fs::symlink_metadata(&full)` before calling `open_dir_checked(&full, true)`. Swapping a worktree subdirectory to a symlink between `open_dir_checked` and `symlink_metadata(path.join("."))` or `fs::read_dir(&full)` bypasses `O_NOFOLLOW`, violating ADR-0008's prohibition on `lstat`/check-to-open symlink TOCTOU windows.
- **Recommended fix**: Keep the opened directory `OwnedFd` alive in `visit_readable_dir` and `check_readable_path_directories` using existing `src/sys/fs.rs` helpers (`openat_dir_nofollow` with `O_NONBLOCK` added for defense-in-depth, `fstatat_nofollow(&dir_fd, c".")` to verify `+x` traversal on the opened FD, and `read_dir_entry_names(&dir_fd)`), eliminating path-based re-opens and symlink races.

---

### Low / Defense-in-Depth (Warning)

#### 4. `open_fail_closed` does not validate `gix::Repository::workdir()` when `resolved_workdir` is `None` (`core.worktree` + `Trust::Enforced(Full)`)
- **Location**: `src/discovery.rs:1711-1735` (`open_fail_closed`)
- **Rationale**: `open_fail_closed` opens `gix::ThreadSafeRepository::open_opts` with `.with_enforced_trust(gix::sec::Trust::Full)`. Verified in `gix 0.91.0` (`gix-0.91.0/src/open/repository.rs:424-498`), `RepositoryTrust::Enforced(Full)` skips `gix`'s own `core.worktree` ownership check. Post-open verification at `src/discovery.rs:1728-1731` only checks `repo.workdir()` when `resolved_workdir` is `Some(_)`. When `resolved_workdir` is `None` (e.g., opening a bare-layout gitdir or running from inside `.git/` where `.git/config` sets `core.bare = false` and `core.worktree = /other/user/dir`), `repo.workdir()` silently points to an unowned directory even though `opened.work_dir` is `None`. Today production code checks `opened.work_dir` and avoids `WorktreeThenIdMapping` on bare opens, preventing active exploitation, but `gix` internals (`repo.attributes_only` / `repo.excludes` in `gix-0.91.0/src/repository/attributes.rs:64,95,141`) still pass `self.workdir().unwrap_or(self.git_dir())` as the stack root, leaving a latent trust-boundary gap if future callers invoke `gix` worktree APIs directly.
- **Recommended fix**: In `open_fail_closed` (`src/discovery.rs:1728-1731`), when `resolved_workdir` is `None` and `repo.workdir()` returns `Some(wd)`, validate ownership of `wd` against `check_owner` and `safe_directory_allows` (or fail closed when `core.worktree` introduces an unexpected worktree for an inside-`.git` / bare open).

---

### Informational / Low Impact (Info)

#### 5. Unbounded line/file reads in `src/tail.rs` and `src/store/bootstrap.rs` (plus dead `TooLarge` arms in `scan.rs` / `topics.rs`)
- **Location**: `src/tail.rs:92-94` (`open_validated_tail_session`), `src/tail.rs:161-165` (`ActivityTracker::poll_at`), `src/tail.rs:942-944` & `1007-1009` (`tail_session_file`), `src/store/bootstrap.rs:540-559` (`ensure_tasks_excluded`), `src/store/scan.rs:311-320` (`read_task_entry`), `src/store/topics.rs:254-278` (`working_topics`)
- **Rationale**: `src/cli/workflow/sessions.rs:549-566` caps Pi session header reads to `MAX_SESSION_HEADER_BYTES` (64 KiB) via `.take(MAX_SESSION_HEADER_BYTES).read_until(b'\n', ...)`, and `src/cli/workflow/launch.rs:58` caps streaming JSON event lines to 1 MiB. By contrast, `src/tail.rs` calls unbounded `read_until(b'\n', ...)` on both the session header and subsequent records, allowing a corrupted or multi-hundred-megabyte newline-free session file to exhaust memory. Separately, `src/store/bootstrap.rs:540` (`ensure_tasks_excluded`) reads `<common_dir>/info/exclude` via unbounded `open_regular_file` + `read_to_end`, even though line 554 matches `SafeFsError::TooLarge` (unreachable because `open_regular_file` never returns `TooLarge`; same unreachable `TooLarge` arms in `src/store/scan.rs:314` and `src/store/topics.rs:267`).
- **Recommended fix**: Cap session header reads in `src/tail.rs:92,942` to `MAX_SESSION_HEADER_BYTES` (64 KiB) matching `sessions.rs:564`, and switch `ensure_tasks_excluded` (`src/store/bootstrap.rs:540`) to `read_bounded_regular_file(&exclude, true, MAX_CONFIG_BYTES)` (and apply a generous cap to `read_task_entry` / `working_topics` or remove the dead `TooLarge` arms if unbounded ticket reads are intentional).

#### 6. `probe_directory` follows a `.git` symlink to a regular file prior to ownership validation
- **Location**: `src/discovery.rs:1284-1289` (`probe_directory`), `src/discovery.rs:1129-1175` (`probe_git_dir_from_gitfile`)
- **Rationale**: When running inside an attacker-owned directory whose `.git` entry is a symlink pointing to a regular file, `probe_directory` calls `fs::metadata(&dot_git)` and `probe_git_dir_from_gitfile(&dot_git, cur, false)` (opening the symlink target with `no_follow = false` and reading up to 64 KiB) before `open_fail_closed` Step 3 checks ownership of `cur`, `.git`, and its target. Because `read_bounded_regular_file` uses `O_NONBLOCK` + `fstat` regular-file checks + 64 KiB cap and redacts file contents from errors, this cannot block on FIFOs or directly leak file bytes; however, it deviates from ADR-0008's strict pre-read ownership order and emits distinct error strings (`non-regular .git file`, `oversized .git file`, `invalid .git file`) that expose basic file-type/size metadata about arbitrary victim-readable symlink targets before ownership rejection.
- **Recommended fix**: Pass the ownership/policy predicate into discovery (or check ownership of `cur` and `.git` via `lstat` before calling `probe_git_dir_from_gitfile` with `no_follow = false`) while preserving early non-blocking rejection of FIFOs/non-regular `.git` and `HEAD` entries tested in `tests/integration/discovery.rs:1021-1130`.

---

## Audit of `unsafe` Boundaries (ADR-0014) and `libc` Usage at MSRV `1.100.1`

### Compiler-enforced boundaries
- `#![deny(unsafe_code)]` is active at every crate/test root: `src/lib.rs:1`, `src/main.rs:1`, `tests/integration.rs:1`, `tests/state_bare_relative_paths.rs:1`, and `tests/fixtures/mod.rs:1`.
- `#[allow(unsafe_code)]` appears strictly at the four ADR-0014-sanctioned sites: `src/lib.rs:15` (`pub(crate) mod sys`), `src/lib.rs:206` (`#[cfg(test)] pub(crate) mod test_common`), `src/main.rs:24` (single startup `adopt_inherited_ready_fd` call), and `tests/integration.rs:3` (`mod common`). No `unsafe` code exists anywhere else in `src/` or `tests/`.

### Verification of `// SAFETY:` invariants and async-signal safety
- **`src/main.rs:23-35` & `src/sys/process.rs:416-471` (`adopt_inherited_fd` / `take_startup_detached_ready_fd`)**: Sound. Executed once at process startup before opening descriptors `>= 3`, restricted to hidden `__run-detached` with valid parsed args and `fd >= 3`; validates open FD (`F_GETFD`), pipe/FIFO type (`fstat` `S_IFIFO`), and writability (`F_GETFL` `O_WRONLY`/`O_RDWR`) before setting `FD_CLOEXEC` and wrapping in `File::from_raw_fd`, failing closed without closing unowned descriptors.
- **`src/sys/process.rs:15-79` (`PreparedExec`, `unsafe impl Send`/`Sync`)**: Sound and matches ADR-0014's explicit carve-out. Owns all backing `CString` heap allocations without mutation or interior mutability, declares pointer-table fields before backing `Vec<CString>` fields for safe drop order, and executes `libc::execve` without post-`fork` allocation.
- **`src/sys/process.rs:129-256` (`pre_exec` closures)**: Strictly async-signal-safe; calls only `setsid`, `dup2`, `fcntl`, `sigemptyset`, `sigaddset`, `sigaction`, `sigprocmask`, `execve`, and `io::Error::last_os_error()` (non-allocating OS error repr).
- **`src/sys/signal.rs`**: Strictly async-signal-safe. Both `stop_signal_handler` and `winch_signal_handler` save and restore thread-local `errno` via `!Send` `ErrnoGuard`, use lock-free atomics, and write 1 byte to process-lifetime `OnceLock<SelfPipe>` non-blocking wake pipes that are never closed (eliminating handler-vs-`close()` FD-reuse races).
- **`src/sys/mod.rs:110-141` (`local_offset_minutes`)**: Sound. Verified zero `std::env::set_var`/`remove_var` calls across the entire repository; `tzset()` is serialized via `std::sync::Once`; `edition = "2024"` makes env mutation `unsafe`.
- **`src/sys/fs.rs` & `tests/common/mod.rs`**: All `*at`, `fdopendir`/`readdir`/`closedir`, `openpty`, `mkfifo`, `tcgetattr`/`tcsetattr`, `ioctl`, `poll`, `kill`, `raise`, and `fcntl` sites validate inputs (`CStr`, `AsFd`/`BorrowedFd`, `pid > 0`, `pgid > 1`, `sig > 0`, `mode as libc::c_uint` for variadic `openat`), clear `errno` before `readdir`, reclaim FDs on `fdopendir` failure, and immediately wrap newly created FDs in RAII handles (`OwnedFd`/`File`).

### Replaceability of `libc` calls by safe `std` APIs at MSRV `1.100.1`
- Audited every unique `libc::*` call across `src/` and `tests/` (`openat`, `mkdirat`, `fstatat`, `readlinkat`, `unlinkat`, `symlinkat`, `fdopendir`, `readdir`, `rewinddir`, `closedir`, `fcntl`, `geteuid`, `ioctl`, `localtime_r`, `tzset`, `__error`/`__errno_location`/`__errno`/`___errno`, `access`, `dup2`, `execve`, `fstat`, `kill`, `poll`, `setsid`, `waitid`, `pthread_sigmask`, `raise`, `sigaction`, `sigaddset`, `sigemptyset`, `sigprocmask`, `write`, `openpty`, `mkfifo`, `tcgetattr`, `tcsetattr`).
- **Result**: Zero `libc` calls are replaceable by safe `std` APIs at MSRV `1.100.1`. All previously flagged capabilities (`OpenOptionsExt`, `File::try_lock`/`try_lock_shared`/`unlock`, `std::io::pipe`, `std::io::IsTerminal`, `File::try_clone`/`OwnedFd::try_clone_to_owned`) are already implemented via safe `std` APIs.

---

## Verified Non-Issues (Audited & Confirmed Sound)
- **External merge drivers & filters (`src/sparse_merge.rs`, `src/worktrees.rs`, `src/inspect.rs`, `src/store/commit.rs`, `src/discovery.rs`)**: `[filter.*]` sections are stripped from `gix`'s config snapshot, `drivers: Vec::new()` is passed to `gix-filter` and `gix-merge`, `UnknownEncoding::Fail` is set, and external merge/filter drivers are preflight-refused.
- **Interactive TTY output sanitization (`src/terminal.rs`, `src/cli/mod.rs`, `src/cli/workflow/`, `src/tail.rs`)**: `terminal::plain` strips all C0/DEL/C1 control characters and escape sequences except `\n` and `\t`, and every TTY output path routes repository-, task-, and session-controlled strings through `Presentation` or `terminal::plain`.
- **Subprocess execution & `PATH` resolution (`src/process.rs`, `src/signing.rs`, `src/cli/workflow/hooks.rs`, `src/cli/workflow/editor.rs`, `src/build_version.rs`)**: `resolve_executable_path` and `find_executable_in_path` skip empty and relative `PATH` entries; `spawn_direct_execve` prevents `execvp`'s silent `/bin/sh` fallback on `ENOEXEC`; `signing.rs` uses private `0o700` temp dirs and `0o600` `O_CREAT|O_EXCL` temp files and validates OpenPGP/X.509/SSH verification outputs fail-closed; `hooks.rs` honors empty `core.hooksPath` as disabled and scrubs ambient `GIT_*` env vars.
- **Dependency footprint (`Cargo.toml`)**: Only `gix` (minimal features), `libc`, `serde`, `serde_json` (plus dev-dep `tempfile`), fully compliant with ADR-0005.

## Closed (2026-12-11T16:54:12Z)

Split all findings into focused implementation tasks:

- `TASKS-459`: Preflight core.excludesFile, core.attributesFile, and info exclude/attributes before gix opens (Finding 1)
- `TASKS-460`: Anchor sync_checked_out_worktree_spec and install_alias_rename on verified directory FDs (Finding 2)
- `TASKS-461`: Keep O_NOFOLLOW directory FD open across open_dir_checked and readable-dir traversal (Finding 3)
- `TASKS-464`: Harden discovery workdir validation, pre-read .git symlink ownership, and GIT_CONFIG_NOSYSTEM parsing (Findings 4 and 6, grouped with `TASKS-455` Finding 8)
- `TASKS-465`: Bound tail header and info/exclude reads, drop unreachable TooLarge arms, and narrow test-only/redundant store exports (Finding 5, grouped with `TASKS-457` Findings 4 and 6 partial)

Rejected/deferred: None.
