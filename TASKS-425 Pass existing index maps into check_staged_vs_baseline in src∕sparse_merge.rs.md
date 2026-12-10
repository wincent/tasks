# TASKS-425: Pass existing index maps into check_staged_vs_baseline in src/sparse_merge.rs

Status: merged

## Description

Origin: `TASKS-404` (Finding 6), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

`plan_sparse_transition` (`src/sparse_merge.rs:704-720`) builds `before = index_to_map(before_index)`, `after = index_to_map(after_index)`, and `current = index_to_map(current_index)` (lines 714-716), and on line 719 calls `check_staged_vs_baseline(before_index, current_index, Some(&after))`, which immediately rebuilds `before = index_to_map(before_index)` and `current = index_to_map(current_index)` over the entire index a second time (`src/sparse_merge.rs:666-667`).

## Fix Approach

- Change private `check_staged_vs_baseline` (`src/sparse_merge.rs:661-702`) to accept `&BTreeMap<BString, EntrySnap>` for `before` and `current`.
- Pass `&before` and `&current` directly from `plan_sparse_transition` (line 719), and pass `&index_to_map(&before_index)` and `&index_to_map(&current_index)` at the sole other call site on the conflict path (`src/sparse_merge.rs:372`).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
