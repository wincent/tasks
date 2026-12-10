# TASKS-417: Pre-scan remote.*.url across scopes for hasconfig:remote.*.url: includes

Status: active

## Description

Origin: `TASKS-406` (Finding 4), audited at `HEAD` `8352bdbc54dcc48ef5826bef4c8c33829b971189`.

## Problem

`evaluate_records_with_includes` / `eval_slice` (`src/discovery.rs:457-558`) collects `remote.*.url` values sequentially as config records are iterated (lines 507-511). Because `open_fail_closed` (`src/discovery.rs:1141-1179`), `prospective_worktree_config` (`src/discovery.rs:1504-1524`), and `evaluate_branch_config` (`src/transactions.rs:749-768`) place system and global config records before local `.git/config` records (and evaluate `config.worktree` and command records in separate calls starting with an empty `remote_urls`), any `[includeIf "hasconfig:remote.*.url:..."]` in `/etc/gitconfig`, `~/.config/git/config`, `~/.gitconfig`, `config.worktree`, or before `[remote "..."]` in `.git/config` sees an empty `remote_urls` list and never triggers. Real `git config` scans ahead across participating config scopes for `remote.*.url`.

## Fix Approach

- Add a read-only pre-scan helper in `src/discovery.rs` that collects `remote.*.url` values across all participating scopes (expanding unconditional `[include]` and non-`hasconfig` `[includeIf]` within the existing `MAX_INCLUDE_DEPTH` / `MAX_VISITED_RECORDS` budget, matching Git's rule that files included via `hasconfig:` cannot define remote URLs for `hasconfig:` evaluation).
- Seed `remote_urls` in `evaluate_records_with_includes` across `open_fail_closed`, `prospective_worktree_config`, and `src/transactions.rs::evaluate_branch_config`.
- Add regression tests in `tests/integration/discovery.rs` verifying `[includeIf "hasconfig:remote.*.url:..."]` placed in global config, `config.worktree`, and before `[remote "..."]` in `.git/config`.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
