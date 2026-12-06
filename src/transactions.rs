use std::collections::BTreeMap;
use std::path::Path;

use gix::bstr::{BString, ByteSlice};
use gix::merge::blob::builtin_driver::text::Labels;
use gix::merge::plumbing as gix_merge;
use gix::objs::{Commit, CommitRef, WriteTo, tree::EntryKind};
use gix::prelude::Write as ObjWrite;
use gix::refs::file::transaction::PackedRefs;
use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
use gix::refs::{FullName, Target};
use gix::worktree::stack::state::attributes::Source as AttrSource;

use crate::discovery::{
    ConfigRecord, ConfigScope, DiscoveryEnv, IncludeContext, OpenedRepository,
    evaluate_records_with_includes, load_system_and_global_records, parse_config_bytes_safe,
    parse_git_config_count, parse_git_config_parameters,
};
use crate::inspect::validate_literal_path;
use crate::safe_fs::{MAX_CONFIG_BYTES, SafeFsError, read_bounded_regular_file};
use crate::worktrees::{ActorSignature, safe_filter_options_from_records};

// ---------------------------------------------------------------------------
// 1. Index format validation (replaces `index_format.go`)
// ---------------------------------------------------------------------------

/// Validate raw Git index bytes: rejects unsupported versions (<2 or >4),
/// split index (`link`), sparse index (`sdir`), malformed entries, and unknown
/// extensions rather than silently dropping unknown state.
pub fn validate_index_format_bytes(data: &[u8]) -> Result<(), String> {
    if data.len() < 32 || &data[..4] != b"DIRC" {
        return Err("invalid Git index header".to_string());
    }
    let version = u32::from_be_bytes(data[4..8].try_into().unwrap());
    if !(2..=4).contains(&version) {
        return Err(format!(
            "unsupported Git index version {version}; preserve the index and convert it explicitly before retrying"
        ));
    }
    let count = u32::from_be_bytes(data[8..12].try_into().unwrap());
    let end = data.len() - 20;
    let mut offset = 12usize;
    let malformed = || "malformed Git index entries or extensions".to_string();

    for _ in 0..count {
        let start = offset;
        if offset + 62 > end {
            return Err(malformed());
        }
        let flags = u16::from_be_bytes(data[offset + 60..offset + 62].try_into().unwrap());
        offset += 62;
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

pub fn validate_index_format_file(path: &Path) -> Result<(), String> {
    match read_bounded_regular_file(path, true, 64 << 20) {
        Ok((bytes, _)) => validate_index_format_bytes(&bytes),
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
/// Unlike libgit2 (which needed one `git_transaction` per ref to prevent early
/// lock release), `gix-lock` + `gix-ref` lets us hold explicit sorted locks on
/// guard refs and publish the single target ref atomically!
pub struct RefTransaction {
    repo: Option<gix::Repository>,
    /// Lock handles held on non-target verification refs until commit/drop.
    _guard_locks: Vec<gix::lock::Marker>,
    /// Lock handle held on the target ref (released/committed atomically).
    target_lock: Option<gix::lock::Marker>,
    target_edit: Option<RefEdit>,
    committer: Option<ActorSignature>,
}

impl RefTransaction {
    /// Lock all `expected` refs in sorted order and verify their exact direct
    /// targets (rejecting symbolic refs). `next = None` deletes `target_ref`.
    pub fn prepare(
        opened: &OpenedRepository,
        target_ref: Option<&str>,
        next: Option<gix::ObjectId>,
        expected: &BTreeMap<String, Option<gix::ObjectId>>,
        committer: Option<ActorSignature>,
        message: &str,
    ) -> Result<Self, RefTxError> {
        if let Some(t) = target_ref {
            if !expected.contains_key(t) {
                return Err(RefTxError::Other(
                    "publication target requires an explicit expected value".to_string(),
                ));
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

        // Validate target commit existence BEFORE acquiring locks.
        if let (Some(_), Some(next_id)) = (target_ref, next) {
            opened
                .repo
                .find_commit(next_id)
                .map_err(|e| RefTxError::Other(format!("lookup publication commit: {e}")))?;
        }
        if let Some(ref who) = committer {
            who.validate().map_err(RefTxError::Other)?;
        }

        // Acquire sorted `.lock` markers on every expected ref (non-blocking fail-fast).
        let mut guard_locks = Vec::new();
        let mut target_lock = None;
        for name in expected.keys() {
            let ref_path = if name == "HEAD" {
                opened.git_dir.join("HEAD")
            } else {
                opened.common_dir.join(name)
            };
            if let Some(parent) = ref_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| RefTxError::Other(format!("prepare ref dir: {e}")))?;
            }
            let marker = gix::lock::Marker::acquire_to_hold_resource(
                &ref_path,
                gix::lock::acquire::Fail::Immediately,
                Some(opened.common_dir.clone()),
                Default::default(),
            )
            .map_err(|e| RefTxError::Other(format!("lock {name}: {e}")))?;
            if target_ref == Some(name.as_str()) {
                target_lock = Some(marker);
            } else {
                guard_locks.push(marker);
            }
        }

        // Re-read fresh refs under lock and verify every expected direct target!
        let fresh_repo = opened.repo.clone();
        for (name, exp) in expected {
            let actual = fresh_repo
                .try_find_reference(name.as_str())
                .map_err(|e| RefTxError::Other(format!("read locked ref {name}: {e}")))?;
            match (actual, exp) {
                (None, None) => {}
                (Some(r), Some(exp_id)) => match r.target() {
                    gix::refs::TargetRef::Symbolic(sym) => {
                        return Err(RefTxError::Changed {
                            name: name.clone(),
                            expected: *exp,
                            actual: format!("symbolic ({sym})"),
                        });
                    }
                    gix::refs::TargetRef::Object(got) if got == *exp_id => {}
                    gix::refs::TargetRef::Object(got) => {
                        return Err(RefTxError::Changed {
                            name: name.clone(),
                            expected: *exp,
                            actual: got.to_string(),
                        });
                    }
                },
                (None, Some(_)) => {
                    return Err(RefTxError::Changed {
                        name: name.clone(),
                        expected: *exp,
                        actual: "absent".to_string(),
                    });
                }
                (Some(r), None) => {
                    let desc = match r.target() {
                        gix::refs::TargetRef::Symbolic(s) => format!("symbolic ({s})"),
                        gix::refs::TargetRef::Object(id) => id.to_string(),
                    };
                    return Err(RefTxError::Changed {
                        name: name.clone(),
                        expected: None,
                        actual: desc,
                    });
                }
            }
        }

        let target_edit = if let Some(t_name) = target_ref {
            let full_name = FullName::try_from(t_name).unwrap();
            let exp_val = match expected[t_name] {
                None => PreviousValue::MustNotExist,
                Some(id) => PreviousValue::MustExistAndMatch(Target::Object(id)),
            };
            let change = match next {
                None => {
                    if t_name == "HEAD" {
                        return Err(RefTxError::Other("cannot delete HEAD".to_string()));
                    }
                    if expected[t_name].is_none() {
                        return Err(RefTxError::Other(
                            "cannot delete an absent reference".to_string(),
                        ));
                    }
                    Change::Delete {
                        expected: exp_val,
                        log: RefLog::AndReference,
                    }
                }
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
        } else {
            None
        };

        Ok(Self {
            repo: Some(fresh_repo),
            _guard_locks: guard_locks,
            target_lock,
            target_edit,
            committer,
        })
    }

    pub fn lock_refs(
        opened: &OpenedRepository,
        expected: &BTreeMap<String, Option<gix::ObjectId>>,
    ) -> Result<Self, RefTxError> {
        Self::prepare(opened, None, None, expected, None, "")
    }

    pub fn commit(mut self) -> Result<(), RefTxError> {
        let Some(repo) = self.repo.take() else {
            return Err(RefTxError::Closed);
        };
        let Some(edit) = self.target_edit.take() else {
            return Err(RefTxError::Other(
                "reference guard has no update to publish".to_string(),
            ));
        };
        // Release our marker on the target ref immediately before `gix-ref`'s
        // transaction acquires its own write lock (guard locks remain held!).
        drop(self.target_lock.take());

        let prepared = repo
            .refs
            .transaction()
            .packed_refs(PackedRefs::DeletionsAndNonSymbolicUpdates(Box::new(
                repo.clone(),
            )))
            .prepare(
                [edit],
                gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_secs(
                    5,
                )),
                gix::lock::acquire::Fail::AfterDurationWithBackoff(std::time::Duration::from_secs(
                    5,
                )),
            )
            .map_err(|e| RefTxError::Publication(e.to_string()))?;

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
        self.target_lock.take();
        self._guard_locks.clear();
        self.target_edit.take();
        self.repo.take();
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
            _ => Ok((sig_env.fallback_unix_secs, 0)),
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

/// Write precisely the supplied unsigned commit payload with a `gpgsig` header.
pub fn write_signed_commit(
    opened: &OpenedRepository,
    payload: &[u8],
    signature: &[u8],
) -> Result<gix::ObjectId, String> {
    if signature.is_empty() {
        return Err("empty commit signature".to_string());
    }
    let parsed = CommitRef::from_bytes(payload, opened.repo.object_hash())
        .map_err(|e| format!("parse commit payload: {e}"))?;
    let mut owned = Commit::try_from(parsed).map_err(|e| format!("decode commit payload: {e}"))?;
    owned.extra_headers.push((
        BString::from(gix::objs::commit::SIGNATURE_FIELD_NAME),
        BString::from(signature),
    ));
    let id = opened
        .repo
        .write_object(owned)
        .map_err(|e| format!("write signed commit: {e}"))?
        .detach();
    Ok(id)
}

/// Extract the `gpgsig` signature and exact signed payload bytes from a commit.
pub fn extract_commit_signature(
    opened: &OpenedRepository,
    commit_id: gix::ObjectId,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let obj = opened
        .repo
        .find_object(commit_id)
        .map_err(|e| format!("read commit {commit_id}: {e}"))?;
    let parsed = CommitRef::from_bytes(&obj.data, opened.repo.object_hash())
        .map_err(|e| format!("parse commit {commit_id}: {e}"))?;
    let sig = parsed
        .extra_headers()
        .pgp_signature()
        .ok_or_else(|| "commit is not signed".to_string())?
        .as_bytes()
        .to_vec();

    // Reconstruct exact signed payload by stripping `gpgsig` header from raw commit.
    let mut unsigned =
        Commit::try_from(parsed).map_err(|e| format!("decode commit {commit_id}: {e}"))?;
    unsigned
        .extra_headers
        .retain(|(k, _)| k.as_bstr() != gix::objs::commit::SIGNATURE_FIELD_NAME);
    let mut payload = Vec::new();
    unsigned
        .write_to(&mut payload)
        .map_err(|e| format!("reconstruct signed payload: {e}"))?;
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

/// Simulate a three-way merge between `destination` (ours) and `source` (theirs)
/// completely in memory (`enable_object_memory()`) and return `true` iff the merge
/// succeeds cleanly and produces the EXACT same tree as `destination`.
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

    // Always seed attribute stack from destination tree (IdMapping) when unchecked out!
    let attr_index = mem_repo
        .index_from_tree(&dst_tree)
        .map_err(|e| format!("build cleanup attribute index: {e}"))?;
    let attrs = mem_repo
        .attributes_only(&attr_index, AttrSource::IdMapping)
        .map_err(|e| format!("load cleanup merge attributes: {e}"))?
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
    let mut diff_cache = mem_repo
        .diff_resource_cache_for_tree_diff()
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
    Ok(merged_tree == dst_tree)
}
