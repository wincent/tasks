# TASKS-310: Close CLI behavioral parity gaps with Go main on rust branch

Status: merged
Topic: rust

## Description

Address Medium CLI parity gaps in src/cli/mod.rs and src/cli/workflow.rs compared to Go main:

1. **tasks init on empty orphan branch:** Allow tasks init to check out an existing empty orphan refs/heads/tasks branch that does not yet contain .tasks.yml (matching docs/usage/getting-started.md).
2. **ProgramStatus configuration & gating:** Wire UserConfig::resolve_terminal_status (honoring terminal.status and TASKS_TERMINAL_STATUS), emit OSC 7501 on foreground run/go/status --watch rather than CRUD/--background commands, and gate on stderr TTY when writing to stderr.
3. **Deferred Topic: branch creation & rerun-after-merge:** In ensure_task_worktree, create a missing custom Topic: branch from default_target_branch on demand and handle rerun-after-merge branch reset (ADR-0009).
4. **archive, sh, hooks, status, go, and list parity:**
   - Prompt on TTY for tasks archive --query and hold task-<n>.lock when archiving numbered tasks.
   - Propagate child exit codes verbatim from tasks sh and hold a shared checkout-use lock.
   - Support symlinked Git hooks and /bin/sh ENOEXEC fallback in run_hook_if_present.
   - Probe merge.lock read-only in build_status_report without creating state files, avoid abbreviating ~ in status --json, and preserve full status metadata.
   - Validate --topic and task record format before committing in cmd_go.
   - Reject passing both positional status and --status in cmd_list, and include checkout/session info in --verbose.

Verify with bin/check-format, bin/vet, and bin/test.

## Merged (2026-12-06T20:22:50Z)

Merged into `rust` at `8065630321986fa714079575d526c493395bb04a`.
