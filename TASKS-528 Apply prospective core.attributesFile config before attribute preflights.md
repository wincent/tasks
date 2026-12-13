# TASKS-528: Apply prospective core.attributesFile config before attribute preflights

Status: active

## Description

## Problem

Five prospective worktree and task-store paths compute `prospective_worktree_config(opened, env, ...)` to evaluate `[includeIf "gitdir:<common_dir>/worktrees/<name>"]` and `[includeIf "onbranch:<branch>"]` (isolated from the caller's worktree-private `config.worktree`), but then pass `&opened.repo` (or `&self.opened.repo`) unchanged to `preflight_worktree_tree`, `materialize_worktree_with_frozen_config`, `validate_mutation_filters`, or `attributes_only`:

- `src/worktrees.rs:636-655, 734-740` (`add_detached_worktree_with_committer_and_config` / `add_detached_worktree_inner`, `config_override: None` branch)
- `src/worktrees.rs:782-783, 845-862` (`add_attached_worktree`)
- `src/store/artifacts.rs:153-170` (`TaskStore::store_artifacts`, `!self.checked_out` branch)
- `src/store/commit.rs:172-189` (`TaskStore::commit_spec_locked`, `!self.checked_out` branch)
- `src/store/crud.rs:250-280` (`TaskStore::require_clean`, `!self.checked_out` branch)

Because `gix::Repository::attributes_only` reads `core.attributesFile` from `repo.config_snapshot()` rather than from the frozen `ConfigRecord` slice, caller `--worktree` or caller-branch `core.attributesFile` rules leak into prospective checkouts and task-store mutations, while target `includeIf` `core.attributesFile` rules (including external clean/smudge/process filters or unknown `working-tree-encoding` attributes) bypass ADR-0008's fail-closed refusal checks.

## Fix Approach

- Clone `opened.repo` and call `crate::discovery::apply_effective_config(&mut eval_repo, &records, env)?` in all five call sites (matching the existing pattern at `src/worktrees.rs:643-649` for `config_override: Some(_)` and `src/transactions.rs:1357-1365`) before calling `attributes_only`, `preflight_worktree_tree`, `materialize_worktree_with_frozen_config`, or `validate_mutation_filters`.
- In `add_detached_worktree_with_committer_and_config` / `add_detached_worktree_inner`, apply `frozen_config` unconditionally for both `Some` and `None` branches. Reuse a small local helper (such as `repo_with_effective_config`) if helpful without adding dependencies or splitting modules.
- Add integration tests in `tests/integration/worktrees.rs` and `tests/integration/store_mutations.rs` covering `[includeIf "onbranch:tasks"]` and `[includeIf "gitdir:..."]` `core.attributesFile` rules with external filters and unknown `working-tree-encoding`, as well as isolation from caller `config.worktree` `core.attributesFile`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
