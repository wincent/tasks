# TASKS-566: Validate both cached tasks checkout states before locked store writes

Status: merged

## Description

Follow-up to TASKS-553, reviewed at `abfdcbd`. In `src/store/commit.rs::commit_spec_locked` and `src/store/artifacts.rs::store_artifacts`, locked checkout validation is conditional on `!self.checked_out`. A stale checked-out store can reopen a different repository on a branch also named `tasks`. The branch name alone does not establish registration, common directory, or the expected head; the operation can split ref publication and checkout mirroring across two repositories.

## Acceptance

- Validate registration, repository identity, and expected head under the metadata lock for both cached checkout states before selecting ticket data or planning a mirror. Reuse the validated checkout through the locked operation rather than reopening an unchecked path.
- Preserve the prospective bootstrap, exact-head and no-checkout semantics, and the namespace guard from TASKS-553.
- Cover stale checked-out handles in both entry points. Assert the original and replacement repositories' refs, indexes, and files stay unchanged on refusal. Use separate regression tests for independent cases.

## Verification

Run the store mutation, artifact, and transaction tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
