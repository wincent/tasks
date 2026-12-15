# ADR-0014: Posture on acceptable uses of unsafe Rust

## Status

Accepted.

## Context

`tasks` is implemented in Rust (`edition = "2024"`, MSRV `1.100.1`) under a practical minimal-dependency policy ([ADR-0005](0005-minimize-dependency-footprint.md), [ADR-0013](0013-rust-and-gitoxide-architecture.md)). Rather than pulling in high-level Unix wrapper crates such as `nix` or `rustix`, the codebase calls `libc` directly for POSIX primitives that the Rust standard library does not expose safely, including directory-FD `*at` syscalls for TOCTOU-free filesystem isolation ([ADR-0008](0008-security-trust-boundaries.md)), process-group and signal handling, direct `execve`, terminal geometry queries, local timezone offset lookup, and test PTY/FIFO fixtures.

An audit of `unsafe` usage across `src/` and `tests/` showed why an explicit policy is needed. Alongside legitimate POSIX FFI, the audit identified avoidable `unsafe` patterns that should not persist or spread: raw `libc` calls reimplementing APIs already stabilized in `std` prior to our MSRV (normal file `open`, `flock`, `pipe`, `isatty`, `dup`/`F_DUPFD_CLOEXEC`, all available safely since Rust `1.95` or earlier), a safe function exposing `from_raw_fd` over an arbitrary `i32`, signal handlers writing to wake pipes without saving and restoring `errno` or preventing races with `close()`, unchecked C-string byte buffers and raw `i32` descriptor lifecycles, duplicated inline PTY/FIFO `unsafe` blocks in tests, and missing `// SAFETY:` justifications.

## Decision

Treat `unsafe` Rust as a narrowly scoped, compiler-enforced FFI boundary for POSIX syscalls that lack safe `std` equivalents, never as a general-purpose escape hatch, and enforce uniform encapsulation, signal-safety, and documentation invariants across every remaining `unsafe` site.

### Disallowed uses of `unsafe`

- Do not use `unsafe` for memory or data-structure micro-optimization, `std::mem::transmute`, raw slice or pointer arithmetic, or lifetime or borrow-checker circumvention (including smuggling pointers as `usize` across closure or thread boundaries), reinforcing the performance bar in [ADR-0006](0006-periodic-technical-debt-sweeps.md).
- Do not write manual `unsafe impl Send` or `unsafe impl Sync`, with one narrow exception: immutable pre-built `execve` `argv`/`envp` pointer tables (`PreparedExec` in `src/sys/process.rs`). Those NULL-terminated pointer arrays must be constructed before `fork` so the `CommandExt::pre_exec` closure remains strictly async-signal-safe (zero post-`fork` allocations) while owning the payload directly instead of smuggling pointers as `usize`. This carve-out requires that `PreparedExec` own all backing `CString` heap allocations without subsequent mutation, reallocation, or interior mutability, and declare pointer-table fields before their backing `CString` vectors so Rust drops them in safe order.
- Do not use `unsafe` to reimplement capabilities already available safely in `std` at our MSRV (`1.100.1`), including `OpenOptionsExt` (`custom_flags`, `mode`) for normal file opens (raw `libc::open` is disallowed except for search-only directory opens with `O_PATH` on Linux / `O_SEARCH` on macOS in `sys::open_dir_search`, which `std::fs::OpenOptions` cannot express because it always sets an access mode such as `O_RDONLY`/`O_WRONLY`/`O_RDWR`), `File::try_lock` / `File::try_lock_shared` / `File::unlock` for `flock`, `std::io::pipe` for pipes, `std::io::IsTerminal` for TTY detection, and `File::try_clone` (or `OwnedFd::try_clone`) for descriptor duplication.
- Do not write unsound safe wrappers. Every safe function must uphold memory safety and I/O safety for all possible caller inputs; never expose a safe `from_raw_fd`-style API over an arbitrary `i32`. Accept `OwnedFd` / `File` / `BorrowedFd` instead, or make the FFI boundary `unsafe fn` with explicit caller preconditions.

### Acceptable narrow scope

Permit `unsafe` only for direct POSIX/`libc` FFI where `std` provides no safe equivalent at our MSRV (`1.100.1`) and adding a wrapper crate is unjustified under [ADR-0005](0005-minimize-dependency-footprint.md) and [ADR-0013](0013-rust-and-gitoxide-architecture.md):

- Directory-FD `*at` syscalls, search-only directory anchoring, and directory-FD iteration required for symlink-safe filesystem operations ([ADR-0008](0008-security-trust-boundaries.md)): `open` strictly for search-only directory opens (`O_PATH` on Linux, `O_SEARCH` on macOS via `sys::open_dir_search`), `openat`, `mkdirat`, `fstatat`, `readlinkat`, `unlinkat`, `symlinkat`, `renameat`, atomic no-replace renames (`renameatx_np` with `RENAME_EXCL` on macOS and `SYS_renameat2` with `RENAME_NOREPLACE` on Linux via `sys::renameat_noreplace`), `linkat`, and `fdopendir`/`readdir`/`rewinddir`/`closedir`.
- Process, session, signal, and terminal control: `setsid`, `CommandExt::pre_exec`, direct `execve` (via `PreparedExec` to preserve `ENOEXEC` without `execvp`'s `/bin/sh` fallback), `waitid` (`WNOWAIT`), `poll`, `kill`, `sigaction`, `sigprocmask`, `pthread_sigmask`, `raise`, `ioctl` (`TIOCGWINSZ`), and `dup2` where exact descriptor targeting cannot be expressed through `File::try_clone` or `Stdio`.
- Miscellaneous POSIX queries and descriptor flags without safe `std` wrappers: `geteuid`, `access`, `fstat` (for validating an unowned raw descriptor before adoption), and `fcntl` (such as `O_NONBLOCK`, `F_GETFL`, and `FD_CLOEXEC` updates on existing descriptors).
- Local timezone offset lookup: `localtime_r` and one-time `tzset` initialization (serialized via `std::sync::Once`).
- Centralized, test-only PTY, FIFO, and process/FD harness helpers (`openpty`, `mkfifo`, `tcgetattr`/`tcsetattr`, signaling, and inherited-FD setup) isolated in `tests/common/mod.rs` rather than repeated inline across test files.

### Centralized boundary and compiler enforcement

- Isolate all production POSIX/`libc` FFI implementations inside the dedicated internal `src/sys` module (`src/sys/mod.rs`, `src/sys/fs.rs`, `src/sys/process.rs`, and `src/sys/signal.rs`), exposing small, safe, RAII-backed `pub(crate)` wrappers to the rest of the crate.
- Enforce the production boundary at compile time with crate-wide `#![deny(unsafe_code)]` in both `src/lib.rs` and `src/main.rs`, restricting module-level `#[allow(unsafe_code)]` strictly to `pub(crate) mod sys` and `#[cfg(test)] pub(crate) mod test_common` (which maps to `tests/common/mod.rs`). The sole `unsafe` call site outside `src/sys` is the single documented `#[allow(unsafe_code)]` invocation of `unsafe fn tasks::cli::adopt_inherited_ready_fd` (re-exported from `sys::adopt_inherited_fd`) at process startup in `src/main.rs`, which adopts the numeric `--ready-fd` inherited across `exec` from the parent launcher before opening any other descriptors and passes the owned `std::fs::File` into `CliContext::detached_ready_file`; safe `pub fn tasks::cli::run_cli` never adopts raw numeric descriptors.
- Isolate all integration-test `unsafe` code exclusively in `tests/common/mod.rs`, enforced via `#![deny(unsafe_code)]` at every integration crate root (`tests/integration.rs`, governing all `tests/integration/*.rs` submodules, and standalone `tests/state_bare_relative_paths.rs`) and in `tests/fixtures/mod.rs` (with `#[allow(unsafe_code)]` allowed only on `mod common;` in `tests/integration.rs`).

### Mandatory discipline for every `unsafe` site

- Isolate every `unsafe` block behind a small, safe, RAII-backed abstraction. Transfer newly created file descriptors immediately into `OwnedFd`, `File`, `PipeReader`, or `PipeWriter` only after checking that the syscall return value is non-negative, validate paths through NUL-checked `CString` before passing raw pointers to C APIs, check syscall error returns before reading output structs or descriptors, and pass `OwnedFd` or `BorrowedFd` across internal interfaces instead of raw `i32`.
- Keep signal handlers (and `CommandExt::pre_exec` closures between `fork` and `exec`) strictly async-signal-safe. Signal handlers must save and restore `errno` around any syscall they invoke and must never race with `close()` on wake file descriptors (synchronize teardown by restoring prior handlers or masking the signals before closing descriptors, or otherwise guarantee a running handler cannot write to a closed or reused descriptor).
- Document every `unsafe` block and `unsafe impl` with a `// SAFETY:` comment (and every `unsafe fn` with a `# Safety` section) stating the exact preconditions and invariants that make the operation sound. Enforce this mechanically with Clippy's `undocumented_unsafe_blocks` lint (`bin/vet`) and verify that the stated invariants actually hold during code review and periodic sweeps ([ADR-0006](0006-periodic-technical-debt-sweeps.md)).

## Consequences

`tasks` preserves its minimal direct dependency footprint ([ADR-0005](0005-minimize-dependency-footprint.md), [ADR-0013](0013-rust-and-gitoxide-architecture.md)) and fail-closed POSIX filesystem and process boundaries ([ADR-0008](0008-security-trust-boundaries.md)) while keeping `unsafe` code small, centralized, compiler-enforced, auditable, and free of avoidable soundness bugs, redundant `libc` wrappers, and signal/FD races.

The trade-offs are maintaining small internal POSIX wrappers in `src/sys/` and shared test harness helpers in `tests/common/mod.rs` instead of depending on crates such as `nix` or `rustix`, periodically retiring `libc` call sites as `std` adds safe equivalents at future MSRVs, and applying stricter lint and review scrutiny whenever an FFI boundary is added or modified.
