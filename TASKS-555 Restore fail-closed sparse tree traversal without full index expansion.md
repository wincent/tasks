# TASKS-555: Restore fail-closed sparse tree traversal without full index expansion

Status: active

## Description

## Problem

TASKS-540 follow-up at `4c25a66`. In `src/sparse_merge.rs`, `diff_tree_entries` validates flattened leaf paths after the diff, losing the old validation of raw Git tree components and skipping tree-only changes. This can publish a malformed tree whose shape differs from the index. The staged-baseline comparison and target-ancestor lookup also use unbounded call-stack recursion, where the old gix index traversal used explicit traversal state.

## Acceptance

- Validate raw names, modes, and protected directory components when visiting changed entries, including empty directories. Preserve the fast path that skips identical subtrees without materializing a whole index.
- Use explicit traversal state or a justified fail-closed bound for repository-controlled depth. Preserve exact-case comparison, index flags, sparse omission, directory/file transitions, and preflight-before-publication behavior.
- Add source-level coverage at the validation boundary, plus an in-memory deep-tree case. Preserve the existing untouched-subtree tests and keep dependencies and unsafe boundaries unchanged. Leave the separate wide-directory lookup performance fix for a follow-up.

## Verification

Run the sparse merge tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
