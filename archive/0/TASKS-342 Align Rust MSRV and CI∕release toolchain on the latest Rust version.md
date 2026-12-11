# TASKS-342: Align Rust MSRV and CI/release toolchain on the latest Rust version

Status: merged
Topic: rust

## Description

Align the declared MSRV (`rust-version`) with the pinned CI/release Rust toolchain on the latest stable Rust version (currently `1.100.1`, or newer if a newer stable release is out) so the declared minimum version is actually exercised by CI.

## Scope

- Check the latest stable Rust release and update `RUST_TOOLCHAIN` in `.github/workflows/ci.yml` and `.github/workflows/release.yml` if a newer version is available.
- Update `rust-version` in `Cargo.toml` (currently `"1.95"`) to match the aligned toolchain version.
- Update the source-build requirement in `README.md` (currently "Rust 1.95 or later") to match.
- Review `docs/adrs/0014-unsafe-rust-posture.md` to decide whether references to MSRV `1.95` should be updated or kept as historical ADR context, and check whether any newly stabilized `std` APIs allow retiring remaining `libc` `unsafe` calls.
- Run `bin/test`, `bin/vet`, `bin/check-format`, `bin/check-changelog`, and `bin/test-release`.
