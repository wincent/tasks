# TASKS-354: Split src/cli/workflow.rs and src/store/mod.rs into focused submodules

Status: active

## Description

During the Rust port and parity-hardening wave (`8ec8531`), `src/cli/workflow.rs` (~8,286 lines incl. tests; ~7,700 prod lines) and `src/store/mod.rs` (~3,765 lines) grew into large monolithic files compared to the former modular Go package layout.

## Scope

- Split `src/cli/workflow.rs` into a `src/cli/workflow/` module directory organized along cohesive domain boundaries (for example: launch/detached/parallel, merge, cleanup, status/watch, editor/hooks, worktrees/checkouts, and task sessions), keeping re-exports clean so `src/cli/mod.rs` and integration tests remain ergonomic.
- Split `src/store/mod.rs` into focused submodules under `src/store/` (for example: CRUD/commit/numbering, archive/unarchive/rename, artifacts, topics, and bootstrap/preview) alongside existing `src/store/task.rs` and `src/store/history.rs`.
- Pure structural refactor: preserve all existing behavior, error wording, public/crate visibility invariants, and crate-wide `#![deny(unsafe_code)]` enforcement (ADR-0014).

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
