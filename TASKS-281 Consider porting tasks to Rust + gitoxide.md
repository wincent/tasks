# TASKS-281: Consider porting tasks to Rust + gitoxide

Status: closed

## Description

**Status note: This is not a committed plan.** This task captures the option of rewriting `tasks` in Rust using `gitoxide` (`gix`), records the concrete tradeoffs against the current Go + cgo + libgit2 codebase, and outlines a low-cost spike to run before making any go/no-go decision.

### Context

`internal/git` currently accounts for ~15.4k lines of production code and ~22.2k lines of tests (more than half of the ~28.8k non-test / ~56.4k test LOC repository), with 29 cgo files dynamically linked against shared libgit2 1.9.x. A Rust + `gitoxide` port directly targets this layer, but it also cuts against several existing project invariants.

### Potential benefits

- **Self-contained single-binary distribution:** Eliminates the runtime shared libgit2 1.9.x requirement (even for prebuilt GitHub release archives) as well as build-time C compiler, `pkg-config`, and libgit2 1.9.x header prerequisites, simplifying installation and cross-compilation.
- **Removing the cgo and C hot-path layer (`docs/adrs/0012-in-process-libgit2-and-c-hot-paths.md`):** Removes packed byte slabs across cgo (`task_write_tree`, `task_history_paths`, `task_sparse_walk`), manual `git_*_free` discipline, `copyNativeBytes` bounds guards, `GOEXPERIMENT=cgocheck2` checks, and Go-runtime-vs-C-library signal hazards such as serializing `iconv_open` on macOS to prevent Go's `SIGURG` async preemption from deadlocking Citrus `libiconv`. Tight ODB, tree, index, and revwalk loops become ordinary in-process Rust with no FFI boundary.
- **Native support for Git features libgit2 lacks or constrains:** Large portions of `internal/git` exist to work around libgit2 gaps — notably `working-tree-encoding` (`internal/git/encoding.go`, ~1,460 LOC), sparse checkout (`internal/git/sparse.go` and `sparse_*.go`, ~1,650 LOC), and config overlays (`internal/git/config_environment.go`, ~1,220 LOC). `gix` provides first-class crates for sparse checkout, `gix-filter` / `working-tree-encoding`, `gix-config` (with `gix-sec` trust levels), `gix-merge`, and modern Git formats such as SHA-256 (currently rejected in `internal/git/native.go`) and reftable.

### Tradeoffs and risks

- **Direct collision with `docs/adrs/0005-minimize-dependency-footprint.md`:** Today `go.mod` has 1 direct dependency (`github.com/rivo/uniseg`, zero transitives) plus system-packaged libgit2. Adopting `gix` pulls in 30+ `gix-*` workspace crates and typically 100+ transitive crates, plus extra crates for capabilities Go's standard library provides out of the box (CLI/JSON/time/Unicode/PTY). Pursuing this would require explicitly revisiting ADR-0005 and accepting ownership of auditing and updating a large statically linked crate graph.
- **Pre-1.0 `gix` churn and static-linking security maintenance:** `gix` ships frequent breaking 0.x releases across its sub-crates and has had real security advisories (e.g., worktree checkout symlink traversal, submodule validation, pack allocation DoS). With static linking, every upstream `gix` security fix requires absorbing breaking API changes and cutting a new `tasks` release, whereas libgit2 1.9.x has a stable ABI and receives out-of-band OS/Homebrew patches.
- **Security and policy wrappers do not disappear:** Much of `internal/git` is fail-closed policy from `docs/adrs/0008-security-trust-boundaries.md` rather than libgit2 boilerplate — pre-open repository ownership validation, config include masking and parser error redaction, merge-driver safety and ODB quarantine (`internal/git/merge_driver_safety.go`, `internal/git/operation_safety.go`), `O_NOFOLLOW | O_NONBLOCK` regular-file primitives, and external commit signing (`gpg`/`ssh-keygen`). Every one of those invariants would need to be re-audited against `gix` and re-wrapped where `gix` differs.
- **Rewrite cost and regression risk:** The codebase has ~85k LOC total with a 2:1 test-to-code ratio (~56.4k lines of tests) encoding hard-won edge cases across merge concurrency (`docs/adrs/0009-task-destinations-and-merge-concurrency.md`), crash durability (`docs/adrs/0010-crash-safety-and-batched-durability.md`), sparse transitions, PTY/terminal sanitization, and OS denial tests. Rewriting risks spending substantial effort merely regaining parity while introducing subtle regressions.
- **Build and iteration speed:** Clean builds and link times for a `gix`-backed Rust binary will be noticeably slower than Go (even with cgo).

### Decision criteria

- **Favors porting** if eliminating the libgit2 1.9.x runtime dependency for single-binary distribution or unlocking modern Git formats/features (SHA-256, reftable, native sparse checkout) becomes a top priority, and revising ADR-0005 to accept a large Cargo dependency tree and pre-1.0 `gix` churn is acceptable.
- **Favors staying on Go + libgit2** if the existing Git layer remains stable, preserving the tiny auditable dependency footprint of ADR-0005 stays a priority, and effort is better spent on `tasks` features than re-earning parity across ~56k lines of tests.

### Suggested first step if revisited

Do not commit to a full rewrite upfront. Run a bounded prototype porting only the three hardest `internal/git` slices — sparse-aware in-memory merge (`sparse_merge`), linked worktree creation/checkout (`worktrees`), and fail-closed repository/config discovery (`discovery_policy` + `config_environment`) — to `gix`, exercise them against the nastiest existing `internal/git/*_test.go` edge cases, and measure actual code reduction, `cargo tree` footprint, and compile/link times. Only after that spike decide whether to update ADRs (ADR-0005, ADR-0008, ADR-0012) and proceed with a full port or close this task.

## Closed (2026-12-07T20:19:57Z)

Completed the Rust + `gitoxide` port on the `rust` branch and fast-forward merged it into `main` at `8ec8531` (replacing the Go + cgo + libgit2 baseline at `6a04a0e`).

### Outcome against decision criteria

- **Self-contained single binary:** The stripped release binary (`target/release/tasks`, ~8.5 MB on darwin-arm64 vs. ~5.5 MB for Go) links only standard OS system libraries (`/usr/lib/libSystem.B.dylib` and `/usr/lib/libiconv.2.dylib` on macOS), eliminating runtime `libgit2` 1.9.x, `pkg-config`, and C compiler prerequisites. Release packaging (`bin/package-release`, `.github/workflows/release.yml`) builds natively for `linux-amd64`, `linux-arm64`, `darwin-amd64`, and `darwin-arm64` with `--locked` and SLSA provenance attestations.
- **Zero cgo/C hot paths and strong `unsafe` boundaries:** Removed all 29 cgo files, packed C slabs, `GOEXPERIMENT=cgocheck2` checks, and macOS `libiconv` `SIGURG` mutex workarounds. Documented the architecture in `docs/adrs/0013-rust-and-gitoxide-port.md` (superseding ADR-0012 and amending ADR-0005) and enforced `#![forbid(unsafe_code)]` in `src/main.rs` and `#![deny(unsafe_code)]` across `src/lib.rs` and `tests/*.rs` with production POSIX FFI isolated in `src/sys/` (`docs/adrs/0014-unsafe-rust-posture.md`).
- **Cold CLI performance (median of 5 runs on the 350-ticket repo):** 2.0x to 3.6x faster than Go across core commands (`tasks list` 22.1ms vs. 43.9ms; `tasks list --all` 4.3ms vs. 14.6ms; `tasks list status:closed updated:>=2026-12-01` 4.6ms vs. 15.0ms; `tasks check` 18.3ms vs. 39.9ms; `tasks status` 16.9ms vs. 40.2ms; `tasks show 281` 8.7ms vs. 31.4ms).
- **Dependency footprint:** 4 direct runtime crates (`gix` 0.91.0 with `default-features = false`, `libc`, `serde`, `serde_json`) and 1 dev crate (`tempfile`), resolving to 119 normal-dependency crate instances (114 unique names, 53 `gix-*` crates; 147 packages in `Cargo.lock`).
- **Code size reality:** After parity and ADR-0008 security/durability hardening (`TASKS-307` through `TASKS-350`), production code size ended up roughly 1:1 with Go (~28.5k Rust prod code LOC excluding inline `#[cfg(test)]` vs. ~27.8k Go + C prod code LOC), confirming that security/policy wrappers do not disappear. Note: `docs/adrs/0013-rust-and-gitoxide-port.md` still cites early-port numbers ("~60% smaller" and "~7 MB stripped") that should be refreshed if revisited.

### Test LOC and measured coverage

- **Accounting:** `bin/cloc` currently treats inline `#[cfg(test)]` modules inside `src/` (~3,230 code lines / ~3,765 raw lines across 68 `#[test]` functions) as non-test code. Adjusting for that, Rust has ~25.3k test code LOC (261 `#[test]` functions, 0.89x test:prod) vs. Go's ~57.5k Go test code LOC (753 `Test*` functions, 2.07x test:prod).
- **Measured coverage:** LLVM source-based coverage (`llvm-cov` across all 25 test and CLI executables) measures **81.3% production line coverage** (78.0% regions) vs. Go's **84.8% statement coverage** (`go test -cover ./...`).
- **Why the gap is small despite fewer test lines:** ~6.9k lines of Go `internal/git` tests covered eliminated libgit2/cgo/encoding/config-cache machinery, Rust tests use denser multi-assertion scenario fixtures, and `llvm-cov` does not flush profraw counters across `execve()` or fatal signal re-raises in `src/sys/`. Real coverage dips are localized to `src/store/history.rs` (59.3%), `src/tail.rs` (67.4%), `src/config.rs` (69.0%), and `src/safe_fs.rs` (73.8%).

### Checks run at `8ec8531`

- `bin/test`: passed (all 261 tests across unit and integration targets, 74.4s)
- `bin/vet`: passed (`cargo clippy --all-targets -- -D warnings`)
- `bin/check-format`: passed (`cargo fmt --check` and `dprint check`)
- `bin/check-changelog`: passed
- `bin/test-release`: passed (release notes, tag, and publish checks)
- `bin/ci` was not run directly because `gh actions-lock --verify` requires host `gh` configuration unavailable in the sandbox.

### Follow-up tasks

- `TASKS-351`: Enable SHA-256 object format and reftable reference storage support (currently rejected fail-closed in `src/discovery.rs` for Go parity).
- `TASKS-352`: Teach `bin/cloc` to separate inline Rust `#[cfg(test)]` modules from production LOC.
- `TASKS-353`: Backfill Rust test coverage gaps in `src/store/history.rs`, `src/tail.rs`, `src/config.rs`, and `src/safe_fs.rs` (and audit zero-hit helpers).
- `TASKS-354`: Split monolithic `src/cli/workflow.rs` and `src/store/mod.rs` into focused submodules.
