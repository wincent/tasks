# TASKS-524: Audit findings: correctness bugs

Status: closed

## Description

Read-only correctness audit (non-performance, non-security bugs) across `src/`, `build.rs`, `bin/`, and `.github/workflows/` at `HEAD` `08cc973e3c9f20f30ba59afccfbea4fa6321a3d4`, checked against `docs/adrs/0009-task-destinations-and-merge-concurrency.md`, `docs/adrs/0010-crash-safety-and-batched-durability.md`, and `docs/adrs/0005-minimize-dependency-footprint.md`.

Found 6 verified correctness defects in `src/` (no defects found in `build.rs`, `bin/`, or `.github/workflows/`):

- High severity: 2
- Medium severity: 2
- Low severity: 2

## High Severity

### 1. Prospective `core.attributesFile` config is computed but not applied to `gix::Repository` before `attributes_only()`

- **Locations**: `src/worktrees.rs:637-654, 734-740` (`add_detached_worktree_inner`, `config_override: None` branch), `src/worktrees.rs:782-783, 845-851` (`add_attached_worktree`), `src/store/commit.rs:172-188` (`TaskStore::commit_spec_locked`, `!self.checked_out` branch), `src/store/artifacts.rs:153-169` (`TaskStore::store_artifacts`, `!self.checked_out` branch), and `src/store/crud.rs:250-278` (`TaskStore::require_clean`, `!self.checked_out` branch).
- **Rationale**: Each of these five paths evaluates `prospective_worktree_config(...)` to obtain the target worktree/branch's frozen configuration (including `[includeIf "onbranch:<branch>"]` and `[includeIf "gitdir:<common_dir>/worktrees/<name>"]`, isolated from the caller's worktree-private `config.worktree`), but then passes `&opened.repo` (which still holds the caller's `effective_records` snapshot) into `preflight_worktree_tree`, `materialize_worktree_with_frozen_config`, `validate_mutation_filters`, or `attributes_only`. Because `gix::Repository::attributes_only()` reads `core.attributesFile` from the `gix::Repository`'s own config snapshot (as already handled in `src/transactions.rs:1358-1368` and in `src/worktrees.rs:642-651` for `config_override: Some(_)`), caller `config.worktree` or caller-branch `onbranch:` `core.attributesFile` settings leak into newly created worktrees and prospective `tasks` mutations, while target-branch/target-gitdir `core.attributesFile` rules are silently ignored during preflight and checkout materialization. Existing tests (`tests/integration/worktrees.rs:567`) only exercise `core.autocrlf` and `[filter ...]` in prospective config, not `core.attributesFile`.
- **Recommended fix**: Clone `opened.repo` and call `crate::discovery::apply_effective_config(&mut eval_repo, &records, env)?` in all five places before invoking `preflight_worktree_tree`, `materialize_worktree_with_frozen_config`, `validate_mutation_filters`, or `attributes_only` (in `add_detached_worktree_inner`, apply `frozen_config` unconditionally for both `Some` and `None`). Add integration tests verifying `core.attributesFile` isolation from caller `config.worktree` and enforcement of target `[includeIf "onbranch:..."]` / `[includeIf "gitdir:..."]` attributes. (Note: overlaps with Dimension 2 Finding 1.)

### 2. Stale `TaskStore::checked_out == false` skips dirty-ticket checks during merge Phase 2 and skips worktree mirroring in `commit_changes`

- **Locations**: `src/cli/workflow/merge.rs:953-956` (`publish_merge`), `src/store/crud.rs:246-304` (`TaskStore::require_clean`), `src/store/commit.rs:172-205` (`TaskStore::commit_spec_locked`, `!self.checked_out && !spec.bootstrap_checkout`), and `src/store/crud.rs:350-382` (`TaskStore::commit_changes`).
- **Rationale**: `TaskStore` caches `checked_out: bool` when opened or refreshed, but two critical paths fail to detect when `<parent(common_dir)>/tasks/` is checked out concurrently after `TaskStore` was opened prospectively:
  - **Merge Phase 2 (ADR-0009 violation)**: In `merge_task_locked`, `store.confirm_merge_destination` (`src/cli/workflow/merge.rs:1291`) sets `store.checked_out`. If the store is prospective (`checked_out == false`) and a Phase 1 hook (`pre-merge-commit`, `prepare-commit-msg`, `commit-msg`) or concurrent process checks out `tasks/` and leaves uncommitted edits on `task_rel_path`, `refs/heads/tasks` does not advance, so Phase 2's `RefTransaction::prepare` succeeds. Line 954 then calls `store.require_clean(&[task_rel_path])`, which enters `if !self.checked_out` (`src/store/crud.rs:250`), never inspects `self.worktree_path`, and returns `Ok(())`. `publish_merge` publishes `dest_ref` despite dirty ticket edits in `tasks/`, and the subsequent `commit_status_for_topic` (which re-opens `TaskStore` and discovers the dirty checkout) fails after the merge is already published. (`tests/integration/merge_hooks.rs:875` only tests the already-checked-out case.)
  - **Worktree mirroring (`commit_changes`, ADR-0010)**: When `self.checked_out == false` and `spec.bootstrap_checkout == false`, `commit_spec_locked` (`src/store/commit.rs:172-205`) never checks whether `self.worktree_path` appeared on disk before acquiring `metadata_lock` (unlike `create_task` at `src/store/crud.rs:199-202`). It commits directly to `refs/heads/tasks` with `wt_opened = None`, skipping worktree cleanliness validation and step 8's file/index mirroring, leaving `tasks/` desynchronized from `refs/heads/tasks`.
- **Recommended fix**: In `TaskStore::require_clean`, when `!self.checked_out`, check `fs::symlink_metadata(&self.worktree_path)` (propagating non-`NotFound` errors); if `self.worktree_path` exists, validate via the checked-out path (or in `publish_merge` under `metadata_lock`, re-open a fresh `TaskStore::open(opened, env)?` matching `pinned_metadata_head` before calling `require_clean`). In `TaskStore::commit_spec_locked`, check `fs::symlink_metadata(&self.worktree_path)` under `metadata_lock` when `!self.checked_out`: if present, validate with `Self::ensure_checkout_locked(self.opened, self.env)?` and set `self.checked_out = true` before step 5 (consolidating the ad-hoc check currently in `create_task`).

## Medium Severity

### 3. `write_worktree_file_durable` writes directly to the final filename instead of installing atomically via temp file + `sync_all` + `linkat`

- **Locations**: `src/safe_fs.rs:530-604` (`write_worktree_file_durable` / `write_worktree_file_inner`), called by `src/store/commit.rs:556-567` (`sync_checked_out_worktree_spec` for `u.create_only == true`, used by `tasks create`, `tasks archive`, `tasks unarchive`, and `tasks store`).
- **Rationale**: ADR-0010 requires durable file installs to write to a temporary file in the target directory, `sync_all()` its contents, close it, and install it atomically before syncing parent directories. While in-place updates (`create_only == false`) use `atomic_replace_worktree_file` (`src/safe_fs.rs:667-702`), newly created mirrored files (`create_only == true`) call `write_worktree_file_durable`, which calls `sys::openat_create_excl_nofollow(&parent_fd, &c_leaf, 0o666)` directly on the final path `c_leaf` before calling `write_all`, optional `set_permissions`, and `sync_all`. A crash or `SIGKILL` mid-write leaves a 0-byte or truncated file at the final path (`tasks/<ID> <Title>.md`, `tasks/archive/<bucket>/...`, or `tasks/storage/<ID>/<artifact>`), causing subsequent commands to observe a corrupted/dirty file on disk instead of either the complete committed bytes or a clean absence.
- **Recommended fix**: Update `write_worktree_file_durable` to reuse the existing `create_temp_file_at` and `sys::linkat` helpers already in `src/safe_fs.rs`: write, chmod, and `sync_all()` a temp file inside `parent_fd`, install it exclusively to `c_leaf` with `sys::linkat(&parent_fd, &c_tmp, &parent_fd, &c_leaf)` (preserving `create_only` / `EEXIST` non-overwrite semantics), unlink `c_tmp` (also on error), and return `touched_dirs` for batched `DurableBatch::sync_directories()`.

### 4. Legacy dot-separated Git config subsections (`[section.SubSection]`) are not lowercased in `parse_config_bytes_safe`

- **Location**: `src/discovery.rs:169-188` (`parse_config_bytes_safe`).
- **Rationale**: Per `git-config(1)` (and verified empirically with `git config --file /dev/stdin --list`), legacy dot-separated headers (`[gpg.SSH]`, `[branch.Main]`, `[filter.LFS]`, `[merge.Custom]`) lowercase their subsection name (`gpg.ssh.*`, `branch.main.*`, `filter.lfs.*`, `merge.custom.*`), unlike modern quoted headers (`[section "SubSection"]`) which preserve case. In `gix-config`, `EventRef::SectionHeader` exposes `subsection_name_original(backing)` (retaining original casing on legacy `.` headers) alongside `separator: Option<&BStr>`. Because `parse_config_bytes_safe` ignores `separator`, legacy mixed-case headers produce mismatched keys: `parse_signing_policy` (`src/signing.rs:80-94`) misses `[gpg.SSH]`, `check_cleanup_merge_config` (`src/transactions.rs:1023-1046`) misses `[branch.Main]`, external filter/merge-driver lookups miss `[filter.LFS]`/`[merge.Custom]`, and `build_gix_config_from_records` (`src/discovery.rs:2123-2125`) re-emits them as modern case-sensitive quoted sections in `opened.repo`'s config snapshot.
- **Recommended fix**: Match `separator` in `EventRef::SectionHeader { name, separator, subsection_name }` at `src/discovery.rs:170-186`: when `separator == Some(BStr::new(b"."))`, lowercase the subsection string with `.to_ascii_lowercase()`, while keeping modern quoted subsections case-preserving. Add unit tests in `src/discovery.rs` for both `[gpg.SSH]`/`[branch.Main]` and `[branch "Main"]`.

## Low Severity

### 5. Valueless `core.hooksPath` silently disables all Git hooks instead of failing closed like Git

- **Location**: `src/cli/workflow/hooks.rs:13-37` (`resolve_hooks_dir`, line 34).
- **Rationale**: Git treats a valueless `[core]\nhooksPath` entry (or `GIT_CONFIG_PARAMETERS="'core.hooksPath'"`) as a fatal configuration error (`error: missing value for 'core.hookspath'`, exit 128), distinct from an explicitly empty `core.hooksPath = ""` which disables hooks. Other path-valued Git config keys in this codebase reject valueless entries (`src/signing.rs:95-98`, `src/discovery.rs:421`). However, `resolve_hooks_dir` maps `Some(None) => Ok(None)` at line 34, silently disabling `pre-merge-commit`, `prepare-commit-msg`, `commit-msg`, `post-merge`, and `post-checkout` hooks instead of returning an error.
- **Recommended fix**: Change `Some(None) => Ok(None)` at `src/cli/workflow/hooks.rs:34` to `Some(None) => Err("core.hooksPath requires a value".to_string())`, keeping `Some(Some(v)) if v.is_empty() => Ok(None)` for explicitly empty `core.hooksPath = ""`. Add a unit test in `src/cli/workflow/hooks.rs`.

### 6. `TaskStore::create_task`, `move_tasks`, and `archive_planned_tasks` refresh `head_id` under `metadata_lock` without reloading `config` (or `checked_out`)

- **Locations**: `src/store/crud.rs:195-218` (`TaskStore::create_task`), `src/store/archive.rs:114-154` (`TaskStore::archive_planned_tasks`), and `src/store/archive.rs:196-219` (`TaskStore::move_tasks`).
- **Rationale**: Unlike `confirm_merge_destination` (`src/store/crud.rs:396-399`) and `commit_status_for_topic` (`src/store/crud.rs:435-438`), which refresh `head_id`, `config`, and `checked_out` via `TaskStore::open(self.opened, self.env)?` under `metadata_lock`, these three methods only read `cur_head` and overwrite `self.head_id = cur_head`. If `.tasks.yml` (`prefix`, `default_target_branch`, or `task_branch_prefix`) changes on `refs/heads/tasks` between `TaskStore::open` and acquiring `metadata_lock`, `create_task` accepts the new `cur_head` (`require_exact_head: true` passes) while formatting and committing a new ticket using the stale `prefix` or `default_target_branch` (potentially writing a mismatched-prefix ticket or incorrect `Topic:` omission). Similarly, `move_tasks` and `archive_planned_tasks` read tickets via `BatchTicketReader` using stale `config.prefix` and stale `checked_out` state.
- **Recommended fix**: Refresh via `TaskStore::open(self.opened, self.env)?` under `metadata_lock` in `create_task`, `move_tasks`, and `archive_planned_tasks` (and in `archive_planned_tasks`, reject with a retry error if `fresh.config.prefix != self.config.prefix` since the plan was built).

## Closed (2026-12-13T09:20:15Z)

Split into focused tasks:

- TASKS-528: Apply prospective core.attributesFile config before attribute preflights (Finding 1; deduplicated with TASKS-523 Finding 1)
- TASKS-531: Refresh TaskStore checked_out and config state under metadata_lock in merge Phase 2 and store mutations (Findings 2 and 6)
- TASKS-532: Make write_worktree_file_durable install new mirrored files atomically via temp file, sync_all, and linkat (Finding 3)
- TASKS-534: Lowercase legacy dot-separated Git config subsections in parse_config_bytes_safe (Finding 4)
- TASKS-535: Fail closed on valueless core.hooksPath in resolve_hooks_dir (Finding 5)

Rejected or deferred: None.
