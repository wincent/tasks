# TASKS-573: Validate serialized tree modes and changed merge inputs before normalization

Status: active

## Description

Follow-up to TASKS-555, reviewed at `abfdcbd`. In `src/sparse_merge.rs`, the raw-mode validation sees decoded modes, which can collapse distinct serialized mode tokens to one value. A mode-only change can therefore appear unchanged. The divergent three-way merge also lets gix process original inputs before the validating diff, which is too late to detect input entries normalized by the merge.

## Acceptance

- Validate the original spelling of changed mode tokens before any decoded equality shortcut. Share the raw-entry validation boundary across diff, baseline, and on-demand lookup as appropriate.
- Validate changed entries in original three-way inputs before merge planning normalizes them, and retain validation of the result. Skip identical subtree OIDs; do not restore full index expansion or add a dependency.
- Add source-level coverage for different serialized mode tokens with the same decoded fields, and a divergent-input case. Confirm rejected input leaves the index, checkout, and merge state unchanged.

## Verification

Run the sparse merge and checkout tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
