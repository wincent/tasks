# TASKS-89: Pin GitHub Actions workflow references to immutable commit SHAs

Status: open

## Description

Split from TASKS-83.

`.github/workflows/ci.yml` verifies `.github/workflows/actions.lock` on pull requests and pushes to `main`, but GitHub Actions does not enforce `actions.lock` natively when `.github/workflows/release.yml` runs on a later tag push. `.github/workflows/release.yml` (`lines 27, 63, 69, 92, 98, 117, 128`) and `.github/workflows/ci.yml` (`lines 17, 24, 27`) reference actions by mutable version tags (and `ci.yml` installs `github/gh-actions-lock` by mutable tag `--pin v0.5.0`). A tag retargeted between a `main` CI run and a release tag push would execute inside `release.yml` with `id-token: write`, `attestations: write`, and `contents: write`.

## Steps

1. Pin all `uses:` action references in `.github/workflows/release.yml` and `.github/workflows/ci.yml` to immutable 40-character commit SHAs matching `.github/workflows/actions.lock`, preserving `# vX.Y.Z` version comments for readability.
2. Check whether `gh-actions-lock` installation in `.github/workflows/ci.yml` can also be pinned to an immutable commit SHA or verified cleanly, and keep `.github/workflows/actions.lock` consistent with the updated workflow files.
3. Verify with `bin/ci` and any workflow/release checks in `bin/`.
