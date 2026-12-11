# TASKS-277: Speed up internal/cli tests by batching fixture commits, trimming redundant resume cycles, and parallelizing startup subtests

Status: merged

## Description

Split from `TASKS-269` (Findings 3, 4, 5, and the `internal/cli` portion of Finding 6).

## Problem

Several test files in `internal/cli` perform avoidable redundant work or serialize isolated subtests:

1. Unbatched fixture commits (`internal/cli/command_fixture_test.go:143`, `internal/cli/command_query_test.go:26-28,177-178,204-218`, `internal/cli/command_search_test.go:16-26`, `internal/cli/command_show_test.go:71`): `commitTaskText` opens a full `store.Begin` session per file. `TestQueryArchivePreviewAndApply` runs 11 parallel subtests that each perform `init` + 3 `commitTaskText` calls + `archive 3` (44 store commits for fixture setup), `TestSearchTitleSubstringsAndFilters` runs 8 sequential sessions, and `TestQueryPreservesCommandFilters` / `TestShowLatestTask` each run 3.
2. Redundant resume-and-merge cycles (`internal/cli/workflow_test.go:274-335`, `TestRunKeepsWorkOnFailureOrInterruption`): `workflow_test.go` is the most expensive Go test file (21.63s CPU). All 5 subtests (`dirty`, `nonzero`, `interrupt`, `question`, `pi-error`) run two full `run` + worktree + merge lifecycles, even though the four committed-failure modes (`nonzero`, `interrupt`, `question`, `pi-error`) leave identical on-disk state after the first failing run.
3. Serialized isolated startup subtests (`internal/cli/command_store_test.go:416-588`, `TestOpenCLIStartupPropagatesPathsAndVerifiedHistory`): accounts for 0.26s of the 0.27s total sequential time in `internal/cli`, even though only its first two subtests mutate the package-global `commands` map while the remaining three subtests (lines 474-588, creating 4 separate repositories) are completely isolated.
4. Hardcoded local-timezone signatures (`internal/cli/command_fixture_test.go:87`, `internal/cli/command_store_test.go:108,524`): build `git.Signature` with host-local `time.Unix(1700000000, 0)` instead of reusing `gittest.Signature` (which uses deterministic `.UTC()`).

## Approach

- Add a batched `commitTaskTexts(t, repo, files map[string]string)` helper in `internal/cli/command_fixture_test.go` backed by a single `store.Begin` + `session.CommitFiles` transaction, and update `command_query_test.go`, `command_search_test.go`, and `command_show_test.go` to batch multi-task fixture seeding (seeding archived paths directly when archiving itself is not the behavior under test).
- In `internal/cli/workflow_test.go` (`TestRunKeepsWorkOnFailureOrInterruption`), preserve all first-run failure-retention assertions across all 5 modes, and execute the second resume-and-merge continuation cycle on the two distinct post-failure states (`dirty` uncommitted worktree and one committed failure mode such as `nonzero`).
- Split the three non-`commands`-mutating subtests out of `TestOpenCLIStartupPropagatesPathsAndVerifiedHistory` in `internal/cli/command_store_test.go` into a parallel test function with `t.Parallel()`.
- Replace the hardcoded local-timezone signatures in `internal/cli/command_fixture_test.go:87` and `internal/cli/command_store_test.go:108,524` with `gittest.Signature`.

## Verification

- `go test -count=1 ./internal/cli`
- `bin/vet`
- `bin/check-format`
