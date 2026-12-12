# TASKS-480: Split criss-cross mega-tests in cleanup.rs and sparse_merge.rs, adopt shared fixtures, and harden lock-wait checks

Status: active

## Description

Source: `TASKS-456` (Test Suite Findings 3, 5, and 7 for `cleanup.rs` and `sparse_merge.rs`).

## Problem

1. `tests/integration/sparse_merge.rs:1867-1989` (7.05s load) and `tests/integration/cleanup.rs:1569-1773` (7.01s load) bundle multiple criss-cross DAG scenarios serially and each duplicate a ~70-line criss-cross builder spawning ~17 `git` subprocesses per repo (`sparse_merge.rs:1787`, `cleanup.rs:1572`).
2. `tests/integration/cleanup.rs:1776-1810` duplicates `MutatingAfterFirstLineWriter`, and `cleanup.rs:2086, 2136` sleep 50ms/100ms in `cleanup_apply_waits_for_transient_metadata_lock` without checking `ChildGuard::try_wait`.

## Fix Approach

- Split `sparse_merge.rs:1867` and `cleanup.rs:1569` into focused per-scenario `#[test]` functions and migrate both onto the shared in-process `gix` `fixtures::build_criss_cross_history` helper (deleting both ~70-line subprocess copies).
- Replace `MutatingAfterFirstLineWriter` (`cleanup.rs:1776`) with `fixtures::TriggerWriter`.
- Assert child liveness via `ChildGuard::try_wait` before releasing the transient lock in `cleanup.rs:2086, 2136`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
