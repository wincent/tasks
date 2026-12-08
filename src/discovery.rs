use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::config::parse::{EventRef, Events};
use gix::discover::upwards::Options as UpwardsOptions;
use gix::glob::wildmatch;

use crate::safe_fs::{
    FileIdentity, MAX_COMMONDIR_BYTES, MAX_CONFIG_BYTES, MAX_HEAD_BYTES, SafeFsError,
    path_owned_by_current_user, read_bounded_regular_file,
};

const MAX_INCLUDE_DEPTH: usize = 10;
const MAX_VISITED_RECORDS: usize = 50_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigRecord {
    /// Canonical key: lowercase section, case-preserving subsection (if any),
    /// lowercase variable name (e.g. `safe.directory`, `remote.origin.url`).
    pub key: String,
    /// `None` represents a valueless/implicit boolean key (`[sec]\nkey`),
    /// `Some("")` represents an explicitly empty value (`key =`).
    pub value: Option<String>,
    /// Originating file path for resolving relative includes (`None` for command scope).
    pub origin: Option<PathBuf>,
    pub scope: ConfigScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigScope {
    System,
    Global,
    Local,
    Worktree,
    Command,
}

#[derive(Debug, Clone, Default)]
pub struct DiscoveryEnv {
    pub home: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub git_config_global: Option<PathBuf>,
    pub git_config_system: Option<PathBuf>,
    pub git_config_nosystem: bool,
    pub git_config_parameters: Option<String>,
    pub git_config_count: Option<String>,
    pub git_config_entries: Vec<(Option<String>, Option<String>)>,
    pub git_ceiling_directories: Option<String>,
    pub git_discovery_across_filesystem: Option<String>,
}

impl DiscoveryEnv {
    pub fn from_process_env() -> Self {
        let count_raw = std::env::var("GIT_CONFIG_COUNT").ok();
        let mut entries = Vec::new();
        if let Some(ref raw) = count_raw {
            if let Ok(n) = raw.parse::<usize>() {
                for i in 0..n {
                    let k = std::env::var(format!("GIT_CONFIG_KEY_{i}")).ok();
                    let v = std::env::var(format!("GIT_CONFIG_VALUE_{i}")).ok();
                    let missing = k.is_none() || v.is_none();
                    entries.push((k, v));
                    if missing {
                        break;
                    }
                }
            }
        }
        Self {
            home: std::env::var_os("HOME").map(PathBuf::from),
            xdg_config_home: std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
            git_config_global: std::env::var_os("GIT_CONFIG_GLOBAL").map(PathBuf::from),
            git_config_system: std::env::var_os("GIT_CONFIG_SYSTEM").map(PathBuf::from),
            git_config_nosystem: matches!(
                std::env::var("GIT_CONFIG_NOSYSTEM").ok().as_deref(),
                Some("1" | "true" | "yes" | "on")
            ),
            git_config_parameters: std::env::var("GIT_CONFIG_PARAMETERS").ok(),
            git_config_count: count_raw,
            git_config_entries: entries,
            git_ceiling_directories: std::env::var("GIT_CEILING_DIRECTORIES").ok(),
            git_discovery_across_filesystem: std::env::var("GIT_DISCOVERY_ACROSS_FILESYSTEM").ok(),
        }
    }
}

pub type OwnerCheckFn<'a> = &'a dyn Fn(&Path) -> std::io::Result<bool>;
pub type BeforeOpenHookFn<'a> = &'a dyn Fn(&Path, &Path) -> Result<(), String>;

#[derive(Default)]
pub struct OpenHooks<'a> {
    /// Override ownership check (used in tests to simulate foreign-owned repos without root).
    pub owner_check: Option<OwnerCheckFn<'a>>,
    /// Runs between preflight validation and `gix::ThreadSafeRepository::open_opts`
    /// to deterministically test discovery-to-open swap races.
    pub before_open: Option<BeforeOpenHookFn<'a>>,
}

#[derive(Debug)]
pub struct OpenedRepository {
    pub repo: gix::Repository,
    pub git_dir: PathBuf,
    pub common_dir: PathBuf,
    pub work_dir: Option<PathBuf>,
    pub via_dot_git: bool,
    pub effective_records: Vec<ConfigRecord>,
}

/// Canonicalize a Git config key (`section[.subsection].var`): section and
/// variable names are ASCII-lowercased; subsection preserves case.
pub fn canonical_config_key(raw: &str) -> Option<String> {
    let first_dot = raw.find('.')?;
    let last_dot = raw.rfind('.')?;
    let section = &raw[..first_dot];
    let var = &raw[last_dot + 1..];
    if section.is_empty() || var.is_empty() {
        return None;
    }
    if !section
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    if !var.as_bytes()[0].is_ascii_alphabetic()
        || !var.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    if first_dot == last_dot {
        Some(format!(
            "{}.{}",
            section.to_ascii_lowercase(),
            var.to_ascii_lowercase()
        ))
    } else {
        let subsection = &raw[first_dot + 1..last_dot];
        if subsection.contains('\n') || subsection.contains('\0') {
            return None;
        }
        Some(format!(
            "{}.{}.{}",
            section.to_ascii_lowercase(),
            subsection,
            var.to_ascii_lowercase()
        ))
    }
}

/// Parse Git config bytes strictly in memory using `gix_config::parse::Events`
/// without EVER touching disk or following `[include]` / `[includeIf]`.
/// Rejects NUL bytes and redacts parser errors so untrusted repo files cannot
/// leak arbitrary file contents through error diagnostics.
pub fn parse_config_bytes_safe(
    data: &[u8],
    origin: Option<PathBuf>,
    scope: ConfigScope,
) -> Result<Vec<ConfigRecord>, String> {
    if data.contains(&0) {
        return Err("cannot parse Git configuration containing NUL".to_string());
    }
    let input = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data);
    let events = Events::from_bytes(input, None)
        .map_err(|_| "cannot parse Git configuration".to_string())?;
    let mut records = Vec::new();

    for section in events.sections() {
        let (sec_name, subsection) = match section.header() {
            EventRef::SectionHeader {
                name,
                subsection_name,
                ..
            } => (
                name.to_str()
                    .map_err(|_| "cannot parse Git configuration".to_string())?
                    .to_ascii_lowercase(),
                match subsection_name {
                    Some(sub) => Some(
                        sub.to_str()
                            .map_err(|_| "cannot parse Git configuration".to_string())?
                            .to_owned(),
                    ),
                    None => None,
                },
            ),
            _ => continue,
        };

        let mut current_var: Option<String> = None;
        let mut saw_sep = false;
        let mut val_buf = Vec::<u8>::new();
        let mut has_val_parts = false;

        let flush = |records: &mut Vec<ConfigRecord>,
                     current_var: &mut Option<String>,
                     saw_sep: &mut bool,
                     val_buf: &mut Vec<u8>,
                     has_val_parts: &mut bool|
         -> Result<(), String> {
            if let Some(var) = current_var.take() {
                let key = match &subsection {
                    Some(sub) => format!("{sec_name}.{sub}.{var}"),
                    None => format!("{sec_name}.{var}"),
                };
                let value = if *saw_sep {
                    let normalized = if *has_val_parts {
                        gix::config::value::normalize(val_buf.as_bstr())
                    } else {
                        std::borrow::Cow::Borrowed(BStr::new(b""))
                    };
                    let s = std::str::from_utf8(normalized.as_ref())
                        .map_err(|_| "cannot parse Git configuration".to_string())?
                        .to_owned();
                    Some(s)
                } else {
                    None
                };
                records.push(ConfigRecord {
                    key,
                    value,
                    origin: origin.clone(),
                    scope,
                });
            }
            *saw_sep = false;
            val_buf.clear();
            *has_val_parts = false;
            Ok(())
        };

        for ev in section.body() {
            match ev {
                EventRef::SectionValueName(name) => {
                    flush(
                        &mut records,
                        &mut current_var,
                        &mut saw_sep,
                        &mut val_buf,
                        &mut has_val_parts,
                    )?;
                    let var = name
                        .to_str()
                        .map_err(|_| "cannot parse Git configuration".to_string())?
                        .to_ascii_lowercase();
                    current_var = Some(var);
                }
                EventRef::KeyValueSeparator => {
                    saw_sep = true;
                }
                EventRef::Value(v) | EventRef::ValueNotDone(v) | EventRef::ValueDone(v) => {
                    val_buf.extend_from_slice(v.as_ref());
                    has_val_parts = true;
                }
                _ => {}
            }
        }
        flush(
            &mut records,
            &mut current_var,
            &mut saw_sep,
            &mut val_buf,
            &mut has_val_parts,
        )?;
    }

    Ok(records)
}

/// Parse `GIT_CONFIG_PARAMETERS` (Git's single-quoted format; unsupported by `gix-config`!).
/// Supports both old format (`'key=value'`, `'key'`) and new format (`'key'='value'`, `'key'=`).
pub fn parse_git_config_parameters(raw: &str) -> Result<Vec<ConfigRecord>, String> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let first = parse_sq_token(bytes, &mut i)?;
        if i < bytes.len() && bytes[i] == b'=' {
            // New format: 'key'='value' or 'key'= (valueless nil!)
            i += 1;
            let key = canonical_config_key(&first)
                .ok_or_else(|| "invalid GIT_CONFIG_PARAMETERS key".to_string())?;
            let value = if i < bytes.len() && bytes[i] == b'\'' {
                Some(parse_sq_token(bytes, &mut i)?)
            } else if i == bytes.len() || bytes[i].is_ascii_whitespace() {
                None
            } else {
                return Err("malformed GIT_CONFIG_PARAMETERS value".to_string());
            };
            out.push(ConfigRecord {
                key,
                value,
                origin: None,
                scope: ConfigScope::Command,
            });
        } else {
            // Old format: 'key=value' or 'key'
            if i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                return Err("malformed GIT_CONFIG_PARAMETERS entry".to_string());
            }
            if let Some(eq) = first.find('=') {
                let key = canonical_config_key(&first[..eq])
                    .ok_or_else(|| "invalid GIT_CONFIG_PARAMETERS key".to_string())?;
                out.push(ConfigRecord {
                    key,
                    value: Some(first[eq + 1..].to_owned()),
                    origin: None,
                    scope: ConfigScope::Command,
                });
            } else {
                let key = canonical_config_key(&first)
                    .ok_or_else(|| "invalid GIT_CONFIG_PARAMETERS key".to_string())?;
                out.push(ConfigRecord {
                    key,
                    value: None,
                    origin: None,
                    scope: ConfigScope::Command,
                });
            }
        }
    }
    Ok(out)
}

fn parse_sq_token(bytes: &[u8], i: &mut usize) -> Result<String, String> {
    if *i >= bytes.len() || bytes[*i] != b'\'' {
        return Err("malformed GIT_CONFIG_PARAMETERS quote".to_string());
    }
    *i += 1;
    let mut buf = Vec::new();
    while *i < bytes.len() {
        let b = bytes[*i];
        if b == b'\'' {
            *i += 1;
            // Handle escaped single quote: '\'' or \!
            if *i + 1 < bytes.len()
                && bytes[*i] == b'\\'
                && (bytes[*i + 1] == b'\'' || bytes[*i + 1] == b'!')
            {
                buf.push(bytes[*i + 1]);
                *i += 2;
                if *i < bytes.len() && bytes[*i] == b'\'' {
                    *i += 1;
                    continue;
                }
                return Err("malformed GIT_CONFIG_PARAMETERS escape".to_string());
            }
            if buf.contains(&0) {
                return Err("cannot parse Git configuration containing NUL".to_string());
            }
            return String::from_utf8(buf)
                .map_err(|_| "invalid UTF-8 in GIT_CONFIG_PARAMETERS".to_string());
        }
        buf.push(b);
        *i += 1;
    }
    Err("unterminated GIT_CONFIG_PARAMETERS quote".to_string())
}

pub fn parse_git_config_count(env: &DiscoveryEnv) -> Result<Vec<ConfigRecord>, String> {
    let Some(ref raw_count) = env.git_config_count else {
        return Ok(Vec::new());
    };
    if raw_count.is_empty() {
        return Ok(Vec::new());
    }
    let count: usize = raw_count
        .parse()
        .map_err(|_| "GIT_CONFIG_COUNT must be a non-negative integer".to_string())?;
    let mut out = Vec::new();
    for i in 0..count {
        let (k, v) = env
            .git_config_entries
            .get(i)
            .ok_or_else(|| format!("missing GIT_CONFIG_KEY_{i}"))?;
        let key_raw = k
            .as_deref()
            .ok_or_else(|| format!("missing GIT_CONFIG_KEY_{i}"))?;
        let val_raw = v
            .as_deref()
            .ok_or_else(|| format!("missing GIT_CONFIG_VALUE_{i}"))?;
        if key_raw.contains('\0') || val_raw.contains('\0') {
            return Err("cannot parse Git configuration containing NUL".to_string());
        }
        let key =
            canonical_config_key(key_raw).ok_or_else(|| format!("invalid GIT_CONFIG_KEY_{i}"))?;
        out.push(ConfigRecord {
            key,
            value: Some(val_raw.to_owned()),
            origin: None,
            scope: ConfigScope::Command,
        });
    }
    Ok(out)
}

pub fn expand_config_path(raw: &str, home: Option<&Path>) -> Result<PathBuf, String> {
    if raw == "~" || raw.starts_with("~/") {
        let h = home.ok_or_else(|| "HOME is unset for '~' configuration path".to_string())?;
        if raw == "~" {
            Ok(h.to_path_buf())
        } else {
            Ok(h.join(&raw[2..]))
        }
    } else {
        Ok(PathBuf::from(raw))
    }
}

fn resolve_include_path(
    raw: Option<&str>,
    origin: Option<&Path>,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    let value = raw.ok_or_else(|| "include.path requires a value".to_string())?;
    if value.is_empty() {
        return Err("include.path cannot be empty".to_string());
    }
    if value.starts_with("~/") || value == "~" {
        return expand_config_path(value, home);
    }
    let p = Path::new(value);
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else if let Some(orig) = origin {
        Ok(orig.parent().unwrap_or_else(|| Path::new("/")).join(p))
    } else {
        Err("relative command Git include.path has no originating configuration file".to_string())
    }
}

#[derive(Debug, Clone)]
pub struct IncludeContext<'a> {
    pub git_dir: Option<&'a Path>,
    pub raw_git_dir: Option<&'a Path>,
    pub branch: Option<&'a str>,
    pub home: Option<&'a Path>,
    /// When true, repo-dependent conditional includes (`gitdir:`, `onbranch:`, `hasconfig:`)
    /// are NOT active (protected pre-open policy pass).
    pub protected_only: bool,
}

struct EvalBudget {
    visited_records: usize,
}

/// Evaluates `records` and recursively expands `[include]` / `[includeIf]`
/// strictly through `read_bounded_regular_file` (`O_NONBLOCK`, size-capped,
/// `O_NOFOLLOW` for repo configs) and `parse_config_bytes_safe` (in-memory,
/// NUL-checked, redacted errors).
pub fn evaluate_records_with_includes(
    initial: &[ConfigRecord],
    ctx: &IncludeContext<'_>,
    allow_missing: bool,
    reject_command_safe_dir: bool,
) -> Result<Vec<ConfigRecord>, String> {
    let mut out = Vec::new();
    let mut remote_urls: Vec<String> = Vec::new();
    let mut budget = EvalBudget { visited_records: 0 };
    eval_slice(
        initial,
        ctx,
        0,
        allow_missing,
        reject_command_safe_dir,
        &mut remote_urls,
        &mut budget,
        &mut out,
    )?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn eval_slice(
    records: &[ConfigRecord],
    ctx: &IncludeContext<'_>,
    depth: usize,
    allow_missing: bool,
    reject_command_safe_dir: bool,
    remote_urls: &mut Vec<String>,
    budget: &mut EvalBudget,
    out: &mut Vec<ConfigRecord>,
) -> Result<(), String> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err("Git configuration include depth exceeded limit".to_string());
    }
    for rec in records {
        budget.visited_records += 1;
        if budget.visited_records > MAX_VISITED_RECORDS {
            return Err("Git configuration include expansion exceeded record limit".to_string());
        }
        if reject_command_safe_dir
            && rec.scope == ConfigScope::Command
            && rec.key == "safe.directory"
        {
            return Err(
                "command-scope safe.directory is unsupported; configure safe.directory in global or system Git configuration"
                    .to_string(),
            );
        }
        if is_remote_url_key(&rec.key) {
            if let Some(ref url) = rec.value {
                remote_urls.push(url.clone());
            }
        }
        out.push(rec.clone());

        if rec.key == "include.path" {
            let target =
                resolve_include_path(rec.value.as_deref(), rec.origin.as_deref(), ctx.home)?;
            let included = load_included_file(&target, rec.scope, allow_missing)?;
            if !included.is_empty() {
                eval_slice(
                    &included,
                    ctx,
                    depth + 1,
                    allow_missing,
                    reject_command_safe_dir,
                    remote_urls,
                    budget,
                    out,
                )?;
            }
        } else if let Some(cond) = rec
            .key
            .strip_prefix("includeif.")
            .and_then(|rest| rest.strip_suffix(".path"))
        {
            if ctx.protected_only {
                continue;
            }
            if condition_matches(cond, rec.origin.as_deref(), ctx, remote_urls)? {
                let target =
                    resolve_include_path(rec.value.as_deref(), rec.origin.as_deref(), ctx.home)?;
                let included = load_included_file(&target, rec.scope, allow_missing)?;
                if !included.is_empty() {
                    eval_slice(
                        &included,
                        ctx,
                        depth + 1,
                        allow_missing,
                        reject_command_safe_dir,
                        remote_urls,
                        budget,
                        out,
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn is_remote_url_key(key: &str) -> bool {
    if let Some(rest) = key.strip_prefix("remote.") {
        if let Some(sub) = rest.strip_suffix(".url") {
            return !sub.is_empty();
        }
    }
    false
}

fn load_included_file(
    path: &Path,
    scope: ConfigScope,
    allow_missing: bool,
) -> Result<Vec<ConfigRecord>, String> {
    let no_follow = matches!(scope, ConfigScope::Local | ConfigScope::Worktree);
    match read_bounded_regular_file(path, no_follow, MAX_CONFIG_BYTES) {
        Ok((bytes, _)) => parse_config_bytes_safe(&bytes, Some(path.to_path_buf()), scope),
        Err(SafeFsError::NotFound) if allow_missing => Ok(Vec::new()),
        Err(SafeFsError::NotRegularFile) => {
            Err("cannot read non-regular Git configuration include".to_string())
        }
        Err(SafeFsError::TooLarge(_)) => {
            Err("cannot read oversized Git configuration include".to_string())
        }
        Err(_) => Err("cannot read ordinary Git configuration".to_string()),
    }
}

fn condition_matches(
    condition: &str,
    origin: Option<&Path>,
    ctx: &IncludeContext<'_>,
    remote_urls: &[String],
) -> Result<bool, String> {
    if let Some(pat) = condition.strip_prefix("gitdir:") {
        return Ok(gitdir_matches(pat, origin, ctx, false));
    }
    if let Some(pat) = condition.strip_prefix("gitdir/i:") {
        return Ok(gitdir_matches(pat, origin, ctx, true));
    }
    if let Some(pat) = condition.strip_prefix("onbranch:") {
        let Some(branch) = ctx.branch else {
            return Ok(false);
        };
        let short = branch.strip_prefix("refs/heads/").unwrap_or(branch);
        let pattern = if pat.ends_with('/') {
            format!("{pat}**")
        } else {
            pat.to_owned()
        };
        return Ok(wildmatch(
            pattern.as_bytes().as_bstr(),
            short.as_bytes().as_bstr(),
            wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
        ));
    }
    if let Some(rest) = condition.strip_prefix("hasconfig:") {
        if let Some(val_glob) = rest.strip_prefix("remote.*.url:") {
            for url in remote_urls {
                if wildmatch(
                    val_glob.as_bytes().as_bstr(),
                    url.as_bytes().as_bstr(),
                    wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
                ) {
                    return Ok(true);
                }
            }
        }
        return Ok(false);
    }
    Ok(false)
}

fn gitdir_matches(
    raw_pat: &str,
    origin: Option<&Path>,
    ctx: &IncludeContext<'_>,
    ignore_case: bool,
) -> bool {
    let mut pat = if let Some(rest) = raw_pat.strip_prefix("~/") {
        match ctx.home {
            Some(h) => format!("{}/{}", slash_path(h), rest),
            None => return false,
        }
    } else if let Some(rest) = raw_pat.strip_prefix("./") {
        match origin.and_then(Path::parent) {
            Some(dir) => format!("{}/{}", slash_path(dir), rest),
            None => return false,
        }
    } else if raw_pat.starts_with('/') {
        raw_pat.to_owned()
    } else {
        format!("**/{raw_pat}")
    };
    if pat.ends_with('/') {
        pat.push_str("**");
    }
    let mut mode = wildmatch::Mode::NO_MATCH_SLASH_LITERAL;
    if ignore_case {
        mode |= wildmatch::Mode::IGNORE_CASE;
    }
    let check = |dir: &Path| {
        let mut s = slash_path(dir);
        if !s.ends_with('/') {
            s.push('/');
        }
        let s_no_slash = s.trim_end_matches('/');
        wildmatch(pat.as_bytes().as_bstr(), s.as_bytes().as_bstr(), mode)
            || wildmatch(
                pat.as_bytes().as_bstr(),
                s_no_slash.as_bytes().as_bstr(),
                mode,
            )
    };
    ctx.git_dir.is_some_and(check) || ctx.raw_git_dir.is_some_and(check)
}

fn slash_path(p: &Path) -> String {
    let cleaned = lexically_clean(p);
    cleaned.to_string_lossy().replace('\\', "/")
}

fn is_dev_null_path(path: &Path) -> bool {
    lexically_clean(path) == Path::new("/dev/null")
}

pub fn lexically_clean(path: &Path) -> PathBuf {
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

pub fn parse_git_bool(value: Option<&str>) -> Result<bool, String> {
    match value {
        None => Ok(true),
        Some(v) => match v.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Ok(true),
            "false" | "no" | "off" | "0" | "" => Ok(false),
            _ => Err("invalid boolean configuration value".to_string()),
        },
    }
}

pub fn safe_directory_allows(values: &[Option<String>], candidates: &[PathBuf]) -> bool {
    let normalized: Vec<String> = candidates
        .iter()
        .map(|c| {
            let resolved = std::fs::canonicalize(c).unwrap_or_else(|_| lexically_clean(c));
            slash_path(&resolved)
        })
        .collect();
    if normalized.is_empty() {
        return false;
    }
    let mut allowed = false;
    for val in values {
        let Some(entry_raw) = val.as_deref() else {
            continue;
        };
        if entry_raw.is_empty() {
            allowed = false;
            continue;
        }
        if entry_raw == "*" {
            allowed = true;
            continue;
        }
        let entry = entry_raw
            .strip_prefix("%(prefix)/")
            .map(|rest| format!("/{rest}"))
            .unwrap_or_else(|| entry_raw.to_owned());
        if let Some(prefix_raw) = entry.strip_suffix("/*") {
            let prefix = if prefix_raw.is_empty() {
                "/"
            } else {
                prefix_raw
            };
            for form in path_forms(Path::new(prefix)) {
                for cand in &normalized {
                    if cand == &form
                        || (form == "/" && cand.starts_with('/'))
                        || cand.starts_with(&format!("{form}/"))
                    {
                        allowed = true;
                    }
                }
            }
            continue;
        }
        for form in path_forms(Path::new(&entry)) {
            for cand in &normalized {
                if cand == &form {
                    allowed = true;
                }
            }
        }
    }
    allowed
}

fn path_forms(p: &Path) -> Vec<String> {
    let cleaned = slash_path(p);
    let mut forms = vec![cleaned.clone()];
    if let Ok(resolved) = std::fs::canonicalize(p) {
        let norm = slash_path(&resolved);
        if norm != cleaned {
            forms.push(norm);
        }
    }
    forms
}

fn git_directory_safe_candidates(resolved_git_dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![resolved_git_dir.to_path_buf()];
    if resolved_git_dir.file_name().and_then(|n| n.to_str()) == Some(".git") {
        if let Some(parent) = resolved_git_dir.parent() {
            out.push(parent.to_path_buf());
        }
    }
    out
}

fn is_implicit_git_directory(path: &Path) -> bool {
    let s = slash_path(path);
    path.file_name().and_then(|n| n.to_str()) == Some(".git")
        || s.contains("/.git/worktrees/")
        || s.contains("/.git/modules/")
}

fn default_xdg_git_file(env: &DiscoveryEnv, filename: &str) -> Option<PathBuf> {
    match &env.xdg_config_home {
        Some(xdg) if !xdg.as_os_str().is_empty() && xdg.is_absolute() => {
            Some(xdg.join("git").join(filename))
        }
        _ => env
            .home
            .as_ref()
            .filter(|h| !h.as_os_str().is_empty())
            .map(|h| h.join(".config").join("git").join(filename)),
    }
}

/// Load raw system, XDG, and global Git config records (without expanding includes)
/// following Git's exact precedence:
/// 1. System config (`GIT_CONFIG_SYSTEM`, or `/etc/gitconfig` when unset and `!GIT_CONFIG_NOSYSTEM`)
/// 2. Global config: if `GIT_CONFIG_GLOBAL` is set, read only that file (or none if empty);
///    otherwise read XDG (`$XDG_CONFIG_HOME/git/config` or `$HOME/.config/git/config`)
///    followed by `$HOME/.gitconfig`.
pub fn load_system_and_global_records(env: &DiscoveryEnv) -> Result<Vec<ConfigRecord>, String> {
    let mut file_records = Vec::new();
    // 1. System config
    if !env.git_config_nosystem {
        let sys_path = match &env.git_config_system {
            Some(p) if p.as_os_str().is_empty() => None,
            Some(p) => Some(p.clone()),
            None => Some(PathBuf::from("/etc/gitconfig")),
        };
        if let Some(sys) = sys_path {
            file_records.extend(load_included_file(&sys, ConfigScope::System, true)?);
        }
    }
    // 2. Global config (GIT_CONFIG_GLOBAL overrides both XDG and ~/.gitconfig)
    if let Some(ref g) = env.git_config_global {
        if !g.as_os_str().is_empty() && !is_dev_null_path(g) {
            file_records.extend(load_included_file(g, ConfigScope::Global, true)?);
        }
    } else {
        if let Some(xp) = default_xdg_git_file(env, "config") {
            file_records.extend(load_included_file(&xp, ConfigScope::Global, true)?);
        }
        if let Some(ref home) = env.home {
            if !home.as_os_str().is_empty() {
                file_records.extend(load_included_file(
                    &home.join(".gitconfig"),
                    ConfigScope::Global,
                    true,
                )?);
            }
        }
    }
    Ok(file_records)
}

struct ProtectedConfig {
    protected_records: Vec<ConfigRecord>,
    raw_file_records: Vec<ConfigRecord>,
    raw_cmd_records: Vec<ConfigRecord>,
}

fn load_protected_config_parts(env: &DiscoveryEnv) -> Result<ProtectedConfig, String> {
    let raw_file_records = load_system_and_global_records(env)?;

    // Command scope: GIT_CONFIG_COUNT first, then GIT_CONFIG_PARAMETERS (matching Git precedence).
    let mut raw_cmd_records = parse_git_config_count(env)?;
    if let Some(ref params) = env.git_config_parameters {
        if !params.is_empty() {
            raw_cmd_records.extend(parse_git_config_parameters(params)?);
        }
    }

    let protected_ctx = IncludeContext {
        git_dir: None,
        raw_git_dir: None,
        branch: None,
        home: env.home.as_deref(),
        protected_only: true,
    };

    // Validate command-scope records immediately (even before discovery!) so
    // command-scope safe.directory or malformed command includes fail before any FS access.
    let expanded_cmd =
        evaluate_records_with_includes(&raw_cmd_records, &protected_ctx, true, true)?;
    let mut protected_records =
        evaluate_records_with_includes(&raw_file_records, &protected_ctx, true, false)?;
    protected_records.extend(expanded_cmd);

    Ok(ProtectedConfig {
        protected_records,
        raw_file_records,
        raw_cmd_records,
    })
}

/// Load system, global, and command-scope protected configuration records BEFORE
/// touching any repository path. Rejects command-scope `safe.directory` up front.
pub fn load_protected_config(
    env: &DiscoveryEnv,
) -> Result<(Vec<ConfigRecord>, Vec<ConfigRecord>), String> {
    let parts = load_protected_config_parts(env)?;
    let expanded_cmd = parts
        .protected_records
        .iter()
        .filter(|r| r.scope == ConfigScope::Command)
        .cloned()
        .collect();
    Ok((parts.protected_records, expanded_cmd))
}

fn parse_discovery_across_fs(raw: Option<&str>) -> Result<bool, String> {
    match raw.map(|s| s.to_ascii_lowercase()).as_deref() {
        None | Some("" | "0" | "false" | "no" | "off") => Ok(false),
        Some("1" | "true" | "yes" | "on") => Ok(true),
        _ => Err("GIT_DISCOVERY_ACROSS_FILESYSTEM must be a boolean".to_string()),
    }
}

/// Fail-closed repository discovery and opening (Slice 1).
/// Enforces ADR-0008 invariants before `gix` ever opens `.git/config` or follows includes.
pub fn open_fail_closed(
    start: &Path,
    env: &DiscoveryEnv,
    hooks: &OpenHooks<'_>,
) -> Result<OpenedRepository, String> {
    // 1. Validate environment & protected configuration BEFORE touching the repo.
    let protected = load_protected_config_parts(env)?;
    let protected_records = &protected.protected_records;
    let across_fs = parse_discovery_across_fs(env.git_discovery_across_filesystem.as_deref())?;
    let ceiling_dirs: Vec<PathBuf> = env
        .git_ceiling_directories
        .as_deref()
        .map(|s| {
            std::env::split_paths(s)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();

    let abs_start = if start.is_absolute() {
        lexically_clean(start)
    } else {
        lexically_clean(
            &std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(start),
        )
    };

    // 2. Discover gitdir read-only via gix-discover (never parses repo config!).
    let disc_opts = UpwardsOptions {
        cross_fs: across_fs,
        ceiling_dirs,
        match_ceiling_dir_or_error: false,
        trust: gix::discover::upwards::TrustPolicy::Assume(gix::sec::Trust::Reduced),
        ..Default::default()
    };

    let (repo_path, _trust) = gix::discover::upwards_opts(&abs_start, disc_opts)
        .map_err(|e| format!("discover repository: {e}"))?;
    let (raw_git_dir, maybe_workdir) = repo_path.into_repository_and_work_tree_directories();
    let raw_git_dir = if raw_git_dir.is_absolute() {
        lexically_clean(&raw_git_dir)
    } else {
        lexically_clean(
            &std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(&raw_git_dir),
        )
    };

    let resolved_git_dir = std::fs::canonicalize(&raw_git_dir)
        .map_err(|_| "cannot validate repository identity".to_string())?;
    let git_dir_meta = std::fs::symlink_metadata(&resolved_git_dir)
        .map_err(|_| "cannot validate repository identity".to_string())?;
    if !git_dir_meta.is_dir() {
        return Err("cannot validate repository identity".to_string());
    }
    let validated_git_id = FileIdentity::from_metadata(&git_dir_meta);

    let resolved_workdir = match maybe_workdir {
        Some(ref wd) => {
            let abs_wd = if wd.is_absolute() {
                wd.clone()
            } else {
                std::env::current_dir().map_err(|e| e.to_string())?.join(wd)
            };
            Some(
                std::fs::canonicalize(&abs_wd)
                    .map_err(|_| "cannot validate repository identity".to_string())?,
            )
        }
        None => None,
    };
    let via_dot_git = resolved_workdir.is_some();

    // 3. Pre-open ownership validation (gitdir, workdir, .git marker link & target).
    let check_owner = |p: &Path| -> Result<bool, String> {
        let res = match hooks.owner_check {
            Some(f) => f(p),
            None => path_owned_by_current_user(p),
        };
        res.map_err(|_| "cannot validate repository ownership".to_string())
    };
    let safe_dir_values: Vec<Option<String>> = protected_records
        .iter()
        .filter(|r| r.key == "safe.directory")
        .map(|r| r.value.clone())
        .collect();

    let git_dir_owned = check_owner(&resolved_git_dir)?;
    if let Some(ref wd) = resolved_workdir {
        let wd_owned = check_owner(wd)?;
        let dot_git = wd.join(".git");
        let dot_git_owned = if resolved_git_dir == dot_git {
            git_dir_owned
        } else {
            let link_owned = check_owner(&dot_git)?;
            let target = std::fs::canonicalize(&dot_git)
                .map_err(|_| "cannot validate repository ownership".to_string())?;
            let target_owned = if target == dot_git {
                link_owned
            } else if target == resolved_git_dir {
                git_dir_owned
            } else {
                check_owner(&target)?
            };
            link_owned && target_owned
        };
        if !wd_owned || !dot_git_owned {
            if !safe_directory_allows(&safe_dir_values, std::slice::from_ref(wd)) {
                return Err("repository path is not owned by current user".to_string());
            }
        }
    }
    if !git_dir_owned {
        let cands = git_directory_safe_candidates(&resolved_git_dir);
        if !safe_directory_allows(&safe_dir_values, &cands) {
            return Err("repository path is not owned by current user".to_string());
        }
    }

    // 4. Enforce protected `safe.bareRepository` policy (gix does NOT implement this!).
    if !via_dot_git {
        let bare_values: Vec<&Option<String>> = protected_records
            .iter()
            .filter(|r| r.key == "safe.barerepository")
            .map(|r| &r.value)
            .collect();
        let mut policy = "all";
        for val in bare_values {
            match val.as_deref() {
                Some("all") => policy = "all",
                Some("explicit") => policy = "explicit",
                _ => {
                    return Err(
                        "safe.bareRepository must be 'all' or 'explicit' in protected Git configuration"
                            .to_string(),
                    );
                }
            }
        }
        if policy == "explicit" && !is_implicit_git_directory(&raw_git_dir) {
            return Err(format!(
                "cannot discover bare repository {}: safe.bareRepository is 'explicit'; run from an intended worktree without relaxing the required policy",
                raw_git_dir.display()
            ));
        }
    }

    // 5. Read and validate `commondir` (O_NOFOLLOW | O_NONBLOCK, bounded) + ownership!
    let (resolved_common_dir, validated_common_id) = match read_bounded_regular_file(
        &resolved_git_dir.join("commondir"),
        true,
        MAX_COMMONDIR_BYTES,
    ) {
        Ok((bytes, _)) => {
            if bytes.contains(&0) {
                return Err("cannot read repository common directory".to_string());
            }
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| "cannot read repository common directory".to_string())?
                .trim_end_matches([' ', '\t', '\r', '\n', '\x0b', '\x0c']);
            if text.is_empty() {
                return Err("cannot read repository common directory".to_string());
            }
            let raw_common = if Path::new(text).is_absolute() {
                PathBuf::from(text)
            } else {
                resolved_git_dir.join(text)
            };
            let common_canon = std::fs::canonicalize(&raw_common)
                .map_err(|_| "cannot validate repository common directory ownership".to_string())?;
            let common_meta = std::fs::symlink_metadata(&common_canon)
                .map_err(|_| "cannot validate repository common directory ownership".to_string())?;
            if !common_meta.is_dir() {
                return Err("cannot validate repository common directory ownership".to_string());
            }
            if !check_owner(&common_canon)? {
                let cands = git_directory_safe_candidates(&common_canon);
                if !safe_directory_allows(&safe_dir_values, &cands) {
                    return Err("repository path is not owned by current user".to_string());
                }
            }
            (common_canon, FileIdentity::from_metadata(&common_meta))
        }
        Err(SafeFsError::NotFound) => (resolved_git_dir.clone(), validated_git_id),
        Err(_) => return Err("cannot read repository common directory".to_string()),
    };

    // 6. Read bounded HEAD safely (O_NOFOLLOW | O_NONBLOCK) for `onbranch:` context.
    let branch_name = read_bounded_head_branch(&resolved_git_dir)?;

    // 7. Read `<commondir>/config` (O_NOFOLLOW | O_NONBLOCK | size cap) and check format safety.
    let local_config_path = resolved_common_dir.join("config");
    let local_records = match read_bounded_regular_file(&local_config_path, true, MAX_CONFIG_BYTES)
    {
        Ok((bytes, _)) => {
            parse_config_bytes_safe(&bytes, Some(local_config_path.clone()), ConfigScope::Local)
                .map_err(|_| "cannot parse repository format configuration".to_string())?
        }
        Err(SafeFsError::NotFound) => Vec::new(),
        Err(_) => return Err("cannot read repository format configuration".to_string()),
    };
    validate_repository_format(&local_records)?;

    // 8. Preflight ALL local includes and `config.worktree` (and its includes) BEFORE gix::open!
    let full_ctx = IncludeContext {
        git_dir: Some(&resolved_git_dir),
        raw_git_dir: Some(&raw_git_dir),
        branch: branch_name.as_deref(),
        home: env.home.as_deref(),
        protected_only: false,
    };
    let mut combined_before_worktree = protected.raw_file_records;
    combined_before_worktree.extend(local_records);
    let expanded_local =
        evaluate_records_with_includes(&combined_before_worktree, &full_ctx, true, false)?;

    let mut worktree_config_enabled = false;
    for rec in &expanded_local {
        if rec.key == "extensions.worktreeconfig" {
            worktree_config_enabled = parse_git_bool(rec.value.as_deref())
                .map_err(|_| "invalid extensions.worktreeConfig".to_string())?;
        }
    }

    let worktree_cfg_path = resolved_git_dir.join("config.worktree");
    let mut effective_records = expanded_local;
    if worktree_config_enabled {
        let wt_records = match read_bounded_regular_file(&worktree_cfg_path, true, MAX_CONFIG_BYTES)
        {
            Ok((bytes, _)) => parse_config_bytes_safe(
                &bytes,
                Some(worktree_cfg_path.clone()),
                ConfigScope::Worktree,
            )?,
            Err(SafeFsError::NotFound) => Vec::new(),
            Err(_) => return Err("cannot read ordinary Git configuration".to_string()),
        };
        let expanded_wt = evaluate_records_with_includes(&wt_records, &full_ctx, true, false)?;
        effective_records.extend(expanded_wt);
    } else {
        // Still reject non-regular / oversized config.worktree if present on disk.
        match read_bounded_regular_file(&worktree_cfg_path, true, MAX_CONFIG_BYTES) {
            Ok(_) | Err(SafeFsError::NotFound) => {}
            Err(_) => return Err("cannot read ordinary Git configuration".to_string()),
        }
    }
    // Evaluate raw command-scope records once with full context (command overrides win last).
    let expanded_cmd_full =
        evaluate_records_with_includes(&protected.raw_cmd_records, &full_ctx, true, true)?;
    effective_records.extend(expanded_cmd_full);

    // 9. Optional test hook to simulate discovery-to-open races.
    if let Some(hook) = hooks.before_open {
        hook(&abs_start, &raw_git_dir)?;
    }

    // 10. Open with gix isolated from host environment and config files, then
    //     replace `repo.config_snapshot_mut()` strictly with the preflighted,
    //     include-expanded `effective_records` (with `filter.*` sections
    //     stripped and `core.excludesFile` / `core.attributesFile` resolved
    //     against `DiscoveryEnv`). This keeps `opened.repo` in lockstep with
    //     `opened.effective_records` (including XDG Git config), avoids
    //     duplicate global config loads and TOCTOU config changes before
    //     `open_opts`, and prevents `gix` from reading host `$HOME`,
    //     `$XDG_CONFIG_HOME`, or `getpwuid` defaults such as `~/.config/git/ignore`.
    let mut perms = gix::open::Permissions::isolated();
    perms.attributes.system = !env.git_config_nosystem;
    let open_opts = gix::open::Options::isolated()
        .with_enforced_trust(gix::sec::Trust::Full)
        .open_path_as_is(false)
        .permissions(perms);

    let open_target = resolved_workdir.as_deref().unwrap_or(raw_git_dir.as_path());
    let mut repo = gix::ThreadSafeRepository::open_opts(open_target, open_opts)
        .map_err(|e| format!("open repository: {e}"))?
        .to_thread_local();

    apply_effective_config(&mut repo, &effective_records, env)?;

    // 11. Post-open identity verification: verify (dev, ino) matches pre-open validation!
    verify_post_open_identity(repo.git_dir(), &resolved_git_dir, validated_git_id)?;
    verify_post_open_identity(repo.common_dir(), &resolved_common_dir, validated_common_id)?;

    Ok(OpenedRepository {
        repo,
        git_dir: resolved_git_dir,
        common_dir: resolved_common_dir,
        work_dir: resolved_workdir,
        via_dot_git,
        effective_records,
    })
}

fn expand_gix_config_path_value(raw: &str, home: Option<&Path>) -> BString {
    let (prefix, rest) = match raw.strip_prefix(":(optional)") {
        Some(rest) => (":(optional)", rest),
        None => ("", raw),
    };
    if (rest == "~" || rest.starts_with("~/"))
        && let Some(h) = home.filter(|h| !h.as_os_str().is_empty())
    {
        let expanded = if rest == "~" {
            h.to_path_buf()
        } else {
            h.join(&rest[2..])
        };
        let mut out = BString::from(prefix.as_bytes());
        out.extend_from_slice(expanded.as_os_str().as_bytes());
        return out;
    }
    BString::from(raw.as_bytes())
}

/// Build a `gix::config::File` strictly from preflighted, include-expanded
/// `records` and `DiscoveryEnv`:
/// - skips already-expanded `include.path` / `includeif.*` directives,
/// - omits all external `filter.*` sections so `gix` can never invoke clean,
///   smudge, or process filters,
/// - expands `~` / `~/` in `core.excludesFile` and `core.attributesFile`
///   against `env.home`, and
/// - wires default XDG `ignore` / `attributes` paths from `DiscoveryEnv` when
///   `core.excludesFile` / `core.attributesFile` is not explicitly configured.
pub(crate) fn build_gix_config_from_records(
    records: &[ConfigRecord],
    env: &DiscoveryEnv,
    base_meta: gix::config::file::Metadata,
) -> Result<gix::config::File, String> {
    let mut cfg = gix::config::File::new(base_meta);
    let mut has_excludes_file = false;
    let mut has_attributes_file = false;

    for rec in records {
        if rec.key == "include.path" || rec.key.starts_with("includeif.") {
            continue;
        }
        let Some((sec_name, rest)) = rec.key.split_once('.') else {
            continue;
        };
        if sec_name == "filter" {
            continue;
        }
        if rec.key == "core.excludesfile" {
            has_excludes_file = true;
        } else if rec.key == "core.attributesfile" {
            has_attributes_file = true;
        }
        let (subsection, var_name) = match rest.rsplit_once('.') {
            Some((sub, var)) => (Some(BString::from(sub.as_bytes())), var),
            None => (None, rest),
        };
        let source = match rec.scope {
            ConfigScope::System => gix::config::Source::System,
            ConfigScope::Global => gix::config::Source::User,
            ConfigScope::Local => gix::config::Source::Local,
            ConfigScope::Worktree => gix::config::Source::Worktree,
            ConfigScope::Command => gix::config::Source::Cli,
        };
        let mut meta = gix::config::file::Metadata::from(source);
        if let Some(ref origin) = rec.origin {
            meta = meta.at(origin.clone());
        }
        let mut section = cfg
            .new_section_with_meta(sec_name, subsection, meta)
            .map_err(|e| format!("apply Git configuration '{}': {e}", rec.key))?;
        let value_buf: Option<BString> = match rec.value.as_deref() {
            Some(v) if rec.key == "core.excludesfile" || rec.key == "core.attributesfile" => {
                Some(expand_gix_config_path_value(v, env.home.as_deref()))
            }
            Some(v) => Some(BString::from(v.as_bytes())),
            None => None,
        };
        let val_ref: Option<&BStr> = value_buf.as_deref().map(BStr::new);
        section
            .push(var_name, val_ref)
            .map_err(|e| format!("apply Git configuration '{}': {e}", rec.key))?;
    }

    if !has_excludes_file {
        if let Some(path) = default_xdg_git_file(env, "ignore") {
            let meta = gix::config::file::Metadata::from(gix::config::Source::Git);
            let mut section = cfg
                .new_section_with_meta("core", None, meta)
                .map_err(|e| format!("apply default excludesFile configuration: {e}"))?;
            section
                .push("excludesfile", Some(BStr::new(path.as_os_str().as_bytes())))
                .map_err(|e| format!("apply default excludesFile configuration: {e}"))?;
        }
    }
    if !has_attributes_file {
        if let Some(path) = default_xdg_git_file(env, "attributes") {
            let meta = gix::config::file::Metadata::from(gix::config::Source::Git);
            let mut section = cfg
                .new_section_with_meta("core", None, meta)
                .map_err(|e| format!("apply default attributesFile configuration: {e}"))?;
            section
                .push(
                    "attributesfile",
                    Some(BStr::new(path.as_os_str().as_bytes())),
                )
                .map_err(|e| format!("apply default attributesFile configuration: {e}"))?;
        }
    }

    Ok(cfg)
}

fn apply_effective_config(
    repo: &mut gix::Repository,
    effective_records: &[ConfigRecord],
    env: &DiscoveryEnv,
) -> Result<(), String> {
    let mut snap = repo.config_snapshot_mut();
    let cfg = build_gix_config_from_records(effective_records, env, snap.meta().clone())?;
    *snap = cfg;
    snap.commit()
        .map_err(|e| format!("apply repository configuration: {e}"))?;
    Ok(())
}

fn read_bounded_head_branch(git_dir: &Path) -> Result<Option<String>, String> {
    let head_path = git_dir.join("HEAD");
    let (bytes, _) = match read_bounded_regular_file(&head_path, true, MAX_HEAD_BYTES) {
        Ok(ok) => ok,
        Err(SafeFsError::NotFound) => return Ok(None),
        Err(_) => return Err("cannot read repository HEAD".to_string()),
    };
    if bytes.contains(&0) {
        return Err("cannot read repository HEAD".to_string());
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| "cannot read repository HEAD".to_string())?
        .trim();
    if let Some(target) = text.strip_prefix("ref:") {
        Ok(Some(target.trim().to_owned()))
    } else {
        Ok(None)
    }
}

fn validate_repository_format(records: &[ConfigRecord]) -> Result<(), String> {
    let mut format_version_raw: Option<&Option<String>> = None;
    let mut extensions: BTreeMap<&str, &Option<String>> = BTreeMap::new();
    for rec in records {
        if rec.key == "core.repositoryformatversion" {
            format_version_raw = Some(&rec.value);
        } else if rec.key.starts_with("extensions.") {
            extensions.insert(rec.key.as_str(), &rec.value);
        }
    }
    let format_version = match format_version_raw {
        None => 0,
        Some(raw) => match raw.as_deref().and_then(|v| v.trim().parse::<i64>().ok()) {
            Some(v @ (0 | 1)) => v,
            _ => {
                return Err(
                    "unsupported repository format version (core.repositoryFormatVersion)"
                        .to_string(),
                );
            }
        },
    };

    for (key, val) in extensions {
        match key {
            "extensions.objectformat" => {
                if format_version == 0 {
                    return Err(
                        "unsupported repository object format (extensions.objectformat requires core.repositoryFormatVersion=1)"
                            .to_string(),
                    );
                }
                match val.as_deref() {
                    Some(fmt)
                        if fmt.eq_ignore_ascii_case("sha1")
                            || fmt.eq_ignore_ascii_case("sha256") => {}
                    None => {
                        return Err(
                            "unsupported repository object format (extensions.objectformat); tasktool requires SHA-1 or SHA-256"
                                .to_string(),
                        );
                    }
                    Some(fmt) => {
                        return Err(format!(
                            "unsupported repository object format (extensions.objectformat={fmt:?}); tasktool requires SHA-1 or SHA-256"
                        ));
                    }
                }
            }
            "extensions.refstorage" => {
                if format_version == 0 {
                    return Err(
                        "unsupported repository reference storage (extensions.refstorage requires core.repositoryFormatVersion=1)"
                            .to_string(),
                    );
                }
                match val.as_deref() {
                    Some(fmt) if fmt.eq_ignore_ascii_case("files") => {}
                    None => {
                        return Err(
                            "unsupported repository reference storage (extensions.refstorage); tasktool requires files-based refs"
                                .to_string(),
                        );
                    }
                    Some(fmt) => {
                        return Err(format!(
                            "unsupported repository reference storage (extensions.refstorage={fmt:?}); tasktool requires files-based refs"
                        ));
                    }
                }
            }
            "extensions.relativeworktrees" => {
                if format_version == 0 {
                    return Err(
                        "unsupported repository extension (extensions.relativeworktrees requires core.repositoryFormatVersion=1)"
                            .to_string(),
                    );
                }
                parse_git_bool(val.as_deref())
                    .map_err(|_| "invalid extensions.relativeWorktrees".to_string())?;
            }
            "extensions.worktreeconfig" => {
                parse_git_bool(val.as_deref())
                    .map_err(|_| "invalid extensions.worktreeConfig".to_string())?;
            }
            "extensions.preciousobjects" => {
                parse_git_bool(val.as_deref())
                    .map_err(|_| "invalid extensions.preciousObjects".to_string())?;
            }
            "extensions.noop" | "extensions.partialclone" => {}
            _ if format_version == 1 => {
                return Err(format!("unsupported repository extension ({key})"));
            }
            _ => {
                // Repository format version 0 ignores unknown extensions.
            }
        }
    }
    Ok(())
}

fn verify_post_open_identity(
    opened: &Path,
    validated_dir: &Path,
    validated_id: FileIdentity,
) -> Result<(), String> {
    let resolved = std::fs::canonicalize(opened)
        .map_err(|_| "opened repository changed during discovery".to_string())?;
    let meta = std::fs::symlink_metadata(&resolved)
        .map_err(|_| "opened repository changed during discovery".to_string())?;
    if !meta.is_dir()
        || resolved != validated_dir
        || FileIdentity::from_metadata(&meta) != validated_id
    {
        return Err("opened repository changed during discovery".to_string());
    }
    Ok(())
}

/// Evaluate prospective configuration for a future linked worktree (used by Slice 2).
pub fn prospective_worktree_config(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    worktree_name: &str,
    future_branch: Option<&str>,
) -> Result<Vec<ConfigRecord>, String> {
    let future_git_dir = opened.common_dir.join("worktrees").join(worktree_name);
    let ctx = IncludeContext {
        git_dir: Some(&future_git_dir),
        raw_git_dir: Some(&future_git_dir),
        branch: future_branch,
        home: env.home.as_deref(),
        protected_only: false,
    };

    // Re-evaluate system/XDG/global + local + command under the FUTURE gitdir & branch context!
    let mut base = load_system_and_global_records(env)?;
    let local_cfg = opened.common_dir.join("config");
    match read_bounded_regular_file(&local_cfg, true, MAX_CONFIG_BYTES) {
        Ok((bytes, _)) => base.extend(parse_config_bytes_safe(
            &bytes,
            Some(local_cfg),
            ConfigScope::Local,
        )?),
        Err(SafeFsError::NotFound) => {}
        Err(_) => return Err("cannot read repository configuration".to_string()),
    }
    let mut out = evaluate_records_with_includes(&base, &ctx, true, false)?;

    let mut cmd = parse_git_config_count(env)?;
    if let Some(ref params) = env.git_config_parameters {
        if !params.is_empty() {
            cmd.extend(parse_git_config_parameters(params)?);
        }
    }
    out.extend(evaluate_records_with_includes(&cmd, &ctx, true, true)?);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::lexically_clean;
    use std::path::{Path, PathBuf};

    #[test]
    fn lexically_clean_preserves_leading_parent_dirs_on_relative_paths() {
        let cases = [
            ("", "."),
            (".", "."),
            ("..", ".."),
            ("../foo", "../foo"),
            ("a/../../b", "../b"),
            ("a/../../..", "../.."),
            ("a/..", "."),
            ("../a/../b", "../b"),
            ("../../a/..", "../.."),
            ("./a/./b/../c", "a/c"),
            ("/..", "/"),
            ("/a/../../b", "/b"),
            ("/a/./b/../c", "/a/c"),
            ("/.", "/"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                lexically_clean(Path::new(input)),
                PathBuf::from(expected),
                "input: {input:?}"
            );
        }
    }
}
