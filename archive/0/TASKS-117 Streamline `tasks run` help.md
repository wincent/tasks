# TASKS-117: Streamline `tasks run` help

Status: merged

## Description

Current:

```
Usage: tasks run NUMBER [NUMBER ...] [--no-merge] [--model MODEL]
                 [--prompt TEXT] [--worktree PATH]

Run Pi non-interactively and merge into the recorded topic.

Uses a separate checkout and resumes the saved Pi session when available.
If interrupted, run the same task again to continue. Pi must be on PATH.
Fresh checkouts start from the recorded topic (default_target_branch, or main
by default). A successful run merges clean, committed work there without
pushing.

When given multiple task numbers, runs them in order one at a time with a
separate Pi session for each, stopping at the first task that needs attention.

Options:
  --model MODEL    Override Pi's model for this launch, including on resume.
                   Uses Pi syntax (e.g. openai-codex/gpt-6.2-sol:high) or an
                   alias from $XDG_CONFIG_HOME/tasks/config.yml (default:
                   ~/.config/tasks/config.yml) under models.aliases. Append
                   :THINKING to an alias to set or override its thinking
                   level. If omitted, Pi chooses the default for new sessions
                   or tries to restore the previous model on resume.
  --no-merge       Keep the work for review. Use `tasks merge NUMBER` later.
                   Single task only; use `--topic BRANCH` for serial work.
  --prompt TEXT    Append instructions to Pi for this run only.
                   Use --prompt=TEXT if TEXT looks like an option.
  --worktree PATH  Select an existing checkout for this task.
                   Single task only.

When stdout is a terminal inside tmux, emits OSC 7501 status updates unless
disabled via terminal.status in config.yml or TASKS_TERMINAL_STATUS
(true/1/on, false/0/off; env overrides config).
```

Desired:

```
Usage: tasks run NUMBER [NUMBER ...] [--no-merge] [--model MODEL]
                 [--prompt TEXT] [--worktree PATH]

Run Pi non-interactively and merge into the recorded topic.

Uses a separate checkout and resumes the saved Pi session when available.
If interrupted, run the same task again to continue. Fresh checkouts
start from the recorded topic (default_target_branch, or main by default).
A successful run merges clean, committed work there without pushing.

When given multiple task numbers, runs them in order one at a time with a
separate Pi session for each, stopping at the first task that needs attention.

Options:
  --model MODEL    Override Pi's model for this launch, including on resume.
                   Uses Pi syntax (e.g. openai-codex/gpt-6.2-sol:high) or an
                   alias from $XDG_CONFIG_HOME/tasks/config.yml (default:
                   ~/.config/tasks/config.yml) under models.aliases. Append
                   :THINKING to an alias to set or override its thinking
                   level. If omitted, Pi chooses the default for new sessions
                   or tries to restore the previous model on resume.
  --no-merge       Keep the work for review. Use `tasks merge NUMBER` later.
                   Single task only; use `--topic BRANCH` for serial work.
  --prompt TEXT    Append instructions to Pi for this run only.
                   Use --prompt=TEXT if TEXT looks like an option.
  --worktree PATH  Select an existing checkout for this task.
                   Single task only.
```
