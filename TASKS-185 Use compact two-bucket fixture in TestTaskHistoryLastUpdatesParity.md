# TASKS-185: Use compact two-bucket fixture in TestTaskHistoryLastUpdatesParity

Status: merged

## Description

Split from TASKS-170 (Test suite quality audit round 2 of `HEAD` `ad94c7d433afa3e094239c0e18ff7a99d674018d`, Finding 1).

### Problem

`TestTaskHistoryLastUpdatesParity/wide_multi-bucket_history` (`internal/store/history_test.go:513-517`) calls `wideTaskHistory(t, 1200, 40)` (`history_test.go:254-292`), taking `1.18s` completely isolated, `1.33s` of `2.86s` (47% of wall time) in uncontended `internal/store` runs, and `7.10s`-`7.37s` of `9.18s`-`10.43s` (~71% of `internal/store` wall time) during full `./...` runs.

Right above it, `TestTaskHistoryScale` (`history_test.go:318-377`) already uses a compact 18-ticket fixture across two archive buckets (`archive/0`, `archive/1000`) plus root and 12 commits in `0.06s`, and full-scale batched runs are already covered by `BenchmarkTaskHistoryScaleBatched` (`history_test.go:409-416`). `TaskHistory.LastUpdates` (`internal/store/history.go:200-350`) has no scale threshold above `historyDeltaLimit = 128` (already exercised by `dense_fallback_and_archive_moves` at `history_test.go:473-511` in `0.06s`). Furthermore, `wideTaskHistory(t, 1200, 40)` only populates one archive bucket (`archive/0` for tickets 1..999) plus root, so it does not actually test multi-bucket archives despite its name.

### Fix Approach

- Extract and share the compact two-archive-bucket (`archive/0`, `archive/1000`) plus root fixture from `TestTaskHistoryScale` (`internal/store/history_test.go:318-377`) in `TestTaskHistoryLastUpdatesParity/wide_multi-bucket_history`, verifying `LastUpdates` parity against `LastUpdate` across root, `archive/0`, and `archive/1000`.
- Keep `wideTaskHistory` exclusively for benchmarks (`BenchmarkTaskHistoryScale*`).

### Verification

- `go test -race -v -count=1 ./internal/store -run 'TestTaskHistoryLastUpdatesParity|TestTaskHistoryScale'`
- `go test -count=1 ./internal/store`
