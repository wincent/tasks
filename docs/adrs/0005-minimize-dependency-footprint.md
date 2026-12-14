# ADR-0005: Minimize the dependency footprint

## Status

Accepted.

## Context

Every dependency adds code or tooling to trust, review, and maintain. Counting direct Cargo dependencies alone misses transitive crates, build-time code, and external runtime requirements. Required executables and third-party shared libraries also make `tasks` harder to install and distribute.

## Decision

Prefer the Rust standard library and existing project code. For small, self-contained features, prefer a simpler design or a small, testable implementation over another crate. Do not reimplement a complex standard just to avoid a dependency.

Keep direct dependencies to a practical minimum: `gix`, `libc`, `serde`, and `serde_json`, with `tempfile` for tests. Enable only the `gix` features `tasks` needs, as described in [ADR-0013](0013-rust-and-gitoxide-architecture.md).

Add a dependency only when its benefit outweighs the security, maintenance, and installation costs of the crate and its transitive dependencies. Obtain explicit maintainer approval for new dependencies, including transitive crates introduced by an update. Explain why existing code or a simpler design is insufficient, what runs at build time or runtime, and how the change affects the dependency graph and supported platforms. Review the upstream source, license, and maintenance status.

Commit `Cargo.lock` and build releases with `--locked`. Review updates deliberately, monitor security advisories, and remove dependencies whose benefits no longer justify their costs. Lockfile checksums verify the downloaded content, not whether it is safe.

Ship a self-contained binary that requires only standard OS libraries. Keep feature-specific tools scoped to commands that use them, and keep development and CI tooling out of end-user prerequisites.

## Consequences

A small set of direct dependencies limits what the project has to maintain directly without giving up a capable in-process Git engine. The statically linked dependency graph still needs ongoing review, and small in-house implementations still need tests and maintenance.
