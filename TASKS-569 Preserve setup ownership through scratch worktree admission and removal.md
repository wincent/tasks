# TASKS-569: Preserve setup ownership through scratch worktree admission and removal

Status: merged

## Description

Follow-up to TASKS-557/559, reviewed at `abfdcbd`. In `src/worktrees.rs`, the identity opened after creating a named admin directory proves the current name binding, not that setup created the directory. In `src/cli/workflow/merge.rs`, the successful setup path returns only a pathname, so scratch admission and final removal do not require the identities that setup verified.

## Acceptance

- Establish and retain creation ownership before a registration becomes visible, or retain it on error when ownership is uncertain. Use the existing verified filesystem primitives and preserve exclusive creation and collision behavior.
- Carry both checkout and admin identities from successful setup through the frozen-config scratch open and checked removal. Reject a changed identity before mutation or removal. Preserve the frozen destination rules and verified cleanup for normal setup failures.
- Use deterministic seam tests for the creation-to-first-pin and setup-to-consumer identity handoffs. Cover both acceptance of the original identities and preservation on a mismatch. Coordinate with TASKS-565's removal boundary.

## Verification

Run the worktree, merge, and inspect tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
