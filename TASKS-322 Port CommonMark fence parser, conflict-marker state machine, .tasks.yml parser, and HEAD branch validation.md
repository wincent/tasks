# TASKS-322: Port CommonMark fence parser, conflict-marker state machine, .tasks.yml parser, and HEAD branch validation

Status: merged
Topic: rust

## Description

Fix Markdown parsing, merge-conflict detection, `.tasks.yml` parsing, and branch-name validation regressions in `src/store/task.rs` compared to the Go baseline (`main` @ `6a04a0e`).

## Scope & Required Changes

- **CommonMark fence parser & `with_description` (`src/store/task.rs:532-546`)**: Port Go's `markdownFence.step` (`internal/store/conflict.go:15-31`): enforce `<= 3` leading spaces for opening/closing fences, reject backtick fence opening lines whose info string contains additional backticks (so inline ```` ```inline``` ```` spans don't open a fence), and require matching fence character and closing length >= opening length. Verify that editing description via `with_description()` preserves subsequent `## Comment` / `## Run result` sections even when `## Description` contains 4-space indented code fences or inline triple-backtick spans.
- **Fence-aware `has_merge_conflict()` (`src/store/task.rs:321-329`)**: Port Go's conflict-marker state machine (`internal/store/conflict.go:34-71`): ignore fenced code blocks (` ``` ` / `~~~`) and require a complete Git conflict marker group (`<<<<<<<`, `=======`, `>>>>>>>`) of matching width `>= 7`. This fixes false positives on Markdown Setext H1 headings (`=======`), fenced conflict examples (such as `tasks go` no-change close notes), and lone lines. Align error wording to `unresolved merge conflict markers; resolve the task record before editing it`.
- **Strict `.tasks.yml` parsing (`src/store/task.rs:212-297`)**: Port Go's `parseConfigLine`/`parseConfigValue` (`internal/store/prefix.go:40-264`): support inline `# comment` after quoted values (e.g. `prefix: "TEST" # comment`), reject leading indentation (`  prefix: TEST`) and missing whitespace after `:` (`prefix:TEST`), and align missing/invalid `.tasks.yml` guidance suffixes with Go.
- **Branch/topic validation (`src/store/task.rs:146`)**: Reject `HEAD` in `valid_branch_name()` (matching `git check-ref-format --branch HEAD` and Go's libgit2 check; keep rejecting `@`).
- **Title validation wording (`src/store/task.rs:413-418`)**: Include Go's validation detail suffix (`: title must be nonempty, single-line text without backslashes or U+2215 (∕)`) in `parse_title_header` errors.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add unit tests for 4-space indented fences, inline backtick spans, Setext H1 headings, fenced conflict blocks, real conflict groups, `.tasks.yml` quoted inline comments / leading spaces / missing space after `:`, `Topic: HEAD`, and `parse_title_header` wording.

## Merged (2026-12-07T09:24:42Z)

Merged into `rust` at `91027a03d9136d6d7aca4aeb0250f2379ce4e772`.
