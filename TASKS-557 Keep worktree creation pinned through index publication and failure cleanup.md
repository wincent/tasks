# TASKS-557: Keep worktree creation pinned through index publication and failure cleanup

Status: active

## Description

## Problem

TASKS-533 follow-up at `4c25a66`. In `src/worktrees.rs`, both setup paths consume their pinned admin and destination FDs during directory sync, then materialize files and publish the index by pathname. A changed binding can split the index from the directory containing the registration's HEAD. In `src/cli/workflow/merge.rs::build_merge_commit`, the setup error path also attempts to remove an admin path even if creation failed before the caller owned the registration.

## Acceptance

- Keep the verified descriptors and identities through attached and detached materialization and index publication. Bind index installation to the verified admin directory and verify both final registrations before returning success. Preserve retained-partial-state behavior and durability ordering.
- Have the merge error path remove only registrations created by this invocation that still match its ownership/identity evidence. Preserve preexisting or replaced registrations. Coordinate with TASKS-552 rather than introducing a competing removal boundary.
- Extend the existing FD setup tests through materialization and index installation, and cover collision preservation in the merge error path. Reuse safe filesystem/FD wrappers, with no new dependency.

## Verification

Run worktree and merge tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
