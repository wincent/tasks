# TASKS-115: Teach `tasks run` to take multiple task numbers

Status: merged

## Description

To facilitate carrying out work in serial, we want to be able to do something like:

```
tasks run 109 110 111 112 113 114
```

Semantically, this would mean:

- Run these tasks in order, one at a time.
- Stop on the first task that needs attention (eg. because of a merge conflict, or any other blocker).
- Reject `--no-merge` with a usage error if multiple task numbers are given. (For serial additive work without merging to `main`, use `--topic BRANCH` on the tasks instead.)
- Reject `--worktree` with a usage error if multiple task numbers are given (since `--worktree` selects an existing checkout for a single task branch).
- Continue to support the `--model` switch.
- If passed `--prompt`, the extra prompt text should be passed to each of the per-task runs.

Mental model for this feature is basically equivalent to one `tasks run` after another (ie. each task run gets a fresh agent session), until something blocks us from proceeding.
