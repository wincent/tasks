# ADR-0013: Port to Rust and gitoxide

## Status

Accepted. Supersedes [ADR-0012](superseded/0012-in-process-libgit2-and-c-hot-paths.md) and amends [ADR-0005](0005-minimize-dependency-footprint.md).

## Context

The Go implementation of `tasks` relied on dynamically linked shared libgit2 1.9.x via 29 cgo files and ~15.4k lines of production code in `internal/git`. That architecture required users and release runners to provide a matching shared `libgit2` 1.9.x library at runtime, a C compiler and `pkg-config` at build time, manual packed-slab C hot paths (`task_write_tree`, `task_history_paths`, `task_sparse_walk`, `task_topic_scan`), bounds-checked native byte copies (`GOEXPERIMENT=cgocheck2`), a custom 1,460-line `working-tree-encoding` layer with macOS `iconv_open` mutex serialization to avoid Go `SIGURG` deadlocks in Citrus `libiconv`, and custom C ODB quarantine shims.

A bounded prototype and full port to Rust using `gitoxide` (`gix` 0.91.0) demonstrated that a pure-Rust implementation produces a self-contained single binary with no third-party shared libraries, cuts total production code by ~60% (and ~75% on C hot-path and encoding slices), eliminates all cgo/C code, and runs 1.4x to 3.2x faster on cold CLI commands against a 306-ticket repository.

## Decision

Implement `tasks` in Rust (edition 2024) backed by `gitoxide` (`gix`), shipping a self-contained binary with no runtime `libgit2` requirement.

### Replace libgit2 and C hot paths with `gix`

- Use `gix` with `default-features = false` and only the features `tasks` requires (`sha1`, `sha256`, `basic`, `merge`, `excludes`, `attributes`, `status`, `encoding-legacy`, `encoding-asian`).
- Replace the C hot-path layer ([ADR-0012](superseded/0012-in-process-libgit2-and-c-hot-paths.md)) with ordinary in-process Rust using `gix` plumbing (`TreeRefIter`, `enable_object_memory()`, `gix::worktree::sparse::apply_patterns`, `gix_filter::Pipeline`, `gix_merge::tree`, `gix_ref` transactions, and `gix_object::Commit`).
- Replace custom `working-tree-encoding` and macOS `iconv` locking with `gix-filter` and `gix-encoding` (pure-Rust Git/`iconv` mappings), explicitly setting `UnknownEncoding::Fail` so unknown encodings fail closed.

### Redefine dependency minimization as a practical minimum

- Amend [ADR-0005](0005-minimize-dependency-footprint.md): instead of a strict near-zero transitive crate cap, keep direct dependencies to a practical minimum (`gix`, `libc`, `serde`, `serde_json`, plus `tempfile` for dev-dependencies) and avoid adding crates for capabilities that are small and self-contained in project code (CLI argument parsing, strict YAML config subset, UTC calendar date arithmetic, base64 armor validation).
- Commit `Cargo.lock`, build releases with `--locked`, generate `THIRD-PARTY-NOTICES.txt` from `cargo metadata --locked`, and monitor `gix` security advisories deliberately since crates are statically linked.

### Preserve fail-closed security, crash-safety, and test isolation invariants

- Keep the [ADR-0008](0008-security-trust-boundaries.md) fail-closed boundaries where `gix` defaults differ from `tasks` policy: pre-open ownership, `safe.bareRepository`, and repository format/extension validation (`src/discovery.rs`, supporting SHA-1 and SHA-256 with `files`-based refs while rejecting `extensions.refStorage = reftable` and unknown v1 extensions fail-closed), `O_NOFOLLOW | O_NONBLOCK` bounded regular-file primitives (`src/safe_fs.rs`), bounded in-memory config include evaluation with error redaction and `GIT_CONFIG_PARAMETERS` parsing, external merge-driver and clean/smudge-filter refusal (`drivers: Vec::new()` plus attribute preflight), fail-closed unreadable-directory pre-walks (`src/inspect.rs`), exact-case APFS reference verification, and hash-aware index format validation (`src/transactions.rs`).
- Keep [ADR-0010](0010-crash-safety-and-batched-durability.md) permanent-inode `flock` locks (`state::StateLock`), atomic write + `fsync` + directory sync (`state::atomic_write` and `state::DurableBatch`), and [ADR-0011](0011-test-suite-architecture-and-isolation.md) environment/config isolation via explicit `DiscoveryEnv`, `SignatureEnv`, and `CliContext` structs without mutating process-global env vars.

## Consequences

`tasks` builds and distributes as a self-contained binary (~7 MB stripped) requiring only standard OS system libraries (`libSystem` on macOS, `libc` on Linux), with zero cgo/C code and faster cold-start CLI execution. Release packaging no longer needs `libgit2-dev`, `pkg-config`, or Homebrew `libgit2`.

The trade-offs are accepting a statically linked Cargo crate graph (~117 host dependency crates, dominated by 52 `gix`/`gix-*` workspace crates; 110 runtime crates excluding proc-macros), absorbing upstream pre-1.0 `gix` API churn when upgrading for security or bug fixes, waiting on upstream `gix` for reftable reference storage (`gix` 0.91.0 hardcodes `gix_ref::file::Store`), and maintaining explicit Rust wrappers where `gix` defaults are more permissive than `tasks`'s ADR-0008 trust boundaries.
