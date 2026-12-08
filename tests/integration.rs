#![deny(unsafe_code)]

#[allow(unsafe_code)]
mod common;
mod fixtures;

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
#[path = "integration/discovery.rs"]
mod discovery;
#[path = "integration/inspect.rs"]
mod inspect;
#[path = "integration/launch_lifecycle.rs"]
mod launch_lifecycle;
#[path = "integration/merge.rs"]
mod merge;
#[path = "integration/output.rs"]
mod output;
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
#[path = "integration/store_listing_history.rs"]
mod store_listing_history;
#[path = "integration/store_mutations.rs"]
mod store_mutations;
#[path = "integration/transactions.rs"]
mod transactions;
#[path = "integration/worktrees.rs"]
mod worktrees;
