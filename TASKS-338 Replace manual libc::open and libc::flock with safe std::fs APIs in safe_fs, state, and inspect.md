# TASKS-338: Replace manual libc::open and libc::flock with safe std::fs APIs in safe_fs, state, and inspect

Status: active
Topic: rust

## Description

## Description

Audit of `unsafe` on `rust` (`ca93c1f`) found that manual `libc::open` + `from_raw_fd`/`close` wrappers and all `libc::flock` calls in `src/safe_fs.rs`, `src/state.rs`, and `src/inspect.rs` can be replaced with safe `std::fs` APIs available on `rust-version = "1.95"` without adding dependencies. This also eliminates missing interior-NUL path checks in `src/state.rs` and `src/inspect.rs`.

## Scope & Required Changes

- **Replace `libc::open` in `src/safe_fs.rs`**:
  - Replace `libc::open` + `File::from_raw_fd` / `OwnedFd::from_raw_fd` in `open_regular_file`, `open_regular_truncate`, `open_regular_append`, and `open_worktree_root_dir` with `std::fs::OpenOptions` + `OpenOptionsExt::custom_flags` / `.mode(...)` (and `OwnedFd::from(file)` for `open_worktree_root_dir`), preserving exact `SafeFsError` mappings (`NotFound`, `NotRegularFile` on `ELOOP`/`EISDIR`/`ENXIO`/`EOPNOTSUPP`, interior-NUL rejection) and `O_NONBLOCK` clearing.
- **Replace `libc::open` and `libc::flock` in `src/state.rs`**:
  - Replace `libc::open` + `File::from_raw_fd` in `open_lock_file`, `probe_lock_mode`, `LockProbeCache::held`, and `sync_directory` with `OpenOptions` + `OpenOptionsExt` (note: `open_lock_file` opens `O_RDONLY | O_CREAT`, so keep `libc::O_CREAT` in `custom_flags` alongside `.read(true)` and `.mode(0o600)` rather than `.create(true)`). This also closes the missing interior-NUL check in these 4 functions.
  - Replace all 7 `libc::flock` call sites (`try_flock`, `unlock_flock`, `probe_lock_mode`, `flock_nonblock`) with safe `File::try_lock()`, `File::try_lock_shared()`, and `File::unlock()` (stabilized in Rust 1.89), retrying safely on `io::ErrorKind::Interrupted` and preserving `LockError::Busy` vs `LockError::Io` semantics and inode-identity checks.
  - Keep `libc::dup` in `StateLock::lend` (intentionally non-`FD_CLOEXEC`, unlike `File::try_clone()`).
- **Replace `libc::open` + `libc::close` in `src/inspect.rs`**:
  - Replace `open_dir_checked` with `OpenOptions::new().read(true).custom_flags(...)`, preserving `O_DIRECTORY | O_NONBLOCK` (plus `O_NOFOLLOW` when `no_follow` is true) and closing its missing interior-NUL check.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Verify all existing lock-lending, FIFO/symlink/socket refusal, and `inspect` directory-permission tests pass unchanged.
