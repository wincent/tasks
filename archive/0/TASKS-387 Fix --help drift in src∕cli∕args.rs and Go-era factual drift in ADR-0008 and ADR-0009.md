# TASKS-387: Fix --help drift in src/cli/args.rs and Go-era factual drift in ADR-0008 and ADR-0009

Status: merged

## Description

Split from `TASKS-363` (#1, #2, #3, #4) (Documentation audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`). Schedule after dead-code removal in `src/cli/args.rs`.

## References

- `src/cli/args.rs:160` (`archive`), `src/cli/args.rs:302` (`create`), `src/cli/args.rs:366-377` (`go`), `src/cli/args.rs:437,446` (`list`)
- `docs/adrs/0008-security-trust-boundaries.md:15`
- `docs/adrs/0009-task-destinations-and-merge-concurrency.md:39`
- `tests/output_parity.rs` (update any `--help` text assertion if needed)

## Problem

1. `tasks go --help` (`src/cli/args.rs:366-372`) claims `--model MODEL` overrides Pi's model `"including on resume"` and restores the previous model `"on resume"`, contradicting `tasks go`'s behavior (it always creates a new task and rejects task references). In the same `Options:` block (`lines 375-377`), `--topic BRANCH` is indented one column too far (column 20 vs column 19).
2. `docs/adrs/0009-task-destinations-and-merge-concurrency.md:39` still cites Go's `Head.ID` field and claims `tasks cleanup --apply` zeros `Head.ID` on cached worktree entries instead of describing Rust's fresh `list_checkouts_for_cleanup` / uncached `destination_tip` resolution and `RefTransaction` / ref-lock re-verification.
3. `docs/adrs/0008-security-trust-boundaries.md:15` still lists `"native memory copies"` in its Decision summary from the superseded Go/cgo architecture.
4. Minor clarity/notation drift in `src/cli/args.rs`: `create` (`line 302`) says `"Without either option"` after three options (`--topic`, `--body`, `--body-file`) even though `--topic` alone still opens the editor; `archive` (`line 160`) and `list` (`line 446`) single-quote commands instead of using backticks; `list` usage (`line 437`) writes `--query Q` instead of `--query EXPR` as in its `Options:` (`line 446`).

## Fix Approach

- In `src/cli/args.rs`: tailor `go`'s `--model MODEL` text to new-session launches only and align `--topic BRANCH` and continuation lines to column 19; change `"Without either option"` in `create` to `"Without --body or --body-file"`; switch `'tasks unarchive NUMBER [NUMBER ...]'` and `'list all'` to backticks; and change `--query Q` in `list`'s usage to `--query EXPR`.
- In `docs/adrs/0009-task-destinations-and-merge-concurrency.md:39`: update to describe fresh destination-tip and `list_checkouts_for_cleanup` resolution plus `RefTransaction` / ref-lock and `HEAD` re-verification during `tasks cleanup --apply`.
- In `docs/adrs/0008-security-trust-boundaries.md:15`: remove `"native memory copies,"` (or replace with `"directory and reference checks"`).
- Keep all Markdown paragraphs single-line (no hard wrapping) and ASCII quotes/apostrophes only.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
