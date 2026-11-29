# TASKS-107: Clean up dead re-exec test helpers, migration-era test files, and monolithic CLI and state tests

Status: merged

## Description

Split from TASKS-82.

Remaining test-suite cleanliness, deduplication, and readability improvements across `internal/cli/`, `internal/store/`, `internal/state/`, and `internal/process/`:

- **Dead editor helper branches and fake top-level `Test*` re-exec helpers** (`internal/cli/editor_test.go:21-66`, `internal/cli/render_process_test.go:17-43`, `internal/process/process_test.go:15-34`): Delete unused `case "interrupt"` and `case "manual"` / `TASK_TEST_TASK_FILE` branches from `TestEditorProcess`, and move `TestEditorProcess`, `TestGlowProcess`, and `TestProcessHelper` re-exec dispatch into `TestMain` (matching `cmd/tasks/main_test.go:25` and `internal/cli/command_fixture_test.go:18`).
- **Overlapping store/CLI bootstrap and prefix tests** (`internal/store/parity_test.go:134-169`, `internal/store/bootstrap_test.go:46-86`, `internal/cli/prefix_test.go:107-157`, `internal/cli/default_target_branch_test.go:75-116,358-423`, `internal/cli/local_init_identity_test.go:28-56`, `internal/cli/local_bootstrap_test.go:13-54`): Fold `TestBootstrapPreservesRemoteConfigurationAndLocalHistory` into `TestBootstrapExplicitLocalHistory`; reduce `TestTaskConfigIsRequiredOnTasksBranch` from 10 full git-repo subtests to 1 missing + 1 invalid `.tasks.yml` check (since `TestParseConfigInvalid` already covers every YAML parse error in memory); and deduplicate missing-history/symlink-config/orphan-check coverage across `default_target_branch_test.go`, `local_init_identity_test.go`, and `internal/store/prefix_test.go`.
- **Migration-era file fragmentation** (`internal/state/lock_parity_test.go`, `internal/store/parity_test.go`, `internal/cli/query_editor_oracle_test.go` hosting the widely used `uiBytes` helper, `internal/cli/local_init_identity_test.go`): Merge into cohesive topic files (`state_test.go`, `store` topic files, `editor_test.go`, `local_bootstrap_test.go`) and place package-wide helpers like `uiBytes` in `fixture_test.go` files.
- **Monolithic and fragile tests** (`internal/cli/default_target_branch_test.go:118-315`, `internal/cli/command_query_test.go:254-256`, `internal/cli/config_test.go:224-685`, `internal/state/state_test.go:139-147,203-222`): Split the 198-line sequential `TestDefaultTargetBranchEndToEndWorkflow` into smaller focused tests/subtests; replace `time.AfterFunc(20*time.Millisecond, cancel)` in `TestQueryArchivePreviewAndApply` with deterministic synchronization; group `TestParseUserConfigErrors` (462 lines) into named thematic sub-tables; and test `state.Batch` sync behavior through observable filesystem/sync effects rather than inspecting unexported `batch.directories` and `batch.seen` fields directly.

## Steps

1. Remove dead branches in `TestEditorProcess` and move `TestEditorProcess`, `TestGlowProcess`, and `TestProcessHelper` dispatch into `TestMain` in their respective packages.
2. Deduplicate store bootstrap and CLI prefix/bootstrap tests as detailed above while preserving all unique assertions.
3. Merge `internal/state/lock_parity_test.go` into `state_test.go`, fold `internal/store/parity_test.go` into topic files, merge `query_editor_oracle_test.go` into `editor_test.go` (moving `uiBytes` to a fixture file), and merge `local_init_identity_test.go` into `local_bootstrap_test.go`.
4. Decompose `TestDefaultTargetBranchEndToEndWorkflow` and `TestParseUserConfigErrors`, replace the 20ms timer in `TestQueryArchivePreviewAndApply` with deterministic cancellation, and refactor `internal/state/state_test.go` to avoid asserting on unexported `Batch` fields where observable behavior suffices.
5. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
