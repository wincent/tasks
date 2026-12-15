# TASKS-582: Remove same-UID syscall-race and ABA hardening outside ADR-0008 non-goals

Status: active

## Description

## Problem

Follow-up tasks from the recent audit wave (`TASKS-552`, `TASKS-556`, `TASKS-557`, `TASKS-565`, `TASKS-568`, `TASKS-569`, `TASKS-570`) implemented extensive machinery to defend against an active same-UID adversary performing micro-TOCTOU and ABA swaps inside `.git/` and local worktrees. This grew `src/safe_fs.rs` to ~5,900 lines, `src/inspect.rs` to ~5,400 lines, and `src/worktrees.rs` to ~3,900 lines, introduced OS-specific paths (`/.vol/<dev>/<ino>`, `/proc/self/fd/<fd>`) and multiple production hook/thread-local test seams (`publish_test_seam`, `RemoveWorktreeHooks`, `WorktreeSetupHooks`, `IntegrationWorktreeHooks`), and added thousands of lines of synthetic seam-only unit tests—all for a threat model explicitly excluded as a non-goal in `docs/adrs/0008-security-trust-boundaries.md`.

Run after the ADR-0008 non-goals task (and after `TASKS-579`/`TASKS-580` finish so there are no merge conflicts in `src/safe_fs.rs`).

## Fix Approach

Remove the active same-UID syscall-race / ABA machinery and its synthetic seam-only tests while preserving all legitimate ADR-0008 untrusted-repo, ADR-0009 concurrency, and ADR-0010 crash-safety invariants:

- **Remove ABA descriptor-path indirection for worktree status audits:** Remove `PinnedDirPath` (`/.vol/` and `/proc/self/fd/`) from `src/safe_fs.rs`, `open_pinned_linked_worktree` from `src/discovery.rs`, and `PinnedStatusInputs` / `RemoveWorktreeHooks` from `src/inspect.rs`. Keep straightforward `open_fail_closed` / `open_fail_closed_with_config_override` on canonical `want_path`, pre- and post-audit `(dev, ino)` and `expected.work_dir` checks, `UntrackedScan::Mandatory`, FD-anchored `check_no_nested_git_repos_from_fd`, and `open_dir_nofollow_from_root` + `remove_dir_all_at` for symlink-safe recursive removal.
- **Simplify durable file and worktree-index publication:** Remove `StageDirGuard`, `publish_staged_create_only_at`, `OwnedLockFile`, `publish_test_seam` (thread-local syscall mocks), `preflight_worktree_durable_create_only`, and `WorktreeDurableBatch` from `src/safe_fs.rs`. Keep direct `parent_fd`-anchored temp-file write + `sync_all()` + atomic install (`renameat_noreplace` with `linkat` fallback when `replace == false`, `renameat` when `replace == true`), returning touched directories to `state::DurableBatch` and still flushing upsert directories before deleting archive sources in `src/store/commit.rs`. In `src/worktrees.rs::write_worktree_index_at`, write `index.lock` directly via `openat_create_excl_nofollow`, `sync_all()`, install via `renameat_noreplace` (with `linkat` fallback), unlink `index.lock`, and sync `wt_admin_fd`.
- **Simplify worktree creation and scratch ownership handoff:** Remove `create_exclusive_dir_pinned_at`, `WorktreeSetupHooks`, and `IntegrationWorktreeHooks`. Create destination and admin directories directly via anchored `sys::mkdirat` + `sys::openat_dir_nofollow` (preserving collision refusal and FD-anchored admin file writes/syncs). Keep collision-safe error cleanup in `src/cli/workflow/merge.rs::build_merge_commit` using simple created-by-us tracking (only removing an admin registration if our own `mkdirat` created it) and `open_fail_closed_with_config_override` for frozen destination config.
- **Prune synthetic seam tests and unused helpers:** Remove unit tests that existed solely to exercise `publish_test_seam`, ABA swaps, or the removed hook structs, and prune any `src/safe_fs.rs` / `src/inspect.rs` / `src/sys/fs.rs` helpers left genuinely unused after simplification (keep `sys::renameat_noreplace`, `open_dir_nofollow_from_root`, `remove_dir_all_at`, and all ADR-0008/0009/0010/0014 guards and real behavioral tests intact).

## Acceptance

- Significant net reduction in production and inline-test complexity across `src/safe_fs.rs`, `src/inspect.rs`, `src/worktrees.rs`, `src/discovery.rs`, `src/store/commit.rs`, and `src/cli/workflow/merge.rs`, with `PinnedDirPath`, `StageDirGuard`, `OwnedLockFile`, `WorktreeDurableBatch`, `create_exclusive_dir_pinned_at`, `publish_test_seam`, and the removed `*Hooks` structs deleted.
- All standing ADR-0008 (untrusted repos, symlinks/FIFOs, external filters/drivers, ownership), ADR-0009 (merge concurrency, cleanup revalidation), ADR-0010 (atomic write + fsync + dir-sync before ref publication / archive source removal), and ADR-0014 (`unsafe` boundary) invariants and behavioral tests remain passing.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
