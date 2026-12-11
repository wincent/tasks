# TASKS-357: Harden FIFO --body-file and read_bounded_stream tests against macOS hang

Status: merged

## Description

## Problem

`cargo test` hung indefinitely inside `test_empty_body_rejection_and_fifo_body_file_across_commands` (`tests/command_editor_parity.rs`) on macOS while running `tasks comment 1 --body-file <tmp>/note-0.fifo`:

- Sampling the test binary (`command_editor_parity`) showed the FIFO writer thread had already written its 18-byte payload (`"FIFO comment note\n"`), closed the write end, and exited, while the test thread waited in `Child::wait_with_output`.
- `lsof` confirmed zero processes held the write end of `note-0.fifo` open, while the `tasks` child held FD `3r` on `note-0.fifo` at offset `0t18`.
- Sampling the `tasks` child showed it blocked indefinitely in `read()` inside `safe_fs::read_bounded_stream` -> `Take<File>::read_to_end`, having read the 18 bytes and waiting forever for an EOF that never arrived.
- Opening and closing `note-0.fifo` for writing externally immediately delivered EOF and allowed the test and suite to pass.

This matches the macOS XNU `fifo_open`/`fifo_close` race where a writer that opens `O_WRONLY`, writes a small payload, and closes immediately during the reader's `open(O_RDONLY)` handshake can leave the reader's socket without `SS_CANTRCVMORE`, causing subsequent `read()` calls to block forever even with zero writers open.

Separately, all three FIFO-writer test sites also use an unguarded blocking `OpenOptions::new().write(true).open(&fifo)` inside `std::thread::spawn` followed by `writer.join().unwrap()`: if the reader fails or exits before opening the FIFO, the writer thread and `join()` hang forever.

## Affected Locations

- `tests/command_editor_parity.rs` (`test_empty_body_rejection_and_fifo_body_file_across_commands`, `note-{idx}.fifo` loop)
- `tests/cli_parity.rs` (`task-body.fifo` in the `--body-file` FIFO test)
- `src/safe_fs.rs` (`read_bounded_stream` unit tests for `body.fifo` and `big.fifo`)
- `tests/common/mod.rs` (shared test harness helpers, including `make_fifo`)

## Desired Outcome

1. Investigate and reproduce the macOS FIFO lost-EOF hang in a tight stress loop so the fix is verified empirically rather than guessed.
2. Check whether `safe_fs::read_bounded_stream` itself has any macOS-specific open/read quirk worth hardening, or whether the race is purely in the test writer handshake (or both).
3. Consolidate the FIFO writer test pattern into a shared helper in `tests/common/mod.rs` (reused by `tests/command_editor_parity.rs`, `tests/cli_parity.rs`, and `src/safe_fs.rs`) that:
   - Avoids the macOS XNU `fifo_open`/`fifo_close` lost-EOF race cleanly without flaky sleeps or losing test coverage of real FIFO reads.
   - Cannot deadlock `writer.join()` if the reader exits or errors before opening the FIFO (for example, via non-blocking `O_WRONLY | O_NONBLOCK` retry/cancellation on drop or explicit bounded coordination).
   - Preserves ADR-0011 test isolation and ADR-0014 `unsafe` confinement (`unsafe` restricted to `tests/common/mod.rs` if any POSIX flags/helpers are needed).

## Verification

- Run a tight stress loop of the hardened FIFO tests (hundreds of iterations on macOS) and confirm zero hangs.
- Run `bin/test`, `bin/vet`, and `bin/check-format`.
