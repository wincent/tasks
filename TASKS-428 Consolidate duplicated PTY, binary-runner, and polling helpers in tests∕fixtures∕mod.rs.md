# TASKS-428: Consolidate duplicated PTY, binary-runner, and polling helpers in tests/fixtures/mod.rs

Status: merged

## Description

Origin: `TASKS-407` (Finding 7 and Finding 8 `signing.rs` helper overlap), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

Several integration test files duplicate PTY, binary-runner, polling, and `ssh-keygen` setup that belongs in `tests/fixtures/mod.rs` per `docs/adrs/0011-test-suite-architecture-and-isolation.md`:

- `tests/integration/command_editor.rs:23-71` shadows `fixtures::run_tasks_ui_pty` and `run_tasks_stdout_pty` solely to pass `rows: 40, disable_onlcr: false`.
- `tests/integration/launch_lifecycle.rs:51-71` manually reimplements `fixtures::run_tasks_stdout_pty`.
- `tests/integration/launch_lifecycle.rs:184-224,266-300`, `tests/integration/presentation.rs:674-732` (`run_split_tty`), and `tests/integration/show_glow.rs:230-261` duplicate split-PTY spawn/drain boilerplate (with `launch_lifecycle.rs` and `presentation.rs` using raw `read_to_end` instead of `drain_pty_master`).
- `tests/integration/output.rs:518-529` hand-rolls a `try_wait` polling loop instead of `fixtures::wait_until`.
- `tests/integration/checkout_worktree_sh.rs:25-45`, `tests/integration/output.rs:22-39`, `tests/integration/parallel.rs:37-40`, and `tests/integration/show_glow.rs:27-45` duplicate thin binary/task wrappers.
- `tests/integration/signing.rs:215` invokes `Command::new("ssh-keygen")` directly instead of sharing a helper alongside `fixtures::generate_ssh_ed25519_keypair` (`tests/fixtures/mod.rs:350`).

## Fix Approach

- Consolidate safe shared helpers (`run_tasks_piped`, `wait_child_exit`, a split-PTY spawn/drain helper using `drain_pty_master`, configurable PTY rows/onlcr or options where needed, and shared `ssh-keygen` invocation) in `tests/fixtures/mod.rs`, preserving `#![deny(unsafe_code)]` on `tests/integration.rs` and `tests/fixtures/mod.rs` and keeping all `unsafe` POSIX FFI confined to `tests/common/mod.rs` per `docs/adrs/0014-unsafe-rust-posture.md`.
- Delete shadowing and duplicated wrappers across `command_editor.rs`, `launch_lifecycle.rs`, `presentation.rs`, `show_glow.rs`, `output.rs`, `checkout_worktree_sh.rs`, `parallel.rs`, and `signing.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
