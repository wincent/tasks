# TASKS-488: Make the task-history branch name configurable per user

Status: open

## Description

Add an optional task-history branch name to the user-level `config.yml` (`$XDG_CONFIG_HOME/tasks/config.yml` or `~/.config/tasks/config.yml`). Default to `tasks` so existing repositories and scripts keep working unchanged. Resolve this setting before loading the committed `.tasks.yml` from the chosen branch. This setting names the shared metadata branch, not the `task_branch_prefix` used for per-ticket implementation branches or the default merge destination.

- Accept a valid short local Git branch name, including names with slashes. Reject invalid names or names that collide with the implementation destination or reserved per-ticket branch names; prevent the metadata branch from being selected as a task topic or merge destination.
- Use the resolved name consistently for initialization and setup hints, checkout verification, metadata reads and writes, history, remote-tracking refs used for ticket-number allocation, and workflow checks. Preserve the existing worktree location and orphan-history requirement.
- Document how to join an existing store with a custom name and how to rename an existing store branch without losing history. If the configured branch is missing or the shared checkout is on a different branch, give actionable guidance rather than falling back to `tasks` or automatically fetching, switching, renaming, or resetting anything.
- Add integration coverage for the unchanged default and a custom branch name, including initialization, reads with and without a linked checkout, mutations, ticket-number allocation from remote-tracking history, and misconfiguration.
