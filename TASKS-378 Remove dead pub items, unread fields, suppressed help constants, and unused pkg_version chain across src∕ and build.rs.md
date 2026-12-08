# TASKS-378: Remove dead pub items, unread fields, suppressed help constants, and unused pkg_version chain across src/ and build.rs

Status: active

## Description

Split from `TASKS-362` (#2, #5, #6, #8, #9, #10, #12, #14) (Dead-code audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`). Scheduled ahead of overlapping performance and documentation updates in `src/cli/args.rs`, `src/history.rs`, `src/inspect.rs`, and `src/store/mod.rs`.

## References

- `src/cli/args.rs:84` (`ParsedArgs.command`), `src/cli/args.rs:107-144` (`QUERY_HELP_BODY`, `LISTING_HELP`, `MODEL_HELP`, `PROMPT_HELP`, `TOPIC_HELP`, `WORKTREE_HELP`), `src/cli/args.rs:845-854` (`_HELP_PARTS`, `_WORKTREE_HELP_REF`), `src/cli/args.rs:968-970` (`parse_command_args`)
- `src/process.rs:915-947` (`run_interactive_detailed`, `run_interactive_with_files`, `run_interactive`)
- `src/history.rs:683-689` (`read_blob`)
- `src/store/mod.rs:1206-1208` (`TaskStore::next_task_number`), `src/store/mod.rs:1794-1798` (`TaskStore::task_updated_unix`)
- `src/discovery.rs:106` (`OpenedRepository.via_dot_git`)
- `src/inspect.rs:29` (`HeadInfo.unborn`)
- `build.rs:11`, `src/build_version.rs:14,35,129`, `tests/build_version.rs` (`pkg_version` parameter chain)

## Problem

Because `src/lib.rs` is a library crate (and `src/cli/args.rs` suppresses warnings with `#[allow(dead_code)]`), `rustc` and `cargo clippy` do not report unused `pub` items or suppressed constants:

- Six unused help constants in `src/cli/args.rs` are kept alive solely by `#[allow(dead_code)]` sentinel constants `_HELP_PARTS` and `_WORKTREE_HELP_REF`.
- Seven `pub fn` items have zero callers (or only dead-wrapper callers): `parse_command_args`, `run_interactive_detailed`, `run_interactive_with_files`, `run_interactive`, `read_blob`, `TaskStore::next_task_number`, and `TaskStore::task_updated_unix`.
- Three `pub` struct fields (`OpenedRepository.via_dot_git`, `HeadInfo.unborn`, `ParsedArgs.command`) are written in struct literals and never read anywhere.
- `pkg_version` is read from `CARGO_PKG_VERSION` in `build.rs:11` and plumbed through `cargo_directives` -> `derive_build_version` -> `fallback_version(_pkg_version)`, where it is unconditionally discarded in favor of `"(devel)"`.

## Fix Approach

- Delete the six unused help constants and both `#[allow(dead_code)]` sentinels in `src/cli/args.rs`.
- Delete `parse_command_args`, `run_interactive_detailed`, `run_interactive_with_files`, `run_interactive`, `read_blob`, `TaskStore::next_task_number`, and `TaskStore::task_updated_unix`.
- Remove the unread struct fields `OpenedRepository.via_dot_git`, `HeadInfo.unborn`, and `ParsedArgs.command` along with their struct-literal assignments.
- Drop the unused `pkg_version` parameter from `cargo_directives`, `derive_build_version`, `fallback_version`, `build.rs`, and `tests/build_version.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
