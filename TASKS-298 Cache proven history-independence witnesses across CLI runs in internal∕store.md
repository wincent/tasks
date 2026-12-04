# TASKS-298: Cache proven history-independence witnesses across CLI runs in internal/store

Status: merged

## Description

Eliminate the per-process `O(total repository history)` `git_merge_bases` walk in `checkHistoryIndependence`, identified in the performance audit (`TASKS-283`) at `cd8289f83615625f7686e4544b899a4c3dd72e8f`, using pure Go inside `internal/store` with no new dependencies or C/cgo changes.

## Problem

Every CLI command that opens the task store calls `historyIndependenceCache.check` (`internal/store/store.go:104`, via `openWithDetailed` at `store.go:218` and `inspectWithDetailed` at `preview.go:164`). Because `sharedHistoryIndependence` (`internal/store/store.go:59`) lives only in process memory, every fresh CLI process misses the cache and invokes `repo.MergeBases(tasksID, ref.ID)`. Since `refs/heads/tasks` and `default_target_branch` are intentionally disjoint orphan branches, `git_merge_bases` traverses the entire reachable commit history of `main` (and `tasks`) back to root on every invocation even with a `commit-graph`: measured `54-58 ms` at 10k commits, `190-195 ms` at 50k commits, and `580-630 ms` at 150k commits for `tasks show 1 --raw`.

## Fix Approach

- Keep the entire implementation in pure Go inside `internal/store` (`internal/store/store.go`, using existing `internal/state` helpers `state.ReadRegular` / `state.AtomicWrite` and respecting ADR-0008 and ADR-0010).
- Persist a small bounded witness file under `filepath.Join(commonDir, "tasks")` recording proven-independent `(tasksID, targetID)` pairs (never caching errors, non-independent results, or symbolic target refs).
- Only write the witness file best-effort when `filepath.Join(commonDir, "tasks")` already exists so read-only commands on uninitialized checkouts never create `.git/tasks/`.
- On lookup in `historyIndependenceCache.check`:
  1. Return immediately on an exact `(tasksID, targetID)` hit from in-memory or persisted witnesses.
  2. When `tasksID` and/or `targetID` advanced from a cached proven-independent pair `(oldTasksID, oldTargetID)`, run a bounded backward commit walk (e.g., max 256 commits using existing `repo.CommitInfo`) from `tasksID` stopping at `oldTasksID` (`deltaT`) and from `targetID` stopping at `oldTargetID` (`deltaM`). If every branch of both walks reaches the cached tip without hitting a root commit or the step budget and `deltaT` and `deltaM` are disjoint, `ancestors(tasksID) intersect ancestors(targetID)` is provably empty; record the new `(tasksID, targetID)` pair without calling `repo.MergeBases`.
  3. Fail closed to `repo.MergeBases(tasksID, ref.ID)` on any miss, rebase, root commit, step-budget overflow, missing OID, or missing/corrupt/non-regular witness file.
- Add thorough tests in `internal/store/independence_test.go` covering exact cross-process cache hits, incremental forward advances (linear and merge commits on `main` and `tasks`), rebases/root commits/budget overflow failing closed to `MergeBases`, shared-history detection remaining fail-closed, corrupt/symlink witness files failing closed, and read-only commands not creating `.git/tasks/`.

## Verification

- `go test -count=1 ./internal/store`
- `bin/test`, `bin/vet`, `bin/check-format`
