# TASKS-358: Audit findings: performance improvements

Status: closed

## Description

Read-only performance audit of the entire codebase at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`, applying the strict cost-benefit bar from `docs/adrs/0013-rust-and-gitoxide-port.md`, `docs/adrs/0014-unsafe-rust-posture.md`, and `docs/adrs/0005-minimize-dependency-footprint.md`.

## Verdict

Found 4 genuine latency/scaling cliffs (2 high-impact, 2 medium-impact) verified with benchmarks against `target/release/tasks`, plus 2 pure negative-complexity simplifications that delete redundant work without adding complexity.

## Verification Performed

- Inspected the full production `src/` tree (24 files) and `build.rs`, plus `tests/hardening_regressions.rs` and `tests/adversarial_chunk2.rs`.
- Ran read-only latency and scaling benchmarks against `target/release/tasks` in isolated temporary repositories and the current repository.

## Findings

### High Impact

1. **Sequential `open` + `fstat` + `close` on every tracked file in `status_and_index_audit`** (`src/inspect.rs:805-841`)
   - **Callers**: `src/cli/workflow.rs:1330` (`require_clean_worktree`), `src/cli/workflow.rs:1368` (`destination_changes`), `src/inspect.rs:1218` (`remove_worktree_with_cwd`), `src/cli/mod.rs:596` (`print_task_listing`), `src/store/mod.rs:1507` (`require_clean`), `src/store/mod.rs:2361` (`commit_spec_locked`).
   - **Rationale**: Before invoking `gix::Repository::status`, `status_and_index_audit` iterates over every tracked regular file in the index matching `literal_paths` (all tracked files when `literal_paths` is `None`) and calls `open_regular_file(&full, true)` (`open(O_RDONLY | O_NOFOLLOW | O_NONBLOCK)` + `fstat` + `close`) to detect `STATUS_WT_UNREADABLE`. On a 10,000-file repository on macOS APFS, 10,000 `open` + `fstat` + `close` calls take ~1.42 s vs 22 ms for 10,000 `lstat` calls (63x slower). Because `tasks merge` invokes `status_and_index_audit(..., None)` up to 5 times (`unchanged_source` twice, `destination_changes` twice, and `auto_remove_merged_checkout` -> `remove_worktree_with_cwd` once), a 1-file fast-forward `tasks merge` on a 10,000-file repo measured 12.9 s (7.8 s when the destination branch is not checked out), `tasks cleanup` preview measured 1.6-3.1 s per worktree (vs 30 ms for `git status --porcelain`), and `tasks cleanup --apply` measured 6.6 s per worktree.
   - **Recommended fix**: Cache `euid = crate::sys::geteuid()` once before the loop and inspect each in-scope tracked file with `fs::symlink_metadata(&full)` (`lstat`) first. Skip `NotFound` and non-regular files, and only call `open_regular_file(&full, true)` when `meta.uid() != euid`, `(meta.mode() & 0o400) == 0`, or the file's `lstat` metadata (`mtime`, `ctime`, `size`, `ino`) differs from `entry.stat`. This preserves fail-closed `STATUS_WT_UNREADABLE` detection for `chmod 000` (even under `core.trustctime=false`), foreign-owned files, ACL modifications (which update `ctime`), and modified files, while avoiding `open`/`close` on clean owner-readable tracked files with zero `unsafe` code and no new dependencies.

2. **Quadratic O(N * M) directory, ODB tree, and index preflight scans in bulk `tasks archive` and `tasks unarchive`** (`src/store/mod.rs:2088-2115`, `2208-2212`, `2338-2353`, `2564-2610` `plan_archive`, `2614-2681` `archive_planned_tasks`, `2684-2720` `move_tasks`, `3012-3043` `find_index_obstruction`, `3045-3065` `check_index_ticket_duplicates`)
   - **Rationale**: Archiving or unarchiving N tasks in a store with M entries runs multiple nested O(N * M) passes: (1) `plan_archive`, `archive_planned_tasks`, `move_tasks`, and `commit_spec_locked` each call `self.read(number)` inside a per-ticket loop, and each `self.read(number)` runs `fs::read_dir` over root and the archive bucket plus `tree_ticket_entries` over both committed trees; (2) `plan_archive`, `archive_planned_tasks`, and `commit_spec_locked` Steps 3-4 call `lookup_entry_in_tree` per ticket, re-reading and linearly scanning the committed root and bucket trees from the ODB N times; (3) `commit_spec_locked` calls `find_index_obstruction` for every upsert and `check_index_ticket_duplicates` (which calls `parse_ticket_base` on every entry) for every move, each linearly scanning all M entries in `index.entries()`. Measured on synthetic repos: `tasks archive -q 'status:done'` preview scales quadratically from 67 ms (N=200) to 344 ms (N=600) to 1,175 ms (N=1,200), and `tasks archive 1..N` scales quadratically from 189 ms (N=200) to 906 ms (N=600) to 2,981 ms (N=1,200) (>4.2 s combined for interactive `archive -q` at N=1,200).
   - **Recommended fix**: Keep all indexing local to `src/store/mod.rs` with no cross-module state plumbing. In `commit_spec_locked`, decode each touched committed tree (root plus touched parent/bucket subtrees) once into a local map for Steps 3-4, and perform a single O(M) pass over `index.entries()` to build local path/prefix sets and a `HashMap<usize, Vec<&str>>` of ticket paths for obstruction and duplicate-ticket checks (or use sorted binary search on `index.entries()` for exact/child-prefix obstructions). In `plan_archive`, `archive_planned_tasks`, `move_tasks`, and `commit_spec_locked`'s move preflight, batch-read each touched root/bucket directory (disk and committed tree) once per operation when moving multiple tickets instead of calling `self.read(number)` N times.

### Medium Impact

3. **Linear O(N * M) `matches_literal_paths` scan in `status_and_index_audit` when passed N literal paths** (`src/inspect.rs:699-705`, `824`, `870-879`, `998`)
   - **Callers**: `src/cli/mod.rs:583-597` (`print_task_listing` for `tasks list` and `tasks search`), `src/store/mod.rs:2355-2361` (`commit_spec_locked` for bulk `tasks archive` / `unarchive`).
   - **Rationale**: `matches_literal_paths` linearly scans the entire `literal_paths` slice for every entry in `index.entries()` (line 824) and every entry in `by_path` (line 998), producing O(N * M) string comparisons whenever `tasks list` displays N tasks or `tasks archive` moves N tasks. Passing N individual `:(literal)<path>` patterns into `platform.into_iter(patterns)` (lines 870-879) also incurs O(N * M) linear pathspec matching inside `gix-pathspec`. Measured delta between `tasks list all` (text) and `tasks list all --json` (which skips `status_and_index_audit`): 11 ms (N=200) -> 33 ms (N=600) -> 71 ms (N=1,200) -> 279 ms (N=2,000), compounded by Finding 1.
   - **Recommended fix**: Build a local `HashSet<&str>` from `literal_paths` inside `status_and_index_audit` and check exact membership plus `'/'`-delimited ancestor prefixes in O(path depth) rather than scanning `literal_paths` linearly. When `literal_paths` is non-empty and all entries are exact paths, look up tracked entries via `index.entry_by_path` (or check the `HashSet` once per entry when directory prefixes are present). Preserve the scoped unreadable-directory boundary (`tests/hardening_regressions.rs:1373`): do not collapse root-level file pathspecs to `""` (which would cause `gix-status` to walk unrelated unreadable sibling directories).

4. **Quadratic O(R * M) linear tree scan in `history_records` during `TaskHistory::last_updates` fallback commits** (`src/history.rs:409-470`, called by `src/store/history.rs:424` `TaskHistory::fallback_parent_batch`)
   - **Rationale**: Whenever `TaskHistory::last_updates` (used by `updated:` queries in `tasks list`, `tasks search`, and `tasks archive -q`) crosses a commit with more than `HISTORY_DELTA_LIMIT` (128) tree changes (for example, any bulk archive commit of >=64 tickets, such as commits `4aec940` and `ee32890` in this repository's `refs/heads/tasks` history), it falls back to `history_records` for all R unresolved tickets. `history_records` decodes `root_entries` and `bucket_entries` once, then calls `scan_entries` to linearly scan all M entries for each of the R requests, taking O(R * M) time per fallback commit. Measured across 10 fallback commits: `tasks list all --json -q 'updated:<2099-01-01'` scales quadratically from 32 ms (N=500) to 64 ms (N=1,000) to 318 ms (N=2,000).
   - **Recommended fix**: `decode_tree_entries` yields entries in Git tree sort order, and `validate_history_prefix` forbids `'/'` in `prefix`, so all entries (both files and directories) whose name starts with `prefix` occupy a strictly contiguous range in Git tree sort order. Replace the full linear scan in `scan_entries` with `entries.partition_point` (comparing each entry's Git tree sort key against `prefix`) followed by scanning only the contiguous matching prefix range. This reduces `history_records` from O(R * M) to O(M + R log M) in ~15 lines of safe Rust with zero extra allocations.

### Low Impact (Pure Simplifications)

5. **Duplicate prospective filter validation in `TaskStore::commit_spec_locked`** (`src/store/mod.rs:2127-2148`, `2369-2386`)
   - **Rationale**: When `!self.checked_out && !spec.bootstrap_checkout`, Step 5 calls `prospective_worktree_config`, `index_from_tree(&base_tree)`, and `validate_mutation_filters` and discards the returned `cleaned` blobs (`let _ = ...`), and then Step 6's `else` branch immediately executes the exact same three calls a second time with no intervening state change.
   - **Recommended fix**: Keep the `cleaned` blobs returned by Step 5 when `!spec.bootstrap_checkout` and remove the duplicate `else` branch in Step 6, deleting ~18 lines of duplicated code and eliminating a redundant `index_from_tree` and filter pass on prospective commits.

6. **Redundant `TaskStore::open` on `run_watch_engine` startup** (`src/cli/workflow.rs:4376-4413`)
   - **Rationale**: `run_watch_engine` opens `initial_store = TaskStore::open(&initial_opened, env)?` at line 4376 only to read `prefix`, drops it, and immediately calls `TaskStore::open(&opened, env)` again on the first loop iteration (line 4405) before any wait.
   - **Recommended fix**: Reuse `initial_store` directly on the first iteration of the loop and remove the duplicate `TaskStore::open` call (~10 lines deleted), avoiding redundant worktree listing, `open_fail_closed` on `tasks/`, and history-independence verification on startup.

## Inspected Hot Paths Sound or Below the Bar

- `TaskHistory::last_updates` delta walk (`src/store/history.rs`): Uses zero-copy `TreeRefIter` via `tree_changes`; measured 63 ms packed / 365-415 ms loose on this repo's 1,099-commit `refs/heads/tasks` branch (faster than `git log --raw` at 453 ms on the same loose ODB).
- `TaskStore::next_task_number_at` and `history_paths_unsorted` (`src/store/mod.rs:1240`, `src/history.rs:229`): Deduplicates commits, root trees, and subtrees; measured 71.6 ms on 2,000 commits during `tasks create`.
- `TaskStore::committed_topics_at` and `scan_topic_blobs` (`src/store/mod.rs:1596`, `src/history.rs:536`), `QueryExpr` (`src/query.rs`), YAML parsers (`src/config.rs`, `src/store/task.rs`), `tail` (`src/tail.rs`), `terminal` (`src/terminal.rs`), `state::LockProbeCache` / `DurableBatch` (`src/state.rs`), `merge_would_keep_tree` (`src/transactions.rs`), and `merge_clean_into_index` (`src/sparse_merge.rs`): All linear or bounded with no scaling cliffs.
- `check_readable_directories` and `check_no_nested_git_repos` (`src/inspect.rs`): Intentional ADR-0008 fail-closed safety walks; not flagged.

## Closed (2026-12-08T08:15:34Z)

Split all 6 verified findings from this performance audit into focused implementation tasks:

- `TASKS-377`: Remove dead duplicate hook and cleanup functions, unused shims, and redundant startup open in src/cli/workflow.rs (Finding #6: negative-complexity `run_watch_engine` startup simplification, grouped with `src/cli/workflow.rs` dead-code removal)
- `TASKS-379`: Eliminate per-file open/close cliff and O(N*M) literal pathspec scan in status_and_index_audit (Findings #1 and #3)
- `TASKS-380`: Eliminate O(N*M) bulk archive/unarchive preflight scans and duplicate prospective filter pass in TaskStore (Findings #2 and #5)
- `TASKS-381`: Use binary search in history_records to eliminate O(R*M) fallback tree scans (Finding #4)

Rejected or deferred: none of the 6 reported findings were rejected (all 6 are either genuine scaling/latency cliffs fixable with local safe Rust or negative-complexity deletions; lower-value caching/micro-optimization ideas such as a `TaskHistory::last_updates` raw-tree cache were already filtered out during the audit under ADR-0013 and ADR-0014).
