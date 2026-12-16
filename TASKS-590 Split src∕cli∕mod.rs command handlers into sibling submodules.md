# TASKS-590: Split src/cli/mod.rs command handlers into sibling submodules

Status: merged

## Description

### Problem

`src/cli/mod.rs` is the largest production file in the crate at 2,721 production lines (2,796 total), combining CLI entry/dispatch (`CliContext`, `CommandError`, `run_cli`, `dispatch`) with ~20 `cmd_*` subcommand implementations. ADR-0015 (`docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md`) explicitly identifies `src/cli/mod.rs` as the remaining catch-all CLI root whose entry/dispatch layer should stay concise and scannable in one window.

### Desired behavior

- Keep `src/cli/mod.rs` (~500-600 lines) focused on entry, dispatch, and cross-cutting `pub(super)` helpers: `CliContext`, `CommandError`, `run_cli`, `take_startup_detached_ready_fd`, the literal `dispatch` match table, and shared helpers (`open_repo`, `is_bare_repo_worktrees_root`, `require_worktree_or_project_root`, `resolve_task_numbers`, `resolve_terminal_status`, `make_program_status`, `path_relative_to`).
- Extract command handlers into three private sibling submodules (`mod read;`, `mod mutate;`, `mod exec;`) under `src/cli/` with `pub(super)` visibility on the `cmd_*` entrypoints:
  - `src/cli/read.rs`: read-only commands and rendering (`list_tasks`, `QueryMatcher`, `cmd_bare_recent`, `cmd_list`, `cmd_show`, `cmd_check`, `render_markdown`).
  - `src/cli/mutate.rs`: store-mutating commands (`cmd_init`, `cmd_create`, `cmd_note`, `cmd_edit`, `cmd_edit_interactive`, `cmd_archive`, `cmd_store`) and their exclusive helpers (`read_body_input`, `validate_task_destination`, `run_body_editor`, `acquire_task_locks`, `confirm_archive`, `print_artifact_paths`).
  - `src/cli/exec.rs`: execution/workflow commands (`resolve_worktree_arg`, `cmd_worktree`, `cmd_sh`, `cmd_status`, `cmd_tail`, `cmd_merge`, `cmd_pi_or_run`, `cmd_go`, `cmd_run_detached`, `cmd_cleanup`).
- Keep existing unit tests in `src/cli/mod.rs` (or move any test strictly tied to a moved private helper alongside that helper).

### Invariants

- Pure structural refactoring: zero behavioral changes, zero CLI output/exit-code/error-message changes, and zero widening of `pub` or `pub(crate)` visibility outside `src/cli/`.
- Preserve `dispatch` as a literal top-level match in `src/cli/mod.rs` (no trait dispatch or command registry indirection, per ADR-0015).

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
