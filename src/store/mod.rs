mod archive;
mod artifacts;
mod bootstrap;
mod commit;
mod crud;
mod history;
mod scan;
mod task;
mod topics;

use std::path::{Path, PathBuf};

use crate::discovery::{DiscoveryEnv, OpenedRepository};
use crate::state::repo_state_dir;

pub use archive::{ArchivePlan, PlannedArchiveTicket};
pub use bootstrap::verify_history_independence;
pub use history::*;
pub(crate) use scan::BatchTicketReader;
pub use scan::ScanResult;
pub use task::*;
pub(crate) use task::{
    append_note, format_id, format_new_task, format_repo_config, has_merge_conflict, parse_number,
    parse_repo_config, parse_status, parse_title_header, parse_topic, valid_prefix, valid_status,
    valid_title, valid_topic, with_description, with_title,
};
pub(crate) use topics::{resolve_task_destination, validate_destination_name};

/// Path to the shared metadata lock file (`<common_dir>/tasks/lock`).
pub fn metadata_lock_path(common_dir: &Path) -> PathBuf {
    repo_state_dir(common_dir).join("lock")
}

/// Metadata store anchored at `refs/heads/tasks` and its optional linked worktree
/// at `<parent(common_dir)>/tasks`.
pub struct TaskStore<'a> {
    pub opened: &'a OpenedRepository,
    pub env: &'a DiscoveryEnv,
    pub config: RepoConfig,
    /// Path where the `tasks` worktree lives (or would live if checked out).
    pub worktree_path: PathBuf,
    /// `true` if `worktree_path` is checked out and backed by `refs/heads/tasks`.
    pub checked_out: bool,
    pub head_id: gix::ObjectId,
}
