# TASKS-330: Fix tasks merge hooks, preflight checks, merge.ff parsing, auto-removal safety, and failure lifecycle

Status: merged
Topic: rust

## Description

Fix all behavioral, hook, safety, and lifecycle discrepancies in `tasks merge` (`src/cli/workflow.rs`, `src/inspect.rs`, `src/cli/mod.rs:1411-1435`) compared to Go (`main` @ `6a04a0e`).

## Scope & Required Changes

- **Worktree removal safety & reporting (`src/inspect.rs:949-1019`, `src/cli/workflow.rs:1347-1363`)**:
  - Before calling `fs::remove_dir_all` in `remove_worktree`, check and refuse removal when: cwd is inside the checkout, `audit.has_gitlink` (submodules), any nested `.git` repository exists (including inside gitignored directories), or any nested registered worktree exists.
  - Pass `discard_ignored = true` during post-merge auto-removal (so clean worktrees with gitignored build files are cleaned up once safety checks pass), and print `Kept checkout <path>: <reason>` to stderr instead of silently ignoring errors with `let _ = ...`.
- **3-way merge Git hooks & commit subject (`src/cli/workflow.rs:1178-1219`)**:
  - In the detached integration worktree, invoke `pre-merge-commit`, write `MERGE_MSG` with `Merge <ID>: <title>\n` (Go `internal/cli/merge.go:353`), run `prepare-commit-msg <MERGE_MSG> merge` and `commit-msg <MERGE_MSG>`, and re-read `MERGE_MSG` and the index tree before creating the merge commit. Abort if `pre-merge-commit` or `commit-msg` exits non-zero.
- **`post-merge` hook semantics (`src/cli/workflow.rs:582, 1363`)**:
  - Run `post-merge` ONLY when a merge was actually published (`!already_ancestor`) AND `dest_checkout.is_some()` (never fall back to the caller/task worktree).
  - Stream hook stdout/stderr to stderr instead of capturing and discarding output on success.
  - On non-zero `post-merge` exit, warn `Local <target> was updated, but post-merge failed: <err>` on stderr, still emit the `✅ ... merged into local ...` headline, and exit 0.
- **Preflight & config validation (`src/cli/workflow.rs:1009-1110, 1326, 4489`)**:
  - Use the validated `findCheckout`/`findSelectedCheckout` (from checkout-resolution task) so primary checkouts, ambiguous checkouts, and foreign `--worktree` paths are handled safely.
  - Reject `audit.has_assume_valid` (`assume-unchanged`) on the task checkout.
  - Reject reserved `Topic: task/...` (case-insensitively) before resolving `dest_ref`.
  - Validate and pin clean metadata (`confirmMergeDestination`) BEFORE `tx.commit()` publishes `dest_ref`, and wrap any post-publish metadata write failure with `<ID> is in local <target>, but recording the result failed; rerun tasks merge <N>`.
  - Re-read `refs/heads/tasks` to detect mid-run `Topic:` changes before publishing auto-merges from `tasks run`/`tasks go` (aborting before mutating the old target branch).
  - Fix `merge.ff` config parsing: check `eq_ignore_ascii_case("only")` first, otherwise call `parse_git_bool` and propagate parse errors (fixing `merge.ff=off` and `merge.ff=bogus`).
  - Check `already_ancestor` before rejecting dirty task checkouts or missing signatures so already-merged dirty checkouts mark `merged` and print `Kept checkout ...`.
- **Failure lifecycle & metadata format parity (`src/cli/workflow.rs:862-894, 1027, 1182, 1329-1343, 4441-4455`)**:
  - Clear stale `reason` in `claim-<N>.json` after a successful merge when its branch matches.
  - On merge failures (`dirty checkout`, `merge.ff=only`, conflicts, etc.), mark status `blocked`, create/update `claim-<N>.json` even if absent, and emit `<ID> needs attention: ...` + `Retry with \`tasks merge <N>\`` + `Checkout: ...` (matching Go `publishMerge` and `merge.ff=only` wording); support crash-recovery `IndexMatches(merged)` on staged-only destination changes.
  - Align `refs/heads/tasks` commit subjects (`chore: record active|done|merged|closed for <ID>`), omit extra `## Merged` note body on merge (matching Go `mutate.go:57-67`), use `## Run result (<TS>)` on no-change close, format untracked directories with trailing `/` in `describe_changes`, and align merge error messages (`cannot infer task from current branch; use \`tasks merge NUMBER\``, missing topic guidance).

## Verification

- Run `bin/test`, `bin/vet`, and `bin/check-format`.
- Add integration tests covering cwd-inside-worktree & submodule auto-removal refusal, `Kept checkout` stderr output + `discard_ignored`, all 4 merge hooks (`pre-merge-commit`, `prepare-commit-msg`, `commit-msg`, `post-merge` warning-only & streaming), `assume-unchanged` refusal, `merge.ff=off` & `merge.ff=bogus`, reserved `Topic: task/...`, dirty `tasks/` preflight before `main` publication, mid-run `Topic:` change abort, `already_ancestor` with dirty checkout, and clearing stale `claim-<N>.json` `reason`.

## Merged (2026-12-07T13:01:05Z)

Merged into `rust` at `33780d2fc674cbf06c94973a68698114a6b12bce`.
