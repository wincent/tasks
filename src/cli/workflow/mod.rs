mod cleanup;
mod detached;
mod editor;
mod hooks;
mod launch;
mod merge;
mod parallel;
mod paths;
mod sessions;
mod status;
mod stop;
mod watch;
mod worktrees;

pub use cleanup::run_cleanup;
pub use detached::{DetachedLaunch, DetachedReady, DetachedReadyReporter, DetachedRuntime};
pub(crate) use detached::{launch_detached_background, run_detached_command};
pub use editor::{EditorDraft, EditorRunError};
pub(crate) use editor::{create_editor_draft, resolve_editor_command, run_editor_command};
pub(crate) use launch::launch_pi_with_status;
pub use launch::{IoPresentation, LaunchEnv, LaunchOptions, launch_pi_with_detached};
pub use merge::merge_task_with_presentation_and_cwd;
pub(crate) use parallel::find_executable_in_path;
pub use parallel::{
    PARALLEL_TERMINATE_GRACE, ParallelError, ParallelRunOptions, ParallelWorkerCmdBuilder,
    launch_parallel_runs_with_stdout_status, run_log_path,
};
pub(crate) use paths::canonicalize_best_effort;
pub use paths::{HomeAbbreviator, PathFormatter};
pub use sessions::{
    PiSessionDirs, TaskSessionRecord, acquire_task_lock, checkout_session_path,
    legacy_session_launch_path, prepare_pi_session, read_task_session, run_lock_path,
    task_lock_path, write_task_session,
};
pub(crate) use sessions::{check_task_unlocked, legacy_session};
pub(crate) use status::render_status_report;
pub use status::{
    ActivityState, DescribedTaskActivity, StatusReport, StatusReportResult, StatusTaskEntry,
    build_status_report_with_errors, describe_task_activity_in_state,
};
pub(crate) use stop::{StopOptions, stop_tasks};
pub(crate) use watch::watch_status_interactive;
pub use watch::{
    WATCH_ENTER, WATCH_IDLE_POLL_INTERVAL, WATCH_LEAVE, WATCH_POLL_INTERVAL, WatchError,
    WatchProgramStatus, WatchSnapshot, WatchStateCollector, WatchWaitEvent, WatchedTask,
    watch_status_loop_with_status, watch_status_scoped_with_clock, watch_status_with_clock,
};
pub(crate) use worktrees::task_branch_number;
pub use worktrees::{
    TaskCheckout, checkout_use_lock_path, ensure_task_worktree, find_checkout,
    planned_worktree_parent,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowError {
    Message(String),
    Exit {
        code: i32,
        message: String,
    },
    Interrupted(i32),
    /// Error has already been presented directly to stderr or a background log
    /// file and should exit with `code` without a duplicate `tasks: ...` diagnostic.
    Reported(i32),
}

impl WorkflowError {
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Message(_) => 1,
            Self::Exit { code, .. } | Self::Reported(code) => {
                if *code != 0 {
                    *code
                } else {
                    1
                }
            }
            Self::Interrupted(sig) => 128 + sig,
        }
    }
}

impl From<String> for WorkflowError {
    fn from(msg: String) -> Self {
        Self::Message(msg)
    }
}
