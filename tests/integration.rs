#![deny(unsafe_code)]

#[allow(unsafe_code)]
mod common;
mod fixtures;

#[path = "integration/adversarial_chunk2.rs"]
mod adversarial_chunk2;
#[path = "integration/adversarial_edge_cases.rs"]
mod adversarial_edge_cases;
#[path = "integration/build_version.rs"]
mod build_version;
#[path = "integration/checkout_worktree_sh_parity.rs"]
mod checkout_worktree_sh_parity;
#[path = "integration/cleanup_parity.rs"]
mod cleanup_parity;
#[path = "integration/cli_parity.rs"]
mod cli_parity;
#[path = "integration/command_editor_parity.rs"]
mod command_editor_parity;
#[path = "integration/coverage_holes.rs"]
mod coverage_holes;
#[path = "integration/e2e_full_port.rs"]
mod e2e_full_port;
#[path = "integration/hardening_regressions.rs"]
mod hardening_regressions;
#[path = "integration/launch_lifecycle_parity.rs"]
mod launch_lifecycle_parity;
#[path = "integration/merge_parity.rs"]
mod merge_parity;
#[path = "integration/output_parity.rs"]
mod output_parity;
#[path = "integration/parallel_parity.rs"]
mod parallel_parity;
#[path = "integration/pi_launcher_workflows.rs"]
mod pi_launcher_workflows;
#[path = "integration/presentation_parity.rs"]
mod presentation_parity;
#[path = "integration/sha256_and_reftable.rs"]
mod sha256_and_reftable;
#[path = "integration/show_glow.rs"]
mod show_glow;
#[path = "integration/state_locking_parity.rs"]
mod state_locking_parity;
#[path = "integration/status_parity.rs"]
mod status_parity;
#[path = "integration/store_listing_history_parity.rs"]
mod store_listing_history_parity;
#[path = "integration/store_mutation_hardening.rs"]
mod store_mutation_hardening;
