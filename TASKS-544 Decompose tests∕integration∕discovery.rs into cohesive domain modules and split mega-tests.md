# TASKS-544: Decompose tests/integration/discovery.rs into cohesive domain modules and split mega-tests

Status: merged

## Description

## Problem

`tests/integration/discovery.rs` (3,315 lines, 39 tests — largest test file in the repository) mixes three distinct domains, contains four 180-400-line multi-section mega-tests, and runs a 16-subprocess sequential loop for pure boolean env parsing:

- Domain mixing: upward discovery/ceiling/ownership (`lines 20-306, 1043-1356, 2181-3277`), Git config/`include`/`includeIf`/`hasconfig`/XDG isolation (`lines 307-1042, 1358-1671, 3279-3315`), and `.gitignore`/`.gitattributes`/`info/` preflight (`lines 1672-2180`, 9 tests + 3 dedicated helpers).
- Multi-section mega-tests hurting failure localization and parallelism: `bare_candidate_validates_ownership_before_reading_metadata` (`lines 2865-3264`, 400 lines, 6 sections), `dot_git_file_validates_ownership_before_reading_target` (`lines 2410-2680`, 271 lines, 5 sections), `hasconfig_remote_url_prescans_across_scopes_and_ordering` (`lines 1357-1586`, 230 lines, 3 sections), and `dot_git_dir_validates_ownership_before_reading_metadata` (`lines 2682-2863`, 182 lines, 6 sections).
- `git_config_nosystem_env_parsed_case_insensitively` (`lines 3278-3315`) spawns the compiled `tasks` binary 16 times sequentially solely to test boolean parsing of `GIT_CONFIG_NOSYSTEM`.

## Fix Approach

- Split `tests/integration/discovery.rs` into three cohesive modules registered in `tests/integration.rs` (preserving single-binary consolidation and `#![deny(unsafe_code)]`): `tests/integration/discovery.rs` (upward discovery, ceiling dirs, ownership), `tests/integration/discovery_config.rs` (config parsing, includes, `hasconfig`, filter neutralization, XDG/global/system isolation), and `tests/integration/excludes_attributes_preflight.rs` (`.gitignore`/`.gitattributes`/`info/` preflights and their 3 helpers).
- Decompose the four 180-400-line multi-section mega-tests into focused `#[test]` functions along their numbered sections with small module-local helpers where setup is shared.
- Move the exhaustive 16-variant `GIT_CONFIG_NOSYSTEM` boolean parsing matrix to a unit test in `src/discovery.rs`, keeping 2 subprocess probes (`"TRUE"` and `"FALSE"`) in `tests/integration/discovery_config.rs` to verify process-env wiring.

## Verification

- `bin/test`
- `bin/vet`
- `bin/check-format`
