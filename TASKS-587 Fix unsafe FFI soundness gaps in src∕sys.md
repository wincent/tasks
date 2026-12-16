# TASKS-587: Fix unsafe FFI soundness gaps in src/sys

Status: active

## Description

### Problem

An audit of `src/sys/` (and its callers/tests) identified four verified `unsafe` soundness and ABI gaps under ADR-0014 (`docs/adrs/0014-unsafe-rust-posture.md`):

1. **Undefined Behavior via `dirent::d_name` reference creation (`src/sys/fs.rs:350`, `src/sys/fs.rs:394`)**: Both `dir_fd_is_empty` and `read_dir_entry_names` call `CStr::from_ptr((*entry).d_name.as_ptr())`. Invoking `<[c_char]>::as_ptr(&self)` forms an intermediate Rust shared reference `&[libc::c_char; N]` (`N = 1024` on macOS, `256` on Linux) over `entry: *mut libc::dirent`. Because `readdir(3)` returns pointers into a tightly packed variable-length directory buffer sized by `d_reclen`, `&[c_char; N]` can span past the end of `DIR`'s heap allocation (immediate UB under Rust's dereferenceable reference rules) or over uninitialized bytes.
2. **Variadic `syscall` ABI mismatch on Linux (`src/sys/fs.rs:487`)**: `renameat_noreplace` under `#[cfg(target_os = "linux")]` calls `libc::syscall(libc::SYS_renameat2, ...)` passing 32-bit `RawFd` (`c_int`) and `libc::RENAME_NOREPLACE` (`c_uint`) directly to variadic `libc::syscall(num: c_long, ...) -> c_long`. On 64-bit Linux targets (notably musl's `va_arg(ap, long)` and `aarch64` AAPCS64), passing 32-bit integers where `c_long` is extracted is a variadic ABI mismatch (C11 7.16.1.1p2 UB).
3. **Multithreaded FD-reuse race in unit test (`src/sys/process.rs:678`)**: Step 5 of `adopt_inherited_fd_rejects_non_fifo_and_read_only_without_closing` closes a pipe and calls `unsafe { adopt_inherited_fd(closed_raw) }.unwrap_err()` in a multithreaded `cargo test` process. Because POSIX recycles the lowest available FD number immediately, a sibling test thread allocating a pipe/FIFO between `drop(closed_w)` and `adopt_inherited_fd(closed_raw)` can have its live descriptor mutated (`FD_CLOEXEC`), adopted, and dropped/closed on panic (double-close I/O-safety UB).
4. **Incomplete `# Safety` contract on `adopt_inherited_fd` (`src/sys/process.rs:383-402`)**: The doc comment claims unconditionally that passing a closed, non-FIFO, or read-only `fd >= 3` fails closed without adopting or closing it. In a multithreaded process, both a closed `fd >= 3` and a non-FIFO/read-only `fd >= 3` that another thread can concurrently close and reuse violate I/O safety due to TOCTOU reallocation as a writable pipe/FIFO.

### Desired behavior

- **Fix `dirent::d_name` pointer projection (`src/sys/fs.rs:350`, `src/sys/fs.rs:394`)**:
  - Replace `(*entry).d_name.as_ptr()` with `(&raw const (*entry).d_name).cast::<libc::c_char>()` at both sites (supported on this crate's Rust 2024 / MSRV `1.100.1`).
  - Update both `// SAFETY:` comments to state that `&raw const` avoids creating a Rust `&[libc::c_char; N]` reference over a variable-length `dirent` record while preserving `entry`'s provenance for `CStr::from_ptr`.
- **Fix Linux `SYS_renameat2` variadic argument widening (`src/sys/fs.rs:483-496`)**:
  - Keep `libc::syscall(libc::SYS_renameat2, ...)` (preserving ADR-0014 and glibc/musl/uclibc compatibility without requiring newer libc symbol versions).
  - Widen the integer variadic arguments to `c_long` / `c_ulong`: `old_dir.as_fd().as_raw_fd() as libc::c_long`, `new_dir.as_fd().as_raw_fd() as libc::c_long`, and `libc::RENAME_NOREPLACE as libc::c_ulong` (or `libc::c_long`), leaving `libc::SYS_renameat2`, `old_name.as_ptr()`, and `new_name.as_ptr()` unchanged.
  - Annotate the cast block with `#[allow(clippy::unnecessary_cast)]` (matching existing precedent at `src/sys/fs.rs:241` and `src/sys/mod.rs:126`) so both 32-bit and 64-bit Linux compile cleanly under `-D warnings`. Do not use `c_long::from(...)` (`From<u32> for i32` does not exist on 32-bit Linux and `i32::from(i32)` triggers `clippy::useless_conversion`).
  - Update the `// SAFETY:` comment to document variadic `libc::syscall(c_long, ...)` argument widening rather than citing `renameat2(int, ..., unsigned int)`.
- **Remove the racy closed-FD probe from the multithreaded unit test (`src/sys/process.rs:671-682`)**:
  - Delete step 5 (`closed_r`/`closed_w` drop + `adopt_inherited_fd(closed_raw)`) from `adopt_inherited_fd_rejects_non_fifo_and_read_only_without_closing`, leaving a brief comment pointing to `tests/integration/detached_ready_fd.rs` for subprocess-isolated closed-FD (`EBADF`) coverage.
  - In `tests/integration/detached_ready_fd.rs` (`detached_ready_fd_adoption_rejects_uninherited_before_repo_discovery`), tighten the closed-FD stderr assertions so they verify the `EBADF` error path specifically (e.g., checking `io::Error::from_raw_os_error(libc::EBADF).to_string()` or asserting absence of `"not a pipe or FIFO"` / `"not open for writing"`), rather than matching only the generic `"invalid readiness descriptor"` prefix.
- **Tighten `adopt_inherited_fd` `# Safety` documentation and caller comments (`src/sys/process.rs`, `src/main.rs`)**:
  - Update `pub unsafe fn adopt_inherited_fd` (`src/sys/process.rs:383-402`) to require that for any `fd >= 3`, no other thread may concurrently open, close, or reallocate `fd` for the entire duration of the call (e.g., single-threaded process startup before spawning threads or opening descriptors, or the caller holding `fd` open across the call so the kernel cannot recycle its descriptor number). State the three valid cases (remains closed under single-threaded execution; remains open as non-FIFO/non-writable while held open by caller; exclusively owned open writable pipe/FIFO transferred to returned `File`), explicitly noting that passing a closed or concurrently-closeable `fd >= 3` in a multithreaded process is I/O-safety UB, and that `fd < 3` is always rejected before any syscall.
  - Update the internal `// SAFETY:` comment on `libc::fcntl(fd, libc::F_GETFD)` (`src/sys/process.rs:406-407`) to reference this no-concurrent-reuse precondition.
  - Update the live-FD unit-test `// SAFETY:` comments (`src/sys/process.rs:571`, `591`, `607`, `632`) to note that the test holds the handle open across the call so `fd` cannot be concurrently closed or reused.
  - Update the sole production caller comment in `src/main.rs:26-33` to explicitly state that `main` is still single-threaded at the point of `adopt_inherited_ready_fd`.

### Invariants

- Do not widen `#![allow(unsafe_code)]` scope or move any `unsafe` outside `src/sys/` and `src/main.rs`.
- Preserve all existing runtime error messages and exit behavior for `dir_fd_is_empty`, `read_dir_entry_names`, `renameat_noreplace`, and `adopt_inherited_fd`.

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Note in the summary whether the `#[cfg(target_os = "linux")]` branch in `src/sys/fs.rs` was compiled on Linux or only reviewed on macOS (CI on `ubuntu` will compile-check and lint the Linux branch).
