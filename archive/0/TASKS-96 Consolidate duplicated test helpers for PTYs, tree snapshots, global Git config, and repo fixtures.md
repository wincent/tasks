# TASKS-96: Consolidate duplicated test helpers for PTYs, tree snapshots, global Git config, and repo fixtures

Status: merged

## Description

Split from TASKS-82.

Test helper infrastructure is copy-pasted across packages and files, increasing maintenance cost and leaving subtle platform bugs in older copies:

- **6 duplicate PTY capture helpers in `internal/cli/`** (`program_status_test.go:21-59`, `presentation_test.go:109-126`, `render_process_test.go:44-74`, `query_editor_oracle_test.go:35-54`, `editor_test.go:99-109`, `progress_test.go:31-48`, `default_target_branch_test.go:157-171`): Only `ptyCapture` in `program_status_test.go` drains up to a sentinel before closing the slave descriptor to prevent Darwin PTYs from dropping unread trailing bytes.
- **5 duplicate directory-tree snapshot helpers** (`internal/git/merge_preflight_quarantine_test.go:21-49`, `internal/git/rerere_noninterference_test.go:40-56`, `internal/git/config_hasconfig_test.go:435-456`, `internal/store/bootstrap_test.go:162-191`, `internal/store/selected_filter_safety_test.go:15-36`): Five recursive directory walkers asserting non-mutation with inconsistent strictness (symlinks/mtimes).
- **7 copies of fresh-`HOME` global-config subprocess re-exec boilerplate** (`internal/git/config_context_regression_test.go:11-25`, `config_ownership_policy_test.go:169-182`, `config_hasconfig_test.go:144-158,209-222`, `config_shared_parse_test.go:354-368`, `discovery_policy_test.go:135-161`, `internal/store/signatures_test.go:20-36`).
- **Duplicated index-edit, commit-map, and repo-bootstrap helpers**: 6 inline index copy-modify-rename blocks (`internal/store/commit_test.go:119-127,413-422,435-441`, `parity_test.go:79-87`, `selected_filter_safety_test.go:121-129`, `internal/cli/command_artifacts_test.go:53-67`); `writeFlaggedIndex` (`internal/git/index_test.go:115-149`) duplicating `sparseIndexFixture` (`internal/git/sparse_test.go:15-66`); `safetyTip` (`rerere_noninterference_test.go:15-38`) duplicating `sparseCommit` (`sparse_test.go`); 4 repo-bootstrap blocks in `cmd/tasks/` (`main_test.go:154-175,247-269`, `denial_test.go:16-28`, `pipe_test.go:17-34`); and `masterWorkflowFixture` (`internal/cli/default_target_branch_test.go:18-73`) duplicating `taskWorkflowFixture` (`internal/cli/workflow_test.go:34-56`).

## Steps

1. Consolidate the 6 PTY capture helpers in `internal/cli/` into shared helper(s) in `internal/cli/command_fixture_test.go` (or `internal/testutil/pty.go`) using the Darwin-safe sentinel drain pattern and `t.Helper()`.
2. Add a single `testutil.SnapshotTree(t, roots...)` helper in `internal/testutil/` (preserving symlink/mtime fidelity) and replace all 5 duplicate snapshot helpers.
3. Extract a shared `runWithGlobalGitConfig` helper (e.g., in `internal/testutil/` or per-package fixture) and replace all 7 copy-pasted fresh-`HOME` subprocess blocks.
4. Extract `editIndex`, replace `writeFlaggedIndex` with `sparseIndexFixture`, merge `safetyTip`/`sparseCommit`, extract `seedRepo` in `cmd/tasks/local_fixture_test.go`, and parameterize `taskWorkflowFixture` to eliminate `masterWorkflowFixture`.
5. Verify with `bin/ci` (or `bin/test`, `bin/vet`, and `bin/check-format`).
