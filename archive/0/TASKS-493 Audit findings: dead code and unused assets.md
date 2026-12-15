# TASKS-493: Audit findings: dead code and unused assets

Status: closed

## Description

- **Audited commit**: `a24f3875050a469e990deae3eb9207b385c4f8e5`
- **Standing invariants**: `docs/adrs/0005-minimize-dependency-footprint.md`, `docs/adrs/0008-security-trust-boundaries.md`, `docs/adrs/0010-crash-safety-and-batched-durability.md`, `docs/adrs/0011-test-suite-architecture-and-isolation.md`, `docs/adrs/0013-rust-and-gitoxide-port.md`
- **Overall posture**: Audited all 45 `src/**/*.rs` files (458 `pub` items, 57 `pub` structs / 250 `pub` fields, 17 `pub` enums, 119 `pub` methods, 19 `pub use` re-exports), `allow(dead_code)` suppressions, `tests/common/mod.rs`, `tests/fixtures/mod.rs`, `build.rs`, `src/build_version.rs`, CLI flags, config keys, all 16 `bin/` scripts, `.github/workflows/`, and `Cargo.toml` (`cargo metadata`). `tests/common/mod.rs` (sole `#![allow(dead_code)]`, all 29 items active), `build.rs`, CLI/config, `bin/`, and `.github/workflows/` are clean. Found 2 warnings and 2 low-impact info items.

---

## Actionable Findings

### Medium (Warning)

#### 1. Dead `pub fn default_task_worktree_dir` kept alive only by a self-referential test assertion
- **Location**: `src/cli/workflow/worktrees.rs:91-93`, re-export at `src/cli/workflow/mod.rs:46`, and test assertion at `tests/integration/worktrees.rs:13,213-216`
- **Rationale**: `default_task_worktree_dir` has zero callers in production code (`src/`). Production worktree creation (`ensure_task_worktree`) always allocates suffixed `.agent-worktrees/<id>-<suffix>` paths via `allocate_unique_task_worktree_dir`, never the unsuffixed `<id>` path this helper returns. Its sole reference anywhere is a self-referential assertion in `tests/integration/worktrees.rs:213-216` (`assert_eq!(default_task_worktree_dir(&opened, "T-1"), expected_parent.join("t-1"))`).
- **Recommended fix**: Remove `default_task_worktree_dir` from `src/cli/workflow/worktrees.rs:91-93`, its re-export in `src/cli/workflow/mod.rs:46`, and its import/assertion in `tests/integration/worktrees.rs:13,213-216`.

#### 2. Unread `pub` struct field `ArchivePlan.head_id`
- **Location**: `src/store/archive.rs:26,99` (`ArchivePlan`)
- **Rationale**: `ArchivePlan.head_id` is populated once in `TaskStore::plan_archive` (`src/store/archive.rs:99`) and never read anywhere in `src/` or `tests/`. `TaskStore::archive_planned_tasks` (`src/store/archive.rs:106-174`) re-reads `cur_head` from `refs/heads/tasks` under the metadata lock and validates each planned ticket's committed `(mode, oid)` entry, working-tree content, and optional `updated_unix` without consulting `plan.head_id`. Missed by `rustc`/`clippy` because `ArchivePlan` and `head_id` are `pub`.
- **Recommended fix**: Remove `pub head_id: gix::ObjectId` from `ArchivePlan` (`src/store/archive.rs:26`) and its initializer (`src/store/archive.rs:99`).

---

### Low (Info)

#### 3. Redundant `gix` Cargo features `"excludes"` and `"attributes"`
- **Location**: `Cargo.toml:17-18` (and feature list reference in `docs/adrs/0013-rust-and-gitoxide-port.md:19`)
- **Rationale**: Per `cargo metadata --format-version 1` for `gix` 0.91.0, `"attributes"` is already implied by `"basic"` (`blob-diff` -> `attributes`), `"merge"`, and `"status"`, and `"excludes"` is already implied by `"attributes"`, `"basic"`, `"merge"`, and `"status"` (same redundancy pattern as `"encoding-western"` removed in commit `5e0c456`). Removing them drops zero transitive crates from `Cargo.lock` (tidy-up only).
- **Recommended fix**: Remove `"excludes"` and `"attributes"` from `dependencies.gix.features` in `Cargo.toml:17-18`, and keep the feature list in `docs/adrs/0013-rust-and-gitoxide-port.md:19` in sync.

#### 4. Unread `String` payload in `RefTarget.symbolic: Option<String>`
- **Location**: `src/inspect.rs:110,146,150,176,245,249` and `src/cli/workflow/cleanup.rs:501,863`
- **Rationale**: `RefTarget.symbolic` allocates an owned target name via `sym.as_bstr().to_str_lossy().into_owned()` at `src/inspect.rs:150,249`, but every reader across `src/` and `tests/` (`src/inspect.rs:176`, `src/cli/workflow/cleanup.rs:501,863`) only checks `.symbolic.is_some()` and never reads the allocated string.
- **Recommended fix**: Replace `pub symbolic: Option<String>` with `pub symbolic: bool` in `src/inspect.rs:110,146,150,176,245,249` and update the two `.symbolic.is_some()` checks in `src/cli/workflow/cleanup.rs:501,863`.

---

## Verified Clean Areas
- `tests/common/mod.rs` (sole `#![allow(dead_code)]`, all 29 items actively used across `src/lib.rs` and/or `tests/integration.rs`).
- `build.rs` and `src/build_version.rs` (`#[path = ...]` include in `build.rs` and `tests/integration/build_version.rs`).
- All CLI commands/flags (`src/cli/args.rs`), config keys (`src/config.rs`), `bin/` scripts (all 16 active), and `.github/workflows/` steps and lockfile entries.
- Intentional ADR-0011 test seams (`OpenHooks`, `DiscoveryEnv`, `SignatureEnv`, `CliContext`, etc.) and ADR-0008/ADR-0010 fail-closed guards preserved.

## Closed (2026-12-12T10:56:17Z)

Split all findings into a focused implementation task:

- `TASKS-506`: Remove dead default_task_worktree_dir, unread ArchivePlan.head_id, unread RefTarget.symbolic payload, and redundant gix features (Findings 1, 2, 3, and 4)

Rejected/deferred: None.
