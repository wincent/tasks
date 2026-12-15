# ADR-0013: Rust and gitoxide architecture

## Status

Accepted. Amends [ADR-0005](0005-minimize-dependency-footprint.md).

## Context

`tasks` performs Git operations frequently: repository discovery, configuration evaluation, task history walks for `updated:` queries and ticket numbering, sparse-aware merges, worktree inspection, and atomic metadata commits. Shelling out to the `git` CLI on every operation would incur process-spawn latency, depend on host `git` version quirks, and force fragile text parsing. Relying on external third-party shared libraries at build or runtime complicates installation, release packaging, and cross-platform distribution.

Implementing `tasks` in Rust (`edition = "2024"`) backed by `gitoxide` (`gix`) provides an in-process Git engine inside a self-contained single binary with fast cold-start CLI execution and no third-party runtime shared libraries.

## Decision

Implement `tasks` in Rust (`edition = "2024"`) backed by `gitoxide` (`gix`), shipping a self-contained binary requiring only standard OS system libraries.

### Use `gix` as the in-process Git engine

- Use `gix` with `default-features = false` and only the features `tasks` requires (`sha1`, `sha256`, `basic`, `merge`, `status`, `encoding-legacy`, `encoding-asian`).
- Implement Git plumbing directly in ordinary in-process Rust using `gix` primitives (`TreeRefIter`, `enable_object_memory()`, `gix::worktree::sparse::apply_patterns`, `gix_filter::Pipeline`, `gix_merge::tree`, `gix_ref` transactions, and `gix_object::Commit`).
- Handle `working-tree-encoding` through `gix-filter` and `gix-encoding` (in-process Rust Git/`iconv` mappings), explicitly setting `UnknownEncoding::Fail` so unknown encodings fail closed.
- Prefer `gix`'s high-level APIs (`Repository::status`, `attributes_only`, `excludes`, `TreeRefIter`) paired with upfront fail-closed preflight over reimplementing `gix` internal plumbing (`status::plumbing`, custom attribute stacks, or custom binary parsers), keeping wrappers narrow so pre-1.0 `gix` upgrades stay low-friction.

### Define dependency minimization as a practical minimum

- Amend [ADR-0005](0005-minimize-dependency-footprint.md): instead of a strict near-zero transitive crate cap, keep direct dependencies to a practical minimum (`gix`, `libc`, `serde`, `serde_json`, plus `tempfile` for dev-dependencies) and avoid adding crates for capabilities that are small and self-contained in project code (CLI argument parsing, strict YAML config subset, UTC calendar date arithmetic, base64 armor validation).
- Commit `Cargo.lock`, build releases with `--locked`, generate `THIRD-PARTY-NOTICES.txt` from `cargo metadata --locked`, and monitor `gix` security advisories deliberately since crates are statically linked.

### Enforce fail-closed security, crash-safety, and test isolation invariants

- Keep the [ADR-0008](0008-security-trust-boundaries.md) fail-closed boundaries where `gix` defaults differ from `tasks` policy: pre-open ownership, `safe.bareRepository`, and repository format/extension validation (`src/discovery.rs`, supporting SHA-1 and SHA-256 with `files`-based refs while rejecting `extensions.refStorage = reftable` and unknown v1 extensions fail-closed), `O_NOFOLLOW | O_NONBLOCK` bounded regular-file primitives (`src/safe_fs.rs`), bounded in-memory config include evaluation with error redaction and `GIT_CONFIG_PARAMETERS` parsing, external merge-driver and clean/smudge-filter refusal (`drivers: Vec::new()` plus attribute preflight), fail-closed unreadable-directory pre-walks (`src/inspect.rs`), exact-case APFS reference verification, and hash-aware index format validation (`src/transactions.rs`).
- Keep [ADR-0010](0010-crash-safety-and-batched-durability.md) permanent-inode `flock` locks (`state::StateLock`), atomic write + `fsync` + directory sync (`state::atomic_write` and `state::DurableBatch`), and [ADR-0011](0011-test-suite-architecture-and-isolation.md) environment/config isolation via explicit `DiscoveryEnv`, `SignatureEnv`, and `CliContext` structs without mutating process-global env vars.

## Consequences

`tasks` builds and distributes as a self-contained binary (~7 MB stripped) requiring only standard OS system libraries (`libSystem` on macOS, `libc` on Linux), with fast cold-start CLI execution and no third-party runtime shared libraries.

The trade-offs are accepting a statically linked Cargo crate graph (~117 host dependency crates, dominated by 52 `gix`/`gix-*` workspace crates; 110 runtime crates excluding proc-macros), absorbing upstream pre-1.0 `gix` API churn when upgrading for security or bug fixes, waiting on upstream `gix` for reftable reference storage (`gix` 0.91.0 hardcodes `gix_ref::file::Store`), and maintaining explicit Rust wrappers where `gix` defaults are more permissive than `tasks`'s ADR-0008 trust boundaries.
