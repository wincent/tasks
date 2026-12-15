# TASKS-581: State explicit threat-model non-goals in ADR-0008

Status: merged

## Description

## Problem

`docs/adrs/0008-security-trust-boundaries.md` states what `tasks` defends against (untrusted repository contents, symlink/FIFO reads, external drivers/filters, terminal escape injection) without stating what is out of scope. During recent technical debt sweeps, this omission allowed security reviews to escalate into defending against an active same-UID local adversary racing individual syscalls inside `.git/` (for example, ABA directory swaps during status walks, races between `mkdirat` and `openat`, or swapping temporary/lock files between `sync_all` and `renameat`/`linkat`). Defending against that threat model added thousands of lines of OS-specific indirection and thread-local test seams even though a malicious same-UID process already has write access to `.git/hooks/`, `~/.gitconfig`, `$PATH`, and the `tasks` binary itself.

## Fix Approach

- Add a concise `### Threat model and non-goals` section to `docs/adrs/0008-security-trust-boundaries.md` near the top of `Decision`.
- State clearly what is **in scope**: untrusted repository contents (malicious Git configs, includes, attributes/excludes, static symlinks and FIFOs, external filters/merge drivers, foreign-owned repositories via `safe.directory` / `safe.bareRepository`, and terminal escape or control-character injection), plus ordinary concurrent `git` / `tasks` processes and crash-safety durability ([ADR-0009](0009-task-destinations-and-merge-concurrency.md), [ADR-0010](0010-crash-safety-and-batched-durability.md)) using single-open `O_NOFOLLOW` / `O_NONBLOCK` / `O_DIRECTORY` primitives.
- State clearly what is **out of scope (non-goals)**: defending against an active same-UID local attacker racing individual syscalls or performing ABA swaps inside `$GIT_COMMON_DIR`, `.git/worktrees/`, or the user's own worktrees. Note explicitly that `tasks` should not introduce OS-specific volfs/procfs descriptor-path indirection (`/.vol/<dev>/<ino>`, `/proc/self/fd/<fd>`), multi-level private staging directories for ordinary temp/lock files, or production thread-local syscall test seams to defend against a same-UID adversary.
- Keep all Markdown paragraphs and list items unwrapped (single lines) and use plain ASCII quotes.

## Verification

- `bin/check-format`
