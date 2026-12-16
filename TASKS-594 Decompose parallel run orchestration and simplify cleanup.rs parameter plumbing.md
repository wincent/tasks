# TASKS-594: Decompose parallel run orchestration and simplify cleanup.rs parameter plumbing

Status: active

## Description

### Problem

Two workflow modules contain localized accidental complexity and redundant parameter plumbing:

1. **`src/cli/workflow/parallel.rs:377-824`**: `launch_parallel_runs_with_stdout_status` spans 448 lines (brace depth 8) and copy-pastes the started-worker abort/join teardown loop verbatim at `L518-530` (signal interruption) and `L555-568` (`io::pipe()` failure), differing only in signal (`sig` vs `libc::SIGTERM`).
2. **`src/cli/workflow/cleanup.rs`**:
   - `pub fn run_cleanup` (`L1445`) takes an unused `_sig_env: &SignatureEnv` parameter (9 callers across `src/cli/mod.rs` and `tests/`).
   - `clean_merged_worktree` / `clean_merged_worktree_with_hook` (`L943`, `L971`) and `run_apply_branch_pass` / `run_apply_branch_pass_with_hooks` (`L1204`, `L1232`) redundantly pass `opened`, `env`, and `apply` positionally alongside `pass: &mut CleanupPass<'_>`, which already stores those exact fields (`L659`).

### Desired behavior

- **`src/cli/workflow/parallel.rs`**:
  - Extract the duplicated startup teardown loop into a shared private helper `abort_started_outcomes(spawn_outcomes, sig, opts.terminate_grace)`.
  - Decompose `launch_parallel_runs_with_stdout_status` in place into private phase helpers (`spawn_parallel_workers`, `wait_for_parallel_workers`, `render_parallel_summary`).
  - Preserve exact status-writer finalization differences (`status_writer.finish(out, false, true)` on signal interruption at Site A vs `status_writer.finish(out, false, false)` on pipe error at Site B), preserve `drop(done_writer)` (`L628`) before waiting on `done_read_fd`, and ensure all `monitor_handles` are joined before `inspect_final_parallel_tasks` or returning `Interrupted`.
- **`src/cli/workflow/cleanup.rs` (and its callers)**:
  - Remove the unused `_sig_env: &SignatureEnv` parameter from `run_cleanup` and update its callers across `src/cli/` and `tests/`.
  - Remove the redundant `opened`, `env`, and `apply` parameters from `clean_merged_worktree*` and `run_apply_branch_pass*` (or make them methods on `CleanupPass`), reading those fields from `pass` instead, and drop any `#[allow(clippy::too_many_arguments)]` attributes that are no longer needed. Verify any unit tests calling those helpers construct `CleanupPass` with the matching `apply` flag.
  - Do **not** perform a blanket sweep of unrelated `#[allow(clippy::too_many_arguments)]` attributes elsewhere in the crate (e.g., leave explicit public test seams like `watch_status_with_clock`, `tail_session_file`, `find_checkout`, and `finish_worktree_setup` unchanged).

### Invariants

- Pure refactoring: zero behavioral, signal-handling, stdout/stderr formatting, or error-message changes.

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
