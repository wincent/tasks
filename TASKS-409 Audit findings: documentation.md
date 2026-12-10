# TASKS-409: Audit findings: documentation

Status: closed

## Description

Read-only documentation and in-app `--help` audit of `README.md`, `docs/usage/`, `CONTRIBUTING.md`, `AGENTS.md`, `src/cli/args.rs`, and factual ADR drift in `docs/adrs/` at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Verdict

Overall documentation accuracy, formatting, and ADR alignment are strong (`README.md`, `docs/usage/getting-started.md`, `docs/usage/model-aliases.md`, `CONTRIBUTING.md`, `AGENTS.md`, and `docs/adrs/0001` through `0015` have zero verified factual drift). Found 3 concrete, actionable `warning` items in `docs/usage/configuration.md` and `src/cli/args.rs`.

## Verification Performed

- Confirmed clean working tree at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.
- Ran `bin/check-format` (passed cleanly).
- Scanned all 22 in-scope Markdown files (`README.md`, `CONTRIBUTING.md`, `AGENTS.md`, `docs/usage/*.md`, `docs/adrs/**/*.md`): zero broken relative links or heading anchors, zero hard-wrapped prose lines, zero smart quotes.
- Cross-checked all 25 visible commands and summaries between `README.md` and `src/cli/args.rs`, all flags/short aliases against `usage`/`details`, all ADR file paths/symbols/constants/unsafe boundaries/crate counts (`117` normal / `52` `gix*` / `110` runtime), and `bin/` scripts / `.github/workflows/`.

## Findings

### Medium Impact / Warning

1. **Out-of-date default-namespace reservation rule for `task_branch_prefix`** (`docs/usage/configuration.md:19`, cross-checked against `validate_destination_name` in `src/store/topics.rs:42-57` and `validate_destination_name_default_task_prefix_reserves_entire_namespace` at lines 344-354)
   - **Rationale**: Line 19 states that "when `task_branch_prefix` is the default `task/` (omitted, `task`, or `task/`), the entire `task/` namespace and `task` are reserved", implying mixed-case or uppercase values such as `Task/` or `TASK/` get custom-prefix narrow reservation. Commit `8352bdb` updated `validate_destination_name` (`src/store/topics.rs:43,47`) to compare `task_branch_prefix.to_ascii_lowercase() == "task/"`, so `Task`, `Task/`, `TASK`, and `TASK/` also reserve the full `task/` namespace.
   - **Recommended fix**: Update `docs/usage/configuration.md:19` to state that the default `task/` reservation applies case-insensitively to `task` / `task/` (for example, when omitted or matching `task/` case-insensitively).

2. **Leaked implementation details and verbosity drift in `task_branch_prefix` user docs** (`docs/usage/configuration.md:17-20`)
   - **Rationale**: Compared with the concise ~30-word bullets for `prefix` (line 15) and `default_target_branch` (line 16), `task_branch_prefix` spans ~265 words across four bullets and leaks internal implementation details into user-facing prose: it exposes the Rust integer type `<u32>` twice (`(-<u32>)` and `.agent-worktrees/<prefix>-<number>-<u32>`), internal Git ref plumbing (`refs/heads/...`, "loose-ref conflicts with `refs/heads/tasks`", "Git directory/file conflicts with the prefix path ... or an unsuffixed task branch"), and internal `.agent-worktrees/` directory naming (absent elsewhere in `README.md` and `docs/usage/`), alongside four repetitive normalization examples.
   - **Recommended fix**: Tighten lines 17-20 (combining with Finding 1) into a concise user-facing description matching the tone and length of `prefix` and `default_target_branch`: state that values not ending in `/` or `-` have `/` appended, configured casing is preserved while the task prefix is lowercased, invalid prefixes (`""`, `refs/`, `tasks`/`tasks/...`, invalid Git branch names, and conflicts with `default_target_branch`) are rejected, the default `task/` prefix (case-insensitively) reserves `task` and `task/*` while custom prefixes reserve only matching task-branch names and prefix-path conflicts so sibling `Topic:` branches remain usable, and changing `task_branch_prefix` does not fall back to earlier `task/` branches. Drop `<u32>`, loose-ref terminology, and `.agent-worktrees/` directory naming.

3. **Misleading `--topic BRANCH` wording (and flag backtick inconsistency) in `tasks run --help`** (`src/cli/args.rs:522-537`, `all_commands` -> `"run"`)
   - **Rationale**: Under `tasks run --help`'s `Options:` section, `--no-merge` reads ``Single task or `--parallel` only; use `--topic BRANCH` for serial work.`` Unlike the runtime validation error at `src/cli/args.rs:1121` (``use `--topic BRANCH` on the tasks for serial work on a branch``), the help text omits "on the tasks" (or `tasks create --topic`), which can mislead readers into passing `--topic` directly to `tasks run`; `tasks run` does not accept `--topic` (`src/cli/args.rs:547-554`) and rejects it with exit code 2 (`unrecognized argument: --topic`). In the same `details` string, `run` is also the only command in `src/cli/args.rs` that wraps standalone flags in backticks (`--parallel`, `--background`, `--topic BRANCH` on lines 522, 523, and 536), while `--prompt=TEXT` on line 539 and all other 24 commands write standalone flags bare.
   - **Recommended fix**: Update `src/cli/args.rs:536-537` to clarify that `--topic BRANCH` belongs on the tasks (for example, `Single task or --parallel only; set --topic BRANCH on the tasks for serial work.`, matching line 1121), and remove the stray backticks around standalone flags in `run`'s `details` (lines 522, 523, and 536) while keeping backticks around full command invocations such as `` `tasks merge NUMBER` ``.

## Audited Areas Verified Clean

- **`README.md`**: All 25 visible commands and summaries match `all_commands()` in `src/cli/args.rs` verbatim; Rust MSRV (`1.100.1`), target platforms, install paths, and relative links/anchors are accurate.
- **`docs/usage/getting-started.md` and `docs/usage/model-aliases.md`**: Setup steps, `tasks init` semantics, title slash/U+2215 rules, 7 Pi thinking levels, alias resolution, and fail-fast config loading match implementation.
- **`CONTRIBUTING.md` and `AGENTS.md`**: All `bin/` scripts, tool prerequisites, formatter/CI pins, and release workflow steps match the repository.
- **`docs/adrs/0001` through `0015`**: All cited file paths, symbols, constants, crate counts, `#![deny(unsafe_code)]` boundaries, and ADR-0015 candidate sizes match `HEAD`.

## Closed (2026-12-10T11:47:29Z)

Split all findings into a focused implementation task:

- `TASKS-433`: Tighten task_branch_prefix docs and clarify --topic in tasks run --help (Findings 1, 2, and 3)

Rejected/deferred: None.
