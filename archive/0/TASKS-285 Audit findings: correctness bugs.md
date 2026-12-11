# TASKS-285: Audit findings: correctness bugs

Status: closed

## Description

Read-only correctness audit of the entire codebase at `HEAD` `cd8289f83615625f7686e4544b899a4c3dd72e8f`, checking edge cases, error handling, race conditions, behavioral consistency, and the standing invariants in `docs/adrs/0009-task-destinations-and-merge-concurrency.md`, `docs/adrs/0010-crash-safety-and-batched-durability.md`, and `docs/adrs/0005-minimize-dependency-footprint.md`.

## Verdict

Found 1 High (stale startup `default_target_branch` across `refs/heads/tasks` mutations), 1 Medium (unvalidated conflict markers in `create`/`comment`/`close`/automated run-result notes, plus `tasks comment` mutating already-conflicted tickets), and 2 Low defects (`mergeWork` failure path mutating an unrelated saved session on branch-only merges, and missing `initialize()` in `git.ConfigurationBool`). ADR-0010 durability/crash-safety invariants and all other audited subsystems verified clean.

## Verification Performed

- Ran `./bin/vet`, `./bin/check-format`, and `./bin/test` (all passed).
- Reproduced Findings 1 and 2 live in `/tmp` against a temporary build of `./cmd/tasks` (cleaned up on exit).

## Findings

### High

1. **Stale startup `default_target_branch` across `refs/heads/tasks` mutations violates ADR-0009 destination pinning** (`internal/cli/cli.go:315-320` `openRepositoryArguments`, `internal/cli/merge.go:86, 110, 159, 172, 187-220, 327`, `internal/cli/command_cleanup.go:240-245, 575, 594, 749-780`, `internal/cli/mutate.go:29-50`, `internal/cli/command_create.go:64`, `internal/cli/editor.go:240-250`)
   - **Rationale & live reproduction**: `openRepositoryArguments` reads `.tasks.yml` once at CLI startup and stores `a.defaultTarget = destination(cfg.DefaultTargetBranch)` before acquiring any task, merge, or metadata locks. Subsequent revision-pinned reads on `refs/heads/tasks` never reload `default_target_branch` at the pinned `head.ID`. Verified live: when `.tasks.yml` starts with `default_target_branch: main` and a concurrent update (e.g., during a `tasks run` Pi session, while waiting on `merge.lock`, or in a `pre-merge-commit` hook) changes `default_target_branch` to `develop` on `refs/heads/tasks`, `confirmMergeDestination` reads the new `head.ID` yet still compares against the stale startup `defaultTarget` (`"main"`), pins the new `head.ID` in `prepareMergePublication`, merges into `main` instead of rejecting the retarget, and marks the task `Status: merged` on the `develop`-targeted store. The same bug affects `tasks cleanup --apply` (evaluating tickets without `Topic:` and orphaned branches against the stale startup `p.defaultTarget`, allowing removal of branches not merged into the new `default_target_branch`), as well as `tasks create --topic` and interactive `tasks edit`.
   - **Recommended fix**: Export a revision-pinned helper on `internal/store` (for example `DefaultTargetBranch(commit git.ID) (string, error)` wrapping the already-existing `readConfigAt`/`targetBranchAt` in `internal/store/prefix.go:303-348`). Resolve the active `default_target_branch` from the exact pinned `head.ID` inside `confirmMergeDestination`, `updateTask`, `cleanupDestinationWithStore`, `resolvePreviewDestinations`, `createTask`, and `editTaskWithAfterStat`, rejecting the operation if the effective destination changed.

### Medium

2. **`tasks create`, `tasks comment`, `tasks close`, and automated run-result notes can write unfenced conflict markers that break the task store; `tasks comment` also mutates already-conflicted tickets** (`internal/cli/command_create.go:57-68` `createTask`, `internal/cli/mutate.go:40-66` `updateTask`, `internal/cli/launch.go:374-380` `runLaunchTask`)
   - **Rationale & live reproduction**: Unlike `tasks edit --body` (`store.WithDescription` at `internal/store/task.go:448`) and interactive `tasks edit` (`internal/cli/editor.go:234-240`), neither `createTask` nor `updateTask` validates resulting Markdown for merge conflict markers before committing to `refs/heads/tasks`. Verified live: passing unfenced `<<<<<<<`/`=======`/`>>>>>>>` lines in `--body` (or via a headless Pi closing summary at `launch.go:378`) commits a broken ticket that subsequently causes `tasks check`, `tasks list`, `tasks status`, `tasks run`, `tasks merge`, `tasks close`, and `tasks edit` to fail, and breaks repository-wide `tasks cleanup` and post-merge worktree removal for all other tasks via `store.CommittedTopics` (`internal/store/topics.go:26-96`). Additionally, `updateTask` skips `store.WithStatus` when `status == ""`, allowing `tasks comment` to mutate tickets that already have unresolved merge conflict markers or invalid status/topic headers, inconsistent with `tasks close` and `tasks edit`.
   - **Recommended fix**: Validate existing ticket metadata in `updateTask` even when `status == ""` (via `store.Status` and `store.Topic`), and validate the final `content` before calling `writeTask` in both `createTask` and `updateTask`. For automated Pi summaries appended by `launch.go:378`, guard against unfenced conflict markers (e.g., reject or fence the summary when `store.Status` reports conflict markers) so an agent's closing note cannot break `tasks cleanup` repository-wide.

### Low

3. **`mergeWork` failure path mutates an unrelated saved checkout session when merging a branch without a worktree** (`internal/cli/merge.go:129-151` `mergeWork`; contrast with branch check at `internal/cli/merge.go:163`)
   - **Rationale**: When `publishMerge` fails, `mergeWork` resets `saved` only if `saved == nil || (source.Paths.WorkDir != "" && source.Paths.WorkDir != saved.Worktree)`. When merging a retained task branch with no active worktree (`source.Paths.WorkDir == ""`) while a stale `claim-<n>.json` remains from an earlier cleaned-up checkout (possibly on a different branch), `saved` retains the deleted checkout's `Worktree`, `Branch`, and `SessionFile`, prints that deleted checkout/session, and writes the failure `Reason` into both `claim-<n>.json` and the old checkout's `checkout-<hash>.json`.
   - **Recommended fix**: Reset `saved` on merge failure whenever `source.Paths.WorkDir == ""` or `(saved.Branch != "" && saved.Branch != source.Head.Branch)`, keeping `saved.Worktree` empty when there is no active checkout for the failing branch.

4. **`git.ConfigurationBool` calls libgit2 without ensuring `initialize()` has run** (`internal/git/config_entries.go:85-103` `ConfigurationBool`; contrast with `ConfigurationPath` at `internal/git/config_entries.go:106-113` and `ValidBranchName` at `internal/git/head.go:9-20`)
   - **Rationale**: `ConfigurationBool` calls `C.git_config_parse_bool` and `nativeError` (`C.git_error_last()`) without calling `initialize()` first. Any standalone caller invoked before `git.Open` (such as `signing.ParsePolicy`) bypasses the libgit2 1.9.x ABI check and loses native error messages on invalid boolean values.
   - **Recommended fix**: Call `if err := initialize(); err != nil { return false, err }` at the start of `ConfigurationBool`, matching `ConfigurationPath`.

## Key Areas Verified Clean

- **ADR-0010 durability & crash safety**: `internal/state/files.go`, `internal/state/lock.go`, `internal/store/commit.go`, `internal/store/archive.go`, and `internal/store/rename.go`.
- **ADR-0009 cleanup & unchecked-out target config**: `cleanupPass` preview caching, `BranchConfigurationEntries`/`BranchSignatures`/`BranchMergeWouldKeepTree`, and branch reservation checks.
- **Native cgo, ODB/index/sparse/query layers**: C helper cleanup, raw tree diffing, topic blob scanning, index format validation, sparse checkout/merge planning, witness-validated config caching, and query parsing/evaluation.

## Closed (2026-12-04T13:01:04Z)

Reviewed and split all 4 approved findings into focused tasks:

- `TASKS-290`: Resolve default_target_branch at pinned refs/heads/tasks commits (Finding 1)
- `TASKS-291`: Reject unfenced conflict markers in create, comment, close, and run-result notes (Finding 2)
- `TASKS-292`: Avoid mutating unrelated saved sessions on branch-only merge failure (Finding 3)
- `TASKS-293`: Initialize libgit2 in git.ConfigurationBool (Finding 4)

No findings rejected or deferred.
