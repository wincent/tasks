# TASKS-94: Speed up signing, tail, process, store, and git tests by removing sleeps, repo setup, and oversized loops

Status: merged

## Description

Split from TASKS-82.

Several test files outside `internal/cli/` spend substantial runtime on avoidable disk repo setups, fixed deadline sleeps, serial subprocess runs, and over-sized loops or duplicate suites:

- **Deduplicate `internal/tail/` tests and remove fixed 30ms `readWindow` sleeps** (`internal/tail/tail_test.go:36-44,128-178`, `internal/tail/parity_test.go:14-151`, `internal/tail/ui_oracle_test.go:32-125`): `readWindow` waits on a fixed `30*time.Millisecond` deadline across 12 tests (>=360ms wall time and slow-host flake risk), and renderer/header/corruption behavior is duplicated across `tail_test.go`, `parity_test.go`, and `ui_oracle_test.go`. Switch to deterministic sentinel cancellation via `callbackWriter` (matching `TestFollowHandlesLinesLargerThanScanBuffer` at `tail_test.go:217-221`), merge distinct cases into `tail_test.go`, and remove `parity_test.go` and `ui_oracle_test.go`.
- **Parallelize `internal/process/` subprocess subtests** (`internal/process/process_test.go:35-59`): Add `t.Parallel()` to `TestNativeProcessExitSignalsAndCancellation` and its 4 subtests so the 4 subprocesses (including a 100ms cancellation wait) run concurrently.
- **Test `signing.ParsePolicy` in memory instead of calling `git.Init` 7 times** (`internal/adapters/signing/signing_test.go:159-197,310-388`): Convert `TestSigningPolicySnapshotBooleanAssignments` (6 disk repos, repeating the same shadowed-invalid-boolean assertion 6 times) and `TestSigningPolicyOrderedAliasesAndInvalidSettings` (7th disk repo) to in-memory table tests on `[]git.ConfigurationEntry` (keeping `TestSigningPolicyFileFreshnessAndFrozenCommandIncludes` for repo integration). Also fix the `"duplicate"` case in `TestMergeVerificationGPGAndX509TrustStatuses` (`lines 174-179`) so it does not emit a bogus `[GNUPG:] duplicate KEY User` line, parallelize subtests, and avoid duplicating all 40 trust combinations across both `openpgp` and `x509`.
- **Shrink over-sized Cartesian matrices, scale fixtures, and redundant loops** (`internal/git/config_hasconfig_test.go:208-357`, `internal/store/history_test.go:278-292`, `internal/git/config_environment_test.go:82-86,249-253,295-299`): Factor `TestHasconfigConditionalOwnershipAdmission` orthogonally from 48 serial subtests (>230 Open/Init calls) down to ~14 subtests with equivalent coverage; shrink `TestTaskHistoryScale` from 1,300 entries x 80 commits to a compact multi-bucket unit fixture (leaving full scale to `BenchmarkTaskHistoryScale`); and remove the 16-iteration identical single-threaded read loops in `config_environment_test.go`.

## Steps

1. Refactor `internal/tail/` tests to replace `readWindow` 30ms sleeps with deterministic sentinel cancellation via `callbackWriter`, merge unique cases from `parity_test.go` and `ui_oracle_test.go` into `tail_test.go`, and delete `parity_test.go` and `ui_oracle_test.go`.
2. Add `t.Parallel()` to `TestNativeProcessExitSignalsAndCancellation` and its subtests in `internal/process/process_test.go`.
3. Convert `TestSigningPolicySnapshotBooleanAssignments` and `TestSigningPolicyOrderedAliasesAndInvalidSettings` in `internal/adapters/signing/signing_test.go` to in-memory `ParsePolicy` table tests, fix the bogus `[GNUPG:] duplicate` line, parallelize trust-status subtests, and trim redundant `x509` matrix duplication.
4. Orthogonally factor `TestHasconfigConditionalOwnershipAdmission`, shrink `TestTaskHistoryScale` (preserving `BenchmarkTaskHistoryScale`), and remove the 16x identical single-threaded read loops in `internal/git/config_environment_test.go`.
5. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
