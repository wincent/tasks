# TASKS-201: Pin dprint installation in CI workflow with SHA-256 verification

Status: merged

## Description

`.github/workflows/ci.yml:34-37` (`Install dprint`) currently installs `dprint@0.65.0` via `npm install --global --prefix "$RUNNER_TEMP/dprint" dprint@0.65.0` without an integrity checksum, lockfile, or `--ignore-scripts`. While impact is mitigated by `permissions: contents: read` and `persist-credentials: false`, every other CI dependency is cryptographically pinned (`actions.lock`, `go.sum`, `go mod verify`).

## Fix Approach

- Replace the `npm install` step in `.github/workflows/ci.yml:34-37` with downloading the pinned official `dprint` Linux `x86_64` release zip archive for `0.65.0` directly from GitHub Releases, verifying its exact SHA-256 checksum via `sha256sum -c`, extracting the binary into `$RUNNER_TEMP/dprint/bin`, and adding it to `$GITHUB_PATH`.
- Keep the version and checksum clearly documented and easy to bump in one place.

## Verification

- Inspect `.github/workflows/ci.yml` with `bin/check-format` and validate YAML syntax and checksum format.
- Verify the pinned archive URL and SHA-256 checksum match the upstream `dprint` `0.65.0` release asset.
