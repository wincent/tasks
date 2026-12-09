# TASKS-402: Allow mutating task commands from bare-in-.git worktree container roots

Status: active

## Description

Allow mutating task commands (`init`, `create`, `comment`, `close`, `edit`, `archive`, `unarchive`, write-mode `store`, and `go`) to run from the container root of a bare-in-`.git` worktree layout (for example, `repo/` containing a bare `repo/.git` with `core.bare = true` alongside sibling linked worktrees such as `repo/main`).

Currently, `require_implementation_worktree` in `src/cli/mod.rs` rejects any invocation where `opened.work_dir.is_none() || (opened.git_dir == opened.common_dir && opened.repo.is_bare())` with `tasks: run task commands from an implementation worktree`. That check blocks the container root `repo/`, forcing users to `cd` into an unrelated sibling worktree just to create or launch a task.

In a bare-in-`.git` container layout, every path managed by `tasks` is already anchored to `opened.common_dir.parent()` (`repo/`):

- `TaskStore::location` (`src/store/bootstrap.rs`) resolves to `repo/tasks`.
- `planned_worktree_parent` (`src/cli/workflow/worktrees.rs`) resolves to `repo/.agent-worktrees`.
- Pi checkout confinement `scope` (`src/cli/workflow/launch.rs`) resolves to `repo/`.
- State storage resolves to `repo/.git/tasks-state`.

Meanwhile, `tasks run`, `tasks pi`, `tasks merge NUMBER`, `tasks cleanup`, `tasks status`, `tasks worktree`, `tasks sh`, and `tasks tail` already omit `require_implementation_worktree` and work from the container root, and workflow helpers already guard `!opened.repo.is_bare()` so the container root is not mistaken for a primary checkout.

## Scope

- Update `require_implementation_worktree` (and rename/document it as appropriate) in `src/cli/mod.rs` so it allows:
  - Normal primary and linked worktrees.
  - Bare-in-`.git` container roots where `opened.work_dir.is_some()` and `opened.common_dir.file_name() == Some(".git")` (and `opened.git_dir == opened.common_dir`), matching the `.git` exemption in `is_implicit_git_directory` (`src/discovery.rs`).
- Continue rejecting:
  - Traditional bare repositories (such as `repos/example.git/`, where `opened.work_dir.is_none()` and `common_dir.parent()` would point outside the repository to `repos/`).
  - Invocations run from inside a `.git` directory itself (`opened.work_dir.is_none()`).
- Audit all mutating/launching commands (including `go`, `run`, `pi`, `merge`, `cleanup`, `init`, `create`, `comment`, `close`, `edit`, `archive`, `unarchive`, and write-mode `store`) for consistency across bare-in-`.git` container roots, traditional bare repositories, and inside-`.git` directories, as well as edge cases such as relative path display, commit signing working directory, `config.worktree` isolation, and `safe.bareRepository = explicit`.
- Update existing bare-in-`.git` container-root assertions in `tests/integration/store_mutations.rs` and add integration coverage for `go` / mutating commands from a bare-in-`.git` container root while verifying that traditional bare repositories and inside-`.git` invocations still fail closed with exit status 1.

## Verification

- Run `bin/check-format`, `bin/vet`, and `bin/test`.
- Verify integration tests cover `init`, `create`, `comment`, `close`, `edit`, `archive`, `unarchive`, write-mode `store`, and `go` from a bare-in-`.git` container root, and continue rejecting traditional bare repositories and `.git/` directories.
