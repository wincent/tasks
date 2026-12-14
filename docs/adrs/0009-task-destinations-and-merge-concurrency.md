# ADR-0009: Task destinations, metadata pinning, and effective-merge cleanup

## Status

Accepted.

## Context

In `tasks`, each ticket executes in its own isolated task branch and worktree, then merges into a local destination branch. Supporting only a hardcoded `main` branch makes multi-task feature work awkward, while letting external `git` commands, hooks, and concurrent `tasks` invocations operate on the same repository creates subtle races:

- A task can be retargeted on `refs/heads/tasks` while a merge or hook is in flight.
- A destination topic branch may not exist yet when a task is filed, may not be checked out in any worktree when merged, or may have its own `onbranch` signing or `merge.ff` policy.
- Users sometimes squash, rebase, or cherry-pick a task branch onto its destination outside `tasks`, leaving the branch tip unreachable by strict Git ancestry even though its exact changes are already on the destination.
- A destructive cleanup pass that caches destination tips or worktree `HEAD` OIDs can misclassify branches if a destination is rewritten or rewound mid-pass.

## Decision

Model task destinations explicitly, pin confirmed metadata revisions across concurrent boundaries, evaluate unchecked-out destinations in their own configuration context, and verify cleanup safety against fresh destination state.

### Task-level destinations and deferred topic creation

- Every task targets the repository's `default_target_branch` ([ADR-0007](0007-two-tier-configuration-model.md)) unless its ticket records an explicit local `Topic:` branch. Omit `Topic:` when `--topic` matches `default_target_branch`, and preserve `Topic: main` as a normal custom topic when `default_target_branch` is not `main`.
- Defer creation of missing topic branches until the task's first launch rather than creating them at `tasks create`, basing newly auto-created topics on `default_target_branch` (with its ref pinned in the transaction). Never auto-create a missing `default_target_branch`, and preserve existing task work if its recorded topic later disappears.
- When rerunning a previously merged task, inspect ancestry against the recorded destination: start at the current destination tip if it already contains the retained task tip (preserving fast-forward mergeability), and resume the retained task branch if it still has unmerged commits.

### Optimistic metadata pinning instead of cross-hook locking

- Do not hold workflow locks across external Git hooks, and do not re-snapshot `refs/heads/tasks` at write time after reading a task or running hooks.
- Capture the confirmed `refs/heads/tasks` tip before reading or confirming a merge destination and pin that exact revision as the write precondition of the publication transaction. If a direct Git commit or concurrent `tasks` command retargets or edits the task in the meantime, reject the stale update rather than silently clobbering it.

### Target-branch configuration for unchecked-out destinations

- When merging into a topic branch that is not checked out in any worktree, resolve `merge.ff` and commit signing/verification policy from shared repository configuration evaluated in the target branch's context (so `onbranch` includes apply), isolated from the caller's worktree settings. Resolve relative signer and verifier paths against the common Git directory when no destination worktree exists.

### Effective-merge cleanup and fresh `--apply` resolution

- During `tasks cleanup`, consider a task branch safe to remove when its tip is an ancestor of its recorded destination or when an effective-merge check proves its changes are already present in the current destination tree (covering squash, rebase, and cherry-pick workflows without trusting `Status: merged` alone).
- Protect any task branch that is currently recorded as the destination of another task.
- Restrict reusing cached destination tips, ticket scans, and checkout lists for final decisions strictly to read-only previews (`!apply`). During destructive `tasks cleanup --apply`, Pass 2 may use an unlocked speculative batched preflight (batched ticket destination reads, shared destination-tip lookups, and shared checkout inspection) only to filter out ineligible branches before locking; no destructive decision may rely on that preflight alone. For every candidate that reaches removal, `--apply` pins the exact task branch, destination ref, and `refs/heads/tasks` OIDs with `RefTransaction` ref locks (`RefTransaction::lock_refs` for worktrees, CAS `RefTransaction::prepare` for branches) and, after preparing the ref locks and before committing, re-verifies mutable ticket cleanliness and destination selection, recorded destination protection (committed topics at the pinned metadata revision plus fresh working-tree topics), and fresh worktree `HEAD` and branch reservations via `list_checkouts_for_cleanup` so no destructive decision can rely on stale ref or non-ref state.

## Consequences

Topic-branch workflows compose cleanly with `default_target_branch`, concurrent Git activity cannot silently undo retargets or violate destination branch signing policies, and `tasks cleanup` removes effectively merged branches safely without deleting unmerged work after a mid-pass rewind.

The trade-offs are extra transaction preconditions (stale merges or recordings fail cleanly and ask the user to retry rather than overwriting concurrent edits) and additional per-candidate ref and tree checks during `tasks cleanup --apply`.
