# TASKS-453: Audit findings: performance improvements

Status: closed

## Description

Audited `HEAD` commit: `55e1ca0953b0b2fa67491daac9321424a455da28` (read-only audit across all production modules in `src/` and relevant tests in `tests/`, aligned with `docs/adrs/0005-minimize-dependency-footprint.md`, `docs/adrs/0006-periodic-technical-debt-sweeps.md`, `docs/adrs/0008-security-trust-boundaries.md`, `docs/adrs/0009-task-destinations-and-merge-concurrency.md`, `docs/adrs/0010-crash-safety-and-batched-durability.md`, `docs/adrs/0013-rust-and-gitoxide-port.md`, and `docs/adrs/0014-unsafe-rust-posture.md`).

All latency figures below were measured with the existing release binary (`./target/release/tasks`) against the current repository (454 tasks, 1,382 commits on `refs/heads/tasks`) and disposable synthetic repositories in `/tmp`.

## High Impact

### 1. `O(N * M)` / `O(N^2)` pathspec matching in `status_and_index_audit`

- **Locations**: `src/inspect.rs:1042` (`status_and_index_audit`), called with `O(N)` path lists from `src/store/topics.rs:195` (`TaskStore::working_topics`), `src/cli/mod.rs:697` (`print_task_listing`), and `src/store/commit.rs:434` (`TaskStore::commit_spec_locked`).
- **Criteria**: (a) genuine `O(N^2)` asymptotic scaling cliff and (b) human-noticeable measured latency bottleneck.
- **Rationale**: Commit `d4637a6` replaced `src/inspect.rs`'s own linear `matches_literal_paths` scan with a `HashSet`-backed `LiteralPathMatcher`, but `status_and_index_audit` (`src/inspect.rs:1042-1051`) still passes every path in `literal_paths` as an individual `:(literal)<p>` pattern into `gix::Repository::status().into_iter(patterns)`. Verified directly in `gix-pathspec-0.23.0/src/search/matching.rs:46`, `Search::pattern_matching_relative_path` linearly scans `self.patterns.iter_mut().find_map(...)` across all `M` patterns for every tree-index, index-worktree, and dirwalk entry (`O((N + D) * M)`). Three user-facing paths pass `M = O(N)` individual file paths:
  1. `print_task_listing` (`src/cli/mod.rs:697`) passes every listed task path (`tasks list all --include-archived`, `tasks list`, `tasks search`). Measuring `tasks list all --include-archived` minus `--json` (identical work without `status_and_index_audit`) shows clear quadratic CPU growth: `+5.2 ms` user CPU at `N = 500`, `+14.8 ms` at `N = 1,000`, `+49.6 ms` at `N = 2,000`, and `+168.2 ms` user CPU (`+1,007 ms` wall: `703 ms` -> `1,710 ms`) at `N = 4,000`.
  2. `TaskStore::working_topics` (`src/store/topics.rs:173-195`) passes `"archive"` plus every unarchived root ticket filename (`T + 1` pathspecs). During `tasks cleanup --apply`, this is invoked once per candidate branch, compounding to `O(B * T^2)`.
  3. `TaskStore::commit_spec_locked` (`src/store/commit.rs:429-435`) passes all upserts and deletes (`2K` pathspecs) during bulk `tasks archive` / `unarchive`.
- **Recommended fix**: Keep the fix self-contained inside `src/inspect.rs` (no new dependencies, no `unsafe`, preserving ADR-0008 scoped unreadable-directory and unreadable-file boundaries verified by `tests/integration/inspect.rs:160`). When `literal_paths` is large (for example `paths.len() > 16`), avoid feeding `M` individual file patterns into `gix-pathspec`:
  - Run `opened.repo.tree_index_status(...)` with empty pathspecs (pure in-memory ODB diff, filtered in `O(1)` by `LiteralPathMatcher`).
  - For index-worktree status (`into_index_worktree_iter`), mark out-of-scope entries in the in-memory `gix::index::State` with `Flags::ASSUME_VALID` so `gix-status` skips them in `O(1)` without opening or hashing out-of-scope files (preventing an out-of-scope `chmod 000` tracked file from failing scoped status), and scope `dirwalk` to the unique parent directories of `literal_paths` using non-recursive `:(glob)*` / `:(glob)<dir>/*` (which uses `PathAwareGlob` / `NO_MATCH_SLASH_LITERAL`, so it never descends into unrelated subdirectories like `storage/` or `unrelated/locked/`) plus `:(literal)<dir>` only for paths in `literal_paths` that are themselves directories.
  - Apply `matcher.matches` before calling `open_regular_file(&full, true)` on `IwItem::DirectoryContents` (`src/inspect.rs:1126`) so out-of-scope untracked files in a shared directory are never opened.

### 2. Per-candidate redundant `open_fail_closed(tasks/)` opens and duplicated worktree scans in `tasks cleanup`

- **Locations**: `src/cli/workflow/cleanup.rs:297` (`cleanup_destination_with_store`), `src/cli/workflow/cleanup.rs:605` (`CleanupPass::select_destination`), `src/cli/workflow/cleanup.rs:688` (`CleanupPass::require_unrecorded_destination_apply`), `src/cli/workflow/cleanup.rs:730-859` (`clean_merged_worktree`), `src/cli/workflow/cleanup.rs:861` (`clean_merged_branch`), and `src/store/bootstrap.rs:292` (`TaskStore::current_head_id`).
- **Criteria**: (b) human-noticeable measured latency bottleneck and (c) deletion of redundant work within single-candidate operations.
- **Rationale**: Measuring `tasks cleanup --apply` with `B = 50` merged task branches and `W = 5` linked worktrees takes `2.82 s` wall (`315 ms` user, `2.28 s` sys) with `T = 200` active tasks, `4.47 s` with `W = 15` worktrees, and **`12.38 s` wall** (`1.64 s` user, `7.24 s` sys) with `T = 1,000` active tasks. Even read-only `tasks cleanup` preview takes `1.06 s` at `B = 50, T = 1,000`. Even respecting ADR-0009's rule against caching destination tips or worktree lists across candidates in `--apply`, each individual candidate performs heavy redundant work:
  1. **6-7 full `open_fail_closed(tasks/)` opens per branch in `--apply` (3 per branch in preview)**: `TaskStore::current_head_id` (`src/store/bootstrap.rs:292-310`) runs a full `open_fail_closed(&self.worktree_path, ...)` (re-parsing system/global/local/worktree Git configs, includes, and ownership checks) just to read `tasks/`'s `HEAD`. `cleanup_destination_with_store` calls `current_head_id()` twice and `require_clean(&[&rel])` (a third `open_fail_closed(tasks/)` + `status_and_index_audit`) right after `TaskStore::open` already opened and validated `tasks/`. Then `require_unrecorded_destination_apply` calls `TaskStore::open` (#4), `current_head_id()` (#5), and `working_topics()` (#6, which opens `tasks/` again and triggers Finding 1's `O(T^2)` pathspec scan).
  2. **Double full-worktree status and recursive directory walk per removed worktree in `--apply`**: `clean_merged_worktree` (`src/cli/workflow/cleanup.rs:781-811`) opens `wt_open`, runs `require_clean_worktree(&wt_open)` (full `status_and_index_audit`), scans `list_worktrees(opened)` for nested worktrees, and runs `check_no_nested_git_repos(&target)` (which recursively walks every directory in the worktree, including ignored `target/` or `node_modules/` trees). In `--apply` mode, lines 849-858 then call `remove_worktree_with_cwd` (`src/inspect.rs:1329-1445`), which immediately repeats `open_fail_closed`, `status_and_index_audit`, the nested-worktree scan, and `check_no_nested_git_repos` a second time under lock. For a single clean worktree with 3,000 ignored files in `target/`, `tasks cleanup --apply` already spends `404 ms` on this single worktree; on real Rust `target/` or JS `node_modules/` directories (tens of thousands of files), walking the entire tree twice adds seconds per worktree.
- **Recommended fix**: Keep ADR-0009's fresh per-candidate verification intact (do not cache destination tips or checkout lists across candidates in `--apply`):
  1. Reuse a single freshly-opened `tasks/` `OpenedRepository` within each candidate's `cleanup_destination_with_store` and `require_unrecorded_destination_apply` validation (calling `read_head(&wt)` directly on that handle instead of invoking `open_fail_closed` 6-7 times per candidate), and in `TaskStore::current_head_id` verify `<tasks_admin>/HEAD` + `reference_exact` without re-parsing all Git configs when only checking whether `tasks` moved. Combined with Finding 1 (fixing `working_topics`), this eliminates the `O(B * T^2)` blowup and removes ~5 redundant repository opens per branch.
  2. In `clean_merged_worktree`, run the pre-lock `require_clean_worktree`, nested-worktree scan, and `check_no_nested_git_repos` only in preview mode (`!apply`), relying on `remove_worktree_with_cwd`'s identical locked checks in `--apply` mode (preserving the `"worktree is dirty"` phrasing expected by `tests/integration/cleanup.rs:1029` and keeping `require_clean_worktree`'s fail-fast behavior only if needed, or unifying the dirty-worktree diagnostic).

## Medium Impact

### 3. `O(total history * active tasks)` tree walk and throwaway allocations on every `tasks create` / `tasks go`

- **Locations**: `src/store/crud.rs:39, 148` (`TaskStore::next_task_number_at`), `src/history.rs:229, 313` (`history_paths_unsorted`, `collect_tree_paths`).
- **Criteria**: (a) genuine `O(total repo/history)` asymptotic scaling cliff and (b) growing latency bottleneck on long-lived repositories.
- **Rationale**: Every `tasks create` and `tasks go` calls `next_task_number_at`, which invokes `history_paths_unsorted(self.opened, &tips, "", 2)` to walk the entire commit DAG reachable from `refs/heads/tasks` and `refs/remotes/*/tasks` from scratch. Because every task commit produces a distinct root tree OID, `seen_roots` never hits across linear history, and `collect_tree_paths` (`src/history.rs:313-348`) decodes every entry of every historical root tree (`O(C * T)` where `C` = total metadata commits and `T` = active tasks in root) while allocating a fresh `String` per entry before inserting into `out: HashSet<String>`. Release measurements confirm linear `O(C * T)` growth:
  - `C = 500, T = 100`: `43.4 ms` wall (`16.6 ms` user)
  - `C = 1,000, T = 200`: `81.1 ms` wall (`52.5 ms` user)
  - `C = 2,000, T = 400`: `171.3 ms` wall (`141.8 ms` user)
  - `C = 4,000, T = 400`: `342.0 ms` wall (`305.3 ms` user)
  At `C = 10,000` commits and `T = 500` active tasks, `tasks create` crosses 1 second of pure CPU on every invocation.
- **Recommended fix**:
  1. In `src/history.rs:collect_tree_paths`, check `out.contains(...)` before allocating a new `String` (checking `std::str::from_utf8(entry.filename.as_bytes())` directly when `prefix.is_empty()`, or reusing a single scratch `String` buffer when `prefix` is non-empty), eliminating `O(C * T)` throwaway heap allocations on uncached walks.
  2. In `src/store/crud.rs:next_task_number_at`, persist a small, best-effort tip-keyed high-water witness under `<common_dir>/tasks/` (following the exact same pattern and fail-closed `validate_existing_state_dir` / `read_bounded_regular_file` / `atomic_write` discipline already used by `verify_history_independence` in `src/store/bootstrap.rs:479-536`). Record `(commit_oid -> max_historical_number_reachable_from(commit_oid))` for recently scanned tips, seed `max_num` from any witnessed commit encountered during the BFS, and stop traversing parents of already-witnessed commits. This preserves 100% exactness across `git fetch`, branch rewrites, merges, prefix changes, and missing/corrupt witness files while reducing steady-state `tasks create` from `O(total history * T)` to `O(new commits * T)`.

## Low Impact (Pure Simplification)

### 4. `build_merge_commit` discards `merge_clean_into_index`'s returned `merged_tree_id` and runs `write_index_tree` twice

- **Locations**: `src/cli/workflow/merge.rs:483-518` (`build_merge_commit`), `src/cli/workflow/hooks.rs:103` (`run_hook_if_present_streaming`), `src/inspect.rs:1213` (`write_index_tree`).
- **Criteria**: (c) pure negative-complexity simplification deleting redundant full-repo work.
- **Rationale**: `merge_clean_into_index(int_open, source_tip)` (`src/sparse_merge.rs:193-432`) already computes, persists, and returns `Ok(merged_tree_id)`. `build_merge_commit` (`src/cli/workflow/merge.rs:483-491`) discards that return value and immediately calls `write_index_tree(int_open)?`, which re-validates and re-opens `.git/index`, inserts every tracked path in the repository into `empty_tree().edit()`, and re-writes every tree object in the repository. It then runs `pre-merge-commit`, `prepare-commit-msg`, and `commit-msg` via `run_hook_if_present_streaming` and unconditionally calls `write_index_tree(int_open)?` a second time at line 518 even when none of those hooks exist (the common case).
- **Recommended fix**: Capture `let initial_tree = merge_clean_into_index(int_open, source_tip)...?;` and assign `merged_tree = Some(initial_tree);`, deleting the first `write_index_tree(int_open)?` call completely. Have `run_hook_if_present_streaming` return `Result<bool, String>` indicating whether a hook actually ran, and only invoke `write_index_tree(int_open)?` at line 518 when at least one hook executed (otherwise reuse `initial_tree`).

## Audited Areas Cleared (Not Reported)

- `tasks status` and `tasks status --watch` (`src/cli/workflow/status.rs`, `src/cli/workflow/watch.rs`): measured `9.6 ms` at 50 active tasks, `13.3 ms` at 200 active tasks, and `22.6 ms` at 500 active tasks; adding cross-tick repository/store caching would add invalidation complexity for modest gain.
- `TaskHistory::last_updates` (`src/store/history.rs`, `src/history.rs`): already uses a single backwards frontier walk with delta/commit/head-index caches and binary-search tree scans (`208 ms` across 1,382 commits and 454 tasks on this repo).
- `DurableBatch` / `write_worktree_file_durable` (`src/state.rs`, `src/store/commit.rs`): per-file `sync_all()` dominates bulk archive wall time (`5.98 s` for 1,000 files on APFS), which is an explicit ADR-0010 crash-safety trade-off rather than avoidable waste.
- `sparse_merge.rs` and `worktrees.rs`: prior sweeps (`8425f08`, `281906a`, `86c9757`) already resolved the duplicate preflight conversions, zeroed worktree index stats, and duplicate index maps; no remaining scaling cliffs clear the bar.

## Closed (2026-12-11T16:54:12Z)

Split approved findings into focused implementation tasks:

- `TASKS-463`: Re-verify candidate ticket cleanliness and destination under lock in tasks cleanup --apply (partially addresses Finding 2a by reusing the single locked `TaskStore` under `_metadata_lock` + `RefTransaction` rather than opening twice)
- `TASKS-473`: Reuse merge_clean_into_index tree OID and skip redundant write_index_tree when no hooks run (Finding 4)
- `TASKS-474`: Skip duplicated pre-lock worktree cleanliness and nested-repo walks in clean_merged_worktree during --apply (Finding 2b)

Rejected/deferred:

- Finding 1 (`O(N * M)` / `O(N^2)` pathspec matching in `src/inspect.rs::status_and_index_audit`): Deferred under ADR-0006/ADR-0013's cost-benefit bar. At realistic active-task counts (`N <= 500`, this repo has 454 total tasks and ~10 active), the overhead is `< 5 ms` on listing and `< 15 ms` even at `N = 1,000`; bypassing `gix-pathspec` with a bifurcated dual-path (`tree_index_status` + `Flags::ASSUME_VALID` + synthesized `:(glob)<dir>/*` patterns) inside security-critical `src/inspect.rs` (which already required follow-up hardening in `TASKS-391` after `TASKS-379`) introduces permanent maintenance and regression risk that outweighs real-world user benefit right now. Revisit only if active task counts grow into the thousands or upstream `gix-pathspec` does not index literal pathspecs.
- Finding 2a (bypassing `open_fail_closed` in `TaskStore::current_head_id` to shave per-candidate opens in `tasks cleanup`): Rejected because weakening `current_head_id`'s fail-closed `open_fail_closed` verification adds trust-boundary risk to save a few milliseconds on typical 1-5 branch cleanups.
- Finding 3 (`TaskStore::next_task_number_at` full-history walk / persistent witness cache under `<common_dir>/tasks/`): Deferred (same rationale as `TASKS-404`). Persisting a custom on-disk high-water witness cache introduces ongoing invalidation, corruption-handling, prefix-change, and overflow-error maintenance complexity for an infrequent, already-fast command (`tasks create` is < 50 ms on this 454-task / 1,382-commit repository, dwarfed by opening an editor or spawning `pi`). Revisit only if `tasks create` shows human-noticeable latency on multi-thousand-commit histories.
