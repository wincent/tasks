# TASKS-429: Reduce integration fixture subprocess overhead and redundant test rebuilds

Status: blocked

## Description

Origin: `TASKS-407` (Finding 6 items 1, 2, and 3), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

The integration test binary takes 26-28s at 8 threads and degrades to 53s at 16 threads due to avoidable subprocess spawns and redundant fixture setup:

1. `merge_headlines_destination_width_and_conflict_presentation` (`tests/integration/presentation.rs:394-465`, 1.84s) rebuilds a fresh Git repository, `TaskStore::init`, worktree, and divergent commits 4 separate times just to assert 4 presentation modes (`styled`, `no_color`, `dumb`, `piped`) on the same merge conflict.
2. `init_basic_repo` (`tests/fixtures/mod.rs:782-800`, called across ~214 repo inits) spawns 5 `git` subprocesses (`init`, `config user.name`, `config user.email`, `add`, `commit`), and `run_git_env` (`tests/fixtures/mod.rs:370-393`) allocates a fresh throwaway `TempDir` on every call.
3. `batched_updated_history_320_task_benchmark` (`tests/integration/store_listing_history.rs:845-1013`, 1.73s) writes ~1,280 loose Git objects and checks out 320 files on every routine `cargo test` run, asserts a wall-clock `< 5.0s` threshold that can flake under load, and emits unconditional `eprintln!` output.

## Fix Approach

- In `tests/integration/presentation.rs:394-465`, build the conflicted repository once and invoke `tasks merge 1` across the 4 presentation modes (since conflict leaves `main` unchanged).
- In `tests/fixtures/mod.rs:782-800`, write `[user]\n\tname = Tester\n\temail = tester@example.invalid\n` directly to `.git/config` instead of spawning 2 `git config` subprocesses (~400 fewer `git` spawns per test run), and avoid allocating a throwaway `TempDir` in `run_git_env` when an isolated `home` is already supplied (or reuse an explicit helper).
- In `tests/integration/store_listing_history.rs:845-1013`, reduce the routine regression test size (for example, 64 tasks with no `< 5.0s` wall-clock assertion and no `eprintln!` noise) and move the 320-task wall-clock benchmark to an explicit `#[ignore]` test.
- Preserve `#![deny(unsafe_code)]` on `tests/integration.rs` and `tests/fixtures/mod.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
