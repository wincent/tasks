# TASKS-437: Thread PI_CODING_AGENT_DIR through detached and parallel worker launches

Status: merged

## Description

Follow-up from the final read-only audit sweep at `HEAD` `c8f7e02c589a383dee37abf9d5c5b285626a809d` (completing `TASKS-426` / `docs/adrs/0011-test-suite-architecture-and-isolation.md`).

## Problem

`cmd_pi_or_run` (`src/cli/mod.rs:2349,2370`) and `cmd_go` (`src/cli/mod.rs:2483`) pass `ctx.pi_coding_agent_dir` only to foreground `launch_pi_with_status`, omitting `launch_detached_background` (`tasks run --background`, `tasks go --background`) and `launch_parallel_runs_with_stdout_status` (`tasks run --parallel`). `apply_worker_env` (`src/cli/workflow/parallel.rs:233`, called by `src/cli/workflow/detached.rs:370`) forwards `HOME`, `XDG_CONFIG_HOME`, `GIT_CONFIG_*`, and author/committer variables into `__run-detached` workers, but neither sets nor removes `PI_CODING_AGENT_DIR`. Consequently, in-process or isolated callers with `CliContext { pi_coding_agent_dir: None, .. }` inherit host `PI_CODING_AGENT_DIR`, while explicit `Some(dir)` overrides are ignored for `--background` and `--parallel` runs.

## Fix Approach

- Thread `pi_coding_agent_dir: Option<&Path>` through `ParallelRunOptions`, `launch_detached_background`, `start_detached_worker*`, and `apply_worker_env` (`src/cli/workflow/parallel.rs:233`, `src/cli/workflow/detached.rs:370`, `src/cli/mod.rs:2349,2370,2483`).
- In `apply_worker_env`, call `cmd.env("PI_CODING_AGENT_DIR", dir)` when `Some(dir)` and `cmd.env_remove("PI_CODING_AGENT_DIR")` when `None`.
- Add regression tests (for example in `tests/integration/parallel.rs` or `tests/integration/pi_launcher_workflows.rs`) verifying both explicit `Some(dir)` forwarding and `None` host-env scrubbing for `--background` and `--parallel` runs.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
