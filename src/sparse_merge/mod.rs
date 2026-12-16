mod merge;
#[cfg(test)]
mod tests;
mod transition;
mod tree;

use std::path::PathBuf;

use gix::bstr::{BStr, ByteSlice};
use gix::index::entry::Mode;

use crate::discovery::{ConfigRecord, OpenedRepository, parse_git_bool};
use crate::safe_fs::{
    MAX_CONFIG_BYTES, SafeFsError, read_bounded_regular_file, validate_worktree_rel_path,
};
use crate::worktrees::external_filter_error;

pub use merge::merge_clean_into_index;
pub use transition::sparse_checkout_trees;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SparseMergeError {
    Conflict,
    MultipleMergeBases,
    ExternalMergeDriver { path: String, driver: String },
    ExternalFilter { path: String, driver: String },
    StagedConflict(String),
    DirtyWorktree(String),
    Other(String),
}

impl std::fmt::Display for SparseMergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SparseMergeError::Conflict => f.write_str("merge conflicts"),
            SparseMergeError::MultipleMergeBases => {
                f.write_str("cannot merge commits with multiple merge bases (criss-cross history)")
            }
            SparseMergeError::ExternalMergeDriver { path, driver } => write!(
                f,
                "path '{path}' requires external merge driver '{driver}'; tasks does not execute external drivers (no text fallback)"
            ),
            SparseMergeError::ExternalFilter { path, driver } => {
                f.write_str(&external_filter_error(path, driver))
            }
            SparseMergeError::StagedConflict(p) => {
                write!(f, "merge would overwrite staged changes at \"{p}\"")
            }
            SparseMergeError::DirtyWorktree(msg) => f.write_str(msg),
            SparseMergeError::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for SparseMergeError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TreeEntry {
    id: gix::ObjectId,
    mode: Mode,
}

#[derive(Debug, Clone, Copy, Default)]
struct TreeDiffEntry {
    before: Option<TreeEntry>,
    after: Option<TreeEntry>,
}

#[derive(Debug, Clone, Copy)]
struct MergeTreeIds {
    base: gix::ObjectId,
    ours: gix::ObjectId,
    theirs: gix::ObjectId,
}

#[derive(Debug, Clone)]
struct SparsePolicy {
    enabled: bool,
    cone: bool,
    ignore_case: bool,
    patterns: Vec<u8>,
    source_path: PathBuf,
}

fn read_sparse_policy(opened: &OpenedRepository) -> Result<SparsePolicy, SparseMergeError> {
    let enabled = last_bool(&opened.effective_records, "core.sparsecheckout", false)
        .map_err(SparseMergeError::Other)?;
    let ignore_case = last_bool(&opened.effective_records, "core.ignorecase", false)
        .map_err(SparseMergeError::Other)?;
    let cone = last_bool(&opened.effective_records, "core.sparsecheckoutcone", false)
        .map_err(SparseMergeError::Other)?;
    let source_path = opened.git_dir.join("info").join("sparse-checkout");
    if !enabled {
        return Ok(SparsePolicy {
            enabled: false,
            cone,
            ignore_case,
            patterns: Vec::new(),
            source_path,
        });
    }
    // Strictly per-worktree `git_dir/info/sparse-checkout`, O_NOFOLLOW | O_NONBLOCK.
    // Never falls back to `common_dir/info/sparse-checkout`.
    match read_bounded_regular_file(&source_path, true, MAX_CONFIG_BYTES) {
        Ok((patterns, _)) => Ok(SparsePolicy {
            enabled: true,
            cone,
            ignore_case,
            patterns,
            source_path,
        }),
        Err(SafeFsError::NotRegularFile) => Err(SparseMergeError::Other(
            "sparse-checkout patterns must be a regular file".to_string(),
        )),
        Err(e) => Err(SparseMergeError::Other(format!(
            "read sparse-checkout patterns: {e}"
        ))),
    }
}

fn last_bool(records: &[ConfigRecord], key: &str, fallback: bool) -> Result<bool, String> {
    let mut val = fallback;
    for rec in records {
        if rec.key == key {
            val = parse_git_bool(rec.value.as_deref())?;
        }
    }
    Ok(val)
}

fn last_string(records: &[ConfigRecord], key: &str) -> Option<String> {
    let mut out = None;
    for rec in records {
        if rec.key == key {
            out = rec.value.clone();
        }
    }
    out
}

fn index_has_conflicts(index: &gix::index::State) -> bool {
    index
        .entries()
        .iter()
        .any(|e| e.stage() != gix::index::entry::Stage::Unconflicted)
}

fn protect_options_from_records(
    records: &[ConfigRecord],
) -> Result<gix::validate::path::component::Options, SparseMergeError> {
    let protect_windows = cfg!(windows);
    let protect_hfs = last_bool(records, "core.protecthfs", cfg!(target_os = "macos"))
        .map_err(SparseMergeError::Other)?;
    let protect_ntfs =
        last_bool(records, "core.protectntfs", true).map_err(SparseMergeError::Other)?;
    Ok(gix::validate::path::component::Options {
        protect_windows,
        protect_hfs,
        protect_ntfs,
    })
}

fn validate_path_components(
    path: &BStr,
    mode: Option<Mode>,
    protect: gix::validate::path::component::Options,
) -> Result<(), SparseMergeError> {
    let parts = validate_worktree_rel_path(path.as_bytes()).map_err(SparseMergeError::Other)?;
    if let Some(entry_mode) = mode {
        for &seg in &parts {
            gix::validate::path::component(seg.as_bstr(), None, protect).map_err(|err| {
                SparseMergeError::Other(format!("The path \"{path}\" is invalid: {err}"))
            })?;
        }
        if let Some(&leaf) = parts.last() {
            let leaf_mode = (entry_mode == Mode::SYMLINK)
                .then_some(gix::validate::path::component::Mode::Symlink);
            gix::validate::path::component(leaf.as_bstr(), leaf_mode, protect).map_err(|err| {
                SparseMergeError::Other(format!("The path \"{path}\" is invalid: {err}"))
            })?;
        }
    }
    Ok(())
}
