# TASKS-591: Split src/sparse_merge.rs into a directory module

Status: active

## Description

### Problem

`src/sparse_merge.rs` has grown to 5,588 total lines (2,686 production lines + 2,902 inline test lines), exceeding ADR-0015's readability window and explicitly flagged in ADR-0015 as a future split candidate. It mixes read-only raw-tree validation/diffing, 3-way index merge orchestration, sparse worktree transition planning/application (including 13-parameter `check_worktree_path_clean` at `L2195` and 323-line `plan_sparse_transition` at `L1870`), and nearly 3,000 lines of inline tests in one file.

### Desired behavior

- Convert `src/sparse_merge.rs` into a directory module `src/sparse_merge/` with strictly `pub(super)` internal submodules while preserving the exact public API (`SparseMergeError`, `merge_clean_into_index`, `sparse_checkout_trees`):
  - `src/sparse_merge/mod.rs`: public types/policy/re-exports and merge entrypoints (or move 3-way index merge + merge-driver preflight into `src/sparse_merge/merge.rs` so `mod.rs` stays ~200 lines).
  - `src/sparse_merge/tree.rs`: pure read-only raw-tree decoding, canonical validation, tree diffing (`walk_tree_diff_entries`), and `TreeLookupCache` (including `#[cfg(test)] TreeLookupStats`).
  - `src/sparse_merge/transition.rs`: keep `plan_sparse_transition`, `check_worktree_path_clean`, and `apply_sparse_plan` **together in one cohesive file** so worktree/index mutation ordering and crash-safety invariants remain auditable in a single module.
  - `src/sparse_merge/tests.rs`: the 2,902-line `#[cfg(test)]` suite (`#[cfg(test)] mod tests;` in `mod.rs`), preserving all existing test coverage and `super::*` / submodule test helpers.
- Inside `src/sparse_merge/transition.rs`, bundle `check_worktree_path_clean`'s 13 positional arguments into a small private borrowed context struct (`CleanCheckCtx<'a>`) and extract cohesive private phase helpers from `plan_sparse_transition` where doing so reduces nesting without splitting or obscuring mutation ordering.

### Invariants

- Preserve exact public surface of `crate::sparse_merge`: only `{SparseMergeError, merge_clean_into_index, sparse_checkout_trees}` are `pub`.
- Keep planning, cleanliness checks, and apply logic co-located in `transition.rs`; do not alter failure ordering, fail-closed filter/symlink/dirty-worktree checks, or crash-safety guarantees.
- Pure refactoring: zero behavioral or error-message changes.

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
