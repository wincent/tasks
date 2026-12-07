# TASKS-331: Fix tasks cleanup branch reservations, protected topics, merge-attr simulation, preview/--apply parity, and TTY sanitization

Status: merged
Topic: rust

## Description

Fix all safety, completeness, and output regressions in `tasks cleanup` (`src/cli/workflow.rs:4870-5090`, `src/transactions.rs:1043-1155`, `src/cli/mod.rs:1700-1745`) compared to Go (`main` @ `6a04a0e`).

## Scope & Required Changes

- **Branch reservations (`internal/cli/cleanup_branches.go:15-210`)**:
  - Port `inspectBranchReservations` checking: primary worktree checkout, all linked worktrees, invalid worktrees (keep all branches with `cannot check branch use in invalid worktree ...; inspect \`git worktree list\``), active `rebase-merge`/`rebase-apply` (`head-name` and `update-refs`), and active `BISECT_START`.
  - Evaluate branch reservations in both preview (using simulated retained checkouts) and `--apply` (using fresh checkouts under lock).
- **Protected `Topic:` enforcement (`src/cli/workflow.rs:4922`, `src/store/mod.rs:562`)**:
  - Normalize protected topic keys case-insensitively (`refs/heads/<topic_lower>`).
  - Include uncommitted working-tree topics when `tasks/` is checked out.
  - Fail closed on invalid archive bucket directories in `committed_topics()` (keeping all branches with `cannot verify task destinations: ...`).
  - Re-verify committed and working-tree topics under lock in `--apply` and pin `refs/heads/tasks` in `RefTransaction::prepare`'s `expected` map (ADR-0009).
- **Destination selection fail-closed (`src/cli/workflow.rs:4939-4943`)**:
  - Fall back to `default_target_branch` ONLY on `TaskNotFound`, never on malformed/unreadable task files.
  - When `tasks/` worktree is present, verify it is checked out to `refs/heads/tasks` and the ticket file has no uncommitted manual changes before trusting its destination; keep the candidate on error.
- **Squash-merge simulation & `.gitattributes` safety (`src/transactions.rs:1043-1155`, `src/cli/workflow.rs:4909-4915`)**:
  - Inspect changed paths for custom/union `merge` attributes (both committed tree and checked-out destination working tree, matching Go `checkCleanupMergeAttrs` in `internal/git/merge_integration.go:445-466`) and refuse integration on unsupported cleanup merge attributes.
  - Pass `checked_out = true` and destination worktree config when the destination branch is checked out.
  - Check `is_shallow()` before returning `Ok(false)` on missing merge-base so shallow clones report `cannot simulate cleanup merge with shallow history`.
  - Treat per-branch merge simulation/config errors (e.g. `branch.main.mergeoptions`, task conflict markers) as per-item `Keep` rather than aborting the entire command.
- **Shared preview/`--apply` eligibility, `Keep` reporting, ordering, locking, and TTY sanitization (`src/cli/mod.rs:1704-1745`, `src/cli/workflow.rs:4970-5085`)**:
  - Share per-item worktree safety checks (dirty, locked, `MERGE_HEAD`, `skip-worktree`, `assume-unchanged`, cwd-inside-worktree, submodules/`has_gitlink`, nested `.git`, nested registered worktrees, active task lock & `checkout-use` lock) between preview and `--apply`.
  - Emit `Keep <label>: <reason>` for every ineligible matching worktree and branch in both preview and `--apply`; suppress the TTY `--apply` hint when 0 items would be removed.
  - In `--apply`, never abort the entire batch on a single ineligible item (dirty, locked, busy lock, cwd-inside-worktree, etc.): record `Keep <label>: <reason>`, continue cleaning remaining eligible items (Pass 1 worktrees, Pass 2 branches using retained worktrees), and exit 0.
  - Sort Pass 1 worktrees by cleaned worktree path and Pass 2 branches by ref name.
  - Pass `Presentation` into `apply_cleanup` and sanitize all `--apply` worktree/branch labels and reasons with `p.inline(...)` / `p.text(...)` to prevent TTY ANSI escape injection.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add integration tests covering primary checkout / active rebase / active bisect / invalid worktree branch reservations, submodule / nested `.git` / nested worktree refusal, case-insensitive & uncommitted & invalid-bucket protected `Topic:`, malformed/dirty/detached `tasks/` destination selection, `*.txt merge=union` committed & uncommitted `.gitattributes`, shallow clone reason, mixed batch preview & `--apply` continuing past dirty/locked/cwd/busy items with `Keep` lines, sorted worktree ordering, and PTY ANSI sanitization in `--apply`.
