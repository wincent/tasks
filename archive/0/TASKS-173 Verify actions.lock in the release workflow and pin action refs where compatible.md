# TASKS-173: Verify actions.lock in the release workflow and pin action refs where compatible

Status: closed

## Description

Split from TASKS-168 (Security audit round 2 of `HEAD` `f28492b94c5299685c3a235d61279297cedba175`, Finding 4).

### Problem

`.github/workflows/release.yml` references five GitHub Actions by mutable version tags (`actions/checkout@v7.0.1`, `actions/setup-go@v7.1.0`, `actions/attest@v4.2.2`, `actions/upload-artifact@v7.0.2`, `actions/download-artifact@v8.0.2`) across privileged `build` (`id-token: write`, `attestations: write`) and `publish` (`contents: write`) jobs, yet `gh actions-lock --verify` is only executed in `.github/workflows/ci.yml:22` (at main-branch CI time) and never runs in `.github/workflows/release.yml`. Because a release tag can be pushed well after `main` CI ran, an upstream tag retarget between CI and release time would execute unverified action code inside privileged release jobs.

### Fix Approach

- Pin all `uses:` action references in `.github/workflows/release.yml` (and `.github/workflows/ci.yml`) to full 40-character commit SHAs matching `.github/workflows/actions.lock` (with the version tag as an inline comment, e.g. `# v7.0.1`) if `gh actions-lock --verify` supports SHA-pinned workflows (updating `.github/workflows/actions.lock` via `gh actions-lock` if needed so `bin/ci`'s `gh actions-lock --verify` continues to pass cleanly).
- Add a `Verify action lockfile` step running `gh extension install github/gh-actions-lock --pin v0.5.0` and `gh actions-lock --verify` inside `.github/workflows/release.yml`'s `verify-tag` job before `build` and `publish` execute.
- Verify `.github/workflows/ci.yml`, `.github/workflows/release.yml`, and `.github/workflows/actions.lock` remain consistent with ADR-0002.

### Verification

- `gh actions-lock --verify` (when `gh` and the `actions-lock` extension are available)
- `bin/check-format` and `bin/test-release` (or `bin/test-release-notes && bin/test-publish-release`)

## Closed (2026-12-01T16:55:20Z)

Rejected as a duplicate of TASKS-89. GitHub Actions natively enforces `.github/workflows/actions.lock` at runtime for onboarded workflows (`.github/workflows/ci.yml` and `.github/workflows/release.yml`), pinning the exact commit SHAs GitHub may execute while version tags in `uses:` declare requested versions; `gh actions-lock --verify` in CI already validates lockfile coverage before merge, and `gh-actions-lock` `v0.5.0` is an immutable release. Updated `docs/adrs/0002-provenance-based-releases.md` to document runtime lockfile enforcement and explicitly instruct against replacing `uses:` tags with raw commit SHAs or adding redundant `gh actions-lock --verify` steps to `.github/workflows/release.yml`.
