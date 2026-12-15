# TASKS-584: Remove src/info_rules.rs and custom gix status plumbing in favor of preflight plus gix APIs

Status: active

## Description

## Problem

`TASKS-558` and `TASKS-571` replaced `gix::Repository::status`, `gix::Repository::attributes_only`, and `gix::Repository::excludes` across nine `src/` modules with a ~2,800-line custom subsystem: `src/info_rules.rs` (1,823 lines, including a custom `AttributesStack`, `OverlayObjects`, and ~270-line `.gitattributes` glob-projection compiler) plus ~580 production lines of low-level `gix::status::plumbing` / `CompareBlobs` reimplementation in `src/inspect.rs`.

This subsystem exists to close a millisecond post-preflight TOCTOU window where an active same-UID process swaps `<commondir>/info/attributes` or `core.attributesFile` after `open_fail_closed`'s preflight—a threat model explicitly excluded as a non-goal in `docs/adrs/0008-security-trust-boundaries.md` (`TASKS-581`). Maintaining a parallel `gix::status` and attribute-stack engine also creates high upgrade fragility against pre-1.0 `gix` API churn (`docs/adrs/0013-rust-and-gitoxide-architecture.md`).

Run after `TASKS-582` merges so edits to `src/inspect.rs`, `src/discovery.rs`, and `src/worktrees.rs` do not conflict.

## Fix Approach

- **Delete `src/info_rules.rs`** (and `mod info_rules;` in `src/lib.rs`) and remove `ValidatedInfoRules` / `info_rules` fields and `*_with_rules` return tuples from `src/discovery.rs`.
- **Keep `preflight_excludes_and_attributes` fail-closed** in `src/discovery.rs` (returning `Result<(), String>`), preserving:
  - `sys::open_dir_search` / `sys::openat_dir_search_nofollow` so execute-only (`0111`) `<commondir>` and `info/` directories continue to work without following symlinks,
  - `O_NOFOLLOW | O_NONBLOCK` + 8 MiB regular-file preflight of `core.excludesFile`, `core.attributesFile`, system attributes, and `<commondir>/info/{exclude,attributes}`,
  - `TASKS-572`'s fail-closed rejection of invalid `core.attributesFile` / `core.excludesFile` path interpolation (distinguishing invalid interpolation from explicit empty overrides, resolved missing files, and unset keys).
- **Restore `gix::Repository::status` in `src/inspect.rs`** (removing `status_tree_index_rewrites`, `build_status_pathspec`, `run_status_dirwalk`, `run_status_tree_index`, `CollectIwItems`, `AuditSubmoduleStatus`, `InfoRulesFastEq`, and `run_status_index_worktree`). Preserve `TASKS-564`'s `UntrackedScan::Mandatory` using `gix::status::Platform::untracked_files` (overriding `status.showUntrackedFiles=no` for safety callers while keeping `status_and_index_audit` display behavior and broad-pathspec `ScopedDirwalkDelegate` intact).
- **Restore `repo.attributes_only(...)` and `repo.excludes(...)`** across `src/inspect.rs`, `src/sparse_merge.rs`, `src/store/commit.rs`, `src/store/crud.rs`, `src/transactions.rs`, and `src/worktrees.rs`, preserving `repo_with_effective_config` and `open_fail_closed_with_config_override` (`TASKS-528`/`559`) and external filter/merge-driver refusal.
- **Update tests:** Remove tests whose sole purpose was testing post-open `info/attributes`/`info/exclude` file swaps or `src/info_rules.rs` internals (including `info/attributes` overriding nested `.gitattributes`, which is upstream `gix` 0.91 behavior). Keep all static preflight tests (symlinks, FIFOs, oversized files, `0111` `info/` dirs, `TASKS-572` interpolation errors, `TASKS-564` `status.showUntrackedFiles=no` safety scans, and `TASKS-559` frozen destination config overrides).

## Acceptance

- `src/info_rules.rs` is deleted, `ValidatedInfoRules` is removed from `OpenedRepository` and config evaluators, and `src/inspect.rs` uses `opened.repo.status(...)` instead of custom `gix::status::plumbing` / `CompareBlobs` code.
- All static preflight, `0111` directory access, invalid-interpolation refusal, mandatory-untracked safety scan, external filter/merge-driver refusal, and frozen-config tests pass.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
