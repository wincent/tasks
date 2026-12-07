# TASKS-353: Backfill Rust test coverage gaps in store/history, tail, config, and safe_fs

Status: active

## Description

A post-port LLVM source-based coverage audit at `8ec8531` measured 81.3% production line coverage across `src/` (vs. 84.8% statement coverage in the former Go baseline at `6a04a0e`). Most modules are at or above parity, with the remaining gap concentrated in a small set of files and a handful of zero-hit helpers.

## Scope

- `src/store/history.rs` (59.3% prod line coverage): add tests exercising `TaskHistory::fallback_parent_batch`, `TaskHistory::parent_record`, `TaskHistory::last_update_inner` (single-task `last_update`), and `first_number` (including merge-commit / non-fast-path history and single-ticket lookup behavior).
- `src/tail.rs` (67.4% prod line coverage vs. Go 89.7%): add tests exercising `highlight_markdown_inline` and colored markdown/tool rendering paths (`color = true`) alongside existing framing, EPIPE, and sanitization coverage.
- `src/config.rs` (69.0% prod line coverage vs. Go 91.1%): expand tests for YAML formatting and scalar quoting (`format_yaml`, `format_yaml_scalar`, `needs_yaml_quoting`) and parser escape/error edge cases.
- `src/safe_fs.rs` (73.8%) and `src/state.rs` (78.7%): cover remaining defensive error branches and symlink-creation paths (`write_worktree_symlink` / `symlinkat`).
- Audit zero-hit production helpers (`src/cli/workflow.rs`: `launch_pi`, `resolve_existing_prefix`, `allocate_unique_task_branch`, `wait_child_exit_code`; `src/inspect.rs`: `resolve_commit`) and either add tests for live paths or remove confirmed dead code.

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
- Re-measure `llvm-cov` coverage on the targeted files to confirm the gaps are closed.
