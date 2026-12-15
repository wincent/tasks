# TASKS-577: Support ergonomic coexistence with colocated Jujutsu repositories

Status: active

## Description

### Context

Using `tasks` in a colocated Jujutsu repository (`.git/` and `.jj/` side by side in the repository root) mostly works at the Git storage layer because `tasks` uses `gix` directly on `.git` and `jj` auto-imports Git refs, but there are several sharp edges:

- **`.jj` parent-traversal footgun in task worktrees**: `tasks` creates Git linked worktrees inside `scope = parent(common_dir)` (`<repo>/tasks` and `<repo>/.agent-worktrees/<task>`), enforced by `src/cli/workflow/launch.rs` so sandboxes grant access to `.git/`, `AGENTS.md`, and the checkout. Because `jj` unconditionally walks ancestor directories for `.jj/` (and has no `GIT_CEILING_DIRECTORIES` equivalent), running `jj` inside `.agent-worktrees/<task>/` or `tasks/` discovers `<repo>/.jj/`, inspects or mutates the primary workspace's `@`, and ignores the task checkout. This is especially hazardous for launched Pi agents that probe `jj` to decide between `git` and `jj` commit workflows, leaving the task worktree dirty or without commits on `refs/heads/task/...` and causing `tasks` to mark the run `blocked`.
- **Detached `HEAD` on merge**: `jj` keeps `.git/HEAD` detached at `@-`, so `find_destination_checkout_once` in `src/cli/workflow/merge.rs` returns `None`. `tasks merge` advances `refs/heads/<topic>` directly without touching the primary working copy, leaving the user's `jj` `@` on the old parent commit with no indication that they need to move `@`.
- **`jj log` and bookmark noise**: `jj` imports `refs/heads/tasks` (an orphan branch) and `refs/heads/task/*` as mutable local bookmarks, cluttering default `jj log` output and risking unintended pushes via `jj git push --all`.

### Desired behavior

Implement lightweight, zero-subprocess coexistence (Tier 1: keep Git linked worktrees as the task execution mechanism while making `tasks` `jj`-aware):

- **Fail-closed colocated `.jj` detection**: Add a helper that checks for a colocated `.jj/` directory at the repository container (`parent(common_dir)/.jj`) using ADR-0008 trust-boundary checks (real directory, `O_NOFOLLOW` / `symlink_metadata`, not a symlink or regular file, owned by the current user). Do not trigger in plain Git repos or bare + worktrees layouts where `.jj/` does not sit as an ancestor of the task checkout.
- **Guard launched agents against `.jj` parent traversal**: When launching Pi (`tasks run` and interactive `tasks launch`) into a task worktree whose ancestor container has a colocated `.jj/`, extend `launch_prompt` in `src/cli/workflow/launch.rs` to state explicitly that this checkout is a Git linked worktree (not a Jujutsu workspace) and that the agent must use `git` -- never `jj` -- for status, diffs, and commits because `jj` would walk up into the parent repository's `.jj/`. Also pass `TASKS_VCS=git` in the child environment alongside `TASKS_ID` and `TASKS_NUMBER` so external skills or hooks can detect that a task checkout uses Git.
- **Post-merge working-copy hint**: When `tasks merge` (including auto-merge at the end of `tasks run`) publishes to `refs/heads/<topic>` with no matched destination checkout (`find_destination_checkout` returns `None`) in a colocated `.jj/` repository, print a concise hint noting that the local Git branch was updated without moving the Jujutsu working copy (for example, suggesting `jj new <topic>` or `jj rebase -d <topic>`). Do not automatically run `jj` or mutate `@`.
- **Documentation (and optional `tasks init` pointer)**: Document colocated Jujutsu setup and caveats under `docs/usage/` (linked from `docs/usage/getting-started.md`), covering:
  - Excluding `.agent-worktrees` in global Git ignore (such as `~/.config/git/ignore`) or `.git/info/exclude` if desired, rather than having `tasks` auto-mutate `.git/info/exclude` for `.agent-worktrees/`.
  - Recommended `.jj/repo/config.toml` settings to keep `jj log` clean (excluding `::tasks` from `revsets.log` or marking `tasks` / `tasks@origin` immutable in `revset-aliases."immutable_heads()"`).
  - Avoiding `jj git push --all` (which pushes `task/*` bookmarks) and avoiding rebasing or rewriting `tasks` in `jj` (which breaks orphan history independence).
  - Note that secondary `jj` workspaces (`jj workspace add`) have no `.git` and cannot be used as `tasks` discovery roots.
  - Optionally print a brief pointer to this guidance from `tasks init` when a colocated `.jj/` directory is present.

### Non-goals

- Do not add `jj-lib` or shell out to the `jj` binary (preserve ADR-0005 and ADR-0013).
- Do not replace Git linked worktrees with `jj workspace add` or teach `src/discovery.rs` to discover repositories from secondary `jj` workspaces.
- Do not auto-add `/.agent-worktrees/` to `.git/info/exclude`.

### Testing

- Add unit tests for fail-closed colocated `.jj/` detection covering: real directory owned by the current user, absent `.jj`, regular file at `.jj`, symlink at `.jj`, and a bare + worktrees container without a top-level `.jj/`.
- Add unit and/or integration tests (in `src/cli/workflow/launch.rs` and `tests/integration/launch_lifecycle.rs` or `tests/integration/pi_launcher_workflows.rs`) verifying that the Git-not-`jj` instruction and `TASKS_VCS=git` appear when a colocated `.jj/` is present at the container root and are omitted (for the `.jj` prompt warning) in plain Git repos.
- Add integration tests (in `tests/integration/merge.rs`) verifying that `tasks merge` in a simulated colocated `.jj/` repository with detached `HEAD` (a real `.jj/` directory with `.jj/.gitignore` containing `/*`) succeeds cleanly and prints the post-merge `jj` hint, while a plain Git repo with detached `HEAD` does not print the `jj` hint.
- Keep all tests independent of an installed `jj` binary so CI remains deterministic and isolated (ADR-0011).
