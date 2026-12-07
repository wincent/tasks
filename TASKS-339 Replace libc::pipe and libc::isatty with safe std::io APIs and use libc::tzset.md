# TASKS-339: Replace libc::pipe and libc::isatty with safe std::io APIs and use libc::tzset

Status: active
Topic: rust

## Description

## Description

Audit of `unsafe` on `rust` (`ca93c1f`) found manual `libc::pipe` + `fcntl(FD_CLOEXEC)` + `libc::read`/`libc::close` helpers, a manual `libc::isatty` wrapper, and a hand-written `unsafe extern "C" { fn tzset(); }` declaration that can be simplified using safe `std::io` APIs available on `rust-version = "1.95"` and existing `libc` bindings.

## Scope & Required Changes

- **Replace `libc::isatty` with `std::io::IsTerminal`**:
  - In `src/main.rs`, replace `is_terminal_fd(stdin.as_raw_fd())` (and stdout/stderr) with `stdin.is_terminal()`, `stdout.is_terminal()`, and `stderr.is_terminal()`.
  - In `src/terminal.rs`, remove `unsafe { libc::isatty(fd) == 1 }` (remove unused `is_terminal_fd`/`is_terminal`/`color_enabled` helpers or update them to use `std::io::IsTerminal` on `AsFd` types).
- **Replace `libc::pipe` + `fcntl(FD_CLOEXEC)` + manual `libc::read`/`libc::close` with `std::io::pipe()`**:
  - Replace manual pipe creation and raw FD management in `src/process.rs` (`create_nonblocking_cloexec_pipe`, plus raw `libc::read`/`libc::close` on pipe FDs), `src/cli/workflow.rs` (`create_pipe_cloexec`, `create_done_pipe`, `WatchSignalGuard::install`/`drain_pipe`), and `tests/cli_parity.rs` (closed stdout pipe test) with `std::io::pipe()` (stabilized in Rust 1.87; sets `O_CLOEXEC` atomically via `pipe2` on Linux and returns RAII `PipeReader`/`PipeWriter` supporting safe `Read::read`).
  - Retain `fcntl(F_GETFL`/`F_SETFL, O_NONBLOCK)` only where non-blocking I/O on the pipe is required.
- **Clean up `tzset` FFI in `src/transactions.rs`**:
  - Replace the hand-declared `unsafe extern "C" { fn tzset(); }` in `local_offset_minutes` with `libc::tzset()` (verifying it compiles cleanly on supported Unix targets) and document the safety invariants around `tzset()`/`localtime_r()` (no concurrent `TZ` mutation).

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Verify detached readiness reporting, interactive signal forwarding, watch/parallel completion pipes, broken-pipe CLI handling, and local timezone commit signatures all pass.
