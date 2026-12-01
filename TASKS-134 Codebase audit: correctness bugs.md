# TASKS-134: Codebase audit: correctness bugs

Status: closed

## Description

Read-only correctness audit (non-performance, non-security bugs) of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5` across `cmd/`, `internal/`, and `bin/`. Contains 7 concrete, verified findings (2 High, 2 Medium, 3 Low) for review and splitting into subtasks.

### High

#### 1. `tasks store` unconditionally fails before the `tasks/` checkout is bootstrapped

- Locations: `internal/cli/command_artifacts.go:77-130` (`saveArtifacts`), `internal/store/artifacts.go:88-119` (`Session.CommitArtifacts`, lines 98 and 104-107), `internal/store/preview.go:172-183` (`Store.ValidateContents`), `internal/git/worktree_config.go:46-75` (`preflightWorktree`, lines 71-73).
- Rationale: When `refs/heads/tasks` exists locally with existing tickets but the `tasks/` linked worktree has not yet been materialized on disk (for example, in a fresh clone after fetching `refs/heads/tasks`), `saveArtifacts` calls `invocation.session.Preview(a.prefix)`, which returns a prospective `*store.Store` (`preview.Prospective() == true`). `Session.CommitArtifacts` builds `changes` keyed by `"storage/<ID>/<name>"` (every key contains `"/"`) and calls `preview.ValidateContents(changes)` before `s.Ensure()`. `Store.ValidateContents` delegates to `Repository.ValidateProspectiveWorktreeContents("tasks", Branch, contents)` -> `preflightWorktree`, which unconditionally rejects any path containing `"/"` at `internal/git/worktree_config.go:71-73` with `"prospective content must be a root regular file"`. All existing tests (`internal/cli/command_artifacts_test.go` and `internal/store/archive_optimization_test.go:313-355`) call `tasks create` or `session.Ensure()` beforehand, so `preview.Prospective()` is never `true` during artifact storage tests.
- Recommended fix: Update `preflightWorktree` (and its doc comment on `ValidateProspectiveWorktreeContents`) to accept nested repository-relative paths validated by `literalPath(path)` rather than rejecting `"/"`, while continuing to check clean filters and working-tree encoding in the prospective index (and applying any `.gitattributes` entries in `contents` before cleaning). Add a regression test exercising `tasks store` / `CommitArtifacts` when `tasks/` does not yet exist.

#### 2. `tasks cleanup` effective-merge check evaluates caller worktree config and working-tree `.gitattributes` for unchecked-out destinations

- Locations: `internal/cli/command_cleanup.go:663-692` (`cleanupIntegrated`, lines 677-691), `internal/git/merge_integration.go:164-295` (`Repository.MergeWouldKeepTree`, `Repository.mergeWouldKeepTree`, `checkCleanupMergeAttrs`, `checkCleanupMergeConfig`).
- Rationale: When `tasks cleanup` (including `--apply`) checks whether a non-ancestor task branch is effectively merged into its recorded destination `dest` and `dest` is not checked out in any worktree (`entry == nil`), `cleanupIntegrated` calls `repo.MergeWouldKeepTree(source, tip, dest.ref())` on the caller's repository handle `repo`. Inside `mergeWouldKeepTree`, `checkCleanupMergeConfig(repo, destinationRef)` takes `git_repository_config_snapshot(&config, repo)`, which reads the caller's worktree config (`config.worktree` and caller's `onbranch:` includes) rather than evaluating shared config in `dest.ref()`'s branch context (contrary to ADR-0009). If shared config defines `[includeIf "onbranch:<dest>"]` with an unsupported merge policy (`merge.default`, `merge.<name>.driver`, `branch.<dest>.mergeOptions`, etc.), `tasks cleanup --apply` run from another branch misses that policy and can destructively remove a task branch/checkout; conversely, a caller's unrelated `config.worktree` merge setting can falsely block cleanup of an unchecked-out destination. In addition, `withMergeQuarantine` opens the quarantine handle against `git_repository_path(source)` (retaining the caller's workdir), and `checkCleanupMergeAttrs` first invokes `task_check_changed_merge_attrs(..., flags=0, ...)` (`GIT_ATTR_CHECK_FILE_THEN_INDEX`), reading `.gitattributes` from the caller's working directory even though `dest` is not checked out there. Existing tests (`internal/git/merge_preflight_quarantine_test.go:462-478`) checked out a commit with no `.gitattributes` in the workdir and did not cover `onbranch:` merge policy or caller-worktree isolation.
- Recommended fix: When `entry == nil` (unchecked-out destination), evaluate `MergeWouldKeepTree` in `dest.ref()`'s isolated branch configuration context (reusing `effectiveRecords` with `configurationContext{gitdir: commondir, branch: destinationRef}` as `BranchConfigurationEntries` does), open the quarantine handle bare (no workdir), and check attributes only with `GIT_ATTR_CHECK_INDEX_ONLY` against `oursTree`.

### Medium

#### 3. Merging into an unchecked-out topic (or non-fast-forward merge in scratch worktree) resolves commit signatures outside the destination branch's config context

- Locations: `internal/cli/merge.go:246-253` and `305-308` (`publishMerge`), `internal/cli/merge.go:390-440` (`buildMerge`, line 436).
- Rationale: When merging into an unchecked-out topic branch (`destinationRepo == nil`), `publishMerge` resolves `merge.ff` and `signing.Policy` via `repo.BranchConfigurationEntries(target.ref())` (isolating from the caller's worktree and honoring `includeIf.onbranch:<target>` per ADR-0009), but leaves `config = repo` and calls `config.CommitterSignature()` at line 305. That resolves the reflog actor from the caller's worktree configuration instead of `target.ref()`. Likewise, for any non-fast-forward merge (`!ff`), `buildMerge` creates a detached scratch worktree and calls `merge.Signatures()` at line 436. Because the scratch worktree has a detached `HEAD` and no destination `config.worktree`, any `user.name`/`user.email` configured via `includeIf.onbranch:<target>` (or in a checked-out destination's `config.worktree`) is ignored, causing merge commits to fail with missing identity or record the wrong author/committer (and choose the wrong default OpenPGP/X.509 signing key when `user.signingKey` is unset). Existing tests in `internal/cli/topic_test.go:200-250` cover `merge.ff` and signing policy under `onbranch:`, but not `user.name`/`user.email`.
- Recommended fix: Add branch-context signature resolution (e.g., `Repository.BranchSignatures(branch)` / `Repository.BranchCommitterSignature(branch)` evaluated against a bare handle configured with `effectiveRecords` for `{gitdir: commondir, branch: target.ref()}`) and use it when `destinationRepo == nil`, and use `destinationRepo.Signatures()` in `buildMerge` when `destinationRepo != nil`.

#### 4. `store.ScanCache.ScanSummaries` caches individual task files without a racy-stat guard, allowing same-size in-place status edits to remain permanently stale

- Locations: `internal/store/task.go:680-776` (`ScanCache.ScanSummaries`, lines 743-770), `internal/state/version.go:10-49` (`RacyStatMargin`, `SameVersion`, `VersionSettled`).
- Rationale: `ScanCache.ScanSummaries` protects cached directory listings against coarse filesystem clock ticks (such as Linux `CLOCK_REALTIME_COARSE` at 4ms-10ms granularity) by requiring `state.VersionSettled(curDir, capturedAt)` and `state.VersionSettled(dirInfo, capturedAt)` (lines 716 and 731). However, per-file caching at lines 743-747 and 765-770 checks only `state.SameVersion(prev.info, curInfo)` without requiring `state.VersionSettled`. Because valid task statuses include equal-length pairs (`"open"` vs `"done"`, both 4 bytes; `"active"` vs `"closed"`, both 6 bytes), an in-place edit (same inode, same byte length) occurring within the same coarse filesystem tick as a `ScanSummaries` read preserves `(dev, ino, size, mtime, ctime)` and leaves `tasks status --watch` reporting the stale status until a subsequent modification occurs. `internal/store/watch_cache_test.go:325-476` (`TestScanCacheRacyStatGuard`) only exercises racy-stat protection for the directory, not for individual files.
- Recommended fix: Guard storing and reusing `c.files[entry.name]` with `state.VersionSettled(info, capturedAt)` and `state.VersionSettled(curInfo, capturedAt)` (matching the directory cache), and add a file-level racy-stat regression test in `internal/store/watch_cache_test.go`.

### Low

#### 5. `publishMerge` checks `merge.ff=only` case-sensitively instead of matching Git's case-insensitive parsing

- Locations: `internal/cli/merge.go:257-273` (`publishMerge`, line 261).
- Rationale: Line 261 tests `if entry.HasValue && entry.Value == "only"`. Git's `git_merge_config` (`builtin/merge.c`) compares `merge.ff` case-insensitively (`!strcasecmp(v, "only")`), and `git.ConfigurationBool` already accepts case-insensitive booleans. Setting `merge.ff = ONLY` or `merge.ff = Only` falls through to `git.ConfigurationBool(entry)` and fails with a boolean parse error instead of enforcing fast-forward-only merges.
- Recommended fix: Replace `entry.Value == "only"` with `strings.EqualFold(entry.Value, "only")` and add a case-insensitive `merge.ff = ONLY` test case in `internal/cli/workflow_test.go`.

#### 6. `sparseBracket` case-folded character ranges diverge from Git's `wildmatch(..., WM_CASEFOLD)`

- Locations: `internal/git/sparse_brackets.go:18-76` (`sparseBracket`, lines 36-39 and 60-74), called by `internal/git/sparse_patterns.go:92` (`parseSparsePatterns` when `core.ignoreCase = true`) and `internal/git/config_context.go:171` (`buildConfigurationWildmatch` for `includeIf "gitdir/i:..."`).
- Rationale: `sparseBracket` expands character ranges `previous-end` using raw ASCII byte values (`for n := int(previous); n <= int(end); n++`) and only folds `'A'..'Z'` onto `'a'..'z'` afterward. In Git's `wildmatch.c` with `WM_CASEFOLD`, range endpoints are lowercased before range comparison. For a mixed-case range such as `[A-c]` (ASCII 65..99) under `core.ignoreCase = true` or `gitdir/i:`, `sparseBracket` populates `'A'..'Z'`, `'['..'`'`, and `'a'..'c'`, which after folding matches all 26 ASCII letters plus `'['..'`'`, whereas Git matches only `'a'`, `'b'`, `'c'` (and `'A'`, `'B'`, `'C'`). Conversely, `[Z-a]` matches `'z'`, `'['..'`'`, and `'a'` in `sparseBracket` instead of matching nothing (`[z-a]`) as in Git. Existing tests (`internal/git/sparse_test.go:134-142`) only cover lowercase endpoints (`[a-c]`).
- Recommended fix: When `fold` is true in `sparseBracket`, ASCII-lowercase `previous` and `end` before expanding ranges (and ASCII-lowercase literal members when adding to `set`), and add mixed-case range tests comparing against Git behavior.

#### 7. `.tasks.yml` parser does not reject raw C0/C1 control characters in blank lines or comments

- Locations: `internal/store/prefix.go:38-53` (`parseConfig`).
- Rationale: ADR-0007 specifies that both `.tasks.yml` and user `config.yml` reject raw C0/C1 control characters. `internal/config/config.go:203-210` enforces `r != '\t' && unicode.IsControl(r)` on every line before skipping blank/comment lines, whereas `store.parseConfig` checks only `utf8.Valid(data)` and skips blank/comment lines and inline comment tails without checking for raw control characters (such as NUL, ESC, or C1 controls).
- Recommended fix: Strip at most one trailing `'\r'` per line and reject any rune satisfying `r != '\t' && unicode.IsControl(r)` in `store.parseConfig` before blank/comment skipping, matching `internal/config/config.go:203-210`.

## Closed (2026-12-01T09:01:19Z)

Split all approved findings from this audit into focused tasks:

- TASKS-139: Allow nested paths in preflightWorktree so tasks store works on prospective checkouts (Finding 1)
- TASKS-140: Isolate unchecked-out destination config and .gitattributes in MergeWouldKeepTree for tasks cleanup (Finding 2)
- TASKS-141: Resolve merge signatures in destination branch config context and parse merge.ff=only case-insensitively (Findings 3 and 5)
- TASKS-142: Require state.VersionSettled for file entries in store.ScanCache.ScanSummaries (Finding 4)
- TASKS-143: Fix sparseBracket case-folded character ranges to match Git WM_CASEFOLD (Finding 6)
- TASKS-144: Reject raw C0 and C1 control characters in blank lines and comments of .tasks.yml (Finding 7)

Deferred or rejected findings: none.
