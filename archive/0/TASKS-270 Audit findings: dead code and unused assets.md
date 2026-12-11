# TASKS-270: Audit findings: dead code and unused assets

Status: closed

## Description

Read-only dead code and unused assets audit of the entire repository at `HEAD` `c78959ad9f2dc4fa155d2fad93387409386cb9bb`, respecting build-tagged/OS-specific code, ADR-0011 test seams, cgo boundaries, external/release/developer boundaries, interface methods, and ADR-0008 / ADR-0010 defensive guards.

## Executive Summary

The codebase at `c78959ad9f2dc4fa155d2fad93387409386cb9bb` has zero completely unreachable Go functions, types, constants, variables, or struct fields; zero dead production helpers kept alive solely by tests of dead code; zero unused `static` C helpers, macros, typedefs, enums, structs, or C struct fields across all 2 `.h` headers and 32 cgo `.go` files; zero dead helpers in package-level `*_test.go` files; zero stale CLI flags, config keys, or unreachable shims; and zero stale `bin/` scripts, `.github/workflows/` action pins, or unnecessary `go.mod` dependencies. Concrete actionable findings are limited to 11 unused/over-exported symbols across `internal/` packages (including 3 in `internal/testutil/` and `internal/gittest/`).

- Warnings: 4
- Info: 7

## Warnings (Unused Exported Test Helpers and Internal API Surface)

- `internal/testutil/git.go:30` (`RunGitEnv`): Exported test helper with zero external callers anywhere in the repository (and no direct unit test in `internal/testutil/git_test.go`). Its sole caller is `RunGit` at `internal/testutil/git.go:24`, which unconditionally passes `env = nil`. Recommended fix: remove `RunGitEnv` and have `RunGit` call `TryGit(dir, nil, args...)` directly.
- `internal/gittest/gittest.go:221` (`WriteIndex`): Exported test helper with zero external callers anywhere in the repository (and no direct call in `internal/gittest/gittest_test.go`). Its sole caller is `UpdateIndexFlags` at `internal/gittest/gittest.go:269`. Recommended fix: unexport `WriteIndex` to `writeIndex` (or inline it into `UpdateIndexFlags`).
- `internal/process/process.go:125,131` (`Quote`, `Display`): Both exported functions have zero references outside `internal/process/process.go` (not even in `internal/process/process_test.go`). `Quote` is only called by `Display` at line 134, and `Display` is only called by `Failure` at line 139. Recommended fix: unexport `Quote` to `quote` and `Display` to `display`.
- `internal/tail/render.go:16,18,272` (`HistoryLines`, `Renderer`, `Renderer.Entry`): None of these exported symbols is referenced outside `internal/tail/` (`internal/cli` only calls `tail.Follow`, `tail.Safe`, `tail.ValidateHeader`, and `tail.NewActivityTracker`). They are only used by `internal/tail/follow.go`, `internal/tail/render.go`, and `internal/tail/tail_test.go`. Recommended fix: unexport `HistoryLines` to `historyLines` and `Renderer` (along with `Color` and `Entry`) to `renderer`, updating same-package callers and tests.

## Info (Low-Impact Over-Exported Symbols Across `internal/`)

- `internal/gittest/gittest.go:23` (`TasksBranch`): Exported constant with zero references outside `internal/gittest/` (only used at `internal/gittest/gittest.go:99` and `internal/gittest/gittest_test.go:34`; all other test packages use `store.Branch`). Recommended fix: unexport to `tasksBranch` while keeping `MainBranch` exported (referenced by `internal/cli/command_fixture_test.go`).
- `internal/tail/activity.go:152` (`ActivityTracker.Apply`): Exported method with zero callers outside `internal/tail/` (only called internally at `internal/tail/activity.go:581` as the `json.UnmarshalTypeError` fallback and tested in `internal/tail/activity_test.go`). Recommended fix: unexport to `apply` and update same-package call sites.
- `internal/store/task.go:980` (`Store.Scan`): Exported method with zero callers outside `internal/store/` (external callers use `ScanSummaries`, `ScanCache`, `Snapshot`, or `ScanArchiveCandidates`; only called internally at `internal/store/archive_batch.go:14` and in `internal/store/{task,rename}_test.go`). Recommended fix: unexport to `scanFull` (or call `store.scan(false, true)` directly in `archive_batch.go:14` and update same-package tests).
- `internal/store/task.go:546` (`TopicBytes`): Exported function with zero callers outside `internal/store/` (only called in `internal/store/topics.go:73,78,195` and tested/benchmarked in `internal/store/topics_test.go`). Recommended fix: unexport to `topicBytes` and update same-package callers/tests.
- `internal/store/prefix.go:15,32` (`DefaultTargetBranch`, `ValidTargetBranch`): Neither symbol is referenced outside `internal/store/` (`internal/cli` reads the `Config.DefaultTargetBranch` struct field from `store.LoadConfig`, not the package constant). `DefaultTargetBranch` is only referenced at `prefix.go:43,352`, and `ValidTargetBranch` is only called at `prefix.go:84` and `topics_test.go:586,621`. Recommended fix: unexport to `defaultTargetBranch` and `validTargetBranch`.
- `internal/state/directory.go:43` (`OpenDirectoryFollowing`): Exported function with zero callers outside `internal/state/` (external callers use `state.OpenDirectoryFollowingInfo` at `internal/store/task.go:1361`; `OpenDirectoryFollowing` is only called by `SyncDirectory` at `internal/state/files.go:160` and tested at `internal/state/state_test.go:699`). Recommended fix: unexport to `openDirectoryFollowing` (or call `openDirectoryInfo(path, false)` directly in `SyncDirectory`).
- `internal/config/config.go:302` (`Parse`): Exported function with zero callers outside `internal/config/` (external callers use `config.Load`; `Parse` is only called at `internal/config/config.go:134` and in `internal/config/config_test.go`). Recommended fix: unexport to `parse` and update same-package callers/tests.

## Verified Clean Areas and Mandatory Exclusions Confirmed

- Unexported Go symbols and struct fields: Audited all 241 tracked `.go` files (2,386 top-level declarations and 751 struct fields) with reachability and per-package reference checks; zero unused unexported symbols or unread struct fields remain.
- Intentional test seams (excluded per ADR-0010 and ADR-0011): `state.DisableSyncForTesting`, `cli.IO.Env`, `store.CommitOptions.BeforePublish`, `store.historyIndependenceCache.walkCount`, in-process libgit2 fixture builders (`git.Open`, `git.Init`, `git.Repository.SetLocalConfig`, `git.Repository.WriteBlob`, `git.Repository.WriteTree`, `git.Repository.EditTree`, `git.Repository.WriteCommit`), and cgo test bridges (`validateEncodingWorktreePathForTesting`, `checkPreflightLiteralPathForTesting`, `rawTreeCacheLen`, `changedOperationPathsForTesting`, `historyFindSpec`, `makeHistoryFindResults`, which must reside in non-`_test.go` files because Go forbids `import "C"` in `*_test.go`).
- Note on `internal/testutil/pty.go:35` (`OpenPTYWithWidth`): While unreferenced externally at `c78959ad9f2dc4fa155d2fad93387409386cb9bb`, a concurrent merge on `main` (`3a51e0b`, TASKS-264) added an external caller in `cmd/tasks/background_test.go`, so it is intentionally excluded from actionable removal/unexport recommendations.
- C and cgo boundaries: Audited all 175 C functions, `#define` macros, typedefs, enums, structs, and struct fields across `internal/git/raw_tree.h`, `internal/git/utf8.h`, and all 32 cgo `.go` files; all C functions are either called via `C.<fn>`, invoked internally, or registered in libgit2 vtables (`task_encoding_*`, `task_reject_external_merge`), and all C struct fields are read or dereferenced as out-parameters (`task_history_ctx.failed_op`).
- CLI flags, config keys, `bin/`, `.github/workflows/`, and `go.mod`: Every registered command option in `internal/cli/command_*.go` is consumed; all 16 `bin/` scripts serve CI, release workflows, or developer workflows (`bin/cloc`, `bin/install`, `bin/format`); `.github/workflows/actions.lock` matches the exact 5 actions used by `ci.yml` and `release.yml`; and `go.mod` requires only `github.com/rivo/uniseg v0.4.7`, actively used in `internal/cli/render.go` and `internal/cli/status_watch.go` (per ADR-0005).

## Closed (2026-12-03T14:51:07Z)

Split all 11 over-exported internal and test-helper symbol findings into focused tasks:

- `TASKS-274`: Remove unused testutil.RunGitEnv and unexport package-private gittest helpers (`RunGitEnv`, `WriteIndex`, `TasksBranch`)
- `TASKS-275`: Unexport package-private symbols across internal/process, internal/tail, internal/store, internal/state, and internal/config (`Quote`, `Display`, `HistoryLines`, `Renderer`/`Color`/`Entry`, `ActivityTracker.Apply`, `Store.Scan`, `TopicBytes`, `DefaultTargetBranch`, `ValidTargetBranch`, `OpenDirectoryFollowing`, `Parse`)

No findings were rejected or deferred (`testutil.OpenPTYWithWidth` was already excluded in the audit report because `3a51e0b` added a caller in `cmd/tasks/background_test.go`).
