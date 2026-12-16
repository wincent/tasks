#![deny(unsafe_code)]

#[expect(
    unsafe_code,
    reason = "shared test-only POSIX PTY/FIFO/signal harness per ADR-0014"
)]
mod common;
mod fixtures;

#[path = "integration/bare_worktrees_layout.rs"]
mod bare_worktrees_layout;
#[path = "integration/build_version.rs"]
mod build_version;
#[path = "integration/checkout_worktree_sh.rs"]
mod checkout_worktree_sh;
#[path = "integration/cleanup.rs"]
mod cleanup;
#[path = "integration/cli.rs"]
mod cli;
#[path = "integration/command_editor.rs"]
mod command_editor;
#[path = "integration/custom_branch_prefix.rs"]
mod custom_branch_prefix;
#[path = "integration/detached_ready_fd.rs"]
mod detached_ready_fd;
#[path = "integration/discovery.rs"]
mod discovery;
#[path = "integration/discovery_config.rs"]
mod discovery_config;
#[path = "integration/excludes_attributes_preflight.rs"]
mod excludes_attributes_preflight;
#[path = "integration/inspect.rs"]
mod inspect;
#[path = "integration/launch_lifecycle.rs"]
mod launch_lifecycle;
#[path = "integration/merge.rs"]
mod merge;
#[path = "integration/merge_auto_removal.rs"]
mod merge_auto_removal;
#[path = "integration/merge_hooks.rs"]
mod merge_hooks;
#[path = "integration/merge_signing_and_sync.rs"]
mod merge_signing_and_sync;
#[path = "integration/parallel.rs"]
mod parallel;
#[path = "integration/pi_launcher_workflows.rs"]
mod pi_launcher_workflows;
#[path = "integration/presentation.rs"]
mod presentation;
#[path = "integration/sha256_and_reftable.rs"]
mod sha256_and_reftable;
#[path = "integration/show_glow.rs"]
mod show_glow;
#[path = "integration/signing.rs"]
mod signing;
#[path = "integration/sparse_merge.rs"]
mod sparse_merge;
#[path = "integration/state_locking.rs"]
mod state_locking;
#[path = "integration/status.rs"]
mod status;
#[path = "integration/stop.rs"]
mod stop;
#[path = "integration/store_artifacts.rs"]
mod store_artifacts;
#[path = "integration/store_listing_history.rs"]
mod store_listing_history;
#[path = "integration/store_mutations.rs"]
mod store_mutations;
#[path = "integration/store_open_and_bootstrap.rs"]
mod store_open_and_bootstrap;
#[path = "integration/tail.rs"]
mod tail;
#[path = "integration/transactions.rs"]
mod transactions;
#[path = "integration/worktrees.rs"]
mod worktrees;
