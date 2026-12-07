mod cleanup;
mod detached;
mod editor;
mod hooks;
mod launch;
mod merge;
mod parallel;
mod sessions;
mod status;
mod watch;
mod worktrees;

pub use cleanup::{CleanupCandidate, apply_cleanup, find_cleanup_candidates, run_cleanup};
pub use detached::{
    DetachedLaunch, DetachedReady, DetachedReadyReporter, DetachedRuntime,
    launch_detached_background, print_detached_launch, run_detached_command,
};
pub use editor::{
    EditorDraft, EditorRunError, create_editor_draft, resolve_editor_command, run_editor_command,
};
pub use hooks::{resolve_hooks_dir, run_hook_if_present, run_hook_if_present_streaming};
pub use launch::{launch_pi_with_detached, launch_pi_with_status};
pub use merge::{merge_task, merge_task_with_presentation, merge_task_with_presentation_and_cwd};
pub use parallel::{
    PARALLEL_TERMINATE_GRACE, ParallelError, ParallelRunOptions, ParallelWorkerCmdBuilder,
    find_executable_in_path, launch_parallel_runs, launch_parallel_runs_with_stdout_status,
    run_log_path,
};
pub use sessions::{
    TaskSessionRecord, acquire_task_lock, check_task_unlocked, checkout_session_path,
    legacy_session, legacy_session_launch_path, pi_sessions_dir, prepare_pi_session,
    read_task_session, run_lock_path, task_lock_busy_error, task_lock_path, write_task_session,
};
pub use status::{
    ActivityState, DescribedTaskActivity, HomeAbbreviator, StatusReport, StatusReportResult,
    StatusTaskEntry, abbreviate_home, build_status_report, build_status_report_with_errors,
    describe_task_activity, describe_task_activity_in_state, render_status_report,
};
pub use watch::{
    SessionActivityCache, WATCH_COMPACT_THRESHOLD, WATCH_ENTER, WATCH_FAST_STEP,
    WATCH_FAST_THRESHOLD, WATCH_IDLE_POLL_INTERVAL, WATCH_LEAVE, WATCH_POLL_INTERVAL,
    WATCH_SLOW_STEP, WatchError, WatchProgramStatus, WatchSnapshot, WatchStateCollector,
    WatchWaitEvent, WatchedTask, format_activity_duration, format_elapsed_duration,
    format_watch_frame, next_activity_step, next_elapsed_step, next_watch_wait, render_watch_lines,
    watch_snapshot_idle, watch_state_interval, watch_status_interactive, watch_status_loop,
    watch_status_loop_with_status, watch_status_scoped_with_clock, watch_status_with_clock,
};
pub use worktrees::{
    TaskCheckout, checkout_use_lock_path, default_task_worktree_dir, ensure_task_worktree,
    ensure_worktree_parent, find_checkout, find_selected_checkout, find_task_worktree,
    is_task_branch_for_id, planned_worktree_parent, task_branch_name, task_branch_number,
    task_worktree_name,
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
