# TASKS-327: Harden TaskStore mutations: .git/info/exclude, double-checkout, atomic numbering, APFS/symlink/filter safety, and bare/prospective parity

Status: merged
Topic: rust

## Description

Fix all `TaskStore` mutation, bootstrap, numbering, and filesystem safety regressions in `src/store/mod.rs` and `src/worktrees.rs` compared to Go (`main` @ `6a04a0e`).

## Scope & Required Changes

- **`.git/info/exclude` hardening (`src/store/mod.rs:1102-1119`)**: Validate `.git/info` via `symlink_metadata` (must be a real directory, not symlink), open/read `.git/info/exclude` with `O_NOFOLLOW|O_NONBLOCK` + regular-file check propagating non-`NotFound` errors (never clobbering `0000` unreadable exclude files), match exact `line == "/tasks/"` (stripping at most trailing `\r`, never leading whitespace like `" /tasks/"`), and append via `O_CREAT|O_WRONLY|O_APPEND|O_NOFOLLOW|O_NONBLOCK` + `fstat` regular check + `sync_all` to preserve existing mode and inode.
- **Double-checkout prevention (`src/store/mod.rs:163`, `src/worktrees.rs:494`)**: Check the main worktree's `HEAD` (in addition to linked worktrees) in both `ensure_checkout` and `add_attached_worktree` so `tasks init` refuses to create a second checkout when `refs/heads/tasks` is already checked out in the main worktree.
- **Locking, bare-repo rejection, and prospective bootstrap (`src/store/mod.rs:95-181`, `src/cli/mod.rs`)**:
  - Acquire `metadata.lock` inside `ensure_checkout`.
  - Reject bare repositories (`opened.work_dir.is_none()`) with `run task commands from an implementation worktree` in all mutating store commands (`init`, `create`, `edit`, `close`, `comment`, `archive`, `unarchive`, mutating `store`).
  - Call `TaskStore::ensure_checkout` before committing in prospective repos (where `refs/heads/tasks` exists without `tasks/`) for mutating commands so obstructed/relocated `tasks` checkouts are refused and piped output paths exist on disk.
- **Atomic ticket numbering & retired-number sources (`src/store/mod.rs:511-540, 647-695`, `src/cli/mod.rs:850`)**:
  - Hold `metadata.lock` across `next_task_number()` and `commit_changes()` (fixing the concurrent `tasks create` duplicate-number race).
  - Include all retired-number sources matching Go `internal/store/number.go`: historical numbers across prefix changes (do not filter out prior prefixes), untracked & staged files in `tasks/`, `refs/remotes/*/tasks` tips, and fail-closed `<common_dir>/tasks/ledger.json` parsing (rejecting corrupt JSON, negative, or missing `high_water`).
- **APFS collision, symlink obstruction, mode preservation, and filter safety (`src/store/mod.rs:665-950`)**:
  - Detect APFS case-insensitive collisions before committing on `edit` renames and `store` artifact saves using `symlink_metadata` + `(dev, ino)` + literal `read_dir` (refusing colliding distinct files, detecting intra-batch filesystem aliases, and verifying literal casing on alias renames).
  - Preflight every parent directory component (`archive/`, `archive/<bucket>/`, `storage/`, `storage/<ID>/`) in both the `tasks/` worktree (via `symlink_metadata`, refusing symlinks and non-directories) and the committed tree/index BEFORE committing `refs/heads/tasks` (fixing `archive` and `store` symlink traversal and file-obstruction ref divergence).
  - Preserve executable git blob mode (`100755` -> `100755` in tree and `0o755` on disk) during `archive` and `unarchive` (`move_tasks` / `commit_changes` / `sync_checked_out_worktree`).
  - Check worktree and index for same-number duplicate tickets before committing `archive`/`unarchive`, and verify missing/uncommitted candidates in `archive --query`.
  - Align multi-task and `--query` archive/unarchive commit messages (`chore: archive <N> selected tasks`, `chore: unarchive <N> selected tasks`).
  - Evaluate `.gitattributes` `filter` attributes for newly added `upserts` (including prospective stores, fixing `store` `storage/** filter=custom` bypass), enforce `cur_head == self.head_id` (or re-verify unarchived existence under `metadata.lock`) in `store_artifacts`, and propagate non-`NotFound` `tree_at` errors in `TaskStore::artifacts`.

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add integration tests for symlinked/unreadable/mode-preserving `.git/info/exclude`, `tasks` checked out in main worktree, concurrent `tasks create` race, prefix-change/untracked/remote/`ledger.json` numbering, APFS rename & artifact case collisions, symlinked/obstructed `tasks/archive/0` and `tasks/storage`, `100755` archive/unarchive mode preservation, `storage/** filter=custom` rejection, concurrent archive-during-store rejection, and bare-repo/prospective-bootstrap checks.

## Merged (2026-12-07T11:34:53Z)

Merged into `rust` at `256014c253784ba14cf3a4df26d1451ded3236bd`.
