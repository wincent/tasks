# TASKS-110: Avoid caching destination branch tips in cleanup --apply

Status: merged

## Description

Follow-up from the final review sweep of TASKS-85 through TASKS-107 (specifically TASKS-100 and TASKS-101).

In `internal/cli/command_cleanup.go`, `cleanupPass.tip` (lines 371-388) caches resolved destination branch tips (`p.tips[dest]`) across both preview (`apply == false`) and destructive apply (`apply == true`) passes. During `tasks cleanup --apply`, if a destination branch (such as `main` or a topic branch) is concurrently rewritten or rewound between removing two worktrees or branches, later iterations reuse the stale cached tip. When `repo.IsAncestor(source, staleTip)` returns true (before `destinationCheckout` is consulted), `cleanup --apply` can delete a worktree or branch that is no longer merged into the live destination.

Separately, in `cleanupPass.freshCheckouts` (`internal/cli/command_cleanup.go:246-315`), caching worktree entries by `HEAD` file stat preserves `Head.Branch` accurately (branch switches atomically replace `HEAD`), but leaves `Head.ID` stale when a checked-out branch advances without modifying `HEAD`. Current callers only rely on `Head.Branch` (`cleanupIntegrated` re-opens the destination checkout and re-reads `summary.Head`), so documenting that invariant or clearing cached `Head.ID` on cache hit prevents future misuse.

## Steps

1. Restrict destination tip caching in `cleanupPass.tip` (`internal/cli/command_cleanup.go`) to preview mode (`!p.apply`), resolving `dest.tip(p.repo, p.defaultTarget)` fresh per candidate in `--apply` mode (mirroring `cleanupPass.destinationCheckout`).
2. Document that `cleanupPass.freshCheckouts` guarantees fresh `Head.Branch` rather than `Head.ID` on cache hits (or zero `Head.ID` on cache hit if no caller reads it, verifying all callers first).
3. Update `TestCleanupPassCachesDestinationTips` in `internal/cli/cleanup_destination_test.go` to cover both preview caching and fresh resolution when `apply == true` (including detecting a destination branch change mid-pass).
4. Verify with `bin/test`, `bin/vet`, and `bin/check-format`.
