# Configuration

`tasks` reads shared settings from `.tasks.yml` on the repository's `tasks` branch and personal settings from your user-level `config.yml`.

## Repository configuration

Commit `.tasks.yml` at the root of the `tasks` branch (`refs/heads/tasks`), not on your implementation branch. If you use the checkout created by `tasks init`, the file is `tasks/.tasks.yml` relative to your main checkout. See [Getting started](getting-started.md) for setup instructions.

```yaml
prefix: DEMO
default_target_branch: main # optional; defaults to main
task_branch_prefix: task/ # optional; defaults to task/
```

- `prefix` (required): the task ID prefix, such as `DEMO` for `DEMO-1`. Use uppercase ASCII letters and digits, starting with a letter, without the dash. If the project already has tasks, keep its existing prefix.
- `default_target_branch` (optional, defaults to `main`): the local implementation branch used when a task has no `Topic:` header. Set it to another branch (for example, `master`) if needed.
- `task_branch_prefix` (optional, defaults to `task/`): the prefix for task branches. Values not ending with `/` or `-` get a trailing `/` (for example, `alice` becomes `alice/`, `alice-` stays `alice-`, and `team/alice` becomes `team/alice/`), preserving configured case while lowercasing the task prefix (for example, `Alice/demo-1`). Empty values (`""`), `refs/` prefixes and `tasks`/`tasks/...` (case-insensitively; `tasks-` is allowed), invalid Git branch names, and conflicts with `default_target_branch` are rejected. Destination branches (`Topic:` and `default_target_branch`) are checked case-insensitively: when `task_branch_prefix` is omitted or normalizes case-insensitively to `task/`, `task` and `task/...` are reserved; custom prefixes allow sibling branches such as `alice/my-feature` and reserve only matching task branches (`alice/demo-1`, `alice/demo-1-...`) and branch-path conflicts (`alice`, `alice/demo-1/...`). Only branches under the configured prefix are matched; changing `task_branch_prefix` does not fall back to earlier `task/` branches.

## User configuration

Use `$XDG_CONFIG_HOME/tasks/config.yml` when `XDG_CONFIG_HOME` is an absolute path, or `~/.config/tasks/config.yml` otherwise. This file is optional and supports [model aliases](model-aliases.md) (`models.aliases`) and [terminal status reporting](#terminal-status) (`terminal.status`).

Run `tasks config` to display the parsed user configuration. It prints nothing if the file is missing or has no configured settings, and exits with an error if it cannot read or parse the file.

`config.yml` accepts a strict UTF-8 YAML subset: space-indented block mappings under `models.aliases` and `terminal.status`, plain or single/double-quoted keys and scalar values, blank lines, and `#` comments.

### Terminal status

For foreground non-interactive runs (`tasks run` and `tasks go` without `--background`, not `tasks pi`) and status watching (`tasks status --watch`), `tasks` emits OSC 7501 program status updates wrapped in tmux DCS passthrough when stdout is a terminal, `TMUX` is nonempty, and `TERM` is not `dumb`.

To disable (or explicitly enable) OSC 7501 status emission in `config.yml`, set `terminal.status`:

```yaml
terminal:
  status: false
```

- Accepted values (case-insensitive): `true`, `1`, `on` (enable) and `false`, `0`, `off` (disable). Empty or unrecognized values in `config.yml` fail with a parse error.
- Precedence: nonempty `TASKS_TERMINAL_STATUS` > `terminal.status` in `config.yml` > default (`true`). `TASKS_TERMINAL_STATUS` accepts the same boolean values (empty or unset falls back to `config.yml`; an invalid nonempty value fails with an error).
- `tasks config` renders `terminal.status` (normalized to `true` or `false`) only when explicitly set in `config.yml`.
- Enabling terminal status never bypasses the command and terminal gating above.
