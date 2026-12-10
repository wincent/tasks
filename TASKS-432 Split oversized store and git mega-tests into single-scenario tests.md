# TASKS-432: Split oversized store and git mega-tests into single-scenario tests

Status: active

## Description

Origin: `TASKS-407` (Finding 5 store/git portion), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

Several >200-line store and Git integration/unit tests bundle unrelated concerns into single `#[test]` functions, hurting failure localization and per-test parallelism:

- `tests/integration/store_mutations.rs:1169-1528` (`bare_in_dot_git_root_allows_mutating_commands_and_rejects_dot_git`, 360L, 5 distinct bare-in-.git concerns).
- `tests/integration/worktrees.rs`: lines `29-286` (258L: submodules, stat preservation, symlink guards, `.git`/`.GIT` tree rejection), `342-586` (245L), and `1250-1504` (255L).
- `tests/integration/sparse_merge.rs`: lines `305-551` (247L) and `741-1010` (270L).
- `tests/integration/transactions.rs:183-405` (223L).
- `tests/integration/sha256_and_reftable.rs:18-238` (221L).
- `src/store/task.rs:1393-1738` (346L unit test).

## Fix Approach

- Decompose each listed >200-line multi-topic test into cohesive, single-scenario `#[test]` functions sharing small file-local setup helpers, preserving all assertions and test isolation guarantees (`docs/adrs/0011-test-suite-architecture-and-isolation.md`, `docs/adrs/0014-unsafe-rust-posture.md`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
