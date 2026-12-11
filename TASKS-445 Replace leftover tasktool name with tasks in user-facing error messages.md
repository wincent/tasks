# TASKS-445: Replace leftover tasktool name with tasks in user-facing error messages

Status: active

## Description

Follow-up from the v0.12.0 release readiness sweep at `HEAD` `7fadab17d83e5b695222b93bc1fa0b861477c2ef`.

## Problem

Ten user-facing error messages across `src/` still refer to the binary as `tasktool` instead of `tasks`:

- `src/discovery.rs:1926,1932,1948,1954` (unsupported `extensions.objectformat` and `extensions.refstorage`)
- `src/sparse_merge.rs:47,51` (external merge driver and external filter refusal)
- `src/inspect.rs:928` (external filter refusal)
- `src/worktrees.rs:490` (external filter refusal)
- `src/store/commit.rs:877` (external filter refusal)
- `src/store/crud.rs:305` (external filter refusal)

## Fix Approach

- Replace `tasktool` with `tasks` in all ten error strings under `src/`.
- Check tests under `src/` and `tests/` for any assertions matching `tasktool` in error output and update them if needed (synthetic `[tasktool]` Git config section names in `tests/integration/discovery.rs` do not need to change).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
