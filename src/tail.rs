use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::discovery::lexically_clean;
use crate::query::parse_rfc3339_system_time;
use crate::safe_fs::{FileIdentity, open_regular_file};
use crate::terminal;

const HISTORY_LINES: usize = 40;
const SCAN_BUFFER_SIZE: usize = 64 * 1024;
pub(crate) const MAX_SESSION_HEADER_BYTES: u64 = 64 << 10;
const MAX_SESSION_LINE_BYTES: usize = 1024 * 1024;
const FOLLOW_MIN_POLL_INTERVAL: Duration = Duration::from_millis(100);
const FOLLOW_MAX_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineStatus {
    Eof,
    Complete,
    Oversized,
}

#[derive(Default)]
struct BoundedLineBuffer {
    pending: Vec<u8>,
    oversized: bool,
}

impl BoundedLineBuffer {
    fn reset(&mut self) {
        self.oversized = false;
        if self.pending.capacity() > SCAN_BUFFER_SIZE {
            self.pending = Vec::new();
        } else {
            self.pending.clear();
        }
    }

    fn shrink_if_idle(&mut self) {
        if self.pending.is_empty() && self.pending.capacity() > SCAN_BUFFER_SIZE {
            self.pending = Vec::new();
        }
    }

    fn read_line<R: BufRead>(
        &mut self,
        reader: &mut R,
        offset: &mut u64,
        max_bytes: usize,
        out: &mut Vec<u8>,
    ) -> io::Result<LineStatus> {
        out.clear();
        loop {
            let buf = match reader.fill_buf() {
                Ok(buf) => buf,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            if buf.is_empty() {
                return Ok(LineStatus::Eof);
            }
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let consumed = pos + 1;
                let status =
                    if self.oversized || self.pending.len().saturating_add(consumed) > max_bytes {
                        self.reset();
                        LineStatus::Oversized
                    } else {
                        if self.pending.is_empty() {
                            out.extend_from_slice(&buf[..consumed]);
                        } else {
                            self.pending.extend_from_slice(&buf[..consumed]);
                            std::mem::swap(out, &mut self.pending);
                            self.shrink_if_idle();
                        }
                        LineStatus::Complete
                    };
                reader.consume(consumed);
                *offset += consumed as u64;
                return Ok(status);
            }
            let consumed = buf.len();
            if !self.oversized {
                if self.pending.len().saturating_add(consumed) > max_bytes {
                    self.oversized = true;
                    self.pending = Vec::new();
                } else {
                    self.pending.extend_from_slice(buf);
                }
            }
            reader.consume(consumed);
            *offset += consumed as u64;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionActivity {
    pub description: String,
    pub at: SystemTime,
}

#[derive(Debug, Clone)]
struct PendingToolCall {
    id: String,
    name: String,
    at: SystemTime,
}

fn decode_json_record(data: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(data).map_err(|_| "invalid UTF-8".to_string())?;
    serde_json::from_str::<Value>(text).map_err(|e| e.to_string())
}

pub(crate) fn validate_header(
    line: &[u8],
    worktree: &Path,
    expected_session_id: Option<&str>,
) -> Result<(), String> {
    let val =
        decode_json_record(line).map_err(|_| "invalid saved Pi session header".to_string())?;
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

/// Open a saved Pi session file once (refusing symlinks/FIFOs), require a
/// complete newline-terminated header line, validate the header, rewind to
/// byte 0, and return `(File, FileIdentity)`. All errors are prefixed with
/// `open saved Pi session <base>: <reason>`.
pub(crate) fn open_validated_tail_session(
    path: &Path,
    worktree: &Path,
    expected_session_id: Option<&str>,
) -> Result<(File, FileIdentity), String> {
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let wrap = |reason: String| format!("open saved Pi session {base}: {reason}");
    let (file, meta) = open_regular_file(path, true).map_err(|e| wrap(e.to_string()))?;
    let identity = FileIdentity::from_metadata(&meta);
    let mut reader = BufReader::with_capacity(SCAN_BUFFER_SIZE, file);
    let mut header_line = Vec::new();
    let n = reader
        .by_ref()
        .take(MAX_SESSION_HEADER_BYTES)
        .read_until(b'\n', &mut header_line)
        .map_err(|e| wrap(e.to_string()))?;
    if n == 0 || header_line.last() != Some(&b'\n') {
        return Err(wrap("invalid saved Pi session header".to_string()));
    }
    validate_header(&header_line, worktree, expected_session_id).map_err(wrap)?;
    let mut file = reader.into_inner();
    file.seek(SeekFrom::Start(0))
        .map_err(|e| wrap(e.to_string()))?;
    Ok((file, identity))
}

/// Incremental Pi JSONL session activity tracker (detects replacement & truncation).
pub struct ActivityTracker {
    path: PathBuf,
    identity: FileIdentity,
    reader: BufReader<File>,
    offset: u64,
    lines: BoundedLineBuffer,
    started: bool,
    calls: Vec<PendingToolCall>,
    latest: Option<SessionActivity>,
}

impl ActivityTracker {
    pub fn new(file: File, path: PathBuf) -> Result<Self, String> {
        let meta = file.metadata().map_err(|e| e.to_string())?;
        Ok(Self {
            path,
            identity: FileIdentity::from_metadata(&meta),
            reader: BufReader::with_capacity(SCAN_BUFFER_SIZE, file),
            offset: 0,
            lines: BoundedLineBuffer::default(),
            started: false,
            calls: Vec::new(),
            latest: None,
        })
    }

    #[cfg(test)]
    fn poll(&mut self, now_unix: i64) -> Result<Option<SessionActivity>, String> {
        let now = if now_unix >= 0 {
            UNIX_EPOCH + Duration::from_secs(now_unix as u64)
        } else {
            UNIX_EPOCH
                .checked_sub(Duration::from_secs(now_unix.unsigned_abs()))
                .unwrap_or(UNIX_EPOCH)
        };
        self.poll_at(now)
    }

    pub(crate) fn poll_at(&mut self, now: SystemTime) -> Result<Option<SessionActivity>, String> {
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
        if !self.started || open_meta.len() > self.offset {
            let fallback = open_meta.modified().ok().unwrap_or(now);
            let mut buf = Vec::new();
            loop {
                match self
                    .lines
                    .read_line(
                        &mut self.reader,
                        &mut self.offset,
                        MAX_SESSION_LINE_BYTES,
                        &mut buf,
                    )
                    .map_err(|e| e.to_string())?
                {
                    LineStatus::Eof => {
                        self.started = true;
                        break;
                    }
                    LineStatus::Complete => {
                        self.started = true;
                        self.apply_record(&buf, fallback);
                    }
                    LineStatus::Oversized => {
                        self.started = true;
                    }
                }
                if buf.capacity() > SCAN_BUFFER_SIZE {
                    buf = Vec::new();
                }
            }
            self.lines.shrink_if_idle();
        }
        Ok(self.latest.clone())
    }

    fn apply_record(&mut self, record: &[u8], fallback_ts: SystemTime) {
        let Ok(val) = decode_json_record(record) else {
            return;
        };
        let Some(obj) = val.as_object() else { return };
        let parsed_ts = parse_timestamp(obj.get("timestamp")).or_else(|| {
            obj.get("message")
                .and_then(Value::as_object)
                .and_then(|m| parse_timestamp(m.get("timestamp")))
        });
        let at = parsed_ts.unwrap_or(fallback_ts);
        let entry_type = obj.get("type").and_then(Value::as_str).unwrap_or("");

        match entry_type {
            "session" => {
                if self.latest.is_none() && (parsed_ts.is_some() || fallback_ts != UNIX_EPOCH) {
                    self.set("Starting session...", at);
                }
            }
            "model_change" => {
                let provider = single_line_plain(&raw_value(obj, "provider", "?"));
                let model = single_line_plain(&raw_value(obj, "modelId", "?"));
                self.set(&format!("Switched model to {provider}/{model}."), at);
            }
            "thinking_level_change" => {
                let level = single_line_plain(&raw_value(obj, "thinkingLevel", "?"));
                self.set(&format!("Set thinking level to {level}."), at);
            }
            "compaction" => {
                self.calls.clear();
                self.set("Compacted session.", at);
            }
            "branch_summary" => {
                self.calls.clear();
                let summary = single_line_plain(&raw_value(obj, "summary", ""));
                if !summary.is_empty() {
                    self.set(&format!("Branch summary: {summary}"), at);
                } else {
                    self.set("Summarized branch.", at);
                }
            }
            "custom_message" => {
                if !displayed(obj) {
                    return;
                }
                let line = content_first_line(obj.get("content"));
                if !line.is_empty() {
                    self.set(&line, at);
                } else {
                    let name = single_line_plain(&raw_value(obj, "customType", "?"));
                    if !name.is_empty() {
                        self.set(&format!("Extension {name}"), at);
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
                        self.set("Sent prompt.", at);
                    }
                    "assistant" => {
                        self.calls.clear();
                        if json_truth(msg.get("errorMessage")) {
                            let line = single_line_plain(&raw_string(msg.get("errorMessage")));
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
                        let mut tool_name = single_line_plain(&raw_value(msg, "toolName", "?"));
                        if tool_name.is_empty() {
                            tool_name = "?".to_string();
                        }
                        let call_id = value_to_safe(msg.get("toolCallId"));
                        self.complete_tool_call(&call_id, &tool_name);
                        if json_truth(msg.get("isError")) {
                            self.set(
                                &format!("{tool_name} reported an error (see `tasks tail`)."),
                                at,
                            );
                        } else if !self.calls.is_empty() {
                            let desc = running_tools_desc(&self.calls);
                            let earliest = self.calls[0].at;
                            self.set(&desc, earliest);
                        } else {
                            self.set(&format!("Finished {tool_name}."), at);
                        }
                    }
                    "bashExecution" => {
                        self.calls.clear();
                        if json_truth(msg.get("exitCode")) || json_truth(msg.get("cancelled")) {
                            self.set("bash reported an error (see `tasks tail`).", at);
                        } else {
                            let cmd = single_line_plain(&raw_value(msg, "command", ""));
                            if !cmd.is_empty() {
                                self.set(&format!("Ran bash: {cmd}"), at);
                            } else {
                                self.set("Finished bash.", at);
                            }
                        }
                    }
                    "custom" => {
                        if !displayed(msg) {
                            return;
                        }
                        let line = content_first_line(msg.get("content"));
                        if !line.is_empty() {
                            self.set(&line, at);
                        } else {
                            let name = single_line_plain(&raw_value(msg, "customType", "?"));
                            if !name.is_empty() {
                                self.set(&format!("Extension {name}"), at);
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
        let mut calls: Vec<PendingToolCall> = Vec::new();
        let mut first_text = String::new();
        let mut saw_thinking = false;
        let mut saw_image = false;

        for block in blocks {
            let Some(b) = block.as_object() else { continue };
            match b.get("type").and_then(Value::as_str).unwrap_or("") {
                "toolCall" => {
                    let mut name = single_line_plain(&raw_value(b, "name", "?"));
                    if name.is_empty() {
                        name = "?".to_string();
                    }
                    let id = value_to_safe(b.get("id"));
                    calls.push(PendingToolCall { id, name, at });
                }
                "text" => {
                    if first_text.is_empty() {
                        let line = single_line_plain(&raw_string(b.get("text")));
                        if !line.is_empty() {
                            first_text = line;
                        }
                    }
                }
                "thinking" => saw_thinking = true,
                "image" => saw_image = true,
                _ => {}
            }
        }
        if !calls.is_empty() {
            self.calls = calls;
            let desc = running_tools_desc(&self.calls);
            self.set(&desc, at);
        } else if !first_text.is_empty() {
            self.set(&first_text, at);
        } else if saw_thinking {
            self.set("Thinking...", at);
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
        if let Some(pos) = self.calls.iter().position(|c| c.name == tool_name) {
            self.calls.remove(pos);
            return;
        }
        self.calls.remove(0);
    }

    fn set(&mut self, description: &str, at: SystemTime) {
        if description.is_empty() {
            return;
        }
        self.latest = Some(SessionActivity {
            description: description.to_owned(),
            at,
        });
    }
}

fn raw_string(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => safe_text(&other.to_string()),
    }
}

fn raw_value(obj: &serde_json::Map<String, Value>, key: &str, fallback: &str) -> String {
    match obj.get(key) {
        Some(v) => raw_string(Some(v)),
        None => fallback.to_owned(),
    }
}

fn running_tools_desc(calls: &[PendingToolCall]) -> String {
    let mut names: Vec<String> = Vec::with_capacity(calls.len());
    for call in calls {
        if !names.contains(&call.name) {
            names.push(call.name.clone());
        }
    }
    format!("Running {}...", names.join(", "))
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
            let Some(b) = block.as_object() else { continue };
            if b.get("type").and_then(Value::as_str) == Some("text") {
                let line = single_line_plain(&raw_string(b.get("text")));
                if !line.is_empty() {
                    return line;
                }
            }
        }
    }
    String::new()
}

pub(crate) fn single_line_plain(s: &str) -> String {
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
    if let Some(s) = v.as_str() {
        if s.is_empty() {
            return None;
        }
        return parse_rfc3339_system_time(s);
    }
    if let Some(ms) = v.as_i64() {
        if ms > 0 {
            return UNIX_EPOCH.checked_add(Duration::from_millis(ms as u64));
        }
        return None;
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f > 0.0 && f <= i64::MAX as f64 {
            let ms = f as i64;
            if ms > 0 {
                return UNIX_EPOCH.checked_add(Duration::from_millis(ms as u64));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Entry rendering & follow
// ---------------------------------------------------------------------------

fn safe_text(s: &str) -> String {
    terminal::plain(s)
}

fn value_to_safe(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => safe_text(s),
        Some(other) => safe_text(&other.to_string()),
    }
}

fn value_or_fallback(obj: &serde_json::Map<String, Value>, key: &str, fallback: &str) -> String {
    match obj.get(key) {
        Some(v) if !v.is_null() => value_to_safe(Some(v)),
        _ => fallback.to_owned(),
    }
}

fn json_truth(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_none_or(|f| f != 0.0),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn displayed(obj: &serde_json::Map<String, Value>) -> bool {
    match obj.get("display") {
        None => true,
        Some(v) => json_truth(Some(v)),
    }
}

fn paint_safe(text: &str, code: &str, color: bool) -> String {
    if color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

fn paint_heading(label: &str, code: &str, color: bool) -> String {
    paint_safe(&format!("[{}]", safe_text(label)), code, color)
}

fn is_markdown_heading(line: &str) -> bool {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && line.as_bytes().get(hashes) == Some(&b' ')
}

fn highlight_markdown_inline(line: &str, color: bool) -> String {
    if !color {
        return line.to_owned();
    }
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            if let Some(end) = line[i + 1..].find('`') {
                if end > 0 {
                    let span = &line[i..=i + 1 + end];
                    out.push_str(&paint_safe(span, "36", true));
                    i += 2 + end;
                    continue;
                }
            }
        } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'*') {
            if let Some(end) = line[i + 2..].find("**") {
                if end > 0 && !line[i + 2..i + 2 + end].contains('*') {
                    let span = &line[i..i + 4 + end];
                    out.push_str(&paint_safe(span, "1", true));
                    i += 4 + end;
                    continue;
                }
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn render_markdown_text(v: Option<&Value>, color: bool) -> String {
    let text = value_to_safe(v);
    if !color {
        return text;
    }
    let mut lines: Vec<String> = Vec::new();
    let mut fenced = false;
    for line in text.split('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            lines.push(paint_safe(line, "2", true));
        } else if fenced {
            lines.push(paint_safe(line, "36", true));
        } else if is_markdown_heading(line) {
            lines.push(paint_safe(line, "1;36", true));
        } else {
            lines.push(highlight_markdown_inline(line, true));
        }
    }
    lines.join("\n")
}

fn render_tool_block(block: &serde_json::Map<String, Value>, color: bool) -> String {
    let name = value_or_fallback(block, "name", "?");
    let mut detail = String::new();
    match block.get("arguments") {
        Some(Value::Object(args)) => {
            for key in [
                "command",
                "path",
                "file_path",
                "query",
                "url",
                "task",
                "description",
                "code",
            ] {
                let text = value_to_safe(args.get(key));
                if !text.is_empty() {
                    detail = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    break;
                }
            }
            if let Some(Value::Array(edits)) = args.get("edits") {
                detail.push_str(&format!(" ({} edits)", edits.len()));
            }
            if detail.is_empty() && !args.is_empty() {
                let mut keys: Vec<String> = args.keys().map(|k| safe_text(k)).collect();
                keys.sort();
                detail = keys.join(", ");
            }
        }
        Some(Value::Null) | None => {}
        Some(other) => {
            detail = value_to_safe(Some(other))
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    let chars: Vec<char> = detail.chars().collect();
    if chars.len() > 160 {
        detail = chars[..159].iter().collect();
        detail.push('…');
    }
    let label = if detail.is_empty() {
        format!("tool {name}")
    } else {
        format!("tool {name} → {detail}")
    };
    paint_heading(&label, "1;33", color)
}

fn render_content(content: Option<&Value>, markdown: bool, color: bool) -> String {
    let render_text = |v: Option<&Value>| -> String {
        if markdown {
            render_markdown_text(v, color)
        } else {
            value_to_safe(v)
        }
    };
    let Some(val) = content else {
        return String::new();
    };
    if val.is_string() {
        return render_text(Some(val));
    }
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for block in arr {
        let Some(b) = block.as_object() else { continue };
        match b.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => parts.push(render_text(b.get("text"))),
            "thinking" => parts.push(format!(
                "{}\n{}",
                paint_heading("thinking", "2;35", color),
                value_to_safe(b.get("thinking"))
            )),
            "toolCall" => parts.push(render_tool_block(b, color)),
            "image" => parts.push("[image]".to_owned()),
            _ => {}
        }
    }
    parts.join("\n\n")
}

fn preview_text(raw: &str, color: bool) -> String {
    let clean = terminal::plain(raw);
    let lines: Vec<&str> = clean.splitn(4, '\n').collect();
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
        format!("{preview}{}", paint_safe(&note, "2", color))
    } else {
        preview.to_owned()
    }
}

fn render_body(obj: &serde_json::Map<String, Value>, color: bool) -> Option<String> {
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "message" => {
            let msg = obj.get("message")?.as_object()?;
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            match role {
                "user" | "assistant" | "toolResult" | "custom" => {
                    if role == "custom" && !displayed(msg) {
                        return None;
                    }
                    let mut label = role.to_owned();
                    let mut code = if role == "user" { "1;32" } else { "1;36" };
                    let mut content =
                        render_content(msg.get("content"), role == "assistant", color);
                    if role == "toolResult" {
                        let failed = json_truth(msg.get("isError"));
                        let status = if failed {
                            code = "1;31";
                            "ERROR"
                        } else {
                            code = "32";
                            "ok"
                        };
                        label = format!(
                            "result {}: {status}",
                            value_or_fallback(msg, "toolName", "?")
                        );
                        if !failed {
                            content = preview_text(&content, color);
                        }
                    } else if role == "custom" {
                        label = format!("extension {}", value_or_fallback(msg, "customType", "?"));
                    }
                    if json_truth(msg.get("errorMessage")) {
                        content.push_str(&format!(
                            "\n{} {}",
                            paint_heading("ERROR", "1;31", color),
                            value_to_safe(msg.get("errorMessage"))
                        ));
                    } else if role == "assistant" {
                        if let Some(sr) = msg.get("stopReason").and_then(Value::as_str) {
                            if sr == "error" || sr == "aborted" {
                                content.push_str(&format!(
                                    "\n{}",
                                    paint_heading(&sr.to_ascii_uppercase(), "1;31", color)
                                ));
                            }
                        }
                    }
                    Some(format!("{}\n{content}", paint_heading(&label, code, color)))
                }
                "bashExecution" => {
                    let failed =
                        json_truth(msg.get("exitCode")) || json_truth(msg.get("cancelled"));
                    let (prefix, code) = if failed {
                        ("bash: ERROR, ", "1;31")
                    } else {
                        ("bash: ", "32")
                    };
                    let label = format!("{prefix}exit {}", value_or_fallback(msg, "exitCode", "?"));
                    let mut output = value_to_safe(msg.get("output"));
                    if !failed {
                        output = preview_text(&output, color);
                    }
                    Some(format!(
                        "{} {}\n{output}",
                        paint_heading(&label, code, color),
                        value_to_safe(msg.get("command"))
                    ))
                }
                _ => None,
            }
        }
        "compaction" | "branch_summary" => Some(format!(
            "{}\n{}",
            paint_heading(kind, "1;36", color),
            value_to_safe(obj.get("summary"))
        )),
        "model_change" => Some(format!(
            "{} {}/{}",
            paint_heading("model", "2", color),
            value_or_fallback(obj, "provider", "?"),
            value_or_fallback(obj, "modelId", "?")
        )),
        "thinking_level_change" => Some(format!(
            "{} {}",
            paint_heading("thinking level", "2", color),
            value_or_fallback(obj, "thinkingLevel", "?")
        )),
        "custom_message" => {
            if displayed(obj) {
                Some(format!(
                    "{}\n{}",
                    paint_heading(
                        &format!("extension {}", value_or_fallback(obj, "customType", "?")),
                        "1;36",
                        color
                    ),
                    render_content(obj.get("content"), false, color)
                ))
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(crate) fn render_entry(val: &Value, color: bool) -> Option<String> {
    let obj = val.as_object()?;
    let mut body = render_body(obj, color)?;
    if body.is_empty() {
        return None;
    }
    let ts = if json_truth(obj.get("timestamp")) {
        obj.get("timestamp")
    } else {
        obj.get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("timestamp"))
            .filter(|v| json_truth(Some(v)))
    };
    if let Some(ts_val) = ts {
        let rendered = value_to_safe(Some(ts_val));
        if !rendered.is_empty() {
            if let Some((heading, rest)) = body.split_once('\n') {
                body = format!("{heading} {}\n{rest}", paint_safe(&rendered, "2", color));
            } else {
                body = format!("{body} {}", paint_safe(&rendered, "2", color));
            }
        }
    }
    Some(body.trim_end().to_owned())
}

fn next_follow_wait(current: Duration) -> Duration {
    if current < FOLLOW_MIN_POLL_INTERVAL {
        return FOLLOW_MIN_POLL_INTERVAL;
    }
    (current * 2).min(FOLLOW_MAX_POLL_INTERVAL)
}

fn write_or_epipe(res: io::Result<()>) -> Result<bool, String> {
    match res {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(true),
        Err(e) => Err(e.to_string()),
    }
}

/// Find the starting byte offset of the last `HISTORY_LINES` complete lines
/// in `[start, size)` and the count of skipped complete lines, using a fixed
/// ring buffer and zero per-line allocations.
fn scan_history_window<R: BufRead>(
    reader: &mut R,
    start: u64,
    size: u64,
) -> io::Result<(u64, usize)> {
    let mut offsets = [0u64; HISTORY_LINES];
    let mut count = 0usize;
    let mut line_start = start;
    let mut offset = start;
    while offset < size {
        let remaining = (size - offset) as usize;
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        let avail = buf.len().min(remaining);
        let chunk = &buf[..avail];
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            let consumed = pos + 1;
            reader.consume(consumed);
            offset += consumed as u64;
            offsets[count % HISTORY_LINES] = line_start;
            count += 1;
            line_start = offset;
        } else {
            reader.consume(avail);
            offset += avail as u64;
        }
    }
    if count > HISTORY_LINES {
        Ok((offsets[count % HISTORY_LINES], count - HISTORY_LINES))
    } else {
        Ok((start, 0))
    }
}

/// Tail an already-opened Pi session file, showing the last `HISTORY_LINES`
/// complete physical lines and optionally following new appends until
/// `max_polls` (or forever if `None`).
///
/// Propagates `Write` and `flush` errors on `out` and `diagnostic`, returning
/// `Ok(())` cleanly on `io::ErrorKind::BrokenPipe`.
#[expect(
    clippy::too_many_arguments,
    reason = "public session-tailing entry point taking explicit I/O sinks, identity, and poll controls"
)]
pub(crate) fn tail_session_file(
    file: File,
    identity: FileIdentity,
    path: &Path,
    worktree: &Path,
    expected_session_id: Option<&str>,
    out: &mut dyn Write,
    diagnostic: &mut dyn Write,
    color: bool,
    follow: bool,
    max_polls: Option<usize>,
) -> Result<(), String> {
    let initial_size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut reader = BufReader::with_capacity(SCAN_BUFFER_SIZE, file);

    let mut header_line = Vec::new();
    let header_len = reader
        .by_ref()
        .take(MAX_SESSION_HEADER_BYTES)
        .read_until(b'\n', &mut header_line)
        .map_err(|e| e.to_string())?;
    if header_len == 0 || header_line.last() != Some(&b'\n') {
        return Err("invalid saved Pi session header".to_string());
    }
    validate_header(&header_line, worktree, expected_session_id)?;

    let (start, skipped) = scan_history_window(&mut reader, header_len as u64, initial_size)
        .map_err(|e| e.to_string())?;
    let mut line_number: usize = 1 + skipped;
    if skipped > 0 {
        let msg = format!("[showing recent session activity; skipped {skipped} lines]");
        if write_or_epipe(writeln!(out, "{}\n", paint_safe(&msg, "2", color)))? {
            return Ok(());
        }
        if write_or_epipe(out.flush())? {
            return Ok(());
        }
    }

    reader
        .seek(SeekFrom::Start(start))
        .map_err(|e| e.to_string())?;
    let mut offset = start;
    let mut lines = BoundedLineBuffer::default();
    let mut line_buf: Vec<u8> = Vec::new();
    let mut wait = FOLLOW_MIN_POLL_INTERVAL;
    let mut at_eof = false;
    let mut polls = 0usize;

    loop {
        if at_eof {
            if !follow {
                break;
            }
            let cur = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
            if FileIdentity::from_metadata(&cur) != identity {
                return Err(
                    "saved Pi session was replaced; restart `tasks tail` to inspect it".to_string(),
                );
            }
            let cur_len = cur.len();
            if cur_len < offset {
                return Err(
                    "saved Pi session was truncated; restart `tasks tail` to inspect it"
                        .to_string(),
                );
            }
            if cur_len == offset {
                if let Some(limit) = max_polls {
                    if polls >= limit {
                        break;
                    }
                }
                polls += 1;
                std::thread::sleep(wait);
                wait = next_follow_wait(wait);
                continue;
            }
            at_eof = false;
            wait = FOLLOW_MIN_POLL_INTERVAL;
        }

        let before = offset;
        match lines
            .read_line(
                &mut reader,
                &mut offset,
                MAX_SESSION_LINE_BYTES,
                &mut line_buf,
            )
            .map_err(|e| e.to_string())?
        {
            LineStatus::Eof => {
                if offset > before {
                    wait = FOLLOW_MIN_POLL_INTERVAL;
                }
                if write_or_epipe(out.flush())? {
                    return Ok(());
                }
                at_eof = true;
            }
            LineStatus::Complete => {
                wait = FOLLOW_MIN_POLL_INTERVAL;
                line_number += 1;
                match decode_json_record(&line_buf) {
                    Ok(val) => {
                        if let Some(rendered) = render_entry(&val, color) {
                            if write_or_epipe(writeln!(out, "{rendered}\n"))? {
                                return Ok(());
                            }
                            if write_or_epipe(out.flush())? {
                                return Ok(());
                            }
                        }
                    }
                    Err(_) => {
                        if write_or_epipe(writeln!(
                            diagnostic,
                            "tasks tail: skipping malformed session record at line {line_number}"
                        ))? {
                            return Ok(());
                        }
                        if write_or_epipe(diagnostic.flush())? {
                            return Ok(());
                        }
                    }
                }
            }
            LineStatus::Oversized => {
                wait = FOLLOW_MIN_POLL_INTERVAL;
                line_number += 1;
                if write_or_epipe(writeln!(
                    diagnostic,
                    "tasks tail: skipping oversized session record at line {line_number}"
                ))? {
                    return Ok(());
                }
                if write_or_epipe(diagnostic.flush())? {
                    return Ok(());
                }
            }
        }

        if line_buf.capacity() > SCAN_BUFFER_SIZE {
            line_buf = Vec::new();
        }
    }
    Ok(())
}

pub(crate) fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::test_common::make_fifo;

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
            Some("[result bash: ok]\nok")
        );
        assert_eq!(
            render_entry(&tool_result, true).as_deref(),
            Some("\x1b[32m[result bash: ok]\x1b[0m\nok")
        );

        // 2. Unknown role is ignored
        let unknown_role = json!({
            "type": "message",
            "message": {
                "role": "\x1b]52;c;evil\x1b\\sys\x1b[2Jtem",
                "content": "hello"
            }
        });
        assert_eq!(render_entry(&unknown_role, false), None);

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
            Some("[assistant]\n[tool read → Cargo.toml]")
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
            Some("[assistant]\n[tool bash]")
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
        let err = open_validated_tail_session(&link_session, &wt, Some("s-1")).unwrap_err();
        assert!(
            err.contains("not a regular file"),
            "expected symlink rejection, got: {err}"
        );

        // FIFO must be rejected immediately without blocking (O_NONBLOCK + fstat).
        let fifo_session = tmp.path().join("pipe.jsonl");
        make_fifo(&fifo_session);
        let err = open_validated_tail_session(&fifo_session, &wt, Some("s-1")).unwrap_err();
        assert!(
            err.contains("not a regular file"),
            "expected FIFO rejection, got: {err}"
        );
    }

    fn record_line(role: &str, text: &str) -> String {
        let val = json!({
            "type": "message",
            "message": { "role": role, "content": text }
        });
        format!("{val}\n")
    }

    fn write_session_file(tmp: &TempDir, name: &str, wt: &Path, body: &[u8]) -> PathBuf {
        let path = tmp.path().join(name);
        let header = json!({
            "type": "session",
            "id": "exact-session",
            "cwd": wt.to_string_lossy(),
        });
        let mut content = format!("{header}\n").into_bytes();
        content.extend_from_slice(body);
        fs::write(&path, content).unwrap();
        path
    }

    struct FailingWriter {
        fail_on_write: bool,
        fail_on_flush: bool,
        kind: io::ErrorKind,
        msg: &'static str,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.fail_on_write {
                Err(io::Error::new(self.kind, self.msg))
            } else {
                Ok(buf.len())
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_on_flush {
                Err(io::Error::new(self.kind, self.msg))
            } else {
                Ok(())
            }
        }
    }

    struct CallbackWriter<F: FnMut(&[u8]) -> io::Result<()>> {
        buf: Vec<u8>,
        on_write: F,
    }

    impl<F: FnMut(&[u8]) -> io::Result<()>> Write for CallbackWriter<F> {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(data);
            (self.on_write)(data)?;
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn tail_session_file_returns_ok_on_broken_pipe_and_propagates_other_errors() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir(&wt).unwrap();
        let path = write_session_file(
            &tmp,
            "s.jsonl",
            &wt,
            record_line("assistant", "hi").as_bytes(),
        );

        // BrokenPipe on write -> Ok(()) immediately even with follow=true, max_polls=None.
        let (file, identity) =
            open_validated_tail_session(&path, &wt, Some("exact-session")).unwrap();
        let mut out = FailingWriter {
            fail_on_write: true,
            fail_on_flush: false,
            kind: io::ErrorKind::BrokenPipe,
            msg: "broken pipe",
        };
        let mut diag = Vec::new();
        tail_session_file(
            file,
            identity,
            &path,
            &wt,
            Some("exact-session"),
            &mut out,
            &mut diag,
            false,
            true,
            None,
        )
        .unwrap();

        // BrokenPipe on flush -> Ok(()) immediately even with follow=true, max_polls=None.
        let (file, identity) =
            open_validated_tail_session(&path, &wt, Some("exact-session")).unwrap();
        let mut out = FailingWriter {
            fail_on_write: false,
            fail_on_flush: true,
            kind: io::ErrorKind::BrokenPipe,
            msg: "broken pipe",
        };
        let mut diag = Vec::new();
        tail_session_file(
            file,
            identity,
            &path,
            &wt,
            Some("exact-session"),
            &mut out,
            &mut diag,
            false,
            true,
            None,
        )
        .unwrap();

        // Non-BrokenPipe error on out propagates.
        let (file, identity) =
            open_validated_tail_session(&path, &wt, Some("exact-session")).unwrap();
        let mut out = FailingWriter {
            fail_on_write: true,
            fail_on_flush: false,
            kind: io::ErrorKind::Other,
            msg: "consumer gone",
        };
        let mut diag = Vec::new();
        let err = tail_session_file(
            file,
            identity,
            &path,
            &wt,
            Some("exact-session"),
            &mut out,
            &mut diag,
            false,
            true,
            None,
        )
        .unwrap_err();
        assert!(err.contains("consumer gone"), "got: {err}");

        // Non-BrokenPipe error on diagnostic propagates.
        let bad_path = write_session_file(&tmp, "bad.jsonl", &wt, b"broken\n");
        let (file, identity) =
            open_validated_tail_session(&bad_path, &wt, Some("exact-session")).unwrap();
        let mut out = Vec::new();
        let mut diag = FailingWriter {
            fail_on_write: true,
            fail_on_flush: false,
            kind: io::ErrorKind::Other,
            msg: "stderr gone",
        };
        let err = tail_session_file(
            file,
            identity,
            &bad_path,
            &wt,
            Some("exact-session"),
            &mut out,
            &mut diag,
            false,
            true,
            None,
        )
        .unwrap_err();
        assert!(err.contains("stderr gone"), "got: {err}");
    }

    #[test]
    fn tail_session_file_buffers_partial_startup_and_live_lines() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir(&wt).unwrap();

        let first = record_line("assistant", "first");
        let second_full = record_line("assistant", "late café output");
        // Split right in the middle of the 2-byte UTF-8 sequence for 'é' (0xc3 0xa9).
        let e_pos = second_full.find('é').unwrap();
        let split_mid_utf8 = e_pos + 1;
        let second_part1 = &second_full.as_bytes()[..split_mid_utf8];
        let second_part2 = &second_full.as_bytes()[split_mid_utf8..];

        let mut initial = first.as_bytes().to_vec();
        initial.extend_from_slice(second_part1);
        let path = write_session_file(&tmp, "partial.jsonl", &wt, &initial);

        // With follow=false, partial trailing bytes are buffered (not emitted, no malformed warning).
        let (file, identity) =
            open_validated_tail_session(&path, &wt, Some("exact-session")).unwrap();
        let mut out = Vec::new();
        let mut diag = Vec::new();
        tail_session_file(
            file,
            identity,
            &path,
            &wt,
            Some("exact-session"),
            &mut out,
            &mut diag,
            false,
            false,
            None,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("first") && !text.contains("late"),
            "out={text:?}"
        );
        assert!(diag.is_empty(), "diag={}", String::from_utf8_lossy(&diag));

        // With follow=true, complete the startup partial line + append a split live line.
        let (file, identity) =
            open_validated_tail_session(&path, &wt, Some("exact-session")).unwrap();
        let third_full = record_line("assistant", "live third record");
        let third_mid = third_full.len() / 2;
        let path_clone = path.clone();
        let mut stage = 0usize;
        let mut writer = CallbackWriter {
            buf: Vec::new(),
            on_write: move |chunk| {
                let s = String::from_utf8_lossy(chunk);
                if stage == 0 && s.contains("first") {
                    stage = 1;
                    let mut f = fs::OpenOptions::new().append(true).open(&path_clone)?;
                    f.write_all(second_part2)?;
                    f.write_all(&third_full.as_bytes()[..third_mid])?;
                    f.flush()?;
                } else if stage == 1 && s.contains("late café output") {
                    stage = 2;
                    let mut f = fs::OpenOptions::new().append(true).open(&path_clone)?;
                    f.write_all(&third_full.as_bytes()[third_mid..])?;
                    f.flush()?;
                } else if s.contains("live third record") {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "done"));
                }
                Ok(())
            },
        };
        let mut diag = Vec::new();
        tail_session_file(
            file,
            identity,
            &path,
            &wt,
            Some("exact-session"),
            &mut writer,
            &mut diag,
            false,
            true,
            Some(20),
        )
        .unwrap();
        let got = String::from_utf8(writer.buf).unwrap();
        assert_eq!(got.matches("late café output").count(), 1, "got={got:?}");
        assert_eq!(got.matches("live third record").count(), 1, "got={got:?}");
        assert!(diag.is_empty(), "diag={}", String::from_utf8_lossy(&diag));
    }

    #[test]
    fn tail_session_file_history_boundary_and_malformed_utf8_line_numbers() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir(&wt).unwrap();

        // History boundary matrix: 0, 1, 39, 40, 41, 83 + trailing partial line.
        for count in [0usize, 1, 39, 40, 41, 83] {
            let mut body = String::new();
            for i in 0..count {
                body.push_str(&record_line("assistant", &format!("Activity {i}\nsecond")));
            }
            let partial = record_line("assistant", "PARTIAL");
            body.push_str(partial.trim_end_matches('\n'));

            let path =
                write_session_file(&tmp, &format!("hist-{count}.jsonl"), &wt, body.as_bytes());
            let (file, identity) =
                open_validated_tail_session(&path, &wt, Some("exact-session")).unwrap();
            let mut out = Vec::new();
            let mut diag = Vec::new();
            tail_session_file(
                file,
                identity,
                &path,
                &wt,
                Some("exact-session"),
                &mut out,
                &mut diag,
                false,
                false,
                None,
            )
            .unwrap();
            let out_s = String::from_utf8(out).unwrap();
            let skipped = count.saturating_sub(HISTORY_LINES);
            assert!(!out_s.contains("PARTIAL"), "count={count} out={out_s:?}");
            assert!(diag.is_empty(), "count={count} diag={diag:?}");
            if skipped > 0 {
                let want = format!("[showing recent session activity; skipped {skipped} lines]");
                assert!(out_s.contains(&want), "count={count} out={out_s:?}");
            } else {
                assert!(!out_s.contains("skipped"), "count={count} out={out_s:?}");
            }
            for i in 0..count {
                let marker = format!("Activity {i}\n");
                assert_eq!(
                    out_s.contains(&marker),
                    i >= skipped,
                    "count={count} i={i} skipped={skipped}"
                );
            }
        }

        // Physical line numbering across skipped history + hidden records + invalid UTF-8 + malformed JSON.
        let mut body: Vec<u8> = Vec::new();
        body.extend_from_slice(record_line("assistant", "OMITTED").as_bytes()); // line 2 (skipped)
        body.extend_from_slice(b"\xffbad omitted utf8\n"); // line 3 (skipped -> no warning)
        body.extend_from_slice(record_line("system", "HIDDEN").as_bytes()); // line 4 (hidden)
        body.extend_from_slice(b"{\"type\":\"unknown\"}\n"); // line 5 (hidden)
        body.extend_from_slice(b"bad visible json\n"); // line 6 -> warning
        body.extend_from_slice(b"\xff\xfe\n"); // line 7 -> warning
        body.extend_from_slice(b"{} {}\n"); // line 8 -> warning
        for i in 0..35 {
            body.extend_from_slice(record_line("assistant", &format!("Visible {i}")).as_bytes());
        }
        // Total body lines = 2 + 5 + 35 = 42 -> skipped = 2.
        let path = write_session_file(&tmp, "corrupt.jsonl", &wt, &body);
        let (file, identity) =
            open_validated_tail_session(&path, &wt, Some("exact-session")).unwrap();
        let mut out = Vec::new();
        let mut diag = Vec::new();
        tail_session_file(
            file,
            identity,
            &path,
            &wt,
            Some("exact-session"),
            &mut out,
            &mut diag,
            false,
            false,
            None,
        )
        .unwrap();
        let out_s = String::from_utf8(out).unwrap();
        let diag_s = String::from_utf8(diag).unwrap();
        assert!(out_s.contains("[showing recent session activity; skipped 2 lines]"));
        assert!(!out_s.contains("OMITTED") && !out_s.contains("HIDDEN"));
        assert!(out_s.contains("Visible 34"));
        assert_eq!(
            diag_s,
            "tasks tail: skipping malformed session record at line 6\n\
             tasks tail: skipping malformed session record at line 7\n\
             tasks tail: skipping malformed session record at line 8\n"
        );

        // Oversized line (> 64 KiB) followed by another line must not truncate or trigger false EOF.
        let big = format!(
            "{}{}",
            record_line("assistant", &"x".repeat(SCAN_BUFFER_SIZE + 2048)),
            record_line("assistant", "AFTER_BIG")
        );
        let path = write_session_file(&tmp, "oversized.jsonl", &wt, big.as_bytes());
        let (file, identity) =
            open_validated_tail_session(&path, &wt, Some("exact-session")).unwrap();
        let mut out = Vec::new();
        let mut diag = Vec::new();
        tail_session_file(
            file,
            identity,
            &path,
            &wt,
            Some("exact-session"),
            &mut out,
            &mut diag,
            false,
            false,
            None,
        )
        .unwrap();
        let out_s = String::from_utf8(out).unwrap();
        assert!(
            out_s.contains("AFTER_BIG"),
            "missing record after oversized line"
        );
        assert!(diag.is_empty());
    }

    #[test]
    fn open_validated_tail_session_requires_newline_and_prefixes_errors() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        let other = tmp.path().join("other");
        fs::create_dir(&wt).unwrap();
        fs::create_dir(&other).unwrap();

        // Valid JSON header but missing trailing '\n' must be rejected.
        let no_nl = tmp.path().join("no-nl.jsonl");
        let header = json!({"type": "session", "id": "s1", "cwd": wt.to_string_lossy()});
        fs::write(&no_nl, header.to_string()).unwrap();
        let err = open_validated_tail_session(&no_nl, &wt, Some("s1")).unwrap_err();
        assert_eq!(
            err,
            "open saved Pi session no-nl.jsonl: invalid saved Pi session header"
        );

        // Wrong worktree gets prefixed error.
        let wrong_wt = tmp.path().join("wrong-wt.jsonl");
        let header = json!({"type": "session", "id": "s1", "cwd": other.to_string_lossy()});
        fs::write(&wrong_wt, format!("{header}\n")).unwrap();
        let err = open_validated_tail_session(&wrong_wt, &wt, Some("s1")).unwrap_err();
        assert_eq!(
            err,
            "open saved Pi session wrong-wt.jsonl: saved Pi session belongs to another worktree"
        );

        // Trailing JSON on header line is rejected.
        let trailing = tmp.path().join("trailing.jsonl");
        let header = json!({"type": "session", "id": "s1", "cwd": wt.to_string_lossy()});
        fs::write(&trailing, format!("{header} {{}}\n")).unwrap();
        let err = open_validated_tail_session(&trailing, &wt, Some("s1")).unwrap_err();
        assert_eq!(
            err,
            "open saved Pi session trailing.jsonl: invalid saved Pi session header"
        );
    }

    #[test]
    fn tail_session_file_reports_replacement_and_truncation_wording() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir(&wt).unwrap();

        for mode in ["replacement", "truncation"] {
            let path = write_session_file(
                &tmp,
                &format!("{mode}.jsonl"),
                &wt,
                record_line("assistant", "first").as_bytes(),
            );
            let (file, identity) =
                open_validated_tail_session(&path, &wt, Some("exact-session")).unwrap();
            let path_clone = path.clone();
            let mut mutated = false;
            let mut writer = CallbackWriter {
                buf: Vec::new(),
                on_write: move |_| {
                    if !mutated {
                        mutated = true;
                        if mode == "replacement" {
                            let moved = path_clone.with_extension("old");
                            fs::rename(&path_clone, &moved)?;
                            fs::write(&path_clone, b"new")?;
                        } else {
                            fs::OpenOptions::new()
                                .write(true)
                                .truncate(true)
                                .open(&path_clone)?;
                        }
                    }
                    Ok(())
                },
            };
            let mut diag = Vec::new();
            let err = tail_session_file(
                file,
                identity,
                &path,
                &wt,
                Some("exact-session"),
                &mut writer,
                &mut diag,
                false,
                true,
                Some(5),
            )
            .unwrap_err();
            let want = if mode == "replacement" {
                "saved Pi session was replaced; restart `tasks tail` to inspect it"
            } else {
                "saved Pi session was truncated; restart `tasks tail` to inspect it"
            };
            assert_eq!(err, want);
        }
    }

    #[test]
    fn render_entry_strips_all_c1_dcs_osc_sos_pm_apc_csi_sequences() {
        // Test every 8-bit C1 introducer without any 0x1b or U+009B present in the string.
        let payload = concat!(
            "before-",
            "\u{90}dcs-secret\u{9c}",
            "\u{98}sos-secret\u{9c}",
            "\u{9d}0;osc-title\x07",
            "\u{9e}pm-secret\u{9c}",
            "\u{9f}apc-secret\u{9c}",
            "-after"
        );
        let assistant = json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": payload }]
            }
        });
        assert_eq!(
            render_entry(&assistant, false).as_deref(),
            Some("[assistant]\nbefore--after")
        );

        let tool_result = json!({
            "type": "message",
            "message": {
                "role": "toolResult",
                "toolName": "\u{90}dcs\u{9c}bash\u{9d}0;title\x07",
                "content": payload
            }
        });
        assert_eq!(
            render_entry(&tool_result, false).as_deref(),
            Some("[result bash: ok]\nbefore--after")
        );
        assert_eq!(
            render_entry(&tool_result, true).as_deref(),
            Some("\x1b[32m[result bash: ok]\x1b[0m\nbefore--after")
        );
    }

    #[test]
    fn activity_tracker_session_messages_and_tool_lifecycle() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("activity.jsonl");
        let ts = |secs: u64| format!("2026-04-01T12:00:{secs:02}Z");

        fs::write(
            &path,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"s1\",\"cwd\":\"/tmp\",\"timestamp\":\"{}\"}}\n",
                ts(0)
            ),
        )
        .unwrap();
        let f = File::open(&path).unwrap();
        let mut tracker = ActivityTracker::new(f, path.clone()).unwrap();

        let append = |bytes: &[u8]| {
            let mut w = fs::OpenOptions::new().append(true).open(&path).unwrap();
            w.write_all(bytes).unwrap();
            w.flush().unwrap();
        };

        // 1. session -> Starting session...
        let act = tracker.poll(1_775_044_800).unwrap().unwrap();
        assert_eq!(act.description, "Starting session...");

        // 2. user -> Sent prompt. (never exposes prompt text)
        append(
            format!(
                "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"user\",\"content\":\"TOP SECRET PROMPT\"}}}}\n",
                ts(1)
            )
            .as_bytes(),
        );
        let act = tracker.poll(1_775_044_801).unwrap().unwrap();
        assert_eq!(act.description, "Sent prompt.");

        // 3. assistant thinking -> Thinking...
        append(
            format!(
                "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"thinking\",\"thinking\":\"deep\"}}]}}}}\n",
                ts(2)
            )
            .as_bytes(),
        );
        let act = tracker.poll(1_775_044_802).unwrap().unwrap();
        assert_eq!(act.description, "Thinking...");

        // 4. assistant toolCall (deduped names + missing name -> ?)
        append(
            format!(
                "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"toolCall\",\"id\":\"c1\",\"name\":\"read\"}},{{\"type\":\"toolCall\",\"id\":\"c2\",\"name\":\"read\"}},{{\"type\":\"toolCall\",\"id\":\"c3\",\"name\":\"bash\"}}]}}}}\n",
                ts(3)
            )
            .as_bytes(),
        );
        let act = tracker.poll(1_775_044_803).unwrap().unwrap();
        assert_eq!(act.description, "Running read, bash...");
        let t_calls = act.at;

        // 5. toolResult: completing c1 leaves read, bash; completing c2 leaves bash; completing c3 -> Finished bash.
        append(
            format!(
                "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"toolResult\",\"toolCallId\":\"c1\",\"toolName\":\"read\",\"isError\":false}}}}\n",
                ts(4)
            )
            .as_bytes(),
        );
        let act = tracker.poll(1_775_044_804).unwrap().unwrap();
        assert_eq!(act.description, "Running read, bash...");
        assert_eq!(act.at, t_calls);

        append(
            format!(
                "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"toolResult\",\"toolCallId\":\"c2\",\"toolName\":\"read\"}}}}\n",
                ts(5)
            )
            .as_bytes(),
        );
        let act = tracker.poll(1_775_044_805).unwrap().unwrap();
        assert_eq!(act.description, "Running bash...");

        append(
            format!(
                "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"toolResult\",\"toolCallId\":\"c3\",\"toolName\":\"bash\"}}}}\n",
                ts(6)
            )
            .as_bytes(),
        );
        let act = tracker.poll(1_775_044_806).unwrap().unwrap();
        assert_eq!(act.description, "Finished bash.");

        // Unnamed toolCall -> Running ?... and unnamed toolResult -> Finished ?.
        append(
            format!(
                "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"toolCall\",\"id\":\"c4\"}}]}}}}\n",
                ts(7)
            )
            .as_bytes(),
        );
        assert_eq!(
            tracker.poll(1_775_044_807).unwrap().unwrap().description,
            "Running ?..."
        );
        append(
            format!(
                "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"toolResult\",\"toolCallId\":\"c4\"}}}}\n",
                ts(8)
            )
            .as_bytes(),
        );
        assert_eq!(
            tracker.poll(1_775_044_808).unwrap().unwrap().description,
            "Finished ?."
        );

        // Truthy numeric isError -> error phrasing.
        append(
            format!(
                "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"toolResult\",\"toolName\":\"edit\",\"isError\":1}}}}\n",
                ts(9)
            )
            .as_bytes(),
        );
        assert_eq!(
            tracker.poll(1_775_044_809).unwrap().unwrap().description,
            "edit reported an error (see `tasks tail`)."
        );

        // 6. compaction -> Compacted session.
        append(format!("{{\"type\":\"compaction\",\"timestamp\":\"{}\"}}\n", ts(10)).as_bytes());
        assert_eq!(
            tracker.poll(1_775_044_810).unwrap().unwrap().description,
            "Compacted session."
        );

        // 7. model_change -> Switched model to <provider>/<modelId>.
        append(
            format!(
                "{{\"type\":\"model_change\",\"timestamp\":\"{}\",\"provider\":\"openai\",\"modelId\":\"gpt-5\"}}\n",
                ts(11)
            )
            .as_bytes(),
        );
        assert_eq!(
            tracker.poll(1_775_044_811).unwrap().unwrap().description,
            "Switched model to openai/gpt-5."
        );

        // 8. content_first_line checks block["type"] == "text", ignoring non-text blocks with a "text" key.
        append(
            format!(
                "{{\"type\":\"custom_message\",\"timestamp\":\"{}\",\"display\":true,\"customType\":\"ext\",\"content\":[{{\"type\":\"other\",\"text\":\"WRONG\"}},{{\"type\":\"text\",\"text\":\"RIGHT\"}}]}}\n",
                ts(12)
            )
            .as_bytes(),
        );
        assert_eq!(
            tracker.poll(1_775_044_812).unwrap().unwrap().description,
            "RIGHT"
        );
    }

    #[test]
    fn activity_tracker_timestamps_utf8_recovery_and_bash_errors() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("activity-ts.jsonl");
        let ts = |secs: u64| format!("2026-04-01T12:00:{secs:02}Z");

        fs::write(
            &path,
            format!(
                "{{\"type\":\"session\",\"version\":3,\"id\":\"s1\",\"cwd\":\"/tmp\",\"timestamp\":\"{}\"}}\n",
                ts(0)
            ),
        )
        .unwrap();
        let f = File::open(&path).unwrap();
        let mut tracker = ActivityTracker::new(f, path.clone()).unwrap();

        let append = |bytes: &[u8]| {
            let mut w = fs::OpenOptions::new().append(true).open(&path).unwrap();
            w.write_all(bytes).unwrap();
            w.flush().unwrap();
        };

        // Numeric timestamp is always decoded as Unix milliseconds (even small positive numbers).
        append(
            b"{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"timestamp\":1775044802500,\"content\":\"From ms\"}}\n",
        );
        let act = tracker.poll(1_775_044_820).unwrap().unwrap();
        assert_eq!(act.description, "From ms");
        assert_eq!(
            act.at,
            UNIX_EPOCH + Duration::from_millis(1_775_044_802_500)
        );

        append(
            b"{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"timestamp\":1500,\"content\":\"Small ms\"}}\n",
        );
        let act = tracker.poll(1_775_044_821).unwrap().unwrap();
        assert_eq!(act.description, "Small ms");
        assert_eq!(act.at, UNIX_EPOCH + Duration::from_millis(1500));

        // Invalid UTF-8 record is skipped cleanly without aborting, and split UTF-8 line completes cleanly.
        let valid_after = format!(
            "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"assistant\",\"content\":\"café survived\"}}}}\n",
            ts(15)
        );
        let split = valid_after.find('é').unwrap() + 1;
        append(b"\xff\xfe invalid utf8\n");
        append(&valid_after.as_bytes()[..split]);
        assert_eq!(
            tracker.poll(1_775_044_822).unwrap().unwrap().description,
            "Small ms"
        );
        append(&valid_after.as_bytes()[split..]);
        assert_eq!(
            tracker.poll(1_775_044_823).unwrap().unwrap().description,
            "café survived"
        );

        // bashExecution truthy string exitCode -> error.
        append(
            format!(
                "{{\"type\":\"message\",\"timestamp\":\"{}\",\"message\":{{\"role\":\"bashExecution\",\"command\":\"false\",\"exitCode\":\"1\"}}}}\n",
                ts(16)
            )
            .as_bytes(),
        );
        assert_eq!(
            tracker.poll(1_775_044_824).unwrap().unwrap().description,
            "bash reported an error (see `tasks tail`)."
        );
    }

    #[test]
    fn highlight_markdown_inline_and_colored_markdown_rendering() {
        // Heading detection.
        for valid in [
            "# h1",
            "## h2",
            "### h3",
            "#### h4",
            "##### h5",
            "###### h6",
        ] {
            assert!(is_markdown_heading(valid), "expected heading: {valid:?}");
        }
        for invalid in ["", "plain", "#nospace", "####### too many", " # indented"] {
            assert!(!is_markdown_heading(invalid), "not heading: {invalid:?}");
        }

        // highlight_markdown_inline with color=false returns input verbatim.
        assert_eq!(
            highlight_markdown_inline("use `code` and **bold**", false),
            "use `code` and **bold**"
        );

        // highlight_markdown_inline with color=true highlights inline code & bold,
        // preserves empty/unclosed/nested-star markers and multibyte UTF-8.
        assert_eq!(
            highlight_markdown_inline("café `code` and **bold**", true),
            "café \x1b[36m`code`\x1b[0m and \x1b[1m**bold**\x1b[0m"
        );
        for literal in ["``", "`unclosed", "****", "**a*b**", "**open"] {
            assert_eq!(
                highlight_markdown_inline(literal, true),
                literal,
                "expected literal passthrough for {literal:?}"
            );
        }

        // render_markdown_text with color=true handles ``` and ~~~ fences, headings, and inline spans.
        let md =
            json!("# Title\nintro **bold** `cmd`\n```rust\nlet x = 1;\n```\n~~~\nraw\n~~~\nplain");
        let rendered = render_markdown_text(Some(&md), true);
        let lines: Vec<&str> = rendered.split('\n').collect();
        assert_eq!(lines[0], "\x1b[1;36m# Title\x1b[0m");
        assert_eq!(
            lines[1],
            "intro \x1b[1m**bold**\x1b[0m \x1b[36m`cmd`\x1b[0m"
        );
        assert_eq!(lines[2], "\x1b[2m```rust\x1b[0m");
        assert_eq!(lines[3], "\x1b[36mlet x = 1;\x1b[0m");
        assert_eq!(lines[4], "\x1b[2m```\x1b[0m");
        assert_eq!(lines[5], "\x1b[2m~~~\x1b[0m");
        assert_eq!(lines[6], "\x1b[36mraw\x1b[0m");
        assert_eq!(lines[7], "\x1b[2m~~~\x1b[0m");
        assert_eq!(lines[8], "plain");
    }

    #[test]
    fn render_tool_block_and_preview_text_variants() {
        // render_tool_block variants: edits count, sorted fallback keys, non-object args, >160 char truncation.
        let edit_tool = json!({
            "type": "toolCall",
            "name": "edit",
            "arguments": {
                "path": "src/main.rs",
                "edits": [{"oldText": "a", "newText": "b"}, {"oldText": "c", "newText": "d"}]
            }
        });
        assert_eq!(
            render_tool_block(edit_tool.as_object().unwrap(), true),
            "\x1b[1;33m[tool edit → src/main.rs (2 edits)]\x1b[0m"
        );

        let fallback_keys = json!({
            "type": "toolCall",
            "name": "custom",
            "arguments": {"zeta": 1, "alpha": 2}
        });
        assert_eq!(
            render_tool_block(fallback_keys.as_object().unwrap(), false),
            "[tool custom → alpha, zeta]"
        );

        let non_obj_args = json!({
            "type": "toolCall",
            "name": "raw",
            "arguments": "hello   world\nagain"
        });
        assert_eq!(
            render_tool_block(non_obj_args.as_object().unwrap(), false),
            "[tool raw → hello world again]"
        );

        let long_cmd = "x".repeat(200);
        let long_tool = json!({
            "type": "toolCall",
            "name": "bash",
            "arguments": {"command": long_cmd}
        });
        let long_rendered = render_tool_block(long_tool.as_object().unwrap(), false);
        assert!(long_rendered.ends_with("…]"), "got: {long_rendered}");
        assert!(long_rendered.chars().count() < 185);

        let missing_name = json!({"type": "toolCall", "arguments": null});
        assert_eq!(
            render_tool_block(missing_name.as_object().unwrap(), false),
            "[tool ?]"
        );

        // preview_text: >3 lines, >300 chars, colored vs plain omission note.
        let five_lines = "l1\nl2\nl3\nl4\nl5";
        let prev_color = preview_text(five_lines, true);
        assert!(
            prev_color.contains("\x1b[2m\n[… 6 characters omitted]\x1b[0m"),
            "{prev_color:?}"
        );
        let prev_plain = preview_text(&"a".repeat(320), false);
        assert!(
            prev_plain.ends_with("\n[… 20 characters omitted]"),
            "{prev_plain:?}"
        );
    }

    #[test]
    fn render_entry_assistant_tool_result_and_bash_variants() {
        // render_content edge cases: None, non-string/non-array, thinking/image/unknown blocks.
        assert_eq!(render_content(None, true, true), "");
        assert_eq!(render_content(Some(&json!(42)), true, true), "");
        let rich = json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "timestamp": "2026-04-01T12:00:00Z",
                "content": [
                    {"type": "thinking", "thinking": "pondering"},
                    {"type": "text", "text": "**answer** `ok`"},
                    {"type": "image"},
                    {"type": "unknown_kind"}
                ]
            }
        });
        let rich_out = render_entry(&rich, true).unwrap();
        assert!(
            rich_out.contains("\x1b[1;36m[assistant]\x1b[0m \x1b[2m2026-04-01T12:00:00Z\x1b[0m")
        );
        assert!(rich_out.contains("\x1b[2;35m[thinking]\x1b[0m\npondering"));
        assert!(rich_out.contains("\x1b[1m**answer**\x1b[0m \x1b[36m`ok`\x1b[0m"));
        assert!(rich_out.contains("[image]"));

        // Assistant errorMessage and stopReason (error/aborted).
        let err_msg = json!({
            "type": "message",
            "message": {
                "role": "assistant",
                "content": "partial",
                "errorMessage": "rate limited"
            }
        });
        assert_eq!(
            render_entry(&err_msg, true).as_deref(),
            Some("\x1b[1;36m[assistant]\x1b[0m\npartial\n\x1b[1;31m[ERROR]\x1b[0m rate limited")
        );

        for sr in ["error", "aborted"] {
            let stopped = json!({
                "type": "message",
                "message": {
                    "role": "assistant",
                    "content": "cut",
                    "stopReason": sr
                }
            });
            let got = render_entry(&stopped, true).unwrap();
            assert!(
                got.ends_with(&format!("\x1b[1;31m[{}]\x1b[0m", sr.to_ascii_uppercase())),
                "sr={sr} got={got:?}"
            );
        }

        // toolResult error (red, not truncated).
        let long_err = "line1\nline2\nline3\nline4\nline5";
        let tr_err = json!({
            "type": "message",
            "message": {
                "role": "toolResult",
                "toolName": "bash",
                "isError": true,
                "content": long_err
            }
        });
        assert_eq!(
            render_entry(&tr_err, true).as_deref(),
            Some("\x1b[1;31m[result bash: ERROR]\x1b[0m\nline1\nline2\nline3\nline4\nline5")
        );

        // bashExecution success (truncated) and failure (full).
        let bash_ok = json!({
            "type": "message",
            "message": {
                "role": "bashExecution",
                "command": "echo hi",
                "exitCode": 0,
                "output": "a\nb\nc\nd"
            }
        });
        let bash_ok_out = render_entry(&bash_ok, true).unwrap();
        assert!(bash_ok_out.starts_with("\x1b[32m[bash: exit 0]\x1b[0m echo hi\n"));
        assert!(bash_ok_out.contains("characters omitted"));

        let bash_fail = json!({
            "type": "message",
            "message": {
                "role": "bashExecution",
                "command": "false",
                "exitCode": 2,
                "cancelled": true,
                "output": "a\nb\nc\nd"
            }
        });
        let bash_fail_out = render_entry(&bash_fail, true).unwrap();
        assert_eq!(
            bash_fail_out,
            "\x1b[1;31m[bash: ERROR, exit 2]\x1b[0m false\na\nb\nc\nd"
        );
    }

    #[test]
    fn render_entry_custom_compaction_branch_model_and_thinking_level() {
        let hidden_custom = json!({
            "type": "message",
            "message": {"role": "custom", "customType": "ext", "display": false, "content": "nope"}
        });
        assert_eq!(render_entry(&hidden_custom, true), None);

        let shown_custom = json!({
            "type": "message",
            "message": {"role": "custom", "customType": "ext", "content": "hello"}
        });
        assert_eq!(
            render_entry(&shown_custom, false).as_deref(),
            Some("[extension ext]\nhello")
        );

        let compaction = json!({"type": "compaction", "summary": "trimmed"});
        assert_eq!(
            render_entry(&compaction, false).as_deref(),
            Some("[compaction]\ntrimmed")
        );

        let branch = json!({"type": "branch_summary", "summary": "forked"});
        assert_eq!(
            render_entry(&branch, true).as_deref(),
            Some("\x1b[1;36m[branch_summary]\x1b[0m\nforked")
        );

        let mc = json!({
            "type": "model_change",
            "provider": "anthropic",
            "modelId": "claude",
            "timestamp": "2026-04-01T12:00:00Z"
        });
        assert_eq!(
            render_entry(&mc, true).as_deref(),
            Some("\x1b[2m[model]\x1b[0m anthropic/claude \x1b[2m2026-04-01T12:00:00Z\x1b[0m")
        );

        let tlc = json!({
            "type": "thinking_level_change",
            "thinkingLevel": "high",
            "timestamp": "2026-04-01T12:00:01Z"
        });
        assert_eq!(
            render_entry(&tlc, false).as_deref(),
            Some("[thinking level] high 2026-04-01T12:00:01Z")
        );

        let cm_shown = json!({
            "type": "custom_message",
            "customType": "myext",
            "display": true,
            "content": "notice"
        });
        assert_eq!(
            render_entry(&cm_shown, false).as_deref(),
            Some("[extension myext]\nnotice")
        );
        let cm_hidden = json!({
            "type": "custom_message",
            "customType": "myext",
            "display": false,
            "content": "hidden"
        });
        assert_eq!(render_entry(&cm_hidden, false), None);
    }

    #[test]
    fn validate_header_and_json_helper_edge_cases() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir(&wt).unwrap();

        // validate_header rejections: non-object, empty id, missing cwd, relative cwd.
        for bad in [
            b"[1, 2]\n".as_slice(),
            br#"{"type":"session","id":"","cwd":"/tmp"}"#,
            br#"{"type":"session","id":"s1"}"#,
            br#"{"type":"session","id":"s1","cwd":"relative/dir"}"#,
        ] {
            assert_eq!(
                validate_header(bad, &wt, None).unwrap_err(),
                "invalid saved Pi session header"
            );
        }

        // json_truth arrays & objects, raw_string non-string, single_line_plain whitespace, parse_timestamp variants.
        assert!(!json_truth(Some(&json!([]))));
        assert!(json_truth(Some(&json!([1]))));
        assert!(!json_truth(Some(&json!({}))));
        assert!(json_truth(Some(&json!({"k": 1}))));
        assert_eq!(raw_string(None), "");
        assert_eq!(raw_string(Some(&json!(null))), "");
        assert_eq!(raw_string(Some(&json!(123))), "123");
        assert_eq!(single_line_plain("   \n\t  "), "");
        assert_eq!(content_first_line(None), "");
        assert_eq!(content_first_line(Some(&json!("hello\nsecond"))), "hello");
        assert_eq!(content_first_line(Some(&json!(123))), "");
        assert_eq!(parse_timestamp(Some(&json!(""))), None);
        assert_eq!(parse_timestamp(Some(&json!(0))), None);
        assert_eq!(parse_timestamp(Some(&json!(-5))), None);
        assert!(parse_timestamp(Some(&json!(1_700_000_000_500.5))).is_some());
        assert_eq!(parse_timestamp(Some(&json!(0.0))), None);
        assert_eq!(parse_timestamp(Some(&json!(true))), None);
    }

    #[test]
    fn activity_tracker_extra_events_fallback_completion_and_file_mutations() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("act-extra.jsonl");
        fs::write(
            &path,
            "{\"type\":\"session\",\"id\":\"s1\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        let mut tracker = ActivityTracker::new(File::open(&path).unwrap(), path.clone()).unwrap();
        // Poll with negative unix time exercises pre-epoch fallback.
        assert!(tracker.poll(-5).unwrap().is_some());
        tracker.set("pre-epoch", UNIX_EPOCH - Duration::from_secs(5));
        assert_eq!(
            tracker.latest.as_ref().unwrap().at,
            UNIX_EPOCH - Duration::from_secs(5)
        );

        let append = |line: &str| {
            let mut w = fs::OpenOptions::new().append(true).open(&path).unwrap();
            w.write_all(line.as_bytes()).unwrap();
            w.write_all(b"\n").unwrap();
        };

        append(r#"{"type":"thinking_level_change","thinkingLevel":"xhigh"}"#);
        assert_eq!(
            tracker.poll(100).unwrap().unwrap().description,
            "Set thinking level to xhigh."
        );

        append(r#"{"type":"branch_summary","summary":"branched here"}"#);
        assert_eq!(
            tracker.poll(101).unwrap().unwrap().description,
            "Branch summary: branched here"
        );
        append(r#"{"type":"branch_summary","summary":""}"#);
        assert_eq!(
            tracker.poll(102).unwrap().unwrap().description,
            "Summarized branch."
        );

        // custom_message hidden vs empty content fallback.
        append(r#"{"type":"custom_message","display":false,"customType":"x","content":"hide"}"#);
        assert_eq!(
            tracker.poll(103).unwrap().unwrap().description,
            "Summarized branch."
        );
        append(r#"{"type":"custom_message","customType":"myext","content":""}"#);
        assert_eq!(
            tracker.poll(104).unwrap().unwrap().description,
            "Extension myext"
        );

        // message role=custom: hidden, string content, empty fallback.
        append(
            r#"{"type":"message","message":{"role":"custom","display":false,"customType":"e","content":"no"}}"#,
        );
        assert_eq!(
            tracker.poll(105).unwrap().unwrap().description,
            "Extension myext"
        );
        append(
            r#"{"type":"message","message":{"role":"custom","customType":"e","content":"ext line"}}"#,
        );
        assert_eq!(tracker.poll(106).unwrap().unwrap().description, "ext line");
        append(r#"{"type":"message","message":{"role":"custom","customType":"e2","content":[]}}"#);
        assert_eq!(
            tracker.poll(107).unwrap().unwrap().description,
            "Extension e2"
        );

        // assistant errorMessage, stopReason, image-only content, empty toolCall name.
        append(r#"{"type":"message","message":{"role":"assistant","errorMessage":"boom"}}"#);
        assert_eq!(
            tracker.poll(108).unwrap().unwrap().description,
            "Error: boom"
        );
        append(r#"{"type":"message","message":{"role":"assistant","stopReason":"length"}}"#);
        assert_eq!(
            tracker.poll(109).unwrap().unwrap().description,
            "Pi stopped: length"
        );
        append(r#"{"type":"message","message":{"role":"assistant","content":[{"type":"image"}]}}"#);
        assert_eq!(tracker.poll(110).unwrap().unwrap().description, "[image]");

        // complete_tool_call fallback by toolName and then by FIFO index 0.
        append(
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"a","name":"read"},{"type":"toolCall","id":"b","name":"write"},{"type":"toolCall","id":"c","name":""}]}}"#,
        );
        assert_eq!(
            tracker.poll(111).unwrap().unwrap().description,
            "Running read, write, ?..."
        );
        // Unmatched toolCallId, matches by toolName="write".
        append(
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"nope","toolName":"write"}}"#,
        );
        assert_eq!(
            tracker.poll(112).unwrap().unwrap().description,
            "Running read, ?..."
        );
        // Unmatched toolCallId and unmatched toolName -> removes index 0 ("read").
        append(
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"","toolName":"other"}}"#,
        );
        assert_eq!(
            tracker.poll(113).unwrap().unwrap().description,
            "Running ?..."
        );
        // Empty toolName -> "?" and completes final pending call.
        append(
            r#"{"type":"message","message":{"role":"toolResult","toolCallId":"c","toolName":""}}"#,
        );
        assert_eq!(
            tracker.poll(114).unwrap().unwrap().description,
            "Finished ?."
        );

        // bashExecution success with and without command, plus unknown role/type.
        append(
            r#"{"type":"message","message":{"role":"bashExecution","command":"cargo test","exitCode":0}}"#,
        );
        assert_eq!(
            tracker.poll(115).unwrap().unwrap().description,
            "Ran bash: cargo test"
        );
        append(
            r#"{"type":"message","message":{"role":"bashExecution","command":"","exitCode":0}}"#,
        );
        assert_eq!(
            tracker.poll(116).unwrap().unwrap().description,
            "Finished bash."
        );
        append(r#"{"type":"message","message":{"role":"unknownRole"}}"#);
        append(r#"{"type":"unknownEvent"}"#);
        assert_eq!(
            tracker.poll(117).unwrap().unwrap().description,
            "Finished bash."
        );

        // Truncation detection.
        fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        assert_eq!(
            tracker.poll(118).unwrap_err(),
            "saved Pi session was truncated"
        );

        // Replacement detection.
        let moved = tmp.path().join("act-extra.moved");
        fs::rename(&path, &moved).unwrap();
        fs::write(&path, b"new inode\n").unwrap();
        assert_eq!(
            tracker.poll(119).unwrap_err(),
            "saved Pi session was replaced"
        );
    }

    #[test]
    fn follow_wait_backoff_and_tail_session_file_follow_poll() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir(&wt).unwrap();

        // next_follow_wait backoff & cap.
        assert_eq!(
            next_follow_wait(Duration::from_millis(10)),
            FOLLOW_MIN_POLL_INTERVAL
        );
        assert_eq!(
            next_follow_wait(FOLLOW_MIN_POLL_INTERVAL),
            FOLLOW_MIN_POLL_INTERVAL * 2
        );
        assert_eq!(
            next_follow_wait(FOLLOW_MAX_POLL_INTERVAL),
            FOLLOW_MAX_POLL_INTERVAL
        );

        // tail_session_file follow=true with max_polls=Some(1) sleeps once and exits cleanly.
        let idle_path = write_session_file(
            &tmp,
            "idle.jsonl",
            &wt,
            record_line("assistant", "# Hi\n**bold**").as_bytes(),
        );
        let (file, identity) =
            open_validated_tail_session(&idle_path, &wt, Some("exact-session")).unwrap();
        let mut out = Vec::new();
        let mut diag = Vec::new();
        tail_session_file(
            file,
            identity,
            &idle_path,
            &wt,
            Some("exact-session"),
            &mut out,
            &mut diag,
            true,
            true,
            Some(1),
        )
        .unwrap();
        let out_s = String::from_utf8(out).unwrap();
        assert!(out_s.contains("\x1b[1;36m# Hi\x1b[0m"), "{out_s:?}");
        assert!(out_s.contains("\x1b[1m**bold**\x1b[0m"), "{out_s:?}");
        assert!(diag.is_empty());
    }

    #[test]
    fn oversized_session_header_is_rejected_at_cap() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir(&wt).unwrap();

        let make_header_of_len = |total_len: usize| -> String {
            let prefix = format!(
                r#"{{"type":"session","id":"exact-session","cwd":{},"pad":""#,
                serde_json::to_string(&wt.to_string_lossy()).unwrap()
            );
            let suffix = "\"}\n";
            let pad_len = total_len - prefix.len() - suffix.len();
            let line = format!("{prefix}{}{suffix}", "a".repeat(pad_len));
            assert_eq!(line.len(), total_len);
            line
        };

        // Exact MAX_SESSION_HEADER_BYTES (including trailing '\n') is accepted.
        let exact_path = tmp.path().join("exact-header.jsonl");
        let exact_header = make_header_of_len(MAX_SESSION_HEADER_BYTES as usize);
        fs::write(&exact_path, &exact_header).unwrap();
        let (file, identity) =
            open_validated_tail_session(&exact_path, &wt, Some("exact-session")).unwrap();
        let mut out = Vec::new();
        let mut diag = Vec::new();
        tail_session_file(
            file,
            identity,
            &exact_path,
            &wt,
            Some("exact-session"),
            &mut out,
            &mut diag,
            false,
            false,
            None,
        )
        .unwrap();
        assert!(diag.is_empty());

        // MAX_SESSION_HEADER_BYTES + 1 (even with trailing '\n') is rejected by both entry points.
        let over_path = tmp.path().join("over-header.jsonl");
        let over_header = make_header_of_len(MAX_SESSION_HEADER_BYTES as usize + 1);
        fs::write(&over_path, &over_header).unwrap();
        let err = open_validated_tail_session(&over_path, &wt, Some("exact-session")).unwrap_err();
        assert_eq!(
            err,
            "open saved Pi session over-header.jsonl: invalid saved Pi session header"
        );

        let file = File::open(&over_path).unwrap();
        let identity = FileIdentity::from_metadata(&file.metadata().unwrap());
        let mut out = Vec::new();
        let mut diag = Vec::new();
        let err = tail_session_file(
            file,
            identity,
            &over_path,
            &wt,
            Some("exact-session"),
            &mut out,
            &mut diag,
            false,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(err, "invalid saved Pi session header");

        // Unterminated oversized header is also rejected without reading past the cap.
        let no_nl_path = tmp.path().join("over-no-nl.jsonl");
        fs::write(
            &no_nl_path,
            "x".repeat(MAX_SESSION_HEADER_BYTES as usize + 4096),
        )
        .unwrap();
        let err = open_validated_tail_session(&no_nl_path, &wt, Some("exact-session")).unwrap_err();
        assert_eq!(
            err,
            "open saved Pi session over-no-nl.jsonl: invalid saved Pi session header"
        );
    }

    #[test]
    fn oversized_session_body_lines_are_skipped_in_tail_and_activity_tracker() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("wt");
        fs::create_dir(&wt).unwrap();

        let huge_record = record_line("assistant", &"z".repeat(MAX_SESSION_LINE_BYTES + 1024));
        assert!(huge_record.len() > MAX_SESSION_LINE_BYTES);
        let after_record = record_line("assistant", "AFTER_HUGE");
        let bad_record = "not json\n";
        let body = format!("{huge_record}{after_record}{bad_record}");
        let path = write_session_file(&tmp, "huge-body.jsonl", &wt, body.as_bytes());

        // tail_session_file skips the oversized line with a diagnostic, keeps line numbering,
        // and continues rendering subsequent records.
        let (file, identity) =
            open_validated_tail_session(&path, &wt, Some("exact-session")).unwrap();
        let mut out = Vec::new();
        let mut diag = Vec::new();
        tail_session_file(
            file,
            identity,
            &path,
            &wt,
            Some("exact-session"),
            &mut out,
            &mut diag,
            false,
            false,
            None,
        )
        .unwrap();
        let out_s = String::from_utf8(out).unwrap();
        let diag_s = String::from_utf8(diag).unwrap();
        assert!(out_s.contains("AFTER_HUGE"), "out={out_s:?}");
        assert!(!out_s.contains("zzzzzz"), "out={out_s:?}");
        assert_eq!(
            diag_s,
            "tasks tail: skipping oversized session record at line 2\n\
             tasks tail: skipping malformed session record at line 4\n"
        );

        // ActivityTracker skips an oversized line split across multiple polls and still
        // tracks subsequent valid records.
        let tracker_path = tmp.path().join("huge-tracker.jsonl");
        fs::write(
            &tracker_path,
            format!(
                "{{\"type\":\"session\",\"id\":\"s1\",\"cwd\":{}}}\n",
                serde_json::to_string(&wt.to_string_lossy()).unwrap()
            ),
        )
        .unwrap();
        let mut tracker =
            ActivityTracker::new(File::open(&tracker_path).unwrap(), tracker_path.clone()).unwrap();
        assert_eq!(
            tracker.poll(100).unwrap().unwrap().description,
            "Starting session..."
        );

        // Append first chunk of oversized record (already > MAX_SESSION_LINE_BYTES, no '\n' yet).
        let split_at = MAX_SESSION_LINE_BYTES + 512;
        {
            let mut w = fs::OpenOptions::new()
                .append(true)
                .open(&tracker_path)
                .unwrap();
            w.write_all(&huge_record.as_bytes()[..split_at]).unwrap();
        }
        assert_eq!(
            tracker.poll(101).unwrap().unwrap().description,
            "Starting session..."
        );

        // Complete the oversized line and append a valid thinking_level_change record.
        {
            let mut w = fs::OpenOptions::new()
                .append(true)
                .open(&tracker_path)
                .unwrap();
            w.write_all(&huge_record.as_bytes()[split_at..]).unwrap();
            w.write_all(br#"{"type":"thinking_level_change","thinkingLevel":"high"}"#)
                .unwrap();
            w.write_all(b"\n").unwrap();
        }
        assert_eq!(
            tracker.poll(102).unwrap().unwrap().description,
            "Set thinking level to high."
        );
    }
}
