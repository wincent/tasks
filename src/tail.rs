use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::discovery::lexically_clean;
use crate::query::parse_rfc3339_system_time;
use crate::safe_fs::{FileIdentity, open_regular_file};
use crate::terminal;

const HISTORY_LINES: usize = 40;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionActivity {
    pub description: String,
    pub at_unix_secs: i64,
    pub at: SystemTime,
}

#[derive(Debug, Clone)]
struct PendingToolCall {
    id: String,
    name: String,
    at: SystemTime,
}

pub fn validate_header(
    line: &[u8],
    worktree: &Path,
    expected_session_id: Option<&str>,
) -> Result<(), String> {
    let text =
        std::str::from_utf8(line).map_err(|_| "invalid saved Pi session header".to_string())?;
    let val: Value =
        serde_json::from_str(text).map_err(|_| "invalid saved Pi session header".to_string())?;
    let obj = val
        .as_object()
        .ok_or_else(|| "invalid saved Pi session header".to_string())?;
    if obj.get("type").and_then(Value::as_str) != Some("session") {
        return Err("invalid saved Pi session header".to_string());
    }
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "invalid saved Pi session header".to_string())?;
    let cwd = obj
        .get("cwd")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid saved Pi session header".to_string())?;
    let cwd_path = Path::new(cwd);
    if !cwd_path.is_absolute() {
        return Err("invalid saved Pi session header".to_string());
    }
    if lexically_clean(cwd_path) != lexically_clean(worktree) {
        let actual = fs::canonicalize(cwd_path).map_err(|e| e.to_string())?;
        let expected = fs::canonicalize(worktree).map_err(|e| e.to_string())?;
        if actual != expected {
            return Err("saved Pi session belongs to another worktree".to_string());
        }
    }
    if let Some(exp) = expected_session_id {
        if !exp.is_empty() && id != exp {
            return Err("saved Pi session does not match the active Pi session ID".to_string());
        }
    }
    Ok(())
}

/// Incremental Pi JSONL session activity tracker (detects replacement & truncation).
pub struct ActivityTracker {
    path: PathBuf,
    identity: FileIdentity,
    reader: BufReader<File>,
    offset: u64,
    pending_line: String,
    calls: Vec<PendingToolCall>,
    latest: Option<SessionActivity>,
}

impl ActivityTracker {
    pub fn new(file: File, path: PathBuf) -> Result<Self, String> {
        let meta = file.metadata().map_err(|e| e.to_string())?;
        Ok(Self {
            path,
            identity: FileIdentity::from_metadata(&meta),
            reader: BufReader::with_capacity(64 * 1024, file),
            offset: 0,
            pending_line: String::new(),
            calls: Vec::new(),
            latest: None,
        })
    }

    pub fn poll(&mut self, now_unix: i64) -> Result<Option<SessionActivity>, String> {
        let now = if now_unix >= 0 {
            UNIX_EPOCH + Duration::from_secs(now_unix as u64)
        } else {
            UNIX_EPOCH
                .checked_sub(Duration::from_secs(now_unix.unsigned_abs()))
                .unwrap_or(UNIX_EPOCH)
        };
        self.poll_at(now)
    }

    pub fn poll_at(&mut self, now: SystemTime) -> Result<Option<SessionActivity>, String> {
        let cur_meta = fs::symlink_metadata(&self.path).map_err(|e| e.to_string())?;
        if FileIdentity::from_metadata(&cur_meta) != self.identity {
            return Err("saved Pi session was replaced".to_string());
        }
        let open_meta = self
            .reader
            .get_ref()
            .metadata()
            .map_err(|e| e.to_string())?;
        if open_meta.len() < self.offset {
            return Err("saved Pi session was truncated".to_string());
        }
        let fallback = open_meta.modified().ok().unwrap_or(now);

        let mut buf = String::new();
        loop {
            buf.clear();
            let n = self.reader.read_line(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            self.offset += n as u64;
            if buf.ends_with('\n') {
                if self.pending_line.is_empty() {
                    self.apply_line(&buf, fallback);
                } else {
                    self.pending_line.push_str(&buf);
                    let full = std::mem::take(&mut self.pending_line);
                    self.apply_line(&full, fallback);
                }
            } else {
                self.pending_line.push_str(&buf);
            }
        }
        Ok(self.latest.clone())
    }

    fn apply_line(&mut self, line: &str, fallback_ts: SystemTime) {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let Some(obj) = val.as_object() else { return };
        let at = parse_timestamp(obj.get("timestamp"))
            .or_else(|| {
                obj.get("message")
                    .and_then(Value::as_object)
                    .and_then(|m| parse_timestamp(m.get("timestamp")))
            })
            .unwrap_or(fallback_ts);
        let entry_type = obj.get("type").and_then(Value::as_str).unwrap_or("");

        match entry_type {
            "session" => {
                if self.latest.is_none() {
                    self.set("session started", at);
                }
            }
            "model_change" => {
                let model = obj
                    .get("modelId")
                    .and_then(Value::as_str)
                    .unwrap_or("model");
                self.set(
                    &format!("switched model to {}", single_line_plain(model)),
                    at,
                );
            }
            "thinking_level_change" => {
                let level = obj
                    .get("thinkingLevel")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                self.set(
                    &format!("Set thinking level to {}.", single_line_plain(level)),
                    at,
                );
            }
            "compaction" => {
                self.calls.clear();
                self.set("compacted context", at);
            }
            "branch_summary" => {
                self.calls.clear();
                let summary = obj
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(single_line_plain)
                    .unwrap_or_default();
                if !summary.is_empty() {
                    self.set(&format!("Branch summary: {summary}"), at);
                } else {
                    self.set("Summarized branch.", at);
                }
            }
            "custom_message" => {
                if !is_displayed(obj.get("display")) {
                    return;
                }
                let line = content_first_line(obj.get("content"));
                if !line.is_empty() {
                    self.set(&line, at);
                } else if let Some(name) = obj.get("customType").and_then(Value::as_str) {
                    let clean = single_line_plain(name);
                    if !clean.is_empty() {
                        self.set(&format!("Extension {clean}"), at);
                    }
                }
            }
            "message" => {
                let Some(msg) = obj.get("message").and_then(Value::as_object) else {
                    return;
                };
                let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
                match role {
                    "user" => {
                        self.calls.clear();
                        let line = content_first_line(msg.get("content"));
                        if line.is_empty() {
                            self.set("waiting for response", at);
                        } else {
                            self.set(&format!("prompt: {line}"), at);
                        }
                    }
                    "assistant" => {
                        self.calls.clear();
                        if let Some(err_msg) = msg.get("errorMessage").and_then(Value::as_str) {
                            let line = single_line_plain(err_msg);
                            if !line.is_empty() {
                                self.set(&format!("Error: {line}"), at);
                                return;
                            }
                        }
                        if let Some(stop) = msg.get("stopReason").and_then(Value::as_str) {
                            if matches!(stop, "error" | "aborted" | "length") {
                                self.set(&format!("Pi stopped: {stop}"), at);
                                return;
                            }
                        }
                        self.apply_assistant_content(msg.get("content"), at);
                    }
                    "toolResult" => {
                        let call_id = msg.get("toolCallId").and_then(Value::as_str).unwrap_or("");
                        let name = msg.get("toolName").and_then(Value::as_str).unwrap_or("");
                        self.complete_tool_call(call_id, name);
                        let is_err = msg.get("isError").and_then(Value::as_bool).unwrap_or(false);
                        if is_err {
                            let clean = single_line_plain(name);
                            let label = if clean.is_empty() { "?" } else { &clean };
                            self.set(
                                &format!("{label} reported an error (see `tasks tail`)."),
                                at,
                            );
                        } else if self.calls.is_empty() {
                            if !name.is_empty() {
                                self.set(&format!("finished {}", single_line_plain(name)), at);
                            } else {
                                self.set("processing tool result", at);
                            }
                        } else {
                            let desc = running_tools_desc(&self.calls);
                            let earliest = self.calls[0].at;
                            self.set(&desc, earliest);
                        }
                    }
                    "bashExecution" => {
                        self.calls.clear();
                        let exit_nonzero = msg
                            .get("exitCode")
                            .and_then(Value::as_i64)
                            .is_some_and(|c| c != 0);
                        let cancelled = msg
                            .get("cancelled")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if exit_nonzero || cancelled {
                            self.set("bash reported an error (see `tasks tail`).", at);
                        } else if let Some(cmd) = msg.get("command").and_then(Value::as_str) {
                            let clean = single_line_plain(cmd);
                            if !clean.is_empty() {
                                self.set(&format!("Ran bash: {clean}"), at);
                            } else {
                                self.set("Finished bash.", at);
                            }
                        } else {
                            self.set("Finished bash.", at);
                        }
                    }
                    "custom" => {
                        if !is_displayed(msg.get("display")) {
                            return;
                        }
                        let line = content_first_line(msg.get("content"));
                        if !line.is_empty() {
                            self.set(&line, at);
                        } else if let Some(name) = msg.get("customType").and_then(Value::as_str) {
                            let clean = single_line_plain(name);
                            if !clean.is_empty() {
                                self.set(&format!("Extension {clean}"), at);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn apply_assistant_content(&mut self, content: Option<&Value>, at: SystemTime) {
        let Some(val) = content else { return };
        if let Some(s) = val.as_str() {
            let line = single_line_plain(s);
            if !line.is_empty() {
                self.set(&line, at);
            }
            return;
        }
        let Some(blocks) = val.as_array() else { return };
        let mut saw_tool = false;
        let mut first_text = String::new();
        let mut saw_thinking = false;
        let mut saw_image = false;

        for block in blocks {
            let Some(b) = block.as_object() else { continue };
            match b.get("type").and_then(Value::as_str).unwrap_or("") {
                "toolCall" => {
                    let id = b.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                    let name = b
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_owned();
                    self.calls.push(PendingToolCall { id, name, at });
                    saw_tool = true;
                }
                "text" => {
                    if first_text.is_empty() {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            let line = single_line_plain(t);
                            if !line.is_empty() {
                                first_text = line;
                            }
                        }
                    }
                }
                "thinking" => saw_thinking = true,
                "image" => saw_image = true,
                _ => {}
            }
        }
        if saw_tool {
            let desc = running_tools_desc(&self.calls);
            let earliest = self.calls[0].at;
            self.set(&desc, earliest);
        } else if !first_text.is_empty() {
            self.set(&first_text, at);
        } else if saw_thinking {
            self.set("thinking", at);
        } else if saw_image {
            self.set("[image]", at);
        }
    }

    fn complete_tool_call(&mut self, call_id: &str, tool_name: &str) {
        if self.calls.is_empty() {
            return;
        }
        if !call_id.is_empty() {
            if let Some(pos) = self.calls.iter().position(|c| c.id == call_id) {
                self.calls.remove(pos);
                return;
            }
        }
        if !tool_name.is_empty() {
            if let Some(pos) = self.calls.iter().position(|c| c.name == tool_name) {
                self.calls.remove(pos);
                return;
            }
        }
        self.calls.remove(0);
    }

    fn set(&mut self, description: &str, at: SystemTime) {
        if description.is_empty() {
            return;
        }
        let at_unix_secs = match at.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_secs() as i64,
            Err(e) => -(e.duration().as_secs() as i64),
        };
        self.latest = Some(SessionActivity {
            description: description.to_owned(),
            at_unix_secs,
            at,
        });
    }
}

fn is_displayed(val: Option<&Value>) -> bool {
    match val {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn running_tools_desc(calls: &[PendingToolCall]) -> String {
    let mut names: Vec<String> = Vec::with_capacity(calls.len());
    for call in calls {
        let name = single_line_plain(&call.name);
        let label = if name.is_empty() {
            "?".to_string()
        } else {
            name
        };
        if !names.contains(&label) {
            names.push(label);
        }
    }
    format!("running {}", names.join(", "))
}

fn content_first_line(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return single_line_plain(s);
    }
    if let Some(arr) = val.as_array() {
        for block in arr {
            if let Some(t) = block.get("text").and_then(Value::as_str) {
                let line = single_line_plain(t);
                if !line.is_empty() {
                    return line;
                }
            }
        }
    }
    String::new()
}

pub fn single_line_plain(s: &str) -> String {
    let clean = terminal::plain(s);
    for line in clean.lines() {
        let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !collapsed.is_empty() {
            return collapsed;
        }
    }
    String::new()
}

fn parse_timestamp(val: Option<&Value>) -> Option<SystemTime> {
    let v = val?;
    if let Some(n) = v.as_i64() {
        if n <= 0 {
            return None;
        }
        return if n > 10_000_000_000 {
            UNIX_EPOCH.checked_add(Duration::from_millis(n as u64))
        } else {
            UNIX_EPOCH.checked_add(Duration::from_secs(n as u64))
        };
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f > 0.0 {
            let n = f as u64;
            return if n > 10_000_000_000 {
                UNIX_EPOCH.checked_add(Duration::from_millis(n))
            } else {
                UNIX_EPOCH.checked_add(Duration::from_secs(n))
            };
        }
    }
    if let Some(s) = v.as_str() {
        if let Some(t) = parse_rfc3339_system_time(s) {
            return Some(t);
        }
        if let Ok(parsed) = gix::date::parse(s, None) {
            if parsed.seconds >= 0 {
                return UNIX_EPOCH.checked_add(Duration::from_secs(parsed.seconds as u64));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Entry rendering & follow
// ---------------------------------------------------------------------------

pub fn render_entry(val: &Value, color: bool) -> Option<String> {
    let obj = val.as_object()?;
    if obj.get("display").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let paint = |text: &str, code: &str| -> String {
        if color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    };
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "session" => {
            let id = obj.get("id").and_then(Value::as_str).unwrap_or("?");
            Some(format!(
                "{} {}",
                paint("[session]", "1;35"),
                terminal::plain(id)
            ))
        }
        "model_change" => {
            let m = obj.get("modelId").and_then(Value::as_str).unwrap_or("?");
            Some(format!("{} {}", paint("[model]", "35"), terminal::plain(m)))
        }
        "compaction" => Some(paint("[compaction]", "2")),
        "message" => {
            let msg = obj.get("message")?.as_object()?;
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("message");
            let label = match role {
                "user" => paint("[user]", "1;34"),
                "assistant" => paint("[assistant]", "1;32"),
                "toolResult" => {
                    let name = terminal::plain(
                        msg.get("toolName")
                            .and_then(Value::as_str)
                            .unwrap_or("tool"),
                    );
                    let is_err = msg.get("isError").and_then(Value::as_bool).unwrap_or(false);
                    paint(
                        &format!("[tool:{name}]"),
                        if is_err { "1;31" } else { "33" },
                    )
                }
                other => paint(&format!("[{}]", terminal::plain(other)), "2"),
            };
            let body = render_content(msg.get("content"), color);
            if body.is_empty() {
                None
            } else {
                Some(format!("{label} {body}"))
            }
        }
        _ => None,
    }
}

fn render_content(content: Option<&Value>, color: bool) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return preview_text(s, color);
    }
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for block in arr {
        let Some(b) = block.as_object() else { continue };
        match b.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    let p = preview_text(t, color);
                    if !p.is_empty() {
                        parts.push(p);
                    }
                }
            }
            "toolCall" => {
                let name = terminal::plain(b.get("name").and_then(Value::as_str).unwrap_or("?"));
                let detail = b
                    .get("arguments")
                    .and_then(Value::as_object)
                    .and_then(|a| {
                        a.get("command")
                            .or_else(|| a.get("path"))
                            .or_else(|| a.get("query"))
                            .and_then(Value::as_str)
                    })
                    .map(single_line_plain)
                    .unwrap_or_default();
                if detail.is_empty() {
                    parts.push(format!("call {name}"));
                } else {
                    parts.push(format!("call {name}: {detail}"));
                }
            }
            "thinking" => parts.push("(thinking)".to_string()),
            _ => {}
        }
    }
    parts.join("\n")
}

fn preview_text(raw: &str, color: bool) -> String {
    let clean = terminal::plain(raw);
    let lines: Vec<&str> = clean.lines().take(4).collect();
    let mut truncated = lines.len() > 3;
    let joined = lines.into_iter().take(3).collect::<Vec<_>>().join("\n");
    let mut chars_count = 0usize;
    let mut end_byte = joined.len();
    for (idx, _) in joined.char_indices() {
        if chars_count == 300 {
            end_byte = idx;
            truncated = true;
            break;
        }
        chars_count += 1;
    }
    let preview = &joined[..end_byte];
    if !truncated {
        return preview.to_owned();
    }
    let total_chars = clean.chars().count();
    let omitted = total_chars.saturating_sub(chars_count);
    if omitted > 0 {
        let note = format!("\n[… {omitted} characters omitted]");
        if color {
            format!("{preview}\x1b[2m{note}\x1b[0m")
        } else {
            format!("{preview}{note}")
        }
    } else {
        preview.to_owned()
    }
}

/// Tail a validated Pi session file, showing the last `HISTORY_LINES` entries
/// and optionally following new appends until `max_polls` (or forever if `None`).
pub fn tail_session_file(
    path: &Path,
    worktree: &Path,
    expected_session_id: Option<&str>,
    out: &mut dyn Write,
    color: bool,
    follow: bool,
    max_polls: Option<usize>,
) -> Result<(), String> {
    let (file, meta) = open_regular_file(path, true)
        .map_err(|e| format!("open session {}: {e}", path.display()))?;
    let identity = FileIdentity::from_metadata(&meta);
    let mut reader = BufReader::with_capacity(64 * 1024, file);

    let mut header_line = String::new();
    let n = reader
        .read_line(&mut header_line)
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("empty Pi session file".to_string());
    }
    validate_header(header_line.as_bytes(), worktree, expected_session_id)?;

    // Scan existing lines and emit last HISTORY_LINES entries.
    let mut lines = Vec::new();
    let mut buf = String::new();
    loop {
        buf.clear();
        let read = reader.read_line(&mut buf).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        if buf.ends_with('\n') {
            lines.push(buf.clone());
        }
    }
    let skip = lines.len().saturating_sub(HISTORY_LINES);
    if skip > 0 {
        let _ = writeln!(out, "[… skipped {skip} earlier entries]");
    }
    for line in &lines[skip..] {
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            if let Some(rendered) = render_entry(&val, color) {
                let _ = writeln!(out, "{rendered}");
            }
        }
    }
    let _ = out.flush();

    if !follow {
        return Ok(());
    }

    let mut offset = reader.stream_position().unwrap_or(0);
    let mut wait = Duration::from_millis(100);
    let mut polls = 0usize;
    loop {
        if let Some(limit) = max_polls {
            if polls >= limit {
                break;
            }
        }
        polls += 1;
        std::thread::sleep(wait);
        let cur = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if FileIdentity::from_metadata(&cur) != identity {
            return Err("saved Pi session was replaced".to_string());
        }
        let open_len = reader
            .get_ref()
            .metadata()
            .map_err(|e| e.to_string())?
            .len();
        if open_len < offset {
            return Err("saved Pi session was truncated".to_string());
        }
        if open_len > offset {
            wait = Duration::from_millis(100);
            let _ = reader.seek(SeekFrom::Start(offset));
            loop {
                buf.clear();
                let r = reader.read_line(&mut buf).map_err(|e| e.to_string())?;
                if r == 0 {
                    break;
                }
                offset += r as u64;
                if let Ok(val) = serde_json::from_str::<Value>(&buf) {
                    if let Some(rendered) = render_entry(&val, color) {
                        let _ = writeln!(out, "{rendered}");
                    }
                }
            }
            let _ = out.flush();
        } else {
            wait = (wait * 2).min(Duration::from_secs(1));
        }
    }
    Ok(())
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    fn make_fifo(path: &Path) {
        let mut c = path.as_os_str().as_bytes().to_vec();
        c.push(0);
        let rc = unsafe { libc::mkfifo(c.as_ptr().cast(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed for {}", path.display());
    }

    #[test]
    fn render_entry_sanitizes_tool_name_unknown_role_and_tool_call_name() {
        // 1. toolResult toolName with CSI, OSC, and 8-bit C1 sequences
        let tool_result = json!({
            "type": "message",
            "message": {
                "role": "toolResult",
                "toolName": "\x1b]0;pwned\x07\x1b[31mba\u{9b}2Jsh\x1b[0m",
                "content": "ok"
            }
        });
        assert_eq!(
            render_entry(&tool_result, false).as_deref(),
            Some("[tool:bash] ok")
        );
        assert_eq!(
            render_entry(&tool_result, true).as_deref(),
            Some("\x1b[33m[tool:bash]\x1b[0m ok")
        );

        // 2. Unknown role name with OSC ST and CSI sequences
        let unknown_role = json!({
            "type": "message",
            "message": {
                "role": "\x1b]52;c;evil\x1b\\sys\x1b[2Jtem",
                "content": "hello"
            }
        });
        assert_eq!(
            render_entry(&unknown_role, false).as_deref(),
            Some("[system] hello")
        );
        assert_eq!(
            render_entry(&unknown_role, true).as_deref(),
            Some("\x1b[2m[system]\x1b[0m hello")
        );

        // 3. toolCall name with CSI, OSC, and C1 sequences (with and without arguments)
        let tool_call_with_arg = json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "content": [{
                    "type": "toolCall",
                    "name": "\x1b]0;title\x07\x1b[1mread\u{9b}K",
                    "arguments": { "path": "\x1b[31mCargo.toml\x1b[0m" }
                }]
            }
        });
        assert_eq!(
            render_entry(&tool_call_with_arg, false).as_deref(),
            Some("[assistant] call read: Cargo.toml")
        );

        let tool_call_no_arg = json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "content": [{
                    "type": "toolCall",
                    "name": "\x1b[31mba\x1b]8;;https://evil\x07sh"
                }]
            }
        });
        assert_eq!(
            render_entry(&tool_call_no_arg, false).as_deref(),
            Some("[assistant] call bash")
        );
    }

    #[test]
    fn tail_session_file_rejects_symlink_and_fifo() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir(&wt).unwrap();

        let real_session = tmp.path().join("real.jsonl");
        let header = format!(
            "{{\"type\":\"session\",\"id\":\"s-1\",\"cwd\":\"{}\"}}\n",
            wt.display()
        );
        let msg = "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n";
        fs::write(&real_session, format!("{header}{msg}")).unwrap();

        // Symlink to a valid session file must be rejected (O_NOFOLLOW).
        let link_session = tmp.path().join("link.jsonl");
        symlink(&real_session, &link_session).unwrap();
        let mut out = Vec::new();
        let err = tail_session_file(
            &link_session,
            &wt,
            Some("s-1"),
            &mut out,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert!(
            err.contains("not a regular file"),
            "expected symlink rejection, got: {err}"
        );
        assert!(out.is_empty());

        // FIFO must be rejected immediately without blocking (O_NONBLOCK + fstat).
        let fifo_session = tmp.path().join("pipe.jsonl");
        make_fifo(&fifo_session);
        let mut out = Vec::new();
        let err = tail_session_file(
            &fifo_session,
            &wt,
            Some("s-1"),
            &mut out,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert!(
            err.contains("not a regular file"),
            "expected FIFO rejection, got: {err}"
        );
        assert!(out.is_empty());
    }
}
