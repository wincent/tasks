# TASKS-553: Preserve ticket identity and refresh checkout state for locked store writes

Status: active

## Description

## Problem

TASKS-531 follow-ups at `4c25a66`: `src/cli/mod.rs::cmd_archive` resolves an explicit ticket in the caller's prefix and takes that namespace's task locks, but `src/store/archive.rs::move_tasks` can refresh to a new prefix and apply the same number to a different ticket. A test in `tests/integration/store_mutations.rs` codifies that wrong-ticket result. Separately, `src/store/artifacts.rs::store_artifacts` checks the ref under lock but reads ticket existence through stale checkout state, and `src/store/commit.rs::commit_spec_locked` treats an absent canonical path as prospective even when the branch was newly checked out elsewhere.

## Acceptance

- Keep the caller's expected ticket namespace through archive and unarchive; reject a prefix mismatch rather than changing the selected identity or locking the wrong task. Replace the rebinding assertion with refusal and unchanged refs and tickets.
- Reuse nonmutating store checkout validation under `metadata_lock` before using prospective state. Refuse an artifact write for a ticket missing from a newly materialized checkout, and refuse a direct metadata commit when the tasks branch was newly checked out at an unexpected path. Preserve exact-head checks and existing mirror/bootstrap semantics.
- Give each independent scenario its own test in `tests/integration/store_mutations.rs`; prefer splitting the touched refresh mega-test over adding more setups to it.

## Verification

Run the store mutation and transaction tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
