# TASKS-104: Eliminate minor allocation, syscall, and subprocess bottlenecks in store, tail, listing, and changelog checks

Status: merged

## Description

Split from TASKS-81.

Four localized low-impact performance improvements bundled cleanly:

- **`Store.Scan` string copies and `hasMergeConflict` fast path** (`internal/store/task.go:78-88,108-126,315-330`, `internal/store/conflict.go:7-46`, `internal/store/topics.go:44-48`): `Store.Scan` converts `string(data)` three times per task, and both `Status` and `Topic` call `hasMergeConflict`, which calls `strings.Split(content, "\n")` over the full file twice per task.
- **`internal/tail` preview and `Follow` buffer allocations** (`internal/tail/render.go:68-83,195-230`, `internal/tail/follow.go:136-157`): `Renderer.preview` re-sanitizes already-`Safe` strings, calls `strings.Split(text, "\n")` across multi-MB outputs just to keep 3 lines, and allocates `[]rune(text)` just to count runes; `Follow` copies every line into `pending` even when `len(pending) == 0` and retains peak `pending` capacity forever.
- **Per-task session JSON reads and lock probes in `listTasks`, `statusTask`, and `inferActiveTask`** (`internal/cli/status.go:20-59`, `internal/cli/command_listing.go:36-78`, `internal/cli/command_tail.go:26-40`): Calls `describeActivity` per task, issuing `open` on `claim-N.json` and a full `ProbeLock` cycle on `run-N.lock` even for never-launched tasks (2 * N `ENOENT` syscalls) and reading/discarding `claim-N.json` for archived tasks when `--verbose` is false.
- **O(N^2) subprocess re-parsing of `CHANGES.md` in `bin/check-changelog`** (`bin/check-changelog:86-88`, `bin/render-release-notes:23-122`): Forks `bin/render-release-notes --extract` once per version heading, re-reading the whole file N times across N bash+awk subprocesses.

## Steps

1. Convert `content := string(data)` once in `Store.Scan`, add a `!strings.Contains(content, "<<<<<<<")` fast path with `strings.SplitSeq` in `hasMergeConflict`, and parse status and topic via a shared helper running the conflict check once per task.
2. In `internal/tail/render.go`, use `strings.SplitN(text, "\n", 4)` and `utf8.RuneCountInString(text)` in `Renderer.preview` and avoid double `Safe()` passes; in `internal/tail/follow.go`, decode complete `line` slices directly when `pending` is empty and release `pending` when `cap(pending) > scanBufferSize`.
3. In `internal/cli/status.go`, `command_listing.go`, and `command_tail.go`, read `os.ReadDir(directory)` once before scanning tasks to build a presence set of existing `claim-*.json` and `run-*.lock` files, skipping absent files and skipping `claim-N.json` for archived tasks when `--verbose` is false.
4. Update `bin/check-changelog` (and optionally add a `--check-all` mode in `bin/render-release-notes`) to validate all version sections in a single linear `awk` pass.
5. Verify with `bin/ci` (or `bin/test`, `bin/vet`, `bin/check-format`, and `bin/check-changelog` / `bin/test-release-notes`).
