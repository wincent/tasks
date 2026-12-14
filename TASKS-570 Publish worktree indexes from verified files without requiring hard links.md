# TASKS-570: Publish worktree indexes from verified files without requiring hard links

Status: merged

## Description

Follow-up to TASKS-557, reviewed at `abfdcbd`. `src/worktrees.rs::write_worktree_index_at` drops the synced writer FD, publishes the public `index.lock` name with `linkat`, and unlinks that name without an ownership check. Final registration verification can reject a mismatch but cannot undo publication. This path also lacks TASKS-556's no-replace rename support.

## Acceptance

- Publish the verified, synced index using protected, identity-checked, no-replace staging; reuse the durable file primitives where appropriate. Preserve mutual exclusion with Git and ensure cleanup never removes an unowned lock entry. Do not silently overwrite an existing index.
- Preserve FD-anchored publication and sync ordering for attached and detached worktrees. Prefer atomic no-replace rename where supported rather than requiring hard links.
- Add an index publication regression that checks the source-identity invariant and lock ownership at the publication boundary. Cover successful no-hard-link publication or document any platform simulation.

## Verification

Run worktree and safe filesystem tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
