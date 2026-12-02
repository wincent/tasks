# TASKS-191: Audit findings: performance improvements

Status: closed

## Description

Read-only performance audit of the codebase (`cmd/`, `internal/`, C/cgo hot paths, and `bin/`) at `HEAD` `5addfd8fbd20a665b9542a3c3b8a57617da80045`.

The codebase already has strong performance foundations documented in ADR-0010 and ADR-0012 (batched directory fsyncs, witness-validated config and index-format caches, C hot paths for tree building, history path walks, batched history lookups, sparse merges, and status pathspec compaction). The remaining verified opportunities concentrate in `store.CommittedTopics` scanning all historical ticket blobs one-by-one across cgo on every `tasks merge` and `tasks cleanup`, and worktree enumeration invoking full `git.OpenCheckout` with discarded `configuration.apply` overlays on every linked worktree, plus four medium-impact scan/allocation/bulk-archive bottlenecks and three lower-impact allocation and startup redundancies.

- High impact: 2
- Medium impact: 4
- Low impact: 3

## High Impact

### 1. `store.CommittedTopics` performs O(N) cgo `Blob()` calls and double full-file copies across all active and archived tickets

- **Locations**: `internal/store/topics.go:32-65` (`(*Store).CommittedTopics`, `parseTicketTopicPath`), `internal/store/topics.go:172` (`(*Store).workingTopics`), `internal/store/task.go:332-339` (`Topic`)
- **Callers and frequency**: Invoked via `store.RecordedTopics()` on every `tasks merge` auto-cleanup (`internal/cli/merge.go:167` -> `cleanMerged` -> `cleanMergedWithPreview` -> `requireUnrecordedDestination` at `internal/cli/command_cleanup.go:623-633`), on every `tasks cleanup` preview with at least one merged candidate (`internal/cli/command_cleanup.go:593-610`), and once per `head.ID` during `tasks cleanup --apply` (`internal/cli/command_cleanup.go:394`).
- **Rationale**: `CommittedTopics` scans the root tree and every `archive/<bucket>` subtree (buckets hold 1,000 tickets each by design). For every active and archived ticket in history, it runs `ticketName.FindStringSubmatch` (RE2 regex), calls `store.readTaskEntry(entry, true, false)` -> `store.Repository.Blob(entry.tree.ID)` (acquiring `r.mu`, locking/unlocking the OS thread, crossing cgo for `git_blob_lookup`, and allocating a full `[]byte` copy in `copyNativeBytes`), validates UTF-8 across the entire file, and then executes `Topic(string(content))` -- performing a second full-file Go heap copy just to inspect the preamble. While `cleanupPass` caches `CommittedTopics` per `head.ID` within a single `cleanup --apply` run, single-pass `tasks merge` and `tasks cleanup` pay O(N) cgo crossings and 2N full-file copies scaling permanently with total archived ticket count. By contrast, `parseTaskRecordBytes` (`internal/store/task.go:168-179`) already uses `hasMergeConflictBytes` and `taskHeaderBytes` to avoid copying Markdown bodies.
- **Recommended fix**: Add a single-crossing batched ODB scanner in `internal/git` (matching ADR-0012's `task_history_paths` / `HistoryRecords` / `task_preflight_index` pattern) that iterates all ticket blob OIDs in C via `git_odb_read`, validates UTF-8 (`task_encoding_valid_utf8`), checks for `<<<<<<<`, and checks the preamble before `\n## ` for `Topic:`. Copy bytes back to Go only for tickets that contain `Topic:`, `<<<<<<<`, or invalid UTF-8 so Go runs the exact fail-closed `Topic`/`hasMergeConflict` validation without copying tickets that have no `Topic:` header. Also add `TopicBytes([]byte)` for `workingTopics` (`internal/store/topics.go:172`) to avoid converting the entire file to `string`.

### 2. Worktree enumeration runs full `git.OpenCheckout` (including discarded `configuration.apply` overlays and repeated config captures) for every linked worktree

- **Locations**: `internal/git/native.go:263-355` (`OpenCheckout`, `openRepositoryWithPreOpenWork`), `internal/cli/worktrees.go:41-99` (`primaryCheckout`, `checkoutsWithCaller`), `internal/cli/worktrees.go:140,179` (`findSelectedCheckout`), `internal/cli/command_cleanup.go:292,312,338` (`(*cleanupPass).freshCheckouts`), `internal/cli/merge.go:84,228,337` (`mergeWork`, `publishMerge`), `internal/store/preview.go:129` (`inspectWithDetailed`)
- **Callers and frequency**: `checkoutsWithCaller` / `checkouts` is called by `findCheckout` on every `tasks run`, `tasks sh`, `tasks worktree`, and `tasks tail` (fallback), and three times per `tasks merge` (once in `findCheckout` at `merge.go:84`, once in `destinationCheckout` at `merge.go:228`, and once in `destinationCheckout` before `tx.Commit()` at `merge.go:337`). `cleanupPass.freshCheckouts()` also opens every worktree on its initial pass (`command_cleanup.go:338`), and `store.inspectWithDetailed` opens every worktree when prospective (`preview.go:129`).
- **Rationale**: Every call to `git.OpenCheckout(tree.Path)` in these loops immediately calls `opened.Close()` on the next line after reading `summary.Paths` and `summary.Head`. Yet `openRepositoryWithPreOpenWork` runs the entire open pipeline for every worktree: (1) `prepareEnvironmentConfigurationWithPreOpen` (calling `git_config_find_system/xdg/global`, re-reading global/system/XDG config files from disk, and evaluating the `hasconfig` graph), (2) `validateRepositoryFormatAndConfig` (re-reading `<commondir>/config` and evaluating the local config graph), (3) `git_repository_open_ext`, and (4) `configuration.apply(repo)` (re-finding config locations, re-reading every config file a second time, re-evaluating the `hasconfig` graph, packing all records into a native `task_config_overlay` via `task_config_from_records`, and attaching it via `git_repository_set_config`). Neither `readPaths` nor `readHead` uses that applied config overlay, and all linked worktrees share the same `CommonDir` and global/local config files. In a repository with W worktrees, a single `tasks merge` executes 3*W full `OpenCheckout` cycles.
- **Recommended fix**: Add a lightweight `git.InspectCheckout(path)` (and a batched `(*Repository).InspectCheckouts(paths []string)` helper) that preserves all ADR-0008 per-worktree ownership, bare-discovery, and format-safety checks (sharing one `preOpenConfiguration` capture across worktrees of the same repository), opens the handle, reads `readPaths` and `readHead`, and closes it without calling `configuration.apply(repo)` or allocating a `task_config_overlay`.

## Medium Impact

### 3. `store.ScanCache.ScanSummaries` re-runs regexes, duplicate maps, path joins, and sorting over all unarchived tickets on every `tasks status --watch` poll tick

- **Locations**: `internal/store/task.go:850-1055` (`(*Store).scanEntries`, `(*ScanCache).ScanSummaries`), `internal/cli/status_watch.go:356` (`(*watchStateCache).collect`)
- **Callers and frequency**: Executed on every state poll of `tasks status --watch`: every 250ms (4 Hz) while any task is active or blocked, and every 1s when idle.
- **Rationale**: When `curDir` matches `c.dirInfo` and is settled outside the racy-stat window, `ScanCache.ScanSummaries` avoids `ReadDir` by reusing `c.dirEntries`. However, it still passes `entries` to `store.scanEntries` on every tick. For every unarchived ticket in the store, `scanEntries` recomputes `filepath.Base`, allocates `filepath.Join(store.Path, entry.name)` and `store.Prefix.ID(n)`, executes `ticketName.FindStringSubmatch(base)` (RE2 regex), parses the ticket number, checks `inTicketLocation` and `validFilenameTitle`, populates three newly allocated maps (`seenFiles`, `seen`, `duplicates`) and a `tasks` slice, and runs `sort.Slice` even when the directory listing has not changed.
- **Recommended fix**: Alongside `c.dirEntries`, cache the pre-parsed, pre-sorted directory skeleton (valid ticket slots with precomputed `number`, `path`, `id`, `base`, and `entry`, plus any static filename/duplicate errors). On a directory-cache hit, iterate only the precomputed ticket slots, `os.Lstat` each `path` to check `c.files[name]` (`SameVersion` + `VersionSettled`), and assemble the result without re-running regexes, path joins, duplicate maps, or sorting.

### 4. RE2 regex matching (`ticketName.FindStringSubmatch`, `statusLine.FindAllStringSubmatch`) remains in hot scan, numbering, and history loops despite an existing zero-regex parser (`parseTicketBase`)

- **Locations**: `internal/store/task.go:22-24,48-54,180-220,562-605` (`matchTicket`, `parseTaskRecordHeader`, `parseStatusHeader`, `parseTicketBase`), `internal/store/number.go:147` (`(*Session).observedNumbers`), `internal/store/topics.go:16` (`parseTicketTopicPath`), `internal/store/archive.go:163` (`indexTicketPaths`), `internal/store/history.go:554` (`(*TaskHistory).ticketNumber`)
- **Callers and frequency**: Runs on every ticket in `Scan` / `ScanSummaries` (`tasks list`, `tasks search`, `tasks status`, `tasks archive -q`, `tasks recent`), on every historical path ever committed on `refs/heads/tasks` and its remote-tracking refs during `tasks create` (`Session.NextTaskNumber` -> `observedNumbers`), on every tree/delta entry in `TaskHistory` (`updated:` queries), and on every Git index entry in `indexTicketPaths` (`archive`/`rename`).
- **Rationale**: `parseTicketBase` (`internal/store/task.go:562`) already implements the exact `ticketName` grammar with pure ASCII byte loops and zero allocations (parity-tested against `ticketName` in `internal/store/task_test.go:887-905`), yet it is only called from `indexDirEntries` (`task.go:617`). Meanwhile `parseStatusHeader` (`task.go:200`) invokes `statusLine.FindAllStringSubmatch(header, -1)` (allocating `[][]string` via RE2) on every scanned ticket even though sibling functions `parseTitleHeader` and `parseTopicHeader` already use allocation-free `strings.SplitSeq(header, "\n")` scans; furthermore, `parseTaskRecordHeader` traverses `header` three separate times.
- **Recommended fix**: Route `matchTicket`, `parseTicketTopicPath`, `indexTicketPaths`, `finishRead`, and `observedNumbers` through `parseTicketBase` (adding a raw-digits helper where `observedNumbers` must distinguish integer overflow on the active prefix from retired prefixes). Replace `statusLine.FindAllStringSubmatch` in `parseStatusHeader` with a `strings.SplitSeq` line scan matching `Status: `, and consolidate `parseTaskRecordHeader` into a single pass over `header`.

### 5. `state.ReadRegularInfo` and `git.readBoundedRegularFile` use `io.ReadAll` without preallocating from `info.Size()`

- **Locations**: `internal/state/regular.go:54-65` (`ReadRegularInfo`, `ReadRegular`), `internal/git/repository_format_safety.go:84-99` (`readBoundedRegularFile`)
- **Callers and frequency**: `state.ReadRegularInfo` backs `store.regularContentsInfo` (`internal/store/commit.go:49`), called for every ticket file during `Scan`, `ScanSummaries`, `ScanCache` misses, `WorkingTopics`, and `commitFiles` (originals, rechecks, and `.git/index`), as well as `cli.readTaskSessionInfo` (`internal/cli/task_session.go:107`). `readBoundedRegularFile` runs on `HEAD`, `commondir`, and `<commondir>/config` on every `git.Open` / `git.OpenCheckout`.
- **Rationale**: Both functions already call `file.Stat()` on the opened descriptor before reading, so `info.Size()` is already available with zero extra syscalls. Calling `io.ReadAll` ignores `info.Size()`, starting with a 512-byte buffer and repeatedly reallocating and copying (512B -> 1KB -> 2KB -> 4KB -> 8KB+) for every ticket or config file larger than 512 bytes. By contrast, `internal/git/sparse.go:506` (`readPreallocated`) and `internal/git/config_include_policy.go:138` (`readConfigurationFile`) already preallocate `int(info.Size()) + 1` specifically to complete reads in one allocation and one `read` + EOF.
- **Recommended fix**: Preallocate `make([]byte, 0, capHint)` using `info.Size() + 1` (clamped against `maxBytes` / `math.MaxInt`) in both `state.ReadRegularInfo` and `readBoundedRegularFile`, matching `readPreallocated` and `readConfigurationFile`.

### 6. Bulk archive moves (`archiveMovesTreeEdits`) execute O(M) `repo.Entry` calls and per-input cgo filter/encoding/hash loops

- **Locations**: `internal/store/archive.go:207-244` (`archiveMovesTreeEdits`), `internal/store/commit.go:369` (`(*Session).commitFiles`), `internal/git/operation_safety.go:92-123,372-395,450-530` (`validateOperationPathNoFlush`, `cleanValidatedWorktreeBuffer`, `WriteWorktreeBlobs`, `WorktreeBlobIDs`)
- **Callers and frequency**: Bulk `tasks archive -q EXPR` and multi-ticket `tasks archive` / `tasks unarchive` (`MoveTasks` / `ArchiveTasks` -> `moveTasks` -> `commitFiles` -> `archiveMovesTreeEdits`), as well as prospective `moveTasks` (`internal/store/archive.go:135`).
- **Rationale**: Although `commitFiles` already built a `TicketSnapshot` for `head.ID` during `checkSelected()` (`internal/store/commit.go:275`) and `archiveMovesTreeEdits` batched `WorktreeBlobIDs` under one `git_attr_cache_flush`, `archiveMovesTreeEdits` still invokes `repo.Entry(head, move.source)` in a loop for each moved ticket (`archive.go:213`). Each `repo.Entry` acquires `r.mu`, locks/unlocks the OS thread, calls `git_commit_lookup`, `git_commit_tree`, and `git_tree_entry_bypath`, and frees both objects. Inside `WorktreeBlobIDs` (2M inputs for M moves) and `WriteWorktreeBlobs`, each input crosses cgo ~5 times (`operationAttribute("filter")`, `validateEncodingContent("working-tree-encoding")`, `git_filter_list_load`, `git_filter_list_apply_to_buffer`, `git_odb_hash`), totaling ~10M+ cgo crossings for M archived tickets (and `validateOperationPathNoFlush` takes a fresh `git_repository_config_snapshot` per path if a `filter` attribute is set).
- **Recommended fix**: Reuse `TicketSnapshot.committedEntry` (passed from `commitFiles`, or a single `Tree`/`TreeAt` lookup per unique source directory) in `archiveMovesTreeEdits` instead of calling `repo.Entry` per move, and move the clean-filter + encoding + ODB-hash loop of `WorktreeBlobIDs` / `WriteWorktreeBlobs` into a single-crossing C helper using `git_attr_get_many` (following `task_preflight_index` in `internal/git/encoding.go:518`).

## Low Impact

### 7. `terminal.Plain` lacks an ASCII fast path or builder preallocation, and `tail.ActivityTracker` runs `singleLine` redundantly over full message text

- **Locations**: `internal/terminal/plain.go:11-74` (`Plain`), `internal/tail/activity.go:248-255` (`(*ActivityTracker).set`), `internal/tail/activity.go:383-395` (`singleLine`), `internal/cli/render.go:55-68` (`presentation.inline`, `presentation.text`)
- **Callers and frequency**: Called on every rendered field (ID, status, title, paths, activity description) at up to 10 Hz in `tasks status --watch` (`watchFastStep = 100ms`), 3+ times per row in interactive `tasks list`/`tasks search`, and on every assistant/tool/summary JSONL entry parsed by `tail.ActivityTracker.Poll`.
- **Rationale**: `terminal.Plain` always allocates a zero-capacity `strings.Builder` and writes rune-by-rune even for pure printable ASCII strings (causing repeated buffer growth for every string > 8 bytes). In `internal/tail/activity.go`, `singleLine` runs `terminal.Plain` across an entire multi-KB assistant text block before `strings.Cut(plain, "\n")` extracts only the first non-empty line, and `(*ActivityTracker).set` (`activity.go:249`) calls `singleLine(description)` a second time even though callers (`activity.go:528,543,561,573,583,590,591,595,604,636,661,681,692`) already passed `singleLine`-normalized values.
- **Recommended fix**: Add a byte scan fast path in `terminal.Plain` that returns `text` unchanged with zero allocations when all bytes are printable ASCII (`0x20 <= b && b < 0x7f`) or `\n`/`\t`, and call `out.Grow(len(text))` on the slow path. In `internal/tail/activity.go`, fast-path `singleLine` to slice the first non-empty line before normalizing when no ESC/C1 control byte precedes it, and eliminate the duplicate `singleLine` call in `t.set`.

### 8. `git.validateCheckoutOperation` duplicates modified file paths from `changedOperationPaths`, running `Lstat`, `git_tree_entry_bypath`, and `filter` attribute checks twice per modified file

- **Locations**: `internal/git/operation_safety.go:182-246` (`changedOperationPaths`, `validateCheckoutOperation`), `internal/git/sparse.go:458-476` (`sparseOperationPaths`)
- **Callers and frequency**: Runs on every `(*Repository).Checkout` (`internal/git/merge.go:208`) during `tasks merge` into a checked-out destination branch (including fast-forward merges).
- **Rationale**: `changedOperationPaths` appends both `delta.old_file.path` and `delta.new_file.path` for every diff delta without checking whether the two paths are equal. Every modified regular file therefore appears twice in `paths`, causing `sparseOperationPaths` to `os.Lstat` and `sparseOmitted`-check it twice, and causing `validateCheckoutOperation` (lines 214-233) to run `git_tree_entry_bypath` twice and append it twice to `materialized`, which then runs `validateOperationPaths(..., "smudge", true)` (`git_attr_get`) twice per modified file.
- **Recommended fix**: In `changedOperationPaths`, omit `delta.new_file` when its path equals `delta.old_file.path` (or deduplicate `paths` once before `sparseOperationPaths` and `validateCheckoutOperation`).

### 9. Cold Git config file parsing creates and removes a temp directory per file and round-trips records through a throwaway C `task_config_overlay`

- **Locations**: `internal/git/config_environment.go:664-734` (`configurationParseFileRecords`, `configurationParseInclude`, `configurationParseMaskedInclude`)
- **Callers and frequency**: Runs on cold process startup for every ordinary Git config file (system, XDG, `~/.gitconfig`, included files, `<commondir>/config`, `<gitdir>/config.worktree`) before populating `sharedConfigurationParses`. Every short-lived CLI command (`tasks list`, `tasks status`, `tasks show`, `tasks create`, etc.) pays this cost once per config file.
- **Rationale**: While libgit2 1.9's shared library does not export `git_config_backend_from_string` (so masked bytes must be parsed via a temp file and `git_config_add_file_ondisk`), `configurationParseMaskedInclude` (a) creates a temp dir and invokes libgit2 even for empty inputs, (b) uses `os.MkdirTemp` + `os.WriteFile` + `os.RemoveAll` (directory creation, readdir, unlink, rmdir) instead of `os.CreateTemp` + `os.Remove`, and (c) when called from `configurationParseFileRecords`, allocates a full C `task_config_overlay` (`calloc` + 4 `strdup`s per config entry), immediately copies all entries back to Go `[]hasconfigRecord` via `configurationBackendRecords`, and immediately frees the C overlay.
- **Recommended fix**: Return `nil, nil` immediately for empty inputs; replace `os.MkdirTemp` + `os.RemoveAll` with `os.CreateTemp` + `os.Remove`; and collect `[]hasconfigRecord` directly inside the `git_config_next` loop for `configurationParseFileRecords` without constructing and freeing an intermediate `*C.task_config_overlay`.

## Audit Verification

- Audited revision: `5addfd8fbd20a665b9542a3c3b8a57617da80045` (clean working tree, read-only static audit).
- Cross-checked findings against `docs/adrs/0004`, `0005`, `0007`, `0008`, `0009`, `0010`, `0012` and existing optimization/safety tests.
- Runtime benchmarks/tests were not executed as part of this static audit; measure before/after when splitting approved items into implementation subtasks.

## Closed (2026-12-02T10:28:14Z)

Split all findings from this performance audit into focused implementation tasks:

- `TASKS-204`: Use parseTicketBase in parseTicketTopicPath to handle out-of-range numeric suffixes (deduplicates `parseTicketTopicPath` from finding #4 alongside `TASKS-193` finding #4)
- `TASKS-207`: Batch store.CommittedTopics ODB reads in C and avoid full-file string copies in WorkingTopics (finding #1)
- `TASKS-208`: Add lightweight git.InspectCheckout for worktree enumeration without configuration.apply (finding #2)
- `TASKS-209`: Cache pre-parsed directory skeleton in store.ScanCache.ScanSummaries (finding #3)
- `TASKS-210`: Eliminate remaining RE2 regexes from internal/store ticket filename and header scanning (remaining items from finding #4)
- `TASKS-211`: Preallocate read buffers from info.Size() in state.ReadRegularInfo and git.readBoundedRegularFile (finding #5)
- `TASKS-212`: Optimize bulk archive tree edits and deduplicate changedOperationPaths in internal/store and internal/git (findings #6 and #8)
- `TASKS-213`: Add ASCII fast path to terminal.Plain and avoid redundant singleLine scans in tail.ActivityTracker (finding #7)
- `TASKS-214`: Streamline cold Git config file parsing in internal/git/config_environment.go (finding #9)

No findings were rejected or deferred.
