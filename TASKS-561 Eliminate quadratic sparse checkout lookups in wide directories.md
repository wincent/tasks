# TASKS-561: Eliminate quadratic sparse checkout lookups in wide directories

Status: active

## Description

## Problem

TASKS-540 follow-up at `4c25a66`. In `src/sparse_merge.rs`, `plan_sparse_transition` calls `TreeLookupCache::lookup_leaf` for each unchanged entry whose sparse inclusion changes. `find_tree_entry_in_bytes` starts decoding from the beginning of the same parent every time, so expanding or contracting N entries in one wide directory can decode Θ(N²) entries. Resolving many sibling directories for attribute lookups has the same repeated-parent-scan pattern. The work can run inside the merge side's publication locks.

## Acceptance

- Reuse decoded lookups or batch requests per visited parent to remove the quadratic path, without restoring whole-tree index construction or visiting untouched subtrees. Keep memory bounded by the visited data and preserve exact-case, attribute, and sparse-flag behavior.
- Add an operation-count test for a wide sparse expansion and retain existing untouched-subtree and transition checks. Compare operation counts, rather than adding a flaky time threshold.
- Run after TASKS-555, which changes the same traversal code.

## Verification

Run sparse merge and checkout tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
