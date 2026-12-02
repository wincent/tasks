# TASKS-224: Classify internal/gittest as test code in bin/cloc

Status: active

## Description

Commit `00cc2e4` split `bin/cloc` output into non-test and test counts using `test_re='(_test\.go$|^internal/testutil/|^bin/test-)'` (`bin/cloc:22`). Later, TASKS-216 (`be9e3cb`) introduced `internal/gittest/gittest.go` (282 lines of `testing.TB` fixture helpers), which is not matched by `test_re` and is therefore counted under Non-test instead of Test.

## Fix Approach

- Update `test_re` in `bin/cloc:22` to `'(_test\.go$|^internal/(testutil|gittest)/|^bin/test-)'`.

## Verification

- Confirm `git ls-files | grep -E "$test_re"` includes `internal/gittest/gittest.go` and `git ls-files | grep -Ev "$test_re"` excludes it.
- Run `bin/cloc` (if `cloc` is installed) and `shellcheck bin/cloc` (if available), plus `bin/check-format`.
