# TASKS-560: Reject valueless core.hooksPath before fast-forward merges and resumed launches

Status: blocked

## Description

## Problem

TASKS-535 follow-up at `4c25a66`. The resolver in `src/cli/workflow/hooks.rs` rejects a valueless `core.hooksPath`, but fast-forward publication in `src/cli/workflow/merge.rs` can move a destination ref before validation. An unchecked-out destination can move with no diagnostic. In `src/cli/workflow/launch.rs`, the first run can leave a newly created checkout after a config error, and the next run can reuse it without validating the same setting.

## Acceptance

- Validate the effective winner before publication for both types of fast-forward destination and before launch for both new and reused checkouts. Use the already-selected destination or task context, not the caller's unrelated worktree config.
- Preserve the distinction between an explicitly empty setting and a valueless setting. Preserve warning-only handling for actual post-merge hook execution failures and do not rerun post-checkout merely on resume.
- Add CLI coverage for both fast-forward cases with unchanged refs, and for repeated launch attempts with no worker invocation. Record the valueless rule in ADR-0008's existing hooks bullet. Run after TASKS-559 to avoid overlapping merge edits.

## Verification

Run the merge hook and launch tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
