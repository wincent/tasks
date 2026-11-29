# ADR-0011: Test suite architecture and isolation

## Status

Accepted.

## Context

Because `tasks` integrates libgit2, Git configuration, filesystem locking, PTYs, and external tools (such as `pi`, `gpg`, and `ssh-keygen`), naive tests quickly become slow, flaky, and coupled to the developer's machine. Early test suites shelled out to `git` for routine fixture setup, inherited the host's `HOME` and Git config, mutated process-wide environment variables with `t.Setenv`, waited on hardcoded sleeps, and duplicated PTY and fixture helpers across packages.

Fast, deterministic, host-independent tests are essential both for everyday iteration and for running `tasks run` and periodic sweeps ([ADR-0006](0006-periodic-technical-debt-sweeps.md)) reliably inside sandboxes and CI.

## Decision

Standardize the test suite around in-process Git fixtures, strict environment and config isolation, conservative parallelism, deterministic synchronization, and shared test helpers.

### Prefer in-process Git fixtures over `systemGit` subprocesses

- Use in-process libgit2 helpers (such as `EditTree`, `WriteCommit`, and direct ref/config setup) for routine fixture creation and wide-history setups.
- Reserve `systemGit` CLI subprocesses for genuine interoperability fixtures and independent verification oracles (for example, confirming that real `git` agrees on commit parents, index state, working trees, or signing behavior).

### Isolate host environment and Git configuration

- Isolate `HOME` and `XDG_CONFIG_HOME` to a temporary directory inside `TestMain` before libgit2 initializes, so personal dotfiles or malformed developer configs never affect test runs while allowing subprocess fixtures to supply their own overrides.
- Do not rely on host system Git configuration: ownership and `safe.directory` safety tests must explicitly reset system `safe.directory` (and isolate `GIT_CONFIG_SYSTEM` / `GIT_CONFIG_GLOBAL` as appropriate) so machine-level settings such as `safe.directory = *` cannot mask failures.
- Pass per-test environment overrides into CLI tests via `cli.IO.Env` rather than mutating process-global state with `t.Setenv`, keeping production behavior unchanged when `IO.Env` is nil.

### Use conservative `t.Parallel()` with fork/exec FD safety

- Enable `t.Parallel()` for isolated tests and independent subtests that do not mutate process-wide environment, invoke self-reexec helpers, or inspect shared global caches.
- Because concurrent tests run `fork`/`exec` alongside PTY creation and `flock` leases, hold `syscall.ForkLock.RLock` around `openpty` + `CloseOnExec` and around lent-lock `Dup` + `CloseOnExec`, and explicitly unlock non-lent `flock` descriptors on close so a concurrent child process cannot inherit and pin a lock.

### Eliminate wall-clock sleeps and manage durability overhead deliberately

- Do not use fixed wall-clock sleeps to coordinate concurrent writers, tailers, or PTY readers. Use event-driven signals, polls with bounded deadlines, and explicit synchronization points instead.
- Enable `state.DisableSyncForTesting()` from `TestMain` in `internal/cli` and `internal/store` to avoid macOS `F_FULLFSYNC` volume-wide serialization barriers during parallel runs, while keeping real fsyncs enabled in `internal/state` and `cmd/tasks` executable tests ([ADR-0010](0010-crash-safety-and-batched-durability.md)).

### Consolidate shared fixtures and trim redundant coverage

- Share PTY capture, tree-snapshot, global Git config, and repository fixture helpers across packages (in `internal/testutil` and package-level fixtures) instead of duplicating boilerplate.
- Keep unit tests focused and fast, reserving end-to-end executable tests in `cmd/tasks` for process-boundary behavior rather than duplicating matrix coverage already verified in internal packages.

## Consequences

Full-suite wall time stays low and deterministic across developer laptops, sandboxes, and CI, and tests remain immune to personal Git config, `safe.directory` entries, or concurrent fork/exec races.

The trade-offs are maintaining in-process fixture builders alongside `systemGit` oracle helpers, keeping `cli.IO.Env` plumbed through environment-dependent CLI paths (such as `HOME` expansion for `core.hooksPath`), and being disciplined about keeping global-state tests sequential.
