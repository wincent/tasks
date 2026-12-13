# TASKS-521: Document bin/test-package-release in AGENTS.md, CONTRIBUTING.md, and ADR-0002

Status: active

## Description

Follow-up from the final review sweep of `TASKS-495`..`TASKS-515` (`a24f3875..b065aed2`, documentation and ADR drift from `TASKS-503`).

## Problem

`TASKS-503` added `bin/test-package-release` and wired it into `bin/test-release:25`, leaving three release-test enumerations out of date:
1. `AGENTS.md:7` lists `(or bin/test-release-notes, bin/test-publish-release, and bin/test-release-tag individually)` and omits `bin/test-package-release`.
2. `CONTRIBUTING.md:7` lists `The release tests (bin/test-release-tag and bin/test-publish-release) also require jq`, omitting `bin/test-package-release`, which also invokes `jq` directly (`bin/test-package-release:192,205`) and via `bin/package-release:120,124`.
3. `docs/adrs/0002-provenance-based-releases.md:20` states `Keep the tag-check, release-note, and publish scripts covered by automated tests in CI (bin/test-release-tag, bin/test-release-notes, bin/test-publish-release).`, omitting the packaging script and `bin/test-package-release`.

## Fix Approach

- Add `bin/test-package-release` to the parenthetical individual-script list in `AGENTS.md:7`.
- Add `bin/test-package-release` to the `jq`-requiring release test list in `CONTRIBUTING.md:7`.
- Update `docs/adrs/0002-provenance-based-releases.md:20` to include the packaging script and `bin/test-package-release`.
- Keep all Markdown paragraphs single-line (no hard wrapping) and preserve the minimal, low-verbosity style.

## Verification

- `bin/check-format`
- `bin/test-release`
