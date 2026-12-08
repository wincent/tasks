# TASKS-392: Remove orphaned load_protected_config and unread query/tail fields, and tighten install_alias_rename

Status: active

## Description

Follow-up from the final read-only audit review at `HEAD` `ab6f38f5c5f1f1e4357ff4fcc7668d37ed183367`.

## References

- `src/discovery.rs:910-923` (`pub fn load_protected_config`)
- `src/store/commit.rs:990-998` (`install_alias_rename`)
- `src/state.rs:504-508` (`atomic_write_with_mode` reference ordering)
- `src/query.rs:8` (`QueryRecord.updated_unix_secs`), `src/cli/mod.rs:606,632`, `tests/integration/coverage_holes.rs:226,230,239`
- `src/tail.rs:21` (`SessionActivity.at_unix_secs`), `src/tail.rs:417,2290`

## Problem

1. `pub fn load_protected_config` (`src/discovery.rs:910-923`) has zero callers anywhere in `src/`, `tests/`, or `build.rs` after `5c4273a` (`TASKS-365`) switched `open_fail_closed` to private `load_protected_config_parts`.
2. `install_alias_rename` (`src/store/commit.rs:990-998`) applies `f.set_permissions(0o755)` on the open temp FD *after* `f.sync_all()` and ignores errors with `let _ =`, inconsistent with `atomic_write_with_mode` (`src/state.rs:504-508`).
3. Two unread `pub` struct fields remain in production code: `QueryRecord.updated_unix_secs` (`src/query.rs:8`, hardcoded to `0` in `src/cli/mod.rs:606,632` and read only in `tests/integration/coverage_holes.rs:226,230,239`) and `SessionActivity.at_unix_secs` (`src/tail.rs:21`, read only in unit test `src/tail.rs:2290`).

## Fix Approach

- Delete `pub fn load_protected_config` in `src/discovery.rs`.
- Move `f.set_permissions` before `f.sync_all()` in `install_alias_rename` (`src/store/commit.rs:990-998`) and propagate errors.
- Remove `QueryRecord.updated_unix_secs` (updating `src/cli/mod.rs` and `tests/integration/coverage_holes.rs`) and `SessionActivity.at_unix_secs` (updating `src/tail.rs`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
