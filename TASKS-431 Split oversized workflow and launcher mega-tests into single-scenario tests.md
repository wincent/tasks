# TASKS-431: Split oversized workflow and launcher mega-tests into single-scenario tests

Status: active

## Description

Origin: `TASKS-407` (Finding 5 workflow/launcher portion and Finding 8 `state_locking.rs` overlap), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

The slowest integration tests bundle multiple independent binary/repository lifecycles sequentially inside single mega-`#[test]` functions, hurting failure localization and preventing Cargo from parallelizing independent scenarios:

- `tests/integration/pi_launcher_workflows.rs`: lines `461-650` (190L, 2.49s, 3 independent parallel lock-contention runs), `29-145` (117L, 1.53s), `149-236` (88L, 1.41s), `655-800` (146L, 1.53s), and `1104-1284` (181L, 1.46s).
- `tests/integration/launch_lifecycle.rs:316-389` (1.76s, 5 sequential `tasks` binary runs across `run`, `run --parallel`, and `go`).
- `tests/integration/merge.rs`: lines `39-218` (180L, 1.71s, 5 independent `TempDir` repos) and `1552-1768` (217L).
- `tests/integration/state_locking.rs:204-346` (143L, 1.27s, 3 independent lock-lending runs). Additionally, `tests/integration/state_locking.rs:14-149` re-asserts low-level `repo_state_dir`, `0o700` creation, symlink/file rejection, `task_lock_path`, and `task_lock_busy_error` invariants already unit-tested in `src/state.rs:621-714` and `src/cli/workflow/sessions.rs:584-620`.

## Fix Approach

- Split each listed multi-scenario mega-test into cohesive, single-scenario `#[test]` functions sharing small file-local setup helpers, preserving all behavioral assertions.
- In `tests/integration/state_locking.rs:14-149`, trim redundant low-level unit assertions already covered in `src/state.rs` and `src/cli/workflow/sessions.rs` while keeping distinct end-to-end lock-collision and CLI-wiring coverage intact.
- Preserve `#![deny(unsafe_code)]` across `tests/integration.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
