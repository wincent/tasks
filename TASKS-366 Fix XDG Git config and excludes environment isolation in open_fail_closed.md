# TASKS-366: Fix XDG Git config and excludes environment isolation in open_fail_closed

Status: active

## Description

Split from `TASKS-360` (#1) and deduplicated with `TASKS-361` (#1) (audits at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `src/discovery.rs:1184-1206` (`open_fail_closed`)
- `src/inspect.rs:464-471`, `src/inspect.rs:508-515`
- `tests/checkout_worktree_sh_parity.rs:226-305` (`test_primary_checkout_detection_and_bare_in_dot_git_parity`)

## Problem

Two coupled permission/environment defects in `open_fail_closed` (`src/discovery.rs:1184-1206`) break XDG Git config handling and host test isolation:

1. `open_fail_closed` sets `perms.config.git = false` unconditionally. In `gix` 0.91.0, `perms.config.git` controls `Source::Git` (`$XDG_CONFIG_HOME/git/config` or `~/.config/git/config`), not the Git installation config (`perms.config.git_binary`). As a result, `opened.effective_records` loads XDG Git config, but `opened.repo` silently ignores settings such as `core.excludesFile`, `core.attributesFile`, `merge.renormalize`, `diff.renames`, and `merge.conflictStyle`.
2. `open_fail_closed` starts from `gix::open::Options::isolated()` and replaces permissions with `gix::open::Permissions::all()`, leaving `perms.env` enabled for the host process environment. When `gix::Repository::excludes()` loads default global ignore rules, it reads the host process's real `~/.config/git/ignore` instead of `DiscoveryEnv`. This masked a bug in `tests/checkout_worktree_sh_parity.rs:226-305`, which creates `.agent-worktrees/ex-2-linked` inside `primary-repo` without ignoring it and fails deterministically (`worktree is dirty`) when run with empty `HOME` and `XDG_CONFIG_HOME`.

## Fix Approach

- In `open_fail_closed`: when `env.git_config_global.is_some()`, keep `perms.config.git = false` (avoiding duplicate loads) and enable `perms.config.user` only when non-empty and not `/dev/null`; when `env.git_config_global.is_none()`, set `perms.config.git = env.home.is_some() || env.xdg_config_home.is_some()` and `perms.config.user = env.home.is_some()`.
- Isolate `gix` environment and default excludes lookups in `open_fail_closed` to reflect `DiscoveryEnv` (restricting host `perms.env` / wiring `core.excludesFile` according to `DiscoveryEnv` when isolated) so `opened.repo` never reads host `~/.config/git/ignore` when `DiscoveryEnv` specifies an isolated or empty home/XDG environment.
- In `tests/checkout_worktree_sh_parity.rs:235-245`, add `.agent-worktrees/` to `.git/info/exclude` (or place `linked2` outside `repo_dir`).
- Add a regression test verifying that a setting such as `core.excludesFile` placed exclusively in `$XDG_CONFIG_HOME/git/config` is observed by both `opened.effective_records` and `opened.repo` / `status_and_index_audit`, and verify `checkout_worktree_sh_parity` passes under clean empty `HOME` and `XDG_CONFIG_HOME`.

## Verification

- `env -u HOME -u XDG_CONFIG_HOME cargo test --test checkout_worktree_sh_parity` (and with temporary empty `HOME`/`XDG_CONFIG_HOME`)
- `bin/test`
- `bin/vet`
- `bin/check-format`
