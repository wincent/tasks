# TASKS-579: Fix Linux O_PATH error assertion in info_rules unreadable directory test

Status: active

## Description

Follow-up to TASKS-571, reviewed at `0f989b8`. In `src/info_rules.rs`, `worktree_attributes_stack_is_lazy_and_fails_closed_only_on_queried_unreadable_dir` sets `unrelated/` to mode `0o000` and asserts `err.contains("cannot inspect Git .gitattributes directory")`. Because `sys::openat_dir_search_nofollow` (`src/sys/fs.rs`) uses `O_SEARCH` on macOS and `O_PATH` on Linux, Linux `openat(..., O_PATH | O_DIRECTORY | O_NOFOLLOW)` does not check permissions on `unrelated/` itself; the `EACCES` failure happens on the subsequent `openat_readonly_nofollow(&cur_fd, c".gitattributes")` in `read_worktree_gitattributes_at`, returning `"cannot read Git .gitattributes file ..."`. Runtime fail-closed behavior holds on both platforms, but this unit test will fail on Linux CI (`ubuntu-26.04`). The test also restores permissions with raw `fs::set_permissions` instead of `PermissionsGuard`.

## Acceptance

- Make `worktree_attributes_stack_is_lazy_and_fails_closed_only_on_queried_unreadable_dir` pass reliably on both macOS (`O_SEARCH`) and Linux (`O_PATH`) by accepting either fail-closed diagnostic prefix (or unifying the diagnostic in `read_worktree_gitattributes_at`) while still asserting that the queried unreadable path fails closed.
- Use `crate::test_common::PermissionsGuard` for the `0o000` directory mode so an assertion failure cannot leave an unreadable directory behind during `TempDir` cleanup.
- Preserve lazy worktree-first attribute loading and fail-closed behavior for unreadable directories and files.

## Verification

Run `cargo test --lib info_rules::tests`, then `bin/test`, `bin/vet`, and `bin/check-format`.
