# TASKS-238: Guard history_next_record C prefix offset against prefixes containing slash

Status: active

## Description

From `TASKS-229` (finding #5, audited at `HEAD` `c8c22c3c10bcda1aa0886ee018288ec31f38c3ce`).

In `internal/git/history_lookup.go:9-16` (`history_prefix_cmp`), a synthetic trailing `'/'` is appended for `GIT_OBJECT_TREE` entries shorter than `n` to match Git's tree sort order. If a caller passes a `prefix` containing `'/'` (for example `"archive/"`, `n = 8`) to exported `(*Repository).HistoryRecord`, `(*Repository).HistoryRecords`, or `(*Repository).TreeTicketEntries` on a tree containing a directory named `"archive"` (`len = 7`), `history_prefix_cmp` computes `('/' - '/') == 0`. `history_next_record` (`internal/git/history_lookup.go:31-43`, line `39`) then evaluates `const char *name = git_tree_entry_name(entry) + n` and calls `strlen(name)`, reading past the NUL terminator of `"archive"`.

## Fix Approach

- In `history_next_record` (`internal/git/history_lookup.go:39`), compute `size_t full_len = strlen(entry_name);` and skip the entry (`if (full_len < n) continue;`) before offsetting `entry_name + n`.
- Reject prefixes containing `'/'` (or NUL) at the Go entry points (`HistoryRecord`, `HistoryRecords`, `TreeTicketEntries`) if single-directory ticket prefixes are the intended contract, while keeping the C bounds check fail-safe regardless.
- Add unit tests in `internal/git/inspect_test.go` exercising `HistoryRecord`, `HistoryRecords`, and `TreeTicketEntries` with a prefix containing `'/'` matching a directory entry name.

## Verification

- Run `go test -race -count=1 ./internal/git -run 'Test.*History|Test.*TreeTicket'`.
- Run `bin/vet` and `bin/check-format`.
