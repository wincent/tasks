# TASKS-578: Emit relative paths in `tasks cleanup` output

Status: open

## Description

When running `tasks cleanup --apply`, we emit messages like these:

```
Keep /absolute/path/to/project/.agent-worktrees/project-571-945057663: PROJECT-571 already has a running agent or task operation: /absolute/path/to/project/.agent-worktrees/project-571-945057663
Keep branch task/tasks-571-945057663: PROJECT-571 already has a running agent or task operation: /absolute/path/to/project/.agent-worktrees/tasks-571-945057663
```

If `tasks` is running from `/absolute/path/to/project`, then messages could be simplified to:

```
Keep .agent-worktrees/project-571-945057663: PROJECT-571 already has a running agent or task operation: .agent-worktrees/project-571-945057663
Keep branch task/tasks-571-945057663: PROJECT-571 already has a running agent or task operation: .agent-worktrees/tasks-571-945057663
```

ie. any path that has a slash in it can non-ambiguously be interpreted as a relative path (ie. we can say `.agent-worktrees/project-571-945057663` and have it unambiguously mean the same as `./.agent-worktrees/project-571-945057663`), so we should render it as such in user-visible output.

Alternatively, we could simplify the absolute paths by replacing the prefix which corresponds to `$HOME/` with `~/`, which is something we're already doing in user-visible output in places like `tasks status`:

```
PROJECT-571  active (26m48s, pid 11979)  Do something with something
  Checkout: ~/code/project/.agent-worktrees/tasks-571-945057663
  Session: ~/.pi/agent/sessions/dev.wincent.tasks/63c94f77-d27b-4dc3-a744-42b8f291176c.jsonl
  Last activity (6.8s): Finished read.
```
