use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::merge::blob::builtin_driver::text::Labels;
use gix::merge::plumbing as gix_merge;
use gix::objs::{Commit, WriteTo, tree::EntryKind};
use gix::prelude::Write as ObjWrite;
use gix::refs::file::transaction::PackedRefs;
use gix::refs::file::transaction::prepare::{MustNotExist, ReferenceOutOfDate};
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use gix::refs::{FullName, Target};
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{
    ConfigRecord, ConfigScope, DiscoveryEnv, IncludeContext, OpenedRepository,
    evaluate_records_with_includes, expand_config_path, load_system_and_global_records,
    parse_config_bytes_safe, parse_git_config_count, parse_git_config_parameters,
};
use crate::inspect::{validate_literal_path, verify_exact_path_components};
use crate::safe_fs::{MAX_CONFIG_BYTES, SafeFsError, read_bounded_regular_file};
use crate::worktrees::{ActorSignature, safe_filter_options_from_records};

// ---------------------------------------------------------------------------
// 1. Index format validation (replaces `index_format.go`)
// ---------------------------------------------------------------------------

/// Validate raw Git index bytes: rejects unsupported versions (<2 or >4),
/// split index (`link`), sparse index (`sdir`), malformed entries, and unknown
/// extensions rather than silently dropping unknown state.
pub fn validate_index_format_bytes(
    data: &[u8],
    object_hash: gix::hash::Kind,
) -> Result<(), String> {
    let hash_len = object_hash.len_in_bytes();
    if data.len() < 12 + hash_len || &data[..4] != b"DIRC" {
        return Err("invalid Git index header".to_string());
    }
    let version = u32::from_be_bytes(data[4..8].try_into().unwrap());
    if !(2..=4).contains(&version) {
        return Err(format!(
            "unsupported Git index version {version}; preserve the index and convert it explicitly before retrying"
        ));
    }
    let count = u32::from_be_bytes(data[8..12].try_into().unwrap());
    let end = data.len() - hash_len;
    let flags_offset = 40 + hash_len;
    let fixed_entry_len = flags_offset + 2;
    let mut offset = 12usize;
    let malformed = || "malformed Git index entries or extensions".to_string();

    for _ in 0..count {
        let start = offset;
        if offset + fixed_entry_len > end {
            return Err(malformed());
        }
        let flags = u16::from_be_bytes(
            data[offset + flags_offset..offset + fixed_entry_len]
                .try_into()
                .unwrap(),
        );
        offset += fixed_entry_len;
        if flags & 0x4000 != 0 {
            if version == 2 || offset + 2 > end {
                return Err(malformed());
            }
            offset += 2;
        }
        if version == 4 {
            // Strip-count uses Git's OFS_DELTA varint encoding.
            let mut steps = 0;
            loop {
                if offset >= end || steps > 9 {
                    return Err(malformed());
                }
                let b = data[offset];
                offset += 1;
                steps += 1;
                if b & 0x80 == 0 {
                    break;
                }
            }
        }
        if offset >= end {
            return Err(malformed());
        }
        let nul = data[offset..end]
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(malformed)?;
        offset += nul + 1;
        if version != 4 {
            offset = start + (offset - start).div_ceil(8) * 8;
        }
        if offset > end {
            return Err(malformed());
        }
    }

    while offset < end {
        if offset + 8 > end {
            return Err(malformed());
        }
        let name = &data[offset..offset + 4];
        let size = u32::from_be_bytes(data[offset + 4..offset + 8].try_into().unwrap()) as usize;
        offset += 8;
        if size > end - offset {
            return Err(malformed());
        }
        match name {
            b"link" => {
                return Err(
                    "unsupported split Git index (link extension); preserve it and disable split index explicitly before retrying"
                        .to_string(),
                );
            }
            b"sdir" => {
                return Err(
                    "unsupported sparse Git index (sdir extension); preserve it and expand to a full index explicitly before retrying"
                        .to_string(),
                );
            }
            b"TREE" | b"REUC" | b"NAME" | b"EOIE" | b"IEOT" | b"UNTR" | b"FSMN" => {}
            other => {
                let s = String::from_utf8_lossy(other);
                return Err(format!(
                    "unsupported Git index extension {s:?}; preserving the index rather than dropping unknown state"
                ));
            }
        }
        offset += size;
    }
    Ok(())
}

pub fn validate_index_format_file(path: &Path, object_hash: gix::hash::Kind) -> Result<(), String> {
    match read_bounded_regular_file(path, true, 64 << 20) {
        Ok((bytes, _)) => validate_index_format_bytes(&bytes, object_hash),
        Err(SafeFsError::NotFound) => Ok(()),
        Err(e) => Err(format!("read Git index format: {e}")),
    }
}

// ---------------------------------------------------------------------------
// 2. In-memory tree editing (replaces ~350 LOC of trie + treebuilder in `index.go`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TreeEdit {
    pub path: String,
    /// `None` deletes `path`; `Some((id, mode))` upserts it.
    pub entry: Option<(gix::ObjectId, u32)>,
}

/// Apply path upserts/deletes directly on top of `base_tree_id` (or empty tree
/// if `None`) using `gix::Repository::edit_tree` — replaces ~350 lines of Go
/// trie construction + C `git_treebuilder` calls!
pub fn edit_tree(
    opened: &OpenedRepository,
    base_tree_id: Option<gix::ObjectId>,
    edits: &[TreeEdit],
) -> Result<gix::ObjectId, String> {
    let base = base_tree_id.unwrap_or_else(|| gix::ObjectId::empty_tree(opened.repo.object_hash()));
    let mut editor = opened
        .repo
        .edit_tree(base)
        .map_err(|e| format!("init tree editor: {e}"))?;
    for edit in edits {
        validate_literal_path(&edit.path)?;
        match edit.entry {
            None => {
                editor
                    .remove(edit.path.as_str())
                    .map_err(|e| format!("remove {:?}: {e}", edit.path))?;
            }
            Some((id, mode)) => {
                let kind = match mode {
                    0o100644 => EntryKind::Blob,
                    0o100755 => EntryKind::BlobExecutable,
                    0o120000 => EntryKind::Link,
                    0o160000 => EntryKind::Commit,
                    _ => return Err(format!("unsupported tree entry mode {mode:#o}")),
                };
                editor
                    .upsert(edit.path.as_str(), kind, id)
                    .map_err(|e| format!("upsert {:?}: {e}", edit.path))?;
            }
        }
    }
    let out = editor
        .write()
        .map_err(|e| format!("write edited tree: {e}"))?
        .detach();
    Ok(out)
}

// ---------------------------------------------------------------------------
// 3. CAS Reference Transactions & Lock Guards (replaces `transaction.go`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefTxError {
    Changed {
        name: String,
        expected: Option<gix::ObjectId>,
        actual: String,
    },
    Publication(String),
    Closed,
    Other(String),
}

impl std::fmt::Display for RefTxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefTxError::Changed {
                name,
                expected,
                actual,
            } => write!(
                f,
                "reference {name} changed: expected {expected:?}, found {actual}; retry"
            ),
            RefTxError::Publication(msg) => write!(
                f,
                "reference publication failed; inspect publication state before retrying: {msg}"
            ),
            RefTxError::Closed => f.write_str("Git transaction is closed"),
            RefTxError::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for RefTxError {}

/// CAS reference transaction holding native `.lock` files on ALL expected refs
/// across worktree/workflow operations until `commit()` or drop.
/// Holds `gix-ref`'s prepared transaction for `target_ref` continuously from
/// `prepare()` through `commit()` alongside sorted `gix::lock::Marker` guard
/// locks so there is never an unlock-relock window on the publication target.
pub struct RefTransaction<'a> {
    /// Lock handles held on non-target verification refs until commit/drop.
    _guard_locks: Vec<gix::lock::Marker>,
    /// Prepared `gix-ref` transaction holding the target ref lock (and
    /// `packed-refs` lock if needed) continuously from `prepare()` through
    /// `commit()` or rollback on drop.
    prepared: Option<gix::refs::file::Transaction<'a, 'a>>,
    /// Whether this transaction has a publication target (including no-op updates
    /// where `expected[target] == next`).
    has_target: bool,
    committer: Option<ActorSignature>,
    closed: bool,
}

#[derive(Debug)]
enum ExactRefState {
    Absent,
    Object(gix::ObjectId),
    Symbolic(String),
    CaseMismatch,
}

fn format_ref_target(target: &Target) -> String {
    match target {
        Target::Object(id) => id.to_string(),
        Target::Symbolic(sym) => format!("symbolic ({})", sym.as_bstr()),
    }
}

fn map_prepare_error(name: &str, expected: Option<gix::ObjectId>, err: gix::Error) -> RefTxError {
    if let Some(out_of_date) = err.downcast_any_ref::<ReferenceOutOfDate>() {
        return RefTxError::Changed {
            name: name.to_owned(),
            expected,
            actual: format_ref_target(&out_of_date.actual),
        };
    }
    if let Some(exists) = err.downcast_any_ref::<MustNotExist>() {
        return RefTxError::Changed {
            name: name.to_owned(),
            expected,
            actual: format_ref_target(&exists.actual),
        };
    }
    if expected.is_some()
        && err.is_not_found()
        && err.downcast_any_ref::<std::io::Error>().is_none()
    {
        return RefTxError::Changed {
            name: name.to_owned(),
            expected,
            actual: "absent".to_string(),
        };
    }
    RefTxError::Other(format!("lock {name}: {err}"))
}

/// Read the exact-case state of a locked reference (loose first with exact
/// component casing on case-insensitive filesystems like APFS, then fresh
/// byte-exact `packed-refs`).
fn read_locked_ref_exact(
    opened: &OpenedRepository,
    name: &str,
) -> Result<ExactRefState, RefTxError> {
    let base_dir = if name == "HEAD" {
        &opened.git_dir
    } else {
        &opened.common_dir
    };
    let parts: Vec<&str> = name.split('/').collect();
    let loose_path = base_dir.join(name);
    match std::fs::symlink_metadata(&loose_path) {
        Ok(meta) if !meta.is_dir() => {
            let exact = verify_exact_path_components(base_dir, &parts)
                .map_err(|e| RefTxError::Other(format!("verify ref casing {name}: {e}")))?;
            if !exact {
                return Ok(ExactRefState::CaseMismatch);
            }
            let full_name = FullName::try_from(name)
                .map_err(|e| RefTxError::Other(format!("invalid reference name {name:?}: {e}")))?;
            let loose = opened
                .repo
                .refs
                .try_find_loose(full_name.as_ref())
                .map_err(|e| RefTxError::Other(format!("read locked ref {name}: {e}")))?;
            let Some(parsed) = loose else {
                return Ok(ExactRefState::Absent);
            };
            return Ok(match parsed.target {
                Target::Object(id) => ExactRefState::Object(id),
                Target::Symbolic(sym) => {
                    ExactRefState::Symbolic(sym.as_bstr().to_str_lossy().into_owned())
                }
            });
        }
        Ok(_) => {
            // Directory exists at `loose_path` (D/F conflict); ref does not exist loosely.
        }
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) => {}
        Err(e) => {
            return Err(RefTxError::Other(format!("inspect locked ref {name}: {e}")));
        }
    }

    if name == "HEAD" {
        return Ok(ExactRefState::Absent);
    }

    let packed = opened
        .repo
        .refs
        .open_packed_buffer()
        .map_err(|e| RefTxError::Other(format!("read packed-refs for {name}: {e}")))?;
    if let Some(packed) = packed {
        if let Some(pref) = packed
            .try_find(name)
            .map_err(|e| RefTxError::Other(format!("lookup packed ref {name}: {e}")))?
        {
            return Ok(ExactRefState::Object(pref.object()));
        }
    }
    Ok(ExactRefState::Absent)
}

impl<'a> RefTransaction<'a> {
    /// Lock all `expected` refs in sorted order and verify their exact direct
    /// targets (rejecting symbolic refs and APFS case-folded mismatches).
    /// `next = None` deletes `target_ref`.
    pub fn prepare(
        opened: &'a OpenedRepository,
        target_ref: Option<&str>,
        next: Option<gix::ObjectId>,
        expected: &BTreeMap<String, Option<gix::ObjectId>>,
        committer: Option<ActorSignature>,
        message: &str,
    ) -> Result<Self, RefTxError> {
        // 1. Validate all inputs BEFORE acquiring locks or touching the filesystem.
        if let Some(t) = target_ref {
            if !expected.contains_key(t) {
                return Err(RefTxError::Other(
                    "publication target requires an explicit expected value".to_string(),
                ));
            }
            if next.is_none() {
                if t == "HEAD" {
                    return Err(RefTxError::Other("cannot delete HEAD".to_string()));
                }
                if expected[t].is_none() {
                    return Err(RefTxError::Other(
                        "cannot delete an absent reference".to_string(),
                    ));
                }
            }
        }
        for name in expected.keys() {
            if name != "HEAD" && !name.starts_with("refs/heads/") {
                return Err(RefTxError::Other(format!(
                    "publication requires a fully qualified branch reference: {name:?}"
                )));
            }
            FullName::try_from(name.as_str())
                .map_err(|e| RefTxError::Other(format!("invalid reference name {name:?}: {e}")))?;
        }

        if let (Some(_), Some(next_id)) = (target_ref, next) {
            opened
                .repo
                .find_commit(next_id)
                .map_err(|e| RefTxError::Other(format!("lookup publication commit: {e}")))?;
        }
        if let Some(ref who) = committer {
            who.validate().map_err(RefTxError::Other)?;
        }

        // Build target RefEdit unless this is a guard-only transaction or a no-op
        // update (`expected[target] == next`, where gix-ref would drop the lock).
        let mut target_edit = if let Some(t_name) = target_ref {
            let exp_opt = expected[t_name];
            if next.is_some() && next == exp_opt {
                None
            } else {
                let full_name = FullName::try_from(t_name).unwrap();
                let exp_val = match exp_opt {
                    None => PreviousValue::MustNotExist,
                    Some(id) => PreviousValue::MustExistAndMatch(Target::Object(id)),
                };
                let change = match next {
                    None => Change::Delete {
                        expected: exp_val,
                        log: RefLog::AndReference,
                    },
                    Some(next_id) => Change::Update {
                        log: LogChange {
                            mode: RefLog::AndReference,
                            force_create_reflog: false,
                            message: BString::from(message),
                        },
                        expected: exp_val,
                        new: Target::Object(next_id),
                    },
                };
                Some(RefEdit {
                    change,
                    name: full_name,
                    deref: false,
                })
            }
        } else {
            None
        };

        // 2. Acquire locks in sorted order over `expected.keys()`.
        //    For `target_ref`, prepare `gix-ref`'s transaction directly so its
        //    lock stays held continuously until `commit()` or drop.
        //    For guard refs, `gix::lock::Marker` creates parent directories only
        //    on demand and removes empty created parent directories on drop.
        let mut guard_locks = Vec::new();
        let mut prepared = None;
        for name in expected.keys() {
            if target_ref == Some(name.as_str()) {
                if let Some(edit) = target_edit.take() {
                    let tx = opened
                        .repo
                        .refs
                        .transaction()
                        .packed_refs(PackedRefs::DeletionsOnly)
                        .prepare(
                            [edit],
                            gix::lock::acquire::Fail::Immediately,
                            gix::lock::acquire::Fail::AfterDurationWithBackoff(
                                std::time::Duration::from_secs(5),
                            ),
                        )
                        .map_err(|e| map_prepare_error(name, expected[name], e))?;
                    prepared = Some(tx);
                    continue;
                }
            }
            let (ref_path, lock_boundary) = if name == "HEAD" {
                (opened.git_dir.join("HEAD"), opened.git_dir.clone())
            } else {
                let heads_dir = opened.common_dir.join("refs").join("heads");
                let boundary = if heads_dir.is_dir() {
                    heads_dir
                } else {
                    opened.common_dir.join("refs")
                };
                (opened.common_dir.join(name), boundary)
            };
            let marker = gix::lock::Marker::acquire_to_hold_resource(
                &ref_path,
                gix::lock::acquire::Fail::Immediately,
                Some(lock_boundary),
                Default::default(),
            )
            .map_err(|e| RefTxError::Other(format!("lock {name}: {e}")))?;
            guard_locks.push(marker);
        }

        // 3. Re-read fresh refs under lock with exact-case verification on APFS!
        //    Also catches `gix-ref`'s `MustNotExist` no-op when `existing == new`.
        for (name, exp) in expected {
            let state = read_locked_ref_exact(opened, name)?;
            match (state, exp) {
                (ExactRefState::Absent, None) => {}
                (ExactRefState::Object(got), Some(exp_id)) if got == *exp_id => {}
                (ExactRefState::Object(got), _) => {
                    return Err(RefTxError::Changed {
                        name: name.clone(),
                        expected: *exp,
                        actual: got.to_string(),
                    });
                }
                (ExactRefState::Symbolic(sym), _) => {
                    return Err(RefTxError::Changed {
                        name: name.clone(),
                        expected: *exp,
                        actual: format!("symbolic ({sym})"),
                    });
                }
                (ExactRefState::Absent, Some(_)) => {
                    return Err(RefTxError::Changed {
                        name: name.clone(),
                        expected: *exp,
                        actual: "absent".to_string(),
                    });
                }
                (ExactRefState::CaseMismatch, _) => {
                    return Err(RefTxError::Changed {
                        name: name.clone(),
                        expected: *exp,
                        actual: "casing mismatch".to_string(),
                    });
                }
            }

            // When creating/updating `target_ref`, verify parent directory casing
            // on disk so APFS cannot place a new ref under a differently-cased dir.
            if target_ref == Some(name.as_str()) && next.is_some() {
                let base_dir = if name == "HEAD" {
                    &opened.git_dir
                } else {
                    &opened.common_dir
                };
                let parts: Vec<&str> = name.split('/').collect();
                if parts.len() > 1 {
                    let exact_parent =
                        verify_exact_path_components(base_dir, &parts[..parts.len() - 1]).map_err(
                            |e| RefTxError::Other(format!("verify ref dir casing {name}: {e}")),
                        )?;
                    if !exact_parent {
                        return Err(RefTxError::Changed {
                            name: name.clone(),
                            expected: *exp,
                            actual: "casing mismatch".to_string(),
                        });
                    }
                }
            }
        }

        Ok(Self {
            _guard_locks: guard_locks,
            prepared,
            has_target: target_ref.is_some(),
            committer,
            closed: false,
        })
    }

    pub fn lock_refs(
        opened: &'a OpenedRepository,
        expected: &BTreeMap<String, Option<gix::ObjectId>>,
    ) -> Result<Self, RefTxError> {
        Self::prepare(opened, None, None, expected, None, "")
    }

    pub fn commit(mut self) -> Result<(), RefTxError> {
        if self.closed {
            return Err(RefTxError::Closed);
        }
        self.closed = true;
        if !self.has_target {
            return Err(RefTxError::Other(
                "reference guard has no update to publish".to_string(),
            ));
        }
        let Some(prepared) = self.prepared.take() else {
            // No-op target update (`expected[target] == next`); guard lock held until return.
            return Ok(());
        };
        let actor_owned = self.committer.take().map(|c| gix::actor::Signature {
            name: c.name.into(),
            email: c.email.into(),
            time: gix::date::Time::new(c.unix_seconds, c.offset_minutes * 60),
        });
        let mut time_buf = gix::date::parse::TimeBuf::default();
        let actor_ref = actor_owned.as_ref().map(|s| s.to_ref(&mut time_buf));
        prepared
            .commit(actor_ref)
            .map_err(|e| RefTxError::Publication(e.to_string()))?;
        Ok(())
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.prepared.take();
        self._guard_locks.clear();
    }
}

// ---------------------------------------------------------------------------
// 4. Actor Signature Resolution & Branch Context (replaces `signatures.go`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSignatures {
    pub author: ActorSignature,
    pub committer: ActorSignature,
}

#[derive(Debug, Clone, Default)]
pub struct SignatureEnv {
    pub author_name: Option<String>,
    pub author_email: Option<String>,
    pub author_date: Option<String>,
    pub committer_name: Option<String>,
    pub committer_email: Option<String>,
    pub committer_date: Option<String>,
    pub fallback_unix_secs: i64,
}

/// Compute the local timezone offset in minutes at `unix_secs` using
/// `libc::localtime_r` (`tm_gmtoff`), falling back to UTC (0) on failure.
pub fn local_offset_minutes(unix_secs: i64) -> i32 {
    crate::sys::local_offset_minutes(unix_secs)
}

pub fn resolve_signatures_from_records(
    records: &[ConfigRecord],
    sig_env: &SignatureEnv,
) -> Result<ResolvedSignatures, String> {
    let mut user_name: Option<String> = None;
    let mut user_email: Option<String> = None;
    let mut author_name_cfg: Option<String> = None;
    let mut author_email_cfg: Option<String> = None;
    let mut committer_name_cfg: Option<String> = None;
    let mut committer_email_cfg: Option<String> = None;

    for rec in records {
        match rec.key.as_str() {
            "user.name" => user_name = rec.value.clone(),
            "user.email" => user_email = rec.value.clone(),
            "author.name" => author_name_cfg = rec.value.clone(),
            "author.email" => author_email_cfg = rec.value.clone(),
            "committer.name" => committer_name_cfg = rec.value.clone(),
            "committer.email" => committer_email_cfg = rec.value.clone(),
            _ => {}
        }
    }

    let parse_time = |raw: Option<&str>| -> Result<(i64, i32), String> {
        match raw {
            Some(s) if !s.trim().is_empty() => {
                let parsed = gix::date::parse(s, None)
                    .map_err(|e| format!("invalid Git date {s:?}: {e}"))?;
                Ok((parsed.seconds, parsed.offset / 60))
            }
            _ => Ok((
                sig_env.fallback_unix_secs,
                local_offset_minutes(sig_env.fallback_unix_secs),
            )),
        }
    };

    let (a_sec, a_off) = parse_time(sig_env.author_date.as_deref())?;
    let (c_sec, c_off) = parse_time(sig_env.committer_date.as_deref())?;

    let a_name = sig_env
        .author_name
        .clone()
        .or(author_name_cfg)
        .or_else(|| user_name.clone())
        .ok_or_else(|| {
            "configure user.name and user.email before task metadata commits".to_string()
        })?;
    let a_email = sig_env
        .author_email
        .clone()
        .or(author_email_cfg)
        .or_else(|| user_email.clone())
        .ok_or_else(|| {
            "configure user.name and user.email before task metadata commits".to_string()
        })?;

    let c_name = sig_env
        .committer_name
        .clone()
        .or(committer_name_cfg)
        .or(user_name)
        .ok_or_else(|| {
            "configure user.name and user.email before task metadata commits".to_string()
        })?;
    let c_email = sig_env
        .committer_email
        .clone()
        .or(committer_email_cfg)
        .or(user_email)
        .ok_or_else(|| {
            "configure user.name and user.email before task metadata commits".to_string()
        })?;

    let author = ActorSignature {
        name: a_name,
        email: a_email,
        unix_seconds: a_sec,
        offset_minutes: a_off,
    };
    let committer = ActorSignature {
        name: c_name,
        email: c_email,
        unix_seconds: c_sec,
        offset_minutes: c_off,
    };
    author.validate()?;
    committer.validate()?;
    Ok(ResolvedSignatures { author, committer })
}

/// Evaluate shared configuration in an unchecked-out branch's context
/// (`gitdir` = `common_dir`, `onbranch` = `branch`, no private worktree config).
pub fn evaluate_branch_config(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    branch: &str,
) -> Result<Vec<ConfigRecord>, String> {
    if !branch.starts_with("refs/heads/") || branch == "refs/heads/" {
        return Err("branch configuration requires a fully qualified branch reference".to_string());
    }
    let ctx = IncludeContext {
        git_dir: Some(&opened.common_dir),
        raw_git_dir: Some(&opened.common_dir),
        branch: Some(branch),
        home: env.home.as_deref(),
        protected_only: false,
    };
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

pub fn branch_signatures(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    branch: &str,
    sig_env: &SignatureEnv,
) -> Result<ResolvedSignatures, String> {
    let records = evaluate_branch_config(opened, env, branch)?;
    resolve_signatures_from_records(&records, sig_env)
}

// ---------------------------------------------------------------------------
// 5. Commit Buffer & Signed Commits (replaces `commit_signing.go`)
// ---------------------------------------------------------------------------

/// Build exact unsigned commit bytes without writing an object or ref.
pub fn commit_buffer(
    opened: &OpenedRepository,
    tree_id: gix::ObjectId,
    parents: &[gix::ObjectId],
    author: &ActorSignature,
    committer: &ActorSignature,
    message: &str,
) -> Result<Vec<u8>, String> {
    author.validate()?;
    committer.validate()?;
    opened
        .repo
        .find_tree(tree_id)
        .map_err(|e| format!("lookup commit tree: {e}"))?;
    for &p in parents {
        opened
            .repo
            .find_commit(p)
            .map_err(|e| format!("lookup commit parent: {e}"))?;
    }
    let commit = Commit {
        tree: tree_id,
        parents: parents.iter().copied().collect(),
        author: gix::actor::Signature {
            name: author.name.clone().into(),
            email: author.email.clone().into(),
            time: gix::date::Time::new(author.unix_seconds, author.offset_minutes * 60),
        },
        committer: gix::actor::Signature {
            name: committer.name.clone().into(),
            email: committer.email.clone().into(),
            time: gix::date::Time::new(committer.unix_seconds, committer.offset_minutes * 60),
        },
        encoding: None,
        message: BString::from(message),
        extra_headers: Vec::new(),
    };
    let mut buf = Vec::new();
    commit
        .write_to(&mut buf)
        .map_err(|e| format!("serialize commit buffer: {e}"))?;
    Ok(buf)
}

struct RawCommitHeader<'a> {
    name: &'a [u8],
    start: usize,
    end: usize,
}

/// Parse raw commit headers up to the blank-line body separator without
/// normalizing timestamps (`-0000`), header ordering, or extra headers.
/// Returns `(headers, header_end)` where `raw[header_end] == b'\n'` is the
/// blank-line separator immediately preceding the commit message body.
fn parse_raw_commit_headers(raw: &[u8]) -> Result<(Vec<RawCommitHeader<'_>>, usize), String> {
    let mut headers = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        if raw[pos] == b'\n' {
            if headers.is_empty() {
                return Err("malformed commit: missing headers".to_string());
            }
            return Ok((headers, pos));
        }
        if raw[pos] == b' ' {
            return Err("malformed commit: unexpected continuation line".to_string());
        }
        let start = pos;
        let line_len = raw[pos..]
            .find_byte(b'\n')
            .ok_or_else(|| "malformed commit: unterminated header line".to_string())?;
        let first_line = &raw[pos..pos + line_len];
        let space = first_line
            .find_byte(b' ')
            .filter(|&i| i > 0)
            .ok_or_else(|| "malformed commit: invalid header line".to_string())?;
        let name = &first_line[..space];
        pos += line_len + 1;
        while pos < raw.len() && raw[pos] == b' ' {
            let cont_len = raw[pos..]
                .find_byte(b'\n')
                .ok_or_else(|| "malformed commit: unterminated continuation line".to_string())?;
            pos += cont_len + 1;
        }
        headers.push(RawCommitHeader {
            name,
            start,
            end: pos,
        });
    }
    Err("malformed commit: missing header/body separator".to_string())
}

fn format_gpgsig_header(field_name: &[u8], signature: &[u8], out: &mut Vec<u8>) {
    let mut lines = signature.as_bstr().lines_with_terminator();
    out.extend_from_slice(field_name);
    out.push(b' ');
    if let Some(first) = lines.next() {
        out.extend_from_slice(first);
    }
    for line in lines {
        out.push(b' ');
        out.extend_from_slice(line);
    }
    if !signature.ends_with(b"\n") {
        out.push(b'\n');
    }
}

fn unfold_gpgsig_header(field_name: &[u8], header_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let value = header_bytes
        .strip_prefix(field_name)
        .and_then(|rest| rest.strip_prefix(b" "))
        .ok_or_else(|| "malformed gpgsig header".to_string())?;
    let mut lines = value.as_bstr().lines_with_terminator();
    let first = lines
        .next()
        .ok_or_else(|| "empty gpgsig header".to_string())?;
    let mut rest = lines.peekable();
    let out = if rest.peek().is_none() {
        first.strip_suffix(b"\n").unwrap_or(first).to_vec()
    } else {
        let mut out = Vec::with_capacity(value.len());
        out.extend_from_slice(first);
        for line in rest {
            let stripped = line
                .strip_prefix(b" ")
                .ok_or_else(|| "malformed gpgsig continuation line".to_string())?;
            out.extend_from_slice(stripped);
        }
        out
    };
    if out.is_empty() {
        return Err("empty gpgsig header".to_string());
    }
    Ok(out)
}

/// Write precisely the supplied unsigned commit payload with the repository's
/// signature header (`gpgsig` for SHA-1, `gpgsig-sha256` for SHA-256) spliced
/// directly onto the raw commit bytes before the blank-line body separator.
pub fn write_signed_commit(
    opened: &OpenedRepository,
    payload: &[u8],
    signature: &[u8],
) -> Result<gix::ObjectId, String> {
    if signature.is_empty() {
        return Err("empty commit signature".to_string());
    }
    if signature.contains(&0) {
        return Err("commit signature contains NUL byte".to_string());
    }
    let (headers, header_end) =
        parse_raw_commit_headers(payload).map_err(|e| format!("parse commit payload: {e}"))?;
    let has_tree = headers.iter().any(|h| h.name == b"tree");
    let has_author = headers.iter().any(|h| h.name == b"author");
    let has_committer = headers.iter().any(|h| h.name == b"committer");
    if !has_tree || !has_author || !has_committer {
        return Err(
            "parse commit payload: missing required tree/author/committer headers".to_string(),
        );
    }
    if headers
        .iter()
        .any(|h| h.name == b"gpgsig" || h.name == b"gpgsig-sha256")
    {
        return Err("commit payload already contains a gpgsig header".to_string());
    }

    let sig_field = gix::objs::commit::signature_field_name(opened.repo.object_hash());
    let mut signed = Vec::with_capacity(payload.len() + signature.len() + sig_field.len() + 32);
    signed.extend_from_slice(&payload[..header_end]);
    format_gpgsig_header(sig_field.as_bytes(), signature, &mut signed);
    signed.extend_from_slice(&payload[header_end..]);

    ObjWrite::write_buf(&opened.repo, gix::objs::Kind::Commit, &signed)
        .map_err(|e| format!("write signed commit: {e}"))
}

/// Extract the single signature header (`gpgsig` for SHA-1, `gpgsig-sha256` for
/// SHA-256) and exact signed payload bytes directly from the raw commit bytes
/// without re-serializing headers or timestamps.
pub fn extract_commit_signature(
    opened: &OpenedRepository,
    commit_id: gix::ObjectId,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let obj = opened
        .repo
        .find_object(commit_id)
        .map_err(|e| format!("read commit {commit_id}: {e}"))?;
    if obj.kind != gix::objs::Kind::Commit {
        return Err(format!("object {commit_id} is not a commit"));
    }
    let raw = &obj.data;
    let (headers, _header_end) =
        parse_raw_commit_headers(raw).map_err(|e| format!("parse commit {commit_id}: {e}"))?;
    let sig_field = gix::objs::commit::signature_field_name(opened.repo.object_hash());
    let mut gpgsig_headers = headers.iter().filter(|h| h.name == sig_field.as_bytes());
    let Some(sig_hdr) = gpgsig_headers.next() else {
        return Err("commit is not signed".to_string());
    };
    if gpgsig_headers.next().is_some() {
        return Err(format!("commit contains multiple {sig_field} headers"));
    }

    let sig = unfold_gpgsig_header(sig_field.as_bytes(), &raw[sig_hdr.start..sig_hdr.end])?;
    let mut payload = Vec::with_capacity(raw.len() - (sig_hdr.end - sig_hdr.start));
    payload.extend_from_slice(&raw[..sig_hdr.start]);
    payload.extend_from_slice(&raw[sig_hdr.end..]);
    Ok((sig, payload))
}

// ---------------------------------------------------------------------------
// 6. Cleanup Merge Simulation (replaces `merge_integration.go`)
// ---------------------------------------------------------------------------

fn check_cleanup_merge_config(
    records: &[ConfigRecord],
    destination_ref: &str,
) -> Result<(), String> {
    let branch_opts = format!(
        "branch.{}.mergeoptions",
        destination_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(destination_ref)
    );
    for rec in records {
        match rec.key.as_str() {
            "merge.autostash"
            | "merge.branchdesc"
            | "merge.conflictstyle"
            | "merge.defaulttoupstream"
            | "merge.ff"
            | "merge.guitool"
            | "merge.log"
            | "merge.stat"
            | "merge.summary"
            | "merge.suppressdest"
            | "merge.tool"
            | "merge.verbosity"
            | "merge.verifysignatures" => continue,
            key if key == branch_opts || key.starts_with("merge.") => {
                return Err(format!("unsupported cleanup merge policy: {key}"));
            }
            _ => {}
        }
    }
    Ok(())
}

const MAX_CLEANUP_MERGE_ATTR_TREE_DEPTH: usize = 2048;

fn read_tree_entries(
    repo: &gix::Repository,
    tree_id: gix::ObjectId,
) -> Result<Vec<gix::objs::tree::Entry>, String> {
    let tree = repo
        .find_tree(tree_id)
        .map_err(|e| format!("read cleanup attribute tree {tree_id}: {e}"))?;
    let mut entries = Vec::new();
    for entry in tree.iter() {
        let entry = entry.map_err(|e| format!("decode cleanup attribute tree {tree_id}: {e}"))?;
        entries.push(gix::objs::tree::Entry {
            mode: entry.mode(),
            filename: entry.filename().to_owned(),
            oid: entry.oid().to_owned(),
        });
    }
    Ok(entries)
}

fn cmp_tree_entry(a: &gix::objs::tree::Entry, b: &gix::objs::tree::Entry) -> std::cmp::Ordering {
    let na = a.filename.as_slice();
    let nb = b.filename.as_slice();
    let min_len = na.len().min(nb.len());
    match na[..min_len].cmp(&nb[..min_len]) {
        std::cmp::Ordering::Equal => {
            let ca = if na.len() > min_len {
                na[min_len]
            } else if a.mode.is_tree() {
                b'/'
            } else {
                0
            };
            let cb = if nb.len() > min_len {
                nb[min_len]
            } else if b.mode.is_tree() {
                b'/'
            } else {
                0
            };
            ca.cmp(&cb)
        }
        other => other,
    }
}

fn same_tree_entry(a: Option<&gix::objs::tree::Entry>, b: Option<&gix::objs::tree::Entry>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.mode == b.mode && a.oid == b.oid,
        _ => false,
    }
}

struct MergeAttrFrame {
    base: Vec<gix::objs::tree::Entry>,
    ours: Vec<gix::objs::tree::Entry>,
    theirs: Vec<gix::objs::tree::Entry>,
    bi: usize,
    oi: usize,
    ti: usize,
    prefix: BString,
}

/// Collect all non-tree paths changed from `base` in `ours` or `theirs`
/// (matching Go `task_walk_changed_merge_attrs` in `internal/git/merge_integration.go`).
fn walk_changed_tree_paths(
    repo: &gix::Repository,
    base: gix::ObjectId,
    ours: gix::ObjectId,
    theirs: gix::ObjectId,
    max_depth: usize,
) -> Result<Vec<BString>, String> {
    if base == ours && base == theirs {
        return Ok(Vec::new());
    }

    let mut stack = vec![MergeAttrFrame {
        base: read_tree_entries(repo, base)?,
        ours: read_tree_entries(repo, ours)?,
        theirs: read_tree_entries(repo, theirs)?,
        bi: 0,
        oi: 0,
        ti: 0,
        prefix: BString::default(),
    }];
    let mut changed = Vec::new();

    while !stack.is_empty() {
        let depth = stack.len();
        let frame = stack.last_mut().unwrap();
        if frame.oi >= frame.ours.len() && frame.ti >= frame.theirs.len() {
            stack.pop();
            continue;
        }

        let be = frame.base.get(frame.bi);
        let oe = frame.ours.get(frame.oi);
        let te = frame.theirs.get(frame.ti);

        let mut min = be;
        if let Some(o) = oe {
            if min.is_none_or(|m| cmp_tree_entry(o, m) == std::cmp::Ordering::Less) {
                min = Some(o);
            }
        }
        if let Some(t) = te {
            if min.is_none_or(|m| cmp_tree_entry(t, m) == std::cmp::Ordering::Less) {
                min = Some(t);
            }
        }
        let Some(min_entry) = min else {
            stack.pop();
            continue;
        };
        let min_mode = min_entry.mode;
        let min_name = min_entry.filename.clone();

        let b = if be.is_some_and(|e| cmp_tree_entry(e, min_entry) == std::cmp::Ordering::Equal) {
            let e = &frame.base[frame.bi];
            frame.bi += 1;
            Some(e)
        } else {
            None
        };
        let o = if oe.is_some_and(|e| cmp_tree_entry(e, min_entry) == std::cmp::Ordering::Equal) {
            let e = &frame.ours[frame.oi];
            frame.oi += 1;
            Some(e)
        } else {
            None
        };
        let t = if te.is_some_and(|e| cmp_tree_entry(e, min_entry) == std::cmp::Ordering::Equal) {
            let e = &frame.theirs[frame.ti];
            frame.ti += 1;
            Some(e)
        } else {
            None
        };

        if o.is_none() && t.is_none() {
            continue;
        }
        if same_tree_entry(b, o) && same_tree_entry(b, t) {
            continue;
        }

        let mut full_path = frame.prefix.clone();
        full_path.extend_from_slice(min_name.as_slice());

        if min_mode.is_tree() {
            let b_oid = b.map(|e| e.oid);
            let o_oid = o.map(|e| e.oid);
            let t_oid = t.map(|e| e.oid);
            if depth > max_depth {
                return Err(format!(
                    "cleanup merge tree exceeds maximum depth ({max_depth})"
                ));
            }
            if b_oid.is_some() && b_oid == o_oid && b_oid == t_oid {
                continue;
            }
            full_path.push(b'/');
            let b_entries = match b_oid {
                Some(id) => read_tree_entries(repo, id)?,
                None => Vec::new(),
            };
            let o_entries = match o_oid {
                Some(id) => read_tree_entries(repo, id)?,
                None => Vec::new(),
            };
            let t_entries = match t_oid {
                Some(id) => read_tree_entries(repo, id)?,
                None => Vec::new(),
            };
            stack.push(MergeAttrFrame {
                base: b_entries,
                ours: o_entries,
                theirs: t_entries,
                bi: 0,
                oi: 0,
                ti: 0,
                prefix: full_path,
            });
        } else {
            changed.push(full_path);
        }
    }

    Ok(changed)
}

fn check_stack_cleanup_merge_attrs(
    repo: &gix::Repository,
    attr_stack: &mut gix::worktree::Stack,
    changed_paths: &[BString],
) -> Result<(), String> {
    let mut attr_out = attr_stack.selected_attribute_matches(["merge"]);
    for path in changed_paths {
        let plat = attr_stack
            .at_entry(
                path.as_bstr(),
                Some(gix::index::entry::Mode::FILE),
                &repo.objects,
            )
            .map_err(|e| {
                format!(
                    "verify cleanup merge attributes for '{}': {e}",
                    path.to_str_lossy()
                )
            })?;
        plat.matching_attributes(&mut attr_out);
        if let Some(m) = attr_out.iter_selected().next() {
            if matches!(m.assignment.state, gix::attrs::StateRef::Value(_)) {
                return Err(format!(
                    "unsupported cleanup merge attribute at '{}'",
                    path.to_str_lossy()
                ));
            }
        }
    }
    Ok(())
}

fn check_cleanup_merge_attrs(
    opened_repo: &gix::Repository,
    mem_repo: &gix::Repository,
    base_tree: gix::ObjectId,
    dst_tree: gix::ObjectId,
    src_tree: gix::ObjectId,
    dst_attr_index: &gix::index::State,
    checked_out: bool,
) -> Result<(), String> {
    let changed_paths = walk_changed_tree_paths(
        mem_repo,
        base_tree,
        dst_tree,
        src_tree,
        MAX_CLEANUP_MERGE_ATTR_TREE_DEPTH,
    )?;
    if changed_paths.is_empty() {
        return Ok(());
    }

    if checked_out {
        let wt_index = opened_repo
            .open_index()
            .map_err(|e| format!("open destination index for cleanup merge attributes: {e}"))?;
        let mut wt_stack = opened_repo
            .attributes_only(&wt_index, AttrSource::WorktreeThenIdMapping)
            .map_err(|e| format!("load destination worktree merge attributes: {e}"))?
            .detach();
        check_stack_cleanup_merge_attrs(opened_repo, &mut wt_stack, &changed_paths)?;
    }

    // Always verify committed destination attributes in isolation from any
    // working checkout using the disposable destination tree index.
    let mut committed_stack = mem_repo
        .attributes_only(dst_attr_index, AttrSource::IdMapping)
        .map_err(|e| format!("load cleanup merge attributes: {e}"))?
        .detach();
    check_stack_cleanup_merge_attrs(mem_repo, &mut committed_stack, &changed_paths)
}

fn build_gix_config_from_records(
    records: &[ConfigRecord],
    env: &DiscoveryEnv,
) -> Result<gix::config::File, String> {
    let mut cfg = gix::config::File::new(gix::config::file::Metadata::from(
        gix::config::Source::Local,
    ));
    for rec in records {
        let Some((sec_name, rest)) = rec.key.split_once('.') else {
            continue;
        };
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
            .map_err(|e| format!("build branch config section '{}': {e}", rec.key))?;
        let expanded_value: Option<BString> = if rec.key == "core.attributesfile" {
            match rec.value.as_deref() {
                Some(v) if v == "~" || v.starts_with("~/") => {
                    let expanded = expand_config_path(v, env.home.as_deref())?;
                    Some(BString::from(expanded.as_os_str().as_bytes()))
                }
                Some(v) => Some(BString::from(v.as_bytes())),
                None => None,
            }
        } else {
            rec.value.as_deref().map(|v| BString::from(v.as_bytes()))
        };
        let val_ref: Option<&BStr> = expanded_value.as_deref().map(BStr::new);
        section
            .push(var_name, val_ref)
            .map_err(|e| format!("build branch config entry '{}': {e}", rec.key))?;
    }
    Ok(cfg)
}

/// Simulate a three-way merge between `destination` (ours) and `source` (theirs)
/// completely in memory (`enable_object_memory()`) and return `true` iff the merge
/// succeeds cleanly and produces the EXACT same tree as `destination` without
/// relying on unsupported `merge` attributes.
/// When `checked_out == false`, evaluates branch-context config and uses strictly
/// the destination tree's `.gitattributes` (isolated from any worktree index).
pub fn merge_would_keep_tree(
    opened: &OpenedRepository,
    env: &DiscoveryEnv,
    source: gix::ObjectId,
    destination: gix::ObjectId,
    destination_ref: &str,
    checked_out: bool,
) -> Result<bool, String> {
    if !checked_out
        && (!destination_ref.starts_with("refs/heads/") || destination_ref == "refs/heads/")
    {
        return Err("branch cleanup merge requires a fully qualified branch reference".to_string());
    }
    if opened
        .repo
        .is_shallow()
        .map_err(|e| format!("check shallow history: {e}"))?
    {
        return Err("cannot simulate cleanup merge with shallow history".to_string());
    }

    let records = if checked_out {
        opened.effective_records.clone()
    } else {
        evaluate_branch_config(opened, env, destination_ref)?
    };
    check_cleanup_merge_config(&records, destination_ref)?;

    // Zero-disk-touch in-memory quarantine!
    let mut mem_repo = opened.repo.clone();
    mem_repo.objects.enable_object_memory();
    if !checked_out {
        // Replace the caller-worktree config snapshot strictly with the
        // branch-context `records` so `[includeIf "onbranch:<dest>"]`
        // `core.attributesFile` / merge options take effect and caller
        // `--worktree` settings never leak into unchecked-out targets.
        let branch_cfg = build_gix_config_from_records(&records, env)?;
        let mut snap = mem_repo.config_snapshot_mut();
        *snap = branch_cfg;
        snap.commit()
            .map_err(|e| format!("apply branch cleanup merge configuration: {e}"))?;
    }

    let dst_tree = mem_repo
        .find_commit(destination)
        .map_err(|e| format!("read cleanup destination: {e}"))?
        .tree_id()
        .map_err(|e| format!("read cleanup destination tree: {e}"))?
        .detach();
    let src_tree = mem_repo
        .find_commit(source)
        .map_err(|e| format!("read cleanup source: {e}"))?
        .tree_id()
        .map_err(|e| format!("read cleanup source tree: {e}"))?
        .detach();

    let base_tree = match mem_repo.merge_base(destination, source) {
        Ok(Some(b)) => mem_repo
            .find_commit(b.detach())
            .map_err(|e| format!("read cleanup merge base: {e}"))?
            .tree_id()
            .map_err(|e| format!("read cleanup merge base tree: {e}"))?
            .detach(),
        Ok(None) | Err(_) => return Err("cannot find cleanup merge base".to_string()),
    };

    // Always seed attribute stack from destination tree (IdMapping) for the
    // in-memory 3-way merge, then explicitly verify changed-path merge
    // attributes (both worktree + committed when checked_out, or committed-only
    // when unchecked out).
    let attr_index = mem_repo
        .index_from_tree(&dst_tree)
        .map_err(|e| format!("build cleanup attribute index: {e}"))?;
    let attrs = mem_repo
        .attributes_only(&attr_index, AttrSource::IdMapping)
        .map_err(|e| format!("load cleanup merge attributes: {e}"))?
        .detach();
    let diff_attrs = mem_repo
        .attributes_only(&attr_index, AttrSource::IdMapping)
        .map_err(|e| format!("load cleanup diff attributes: {e}"))?
        .detach();
    let filter_opts = safe_filter_options_from_records(&records)?;
    let filter_pipe = gix::filter::plumbing::Pipeline::new(
        Default::default(),
        mem_repo.object_hash(),
        filter_opts,
    );
    let merge_pipe =
        gix_merge::blob::Pipeline::new(Default::default(), filter_pipe, Default::default());
    let mut blob_merge = gix_merge::blob::Platform::new(
        merge_pipe,
        gix_merge::blob::pipeline::Mode::ToGit,
        attrs,
        Vec::new(),
        Default::default(),
    );
    let mut diff_cache = gix::diff::resource_cache(
        &mem_repo,
        gix::diff::blob::pipeline::Mode::ToGit,
        diff_attrs,
        Default::default(),
    )
    .map_err(|e| format!("init cleanup diff cache: {e}"))?;
    let mut tree_opts: gix_merge::tree::Options = mem_repo
        .tree_merge_options()
        .map_err(|e| format!("read cleanup merge options: {e}"))?
        .into();
    tree_opts.fail_on_conflict = Some(gix_merge::tree::TreatAsUnresolved::git());

    let outcome = gix_merge::tree(
        &base_tree,
        &dst_tree,
        &src_tree,
        Labels {
            ancestor: Some("base".into()),
            current: Some("ours".into()),
            other: Some("theirs".into()),
        },
        &mem_repo,
        |buf| ObjWrite::write_buf(&mem_repo, gix::objs::Kind::Blob, buf),
        &mut Default::default(),
        &mut diff_cache,
        &mut blob_merge,
        gix_merge::tree::Context::default(),
        tree_opts,
    )
    .map_err(|e| format!("simulate cleanup merge: {e}"))?;

    if outcome.has_unresolved_conflicts(gix_merge::tree::TreatAsUnresolved::git()) {
        return Ok(false);
    }
    let mut editor = outcome.tree;
    let merged_tree = editor
        .write(|tree| mem_repo.write_object(tree).map(|id| id.detach()))
        .map_err(|e| format!("write simulated tree: {e}"))?;
    if merged_tree != dst_tree {
        return Ok(false);
    }
    check_cleanup_merge_attrs(
        &opened.repo,
        &mem_repo,
        base_tree,
        dst_tree,
        src_tree,
        &attr_index,
        checked_out,
    )?;
    Ok(true)
}
