# TASKS-287: Audit findings: dead code and unused assets

Status: closed

## Description

Read-only dead code and unused assets audit of the entire repository at `HEAD` `cd8289f83615625f7686e4544b899a4c3dd72e8f`, respecting exclusions for build-tagged platform code, intentional ADR-0011 test seams, cgo references, external/release/developer boundaries, interface methods, and ADR-0008/ADR-0010 fail-closed guards.

## Verdict

Found 6 concrete dead-code items: 5 production helpers/methods kept alive only by tests and 1 write-only test struct field. All cgo/C helpers and headers (173 static C functions, macros, structs, fields), CLI flags, config keys, `internal/testutil/`, `internal/gittest/`, `bin/` scripts, `.github/workflows/`, `licenses/`, and `go.mod` verified clean.

## Verification Methods

- Full-module `go/types` symbol, struct-field (read vs write), and call-graph reachability analysis across production and `*_test.go` builds (including cgo-preprocessed `CompiledGoFiles` via `go list -compiled -export -deps -json ./...`) with 0 typecheck errors.
- Compiled all cgo packages with `CGO_CFLAGS="-Wunused-function -Wunused-variable -Wunused-const-variable -Wno-error"` (0 warnings) plus static reachability/field analysis across all 173 static C functions and `internal/git/*.h`.
- Checked all 16 `bin/` scripts with `shellcheck -e SC2016` and syntax checks (0 warnings), plus full-repo `rg` verification of every finding, CLI option, config key, workflow, license file, and `go.mod` entry.

## Findings

### Dead Production Code Kept Alive Only by Tests

1. **`(*git.Repository).RequireClean` (`internal/git/merge.go:232-244`) -- also sole production caller of `(*git.Repository).Status` (`internal/git/inspect.go:1667-1689`)**
   - **Proof**: Zero production callers across the repo (all production `RequireClean` calls target `(*store.Store).RequireClean` in `internal/store/commit.go:75`). Called only by 5 test assertions inside `internal/git` (`internal/git/merge_test.go:60, 117, 255, 523` and `internal/git/sparse_test.go:1123`). It is also the sole production caller of `(*Repository).Status(includeIgnored bool)` (`internal/git/inspect.go:1667`), which otherwise has 26 test callers (`internal/git/*_test.go`, `internal/store/rename_test.go:215`, `internal/cli/git_fixture_test.go:302`).
   - **Recommended fix**: Remove `(*Repository).RequireClean` from `internal/git/merge.go` and replace the 5 same-package test calls with a small test helper in `internal/git/*_test.go`. Keep or consolidate `(*Repository).Status` only as needed by tests.

2. **`sparsePatterns.includes` (`internal/git/sparse_patterns.go:165-186`)**
   - **Proof**: Zero production callers; production (`internal/git/sparse.go:861`) uses `(*sparseMatcher).includes` via `newSparseMatcher`. Its only 11 callers are in `internal/git/sparse_test.go` (lines `92, 97, 108, 114, 163, 168, 211, 216, 246, 1539`), which already defines a dedicated test oracle `referenceSparseIncludes` at line `1538`.
   - **Recommended fix**: Remove `sparsePatterns.includes` from `internal/git/sparse_patterns.go` and update `internal/git/sparse_test.go` to test `newSparseMatcher(rules).includes(...)` directly against `referenceSparseIncludes`.

3. **`(*store.TicketSnapshot).ReadForDisplay` (`internal/store/task.go:848-850`) and `(*store.TicketSnapshot).ReadWorking` (`internal/store/task.go:854-856`)**
   - **Proof**: Zero production callers (`internal/store/archive_batch.go:55, 100` and `internal/store/rename.go:46` call unexported `snap.readWorking` directly; `internal/cli/command_cleanup.go:573` calls `TicketSnapshot.Read`). Each method has exactly one caller in the entire repo: the parity test in `internal/store/task_test.go:1209` and `1215`. Without `ReadForDisplay`, internal `(*TicketSnapshot).read(prefix, number, includeArchived, forDisplay)` (`internal/store/task.go:858`) is always called with constant `includeArchived=true` and `forDisplay=false`.
   - **Recommended fix**: Remove `TicketSnapshot.ReadForDisplay` and `TicketSnapshot.ReadWorking` from `internal/store/task.go`, update `internal/store/task_test.go:1208-1218` (calling `snap.readWorking` directly if parity coverage is desired), and simplify the now-constant `includeArchived` and `forDisplay` parameters on `(*TicketSnapshot).read`.

4. **`(*tail.ActivityTracker).Activity` (`internal/tail/activity.go:144-149`)**
   - **Proof**: Zero production callers; all production callers (`internal/cli/status_watch.go:123, 138` and `internal/cli/task_session.go:277`) consume the return values of `Poll(now)` directly. Only 4 callers exist, all in `internal/tail/activity_test.go` (lines `37, 422, 444, 818`).
   - **Recommended fix**: Remove `ActivityTracker.Activity` from `internal/tail/activity.go` and inspect `tracker.activity`/`tracker.hasActivity` (or use a test helper) inside `internal/tail/activity_test.go`.

5. **`newWatchStateCache` (`internal/cli/status_watch.go:218-220`)**
   - **Proof**: One-line wrapper around `newWatchStateCacheWithScope(directory, nil)` with zero production callers (`internal/cli/status_watch.go:636` calls `newWatchStateCacheWithScope(directory, opts.scope)` directly). Only 6 callers exist, all in `internal/cli/command_status_watch_test.go` (lines `736, 852, 981, 1031, 1411, 2003`).
   - **Recommended fix**: Move `newWatchStateCache` into `internal/cli/command_status_watch_test.go` (or pass `nil` directly to `newWatchStateCacheWithScope`) and remove it from `internal/cli/status_watch.go`.

### Unused Test State

6. **`stubParallelWorker.termGrace` (`internal/cli/parallel_test.go:30`, assigned at line `70`)**
   - **Proof**: Written in `(*stubParallelWorker).Terminate` (`w.termGrace = grace`) and never read anywhere in the repository.
   - **Recommended fix**: Either assert the recorded grace period in a termination test or remove the unused field and assignment.

## Clean Areas Verified

- cgo preambles and C headers (`internal/git`, `internal/testutil`, `internal/terminal`, `internal/git/utf8.h`, `internal/git/raw_tree.h`): all 173 static C functions reachable, 0 unused macros/structs/fields, 0 compiler warnings.
- Zero completely unreferenced package-level Go symbols.
- `internal/testutil/` and `internal/gittest/` helpers all actively used.
- All 29 registered CLI options, all user/repo config keys, all 16 `bin/` scripts, `.github/workflows/` (`ci.yml`, `release.yml`, `actions.lock`), `licenses/`, and `go.mod` (`github.com/rivo/uniseg v0.4.7`) verified active and clean.

## Closed (2026-12-04T13:01:05Z)

Reviewed and split all 6 approved findings into focused per-package dead-code removal tasks:

- `TASKS-294`: Remove dead Repository.RequireClean and sparsePatterns.includes in internal/git (Findings 1 and 2)
- `TASKS-295`: Remove dead TicketSnapshot.ReadForDisplay and ReadWorking in internal/store (Finding 3)
- `TASKS-296`: Remove dead ActivityTracker.Activity in internal/tail (Finding 4)
- `TASKS-297`: Remove dead newWatchStateCache and stubParallelWorker.termGrace in internal/cli (Findings 5 and 6)

No findings rejected or deferred.
