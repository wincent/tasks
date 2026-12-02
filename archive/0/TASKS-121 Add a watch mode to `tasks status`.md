# TASKS-121: Add a watch mode to `tasks status`

Status: merged

## Description

`tasks status` currently prints something like:

```
EX-100  active  Task title here
  Checkout: /home/user/projects/example/.agent-worktrees/ex-100-492215883
  Session: /home/user/.pi/agent/sessions/dev.wincent.tasks/4856b67b-78c0-4dc6-ae83-0267dbc2447b.jsonl
```

Teach it a `--watch` switch that can be used to monitor this info in an ongoing way. There is already `tasks tail` which can see what's happening in an individual tasks. `tasks status --watch` can be useful for watching multiple tasks executing in parallel.

Behavior:

- Require an interactive terminal (exit with an error if this is not the case).
- Below `Checkout:` and `Session:`, add `Last activity ($time): $activity`:
  - `$time` should be a duration of the form "1.5s" for durations under 30 seconds, and it should update every 0.1 seconds; for durations 30 seconds and over, it should update every second, and should be formatted as "30s" (ie. whole seconds only). This duration should reflect the time since the activity was initiated.
  - `$activity` should be a 1-line description of the activity, of the same kind shown in `tasks tail`; a non-exhaustive list of examples is:
    - "Running bash..."
    - "Running codemode..."
    - "Running read..."
    - "Running edit..."
    - "Running write..."
    - "bash reported an error (see `tasks tail`)."
    - "Implemented EX-100 on branch `task/ex-100-492215883` in commit `deadbeef`.
