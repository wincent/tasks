# TASKS-501: Harden store bootstrap: FD-anchor and fsync ensure_tasks_excluded, fix open config skew, and preflight init obstructions

Status: active

## Description

Split from `TASKS-490` (Finding 4, `src/store/bootstrap.rs` portion) and `TASKS-491` (Findings 3, 6, and 7; Finding 6 deduplicated with `TASKS-490` Finding 4 on `ensure_tasks_excluded`).

## Problem

Four defects live in `src/store/bootstrap.rs`:
1. **Parent-directory symlink TOCTOU + missing directory fsync in `ensure_tasks_excluded` (`src/store/bootstrap.rs:527-585`)**: `ensure_tasks_excluded` checks `fs::symlink_metadata(&info_dir)` before path-based reads/appends on `info/exclude` (violating `docs/adrs/0008-security-trust-boundaries.md`), and never calls `state::sync_directory(&info_dir)` after creating `exclude` or `state::sync_directory(common_dir)` after creating `info_dir` (violating `docs/adrs/0010-crash-safety-and-batched-durability.md`).
2. **Stale `.tasks.yml` config paired with newer `HEAD` in `TaskStore::open` (`src/store/bootstrap.rs:61-91`)**: `TaskStore::open` loads `(config, mut head_id)` from `refs/heads/tasks` at line 61, then when `tasks/` is checked out overwrites `head_id = wt_head_id` at line 91 without reloading `.tasks.yml`. A concurrent commit advancing `refs/heads/tasks` and updating `.tasks.yml` leaves `TaskStore` with stale `config` paired with the new `head_id`.
3. **Symlink-following `.exists()` obstruction check in `TaskStore::init` (`src/store/bootstrap.rs:274`)**: `if checkout_worktree && !worktree_path.exists()` runs after committing `refs/heads/tasks`. Because `.exists()` follows symlinks, a dangling symlink passes and fails mid-checkout after `refs/heads/tasks` is already created, while an existing regular file, live symlink, or unregistered directory silently returns `Ok` with `checked_out: false` even though `TaskStore::open` will subsequently reject it.

## Fix Approach

- In `ensure_tasks_excluded` (`src/store/bootstrap.rs:527-585`), track whether `info_dir` was created (syncing `common_dir` when newly created), open `info_dir` once via `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`, perform bounded non-blocking read and `O_NOFOLLOW` append on `exclude` relative to that `info_dir` FD (via `src/sys/fs.rs` / `src/safe_fs.rs`), call `file.sync_all()`, and fsync the `info_dir` FD.
- In `TaskStore::open` (`src/store/bootstrap.rs:91`), when `wt_head_id != head_id`, reload `config` from `wt_head_id` via `read_config_at(opened, wt_head_id)?` (failing closed if `.tasks.yml` is missing at `wt_head_id`).
- In `TaskStore::init` (`src/store/bootstrap.rs:274`), when `checkout_worktree` is true, preflight `fs::symlink_metadata(&worktree_path)` and `ensure_tasks_not_checked_out_elsewhere` before creating `refs/heads/tasks` (or delegate the post-commit checkout to `Self::ensure_checkout_locked` after preflighting).
- Add focused unit tests in `src/store/bootstrap.rs` covering `ensure_tasks_excluded` symlink rejection, `TaskStore::open` config reload on `wt_head_id != head_id`, and `TaskStore::init` dangling-symlink/file obstruction handling.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
