use std::collections::BTreeMap;
use std::ffi::{CStr, OsStr};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::config::parse::{EventRef, Events};
use gix::glob::wildmatch;

use crate::info_rules::{ValidatedInfoRules, ValidatedRuleFile};
use crate::safe_fs::{
    FileIdentity, MAX_COMMONDIR_BYTES, MAX_CONFIG_BYTES, MAX_HEAD_BYTES, SafeFsError,
    fd_owned_by_current_user, metadata_owned_by_current_user, path_owned_by_current_user,
    read_bounded_regular_file, read_bounded_regular_file_at,
};
use crate::sys::{self, EntryKind};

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
            git_config_nosystem: parse_git_config_nosystem(
                std::env::var("GIT_CONFIG_NOSYSTEM").ok().as_deref(),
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
    pub effective_records: Vec<ConfigRecord>,
    pub(crate) info_rules: ValidatedInfoRules,
}

/// Return `true` when the repository container (`parent(common_dir)`) has a
/// colocated `.jj/` directory owned by the current user.
///
/// Fails closed per ADR-0008: requires `common_dir` to be a `.git` directory
/// inside a container, opens `<container>/.jj` with `O_RDONLY | O_DIRECTORY |
/// O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` (rejecting symlinks, regular files,
/// FIFOs, and absent paths without following links or blocking), and verifies
/// via `fstat` on the opened descriptor that it is a real directory owned by
/// the current user.
pub fn has_colocated_jj(opened: &OpenedRepository) -> bool {
    has_colocated_jj_with_owner_check(opened, metadata_owned_by_current_user)
}

fn has_colocated_jj_with_owner_check(
    opened: &OpenedRepository,
    is_owned: impl FnOnce(&std::fs::Metadata) -> bool,
) -> bool {
    if opened.common_dir.file_name() != Some(OsStr::new(".git")) {
        return false;
    }
    let Some(container) = opened.common_dir.parent() else {
        return false;
    };
    let Ok(container_fd) = sys::open_dir_search(container) else {
        return false;
    };
    let Ok(jj_fd) = sys::openat_dir_nofollow(&container_fd, c".jj") else {
        return false;
    };
    let Ok(meta) = std::fs::File::from(jj_fd).metadata() else {
        return false;
    };
    meta.file_type().is_dir() && is_owned(&meta)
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
                separator,
                subsection_name,
            } => (
                name.to_str()
                    .map_err(|_| "cannot parse Git configuration".to_string())?
                    .to_ascii_lowercase(),
                match subsection_name {
                    Some(sub) => {
                        let sub = sub
                            .to_str()
                            .map_err(|_| "cannot parse Git configuration".to_string())?;
                        Some(if separator == Some(BStr::new(b".")) {
                            sub.to_ascii_lowercase()
                        } else {
                            sub.to_owned()
                        })
                    }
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

/// Read-only pre-scan across all participating config scopes to collect
/// `remote.*.url` values for `includeIf "hasconfig:remote.*.url:..."`.
/// Expands unconditional `[include]` and non-`hasconfig` `[includeIf]` within
/// the shared `MAX_INCLUDE_DEPTH` / `MAX_VISITED_RECORDS` budget, matching
/// Git's rule that files included via `hasconfig:` cannot define remote URLs
/// for `hasconfig:` evaluation.
pub fn prescan_remote_urls(
    scopes: &[&[ConfigRecord]],
    ctx: &IncludeContext<'_>,
    allow_missing: bool,
) -> Result<Vec<String>, String> {
    let mut remote_urls = Vec::new();
    let mut budget = EvalBudget { visited_records: 0 };
    for records in scopes {
        prescan_slice(
            records,
            ctx,
            0,
            allow_missing,
            &mut budget,
            &mut remote_urls,
        )?;
    }
    Ok(remote_urls)
}

fn prescan_slice(
    records: &[ConfigRecord],
    ctx: &IncludeContext<'_>,
    depth: usize,
    allow_missing: bool,
    budget: &mut EvalBudget,
    remote_urls: &mut Vec<String>,
) -> Result<(), String> {
    if depth > MAX_INCLUDE_DEPTH {
        return Err("Git configuration include depth exceeded limit".to_string());
    }
    for rec in records {
        budget.visited_records += 1;
        if budget.visited_records > MAX_VISITED_RECORDS {
            return Err("Git configuration include expansion exceeded record limit".to_string());
        }
        if is_remote_url_key(&rec.key) {
            if let Some(ref url) = rec.value {
                remote_urls.push(url.clone());
            }
        }

        if rec.key == "include.path" {
            let target =
                resolve_include_path(rec.value.as_deref(), rec.origin.as_deref(), ctx.home)?;
            let included = load_included_file(&target, rec.scope, allow_missing)?;
            if !included.is_empty() {
                prescan_slice(
                    &included,
                    ctx,
                    depth + 1,
                    allow_missing,
                    budget,
                    remote_urls,
                )?;
            }
        } else if let Some(cond) = rec
            .key
            .strip_prefix("includeif.")
            .and_then(|rest| rest.strip_suffix(".path"))
        {
            if ctx.protected_only || cond.starts_with("hasconfig:") {
                continue;
            }
            if condition_matches(cond, rec.origin.as_deref(), ctx, &[])? {
                let target =
                    resolve_include_path(rec.value.as_deref(), rec.origin.as_deref(), ctx.home)?;
                let included = load_included_file(&target, rec.scope, allow_missing)?;
                if !included.is_empty() {
                    prescan_slice(
                        &included,
                        ctx,
                        depth + 1,
                        allow_missing,
                        budget,
                        remote_urls,
                    )?;
                }
            }
        }
    }
    Ok(())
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
    remote_urls: &[String],
) -> Result<Vec<ConfigRecord>, String> {
    let mut out = Vec::new();
    let mut budget = EvalBudget { visited_records: 0 };
    eval_slice(
        initial,
        ctx,
        0,
        allow_missing,
        reject_command_safe_dir,
        remote_urls,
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
    remote_urls: &[String],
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
        evaluate_records_with_includes(&raw_cmd_records, &protected_ctx, true, true, &[])?;
    let mut protected_records =
        evaluate_records_with_includes(&raw_file_records, &protected_ctx, true, false, &[])?;
    protected_records.extend(expanded_cmd);

    Ok(ProtectedConfig {
        protected_records,
        raw_file_records,
        raw_cmd_records,
    })
}

fn parse_git_config_nosystem(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| parse_git_bool(Some(value)).unwrap_or(false))
}

fn parse_discovery_across_fs(raw: Option<&str>) -> Result<bool, String> {
    match raw.map(|s| s.to_ascii_lowercase()).as_deref() {
        None | Some("" | "0" | "false" | "no" | "off") => Ok(false),
        Some("1" | "true" | "yes" | "on") => Ok(true),
        _ => Err("GIT_DISCOVERY_ACROSS_FILESYSTEM must be a boolean".to_string()),
    }
}

#[derive(Debug)]
struct DiscoveredRepository {
    raw_git_dir: PathBuf,
    maybe_workdir: Option<PathBuf>,
}

enum ProbeOutcome {
    Found(DiscoveredRepository),
    NotARepo,
}

fn parse_ceiling_dirs(raw: &str) -> Vec<PathBuf> {
    let mut resolve_symlinks = true;
    let mut out = Vec::new();
    for entry in std::env::split_paths(raw) {
        if entry.as_os_str().is_empty() {
            resolve_symlinks = false;
            continue;
        }
        if !entry.is_absolute() {
            continue;
        }
        let dir = if resolve_symlinks {
            std::fs::canonicalize(&entry).unwrap_or_else(|_| lexically_clean(&entry))
        } else {
            lexically_clean(&entry)
        };
        out.push(dir);
    }
    out
}

fn find_ceiling_height(search_dir: &Path, ceiling_dirs: &[PathBuf]) -> Option<usize> {
    ceiling_dirs
        .iter()
        .filter_map(|ceiling| {
            search_dir
                .strip_prefix(ceiling)
                .ok()
                .map(|rel| rel.components().count())
                .filter(|&depth| depth > 0)
        })
        .min()
}

fn is_valid_head_bytes(bytes: &[u8]) -> bool {
    if bytes.contains(&0) {
        return false;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let trimmed = text.trim_end_matches([' ', '\t', '\r', '\n']);
    if let Some(rest) = trimmed.strip_prefix("ref:") {
        let target = rest.trim_start_matches([' ', '\t']);
        !target.is_empty() && !target.bytes().any(|b| b == b'\n' || b == b'\r')
    } else {
        (trimmed.len() == 40 || trimmed.len() == 64)
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

fn parse_gitdir_file_bytes(bytes: &[u8], gitfile_path: &Path) -> Result<PathBuf, String> {
    if bytes.contains(&0) {
        return Err("discover repository: invalid .git file".to_string());
    }
    let rest = bytes
        .strip_prefix(b"gitdir: ")
        .ok_or_else(|| "discover repository: invalid .git file".to_string())?;
    let trimmed = rest.trim_end();
    if trimmed.is_empty() || trimmed.contains(&b'\n') || trimmed.contains(&b'\r') {
        return Err("discover repository: invalid .git file".to_string());
    }
    let raw = Path::new(OsStr::from_bytes(trimmed));
    if raw.is_absolute() {
        Ok(raw.to_path_buf())
    } else {
        Ok(gitfile_path
            .parent()
            .unwrap_or_else(|| Path::new("/"))
            .join(raw))
    }
}

fn read_plain_path_file(path: &Path, label: &str) -> Result<Option<PathBuf>, String> {
    match read_bounded_regular_file(path, true, MAX_COMMONDIR_BYTES) {
        Ok((bytes, _)) => {
            if bytes.contains(&0) {
                return Err(format!("discover repository: invalid {label} file"));
            }
            let trimmed = bytes.trim_end();
            if trimmed.is_empty() || trimmed.contains(&b'\n') || trimmed.contains(&b'\r') {
                return Err(format!("discover repository: invalid {label} file"));
            }
            let raw = Path::new(OsStr::from_bytes(trimmed));
            if raw.is_absolute() {
                Ok(Some(raw.to_path_buf()))
            } else {
                Ok(Some(
                    path.parent().unwrap_or_else(|| Path::new("/")).join(raw),
                ))
            }
        }
        Err(SafeFsError::NotFound) => Ok(None),
        Err(SafeFsError::NotRegularFile) => {
            Err(format!("discover repository: non-regular {label} file"))
        }
        Err(SafeFsError::TooLarge(_)) => {
            Err(format!("discover repository: oversized {label} file"))
        }
        Err(_) => Err(format!("discover repository: cannot read {label} file")),
    }
}

fn without_dot_git_dir(mut path: PathBuf) -> PathBuf {
    if path.file_name() == Some(OsStr::new(".git")) {
        path.pop();
    }
    path
}

fn is_dir_stat(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_dir())
}

fn canonical_link_path(path: &Path) -> PathBuf {
    let cleaned = lexically_clean(path);
    match (cleaned.parent(), cleaned.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or_else(|_| cleaned.clone()),
        _ => cleaned,
    }
}

fn validate_workdir_and_dot_git_ownership(
    cur: &Path,
    check_owner: &dyn Fn(&Path) -> Result<bool, String>,
    safe_dir_values: &[Option<String>],
) -> Result<(PathBuf, Option<bool>), String> {
    let canon_cur = std::fs::canonicalize(cur)
        .map_err(|_| "cannot validate repository ownership".to_string())?;
    let canon_dot_git = canon_cur.join(".git");
    let wd_owned = check_owner(&canon_cur)?;
    let dot_git_owned = check_owner(&canon_dot_git)?;
    let wd_safe = if !wd_owned || !dot_git_owned {
        let allowed = safe_directory_allows(safe_dir_values, std::slice::from_ref(&canon_cur));
        if !allowed {
            return Err("repository path is not owned by current user".to_string());
        }
        Some(true)
    } else {
        None
    };
    Ok((canon_cur, wd_safe))
}

fn validate_git_dir_path_ownership(
    path: &Path,
    check_owner: &dyn Fn(&Path) -> Result<bool, String>,
    safe_dir_values: &[Option<String>],
) -> Result<PathBuf, String> {
    let link_path = canonical_link_path(path);
    let link_owned = if std::fs::symlink_metadata(&link_path)
        .map_err(|_| "cannot validate repository ownership".to_string())?
        .file_type()
        .is_symlink()
    {
        check_owner(&link_path)?
    } else {
        true
    };
    let canon = std::fs::canonicalize(path)
        .map_err(|_| "cannot validate repository ownership".to_string())?;
    let target_owned = check_owner(&canon)?;
    if (!link_owned || !target_owned)
        && !safe_directory_allows(safe_dir_values, &git_directory_safe_candidates(&canon))
    {
        return Err("repository path is not owned by current user".to_string());
    }
    Ok(canon)
}

fn validate_optional_common_dir_ownership(
    raw_common: &Path,
    check_owner: &dyn Fn(&Path) -> Result<bool, String>,
    safe_dir_values: &[Option<String>],
) -> Result<Option<PathBuf>, String> {
    let link_path = canonical_link_path(raw_common);
    let meta = match std::fs::symlink_metadata(&link_path) {
        Ok(m) => m,
        Err(err)
            if err.kind() == std::io::ErrorKind::NotFound
                || err.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            return Ok(None);
        }
        Err(_) => {
            return Err("cannot validate repository common directory ownership".to_string());
        }
    };
    let is_symlink = meta.file_type().is_symlink();
    let link_owned = if is_symlink {
        check_owner(&link_path)?
    } else {
        true
    };
    let canon = match std::fs::canonicalize(&link_path) {
        Ok(c) => c,
        Err(_) => {
            if !link_owned {
                return Err("repository path is not owned by current user".to_string());
            }
            if is_symlink && !is_dir_stat(&link_path) {
                return Ok(None);
            }
            return Err("cannot validate repository common directory ownership".to_string());
        }
    };
    let target_owned = check_owner(&canon)?;
    if (!link_owned || !target_owned)
        && !safe_directory_allows(safe_dir_values, &git_directory_safe_candidates(&canon))
    {
        return Err("repository path is not owned by current user".to_string());
    }
    Ok(Some(canon))
}

fn probe_git_dir_from_gitfile(
    dot_git: &Path,
    work_dir: &Path,
    no_follow: bool,
    check_owner: &dyn Fn(&Path) -> Result<bool, String>,
    safe_dir_values: &[Option<String>],
) -> Result<ProbeOutcome, String> {
    let (bytes, _) = read_bounded_regular_file(dot_git, no_follow, MAX_COMMONDIR_BYTES).map_err(
        |err| match err {
            SafeFsError::NotRegularFile => "discover repository: non-regular .git file".to_string(),
            SafeFsError::TooLarge(_) => "discover repository: oversized .git file".to_string(),
            _ => "discover repository: cannot read .git file".to_string(),
        },
    )?;
    let target_dir = parse_gitdir_file_bytes(&bytes, dot_git)?;
    let target_link_path = canonical_link_path(&target_dir);
    let target_meta = std::fs::symlink_metadata(&target_link_path)
        .map_err(|_| "discover repository: invalid .git gitdir target".to_string())?;
    let target_is_symlink = target_meta.file_type().is_symlink();
    let target_link_owned = if target_is_symlink {
        check_owner(&target_link_path)?
    } else {
        true
    };
    let canon_target = match std::fs::canonicalize(&target_link_path) {
        Ok(c) => c,
        Err(_) => {
            if !target_link_owned {
                return Err("repository path is not owned by current user".to_string());
            }
            if target_is_symlink && !is_dir_stat(&target_link_path) {
                return Err("discover repository: non-directory .git gitdir target".to_string());
            }
            return Err("cannot validate repository ownership".to_string());
        }
    };
    let target_owned = check_owner(&canon_target)?;
    if (!target_link_owned || !target_owned)
        && !safe_directory_allows(
            safe_dir_values,
            &git_directory_safe_candidates(&canon_target),
        )
    {
        return Err("repository path is not owned by current user".to_string());
    }
    let target_is_dir = std::fs::symlink_metadata(&canon_target).is_ok_and(|m| m.is_dir());
    if !target_is_dir {
        return Err("discover repository: non-directory .git gitdir target".to_string());
    }

    let head_path = canon_target.join("HEAD");
    let (head_bytes, _) =
        read_bounded_regular_file(&head_path, true, MAX_HEAD_BYTES).map_err(|err| match err {
            SafeFsError::NotRegularFile => "discover repository: non-regular HEAD file".to_string(),
            SafeFsError::TooLarge(_) => "discover repository: oversized HEAD file".to_string(),
            _ => "discover repository: cannot read HEAD file".to_string(),
        })?;
    if !is_valid_head_bytes(&head_bytes) {
        return Err("discover repository: invalid HEAD file".to_string());
    }

    let commondir = read_plain_path_file(&canon_target.join("commondir"), "commondir")?;
    let _gitdir = read_plain_path_file(&canon_target.join("gitdir"), "gitdir")?;
    let common_dir = match commondir {
        Some(ref raw_common) => {
            match validate_optional_common_dir_ownership(raw_common, check_owner, safe_dir_values)?
            {
                Some(canon) => canon,
                None => {
                    return Err("discover repository: invalid .git gitdir target".to_string());
                }
            }
        }
        None => canon_target.clone(),
    };
    if !is_dir_stat(&common_dir.join("objects")) || !is_dir_stat(&common_dir.join("refs")) {
        return Err("discover repository: invalid .git gitdir target".to_string());
    }

    Ok(ProbeOutcome::Found(DiscoveredRepository {
        raw_git_dir: target_dir,
        maybe_workdir: Some(work_dir.to_path_buf()),
    }))
}

fn probe_dot_git_dir(
    dot_git: &Path,
    canon_dot_git: &Path,
    work_dir: Option<&Path>,
    check_owner: &dyn Fn(&Path) -> Result<bool, String>,
    safe_dir_values: &[Option<String>],
) -> Result<ProbeOutcome, String> {
    let head_path = canon_dot_git.join("HEAD");
    match read_bounded_regular_file(&head_path, true, MAX_HEAD_BYTES) {
        Ok((bytes, _)) => {
            if !is_valid_head_bytes(&bytes) {
                return Err("discover repository: invalid HEAD file".to_string());
            }
        }
        Err(SafeFsError::NotFound) => return Ok(ProbeOutcome::NotARepo),
        Err(SafeFsError::NotRegularFile) => {
            return Err("discover repository: non-regular HEAD file".to_string());
        }
        Err(SafeFsError::TooLarge(_)) => {
            return Err("discover repository: oversized HEAD file".to_string());
        }
        Err(_) => return Err("discover repository: cannot read HEAD file".to_string()),
    }

    let commondir = read_plain_path_file(&canon_dot_git.join("commondir"), "commondir")?;
    let _gitdir = read_plain_path_file(&canon_dot_git.join("gitdir"), "gitdir")?;
    let common_dir = match commondir {
        Some(ref raw_common) => {
            match validate_optional_common_dir_ownership(raw_common, check_owner, safe_dir_values)?
            {
                Some(canon) => canon,
                None => return Ok(ProbeOutcome::NotARepo),
            }
        }
        None => canon_dot_git.to_path_buf(),
    };
    if !is_dir_stat(&common_dir.join("objects")) || !is_dir_stat(&common_dir.join("refs")) {
        return Ok(ProbeOutcome::NotARepo);
    }

    Ok(ProbeOutcome::Found(DiscoveredRepository {
        raw_git_dir: dot_git.to_path_buf(),
        maybe_workdir: work_dir.map(Path::to_path_buf),
    }))
}

fn probe_bare_candidate(
    dir: &Path,
    check_owner: &dyn Fn(&Path) -> Result<bool, String>,
    safe_dir_values: &[Option<String>],
) -> Result<ProbeOutcome, String> {
    let head_path = dir.join("HEAD");
    let head_lmeta = match std::fs::symlink_metadata(&head_path) {
        Ok(m) => m,
        Err(_) => return Ok(ProbeOutcome::NotARepo),
    };
    let head_ft = head_lmeta.file_type();
    if head_ft.is_dir() {
        return Ok(ProbeOutcome::NotARepo);
    }
    let looks_like_repo = (is_dir_stat(&dir.join("objects")) && is_dir_stat(&dir.join("refs")))
        || std::fs::symlink_metadata(dir.join("commondir")).is_ok();
    if !looks_like_repo {
        return Ok(ProbeOutcome::NotARepo);
    }

    let canon_dir = validate_git_dir_path_ownership(dir, check_owner, safe_dir_values)?;
    if !head_ft.is_file() {
        return Err("discover repository: non-regular HEAD file".to_string());
    }

    let canon_head_path = canon_dir.join("HEAD");
    match read_bounded_regular_file(&canon_head_path, true, MAX_HEAD_BYTES) {
        Ok((bytes, _)) => {
            if !is_valid_head_bytes(&bytes) {
                return Ok(ProbeOutcome::NotARepo);
            }
        }
        Err(SafeFsError::NotFound) => return Ok(ProbeOutcome::NotARepo),
        Err(SafeFsError::NotRegularFile) => {
            return Err("discover repository: non-regular HEAD file".to_string());
        }
        Err(SafeFsError::TooLarge(_)) => {
            return Err("discover repository: oversized HEAD file".to_string());
        }
        Err(_) => return Ok(ProbeOutcome::NotARepo),
    }

    let commondir = read_plain_path_file(&canon_dir.join("commondir"), "commondir")?;
    let gitdir = read_plain_path_file(&canon_dir.join("gitdir"), "gitdir")?;
    let common_dir = match commondir {
        Some(ref raw_common) => {
            match validate_optional_common_dir_ownership(raw_common, check_owner, safe_dir_values)?
            {
                Some(canon) => canon,
                None => return Ok(ProbeOutcome::NotARepo),
            }
        }
        None => canon_dir.clone(),
    };
    if !is_dir_stat(&common_dir.join("objects")) || !is_dir_stat(&common_dir.join("refs")) {
        return Ok(ProbeOutcome::NotARepo);
    }

    let maybe_workdir = if commondir.is_some() {
        gitdir.map(without_dot_git_dir)
    } else {
        None
    };

    Ok(ProbeOutcome::Found(DiscoveredRepository {
        raw_git_dir: dir.to_path_buf(),
        maybe_workdir,
    }))
}

fn probe_directory(
    cur: &Path,
    check_owner: &dyn Fn(&Path) -> Result<bool, String>,
    safe_dir_values: &[Option<String>],
) -> Result<ProbeOutcome, String> {
    if cur.file_name() == Some(OsStr::new(".git")) {
        let canon_cur = validate_git_dir_path_ownership(cur, check_owner, safe_dir_values)?;
        return probe_dot_git_dir(cur, &canon_cur, None, check_owner, safe_dir_values);
    }

    let dot_git = cur.join(".git");
    match std::fs::symlink_metadata(&dot_git) {
        Ok(lmeta) => {
            let ft = lmeta.file_type();
            if ft.is_file() {
                validate_workdir_and_dot_git_ownership(cur, check_owner, safe_dir_values)?;
                return probe_git_dir_from_gitfile(
                    &dot_git,
                    cur,
                    true,
                    check_owner,
                    safe_dir_values,
                );
            }
            if ft.is_dir() {
                let (canon_cur, _) =
                    validate_workdir_and_dot_git_ownership(cur, check_owner, safe_dir_values)?;
                let canon_dot_git = canon_cur.join(".git");
                if let ProbeOutcome::Found(found) = probe_dot_git_dir(
                    &dot_git,
                    &canon_dot_git,
                    Some(cur),
                    check_owner,
                    safe_dir_values,
                )? {
                    return Ok(ProbeOutcome::Found(found));
                }
            } else if ft.is_symlink() {
                let (canon_cur, mut wd_safe) =
                    validate_workdir_and_dot_git_ownership(cur, check_owner, safe_dir_values)?;
                let canon_dot_git = canon_cur.join(".git");
                let mut is_wd_safe = || -> bool {
                    *wd_safe.get_or_insert_with(|| {
                        safe_directory_allows(safe_dir_values, std::slice::from_ref(&canon_cur))
                    })
                };
                let target_meta = std::fs::metadata(&dot_git)
                    .map_err(|_| "discover repository: invalid .git symlink".to_string())?;
                if !target_meta.is_file() && !target_meta.is_dir() {
                    return Err("discover repository: non-regular .git entry".to_string());
                }
                let target = std::fs::canonicalize(&canon_dot_git)
                    .map_err(|_| "cannot validate repository ownership".to_string())?;
                if !check_owner(&target)? {
                    if !is_wd_safe() {
                        return Err("repository path is not owned by current user".to_string());
                    }
                    if target_meta.is_dir()
                        && !safe_directory_allows(
                            safe_dir_values,
                            &git_directory_safe_candidates(&target),
                        )
                    {
                        return Err("repository path is not owned by current user".to_string());
                    }
                }
                if target_meta.is_file() {
                    return probe_git_dir_from_gitfile(
                        &dot_git,
                        cur,
                        false,
                        check_owner,
                        safe_dir_values,
                    );
                }
                if let ProbeOutcome::Found(found) =
                    probe_dot_git_dir(&dot_git, &target, Some(cur), check_owner, safe_dir_values)?
                {
                    return Ok(ProbeOutcome::Found(found));
                }
            } else {
                return Err("discover repository: non-regular .git entry".to_string());
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) if err.raw_os_error() == Some(libc::ENOTDIR) => {}
        Err(_) => return Err("discover repository: cannot inspect .git entry".to_string()),
    }

    probe_bare_candidate(cur, check_owner, safe_dir_values)
}

fn logical_equivalent(
    logical_start: &Path,
    ascents: usize,
    physical_cur: &Path,
) -> Option<PathBuf> {
    let mut candidate = logical_start.to_path_buf();
    for _ in 0..ascents {
        if !candidate.pop() {
            return None;
        }
    }
    if std::fs::canonicalize(&candidate).ok().as_deref() == Some(physical_cur) {
        Some(candidate)
    } else {
        None
    }
}

fn discover_upwards(
    abs_start: &Path,
    ceiling_dirs: &[PathBuf],
    cross_fs: bool,
    check_owner: &dyn Fn(&Path) -> Result<bool, String>,
    safe_dir_values: &[Option<String>],
) -> Result<DiscoveredRepository, String> {
    let start_meta = std::fs::metadata(abs_start).map_err(|_| {
        format!(
            "discover repository: cannot access directory '{}'",
            abs_start.display()
        )
    })?;
    if !start_meta.is_dir() {
        return Err(format!(
            "discover repository: '{}' is not a directory",
            abs_start.display()
        ));
    }
    let initial_dev = start_meta.dev();

    let physical_start = std::fs::canonicalize(abs_start).ok();
    let max_height = if ceiling_dirs.is_empty() {
        None
    } else {
        find_ceiling_height(physical_start.as_deref().unwrap_or(abs_start), ceiling_dirs)
    };

    let logical_start = abs_start.to_path_buf();
    let mut cur = abs_start.to_path_buf();
    let mut using_physical = false;
    let mut physical_ascents = 0usize;
    let mut height = 0usize;

    loop {
        if max_height.is_some_and(|max| height >= max) {
            return Err(format!(
                "discover repository: could not find a git repository in '{}' within ceiling directories",
                abs_start.display()
            ));
        }

        if height > 0 && !cross_fs {
            let cur_meta = std::fs::symlink_metadata(&cur).map_err(|_| {
                format!(
                    "discover repository: cannot access directory '{}'",
                    cur.display()
                )
            })?;
            if !cur_meta.is_dir() {
                return Err(format!(
                    "discover repository: '{}' is not a directory",
                    cur.display()
                ));
            }
            if cur_meta.dev() != initial_dev {
                return Err(format!(
                    "discover repository: could not find a git repository in '{}' within filesystem boundary",
                    abs_start.display()
                ));
            }
        }

        let probe_cur = if using_physical {
            logical_equivalent(&logical_start, physical_ascents, &cur)
                .unwrap_or_else(|| cur.clone())
        } else {
            cur.clone()
        };

        if let ProbeOutcome::Found(found) =
            probe_directory(&probe_cur, check_owner, safe_dir_values)?
        {
            return Ok(found);
        }

        if height == 0 && !using_physical {
            if let Some(ref phys) = physical_start {
                if phys != &cur {
                    cur = phys.clone();
                    using_physical = true;
                    physical_ascents = 0;
                }
            }
        }

        if !cur.pop() {
            return Err(format!(
                "discover repository: could not find a git repository in '{}' or any parent directory",
                abs_start.display()
            ));
        }
        if using_physical {
            physical_ascents += 1;
        }
        height += 1;
    }
}

/// Fail-closed repository discovery and opening (Slice 1).
/// Enforces ADR-0008 invariants before `gix` ever opens `.git/config` or follows includes.
pub fn open_fail_closed(
    start: &Path,
    env: &DiscoveryEnv,
    hooks: &OpenHooks<'_>,
) -> Result<OpenedRepository, String> {
    open_fail_closed_inner(start, env, hooks, None)
}

/// Fail-closed repository discovery and opening using caller-supplied frozen
/// effective configuration records instead of evaluating the discovered
/// checkout's own conditional includes and worktree config.
///
/// Enforces the same protected-config, repository ownership, layout, format,
/// and post-open identity checks as `open_fail_closed`, while preflighting and
/// applying auxiliary config (`core.excludesFile`, `core.attributesFile`, and
/// `<commondir>/info/{exclude,attributes}`) from `effective_records_override`
/// from the start.
pub fn open_fail_closed_with_config_override(
    start: &Path,
    env: &DiscoveryEnv,
    hooks: &OpenHooks<'_>,
    effective_records_override: &[ConfigRecord],
) -> Result<OpenedRepository, String> {
    open_fail_closed_inner(start, env, hooks, Some(effective_records_override))
}

fn open_fail_closed_inner(
    start: &Path,
    env: &DiscoveryEnv,
    hooks: &OpenHooks<'_>,
    config_override: Option<&[ConfigRecord]>,
) -> Result<OpenedRepository, String> {
    // 1. Validate environment & protected configuration BEFORE touching the repo.
    let protected = load_protected_config_parts(env)?;
    let protected_records = &protected.protected_records;
    let across_fs = parse_discovery_across_fs(env.git_discovery_across_filesystem.as_deref())?;
    let ceiling_dirs: Vec<PathBuf> = env
        .git_ceiling_directories
        .as_deref()
        .map(parse_ceiling_dirs)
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

    // 2. Discover gitdir read-only via non-blocking bounded upward walk (never parses repo config!).
    let discovered = discover_upwards(
        &abs_start,
        &ceiling_dirs,
        across_fs,
        &check_owner,
        &safe_dir_values,
    )?;
    let discovered_git_dir = if discovered.raw_git_dir.is_absolute() {
        discovered.raw_git_dir
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(&discovered.raw_git_dir)
    };
    let resolved_git_dir = std::fs::canonicalize(&discovered_git_dir)
        .map_err(|_| "cannot validate repository identity".to_string())?;
    let raw_git_dir = lexically_clean(&discovered_git_dir);
    let git_dir_meta = std::fs::symlink_metadata(&resolved_git_dir)
        .map_err(|_| "cannot validate repository identity".to_string())?;
    if !git_dir_meta.is_dir() {
        return Err("cannot validate repository identity".to_string());
    }
    let validated_git_id = FileIdentity::from_metadata(&git_dir_meta);

    let resolved_start = std::fs::canonicalize(&abs_start).unwrap_or_else(|_| abs_start.clone());
    let inside_git_dir = resolved_start.starts_with(&resolved_git_dir);

    let (resolved_workdir, validated_work_id) = if inside_git_dir {
        (None, None)
    } else {
        match discovered.maybe_workdir {
            Some(ref wd) => {
                let abs_wd = if wd.is_absolute() {
                    wd.clone()
                } else {
                    std::env::current_dir().map_err(|e| e.to_string())?.join(wd)
                };
                let canon = std::fs::canonicalize(&abs_wd)
                    .map_err(|_| "cannot validate repository identity".to_string())?;
                let wd_meta = std::fs::symlink_metadata(&canon)
                    .map_err(|_| "cannot validate repository identity".to_string())?;
                if !wd_meta.is_dir() {
                    return Err("cannot validate repository identity".to_string());
                }
                let id = FileIdentity::from_metadata(&wd_meta);
                (Some(canon), Some(id))
            }
            None => (None, None),
        }
    };
    let via_dot_git = resolved_workdir.is_some();

    // 3. Pre-open ownership validation (gitdir, workdir, .git marker link & target).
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

    // 8. Preflight ALL local includes and `config.worktree` (and its includes) BEFORE gix::open,
    //    or use the caller-supplied frozen destination config override directly.
    let worktree_cfg_path = resolved_git_dir.join("config.worktree");
    let effective_records = match config_override {
        Some(override_records) => {
            // Still reject non-regular / oversized config.worktree if present on disk.
            match read_bounded_regular_file(&worktree_cfg_path, true, MAX_CONFIG_BYTES) {
                Ok(_) | Err(SafeFsError::NotFound) => {}
                Err(_) => return Err("cannot read ordinary Git configuration".to_string()),
            }
            override_records.to_vec()
        }
        None => {
            let full_ctx = IncludeContext {
                git_dir: Some(&resolved_git_dir),
                raw_git_dir: Some(&raw_git_dir),
                branch: branch_name.as_deref(),
                home: env.home.as_deref(),
                protected_only: false,
            };

            let mut worktree_config_enabled = false;
            for rec in &local_records {
                if rec.key == "extensions.worktreeconfig" {
                    worktree_config_enabled = parse_git_bool(rec.value.as_deref())
                        .map_err(|_| "invalid extensions.worktreeConfig".to_string())?;
                }
            }

            let wt_records = if worktree_config_enabled {
                match read_bounded_regular_file(&worktree_cfg_path, true, MAX_CONFIG_BYTES) {
                    Ok((bytes, _)) => parse_config_bytes_safe(
                        &bytes,
                        Some(worktree_cfg_path.clone()),
                        ConfigScope::Worktree,
                    )?,
                    Err(SafeFsError::NotFound) => Vec::new(),
                    Err(_) => return Err("cannot read ordinary Git configuration".to_string()),
                }
            } else {
                // Still reject non-regular / oversized config.worktree if present on disk.
                match read_bounded_regular_file(&worktree_cfg_path, true, MAX_CONFIG_BYTES) {
                    Ok(_) | Err(SafeFsError::NotFound) => Vec::new(),
                    Err(_) => return Err("cannot read ordinary Git configuration".to_string()),
                }
            };

            let mut combined_before_worktree = protected.raw_file_records;
            combined_before_worktree.extend(local_records);

            let remote_urls = prescan_remote_urls(
                &[
                    &combined_before_worktree,
                    &wt_records,
                    &protected.raw_cmd_records,
                ],
                &full_ctx,
                true,
            )?;

            let mut effective_records = evaluate_records_with_includes(
                &combined_before_worktree,
                &full_ctx,
                true,
                false,
                &remote_urls,
            )?;
            if worktree_config_enabled {
                let expanded_wt = evaluate_records_with_includes(
                    &wt_records,
                    &full_ctx,
                    true,
                    false,
                    &remote_urls,
                )?;
                effective_records.extend(expanded_wt);
            }
            // Evaluate raw command-scope records once with full context (command overrides win last).
            let expanded_cmd_full = evaluate_records_with_includes(
                &protected.raw_cmd_records,
                &full_ctx,
                true,
                true,
                &remote_urls,
            )?;
            effective_records.extend(expanded_cmd_full);
            effective_records
        }
    };

    // Preflight effective `core.excludesFile`, `core.attributesFile`, and
    // `<commondir>/info/{exclude,attributes}` BEFORE gix::open!
    let info_rules =
        preflight_excludes_and_attributes(&effective_records, &resolved_common_dir, env)?;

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
    if let (Some(wd), Some(work_id)) = (resolved_workdir.as_deref(), validated_work_id) {
        let opened_wd = repo.workdir().unwrap_or(wd);
        verify_post_open_identity(opened_wd, wd, work_id)?;
    } else if let Some(opened_wd) = repo.workdir() {
        validate_opened_workdir_ownership(opened_wd, &check_owner, &safe_dir_values)?;
    }

    Ok(OpenedRepository {
        repo,
        git_dir: resolved_git_dir,
        common_dir: resolved_common_dir,
        work_dir: resolved_workdir,
        effective_records,
        info_rules,
    })
}

pub(crate) struct PinnedWorktreeOpen {
    pub(crate) opened: OpenedRepository,
    pub(crate) head_bytes: Vec<u8>,
}

/// Fail-closed open of a linked worktree anchored strictly to its already-pinned
/// checkout, admin, and common directory descriptors.
///
/// Validates ownership via `fstat` on the pinned descriptors (with protected
/// `safe.directory` fallback against the canonical paths), reads `.git`,
/// `commondir`, `HEAD`, `config`, `config.worktree`, and `info/{exclude,attributes}`
/// directly from the pinned descriptors, and builds the thread-local
/// `gix::Repository` by applying the evaluated effective configuration onto
/// `base.repo` without re-opening the worktree by pathname.
#[allow(clippy::too_many_arguments)]
pub(crate) fn open_pinned_linked_worktree(
    base: &OpenedRepository,
    env: &DiscoveryEnv,
    hooks: &OpenHooks<'_>,
    work_dir: &Path,
    work_dir_fd: &impl AsFd,
    git_dir: &Path,
    git_dir_fd: &impl AsFd,
    common_dir: &Path,
    common_dir_fd: &impl AsFd,
    config_override: Option<&[ConfigRecord]>,
) -> Result<PinnedWorktreeOpen, String> {
    let protected = load_protected_config_parts(env)?;
    let protected_records = &protected.protected_records;
    let safe_dir_values: Vec<Option<String>> = protected_records
        .iter()
        .filter(|r| r.key == "safe.directory")
        .map(|r| r.value.clone())
        .collect();

    // 1. Validate checkout `.git` pointer directly via `work_dir_fd`.
    let (dot_git_bytes, dot_git_meta) =
        read_bounded_regular_file_at(work_dir_fd, c".git", MAX_COMMONDIR_BYTES)
            .map_err(|_| "worktree Git-directory identity changed".to_string())?;
    let dot_git_target = parse_gitdir_file_bytes(&dot_git_bytes, &work_dir.join(".git"))
        .map_err(|_| "worktree Git-directory identity changed".to_string())?;
    let dot_git_clean = lexically_clean(&dot_git_target);
    let dot_git_matches = dot_git_clean == git_dir
        || std::fs::canonicalize(&dot_git_target)
            .map(|canon| canon == git_dir)
            .unwrap_or(false);
    if !dot_git_matches {
        return Err("worktree Git-directory identity changed".to_string());
    }

    // 2. Validate admin `commondir` directly via `git_dir_fd`.
    let (commondir_bytes, _) =
        read_bounded_regular_file_at(git_dir_fd, c"commondir", MAX_COMMONDIR_BYTES)
            .map_err(|_| "cannot read repository common directory".to_string())?;
    if commondir_bytes.contains(&0) {
        return Err("cannot read repository common directory".to_string());
    }
    let commondir_text = std::str::from_utf8(&commondir_bytes)
        .map_err(|_| "cannot read repository common directory".to_string())?
        .trim_end_matches([' ', '\t', '\r', '\n', '\x0b', '\x0c']);
    if commondir_text.is_empty() {
        return Err("cannot read repository common directory".to_string());
    }
    let raw_common = if Path::new(commondir_text).is_absolute() {
        PathBuf::from(commondir_text)
    } else {
        git_dir.join(commondir_text)
    };
    let raw_common_clean = lexically_clean(&raw_common);
    let common_matches = raw_common_clean == common_dir
        || std::fs::canonicalize(&raw_common)
            .map(|canon| canon == common_dir)
            .unwrap_or(false);
    if !common_matches {
        return Err("worktree Git-directory identity changed".to_string());
    }

    // 3. Ownership and protected `safe.directory` validation on the pinned FDs.
    let check_fd_owner = |fd: &dyn AsFd, path: &Path| -> Result<bool, String> {
        let res = match hooks.owner_check {
            Some(f) => f(path),
            None => fd_owned_by_current_user(&fd),
        };
        res.map_err(|_| "cannot validate repository ownership".to_string())
    };
    let git_dir_owned = check_fd_owner(git_dir_fd, git_dir)?;
    let work_dir_owned = check_fd_owner(work_dir_fd, work_dir)?;
    let dot_git_owned = match hooks.owner_check {
        Some(f) => f(&work_dir.join(".git"))
            .map_err(|_| "cannot validate repository ownership".to_string())?,
        None => metadata_owned_by_current_user(&dot_git_meta),
    };
    if !work_dir_owned || !dot_git_owned {
        if !safe_directory_allows(
            &safe_dir_values,
            std::slice::from_ref(&work_dir.to_path_buf()),
        ) {
            return Err("repository path is not owned by current user".to_string());
        }
    }
    if !git_dir_owned {
        let cands = git_directory_safe_candidates(git_dir);
        if !safe_directory_allows(&safe_dir_values, &cands) {
            return Err("repository path is not owned by current user".to_string());
        }
    }
    let common_dir_owned = check_fd_owner(common_dir_fd, common_dir)?;
    if !common_dir_owned {
        let cands = git_directory_safe_candidates(common_dir);
        if !safe_directory_allows(&safe_dir_values, &cands) {
            return Err("repository path is not owned by current user".to_string());
        }
    }

    // 4. Read bounded HEAD directly via `git_dir_fd`.
    let (head_bytes, _) = read_bounded_regular_file_at(git_dir_fd, c"HEAD", MAX_HEAD_BYTES)
        .map_err(|_| "cannot read repository HEAD".to_string())?;
    if head_bytes.contains(&0) {
        return Err("cannot read repository HEAD".to_string());
    }
    let head_text = std::str::from_utf8(&head_bytes)
        .map_err(|_| "cannot read repository HEAD".to_string())?
        .trim();
    let branch_name = head_text.strip_prefix("ref:").map(|t| t.trim().to_owned());

    // 5. Read `<commondir>/config` directly via `common_dir_fd` and validate format.
    let local_config_path = common_dir.join("config");
    let local_records =
        match read_bounded_regular_file_at(common_dir_fd, c"config", MAX_CONFIG_BYTES) {
            Ok((bytes, _)) => {
                parse_config_bytes_safe(&bytes, Some(local_config_path.clone()), ConfigScope::Local)
                    .map_err(|_| "cannot parse repository format configuration".to_string())?
            }
            Err(SafeFsError::NotFound) => Vec::new(),
            Err(_) => return Err("cannot read repository format configuration".to_string()),
        };
    validate_repository_format(&local_records)?;

    // 6. Read `config.worktree` directly via `git_dir_fd` and evaluate effective config.
    let worktree_cfg_path = git_dir.join("config.worktree");
    let effective_records = match config_override {
        Some(override_records) => {
            match read_bounded_regular_file_at(git_dir_fd, c"config.worktree", MAX_CONFIG_BYTES) {
                Ok(_) | Err(SafeFsError::NotFound) => {}
                Err(_) => return Err("cannot read ordinary Git configuration".to_string()),
            }
            override_records.to_vec()
        }
        None => {
            let full_ctx = IncludeContext {
                git_dir: Some(git_dir),
                raw_git_dir: Some(git_dir),
                branch: branch_name.as_deref(),
                home: env.home.as_deref(),
                protected_only: false,
            };

            let mut worktree_config_enabled = false;
            for rec in &local_records {
                if rec.key == "extensions.worktreeconfig" {
                    worktree_config_enabled = parse_git_bool(rec.value.as_deref())
                        .map_err(|_| "invalid extensions.worktreeConfig".to_string())?;
                }
            }

            let wt_records = if worktree_config_enabled {
                match read_bounded_regular_file_at(git_dir_fd, c"config.worktree", MAX_CONFIG_BYTES)
                {
                    Ok((bytes, _)) => parse_config_bytes_safe(
                        &bytes,
                        Some(worktree_cfg_path.clone()),
                        ConfigScope::Worktree,
                    )?,
                    Err(SafeFsError::NotFound) => Vec::new(),
                    Err(_) => return Err("cannot read ordinary Git configuration".to_string()),
                }
            } else {
                match read_bounded_regular_file_at(git_dir_fd, c"config.worktree", MAX_CONFIG_BYTES)
                {
                    Ok(_) | Err(SafeFsError::NotFound) => Vec::new(),
                    Err(_) => return Err("cannot read ordinary Git configuration".to_string()),
                }
            };

            let mut combined_before_worktree = protected.raw_file_records;
            combined_before_worktree.extend(local_records);

            let remote_urls = prescan_remote_urls(
                &[
                    &combined_before_worktree,
                    &wt_records,
                    &protected.raw_cmd_records,
                ],
                &full_ctx,
                true,
            )?;

            let mut effective_records = evaluate_records_with_includes(
                &combined_before_worktree,
                &full_ctx,
                true,
                false,
                &remote_urls,
            )?;
            if worktree_config_enabled {
                let expanded_wt = evaluate_records_with_includes(
                    &wt_records,
                    &full_ctx,
                    true,
                    false,
                    &remote_urls,
                )?;
                effective_records.extend(expanded_wt);
            }
            let expanded_cmd_full = evaluate_records_with_includes(
                &protected.raw_cmd_records,
                &full_ctx,
                true,
                true,
                &remote_urls,
            )?;
            effective_records.extend(expanded_cmd_full);
            effective_records
        }
    };

    // 7. Preflight global/info excludes and attributes anchored to `common_dir_fd`.
    let info_rules =
        preflight_excludes_and_attributes_at(&effective_records, common_dir, common_dir_fd, env)?;

    // 8. Reuse `base.repo`'s validated ODB and common ref store with this
    //    worktree's effective configuration snapshot.
    let repo = repo_with_effective_config(&base.repo, &effective_records, env)?;

    Ok(PinnedWorktreeOpen {
        opened: OpenedRepository {
            repo,
            git_dir: git_dir.to_path_buf(),
            common_dir: common_dir.to_path_buf(),
            work_dir: Some(work_dir.to_path_buf()),
            effective_records,
            info_rules,
        },
        head_bytes,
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

fn resolve_gix_config_path_target(
    raw: &str,
    env: &DiscoveryEnv,
    label: &str,
) -> Result<Option<PathBuf>, String> {
    let gix_path = gix::config::Path::from(raw);
    if gix_path.is_empty() {
        return Ok(None);
    }
    let home_dir = env.home.as_deref().filter(|h| !h.as_os_str().is_empty());
    let install_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let ctx = gix::config::path::interpolate::Context {
        git_install_dir: install_dir.as_deref(),
        home_dir,
        home_for_user: Some(gix::config::path::interpolate::home_for_user),
    };
    gix_path
        .interpolate(ctx)
        .map(Some)
        .map_err(|_| format!("cannot interpolate Git {label} path"))
}

fn map_preflight_auxiliary_config_result(
    res: Result<(Vec<u8>, std::fs::Metadata), SafeFsError>,
    path: PathBuf,
    label: &str,
) -> Result<Option<ValidatedRuleFile>, String> {
    match res {
        Ok((bytes, _)) => Ok(Some(ValidatedRuleFile { path, bytes })),
        Err(SafeFsError::NotFound) => Ok(None),
        Err(SafeFsError::NotRegularFile) => {
            Err(format!("cannot read non-regular Git {label} file"))
        }
        Err(SafeFsError::TooLarge(_)) => Err(format!("cannot read oversized Git {label} file")),
        Err(_) => Err(format!("cannot read Git {label} file")),
    }
}

fn preflight_auxiliary_config_file(
    path: &Path,
    no_follow: bool,
    label: &str,
) -> Result<Option<ValidatedRuleFile>, String> {
    map_preflight_auxiliary_config_result(
        read_bounded_regular_file(path, no_follow, MAX_CONFIG_BYTES),
        path.to_path_buf(),
        label,
    )
}

fn preflight_auxiliary_config_file_at(
    dir: &impl AsFd,
    name: &CStr,
    display_path: PathBuf,
    label: &str,
) -> Result<Option<ValidatedRuleFile>, String> {
    map_preflight_auxiliary_config_result(
        read_bounded_regular_file_at(dir, name, MAX_CONFIG_BYTES),
        display_path,
        label,
    )
}

/// Preflight effective `core.excludesFile`, `core.attributesFile` (including
/// default XDG fallbacks when unset), optional system attributes, and
/// `<commondir>/info/{exclude,attributes}` via bounded, non-blocking
/// regular-file reads before `gix` opens or applies configuration, returning
/// the validated bytes so downstream stacks consume them without a second
/// pathname open.
pub(crate) fn preflight_excludes_and_attributes(
    records: &[ConfigRecord],
    common_dir: &Path,
    env: &DiscoveryEnv,
) -> Result<ValidatedInfoRules, String> {
    let common_fd = sys::open_dir_search(common_dir)
        .map_err(|_| "cannot inspect Git info directory".to_string())?;
    preflight_excludes_and_attributes_at(records, common_dir, &common_fd, env)
}

pub(crate) fn preflight_excludes_and_attributes_at(
    records: &[ConfigRecord],
    common_dir: &Path,
    common_fd: &impl AsFd,
    env: &DiscoveryEnv,
) -> Result<ValidatedInfoRules, String> {
    let mut rules = ValidatedInfoRules::default();

    for (key, xdg_name, label, is_excludes) in [
        ("core.excludesfile", "ignore", "core.excludesFile", true),
        (
            "core.attributesfile",
            "attributes",
            "core.attributesFile",
            false,
        ),
    ] {
        let loaded = match records.iter().rfind(|r| r.key == key) {
            Some(rec) => {
                let raw = rec
                    .value
                    .as_deref()
                    .ok_or_else(|| format!("{label} requires a value"))?;
                if let Some(target) = resolve_gix_config_path_target(raw, env, label)? {
                    let no_follow = matches!(rec.scope, ConfigScope::Local | ConfigScope::Worktree);
                    preflight_auxiliary_config_file(&target, no_follow, label)?
                } else {
                    None
                }
            }
            None => {
                if let Some(path) = default_xdg_git_file(env, xdg_name) {
                    preflight_auxiliary_config_file(&path, false, label)?
                } else {
                    None
                }
            }
        };
        if is_excludes {
            rules.excludes_file = loaded;
        } else {
            rules.attributes_file = loaded;
        }
    }

    if !env.git_config_nosystem
        && let Some(sys_path) = gix::attrs::Source::System.storage_location(&mut |_| None)
    {
        rules.system_attributes_file =
            preflight_auxiliary_config_file(&sys_path, false, "system attributes")?;
    }

    match sys::fstatat_nofollow(common_fd, c".") {
        Ok(Some(EntryKind::Dir)) => {}
        _ => return Err("cannot inspect Git info directory".to_string()),
    }
    match sys::openat_dir_search_nofollow(common_fd, c"info") {
        Ok(info_fd) => {
            match sys::fstatat_nofollow(&info_fd, c".") {
                Ok(Some(EntryKind::Dir)) => {}
                _ => return Err("cannot inspect Git info directory".to_string()),
            }
            let info_dir = common_dir.join("info");
            rules.info_exclude = preflight_auxiliary_config_file_at(
                &info_fd,
                c"exclude",
                info_dir.join("exclude"),
                "info/exclude",
            )?;
            rules.info_attributes = preflight_auxiliary_config_file_at(
                &info_fd,
                c"attributes",
                info_dir.join("attributes"),
                "info/attributes",
            )?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
            return Err("cannot read non-regular Git info directory".to_string());
        }
        Err(_) => return Err("cannot inspect Git info directory".to_string()),
    }

    Ok(rules)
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

pub(crate) fn apply_effective_config(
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

pub(crate) fn repo_with_effective_config(
    repo: &gix::Repository,
    effective_records: &[ConfigRecord],
    env: &DiscoveryEnv,
) -> Result<gix::Repository, String> {
    let mut cloned = repo.clone();
    apply_effective_config(&mut cloned, effective_records, env)?;
    Ok(cloned)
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
                            "unsupported repository object format (extensions.objectformat); tasks requires SHA-1 or SHA-256"
                                .to_string(),
                        );
                    }
                    Some(fmt) => {
                        return Err(format!(
                            "unsupported repository object format (extensions.objectformat={fmt:?}); tasks requires SHA-1 or SHA-256"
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
                            "unsupported repository reference storage (extensions.refstorage); tasks requires files-based refs"
                                .to_string(),
                        );
                    }
                    Some(fmt) => {
                        return Err(format!(
                            "unsupported repository reference storage (extensions.refstorage={fmt:?}); tasks requires files-based refs"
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

fn validate_opened_workdir_ownership(
    opened_wd: &Path,
    check_owner: &dyn Fn(&Path) -> Result<bool, String>,
    safe_dir_values: &[Option<String>],
) -> Result<(), String> {
    let link_path = canonical_link_path(opened_wd);
    let raw_meta = std::fs::symlink_metadata(&link_path)
        .map_err(|_| "cannot validate repository ownership".to_string())?;
    let canon_wd = std::fs::canonicalize(&link_path)
        .map_err(|_| "cannot validate repository ownership".to_string())?;
    let canon_meta = std::fs::symlink_metadata(&canon_wd)
        .map_err(|_| "cannot validate repository ownership".to_string())?;
    if !canon_meta.is_dir() {
        return Err("cannot validate repository identity".to_string());
    }
    let link_owned = if raw_meta.file_type().is_symlink() {
        check_owner(&link_path)?
    } else {
        true
    };
    let target_owned = check_owner(&canon_wd)?;
    if (!link_owned || !target_owned)
        && !safe_directory_allows(safe_dir_values, std::slice::from_ref(&canon_wd))
    {
        return Err("repository path is not owned by current user".to_string());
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
    prospective_worktree_config_with_rules(opened, env, worktree_name, future_branch)
        .map(|(records, _)| records)
}

pub(crate) fn prospective_worktree_config_with_rules(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    worktree_name: &str,
    future_branch: Option<&str>,
) -> Result<(Vec<ConfigRecord>, ValidatedInfoRules), String> {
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
    let mut cmd = parse_git_config_count(env)?;
    if let Some(ref params) = env.git_config_parameters {
        if !params.is_empty() {
            cmd.extend(parse_git_config_parameters(params)?);
        }
    }
    let remote_urls = prescan_remote_urls(&[&base, &cmd], &ctx, true)?;
    let mut out = evaluate_records_with_includes(&base, &ctx, true, false, &remote_urls)?;
    out.extend(evaluate_records_with_includes(
        &cmd,
        &ctx,
        true,
        true,
        &remote_urls,
    )?);
    let rules = preflight_excludes_and_attributes(&out, &opened.common_dir, env)?;
    Ok((out, rules))
}

#[cfg(test)]
mod tests {
    use super::{
        ConfigScope, DiscoveryEnv, OpenHooks, find_ceiling_height, has_colocated_jj,
        has_colocated_jj_with_owner_check, is_valid_head_bytes, lexically_clean, open_fail_closed,
        parse_ceiling_dirs, parse_config_bytes_safe, parse_git_config_nosystem,
        parse_gitdir_file_bytes, resolve_gix_config_path_target,
    };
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

    #[test]
    fn parse_ceiling_dirs_resolves_symlinks_until_empty_marker_and_ignores_relative() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real = tmp.path().join("real");
        let link = tmp.path().join("link");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let raw = format!("{}:relative::{}", link.display(), link.display());
        let parsed = parse_ceiling_dirs(&raw);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], std::fs::canonicalize(&real).unwrap());
        assert_eq!(parsed[1], lexically_clean(&link));
    }

    #[test]
    fn find_ceiling_height_uses_nearest_strict_ancestor() {
        let ceilings = vec![
            PathBuf::from("/a"),
            PathBuf::from("/a/b"),
            PathBuf::from("/a/b/c"),
            PathBuf::from("/other"),
        ];
        assert_eq!(find_ceiling_height(Path::new("/a/b/c"), &ceilings), Some(1));
        assert_eq!(find_ceiling_height(Path::new("/a/b"), &ceilings), Some(1));
        assert_eq!(find_ceiling_height(Path::new("/a"), &ceilings), None);
        assert_eq!(find_ceiling_height(Path::new("/x/y"), &ceilings), None);
    }

    #[test]
    fn is_valid_head_bytes_accepts_refs_and_oids_and_rejects_malformed() {
        assert!(is_valid_head_bytes(b"ref: refs/heads/main\n"));
        assert!(is_valid_head_bytes(b"ref: refs/heads/.invalid\n"));
        assert!(is_valid_head_bytes(
            b"0123456789abcdef0123456789abcdef01234567\n"
        ));
        assert!(is_valid_head_bytes(
            b"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n"
        ));

        assert!(!is_valid_head_bytes(b""));
        assert!(!is_valid_head_bytes(b"ref:   \n"));
        assert!(!is_valid_head_bytes(b"ref: refs/heads/a\nrefs/heads/b\n"));
        assert!(!is_valid_head_bytes(b"ref: refs/heads/main\0\n"));
        assert!(!is_valid_head_bytes(b"not a head file\n"));
        assert!(!is_valid_head_bytes(b"0123456789abcdef\n"));
    }

    #[test]
    fn parse_gitdir_file_bytes_resolves_paths_and_rejects_invalid() {
        let gitfile = Path::new("/repo/wt/.git");
        assert_eq!(
            parse_gitdir_file_bytes(b"gitdir: /abs/git/dir\n", gitfile).unwrap(),
            PathBuf::from("/abs/git/dir")
        );
        assert_eq!(
            parse_gitdir_file_bytes(b"gitdir: ../.git/worktrees/wt\r\n", gitfile).unwrap(),
            PathBuf::from("/repo/wt/../.git/worktrees/wt")
        );
        assert!(parse_gitdir_file_bytes(b"gitdir: \n", gitfile).is_err());
        assert!(parse_gitdir_file_bytes(b"not-gitdir: /a\n", gitfile).is_err());
        assert!(parse_gitdir_file_bytes(b"gitdir: /a\0b\n", gitfile).is_err());
        assert!(parse_gitdir_file_bytes(b"gitdir: /a\n/b\n", gitfile).is_err());
    }

    #[test]
    fn parse_git_config_nosystem_is_case_insensitive() {
        for truthy in [
            "1", "true", "TRUE", "True", "yes", "YES", "Yes", "on", "ON", "On",
        ] {
            assert!(
                parse_git_config_nosystem(Some(truthy)),
                "expected {truthy:?} to enable GIT_CONFIG_NOSYSTEM"
            );
        }
        assert!(!parse_git_config_nosystem(None));
        for falsy in [
            "", "0", "false", "FALSE", "False", "no", "NO", "No", "off", "OFF", "Off", "invalid",
        ] {
            assert!(
                !parse_git_config_nosystem(Some(falsy)),
                "expected {falsy:?} not to enable GIT_CONFIG_NOSYSTEM"
            );
        }
    }

    #[test]
    fn parse_config_bytes_safe_lowercases_legacy_dot_separated_subsections() {
        let cfg = b"\
[gpg.SSH]
\tprogram = /usr/bin/ssh-keygen
[branch.Main]
\tmergeOptions = --no-ff
[filter.LFS]
\tclean = git-lfs clean -- %f
[merge.Custom]
\tdriver = custom-merge %O %A %B
[branch.Feature.One]
\tremote = origin
";
        let records = parse_config_bytes_safe(cfg, None, ConfigScope::Local).unwrap();
        let pairs: Vec<(&str, Option<&str>)> = records
            .iter()
            .map(|r| (r.key.as_str(), r.value.as_deref()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("gpg.ssh.program", Some("/usr/bin/ssh-keygen")),
                ("branch.main.mergeoptions", Some("--no-ff")),
                ("filter.lfs.clean", Some("git-lfs clean -- %f")),
                ("merge.custom.driver", Some("custom-merge %O %A %B")),
                ("branch.feature.one.remote", Some("origin")),
            ]
        );
    }

    #[test]
    fn parse_config_bytes_safe_preserves_quoted_subsection_case() {
        let cfg = b"\
[branch \"Main\"]
\tmergeOptions = --no-ff
[gpg \"SSH\"]
\tprogram = /usr/bin/ssh-keygen
[filter \"LFS\"]
\tclean = git-lfs clean -- %f
[merge \"Custom\"]
\tdriver = custom-merge %O %A %B
[branch \"Feature.One\"]
\tremote = origin
";
        let records = parse_config_bytes_safe(cfg, None, ConfigScope::Local).unwrap();
        let pairs: Vec<(&str, Option<&str>)> = records
            .iter()
            .map(|r| (r.key.as_str(), r.value.as_deref()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("branch.Main.mergeoptions", Some("--no-ff")),
                ("gpg.SSH.program", Some("/usr/bin/ssh-keygen")),
                ("filter.LFS.clean", Some("git-lfs clean -- %f")),
                ("merge.Custom.driver", Some("custom-merge %O %A %B")),
                ("branch.Feature.One.remote", Some("origin")),
            ]
        );
    }

    #[test]
    fn resolve_gix_config_path_target_distinguishes_empty_valid_and_invalid_interpolation() {
        let env_no_home = DiscoveryEnv {
            home: None,
            git_config_nosystem: true,
            ..Default::default()
        };
        let env_empty_home = DiscoveryEnv {
            home: Some(PathBuf::new()),
            git_config_nosystem: true,
            ..Default::default()
        };
        let env_home = DiscoveryEnv {
            home: Some(PathBuf::from("/fake/home")),
            git_config_nosystem: true,
            ..Default::default()
        };
        let env_tilde_home = DiscoveryEnv {
            home: Some(PathBuf::from("~literal-home")),
            git_config_nosystem: true,
            ..Default::default()
        };

        for label in ["core.excludesFile", "core.attributesFile"] {
            // Explicit empty overrides succeed with None even without HOME.
            assert_eq!(
                resolve_gix_config_path_target("", &env_no_home, label).unwrap(),
                None
            );
            assert_eq!(
                resolve_gix_config_path_target(":(optional)", &env_no_home, label).unwrap(),
                None
            );

            // Absolute and relative paths (with or without :(optional)) resolve cleanly.
            assert_eq!(
                resolve_gix_config_path_target("/abs/rules", &env_no_home, label).unwrap(),
                Some(PathBuf::from("/abs/rules"))
            );
            assert_eq!(
                resolve_gix_config_path_target(":(optional)/abs/rules", &env_no_home, label)
                    .unwrap(),
                Some(PathBuf::from("/abs/rules"))
            );
            assert_eq!(
                resolve_gix_config_path_target("rel/rules", &env_no_home, label).unwrap(),
                Some(PathBuf::from("rel/rules"))
            );
            assert_eq!(
                resolve_gix_config_path_target(":(optional)rel/rules", &env_no_home, label)
                    .unwrap(),
                Some(PathBuf::from("rel/rules"))
            );

            // Valid tilde expansion resolves against DiscoveryEnv.home without re-interpolating it.
            assert_eq!(
                resolve_gix_config_path_target("~", &env_home, label).unwrap(),
                Some(PathBuf::from("/fake/home"))
            );
            assert_eq!(
                resolve_gix_config_path_target("~/sub/rules", &env_home, label).unwrap(),
                Some(PathBuf::from("/fake/home/sub/rules"))
            );
            assert_eq!(
                resolve_gix_config_path_target(":(optional)~/sub/rules", &env_home, label).unwrap(),
                Some(PathBuf::from("/fake/home/sub/rules"))
            );
            assert_eq!(
                resolve_gix_config_path_target("~/sub/rules", &env_tilde_home, label).unwrap(),
                Some(PathBuf::from("~literal-home/sub/rules"))
            );

            // Invalid tilde interpolation fails closed with a concise redacted diagnostic.
            for env in [&env_no_home, &env_empty_home] {
                for raw in [
                    "~",
                    "~/secret-token",
                    ":(optional)~",
                    ":(optional)~/secret-token",
                ] {
                    let err = resolve_gix_config_path_target(raw, env, label).unwrap_err();
                    assert!(
                        err.contains("cannot interpolate") && err.contains(label),
                        "expected redacted interpolation error for {label} ({raw:?}), got: {err}"
                    );
                    assert!(
                        !err.contains("secret-token") && !err.contains('~'),
                        "diagnostic must redact raw configured path for {label} ({raw:?}): {err}"
                    );
                }
            }

            // Unknown ~user fails closed even when HOME is set and redacts user/path.
            for raw in [
                "~tasks_nonexistent_user_572",
                "~tasks_nonexistent_user_572/secret-token",
                ":(optional)~tasks_nonexistent_user_572/secret-token",
            ] {
                let err = resolve_gix_config_path_target(raw, &env_home, label).unwrap_err();
                assert!(
                    err.contains("cannot interpolate") && err.contains(label),
                    "expected redacted interpolation error for {label} ({raw:?}), got: {err}"
                );
                assert!(
                    !err.contains("tasks_nonexistent_user_572")
                        && !err.contains("secret-token")
                        && !err.contains('~'),
                    "diagnostic must redact raw configured path for {label} ({raw:?}): {err}"
                );
            }
        }
    }

    fn init_colocated_jj_test_repo(repo_dir: &Path) -> DiscoveryEnv {
        std::fs::create_dir_all(repo_dir).unwrap();
        crate::test_git::run_git(repo_dir, &["init", "-b", "main"]);
        std::fs::write(repo_dir.join("README.md"), b"hello\n").unwrap();
        crate::test_git::run_git(repo_dir, &["add", "README.md"]);
        crate::test_git::run_git(repo_dir, &["commit", "-m", "initial"]);
        DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        }
    }

    #[test]
    fn has_colocated_jj_true_for_real_owned_dir_from_primary_and_linked_worktree() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let env = init_colocated_jj_test_repo(&repo_dir);

        let jj_dir = repo_dir.join(".jj");
        std::fs::create_dir(&jj_dir).unwrap();
        std::fs::write(jj_dir.join(".gitignore"), b"/*\n").unwrap();

        let opened_primary = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        assert!(has_colocated_jj(&opened_primary));
        assert!(
            !has_colocated_jj_with_owner_check(&opened_primary, |_| false),
            "foreign-owned .jj directory must fail closed"
        );

        let wt_dir = repo_dir.join(".agent-worktrees").join("task-1");
        std::fs::create_dir_all(wt_dir.parent().unwrap()).unwrap();
        crate::test_git::run_git(
            &repo_dir,
            &[
                "worktree",
                "add",
                "-b",
                "task/demo-1",
                wt_dir.to_str().unwrap(),
                "main",
            ],
        );
        let opened_wt = open_fail_closed(&wt_dir, &env, &OpenHooks::default()).unwrap();
        assert!(
            has_colocated_jj(&opened_wt),
            "linked worktree under container with .jj/ must detect colocated jj"
        );
    }

    #[test]
    fn has_colocated_jj_false_when_jj_absent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let env = init_colocated_jj_test_repo(&repo_dir);

        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        assert!(!has_colocated_jj(&opened));
    }

    #[test]
    fn has_colocated_jj_false_for_regular_file_or_fifo_at_dot_jj() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let env = init_colocated_jj_test_repo(&repo_dir);

        let jj_path = repo_dir.join(".jj");
        std::fs::write(&jj_path, b"not a directory\n").unwrap();
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        assert!(!has_colocated_jj(&opened));

        std::fs::remove_file(&jj_path).unwrap();
        crate::test_common::make_fifo(&jj_path);
        assert!(
            !has_colocated_jj(&opened),
            "FIFO at .jj must fail closed without blocking"
        );
    }

    #[test]
    fn has_colocated_jj_false_for_symlink_at_dot_jj() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let env = init_colocated_jj_test_repo(&repo_dir);
        let real_target = tmp.path().join("external-jj");
        std::fs::create_dir(&real_target).unwrap();

        let jj_path = repo_dir.join(".jj");
        symlink(&real_target, &jj_path).unwrap();
        let opened = open_fail_closed(&repo_dir, &env, &OpenHooks::default()).unwrap();
        assert!(
            !has_colocated_jj(&opened),
            "symlink to real directory at .jj must fail closed"
        );

        std::fs::remove_file(&jj_path).unwrap();
        symlink(tmp.path().join("missing-jj"), &jj_path).unwrap();
        assert!(
            !has_colocated_jj(&opened),
            "dangling symlink at .jj must fail closed"
        );
    }

    #[test]
    fn has_colocated_jj_false_for_bare_worktrees_container_without_top_level_jj() {
        let tmp = tempfile::TempDir::new().unwrap();
        let container = tmp.path().join("project");
        let bare_git = container.join(".git");
        std::fs::create_dir_all(&bare_git).unwrap();
        crate::test_git::run_git(&bare_git, &["init", "--bare", "-b", "main"]);

        let main_wt = container.join("main");
        crate::test_git::run_git(
            &bare_git,
            &[
                "worktree",
                "add",
                "--orphan",
                "-b",
                "main",
                main_wt.to_str().unwrap(),
            ],
        );
        std::fs::write(main_wt.join("README.md"), b"hello\n").unwrap();
        crate::test_git::run_git(&main_wt, &["add", "README.md"]);
        crate::test_git::run_git(&main_wt, &["commit", "-m", "initial"]);

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };

        let opened_root = open_fail_closed(&container, &env, &OpenHooks::default()).unwrap();
        assert!(!has_colocated_jj(&opened_root));

        // Even if a sibling worktree contains a `.jj` directory, the container
        // root itself does not, so task checkouts under `<container>/.agent-worktrees/`
        // do not have `.jj/` as an ancestor.
        std::fs::create_dir(main_wt.join(".jj")).unwrap();
        let opened_main = open_fail_closed(&main_wt, &env, &OpenHooks::default()).unwrap();
        assert!(!has_colocated_jj(&opened_main));
        assert!(!has_colocated_jj(&opened_root));
    }

    #[test]
    fn has_colocated_jj_false_for_named_bare_repo_with_sibling_jj() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bare_dir = tmp.path().join("project.git");
        std::fs::create_dir(&bare_dir).unwrap();
        crate::test_git::run_git(&bare_dir, &["init", "--bare", "-b", "main"]);
        std::fs::create_dir(tmp.path().join(".jj")).unwrap();

        let env = DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        };
        let opened = open_fail_closed(&bare_dir, &env, &OpenHooks::default()).unwrap();
        assert!(
            !has_colocated_jj(&opened),
            "traditional bare repo *.git must not treat sibling parent .jj as colocated"
        );
    }
}
