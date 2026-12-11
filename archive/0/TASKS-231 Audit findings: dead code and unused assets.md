# TASKS-231: Audit findings: dead code and unused assets

Status: closed

## Description

Read-only dead-code and unused-asset audit across the entire repository (`cmd/`, `internal/`, cgo blocks and `internal/git/utf8.h`, `internal/testutil/`, `internal/gittest/`, `*_test.go`, `bin/`, `.github/workflows/`, `go.mod`, and `licenses/`) at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`.

Respects mandatory exclusions for OS/build-tagged code, intentional ADR-0011 test seams, cgo `C.<fn>` / header symbols, external/release/developer boundaries, interface-satisfying methods, signature-required parameters, and ADR-0008 / ADR-0010 fail-closed guards. Found 12 verified actionable dead-code items concentrated in orphaned production methods, struct fields, and helper wrappers; test helpers, CLI/config surfaces, `bin/` scripts, `.github/workflows/`, `licenses/`, and `go.mod` are clean.

- High impact: 4
- Medium impact: 5
- Low impact: 3

## High Impact

### 1. Orphaned `(*Repository).AddDetachedWorktree` and unreachable `actor == nil` identity-resolution branch

- **Locations**: `internal/git/detached_worktree.go:30` (`(*Repository).AddDetachedWorktree`), `internal/git/detached_worktree.go:63-75` (`addDetachedWorktree` `else` branch).
- **Rationale**: Production exclusively calls `(*Repository).AddDetachedWorktreeWithCommitter` (`internal/cli/worktrees.go:477`) since commit `efea9eb`. `AddDetachedWorktree` has zero production callers anywhere in the repository; its only references are tests for `AddDetachedWorktree` in `internal/git/detached_worktree_test.go:77,171,219` and two CLI test fixtures (`internal/cli/command_artifacts_test.go:30`, `internal/cli/git_fixture_test.go:202`) that already import `internal/gittest`. Because `AddDetachedWorktree` is the sole caller passing `actor == nil`, the 13-line `else` branch in `addDetachedWorktree` (`internal/git/detached_worktree.go:63-75`, opening a prospective worktree view to resolve `view.Signatures()`) is unreachable in production.
- **Recommended fix**: Remove `(*Repository).AddDetachedWorktree` and inline `addDetachedWorktree` into `AddDetachedWorktreeWithCommitter` without the `actor == nil` branch. Update `internal/cli/command_artifacts_test.go:30` and `internal/cli/git_fixture_test.go:202` to pass `gittest.Signature` to `AddDetachedWorktreeWithCommitter`, and migrate `internal/git/detached_worktree_test.go` to test `AddDetachedWorktreeWithCommitter`.

### 2. Orphaned `(*Repository).AuditIndex` and `(*Repository).FlaggedIndexEntries`

- **Locations**: `internal/git/index.go:325` (`(*Repository).AuditIndex`), `internal/git/index.go:415` (`(*Repository).FlaggedIndexEntries`).
- **Rationale**: Both standalone index-opening methods were superseded in production by the combined single-pass methods `(*Repository).StatusAndIndexAudit` (`internal/git/inspect.go:1694`) and `(*Repository).StatusPathsAndFlaggedIndex` (`internal/git/inspect.go:1765`). Neither method has any production caller anywhere in the repository. `AuditIndex` is called only by `internal/git/index_test.go:315,337,416,433,885,897,920`, `internal/git/config_cache_optimization_test.go:621-622`, and `internal/gittest/gittest_test.go:108,121,132`; `FlaggedIndexEntries` is called only by `internal/git/index_test.go:271,301`, `internal/git/config_cache_optimization_test.go:617-618`, and `internal/git/inspect_test.go:2538`. The underlying unexported Go helpers (`auditIndex`, `flaggedEntriesFromIndex`) and their C helpers (`task_index_audit`, `task_index_collect_flagged`) remain live via `StatusAndIndexAudit` and `StatusPathsAndFlaggedIndex`.
- **Recommended fix**: Remove `(*Repository).AuditIndex` (`internal/git/index.go:322-345`) and `(*Repository).FlaggedIndexEntries` (`internal/git/index.go:411-434`), keeping `auditIndex`, `flaggedEntriesFromIndex`, and the C helpers intact. Update `internal/git/index_test.go`, `internal/git/inspect_test.go`, `internal/git/config_cache_optimization_test.go`, and `internal/gittest/gittest_test.go` to exercise `StatusAndIndexAudit`, `StatusPathsAndFlaggedIndex`, or `IndexEntries` (or narrow test-only helpers inside `internal/git/index_test.go`).

### 3. Unread `IndexAudit.HasIntentToAdd` and `IndexAudit.HasConflicts` across both Go and C

- **Locations**: `internal/git/index.go:68-69,78-79,97-102` (`task_index_audit_result.has_intent_to_add`, `task_index_audit_result.has_conflicts`, `task_index_audit`), `internal/git/index.go:219-220,308-309` (`IndexAudit.HasIntentToAdd`, `IndexAudit.HasConflicts`, `auditIndex`).
- **Rationale**: No production code anywhere reads `IndexAudit.HasIntentToAdd` or `IndexAudit.HasConflicts`. Production callers of `StatusAndIndexAudit` (`internal/cli/merge.go:584`, `internal/cli/command_cleanup.go:749,752`, `internal/git/remove.go:78`) read only `HasAssumeValid`, `AssumeValidPath`, `HasSkipWorktree`, and `HasGitlink` (conflicts and intent-to-add entries are already returned in `changes` by `StatusAndIndexAudit`). Both fields are populated on every index entry in C, copied into `IndexAudit` in Go, and asserted only by `internal/git/index_test.go:375,383,408-409` and `internal/git/inspect_test.go:2242-2243`.
- **Recommended fix**: Remove `has_intent_to_add` and `has_conflicts` from `task_index_audit_result` and `task_index_audit`, remove `HasIntentToAdd` and `HasConflicts` from `IndexAudit` and `auditIndex`, and update the corresponding assertions in `internal/git/index_test.go` and `internal/git/inspect_test.go`.

### 4. Orphaned `(*Repository).PrimaryPaths`

- **Locations**: `internal/git/worktrees.go:83` (`(*Repository).PrimaryPaths`).
- **Rationale**: Commit `c3d6a4c` migrated all production callers (`checkouts` in `internal/cli/worktrees.go` and `cleanupPass.freshCheckouts` in `internal/cli/command_cleanup.go`) to `PathsAndWorktrees()` plus `InspectCheckout(paths.CommonDir)` / `InspectCheckouts(...)`. Zero production callers remain; the only references are tests for `PrimaryPaths` itself in `internal/git/worktrees_test.go:28,137,141,166,208,211,229,255` and a doc comment at `internal/git/worktrees.go:15`.
- **Recommended fix**: Remove `(*Repository).PrimaryPaths` (`internal/git/worktrees.go:81-96`), update the doc comment at `internal/git/worktrees.go:15`, and replace the `PrimaryPaths` test assertions in `internal/git/worktrees_test.go` with `InspectCheckout(paths.CommonDir)` / `PathsAndWorktrees()` coverage where not already covered.

## Medium Impact

### 5. Orphaned `(*Repository).HistoryPaths` wrapper

- **Locations**: `internal/git/history_paths.go:674` (`(*Repository).HistoryPaths`).
- **Rationale**: Commit `471c86e` split out `(*Repository).HistoryPathsUnsorted` (`internal/git/history_paths.go:685`) and switched the sole production caller (`internal/store/number.go:134`) to it. `HistoryPaths` is now a 7-line sorting wrapper with zero production callers, referenced only in `internal/git/inspect_test.go:740,759,762,852,875,893,908,914,1035,1307`, `internal/git/config_cache_optimization_test.go:530`, and `docs/adrs/0012-in-process-libgit2-and-c-hot-paths.md:28`.
- **Recommended fix**: Remove `(*Repository).HistoryPaths` and the unused `"sort"` import in `internal/git/history_paths.go:665`, move sorting into a small test helper in `internal/git/inspect_test.go` wrapping `HistoryPathsUnsorted`, and update `internal/git/config_cache_optimization_test.go:530`.

### 6. Orphaned `(*Repository).WorktreeBlobID` single-item wrapper

- **Locations**: `internal/git/operation_safety.go:495` (`(*Repository).WorktreeBlobID`).
- **Rationale**: Production exclusively calls the batched `(*Repository).WorktreeBlobIDs` (`internal/store/archive.go:266`). `WorktreeBlobID` is a 7-line wrapper around `WorktreeBlobIDs` with zero production callers; it is referenced only by `internal/git/operation_safety_test.go:198,208,296,314`.
- **Recommended fix**: Remove `(*Repository).WorktreeBlobID` (`internal/git/operation_safety.go:494-501`) and replace its four calls in `internal/git/operation_safety_test.go` with a local test helper calling `WorktreeBlobIDs`.

### 7. Orphaned `state.OpenDirectory`

- **Locations**: `internal/state/directory.go:36` (`OpenDirectory`).
- **Rationale**: Every production directory-open caller uses `OpenDirectoryInfo` (`internal/store/task.go:1362`, `internal/cli/status.go:37`), `OpenDirectoryFollowingInfo` (`internal/store/task.go:1360`), or `OpenDirectoryFollowing` (`internal/state/files.go:160`). `OpenDirectory` has zero production callers anywhere in the repository; it is called only by its own unit test in `internal/state/state_test.go:647,650,665`.
- **Recommended fix**: Remove `OpenDirectory` (`internal/state/directory.go:33-39`) and keep the missing-path, empty-path, symlink, and non-directory test assertions in `internal/state/state_test.go` exercised through `OpenDirectoryInfo` (which delegates directly to the same `openDirectoryInfo(path, true)`).

### 8. Never-read `configurationWork` timing fields and unused `"time"` instrumentation

- **Locations**: `internal/git/config_work.go:11` (`configurationWork.captureTime`, `configurationWork.evaluationTime`, `configurationWork.assemblyTime`), `internal/git/config_include_policy.go:318-319,384-385`, `internal/git/config_hasconfig.go:106-107`, `internal/git/config_environment.go:1107-1108`.
- **Rationale**: Unlike the `uint64` counters on `configurationWork` (asserted by `config_cache_optimization_test.go` and `inspect_checkout_test.go`), `captureTime`, `evaluationTime`, and `assemblyTime` are never read anywhere in the entire repository -- not in production, tests, or benchmarks. Those three dead fields are also the sole reason all four files (`config_work.go`, `config_include_policy.go`, `config_hasconfig.go`, `config_environment.go`) import `"time"` and execute four `time.Now()` + `defer time.Since(start)` blocks whenever `work != nil`.
- **Recommended fix**: Remove `captureTime`, `evaluationTime`, and `assemblyTime` from `configurationWork` (`internal/git/config_work.go:11`), remove the four timing blocks in `config_include_policy.go`, `config_hasconfig.go`, and `config_environment.go`, and drop the four resulting unused `"time"` imports.

### 9. Unexported test-only wrappers in `internal/git/` production files

- **Locations**: `internal/git/config_environment.go:421` (`prepareEnvironmentConfiguration`), `internal/git/repository_format_safety.go:320` (`validateRepositoryFormat`), `internal/git/operation_safety.go:212` (`(*Repository).changedOperationPaths`), `internal/git/encoding.go:1059` (`(*Repository).validateEncodingWorktreePath`), `internal/git/encoding.go:1201` (`checkPreflightLiteralPath`).
- **Rationale**: None of these five unexported helpers has any production caller: `prepareEnvironmentConfiguration` (superseded by `prepareEnvironmentConfigurationWithPreOpen` in commit `3949603`) is called only in `config_*_test.go` and `repository_format_safety_test.go`; `validateRepositoryFormat` (superseded by `inspectRepositoryFormat` in commit `3949603`) is called only in `repository_format_safety_test.go:587,639,1250`; `(*Repository).changedOperationPaths` is called only in `operation_safety_test.go:423`; `(*Repository).validateEncodingWorktreePath` is called only in `encoding_test.go:537`; and `checkPreflightLiteralPath` is called only in `worktree_config_test.go:214` (the underlying C helper `task_preflight_check_literal_path` is live at `encoding.go:667,816`).
- **Recommended fix**: Move the pure-Go wrappers (`prepareEnvironmentConfiguration`, `validateRepositoryFormat`) into `internal/git/*_test.go` helpers (or call `prepareEnvironmentConfigurationWithPreOpen(nil)` / `inspectRepositoryFormat(..., nil)` directly in tests). For the three cgo-backed wrappers (`(*Repository).changedOperationPaths`, `(*Repository).validateEncodingWorktreePath`, `checkPreflightLiteralPath`), since Go forbids `import "C"` in `*_test.go` files, either test those behaviors through the live production entry points (`Checkout` / `ValidateWorktreePaths` / `ValidateProspectiveWorktreeContents`) and delete the wrappers, or explicitly mark any retained cgo test hook with a `ForTesting` name so future sweeps can distinguish it from dead production code.

## Low Impact

### 10. Unused `head` parameter on `(*taskRename).check`

- **Locations**: `internal/store/rename.go:42` (`(*taskRename).check`), caller at `internal/store/commit.go:287`.
- **Rationale**: `func (rename *taskRename) check(store *Store, head git.ID, paths *newPathState) error` never references `head` anywhere in its body (`internal/store/rename.go:42-116`). It does not satisfy any interface or callback signature and has a single caller (`internal/store/commit.go:287`).
- **Recommended fix**: Remove the unused `head git.ID` parameter from `(*taskRename).check` and update the single call at `internal/store/commit.go:287`.

### 11. Write-only-in-production `TopicBlobMatch.Flags`, `TopicBlobFlag`, and `TopicBlob*` constants

- **Locations**: `internal/git/topic_blobs.go:11-15,21` (`TASK_TOPIC_BLOB_*`, `task_topic_blob_entry.flags`), `internal/git/topic_blobs.go:239-245,251,350` (`TopicBlobFlag`, `TopicBlobInvalidUTF8`, `TopicBlobConflictMarker`, `TopicBlobTopicHeader`, `TopicBlobMatch.Flags`).
- **Rationale**: The sole production caller `(*Store).CommittedTopics` (`internal/store/topics.go:58-74`) reads only `match.Index` and `match.Data` and re-runs `utf8.Valid` and `TopicBytes` in Go; it never reads `match.Flags` or references `TopicBlobFlag` or its three exported constants. Only `internal/git/topic_blobs_test.go` asserts on `Flags` and the constants to verify which of the three C predicates triggered.
- **Recommended fix**: If the performance audit's recommendation (finding #10) to have `CommittedTopics` branch on `match.Flags` is approved, keep `Flags` and skip this removal. Otherwise, if per-predicate flag assertions in `internal/git/topic_blobs_test.go` are not required, drop `TopicBlobFlag`, the three exported constants, `TopicBlobMatch.Flags`, and `task_topic_blob_entry.flags` (which also allows short-circuiting the three C checks once a blob is flagged); if per-predicate test verification is intentionally desired, unexport the flag type/constants or document `Flags` as a test diagnostic.

### 12. Always-constant dead parameters on `nextFollowWait`, `cleanMerged`, and `safeJSONValue`

- **Locations**: `internal/tail/follow.go:78` (`nextFollowWait` parameter `hadData`), `internal/cli/command_cleanup.go:702` (`cleanMerged` parameter `apply`), `internal/tail/activity.go:872` (`safeJSONValue` parameter `fallback`).
- **Rationale**: (1) `nextFollowWait(current, hadData)` is called only once in production (`internal/tail/follow.go:186`) with `hadData = false`, because `Follow` directly resets `wait = followMinPollInterval` at lines 190 and 196 whenever data arrives; the `hadData == true` branch is only exercised by `TestNextFollowWait` (`internal/tail/tail_test.go:778-779`). (2) `cleanMerged(..., apply)` is called only once in production (`internal/cli/merge.go:172`) and once in tests (`internal/cli/cleanup_destination_test.go:98`), both passing `apply = true` (preview mode calls `cleanMergedWithPreview` directly at `internal/cli/command_cleanup.go:124`). (3) `safeJSONValue(raw, fallback)` is called only at `internal/tail/activity.go:634,728`, both passing `fallback = ""`.
- **Recommended fix**: Drop `hadData` from `nextFollowWait` (updating `TestNextFollowWait`), drop `apply` from `cleanMerged` (or inline the single call to `cleanMergedWithPreview(..., true, nil)`), and drop `fallback` from `safeJSONValue`.

## Clean Areas Verified

- C helpers, macros, headers, and `internal/git/utf8.h`: all 151 C functions across the 28 `internal/git/*.go` cgo blocks and `internal/git/utf8.h` were audited; every `#include` and every non-finding C symbol is live.
- Test helpers and fixtures: zero unused helpers in `internal/testutil/`, `internal/gittest/`, and package-level `*_test.go` files.
- CLI flags, commands, and config keys: every registered command option across `internal/cli/command_*.go`, every `commandSpec` field, and both config sections (`models.aliases`, `terminal.status`) in `internal/config/config.go` are wired and used.
- Scripts, workflows, licenses, and `go.mod`: all 16 scripts in `bin/`, `.github/workflows/actions.lock` and workflow steps, all 3 files in `licenses/`, and `github.com/rivo/uniseg v0.4.7` in `go.mod` are actively used.

## Closed (2026-12-02T16:03:07Z)

Split 11 of 12 findings from this dead-code audit into focused implementation tasks:

- `TASKS-239`: Remove orphaned AuditIndex, FlaggedIndexEntries, and unread IndexAudit fields in internal/git (findings #2 and #3)
- `TASKS-240`: Remove orphaned AddDetachedWorktree, PrimaryPaths, and HistoryPaths methods in internal/git (findings #1, #4, and #5)
- `TASKS-241`: Remove dead configurationWork timing fields, WorktreeBlobID, and test-only wrappers in internal/git (findings #6, #8, and #9)
- `TASKS-242`: Remove orphaned state.OpenDirectory and unused or constant parameters in internal/store, internal/tail, and internal/cli (findings #7, #10, and #12)

Rejected / superseded finding:

- Finding #11 (write-only-in-production `TopicBlobMatch.Flags`, `TopicBlobFlag`, and `TopicBlob*` constants): superseded by `TASKS-252` (from `TASKS-227` finding #10), which updates `(*Store).CommittedTopics` to consume `match.Flags` so clean topic-header matches copy only the preamble and skip redundant UTF-8 and conflict-marker body scans.
