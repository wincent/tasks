# TASKS-564: Make cleanup safety scans independent of untracked display settings

Status: blocked

## Description

Follow-up to TASKS-551/552/558, reviewed at `abfdcbd`. `src/inspect.rs::status_and_index_audit` treats `status.showUntrackedFiles=no` as a reason to skip the directory walk. That behavior is suitable for display, not for cleanup: it can hide ordinary untracked files from worktree removal and hide untracked tickets or destination protection from Pass 2.

## Acceptance

- Give destructive and metadata-safety callers a mandatory untracked scan independent of display config. Preserve intended user-facing status behavior, literal-path scoping, and each safety caller's separate ignored-file policy.
- Check both cleanup passes with `status.showUntrackedFiles=no`: preserve a checkout with ordinary untracked files and respect untracked ticket state and destination protection. Keep task/ref state unchanged on refusal.

## Verification

Run the inspect, cleanup, and store mutation tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
