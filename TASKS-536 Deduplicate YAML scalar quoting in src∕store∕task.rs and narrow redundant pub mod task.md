# TASKS-536: Deduplicate YAML scalar quoting in src/store/task.rs and narrow redundant pub mod task

Status: blocked

## Description

## Problem

Two small surface-hygiene issues remain in `src/store/`:

- `src/store/task.rs:441-510` (`format_yaml_scalar` and `needs_yaml_quoting`) duplicates the YAML scalar quoting implementation in `src/config.rs:144-205` (~70 lines of duplicated logic). (`TaskStore::init` and `format_repo_config` are intentionally retained as shared unit+integration test bootstrapping APIs, so deduplicating the shared scalar formatter removes the duplicate code without breaking `src/` unit tests.)
- `src/store/mod.rs:8` declares `pub mod task;` alongside `pub use task::*;` at `src/store/mod.rs:20`. Zero external or integration-test callers import `tasks::store::task::...`, and the sole internal caller (`src/cli/args.rs:4`) can import `parse_number`, `valid_status`, and `valid_topic` from `crate::store` directly (matching `src/cli/mod.rs:22` and commit `d7913ed`'s `mod history;` narrowing).

## Fix Approach

- Expose a single `pub(crate) fn format_yaml_scalar(s: &str) -> String` in `src/config.rs` (unifying the conservative quoting character check across both copies so all existing config and repo-config formatting tests pass) and call it from `src/store/task.rs::format_repo_config`, deleting the duplicate `format_yaml_scalar` and `needs_yaml_quoting` functions from `src/store/task.rs`.
- Update `src/cli/args.rs:4` to `use crate::store::{parse_number, valid_status, valid_topic};` and narrow `pub mod task;` at `src/store/mod.rs:8` to `mod task;` while keeping `pub use task::*;`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
