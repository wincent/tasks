# TASKS-504: Fix preflight_external_merge_drivers rename-add collision and merge.renames alignment

Status: active

## Description

Split from `TASKS-491` (Finding 4).

## Problem

In `src/sparse_merge.rs:514-623` (`preflight_external_merge_drivers` and `collect_tree_changes_with_renames`), two mismatches exist with `gix_merge::tree`:
1. `collect_tree_changes_with_renames` inserts additions, modifications, and rewrites into a single `HashMap<BString, (BString, ObjectId)>` keyed by `location` or `source_location`. If one side renames `a` -> `b` and adds a new file at `a` in the same diff, one entry overwrites the other and preflight can check the wrong path's `merge` attribute.
2. `repo.diff_tree_to_tree` honors `diff.renames`, whereas `gix_merge::tree` uses `mem_repo.tree_merge_options()` (`merge.renames`). Setting `diff.renames = false` with default `merge.renames = true` disables rename tracking in preflight while `gix_merge::tree` still performs rename merges, allowing an external merge driver on a renamed path to slip past preflight.

## Fix Approach

- In `src/sparse_merge.rs`, store base-path changes (modifications/rewrites) separately from additions (or store `Vec<(BString, ObjectId)>` per key) so renaming `a` -> `b` while adding a new `a` preserves both paths for attribute preflight.
- Configure `diff_tree_to_tree`'s rewrite tracker explicitly from `mem_repo.tree_merge_options()` rather than relying on `diff.renames`.
- Add regression tests in `tests/integration/sparse_merge.rs` covering (a) simultaneous rename `a` -> `b` + add `a` with a custom `merge` attribute, and (b) `diff.renames = false` with `merge.renames = true` on a renamed file with an external merge driver.

## Verification

- `bin/test` (including `cargo test --test integration sparse_merge` and full suite)
- `bin/vet`
- `bin/check-format`
