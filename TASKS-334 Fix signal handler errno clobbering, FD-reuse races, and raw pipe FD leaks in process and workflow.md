# TASKS-334: Fix signal handler errno clobbering, FD-reuse races, and raw pipe FD leaks in process and workflow

Status: merged
Topic: rust

## Description

## Description

Audit of `unsafe` on `rust` (`ca93c1f`) identified soundness and correctness bugs in the signal-handling self-pipes in `src/process.rs` and `src/cli/workflow.rs`, plus a minor POSIX threading issue in `src/cli/mod.rs`.

## Scope & Required Changes

- **Save and restore `errno` in signal handlers**:
  - `src/process.rs`: `interactive_signal_handler` calls `libc::write` without preserving `errno`.
  - `src/cli/workflow.rs`: `watch_stop_handler` and `watch_winch_handler` call `libc::write` without preserving `errno`.
  - Save `errno` on entry and restore it before returning in all signal handlers so interrupted syscalls never observe a clobbered OS error.
- **Eliminate FD-reuse race on `Drop`**:
  - Both `InteractiveSignalGuard::drop` (`src/process.rs`) and `WatchSignalGuard::drop` (`src/cli/workflow.rs`) clear the wake FD slot / restore `sigaction` and immediately `libc::close(self.write_fd)`. If a signal handler on another thread already loaded the FD number before teardown and another thread opens a new FD that reuses that number, the handler can write a stray byte into an unrelated file descriptor.
  - Eliminate this race (for example, by using a lazily initialized process-lifetime self-pipe whose FDs remain valid for the life of the process, or an equivalent design that never closes an FD a running signal handler could still hold).
- **Synchronize `WatchSignalGuard`**:
  - `WatchSignalGuard` (`src/cli/workflow.rs`) currently has no mutex or refcount; overlapping or nested installs overwrite `WATCH_WAKE_WR_FD` and corrupt saved `old_*` dispositions. Add synchronization (matching or unifying with `InteractiveSignalGuard`).
- **Eliminate raw `done_r`/`done_w` FD leaks in `src/process.rs`**:
  - Replace raw `i32` `done_r`/`done_w` pipe descriptors and manual `libc::close` calls in `run_interactive_inner` and `run_piped_stdin_interactive` with RAII `OwnedFd` / `std::io::PipeReader` & `PipeWriter` so panics cannot leak FDs.
- **Use `pthread_sigmask` in `reraise_signal`**:
  - In `src/cli/mod.rs` (`reraise_signal`), use `libc::pthread_sigmask` instead of `libc::sigprocmask` so signal unblocking is well-defined in multi-threaded processes.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add unit/integration tests covering concurrent or repeated `InteractiveSignalGuard` / `WatchSignalGuard` install/drop cycles and signal delivery without corrupting `errno` or leaking descriptors.
