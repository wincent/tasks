# TASKS-540: Replace full-tree index_from_tree unpacking and repeated index map cloning in src/sparse_merge.rs

Status: blocked

## Description

## Problem

In `src/sparse_merge.rs` (`index_to_map` lines 160-177, `merge_clean_into_index` lines 377-404, `sparse_checkout_trees` lines 474-513, `plan_sparse_transition` lines 775-845, and `apply_sparse_plan` lines 1244-1399), every `tasks merge` into a checked-out destination branch (including 1-file fast-forward merges, while holding global `merge.lock`, `metadata_lock`, and ref locks) performs `O(total repo trees)` work twice plus 5 full-index `BTreeMap` clones:

- `sparse_checkout_trees` calls `opened.repo.index_from_tree(&base_tree_id)` and `opened.repo.index_from_tree(&target_tree_id)` (and `merge_clean_into_index` similarly calls `index_from_tree` on `our_tree_id` and `merged_tree_id`), recursively unpacking every Git tree object in the repository twice even when nearly all subtrees share identical OIDs.
- `plan_sparse_transition` converts three sorted `gix::index::State`s into three full `BTreeMap<BString, EntrySnap>` maps plus a `BTreeSet<BString>` of all tracked paths, and `apply_sparse_plan` rebuilds two more full `BTreeMap`s before copying back into a new `gix::index::State` and re-sorting it.

## Fix Approach

- Keep all changes self-contained inside `src/sparse_merge.rs` with zero new dependencies and zero `unsafe` code.
- Use `diff_tree_to_tree` (already used in `src/sparse_merge.rs:517`) in `sparse_checkout_trees` (and for `before`/`after` diffing in `merge_clean_into_index`) to skip identical subtree OIDs in `O(changed_files * tree_depth)` instead of unpacking every tree object twice with `index_from_tree`. When `policy.enabled == false`, only paths changed by the tree diff need conflict/materialization inspection, avoiding full-index map construction altogether.
- Even when `policy.enabled == true`, operate directly on the already-sorted `gix::index::State::entries()` slices and construct the updated `gix::index::State` directly from `current_index` plus `plan.updates` without calling `index_to_map` five times or cloning `all_paths` into a `BTreeSet`.
- Preserve all existing sparse-checkout cone/non-cone, skip-worktree, untracked-collision, file/directory replacement, and crash-safety invariants tested in `tests/integration/sparse_merge.rs`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
