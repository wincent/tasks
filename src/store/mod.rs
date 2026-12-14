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
pub use bootstrap::{ensure_tasks_excluded, verify_history_independence};
pub use history::*;
pub(crate) use scan::BatchTicketReader;
pub use scan::ScanResult;
pub use task::*;
pub use topics::{resolve_task_destination, validate_destination_name};

/// Path to the shared metadata lock file (`<common_dir>/tasks/lock`),
/// matching Go `internal/store/session.go`.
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
