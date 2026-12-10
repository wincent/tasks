use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::discovery::{DiscoveryEnv, OpenedRepository, lexically_clean};
use crate::state::{probe_lock_held, repo_state_dir, validate_existing_state_dir};
use crate::store::{Task, TaskStore, format_id};
use crate::terminal::Presentation;

use super::sessions::{
    TaskSessionRecord, active_lock_path, read_task_session, run_lock_path, task_lock_path,
};

/// Abbreviates runtime `$HOME` (and its symlink-resolved canonical target) to
/// `~` for human-readable output, matching Go `homeAbbreviator` in
/// `internal/cli/status.go`.
#[derive(Debug, Clone, Default)]
pub struct HomeAbbreviator {
    prefixes: Vec<String>,
}

impl HomeAbbreviator {
    pub fn new(home: Option<&Path>) -> Self {
        let mut prefixes = Vec::new();
        let add = |prefixes: &mut Vec<String>, dir: &Path| {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                return;
            }
            let clean = lexically_clean(dir);
            if clean == Path::new("/") {
                return;
            }
            let s = clean.to_string_lossy().into_owned();
            if !prefixes.contains(&s) {
                prefixes.push(s);
            }
        };
        if let Some(h) = home {
            add(&mut prefixes, h);
            if let Some(first) = prefixes.first().cloned() {
                if let Ok(resolved) = fs::canonicalize(&first) {
                    add(&mut prefixes, &resolved);
                }
            }
        }
        Self { prefixes }
    }

    pub fn abbreviate(&self, path: &str) -> String {
        for home in &self.prefixes {
            if path == home {
                return "~".to_string();
            }
            if let Some(after) = path.strip_prefix(home.as_str()) {
                if after.starts_with('/') {
                    let rest = after.trim_start_matches('/');
                    if rest.is_empty() {
                        return "~".to_string();
                    }
                    return format!("~/{rest}");
                }
            }
        }
        path.to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusReport {
    pub tasks: Vec<StatusTaskEntry>,
    pub merging: bool,
}

/// Result of collecting a `tasks status` report while accumulating scan,
/// claim-file, and lock errors alongside all valid active/blocked tasks and
/// merge state (matching Go `statusTask`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReportResult {
    pub report: StatusReport,
    pub errors: Vec<String>,
}

impl StatusReportResult {
    pub fn joined_error(&self) -> Option<String> {
        if self.errors.is_empty() {
            None
        } else {
            Some(self.errors.join("\n"))
        }
    }
}

/// JSON schema matching Go `taskActivity` in `internal/cli/status.go`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusTaskEntry {
    pub number: usize,
    pub title: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Cached directory listing of `claim-*.json` and `*.lock` files in the local
/// state directory so per-task checks skip absent files without ENOENT syscalls
/// and never create files or directories on read-only status calls.
pub struct ActivityState {
    directory: PathBuf,
    present: Option<HashSet<String>>,
}

impl ActivityState {
    pub fn read(directory: &Path) -> Result<Self, String> {
        if !validate_existing_state_dir(directory)? {
            return Ok(Self {
                directory: directory.to_path_buf(),
                present: Some(HashSet::new()),
            });
        }
        let entries = match fs::read_dir(directory) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    directory: directory.to_path_buf(),
                    present: Some(HashSet::new()),
                });
            }
            Err(_) => {
                return Ok(Self {
                    directory: directory.to_path_buf(),
                    present: None,
                });
            }
        };
        let mut present = HashSet::new();
        for entry in entries {
            let Ok(entry) = entry else {
                return Ok(Self {
                    directory: directory.to_path_buf(),
                    present: None,
                });
            };
            if let Some(name) = entry.file_name().to_str() {
                if (name.starts_with("claim-") && name.ends_with(".json"))
                    || name.ends_with(".lock")
                {
                    present.insert(name.to_owned());
                }
            }
        }
        Ok(Self {
            directory: directory.to_path_buf(),
            present: Some(present),
        })
    }

    pub(super) fn has(&self, name: &str) -> bool {
        match self.present {
            Some(ref set) => set.contains(name),
            None => true,
        }
    }
}

/// Effective task status and saved session metadata derived strictly read-only
/// (never creates state directories or lock files), matching Go `describeActivity`.
#[derive(Debug, Clone)]
pub struct DescribedTaskActivity {
    pub status: String,
    pub pid: Option<u32>,
    pub worktree: Option<String>,
    pub session: Option<String>,
    pub reason: Option<String>,
    pub record: Option<TaskSessionRecord>,
    pub live: bool,
}

pub(super) fn describe_task_activity_with_probe<FProbe>(
    state: &ActivityState,
    task: &Task,
    include_archived_session: bool,
    mut probe_lock: FProbe,
) -> Result<DescribedTaskActivity, String>
where
    FProbe: FnMut(&Path) -> Result<bool, String>,
{
    let mut status = task.status.clone();
    let mut pid = None;
    let mut worktree = None;
    let mut session = None;
    let mut reason = None;

    if task.archived && !include_archived_session {
        return Ok(DescribedTaskActivity {
            status,
            pid,
            worktree,
            session,
            reason,
            record: None,
            live: false,
        });
    }

    let claim_name = format!("claim-{}.json", task.number);
    let record = if state.has(&claim_name) {
        read_task_session(&state.directory, task.number)?
    } else {
        None
    };

    if let Some(ref rec) = record {
        if !rec.worktree.is_empty() {
            worktree = Some(rec.worktree.clone());
        }
        if !rec.session_file.is_empty() {
            session = Some(rec.session_file.clone());
        }
        if !rec.reason.is_empty() {
            reason = Some(rec.reason.clone());
        }
    }

    if task.archived {
        return Ok(DescribedTaskActivity {
            status,
            pid,
            worktree,
            session,
            reason,
            record,
            live: false,
        });
    }

    let prefix = task.prefix();
    let mut live = false;
    let lock_path = active_lock_path(&state.directory, &prefix, task.number, record.as_ref());
    let lock_name = lock_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if state.has(lock_name) {
        live = probe_lock(&lock_path)?;
    }

    if live {
        status = "active".to_string();
        if lock_path == run_lock_path(&state.directory, task.number) {
            pid = record.as_ref().and_then(|r| r.pid).filter(|&p| p > 0);
        }
    } else if status == "active" {
        let task_lock = task_lock_path(&state.directory, &prefix, task.number);
        let mut held = false;
        if lock_path != task_lock {
            let task_lock_name = task_lock.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if state.has(task_lock_name) {
                held = probe_lock(&task_lock)?;
            }
        }
        if !held {
            status = "blocked".to_string();
            reason = Some("previous run stopped; run this task again to continue".to_string());
        }
    }

    Ok(DescribedTaskActivity {
        status,
        pid,
        worktree,
        session,
        reason,
        record,
        live,
    })
}

pub fn describe_task_activity_in_state(
    state: &ActivityState,
    task: &Task,
    include_archived_session: bool,
) -> Result<DescribedTaskActivity, String> {
    describe_task_activity_with_probe(state, task, include_archived_session, |p| {
        probe_lock_held(p).map_err(|e| e.to_string())
    })
}

pub fn describe_task_activity(
    state_dir: &Path,
    task: &Task,
    include_archived_session: bool,
) -> Result<DescribedTaskActivity, String> {
    let state = ActivityState::read(state_dir)?;
    describe_task_activity_in_state(&state, task, include_archived_session)
}

pub fn build_status_report_with_errors(
    opened: &OpenedRepository,
    _env: &DiscoveryEnv,
    store: &TaskStore<'_>,
) -> StatusReportResult {
    let mut errors = Vec::new();
    let tasks = match store.scan_with_errors(false, false) {
        Ok(res) => {
            errors.extend(res.errors);
            res.tasks
        }
        Err(e) => {
            errors.push(e);
            Vec::new()
        }
    };
    let state_dir = repo_state_dir(&opened.common_dir);
    let activity = match ActivityState::read(&state_dir) {
        Ok(activity) => activity,
        Err(e) => {
            errors.push(e);
            return StatusReportResult {
                report: StatusReport {
                    tasks: Vec::new(),
                    merging: false,
                },
                errors,
            };
        }
    };
    let merging = if activity.has("merge.lock") {
        match probe_lock_held(&state_dir.join("merge.lock")) {
            Ok(held) => held,
            Err(e) => {
                errors.push(e.to_string());
                false
            }
        }
    } else {
        false
    };

    let mut items = Vec::new();
    for t in tasks {
        let described = match describe_task_activity_with_probe(&activity, &t, false, |p| {
            probe_lock_held(p).map_err(|e| e.to_string())
        }) {
            Ok(d) => d,
            Err(e) => {
                errors.push(e);
                continue;
            }
        };
        if !matches!(described.status.as_str(), "active" | "blocked") {
            continue;
        }
        items.push(StatusTaskEntry {
            number: t.number,
            title: t.title,
            status: described.status,
            pid: described.pid,
            worktree: described.worktree,
            session: described.session,
            reason: described.reason,
        });
    }
    StatusReportResult {
        report: StatusReport {
            tasks: items,
            merging,
        },
        errors,
    }
}

pub fn build_status_report(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    store: &TaskStore<'_>,
) -> Result<StatusReport, String> {
    let outcome = build_status_report_with_errors(opened, env, store);
    if let Some(err) = outcome.joined_error() {
        return Err(err);
    }
    Ok(outcome.report)
}

/// Render human-readable `tasks status` output matching Go `statusTask` in
/// `internal/cli/status.go`.
pub fn render_status_report(
    out: &mut dyn Write,
    report: &StatusReport,
    prefix: &str,
    p: Presentation,
    home: &HomeAbbreviator,
    has_errors: bool,
) -> std::io::Result<()> {
    if report.merging {
        writeln!(
            out,
            "{}",
            p.label("A local merge operation is in progress.", "🔄", "1;36")
        )?;
    }
    for task in &report.tasks {
        let mut status = p.status(&task.status);
        if let Some(pid) = task.pid.filter(|&pid| pid > 0) {
            status = format!("{status} (pid {pid})");
        }
        writeln!(
            out,
            "{}  {}  {}",
            p.paint(&format_id(prefix, task.number), "4"),
            status,
            p.paint(&task.title, "3"),
        )?;
        if let Some(ref wt) = task.worktree {
            if !wt.is_empty() {
                writeln!(out, "  Checkout: {}", p.inline(&home.abbreviate(wt)))?;
            }
        }
        if let Some(ref sess) = task.session {
            if !sess.is_empty() {
                writeln!(out, "  Session: {}", p.inline(&home.abbreviate(sess)))?;
            }
        }
        if let Some(ref reason) = task.reason {
            if !reason.is_empty() {
                writeln!(out, "  {}", p.text(reason))?;
            }
        }
    }
    if !has_errors && !report.merging && report.tasks.is_empty() {
        writeln!(out, "No active runs, merges or blocked tasks.")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn home_abbreviator_matches_go_cases() {
        for (home, path, want) in [
            (
                "/Users/alice",
                "/Users/alice/code/tasks/.agent-worktrees/tasks-306",
                "~/code/tasks/.agent-worktrees/tasks-306",
            ),
            (
                "/Users/alice",
                "/Users/alice/.pi/agent/sessions/dev.wincent.tasks/session.jsonl",
                "~/.pi/agent/sessions/dev.wincent.tasks/session.jsonl",
            ),
            ("/Users/alice", "/Users/alice", "~"),
            ("/Users/alice", "/Users/alice/", "~"),
            ("/Users/alice/", "/Users/alice/checkout", "~/checkout"),
            ("/Users/alice", "/Users/alice//checkout", "~/checkout"),
            (
                "/Users/alice",
                "/Users/alice2/checkout",
                "/Users/alice2/checkout",
            ),
            ("/Users/alice", "/tmp/checkout", "/tmp/checkout"),
            ("", "/Users/alice/checkout", "/Users/alice/checkout"),
            ("/", "/tmp/checkout", "/tmp/checkout"),
            ("///", "/", "/"),
            (
                "relative/home",
                "relative/home/checkout",
                "relative/home/checkout",
            ),
        ] {
            let abbr = HomeAbbreviator::new(Some(Path::new(home)));
            assert_eq!(
                abbr.abbreviate(path),
                want,
                "abbreviate({path:?}) with home {home:?}"
            );
        }

        // Unset HOME leaves paths untouched.
        assert_eq!(
            HomeAbbreviator::new(None).abbreviate("/Users/alice/checkout"),
            "/Users/alice/checkout"
        );

        // Symlinked home abbreviates both literal and resolved prefixes.
        let tmp = TempDir::new().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let real_home = base.join("real-home");
        fs::create_dir(&real_home).unwrap();
        let link_home = base.join("link-home");
        symlink(&real_home, &link_home).unwrap();

        let abbr = HomeAbbreviator::new(Some(&link_home));
        assert_eq!(
            abbr.abbreviate(&link_home.join(".pi/session.jsonl").to_string_lossy()),
            "~/.pi/session.jsonl"
        );
        assert_eq!(
            abbr.abbreviate(&real_home.join("code/wt").to_string_lossy()),
            "~/code/wt"
        );
        assert_eq!(abbr.abbreviate(&link_home.to_string_lossy()), "~");
        assert_eq!(abbr.abbreviate(&real_home.to_string_lossy()), "~");
        let sibling = base.join("real-home-other/wt");
        assert_eq!(
            abbr.abbreviate(&sibling.to_string_lossy()),
            sibling.to_string_lossy()
        );

        // Symlinked home pointing to "/" is ignored.
        let root_link = tmp.path().join("root-link");
        symlink(Path::new("/"), &root_link).unwrap();
        assert_eq!(
            HomeAbbreviator::new(Some(&root_link)).abbreviate("/tmp/checkout"),
            "/tmp/checkout"
        );
    }
}
