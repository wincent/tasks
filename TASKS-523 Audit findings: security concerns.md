# TASKS-523: Audit findings: security concerns

Status: closed

## Description

Read-only security audit across `src/`, `tests/common/mod.rs`, `bin/`, `.github/workflows/`, and `Cargo.toml` at `HEAD` `08cc973e3c9f20f30ba59afccfbea4fa6321a3d4`, verified against `docs/adrs/0008-security-trust-boundaries.md`, `docs/adrs/0014-unsafe-rust-posture.md`, and `docs/adrs/0005-minimize-dependency-footprint.md`.

MSRV (`1.100.1`), `#![deny(unsafe_code)]` boundaries, `// SAFETY:` justifications, async-signal safety, `libc` non-replaceability at MSRV `1.100.1`, repository discovery/config isolation, subprocess/hook/signing handling, terminal sanitization, and CI/release tooling all hold. Four concrete trust-boundary and TOCTOU gaps were found:

- Medium / High-Priority: 3
- Low / Hardening: 1

## Medium / High-Priority

### 1. Prospective worktree and task-store preflights ignore `prospective_worktree_config` when loading `core.attributesFile`

- **Locations**: `src/worktrees.rs:636-655` (`add_detached_worktree_with_committer_and_config`, `config_override: None` branch), `src/worktrees.rs:782-783` and `855-862` (`add_attached_worktree`), `src/store/artifacts.rs:154-170` (`TaskStore::store_artifacts`), `src/store/commit.rs:173-189` (`TaskStore::commit_spec_locked`), and `src/store/crud.rs:254-280` (`TaskStore::require_clean`).
- **Rationale**: Each of these five paths computes `prospective_worktree_config(opened, env, ...)` (which evaluates `[includeIf "gitdir:<common_dir>/worktrees/<name>"]` and `[includeIf "onbranch:<branch>"]` and preflights `core.attributesFile`), then passes `&opened.repo` (or `&self.opened.repo`) directly to `preflight_worktree_tree`, `materialize_worktree_with_frozen_config`, `validate_mutation_filters`, or `attributes_only`. Because `gix::Repository::attributes_only` reads `core.attributesFile` exclusively from `repo.config_snapshot()` rather than from the `frozen_config` / `prospective_records` slice, any `core.attributesFile` configured via prospective `includeIf` rules is ignored while the caller worktree's `core.attributesFile` (including `--worktree` config) leaks into the prospective checkout or store mutation. Consequently, external clean/smudge/process filters or unknown `working-tree-encoding` attributes assigned via a prospective `core.attributesFile` bypass ADR-0008's fail-closed refusal checks (although `drivers: Vec::new()` still prevents external filter execution, `tasks` fails open into checking out or committing unfiltered/unconverted bytes instead of refusing). By contrast, `add_detached_worktree_with_committer_and_config` (`config_override: Some(_)` at `src/worktrees.rs:643-649`) and `merge_would_keep_tree` (`src/transactions.rs:1357-1365`) already clone `opened.repo` and call `apply_effective_config(&mut cloned, &records, env)?`.
- **Recommended fix**: Clone `opened.repo` and apply the prospective `ConfigRecord` slice via `apply_effective_config(&mut eval_repo, &records, env)?` in all five call sites before calling `attributes_only`, `preflight_worktree_tree`, `materialize_worktree_with_frozen_config`, or `validate_mutation_filters` (using a small local helper such as `repo_with_effective_config(opened, records, env)` if helpful, without adding dependencies or splitting modules). Add integration tests covering `[includeIf "onbranch:tasks"]` and `[includeIf "gitdir:..."]` `core.attributesFile` with an external filter and an unknown `working-tree-encoding`.

### 2. `lstat`-to-`open` symlink TOCTOU window on `<commondir>/info` in `preflight_excludes_and_attributes`

- **Location**: `src/discovery.rs:2044-2055` (`preflight_excludes_and_attributes`).
- **Rationale**: `preflight_excludes_and_attributes` checks `std::fs::symlink_metadata(&info_dir)` to verify `<commondir>/info` is a non-symlink directory, and then calls `preflight_auxiliary_config_file(&info_dir.join("exclude"), true, ...)` and `preflight_auxiliary_config_file(&info_dir.join("attributes"), true, ...)`. Because `O_NOFOLLOW` in `open_regular_file` applies only to the final path component (`exclude`/`attributes`), a concurrent local process swapping `<commondir>/info` to a symlink after `symlink_metadata` causes the subsequent opens to traverse the symlinked directory, violating ADR-0008's no-`lstat`-to-`open` TOCTOU invariant. Notably, `ensure_tasks_excluded` in `src/store/bootstrap.rs:599-620` already uses the TOCTOU-free directory-FD pattern for the same directory.
- **Recommended fix**: Anchor `<commondir>` with `OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK).open(common_dir)`, open `c"info"` via `sys::openat_dir_nofollow(&common_fd, c"info")` (treating `NotFound` as absent and `ELOOP | ENOTDIR` as non-regular), and preflight `c"exclude"` and `c"attributes"` via `safe_fs::read_bounded_regular_file_at(&info_fd, ..., MAX_CONFIG_BYTES)`. Reuses existing `src/sys/fs.rs` and `src/safe_fs.rs` primitives with zero new dependencies.

### 3. Uncanonicalized worktree path and unverified `<commondir>/worktrees` parent before `fs::remove_dir_all`

- **Location**: `src/inspect.rs:2024-2056` (`remove_worktree_with_cwd_and_config`).
- **Rationale**: `remove_worktree_with_cwd_and_config` canonicalizes `expected.work_dir` to `want_path` at line 2002 and checks `fs::symlink_metadata(&expected.work_dir)` for `(dev, ino)` stability at lines 2024 and 2043, but line 2053 passes the uncanonicalized `&expected.work_dir` to `fs::remove_dir_all`. Although Rust's `fs::remove_dir_all` opens the terminal directory with `O_NOFOLLOW`, it does not guard intermediate path components of `expected.work_dir` against symlink swaps between verification and deletion. Likewise, lines 2048-2055 build `wt_admin = opened.common_dir.join("worktrees").join(name)` and check `fs::symlink_metadata(wt_admin.join("locked"))` without verifying that `<commondir>/worktrees` is a real (non-symlink) directory before calling `fs::remove_dir_all(&wt_admin)`.
- **Recommended fix**: Pass `&want_path` (after verifying `dir_meta`/`recheck_meta` on `&want_path` rather than `&expected.work_dir`) to `fs::remove_dir_all`, and verify `<commondir>/worktrees` via `sys::openat_dir_nofollow` anchored on `<commondir>` (checking `fstatat_nofollow` for `locked` relative to an `openat_dir_nofollow(&worktrees_fd, &c_name)` descriptor) before removing `wt_admin`.

## Low / Hardening

### 4. Path-based `lstat`-then-`mkdir`/`open` sequence when creating worktree admin directories and files

- **Locations**: `src/worktrees.rs:679-725` (`add_detached_worktree_with_committer_and_config`), `src/worktrees.rs:809-845` (`add_attached_worktree`), and `src/worktrees.rs:1028-1080` (`write_new_file`, `validate_worktrees_parent_dir`, `ensure_worktrees_parent_dir`).
- **Rationale**: `ensure_worktrees_parent_dir` verifies `<commondir>/worktrees` via `fs::symlink_metadata`, after which `fs::create_dir(&wt_admin)` and `write_new_file(&wt_admin.join(...))` perform path-based `mkdir` and `O_CREAT | O_EXCL` opens through `<commondir>/worktrees` and `wt_admin` without anchoring directory FDs via `O_DIRECTORY | O_NOFOLLOW`. If a concurrent process swaps `<commondir>/worktrees` or `wt_admin` to a symlink during worktree setup, subsequent `create_dir`/`write_new_file` calls could follow the intermediate symlink.
- **Recommended fix**: Anchor `<commondir>` and `<commondir>/worktrees` with `O_DIRECTORY | O_NOFOLLOW` directory FDs (`sys::openat_dir_nofollow` / `sys::mkdirat`), create `wt_admin` and `logs` via `sys::mkdirat`, and write `commondir`, `gitdir`, `HEAD`, and `logs/HEAD` via `sys::openat_create_excl_nofollow` on the opened admin/logs directory FD. Uses only existing `src/sys/fs.rs` wrappers.

## Verified Clean Areas

- **`unsafe` Rust boundaries (`docs/adrs/0014-unsafe-rust-posture.md`)**: `#![deny(unsafe_code)]` enforced on `src/lib.rs`, `src/main.rs`, `tests/integration.rs`, `tests/fixtures/mod.rs`, and `tests/state_bare_relative_paths.rs`; `#[allow(unsafe_code)]` restricted to `src/sys`, `tests/common/mod.rs`, and `adopt_inherited_ready_fd` in `src/main.rs:24-35`. All `// SAFETY:` justifications, environment immutability (`local_offset_minutes`), `PreparedExec` drop order, positive `pid`/`pgid` guards, async-signal safety in `src/sys/signal.rs` and `pre_exec`, and `libc` non-replaceability at MSRV `1.100.1` hold.
- **Discovery, subprocesses, signing, terminal sanitization, and CI/release workflows**: Pre-open ownership checks, `Permissions::isolated()`, `spawn_direct_execve`, `AMBIENT_GIT_ENV_VARS` scrubbing, strict GPG/SSH verification, C0/C1 control-character sanitization, workflow `permissions`/`persist-credentials: false`/`actions.lock`/digest verification, and `bin/*` release scripts all hold.

## Closed (2026-12-13T09:20:14Z)

Split into focused tasks:

- TASKS-528: Apply prospective core.attributesFile config before attribute preflights (Finding 1; deduplicated with TASKS-524 Finding 1)
- TASKS-529: Eliminate lstat-to-open symlink TOCTOU on commondir/info in preflight_excludes_and_attributes (Finding 2)
- TASKS-530: Use canonicalized worktree path and directory-FD commondir/worktrees checks before remove_dir_all (Finding 3)
- TASKS-533: Use directory-FD *at syscalls when creating worktree admin directories and files (Finding 4)

Rejected or deferred: None.
