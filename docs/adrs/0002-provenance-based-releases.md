# ADR-0002: Provenance-based releases

## Status

Accepted. Enable production releases only after the staging rehearsal passes and the repository safeguards are in place.

## Context

Users can build `tasks` from source, but a GitHub Release would let them download a prebuilt binary. A signed Git tag identifies the source a maintainer approved, not the bytes uploaded to a release. A checksum can detect corruption but cannot, on its own, show that a trusted workflow built those bytes from the approved source.

## Decision

Require two independent checks for each release asset: a maintainer-signed Git tag that points to the approved commit, and a GitHub Actions build provenance attestation that binds the asset's SHA-256 digest to that same commit and tag ref. Use GitHub's SLSA build provenance support so CI does not need a long-lived signing key. Keep direct pushes to `main`: passing CI is a condition for releasing a commit, not for pushing it, and branch protection on `main` is not required.

### Build and publish

1. A maintainer selects a commit reachable from `main` that passed CI on `main` (including `bin/check-changelog`, which validates every `## vX.Y.Z` section in `CHANGES.md` and rejects relative Markdown links outside fenced code blocks and inline code spans) and is cleared for publication under [ADR-0001](0001-processes-for-ensuring-suitability-for-open-source.md). Review any release workflow changes before tagging. The maintainer creates and pushes a GPG-signed annotated version tag such as `v1.2.3`. Protect the release tag namespace so that only release maintainers can create tags and existing tags cannot be moved or deleted. Keep the private tag signing keys out of CI.
2. A version tag push triggers `.github/workflows/release.yml` on GitHub-hosted runners. Before building, `bin/check-release-tag` verifies that the tag is annotated, its signed name matches the event ref, and its signature matches the release key allowlist maintained independently of the tagged checkout. It peels the tag to its commit and requires that it matches the event's source commit, is reachable from the canonical repository's current `main` tip, has a successful run of `.github/workflows/ci.yml` triggered by a push to `main` in that repository for that exact commit, and has a valid, non-empty section for the tagged version in `CHANGES.md` (failing fast before the build matrix runs). Build from a clean checkout of that commit, not the current `main` tip. Cover the release workflow's actions in `.github/workflows/actions.lock`. GitHub Actions enforces dependency lockfiles natively at runtime for onboarded workflows (`.github/workflows/ci.yml` and `.github/workflows/release.yml`): the version tags in `uses:` declare the requested versions while `.github/workflows/actions.lock` pins the exact commit SHAs GitHub is permitted to execute, holding the locked commit or rejecting the dependency if an upstream tag moves. Keep version tags in `uses:` alongside `.github/workflows/actions.lock` and the `gh actions-lock --verify` check in CI (where `gh-actions-lock` `v0.5.0` is an immutable release); do not replace workflow `uses:` tags with raw commit SHAs or add a redundant `gh actions-lock --verify` step to `.github/workflows/release.yml`.
3. Build the `tasks` binary for each supported release target with Rust (`cargo build --release --locked`), stamping the version via `TASKS_RELEASE_VERSION`. Record the build toolchain versions (`rustc`, `cargo`) and statically linked crate notices (`THIRD-PARTY-NOTICES.txt` from `cargo metadata --locked`) inside each archive. Package first, then attest the exact files users will download; for an archive, attest the archive, not only the binary inside it.
4. Separate build and attestation permissions from release publication: the build job can read source and write attestations using OIDC, but cannot publish. The publish job can write release contents but cannot mint attestations. It sparse-checkouts only `CHANGES.md`, `bin/publish-release`, and `bin/render-release-notes` at the verified commit, takes only this run's packaged files, checks that the release tag still points to the verified tag object, confirms no existing release or draft exists for the tag, and verifies that the complete expected asset set has attestations for that tag ref, commit, and workflow. `bin/publish-release` renders the release notes from the tagged commit's `CHANGES.md` using `bin/render-release-notes` (with tag-pinned `blob/<tag>/` links to `CHANGES.md` and this ADR plus build-info and verification instructions), uploads the draft, verifies each uploaded draft asset's SHA-256 digest against the attested archive, re-verifies the tag ref, and publishes the draft with GitHub release immutability enabled. Keep the tag-check, packaging, release-note, and publish scripts covered by automated tests in CI (`bin/test-release-tag`, `bin/test-package-release`, `bin/test-release-notes`, `bin/test-publish-release`). If a check fails, leave the release unpublished. To correct a published release, issue a new version instead of replacing assets or moving the tag.

### Verify a download

Obtain the release maintainers' OpenPGP public keys through a trusted channel, independent of the download and tagged checkout. Confirm their full primary-key fingerprints and save only the approved public keys to an ASCII-armored file. In a local clone without a conflicting tag, fetch the version tag from the canonical `wincent/tasks` repository. Verify the signature and the signed tag name, then use the peeled commit ID to verify the downloaded archive before extracting or running it:

```sh
tag=v1.2.3
asset=tasks-linux-amd64.tar.gz
ref="refs/tags/$tag"
signers=/path/to/trusted-release-public-keys.asc

(
  GNUPGHOME=$(mktemp -d) || exit 1
  export GNUPGHOME
  trap 'rm -rf "$GNUPGHOME"' EXIT
  printf '%s\n' batch no-autostart no-auto-key-import no-auto-key-retrieve 'trust-model always' > "$GNUPGHOME/gpg.conf" &&
    gpg --import "$signers" &&
    git fetch --no-tags https://github.com/wincent/tasks.git "$ref:$ref" &&
    git -c gpg.openpgp.program=gpg -c gpg.ssh.program=false -c gpg.x509.program=false \
      -c gpg.minTrustLevel=undefined verify-tag --raw "$ref" 2> "$GNUPGHOME/tag-status" &&
    awk '$1 == "[GNUPG:]" && $2 == "GOODSIG" { good = 1 } END { exit !good }' "$GNUPGHOME/tag-status"
) &&
  test "$(git cat-file tag "$ref" | awk 'NR == 3 {print}')" = "tag $tag" &&
  commit=$(git rev-parse --verify "$ref^{commit}") &&
  gh attestation verify "$asset" \
    --repo wincent/tasks \
    --signer-workflow wincent/tasks/.github/workflows/release.yml \
    --source-ref "$ref" \
    --source-digest "$commit" \
    --deny-self-hosted-runners
```

Before enabling production releases, rehearse the workflow with a signed annotated test tag in a staging repository. Confirm that the attested source digest is the peeled commit ID, not the tag object ID, and that verification rejects modified assets, a different source ref or commit, and a different workflow. Confirm that unsigned tags, signatures from unapproved keys, commits outside `main` history, and commits without a successful CI run on `main` stop the workflow before publication.

## Consequences

A successful verification shows that the trusted workflow attested to these exact bytes for the commit approved by the tag signer. It does not prove that a separate build would reproduce those bytes or that the source, dependencies, or runner are uncompromised. This approach relies on GitHub's identity and attestation infrastructure and requires maintainers to manage the trusted signing keys and review changes to the release workflow. Without branch protection, changes to `main`, including workflow changes, can land without passing CI or receiving review. GitHub starts the workflow from the tagged revision, so the rules governing who can create release tags and the review before tagging are part of the publication trust boundary. The allowlist is independent of the checkout, but the workflow that applies it is not; the gate does not enforce review. Consumers must verify the tag signature independently. Signed tags and checksums alone would be simpler, but would leave the build's origin unverified.
