# TASKS-452: Prepare and cut v0.12.0 release

Status: closed

## Description

Recipe and checklist for preparing and publishing the `v0.12.0` release (following `CONTRIBUTING.md#releasing` and `docs/adrs/0002-provenance-based-releases.md`).

## Pre-release Prerequisites

- Decide which of the v0.12.0 readiness sweep tasks (`TASKS-444` through `TASKS-451`) to land on `main` before cutting the release (at minimum review the recommended items `TASKS-444` through `TASKS-447`).
- Confirm `git status` is clean on `main` and all intended commits are merged.

## Step 1: Update `CHANGES.md`

Add a `## v0.12.0 — YYYY-MM-DD` section at the top of `CHANGES.md` summarizing user-visible changes since `v0.11.0` (`dceebb9..HEAD`):

- **Features:**
  - Support configurable `task_branch_prefix` in `.tasks.yml` (defaulting to `task/`, supporting slash and hyphen prefixes with narrow destination reservation so sibling topic branches remain usable); link to `https://github.com/wincent/tasks/blob/v0.12.0/docs/usage/configuration.md#repository-configuration`.
  - Allow mutating and launching task commands (`init`, `create`, `comment`, `close`, `edit`, `archive`, `unarchive`, `store`, `go`, `run`, `pi`, `merge`, `cleanup --apply`) from bare-in-`.git` worktree container roots.
- **Notable fixes and hardening (summarize concisely):**
  - Merge concurrency and Git hook improvements: pin pre-hook `refs/heads/tasks` metadata, stop holding `merge.lock` across external merge hooks (`pre-merge-commit`, `prepare-commit-msg`, `commit-msg`, `post-merge`), and coordinate merge publication and cleanup with the metadata lock.
  - Fail closed on criss-cross merges with multiple merge bases in `tasks merge` and `tasks cleanup`.
  - Trust-boundary and crash-safety hardening across upward repository discovery (non-blocking FIFO checks and post-open `work_dir` identity), linked worktree metadata/admin dirs and `git_dir` identity checks, state directory validation on read paths, 8 MiB stdin cap for `--body-file -`, `git add -N` (`IntentToAdd`) and case-insensitive `.git` detection, `$PATH` resolution skipping empty/relative entries, and `fsync`/directory-sync durability on worktree writes.
  - Support `hasconfig:remote.*.url:` includes across config scopes, non-UTF-8 commits in SSH signature timestamp verification, stale claim branch recovery, `PI_CODING_AGENT_DIR` forwarding to `--background`/`--parallel` workers, plus any `TASKS-444`..`TASKS-451` fixes landed before tagging.
- **Gotcha:** `CHANGES.md` must not contain relative Markdown links (enforced by `bin/check-changelog`); use absolute `https://github.com/wincent/tasks/blob/v0.12.0/...` URLs for any repo links.

## Step 2: Bump Version in `Cargo.toml` and Refresh `Cargo.lock`

- Update `package.version` in `Cargo.toml` from `"0.11.0"` to `"0.12.0"`.
- Refresh `Cargo.lock` with:

```sh
cargo update --workspace --offline
```

- **CRITICAL GOTCHA:** Do **not** run a plain `cargo update`! Because `.cargo/config.toml` enforces `global-min-publish-age = "7 days"` while commit `d705c17` pinned 12 crates published fewer than 7 days before the cooldown was enabled (`serde 1.0.230`, `serde_json 1.0.157`, `memchr 2.8.4`, `getrandom 0.4.4`, `jiff 1.1.1`, `cpufeatures 0.3.2`, `hybrid-array 0.4.16`, `block-buffer 0.12.2`, etc.), a plain `cargo update` will downgrade 13 crates (and add `syn 2.0.119`). `cargo update --workspace --offline` updates only the `tasks` package version entry in `Cargo.lock` and preserves all locked dependency versions. Verify with `git diff Cargo.lock` that only the `tasks` version line changed.

## Step 3: Run Full Local Preflight (`bin/ci`)

Run `bin/ci` from a non-sandboxed terminal (where `~/.config/gh` is accessible so `gh actions-lock --verify` passes):

```sh
bin/ci
```

This runs `gh actions-lock --verify`, `bin/test`, `bin/vet`, `bin/check-changelog`, `bin/test-release`, and `bin/check-format`. Optionally run a local packaging smoke check into a temp dir with `bin/package-release "$(git rev-parse HEAD)" v0.12.0 darwin-arm64 "$(mktemp -d)"` after committing.

## Step 4: Commit, Push `main`, and Wait for CI

- Commit the `CHANGES.md`, `Cargo.toml`, and `Cargo.lock` updates (e.g. `chore: prepare for v0.12.0 release`).
- Push `main` (`git push origin main`).
- **Wait for the `CI` workflow run on `main` for that exact commit SHA to complete with `success`** (`bin/check-release-tag` enforces a successful `push` to `main` CI run before the release build matrix runs).

## Step 5: Create and Push the Signed Tag

```sh
git tag -s -m "v0.12.0 release" v0.12.0
git push --tags --dry-run
git push --tags
```

- Confirm the tag is signed by an authorized key in `RELEASE_GPG_PUBLIC_KEYS` (`CONTRIBUTING.md#releasing`).
- Wait for `.github/workflows/release.yml` (`verify-tag` -> 4-target `build` + attestations -> `publish`) to complete and verify the published GitHub Release notes and 4 archive assets (`linux-amd64`, `linux-arm64`, `darwin-amd64`, `darwin-arm64`).

## Closed (2026-12-11T15:15:59Z)

Release: https://github.com/wincent/tasks/releases/tag/v0.12.0
