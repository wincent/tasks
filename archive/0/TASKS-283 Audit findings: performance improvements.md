# TASKS-283: Audit findings: performance improvements

Status: closed

## Description

Read-only performance audit of the entire codebase at `HEAD` `cd8289f83615625f7686e4544b899a4c3dd72e8f`, applying the strict cost-benefit bar from `docs/adrs/0012-in-process-libgit2-and-c-hot-paths.md` and `docs/adrs/0005-minimize-dependency-footprint.md`.

## Verdict

Found 4 verified, measured performance issues (3 scaling cliffs and 1 duplicate preview-merge path). All other core hot paths (`TaskHistory.LastUpdates`, `ScanSummaries`/`ScanCache`, `watchStateCache`, `CommittedTopics`/`ScanTopicBlobs`, `EditTree`, `tail.ActivityTracker`, `piProgress`, config caching, sparse pattern matching, and `ReferenceExact`) already perform well.

## Verification Performed

- Ran existing Go benchmarks read-only across `./internal/store`, `./internal/tail`, `./internal/cli`, and `./internal/git` (`go test -run=^$ -bench=. -benchtime=100ms ...`) on Apple M3 Max (`darwin/arm64`).
- Measured wall-clock latency and scaling curves against isolated synthetic repositories in `/tmp` (cleaned up on exit) using a temporary build of `./cmd/tasks`.

## Findings

### High Impact

1. **`checkHistoryIndependence` performs an `O(total repository history)` commit-graph walk on every CLI process invocation** (`internal/store/store.go:104` `historyIndependenceCache.check`, `internal/store/store.go:59` `sharedHistoryIndependence`, `internal/store/store.go:218` `openWithDetailed`, `internal/store/preview.go:164` `inspectWithDetailed`)
   - **Rationale**: Every CLI command that opens the task store (`show`, `list`, `search`, `status`, `create`, `edit`, `comment`, `close`, `archive`, `unarchive`, `cleanup`, `tail`, `sh`, `store`, `run`, `go`, `pi`, `merge`, `init`, plus each worker spawned by `tasks run --parallel`) calls `checkHistoryIndependence(tasks, common, head.ID, targetBranch)`. Because `sharedHistoryIndependence` lives only in process memory, every fresh CLI process misses the cache and invokes `repo.MergeBases(tasksID, ref.ID)` (`git_merge_bases`). Since `refs/heads/tasks` and `default_target_branch` (`main`) are intentionally disjoint orphan branches with no common ancestor, `git_merge_bases` unconditionally traverses the entire reachable commit history of `main` (and `tasks`) all the way back to the root commit(s) on every invocation, even when Git's `commit-graph` is present.
   - **Measured latency (Apple M3 Max, packed repo, minimal linear commits, `tasks show 1 --raw`)**: `19.0 ms` at 100 commits on `main`; `54.4-58.2 ms` at 10,000 commits; `190.1-192.6 ms` at 50,000 commits (`191.9-195.5 ms` with `git commit-graph write --reachable`); `579.6-629.6 ms` at 150,000 commits.
   - **Recommended fix**: Keep this purely in Go inside `internal/store` with no new dependencies and no C/cgo changes. Persist a small bounded cache of proven-independent `(tasksID, targetID)` pairs in a local file inside `filepath.Join(commonDir, "tasks")` (reading via `state.ReadRegular` and writing best-effort via `state.AtomicWrite` only when the local state directory already exists so read-only commands on uninitialized checkouts never create `.git/tasks/`). On lookup: (1) return immediately on an exact `(tasksID, targetID)` hit; (2) when tips advance from a cached proven-independent pair `(oldTasksID, oldTargetID)`, run a bounded backward commit walk (e.g., max 256 commits using existing `repo.CommitInfo`) from `tasksID` stopping at `oldTasksID` (`deltaT`) and from `targetID` stopping at `oldTargetID` (`deltaM`) -- if every path reaches the cached tip without hitting a root or the step budget and `deltaT` and `deltaM` are disjoint, `ancestors(tasksID) intersect ancestors(targetID)` is provably empty, so record the new pair without a full walk; (3) fail closed to `repo.MergeBases(tasksID, ref.ID)` on any miss, rebase, root commit, budget overflow, or missing/corrupt/non-regular cache file. Never cache errors, non-independent results, or symbolic target refs.

2. **`tasks cleanup --apply` scales quadratically `O(B * N)` across retained merged task branches `B` and total tasks `N`** (`internal/cli/command_cleanup.go:130` `cleanupTask` branch loop, `internal/cli/command_cleanup.go:238` `cleanupPass.destinationForApply`, `internal/cli/command_cleanup.go:408` `cleanupPass.requireUnrecordedDestinationForApply`, `internal/cli/cleanup_branches.go:55` `cleanMergedBranch`, `internal/store/topics.go:100` `Store.WorkingTopics`)
   - **Rationale**: `tasks merge` removes the task worktree automatically but leaves the merged `refs/heads/task/...` branch until `tasks cleanup --apply`. While `tasks cleanup` (preview) batches ticket reads, cleanliness checks, and working-tree topic scans into a single `O(N + B)` pass, `tasks cleanup --apply` runs `pass.requireUnrecordedDestinationForApply` (`tasks.WorkingTopics()` -> `os.ReadDir` + `StatusPathsAndFlaggedIndex` with `includeIgnored=true` across all root and `archive/` tickets) and `pass.destinationForApply(n)` (`tasks.Read(n)` + `tasks.RequireClean(relPath)`) independently for every deleted branch `b in 1..B`.
   - **Measured scaling (Apple M3 Max, packed repo)**: `N=500 tasks, B=50 branches`: preview `35.6 ms` vs apply `383.5 ms` (`10.8x`); `N=1000, B=100`: preview `47.4 ms` vs apply `1,037.2 ms` (`21.9x`); `N=2000, B=200`: preview `64.6 ms` vs apply `3,018.8 ms` (`47x`; up to `5,761.7 ms` on cold cache). At `N=2000, B=200`, `WorkingTopics()` + `tasks.Read(n)` adds `+1,872 ms` (`+9.4 ms/branch`), `RequireClean` adds `+567 ms` (`+2.8 ms/branch`), and fixed per-branch ref/worktree work is `580 ms` (`2.9 ms/branch`).
   - **Recommended fix (with explicit ADR-0009 trade-off framing)**: Under ADR-0009, `TestCleanupApplyCachesCommittedTopicsAndRechecksDirtyAndNewCommits` explicitly requires detecting concurrent in-place working-tree edits in `tasks/` between `requireUnrecordedDestinationForApply` calls. Either (a) batch the fast branch-only deletion loop in `cleanupTask --apply` into bounded chunks (e.g., 32-64 branches, or one pass after worktree removals complete) sharing a single `TicketSnapshot` + `CheckClean` + `WorkingTopics()` pass per chunk while keeping per-branch `store.Branch` and `dest.ref()` ref preconditions in `repo.Prepare` (checking concurrent uncommitted working-tree edits per chunk rather than between every millisecond-apart ref delete, while committed `refs/heads/tasks` edits remain rejected per branch), or (b) intentionally defer if strict per-branch working-tree freshness is required.

### Medium Impact

3. **`Session.NextTaskNumber` walks the entire `refs/heads/tasks` (and `refs/remotes/*/tasks`) commit history on every `tasks create` and `tasks go`** (`internal/store/number.go:17` `Session.NextTaskNumber`, `internal/store/number.go:134` `observedNumbers`)
   - **Rationale**: To avoid reusing deleted ticket numbers, `NextTaskNumber` calls `HistoryPathsUnsorted` across all local and remote `tasks` tips back to the root commit on every `tasks create` and `tasks go`. Even with C raw-ODB tree diffing and subtree deduplication, this remains `O(total tasks branch history)` and is amplified when commits touch 1,000-entry archive bucket trees.
   - **Measured latency (Apple M3 Max, packed repo, `tasks create "New" --body "hi"`)**: `66.0-73.4 ms` at 500 commits (100-entry root tree); `86.8-87.1 ms` at 2,000 commits; `138.1-141.1 ms` at 5,000 commits (`560.4-628.5 ms` with 1,000-entry archive buckets); `297.3-300.8 ms` at 15,000 commits.
   - **Recommended fix**: Persist a local scanned-history high-water witness inside `.git/tasks/` (under the existing `Session` metadata lock) mapping already-verified immutable tip OIDs to their maximum observed historical ticket number (plus prefix-scoped overflow validity). On subsequent `NextTaskNumber` calls, skip `HistoryPathsUnsorted` if `tips` is a subset of cached tips, or hide still-present cached tip OIDs via `git_revwalk_hide` in `task_history_paths` so steady-state `create` walks only new commits since the last scan. Fail closed to a full walk if the witness file is missing, corrupt, non-regular, or any cached tip is missing from the ODB.

### Low Impact / Opportunistic

4. **`cleanupTask` preview runs duplicate full 3-way merges (`cleanupIntegrated` / `MergeWouldKeepTree`) for kept or unmerged worktrees** (`internal/cli/command_cleanup.go:115, 130, 917`, `internal/cli/cleanup_branches.go:25`)
   - **Rationale**: In `cleanupTask`, when a linked task worktree is kept (unmerged, dirty, or containing `cwd`), the worktree loop at line 115 runs `cleanupIntegrated(repo, entry.Head.ID, base, dest, pass)`, which fails `IsAncestor`, opens the destination checkout, creates a quarantine ODB, and runs a full 3-way merge (`MergeWouldKeepTree`). The branch loop at line 130 then encounters the exact same `(ref.ID, tip, dest)` and runs the entire `cleanupIntegrated` 3-way merge a second time.
   - **Measured latency (Apple M3 Max, 5,000-file repo with 10 unmerged task worktrees)**: `tasks cleanup` takes `336.9 ms` executing 20 full 3-way merges instead of 10 (`~170 ms` wasted; roughly `1.5-6 s` on a 50,000-file repo with 10-20 open worktrees).
   - **Recommended fix**: Memoize `cleanupIntegrated` results by `(source, tip, dest)` in a small pure-Go map on `cleanupPass` strictly when `!p.apply`, preserving ADR-0009's fresh `--apply` invariant.

## Scope Inspected

Inspected hot-path source files across `internal/store/`, `internal/cli/`, `internal/git/`, `internal/query/`, `internal/tail/`, `internal/state/`, `internal/config/`, and `internal/terminal/`.

## Closed (2026-12-04T13:01:04Z)

Reviewed and split approved findings into focused tasks:

- `TASKS-298`: Cache proven history-independence witnesses across CLI runs in internal/store (Finding 1)
- `TASKS-299`: Memoize cleanupIntegrated results during tasks cleanup preview (Finding 4)

Deferred / rejected:

- **Finding 2 (`tasks cleanup --apply` O(B * N) per-branch working-tree topic rechecks)**: Deferred. Re-verifying mutable working-tree state at every destructive mutation boundary is an explicit, tested ADR-0009 safety invariant (`TestCleanupApplyCachesCommittedTopicsAndRechecksDirtyAndNewCommits`), and weakening it to chunked batching for rare 200+ accumulated branch backlogs trades away concurrency safety (matching `TASKS-266`).
- **Finding 3 (`Session.NextTaskNumber` full `refs/heads/tasks` history walk)**: Deferred. Already isolated in a single-crossing C raw-ODB prefix/suffix tree-diffing helper per ADR-0012; realistic repos (500-2,000 task commits) run in 66-87 ms (mostly durable fsync, dwarfed by editor/Pi startup), and optimizing it would add both C/cgo `git_revwalk_hide` plumbing and a new durable on-disk witness cache with prefix-scoped overflow invalidation (matching `TASKS-266`).
