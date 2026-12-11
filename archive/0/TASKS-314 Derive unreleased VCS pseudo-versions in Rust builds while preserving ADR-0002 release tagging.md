# TASKS-314: Derive unreleased VCS pseudo-versions in Rust builds while preserving ADR-0002 release tagging

Status: merged
Topic: rust

## Description

Make local and untagged Rust builds of tasks distinguish unreleased commits from tagged releases without breaking the ADR-0002 provenance release flow.

## Provenance constraint (ADR-0002)

Per docs/adrs/0002-provenance-based-releases.md, a maintainer first commits and pushes to main, waits for CI to pass on that exact commit, and only then pushes a signed annotated tag vX.Y.Z pointing to that already-tested commit. Therefore:

- The source tree on main MUST NOT require a tag to exist yet for CI or builds to pass, and Cargo.toml should not require a post-CI version bump commit.
- Release builds triggered by the tag push continue to stamp the exact release tag via TASKS_RELEASE_VERSION in bin/package-release (so tasks version and tasks --version report exact vX.Y.Z for release archives).

## Proposed approach

1. Add a lightweight build.rs (with appropriate cargo:rerun-if-env-changed=TASKS_RELEASE_VERSION and Git HEAD/ref rerun directives) that:
   - Uses TASKS_RELEASE_VERSION verbatim when set (release builds).
   - Otherwise, inspects local Git state (e.g. git describe / latest v* tag + commit timestamp + short SHA + -dirty suffix, similar to Go's VCS pseudo-version vX.Y.Z-0.YYYYMMDDHHMMSS-<sha>) to emit a compile-time version env var (for example, TASKS_BUILD_VERSION).
   - Falls back cleanly to Cargo.toml's CARGO_PKG_VERSION (or (devel)) when building outside a Git checkout (such as a source tarball or cargo install without .git).
2. Update VERSION in src/cli/mod.rs to prefer TASKS_RELEASE_VERSION, then TASKS_BUILD_VERSION, then fallback.
3. Add tests verifying release-version override, tagged vs untagged commit version formatting, dirty-tree handling, and non-Git fallback. Verify with bin/check-format, bin/vet, bin/test, and bin/package-release.

## Merged (2026-12-06T19:20:43Z)

Merged into `rust` at `243afb814623772711c36c9fa85d7526ab8d33b1`.
