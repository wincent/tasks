# TASKS-413: Handle multiple merge bases safely for criss-cross merges

Status: merged

## Description

Origin: `TASKS-406` (Finding 2), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

Both `merge_would_keep_tree` (`src/transactions.rs:1363-1371`) and `merge_clean_into_index` (`src/sparse_merge.rs:278-289`) resolve only a single arbitrary merge base via `mem_repo.merge_base(...)` and run a single three-way `gix_merge::tree` against it. On criss-cross merges with multiple lowest common ancestors (LCAs), picking one arbitrary LCA diverges from Git's `ort`/`recursive` merge: when the chosen LCA matches the task branch, `tasks cleanup --apply` permanently deletes an unmerged conflicting branch; when the chosen LCA matches the destination branch, `tasks merge` silently overwrites the destination without reporting a conflict.

## Fix Approach

- Staying strictly within the existing `gix` dependency (`docs/adrs/0005-minimize-dependency-footprint.md`), query all LCAs with `mem_repo.merge_bases(a, b)` in both `merge_would_keep_tree` (`src/transactions.rs:1363-1371`) and `merge_clean_into_index` (`src/sparse_merge.rs:278-289`).
- Either compute an in-memory recursive virtual merge base using `gix`'s commit/tree merge primitives (matching Git's recursive/ort behavior when safe and unambiguous) or fail closed cleanly when more than one merge base exists (returning `Ok(false)` / an explicit error in `merge_would_keep_tree` and refusing with a clear conflict/criss-cross error in `merge_clean_into_index`) rather than running a lossy single-LCA three-way merge.
- Add criss-cross merge regression tests in `tests/integration/sparse_merge.rs` and `tests/integration/cleanup.rs` covering both LCA orderings (`main` vs task branch) so neither silent overwrite nor unmerged branch deletion can occur.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
