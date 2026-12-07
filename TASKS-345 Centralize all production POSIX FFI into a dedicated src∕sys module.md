# TASKS-345: Centralize all production POSIX FFI into a dedicated src/sys module

Status: merged
Topic: rust

## Description

## Description

A final sweep of `unsafe` on `rust` (`850cf4c`) confirmed that all soundness issues are resolved, but production `unsafe` is still spread across 7 files (`src/process.rs`, `src/safe_fs.rs`, `src/cli/workflow.rs`, `src/cli/mod.rs`, `src/terminal.rs`, `src/transactions.rs`, plus `src/state.rs` which is already covered by TASKS-343). Centralizing all production POSIX/`libc` FFI into a dedicated internal `src/sys` module makes the entire `unsafe` surface easy to audit in one place and eliminates duplicated `reset_child_signals`, `poll`, `setsid`, and `fcntl(O_NONBLOCK)` blocks.

## Scope & Required Changes

- **Create a dedicated `src/sys` module** (e.g. `src/sys/mod.rs` with focused submodules such as `fs.rs`, `process.rs`, `signal.rs`, or a clean equivalent) owning all production `libc` FFI behind small, safe, RAII-backed wrappers:
  - **Filesystem & FD flags (from `src/safe_fs.rs`, `src/process.rs`, `src/cli/workflow.rs`)**: `*at` syscall wrappers (`openat` dir/create-excl, `mkdirat`, `fstatat_nofollow`, `unlinkat`, `symlinkat`), `geteuid()`, and a single shared `set_nonblocking(&impl AsFd, bool)` helper replacing all 4 duplicated `fcntl(F_GETFL/F_SETFL, O_NONBLOCK)` blocks.
  - **Process, session & descriptor control (from `src/process.rs`, `src/cli/workflow.rs`, `src/cli/mod.rs`)**: `PreparedExec` + `spawn_direct_execve`, `is_executable_access` (`access(X_OK)`), `configure_new_session` / `configure_detached_child` `pre_exec` helpers (reusing `reset_child_signals` instead of duplicating it in `start_detached_worker`), `wait_child_nowait`, `poll` helpers, `signal_pid` / `signal_process_group` / `process_group_alive`, `redirect_stderr_to` (`dup2`), and `pub(crate) unsafe fn adopt_inherited_fd(fd: i32) -> Result<File, String>`.
  - **Signals (from `src/process.rs`, `src/cli/mod.rs`)**: `ErrnoGuard`, `InteractiveSignalGuard`, `WatchSignals`, and `reraise_signal`.
  - **Terminal & timezone leaves (from `src/terminal.rs`, `src/transactions.rs`)**: `terminal_columns_fd` (`ioctl(TIOCGWINSZ)`) and `local_offset_minutes` (`tzset` + `localtime_r`).
- **Migrate all callers**:
  - Update `src/safe_fs.rs`, `src/terminal.rs`, `src/transactions.rs`, `src/process.rs`, `src/cli/workflow.rs`, and `src/cli/mod.rs` to call `crate::sys::*`, preserving all existing public APIs and behavior.
  - Leave `src/state.rs` untouched (covered by TASKS-343) so both tasks remain conflict-free.
  - Preserve accurate `// SAFETY:` comments on every `unsafe` block and `# Safety` docs on any `unsafe fn` inside `src/sys`.

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
- Confirm via `rg '\bunsafe\b' src/` that production `unsafe` outside `src/sys/` is eliminated from `safe_fs.rs`, `terminal.rs`, `transactions.rs`, `process.rs`, and `cli/` (except at most a thin delegation to `sys::adopt_inherited_fd` if `DetachedReadyReporter::from_raw_fd_validated` remains a `pub unsafe fn` in `cli/workflow.rs`).
