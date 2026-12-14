# TASKS-551: Restore per-branch safety checks in cleanup apply

Status: active

## Description

## Problem

The final audit at `4c25a66` found that TASKS-538 moved mutable-state checks out of the ref transaction in `src/cli/workflow/cleanup.rs` (`run_apply_branch_pass`, `verify_and_delete_locked_branches`). Pass 2 can delete a branch after its checkout, rebase or bisect reservation, working ticket, or recorded destination protection changed. Matching the task, destination, and metadata ref OIDs does not prove that these non-ref facts are still true. This violates ADR-0009. Pass 2 also holds one lock FD per eligible task until the entire batch finishes, so a large pass can fail on a lower descriptor limit. The `apply` arm of `clean_merged_branch` is now test-only; its race tests no longer cover the production deletion path.

## Acceptance

- Keep shared preflight where it is safe, but revalidate mutable ticket state, destination protection, and reservations for each branch after preparing its ref transaction and before committing. Keep exact ref pins and lock ordering. Bound live task locks independently of candidate count; preserve output order and per-candidate results.
- Move the dirty and newly materialized ticket tests to the live Pass 2 path and remove the obsolete apply arm. Add deterministic coverage for state changing after the batch scan and a check of the bounded lock behavior. The existing mixed-batch test only changes state before the relevant scan.
- Keep ADR-0009's destructive guarantees intact. If necessary, distinguish speculative batched preflight from the final verified decision in its wording.

## Verification

Run the cleanup integration and unit tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
