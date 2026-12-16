use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::process::{
    InteractiveOutcome, run_interactive_stdout_to_stderr, signal_name, split_words,
};
use crate::safe_fs::{create_private_temp_dir, write_private_new_file};
use crate::state::ensure_state_dir;
use crate::terminal;

pub struct EditorDraft {
    pub directory: PathBuf,
    pub path: PathBuf,
    pub label: String,
}

impl EditorDraft {
    pub fn remove(&self) {
        let _ = fs::remove_dir_all(&self.directory);
    }

    pub(crate) fn retain_notice(&self, stderr: &mut dyn Write, stderr_is_tty: bool) {
        let raw_path = self.path.display().to_string();
        let display_path = if stderr_is_tty {
            terminal::without_controls(&terminal::plain(&raw_path))
        } else {
            raw_path
        };
        let _ = writeln!(
            stderr,
            "{} was not completed; draft retained at {display_path}",
            self.label
        );
    }
}

pub enum EditorRunError {
    SpawnFailed(String),
    NonZeroExit(String),
    Interrupted(i32),
}

/// Resolve and validate `$VISUAL`, `$EDITOR`, or default `vi` BEFORE printing
/// any stderr prompt or creating draft directories.
pub(crate) fn resolve_editor_command() -> Result<Vec<String>, String> {
    for key in ["VISUAL", "EDITOR"] {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                return split_words(&val);
            }
        }
    }
    Ok(vec!["vi".to_string()])
}

/// Create a private `0o700` draft directory under `state_dir` (`task-*` or
/// `edit-*`) and write a `0o600` draft file inside it.
pub(crate) fn create_editor_draft(
    state_dir: &Path,
    dir_prefix: &str,
    filename: &str,
    initial: &[u8],
    label: &str,
) -> Result<EditorDraft, String> {
    let state_dir = ensure_state_dir(state_dir)?;
    let dir = create_private_temp_dir(&state_dir, dir_prefix)
        .map_err(|e| format!("create draft tempdir: {e}"))?;
    let draft = dir.join(filename);
    if let Err(e) = write_private_new_file(&draft, initial) {
        let _ = fs::remove_dir_all(&dir);
        return Err(format!("write draft: {e}"));
    }
    Ok(EditorDraft {
        directory: dir,
        path: draft,
        label: label.to_owned(),
    })
}

/// Execute the resolved editor command on `draft_path` with `cwd` as working
/// directory and child stdout redirected to stderr (dup of fd 2).
pub(crate) fn run_editor_command(
    command: &[String],
    cwd: &Path,
    draft_path: &Path,
) -> Result<(), EditorRunError> {
    let mut cmd = Vec::with_capacity(command.len() + 1);
    cmd.extend_from_slice(command);
    cmd.push(draft_path.to_string_lossy().into_owned());
    match run_interactive_stdout_to_stderr(&cmd, Some(cwd), &[]) {
        InteractiveOutcome::Exited(0) => Ok(()),
        InteractiveOutcome::Exited(code) => Err(EditorRunError::NonZeroExit(format!(
            "editor failed (exit status {code}); task edit cancelled"
        ))),
        InteractiveOutcome::Signaled(sig) => Err(EditorRunError::NonZeroExit(format!(
            "editor failed (signal: {}); task edit cancelled",
            signal_name(sig)
        ))),
        InteractiveOutcome::Interrupted(sig) => Err(EditorRunError::Interrupted(sig)),
        InteractiveOutcome::SpawnError { message, .. } => Err(EditorRunError::SpawnFailed(
            format!("editor failed ({message}); task edit cancelled"),
        )),
        InteractiveOutcome::WaitError { message } => Err(EditorRunError::NonZeroExit(format!(
            "editor failed ({message}); task edit cancelled"
        ))),
    }
}
