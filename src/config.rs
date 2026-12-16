use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use crate::safe_fs::{SafeFsError, read_bounded_regular_file};

const MAX_USER_CONFIG_BYTES: u64 = 1 << 20; // 1 MiB

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserConfig {
    pub model_aliases: BTreeMap<String, String>,
    pub terminal_status: Option<bool>,
}

fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut is_abs = false;
    let mut normal_depth = 0usize;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                is_abs = true;
                out.push(comp.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    out.pop();
                    normal_depth -= 1;
                } else if !is_abs {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(seg) => {
                out.push(seg);
                normal_depth += 1;
            }
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

pub(crate) fn config_path(xdg_config_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home {
        if !xdg.as_os_str().is_empty() && xdg.is_absolute() {
            return Some(clean_path(&xdg.join("tasks").join("config.yml")));
        }
    }
    home.filter(|h| !h.as_os_str().is_empty())
        .map(|h| clean_path(&h.join(".config").join("tasks").join("config.yml")))
}

pub(crate) fn load_user_config(
    xdg_config_home: Option<&Path>,
    home: Option<&Path>,
) -> Result<UserConfig, String> {
    let Some(path) = config_path(xdg_config_home, home) else {
        return Ok(UserConfig::default());
    };
    let bytes = match read_bounded_regular_file(&path, false, MAX_USER_CONFIG_BYTES) {
        Ok((b, _)) => b,
        Err(SafeFsError::NotFound) => return Ok(UserConfig::default()),
        Err(e) => return Err(format!("read config {}: {e}", path.display())),
    };
    parse_user_config(&bytes).map_err(|e| format!("invalid config {}: {e}", path.display()))
}

impl UserConfig {
    pub(crate) fn format_yaml(&self) -> String {
        let mut out = String::new();
        if !self.model_aliases.is_empty() {
            out.push_str("models:\n  aliases:\n");
            for (k, v) in &self.model_aliases {
                out.push_str("    ");
                out.push_str(&format_yaml_scalar(k));
                out.push_str(": ");
                out.push_str(&format_yaml_scalar(v));
                out.push('\n');
            }
        }
        if let Some(status) = self.terminal_status {
            out.push_str("terminal:\n  status: ");
            out.push_str(if status { "true" } else { "false" });
            out.push('\n');
        }
        out
    }

    pub(crate) fn resolve_terminal_status(
        &self,
        override_val: Option<&str>,
    ) -> Result<bool, String> {
        if let Some(v) = override_val {
            if !v.is_empty() {
                return parse_bool_setting(v);
            }
        }
        Ok(self.terminal_status.unwrap_or(true))
    }

    pub(crate) fn resolve_model(&self, model: &str) -> String {
        if self.model_aliases.is_empty() {
            return model.to_owned();
        }
        if let Some(target) = self.model_aliases.get(model) {
            return target.clone();
        }
        if let Some(i) = model.rfind(':') {
            if i > 0 && i < model.len() - 1 {
                let (base, thinking) = (&model[..i], &model[i + 1..]);
                if let Some(target) = self.model_aliases.get(base) {
                    if let Some(j) = target.rfind(':') {
                        if j > 0 && is_thinking_level(&target[j + 1..]) {
                            return format!("{}{}", &target[..=j], thinking);
                        }
                    }
                    return format!("{target}:{thinking}");
                }
            }
        }
        model.to_owned()
    }
}

fn is_thinking_level(s: &str) -> bool {
    matches!(
        s,
        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    )
}

pub(crate) fn parse_bool_setting(s: &str) -> Result<bool, String> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "1" | "on" => Ok(true),
        "false" | "0" | "off" => Ok(false),
        _ => Err(format!(
            "invalid boolean value {s:?} (expected true, 1, on, false, 0, or off)"
        )),
    }
}

pub(crate) fn format_yaml_scalar(s: &str) -> String {
    if !needs_yaml_quoting(s) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for r in s.chars() {
        match r {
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
    for (i, r) in s.char_indices() {
        if r.is_control() {
            return true;
        }
        if r == '#' && i > 0 && matches!(bytes[i - 1], b' ' | b'\t') {
            return true;
        }
        if r == ':' && (i + 1 == bytes.len() || matches!(bytes[i + 1], b' ' | b'\t')) {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Root,
    Models,
    Aliases,
    Terminal,
}

pub(crate) fn parse_user_config(data: &[u8]) -> Result<UserConfig, String> {
    let text = std::str::from_utf8(data).map_err(|e| {
        let line = data[..e.valid_up_to()]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1;
        format!("line {line}: invalid UTF-8")
    })?;

    let mut section = Section::Root;
    let mut seen_models = false;
    let mut seen_aliases = false;
    let mut seen_terminal = false;
    let mut seen_terminal_status = false;
    let mut models_indent: Option<usize> = None;
    let mut aliases_indent: Option<usize> = None;
    let mut terminal_indent: Option<usize> = None;
    let mut cfg = UserConfig::default();

    for (idx, raw_line) in text.split('\n').enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        for r in line.chars() {
            if r != '\t' && r.is_control() {
                return Err(format!(
                    "line {line_no}: unsupported control character 0x{:02x}",
                    r as u32
                ));
            }
        }
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed.len();
        if line[..indent].contains('\t') {
            return Err(format!(
                "line {line_no}: tabs are not allowed for indentation"
            ));
        }
        let (key, value, has_value) =
            parse_mapping_line(trimmed).map_err(|e| format!("line {line_no}: {e}"))?;

        match section {
            Section::Root => {
                if indent != 0 {
                    return Err(format!("line {line_no}: unexpected indentation"));
                }
            }
            Section::Models => {
                if indent == 0 {
                    section = Section::Root;
                } else if models_indent.is_none() {
                    models_indent = Some(indent);
                } else if Some(indent) != models_indent {
                    return Err(format!("line {line_no}: inconsistent indentation"));
                }
            }
            Section::Aliases => {
                let mi = models_indent.unwrap_or(0);
                if indent == 0 {
                    section = Section::Root;
                } else if indent == mi {
                    section = Section::Models;
                } else if indent < mi {
                    return Err(format!("line {line_no}: inconsistent indentation"));
                } else if aliases_indent.is_none() {
                    aliases_indent = Some(indent);
                } else if Some(indent) != aliases_indent {
                    return Err(format!("line {line_no}: inconsistent indentation"));
                }
            }
            Section::Terminal => {
                if indent == 0 {
                    section = Section::Root;
                } else if terminal_indent.is_none() {
                    terminal_indent = Some(indent);
                } else if Some(indent) != terminal_indent {
                    return Err(format!("line {line_no}: inconsistent indentation"));
                }
            }
        }

        match section {
            Section::Root => match key.as_str() {
                "models" => {
                    if seen_models {
                        return Err(format!("line {line_no}: duplicate key {key:?}"));
                    }
                    if has_value {
                        return Err(format!("line {line_no}: {key:?} must be a mapping"));
                    }
                    seen_models = true;
                    section = Section::Models;
                }
                "terminal" => {
                    if seen_terminal {
                        return Err(format!("line {line_no}: duplicate key {key:?}"));
                    }
                    if has_value {
                        return Err(format!("line {line_no}: {key:?} must be a mapping"));
                    }
                    seen_terminal = true;
                    section = Section::Terminal;
                }
                _ => return Err(format!("line {line_no}: unknown top-level key {key:?}")),
            },
            Section::Models => {
                if key != "aliases" {
                    return Err(format!("line {line_no}: unknown key {key:?} under models"));
                }
                if seen_aliases {
                    return Err(format!(
                        "line {line_no}: duplicate key {key:?} under models"
                    ));
                }
                if has_value {
                    return Err(format!("line {line_no}: {key:?} must be a mapping"));
                }
                seen_aliases = true;
                section = Section::Aliases;
            }
            Section::Aliases => {
                validate_alias_name(&key).map_err(|e| format!("line {line_no}: {e}"))?;
                if !has_value || value.trim().is_empty() {
                    return Err(format!(
                        "line {line_no}: model alias {key:?} requires a nonempty value"
                    ));
                }
                if value.contains('\n') || value.contains('\r') {
                    return Err(format!(
                        "line {line_no}: model alias {key:?} value must be a single line"
                    ));
                }
                for r in value.chars() {
                    if r.is_control() {
                        return Err(format!(
                            "line {line_no}: model alias {key:?} value contains unsupported control character 0x{:02x}",
                            r as u32
                        ));
                    }
                }
                if cfg.model_aliases.contains_key(&key) {
                    return Err(format!("line {line_no}: duplicate model alias {key:?}"));
                }
                cfg.model_aliases.insert(key, value);
            }
            Section::Terminal => {
                if key != "status" {
                    return Err(format!(
                        "line {line_no}: unknown key {key:?} under terminal"
                    ));
                }
                if seen_terminal_status {
                    return Err(format!(
                        "line {line_no}: duplicate key {key:?} under terminal"
                    ));
                }
                if !has_value || value.trim().is_empty() {
                    return Err(format!(
                        "line {line_no}: terminal.status requires a boolean value (true, 1, on, false, 0, or off)"
                    ));
                }
                let enabled = parse_bool_setting(&value)
                    .map_err(|e| format!("line {line_no}: terminal.status: {e}"))?;
                seen_terminal_status = true;
                cfg.terminal_status = Some(enabled);
            }
        }
    }

    Ok(cfg)
}

fn validate_alias_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("model alias name must not be empty or whitespace".to_string());
    }
    for r in name.chars() {
        if r.is_whitespace() {
            return Err(format!(
                "invalid model alias {name:?}: must not contain whitespace"
            ));
        }
        if r == ':' {
            return Err(format!(
                "invalid model alias {name:?}: must not contain ':'"
            ));
        }
        if r.is_control() {
            return Err(format!(
                "invalid model alias {name:?}: unsupported control character 0x{:02x}",
                r as u32
            ));
        }
    }
    Ok(())
}

fn parse_mapping_line(s: &str) -> Result<(String, String, bool), String> {
    let b0 = s.as_bytes()[0];
    if s == "---"
        || s.starts_with("--- ")
        || s.starts_with("---\t")
        || s == "..."
        || s.starts_with("... ")
        || s.starts_with("...\t")
    {
        return Err("document markers are not supported".to_string());
    }
    match b0 {
        b'%' => return Err("YAML directives are not supported".to_string()),
        b'{' | b'[' => return Err("flow collections are not supported".to_string()),
        b'&' | b'*' => return Err("anchors and aliases are not supported".to_string()),
        b'!' => return Err("tags are not supported".to_string()),
        b'|' | b'>' => return Err("multiline scalars are not supported".to_string()),
        b'@' | b'`' => return Err("unsupported YAML syntax".to_string()),
        _ => {}
    }
    if s == "-" || s.starts_with("- ") || s.starts_with("-\t") {
        return Err("sequences are not supported".to_string());
    }
    if s == "?" || s.starts_with("? ") || s.starts_with("?\t") {
        return Err("explicit mapping keys are not supported".to_string());
    }

    let (key, rest) = match b0 {
        b'\'' => {
            let (k, r) = parse_single_quoted(s)?;
            let r = r.trim_start_matches([' ', '\t']);
            let Some(after) = r.strip_prefix(':') else {
                return Err("expected ':' mapping separator after key".to_string());
            };
            if !after.is_empty() && !after.starts_with(' ') && !after.starts_with('\t') {
                return Err("expected ':' mapping separator after key".to_string());
            }
            (k, after)
        }
        b'"' => {
            let (k, r) = parse_double_quoted(s)?;
            let r = r.trim_start_matches([' ', '\t']);
            let Some(after) = r.strip_prefix(':') else {
                return Err("expected ':' mapping separator after key".to_string());
            };
            if !after.is_empty() && !after.starts_with(' ') && !after.starts_with('\t') {
                return Err("expected ':' mapping separator after key".to_string());
            }
            (k, after)
        }
        _ => {
            let sep = find_mapping_separator(s)
                .ok_or_else(|| "expected mapping entry (key: value)".to_string())?;
            (
                s[..sep].trim_end_matches([' ', '\t']).to_owned(),
                &s[sep + 1..],
            )
        }
    };

    let val_rest = rest.trim_start_matches([' ', '\t']);
    if val_rest.is_empty() || val_rest.starts_with('#') {
        return Ok((key, String::new(), false));
    }
    match val_rest.as_bytes()[0] {
        b'\'' => {
            let (v, tail) = parse_single_quoted(val_rest)?;
            check_trailing_comment(tail)?;
            return Ok((key, v, true));
        }
        b'"' => {
            let (v, tail) = parse_double_quoted(val_rest)?;
            check_trailing_comment(tail)?;
            return Ok((key, v, true));
        }
        b'|' | b'>' => return Err("multiline scalars are not supported".to_string()),
        b'{' | b'[' => return Err("flow collections are not supported".to_string()),
        b'&' | b'*' => return Err("anchors and aliases are not supported".to_string()),
        b'!' => return Err("tags are not supported".to_string()),
        b'@' | b'`' => return Err("unsupported YAML syntax".to_string()),
        _ => {}
    }
    if val_rest == "-" || val_rest.starts_with("- ") || val_rest.starts_with("-\t") {
        return Err("sequences are not supported".to_string());
    }
    if val_rest == "?"
        || val_rest.starts_with("? ")
        || val_rest.starts_with("?\t")
        || val_rest == ":"
        || val_rest.starts_with(": ")
        || val_rest.starts_with(":\t")
    {
        return Err("unsupported YAML syntax".to_string());
    }
    let val = parse_plain_value(val_rest)?;
    Ok((key, val, true))
}

fn find_mapping_separator(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    for i in 0..b.len() {
        if b[i] == b'#' && i > 0 && matches!(b[i - 1], b' ' | b'\t') {
            return None;
        }
        if b[i] == b':' && (i + 1 == b.len() || matches!(b[i + 1], b' ' | b'\t')) {
            return Some(i);
        }
    }
    None
}

pub(crate) fn check_trailing_comment(tail: &str) -> Result<(), String> {
    if tail.is_empty() {
        return Ok(());
    }
    let trimmed = tail.trim_start_matches([' ', '\t']);
    if trimmed.is_empty() || (trimmed.len() < tail.len() && trimmed.starts_with('#')) {
        return Ok(());
    }
    Err("unexpected trailing characters after quoted scalar".to_string())
}

fn parse_plain_value(s: &str) -> Result<String, String> {
    let b = s.as_bytes();
    let mut end = b.len();
    for i in 0..b.len() {
        if b[i] == b'#' && i > 0 && matches!(b[i - 1], b' ' | b'\t') {
            end = i;
            break;
        }
    }
    let val = s[..end].trim_end_matches([' ', '\t']);
    let vb = val.as_bytes();
    for i in 0..vb.len() {
        if vb[i] == b':' && (i + 1 == vb.len() || matches!(vb[i + 1], b' ' | b'\t')) {
            return Err("unexpected ':' in unquoted value; quote the value if literal".to_string());
        }
    }
    Ok(val.to_owned())
}

pub(crate) fn parse_single_quoted(s: &str) -> Result<(String, &str), String> {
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

pub(crate) fn parse_double_quoted(s: &str) -> Result<(String, &str), String> {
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
                let r = parse_hex_escape(&body[esc_idx + 1..], width)?;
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

pub(crate) fn parse_hex_escape(s: &str, width: usize) -> Result<char, String> {
    if s.len() < width {
        return Err("incomplete hex escape sequence in double-quoted scalar".to_string());
    }
    if !s.as_bytes()[..width].iter().all(u8::is_ascii_hexdigit) {
        return Err("invalid hex escape sequence in double-quoted scalar".to_string());
    }
    let v = u32::from_str_radix(&s[..width], 16)
        .map_err(|_| "invalid hex escape sequence in double-quoted scalar".to_string())?;
    char::from_u32(v)
        .ok_or_else(|| "invalid Unicode code point in double-quoted scalar".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_escape_rejects_non_ascii_utf8_without_panicking() {
        for (input, width) in [
            ("€", 2),    // 3-byte UTF-8: byte index 2 is mid-char
            ("é", 2),    // 2-byte UTF-8
            ("aé", 2),   // ASCII hex digit followed by multibyte char
            ("€€", 4),   // 4-byte boundary inside second '€'
            ("12éa", 4), // non-ASCII in \u escape
            ("€€€", 8),  // 8-byte boundary inside third '€'
            ("+1", 2),   // sign accepted by from_str_radix but not a hex digit
        ] {
            let err = parse_hex_escape(input, width).unwrap_err();
            assert!(
                err.contains("invalid hex escape sequence"),
                "unexpected error for ({input:?}, {width}): {err}"
            );
        }

        // Valid hex escapes still succeed.
        assert_eq!(parse_hex_escape("41zz", 2).unwrap(), 'A');
        assert_eq!(parse_hex_escape("0042zz", 4).unwrap(), 'B');
        assert_eq!(parse_hex_escape("00000043", 8).unwrap(), 'C');
    }

    #[test]
    fn parse_user_config_rejects_malformed_non_ascii_hex_escapes() {
        for bad in [
            "models:\n  aliases:\n    fast: \"\\x€\"\n",
            "models:\n  aliases:\n    fast: \"\\xaé\"\n",
            "models:\n  aliases:\n    fast: \"\\u€€\"\n",
            "models:\n  aliases:\n    fast: \"\\u12éa\"\n",
            "models:\n  aliases:\n    fast: \"\\U€€€\"\n",
            "models:\n  aliases:\n    fast: \"\\x+1\"\n",
        ] {
            let err = parse_user_config(bad.as_bytes()).unwrap_err();
            assert!(
                err.contains("invalid hex escape sequence"),
                "unexpected error for {bad:?}: {err}"
            );
        }

        let ok = parse_user_config(b"models:\n  aliases:\n    fast: \"\\x41\\u0042\\U00000043\"\n")
            .unwrap();
        assert_eq!(ok.model_aliases["fast"], "ABC");
    }

    #[test]
    fn parse_double_quoted_formats_unknown_non_ascii_escape_as_unicode_scalar() {
        for ch in ['é', '€', '😀'] {
            let input = format!("\"\\{ch}\"");
            let err = parse_double_quoted(&input).unwrap_err();
            assert_eq!(
                err,
                format!("unsupported escape sequence '\\{ch}' in double-quoted scalar")
            );

            let cfg = format!("models:\n  aliases:\n    fast: \"\\{ch}\"\n");
            let cfg_err = parse_user_config(cfg.as_bytes()).unwrap_err();
            assert!(
                cfg_err.contains(&format!(
                    "unsupported escape sequence '\\{ch}' in double-quoted scalar"
                )),
                "unexpected error for \\{ch}: {cfg_err}"
            );
        }
    }

    #[test]
    fn config_path_cleans_redundant_separators_and_dot_segments() {
        assert_eq!(
            config_path(Some(Path::new("/tmp//xdg/./sub/../dir/")), None),
            Some(PathBuf::from("/tmp/xdg/dir/tasks/config.yml"))
        );
        assert_eq!(
            config_path(Some(Path::new("///")), None),
            Some(PathBuf::from("/tasks/config.yml"))
        );
        assert_eq!(
            config_path(None, Some(Path::new("/tmp//home/./"))),
            Some(PathBuf::from("/tmp/home/.config/tasks/config.yml"))
        );
        assert_eq!(
            config_path(
                Some(Path::new("relative/xdg")),
                Some(Path::new("./home//dir/."))
            ),
            Some(PathBuf::from("home/dir/.config/tasks/config.yml"))
        );
        assert_eq!(
            config_path(None, Some(Path::new("../home//dir"))),
            Some(PathBuf::from("../home/dir/.config/tasks/config.yml"))
        );
    }

    #[test]
    fn load_user_config_handles_uncleaned_xdg_socket_symlink_loop_and_oversized() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        // 1. Uncleaned XDG_CONFIG_HOME produces a clean diagnostic path.
        let tmp = tempfile::TempDir::new().unwrap();
        let cfg_dir = tmp.path().join("tasks");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("config.yml"), "unknown: true\n").unwrap();
        let dirty_xdg = PathBuf::from(format!("{}//./", tmp.path().display()));
        let err = load_user_config(Some(&dirty_xdg), None).unwrap_err();
        let clean_expected = tmp.path().join("tasks").join("config.yml");
        assert!(
            err.contains(&format!("invalid config {}:", clean_expected.display())),
            "expected cleaned config path in diagnostic, got: {err}"
        );
        assert!(
            !err.contains("//") && !err.contains("/./"),
            "diagnostic should not contain uncleaned segments: {err}"
        );

        // 2. Symlink to Unix domain socket reports "not a regular file".
        let sock_tmp = tempfile::TempDir::new().unwrap();
        let sock_path = sock_tmp.path().join("s");
        let _listener = UnixListener::bind(&sock_path).unwrap();
        let sock_cfg_dir = sock_tmp.path().join("tasks");
        std::fs::create_dir_all(&sock_cfg_dir).unwrap();
        symlink(&sock_path, sock_cfg_dir.join("config.yml")).unwrap();
        let sock_err = load_user_config(Some(sock_tmp.path()), None).unwrap_err();
        assert!(
            sock_err.contains("not a regular file"),
            "expected 'not a regular file' for symlink-to-socket config, got: {sock_err}"
        );

        // 3. Symlink loop reports ELOOP ("too many levels of symbolic links"), not "not a regular file".
        let loop_tmp = tempfile::TempDir::new().unwrap();
        let loop_cfg_dir = loop_tmp.path().join("tasks");
        std::fs::create_dir_all(&loop_cfg_dir).unwrap();
        let link_a = loop_cfg_dir.join("config.yml");
        let link_b = loop_cfg_dir.join("other.yml");
        symlink(&link_b, &link_a).unwrap();
        symlink(&link_a, &link_b).unwrap();
        let loop_err = load_user_config(Some(loop_tmp.path()), None).unwrap_err();
        assert!(
            loop_err
                .to_ascii_lowercase()
                .contains("too many levels of symbolic links"),
            "expected symlink loop error, got: {loop_err}"
        );
        assert!(
            !loop_err.contains("not a regular file"),
            "symlink loop should not be mapped to 'not a regular file': {loop_err}"
        );

        // 4. Oversized config reports byte limit.
        let big_tmp = tempfile::TempDir::new().unwrap();
        let big_cfg_dir = big_tmp.path().join("tasks");
        std::fs::create_dir_all(&big_cfg_dir).unwrap();
        std::fs::write(big_cfg_dir.join("config.yml"), vec![b'#'; (1 << 20) + 1]).unwrap();
        let big_err = load_user_config(Some(big_tmp.path()), None).unwrap_err();
        assert!(
            big_err.contains("file exceeds maximum size of 1048576 bytes"),
            "expected size limit in oversized config error, got: {big_err}"
        );
    }

    #[test]
    fn format_yaml_and_scalar_quoting_cover_all_special_cases() {
        // Plain scalars that do not need quoting.
        for plain in [
            "openai/gpt-5",
            "anthropic/claude:high",
            "a#b",
            "-foo",
            "--bar",
        ] {
            assert!(!needs_yaml_quoting(plain), "should not quote {plain:?}");
            assert_eq!(format_yaml_scalar(plain), plain);
        }

        // Scalars that require quoting.
        for quoted in [
            "",
            " leading",
            "trailing ",
            "\tleading-tab",
            "trailing-tab\t",
            "#comment",
            "'single",
            "\"double",
            "|pipe",
            ">fold",
            "{flow",
            "[seq",
            "&anchor",
            "*alias",
            "!tag",
            "@at",
            "`tick",
            "%dir",
            ",comma",
            "]rbracket",
            "}rbrace",
            "-",
            "- item",
            "-\titem",
            "?",
            "?foo",
            "? key",
            "?\tkey",
            ":",
            ":foo",
            ": val",
            ":\tval",
            "---",
            "--- doc",
            "---\tdoc",
            "...",
            "... end",
            "...\tend",
            "a # comment",
            "a\t# comment",
            "trailing:",
            "mid: space",
            "mid:\ttab",
            "ctrl\x01char",
        ] {
            assert!(needs_yaml_quoting(quoted), "should quote {quoted:?}");
            let formatted = format_yaml_scalar(quoted);
            assert!(
                formatted.starts_with('"') && formatted.ends_with('"'),
                "expected quoted output for {quoted:?}, got {formatted:?}"
            );
        }

        // Every control & escape sequence in format_yaml_scalar.
        let all_escapes = "\"\\\0\x07\x08\t\n\x0b\x0c\r\x1b\x01ok";
        let formatted = format_yaml_scalar(all_escapes);
        assert_eq!(formatted, "\"\\\"\\\\\\0\\a\\b\\t\\n\\v\\f\\r\\e\\x01ok\"");
        let (decoded, rest) = parse_double_quoted(&formatted).unwrap();
        assert_eq!(decoded, all_escapes);
        assert_eq!(rest, "");

        // format_yaml empty, aliases-with-quoting, and terminal_status true/false round-trip.
        assert_eq!(UserConfig::default().format_yaml(), "");

        let mut cfg = UserConfig::default();
        cfg.model_aliases
            .insert("fast".to_string(), "openai/gpt-5".to_string());
        cfg.model_aliases
            .insert("quoted".to_string(), "provider/model # tag".to_string());
        cfg.terminal_status = Some(false);
        let yaml = cfg.format_yaml();
        assert!(
            yaml.contains("quoted: \"provider/model # tag\"\n"),
            "{yaml}"
        );
        assert!(yaml.contains("terminal:\n  status: false\n"), "{yaml}");
        assert_eq!(parse_user_config(yaml.as_bytes()).unwrap(), cfg);

        cfg.terminal_status = Some(true);
        let yaml_true = cfg.format_yaml();
        assert!(
            yaml_true.contains("terminal:\n  status: true\n"),
            "{yaml_true}"
        );
        assert_eq!(parse_user_config(yaml_true.as_bytes()).unwrap(), cfg);
    }

    #[test]
    fn resolve_model_clean_path_and_default_load_cover_edge_cases() {
        assert_eq!(clean_path(Path::new("")), PathBuf::from("."));
        assert_eq!(clean_path(Path::new(".")), PathBuf::from("."));

        assert_eq!(load_user_config(None, None).unwrap(), UserConfig::default());
        assert_eq!(
            load_user_config(Some(Path::new("")), Some(Path::new(""))).unwrap(),
            UserConfig::default()
        );

        let empty = UserConfig::default();
        assert_eq!(empty.resolve_model("openai/gpt-5"), "openai/gpt-5");
        assert!(empty.resolve_terminal_status(Some("")).unwrap());

        let mut cfg = UserConfig::default();
        cfg.model_aliases
            .insert("fast".to_string(), "openai/gpt-5".to_string());
        cfg.model_aliases
            .insert("smart".to_string(), "anthropic/claude:medium".to_string());
        cfg.model_aliases
            .insert("local".to_string(), "http://host:8080".to_string());

        assert_eq!(cfg.resolve_model("fast"), "openai/gpt-5");
        assert_eq!(cfg.resolve_model("fast:high"), "openai/gpt-5:high");
        assert_eq!(cfg.resolve_model("smart:xhigh"), "anthropic/claude:xhigh");
        assert_eq!(cfg.resolve_model("local:low"), "http://host:8080:low");
        assert_eq!(cfg.resolve_model("unknown:high"), "unknown:high");
        assert_eq!(cfg.resolve_model("unknown"), "unknown");
    }

    #[test]
    fn parse_user_config_covers_section_indentation_and_validation_errors() {
        // Invalid UTF-8 line numbering.
        assert_eq!(
            parse_user_config(b"\xff\n").unwrap_err(),
            "line 1: invalid UTF-8"
        );
        assert_eq!(
            parse_user_config(b"models:\n  \xff\n").unwrap_err(),
            "line 2: invalid UTF-8"
        );

        // Section transitions returning to Root at indent 0.
        let both = parse_user_config(b"models:\nterminal:\n  status: false\n").unwrap();
        assert_eq!(both.terminal_status, Some(false));
        let rev = parse_user_config(
            b"terminal:\n  status: true\nmodels:\n  aliases:\n    \"fast\": 'openai/gpt-5' # ok\n",
        )
        .unwrap();
        assert_eq!(rev.terminal_status, Some(true));
        assert_eq!(rev.model_aliases["fast"], "openai/gpt-5");

        // Error matrix for sections, indentation, duplicates, and validation.
        for (input, want) in [
            ("  models:\n", "unexpected indentation"),
            (
                "models:\n  aliases:\n    a: b\n  other:\n",
                "unknown key \"other\" under models",
            ),
            (
                "models:\n  aliases:\n    a: b\n  aliases:\n",
                "duplicate key \"aliases\" under models",
            ),
            (
                "models:\n  aliases:\n    a: b\n c: d\n",
                "inconsistent indentation",
            ),
            (
                "models:\n  aliases:\n    a: b\n     c: d\n",
                "inconsistent indentation",
            ),
            ("models:\n  a:\n   b:\n", "unknown key \"a\" under models"),
            (
                "terminal:\n  status: true\n   other: false\n",
                "inconsistent indentation",
            ),
            ("models:\nmodels:\n", "duplicate key \"models\""),
            ("models: scalar\n", "\"models\" must be a mapping"),
            ("terminal:\nterminal:\n", "duplicate key \"terminal\""),
            ("terminal: scalar\n", "\"terminal\" must be a mapping"),
            (
                "models:\n  aliases: scalar\n",
                "\"aliases\" must be a mapping",
            ),
            (
                "terminal:\n  other: true\n",
                "unknown key \"other\" under terminal",
            ),
            (
                "terminal:\n  status: true\n  status: false\n",
                "duplicate key \"status\" under terminal",
            ),
            ("terminal:\n  status:\n", "requires a boolean value"),
            ("models:\n  aliases:\n    a:\n", "requires a nonempty value"),
            (
                "models:\n  aliases:\n    a: \"   \"\n",
                "requires a nonempty value",
            ),
            (
                "models:\n  aliases:\n    a: \"line1\\nline2\"\n",
                "must be a single line",
            ),
            (
                "models:\n  aliases:\n    a: \"line1\\rline2\"\n",
                "must be a single line",
            ),
            (
                "models:\n  aliases:\n    a: \"bad\\x01ctrl\"\n",
                "unsupported control character",
            ),
            (
                "models:\n  aliases:\n    \"\": val\n",
                "must not be empty or whitespace",
            ),
            (
                "models:\n  aliases:\n    \"a b\": val\n",
                "must not contain whitespace",
            ),
            (
                "models:\n  aliases:\n    \"a\\x01b\": val\n",
                "unsupported control character",
            ),
        ] {
            let err = parse_user_config(input.as_bytes()).unwrap_err();
            assert!(
                err.contains(want),
                "input={input:?}: expected {want:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn parse_mapping_line_and_scalar_parsers_cover_escapes_and_errors() {
        // Unsupported key-leading YAML constructs.
        for (line, want) in [
            ("%YAML 1.2", "YAML directives are not supported"),
            ("{a: 1}", "flow collections are not supported"),
            ("[1, 2]", "flow collections are not supported"),
            ("&anchor key: val", "anchors and aliases are not supported"),
            ("*alias: val", "anchors and aliases are not supported"),
            ("!tag key: val", "tags are not supported"),
            ("| block", "multiline scalars are not supported"),
            ("> folded", "multiline scalars are not supported"),
            ("@reserved: val", "unsupported YAML syntax"),
            ("`reserved: val", "unsupported YAML syntax"),
            ("? explicit", "explicit mapping keys are not supported"),
            ("no_colon_here", "expected mapping entry"),
            ("key # : hidden", "expected mapping entry"),
            ("'k' missing", "expected ':' mapping separator"),
            ("'k':nospace", "expected ':' mapping separator"),
            ("\"k\" missing", "expected ':' mapping separator"),
            ("\"k\":nospace", "expected ':' mapping separator"),
            // Value-position rejections.
            ("k: |", "multiline scalars are not supported"),
            ("k: >", "multiline scalars are not supported"),
            ("k: &anc", "anchors and aliases are not supported"),
            ("k: *ali", "anchors and aliases are not supported"),
            ("k: !tag", "tags are not supported"),
            ("k: @foo", "unsupported YAML syntax"),
            ("k: `foo", "unsupported YAML syntax"),
            ("k: - item", "sequences are not supported"),
            ("k: ? what", "unsupported YAML syntax"),
            ("k: : what", "unsupported YAML syntax"),
            ("k: a: b", "unexpected ':' in unquoted value"),
            ("k: trailing:", "unexpected ':' in unquoted value"),
            ("k: \"val\"extra", "unexpected trailing characters"),
            ("k: 'val' extra", "unexpected trailing characters"),
            ("k: 'unterminated", "unterminated single-quoted scalar"),
            ("k: \"unterminated", "unterminated double-quoted scalar"),
            ("k: \"trailing-slash\\", "unterminated escape sequence"),
            ("k: \"\\q\"", "unsupported escape sequence"),
            ("k: \"\\x1", "incomplete hex escape sequence"),
            ("k: \"\\u12", "incomplete hex escape sequence"),
            ("k: \"\\U1234", "incomplete hex escape sequence"),
            ("k: \"\\uD800\"", "invalid Unicode code point"),
            ("k: \"\\U00110000\"", "invalid Unicode code point"),
        ] {
            let err = parse_mapping_line(line).unwrap_err();
            assert!(
                err.contains(want),
                "line={line:?}: expected {want:?}, got {err:?}"
            );
        }

        // Single-quoted doubled apostrophe & trailing comment; plain inline comment.
        assert_eq!(
            parse_mapping_line("k: 'it''s fine' # comment").unwrap(),
            ("k".to_string(), "it's fine".to_string(), true)
        );
        assert_eq!(
            parse_mapping_line("k: plain-val # inline comment").unwrap(),
            ("k".to_string(), "plain-val".to_string(), true)
        );
        // Double-quoted space, slash, and tab-after-backslash escapes.
        let (decoded, tail) = parse_double_quoted("\"\\/\\ \\\t\"").unwrap();
        assert_eq!(decoded, "/ \t");
        assert_eq!(tail, "");
    }

    #[test]
    fn parse_user_config_yaml_edge_cases_and_roundtrip() {
        let raw = b"# comment\nmodels:\n  aliases:\n    'sonnet': \"anthropic/claude:high\" # trailing\n    fast: provider/mini\nterminal:\n  status: true\n";
        let cfg = parse_user_config(raw).unwrap();
        assert_eq!(cfg.model_aliases["sonnet"], "anthropic/claude:high");
        assert_eq!(cfg.model_aliases["fast"], "provider/mini");
        assert_eq!(cfg.terminal_status, Some(true));
        let formatted = cfg.format_yaml();
        let reparsed = parse_user_config(formatted.as_bytes()).unwrap();
        assert_eq!(cfg, reparsed);

        // Reject tabs, unknown root keys, duplicate alias keys, sequences, flow collections,
        // unquoted colons in keys, invalid booleans, and YAML document markers.
        for bad in [
            "models:\n\taliases:\n",
            "unknown: 1\n",
            "models:\n  aliases:\n    a: 1\n    a: 2\n",
            "models:\n  - item\n",
            "models: {}\n",
            "models:\n  aliases:\n    bad:name: val\n",
            "terminal:\n  status: maybe\n",
            "---\nmodels:\n",
        ] {
            assert!(
                parse_user_config(bad.as_bytes()).is_err(),
                "should reject: {bad:?}"
            );
        }
    }
}
