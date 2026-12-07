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

fn safe_text(s: &str) -> String {
    let cleaned = if s.as_bytes().contains(&0x1b) || s.contains('\u{9b}') {
        terminal::plain(s)
    } else {
        s.to_owned()
    };
    cleaned
        .chars()
        .filter(|&c| {
            c == '\n' || c == '\t' || ((c as u32) >= 32 && ((c as u32) < 127 || (c as u32) > 159))
        })
        .collect()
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
    let clean = if raw.as_bytes().contains(&0x1b) || raw.contains('\u{9b}') {
        terminal::plain(raw)
    } else {
        raw.to_owned()
    };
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

pub fn render_entry(val: &Value, color: bool) -> Option<String> {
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
    let (file, meta) = open_regular_file(path, true).map_err(|e| {
        format!(
            "open saved Pi session {}: {e}",
            path.file_name().and_then(|n| n.to_str()).unwrap_or("")
        )
    })?;
    let identity = FileIdentity::from_metadata(&meta);
    let mut reader = BufReader::with_capacity(64 * 1024, file);

    let mut header_line = String::new();
    let n = reader
        .read_line(&mut header_line)
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("invalid saved Pi session header".to_string());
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
        let msg = format!("[showing recent session activity; skipped {skip} lines]");
        let _ = writeln!(out, "{}\n", paint_safe(&msg, "2", color));
    }
    for line in &lines[skip..] {
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            if let Some(rendered) = render_entry(&val, color) {
                let _ = writeln!(out, "{rendered}\n");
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
                        let _ = writeln!(out, "{rendered}\n");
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
            Some("[result bash: ok]\nok")
        );
        assert_eq!(
            render_entry(&tool_result, true).as_deref(),
            Some("\x1b[32m[result bash: ok]\x1b[0m\nok")
        );

        // 2. Unknown role is ignored (matching Go `tail.renderer.body`)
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
