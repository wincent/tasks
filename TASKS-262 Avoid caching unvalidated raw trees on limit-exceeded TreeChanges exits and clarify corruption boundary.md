# TASKS-262: Avoid caching unvalidated raw trees on limit-exceeded TreeChanges exits and clarify corruption boundary

Status: active

## Description

Follow-up from the final review of `6468cbf..82316d5` (`HEAD` `82316d54171a29d4f48d1d95fcf8a94a00b4ffa8`, Low severity).

In `internal/git/history.go:504` (`task_tree_changes`), when `history_tree_changes_raw` returns `raw_rc == 1` (limit exceeded), `task_tree_changes` still inserts both `before_obj` and `after_obj` into `r.rawTreeCache` (`task_raw_tree_cache_put`) even though neither tree was parsed past the limit cutoff. In addition, unlike `task_tree_changes_lookup` (which parses both trees completely via `git_tree_lookup`), the raw-ODB fast path skips identical shared prefix/suffix bytes and exits early on limit cutoffs without full validation of skipped/trailing entries.

## Fix Approach

- In `task_tree_changes` (`internal/git/history.go`), skip `task_raw_tree_cache_put` when `raw_rc == 1` (freeing owned `before_obj` / `after_obj` instead of caching partially parsed objects) so only `raw_rc == 0` raw tree objects enter `r.rawTreeCache`.
- Document the raw-ODB fast path's shared-prefix/suffix and limit-cutoff validation boundary concisely on `TreeChanges` (or validate any corrupt shared prefix/suffix if cheap without regressing `BenchmarkTaskHistoryScaleBatched`).
- Add a unit test in `internal/git/history_test.go` verifying limit-exceeded `TreeChanges` calls do not leave unvalidated entries in `rawTreeCache` and behave consistently on subsequent calls.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*TreeChanges|Test.*History'`.
- Run `GOEXPERIMENT=cgocheck2 go test -count=1 ./internal/git -run 'Test.*TreeChanges'`.
- Run `bin/vet` and `bin/check-format`.
