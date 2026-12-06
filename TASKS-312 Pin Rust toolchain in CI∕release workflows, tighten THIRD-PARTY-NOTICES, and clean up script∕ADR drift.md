# TASKS-312: Pin Rust toolchain in CI/release workflows, tighten THIRD-PARTY-NOTICES, and clean up script/ADR drift

Status: active
Topic: rust

## Description

Address Medium and Low CI, release packaging, and script/ADR drift findings:

1. **Pin/install Rust toolchain in CI & release workflows (.github/workflows/ci.yml, .github/workflows/release.yml):** Explicitly ensure a Rust 1.95+ toolchain with clippy and rustfmt is installed rather than relying on whatever rustc is preinstalled on GitHub-hosted runners.
2. **Filter THIRD-PARTY-NOTICES.txt to target runtime crates with license texts (bin/package-release):** Exclude dev-dependencies (such as tempfile) and non-target platform crates from THIRD-PARTY-NOTICES.txt using cargo metadata --filter-platform, and include copyright/license notices required for statically linked MIT/Apache-2.0/BSD crates.
3. **Align Cargo.toml version and clean up minor drift:** Align Cargo.toml version with CHANGES.md, remove leftover Go regex patterns from bin/cloc, and update the test count wording in docs/adrs/0011-test-suite-architecture-and-isolation.md.

Verify with bin/check-format, bin/vet, bin/check-changelog, bin/test-release, and a bin/package-release smoke test.
