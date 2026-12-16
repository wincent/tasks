# TASKS-595: Decompose launch_pi_with_detached and unify launch options across launch.rs and detached.rs

Status: merged

## Description

### Problem

`launch_pi_with_detached` (`src/cli/workflow/launch.rs:372-1168`) is a 797-line monolithic function with 19 positional parameters, paired with an 18-parameter pass-through wrapper `launch_pi_with_status` (`L297`), 23 repetitive 9-10-argument calls to `record_launch_blocked` / `record_launch_blocked_with_code`, and parallel parameter-drilling in `src/cli/workflow/detached.rs` (`run_detached_command` at `L163`, `start_detached_worker_with_exe` at `L320`, `launch_detached_background` at `L540`). In addition, `start_detached_worker_with_exe` (`src/cli/workflow/detached.rs:387-482`) duplicates its readiness-pipe `read()` + `MAX_READY_BYTES` + newline-check + cleanup logic across its `signals.is_some()` and `signals.is_none()` branches.

### Sequencing note

Open task **TASKS-549** ("Retry transient Pi provider failures without restarting the task") modifies `PiJsonProgress` and the non-interactive Pi execution loop in `src/cli/workflow/launch.rs`. Run this refactoring strictly **before or after** TASKS-549, never in parallel with it, to avoid heavy merge conflicts.

### Desired behavior

- **Shared borrowed launch options**: Introduce concrete borrowed option/request structs (analogous to `ParallelRunOptions`, e.g., `LaunchOptions<'a>` / `IoPresentation<'a>`) shared between `src/cli/workflow/launch.rs` and `src/cli/workflow/detached.rs` so `launch_pi_with_status`, `launch_pi_with_detached`, `run_detached_command`, `start_detached_worker_with_exe`, and `launch_detached_background` stop passing 12-19 positional arguments.
- **In-place decomposition of `launch_pi_with_detached`**:
  - Introduce a small private context/recorder helper in `launch.rs` owning the common blocked-recording parameters (`record_blocked(code, reason)`) and `detached.log_file` vs `err` selection, eliminating the ~220 lines of 9-10-argument `record_launch_blocked*` boilerplate.
  - Extract cohesive private phase helpers in `launch.rs` (e.g., `prepare_launch_checkout`, `run_interactive_pi`, `run_non_interactive_pi`, `finalize_launch_outcome`) while keeping lock ownership explicit and auditable at the coordinator level.
- **Readiness-pipe helper in `src/cli/workflow/detached.rs:387-482`**:
  - Extract the duplicated readiness-pipe chunk reading, `MAX_READY_BYTES` cap, newline check, and failure cleanup into a small private helper while keeping the nonblocking `poll_readable` wait (`signals.is_some()`) distinct from the blocking `read()` path (`signals.is_none()`).

### Invariants

- **Metadata lock drop scope**: Preserve `_meta_lock` dropping *before* `find_executable_in_path("pi")`, worktree creation, or `post-checkout` hooks execute.
- **Lock-release & orphan-descendant semantics**: Preserve exact `TaskLockGuard.release_on_drop` and `run_lock.release()` vs `drop(run_lock)` semantics across `SpawnError`, `Exited`/`Signaled`, and `Interrupted`/`GroupStillRunning`/`WaitError` so orphaned descendants keep loaned locks rather than releasing them prematurely.
- **Pre-`run_lock` vs post-`run_lock` blocked recording**: Preserve the exact distinction where `post-checkout` failure (`L550`) creates a fresh `blocked_session` before `run_lock` exists, whereas later failures (`L600`, `L679`) explicitly `drop(run_lock)` before calling `record_launch_blocked`.
- Pure refactoring: zero behavioral, session-pointer, detached-readiness protocol, or error-message changes.

### Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`, paying particular attention to `tests/integration/launch_lifecycle.rs`, `tests/integration/pi_launcher_workflows.rs`, `tests/integration/detached_ready_fd.rs`, and `tests/integration/parallel.rs`.
