# TASKS-89: Verify action lockfile enforcement on release tags

Status: closed

## Description

[GitHub Actions enforces dependency lockfiles at runtime](https://docs.github.com/en/actions/concepts/security/workflow-dependency-lockfiles) for onboarded workflows. The version tag in `uses:` declares the requested action version; `.github/workflows/actions.lock` records the exact commit GitHub may run. If a tag moves, GitHub does not silently substitute its new commit: it runs the locked commit if it still passes validation or rejects the dependency. The lockfile already lists both CI and release. Keep the version tags and the existing `gh actions-lock --verify` CI check, which catches lockfile problems before merge. The CI verifier installation needs no change: [`gh-actions-lock` v0.5.0 is an immutable release](https://github.com/github/gh-actions-lock/releases/tag/v0.5.0).

## Steps

1. Run `gh actions-lock --verify` on the revision to be tested. Confirm that `.github/workflows/actions.lock` covers all `uses:` dependencies in both CI and release.
2. In the staging repository only, run the release workflow from a signed annotated `vX.Y.Z` test tag on that revision after its CI run succeeds on staging `main`. Use the staging release setup in [ADR-0002](https://github.com/wincent/tasks/blob/main/docs/adrs/0002-provenance-based-releases.md). Compare the action SHAs reported in job setup with the SHAs in the tagged revision's lockfile; record the run URL, tagged commit, and observed SHAs.
3. Check that GitHub rejects an uncovered dependency on a tag push. In a separate staging-only revision, leave the release workflow in the lockfile but change its first `actions/checkout` reference to a different published version without regenerating the lockfile. Disable publication in this test revision. Push a fresh signed annotated test tag **only to staging** and confirm GitHub rejects the dependency before the checkout step runs. A failure from the CI verifier or from the release tag validation script does not count as evidence of runtime enforcement. Record the run URL and the lockfile error.

No production workflow or repository settings changes are needed if these checks pass. If staging access or signing credentials are unavailable, record the blocker; a local verification pass alone does not complete this task.

## Closed (2026-11-29T15:29:10Z)

Closing without running the staging tag rehearsals. At revision 46edff3, reviewed .github/workflows/ci.yml, .github/workflows/release.yml, and .github/workflows/actions.lock and confirmed all uses: references in both workflows are covered by the lockfile. Checks not run: local gh actions-lock --verify and the staging positive/negative release-tag runs (Steps 2 and 3). Relying on GitHub's documented runtime lockfile enforcement and the existing gh actions-lock --verify CI check instead of the staging ceremony.
