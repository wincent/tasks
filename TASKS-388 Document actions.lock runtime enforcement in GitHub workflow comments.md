# TASKS-388: Document actions.lock runtime enforcement in GitHub workflow comments

Status: active

## Description

Repeated security audits (`TASKS-89`, `TASKS-173`, and `TASKS-370`) have flagged `.github/workflows/release.yml` (and `.github/workflows/ci.yml`) for using version tags in `uses:` instead of raw commit SHAs and for not running `gh actions-lock --verify` in `release.yml`, even though commit `dc69bddb` already documented the architectural decision in `docs/adrs/0002-provenance-based-releases.md`.

## Changes

- Add a header comment to `.github/workflows/release.yml` explaining that action versions in `uses:` are intentionally version tags rather than raw commit SHAs because GitHub Actions enforces `.github/workflows/actions.lock` natively at runtime (holding the locked commit or rejecting the dependency if an upstream tag moves), instructing contributors not to replace `uses:` tags with raw commit SHAs or add a redundant `gh actions-lock --verify` step there, and pointing to `docs/adrs/0002-provenance-based-releases.md`.
- Add a matching header comment to `.github/workflows/ci.yml` referencing `.github/workflows/actions.lock` and `docs/adrs/0002-provenance-based-releases.md`, and note inline on the `gh extension install github/gh-actions-lock --pin v0.5.0` step that `v0.5.0` is an immutable release.

## Verification

- Confirm both workflow files remain valid YAML and consistent with `.github/workflows/actions.lock` and `docs/adrs/0002-provenance-based-releases.md`.
- Run `bin/check-format` and `bin/test-release` (and `gh actions-lock --verify` if available outside the sandbox).
