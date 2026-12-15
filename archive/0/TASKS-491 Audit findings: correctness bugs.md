# TASKS-491: Audit findings: correctness bugs

Status: closed

## Description

- **Audited commit**: `a24f3875050a469e990deae3eb9207b385c4f8e5`
- **Standing invariants**: `docs/adrs/0009-task-destinations-and-merge-concurrency.md`, `docs/adrs/0010-crash-safety-and-batched-durability.md`, `docs/adrs/0005-minimize-dependency-footprint.md`
- **Overall posture**: Core ADR-0009 and ADR-0010 invariants hold (strict lock ordering `task_lock -> checkout_use_lock -> merge.lock -> metadata_lock -> sorted ref locks`, no workflow locks held across hooks, Phase 2 CAS pinning of pre-hook `refs/heads/tasks` with metadata fingerprint verification, uncached `cleanup --apply` resolution under ref locks, permanent `StateLock` inodes with post-flock `(dev, ino)` checks, `DurableBatch` sync ordering). Found 2 errors, 4 warnings, and 2 informational findings across `src/` (none in `build.rs` or `bin/`).

---

## Actionable Findings

### High (Error)

#### 1. `build_merge_commit` runs 3-way merge and pre-merge hooks with detached temporary worktree config instead of destination branch config
- **Location**: `src/cli/workflow/merge.rs:479-510` (`build_merge_commit`)
- **Rationale**: `build_merge_commit` opens the detached temporary integration worktree (`int_open = open_fail_closed(&int_dir, env, ...)`) and passes `int_open` directly to `merge_clean_into_index` (line 483) and `run_hook_if_present_streaming` for `pre-merge-commit`, `prepare-commit-msg`, and `commit-msg` (lines 492-510). Because `int_open` has a detached HEAD and a temporary worktree `git_dir`, any `[includeIf "onbranch:<dest>"]` or destination `config.worktree` settings for `core.hooksPath`, `core.attributesFile`, `merge.<name>.driver`, `merge.default`, `filter.*`, `core.autocrlf`, `core.eol`, or `core.safecrlf` are silently ignored during 3-way merge creation and pre-merge hooks—even though `publish_merge` already resolved `dest_records`, `post-merge` (line 1003) runs on `dest_open` and honors them, and `cleanup`'s `merge_would_keep_tree` (`src/transactions.rs:1335-1346`) explicitly replaces the config snapshot with branch-context records. Violates ADR-0009.
- **Recommended fix**: Replace `int_open.effective_records` with `dest_records.to_vec()` and update `int_open.repo`'s config snapshot via `build_gix_config_from_records(dest_records, env, ...)` immediately after opening `int_open` (while keeping `int_open.work_dir` as the working directory for relative `core.hooksPath` and hook execution).

#### 2. `create_tasks_commit` invokes commit signers in the caller's worktree rather than `common_dir` / `tasks/` context
- **Location**: `src/store/commit.rs:993` (`create_tasks_commit`)
- **Rationale**: `create_tasks_commit` evaluates signing policy from shared branch-context config (`evaluate_branch_config(opened, env, BRANCH)?`), but executes `sign_payload` with `dir = opened.work_dir.as_deref().unwrap_or(&opened.common_dir)` (the caller's checkout, such as `main` or a task worktree). When `tasks` is not checked out (prospective mode) or the command runs from an unrelated worktree, relative `gpg.program`, `gpg.ssh.program`, `user.signingKey`, and `gpg.ssh.defaultKeyCommand` paths resolve against the caller's worktree rather than `opened.common_dir` (or the `tasks/` worktree)—contradicting ADR-0009 and `publish_merge` (`src/cli/workflow/merge.rs:607`, tested by `tests/integration/merge_signing_and_sync.rs:588-595`).
- **Recommended fix**: Pass the signing working directory explicitly into `create_tasks_commit` (using `&opened.common_dir`, matching `evaluate_branch_config`'s `common_dir` context, or the verified `tasks/` worktree when checked out and `opened.common_dir` when prospective).

---

### Medium (Warning)

#### 3. `TaskStore::open` pairs stale `.tasks.yml` config with a newer `tasks/` worktree `HEAD` on concurrent advance
- **Location**: `src/store/bootstrap.rs:61-91` (`TaskStore::open`, line 91)
- **Rationale**: `TaskStore::open` loads `(config, mut head_id)` from `refs/heads/tasks` at line 61, then when `tasks/` is checked out reads `wt_head = read_head(&wt)?` and overwrites `head_id = wt_head_id` at line 91 without re-reading `.tasks.yml`. If a concurrent commit advances `refs/heads/tasks` and modifies `.tasks.yml` (such as `default_target_branch` or `task_branch_prefix`) between lines 61 and 80, the returned `TaskStore` pairs stale `config` from the old commit with `head_id` from the new commit (and `verify_history_independence` checks the new `head_id` against the old `default_target_branch`).
- **Recommended fix**: When `wt_head_id != head_id`, reload `config` from `wt_head_id` via `read_config_at(opened, wt_head_id)?` (failing closed if `.tasks.yml` is missing at `wt_head_id`).

#### 4. `preflight_external_merge_drivers` path-collision overwrite and `diff.renames` vs `merge.renames` mismatch
- **Location**: `src/sparse_merge.rs:514-623` (`preflight_external_merge_drivers`, `collect_tree_changes_with_renames`)
- **Rationale**: Two mismatches with `gix_merge::tree`: (1) `collect_tree_changes_with_renames` inserts additions, modifications, and rewrites into one `HashMap<BString, (BString, ObjectId)>` keyed by `location` or `source_location`, so if one side renames `a` -> `b` and adds a new file at `a` in the same diff, one entry overwrites the other and preflight can check the wrong path's `merge` attribute; (2) `repo.diff_tree_to_tree` honors `diff.renames`, whereas `gix_merge::tree` uses `mem_repo.tree_merge_options()` (`merge.renames`), so `diff.renames = false` with default `merge.renames = true` disables rename tracking in preflight while `gix_merge::tree` still performs rename merges.
- **Recommended fix**: Store base-path changes (modifications/rewrites) separately from additions (or store `Vec<(BString, ObjectId)>` per key) and configure `diff_tree_to_tree`'s rewrite tracker from `mem_repo.tree_merge_options()`.

#### 5. `add_attached_worktree` uses case-insensitive `find_reference` instead of `reference_exact`
- **Location**: `src/worktrees.rs:708` (`add_attached_worktree`)
- **Rationale**: `add_attached_worktree` resolves `branch` via `opened.repo.find_reference(branch)` instead of `crate::inspect::reference_exact(opened, branch)`. On case-insensitive filesystems (APFS/HFS+), if a differently cased loose ref exists (e.g., `refs/heads/Task/demo-1` when `branch` is `refs/heads/task/demo-1`), `find_reference` silently resolves the wrong-cased ref's commit and materializes its tree while writing `ref: refs/heads/task/demo-1` to the new worktree's `HEAD`.
- **Recommended fix**: Replace `opened.repo.find_reference(branch)` with `crate::inspect::reference_exact(opened, branch)` and require `target.id` (rejecting symbolic refs and casing mismatches consistently with the rest of the codebase).

#### 6. `ensure_tasks_excluded` omits parent-directory fsync after creating `info` / `info/exclude` (ADR-0010)
- **Location**: `src/store/bootstrap.rs:527-585` (`ensure_tasks_excluded`)
- **Rationale**: `ensure_tasks_excluded` creates `<common_dir>/info` (if absent) and creates/appends `<common_dir>/info/exclude` via `open_regular_append(&exclude, 0o644)` and calls `file.sync_all()` (line 580), but never calls `state::sync_directory(&info_dir)` after creating `exclude` (nor `state::sync_directory(common_dir)` when `info_dir` was newly created). On crash, the newly created directory entry can be lost despite `file.sync_all()`, leaving `/tasks/` unignored in the primary checkout.
- **Recommended fix**: Track whether `info_dir` and `exclude` were created (or unconditionally sync `info_dir` after `file.sync_all()`, plus `common_dir` when `fs::create_dir(&info_dir)` succeeded).

---

### Low (Info)

#### 7. `TaskStore::init` checks `!worktree_path.exists()` after committing `refs/heads/tasks` (follows symlinks / silent non-checkout)
- **Location**: `src/store/bootstrap.rs:274` (`TaskStore::init`)
- **Rationale**: `TaskStore::init` checks `if checkout_worktree && !worktree_path.exists()` after committing `refs/heads/tasks`. Because `.exists()` follows symlinks, a dangling symlink at `<parent>/tasks` passes the check and fails in `add_attached_worktree` after `refs/heads/tasks` has already been created; conversely, an existing regular file, live symlink, or unregistered directory causes `init(..., checkout_worktree: true)` to silently return `Ok` with `checked_out: false` even though `TaskStore::open` will subsequently reject that obstruction. (`TaskStore::init` is currently public library API called only by tests, not by `tasks init`, which calls `TaskStore::ensure_checkout`.)
- **Recommended fix**: Preflight `fs::symlink_metadata(&worktree_path)` and `ensure_tasks_not_checked_out_elsewhere` before creating `refs/heads/tasks` when `checkout_worktree` is true, or delegate the post-commit checkout to `Self::ensure_checkout_locked`.

#### 8. `clean_merged_worktree` uses non-blocking `try_exclusive` on `merge.lock` unlike all other `merge.lock` callers
- **Location**: `src/cli/workflow/cleanup.rs:828` (`clean_merged_worktree`)
- **Rationale**: `clean_merged_worktree` acquires `merge.lock` with non-blocking `StateLock::try_exclusive`, whereas all other `merge.lock` callers (`publish_merge`, `auto_remove_merged_checkout`, `resolve_or_create_destination`) and `clean_merged_worktree`'s own `metadata_lock` (line 830) use `StateLock::acquire_with_timeout(..., Duration::from_secs(30))`. When a concurrent parallel worker briefly holds `merge.lock` during Phase 2 publication, `tasks cleanup --apply` immediately skips the worktree with `task operation is already running` instead of waiting briefly for Phase 2 to finish. Per ADR-0009, `merge.lock` is hook-free and brief, and `auto_remove_merged_checkout` already waits up to 30s.
- **Recommended fix**: Switch line 828 to `StateLock::acquire_with_timeout(&state_dir.join("merge.lock"), Duration::from_secs(30))` (or map `LockError::Busy` to a clearer diagnostic if fail-fast is explicitly desired).

## Closed (2026-12-12T10:56:17Z)

Split approved findings into focused implementation tasks:

- `TASKS-499`: Apply destination branch config to build_merge_commit integration worktree and pre-merge hooks (Finding 1)
- `TASKS-500`: Run create_tasks_commit commit signers in common_dir or tasks worktree context (Finding 2)
- `TASKS-501`: Harden store bootstrap: FD-anchor and fsync ensure_tasks_excluded, fix open config skew, and preflight init obstructions (Findings 3, 6, and 7; Finding 6 deduplicated with `TASKS-490` Finding 4)
- `TASKS-504`: Fix preflight_external_merge_drivers rename-add collision and merge.renames alignment (Finding 4)
- `TASKS-505`: Use reference_exact in add_attached_worktree to prevent case-insensitive ref mismatches (Finding 5)

Rejected/deferred:

- Finding 8 (`clean_merged_worktree` non-blocking `try_exclusive` on `merge.lock`): rejected because failing fast on `merge.lock` without waiting 30s or running pre-lock worktree audits is intentional and explicitly tested in `src/cli/workflow/cleanup.rs:1346-1366`.
