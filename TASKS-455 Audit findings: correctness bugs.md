# TASKS-455: Audit findings: correctness bugs

Status: closed

## Description

- **Audited commit**: `55e1ca0953b0b2fa67491daac9321424a455da28`
- **Scope**: Entire codebase (`src/`, `build.rs`, `bin/`, `.github/workflows/`), verified against `docs/adrs/0009-task-destinations-and-merge-concurrency.md`, `docs/adrs/0010-crash-safety-and-batched-durability.md`, and `docs/adrs/0005-minimize-dependency-footprint.md`.
- **Verdict**: Overall crash-safety (ADR-0010) and ref-transaction invariants are strong, with 8 verified, actionable correctness defects across commit signing, cleanup/launch concurrency (ADR-0009), parallel merge checkout cleanup, APFS Unicode case-folding, task-reading consistency, destination validation, and Git environment parsing.

## High Severity (Error)

### 1. `validate_armor` rejects valid OpenSSH signatures ending with a standalone `==` padding line
- **Location**: `src/signing.rs:576-595` (`validate_armor`)
- **Rationale**: To skip OpenPGP RFC 4880 CRC-24 checksum lines (`=XXXX`), `validate_armor` skips every line matching `line.starts_with('=')` regardless of `expected_format`. OpenSSH `ssh-keygen -Y sign` wraps `SSHSIG` base64 output at 70 columns (not a multiple of 4; `70 % 4 == 2`). Whenever the raw `SSHSIG` blob length satisfies `len % 105 == 52` (so base64 length is `70 * (2k + 1) + 2` and ends in `==` — routinely hit by OpenSSH user certificates `ssh-*-cert-v01@openssh.com` with variable-length key identities/principals), the final body line before `-----END SSH SIGNATURE-----` is literally `==`. Skipping that line drops the two padding characters, leaving `b64.len() % 4 == 2`, causing `is_valid_base64(&b64)` to return `false` and `sign_payload` to reject every commit with `"signer returned malformed signature data"`. Reproduced directly with `ssh-keygen -s <ca> -I uuuuuuu` + `ssh-keygen -Y sign -n git`, which emitted `==` on line 13 of 14. Neither `ssh` nor `x509` armor uses RFC 4880 `=XXXX` checksum lines.
- **Recommended fix**: In `validate_armor`, only skip a CRC-24 checksum line when `expected_format == "openpgp"` and it is the last non-empty body line matching `line.len() == 5 && line.starts_with('=') && !line[1..].contains('=') && is_valid_base64(&line[1..])`. Do not skip `=`-prefixed lines for `"ssh"` or `"x509"`, and never skip `"=="` padding lines. Add a unit test in `src/signing.rs` covering a 70-column-wrapped SSH signature whose final body line is `"=="`.

### 2. `tasks cleanup --apply` does not re-verify the candidate ticket's uncommitted working-tree cleanliness or resolved destination under `metadata_lock` and `RefTransaction` (ADR-0009)
- **Location**: `src/cli/workflow/cleanup.rs:823-858` (`clean_merged_worktree`), `src/cli/workflow/cleanup.rs:890-908` (`clean_merged_branch`)
- **Rationale**: In `run_cleanup` (`src/cli/workflow/cleanup.rs:1004, 1022`), `pass.select_destination(n)` calls `cleanup_destination_with_store` before acquiring `metadata_lock` or `RefTransaction`. After running `cleanup_integrated`, `clean_merged_worktree` (`831-843`) and `clean_merged_branch` (`892-907`) acquire `metadata_lock`, pin `refs/heads/tasks == selected.metadata` via `RefTransaction`, and call `pass.require_unrecorded_destination_apply(selected.metadata, branch/name)`. However, `require_unrecorded_destination_apply` (`cleanup.rs:688-715`) only checks whether the candidate branch is another task's `Topic:` destination; it never re-checks task `n`'s own ticket file in a checked-out `tasks/` worktree. If an uncommitted working-tree edit in `tasks/` retargets task `n`'s `Topic:`, adds an untracked ticket file for `n`, or introduces conflict markers between `select_destination` and lock acquisition, `refs/heads/tasks` has not moved, so `RefTransaction` succeeds and `cleanup --apply` deletes the worktree or branch against the stale destination. By contrast, `auto_remove_merged_checkout` (`src/cli/workflow/merge.rs:1046-1055`) explicitly re-reads `fresh_store.read_optional(number)`, re-runs `fresh_store.require_clean(&[&rel])`, and re-verifies `resolve_task_destination == topic` under `_metadata_lock` and `RefTransaction::lock_refs`.
- **Recommended fix**: Pass `number` to `clean_merged_branch` and, inside both `clean_merged_worktree` and `clean_merged_branch` after acquiring `_metadata_lock` and `RefTransaction`, re-run `cleanup_destination_with_store` on the fresh `TaskStore` opened under lock and reject removal if the re-verified `CleanupTarget` differs from `selected` or fails cleanliness/destination validation. Add an integration test in `tests/integration/cleanup.rs` simulating an uncommitted `Topic:` edit between destination selection and lock acquisition.

## Medium Severity (Warning)

### 3. `launch_pi_with_detached` checks post-run ancestry and commits `closed`/`done` status using stale pre-run `topic` without detecting mid-run retargets (ADR-0009)
- **Location**: `src/cli/workflow/launch.rs:388`, `src/cli/workflow/launch.rs:919-1003` (`launch_pi_with_detached`)
- **Rationale**: `launch_pi_with_detached` resolves `topic` and `default_target` once at line 388 before launching Pi. While Pi runs, direct Git commits on `refs/heads/tasks` (or `.tasks.yml` `default_target_branch` updates) can retarget the task. On the auto-merge path (line 1024), `merge_task_locked(..., Some(&topic), ...)` re-opens `TaskStore` and explicitly rejects a mid-run topic change without modifying the ticket. On the no-new-commits path (`919-999`) and the `interactive || no_merge` path (`1001-1018`), however, line 919 calls `resolve_destination_tip(opened, &topic, &default_target)` using the stale pre-run destination, and lines 952, 983, and 1002 all pass `expected_topic: None` to `store.commit_status_for_topic`. Consequently, if a task was retargeted from `main` to `feature-new` while Pi ran and Pi exited with no commits, `is_ancestor` checks against stale `main` and silently records `Status: closed` (or fails and marks the task `blocked` if the old `Topic:` branch was deleted after retargeting).
- **Recommended fix**: Before line 919 in `launch_pi_with_detached`, refresh `TaskStore::open(opened, env)` and verify that `resolve_task_destination` still matches `topic` (returning an explicit mid-run retarget error matching `merge_task_locked` if it changed), and pass `Some(&topic)` as `expected_topic` to `store.commit_status_for_topic` at lines 952, 983, and 1002.

### 4. `auto_remove_merged_checkout` acquires `merge.lock` non-blocking (`try_exclusive`), leaving merged worktrees behind under parallel merge contention
- **Location**: `src/cli/workflow/merge.rs:1018-1022` (`auto_remove_merged_checkout`)
- **Rationale**: In `publish_merge` (`src/cli/workflow/merge.rs:768-770`), parallel workers serialize Phase 2 publication on `merge.lock` using `StateLock::acquire_with_timeout(&merge_lock_path, Duration::from_secs(30))`. Once Worker 1 finishes `publish_merge`, drops `merge.lock` (line 965), and commits `Status: merged` (line 1363), it calls `auto_remove_merged_checkout` (line 1396), which calls `StateLock::try_exclusive(&merge_lock_path)` (0ms timeout) immediately before acquiring `metadata_lock` with a 30-second timeout (line 1021). Under `tasks run --parallel`, Worker 2 is queued on `merge.lock` and acquires it immediately when Worker 1 drops it, causing Worker 1's `auto_remove_merged_checkout` to fail immediately with `Kept checkout <path>: task operation is already running` and leave merged worktrees orphaned on disk. Unlike `tasks cleanup --apply` (where commit `4be2d87` intentionally kept `merge.lock` non-blocking), `auto_remove_merged_checkout` is part of `tasks merge` / `tasks run --parallel` itself and follows the exact total lock order (`task_lock` -> `checkout_use_lock` -> `merge.lock` -> `metadata_lock` -> ref locks).
- **Recommended fix**: Change `src/cli/workflow/merge.rs:1019` from `StateLock::try_exclusive(&merge_lock_path)` to `StateLock::acquire_with_timeout(&merge_lock_path, Duration::from_secs(30))` (matching `publish_merge` and `_metadata_lock`), keeping lock ordering unchanged. Add a test in `tests/integration/merge.rs` verifying that transiently held `merge.lock` waits and removes the merged checkout cleanly.

### 5. `sparse_merge` uses ASCII-only case folding for case-only rename detection, breaking non-ASCII case-only renames on APFS
- **Location**: `src/sparse_merge.rs:753` (`plan_sparse_transition`), `src/sparse_merge.rs:979` (`check_worktree_path_clean`)
- **Rationale**: To recognize clean case-only renames on case-insensitive filesystems (macOS APFS), `plan_sparse_transition` keys `removed_by_lower` with `p.to_str_lossy().to_ascii_lowercase()`, and `check_worktree_path_clean` probes it with `path.to_str_lossy().to_ascii_lowercase()` before verifying `(dev, ino)` identity. APFS uses Unicode case-folding (verified on this host: `Café.txt` and `café.txt` share the same `(st_dev, st_ino)`). On a clean non-ASCII case-only rename (`Café.txt` -> `café.txt`), `to_ascii_lowercase()` leaves `É` unchanged, causing `removed_by_lower.get(&lower)` to miss and `check_worktree_path_clean` to reject the clean merge/checkout with `SparseMergeError::DirtyWorktree("checkout would overwrite untracked or ignored path ...")`.
- **Recommended fix**: Replace `.to_ascii_lowercase()` with `.to_lowercase()` at `src/sparse_merge.rs:753` and `src/sparse_merge.rs:979` (consistent with `validate_destination_name` in commit `fc1c538`). Because line 989 already verifies exact `(dev, ino)` identity via `inspect_worktree_entry`, Unicode lowercasing cannot introduce false positives on case-sensitive filesystems.

### 6. `inspect_final_parallel_tasks` and `cmd_tail` use strict `store.read(n)` while all launch and display commands use `read_working`/`read_for_display`
- **Location**: `src/cli/workflow/parallel.rs:309` (`inspect_final_parallel_tasks`), `src/cli/mod.rs:2226` (`cmd_tail`)
- **Rationale**: All execution paths (`prevalidate_parallel_launch`, `launch_pi_with_detached`, `merge_task_locked`) read tickets with `store.read_working(n)` (which calls `read_any(n)`, `strict_parse = false`), and all other read-only inspection commands (`cmd_show`, `cmd_worktree`, `cmd_sh`) read tickets with `store.read_for_display(n)` (`strict_parse = false`). Only two production call sites use strict `store.read(n)` (`strict_parse = true`, which rejects `# ID: Title` vs filename mismatches):
  1. In `inspect_final_parallel_tasks` (`parallel.rs:309`), if a task with a heading/filename mismatch runs via `tasks run --parallel`, the worker runs and merges/closes it, then `if let Ok(task) = store.read(n)` silently discards the error, leaving `final_status = ""` and causing the summary (`parallel.rs:842-852`) to misreport a `"merged"` or `"closed"` task as `"done"` (and omit any updated title).
  2. In `cmd_tail` (`cli/mod.rs:2226`), `tasks tail NUMBER` refuses to follow an active or finished task's saved Pi session if the ticket has a heading/filename mismatch, invalid status, or conflict markers, even though `tasks run`, `tasks pi`, `tasks show`, `tasks worktree`, and `tasks sh` all accept it.
- **Recommended fix**: Switch `inspect_final_parallel_tasks` (`src/cli/workflow/parallel.rs:309`) to `store.read_any(n)` and `cmd_tail` (`src/cli/mod.rs:2226`) to `store.read_for_display(n)`.

## Low Severity (Info)

### 7. `ensure_task_worktree` skips `validate_destination_name` before creating a missing `Topic:` branch
- **Location**: `src/cli/workflow/worktrees.rs:759-776` (`ensure_task_worktree`)
- **Rationale**: `ensure_task_worktree` is a `pub fn` exported from `tasks::cli::workflow` that reads `dest_topic = parse_topic(&task.content)?.unwrap_or_else(|| default_target.clone())` without calling `resolve_task_destination(task, &store.config)`. While `launch_pi_with_detached` validates the destination before calling `ensure_task_worktree`, calling `ensure_task_worktree` directly on a ticket with a reserved `Topic:` (e.g., `Topic: task/foo`) bypasses `validate_destination_name` and creates `refs/heads/task/foo` as a destination branch.
- **Recommended fix**: Replace line 760 in `src/cli/workflow/worktrees.rs` with `let dest_topic = resolve_task_destination(task, &store.config)?;` so the destination invariant is enforced at the function boundary.

### 8. `DiscoveryEnv::from_process_env` parses `GIT_CONFIG_NOSYSTEM` case-sensitively
- **Location**: `src/discovery.rs:77-80` (`DiscoveryEnv::from_process_env`)
- **Rationale**: `from_process_env` checks `matches!(std::env::var("GIT_CONFIG_NOSYSTEM").ok().as_deref(), Some("1" | "true" | "yes" | "on"))`, whereas Git (`git_env_bool("GIT_CONFIG_NOSYSTEM", 0)`) and `parse_git_bool` / `parse_discovery_across_fs` (`src/discovery.rs:808, 997`) parse booleans case-insensitively. Setting `GIT_CONFIG_NOSYSTEM=TRUE` or `GIT_CONFIG_NOSYSTEM=Yes` suppresses `/etc/gitconfig` in `git` but not in `tasks`.
- **Recommended fix**: Lowercase the value (or use `parse_git_bool` / `to_ascii_lowercase()`) in `DiscoveryEnv::from_process_env` at `src/discovery.rs:77-80` so `GIT_CONFIG_NOSYSTEM` matches Git's case-insensitive boolean parsing.

## Closed (2026-12-11T16:54:12Z)

Split all findings into focused implementation tasks:

- `TASKS-462`: Restrict CRC-24 checksum line skipping in validate_armor to OpenPGP (Finding 1)
- `TASKS-463`: Re-verify candidate ticket cleanliness and destination under lock in tasks cleanup --apply (Finding 2)
- `TASKS-464`: Harden discovery workdir validation, pre-read .git symlink ownership, and GIT_CONFIG_NOSYSTEM parsing (Finding 8, grouped with `TASKS-454` Findings 4 and 6)
- `TASKS-466`: Detect mid-run destination retargets and pass expected_topic in launch_pi_with_detached (Finding 3)
- `TASKS-467`: Acquire merge.lock with a timeout in auto_remove_merged_checkout (Finding 4)
- `TASKS-468`: Use Unicode case folding for case-only rename detection in sparse_merge (Finding 5)
- `TASKS-469`: Use non-strict read_any and read_for_display in inspect_final_parallel_tasks and cmd_tail (Finding 6)
- `TASKS-472`: Remove dead DetachedRuntime fields, trim unused workflow re-exports, and validate Topic in ensure_task_worktree (Finding 7, grouped with `TASKS-457` Findings 1 and 5)

Rejected/deferred: None.
