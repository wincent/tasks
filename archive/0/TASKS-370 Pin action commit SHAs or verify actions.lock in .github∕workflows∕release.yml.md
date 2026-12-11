# TASKS-370: Pin action commit SHAs or verify actions.lock in .github/workflows/release.yml

Status: closed

## Description

Split from `TASKS-359` (#7) (Security audit at `HEAD` `a39236704ea3fb200867863adfe377d94c60af94`).

## References

- `.github/workflows/release.yml:27-118`
- `.github/workflows/ci.yml:20-26`
- `.github/workflows/actions.lock`

## Problem

`.github/workflows/ci.yml` verifies `.github/workflows/actions.lock` via `gh actions-lock --verify`, whereas `.github/workflows/release.yml` references `actions/checkout@v7.0.1`, `actions/attest@v4.2.2`, `actions/upload-artifact@v7.0.2`, and `actions/download-artifact@v8.0.2` by mutable tag name without verifying `actions.lock` inside `verify-tag`. Because `bin/check-release-tag` checks a historical `ci.yml` pass on the release commit, an upstream tag moved after CI passed would not be caught before privileged `build` (`id-token: write`, `attestations: write`) and `publish` (`contents: write`) jobs execute.

## Fix Approach

- Pin third-party action references in `.github/workflows/release.yml` directly to their 40-character commit SHAs (with `# vX.Y.Z` version comments matching `.github/workflows/actions.lock`), or run `gh actions-lock --verify` inside `verify-tag` before building and publishing (and keep `.github/workflows/actions.lock` consistent with `gh actions-lock`).

## Verification

- Verify SHA pins match `.github/workflows/actions.lock` and check workflow YAML syntax; run `gh actions-lock --verify` if available outside sandbox (note if skipped due to sandboxed `~/.config/gh`).
- `bin/check-format`

## Run result (2026-12-08T08:26:33Z)

No changes are needed.

### Why no changes are needed

This finding is a duplicate of `TASKS-89` and `TASKS-173` and conflicts with the explicit architectural decision in [`docs/adrs/0002-provenance-based-releases.md:18`](file:///Users/greg.hurrell/code/tasks/.agent-worktrees/tasks-370-1428300822/docs/adrs/0002-provenance-based-releases.md#18) (recorded in commit `dc69bddb` specifically after those earlier audits misread [`release.yml`](file:///Users/greg.hurrell/code/tasks/.agent-worktrees/tasks-370-1428300822/.github/workflows/release.yml) as using unverified mutable action tags):

- GitHub Actions enforces [`.github/workflows/actions.lock`](file:///Users/greg.hurrell/code/tasks/.agent-worktrees/tasks-370-1428300822/.github/workflows/actions.lock) natively at runtime for both onboarded workflows ([`.github/workflows/ci.yml`](file:///Users/greg.hurrell/code/tasks/.agent-worktrees/tasks-370-1428300822/.github/workflows/ci.yml) and [`.github/workflows/release.yml`](file:///Users/greg.hurrell/code/tasks/.agent-worktrees/tasks-370-1428300822/.github/workflows/release.yml)). The `uses:` version tags declare the requested versions while `actions.lock` pins the exact commit SHAs GitHub i
(See the session for the rest.)
