use serde::Serialize;

pub const BRANCH: &str = "refs/heads/tasks";
pub const ARCHIVE_DIR: &str = "archive";
pub const ARCHIVE_BUCKET_SIZE: usize = 1000;
pub const ARTIFACT_STORAGE: &str = "storage";
pub const DEFAULT_TARGET_BRANCH: &str = "main";
pub const DEFAULT_TASK_BRANCH_PREFIX: &str = "task/";
pub const FILENAME_SLASH: char = '\u{2215}'; // DIVISION SLASH (∕)
pub const CONFIG_SETUP: &str = "commit a root .tasks.yml to refs/heads/tasks with 'prefix: YOURPREFIX' (uppercase ASCII letters, optionally followed by digits or more letters) and optional 'default_target_branch: BRANCH' and 'task_branch_prefix: PREFIX'";
pub const LOCAL_HISTORY_SETUP: &str = concat!(
    "local refs/heads/tasks is missing; task initialization never probes or fetches remotes and never creates independent history automatically.\n",
    "For existing shared history, use your normal Git/OpenSSH configuration from this repository (replace REMOTE with your chosen remote):\n\n",
    "    git fetch REMOTE refs/heads/tasks:refs/heads/tasks\n\n",
    "Then run `tasks init`. Do not create independent history when shared tasks already exist.\n",
    "Only for an intentionally new independent task history, explicitly create an empty orphan commit without changing your checkout or index:\n\n",
    "    tree=$(git hash-object -w -t tree --stdin </dev/null) &&\n",
    "    commit=$(git commit-tree \"$tree\" -m \"chore: initialize task store\") &&\n",
    "    git update-ref refs/heads/tasks \"$commit\" \"\"\n\n",
    "Then run `tasks init`. The empty expected old value prevents replacing an existing local branch."
);
pub const INVALID_TITLE_ERR: &str =
    "title must be nonempty, single-line text without backslashes or U+2215 (∕)";
const MERGE_CONFLICT_ERR: &str =
    "unresolved merge conflict markers; resolve the task record before editing it";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoConfig {
    pub prefix: String,
    pub default_target_branch: String,
    pub task_branch_prefix: String,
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
    let n: isize = digits
        .parse()
        .map_err(|_| "ticket number exceeds supported integer range".to_string())?;
    Ok((prefix, n as usize))
}

pub fn parse_decimal_number(digits: &str) -> Result<usize, String> {
    let n: isize = digits
        .parse()
        .map_err(|_| "ticket number exceeds supported integer range".to_string())?;
    if n <= 0 {
        return Err("expected a positive ticket number (for example, 1 or PREFIX-1)".to_string());
    }
    Ok(n as usize)
}

pub fn valid_title(title: &str) -> bool {
    if title.is_empty() || title.trim() != title {
        return false;
    }
    !title
        .chars()
        .any(|c| c.is_control() || c == '\\' || c == FILENAME_SLASH)
}

pub fn valid_filename_title(title: &str) -> bool {
    if title.is_empty() || title.trim() != title {
        return false;
    }
    !title
        .chars()
        .any(|c| c.is_control() || c == '/' || c == '\\')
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
        || name == "HEAD"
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

/// Parse `<PREFIX>-<DIGITS> <RAW_TITLE>.md` matching Go `parseTicketBaseRaw`,
/// without checking integer overflow or `valid_filename_title` yet so callers
/// (`build_scan_skeleton`, `finish_read`) can emit exact Go diagnostics.
pub fn parse_ticket_base_raw(base: &str) -> Option<(&str, &str, &str)> {
    let stem = base.strip_suffix(".md")?;
    let space = stem.find(' ')?;
    if space == 0 {
        return None;
    }
    let id = &stem[..space];
    let raw_title = &stem[space + 1..];
    if raw_title.is_empty() || raw_title.contains('\n') {
        return None;
    }
    let dash = id.find('-')?;
    if dash == 0 || dash + 1 == id.len() {
        return None;
    }
    let prefix = &id[..dash];
    if !valid_prefix(prefix) {
        return None;
    }
    let digits = &id[dash + 1..];
    let db = digits.as_bytes();
    if db.is_empty() || !(b'1'..=b'9').contains(&db[0]) || !db[1..].iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some((prefix, digits, raw_title))
}

/// Parse `<PREFIX>-<NUM> <Title>.md` basename into `(prefix, number, decoded_title)`.
pub fn parse_ticket_base(base: &str) -> Option<(String, usize, String)> {
    let (prefix, digits, raw_title) = parse_ticket_base_raw(base)?;
    let number = parse_decimal_number(digits).ok()?;
    Some((prefix.to_owned(), number, decode_filename_title(raw_title)))
}

/// Validate and normalize a configured `task_branch_prefix` value.
///
/// Appends `/` unless the value already ends with `/` or `-`, preserves case,
/// and rejects empty strings, `refs/` prefixes (case-insensitively), values
/// whose first `/`-delimited component is `tasks` (case-insensitively), and any
/// value that cannot form a valid Git branch name when concatenated with
/// `<prefix>-<number>`.
pub fn normalize_task_branch_prefix(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err(format!("invalid task_branch_prefix {raw:?}"));
    }
    let normalized = if raw.ends_with('/') || raw.ends_with('-') {
        raw.to_owned()
    } else {
        format!("{raw}/")
    };
    if normalized
        .as_bytes()
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"refs/"))
    {
        return Err(format!("invalid task_branch_prefix {raw:?}"));
    }
    if normalized
        .split('/')
        .next()
        .is_some_and(|first| first.eq_ignore_ascii_case("tasks"))
    {
        return Err(format!("invalid task_branch_prefix {raw:?}"));
    }
    if !valid_branch_name(&format!("{normalized}a-1")) {
        return Err(format!("invalid task_branch_prefix {raw:?}"));
    }
    Ok(normalized)
}

pub fn parse_repo_config(data: &[u8]) -> Result<RepoConfig, String> {
    let text = std::str::from_utf8(data)
        .map_err(|_| format!("invalid .tasks.yml: file must be UTF-8; {CONFIG_SETUP}"))?;
    let mut prefix: Option<String> = None;
    let mut default_target = DEFAULT_TARGET_BRANCH.to_string();
    let mut target_line_no: Option<usize> = None;
    let mut task_branch_prefix = DEFAULT_TASK_BRANCH_PREFIX.to_string();
    let mut prefix_line_no: Option<usize> = None;

    for (idx, raw_line) in text.split('\n').enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        for ch in line.chars() {
            if ch != '\t' && ch.is_control() {
                return Err(format!(
                    "invalid .tasks.yml at line {line_no}: unsupported control character 0x{:02x}; {CONFIG_SETUP}",
                    ch as u32
                ));
            }
        }
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (key, val) = parse_config_line(line).map_err(|err| {
            format!("invalid .tasks.yml at line {line_no}: {err}; {CONFIG_SETUP}")
        })?;
        for ch in key.chars() {
            if ch.is_control() {
                return Err(format!(
                    "invalid .tasks.yml at line {line_no}: unsupported control character 0x{:02x}; {CONFIG_SETUP}",
                    ch as u32
                ));
            }
        }
        for ch in val.chars() {
            if ch.is_control() {
                return Err(format!(
                    "invalid .tasks.yml at line {line_no}: unsupported control character 0x{:02x}; {CONFIG_SETUP}",
                    ch as u32
                ));
            }
        }
        match key.as_str() {
            "prefix" => {
                if prefix.is_some() {
                    return Err(format!(
                        "invalid .tasks.yml at line {line_no}: duplicate key {key:?}; {CONFIG_SETUP}"
                    ));
                }
                if !valid_prefix(&val) {
                    return Err(format!(
                        "invalid .tasks.yml at line {line_no}: invalid prefix {val:?}; {CONFIG_SETUP}"
                    ));
                }
                prefix = Some(val);
            }
            "default_target_branch" => {
                if target_line_no.is_some() {
                    return Err(format!(
                        "invalid .tasks.yml at line {line_no}: duplicate key {key:?}; {CONFIG_SETUP}"
                    ));
                }
                if !valid_topic(&val) {
                    return Err(format!(
                        "invalid .tasks.yml at line {line_no}: invalid default_target_branch {val:?}; {CONFIG_SETUP}"
                    ));
                }
                default_target = val;
                target_line_no = Some(line_no);
            }
            "task_branch_prefix" => {
                if prefix_line_no.is_some() {
                    return Err(format!(
                        "invalid .tasks.yml at line {line_no}: duplicate key {key:?}; {CONFIG_SETUP}"
                    ));
                }
                task_branch_prefix = normalize_task_branch_prefix(&val).map_err(|_| {
                    format!(
                        "invalid .tasks.yml at line {line_no}: invalid task_branch_prefix {val:?}; {CONFIG_SETUP}"
                    )
                })?;
                prefix_line_no = Some(line_no);
            }
            _ => {
                return Err(format!(
                    "invalid .tasks.yml at line {line_no}: unknown key {key:?}; {CONFIG_SETUP}"
                ));
            }
        }
    }
    let prefix = prefix.ok_or_else(|| format!("missing prefix in .tasks.yml; {CONFIG_SETUP}"))?;
    if let Err(reason) =
        super::validate_destination_name(&default_target, &prefix, &task_branch_prefix)
    {
        if let Some(line_no) = target_line_no {
            return Err(format!(
                "invalid .tasks.yml at line {line_no}: invalid default_target_branch {default_target:?}: {reason}; {CONFIG_SETUP}"
            ));
        }
        let line_no = prefix_line_no.unwrap_or(1);
        return Err(format!(
            "invalid .tasks.yml at line {line_no}: invalid task_branch_prefix {task_branch_prefix:?}: conflicts with default_target_branch {default_target:?} ({reason}); {CONFIG_SETUP}"
        ));
    }
    Ok(RepoConfig {
        prefix,
        default_target_branch: default_target,
        task_branch_prefix,
    })
}

pub fn format_repo_config(cfg: &RepoConfig) -> String {
    let mut out = format!("prefix: {}\n", cfg.prefix);
    if !cfg.default_target_branch.is_empty() && cfg.default_target_branch != DEFAULT_TARGET_BRANCH {
        out.push_str(&format!(
            "default_target_branch: {}\n",
            format_yaml_scalar(&cfg.default_target_branch)
        ));
    }
    if !cfg.task_branch_prefix.is_empty() && cfg.task_branch_prefix != DEFAULT_TASK_BRANCH_PREFIX {
        out.push_str(&format!(
            "task_branch_prefix: {}\n",
            format_yaml_scalar(&cfg.task_branch_prefix)
        ));
    }
    out
}

fn format_yaml_scalar(s: &str) -> String {
    if !needs_yaml_quoting(s) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\0' => out.push_str("\\0"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\x0b' => out.push_str("\\v"),
            '\x0c' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\x1b' => out.push_str("\\e"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn needs_yaml_quoting(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    let bytes = s.as_bytes();
    if matches!(bytes[0], b' ' | b'\t') || matches!(bytes[bytes.len() - 1], b' ' | b'\t') {
        return true;
    }
    if matches!(
        bytes[0],
        b'#' | b'\''
            | b'"'
            | b'['
            | b'{'
            | b'|'
            | b'>'
            | b'&'
            | b'*'
            | b'!'
            | b'%'
            | b'@'
            | b'`'
            | b','
            | b']'
            | b'}'
            | b'?'
            | b':'
    ) {
        return true;
    }
    for prefix in ["-", "---", "..."] {
        if s == prefix
            || s.starts_with(&format!("{prefix} "))
            || s.starts_with(&format!("{prefix}\t"))
        {
            return true;
        }
    }
    for (i, ch) in s.char_indices() {
        if ch.is_control() {
            return true;
        }
        if ch == '#' && i > 0 && matches!(bytes[i - 1], b' ' | b'\t') {
            return true;
        }
        if ch == ':' && (i + 1 == bytes.len() || matches!(bytes[i + 1], b' ' | b'\t')) {
            return true;
        }
    }
    false
}

fn parse_config_line(line: &str) -> Result<(String, String), String> {
    let bytes = line.as_bytes();
    if bytes[0] == b' ' || bytes[0] == b'\t' {
        return Err("unexpected indentation".to_string());
    }
    let (key, rest) = match bytes[0] {
        b'\'' => parse_config_single_quoted(line)?,
        b'"' => parse_config_double_quoted(line)?,
        _ => {
            let Some(colon) = line.find(':') else {
                return Err("expected 'key: value'".to_string());
            };
            if colon == 0 {
                return Err("expected 'key: value'".to_string());
            }
            let (k, r) = line.split_at(colon);
            if k.contains([' ', '\t']) {
                return Err("invalid unquoted key".to_string());
            }
            (k.to_owned(), r)
        }
    };
    let Some(rest) = rest.strip_prefix(':') else {
        return Err("expected ':' after key".to_string());
    };
    if rest.is_empty() || !matches!(rest.as_bytes()[0], b' ' | b'\t') {
        return Err("expected whitespace after ':'".to_string());
    }
    let val_part = rest.trim_start_matches([' ', '\t']);
    if val_part.is_empty() || val_part.starts_with('#') {
        return Err("missing value".to_string());
    }
    let value = parse_config_value(val_part)?;
    Ok((key, value))
}

fn parse_config_value(s: &str) -> Result<String, String> {
    match s.as_bytes()[0] {
        b'\'' => {
            let (val, tail) = parse_config_single_quoted(s)?;
            check_config_trailing_comment(tail)?;
            Ok(val)
        }
        b'"' => {
            let (val, tail) = parse_config_double_quoted(s)?;
            check_config_trailing_comment(tail)?;
            Ok(val)
        }
        b'[' | b'{' | b'|' | b'>' | b'&' | b'*' | b'!' | b'%' | b'@' | b'`' | b',' | b']'
        | b'}' | b'?' | b':' => Err("unsupported YAML value syntax".to_string()),
        _ => {
            let bytes = s.as_bytes();
            let mut end = bytes.len();
            for i in 1..bytes.len() {
                if bytes[i] == b'#' && matches!(bytes[i - 1], b' ' | b'\t') {
                    end = i;
                    break;
                }
            }
            let val = s[..end].trim_end_matches([' ', '\t']);
            if val.is_empty() {
                return Err("missing value".to_string());
            }
            let vbytes = val.as_bytes();
            for i in 0..vbytes.len() {
                if vbytes[i] == b':'
                    && (i + 1 == vbytes.len() || matches!(vbytes[i + 1], b' ' | b'\t'))
                {
                    return Err("unexpected ':' in unquoted value".to_string());
                }
            }
            Ok(val.to_owned())
        }
    }
}

fn check_config_trailing_comment(tail: &str) -> Result<(), String> {
    if tail.is_empty() {
        return Ok(());
    }
    let trimmed = tail.trim_start_matches([' ', '\t']);
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.len() < tail.len() && trimmed.starts_with('#') {
        return Ok(());
    }
    Err("unexpected trailing characters after quoted scalar".to_string())
}

fn parse_config_single_quoted(s: &str) -> Result<(String, &str), String> {
    let body = &s[1..];
    let mut out = String::new();
    let mut chars = body.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\'' {
            if matches!(chars.peek(), Some(&(_, '\''))) {
                chars.next();
                out.push('\'');
                continue;
            }
            return Ok((out, &body[idx + 1..]));
        }
        out.push(ch);
    }
    Err("unterminated single-quoted scalar".to_string())
}

fn parse_config_double_quoted(s: &str) -> Result<(String, &str), String> {
    let body = &s[1..];
    let mut out = String::new();
    let mut chars = body.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if ch == '"' {
            return Ok((out, &body[idx + 1..]));
        }
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some((esc_idx, esc)) = chars.next() else {
            return Err("unterminated escape sequence in double-quoted scalar".to_string());
        };
        match esc {
            '"' | '\\' | '/' | ' ' => out.push(esc),
            '0' => out.push('\0'),
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            't' | '\t' => out.push('\t'),
            'n' => out.push('\n'),
            'v' => out.push('\x0b'),
            'f' => out.push('\x0c'),
            'r' => out.push('\r'),
            'e' => out.push('\x1b'),
            'x' | 'u' | 'U' => {
                let width = match esc {
                    'x' => 2,
                    'u' => 4,
                    'U' => 8,
                    _ => unreachable!(),
                };
                let r = parse_config_hex_escape(&body[esc_idx + 1..], width)?;
                out.push(r);
                for _ in 0..width {
                    chars.next();
                }
            }
            _ => {
                return Err(format!(
                    "unsupported escape sequence '\\{esc}' in double-quoted scalar"
                ));
            }
        }
    }
    Err("unterminated double-quoted scalar".to_string())
}

fn parse_config_hex_escape(s: &str, width: usize) -> Result<char, String> {
    if s.len() < width {
        return Err("incomplete hex escape sequence in double-quoted scalar".to_string());
    }
    let Some(slice) = s.get(..width) else {
        return Err("invalid hex escape sequence in double-quoted scalar".to_string());
    };
    if !slice.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("invalid hex escape sequence in double-quoted scalar".to_string());
    }
    let v = u32::from_str_radix(slice, 16)
        .map_err(|_| "invalid hex escape sequence in double-quoted scalar".to_string())?;
    char::from_u32(v)
        .ok_or_else(|| "invalid Unicode code point in double-quoted scalar".to_string())
}

#[derive(Default)]
struct MarkdownFence {
    ch: u8,
    width: usize,
}

impl MarkdownFence {
    /// Update fence state for `line` (without trailing CR/LF) and report
    /// whether `line` is inside or delimiting a fenced code block.
    fn step(&mut self, line: &str) -> bool {
        let trimmed = line.trim_start_matches(' ');
        let leading_spaces = line.len() - trimmed.len();
        let bytes = trimmed.as_bytes();
        if leading_spaces <= 3 && !bytes.is_empty() && matches!(bytes[0], b'`' | b'~') {
            let width = marker_run(trimmed);
            if self.ch != 0 {
                if bytes[0] == self.ch && width >= self.width && trimmed[width..].trim().is_empty()
                {
                    self.ch = 0;
                    self.width = 0;
                }
                return true;
            }
            if width >= 3 && (bytes[0] != b'`' || !trimmed[width..].contains('`')) {
                self.ch = bytes[0];
                self.width = width;
                return true;
            }
        }
        self.ch != 0
    }
}

fn marker_run(line: &str) -> usize {
    let bytes = line.as_bytes();
    if bytes.is_empty() {
        return 0;
    }
    let first = bytes[0];
    let mut width = 1;
    while width < bytes.len() && bytes[width] == first {
        width += 1;
    }
    width
}

pub fn has_merge_conflict(content: &str) -> bool {
    if !content.contains("<<<<<<<") {
        return false;
    }
    let mut fence = MarkdownFence::default();
    let mut marker_width = 0usize;
    let mut state = 0u8;
    for raw_line in content.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if state == 0 && fence.step(line) {
            continue;
        }
        let bytes = line.as_bytes();
        if bytes.len() < 7 {
            continue;
        }
        let width = marker_run(line);
        if width < 7 || (width < bytes.len() && bytes[width] != b' ') {
            continue;
        }
        match state {
            0 if bytes[0] == b'<' => {
                marker_width = width;
                state = 1;
            }
            1 if bytes[0] == b'=' && width == marker_width && width == bytes.len() => {
                state = 2;
            }
            2 if bytes[0] == b'>' && width == marker_width => {
                return true;
            }
            _ => {}
        }
    }
    false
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
        return Err(MERGE_CONFLICT_ERR.to_string());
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
        return Err(MERGE_CONFLICT_ERR.to_string());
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
        return Err(MERGE_CONFLICT_ERR.to_string());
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
            return Err(format!(
                "invalid task title in '# {id}: <title>' heading: {INVALID_TITLE_ERR}"
            ));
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
        return Err(INVALID_TITLE_ERR.to_string());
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

    let mut desc_start: Option<usize> = None;
    let mut desc_end: usize = 0;
    let mut next_section_start: usize = content.len();
    let mut desc_eol = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut fence = MarkdownFence::default();

    let mut offset = 0;
    while offset < content.len() {
        let nl = content[offset..].find('\n');
        let (line_end, next_offset) = match nl {
            Some(rel) => (offset + rel, offset + rel + 1),
            None => (content.len(), content.len()),
        };
        let raw_line = &content[offset..line_end];
        let (line, has_cr) = match raw_line.strip_suffix('\r') {
            Some(stripped) => (stripped, true),
            None => (raw_line, false),
        };
        if !fence.step(line) {
            if desc_start.is_none() {
                if line.trim_end_matches([' ', '\t']) == "## Description" {
                    desc_start = Some(offset);
                    desc_end = next_offset;
                    if has_cr {
                        desc_eol = "\r\n";
                    } else if nl.is_some() {
                        desc_eol = "\n";
                    }
                }
            } else if line.starts_with("## ") {
                next_section_start = offset;
                break;
            }
        }
        offset = next_offset;
    }

    let normalized = trimmed.replace("\r\n", "\n");
    let formatted = if desc_eol == "\r\n" {
        normalized.replace('\n', "\r\n")
    } else {
        normalized.clone()
    };

    let updated = if let Some(ds) = desc_start {
        let existing = &content[desc_end..next_section_start];
        if existing.replace("\r\n", "\n").trim() == normalized {
            return Ok(content.to_owned());
        }
        if next_section_start < content.len() {
            format!(
                "{}## Description{desc_eol}{desc_eol}{formatted}{desc_eol}{desc_eol}{}",
                &content[..ds],
                &content[next_section_start..]
            )
        } else {
            format!(
                "{}## Description{desc_eol}{desc_eol}{formatted}{desc_eol}",
                &content[..ds]
            )
        }
    } else {
        let (header, rest) = task_header(content);
        if rest.is_empty() {
            format!(
                "{}{desc_eol}{desc_eol}## Description{desc_eol}{desc_eol}{formatted}{desc_eol}",
                content.trim_end_matches(['\r', '\n'])
            )
        } else {
            format!(
                "{}{desc_eol}{desc_eol}## Description{desc_eol}{desc_eol}{formatted}{desc_eol}{desc_eol}{}",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_fence_rules_and_with_description_preserve_sections() {
        // 4-space indented code fence must NOT open a fence; subsequent sections are preserved.
        let indented_fence_doc = "\
# DEMO-1: Indented fence

Status: open

## Description

    ```
    not a CommonMark fence
    ## Not a real section because indented

## Comment (2026-01-01T00:00:00Z)

Keep comment.

## Run result (2026-01-02T00:00:00Z)

Keep result.
";
        let updated = with_description(indented_fence_doc, "Replacement body.").unwrap();
        assert_eq!(
            updated,
            "\
# DEMO-1: Indented fence

Status: open

## Description

Replacement body.

## Comment (2026-01-01T00:00:00Z)

Keep comment.

## Run result (2026-01-02T00:00:00Z)

Keep result.
"
        );

        // Inline triple-backtick span (info string contains backtick) must NOT open a fence.
        let inline_span_doc = "\
# DEMO-1: Inline span

Status: open

## Description

```inline```

## Comment (2026-01-01T00:00:00Z)

Keep comment.

## Run result (2026-01-02T00:00:00Z)

Keep result.
";
        let updated = with_description(inline_span_doc, "Fresh body.").unwrap();
        assert_eq!(
            updated,
            "\
# DEMO-1: Inline span

Status: open

## Description

Fresh body.

## Comment (2026-01-01T00:00:00Z)

Keep comment.

## Run result (2026-01-02T00:00:00Z)

Keep result.
"
        );

        // Closing fence requires matching char, length >= opening, <= 3 leading spaces, and blank tail.
        let complex_fence_doc = "\
# DEMO-1: Complex fences

Status: open

## Description

   ````markdown
```
~~~
    ````
```` not-a-close
## Still inside 4-backtick fence
   `````

~~~info`with`backticks
## Inside tilde fence
```
~~~

## Comment (2026-01-01T00:00:00Z)

Keep comment.
";
        let updated = with_description(complex_fence_doc, "Clean.").unwrap();
        assert_eq!(
            updated,
            "\
# DEMO-1: Complex fences

Status: open

## Description

Clean.

## Comment (2026-01-01T00:00:00Z)

Keep comment.
"
        );
    }

    #[test]
    fn has_merge_conflict_state_machine_and_error_wording() {
        let cases = [
            (
                "status",
                "<<<<<<< HEAD\nStatus: open\n=======\nStatus: blocked\n>>>>>>> incoming\n",
                true,
            ),
            (
                "body",
                "Status: open\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> incoming\n",
                true,
            ),
            (
                "diff3",
                "Status: open\n<<<<<<< HEAD\nleft\n||||||| base\nbase\n=======\nright\n>>>>>>> incoming",
                true,
            ),
            (
                "custom-width-crlf",
                "Status: open\n<<<<<<<<<< ours\r\nleft\r\n==========\r\nright\r\n>>>>>>>>>> theirs\r\n",
                true,
            ),
            (
                "bare-markers",
                "Status: open\n<<<<<<<\nleft\n=======\nright\n>>>>>>>\n",
                true,
            ),
            (
                "fenced-backtick-example",
                "Status: open\n```diff\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> incoming\n```\n",
                false,
            ),
            (
                "fenced-tilde-example",
                "Status: open\n   ~~~~text\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> incoming\n   ~~~~\n",
                false,
            ),
            (
                "4-space-indented-not-a-fence",
                "Status: open\n    ```\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> incoming\n    ```\n",
                true,
            ),
            (
                "inline-backticks-not-a-fence",
                "Status: open\n```inline```\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> incoming\n",
                true,
            ),
            (
                "after-fenced-example",
                "Status: open\n```\nexample\n```\n<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> incoming\n",
                true,
            ),
            (
                "conflict-body-opens-fence",
                "Status: open\n<<<<<<< HEAD\n```\nleft\n=======\nright\n>>>>>>> incoming\n",
                true,
            ),
            (
                "quoted-example",
                "Status: open\n> <<<<<<< HEAD\n> left\n> =======\n> right\n> >>>>>>> incoming\n",
                false,
            ),
            (
                "prose",
                "Status: open\nUse <<<<<<< and >>>>>>> in examples.\n=======\n",
                false,
            ),
            (
                "setext-h1-heading",
                "Status: open\nHeading\n=======\n",
                false,
            ),
            (
                "mismatched-width",
                "Status: open\n<<<<<<< HEAD\nleft\n========\nright\n>>>>>>> incoming\n",
                false,
            ),
            (
                "incomplete",
                "Status: open\n<<<<<<< HEAD\nleft\n=======\nright\n",
                false,
            ),
            (
                "short-markers",
                "Status: open\n<<<<<< HEAD\nleft\n======\nright\n>>>>>> incoming\n",
                false,
            ),
            (
                "trailing-text-on-separator",
                "Status: open\n<<<<<<< HEAD\nleft\n======= extra\nright\n>>>>>>> incoming\n",
                false,
            ),
            (
                "no-space-after-open-marker",
                "Status: open\n<<<<<<<HEAD\nleft\n=======\nright\n>>>>>>> incoming\n",
                false,
            ),
        ];

        for (name, content, want_conflict) in cases {
            assert_eq!(
                has_merge_conflict(content),
                want_conflict,
                "case {name}: has_merge_conflict mismatch"
            );
            let status_res = parse_status(content);
            if want_conflict {
                let err = status_res.unwrap_err();
                assert_eq!(
                    err,
                    "unresolved merge conflict markers; resolve the task record before editing it",
                    "case {name}: parse_status error wording"
                );
                assert_eq!(
                    parse_topic(content).unwrap_err(),
                    "unresolved merge conflict markers; resolve the task record before editing it",
                    "case {name}: parse_topic error wording"
                );
                assert_eq!(
                    parse_title_header(content, "DEMO-1").unwrap_err(),
                    "unresolved merge conflict markers; resolve the task record before editing it",
                    "case {name}: parse_title_header error wording"
                );
                assert!(with_status(content, "active").is_err(), "case {name}");
            } else {
                assert_eq!(status_res.unwrap(), "open", "case {name}");
            }
        }

        // Fenced conflict example in description is allowed by with_description; unfenced is rejected.
        let clean = "# DEMO-1: Clean\n\nStatus: open\n\n## Description\n\nOld.\n";
        let fenced_body = "```diff\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n```";
        assert!(with_description(clean, fenced_body).is_ok());
        let unfenced_body = "<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other";
        let err = with_description(clean, unfenced_body).unwrap_err();
        assert_eq!(
            err,
            "unresolved merge conflict markers; resolve the task record before editing it"
        );
    }

    #[test]
    fn parse_repo_config_valid_cases() {
        let cases: &[(&str, &str, &str, &str)] = &[
            ("prefix only", "prefix: DEMO\n", "DEMO", "main"),
            (
                "double-quoted value with inline comment",
                "prefix: \"TEST\" # comment\n",
                "TEST",
                "main",
            ),
            (
                "quoted keys values comments blank lines and CRLF",
                "\r\n# Repository configuration\r\n'prefix': 'RUN' # ticket prefix\r\n\"default_target_branch\": \"trunk\" # primary branch\r\n",
                "RUN",
                "trunk",
            ),
            (
                "single-quote escape",
                "prefix: \"DEMO\"\ndefault_target_branch: 'feat''s/branch'\n",
                "DEMO",
                "feat's/branch",
            ),
            (
                "tabs and CRLF",
                " \t \r\n\t# comment\twith\ttabs\r\nprefix:\tDEMO\t# inline\tcomment\r\ndefault_target_branch:\t\"main\"\t# quoted\tinline\r\n\t\r\n",
                "DEMO",
                "main",
            ),
            (
                "double-quoted hex escapes",
                "prefix: \"\\x41\\u0042\\U00000043\"\n",
                "ABC",
                "main",
            ),
            (
                "custom default_target_branch",
                "prefix: DEMO\ndefault_target_branch: develop\n",
                "DEMO",
                "develop",
            ),
        ];

        for &(name, data, want_prefix, want_target) in cases {
            let cfg = parse_repo_config(data.as_bytes())
                .unwrap_or_else(|e| panic!("case {name}: unexpected error: {e}"));
            assert_eq!(cfg.prefix, want_prefix, "case {name}");
            assert_eq!(cfg.default_target_branch, want_target, "case {name}");
            assert_eq!(
                cfg.task_branch_prefix, DEFAULT_TASK_BRANCH_PREFIX,
                "case {name}"
            );
        }
    }

    fn assert_invalid_repo_config_cases(cases: &[(&str, &[u8], &str)]) {
        for &(name, data, want_substr) in cases {
            let err = parse_repo_config(data).unwrap_err();
            assert!(
                err.contains(want_substr),
                "case {name}: error {err:?} missing substring {want_substr:?}"
            );
            assert!(
                err.contains(CONFIG_SETUP),
                "case {name}: error {err:?} missing guidance suffix {CONFIG_SETUP:?}"
            );
        }
    }

    #[test]
    fn parse_repo_config_normalizes_valid_task_branch_prefixes() {
        let valid_cases: &[(&str, &str, &str, &str)] = &[
            (
                "omitted defaults to task/",
                "prefix: DEMO\n",
                "main",
                "task/",
            ),
            (
                "explicit task without slash",
                "prefix: DEMO\ntask_branch_prefix: task\n",
                "main",
                "task/",
            ),
            (
                "explicit task with slash",
                "prefix: DEMO\ntask_branch_prefix: task/\n",
                "main",
                "task/",
            ),
            (
                "single segment without slash",
                "prefix: DEMO\ntask_branch_prefix: foo\n",
                "main",
                "foo/",
            ),
            (
                "single segment with slash",
                "prefix: DEMO\ntask_branch_prefix: foo/\n",
                "main",
                "foo/",
            ),
            (
                "single segment with hyphen",
                "prefix: DEMO\ntask_branch_prefix: foo-\n",
                "main",
                "foo-",
            ),
            (
                "multi segment without slash",
                "prefix: DEMO\ntask_branch_prefix: a/b\n",
                "main",
                "a/b/",
            ),
            (
                "multi segment with slash",
                "prefix: DEMO\ntask_branch_prefix: a/b/\n",
                "main",
                "a/b/",
            ),
            (
                "multi segment with hyphen",
                "prefix: DEMO\ntask_branch_prefix: a/b-\n",
                "main",
                "a/b-",
            ),
            (
                "preserves mixed case",
                "prefix: FOO\ntask_branch_prefix: Greg-Hurrell\n",
                "main",
                "Greg-Hurrell/",
            ),
            (
                "tasks- allowed",
                "prefix: DEMO\ntask_branch_prefix: tasks-\n",
                "main",
                "tasks-",
            ),
            (
                "refs- allowed",
                "prefix: DEMO\ntask_branch_prefix: refs-\n",
                "main",
                "refs-",
            ),
            (
                "nested tasks segment allowed",
                "prefix: DEMO\ntask_branch_prefix: team/tasks\n",
                "main",
                "team/tasks/",
            ),
            (
                "lock hyphen prefix allowed",
                "prefix: DEMO\ntask_branch_prefix: foo.lock-\n",
                "main",
                "foo.lock-",
            ),
            (
                "multi-byte UTF-8 prefix across byte index 5",
                "prefix: DEMO\ntask_branch_prefix: ééé\n",
                "main",
                "ééé/",
            ),
            (
                "multi-byte UTF-8 hyphen prefix across byte index 5",
                "prefix: DEMO\ntask_branch_prefix: ééé-\n",
                "main",
                "ééé-",
            ),
            (
                "task/ target allowed when custom prefix configured regardless of key order",
                "default_target_branch: task/main\nprefix: DEMO\ntask_branch_prefix: greg-hurrell\n",
                "task/main",
                "greg-hurrell/",
            ),
            (
                "sibling target under same custom prefix allowed",
                "prefix: DEMO\ndefault_target_branch: greg-hurrell/main\ntask_branch_prefix: greg-hurrell/\n",
                "greg-hurrell/main",
                "greg-hurrell/",
            ),
            (
                "target matching hyphen prefix stem allowed",
                "prefix: DEMO\ndefault_target_branch: greg-hurrell\ntask_branch_prefix: greg-hurrell-\n",
                "greg-hurrell",
                "greg-hurrell-",
            ),
        ];

        for &(name, data, want_target, want_tbp) in valid_cases {
            let cfg = parse_repo_config(data.as_bytes())
                .unwrap_or_else(|e| panic!("case {name}: unexpected error: {e}"));
            assert_eq!(cfg.default_target_branch, want_target, "case {name}");
            assert_eq!(cfg.task_branch_prefix, want_tbp, "case {name}");
        }
    }

    #[test]
    fn parse_repo_config_rejects_invalid_task_branch_prefix_syntax_and_reserved_names() {
        assert_invalid_repo_config_cases(&[
            (
                "empty prefix",
                b"prefix: DEMO\ntask_branch_prefix: \"\"\n",
                "invalid task_branch_prefix",
            ),
            (
                "refs bare",
                b"prefix: DEMO\ntask_branch_prefix: refs\n",
                "invalid task_branch_prefix",
            ),
            (
                "refs slash",
                b"prefix: DEMO\ntask_branch_prefix: refs/\n",
                "invalid task_branch_prefix",
            ),
            (
                "REFS mixed case",
                b"prefix: DEMO\ntask_branch_prefix: Refs/Heads/\n",
                "invalid task_branch_prefix",
            ),
            (
                "tasks bare",
                b"prefix: DEMO\ntask_branch_prefix: tasks\n",
                "invalid task_branch_prefix",
            ),
            (
                "TASKS slash",
                b"prefix: DEMO\ntask_branch_prefix: TASKS/\n",
                "invalid task_branch_prefix",
            ),
            (
                "tasks sub",
                b"prefix: DEMO\ntask_branch_prefix: tasks/sub/\n",
                "invalid task_branch_prefix",
            ),
            (
                "Tasks sub hyphen",
                b"prefix: DEMO\ntask_branch_prefix: Tasks/sub-\n",
                "invalid task_branch_prefix",
            ),
            (
                "leading slash",
                b"prefix: DEMO\ntask_branch_prefix: /foo\n",
                "invalid task_branch_prefix",
            ),
            (
                "slash only",
                b"prefix: DEMO\ntask_branch_prefix: /\n",
                "invalid task_branch_prefix",
            ),
            (
                "hyphen only",
                b"prefix: DEMO\ntask_branch_prefix: -\n",
                "invalid task_branch_prefix",
            ),
            (
                "leading hyphen",
                b"prefix: DEMO\ntask_branch_prefix: -foo\n",
                "invalid task_branch_prefix",
            ),
            (
                "double slash",
                b"prefix: DEMO\ntask_branch_prefix: a//b\n",
                "invalid task_branch_prefix",
            ),
            (
                "double dot",
                b"prefix: DEMO\ntask_branch_prefix: a..b\n",
                "invalid task_branch_prefix",
            ),
            (
                "reflog syntax",
                b"prefix: DEMO\ntask_branch_prefix: \"a@{b\"\n",
                "invalid task_branch_prefix",
            ),
            (
                "dot lock component",
                b"prefix: DEMO\ntask_branch_prefix: foo.lock\n",
                "invalid task_branch_prefix",
            ),
            (
                "nested dot lock component",
                b"prefix: DEMO\ntask_branch_prefix: a/b.lock/c\n",
                "invalid task_branch_prefix",
            ),
            (
                "leading dot component",
                b"prefix: DEMO\ntask_branch_prefix: a/.hidden\n",
                "invalid task_branch_prefix",
            ),
            (
                "leading dot component hyphen",
                b"prefix: DEMO\ntask_branch_prefix: a/.hidden-\n",
                "invalid task_branch_prefix",
            ),
            (
                "space in prefix",
                b"prefix: DEMO\ntask_branch_prefix: \"foo bar\"\n",
                "invalid task_branch_prefix",
            ),
            (
                "tilde in prefix",
                b"prefix: DEMO\ntask_branch_prefix: foo~bar\n",
                "invalid task_branch_prefix",
            ),
            (
                "caret in prefix",
                b"prefix: DEMO\ntask_branch_prefix: foo^bar\n",
                "invalid task_branch_prefix",
            ),
            (
                "colon in prefix",
                b"prefix: DEMO\ntask_branch_prefix: \"foo:bar\"\n",
                "invalid task_branch_prefix",
            ),
            (
                "question mark in prefix",
                b"prefix: DEMO\ntask_branch_prefix: \"foo?bar\"\n",
                "invalid task_branch_prefix",
            ),
            (
                "asterisk in prefix",
                b"prefix: DEMO\ntask_branch_prefix: \"foo*bar\"\n",
                "invalid task_branch_prefix",
            ),
            (
                "bracket in prefix",
                b"prefix: DEMO\ntask_branch_prefix: \"foo[bar\"\n",
                "invalid task_branch_prefix",
            ),
            (
                "backslash in prefix",
                b"prefix: DEMO\ntask_branch_prefix: 'foo\\bar'\n",
                "invalid task_branch_prefix",
            ),
            (
                "duplicate task_branch_prefix",
                b"prefix: DEMO\ntask_branch_prefix: a/\ntask_branch_prefix: b/\n",
                "duplicate key \"task_branch_prefix\"",
            ),
            (
                "control char in task_branch_prefix",
                b"prefix: DEMO\ntask_branch_prefix: \"foo\\u009b/\"\n",
                "unsupported control character 0x9b",
            ),
            (
                "tab in single-quoted task_branch_prefix",
                b"prefix: DEMO\ntask_branch_prefix: 'foo\t/'\n",
                "unsupported control character 0x09",
            ),
        ]);
    }

    #[test]
    fn parse_repo_config_rejects_task_branch_prefix_target_branch_conflicts() {
        assert_invalid_repo_config_cases(&[
            (
                "D/F conflict with implicit default_target_branch main",
                b"prefix: DEMO\ntask_branch_prefix: main\n",
                "conflicts with default_target_branch",
            ),
            (
                "case-insensitive D/F conflict with implicit main",
                b"prefix: DEMO\ntask_branch_prefix: MAIN/\n",
                "conflicts with default_target_branch",
            ),
            (
                "D/F conflict with explicit default_target_branch",
                b"prefix: DEMO\ndefault_target_branch: greg-hurrell\ntask_branch_prefix: greg-hurrell/\n",
                "invalid default_target_branch",
            ),
            (
                "case-insensitive D/F conflict with explicit default_target_branch",
                b"prefix: DEMO\ndefault_target_branch: Greg-Hurrell\ntask_branch_prefix: greg-hurrell/\n",
                "invalid default_target_branch",
            ),
            (
                "D/F conflict with multi-segment task_branch_prefix ancestor",
                b"prefix: DEMO\ndefault_target_branch: a\ntask_branch_prefix: a/b/\n",
                "invalid default_target_branch",
            ),
            (
                "D/F conflict with multi-segment hyphen prefix ancestor",
                b"prefix: DEMO\ndefault_target_branch: a\ntask_branch_prefix: a/b-\n",
                "invalid default_target_branch",
            ),
            (
                "D/F conflict with default task/",
                b"prefix: DEMO\ndefault_target_branch: task\n",
                "invalid default_target_branch",
            ),
            (
                "default_target_branch matches custom task branch",
                b"prefix: DEMO\ndefault_target_branch: greg-hurrell/demo-1\ntask_branch_prefix: greg-hurrell/\n",
                "invalid default_target_branch",
            ),
            (
                "default_target_branch matches custom suffixed task branch case-insensitively",
                b"default_target_branch: GREG-HURRELL/DEMO-1-999\ntask_branch_prefix: greg-hurrell/\nprefix: DEMO\n",
                "invalid default_target_branch",
            ),
            (
                "default_target_branch D/F conflicts with unsuffixed custom task branch",
                b"prefix: DEMO\ndefault_target_branch: greg-hurrell/demo-1/sub\ntask_branch_prefix: greg-hurrell/\n",
                "invalid default_target_branch",
            ),
            (
                "default_target_branch D/F conflicts with unsuffixed hyphen task branch",
                b"prefix: DEMO\ndefault_target_branch: greg-hurrell-demo-1/sub\ntask_branch_prefix: greg-hurrell-\n",
                "invalid default_target_branch",
            ),
        ]);
    }

    #[test]
    fn format_repo_config_quotes_yaml_indicators_and_round_trips() {
        assert_eq!(
            format_repo_config(&RepoConfig {
                prefix: "DEMO".to_string(),
                default_target_branch: "main".to_string(),
                task_branch_prefix: "task/".to_string(),
            }),
            "prefix: DEMO\n"
        );
        assert_eq!(
            format_repo_config(&RepoConfig {
                prefix: "DEMO".to_string(),
                default_target_branch: String::new(),
                task_branch_prefix: String::new(),
            }),
            "prefix: DEMO\n"
        );
        assert_eq!(
            format_repo_config(&RepoConfig {
                prefix: "DEMO".to_string(),
                default_target_branch: "develop".to_string(),
                task_branch_prefix: "task/".to_string(),
            }),
            "prefix: DEMO\ndefault_target_branch: develop\n"
        );
        assert_eq!(
            format_repo_config(&RepoConfig {
                prefix: "DEMO".to_string(),
                default_target_branch: "release/1.0".to_string(),
                task_branch_prefix: "task/".to_string(),
            }),
            "prefix: DEMO\ndefault_target_branch: release/1.0\n"
        );
        assert_eq!(
            format_repo_config(&RepoConfig {
                prefix: "DEMO".to_string(),
                default_target_branch: "main".to_string(),
                task_branch_prefix: "greg-hurrell/".to_string(),
            }),
            "prefix: DEMO\ntask_branch_prefix: greg-hurrell/\n"
        );
        assert_eq!(
            format_repo_config(&RepoConfig {
                prefix: "DEMO".to_string(),
                default_target_branch: "develop".to_string(),
                task_branch_prefix: "Greg-Hurrell-".to_string(),
            }),
            "prefix: DEMO\ndefault_target_branch: develop\ntask_branch_prefix: Greg-Hurrell-\n"
        );

        let indicator_branches = [
            "@release",
            "!main",
            "%dev",
            "{dev}",
            "'name'",
            "\"name\"",
            "#release",
            ",release",
            "]release",
            "}release",
            "|dev",
            ">dev",
            "&dev",
            "`dev",
            "'feat''s/\"quoted\"'",
        ];
        for branch in indicator_branches {
            assert!(
                valid_topic(branch),
                "test branch {branch:?} should be a valid topic"
            );
            let cfg = RepoConfig {
                prefix: "DEMO".to_string(),
                default_target_branch: branch.to_string(),
                task_branch_prefix: DEFAULT_TASK_BRANCH_PREFIX.to_string(),
            };
            let formatted = format_repo_config(&cfg);
            assert!(
                formatted.contains("default_target_branch: \""),
                "expected quoted default_target_branch for {branch:?}, got: {formatted:?}"
            );
            let parsed = parse_repo_config(formatted.as_bytes()).unwrap_or_else(|e| {
                panic!("round-trip failed for {branch:?} ({formatted:?}): {e}")
            });
            assert_eq!(parsed, cfg, "round-trip mismatch for {branch:?}");
        }

        let indicator_prefixes = [
            "@user/",
            "!team/",
            "%dev-",
            "{team}/",
            "'name'/",
            "\"name\"/",
            "#team/",
            ",team-",
            "]team/",
            "}team/",
            "|team/",
            ">team/",
            "&team/",
            "`team/",
        ];
        for tbp in indicator_prefixes {
            let cfg = RepoConfig {
                prefix: "DEMO".to_string(),
                default_target_branch: DEFAULT_TARGET_BRANCH.to_string(),
                task_branch_prefix: tbp.to_string(),
            };
            let formatted = format_repo_config(&cfg);
            assert!(
                formatted.contains("task_branch_prefix: \""),
                "expected quoted task_branch_prefix for {tbp:?}, got: {formatted:?}"
            );
            let parsed = parse_repo_config(formatted.as_bytes()).unwrap_or_else(|e| {
                panic!("round-trip failed for task_branch_prefix {tbp:?} ({formatted:?}): {e}")
            });
            assert_eq!(
                parsed, cfg,
                "round-trip mismatch for task_branch_prefix {tbp:?}"
            );
        }
    }

    #[test]
    fn parse_repo_config_invalid_cases_and_guidance_suffix() {
        let cases: &[(&str, &[u8], &str)] = &[
            ("empty", b"", "missing prefix in .tasks.yml"),
            (
                "comments only",
                b"# comment\n\n",
                "missing prefix in .tasks.yml",
            ),
            (
                "indented key spaces",
                b"  prefix: TEST\n",
                "unexpected indentation",
            ),
            (
                "indented key tab",
                b"\tprefix: TEST\n",
                "unexpected indentation",
            ),
            (
                "missing space after colon",
                b"prefix:TEST\n",
                "expected whitespace after ':'",
            ),
            (
                "quoted key missing space after colon",
                b"\"prefix\":TEST\n",
                "expected whitespace after ':'",
            ),
            (
                "trailing text after quoted scalar",
                b"prefix: \"TEST\" extra\n",
                "unexpected trailing characters after quoted scalar",
            ),
            (
                "hash without space after quoted scalar",
                b"prefix: \"TEST\"#comment\n",
                "unexpected trailing characters after quoted scalar",
            ),
            (
                "list syntax",
                b"prefix: [A, B]\n",
                "unsupported YAML value syntax",
            ),
            (
                "unterminated single quote",
                b"prefix: 'TEST\n",
                "unterminated single-quoted scalar",
            ),
            (
                "unterminated double quote",
                b"prefix: \"TEST\n",
                "unterminated double-quoted scalar",
            ),
            (
                "HEAD default_target_branch",
                b"prefix: A\ndefault_target_branch: HEAD\n",
                "invalid default_target_branch",
            ),
            (
                "reserved task/ target",
                b"prefix: A\ndefault_target_branch: task/demo-1\n",
                "invalid default_target_branch",
            ),
            ("invalid utf8", b"prefix: A\n# \xff\n", "file must be UTF-8"),
            (
                "raw C0 ESC",
                b"prefix: DEMO\n# \x1b[31mred\n",
                "at line 2: unsupported control character 0x1b",
            ),
            (
                "raw C0 SOH in comment",
                b"prefix: DEMO\n# bad\x01comment\n",
                "at line 2: unsupported control character 0x01",
            ),
            (
                "escaped ESC",
                b"prefix: \"DEMO\\e\"\n",
                "at line 1: unsupported control character 0x1b",
            ),
            (
                "escaped hex C1 CSI",
                b"prefix: DEMO\ndefault_target_branch: \"main\\u009b31m\"\n",
                "at line 2: unsupported control character 0x9b",
            ),
            (
                "raw tab in single quotes",
                b"prefix: DEMO\ndefault_target_branch: 'main\t'\n",
                "at line 2: unsupported control character 0x09",
            ),
            (
                "non-ascii hex escape does not panic",
                "prefix: \"\\x\u{00e9}\"\n".as_bytes(),
                "invalid hex escape sequence",
            ),
            (
                "plus sign rejected in hex escape",
                b"prefix: \"\\x+1\"\n",
                "invalid hex escape sequence",
            ),
            (
                "duplicate prefix",
                b"prefix: A\nprefix: B\n",
                "duplicate key \"prefix\"",
            ),
            (
                "unknown key",
                b"prefix: A\nother: value\n",
                "unknown key \"other\"",
            ),
        ];

        for &(name, data, want_substr) in cases {
            let err = parse_repo_config(data).unwrap_err();
            assert!(
                err.contains(want_substr),
                "case {name}: error {err:?} missing substring {want_substr:?}"
            );
            assert!(
                err.contains(CONFIG_SETUP),
                "case {name}: error {err:?} missing guidance suffix {CONFIG_SETUP:?}"
            );
        }
    }

    #[test]
    fn valid_branch_name_and_topic_reject_head_and_at() {
        assert!(!valid_branch_name("HEAD"));
        assert!(!valid_branch_name("@"));
        assert!(valid_branch_name("head"));
        assert!(valid_branch_name("HEAD/sub"));
        assert!(valid_branch_name("sub/HEAD"));
        assert!(!valid_topic("HEAD"));
        assert!(!valid_topic("@"));

        let doc = "# DEMO-1: Title\n\nStatus: open\nTopic: HEAD\n\n## Description\n\nBody.\n";
        let err = parse_topic(doc).unwrap_err();
        assert!(
            err.contains("expected at most one Topic: BRANCH"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn parse_title_header_includes_validation_detail_suffix() {
        let want = "invalid task title in '# DEMO-1: <title>' heading: title must be nonempty, single-line text without backslashes or U+2215 (∕)";
        for bad_doc in [
            "# DEMO-1: \n\nStatus: open\n",
            "# DEMO-1:  Leading space\n\nStatus: open\n",
            "# DEMO-1: Trailing space \n\nStatus: open\n",
            "# DEMO-1: Bad\\slash\n\nStatus: open\n",
            "# DEMO-1: Bad\u{2215}slash\n\nStatus: open\n",
            "# DEMO-1: Bad\x1bctrl\n\nStatus: open\n",
            "# DEMO-1: Double\r\r\n\r\nStatus: open\r\n",
        ] {
            let err = parse_title_header(bad_doc, "DEMO-1").unwrap_err();
            assert_eq!(err, want, "doc = {bad_doc:?}");
        }
    }

    #[test]
    fn with_description_title_and_status_preserve_crlf_and_skip_fenced_headings() {
        let doc = "# DEMO-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\n```md\r\n## Inside Fence\r\n```\r\n\r\n## Comment (2025-01-01T00:00:00Z)\r\n\r\nKeep me.\r\n";
        let updated = with_description(doc, "New body\nline 2").unwrap();
        assert!(updated.contains("New body\r\nline 2\r\n\r\n## Comment (2025-01-01T00:00:00Z)"));
        assert!(!updated.contains("Inside Fence"));

        let renamed = with_title(&updated, "DEMO-1", "New/Title").unwrap();
        assert!(renamed.starts_with("# DEMO-1: New/Title\r\n"));
        let closed = with_status(&renamed, "closed").unwrap();
        assert!(closed.contains("Status: closed\r\n"));
    }
}
