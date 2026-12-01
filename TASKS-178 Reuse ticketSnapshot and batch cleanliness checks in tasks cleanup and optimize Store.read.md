# TASKS-178: Reuse ticketSnapshot and batch cleanliness checks in tasks cleanup and optimize Store.read

Status: blocked

## Description

Split from TASKS-167 (Performance audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 2).

### Problem

In `cleanupTask` (`internal/cli/command_cleanup.go:104-138`), every candidate linked worktree and every candidate `refs/heads/task/<prefix>-*` branch invokes `selectDestination(n)` -> `cleanupDestinationWithStore(tasks, defaultTarget, n)` (`command_cleanup.go:483-516`), which calls `tasks.Read(n)` and `tasks.RequireClean(singlePath)` independently per candidate (and twice per task in `--apply` mode when both worktree and branch exist):

- Each `tasks.Read(n)` (`internal/store/task.go:393-437`) calls `store.Head()`, reads and sorts all directory entries in root and `archive/<bucket>`, and loads/scans the entire committed root and archive bucket trees via `Tree`/`TreeAt`.
- Each `tasks.RequireClean(singlePath)` (`internal/store/commit.go:83-114`) calls `ValidateWorktreePaths` and `StatusAndIndexFlags`, reading/parsing the tasks index and running libgit2 status once per candidate.
- Across `M` candidates and `N` tickets, cleanup scales as `O(M * N log N)` directory/tree scans plus `O(M * I)` index/status passes.

### Fix Approach

- Expose a snapshot-backed reader (built on `ticketSnapshot` at `internal/store/task.go:497`) for `cleanupPass` preview mode so candidate ticket metadata is resolved in `O(N + M)` instead of rescanning directories and trees per candidate, and batch cleanliness/flag checks for previewed candidates into one `ValidateWorktreePaths` + `StatusPathsAndFlaggedIndex` (or `StatusAndIndexFlags`) pass.
- For single-ticket `Store.read` (including fresh `--apply` reads required by ADR-0009), skip `slices.SortFunc` when searching a directory for a single ticket number and avoid full committed `Tree`/`TreeAt` scans where `Repository.HistoryRecord` (or targeted bucket lookup) suffices while preserving duplicate-ticket detection and exact error semantics.
- Add tests verifying cleanup destination/cleanliness behavior and parity between preview and `--apply` modes.

### Verification

- `go test -race ./internal/store -run 'Test.*Read|Test.*Snapshot|Test.*Cleanup|Test.*Topic'`
- `go test -race ./internal/cli -run 'Test.*Cleanup'`
