# TASKS-153: Replace raw OpenPTY calls with CapturePTY and remove fixed timeouts in TestStatusWatchInteractivePTY

Status: active

## Description

Split from TASKS-135 (Test suite quality audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Findings 1 and 4).

### Problem

1. Seven tests in `internal/cli` use raw `testutil.OpenPTY()` instead of the synchronized `testutil.CapturePTY(t, 0)` helper (`internal/testutil/pty.go:63-112`):
   - Three never drain `master` (`internal/cli/topic_test.go:326` `TestPiCreatesTopicWithoutMerging`, `internal/cli/workflow_test.go:491` `TestExistingTaskSessionAndDeletedTranscript`, `internal/cli/default_target_branch_test.go:132` `TestDefaultTargetBranchPiAndMergeCustomMainTopic`), creating a latent deadlock on Darwin's ~1 KiB PTY kernel buffer.
   - Four spawn unwaited `go io.Copy(io.Discard, master)` goroutines (`internal/cli/launch_test.go:37,114,233`, `internal/cli/workflow_test.go:406`), leaking goroutines across test cleanup.
2. `TestStatusWatchInteractivePTY` (`internal/cli/command_status_watch_test.go:589-683`) runs 2 sequential subtests (`styled` and `alias-no-color`) that each wait on a fixed `220*time.Millisecond` context timeout (`440ms+` pure wall-clock wait) and assert `>= 2` frames arrived within 220ms, violating ADR-0011 and risking CPU-contention flakes.

### Fix Approach

- Replace all 7 raw `testutil.OpenPTY()` / `ClosePTY()` / `go io.Copy` blocks with `slave, _ := testutil.CapturePTY(t, 0)` so every PTY is drained and cleaned up deterministically.
- In `TestStatusWatchInteractivePTY` (`internal/cli/command_status_watch_test.go:589-683`), run both subtests with `t.Parallel()` and replace the fixed `220ms` deadline with a generous safety deadline (for example `2*time.Second`) that cancels `ctx` as soon as 2 watch frames (`\x1b[?2026h\x1b[H`) have been observed on the PTY stream.

### Verification

- `go test -race -count=5 ./internal/cli -run 'TestPiCreatesTopicWithoutMerging|TestExistingTaskSessionAndDeletedTranscript|TestDefaultTargetBranchPiAndMergeCustomMainTopic|TestLaunchModelOverride|TestLaunchModelAliases|TestLaunchInvalidConfigOrEnvFailsBeforeMutatingState|TestPiPromptIsPerInvocation|TestStatusWatchInteractivePTY'`
