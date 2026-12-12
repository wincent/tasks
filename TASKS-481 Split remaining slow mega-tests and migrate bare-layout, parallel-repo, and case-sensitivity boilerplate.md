# TASKS-481: Split remaining slow mega-tests and migrate bare-layout, parallel-repo, and case-sensitivity boilerplate

Status: merged

## Description

Source: `TASKS-456` (Test Suite Findings 3, 5, and 8 for `pi_launcher_workflows.rs`, `store_mutations.rs`, `status.rs`, `tail.rs`, and `parallel.rs`).

## Problem

1. Several remaining multi-scenario mega-tests serialize independent repos/subprocesses on a single test thread: `tests/integration/pi_launcher_workflows.rs:1421-1572` (9.00s load, 4 sequential background lifecycles), `tests/integration/store_mutations.rs:1872-2041` (4.10s load, 4 unrelated topics + 3 PTY runs), `tests/integration/status.rs:649-818` (mixing fast in-process flag validation with real-PTY watch teardown), and `tests/integration/tail.rs:106-256` (5 distinct scenarios in one `#[test]`).
2. `tests/integration/pi_launcher_workflows.rs:1132-1255` (`BareContainerFixture`) and `tests/integration/store_mutations.rs:1172-1244` (`BareRepoWorktreesLayout`) duplicate bare-repo setup using slow throwaway `seed` repos; `tests/integration/store_mutations.rs:21-28` duplicates `is_case_insensitive_fs`; and `tests/integration/parallel.rs:30-36` (`init_parallel_repo`) duplicates `TestEnv::new`'s `.git/info/exclude` setup.

## Fix Approach

- Split `pi_launcher_workflows.rs:1421`, `store_mutations.rs:1872`, `status.rs:649`, and `tail.rs:106` into focused per-scenario `#[test]` functions sharing file-local helpers.
- Migrate `pi_launcher_workflows.rs:1132` and `store_mutations.rs:1172` onto `fixtures::BareRepoWorktreesLayout`, migrate `store_mutations.rs:21` onto `fixtures::is_case_insensitive_fs`, and simplify `parallel.rs:30` (`init_parallel_repo`) using `TestEnv::new`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
