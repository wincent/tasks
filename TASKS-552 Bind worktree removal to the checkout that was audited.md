# TASKS-552: Bind worktree removal to the checkout that was audited

Status: active

## Description

## Problem

Follow-up to TASKS-530 at `4c25a66`. In `src/inspect.rs`, `verify_worktree_removable_inner` opens `expected.work_dir`, while `remove_worktree_with_cwd_and_config` finally checks and removes `want_path`. The latter check does not prove which directory was audited if the binding to the former changed. The new implementation no longer rechecks the expected path after the audit.

## Acceptance

- Tie successful audit and recursive removal to the same verified worktree identity, and reject changed path bindings before removal. Preserve current cwd, registration, HEAD, dirty state, nested worktree, and lock protections. Do not follow symlinked parents. Retain the checked admin-directory removal boundary.
- Add a deterministic boundary test that checks a changed binding is refused and directories are preserved, in addition to the existing stationary-ancestor coverage in `tests/integration/inspect.rs`. Keep filesystem wrappers in the existing safe FD boundary.

## Verification

Run the inspect and cleanup tests, then `bin/test`, `bin/vet`, and `bin/check-format`.
