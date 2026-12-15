# ADR-0016: Task storage, worktree execution, and Pi session isolation

## Status

Accepted and implemented.

## Context

`tasks` stores shared project tickets in Git, executes coding-agent runs in isolated checkouts via Pi, tracks per-machine runtime state across foreground, detached, and parallel invocations, and coexists with colocated Jujutsu (`.jj/` alongside `.git/`) repositories. Several subtle failure modes arise if these boundaries are conflated:

- Storing tickets on an implementation branch couples task history to code branches and breaks configurable target branches ([ADR-0007](0007-two-tier-configuration-model.md)), while committing local locks, run logs, or machine-specific session paths pollutes shared Git history.
- Launching Pi directly inside a linked worktree causes filesystem sandboxes (such as `nono`) scoped to the child's working directory to block access to the parent `.git/` directory and repository-level `AGENTS.md`, whereas launching from the repository container without an explicit session `"cwd"` would cause Pi to edit the wrong checkout.
- Switching between sandboxed and unsandboxed launches (or different `PI_CODING_AGENT_SESSION_DIR` / `PI_CODING_AGENT_DIR` stores) can expose or corrupt transcripts across store boundaries if saved claim records or legacy launch pointers are reused blindly.
- In colocated Jujutsu repositories, `jj` unconditionally walks ancestor directories to find `.jj/`, so running `jj` inside a Git linked task worktree mutates the parent workspace's `@` instead of the task branch.

## Decision

Separate shared Git-tracked task metadata from local per-machine runtime state, split Pi's process launch directory from its session working directory, isolate Pi transcript stores strictly across environments, and keep task checkouts as plain Git linked worktrees even in colocated Jujutsu repositories.

### Split shared `refs/heads/tasks` metadata from local `<common_dir>/tasks/` state

- Store all shared task data as plain files on the independent orphan branch `refs/heads/tasks`: active ticket Markdown files (`<PREFIX>-<N> <Title>.md`), repository configuration (`.tasks.yml`, [ADR-0007](0007-two-tier-configuration-model.md)), bucketed archived tickets under `archive/<N>/`, and retained task artifacts under `storage/<ID>/`.
- Support prospective read-only and mutating operations directly against `refs/heads/tasks` without forcing a `tasks/` linked worktree checkout until needed; when `<parent(common_dir)>/tasks` is checked out, mirror committed updates to the worktree and ensure `/tasks/` is listed in `<common_dir>/info/exclude`.
- Allocate task numbers monotonically across all history reachable from local `refs/heads/tasks` and `refs/remotes/*/tasks`, accelerated by a bounded, SHA-256-checksummed content-addressed witness cache (`<common_dir>/tasks/historical-max-task-number`, bypassed whenever Git object replacements are active) alongside `<common_dir>/tasks/history-independence` for orphan-branch verification.
- Keep all ephemeral per-machine operational state under `<common_dir>/tasks/` and never commit it to Git: permanent-inode `flock` locks ([ADR-0010](0010-crash-safety-and-batched-durability.md)), `claim-<N>.json` session and checkout records, `run-<N>.log` background run logs, and local witness caches.

### Separate repository-container launch `cwd` from task-worktree session `cwd`

- Execute each task in an isolated Git linked worktree (under `.agent-worktrees/` by default, or an explicit `--worktree` path inside the repository container), checked out to its own task branch (`refs/heads/task/<slug>`).
- Spawn Pi with the child process working directory set to the canonical **repository container** (`parent(common_dir)`) so sandboxes (such as `nono`) grant access to `.git/`, `AGENTS.md`, and the linked worktree, while pre-initializing the Pi v3 JSONL transcript header (`{"type": "session", "version": 3, ...}`) with `"cwd"` pointing to the canonical task worktree path.
- Reject task checkouts located outside the repository container before launching Pi so sandbox scope and transcript `"cwd"` remain aligned.
- Loan the held task and run `flock` descriptors to the Pi child process so concurrent invocations and `tasks status` observe live lock ownership for the lifetime of the agent's process group.

### Enforce Pi session-store resolution, detached handoff, and cross-store isolation

- Resolve the active Pi transcript store under `<root>/dev.wincent.tasks` using the precedence `PI_CODING_AGENT_SESSION_DIR` > `PI_CODING_AGENT_DIR/sessions` > `$HOME/.pi/agent/sessions`.
- Forward or scrub both `PI_CODING_AGENT_DIR` and `PI_CODING_AGENT_SESSION_DIR` consistently across foreground launches, detached workers (`__run-detached`, coordinated with the parent via an inherited `--ready-fd` readiness pipe adopted at startup per [ADR-0014](0014-unsafe-rust-posture.md)), and parallel worker subprocesses.
- Lexically normalize the resolved transcript path (`lexically_clean`) to match Pi's `--session` resolution before creating the `0o700` store directory and writing the `0o600` v3 JSONL session header.
- Isolate transcript stores cleanly: before opening a saved transcript recorded in `claim-<N>.json`, verify that its parent directory belongs to the active session store (or legacy `<common_dir>/tasks/sessions` when no `PI_CODING_AGENT_SESSION_DIR` override is set). When a saved claim's transcript belongs to a different store (for example, switching between sandboxed and unsandboxed launches), retain the task worktree and elapsed runtime accounting and start a fresh transcript in the active store without opening or copying the old transcript and without falling back to a stale legacy `session-<sha256>.launch` pointer.

### Coexist with colocated Jujutsu repositories via plain Git worktrees

- Detect colocated Jujutsu repositories fail-closed via `has_colocated_jj` (requiring a real, current-user-owned `.jj/` directory alongside `.git/`, never following symlinks or matching siblings of a bare repository).
- Keep task checkouts and `tasks/` as plain Git linked worktrees even in colocated Jujutsu repositories.
- Pass `TASKS_VCS=git` in Pi's child environment alongside `TASKS_ID` and `TASKS_NUMBER`, append a prompt guard in colocated repositories instructing the agent to use `git` (never `jj`) inside the linked worktree so `jj` does not walk up into the parent `.jj/`, and emit a post-merge hint (`jj new <topic>` / `jj rebase -d <topic>`) when `tasks merge` updates a local destination branch without a checked-out working copy.

## Consequences

Shared task history stays portable, self-contained, and decoupled from code branches and per-machine locks or transcripts, while sandboxed Pi runs retain access to `.git/` and `AGENTS.md` without losing worktree isolation or leaking transcripts across session stores. Colocated Jujutsu users can run `tasks` safely without `jj` corrupting the primary workspace's `@`.

The trade-offs are maintaining the two-layer storage boundary (`refs/heads/tasks` vs `<common_dir>/tasks/`), enforcing that task worktrees stay inside the repository container, starting a fresh Pi transcript when switching session stores, and relying on environment and prompt guards (plus user `.jj/repo/config.toml` and `.agent-worktrees/` ignore rules) for colocated Jujutsu repositories.
