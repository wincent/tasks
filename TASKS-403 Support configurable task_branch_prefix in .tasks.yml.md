# TASKS-403: Support configurable task_branch_prefix in .tasks.yml

Status: open

## Description

Repositories with branch naming conventions (for example, corporate repos where pull requests must use a `<github-handle>/` prefix, with different handles across repos such as standard vs. EMU accounts) need a per-repository way to configure the branch prefix `tasks` uses when creating task worktree branches.

Add an optional `task_branch_prefix` setting to `.tasks.yml` on `refs/heads/tasks` (defaulting to `task/`) so task branches are created as `refs/heads/<task_branch_prefix><prefix>-<number>(-<u32>)` instead of hardcoding `refs/heads/task/`, while still allowing non-task `Topic:` branches under the same `<handle>/` namespace.

## Scope

### Configuration parsing and normalization (`src/store/task.rs`)

- Add an optional `task_branch_prefix` field to `RepoConfig`, defaulting to `task/`.
- Normalize configured values by appending `/` unless the value already ends with `/` or `-`:
  - `foo` normalizes to `foo/` (producing `foo/<prefix>-<number>(-<u32>)`).
  - `foo/` is accepted and behaves identically to `foo`.
  - `foo-` stays `foo-` (no trailing slash; producing `foo-<prefix>-<number>(-<u32>)`).
  - Multi-segment prefixes follow the same rule (`a/b` -> `a/b/`, `a/b/` -> `a/b/`, `a/b-` -> `a/b-`).
- Preserve the configured casing of `task_branch_prefix` when creating branch refs (continuing to lowercase `<prefix>`, e.g. `Greg-Hurrell/foo-10-3765155700`).
- Omit `task_branch_prefix` in `format_repo_config` when it equals the default `task/` (matching `default_target_branch`).
- Enforce the same `.tasks.yml` strictness as existing keys (reject duplicate keys and control characters).

### Validation (`src/store/task.rs`, `src/store/bootstrap.rs`, `src/store/topics.rs`)

- Reject invalid `task_branch_prefix` values: empty strings, values starting with `refs/` (case-insensitively), values whose first `/`-delimited component is `tasks` (case-insensitively, such as `tasks`, `tasks/`, or `tasks/sub/`, which would cause a Git loose-ref directory/file conflict with `refs/heads/tasks`; `tasks-` is allowed since it does not conflict), and any value that cannot form a valid Git branch name when concatenated with `<prefix>-<number>` (no leading `/`, `//`, `..`, `@{`, leading `-`, `.lock` path components, or disallowed ref characters).
- Reject directory/file (D/F) conflicts between `task_branch_prefix` and `default_target_branch` in both directions (case-insensitively for APFS safety, e.g. `default_target_branch: greg-hurrell` with `task_branch_prefix: greg-hurrell/`), and reject `default_target_branch` if it falls into the reserved task branch set below.

### Destination reservation (`Topic:` and `default_target_branch`)

- When `task_branch_prefix` is the default `task/` (omitted, or explicitly `task` / `task/`), continue reserving the entire `task/` namespace case-insensitively as today.
- When a custom `task_branch_prefix` is configured (e.g. `greg-hurrell/` or `greg-hurrell-`), apply a narrow reservation (checked case-insensitively) so non-task topic branches such as `greg-hurrell/my-feature` remain usable:
  - Reject destinations matching a task branch for the repository's configured `prefix`: `<task_branch_prefix><prefix>-<number>` (exact unsuffixed) or `<task_branch_prefix><prefix>-<number>-<anything>` (the exact pattern recognized by `task_branch_number`).
  - Reject destinations that create a Git D/F conflict with the prefix path (e.g. `greg-hurrell` for `greg-hurrell/`, or `a` / `a/b` for `a/b/`) or with an unsuffixed task branch (e.g. `greg-hurrell/<prefix>-<number>/...`).
- Move reserved-namespace checking for `--topic` out of early argument parsing in `src/cli/args.rs` (which runs before `.tasks.yml` is loaded) into post-`TaskStore::open` validation in `src/cli/mod.rs` and `src/store/topics.rs`, while keeping `valid_topic` syntax validation in `src/cli/args.rs`.

### Branch lifecycle and worktree behavior

- Thread `task_branch_prefix` through `src/cli/workflow/worktrees.rs` (`task_branch_name`, `task_branch_number`, `is_task_branch_for_id`, `retained_task_branches`, `allocate_unique_task_branch`, `reserve_unique_checkout`, `ensure_task_worktree`, `find_checkout`, `find_task_worktree`), `src/cli/workflow/launch.rs`, `src/cli/workflow/merge.rs`, `src/cli/workflow/cleanup.rs`, and `src/cli/mod.rs` (`cmd_merge` current-branch inference and topic validation).
- Match only the configured `task_branch_prefix` (no legacy `task/` fallback when a custom prefix is configured; changing the prefix on an existing repository with older task branches is migrated/cleaned up manually).
- Keep `.agent-worktrees/<prefix>-<number>-<u32>` directory names and Git worktree admin names unchanged (`task_branch_prefix` only affects Git branch ref names).

### Documentation

- Document `task_branch_prefix` (including normalization and narrow reservation rules) in `docs/usage/configuration.md` and update `.tasks.yml` summaries in `src/cli/args.rs` (and `docs/adrs/0007-two-tier-configuration-model.md` if appropriate).

## Verification

- Add unit tests in `src/store/task.rs`, `src/store/topics.rs`, and `src/cli/workflow/worktrees.rs` covering `task_branch_prefix` parsing, normalization (`foo`, `foo/`, `foo-`, multi-segment, mixed case), formatting, invalid/conflicting prefix rejection (`tasks/`, `refs/`, D/F conflicts with `default_target_branch`), narrow vs. default `task/` destination reservation, and `task_branch_name` / `task_branch_number` / `is_task_branch_for_id`.
- Add integration tests covering worktree creation, `--worktree` unsuffixed branch handling, coexisting `Topic:` branches under the same prefix (e.g. `greg-hurrell/my-feature`), `tasks merge` branch inference, and `tasks cleanup` (confirming merged task branches under the custom prefix are removed while sibling `<handle>/<topic>` branches are untouched).
- Run `bin/check-format`, `bin/vet`, and `bin/test`.

## Description

Repositories with branch naming conventions (for example, corporate repos where pull requests must use a `<github-handle>/` prefix, with different handles across repos such as standard vs. EMU accounts) need a per-repository way to configure the branch prefix `tasks` uses when creating task worktree branches.

Add an optional `task_branch_prefix` setting to `.tasks.yml` on `refs/heads/tasks` (defaulting to `task/`) so task branches are created as `refs/heads/<task_branch_prefix><prefix>-<number>(-<u32>)` instead of hardcoding `refs/heads/task/`, while still allowing non-task `Topic:` branches under the same `<handle>/` namespace.

## Scope

### Configuration parsing and normalization (`src/store/task.rs`)

- Add an optional `task_branch_prefix` field to `RepoConfig`, defaulting to `task/`.
- Normalize configured values by appending `/` unless the value already ends with `/` or `-`:
  - `foo` normalizes to `foo/` (producing `foo/<prefix>-<number>(-<u32>)`).
  - `foo/` is accepted and behaves identically to `foo`.
  - `foo-` stays `foo-` (no trailing slash; producing `foo-<prefix>-<number>(-<u32>)`).
  - Multi-segment prefixes follow the same rule (`a/b` -> `a/b/`, `a/b/` -> `a/b/`, `a/b-` -> `a/b-`).
- Preserve the configured casing of `task_branch_prefix` when creating branch refs (continuing to lowercase `<prefix>`, e.g. `Greg-Hurrell/foo-10-3765155700`).
- Omit `task_branch_prefix` in `format_repo_config` when it equals the default `task/` (matching `default_target_branch`).
- Enforce the same `.tasks.yml` strictness as existing keys (reject duplicate keys and control characters).

### Validation (`src/store/task.rs`, `src/store/bootstrap.rs`, `src/store/topics.rs`)

- Reject invalid `task_branch_prefix` values: empty strings, values starting with `refs/` (case-insensitively), values whose first `/`-delimited component is `tasks` (case-insensitively, such as `tasks`, `tasks/`, or `tasks/sub/`, which would cause a Git loose-ref directory/file conflict with `refs/heads/tasks`; `tasks-` is allowed since it does not conflict), and any value that cannot form a valid Git branch name when concatenated with `<prefix>-<number>` (no leading `/`, `//`, `..`, `@{`, leading `-`, `.lock` path components, or disallowed ref characters).
- Reject directory/file (D/F) conflicts between `task_branch_prefix` and `default_target_branch` in both directions (case-insensitively for APFS safety, e.g. `default_target_branch: greg-hurrell` with `task_branch_prefix: greg-hurrell/`), and reject `default_target_branch` if it falls into the reserved task branch set below.

### Destination reservation (`Topic:` and `default_target_branch`)

- When `task_branch_prefix` is the default `task/` (omitted, or explicitly `task` / `task/`), continue reserving the entire `task/` namespace case-insensitively as today.
- When a custom `task_branch_prefix` is configured (e.g. `greg-hurrell/` or `greg-hurrell-`), apply a narrow reservation (checked case-insensitively) so non-task topic branches such as `greg-hurrell/my-feature` remain usable:
  - Reject destinations matching a task branch for the repository's configured `prefix`: `<task_branch_prefix><prefix>-<number>` (exact unsuffixed) or `<task_branch_prefix><prefix>-<number>-<anything>` (the exact pattern recognized by `task_branch_number`).
  - Reject destinations that create a Git D/F conflict with the prefix path (e.g. `greg-hurrell` for `greg-hurrell/`, or `a` / `a/b` for `a/b/`) or with an unsuffixed task branch (e.g. `greg-hurrell/<prefix>-<number>/...`).
- Move reserved-namespace checking for `--topic` out of early argument parsing in `src/cli/args.rs` (which runs before `.tasks.yml` is loaded) into post-`TaskStore::open` validation in `src/cli/mod.rs` and `src/store/topics.rs`, while keeping `valid_topic` syntax validation in `src/cli/args.rs`.

### Branch lifecycle and worktree behavior

- Thread `task_branch_prefix` through `src/cli/workflow/worktrees.rs` (`task_branch_name`, `task_branch_number`, `is_task_branch_for_id`, `retained_task_branches`, `allocate_unique_task_branch`, `reserve_unique_checkout`, `ensure_task_worktree`, `find_checkout`, `find_task_worktree`), `src/cli/workflow/launch.rs`, `src/cli/workflow/merge.rs`, `src/cli/workflow/cleanup.rs`, and `src/cli/mod.rs` (`cmd_merge` current-branch inference and topic validation).
- Match only the configured `task_branch_prefix` (no legacy `task/` fallback when a custom prefix is configured; changing the prefix on an existing repository with older task branches is migrated/cleaned up manually).
- Keep `.agent-worktrees/<prefix>-<number>-<u32>` directory names and Git worktree admin names unchanged (`task_branch_prefix` only affects Git branch ref names).

### Documentation

- Document `task_branch_prefix` (including normalization and narrow reservation rules) in `docs/usage/configuration.md` and update `.tasks.yml` summaries in `src/cli/args.rs` (and `docs/adrs/0007-two-tier-configuration-model.md` if appropriate).

## Verification

- Add unit tests in `src/store/task.rs`, `src/store/topics.rs`, and `src/cli/workflow/worktrees.rs` covering `task_branch_prefix` parsing, normalization (`foo`, `foo/`, `foo-`, multi-segment, mixed case), formatting, invalid/conflicting prefix rejection (`tasks/`, `refs/`, D/F conflicts with `default_target_branch`), narrow vs. default `task/` destination reservation, and `task_branch_name` / `task_branch_number` / `is_task_branch_for_id`.
- Add integration tests covering worktree creation, `--worktree` unsuffixed branch handling, coexisting `Topic:` branches under the same prefix (e.g. `greg-hurrell/my-feature`), `tasks merge` branch inference, and `tasks cleanup` (confirming merged task branches under the custom prefix are removed while sibling `<handle>/<topic>` branches are untouched).
- Run `bin/check-format`, `bin/vet`, and `bin/test`.
