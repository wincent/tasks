# TASKS-515: Fix terminal.status phrasing in configuration docs and normalize tasks list usage synopsis

Status: blocked

## Description

Split from `TASKS-494` (Findings 1 and 2).

## Problem

1. `docs/usage/configuration.md:25` states `config.yml` accepts "space-indented block mappings under `models.aliases` and `terminal.status`", which describes `terminal.status` as a mapping with keys under it. In `src/config.rs:320-389` (`parse_user_config`), `models`/`models.aliases` and `terminal` are the block mappings, whereas `terminal.status` is a required boolean scalar leaf under `terminal` (lines 381-388 reject empty or nested values).
2. In `src/cli/args.rs:409` (`CommandSpec` for `list`), `usage` is `"[S|--status S] [--query EXPR --include-archived --json --verbose]"`, lumping four independent optional flags into one `[...]` group, inconsistent with `search` (`src/cli/args.rs:570`) and every other multi-option command (`create`, `edit`, `go`, `pi`, `run`).

## Fix Approach

- Rephrase `docs/usage/configuration.md:25` to accurately describe `models.aliases` and `terminal` as space-indented block mappings with boolean scalar `terminal.status` (keeping the minimal, low-verbosity style and single-line Markdown paragraph formatting).
- Update `list`'s `usage` in `src/cli/args.rs:409` to `"[S|--status S] [--query EXPR] [--include-archived]\n                  [--json] [--verbose]"` (18-space continuation indent matching `"Usage: tasks list "`) and update the matching exact-string assertion in `tests/integration/cli.rs:1343`.

## Verification

- `bin/test` (including `cargo test --test integration cli` and full suite)
- `bin/vet`
- `bin/check-format`
