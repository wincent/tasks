# TASKS-123: Consider splitting larger directories

Status: open

## Description

`internal/git` has 67 files (as of right now).

`internal/cli` has 82 files.

This is starting to become unwieldy. Identify and propose candidates for subdividing these larger collections into smaller groups. At first glance, likely suggestions include this cluster of config-related Git files:

```
internal/git/config_cache_optimization_test.go
internal/git/config_command_condition_test.go
internal/git/config_context.go
internal/git/config_context_test.go
internal/git/config_entries.go
internal/git/config_environment.go
internal/git/config_environment_test.go
internal/git/config_hasconfig.go
internal/git/config_hasconfig_test.go
internal/git/config_include_policy.go
internal/git/config_include_policy_test.go
internal/git/config_ownership_policy_test.go
internal/git/config_parameters.go
internal/git/config_parse_cache_test.go
internal/git/config_work.go
```

and this bunch of command-related files:

```
internal/cli/command_archive.go
internal/cli/command_archive_test.go
internal/cli/command_arguments.go
internal/cli/command_artifacts.go
internal/cli/command_artifacts_test.go
internal/cli/command_check.go
internal/cli/command_cleanup.go
internal/cli/command_cleanup_test.go
internal/cli/command_close.go
internal/cli/command_comment.go
internal/cli/command_config.go
internal/cli/command_correction.go
internal/cli/command_correction_test.go
internal/cli/command_create.go
internal/cli/command_edit.go
internal/cli/command_edit_test.go
internal/cli/command_fixture_test.go
internal/cli/command_go.go
internal/cli/command_go_test.go
internal/cli/command_help.go
internal/cli/command_init.go
internal/cli/command_list.go
internal/cli/command_listing.go
internal/cli/command_listing_test.go
internal/cli/command_pi.go
internal/cli/command_query.go
internal/cli/command_query_test.go
internal/cli/command_recent.go
internal/cli/command_run.go
internal/cli/command_run_test.go
internal/cli/command_search.go
internal/cli/command_search_test.go
internal/cli/command_sh.go
internal/cli/command_sh_test.go
internal/cli/command_show.go
internal/cli/command_show_test.go
internal/cli/command_status.go
internal/cli/command_status_watch_test.go
internal/cli/command_store.go
internal/cli/command_store_test.go
internal/cli/command_tail.go
internal/cli/command_tail_test.go
internal/cli/command_version.go
internal/cli/command_worktree.go
```

but there may be others in addition to these. A rule of thumb might be any place that has 3 or more related files sharing a prefix; eg:

```
internal/cli/cleanup_branches.go
internal/cli/cleanup_branches_test.go
internal/cli/cleanup_destination_test.go
```

or perhaps more than 3; eg. these under `internal/store/`:

```
internal/store/archive.go
internal/store/archive_batch.go
internal/store/archive_optimization_test.go
internal/store/archive_test.go
```

but not places where there are only 2, because that would lead to an explosion of directories:

```
internal/cli/progress.go
internal/cli/progress_test.go
```
