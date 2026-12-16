use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::discovery::{DiscoveryEnv, OpenedRepository};
use crate::state::{LockError, probe_lock_held, repo_state_dir, validate_existing_state_dir};
use crate::store::{TaskStore, format_id};
use crate::sys::{self, InteractiveSignalGuard};
use crate::terminal::Presentation;

use super::WorkflowError;
use super::paths::PathFormatter;
use super::sessions::{read_task_session, run_lock_path, task_lock_path};

pub const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Copy)]
pub struct StopOptions {
    pub no_wait: bool,
    pub wait_timeout: Duration,
    pub install_signals: bool,
}

impl Default for StopOptions {
    fn default() -> Self {
        Self {
            no_wait: false,
            wait_timeout: STOP_WAIT_TIMEOUT,
            install_signals: true,
        }
    }
}

#[derive(Debug, Clone)]
struct StopTarget {
    id: String,
    title: String,
    pid: u32,
    run_lock: PathBuf,
    task_lock: PathBuf,
}

#[derive(Debug)]
enum TargetState {
    Ready(StopTarget),
    Signaled(StopTarget),
    Stopped { id: String, title: String, pid: u32 },
    Failed(String),
}

fn validate_target_pid(id: &str, pid: u32, self_pid: u32) -> Result<u32, String> {
    if pid == self_pid {
        return Err(format!(
            "{id}: refusing to signal current process PID {pid}"
        ));
    }
    if pid <= 1 || libc::pid_t::try_from(pid).is_err() {
        return Err(format!("{id}: refusing to signal invalid runner PID {pid}"));
    }
    Ok(pid)
}

fn classify_not_running_with<FProbe>(id: &str, task_lock: &Path, probe: &mut FProbe) -> String
where
    FProbe: FnMut(&Path) -> Result<bool, LockError>,
{
    match probe(task_lock) {
        Ok(true) => {
            format!("{id} is not running an agent (another task operation is in progress)")
        }
        Ok(false) => format!("{id} is not running"),
        Err(e) => format!("{id}: {e}"),
    }
}

fn inspect_stop_target(
    state_dir: &Path,
    prefix: &str,
    number: usize,
    title: String,
) -> Result<StopTarget, String> {
    let id = format_id(prefix, number);
    let run_lock = run_lock_path(state_dir, number);
    let task_lock = task_lock_path(state_dir, prefix, number);

    let run_held = probe_lock_held(&run_lock).map_err(|e| format!("{id}: {e}"))?;
    if !run_held {
        return Err(classify_not_running_with(
            &id,
            &task_lock,
            &mut probe_lock_held,
        ));
    }

    let Some(record) = read_task_session(state_dir, number).map_err(|e| format!("{id}: {e}"))?
    else {
        return Err(format!(
            "{id}: run lock is held but claim-{number}.json is missing"
        ));
    };

    let Some(pid) = record.pid else {
        return Err(format!(
            "{id}: run lock is held but no runner PID is recorded in claim-{number}.json"
        ));
    };
    let pid = validate_target_pid(&id, pid, std::process::id())?;

    Ok(StopTarget {
        id,
        title,
        pid,
        run_lock,
        task_lock,
    })
}

fn signal_stop_target_with<FProbe, FSignal>(
    target: StopTarget,
    paths: &PathFormatter,
    mut probe: FProbe,
    mut signal: FSignal,
) -> TargetState
where
    FProbe: FnMut(&Path) -> Result<bool, LockError>,
    FSignal: FnMut(u32, i32) -> io::Result<()>,
{
    match probe(&target.run_lock) {
        Ok(true) => {}
        Ok(false) => {
            return TargetState::Failed(classify_not_running_with(
                &target.id,
                &target.task_lock,
                &mut probe,
            ));
        }
        Err(e) => return TargetState::Failed(format!("{}: {e}", target.id)),
    }

    if let Err(msg) = validate_target_pid(&target.id, target.pid, std::process::id()) {
        return TargetState::Failed(msg);
    }

    match signal(target.pid, libc::SIGTERM) {
        Ok(()) => TargetState::Signaled(target),
        Err(err) if err.raw_os_error() == Some(libc::ESRCH) => match probe(&target.run_lock) {
            Ok(false) => TargetState::Stopped {
                id: target.id,
                title: target.title,
                pid: target.pid,
            },
            Ok(true) => TargetState::Failed(format!(
                "{}: runner PID {} is no longer running (ESRCH), but {} is still held",
                target.id,
                target.pid,
                paths.format_path(&target.run_lock),
            )),
            Err(e) => TargetState::Failed(format!("{}: {e}", target.id)),
        },
        Err(err) if err.raw_os_error() == Some(libc::EPERM) => TargetState::Failed(format!(
            "{}: permission denied signaling runner PID {} (EPERM)",
            target.id, target.pid,
        )),
        Err(err) => TargetState::Failed(format!(
            "{}: failed to signal runner PID {}: {err}",
            target.id, target.pid,
        )),
    }
}

fn target_locks_released<FProbe>(target: &StopTarget, probe: &mut FProbe) -> Result<bool, String>
where
    FProbe: FnMut(&Path) -> Result<bool, LockError>,
{
    if probe(&target.run_lock).map_err(|e| format!("{}: {e}", target.id))? {
        return Ok(false);
    }
    if probe(&target.task_lock).map_err(|e| format!("{}: {e}", target.id))? {
        return Ok(false);
    }
    Ok(true)
}

fn timeout_lock_path<'a, FProbe>(target: &'a StopTarget, probe: &mut FProbe) -> &'a Path
where
    FProbe: FnMut(&Path) -> Result<bool, LockError>,
{
    if matches!(probe(&target.run_lock), Ok(true)) {
        &target.run_lock
    } else {
        &target.task_lock
    }
}

fn wait_for_targets_with<FProbe>(
    states: &mut [TargetState],
    paths: &PathFormatter,
    opts: StopOptions,
    mut probe: FProbe,
) -> Result<(), WorkflowError>
where
    FProbe: FnMut(&Path) -> Result<bool, LockError>,
{
    let signal_guard = if opts.install_signals {
        Some(InteractiveSignalGuard::install().map_err(|e| WorkflowError::Message(e.to_string()))?)
    } else {
        None
    };

    let deadline = Instant::now() + opts.wait_timeout;
    loop {
        if let Some(sig) = signal_guard
            .as_ref()
            .and_then(InteractiveSignalGuard::pending_stop_signal)
        {
            return Err(WorkflowError::Interrupted(sig));
        }

        let mut remaining = 0usize;
        for slot in states.iter_mut() {
            let next_state = match slot {
                TargetState::Signaled(target) => match target_locks_released(target, &mut probe) {
                    Ok(true) => Some(TargetState::Stopped {
                        id: target.id.clone(),
                        title: target.title.clone(),
                        pid: target.pid,
                    }),
                    Ok(false) => {
                        remaining += 1;
                        None
                    }
                    Err(msg) => Some(TargetState::Failed(msg)),
                },
                _ => None,
            };
            if let Some(updated) = next_state {
                *slot = updated;
            }
        }

        if remaining == 0 {
            return Ok(());
        }

        let now = Instant::now();
        if now >= deadline {
            for slot in states.iter_mut() {
                if let TargetState::Signaled(target) = slot {
                    let stuck = timeout_lock_path(target, &mut probe);
                    *slot = TargetState::Failed(format!(
                        "{}: timed out waiting for runner PID {} to release {}",
                        target.id,
                        target.pid,
                        paths.format_path(stuck),
                    ));
                }
            }
            return Ok(());
        }

        let step = STOP_POLL_INTERVAL.min(deadline - now);
        if let Some(ref guard) = signal_guard {
            if let Some(sig) = guard.wait_for_stop_timeout(step) {
                return Err(WorkflowError::Interrupted(sig));
            }
        } else {
            std::thread::sleep(step);
        }
    }
}

fn write_stop_outcome(
    out: &mut dyn Write,
    pres: Presentation,
    verb: &str,
    id: &str,
    title: &str,
    pid: u32,
) -> io::Result<()> {
    let task_disp = if title.is_empty() {
        pres.paint(id, "4")
    } else {
        format!("{} ({})", pres.paint(id, "4"), pres.paint(title, "3"))
    };
    writeln!(out, "{verb} {task_disp} (pid {pid}).")
}

/// Gracefully stop one or more active task runs by sending `SIGTERM` to each
/// task's verified runner PID and (unless `opts.no_wait` is set) waiting
/// concurrently for every signaled task's `run_lock` and `task_lock` to be
/// released.
#[expect(
    clippy::too_many_arguments,
    reason = "public workflow entry point taking explicit repo, env, store, cwd, numbers, options, and output sink"
)]
pub fn stop_tasks(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &TaskStore<'_>,
    cwd: &Path,
    numbers: &[usize],
    opts: StopOptions,
    out: &mut dyn Write,
    out_pres: Presentation,
) -> Result<(), WorkflowError> {
    let state_dir = repo_state_dir(&opened.common_dir);
    let _ = validate_existing_state_dir(&state_dir).map_err(WorkflowError::Message)?;
    let paths = PathFormatter::for_env(cwd, env);

    // Phase 1: Inspect all targets without mutating state or signaling.
    let mut states = Vec::with_capacity(numbers.len());
    for &number in numbers {
        let state = match store.read_working(number) {
            Ok(task) => {
                match inspect_stop_target(&state_dir, &store.config.prefix, number, task.title) {
                    Ok(target) => TargetState::Ready(target),
                    Err(msg) => TargetState::Failed(msg),
                }
            }
            Err(msg) => TargetState::Failed(msg),
        };
        states.push(state);
    }

    // Phase 2: Signal all active targets before waiting so teardowns overlap.
    for slot in &mut states {
        let prev = std::mem::replace(slot, TargetState::Failed(String::new()));
        *slot = match prev {
            TargetState::Ready(target) => {
                signal_stop_target_with(target, &paths, probe_lock_held, sys::try_signal_pid)
            }
            other => other,
        };
    }

    // Phase 3: Wait concurrently for all signaled targets unless `--no-wait`.
    if !opts.no_wait
        && states
            .iter()
            .any(|state| matches!(state, TargetState::Signaled(_)))
    {
        wait_for_targets_with(&mut states, &paths, opts, probe_lock_held)?;
    }

    // Phase 4: Report per-task outcomes in CLI order.
    let mut errors = Vec::new();
    for state in states {
        match state {
            TargetState::Stopped { id, title, pid } => {
                if let Err(e) = write_stop_outcome(out, out_pres, "Stopped", &id, &title, pid) {
                    errors.push(e.to_string());
                }
            }
            TargetState::Signaled(target) => {
                if let Err(e) = write_stop_outcome(
                    out,
                    out_pres,
                    "Sent SIGTERM to",
                    &target.id,
                    &target.title,
                    target.pid,
                ) {
                    errors.push(e.to_string());
                }
            }
            TargetState::Failed(msg) => errors.push(msg),
            TargetState::Ready(_) => {}
        }
    }
    if let Err(e) = out.flush() {
        errors.push(e.to_string());
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(WorkflowError::Message(errors.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::workflow::sessions::{TaskSessionRecord, write_task_session};
    use crate::state::StateLock;
    use std::cell::Cell;
    use std::fs;
    use tempfile::TempDir;

    fn sample_target(dir: &Path, pid: u32) -> StopTarget {
        StopTarget {
            id: "DEMO-1".to_string(),
            title: "Sample task".to_string(),
            pid,
            run_lock: run_lock_path(dir, 1),
            task_lock: task_lock_path(dir, "DEMO", 1),
        }
    }

    #[test]
    fn validate_target_pid_rejects_unsafe_and_self_pids() {
        let self_pid = std::process::id();
        for bad in [0, 1, u32::MAX] {
            let err = validate_target_pid("DEMO-1", bad, self_pid).unwrap_err();
            assert!(
                err.contains("refusing to signal invalid runner PID"),
                "pid={bad}: {err}"
            );
        }
        let self_err = validate_target_pid("DEMO-1", self_pid, self_pid).unwrap_err();
        assert!(
            self_err.contains("refusing to signal current process PID"),
            "{self_err}"
        );

        let safe_pid = if self_pid == 42_000 { 42_001 } else { 42_000 };
        assert_eq!(
            validate_target_pid("DEMO-1", safe_pid, self_pid),
            Ok(safe_pid)
        );
    }

    #[test]
    fn inspect_stop_target_distinguishes_idle_non_run_lock_and_claim_errors() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("tasks");
        fs::create_dir(&state_dir).unwrap();

        // 1. Neither run_lock nor task_lock held -> idle task diagnostic.
        let idle_err = inspect_stop_target(&state_dir, "DEMO", 1, "Idle".to_string()).unwrap_err();
        assert_eq!(idle_err, "DEMO-1 is not running");

        // 2. Only task_lock held (e.g. merge or edit) -> non-run operation diagnostic.
        let task_lock = StateLock::try_exclusive(&task_lock_path(&state_dir, "DEMO", 1)).unwrap();
        let op_err = inspect_stop_target(&state_dir, "DEMO", 1, "Merging".to_string()).unwrap_err();
        assert!(
            op_err.contains("is not running an agent") && op_err.contains("another task operation"),
            "got: {op_err}"
        );
        drop(task_lock);

        // 3. run_lock held but claim-1.json missing.
        let _run_lock = StateLock::try_exclusive(&run_lock_path(&state_dir, 1)).unwrap();
        let missing_claim =
            inspect_stop_target(&state_dir, "DEMO", 1, "Missing claim".to_string()).unwrap_err();
        assert!(
            missing_claim.contains("claim-1.json is missing"),
            "got: {missing_claim}"
        );

        // 4. run_lock held, claim exists without pid.
        write_task_session(
            &state_dir,
            1,
            &TaskSessionRecord {
                worktree: "/tmp/wt-1".to_string(),
                branch: "task/demo-1".to_string(),
                pid: None,
                ..Default::default()
            },
        )
        .unwrap();
        let no_pid = inspect_stop_target(&state_dir, "DEMO", 1, "No PID".to_string()).unwrap_err();
        assert!(
            no_pid.contains("no runner PID is recorded"),
            "got: {no_pid}"
        );

        // 5. run_lock held, claim has unsafe pid (0, 1, self PID).
        for bad_pid in [0, 1, std::process::id()] {
            write_task_session(
                &state_dir,
                1,
                &TaskSessionRecord {
                    worktree: "/tmp/wt-1".to_string(),
                    branch: "task/demo-1".to_string(),
                    pid: Some(bad_pid),
                    ..Default::default()
                },
            )
            .unwrap();
            let bad_err =
                inspect_stop_target(&state_dir, "DEMO", 1, "Bad PID".to_string()).unwrap_err();
            assert!(
                bad_err.contains("refusing to signal"),
                "bad_pid={bad_pid}: {bad_err}"
            );
        }

        // 6. run_lock held with valid pid -> Ok(StopTarget).
        let safe_pid = if std::process::id() == 99_999 {
            99_998
        } else {
            99_999
        };
        write_task_session(
            &state_dir,
            1,
            &TaskSessionRecord {
                worktree: "/tmp/wt-1".to_string(),
                branch: "task/demo-1".to_string(),
                pid: Some(safe_pid),
                ..Default::default()
            },
        )
        .unwrap();
        let target = inspect_stop_target(&state_dir, "DEMO", 1, "Live".to_string()).unwrap();
        assert_eq!(target.id, "DEMO-1");
        assert_eq!(target.pid, safe_pid);
    }

    #[test]
    fn signal_stop_target_handles_pre_signal_release_esrch_races_and_eperm() {
        let tmp = TempDir::new().unwrap();
        let paths = PathFormatter::default();
        let safe_pid = if std::process::id() == 77_777 {
            77_778
        } else {
            77_777
        };

        // 1. Pre-signal re-probe sees run_lock released -> refuses to call signal().
        let signaled = Cell::new(false);
        let state = signal_stop_target_with(
            sample_target(tmp.path(), safe_pid),
            &paths,
            |_| Ok(false),
            |_, _| {
                signaled.set(true);
                Ok(())
            },
        );
        assert!(!signaled.get(), "must not signal after run_lock released");
        assert!(matches!(state, TargetState::Failed(ref msg) if msg == "DEMO-1 is not running"));

        // 2. Benign exit race: pre-signal probe is true, kill returns ESRCH, post-ESRCH probe is false -> Stopped.
        let calls = Cell::new(0usize);
        let state = signal_stop_target_with(
            sample_target(tmp.path(), safe_pid),
            &paths,
            |_| {
                let n = calls.get();
                calls.set(n + 1);
                Ok(n == 0)
            },
            |pid, sig| {
                assert_eq!(pid, safe_pid);
                assert_eq!(sig, libc::SIGTERM);
                Err(io::Error::from_raw_os_error(libc::ESRCH))
            },
        );
        assert!(matches!(
            state,
            TargetState::Stopped { ref id, pid, .. } if id == "DEMO-1" && pid == safe_pid
        ));

        // 3. Stale leader: kill returns ESRCH while run_lock is STILL held -> actionable error naming PID and lock.
        let state = signal_stop_target_with(
            sample_target(tmp.path(), safe_pid),
            &paths,
            |_| Ok(true),
            |_, _| Err(io::Error::from_raw_os_error(libc::ESRCH)),
        );
        match state {
            TargetState::Failed(msg) => {
                assert!(msg.contains(&safe_pid.to_string()), "missing PID: {msg}");
                assert!(msg.contains("run-1.lock"), "missing run_lock: {msg}");
                assert!(msg.contains("ESRCH"), "missing ESRCH: {msg}");
            }
            other => panic!("expected stale-leader failure, got {other:?}"),
        }

        // 4. EPERM -> clear permission denied diagnostic.
        let state = signal_stop_target_with(
            sample_target(tmp.path(), safe_pid),
            &paths,
            |_| Ok(true),
            |_, _| Err(io::Error::from_raw_os_error(libc::EPERM)),
        );
        match state {
            TargetState::Failed(msg) => {
                assert!(msg.contains("permission denied"), "{msg}");
                assert!(msg.contains(&safe_pid.to_string()), "{msg}");
                assert!(msg.contains("EPERM"), "{msg}");
            }
            other => panic!("expected EPERM failure, got {other:?}"),
        }
    }

    #[test]
    fn wait_for_targets_times_out_cleanly_when_lock_remains_held() {
        let tmp = TempDir::new().unwrap();
        let paths = PathFormatter::default();
        let safe_pid = if std::process::id() == 88_888 {
            88_889
        } else {
            88_888
        };
        let target = sample_target(tmp.path(), safe_pid);
        let run_lock = target.run_lock.clone();
        let mut states = vec![TargetState::Signaled(target)];

        wait_for_targets_with(
            &mut states,
            &paths,
            StopOptions {
                no_wait: false,
                wait_timeout: Duration::from_millis(30),
                install_signals: false,
            },
            |p| Ok(p == run_lock),
        )
        .unwrap();

        match &states[0] {
            TargetState::Failed(msg) => {
                assert!(msg.contains("timed out"), "{msg}");
                assert!(msg.contains(&safe_pid.to_string()), "{msg}");
                assert!(msg.contains("run-1.lock"), "{msg}");
            }
            other => panic!("expected timeout failure, got {other:?}"),
        }
    }
}
