# TASKS-218: Factor Cartesian merge-preflight test matrices and remove fixed time.Sleep in internal/git tests

Status: active

## Description

Two test hotspots in `internal/git` add avoidable CPU and wall-clock time without increasing unique coverage:

1. `internal/git/merge_preflight_quarantine_test.go:123` (`TestNativeMergePreflightDefaultAndBuiltinDrivers`, 16 parallel subtests, `2.75 CPU-s`) runs a full 4x4 Cartesian product `{custom, text, binary, union} x {named, default, boolean, one-sided}` even though `boolean` overrides both named drivers and `merge.default` and `one-sided` never executes a 3-way merge. Likewise, `TestNativeMergePreflightQuarantinesEarlierBlobs` (`merge_preflight_quarantine_test.go:19`, 9 subtests, `2.81 CPU-s`) runs a full 3x3 product `{loose, packed, alternate} x {driver, filter, existing-object}` with 2 attempts and 3 full `testutil.SnapshotTree` walks per subtest (27 full tree snapshots).
2. `internal/git/index_test.go:861,877` (`TestRepositoryValidateIndexFormatCache`, `0.18-0.22s`) calls `time.Sleep(state.RacyStatMargin + 25*time.Millisecond)` (`125ms`), violating ADR-0011 ("Do not use fixed wall-clock sleeps"), whereas `TestValidateIndexFormatCacheSettledReuseAndInvalidation` directly above (`index_test.go:495-860`) already tests settlement deterministically via `indexFormatCache{now: ...}` and `testutil.SettledAfter`.

## Fix Approach

- In `internal/git/merge_preflight_quarantine_test.go`, factor both matrices orthogonally (matching `internal/git/config_hasconfig_test.go:224`): run all 4 drivers for `named` + `default` plus 1 representative each for `boolean` and `one-sided` (16 -> 10 repos), and run `{loose, packed, alternate}` with `driver` plus `{filter, existing-object}` with `loose` (9 -> 5 repos), testing repeat-attempt idempotency once instead of 9 times.
- In `internal/git/index_test.go:861-877` (and the minimal package-internal hook in `internal/git/index.go`), allow `TestRepositoryValidateIndexFormatCache` to inject a deterministic `indexFormatCache` clock using `testutil.SettledAfter`, removing the 125ms `time.Sleep` while preserving end-to-end `r.AuditIndex()` cache integration coverage.

## Verification

- Run `go test -count=1 -race ./internal/git -run 'TestNativeMergePreflight|Test.*IndexFormatCache'`.
- Run `bin/vet` and `bin/check-format`.
