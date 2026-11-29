# TASKS-118: Streamline `tasks go` help

Status: merged

## Description

Current:

```
Usage: tasks go TITLE [--model MODEL] [--topic BRANCH]

Create and run a task from its title alone.

Quote a title that contains spaces. Create a task with "None provided." as its
description, then run Pi non-interactively and merge successful work into the
recorded topic (default_target_branch, or main by default). Pi must be on PATH.
To run an existing task, use `tasks run NUMBER`.

Options:
  --model MODEL    Override Pi's model for this launch, including on resume.
                   Uses Pi syntax (e.g. openai-codex/gpt-6.2-sol:high) or an
                   alias from $XDG_CONFIG_HOME/tasks/config.yml (default:
                   ~/.config/tasks/config.yml) under models.aliases. Append
                   :THINKING to an alias to set or override its thinking
                   level. If omitted, Pi chooses the default for new sessions
                   or tries to restore the previous model on resume.
  --topic BRANCH    Record a local branch to start from and merge into.
                    If missing, create it from the default target branch on
                    first launch.

When stdout is a terminal inside tmux, emits OSC 7501 status updates unless
disabled via terminal.status in config.yml or TASKS_TERMINAL_STATUS
(true/1/on, false/0/off; env overrides config).
```

Desired:

```
Usage: tasks go TITLE [--model MODEL] [--topic BRANCH]

Create and run a task from its title alone.

Quote a title that contains spaces. Create a task with "None provided." as its
description, then run Pi non-interactively and merge successful work into the
recorded topic (default_target_branch, or main by default).
To run an existing task, use `tasks run NUMBER`.

Options:
  --model MODEL    Override Pi's model for this launch, including on resume.
                   Uses Pi syntax (e.g. openai-codex/gpt-6.2-sol:high) or an
                   alias from $XDG_CONFIG_HOME/tasks/config.yml (default:
                   ~/.config/tasks/config.yml) under models.aliases. Append
                   :THINKING to an alias to set or override its thinking
                   level. If omitted, Pi chooses the default for new sessions
                   or tries to restore the previous model on resume.
  --topic BRANCH    Record a local branch to start from and merge into.
                    If missing, create it from the default target branch on
                    first launch.
```

Note that, I believe, this removes the last usage of `terminalStatusHelp`. If you can confirm that to be true, you should remove it.
