# ADR-0014: Posture on acceptable uses of unsafe Rust

## Status

Accepted.

## Context

`tasks` is implemented in Rust (`edition = "2024"`, MSRV `1.95`) under a practical minimal-dependency policy ([ADR-0005](0005-minimize-dependency-footprint.md), [ADR-0013](0013-rust-and-gitoxide-port.md)). Rather than pulling in high-level Unix wrapper crates such as `nix` or `rustix`, the codebase calls `libc` directly for POSIX primitives that the Rust standard library does not expose safely, including directory-FD `*at` syscalls for TOCTOU-free filesystem isolation ([ADR-0008](0008-security-trust-boundaries.md)), process-group and signal handling, terminal geometry queries, local timezone offset lookup, and test PTY/FIFO fixtures.

A post-port audit of `unsafe` usage across `src/` and `tests/` showed why an explicit policy is needed. Alongside legitimate POSIX FFI, the audit identified avoidable `unsafe` patterns that should not persist or spread: raw `libc` calls reimplementing APIs already available safely in `std` at MSRV `1.95` (`open`, `flock`, `pipe`, `isatty`, `dup`/`F_DUPFD_CLOEXEC`), a safe function exposing `from_raw_fd` over an arbitrary `i32`, signal handlers writing to wake pipes without saving and restoring `errno` or preventing races with `close()`, unchecked C-string byte buffers and raw `i32` descriptor lifecycles, duplicated inline PTY/FIFO `unsafe` blocks in tests, and missing `// SAFETY:` justifications.

## Decision

Treat `unsafe` Rust as a narrowly scoped FFI boundary for POSIX syscalls that lack safe `std` equivalents, never as a general-purpose escape hatch, and enforce uniform encapsulation, signal-safety, and documentation invariants across every remaining `unsafe` site.

### Disallowed uses of `unsafe`

- Do not use `unsafe` for memory or data-structure micro-optimization, `std::mem::transmute`, raw slice or pointer arithmetic, lifetime or borrow-checker circumvention (including smuggling pointers as `usize` across closure or thread boundaries), or manual `unsafe impl Send` / `unsafe impl Sync` (reinforcing the performance bar in [ADR-0006](0006-periodic-technical-debt-sweeps.md)).
- Do not use `unsafe` to reimplement capabilities already available safely in `std` at our MSRV (`1.95`), including `OpenOptionsExt` (`custom_flags`, `mode`) for file opens, `File::try_lock` / `File::try_lock_shared` / `File::unlock` for `flock`, `std::io::pipe` for pipes, `std::io::IsTerminal` for TTY detection, and `File::try_clone` (or `OwnedFd::try_clone`) for descriptor duplication.
- Do not write unsound safe wrappers. Every safe function must uphold memory safety and I/O safety for all possible caller inputs; never expose a safe `from_raw_fd`-style API over an arbitrary `i32`. Accept `OwnedFd` / `File` / `BorrowedFd` instead, or make the FFI boundary `unsafe fn` with explicit caller preconditions.

### Acceptable narrow scope

Permit `unsafe` only for direct POSIX/`libc` FFI where `std` provides no safe equivalent at our MSRV and adding a wrapper crate is unjustified under [ADR-0005](0005-minimize-dependency-footprint.md) and [ADR-0013](0013-rust-and-gitoxide-port.md):

- Directory-FD `*at` syscalls required for symlink- and TOCTOU-safe filesystem operations ([ADR-0008](0008-security-trust-boundaries.md)): `openat`, `mkdirat`, `fstatat`, `unlinkat`, and `symlinkat`.
- Process, session, signal, and terminal control: `setsid`, `CommandExt::pre_exec`, `waitid` (`WNOWAIT`), `poll`, `kill`, `sigaction`, `pthread_sigmask`, `raise`, `ioctl` (`TIOCGWINSZ`), and `dup`/`dup2` where exact descriptor targeting or non-`CLOEXEC` inheritance cannot be expressed through `File::try_clone` or `Stdio`.
- Miscellaneous POSIX queries and descriptor flags without safe `std` wrappers: `geteuid`, `access`, and `fcntl` (such as `O_NONBLOCK` and `FD_CLOEXEC` updates on existing descriptors).
- Local timezone offset lookup: `localtime_r` and one-time `tzset` initialization (serialized via `std::sync::Once`).
- Centralized, test-only PTY and FIFO helpers (`openpty`, `mkfifo`, and related test harness primitives) shared under `tests/` rather than repeated inline across test files.

### Mandatory discipline for every `unsafe` site

- Isolate every `unsafe` block behind a small, safe, RAII-backed abstraction. Transfer newly created file descriptors immediately into `OwnedFd`, `File`, `PipeReader`, or `PipeWriter` only after checking that the syscall return value is non-negative, validate paths through NUL-checked `CString` before passing raw pointers to C APIs, check syscall error returns before reading output structs or descriptors, and pass `OwnedFd` or `BorrowedFd` across internal interfaces instead of raw `i32`.
- Keep signal handlers (and `CommandExt::pre_exec` closures between `fork` and `exec`) strictly async-signal-safe. Signal handlers must save and restore `errno` around any syscall they invoke and must never race with `close()` on wake file descriptors (synchronize teardown by restoring prior handlers or masking the signals before closing descriptors, or otherwise guarantee a running handler cannot write to a closed or reused descriptor).
- Document every `unsafe` block and `unsafe fn` with a `// SAFETY:` comment stating the exact preconditions and invariants that make the operation sound. Enforce this mechanically with Clippy's `undocumented_unsafe_blocks` lint (`bin/vet`) and verify that the stated invariants actually hold during code review and periodic sweeps ([ADR-0006](0006-periodic-technical-debt-sweeps.md)).

## Consequences

`tasks` preserves its minimal direct dependency footprint ([ADR-0005](0005-minimize-dependency-footprint.md), [ADR-0013](0013-rust-and-gitoxide-port.md)) and fail-closed POSIX filesystem and process boundaries ([ADR-0008](0008-security-trust-boundaries.md)) while keeping `unsafe` code small, auditable, and free of avoidable soundness bugs, redundant `libc` wrappers, and signal/FD races.

The trade-offs are maintaining small internal POSIX wrappers in `src/` and shared PTY/FIFO helpers in `tests/` instead of depending on crates such as `nix` or `rustix`, periodically retiring `libc` call sites as `std` adds safe equivalents at future MSRVs, and applying stricter lint and review scrutiny whenever an FFI boundary is added or modified.
