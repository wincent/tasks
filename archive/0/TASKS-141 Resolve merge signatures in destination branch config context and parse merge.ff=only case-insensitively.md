# TASKS-141: Resolve merge signatures in destination branch config context and parse merge.ff=only case-insensitively

Status: merged

## Description

Split from TASKS-134 (Correctness bugs audit of `HEAD` `2925cfa835571b4741d7cb5b27fad62e631cbbe5`, Findings 3 and 5).

### Problem

Two configuration-evaluation inconsistencies in `internal/cli/merge.go`:

1. When merging into an unchecked-out topic branch (`destinationRepo == nil`), `publishMerge` (`internal/cli/merge.go:246-253,305-308`) resolves `merge.ff` and `signing.Policy` via `repo.BranchConfigurationEntries(target.ref())`, but leaves `config = repo` and calls `config.CommitterSignature()` (line 305), resolving the reflog actor from the caller's worktree config instead of `target.ref()`. Likewise, for non-fast-forward merges (`!ff`), `buildMerge` (`internal/cli/merge.go:390-440`, line 436) calls `merge.Signatures()` on a detached scratch worktree, ignoring `user.name`/`user.email` configured via `includeIf.onbranch:<target>` or in a checked-out destination's `config.worktree` (which can fail with missing identity, record the wrong author/committer, or pick the wrong default OpenPGP/X.509 signing key).
2. `publishMerge` (`internal/cli/merge.go:257-273`, line 261) checks `entry.Value == "only"` case-sensitively, whereas Git's `git_merge_config` matches `"only"` case-insensitively (`!strcasecmp(v, "only")`). Values such as `merge.ff = ONLY` or `Only` fall through to `git.ConfigurationBool` and fail with a parse error.

### Fix Approach

- Add branch-context signature resolution helpers in `internal/git` (for example `Repository.BranchSignatures(branch)` and `Repository.BranchCommitterSignature(branch)` evaluated against a bare handle configured with `effectiveRecords` for `{gitdir: commondir, branch: target.ref()}`).
- In `publishMerge` (`internal/cli/merge.go`), use `BranchCommitterSignature(target.ref())` when `destinationRepo == nil` (and `destinationRepo.CommitterSignature()` when checked out), and in `buildMerge` pass/resolve commit signatures from `destinationRepo.Signatures()` when checked out or `repo.BranchSignatures(target.ref())` when unchecked out.
- Replace `entry.Value == "only"` with `strings.EqualFold(entry.Value, "only")` at `internal/cli/merge.go:261`.
- Add regression tests in `internal/cli/topic_test.go` (covering `onbranch:` and destination `config.worktree` `user.name`/`user.email` for both FF and non-FF merges) and in `internal/cli/workflow_test.go` (covering `merge.ff = ONLY`).

### Verification

- `GOEXPERIMENT=cgocheck2 go test -race ./internal/git -run 'Test.*Signature'`
- `go test -race ./internal/cli -run 'Test.*Topic|Test.*MergeFF|Test.*Merge'`
