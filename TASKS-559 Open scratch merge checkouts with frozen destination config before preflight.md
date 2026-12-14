# TASKS-559: Open scratch merge checkouts with frozen destination config before preflight

Status: active

## Description

## Problem

TASKS-528 follow-up at `4c25a66`. `src/cli/workflow/merge.rs::build_merge_commit` and `src/inspect.rs::verify_worktree_removable_inner` apply the destination config override only after `open_fail_closed` has evaluated the scratch checkout's own gitdir context. A scratch-only include can fail attribute preflight, aborting a valid non-fast-forward merge and retaining the scratch checkout.

## Acceptance

- Give both scratch integration and scratch removal an override-aware fail-closed open that validates repository ownership, layout, format, and identity while evaluating and preflighting auxiliary config with the frozen destination records from the start. Do not relax ordinary discovery or change normal destination-relative signing/hook semantics.
- Add a destination-versus-scratch include test that checks the destination rules are honored and scratch-only auxiliary config does not block the merge or its cleanup.
- Run after TASKS-557 and TASKS-558 to use the finalized worktree and auxiliary-config boundaries.

## Verification

Run the merge and discovery integration tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
