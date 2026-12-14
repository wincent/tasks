# TASKS-575: Refresh hooksPath after merge lock waits and successful post-checkout hooks

Status: active

## Description

Follow-up to TASKS-560, reviewed at `abfdcbd`. The unchecked-out fast-forward path in `src/cli/workflow/merge.rs` validates destination records captured before `merge.lock`. Unlike the checked-out case, it can miss a newly valueless winning setting. A fresh launch in `src/cli/workflow/launch.rs` can also continue after a successful post-checkout hook makes the winning setting valueless.

## Acceptance

- Re-evaluate the unchecked-out destination's winning hook setting in the locked publication phase. Keep branch-context configuration and exact ref preconditions; preserve warning-only handling for actual post-merge execution failures.
- Revalidate the selected task checkout and its effective setting after a successful post-checkout hook, without rerunning that hook and without changing valid resume behavior.
- Add independent tests for invalidation during a merge lock wait and during a successful one-shot checkout hook. Assert no destination publication or Pi invocation respectively.

## Verification

Run merge hook and launch lifecycle tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
