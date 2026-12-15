# TASKS-585: Tighten existing ADRs, retire ADR-0001 into ADR-0003, and add ADR-0016 for task storage and agent execution

Status: merged

## Description

## Problem

A full review of `docs/adrs/` identified several misalignments, stale pre-launch statements, factual drifts, and one major undocumented architectural area:

1. Several ADRs still contain wording misaligned with the repository's simplicity commitment and [ADR-0008](docs/adrs/0008-security-trust-boundaries.md)'s explicit threat-model non-goals, or have drifted slightly from current code.
2. `docs/adrs/0001-processes-for-ensuring-suitability-for-open-source.md` is now mostly pre-publication historical context that overlaps `docs/adrs/0003-monitor-public-repository-for-leaks.md`, while `docs/adrs/0002-provenance-based-releases.md` still has pre-launch status wording.
3. The core storage split (orphan `refs/heads/tasks` vs local `<common_dir>/tasks/` state) and the Pi agent execution model (repository-container `cwd` launch, worktree session `cwd`, `PI_CODING_AGENT_SESSION_DIR` store isolation, detached `--ready-fd` handoff, and colocated Jujutsu coexistence) are not documented in any ADR despite governing several subtle, recently-bug-prone invariants.

## Fix Approach

Keep all Markdown paragraphs and list items unwrapped (single lines, no 80-column hard wrapping), use plain ASCII quotes (`"` and `'`), and preserve existing ADR numbering (do not renumber `0002`..`0015` when removing `0001`).

### 1. Retire ADR-0001 and consolidate open-source secret hygiene into ADR-0003

- Delete `docs/adrs/0001-processes-for-ensuring-suitability-for-open-source.md`.
- In `docs/adrs/0003-monitor-public-repository-for-leaks.md`:
  - Update `Status` (line 5) to `Accepted.` (removing the ADR-0001 reference).
  - Update `### Monthly audit` item 1 (line 17) to stand on its own without delegating the first full audit to ADR-0001 (keep the instruction to review all reachable history for any new or rewritten ref or when the previous baseline is missing, and to keep private refs like an unaudited `tasks` branch off the public host).
  - Fold ADR-0001's still-relevant history-rewrite remediation rules concisely into `### Respond to a leak` (line 23): get maintainer approval before rewriting history, work in an isolated private copy with a private backup, use interactive `git rebase` for small linear ranges or `git filter-repo` for widespread contamination, verify superseded commits are no longer reachable from public refs on the host, and note that rewrites do not recall existing forks/clones/caches (credentials must still be revoked/rotated).
- Update all remaining cross-references to ADR-0001 so they point to ADR-0003 alone (verify zero remaining `0001` / `ADR-0001` matches under `docs/`):
  - `docs/adrs/0002-provenance-based-releases.md` (line 17: change `under [ADR-0001](...)` to `under [ADR-0003](0003-monitor-public-repository-for-leaks.md)`)
  - `docs/adrs/0006-periodic-technical-debt-sweeps.md` (line 20: reference `[ADR-0003](0003-monitor-public-repository-for-leaks.md)` alone)
  - `docs/adrs/0008-security-trust-boundaries.md` (line 15: reference `[ADR-0003](0003-monitor-public-repository-for-leaks.md)` alone)

### 2. Update stale pre-launch wording in ADR-0002

- In `docs/adrs/0002-provenance-based-releases.md`:
  - Update `Status` (line 5) from `Accepted. Enable production releases only after the staging rehearsal passes and the repository safeguards are in place.` to `Accepted and implemented.` (matching ADR-0004).
  - Remove or reframe the pre-launch rehearsal paragraph at the end of `### Verify a download` (line 52: `Before enabling production releases, rehearse the workflow...`) so the ADR reflects that production provenance releases are already live (retaining the note on what the workflow/tests must reject if still useful, or relying on the CI release test scripts already documented in item 4).

### 3. Fix misaligned project-goal wording and factual drift in ADRs 0008, 0009, 0013, 0014, and 0015

- **`docs/adrs/0008-security-trust-boundaries.md`:**
  - Align `Context` (line 11), the `### Eliminate lstat-to-open symlink and FIFO TOCTOU windows` heading/body (lines 37-39), and `Consequences` (line 54) with the new `### Threat model and non-goals` section so they do not frame the goal around an active same-UID symlink-swapping attacker. Reframe around **single-open regular-file hygiene** against untrusted repository entries: do not check `symlink_metadata` and then open separately; use single-open helpers (`safe_fs::open_regular_file`, `safe_fs::read_bounded_regular_file`) with `O_RDONLY | O_NONBLOCK | O_CLOEXEC` (+ `O_NOFOLLOW` where required) and `fstat` on the opened descriptor so static symlinks, dangling symlinks, FIFOs, devices, and directories are rejected cleanly without following links or blocking.
  - Trim the accreted patch-specific detail in the `core.hooksPath` bullet (line 35) to a crisp general invariant (empty value disables hooks, valueless effective setting fails closed, `~` expands via command `HOME`).
- **`docs/adrs/0009-task-destinations-and-merge-concurrency.md`:**
  - Condense the ~130-word implementation walkthrough at line 39 (`### Effective-merge cleanup and fresh --apply resolution`) back to the architectural invariant: read-only previews (`!apply`) may cache destination tips, ticket scans, and checkout lists; destructive `--apply` may use unlocked preflight only to filter out ineligible candidates, and must pin the task branch, destination ref, and `refs/heads/tasks` with ref locks and re-verify mutable ticket state, recorded destination protection, and checkout/branch reservations under lock before deleting.
- **`docs/adrs/0013-rust-and-gitoxide-architecture.md`:**
  - Under `### Use gix as the in-process Git engine` (or `### Enforce fail-closed security...`), add an explicit simplicity guardrail: prefer `gix`'s high-level APIs (`Repository::status`, `attributes_only`, `excludes`, `TreeRefIter`) paired with upfront fail-closed preflight over reimplementing `gix` internal plumbing (`status::plumbing`, custom attribute stacks, or custom binary parsers), keeping wrappers narrow so pre-1.0 `gix` upgrades stay low-friction.
- **`docs/adrs/0014-unsafe-rust-posture.md`:**
  - Reconcile the `libc` syscall inventory against current `src/sys/fs.rs`:
    - Note in `Context` / `Disallowed uses of unsafe` / `Acceptable narrow scope` that `libc::open` is disallowed for normal file opens (use `OpenOptionsExt`), with the narrow exception of search-only directory opens (`O_PATH` on Linux, `O_SEARCH` on macOS in `sys::open_dir_search`) which `std::fs::OpenOptions` cannot express because it always sets an access mode (`O_RDONLY`/`O_WRONLY`/`O_RDWR`).
    - Add atomic no-replace rename syscalls (`renameatx_np` with `RENAME_EXCL` on macOS, `SYS_renameat2` with `RENAME_NOREPLACE` on Linux via `sys::renameat_noreplace`) to the directory-FD `*at` syscall list in `Acceptable narrow scope`.
- **`docs/adrs/0015-agent-intelligibility-and-agent-safe-refactoring.md`:**
  - Under `Prefer concrete structs and narrow injectable hooks`, add one explicit anti-pattern sentence aligned with ADR-0008 and ADR-0006: do not multiply per-function production `*Hooks` structs or thread-local syscall mock seams inside `src/`; reserve injectable seams for genuine environment, discovery, and clock boundaries (`CliContext`, `DiscoveryEnv`, `SignatureEnv`, `OpenHooks`).
  - Trim the stale per-function line-count backlog in `Concrete application and current candidates` (line 42) down to concise guidance/examples without acting as a living refactor queue, and ensure `src/cli/workflow/` submodule count/list accurately reflects the current directory (including `paths.rs` if listing submodules, or keeping the completed split description concise without enumerating every filename).

### 4. Add ADR-0016 documenting task storage, worktree execution, and Pi session isolation

Create `docs/adrs/0016-task-store-worktree-execution-and-session-isolation.md` (Status: `Accepted and implemented.`) concisely recording the core storage and execution invariants that currently live only across code and usage docs:

- **Orphan `refs/heads/tasks` vs local `<common_dir>/tasks/` state split:**
  - Shared tickets, `.tasks.yml`, bucketed `archive/<N>/` files, and `storage/<ID>/` artifacts live as plain files on the independent orphan branch `refs/heads/tasks` (supporting prospective read-only and mutating operation without forcing a `tasks/` checkout until needed, with monotonic historical task numbering across local and `refs/remotes/*/tasks` history accelerated by a bounded content-addressed witness cache).
  - Ephemeral per-machine operational state (permanent-inode `flock` locks, `claim-<N>.json`, `run-<N>.log`, and witness caches) lives under `<common_dir>/tasks/` and is never committed to Git.
- **Repository-container launch `cwd` vs task-worktree session `cwd`:**
  - Each task executes in an isolated Git linked worktree (under `.agent-worktrees/` by default), checked out to its own task branch.
  - `tasks` spawns Pi with the child process working directory set to the **repository container** (`parent(common_dir)`) so sandboxes (such as `nono`) grant access to `.git/`, `AGENTS.md`, and the linked worktree, while pre-initializing the Pi v3 JSONL transcript header with `"cwd"` pointing to the canonical task worktree path.
- **Pi session-store resolution and cross-store isolation:**
  - Resolve the transcript store under `dev.wincent.tasks` using `PI_CODING_AGENT_SESSION_DIR` > `PI_CODING_AGENT_DIR/sessions` > `$HOME/.pi/agent/sessions`, forwarding or scrubbing both variables consistently across foreground, detached (`--ready-fd` inherited-FD handoff), and parallel workers.
  - Lexically normalize the resolved transcript path to match Pi's `--session` resolution before writing the header.
  - Isolate stores cleanly: when a saved claim's transcript belongs to a different session store (for example, switching between sandboxed and unsandboxed launches), retain the task worktree and start a fresh transcript in the active store without opening/copying the old transcript or falling back to a stale legacy `.launch` pointer.
- **Colocated Jujutsu coexistence (`has_colocated_jj`):**
  - Task checkouts remain plain Git linked worktrees even in colocated Jujutsu repositories (`.jj/` alongside `.git/`). Pass `TASKS_VCS=git`, include a prompt guard instructing the agent to use `git` (not `jj`) inside the linked worktree so `jj` does not walk up into the parent `.jj/`, and emit a post-merge hint when updating a branch without a checked-out destination working copy.

## Verification

- Confirm zero remaining references to `0001` / `ADR-0001` in `docs/` (`rg '0001' docs/`).
- Confirm all internal Markdown links between ADRs resolve to existing files.
- Run `bin/check-format`.
