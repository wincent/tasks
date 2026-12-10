# TASKS-433: Tighten task_branch_prefix docs and clarify --topic in tasks run --help

Status: merged

## Description

Origin: `TASKS-409` (Findings 1, 2, and 3), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

1. `docs/usage/configuration.md:19` states that full `task/` reservation applies when `task_branch_prefix` is "(omitted, `task`, or `task/`)". Commit `8352bdb` updated `validate_destination_name` (`src/store/topics.rs:42-57`) to match `task/` case-insensitively (`to_ascii_lowercase() == "task/"`), so `Task`, `Task/`, `TASK`, and `TASK/` also reserve `task` and `task/*`.
2. `docs/usage/configuration.md:17-20` spans ~265 words across four bullets (versus ~30 words each for `prefix` and `default_target_branch`) and leaks internal implementation details into user-facing prose, including the Rust integer type `<u32>` (twice), loose-ref plumbing (`refs/heads/...`), and `.agent-worktrees/<prefix>-<number>-<u32>` directory naming.
3. In `src/cli/args.rs:535-537` (`tasks run --help`, under `--no-merge`), the text says ``Single task or `--parallel` only; use `--topic BRANCH` for serial work.`` Because `tasks run` does not accept `--topic` (`src/cli/args.rs:547-554`, exit code 2), omitting "on the tasks" (present in the runtime error at `src/cli/args.rs:1121`) can mislead users into passing `--topic` to `tasks run`. Lines `522`, `523`, and `536` also wrap standalone flags in backticks unlike line `539` and the other 24 commands.

## Fix Approach

- Tighten `docs/usage/configuration.md:17-20` into crisp, user-facing prose matching the style and brevity of `prefix` and `default_target_branch`: document slash normalization, case preservation (with lowercased task prefix), rejected values (`""`, `refs/`, `tasks`/`tasks/...`, invalid Git branch names, and conflicts with `default_target_branch`), case-insensitive default `task/` full-namespace reservation vs narrow custom-prefix reservation, and no fallback to earlier `task/` branches after changing `task_branch_prefix`. Drop `<u32>`, loose-ref terminology, and `.agent-worktrees/` directory naming. Keep Markdown unwrapped and use plain ASCII quotes.
- Update `src/cli/args.rs:536-537` to clarify that `--topic BRANCH` is set on the tasks (e.g. `Single task or --parallel only; set --topic BRANCH on the tasks for serial work.`, matching line 1121), and remove stray backticks around standalone flags on lines `522`, `523`, and `536` while keeping backticks around full command invocations such as `` `tasks merge NUMBER` ``.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
