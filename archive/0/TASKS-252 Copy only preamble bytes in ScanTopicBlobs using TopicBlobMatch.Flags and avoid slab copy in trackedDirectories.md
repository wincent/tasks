# TASKS-252: Copy only preamble bytes in ScanTopicBlobs using TopicBlobMatch.Flags and avoid slab copy in trackedDirectories

Status: merged

## Description

From `TASKS-227` (finding #10, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`). Also resolves `TASKS-231` finding #11 by actively consuming `TopicBlobMatch.Flags` in production.

1. In `task_scan_topic_blobs` (`internal/git/topic_blobs.go:156,222-240`) and `(*Store).CommittedTopics` (`internal/store/topics.go:24,58-74`), when a committed ticket blob is valid UTF-8 with no `"<<<<<<<"` conflict marker and contains a `Topic:` preamble header (the normal case for topic-bearing tickets), `task_scan_topic_blobs` still copies the entire blob body across cgo, and `CommittedTopics` ignores `match.Flags` and re-runs `utf8.Valid(match.Data)` and `TopicBytes(match.Data)` (re-scanning the full body for `"<<<<<<<"` via `hasMergeConflictBytes`), even though C already validated UTF-8 and absence of conflict markers and only the preamble before `"\n## "` is needed.
2. In `trackedDirectories` (`internal/git/inspect.go:880,896`), `slab := string(raw)` copies an already Go-owned `[]byte` returned by `copyNativeBytes` a second time instead of using `unsafe.String(unsafe.SliceData(raw), len(raw))` like `treeEntries`, `indexEntries`, and `decodeHistoryPaths`.

## Fix Approach

- In `task_scan_topic_blobs` (`internal/git/topic_blobs.go`), when `flags == TASK_TOPIC_BLOB_TOPIC_HEADER` (no invalid UTF-8 and no conflict marker), copy only the preamble bytes up to `"\n## "` (or EOF if no `"\n## "` delimiter exists) into the result slab instead of the full ticket body.
- In `(*Store).CommittedTopics` (`internal/store/topics.go:58-74`), branch on `match.Flags`: for clean `TopicBlobTopicHeader` matches (`match.Flags == git.TopicBlobTopicHeader`), parse the preamble directly without re-running full-body `utf8.Valid` or `hasMergeConflictBytes`, while retaining exact fail-closed error messages for `TopicBlobInvalidUTF8`, `TopicBlobConflictMarker`, malformed `Topic:` headers, and duplicate `Topic:` lines.
- In `trackedDirectories` (`internal/git/inspect.go:896`), replace `slab := string(raw)` with `slab := unsafe.String(unsafe.SliceData(raw), len(raw))` (handling empty `raw` safely).
- Update/add unit tests in `internal/git/topic_blobs_test.go` and `internal/store/topics_test.go` covering preamble truncation, CRLF/LF `\n## ` boundaries, invalid UTF-8 in body after `Topic:`, and conflict markers in body after `Topic:`.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*TopicBlob|Test.*TrackedDir'`.
- Run `go test -race -count=1 ./internal/store -run 'Test.*Topic'`.
- Run `bin/vet` and `bin/check-format`.
