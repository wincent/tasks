# TASKS-268: Audit findings: correctness bugs

Status: closed

## Description

Read-only correctness audit (non-performance, non-security) of all Go, C/header, and shell script source files at `HEAD` `c78959ad9f2dc4fa155d2fad93387409386cb9bb`, verified against `docs/adrs/0009-task-destinations-and-merge-concurrency.md`, `docs/adrs/0010-crash-safety-and-batched-durability.md`, and `docs/adrs/0005-minimize-dependency-footprint.md`.

- Warnings: 4

## Warnings

### 1. `editTask` captures `refs/heads/tasks` `HEAD` after reading and stating the ticket (ADR-0009 violation / TOCTOU race)

- **Location**: `internal/cli/editor.go:269-293` (`editTask`)
- **Rationale**: After reopening `session` and `tasks` post-editor, `editTask` calls `tasks.ReadWorking(n)` (line 269) and `os.Lstat(task.Path)` (line 279) before calling `tasks.Head()` (line 287), and then passes that late `head.ID` as `ExpectedRefs[store.Branch]` to `RenameTask` (line 296) or `CommitFiles` (line 315). Because `tasks/lock` does not block direct external `git commit` commands in the `tasks/` checkout, a direct Git commit that updates `task.Path` and advances `refs/heads/tasks` between `os.Lstat` and `tasks.Head()` will not trigger the `current.Content`/`SameVersion` conflict checks; `tasks.Head()` will read the new commit ID, `CommitFiles` will see a clean working file matching the new `HEAD`, and the editor's stale draft will silently overwrite the concurrent Git commit. Every other metadata writer (`internal/cli/mutate.go:34`, `internal/cli/command_edit.go:133,175`, `internal/store/archive.go:77`, `internal/store/archive_batch.go:86`, `internal/cli/merge.go:196`) captures `tasks.Head()` before reading the task in accordance with ADR-0009.
- **Recommended fix**: Read `head, err := tasks.Head()` immediately before `tasks.ReadWorking(n)` in `editTask` (before line 269), and pass that pre-read `head.ID` to `RenameTask` / `CommitFiles` (matching `updateTask` and `editTaskNonInteractive`).

### 2. `saveArtifacts` / `Session.CommitArtifacts` re-snapshots `refs/heads/tasks` `HEAD` at write time (ADR-0009 violation / TOCTOU race)

- **Location**: `internal/cli/command_artifacts.go:79-130` (`saveArtifacts`), `internal/store/artifacts.go:88-118` (`Session.CommitArtifacts`)
- **Rationale**: `saveArtifacts` calls `tasks.ReadWorking(a.number())` (line 83) to verify the task exists and is unarchived, calls `tasks.Artifacts(task)` (line 87), checks filename collisions, reads all input files from disk (lines 116-128), and then calls `invocation.session.CommitArtifacts(tasks, task, files)` (line 129). `CommitArtifacts` re-snapshots `head, err := preview.Head()` at line 100 rather than using the revision observed before `ReadWorking`. Inside `CommitFiles` (`internal/store/commit.go:286-288`), the `artifactDirectory != ""` branch only checks `requireNewPaths` and `cleanSelected` for the artifact paths and does not re-verify that the task itself still exists or remains unarchived. If a direct Git commit on `refs/heads/tasks` archives or deletes the task while `saveArtifacts` is reading input files, `CommitArtifacts` pins the newer `HEAD` and commits artifacts under `storage/<ID>/` for an archived or deleted task, violating ADR-0009's rule against re-snapshotting `refs/heads/tasks` at write time.
- **Recommended fix**: Capture `head, err := tasks.Head()` in `saveArtifacts` before calling `tasks.ReadWorking(a.number())`, accept `expected git.ID` on `Session.CommitArtifacts` (matching `Session.RenameTask` and `writeTask`), and pin `ExpectedRefs: map[string]git.ID{Branch: expected}` without re-reading `preview.Head()`.

### 3. `buildMerge` leaks temporary detached merge worktrees on hook, signing, or cancellation failures

- **Location**: `internal/cli/merge.go:412-499` (`buildMerge`)
- **Rationale**: `buildMerge` creates a detached linked worktree `.agent-worktrees/task-merge-<hex>` (line 412) and defers `repo.RemoveWorktree(scratch.Name, scratch.Paths, scratch.Head, false)` (line 417). Once `merge.MergeCleanIntoIndex(source.Head.ID)` succeeds (line 427), `scratch` contains staged merge changes and `MERGE_HEAD` (and after line 441, `MERGE_MSG`). If any subsequent step fails before lines 490-494 (such as a `pre-merge-commit`, `prepare-commit-msg`, or `commit-msg` hook rejecting the merge, a non-regular `MERGE_MSG`, GPG/SSH signing failure, or context cancellation), `buildMerge` returns early without clearing `MERGE_HEAD` or restoring `scratch` to `base`. The deferred `repo.RemoveWorktree` then fails unconditionally because `StatusAndIndexAudit` and `RequireIdle` see the staged merge result and `MERGE_HEAD`, printing `Kept temporary merge checkout ...` and leaking a registered Git worktree under `.agent-worktrees/task-merge-*` and `.git/worktrees/task-merge-*`. Because `tasks cleanup --apply` (`internal/cli/command_cleanup.go:113-124`) only considers worktrees on `refs/heads/task/<prefix>-<n>*` branches and `scratch` is detached (`Head.Branch == ""`), `tasks cleanup --apply` can never reclaim these leaked worktrees.
- **Recommended fix**: On error returns in `buildMerge` after `MergeCleanIntoIndex` has run, inspect `scratch` using `destinationChanges`-equivalent checks to verify no hook left unexpected unstaged, untracked, or conflicted changes beyond the staged merge state; when only clean merge state is present, abort the scratch merge state (`merge.CleanupOperation()` and restore the index/worktree back to `base`) before the deferred `repo.RemoveWorktree` runs, while continuing to retain `scratch` if a hook introduced unexpected edits.

### 4. `tasks status`, `tasks status --watch`, and `tasks list` misreport an actively merging `tasks run` task as `blocked`

- **Location**: `internal/cli/launch.go:270-271,344` (`runLaunchTask`), `internal/cli/status.go:85-100` (`describeActivity`), `internal/cli/status_watch.go:299-315` (`watchStateCache.describeActivity`)
- **Rationale**: `runLaunchTask` records `Status: active` on `refs/heads/tasks` (line 229) and writes `claim-N.json` with a non-empty `Branch` (line 253) before launching Pi. Immediately after Pi exits cleanly, lines 270-271 close `live` and release `run-N.lock` via `finishLock(runLock, releaseLocks)`, and line 344 invokes `mergeWork` while `taskLock` remains held and the ticket's recorded status is still `active`. During `mergeWork` (which may wait on `merge.lock`, verify signatures, run merge hooks, or perform interactive GPG/SSH signing before finally recording `Status: merged` at `internal/cli/merge.go:157`), `describeActivity` in both `status.go` and `status_watch.go` probes `activeLockPath` (`run-N.lock`), observes `live == false` with `result.Status == "active"`, and rewrites the effective status to `blocked` with reason `previous run stopped; run this task again to continue`. In `tasks status --watch` (250ms poll) and concurrent `tasks status` / `tasks list` calls, healthy merging tasks transiently appear as crashed/blocked.
- **Recommended fix**: In both `describeActivity` (`internal/cli/status.go`) and `watchStateCache.describeActivity` (`internal/cli/status_watch.go`), when `!live && result.Status == "active"` and `lockPath != taskLockPath(directory, prefix, task.Number)`, also probe `taskLockPath(directory, prefix, task.Number)`. If the task-lifetime lock is still held while the recorded status is `active`, keep `result.Status = "active"` (with `ticking = false`, since `StartedAt` was already cleared by `finishRun`) instead of reporting `blocked: previous run stopped`, preserving existing behavior for `done`/`blocked` tasks undergoing `tasks merge`.

## Subsystems Verified Without Defects

- `internal/state` (`files.go`, `lock.go`, `probe.go`, `directory.go`, `regular.go`, `version*.go`): ADR-0010 atomic write/create ordering, resumable `Batch.SyncDirectoriesWith`, permanent-inode `flock` lifecycle and `Lend`/`Release` semantics, `LockProbeCache` identity checks, `VersionSettled` racy-stat margin, and `testing.Testing()` double-guard on `DisableSyncForTesting`.
- `internal/store` (`archive.go`, `archive_batch.go`, `commit.go`, `rename.go`, `history.go`, `number.go`, `prefix.go`, `session.go`, `store.go`, `task.go`, `topics.go`): two-phase archive moves and rollback, case-only alias rename backup/rollback, recovery journal retention after `tx.Commit()`, `TaskHistory.LastUpdates` frontier/delta parity, ticket numbering retirement across history/remotes, and `ScanCache`/`storeCache` stat-settled invalidation.
- `internal/git`: `Transaction` per-ref locks and CAS, `MergeWouldKeepTree`/`BranchMergeWouldKeepTree` quarantine and attribute checks, external merge/filter driver guards, `working-tree-encoding` iconv lifecycle and macOS mutex guard, `sparse_brackets.go` Git `wildmatch.c` `WM_CASEFOLD` parity, raw-tree diffing (`raw_tree.h`, `history.go`, `history_paths.go`), `index_format.go`, and `ReferenceExact` case-insensitive verification.
- `internal/cli/command_cleanup.go` and `internal/cli/cleanup_branches.go`: ADR-0009 fresh `--apply` tip resolution, zeroed `Head.ID` on cached worktrees, `LockRefs` pinning across worktree/branch deletion, and recorded destination protection across committed and working copies.
- `cmd/tasks/main.go`, `internal/process`, `internal/adapters/signing`, `internal/config`, `internal/query`, `internal/tail`, `internal/terminal`, and `bin/*` release/CI scripts.

## Closed (2026-12-03T14:51:07Z)

Split all four verified correctness warnings into focused tasks:

- `TASKS-271`: Pin refs/heads/tasks HEAD before reading ticket in editTask and saveArtifacts (Findings 1 and 2)
- `TASKS-272`: Clean up temporary detached merge worktrees in buildMerge on hook, signing, or cancellation failures (Finding 3)
- `TASKS-273`: Report actively merging tasks run tasks as active instead of blocked (Finding 4)

No findings were rejected or deferred.
