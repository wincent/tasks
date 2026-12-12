# TASKS-490: Audit findings: security concerns

Status: closed

## Description

- **Audited commit**: `a24f3875050a469e990deae3eb9207b385c4f8e5`
- **Rust MSRV**: `1.100.1` (`edition = "2024"`, verified in `Cargo.toml`)
- **Standing invariants**: `docs/adrs/0008-security-trust-boundaries.md`, `docs/adrs/0014-unsafe-rust-posture.md`, `docs/adrs/0005-minimize-dependency-footprint.md`
- **Overall posture**: All `#![deny(unsafe_code)]` boundaries, `// SAFETY:` proofs, async-signal-safety guarantees, and `libc` minimal-use posture in `src/sys/`, `src/main.rs`, and `tests/common/mod.rs` are clean and ADR-0014 compliant, with zero `libc` calls replaceable by safe `std` APIs at MSRV `1.100.1`. Four actionable trust-boundary/TOCTOU/FIFO-blocking warnings and 2 defense-in-depth informational items were found.

---

## Actionable Findings

### Medium (Warning)

#### 1. Unowned regular `.git` gitfiles and `.git/` directories are read and probed before ownership / `safe.directory` validation
- **Location**: `src/discovery.rs:1281` (`probe_directory`), `src/discovery.rs:1132-1178` (`probe_git_dir_from_gitfile`), `src/discovery.rs:1180-1208` (`probe_dot_git_dir`)
- **Rationale**: While the `.git` symlink branch in `probe_directory` (lines 1291-1315, tested by `dot_git_symlink_validates_ownership_before_following_target`) validates ownership of `cur`, `.git`, and target before reading, the `ft.is_file()` (line 1283) and `ft.is_dir()` (line 1286) branches do not. An attacker-owned directory with a regular `.git` file `gitdir: /arbitrary/path` causes `probe_git_dir_from_gitfile` to read `.git`, stat `/arbitrary/path`, and open/read `<target>/HEAD`, `<target>/commondir`, and `<target>/gitdir` before Step 3 ownership checks (line 1546), surfacing distinct target-existence/type/size error messages (oracle) and failing with metadata errors before ownership rejection, violating ADR-0008.
- **Recommended fix**: In `probe_directory`, validate ownership (with `safe_directory_allows` fallback on `canon_cur`) of `canon_cur` and `canon_cur.join(".git")` before invoking `probe_git_dir_from_gitfile` or `probe_dot_git_dir`, and inside `probe_git_dir_from_gitfile` validate ownership of the parsed `target_dir` (and `common_dir`) before reading `HEAD`/`commondir`/`gitdir` or statting `objects`/`refs`. Add integration tests mirroring `dot_git_symlink_validates_ownership_before_following_target` for unowned `.git` files and `.git/` directories.

#### 2. Worktree `.gitignore` and `.gitattributes` files are opened by `gix` without `O_NONBLOCK` or size bounds (FIFO hang / unbounded read)
- **Location**: `src/inspect.rs:680-725` (`ReadableDirWalk::visit`), `src/inspect.rs:550-585` (`check_readable_path_directories`), `src/inspect.rs:907-940` (`status_and_index_audit`), and `src/store/commit.rs:803-850` (`validate_mutation_filters`)
- **Rationale**: While `discovery::preflight_excludes_and_attributes` preflights `core.excludesFile`, `core.attributesFile`, and `<commondir>/info/{exclude,attributes}`, in-worktree `.gitignore` and `.gitattributes` files are read directly by `gix-worktree` via `gix_glob::search::pattern::List::from_file` -> `gix_fs::open_read_only_no_follow` (verified in `gix-fs-1.0.0/src/file.rs:40-50,99-112` and `gix-glob-0.30.0/src/search/pattern.rs:48-70`), which opens with `O_NOFOLLOW` only (no `O_NONBLOCK`) and calls unbounded `read_to_end`. A FIFO named `.gitignore` or `.gitattributes` in any walked worktree directory hangs `tasks` (`status`, `list`, `check`, `merge`, `cleanup`, `create`, etc.) in `open(2)`.
- **Recommended fix**: In `ReadableDirWalk::visit` and `check_readable_path_directories`, inspect `.gitignore` and `.gitattributes` inside each already-opened `dir_fd` using `sys::fstatat_nofollow` / `sys::openat_readonly_nofollow` (`O_NONBLOCK | O_NOFOLLOW`) and enforce regular-file + `MAX_CONFIG_BYTES` bounds (ignoring symlinks/directories to match Git, failing closed on FIFOs/devices/oversized files) before calling `self.is_excluded(...)` or proceeding to `gix::Repository::status` / `attributes_only`; apply the same bounded non-blocking preflight along touched path ancestors in `store::commit::validate_mutation_filters` when `AttrSource::WorktreeThenIdMapping` is used.

#### 3. Path-based directory-to-symlink TOCTOU in `check_no_nested_git_repos`
- **Location**: `src/inspect.rs:1271-1293` (`check_no_nested_git_repos`)
- **Rationale**: Pre-removal nested-repository scanning walks subdirectories using path-based `fs::read_dir(&path)` after checking `entry.file_type()`, leaving a directory-to-symlink swap TOCTOU window prior to `fs::remove_dir_all` in `remove_worktree_with_cwd`. Unlike `ReadableDirWalk` in the same module (`src/inspect.rs:635-725`) and `safe_fs::remove_worktree_empty_dir_tree`, a concurrent replacement of a subdirectory with a symlink causes `fs::read_dir` to traverse outside the worktree.
- **Recommended fix**: Rewrite `check_no_nested_git_repos` to walk strictly via directory FDs using `open_dir_checked(root, true)`, `sys::read_dir_entry_names`, `sys::fstatat_nofollow`, and `sys::openat_dir_nofollow` (reusing existing `src/sys/fs.rs` primitives).

#### 4. Parent-directory symlink TOCTOU in `atomic_write_inner` and `ensure_tasks_excluded`
- **Location**: `src/state.rs:485-544` (`atomic_write_inner`), `src/state.rs:111-140` (`ensure_state_dir`), and `src/store/bootstrap.rs:527-575` (`ensure_tasks_excluded`)
- **Rationale**: Parent-directory symlink validation (`fs::symlink_metadata`) is decoupled from subsequent path-based temp-file creation, `fs::rename`, and `open_regular_append`. Unlike `safe_fs::atomic_replace_worktree_file` (which anchors temp creation, `renameat`, and `sync_all` to one `O_DIRECTORY | O_NOFOLLOW` `OwnedFd`), `atomic_write_inner` checks `symlink_metadata(dir)` and then calls path-based `OpenOptions::create_new` and `fs::rename`, and `ensure_tasks_excluded` checks `symlink_metadata(&info_dir)` before path-based reads/appends on `info/exclude`. In shared or `safe.directory` repositories, swapping the state or `info` directory to a symlink between check and use redirects writes/renames.
- **Recommended fix**: In `atomic_write_inner`, open `dir` once with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, then use `sys::openat_create_excl_nofollow`, `sys::renameat`, and `File::from(dir_fd).sync_all()` on that same descriptor; similarly anchor `ensure_tasks_excluded` to an `O_DIRECTORY | O_NOFOLLOW` FD for `info_dir`.

---

### Low / Defense-in-Depth (Info)

#### 5. `run_piped_stdin_interactive` uses `std::process::Command::spawn` instead of direct `execve`
- **Location**: `src/process.rs:523-552` (`run_piped_stdin_interactive`, line 538; called for `glow` from `src/cli/mod.rs:1030`)
- **Rationale**: Spawns the external command via `std::process::Command::new(program).spawn()`, which uses `execvp` and silently falls back to `/bin/sh` on `ENOEXEC`, unlike every other non-hook runner in `src/process.rs` (`run_captured`, `run_interactive_inner`, `run_group_piped_stdout`) which enforce direct `execve` via `sys::spawn_direct_execve` (ADR-0014). Low immediate risk because `glow` is resolved from absolute `$PATH` entries via `find_executable_in_path`, but inconsistent with the module's no-shell-fallback boundary.
- **Recommended fix**: Route `run_piped_stdin_interactive` through `prepare_exec` and `sys::spawn_direct_execve` with `stdin: Stdio::piped()`, `stdout: Stdio::inherit()`, `stderr: Stdio::inherit()`, `new_session: false`.

#### 6. `bin/package-release` follows symlinks and does not enforce `$crate_dir` containment for `license_file`
- **Location**: `bin/package-release:78-92` (line 89)
- **Rationale**: When collecting third-party license texts for `THIRD-PARTY-NOTICES.txt`, `[[ -n "$license_file" && -f "$license_file" ]]` follows symlinks and does not verify that `license_file` stays inside `$crate_dir` (unlike the sibling `find ... -type f` calls which do not follow symlinks). Low immediate risk because dependencies are locked in `Cargo.lock` and reviewed under ADR-0005, but a crate manifest specifying an absolute or `../` `license-file` (or symlink) could pull files outside the crate directory into release archives.
- **Recommended fix**: Reject `license_file` values that are absolute, contain `..` components, or are symlinks (`[[ ! -L "$license_file" ]]`), or canonicalize and assert the resolved path is within canonical `$crate_dir`.

---

## Audit of `unsafe` Boundaries (ADR-0014) and Verified Clean Areas

- **Compiler enforcement**: `#![deny(unsafe_code)]` is active in `src/lib.rs:1`, `src/main.rs:1`, `tests/integration.rs:1`, `tests/fixtures/mod.rs:1`, and `tests/state_bare_relative_paths.rs:1`, with `#[allow(unsafe_code)]` restricted to `src/sys`, `test_common` (`tests/common/mod.rs`), and the single startup `adopt_inherited_ready_fd` call in `src/main.rs:24-34`. `Cargo.toml` enables `clippy::undocumented_unsafe_blocks` (enforced via `-D warnings` in `bin/vet`).
- **`src/main.rs:23-35` & `src/sys/process.rs:416-472` (`adopt_inherited_fd`)**: Clean. Adopted once at startup after validating `ready_fd >= 3`, `F_GETFD`, `fstat(S_IFIFO)`, and `F_GETFL` (`O_WRONLY`/`O_RDWR`) before setting `FD_CLOEXEC` and wrapping in `File::from_raw_fd`.
- **`src/sys/mod.rs` (`errno_ptr`, `terminal_columns_fd`, `local_offset_minutes`)**: Clean. All `// SAFETY:` invariants hold; zero `set_var`/`remove_var` calls exist in `src/` or `tests/`, so `Once`-serialized `tzset()` + `localtime_r` has no env mutation race. No safe `std` equivalents at MSRV `1.100.1`.
- **`src/sys/fs.rs` (`*at` syscalls, `fcntl` `O_NONBLOCK`, `geteuid`, `fdopendir`/`readdir`/`rewinddir`/`closedir`)**: Clean. All FDs checked >= 0 before `OwnedFd`/`File` adoption; NUL-checked `&CStr` inputs; `DirGuard` RAII + `clear_errno()` before `readdir` + error-path FD reclaim on `fdopendir` failure; pipe creation already uses safe `std::io::pipe()`. No safe `std` equivalents at MSRV `1.100.1`.
- **`src/sys/process.rs` (`PreparedExec`, `spawn_direct_execve`, `pre_exec` helpers, `waitid` `WNOWAIT`, `poll`, `kill`, `dup2`, `access`)**: Clean. Sound drop order, strictly async-signal-safe `pre_exec` closures without heap allocation, `waitid(WNOWAIT)` preventing PID recycling races. No safe `std` equivalents at MSRV `1.100.1`.
- **`src/sys/signal.rs` (`InteractiveSignalGuard`, `WatchSignals`, `ErrnoGuard`, handlers)**: Clean. Both handlers save/restore thread-local `errno` via `!Send` `ErrnoGuard`, use lock-free atomics, and write 1 byte to process-lifetime non-blocking `OnceLock` `SelfPipe`s (backed by `std::io::pipe()`) that are never closed. Refcounted `sigaction` install/restore under `SIGNAL_STATE`. No safe `std` equivalents at MSRV `1.100.1`.
- **`tests/common/mod.rs`**: Clean. Test-only PTY/FIFO/signal/inherited-FD helpers; all `// SAFETY:` justifications hold; no safe `std` equivalents at MSRV `1.100.1`.
- **Other verified clean areas**: `src/safe_fs.rs`, `src/state.rs` locking, `src/signing.rs`, `src/config.rs`, `src/store/task.rs`, `src/terminal.rs`, `build.rs`, `src/build_version.rs`, `.github/workflows/{ci,release}.yml`, `bin/check-release-tag`, `bin/publish-release`.

## Closed (2026-12-12T10:56:17Z)

Split all findings into focused implementation tasks:

- `TASKS-495`: Validate ownership before reading unowned regular .git files and .git directories (Finding 1)
- `TASKS-496`: Preflight worktree .gitignore and .gitattributes with O_NONBLOCK and size bounds (Finding 2)
- `TASKS-497`: Anchor atomic_write_inner on a single O_DIRECTORY O_NOFOLLOW descriptor (Finding 4, `src/state.rs` portion)
- `TASKS-498`: Rewrite check_no_nested_git_repos to walk strictly via O_NOFOLLOW directory descriptors (Finding 3)
- `TASKS-501`: Harden store bootstrap: FD-anchor and fsync ensure_tasks_excluded, fix open config skew, and preflight init obstructions (Finding 4, `src/store/bootstrap.rs` portion, deduplicated with `TASKS-491` Finding 6)
- `TASKS-502`: Route run_piped_stdin_interactive through prepare_exec and spawn_direct_execve (Finding 5)
- `TASKS-503`: Enforce non-symlink crate_dir containment for license_file in bin/package-release (Finding 6)

Rejected/deferred: None.
