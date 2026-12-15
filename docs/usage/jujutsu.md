# Colocated Jujutsu repositories

`tasks` works in colocated [Jujutsu (`jj`)](https://jj-vcs.github.io/jj/) repositories where `.git/` and `.jj/` live side by side at the repository root. `tasks` operates directly on `.git/` and uses Git linked worktrees (`tasks/` and `.agent-worktrees/<task>`) for task metadata and agent runs.

## Use `git` inside task worktrees

`jj` unconditionally walks ancestor directories to find `.jj/`. Running `jj` inside `tasks/` or `.agent-worktrees/<task>/` discovers the parent repository's `.jj/`, inspects or mutates the primary workspace's `@`, and ignores the task checkout.

- When you run commands manually inside `tasks/` or `.agent-worktrees/<task>/`, use `git`, not `jj`.
- When `tasks run`, `tasks go`, or `tasks pi` launches Pi in a colocated repository, `tasks` instructs Pi to use `git` (never `jj`) in the task checkout and sets `TASKS_VCS=git` in the child environment alongside `TASKS_ID` and `TASKS_NUMBER` so external skills or hooks can detect that the checkout uses Git.

## Ignore `.agent-worktrees/`

`tasks init` adds `/tasks/` to `.git/info/exclude`, but `tasks` does not automatically modify `.git/info/exclude` for `.agent-worktrees/`. Because `jj` snapshots untracked files that are not ignored by Git, exclude `.agent-worktrees/` so `jj` does not snapshot agent checkouts into `@`.

Add it to your global Git ignore file (such as `~/.config/git/ignore`):

```gitignore
.agent-worktrees/
```

Or exclude it per repository in `.git/info/exclude`:

```gitignore
/.agent-worktrees/
```

## Keep `jj log` clean and protect `tasks` history

Because `jj` imports Git refs as local bookmarks, `refs/heads/tasks` (an orphan branch) and `refs/heads/task/*` appear in `jj` by default. Add the following to `.jj/repo/config.toml` to mark `tasks` immutable and hide its orphan history from default `jj log` output:

```toml
[revset-aliases]
'immutable_heads()' = 'builtin_immutable_heads() | present(tasks) | present(tasks@origin)'

[revsets]
log = '(present(@) | ancestors(immutable_heads().., 2) | present(trunk())) ~ ::present(tasks)'
```

## Update `@` after `tasks merge`

`jj` keeps `.git/HEAD` detached at `@-`. When `tasks merge` (including auto-merge at the end of `tasks run`) merges a task into a local topic branch such as `main`, Git has no attached checkout for that branch, so `tasks` updates `refs/heads/<topic>` directly without mutating your Jujutsu working copy and prints a hint.

To base your working copy on the merged branch, run:

```sh
jj new main
```

Or rebase existing uncommitted work onto it:

```sh
jj rebase -d main
```

Replace `main` with the task's target branch when merging into a non-default topic.

## Caveats

- **Avoid `jj git push --all`**: `jj` imports `refs/heads/task/*` as local bookmarks, so `jj git push --all` will push temporary task branches to your remote. Push specific bookmarks instead (for example, `jj git push -b main`).
- **Do not rewrite `tasks` in `jj`**: Never rebase, squash, or rewrite commits on the `tasks` bookmark in `jj`; doing so breaks the orphan branch's independent task history. Marking `tasks` and `tasks@origin` immutable in `immutable_heads()` helps prevent accidental rewrites.
- **Secondary `jj` workspaces are not `tasks` discovery roots**: Workspaces created with `jj workspace add` contain only `.jj/` and have no `.git` directory or gitfile, so `tasks` cannot discover the repository from inside them. Run `tasks` from the primary colocated repository or from a Git linked worktree.
