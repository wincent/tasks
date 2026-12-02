# TASKS-217: Replace avoidable git CLI subprocesses in internal/store and internal/cli tests with in-process helpers

Status: merged

## Description

38+ avoidable `git` CLI subprocesses in `internal/store` and `internal/cli` tests violate ADR-0011 (which reserves `systemGit` strictly for genuine Git CLI interoperability fixtures and independent oracles) and account for some of the slowest tests in `internal/store`:

- 22 `git update-index` subprocesses setting/clearing `--assume-unchanged`, `--skip-worktree`, or `160000` gitlinks: `internal/store/topics_test.go:196,205,208,227,324,490,499,585` (8 calls), `internal/store/commit_test.go:558,572,573,577` (4 calls), `internal/store/task_test.go:1149,1150` (2 calls), and `internal/cli/cleanup_destination_test.go:278,285,293,294,611,618,675,677` (8 calls).
- 16 routine fixture setup `systemGit` calls in `internal/cli`: `cleanup_destination_test.go:803` (`worktree remove --force`, where `fixtureRemoveWorktree` already exists at `internal/cli/git_fixture_test.go:235`), `cleanup_branches_test.go:77-78,84-85,88-89,151-152,300,318,320` (trivial `mv`/`merge --squash`/`revert`/`cherry-pick` commits where lines 160-167 already use `repo.WriteCommit(fixtureRootTree(...))`), `command_show_test.go:29` (`mv`), and `command_query_test.go:74-75` (`add -A` + `commit -m`, invoked 3 times solely to set distinct author/committer dates).

## Fix Approach

- Using the dependency-free Git v3 index flag helper in `internal/testutil` (from the fixture consolidation task, or added here if not yet present), replace the 22 `git update-index` calls in `internal/store/{topics,commit,task}_test.go` and `internal/cli/cleanup_destination_test.go` with in-process index flag writes (optionally retaining 1 real `git update-index` interop check).
- Replace the 16 routine setup `systemGit` calls in `internal/cli/{cleanup_branches,cleanup_destination,command_show,command_query}_test.go` with `fixtureRemoveWorktree`, `repo.WriteCommit(fixtureRootTree(...))`, `commitImplementation`, `fixtureEditIndex` + `stageFixtureFiles`, and an author/committer timestamp variant of `commitFixtureFilesAt` (`internal/cli/git_fixture_test.go:424`).
- Keep genuine CLI interop and oracle calls (`pack-refs --all`, `git merge` conflict/resolution in `workflow_test.go:568-574`, `git config --worktree` in `topic_test.go:229`, and `git log` oracles in `command_slash_title_test.go:147` and `topic_test.go:329`).

## Verification

- Run `go test -count=1 -race ./internal/store ./internal/cli` and verify wall time decreases with zero test regressions.
- Run `bin/vet` and `bin/check-format`.
