# TASKS-446: Preflight pi executable on PATH before creating task in tasks go

Status: merged

## Description

Follow-up from the v0.12.0 release readiness sweep at `HEAD` `7fadab17d83e5b695222b93bc1fa0b861477c2ef`.

## Problem

`cmd_go` (`src/cli/mod.rs:2441-2490`) validates the title, user config, terminal status, repository/worktree eligibility, `TaskStore::open`, and `--topic` before calling `store.create_task(...)` at line `2466`, but does not check whether `pi` is available on `PATH` until `launch_pi_with_detached` or `launch_detached_background` runs. When `pi` is missing from `PATH`, `tasks go` commits a brand-new ticket on `refs/heads/tasks`, prints `Created ...`, and then fails with `pi executable not found on PATH` (leaving an orphan ticket behind). By contrast, `tasks run` checks `pi` on `PATH` before creating a worktree.

## Fix Approach

- Check `find_executable_in_path("pi", std::env::var_os("PATH").as_deref(), &ctx.cwd)` in `cmd_go` after validating `--topic` and before calling `store.create_task(...)`, returning `CommandError::Message("pi executable not found on PATH".to_string())` when absent.
- Add an integration test verifying that both `tasks go` and `tasks go --background` fail fast with `pi executable not found on PATH` without committing a new task or printing `Created`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
