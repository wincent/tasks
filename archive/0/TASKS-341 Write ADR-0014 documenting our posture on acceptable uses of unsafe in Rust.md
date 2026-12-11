# TASKS-341: Write ADR-0014 documenting our posture on acceptable uses of unsafe in Rust

Status: merged
Topic: rust

## Description

## Description

Record our architectural posture on `unsafe` Rust on the `rust` branch as `docs/adrs/0014-unsafe-rust-posture.md` so future contributors and agents have a clear, durable policy on when `unsafe` is allowed, when it must be avoided, and what invariants and review/lint standards apply.

## Scope & Required Changes

- **Create `docs/adrs/0014-unsafe-rust-posture.md`** (matching existing ADR structure in `docs/adrs/`, e.g. `0013-rust-and-gitoxide-port.md`, with unwrapped single-line Markdown paragraphs and list items):
  - **Context**: Summarize why `tasks` on Rust (`edition = "2024"`, MSRV `1.95`) uses `libc` directly under our practical minimal-dependency policy (ADR-0005 / ADR-0013) and the audit findings that motivated an explicit policy.
  - **Disallowed uses of `unsafe`**:
    - No `unsafe` for memory/data-structure micro-optimization, `transmute`, raw slice/pointer arithmetic, lifetime/borrow-checker circumvention (including pointer-to-`usize` smuggling across closures), or `unsafe impl Send`/`Sync`.
    - No `unsafe` reimplementing capabilities already available safely in `std` at our MSRV (e.g. `OpenOptionsExt`, `File::try_lock*`/`unlock`, `std::io::pipe`, `std::io::IsTerminal`, `File::try_clone`).
    - No unsound safe wrappers (safe functions must uphold memory and I/O safety for all possible inputs; e.g. never expose a safe `from_raw_fd`-style API over arbitrary `i32`).
  - **Acceptable narrow scope**:
    - Direct POSIX/`libc` FFI where `std` has no safe equivalent and adding a wrapper crate is unjustified under ADR-0005/ADR-0013: directory-FD `*at` syscalls (`openat`, `mkdirat`, `fstatat`, `unlinkat`, `symlinkat`), process/session/signal/terminal control (`setsid`, `pre_exec`, `waitid(WNOWAIT)`, `poll`, `kill`, `sigaction`/`pthread_sigmask`/`raise`, `TIOCGWINSZ`, `dup`/`dup2`), `geteuid`/`access`/`fcntl(O_NONBLOCK)`, `localtime_r`/`tzset`, and centralized test-only PTY/FIFO helpers.
  - **Mandatory discipline for every `unsafe` site**:
    - Isolate `unsafe` behind small, safe, RAII-backed abstractions (`OwnedFd`/`File`/`PipeReader`/`PipeWriter`, NUL-validated `CString` paths, checked syscall return values before `from_raw_fd`).
    - Signal handlers must be strictly async-signal-safe, save and restore `errno`, and never race with `close()` on wake FDs.
    - Enforce `// SAFETY:` documentation via Clippy (`undocumented_unsafe_blocks`) and verify invariants hold in code review.
  - **Consequences & cross-references**: Reference ADR-0005, ADR-0008 (security trust boundaries), and ADR-0013 (Rust/gitoxide port).

## Verification

- Run `bin/check-format` (and `bin/format` if needed) to verify Markdown formatting and link consistency.
