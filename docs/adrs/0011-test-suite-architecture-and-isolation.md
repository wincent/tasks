# ADR-0011: Test suite architecture and isolation

## Status

Accepted.

## Context

Because `tasks` integrates `gix` ([ADR-0013](0013-rust-and-gitoxide-architecture.md)), Git configuration, filesystem locking, and external tools (such as `pi`, `gpg`, and `ssh-keygen`), naive tests quickly become slow, flaky, and coupled to the developer's machine. Fast, deterministic, host-independent tests are essential both for everyday iteration and for running `tasks run` and periodic sweeps ([ADR-0006](0006-periodic-technical-debt-sweeps.md)) reliably inside sandboxes and CI.

## Decision

Standardize the integration test suite—consolidated into `tests/integration.rs` (aggregating `tests/integration/*.rs` with shared safe fixtures in `tests/fixtures/mod.rs` and low-level POSIX harness helpers in `tests/common/mod.rs`), plus the standalone single-test binary `tests/state_bare_relative_paths.rs` for process-CWD-mutating tests—around strict environment and config isolation, injectable seams, in-process fixtures where practical, real `git` interoperability oracles, and parallel-safe `cargo test` execution.

### Isolate host environment and Git configuration

- Pass explicit `DiscoveryEnv`, `SignatureEnv`, and `CliContext` values into tests rather than mutating process-global environment variables (`std::env::set_var`), so every test runs safely in parallel under `cargo test` without inheriting personal dotfiles, host `safe.directory`, or `GIT_CONFIG_*` overrides.
- Centralize subprocess environment scrubbing in `tests/fixtures/mod.rs` (for integration tests) and `test_git` in `src/lib.rs` (for unit tests): set isolated `HOME`/`XDG_CONFIG_HOME`, `GIT_CONFIG_NOSYSTEM=1`, and `GIT_CONFIG_GLOBAL=/dev/null`, and remove host Git, terminal, and editor overrides (including `GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`, `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG_COUNT`, and—for `tasks` subprocesses—`VISUAL`/`EDITOR`) on every fixture subprocess.
- Use injectable `OpenHooks` (`owner_check`, `before_open`) to deterministically test foreign-owned repositories and discovery-to-open swap races without requiring root privileges or timing sleeps.

### Prefer deterministic synchronization and in-process plumbing

- Avoid wall-clock sleeps for coordination; bound polling loops (such as `watch_status_loop` `max_ticks` and `tail_session_file` `max_polls`) explicitly in tests.
- Use `gix` in-process object/tree builders (such as `edit_tree` and `write_blob`) for invalid-encoding or wide-history fixtures, and use real `git` CLI subprocesses (including `git fsck --strict` and `git pack-refs`) as independent interoperability oracles.
- Use `tempfile::TempDir` for per-test isolated directories so tests never collide or leak state outside `$TMPDIR`.

## Consequences

The full test suite (`bin/test`) executes in seconds across unit tests, the consolidated `tests/integration.rs` binary (`tests/integration/*.rs` with `tests/fixtures/mod.rs`), and standalone `tests/state_bare_relative_paths.rs` with zero process-global env mutation, zero reliance on host Git configuration, and full compatibility with restricted sandboxes and CI.

The trade-offs are plumbing explicit `DiscoveryEnv`, `SignatureEnv`, and `CliContext` structs through entrypoints and maintaining injectable hooks for ownership and swap-race testing.
