use serde::Serialize;

pub const BRANCH: &str = "refs/heads/tasks";
pub const ARCHIVE_DIR: &str = "archive";
pub const ARCHIVE_BUCKET_SIZE: usize = 1000;
pub const ARTIFACT_STORAGE: &str = "storage";
pub const DEFAULT_TARGET_BRANCH: &str = "main";
pub const FILENAME_SLASH: char = '\u{2215}'; // DIVISION SLASH (∕)

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoConfig {
    pub prefix: String,
    pub default_target_branch: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Activity {
    pub worktree: String,
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub session: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Task {
    pub number: usize,
    pub title: String,
    pub status: String,
    pub path: String,
    pub archived: bool,
    #[serde(skip)]
    pub content: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub activity: Vec<Activity>,
}

impl Task {
    pub fn id(&self) -> String {
        let base = self.path.rsplit('/').next().unwrap_or(&self.path);
        base.split_once(' ')
            .map(|(id, _)| id)
            .unwrap_or(base)
            .to_owned()
    }

    pub fn prefix(&self) -> String {
        let id = self.id();
        id.rsplit_once('-').map(|(p, _)| p.to_owned()).unwrap_or(id)
    }

    pub fn artifact_directory(&self) -> String {
        format!("{ARTIFACT_STORAGE}/{}", self.id())
    }
}

pub fn format_id(prefix: &str, number: usize) -> String {
    format!("{prefix}-{number}")
}

pub fn valid_prefix(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    !bytes.is_empty()
        && bytes[0].is_ascii_uppercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Parse `123` or `PREFIX-123` (case-insensitive prefix, returned uppercase).
pub fn parse_number(value: &str) -> Result<(Option<String>, usize), String> {
    let err = || "expected a positive ticket number (for example, 1 or PREFIX-1)".to_string();
    let (prefix, digits) = if let Some((p, d)) = value.split_once('-') {
        let pb = p.as_bytes();
        if pb.is_empty()
            || !pb[0].is_ascii_alphabetic()
            || !pb.iter().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(err());
        }
        (Some(p.to_ascii_uppercase()), d)
    } else {
        (None, value)
    };
    let db = digits.as_bytes();
    if db.is_empty() || db[0] == b'0' || !db.iter().all(|b| b.is_ascii_digit()) {
        return Err(err());
    }
    let n: usize = digits
        .parse()
        .map_err(|_| "ticket number exceeds supported integer range".to_string())?;
    Ok((prefix, n))
}

pub fn valid_title(title: &str) -> bool {
    if title.is_empty() || title.trim() != title {
        return false;
    }
    !title
        .chars()
        .any(|c| c.is_control() || c == '\\' || c == FILENAME_SLASH)
}

pub fn encode_filename_title(title: &str) -> String {
    title.replace('/', &FILENAME_SLASH.to_string())
}

pub fn decode_filename_title(segment: &str) -> String {
    segment.replace(FILENAME_SLASH, "/")
}

pub fn task_filename(id: &str, title: &str) -> String {
    format!("{id} {}.md", encode_filename_title(title))
}

pub fn archive_bucket(number: usize) -> String {
    format!("{ARCHIVE_DIR}/{}", number - (number % ARCHIVE_BUCKET_SIZE))
}

pub fn valid_archive_bucket(dir: &str) -> bool {
    let Some(rest) = dir.strip_prefix("archive/") else {
        return false;
    };
    let Ok(n) = rest.parse::<usize>() else {
        return false;
    };
    dir == archive_bucket(n)
}

pub fn in_ticket_location(rel_path: &str, number: usize) -> bool {
    match rel_path.rsplit_once('/') {
        None => true,
        Some((dir, _)) => dir == archive_bucket(number),
    }
}

pub fn canonical_status(status: &str) -> Option<&'static str> {
    match status {
        "open" => Some("open"),
        "active" => Some("active"),
        "blocked" => Some("blocked"),
        "done" => Some("done"),
        "merged" => Some("merged"),
        "closed" => Some("closed"),
        _ => None,
    }
}

pub fn valid_status(status: &str) -> bool {
    canonical_status(status).is_some()
}

pub fn valid_branch_name(name: &str) -> bool {
    if name.is_empty()
        || name == "@"
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.ends_with(".lock")
        || name.contains("..")
        || name.contains("//")
        || name.contains("@{")
        || name.starts_with('-')
    {
        return false;
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\'))
    {
        return false;
    }
    for comp in name.split('/') {
        if comp.is_empty() || comp.starts_with('.') || comp.ends_with(".lock") {
            return false;
        }
    }
    true
}

pub fn valid_topic(name: &str) -> bool {
    if name.starts_with("refs/") || format!("refs/heads/{name}").eq_ignore_ascii_case(BRANCH) {
        return false;
    }
    valid_branch_name(name)
}

pub fn valid_artifact_name(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.eq_ignore_ascii_case(".git")
        || name.eq_ignore_ascii_case(".gitattributes")
    {
        return false;
    }
    !name
        .chars()
        .any(|c| c == '/' || c == '\\' || c.is_control())
}

/// Parse `<PREFIX>-<NUM> <Title>.md` basename into `(prefix, number, decoded_title)`.
pub fn parse_ticket_base(base: &str) -> Option<(String, usize, String)> {
    let stem = base.strip_suffix(".md")?;
    let (id, raw_title) = stem.split_once(' ')?;
    let (prefix_opt, number) = parse_number(id).ok()?;
    let prefix = prefix_opt?;
    if !valid_prefix(&prefix) {
        return None;
    }
    // Original ID must be uppercase prefix + "-" + digits
    if id != format!("{prefix}-{number}") {
        return None;
    }
    if raw_title.is_empty()
        || raw_title.trim() != raw_title
        || raw_title
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\')
    {
        return None;
    }
    Some((prefix, number, decode_filename_title(raw_title)))
}

pub fn parse_repo_config(data: &[u8]) -> Result<RepoConfig, String> {
    let text = std::str::from_utf8(data)
        .map_err(|_| "invalid .tasks.yml: file must be UTF-8".to_string())?;
    let mut prefix: Option<String> = None;
    let mut default_target = DEFAULT_TARGET_BRANCH.to_string();
    let mut seen_target = false;

    for (idx, raw_line) in text.split('\n').enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.chars().any(|c| c != '\t' && c.is_control()) {
            return Err(format!(
                "invalid .tasks.yml at line {line_no}: control character"
            ));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (k, v) = trimmed
            .split_once(':')
            .ok_or_else(|| format!("invalid .tasks.yml at line {line_no}: expected key: value"))?;
        let key = unquote_simple(k.trim());
        let val_part = strip_inline_comment(v.trim());
        let val = unquote_simple(val_part.trim());
        match key.as_str() {
            "prefix" => {
                if prefix.is_some() {
                    return Err(format!(
                        "invalid .tasks.yml at line {line_no}: duplicate key prefix"
                    ));
                }
                if !valid_prefix(&val) {
                    return Err(format!(
                        "invalid .tasks.yml at line {line_no}: invalid prefix {val:?}"
                    ));
                }
                prefix = Some(val);
            }
            "default_target_branch" => {
                if seen_target {
                    return Err(format!(
                        "invalid .tasks.yml at line {line_no}: duplicate key default_target_branch"
                    ));
                }
                if !valid_topic(&val) || val.to_ascii_lowercase().starts_with("task/") {
                    return Err(format!(
                        "invalid .tasks.yml at line {line_no}: invalid default_target_branch {val:?}"
                    ));
                }
                default_target = val;
                seen_target = true;
            }
            _ => {
                return Err(format!(
                    "invalid .tasks.yml at line {line_no}: unknown key {key:?}"
                ));
            }
        }
    }
    let prefix =
        prefix.ok_or_else(|| "invalid .tasks.yml: missing required 'prefix' key".to_string())?;
    Ok(RepoConfig {
        prefix,
        default_target_branch: default_target,
    })
}

pub fn format_repo_config(cfg: &RepoConfig) -> String {
    if cfg.default_target_branch == DEFAULT_TARGET_BRANCH || cfg.default_target_branch.is_empty() {
        format!("prefix: {}\n", cfg.prefix)
    } else {
        format!(
            "prefix: {}\ndefault_target_branch: {}\n",
            cfg.prefix, cfg.default_target_branch
        )
    }
}

fn strip_inline_comment(s: &str) -> &str {
    if s.starts_with('"') || s.starts_with('\'') {
        return s;
    }
    let b = s.as_bytes();
    for i in 1..b.len() {
        if b[i] == b'#' && matches!(b[i - 1], b' ' | b'\t') {
            return &s[..i];
        }
    }
    s
}

fn unquote_simple(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s[1..s.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s[1..s.len() - 1].replace("''", "'")
    } else {
        s.to_owned()
    }
}

pub fn has_merge_conflict(content: &str) -> bool {
    content.lines().any(|line| {
        let l = line.strip_suffix('\r').unwrap_or(line);
        l.starts_with("<<<<<<<") || l.starts_with("=======") || l.starts_with(">>>>>>>")
    })
}

pub fn task_header(content: &str) -> (&str, &str) {
    if let Some(i) = content.find("\n## ") {
        (&content[..i], &content[i..])
    } else {
        (content, "")
    }
}

pub fn parse_status(content: &str) -> Result<String, String> {
    if has_merge_conflict(content) {
        return Err("unresolved merge conflict markers; resolve the task record first".to_string());
    }
    let (header, _) = task_header(content);
    let mut found: Option<&'static str> = None;
    for raw in header.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(val) = line.strip_prefix("Status: ") {
            if found.is_some() {
                return Err(
                    "expected exactly one Status: open, active, blocked, done, merged, or closed line"
                        .to_string(),
                );
            }
            found = Some(canonical_status(val).ok_or_else(|| {
                "expected exactly one Status: open, active, blocked, done, merged, or closed line"
                    .to_string()
            })?);
        }
    }
    found.map(ToOwned::to_owned).ok_or_else(|| {
        "expected exactly one Status: open, active, blocked, done, merged, or closed line"
            .to_string()
    })
}

pub fn parse_topic(content: &str) -> Result<Option<String>, String> {
    if has_merge_conflict(content) {
        return Err("unresolved merge conflict markers; resolve the task record first".to_string());
    }
    let (header, _) = task_header(content);
    parse_topic_header(header)
}

pub fn parse_topic_header(header: &str) -> Result<Option<String>, String> {
    let mut found: Option<String> = None;
    for raw in header.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(val) = line.strip_prefix("Topic:") {
            let Some(name) = val.strip_prefix(' ') else {
                return Err(
                    "expected at most one Topic: BRANCH line naming a local implementation branch"
                        .to_string(),
                );
            };
            if found.is_some() || !valid_topic(name) {
                return Err(
                    "expected at most one Topic: BRANCH line naming a local implementation branch"
                        .to_string(),
                );
            }
            found = Some(name.to_owned());
        }
    }
    Ok(found)
}

pub fn parse_title_header(content: &str, id: &str) -> Result<String, String> {
    if has_merge_conflict(content) {
        return Err("unresolved merge conflict markers; resolve the task record first".to_string());
    }
    let (header, _) = task_header(content);
    let mut found: Option<String> = None;
    for raw in header.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let Some(rest) = line.strip_prefix("# ") else {
            continue;
        };
        if found.is_some() {
            return Err(format!("expected exactly one '# {id}: <title>' heading"));
        }
        let Some(after_id) = rest.strip_prefix(id) else {
            return Err(format!("expected '# {id}: <title>' heading"));
        };
        let Some(title) = after_id.strip_prefix(": ") else {
            return Err(format!("expected '# {id}: <title>' heading"));
        };
        if !valid_title(title) {
            return Err(format!("invalid task title in '# {id}: <title>' heading"));
        }
        found = Some(title.to_owned());
    }
    found.ok_or_else(|| format!("missing '# {id}: <title>' heading"))
}

pub fn parse_task_record(content: &str, id: &str, base: &str) -> Result<(String, String), String> {
    let title = parse_title_header(content, id)?;
    let expected = task_filename(id, &title);
    if base != expected {
        return Err(format!(
            "heading title {title:?} does not match filename {base:?} (expected {expected:?})"
        ));
    }
    let status = parse_status(content)?;
    let _ = parse_topic(content)?;
    Ok((title, status))
}

pub fn with_status(content: &str, new_status: &str) -> Result<String, String> {
    if !valid_status(new_status) {
        return Err("invalid target status".to_string());
    }
    let _ = parse_status(content)?;
    let (header, body) = task_header(content);
    let mut lines: Vec<String> = header.split('\n').map(ToOwned::to_owned).collect();
    for line in &mut lines {
        let has_cr = line.ends_with('\r');
        let stripped = line.strip_suffix('\r').unwrap_or(line);
        if stripped.starts_with("Status: ") {
            *line = if has_cr {
                format!("Status: {new_status}\r")
            } else {
                format!("Status: {new_status}")
            };
            break;
        }
    }
    Ok(format!("{}{body}", lines.join("\n")))
}

pub fn with_title(content: &str, id: &str, new_title: &str) -> Result<String, String> {
    if !valid_title(new_title) {
        return Err(
            "title must be nonempty, single-line text without backslashes or U+2215 (∕)"
                .to_string(),
        );
    }
    let _ = parse_status(content)?;
    let _ = parse_topic(content)?;
    let (header, rest) = task_header(content);
    let heading = format!("# {id}: {new_title}");
    let mut lines: Vec<String> = header.split('\n').map(ToOwned::to_owned).collect();
    for line in &mut lines {
        let has_cr = line.ends_with('\r');
        let stripped = line.strip_suffix('\r').unwrap_or(line);
        if stripped.starts_with("# ") {
            if stripped == heading {
                return Ok(content.to_owned());
            }
            *line = if has_cr {
                format!("{heading}\r")
            } else {
                heading
            };
            return Ok(format!("{}{rest}", lines.join("\n")));
        }
    }
    let eol = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    Ok(format!(
        "{heading}{eol}{eol}{}",
        content.trim_start_matches(['\r', '\n'])
    ))
}

pub fn with_description(content: &str, body: &str) -> Result<String, String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Err("task text must not be empty".to_string());
    }
    let _ = parse_status(content)?;
    let _ = parse_topic(content)?;

    let eol = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let normalized = trimmed.replace("\r\n", "\n");
    let formatted = if eol == "\r\n" {
        normalized.replace('\n', "\r\n")
    } else {
        normalized.clone()
    };

    let mut desc_start: Option<usize> = None;
    let mut desc_end: usize = 0;
    let mut next_section_start: usize = content.len();
    let mut in_fence: Option<(char, usize)> = None;

    let mut offset = 0;
    while offset < content.len() {
        let nl = content[offset..].find('\n');
        let (line_end, next_offset) = match nl {
            Some(rel) => (offset + rel, offset + rel + 1),
            None => (content.len(), content.len()),
        };
        let raw_line = &content[offset..line_end];
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed_lead = line.trim_start_matches(' ');
        let stepped_fence = if let Some((fc, flen)) = in_fence {
            let count = trimmed_lead.chars().take_while(|&c| c == fc).count();
            if count >= flen && trimmed_lead[count..].trim().is_empty() {
                in_fence = None;
            }
            true
        } else if trimmed_lead.starts_with("```") || trimmed_lead.starts_with("~~~") {
            let fc = trimmed_lead.chars().next().unwrap();
            let count = trimmed_lead.chars().take_while(|&c| c == fc).count();
            in_fence = Some((fc, count));
            true
        } else {
            false
        };

        if !stepped_fence {
            if desc_start.is_none() {
                if line.trim_end_matches([' ', '\t']) == "## Description" {
                    desc_start = Some(offset);
                    desc_end = next_offset;
                }
            } else if line.starts_with("## ") {
                next_section_start = offset;
                break;
            }
        }
        offset = next_offset;
    }

    let updated = if let Some(ds) = desc_start {
        let existing = &content[desc_end..next_section_start];
        if existing.replace("\r\n", "\n").trim() == normalized {
            return Ok(content.to_owned());
        }
        if next_section_start < content.len() {
            format!(
                "{}## Description{eol}{eol}{formatted}{eol}{eol}{}",
                &content[..ds],
                &content[next_section_start..]
            )
        } else {
            format!("{}## Description{eol}{eol}{formatted}{eol}", &content[..ds])
        }
    } else {
        let (header, rest) = task_header(content);
        if rest.is_empty() {
            format!(
                "{}{eol}{eol}## Description{eol}{eol}{formatted}{eol}",
                content.trim_end_matches(['\r', '\n'])
            )
        } else {
            format!(
                "{}{eol}{eol}## Description{eol}{eol}{formatted}{eol}{eol}{}",
                header.trim_end_matches(['\r', '\n']),
                rest.trim_start_matches(['\r', '\n'])
            )
        }
    };
    let _ = parse_status(&updated)?;
    let _ = parse_topic(&updated)?;
    Ok(updated)
}

pub fn format_new_task(
    id: &str,
    title: &str,
    topic: Option<&str>,
    default_target: &str,
    description: &str,
) -> String {
    let topic_line = match topic {
        Some(t) if !t.is_empty() && t != default_target => format!("\nTopic: {t}"),
        _ => String::new(),
    };
    let desc = if description.trim().is_empty() {
        "None provided."
    } else {
        description.trim()
    };
    format!("# {id}: {title}\n\nStatus: open{topic_line}\n\n## Description\n\n{desc}\n")
}

pub fn append_note(content: &str, heading: &str, note: &str, rfc3339_utc: &str) -> String {
    let trimmed = note.trim();
    if trimmed.is_empty() {
        return content.to_owned();
    }
    format!(
        "{}\n\n## {heading} ({rfc3339_utc})\n\n{trimmed}\n",
        content.trim()
    )
}
