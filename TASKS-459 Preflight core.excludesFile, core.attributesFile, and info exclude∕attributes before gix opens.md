# TASKS-459: Preflight core.excludesFile, core.attributesFile, and info exclude/attributes before gix opens

Status: active

## Description

Source: `TASKS-454` (Security Finding 1).

## Problem

`open_fail_closed` (`src/discovery.rs:1615-1695`, `src/discovery.rs:1765-1865`), `prospective_worktree_config` (`src/discovery.rs:2008-2051`), and `evaluate_branch_config` (`src/transactions.rs:741-783`) preflight Git config and `[include]`/`[includeIf]` files through `safe_fs::read_bounded_regular_file`, but pass `core.excludesFile` and `core.attributesFile` verbatim into `gix::config::File` and never preflight those targets or `<commondir>/info/exclude` and `<commondir>/info/attributes`. `gix`'s `repo.excludes(...)` and `repo.attributes_only(...)` open those files with `follow_symlinks = true` via blocking `std::fs::File::open` and unbounded `read_to_end`, allowing a FIFO, `/dev/zero`, or oversized file to hang or OOM `tasks` (violating `docs/adrs/0008-security-trust-boundaries.md`).

## Fix Approach

- Before returning `OpenedRepository` from `open_fail_closed` (and before applying `build_gix_config_from_records` in `prospective_worktree_config` / `evaluate_branch_config`), preflight the effective `core.excludesFile` and `core.attributesFile` targets (stripping any `:(optional)` prefix, ignoring `NotFound`, using `no_follow = matches!(rec.scope, ConfigScope::Local | ConfigScope::Worktree)` and `MAX_CONFIG_BYTES`) via `safe_fs::read_bounded_regular_file`.
- Also preflight `<commondir>/info/exclude` and `<commondir>/info/attributes` with `no_follow = true` and `MAX_CONFIG_BYTES` (ignoring `NotFound`).
- Add integration tests in `tests/integration/discovery.rs` covering FIFO and oversized targets for `core.excludesFile`, `core.attributesFile`, `<commondir>/info/exclude`, and `<commondir>/info/attributes`.
- Keep changes self-contained inside `src/discovery.rs` and `src/transactions.rs` with no new dependencies (ADR-0005).

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
