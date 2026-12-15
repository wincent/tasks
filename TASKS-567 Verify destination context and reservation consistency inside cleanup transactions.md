# TASKS-567: Verify destination context and reservation consistency inside cleanup transactions

Status: merged

## Description

Follow-up to TASKS-551, reviewed at `abfdcbd`. The speculative non-ancestor merge simulation in `src/cli/workflow/cleanup.rs` depends on destination checkout/index/attributes/config that the three pinned ref OIDs do not identify. Passes 1 and 2 can accept that result after the policy has changed. The final reservation scan also reads HEAD and operation markers separately; a reservation moving between them can be missed.

## Acceptance

- Before destructive action, revalidate a non-ancestor result against fresh destination context inside the prepared ref locks, in both passes. Keep preflight as a filter, the ancestry shortcut, one live task lock, exact ref pins, and sorted results.
- Reject an inconsistent reservation observation rather than treating it as unreserved. Reuse the existing final reservation checker and preserve rebase/bisect handling.
- Add separate regression coverage for policy changes with unchanged ref OIDs and for inconsistent HEAD/operation-state observations. Use deterministic coordination, not sleeps.

## Verification

Run cleanup tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
