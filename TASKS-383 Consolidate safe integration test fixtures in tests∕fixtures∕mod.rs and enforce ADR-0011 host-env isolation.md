# TASKS-383: Consolidate safe integration test fixtures in tests/fixtures/mod.rs and enforce ADR-0011 host-env isolation

Status: active

## Description

Split from `TASKS-361` (#2 Rust test portions, and #5) (Test suite audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `tests/common/mod.rs` (must remain strictly POSIX FFI helpers per ADR-0014)
- `tests/*.rs` (22 files with copy-pasted `run_git`, `clean_env`, `test_sig_env`, `invoke_cli`, `init_repo`/`init_tasks_repo`, `write_executable`, `wait_until`, `TestEnv`/`TestRepo`)
- `tests/output_parity.rs:129-130,171-172,222-223,694-695` (actively calling `.env_remove("GIT_CONFIG_NOSYSTEM")` and `.env_remove("GIT_CONFIG_GLOBAL")`)
- `tests/parallel_parity.rs:558,759,807,869,984,1043`, `tests/presentation_parity.rs:637`, `tests/cli_parity.rs:1301-1515,2096,2200,2229`
- `DiscoveryEnv` literals omitting `git_config_nosystem: true`: `tests/command_editor_parity.rs:51,1550`, `tests/coverage_holes.rs:400,547`, `tests/e2e_full_port.rs:241`, `tests/pi_launcher_workflows.rs:95`, `tests/presentation_parity.rs:76`, `tests/show_glow.rs:51`, `tests/state_locking_parity.rs:127`, `tests/status_parity.rs:84`, `src/store/mod.rs:3707`
- Unit-test git helpers missing env scrubbing: `src/cli/workflow.rs:8281`, `src/inspect.rs:1304`, `src/store/history.rs:693,715,757`, `src/store/mod.rs:3672,3720`
- `docs/adrs/0011-test-suite-architecture-and-isolation.md`, `docs/adrs/0014-unsafe-rust-posture.md`

## Problem

Test fixture helpers are copy-pasted across 22 integration test files, causing widespread ADR-0011 host-environment isolation drift: setting `GIT_CONFIG_PARAMETERS="'commit.gpgsign=true' 'gpg.program=/nonexistent-gpg'"` breaks 11 test binaries (61 tests), and setting `XDG_CONFIG_HOME` (with `tasks/config.yml` `terminal.status: false`) or `TASKS_TERMINAL_STATUS=off` breaks `parallel_parity::test_parallel_real_pty_watch_and_sigint_clean_termination`. Additionally, `tests/output_parity.rs` explicitly removes `GIT_CONFIG_NOSYSTEM` and `GIT_CONFIG_GLOBAL` on `tasks` subprocesses, and 10 `DiscoveryEnv` literals omit `git_config_nosystem: true`.

## Fix Approach

- Keep `tests/common/mod.rs` strictly confined to POSIX FFI helpers (`open_pty`, `make_fifo`, signaling, inherited-FD spawning, process guards) per ADR-0014; do not widen `#[allow(unsafe_code)]`.
- Create a safe shared integration fixture module `tests/fixtures/mod.rs` starting with `#![deny(unsafe_code)]` (Cargo ignores subdirectories under `tests/` as test targets) exporting canonical isolated `run_git`, `clean_env`, `test_sig_env`, `tasks_cmd`, `invoke_cli`, `init_tasks_repo`, `write_executable`, `wait_until`, `read_pid_file`, and a shared launcher `TestEnv`.
- Ensure every `git` and `tasks` command builder unconditionally sets `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, and temp `HOME`/`XDG_CONFIG_HOME`, and strips `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_INDEX_FILE`, `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`, `GIT_CONFIG_SYSTEM`, `TMUX`, `NO_COLOR`, and `TASKS_TERMINAL_STATUS` before applying test-specific overrides.
- Migrate duplicated helpers in `tests/*.rs` to `mod fixtures;` (keeping `#![deny(unsafe_code)]` on every `tests/*.rs`), fix `tests/output_parity.rs`, set `git_config_nosystem: true` in all `DiscoveryEnv` test literals, and scrub `GIT_DIR`/`GIT_WORK_TREE`/`GIT_CONFIG_PARAMETERS`/`GIT_CONFIG_COUNT` in the unit-test `git` helpers in `src/`.

## Verification

- `bin/test`
- `GIT_CONFIG_PARAMETERS="'commit.gpgsign=true' 'gpg.program=/nonexistent-gpg'" cargo test --quiet`
- `TASKS_TERMINAL_STATUS=off cargo test --test parallel_parity --quiet`
- `bin/vet`
- `bin/check-format`
