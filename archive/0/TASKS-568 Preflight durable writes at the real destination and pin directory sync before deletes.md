# TASKS-568: Preflight durable writes at the real destination and pin directory sync before deletes

Status: merged

## Description

Follow-up to TASKS-556, reviewed at `abfdcbd`. `src/safe_fs.rs::preflight_worktree_durable_create_only` probes inside a private directory once per device, which does not establish that the real parent permits the operation. In `src/store/commit.rs::sync_checked_out_worktree_spec`, pre-delete sync reopens pathnames rather than syncing the directories that received the published files. The ref can advance on a destination-specific refusal, or an archive source can be removed after syncing a different destination directory.

## Acceptance

- Verify publication capability at each distinct real destination parent, or use staging that equivalently checks the installation that will be attempted. Do not infer per-directory policy from `st_dev` alone. Refuse when unsupported publication is known before moving the ref or removing a source.
- Retain the publication directory descriptors through sync and verify intended destination bindings before deleting archive sources. Preserve atomic no-replace semantics, durable Git commits, and batching where the identity guarantees permit it.
- Test a destination-specific refusal separately from a global failure and verify that the delete phase refuses when its durability/identity precondition fails. Record any simulated or platform-specific coverage.

## Verification

Run safe filesystem, archive, and store mutation tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
