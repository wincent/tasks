# TASKS-458: Audit findings: documentation

Status: closed

## Description

Audited commit: `55e1ca0953b0b2fa67491daac9321424a455da28` (`v0.12.0`).

Scope: `README.md`, `docs/usage/` (`getting-started.md`, `configuration.md`, `model-aliases.md`), `CONTRIBUTING.md`, `AGENTS.md`, `src/cli/args.rs` (`--help` text for all 25 visible commands and general help), and factual drift checks across `docs/adrs/` (`0001`-`0011`, `0013`-`0015`, `superseded/0012` and `superseded/README.md`). Excluded `CHANGES.md`, `UNLICENSE.md`, and hidden command `__run-detached`.

## Overall Verdict

No factual contradictions, broken links/anchors, hard-wrapped Markdown, or ADR factual drift were found across `README.md`, `docs/usage/`, `CONTRIBUTING.md`, `AGENTS.md`, or `docs/adrs/`. Only two minor, low-impact `--help` items were identified in `src/cli/args.rs`.

## Findings

### High / Error

None.

### Medium / Warning

None.

### Low / Info

1. **Inconsistent backticks around standalone flags in `--help` text**
   - **Location**: `src/cli/args.rs:569` (`all_commands`, `search` `details`) and `src/cli/args.rs:1198` (`format_general_help`)
   - **Rationale**: In `src/cli/args.rs`, `--help` prose keeps backticks on full command invocations (such as `` `tasks search -- "-draft"` ``) and leaves standalone flags unquoted (enforced in commit `6b6764f` on `tasks run --help`, and already used in `tasks sh` at `src/cli/args.rs:620` and `tasks store` at `src/cli/args.rs:700`). Two remaining sites still wrap standalone flags in backticks: ``put `--` before it`` (`src/cli/args.rs:569`) and ``Use `--topic BRANCH` with create or go to target another branch.`` (`src/cli/args.rs:1198`).
   - **Recommended fix**: Drop the backticks around `--` at `src/cli/args.rs:569` and `--topic BRANCH` at `src/cli/args.rs:1198` so standalone-flag notation is uniform across all `--help` output. No existing tests assert backticks on those two lines.

2. **Partial-output / exit-code contract omitted from `tasks status --help` and `tasks st --help`**
   - **Location**: `src/cli/args.rs:664` (`st` `details`) and `src/cli/args.rs:678` (`status` `details`)
   - **Rationale**: Like `tasks list` and `tasks search`, `tasks status` / `tasks st` (in both text and `--json` modes) still writes the valid status report to stdout when task files, session records, or lock probes have errors, writes those errors to stderr, and exits with status 1 (`cmd_status` in `src/cli/mod.rs:2149-2193`, `build_status_report_with_errors` in `src/cli/workflow/status.rs:293-366`, tested by `status_partial_errors_corrupt_claim_and_locks` and `status_partial_errors_unrecognized_task_filenames` in `tests/integration/status.rs:821,985`). Both `tasks list --help` (`src/cli/args.rs:428-429`) and `tasks search --help` (`src/cli/args.rs:591-592`) document this contract, whereas `tasks status --help` and `tasks st --help` do not. This is marked informational/optional because `status --help` is intentionally minimal and adding text is only warranted if parity with `list`/`search` (especially for `--json` callers) is desired.
   - **Recommended fix**: Optionally append a single concise note to `status` and `st` `details` (matching `list`/`search`): `If any task or state files are invalid, valid results still appear on standard output, errors go to standard error, and the command exits with status 1.`

## Verification Performed

- Verified `HEAD` is `55e1ca0953b0b2fa67491daac9321424a455da28` with a clean working tree.
- Ran `bin/check-format` (`cargo fmt --check` and `dprint check`): passed (exit 0).
- Programmatically verified all 22 in-scope Markdown files have zero hard-wrapped prose lines, zero broken relative file links, and zero broken `#anchor` links.
- Cross-checked all 25 visible commands in `README.md` against `all_commands()` in `src/cli/args.rs`: 25/25 exact matches on command names and summaries.
- Cross-checked all options and short aliases in `src/cli/args.rs` against `usage`, `details`, `src/cli/mod.rs`, `src/cli/workflow/*.rs`, `src/store/*.rs`, `src/config.rs`, `src/query.rs`, `src/terminal.rs`, and `tests/integration/cli.rs`.
- Cross-checked `CONTRIBUTING.md`, `AGENTS.md`, and `docs/adrs/0002-provenance-based-releases.md` against `Cargo.toml`, `.cargo/config.toml`, `.dprint.jsonc`, `.github/workflows/ci.yml`, `.github/workflows/release.yml`, and all scripts in `bin/`.
- Verified cited file paths, symbols, `Cargo.toml` dependencies/`gix` features, `cargo tree --locked` crate counts, `#![deny(unsafe_code)]` / `#[allow(unsafe_code)]` boundaries, POSIX/`libc` FFI syscalls in `src/sys/`, and test-suite layout across `docs/adrs/0001`-`0015`.

## Closed (2026-12-11T16:54:13Z)

Split all findings into a focused implementation task:

- `TASKS-483`: Normalize standalone-flag backticks and document status/st partial-output exit-1 contract in --help (Findings 1 and 2)

Rejected/deferred: None.
