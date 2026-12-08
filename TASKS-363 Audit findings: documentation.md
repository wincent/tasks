# TASKS-363: Audit findings: documentation

Status: closed

## Description

Read-only documentation audit of in-repo Markdown (`README.md`, `docs/usage/`, `CONTRIBUTING.md`, `AGENTS.md`, `docs/adrs/` for factual drift only) and in-app `--help` text (`src/cli/args.rs`) at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`.

## Verdict

User-facing Markdown (`README.md`, `docs/usage/`), contributor/agent docs (`CONTRIBUTING.md`, `AGENTS.md`), and nearly all `--help` text and ADRs are accurate, concise, properly formatted (zero hard-wrapped Markdown lines, zero smart quotes, zero broken relative links/anchors), and aligned with the Rust codebase. Found 4 concrete, low-blast-radius issues (2 warnings, 2 info): one factually inaccurate `--model` description (plus a 1-column option misalignment) in `tasks go --help`, two small Go-era factual drifts in ADR-0009 and ADR-0008, and minor clarity/notation drift in `src/cli/args.rs`.

## Verification Performed

- Programmatic audit of 21 in-scope Markdown files (`README.md`, `CONTRIBUTING.md`, `AGENTS.md`, `docs/usage/*.md`, `docs/adrs/*.md`): verified zero hard-wrapped Markdown lines, zero smart quotes, and all relative links and heading anchors resolve cleanly.
- Cross-verified all 25 visible commands, options, config keys, env vars, `bin/` scripts, workflow rules, and ADR symbols/invariants against `src/`, `bin/`, `Cargo.toml`, `.dprint.jsonc`, `.github/workflows/`, and `tests/`.

## Findings

### Medium Impact / Warning

1. **`tasks go --help` claims `--model` applies on resume and misaligns `--topic`** (`src/cli/args.rs:366-377`, `all_commands`, `CommandSpec` for `go`)
   - **Rationale**: `tasks go` always creates a new task (`store.create_task` in `src/cli/mod.rs:2356`) and starts a fresh Pi session; `reject_go_task_reference` (`src/cli/args.rs:943-970`) rejects task references and directs callers to `tasks run NUMBER`. Copying `MODEL_HELP` verbatim into `go` left two inaccurate claims: `"Override Pi's model for this launch, including on resume."` and `"If omitted, Pi chooses the default for new sessions or tries to restore the previous model on resume."` In the same `Options:` block (`src/cli/args.rs:375-377`), `--topic BRANCH` starts its description at column 20 (copied from `create`'s wider `--body-file FILE` block) instead of column 19 like `--background`, `--model MODEL`, and `--prompt TEXT`.
   - **Recommended fix**: Update `go`'s `--model MODEL` help text to describe new-session launches only (remove `"including on resume"` and `"or tries to restore the previous model on resume"`), and align `--topic BRANCH` and its continuation lines to column 19 (`"  --topic BRANCH   ..."` with 19-space continuation indent).

2. **ADR-0009 still cites Go's `Head.ID` zeroing instead of Rust's fresh `--apply` resolution** (`docs/adrs/0009-task-destinations-and-merge-concurrency.md:39`)
   - **Rationale**: Line 39 states: `"During destructive tasks cleanup --apply, resolve each candidate's destination tip fresh and zero Head.ID on cached worktree entries so no destructive decision can rely on a stale branch tip or commit OID."` `Head.ID` is a leftover Go struct field name (Rust uses `TaskCheckout.head: HeadInfo` with `head.id: Option<gix::ObjectId>`), and `CleanupPass` in `src/cli/workflow.rs` does not zero `head.id` on cached entries during `--apply`. Instead, when `apply` is true, `CleanupPass::destination_tip` (`src/cli/workflow.rs:7169-7171`) resolves destination tips uncached, `CleanupPass::cleanup_integrated` (`src/cli/workflow.rs:7205`) re-lists worktrees fresh via `list_checkouts_for_cleanup` (and `check_cleanup_integrated` at `7106-7110` re-reads destination worktree `HEAD` against `dest_tip`), `clean_merged_worktree` (`7326-7330`, `7380-7385`) re-verifies `read_head(&wt_open) == entry.head` and locks refs via `RefTransaction::lock_refs`, and `clean_merged_branch` (`7434-7441`) re-reads `list_checkouts_for_cleanup` fresh under `RefTransaction::prepare`.
   - **Recommended fix**: Update line 39 of `docs/adrs/0009-task-destinations-and-merge-concurrency.md` to state that during `tasks cleanup --apply`, cleanup resolves each candidate's destination tip and worktree list fresh (`list_checkouts_for_cleanup`) and re-verifies worktree `HEAD` and refs under `RefTransaction` / ref locks rather than relying on cached `preview_entries` or cached destination tips.

### Low Impact / Info

3. **ADR-0008 Decision summary still mentions `"native memory copies"` from the Go/cgo era** (`docs/adrs/0008-security-trust-boundaries.md:15`)
   - **Rationale**: Line 15 reads `"Enforce explicit, fail-closed trust boundaries across repository discovery, configuration parsing, filesystem access, native memory copies, and interactive terminal output."` The rest of ADR-0008 was updated for the Rust + `gix` port (line 9 cites `gix` and ADR-0013), and the codebase no longer has a cgo/native memory-copy layer (`copyNativeBytes` / `C.GoBytes` in superseded ADR-0012) or a corresponding subsection in ADR-0008.
   - **Recommended fix**: Remove `"native memory copies,"` from line 15 of `docs/adrs/0008-security-trust-boundaries.md` (or replace it with `"directory and reference checks"` to match the actual subsections).

4. **Minor clarity and notation drift in `create`, `archive`, and `list` `--help` text** (`src/cli/args.rs:302`, `160`, `437`, `446`)
   - **Rationale**: Three small inconsistencies in `src/cli/args.rs`: (1) `tasks create --help` (`src/cli/args.rs:302`) says `"Without either option, open your editor in an interactive terminal."` directly after three options (`--topic`, `--body`, `--body-file`); in `cmd_create` (`src/cli/mod.rs:1108-1152`), passing `--topic` alone still opens the editor, so `"either"` is ambiguous (unlike `close` and `comment`, which only have `--body` and `--body-file`, and which `tests/output_parity.rs:286-297` asserts on); (2) `archive` (`src/cli/args.rs:160`, `'tasks unarchive NUMBER [NUMBER ...]'`) and `list` (`src/cli/args.rs:446`, `'list all'`) use single quotes around command invocations whereas all other commands in `src/cli/args.rs` use backticks; (3) `list`'s usage line (`src/cli/args.rs:437`) writes `--query Q`, whereas its own `Options:` (`src/cli/args.rs:446`) and `search`/`archive` write `--query EXPR`.
   - **Recommended fix**: In `create`'s `details`, change `"Without either option"` to `"Without --body or --body-file"`; switch `'tasks unarchive NUMBER [NUMBER ...]'` and `'list all'` to backticks; and change `--query Q` in `list`'s `usage` to `--query EXPR`.

## Verified Clean Areas

- `README.md`: All 25 non-hidden commands and summaries match `src/cli/args.rs` verbatim; Rust MSRV (`1.100.1`), supported platforms, install steps (`bin/install`, `cargo install --git ... --locked`), and relative links/anchors match `Cargo.toml`, `bin/install`, and `.github/workflows/release.yml`.
- `docs/usage/getting-started.md`, `docs/usage/configuration.md`, `docs/usage/model-aliases.md`: Setup steps, `.tasks.yml` rules (`prefix`, `default_target_branch`), XDG `config.yml` path/subset/symlink rules, `terminal.status` / `TASKS_TERMINAL_STATUS` gating and precedence, and model alias + Pi thinking-level suffix resolution match `src/store/task.rs`, `src/store/mod.rs`, `src/config.rs`, `src/terminal.rs`, and `src/cli/mod.rs`.
- `CONTRIBUTING.md` and `AGENTS.md`: All referenced `bin/` scripts, `dprint` pinning in `.github/workflows/ci.yml` and `.dprint.jsonc`, and release workflow requirements match the repository scripts and workflows.
- `docs/adrs/` (`0001`-`0007`, `0010`-`0015`): Checked file paths, symbols, Cargo features/dependencies, `unsafe` boundary enforcement (`#![forbid(unsafe_code)]` in `src/main.rs`, `#![deny(unsafe_code)]` in `src/lib.rs` and all 23 `tests/*.rs`, sole external `unsafe` call `sys::adopt_inherited_fd` in `cmd_run_detached`), and `src/sys/` syscalls; no additional factual drift found.

## Closed (2026-12-08T08:15:35Z)

Split all 4 verified findings from this documentation audit into one focused implementation task:

- `TASKS-387`: Fix --help drift in src/cli/args.rs and Go-era factual drift in ADR-0008 and ADR-0009 (Findings #1, #2, #3, and #4; scheduled after dead-code removal in `src/cli/args.rs` via `TASKS-378`)

Rejected or deferred: none (no subjective prose churn or over-documentation proposals were reported).
