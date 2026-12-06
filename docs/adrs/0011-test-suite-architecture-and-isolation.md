# ADR-0011: Test suite architecture and isolation

## Status

Accepted.

## Context

Because `tasks` integrates `gix` ([ADR-0013](0013-rust-and-gitoxide-port.md)), Git configuration, filesystem locking, and external tools (such as `pi`, `gpg`, and `ssh-keygen`), naive tests quickly become slow, flaky, and coupled to the developer's machine. Fast, deterministic, host-independent tests are essential both for everyday iteration and for running `tasks run` and periodic sweeps ([ADR-0006](0006-periodic-technical-debt-sweeps.md)) reliably inside sandboxes and CI.

## Decision

Standardize the test suite (`tests/*.rs`) around strict environment and config isolation, injectable seams, in-process fixtures where practical, real `git` interoperability oracles, and parallel-safe `cargo test` execution.

### Isolate host environment and Git configuration

- Pass explicit `DiscoveryEnv`, `SignatureEnv`, and `CliContext` values into tests rather than mutating process-global environment variables (`std::env::set_var`), so every test runs safely in parallel under `cargo test` without inheriting personal dotfiles, host `safe.directory`, or `GIT_CONFIG_*` overrides.
- Set `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, and remove `GIT_DIR`/`GIT_WORK_TREE`/`GIT_CONFIG_PARAMETERS`/`GIT_CONFIG_COUNT` on every `git` fixture subprocess.
- Use injectable `OpenHooks` (`owner_check`, `before_open`) to deterministically test foreign-owned repositories and discovery-to-open swap races without requiring root privileges or timing sleeps.

### Prefer deterministic synchronization and in-process plumbing

- Avoid wall-clock sleeps for coordination; bound polling loops (such as `watch_status_loop` `max_ticks` and `tail_session_file` `max_polls`) explicitly in tests.
- Use `gix` in-process object/tree builders (such as `edit_tree` and `write_blob`) for invalid-encoding or wide-history fixtures, and use real `git` CLI subprocesses (including `git fsck --strict` and `git pack-refs`) as independent interoperability oracles.
- Use `tempfile::TempDir` for per-test isolated directories so tests never collide or leak state outside `$TMPDIR`.

## Consequences

The full integration suite (`bin/test`) executes in seconds across all `tests/*.rs` suites with zero process-global env mutation, zero reliance on host Git configuration, and full compatibility with restricted sandboxes and CI.

The trade-offs are plumbing explicit `DiscoveryEnv`, `SignatureEnv`, and `CliContext` structs through entrypoints and maintaining injectable hooks for ownership and swap-race testing.
