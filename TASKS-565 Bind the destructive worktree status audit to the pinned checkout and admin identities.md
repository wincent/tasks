# TASKS-565: Bind the destructive worktree status audit to the pinned checkout and admin identities

Status: blocked

## Description

Follow-up to TASKS-552, reviewed at `abfdcbd`. `src/inspect.rs::verify_worktree_removable_inner` checks the pinned worktree identity before and after the audit, but the status, index, and HEAD reads still use paths. Only the nested-repository scan uses the pinned descriptor directly. Matching endpoint identities does not prove that the audit actually read the checkout and registration being removed.

## Acceptance

- Bind the inputs of the destructive cleanliness and HEAD audit to the same pinned checkout and admin identities used by removal. If that cannot be established, retain the worktree and registration. Revalidate live bindings at removal and preserve cwd, dirty-state, nested-repository, and operation-lock protections.
- Add a deterministic defensive regression at the status-read boundary that verifies refusal when an audit's binding cannot be established. The existing pre/post-audit identity tests must remain meaningful.
- Reuse the normal inspection and safe FD boundaries instead of creating a second full status implementation. Follow ADR-0008 and ADR-0014.

## Verification

Run the inspect and cleanup tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
