# TASKS-317: Match Go TTY presentation styling across list, search, bare recent, and mutation commands

Status: merged
Topic: rust

## Description

Bring interactive TTY output styling in src/cli/mod.rs and src/cli/workflow.rs to parity with Go main (internal/cli/render.go, internal/cli/command_listing.go, internal/cli/command_recent.go):

1. **Task ID, status, and title styling:**
   - Render task IDs underlined (`\x1b[4m`) and task titles in italics (`\x1b[3m`) on styled TTYs (respecting `NO_COLOR` and `TERM=dumb`, keeping exact tab-separated plain output when stdout is piped).
   - Match Go's status color palette: `active` = cyan (`36`), `blocked` = yellow (`33`), `done`/`merged` = green (`32`), `closed` = dim (`2`), `open` = default.
2. **Listing, search, and bare recent output:**
   - Match Go's aligned TTY formatting for `tasks list`, `tasks search`, and bare `tasks` recent tasks (including dim `(archived)` suffix, empty-state hints when no open tasks exist, and `--verbose` checkout/session lines).
3. **Mutation, run, and merge headlines:**
   - Match Go's `taskResult` (`✅ Created: <underlined ID> <italic title>`, `ℹ️ Unchanged: ...`), `printTaskHeadline` (width-aware ellipsizing with `…` that never splits grapheme clusters), and `printMergeConflict` (`🚫 ...`).

Verify with bin/check-format, bin/vet, bin/test, and side-by-side TTY visual comparisons against ./go/tasks-go.

## Comment (2026-12-06T14:35:47Z)

Maintainer preference: keep `open` styled green (`32`) in `tasks list` / `tasks search` (do not revert `open` to Go's uncolored default white).

## Comment (2026-12-06T14:38:16Z)

Also update `merge_task` and `launch_pi` completion headlines in `src/cli/workflow.rs` to use `printTaskHeadline` matching Go `main:internal/cli/merge.go` (lines 129, 170) and `main:internal/cli/launch.go`:
- Merging start (stderr): `🔄 Merging <underlined ID> (<italic ellipsized title>) into local <topic>...` (`Merging` bold cyan `1;36`).
- Merge complete (stdout): `✅ <underlined ID> (<italic ellipsized title>) merged into local <topic>.` (`merged into local <topic>.` bold green `1;32`) — replacing the current plain `Merged <ID> into <topic> (<sha>)`.
- Run/pi outcomes: `✅ ... ready for review.`, `✅ ... closed without changes.`, `ℹ️ ... remains <status> without new changes.`.

## Merged (2026-12-06T20:47:05Z)

Merged into `rust` at `d1adc0557da047fd051f1e9d843d9282fad1635d`.
