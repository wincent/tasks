# TASKS-483: Normalize standalone-flag backticks and document status/st partial-output exit-1 contract in --help

Status: active

## Description

Source: `TASKS-458` (Documentation Findings 1 and 2).

## Problem

1. Two remaining sites in `src/cli/args.rs` wrap standalone flags in backticks (``put `--` before it`` at line 569 in `search` `details` and ``Use `--topic BRANCH` with create or go to target another branch.`` at line 1198 in `format_general_help`), inconsistent with sibling `--help` text (`run`, `sh` at line 620, `store` at line 700) which keeps backticks on full command invocations and leaves standalone flags unquoted.
2. `tasks status` and `tasks st` (both text and `--json`) emit valid partial results on stdout, print task/session/lock errors on stderr, and exit with status 1 (`cmd_status` in `src/cli/mod.rs:2149-2193`), matching `tasks list` and `tasks search`, but `st` (`src/cli/args.rs:664`) and `status` (`src/cli/args.rs:678`) `--help` omit this contract (unlike `list` at lines 428-429 and `search` at lines 591-592).

## Fix Approach

- Drop the backticks around `--` at `src/cli/args.rs:569` and `--topic BRANCH` at `src/cli/args.rs:1198`.
- Append one concise sentence to `st` (`src/cli/args.rs:664`) and `status` (`src/cli/args.rs:678`) `details` matching `list`/`search`: `If any task or state files are invalid, valid results still appear on standard output, errors go to standard error, and the command exits with status 1.`
- Update/add `--help` assertions in `tests/integration/cli.rs` if applicable.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`

## Problem

1. Two remaining sites in `src/cli/args.rs` wrap standalone flags in backticks (`put \`--\` before it` at line 569 in `search` `details` and `Use \`--topic BRANCH\` with create or go to target another branch.` at line 1198 in `format_general_help`), inconsistent with sibling `--help` text (`run`, `sh` at line 620, `store` at line 700) which keeps backticks on full command invocations and leaves standalone flags unquoted.
2. `tasks status` and `tasks st` (both text and `--json`) emit valid partial results on stdout, print task/session/lock errors on stderr, and exit with status 1 (`cmd_status` in `src/cli/mod.rs:2149-2193`), matching `tasks list` and `tasks search`, but `st` (`src/cli/args.rs:664`) and `status` (`src/cli/args.rs:678`) `--help` omit this contract (unlike `list` at lines 428-429 and `search` at lines 591-592).

## Fix Approach

- Drop the backticks around `--` at `src/cli/args.rs:569` and `--topic BRANCH` at `src/cli/args.rs:1198`.
- Append one concise sentence to `st` (`src/cli/args.rs:664`) and `status` (`src/cli/args.rs:678`) `details` matching `list`/`search`: `If any task or state files are invalid, valid results still appear on standard output, errors go to standard error, and the command exits with status 1.`
- Update/add `--help` assertions in `tests/integration/cli.rs` if applicable.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
