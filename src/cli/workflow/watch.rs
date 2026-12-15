use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
use crate::query::parse_rfc3339_system_time;
use crate::state::{LockProbeCache, repo_state_dir};
use crate::store::{TaskStore, format_id};
use crate::sys::{self, WatchSignals};
use crate::tail::{ActivityTracker, SessionActivity};
use crate::terminal::{self, Presentation, ProgramStatus};

use super::paths::PathFormatter;
use super::sessions::{TaskSessionRecord, open_validated_session};
use super::status::{ActivityState, StatusTaskEntry, describe_task_activity_with_probe};

const WATCH_FAST_THRESHOLD: Duration = Duration::from_secs(30);
const WATCH_COMPACT_THRESHOLD: Duration = Duration::from_secs(120);
const WATCH_FAST_STEP: Duration = Duration::from_millis(100);
const WATCH_SLOW_STEP: Duration = Duration::from_secs(1);
pub const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(250);
pub const WATCH_IDLE_POLL_INTERVAL: Duration = Duration::from_secs(1);

pub const WATCH_ENTER: &str = "\x1b[?1049h\x1b[?25l";
pub const WATCH_LEAVE: &str = "\x1b[?25h\x1b[?1049l";

fn format_elapsed_duration(d: Duration) -> String {
    let total_secs = d.as_secs();
    if total_secs < WATCH_COMPACT_THRESHOLD.as_secs() {
        return format!("{total_secs}s");
    }
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{hours}h{mins}m{secs}s")
    } else {
        format!("{mins}m{secs}s")
    }
}

fn format_activity_duration(d: Duration) -> String {
    if d < WATCH_FAST_THRESHOLD {
        let tenths = d.as_millis() / 100;
        return format!("{}.{}s", tenths / 10, tenths % 10);
    }
    format_elapsed_duration(d)
}

fn next_activity_step(age: Duration) -> Duration {
    if age < WATCH_FAST_THRESHOLD {
        let step_ns = WATCH_FAST_STEP.as_nanos();
        let rem = age.as_nanos() % step_ns;
        Duration::from_nanos((step_ns - rem) as u64)
    } else {
        let step_ns = WATCH_SLOW_STEP.as_nanos();
        let rem = age.as_nanos() % step_ns;
        Duration::from_nanos((step_ns - rem) as u64)
    }
}

fn next_elapsed_step(elapsed: Duration) -> Duration {
    let step_ns = WATCH_SLOW_STEP.as_nanos();
    let rem = elapsed.as_nanos() % step_ns;
    Duration::from_nanos((step_ns - rem) as u64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionKey {
    worktree: String,
    session_file: String,
    session_id: String,
}

struct TrackedSession {
    key: SessionKey,
    tracker: ActivityTracker,
}

/// Incremental per-task Pi session activity cache.
#[derive(Default)]
struct SessionActivityCache {
    sessions: HashMap<usize, TrackedSession>,
}

impl SessionActivityCache {
    fn new() -> Self {
        Self::default()
    }

    fn poll(
        &mut self,
        number: usize,
        record: Option<&TaskSessionRecord>,
        now: SystemTime,
    ) -> Option<SessionActivity> {
        let Some(rec) = record else {
            self.sessions.remove(&number);
            return None;
        };
        if rec.session_file.is_empty() {
            self.sessions.remove(&number);
            return None;
        }
        let key = SessionKey {
            worktree: rec.worktree.clone(),
            session_file: rec.session_file.clone(),
            session_id: rec.session_id.clone().unwrap_or_default(),
        };
        if let Some(existing) = self.sessions.get_mut(&number) {
            if existing.key == key {
                if let Ok(act) = existing.tracker.poll_at(now) {
                    return act;
                }
            }
            self.sessions.remove(&number);
        }
        let file = open_validated_session(rec).ok().flatten()?;
        let mut tracker = ActivityTracker::new(file, PathBuf::from(&rec.session_file)).ok()?;
        let act = tracker.poll_at(now).ok()?;
        self.sessions
            .insert(number, TrackedSession { key, tracker });
        act
    }

    fn prune(&mut self, seen: &HashSet<usize>) {
        self.sessions.retain(|n, _| seen.contains(n));
    }

    fn close(&mut self) {
        self.sessions.clear();
    }
}

#[derive(Debug, Clone)]
pub struct WatchedTask {
    pub info: StatusTaskEntry,
    pub activity: Option<SessionActivity>,
    pub elapsed: Duration,
    pub started_at: Option<SystemTime>,
    pub has_elapsed: bool,
    pub ticking: bool,
}

impl WatchedTask {
    pub fn elapsed_at(&self, now: SystemTime) -> Duration {
        let mut d = self.elapsed;
        if self.ticking {
            if let Some(started) = self.started_at {
                if let Ok(delta) = now.duration_since(started) {
                    d = d.saturating_add(delta);
                }
            }
        }
        d
    }
}

#[derive(Debug, Clone, Default)]
pub struct WatchSnapshot {
    pub tasks: Vec<WatchedTask>,
    pub merging: bool,
    pub err: Option<String>,
}

fn watch_snapshot_idle(snapshot: &WatchSnapshot) -> bool {
    snapshot.err.is_none() && !snapshot.merging && snapshot.tasks.is_empty()
}

fn watch_state_interval(snapshot: &WatchSnapshot) -> Duration {
    if watch_snapshot_idle(snapshot) {
        WATCH_IDLE_POLL_INTERVAL
    } else {
        WATCH_POLL_INTERVAL
    }
}

fn next_watch_wait(snapshot: &WatchSnapshot, now: SystemTime) -> (Duration, bool) {
    let mut wait = watch_state_interval(snapshot);
    let mut poll_on_wake = true;
    for task in &snapshot.tasks {
        if let Some(ref act) = task.activity {
            let age = now.duration_since(act.at).unwrap_or(Duration::ZERO);
            let step = next_activity_step(age);
            if step < wait {
                wait = step;
                poll_on_wake = false;
            }
        }
        if task.ticking {
            let step = next_elapsed_step(task.elapsed_at(now));
            if step < wait {
                wait = step;
                poll_on_wake = false;
            }
        }
    }
    (wait, poll_on_wake)
}

fn render_watch_lines(
    p: Presentation,
    paths: &PathFormatter,
    prefix: &str,
    columns: usize,
    snapshot: &WatchSnapshot,
    now: SystemTime,
) -> Vec<String> {
    let mut lines = Vec::new();
    if snapshot.merging {
        lines.push(p.label("A local merge operation is in progress.", "🔄", "1;36"));
    }
    for task in &snapshot.tasks {
        let mut status = p.status(&task.info.status);
        let mut meta = Vec::new();
        if task.has_elapsed {
            meta.push(format_elapsed_duration(task.elapsed_at(now)));
        }
        if let Some(pid) = task.info.pid.filter(|&pid| pid > 0) {
            meta.push(format!("pid {pid}"));
        }
        if !meta.is_empty() {
            status = format!("{status} ({})", meta.join(", "));
        }
        let mut headline = format!(
            "{}  {}",
            p.paint(&format_id(prefix, task.info.number), "4"),
            status
        );
        let mut title = p.inline(&task.info.title);
        if columns > 0 {
            let avail = columns as isize
                - terminal::display_width(&terminal::plain(&headline)) as isize
                - 2;
            title = terminal::ellipsize(&title, avail);
        }
        if !title.is_empty() {
            headline.push_str("  ");
            headline.push_str(&p.paint(&title, "3"));
        }
        lines.push(headline);
        if let Some(ref wt) = task.info.worktree {
            if !wt.is_empty() {
                lines.push(format!("  Checkout: {}", p.inline(&paths.format(wt))));
            }
        }
        if let Some(ref sess) = task.info.session {
            if !sess.is_empty() {
                lines.push(format!("  Session: {}", p.inline(&paths.format(sess))));
            }
        }
        if let Some(ref act) = task.activity {
            let age = now.duration_since(act.at).unwrap_or(Duration::ZERO);
            let line_prefix = format!("  Last activity ({}): ", format_activity_duration(age));
            let mut desc = p.inline(&act.description);
            if columns > 0 {
                let avail = columns as isize - terminal::display_width(&line_prefix) as isize;
                desc = terminal::ellipsize(&desc, avail);
            }
            lines.push(format!("{line_prefix}{desc}"));
        }
        if let Some(ref reason) = task.info.reason {
            if !reason.is_empty() {
                for (i, line) in p.text(reason).split('\n').enumerate() {
                    if i == 0 {
                        lines.push(format!("  {line}"));
                    } else {
                        lines.push(line.to_owned());
                    }
                }
            }
        }
    }
    if snapshot.err.is_none() && !snapshot.merging && snapshot.tasks.is_empty() {
        lines.push("No active runs, merges or blocked tasks.".to_string());
    }
    if let Some(ref err) = snapshot.err {
        for (i, line) in p.text(err).split('\n').enumerate() {
            if i == 0 {
                lines.push(format!("{} {line}", p.paint("Error:", "1;31")));
            } else {
                lines.push(line.to_owned());
            }
        }
    }
    lines
}

fn format_watch_frame(lines: &[String]) -> String {
    let mut out = String::from("\x1b[?2026h\x1b[H");
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(line);
        out.push_str("\x1b[K");
    }
    out.push_str("\x1b[J\x1b[?2026l");
    out
}

/// Tracks OSC 7501 `ProgramStatus` transitions for `tasks status --watch`.
pub struct WatchProgramStatus {
    busy: bool,
    active_tasks: HashSet<usize>,
}

impl Default for WatchProgramStatus {
    fn default() -> Self {
        Self::new()
    }
}

impl WatchProgramStatus {
    pub fn new() -> Self {
        Self {
            busy: false,
            active_tasks: HashSet::new(),
        }
    }

    pub fn observe(
        &mut self,
        snapshot: &WatchSnapshot,
        status: &mut ProgramStatus,
        out: &mut dyn Write,
    ) {
        let mut has_active = false;
        for t in &snapshot.tasks {
            if t.info.status == "active" {
                has_active = true;
                self.active_tasks.insert(t.info.number);
            }
        }
        if has_active || snapshot.merging {
            self.busy = true;
            status.working(out);
            return;
        }
        if !self.busy {
            return;
        }
        self.busy = false;
        let mut failed = snapshot.err.is_some();
        if !failed {
            for t in &snapshot.tasks {
                if t.info.status == "blocked" && self.active_tasks.contains(&t.info.number) {
                    failed = true;
                    break;
                }
            }
        }
        self.active_tasks.clear();
        if failed {
            status.error(out);
        } else {
            status.done(out);
        }
    }

    pub fn close(&mut self, status: &mut ProgramStatus, out: &mut dyn Write) {
        status.clear(out);
    }
}

/// Cached state collector for `tasks status --watch` (lock probes + session
/// activity trackers). When `scope` is `Some`, includes only tasks in `scope`
/// and keeps completed tasks visible until the watch ends (used by
/// `tasks run --parallel`).
pub struct WatchStateCollector {
    state_dir: PathBuf,
    scope: Option<HashSet<usize>>,
    locks: LockProbeCache,
    sessions: SessionActivityCache,
}

impl WatchStateCollector {
    pub fn with_scope(state_dir: PathBuf, scope: Option<HashSet<usize>>) -> Self {
        Self {
            state_dir,
            scope,
            locks: LockProbeCache::new(),
            sessions: SessionActivityCache::new(),
        }
    }

    pub fn collect(
        &mut self,
        store: Option<&TaskStore<'_>>,
        inspect_err: Option<String>,
        now: SystemTime,
    ) -> WatchSnapshot {
        let mut seen_locks = HashSet::new();
        let mut errors: Vec<String> = inspect_err.into_iter().collect();
        let activity_state = match ActivityState::read(&self.state_dir) {
            Ok(state) => state,
            Err(e) => {
                errors.push(e);
                self.locks.prune(&seen_locks);
                self.sessions.prune(&HashSet::new());
                return WatchSnapshot {
                    tasks: Vec::new(),
                    merging: false,
                    err: join_errors(errors),
                };
            }
        };
        let mut merging = false;

        if activity_state.has("merge.lock") {
            let merge_lock = self.state_dir.join("merge.lock");
            seen_locks.insert(merge_lock.clone());
            match self.locks.held(&merge_lock) {
                Ok(held) => merging = held,
                Err(e) => errors.push(e.to_string()),
            }
        }

        let Some(store) = store else {
            self.locks.prune(&seen_locks);
            self.sessions.prune(&HashSet::new());
            return WatchSnapshot {
                tasks: Vec::new(),
                merging,
                err: join_errors(errors),
            };
        };

        let scanned = match store.scan_with_errors(false, false) {
            Ok(res) => {
                errors.extend(res.errors);
                res.tasks
            }
            Err(e) => {
                errors.push(e);
                Vec::new()
            }
        };

        let mut seen_sessions = HashSet::new();
        let mut tasks = Vec::new();
        for task in scanned {
            if let Some(ref scope) = self.scope {
                if !scope.contains(&task.number) {
                    continue;
                }
            }
            let described =
                match describe_task_activity_with_probe(&activity_state, &task, false, |p| {
                    seen_locks.insert(p.to_path_buf());
                    self.locks.held(p).map_err(|e| e.to_string())
                }) {
                    Ok(d) => d,
                    Err(e) => {
                        errors.push(e);
                        continue;
                    }
                };
            if self.scope.is_none() && !matches!(described.status.as_str(), "active" | "blocked") {
                continue;
            }
            let act = if matches!(described.status.as_str(), "active" | "blocked") {
                seen_sessions.insert(task.number);
                self.sessions
                    .poll(task.number, described.record.as_ref(), now)
            } else {
                None
            };
            let mut watched = WatchedTask {
                info: StatusTaskEntry {
                    number: task.number,
                    title: task.title,
                    status: described.status,
                    pid: described.pid,
                    worktree: described.worktree,
                    session: described.session,
                    reason: described.reason,
                },
                activity: act,
                elapsed: Duration::ZERO,
                started_at: None,
                has_elapsed: false,
                ticking: false,
            };
            if let Some(ref record) = described.record {
                let started_at = parse_rfc3339_system_time(&record.started_at);
                match (described.live, started_at) {
                    (true, Some(started)) => {
                        watched.elapsed = record.elapsed_duration();
                        watched.started_at = Some(started);
                        watched.has_elapsed = true;
                        watched.ticking = true;
                    }
                    (false, Some(started)) => {
                        let mut elapsed = record.elapsed_duration();
                        if let Some(ref a) = watched.activity {
                            if let Ok(delta) = a.at.duration_since(started) {
                                elapsed = elapsed.saturating_add(delta);
                            }
                        }
                        watched.elapsed = elapsed;
                        watched.has_elapsed = true;
                    }
                    (_, None) if record.elapsed_ms.is_some() => {
                        watched.elapsed = record.elapsed_duration();
                        watched.has_elapsed = true;
                    }
                    _ => {}
                }
            }
            tasks.push(watched);
        }

        self.locks.prune(&seen_locks);
        self.sessions.prune(&seen_sessions);
        WatchSnapshot {
            tasks,
            merging,
            err: join_errors(errors),
        }
    }

    pub fn close(&mut self) {
        self.locks.close();
        self.sessions.close();
    }
}

fn join_errors(errors: Vec<String>) -> Option<String> {
    if errors.is_empty() {
        None
    } else {
        Some(errors.join("\n"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchError {
    Interrupted(i32),
    Message(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchWaitEvent {
    Timeout,
    Resized,
    Interrupted(i32),
    Done,
}

pub(super) struct WatchSignalGuard {
    inner: WatchSignals,
}

impl WatchSignalGuard {
    pub(super) fn install() -> Result<Self, String> {
        let inner =
            WatchSignals::install().map_err(|e| format!("install watch signal handlers: {e}"))?;
        Ok(Self { inner })
    }

    pub(super) fn stop_read_fd(&self) -> BorrowedFd<'static> {
        self.inner.stop_read_fd()
    }

    pub(super) fn pending_stop_signal(&self) -> Option<i32> {
        self.inner.pending_stop_signal()
    }

    pub(super) fn drain_stale_stop_wake(&self) -> Option<i32> {
        self.inner.drain_stale_stop_wake()
    }

    fn check_pending(&self) -> Option<WatchWaitEvent> {
        if let Some(sig) = self.pending_stop_signal() {
            return Some(WatchWaitEvent::Interrupted(sig));
        }
        if self.inner.take_pending_winch() {
            return Some(WatchWaitEvent::Resized);
        }
        None
    }

    pub(super) fn wait(&self, dur: Duration) -> WatchWaitEvent {
        self.wait_with_done(Some(dur), None)
    }

    pub(super) fn wait_with_done(
        &self,
        dur: Option<Duration>,
        done_fd: Option<BorrowedFd<'_>>,
    ) -> WatchWaitEvent {
        if let Some(ev) = self.check_pending() {
            if matches!(ev, WatchWaitEvent::Resized) {
                self.inner.drain_winch();
            }
            return ev;
        }
        let deadline = dur.map(|d| Instant::now() + d);
        loop {
            let timeout = deadline.map(|dl| dl.saturating_duration_since(Instant::now()));
            let stop_fd = self.inner.stop_read_fd();
            let winch_fd = self.inner.winch_read_fd();
            let poll_res = match done_fd {
                Some(dfd) => sys::poll_readable([stop_fd, winch_fd, dfd], timeout),
                None => sys::poll_readable([stop_fd, winch_fd], timeout)
                    .map(|opt| opt.map(|[s, w]| [s, w, false])),
            };
            let (timed_out, poll_err, [stop_ready, winch_ready, done_ready]) = match poll_res {
                Ok(Some(ready)) => (false, None, ready),
                Ok(None) => (true, None, [false; 3]),
                Err(err) => (false, Some(err), [false; 3]),
            };
            if winch_ready {
                self.inner.drain_winch();
            }
            if let Some(ev) = self.check_pending() {
                return ev;
            }
            if stop_ready {
                if let Some(sig) = self.drain_stale_stop_wake() {
                    return WatchWaitEvent::Interrupted(sig);
                }
            }
            if done_ready {
                return WatchWaitEvent::Done;
            }
            if timed_out || deadline.is_some_and(|dl| Instant::now() >= dl) {
                return WatchWaitEvent::Timeout;
            }
            if let Some(err) = poll_err {
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return WatchWaitEvent::Timeout;
            }
        }
    }
}

pub(super) enum StatusWriter<'a> {
    None,
    SameAsOut(&'a mut ProgramStatus),
    Separate(&'a mut ProgramStatus, &'a mut dyn Write),
}

impl StatusWriter<'_> {
    pub(super) fn working(&mut self, out: &mut dyn Write) {
        match self {
            StatusWriter::None => {}
            StatusWriter::SameAsOut(ps) => ps.working(out),
            StatusWriter::Separate(ps, sink) => ps.working(*sink),
        }
    }

    pub(super) fn finish(&mut self, out: &mut dyn Write, ok: bool, cancelled: bool) {
        match self {
            StatusWriter::None => {}
            StatusWriter::SameAsOut(ps) => ps.finish(out, ok, cancelled),
            StatusWriter::Separate(ps, sink) => ps.finish(*sink, ok, cancelled),
        }
    }
}

fn write_watch_bytes(out: &mut dyn Write, data: &str) -> Result<bool, WatchError> {
    match out.write_all(data.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(WatchError::Message(e.to_string())),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_watch_engine<FNow, FCols, FWait>(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    presentation: Presentation,
    mut status_writer: StatusWriter<'_>,
    scope: Option<HashSet<usize>>,
    mut now_fn: FNow,
    mut columns_fn: FCols,
    mut wait_fn: FWait,
) -> Result<(), WatchError>
where
    FNow: FnMut() -> SystemTime,
    FCols: FnMut() -> usize,
    FWait: FnMut(Duration) -> WatchWaitEvent,
{
    let initial_opened =
        open_fail_closed(cwd, env, &OpenHooks::default()).map_err(WatchError::Message)?;
    let initial_store = TaskStore::open(&initial_opened, env).map_err(WatchError::Message)?;
    let prefix = initial_store.config.prefix.clone();
    let state_dir = repo_state_dir(&initial_opened.common_dir);

    if !write_watch_bytes(out, WATCH_ENTER)? {
        return Ok(());
    }

    let paths = PathFormatter::for_env(cwd, env);
    let mut status_tracker = WatchProgramStatus::new();
    let mut collector = WatchStateCollector::with_scope(state_dir, scope);

    let first_now = now_fn();
    let mut snapshot = collector.collect(Some(&initial_store), None, first_now);
    drop(initial_store);
    drop(initial_opened);

    let mut last_frame = String::new();
    let mut last_poll = first_now;
    let mut first = true;
    let mut poll_due = false;
    let mut force_redraw = false;

    let loop_res = (|| -> Result<(), WatchError> {
        loop {
            let (now, polled) = if first {
                first = false;
                (first_now, true)
            } else {
                let now = now_fn();
                let elapsed_since_poll = now.duration_since(last_poll).unwrap_or(Duration::ZERO);
                if poll_due || elapsed_since_poll >= watch_state_interval(&snapshot) {
                    match open_fail_closed(cwd, env, &OpenHooks::default()) {
                        Ok(opened) => match TaskStore::open(&opened, env) {
                            Ok(store) => {
                                snapshot = collector.collect(Some(&store), None, now);
                            }
                            Err(e) => {
                                snapshot = collector.collect(None, Some(e), now);
                            }
                        },
                        Err(e) => {
                            snapshot = collector.collect(None, Some(e), now);
                        }
                    }
                    last_poll = now;
                    (now, true)
                } else {
                    (now, false)
                }
            };

            let columns = columns_fn();
            let frame = format_watch_frame(&render_watch_lines(
                presentation,
                &paths,
                &prefix,
                columns,
                &snapshot,
                now,
            ));
            if force_redraw || frame != last_frame {
                if !write_watch_bytes(out, &frame)? {
                    return Ok(());
                }
                last_frame = frame;
                force_redraw = false;
            }

            if polled {
                match status_writer {
                    StatusWriter::None => {}
                    StatusWriter::SameAsOut(ref mut ps) => {
                        status_tracker.observe(&snapshot, ps, out);
                    }
                    StatusWriter::Separate(ref mut ps, ref mut ps_out) => {
                        status_tracker.observe(&snapshot, ps, *ps_out);
                    }
                }
            }

            let (wait, wake_for_poll) = next_watch_wait(&snapshot, now);
            poll_due = wake_for_poll;
            match wait_fn(wait) {
                WatchWaitEvent::Timeout => {}
                WatchWaitEvent::Resized => {
                    poll_due = false;
                    force_redraw = true;
                }
                WatchWaitEvent::Interrupted(sig) => {
                    return Err(WatchError::Interrupted(sig));
                }
                WatchWaitEvent::Done => {
                    return Ok(());
                }
            }
        }
    })();

    collector.close();
    // Clear OSC 7501 status before leaving alt-screen so terminal status is reset cleanly.
    match status_writer {
        StatusWriter::None => {}
        StatusWriter::SameAsOut(ps) => {
            status_tracker.close(ps, out);
        }
        StatusWriter::Separate(ps, ps_out) => {
            status_tracker.close(ps, ps_out);
        }
    }
    let _ = write_watch_bytes(out, WATCH_LEAVE);
    loop_res
}

/// Interactive `tasks status --watch` entrypoint installing SIGINT/SIGTERM/SIGWINCH
/// handlers, using dynamic terminal width and OSC 7501 status on `out`.
pub fn watch_status_interactive(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    presentation: Presentation,
    program_status: Option<&mut ProgramStatus>,
) -> Result<(), WatchError> {
    let signals = WatchSignalGuard::install().map_err(WatchError::Message)?;
    let status_writer = match program_status {
        Some(ps) => StatusWriter::SameAsOut(ps),
        None => StatusWriter::None,
    };
    run_watch_engine(
        cwd,
        env,
        out,
        presentation,
        status_writer,
        None,
        SystemTime::now,
        || {
            let cols = terminal::columns_fd(io::stdout().as_fd());
            if cols > 0 { cols } else { presentation.columns }
        },
        |wait| signals.wait(wait),
    )
}

/// Deterministic `tasks status --watch` driver for testing with injectable clock,
/// columns, presentation, and wait hook (no process-wide signal handlers).
#[allow(clippy::too_many_arguments)]
pub fn watch_status_with_clock<FNow, FWait>(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    presentation: Presentation,
    columns: usize,
    program_status: Option<&mut ProgramStatus>,
    now_fn: FNow,
    wait_fn: FWait,
) -> Result<(), WatchError>
where
    FNow: FnMut() -> SystemTime,
    FWait: FnMut(Duration) -> WatchWaitEvent,
{
    watch_status_scoped_with_clock(
        cwd,
        env,
        out,
        presentation,
        columns,
        program_status,
        None,
        now_fn,
        wait_fn,
    )
}

/// Deterministic scoped watch driver for testing `tasks run --parallel` watch
/// rendering with an injectable clock and wait hook.
#[allow(clippy::too_many_arguments)]
pub fn watch_status_scoped_with_clock<FNow, FWait>(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    presentation: Presentation,
    columns: usize,
    program_status: Option<&mut ProgramStatus>,
    scope: Option<HashSet<usize>>,
    now_fn: FNow,
    wait_fn: FWait,
) -> Result<(), WatchError>
where
    FNow: FnMut() -> SystemTime,
    FWait: FnMut(Duration) -> WatchWaitEvent,
{
    let status_writer = match program_status {
        Some(ps) => StatusWriter::SameAsOut(ps),
        None => StatusWriter::None,
    };
    run_watch_engine(
        cwd,
        env,
        out,
        presentation,
        status_writer,
        scope,
        now_fn,
        || columns,
        wait_fn,
    )
}

/// Bounded `tasks status --watch` helper (for tests) rendering synchronized
/// watch frames.
pub fn watch_status_loop(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    poll_interval: Duration,
    max_ticks: Option<usize>,
) -> Result<(), String> {
    watch_status_loop_with_status(cwd, env, out, poll_interval, max_ticks, None)
}

/// Bounded `tasks status --watch` helper with optional separate OSC 7501 status
/// sink.
pub fn watch_status_loop_with_status(
    cwd: &Path,
    env: &DiscoveryEnv,
    out: &mut dyn Write,
    poll_interval: Duration,
    max_ticks: Option<usize>,
    status_sink: Option<(&mut ProgramStatus, &mut dyn Write)>,
) -> Result<(), String> {
    let mut ticks = 0usize;
    let status_writer = match status_sink {
        Some((ps, ps_out)) => StatusWriter::Separate(ps, ps_out),
        None => StatusWriter::None,
    };
    let res = run_watch_engine(
        cwd,
        env,
        out,
        Presentation {
            interactive: true,
            styled: false,
            columns: 80,
        },
        status_writer,
        None,
        SystemTime::now,
        || 80,
        |_| {
            ticks += 1;
            if let Some(limit) = max_ticks {
                if ticks >= limit {
                    return WatchWaitEvent::Done;
                }
            }
            if !poll_interval.is_zero() {
                std::thread::sleep(poll_interval);
            }
            WatchWaitEvent::Timeout
        },
    );
    match res {
        Ok(()) | Err(WatchError::Interrupted(_)) => Ok(()),
        Err(WatchError::Message(e)) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::fd::AsFd;
    use std::time::UNIX_EPOCH;

    use crate::terminal::{display_width, plain};
    use tempfile::TempDir;

    #[test]
    fn watch_duration_formatting_and_next_wait_alignment() {
        for (ms, want_act, want_act_step_ms, want_elapsed, want_elapsed_step_ms) in [
            (0u64, "0.0s", 100u64, "0s", 1000u64),
            (50, "0.0s", 50, "0s", 950),
            (99, "0.0s", 1, "0s", 901),
            (100, "0.1s", 100, "0s", 900),
            (1_400, "1.4s", 100, "1s", 600),
            (1_500, "1.5s", 100, "1s", 500),
            (1_540, "1.5s", 60, "1s", 460),
            (29_900, "29.9s", 100, "29s", 100),
            (29_999, "29.9s", 1, "29s", 1),
            (30_000, "30s", 1000, "30s", 1000),
            (30_250, "30s", 750, "30s", 750),
            (30_999, "30s", 1, "30s", 1),
            (31_000, "31s", 1000, "31s", 1000),
            (119_000, "119s", 1000, "119s", 1000),
            (119_999, "119s", 1, "119s", 1),
            (120_000, "2m0s", 1000, "2m0s", 1000),
            (125_400, "2m5s", 600, "2m5s", 600),
            (59 * 60 * 1000 + 30_000, "59m30s", 1000, "59m30s", 1000),
            (3600 * 1000, "1h0m0s", 1000, "1h0m0s", 1000),
            (
                3600 * 1000 + 5 * 60 * 1000 + 15_000,
                "1h5m15s",
                1000,
                "1h5m15s",
                1000,
            ),
        ] {
            let d = Duration::from_millis(ms);
            assert_eq!(format_activity_duration(d), want_act, "ms={ms}");
            assert_eq!(
                next_activity_step(d),
                Duration::from_millis(want_act_step_ms),
                "ms={ms}"
            );
            assert_eq!(format_elapsed_duration(d), want_elapsed, "ms={ms}");
            assert_eq!(
                next_elapsed_step(d),
                Duration::from_millis(want_elapsed_step_ms),
                "ms={ms}"
            );
        }

        let now = UNIX_EPOCH + Duration::from_secs(1_775_037_900);

        // Idle snapshot polls at 1s.
        assert_eq!(
            next_watch_wait(&WatchSnapshot::default(), now),
            (WATCH_IDLE_POLL_INTERVAL, true)
        );

        // Active ticking task 100ms before next 1s boundary aligns to 100ms without re-polling.
        let snap = WatchSnapshot {
            tasks: vec![WatchedTask {
                info: StatusTaskEntry {
                    number: 1,
                    title: "T".to_string(),
                    status: "active".to_string(),
                    pid: None,
                    worktree: None,
                    session: None,
                    reason: None,
                },
                activity: None,
                elapsed: Duration::ZERO,
                started_at: Some(now - Duration::from_millis(1_900)),
                has_elapsed: true,
                ticking: true,
            }],
            merging: false,
            err: None,
        };
        assert_eq!(
            next_watch_wait(&snap, now),
            (Duration::from_millis(100), false)
        );

        // Active ticking task 500ms before next 1s boundary polls at 250ms.
        let mut snap2 = snap.clone();
        snap2.tasks[0].started_at = Some(now - Duration::from_millis(1_500));
        assert_eq!(next_watch_wait(&snap2, now), (WATCH_POLL_INTERVAL, true));

        // Frozen blocked task ignores elapsed boundary and polls at 250ms.
        let mut snap3 = snap.clone();
        snap3.tasks[0].info.status = "blocked".to_string();
        snap3.tasks[0].elapsed = Duration::from_millis(1_900);
        snap3.tasks[0].ticking = false;
        assert_eq!(next_watch_wait(&snap3, now), (WATCH_POLL_INTERVAL, true));
    }

    #[test]
    fn render_watch_lines_ellipsization_styling_and_frame_format() {
        let now = UNIX_EPOCH + Duration::from_secs(1_775_037_610);
        let tmp = TempDir::new().unwrap();
        let home = fs::canonicalize(tmp.path()).unwrap();

        let snapshot = WatchSnapshot {
            tasks: vec![WatchedTask {
                info: StatusTaskEntry {
                    number: 100,
                    title: "A very long task title with \x1b[31mansi\x1b[0m and extra trailing words"
                        .to_string(),
                    status: "active".to_string(),
                    pid: Some(4242),
                    worktree: Some(format!("{}/wt-\x1b]52;c;abc\x071", home.display())),
                    session: Some(format!("{}/.pi/sess.jsonl", home.display())),
                    reason: Some("line one\nline two".to_string()),
                },
                activity: Some(SessionActivity {
                    description: "Implemented EX-100 on branch `task/ex-100-492215883` in commit `deadbeef` with extra trailing words.".to_string(),
                    at: now - Duration::from_millis(1_500),
                }),
                elapsed: Duration::from_secs(60),
                started_at: Some(now - Duration::from_secs(65)),
                has_elapsed: true,
                ticking: true,
            }],
            merging: true,
            err: None,
        };

        let p = Presentation::new(true, None, Some("xterm-256color"), 60);
        let paths = PathFormatter::new(None, Some(&home));
        let lines = render_watch_lines(p, &paths, "EX", 60, &snapshot, now);
        assert_eq!(
            lines[0],
            "🔄 \x1b[1;36mA local merge operation is in progress.\x1b[0m"
        );
        assert!(
            lines[1].starts_with(
                "\x1b[4mEX-100\x1b[0m  \x1b[36mactive\x1b[0m (2m5s, pid 4242)  \x1b[3m"
            )
        );
        assert!(
            display_width(&plain(&lines[1])) <= 60,
            "headline exceeded 60 cols: {:?}",
            plain(&lines[1])
        );
        assert!(
            plain(&lines[1]).ends_with('…'),
            "expected ellipsized title: {:?}",
            plain(&lines[1])
        );
        assert_eq!(lines[2], "  Checkout: ~/wt-1");
        assert_eq!(lines[3], "  Session: ~/.pi/sess.jsonl");

        // When run from repo root, a worktree under cwd renders relative while Session stays ~/.
        let repo_cwd = home.join("project");
        let mut rel_snapshot = snapshot.clone();
        rel_snapshot.tasks[0].info.worktree =
            Some(format!("{}/.agent-worktrees/ex-100", repo_cwd.display()));
        let rel_paths = PathFormatter::new(Some(&repo_cwd), Some(&home));
        let rel_lines = render_watch_lines(p, &rel_paths, "EX", 60, &rel_snapshot, now);
        assert_eq!(rel_lines[2], "  Checkout: .agent-worktrees/ex-100");
        assert_eq!(rel_lines[3], "  Session: ~/.pi/sess.jsonl");
        assert!(lines[4].starts_with("  Last activity (1.5s): Implemented EX-100"));
        assert!(lines[4].ends_with('…'));
        assert!(
            display_width(&lines[4]) <= 60,
            "activity line exceeded 60 cols: {:?}",
            lines[4]
        );
        assert_eq!(lines[5], "  line one");
        assert_eq!(lines[6], "line two");

        let frame = format_watch_frame(&lines);
        assert!(frame.starts_with("\x1b[?2026h\x1b[H"));
        assert!(frame.ends_with("\x1b[K\x1b[J\x1b[?2026l"));
        assert!(!frame.contains("tasks status (watching"));
    }

    #[test]
    fn watch_signal_guard_handles_overlapping_installs_winch_and_stop_signals() {
        let _lock = crate::sys::SIGNAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        let g1 = WatchSignalGuard::install().expect("install g1");
        let g2 = WatchSignalGuard::install().expect("install g2");

        // Both active guards observe SIGWINCH independently.
        crate::test_common::raise_signal(libc::SIGWINCH).unwrap();
        assert_eq!(g1.wait(Duration::from_millis(50)), WatchWaitEvent::Resized);
        assert_eq!(g2.wait(Duration::from_millis(50)), WatchWaitEvent::Resized);

        // Dropping g1 must not uninstall SIGWINCH or SIGINT/SIGTERM while g2 is active.
        drop(g1);
        crate::test_common::raise_signal(libc::SIGWINCH).unwrap();
        assert_eq!(g2.wait(Duration::from_millis(50)), WatchWaitEvent::Resized);

        // wait_with_done wakes promptly when done_fd closes.
        let (done_r, done_w) = io::pipe().expect("done pipe");
        drop(done_w);
        assert_eq!(
            g2.wait_with_done(Some(Duration::from_secs(1)), Some(done_r.as_fd())),
            WatchWaitEvent::Done
        );

        // Stop signal wakes g2 with Interrupted(SIGTERM).
        crate::test_common::raise_signal(libc::SIGTERM).unwrap();
        assert_eq!(
            g2.wait(Duration::from_millis(50)),
            WatchWaitEvent::Interrupted(libc::SIGTERM)
        );
        drop(g2);

        // Subsequent install starts clean with no leftover pending signal.
        let g3 = WatchSignalGuard::install().expect("install g3");
        assert_eq!(g3.pending_stop_signal(), None);
        assert_eq!(g3.wait(Duration::from_millis(5)), WatchWaitEvent::Timeout);
        drop(g3);
    }
}
