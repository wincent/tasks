# TASKS-578: Use relative and ~-abbreviated paths in human-facing CLI output

Status: blocked

## Description

When running `tasks cleanup --apply`, we currently emit raw absolute paths like:

```
Keep /absolute/path/to/project/.agent-worktrees/project-571-945057663: PROJECT-571 already has a running agent or task operation: /absolute/path/to/project/.agent-worktrees/project-571-945057663
Keep branch task/tasks-571-945057663: PROJECT-571 already has a running agent or task operation: /absolute/path/to/project/.agent-worktrees/tasks-571-945057663
```

If `tasks` is running from `/absolute/path/to/project`, those lines can be simplified to:

```
Keep .agent-worktrees/project-571-945057663: PROJECT-571 already has a running agent or task operation: .agent-worktrees/project-571-945057663
Keep branch task/tasks-571-945057663: PROJECT-571 already has a running agent or task operation: .agent-worktrees/tasks-571-945057663
```

## Path display rule

Introduce a shared human-facing path formatter that combines relative paths and `$HOME` abbreviation:

1. If the target path is a strict descendant of `cwd` (no leading `..`), emit it relative to `cwd`. Any multi-component relative path already contains `/` and is unambiguously relative (for example `.agent-worktrees/project-571-945057663`), so omit a leading `./`; if the relative path is a single component with no `/`, prefix `./` so it still reads unambiguously as a path. Handle symlinked `cwd`/target paths cleanly (similar to `path_relative_to` and `HomeAbbreviator`).
2. Otherwise (paths outside `cwd`, such as Pi sessions under `~/.pi/...`, custom checkouts outside the repo, or invocations from a subdirectory), fall back to `HomeAbbreviator` (`~` / `~/...`), leaving paths outside `$HOME` (such as `/tmp/...`) as full absolute paths.

For example, when invoked from `~/code/project`:

- Worktree inside the repo: `.agent-worktrees/project-571-945057663`
- Run log inside `.git`: `.git/tasks/run-571.log`
- Pi session: `~/.pi/agent/sessions/dev.wincent.tasks/63c94f77-d27b-4dc3-a744-42b8f291176c.jsonl`
- Custom worktree outside `$HOME`: `/tmp/custom-wt`

## Commands and messages to update

- `tasks cleanup` (`src/cli/workflow/cleanup.rs`): worktree labels (`Keep ...`, `Removed ...`, `Would remove ...`), branch reservation messages (`ReservationKind::err`: `still checked out at ...`, `rebase at ...`, `bisect at ...`), and other user-facing keep/skip reasons referencing checkout paths.
- Lock contention errors (`task_lock_busy_error` in `src/cli/workflow/sessions.rs`): `<ID> already has a running agent or task operation: <worktree>`, which supplies the second path in `tasks cleanup` output as well as lock errors in `run`, `pi`, `merge`, `archive`, `edit`, `comment`, and `close`.
- `tasks run`, `tasks pi`, and `tasks go` (`src/cli/workflow/launch.rs`): startup banner (`Checkout:`, `Session:`) and completion summary lines (`Checkout: ...; session: ...`).
- `tasks run --background` and `tasks go --background` (`src/cli/workflow/detached.rs`): `print_detached_launch` (`Checkout:`, `Session:`, `Log:`).
- `tasks run --parallel` (`src/cli/workflow/parallel.rs`): blocked/failed task summary (`Log:`).
- `tasks merge` (`src/cli/workflow/merge.rs`): `Kept checkout <path>: ...`, `Kept temporary merge checkout <path>: ...`, stale-metadata notice (`Checkout: ...; session: ...`), and merge conflict instructions (`In <where_str>, merge <topic>, ...`). Note: avoid persisting a `cwd`-relative path into the saved blocked reason in claim state, since `tasks status` may later read that reason from a different working directory.
- `tasks tail` (`src/cli/mod.rs`): stderr header `Following <session_path> (Ctrl-C stops the viewer)`.
- `tasks list --verbose` and `tasks search --verbose` (`src/cli/mod.rs`): text output currently relativizes `Worktree:` while leaving `Pi session:` as a raw absolute path; apply the shared formatter to human text output while leaving `--json` unchanged.
- `tasks status` and `tasks status --watch` (`src/cli/workflow/status.rs`, `src/cli/workflow/watch.rs`): migrate from `HomeAbbreviator`-only to the shared formatter so `Checkout:` shortens to a relative path when run from the repo root while `Session:` remains `~/.pi/...` (keeping `tasks status --json` unchanged).

## Places to intentionally leave alone

- JSON output (`tasks status --json`, `tasks list --json`, `tasks search --json`): keep full/unabbreviated paths for programmatic consumers.
- Scripted stdout-is-a-path outputs: non-TTY `write_task_result` (`create`, `edit`, `comment`, `close`, `archive`, `unarchive` in `src/terminal.rs`) and `tasks init` (`src/cli/mod.rs`) must not emit `~`, because shells do not expand `~` inside quoted variable/command substitutions such as `cd "$(tasks init)"`. `tasks worktree` and `tasks store` (`src/cli/mod.rs`) already emit `path_relative_to(&path, &ctx.cwd)`, which works in both interactive and scripted use.
- Editor draft retention notice (`draft retained at ...` in `src/cli/workflow/editor.rs`): typically lives under `$TMPDIR`, where an absolute path is clearest anyway (and the hybrid rule naturally leaves it absolute).
- Low-level I/O, Git, and storage diagnostic errors (`src/store/`, `src/safe_fs.rs`, `src/worktrees.rs`, etc.): keep full paths for debugging and avoid threading `cwd`/`HOME` into storage internals.
