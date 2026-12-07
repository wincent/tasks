# TASKS-323: Fix non-UTF-8 argv panic, SafeFS FIFO/socket/ELOOP handling, config path, query +date parsing, build_version, and GIT_CONFIG_GLOBAL=/dev/null

Status: merged
Topic: rust

## Description

Resolve cross-cutting low-level parity issues across `src/main.rs`, `src/safe_fs.rs`, `src/config.rs`, `src/query.rs`, `src/build_version.rs`, and `src/discovery.rs` compared to Go (`main` @ `6a04a0e`).

## Scope & Required Changes

- **Non-UTF-8 CLI arguments (`src/main.rs:8`)**: Use `std::env::args_os()` instead of `std::env::args()` so invalid UTF-8 bytes in argv (e.g. `--body` with non-UTF-8 bytes) return a clean exit-1 error (`tasks: task text must be UTF-8`) instead of panicking with exit code 101 and a Rust backtrace.
- **SafeFS socket/`ELOOP` & FIFO `--body-file` (`src/safe_fs.rs:36-97`)**: In `open_regular_file`, map `libc::EOPNOTSUPP` (Unix domain sockets) to `NotRegularFile`, and only map `libc::ELOOP` to `NotRegularFile` when `no_follow == true` (so symlink loops when `no_follow == false` report `too many levels of symbolic links`). Include the byte limit in `SafeFsError::TooLarge(u64)` and align diagnostic wording (`not a regular file`, `file exceeds maximum size of {n} bytes`). Add a bounded stream reader helper for user-supplied `--body-file` inputs that supports FIFOs, named pipes, and shell process substitution (`<(...)` / `/dev/fd/*`) while rejecting directories and enforcing the 8 MiB read cap.
- **Config path cleaning (`src/config.rs:17`)**: Normalize redundant path separators and `.` segments in `config_path` (matching Go's `filepath.Join`) so uncleaned `XDG_CONFIG_HOME` / `HOME` values produce clean diagnostic paths.
- **Query date/count parsing (`src/query.rs:438`)**: Reject leading `+` in `parse_calendar_period` and `parse_updated` by requiring `bytes().all(|b| b.is_ascii_digit())` before integer parsing, and align the relative-count overflow cap with Go's `time.Duration` bound.
- **Build version parity (`src/build_version.rs:129-165`)**: Append `+dirty` (SemVer build metadata matching Go `debug.ReadBuildInfo`) instead of `-dirty` at lines 147 and 165, and return `"(devel)"` in `fallback_version` when Git metadata is absent (non-git dir / unborn repo) and `TASKS_RELEASE_VERSION` is unset. Keep existing intentional improvements (strict `vMAJOR.MINOR.PATCH` release tag filtering and nested non-git subdirectory isolation). Update `tests/build_version.rs`.
- **`GIT_CONFIG_GLOBAL=/dev/null` (`src/discovery.rs:574`)**: Treat `/dev/null` passed via `GIT_CONFIG_GLOBAL` (standard Git idiom for isolating global config) as an empty config source instead of rejecting it as a non-regular Git config include.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add targeted unit/integration tests for non-UTF-8 argv, symlink-to-socket and symlink-loop config files, FIFO `--body-file`, uncleaned `XDG_CONFIG_HOME`, `updated: +202` / `+5.days.ago` / overflow, `+dirty` & `(devel)` build versions, and `GIT_CONFIG_GLOBAL=/dev/null`.

## Merged (2026-12-07T09:38:33Z)

Merged into `rust` at `08ddfcd9bb13718b223fccd082998bcdc1ec1fbb`.
