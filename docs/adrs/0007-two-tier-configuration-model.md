# ADR-0007: Two-tier configuration model

## Status

Accepted.

## Context

`tasks` needs two fundamentally different kinds of configuration: shared project settings that must agree across every worktree and clone of a repository (such as the ticket prefix and default implementation branch), and personal preferences that belong to a single developer's machine (such as model aliases and terminal status reporting).

Originally, `.tasks.yml` lived on `refs/heads/main`. That coupled repository metadata to a specific implementation branch and created a chicken-and-egg problem as soon as repositories needed a configurable `default_target_branch`: `tasks` could not read `main` to learn that the repository's primary branch was not `main`. At the same time, user-level preferences had no home outside the repository, and adopting a general-purpose YAML library would conflict with [ADR-0005](0005-minimize-dependency-footprint.md).

## Decision

Split configuration into two explicit tiers with distinct storage locations, scopes, and override semantics, parsed by a strict, dependency-free UTF-8 YAML subset.

### Shared repository configuration on `refs/heads/tasks`

Store repository-level configuration in `.tasks.yml` at the committed tip of `refs/heads/tasks` rather than on any implementation branch.

- `refs/heads/tasks` is already a fixed, orphan, worktree-independent branch shared across clones, so storing `.tasks.yml` there decouples project configuration from implementation branches and avoids dirty-worktree ambiguity.
- Support `prefix` (required), `default_target_branch` (optional, defaulting to `main`), and `task_branch_prefix` (optional, defaulting to `task/`). Validate `default_target_branch` with the same destination rules as a topic branch (valid local branch name, no `refs/` prefix, not `tasks`, no collision or directory/file conflict with `task_branch_prefix` or its reserved task branches, and non-symbolic when resolved).
- Allow `tasks init` to bootstrap before `.tasks.yml` is committed on `refs/heads/tasks` (defaulting the orphan-history independence check to `main` when absent) so new repositories can create an empty orphan `refs/heads/tasks`, initialize the `tasks/` checkout, and commit `tasks/.tasks.yml`. Commands that require `prefix` fail cleanly with setup instructions until `.tasks.yml` is committed.
- Do not maintain a dual-location fallback to `refs/heads/main`. Keep the store branch reference centralized so a future repository-level Git config override (such as `tasks.storeBranch`, evaluated from shared repository config rather than worktree-scoped `HEAD`) can relocate both `.tasks.yml` and tickets without changing `.tasks.yml` itself.

### Personal user configuration in XDG `config.yml`

Store personal preferences in `$XDG_CONFIG_HOME/tasks/config.yml` when `XDG_CONFIG_HOME` is an absolute path, or `~/.config/tasks/config.yml` otherwise.

- Keep the file optional: missing files or empty settings are valid defaults, while unreadable or malformed files fail explicitly before mutating task, worktree, or session state.
- Reserve user configuration for machine- or user-specific behavior such as `models.aliases` and `terminal.status`. Where per-invocation or per-session overrides exist (such as `--model` or `TASKS_TERMINAL_STATUS`), apply explicit precedence: CLI flag or nonempty environment override > `config.yml` > built-in default.
- Provide `tasks config` as a read-only command (usable outside a Git repository) that validates user configuration and prints normalized, sorted YAML so users can inspect what `tasks` actually parsed.

### Strict dependency-free YAML subset

Parse both `.tasks.yml` and `config.yml` with strict, in-repo UTF-8 parsers rather than adding a third-party YAML dependency ([ADR-0005](0005-minimize-dependency-footprint.md)).

- Accept only the documented subset of space-indented block mappings, plain or quoted scalars, blank lines, and `#` comments.
- Reject unknown keys, duplicate keys, invalid UTF-8, and raw C0/C1 control characters. Require regular files for both tiers with distinct symlink semantics: `.tasks.yml` on `refs/heads/tasks` rejects symlinks (and other non-regular tree entries), while user-level XDG `config.yml` follows symlinks to regular files (for dotfile setups) and rejects non-regular targets (such as FIFOs, directories, sockets, and devices) as well as oversized files.

## Consequences

Repositories whose primary branch is not `main` work without special flags, and repository configuration no longer pollutes implementation branch history or breaks across feature branches. Developers can configure personal aliases and terminal behavior without touching tracked repository files.

The trade-offs are a one-time manual move for pre-`v0.3.0` repositories that kept `.tasks.yml` on `main`, and the discipline of keeping configuration schemas small and explicit enough that the strict in-repo YAML parser remains simple and well-tested.
