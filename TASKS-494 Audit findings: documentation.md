# TASKS-494: Audit findings: documentation

Status: closed

## Description

- **Audited commit**: `a24f3875050a469e990deae3eb9207b385c4f8e5`
- **Scope verified**: `README.md`, `docs/usage/*.md`, `CONTRIBUTING.md`, `AGENTS.md`, `src/cli/args.rs` (`--help`), and factual drift across `docs/adrs/0001` through `0015` (plus `docs/adrs/superseded/`).
- **Overall posture**: Documentation, ADRs, and `--help` text are accurate, concise, and cleanly formatted overall (`bin/check-format` and `bin/check-changelog` pass, zero broken relative links or anchors, zero hard-wrapped Markdown lines, all 25 visible commands/options/config keys/scripts/ADR invariants match current code). Found 1 minor factual mismatch (warning) and 1 minor `--help` synopsis notation inconsistency (info).

---

## Actionable Findings

### Medium (Warning)

#### 1. `docs/usage/configuration.md` describes `terminal.status` as a mapping with keys under it rather than a boolean leaf under `terminal`
- **Location**: `docs/usage/configuration.md:25` (cross-checked against `src/config.rs:320-389`, `parse_user_config`)
- **Rationale**: Line 25 states `config.yml` accepts "space-indented block mappings under `models.aliases` and `terminal.status`", which describes `terminal.status` as a mapping with keys under it. In `src/config.rs`, `models`/`models.aliases` and `terminal` are the block mappings, whereas `terminal.status` is a required boolean scalar leaf under `terminal` (lines 381-388 reject empty or nested values).
- **Recommended fix**: Rephrase `docs/usage/configuration.md:25` to state "space-indented block mappings (`models.aliases` and `terminal`, with boolean scalar `terminal.status`)" or "space-indented block mappings for `models.aliases` and `terminal` (`terminal.status`)".

---

### Low (Info)

#### 2. `tasks list` usage synopsis lumps four independent optional flags into one `[...]` group
- **Location**: `src/cli/args.rs:409` (`CommandSpec` for `list`) and matching exact-string test assertion in `tests/integration/cli.rs:1343`
- **Rationale**: `list`'s `usage` is `"[S|--status S] [--query EXPR --include-archived --json --verbose]"`, lumping four independent optional flags inside one `[...]` group (which normally implies an all-or-nothing group). Every other multi-option command in `src/cli/args.rs`—including `search` (line 570), which shares the exact same four options, plus `create` (line 260), `edit` (line 299), `go` (line 336), `pi` (line 475), and `run` (line 513)—wraps each independent option in its own `[...]` and wraps long synopses with aligned continuation indentation.
- **Recommended fix**: Change `list`'s `usage` in `src/cli/args.rs:409` to `"[S|--status S] [--query EXPR] [--include-archived]\n                  [--json] [--verbose]"` (18-space continuation indent matching `"Usage: tasks list "`) and update the matching exact-string assertion in `tests/integration/cli.rs:1343`.

---

## Verified Clean Areas
- All 25 visible CLI commands and summaries match between `README.md` and `src/cli/args.rs`, and all `CommandSpec` options/short aliases match usage/details and handlers in `src/cli/mod.rs` and `src/cli/workflow/`.
- All config keys, defaults, and environment variables match `src/config.rs` and `src/store/task.rs`.
- All `bin/` scripts and CI/release workflows match `CONTRIBUTING.md` and `AGENTS.md`.
- All ADRs (`docs/adrs/0001` through `0015` and `docs/adrs/superseded/`) have zero factual drift on invariants, file paths, symbols, `cargo tree` dependency counts (117 third-party / 52 `gix` / 110 non-proc-macro), `unsafe`/`libc` boundaries, and ADR-0015 module size baselines.

## Closed (2026-12-12T10:56:17Z)

Split all findings into a focused implementation task:

- `TASKS-515`: Fix terminal.status phrasing in configuration docs and normalize tasks list usage synopsis (Findings 1 and 2)

Rejected/deferred: None.
