use std::ffi::CString;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gix::bstr::{BStr, BString, ByteSlice};
use gix::objs::FindExt;
use gix::worktree::stack::State;
use gix::worktree::stack::state::attributes::Source as AttrSource;
use gix::worktree::stack::state::ignore::Source as IgnoreSource;

use crate::safe_fs::MAX_CONFIG_BYTES;
use crate::sys;

/// A Git exclude or attribute rule file whose contents were already validated
/// and read via a bounded, regular-file preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedRuleFile {
    pub(crate) path: PathBuf,
    pub(crate) bytes: Vec<u8>,
}

/// Snapshot of validated global and repository-local exclude/attribute rules
/// captured during preflight so downstream `gix` stacks consume the verified
/// bytes directly without a second pathname open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ValidatedInfoRules {
    pub(crate) excludes_file: Option<ValidatedRuleFile>,
    pub(crate) system_attributes_file: Option<ValidatedRuleFile>,
    pub(crate) attributes_file: Option<ValidatedRuleFile>,
    pub(crate) info_exclude: Option<ValidatedRuleFile>,
    pub(crate) info_attributes: Option<ValidatedRuleFile>,
}

pub(crate) type BlobOverlay = Option<(gix::ObjectId, Arc<[u8]>)>;

/// In-memory blob overlay on top of a `gix` object finder.
///
/// Serves a single synthesized `.gitattributes` blob (combining root
/// `.gitattributes` with preflighted `info/attributes` bytes) without writing
/// to disk or mutating the shared object database.
#[derive(Clone)]
pub(crate) struct OverlayObjects<F> {
    inner: F,
    overlay: BlobOverlay,
}

impl<F> OverlayObjects<F> {
    pub(crate) fn new(inner: F, overlay: BlobOverlay) -> Self {
        Self { inner, overlay }
    }
}

impl<F: gix::objs::Find> gix::objs::Find for OverlayObjects<F> {
    fn try_find<'a>(
        &self,
        id: &gix::hash::oid,
        buffer: &'a mut Vec<u8>,
    ) -> gix::error::Result<Option<gix::objs::Data<'a>>> {
        if let Some((oid, data)) = &self.overlay
            && id == oid.as_ref()
        {
            buffer.clear();
            buffer.extend_from_slice(data);
            return Ok(Some(gix::objs::Data {
                kind: gix::objs::Kind::Blob,
                object_hash: id.kind(),
                data: buffer.as_slice(),
            }));
        }
        self.inner.try_find(id, buffer)
    }
}

impl<F: gix::objs::FindHeader> gix::objs::FindHeader for OverlayObjects<F> {
    fn try_header(&self, id: &gix::hash::oid) -> gix::error::Result<Option<gix::objs::Header>> {
        if let Some((oid, data)) = &self.overlay
            && id == oid.as_ref()
        {
            return Ok(Some(gix::objs::Header {
                kind: gix::objs::Kind::Blob,
                size: data.len() as u64,
            }));
        }
        self.inner.try_header(id)
    }
}

/// A `gix::worktree::Stack` paired with any in-memory blob overlay required to
/// supply preflighted `info/attributes` without a second pathname read.
pub(crate) struct PreparedAttributesStack {
    pub(crate) stack: gix::worktree::Stack,
    pub(crate) overlay: BlobOverlay,
}

impl PreparedAttributesStack {
    pub(crate) fn objects<'a>(
        &self,
        repo: &'a gix::Repository,
    ) -> OverlayObjects<&'a gix::OdbHandle> {
        OverlayObjects::new(&repo.objects, self.overlay.clone())
    }

    pub(crate) fn arc_objects(
        &self,
        repo: &gix::Repository,
    ) -> Result<OverlayObjects<gix::OdbHandleArc>, String> {
        let arc = repo
            .objects
            .clone()
            .into_arc()
            .map_err(|e| format!("prepare object database handle: {e}"))?;
        Ok(OverlayObjects::new(arc, self.overlay.clone()))
    }
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        rest
    } else if let Some(rest) = bytes.strip_prefix(&[0x00, 0x00, 0xFE, 0xFF]) {
        rest
    } else if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE, 0x00, 0x00]) {
        rest
    } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        rest
    } else if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        rest
    } else {
        bytes
    }
}

/// Combine optional root `.gitattributes` bytes with preflighted
/// `info/attributes` bytes so `info/attributes` lines follow root lines (taking
/// precedence over root `.gitattributes` and globals, with macro definitions
/// enabled for both).
fn combine_root_and_info_attributes(root: &[u8], info: &[u8]) -> Vec<u8> {
    let root = strip_bom(root);
    let info = strip_bom(info);
    if root.is_empty() {
        return info.to_vec();
    }
    if info.is_empty() {
        return root.to_vec();
    }
    let needs_newline = !root.ends_with(b"\n");
    let mut combined = Vec::with_capacity(root.len() + usize::from(needs_newline) + info.len());
    combined.extend_from_slice(root);
    if needs_newline {
        combined.push(b'\n');
    }
    combined.extend_from_slice(info);
    combined
}

fn effective_case(repo: &gix::Repository) -> gix::glob::pattern::Case {
    if repo
        .config_snapshot()
        .boolean("core.ignorecase")
        .unwrap_or(false)
    {
        gix::glob::pattern::Case::Fold
    } else {
        gix::glob::pattern::Case::Sensitive
    }
}

fn effective_ignore_parser(repo: &gix::Repository) -> gix::ignore::search::Ignore {
    gix::ignore::search::Ignore {
        support_precious: repo
            .config_snapshot()
            .boolean("gitoxide.parsePrecious")
            .unwrap_or(false),
    }
}

fn assemble_ignore_state(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    overrides: Option<gix::ignore::Search>,
    source: IgnoreSource,
) -> Result<gix::worktree::stack::state::Ignore, String> {
    let parse_ignore = effective_ignore_parser(repo);
    let mut globals = gix::ignore::Search::default();
    if let Some(excludes_file) = &rules.excludes_file {
        globals
            .add_patterns_buffer(
                &excludes_file.bytes,
                excludes_file.path.clone(),
                None,
                parse_ignore,
            )
            .map_err(|e| format!("parse core.excludesFile rules: {e}"))?;
    }
    if let Some(info_exclude) = &rules.info_exclude {
        globals
            .add_patterns_buffer(
                &info_exclude.bytes,
                info_exclude.path.clone(),
                None,
                parse_ignore,
            )
            .map_err(|e| format!("parse info/exclude rules: {e}"))?;
    }
    Ok(gix::worktree::stack::state::Ignore::new(
        overrides.unwrap_or_default(),
        globals,
        None,
        source,
        parse_ignore,
    ))
}

fn assemble_attribute_globals(
    rules: &ValidatedInfoRules,
) -> Result<(gix::attrs::Search, gix::attrs::search::MetadataCollection), String> {
    let mut globals = gix::attrs::Search::default();
    let mut collection = gix::attrs::search::MetadataCollection::default();
    globals
        .add_patterns_buffer(
            b"[attr]binary -diff -merge -text",
            PathBuf::from("[builtin]"),
            None,
            &mut collection,
            true,
        )
        .map_err(|e| format!("init builtin attributes: {e}"))?;
    if let Some(sys_attrs) = &rules.system_attributes_file {
        globals
            .add_patterns_buffer(
                &sys_attrs.bytes,
                sys_attrs.path.clone(),
                None,
                &mut collection,
                true,
            )
            .map_err(|e| format!("parse system attributes: {e}"))?;
    }
    if let Some(attr_file) = &rules.attributes_file {
        globals
            .add_patterns_buffer(
                &attr_file.bytes,
                attr_file.path.clone(),
                None,
                &mut collection,
                true,
            )
            .map_err(|e| format!("parse core.attributesFile rules: {e}"))?;
    }
    Ok((globals, collection))
}

/// Read `<workdir>/.gitattributes` via FD-relative `O_NOFOLLOW | O_NONBLOCK`
/// bounded regular-file I/O. Missing files, symlinks, and directories return
/// `Ok(None)` matching Git's `.gitattributes` rules; FIFOs, devices, oversized
/// files, and unreadable regular files fail closed.
fn read_worktree_root_gitattributes(workdir: &Path) -> Result<Option<Vec<u8>>, String> {
    let root_fd = sys::open_dir_search(workdir)
        .map_err(|e| format!("open worktree root {}: {e}", workdir.display()))?;
    let display_path = workdir.join(".gitattributes");
    let mut file = match sys::openat_readonly_nofollow(&root_fd, c".gitattributes") {
        Ok(file) => file,
        Err(err)
            if err.kind() == io::ErrorKind::NotFound
                || matches!(err.raw_os_error(), Some(libc::ELOOP | libc::EISDIR)) =>
        {
            return Ok(None);
        }
        Err(err) => {
            return Err(format!(
                "cannot read Git .gitattributes file {}: {err}",
                display_path.display()
            ));
        }
    };
    let meta = file.metadata().map_err(|err| {
        format!(
            "cannot inspect Git .gitattributes file {}: {err}",
            display_path.display()
        )
    })?;
    if meta.file_type().is_dir() {
        return Ok(None);
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "cannot read non-regular Git .gitattributes file: {}",
            display_path.display()
        ));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "cannot read oversized Git .gitattributes file: {} (exceeds {} bytes)",
            display_path.display(),
            MAX_CONFIG_BYTES
        ));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_CONFIG_BYTES as usize));
    let mut limited = (&mut file).take(MAX_CONFIG_BYTES.saturating_add(1));
    limited.read_to_end(&mut buf).map_err(|err| {
        format!(
            "cannot read Git .gitattributes file {}: {err}",
            display_path.display()
        )
    })?;
    if (buf.len() as u64) > MAX_CONFIG_BYTES {
        return Err(format!(
            "cannot read oversized Git .gitattributes file: {} (exceeds {} bytes)",
            display_path.display(),
            MAX_CONFIG_BYTES
        ));
    }
    Ok(Some(buf))
}

/// Check without following symlinks or blocking on FIFOs whether `rel_path`
/// beneath `workdir` currently exists as a regular file on disk.
fn worktree_rel_path_is_regular_file(workdir: &Path, rel_path: &BStr) -> Result<bool, String> {
    let parts: Vec<&[u8]> = rel_path.split(|&b| b == b'/').collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|c| c.is_empty() || *c == b"." || *c == b"..")
    {
        return Ok(false);
    }
    let mut cur_fd: OwnedFd = match sys::open_dir_search(workdir) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!("open worktree root {}: {err}", workdir.display()));
        }
    };
    for &dir_comp in &parts[..parts.len() - 1] {
        let Ok(c_comp) = CString::new(dir_comp) else {
            return Ok(false);
        };
        match sys::openat_dir_search_nofollow(&cur_fd, &c_comp) {
            Ok(next_fd) => cur_fd = next_fd,
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    || matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) =>
            {
                return Ok(false);
            }
            Err(err) => {
                return Err(format!(
                    "inspect worktree directory for '{}': {err}",
                    rel_path.to_str_lossy()
                ));
            }
        }
    }
    let Ok(c_leaf) = CString::new(parts[parts.len() - 1]) else {
        return Ok(false);
    };
    match sys::openat_readonly_nofollow(&cur_fd, &c_leaf) {
        Ok(file) => {
            let meta = file.metadata().map_err(|err| {
                format!("inspect worktree file '{}': {err}", rel_path.to_str_lossy())
            })?;
            Ok(meta.file_type().is_file())
        }
        Err(err)
            if err.kind() == io::ErrorKind::NotFound
                || matches!(err.raw_os_error(), Some(libc::ELOOP | libc::EISDIR)) =>
        {
            Ok(false)
        }
        Err(err) => Err(format!(
            "inspect worktree file '{}': {err}",
            rel_path.to_str_lossy()
        )),
    }
}

fn is_gitattributes_path(path: &BStr, case: gix::glob::pattern::Case) -> bool {
    let basename = path
        .rfind_byte(b'/')
        .map_or(path, |pos| path[pos + 1..].as_bstr());
    match case {
        gix::glob::pattern::Case::Sensitive => basename == b".gitattributes".as_bstr(),
        gix::glob::pattern::Case::Fold => basename.eq_ignore_ascii_case(b".gitattributes"),
    }
}

fn read_index_blob(repo: &gix::Repository, oid: &gix::ObjectId) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let blob = repo
        .objects
        .find_blob(oid, &mut buf)
        .map_err(|e| format!("read root .gitattributes blob: {e}"))?;
    Ok(blob.data.to_vec())
}

/// Adjust `id_mappings` and `effective_source` when `rules.info_attributes` is
/// present so `gix::worktree::Stack` loads preflighted `info/attributes` bytes
/// from an in-memory overlay blob mapped to root `".gitattributes"` without
/// ever opening `<commondir>/info/attributes` by path.
fn prepare_info_attributes_overlay(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    requested_source: AttrSource,
    case: gix::glob::pattern::Case,
    workdir: Option<&Path>,
    id_mappings: &mut Vec<(BString, gix::ObjectId)>,
) -> Result<(AttrSource, BlobOverlay), String> {
    let Some(info_attr) = &rules.info_attributes else {
        return Ok((requested_source, None));
    };

    let root_key = BStr::new(b".gitattributes");
    let existing_root_idx = id_mappings
        .binary_search_by(|(p, _)| p.as_bstr().cmp(root_key))
        .ok();
    let index_root_bytes = match existing_root_idx {
        Some(idx) => Some(read_index_blob(repo, &id_mappings[idx].1)?),
        None => None,
    };

    let (effective_source, root_bytes) = match (requested_source, workdir) {
        (AttrSource::IdMapping, _) | (_, None) => {
            (AttrSource::IdMapping, index_root_bytes.unwrap_or_default())
        }
        (AttrSource::WorktreeThenIdMapping, Some(workdir)) => {
            let root = match read_worktree_root_gitattributes(workdir)? {
                Some(wt_bytes) => wt_bytes,
                None => index_root_bytes.unwrap_or_default(),
            };
            // Under `IdMappingThenWorktree`, `gix-worktree` prefers `id_mappings`
            // over disk. Drop any non-root `.gitattributes` entries that exist as
            // regular files on disk so worktree edits take precedence over the
            // index, while deleted/sparse entries still fall back to `id_mappings`.
            let mut filtered = Vec::with_capacity(id_mappings.len());
            for (path, oid) in std::mem::take(id_mappings) {
                if path.as_bstr() != root_key
                    && is_gitattributes_path(path.as_bstr(), case)
                    && worktree_rel_path_is_regular_file(workdir, path.as_bstr())?
                {
                    continue;
                }
                filtered.push((path, oid));
            }
            *id_mappings = filtered;
            (AttrSource::IdMappingThenWorktree, root)
        }
        (AttrSource::IdMappingThenWorktree, Some(workdir)) => {
            let root = match index_root_bytes {
                Some(idx_bytes) => idx_bytes,
                None => read_worktree_root_gitattributes(workdir)?.unwrap_or_default(),
            };
            (AttrSource::IdMappingThenWorktree, root)
        }
    };

    let combined = combine_root_and_info_attributes(&root_bytes, &info_attr.bytes);
    let synth_oid = gix::objs::compute_hash(repo.object_hash(), gix::objs::Kind::Blob, &combined)
        .map_err(|e| format!("hash combined root attributes: {e}"))?;

    match id_mappings.binary_search_by(|(p, _)| p.as_bstr().cmp(root_key)) {
        Ok(idx) => id_mappings[idx].1 = synth_oid,
        Err(pos) => id_mappings.insert(pos, (BString::from(".gitattributes"), synth_oid)),
    }

    Ok((effective_source, Some((synth_oid, Arc::from(combined)))))
}

/// Build an excludes-only `gix::worktree::Stack` consuming preflighted
/// `core.excludesFile` and `info/exclude` bytes without reopening them by path.
pub(crate) fn build_excludes_stack(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
    overrides: Option<gix::ignore::Search>,
    source: IgnoreSource,
) -> Result<gix::worktree::Stack, String> {
    build_excludes_stack_with_workdir(
        repo,
        rules,
        index,
        overrides,
        source,
        repo.workdir().unwrap_or(repo.git_dir()),
    )
}

/// Like [`build_excludes_stack`], but anchors worktree `.gitignore` reads to
/// `workdir` (such as a kernel-pinned directory path) instead of `repo.workdir()`.
pub(crate) fn build_excludes_stack_with_workdir(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
    overrides: Option<gix::ignore::Search>,
    source: IgnoreSource,
    workdir: &Path,
) -> Result<gix::worktree::Stack, String> {
    let case = effective_case(repo);
    let ignore = assemble_ignore_state(repo, rules, overrides, source)?;
    let state = State::IgnoreStack(ignore);
    let id_mappings = state.id_mappings_from_index(index, index.path_backing(), case);
    Ok(gix::worktree::Stack::new(
        workdir,
        state,
        case,
        Vec::with_capacity(512),
        id_mappings,
    ))
}

/// Build an attributes-only `gix::worktree::Stack` consuming preflighted global
/// and `info/attributes` bytes without reopening them by path.
pub(crate) fn build_attributes_stack(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
    source: AttrSource,
) -> Result<PreparedAttributesStack, String> {
    build_attributes_stack_inner(repo, rules, index, source, repo.workdir())
}

/// Like [`build_attributes_stack`], but anchors worktree `.gitattributes` reads
/// to `workdir` (such as a kernel-pinned directory path) instead of `repo.workdir()`.
pub(crate) fn build_attributes_stack_with_workdir(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
    source: AttrSource,
    workdir: &Path,
) -> Result<PreparedAttributesStack, String> {
    build_attributes_stack_inner(repo, rules, index, source, Some(workdir))
}

fn build_attributes_stack_inner(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
    source: AttrSource,
    workdir: Option<&Path>,
) -> Result<PreparedAttributesStack, String> {
    let case = effective_case(repo);
    let (globals, collection) = assemble_attribute_globals(rules)?;
    let probe_attrs = gix::worktree::stack::state::Attributes::new(
        globals.clone(),
        None,
        source,
        collection.clone(),
    );
    let probe_state = State::AttributesStack(probe_attrs);
    let mut id_mappings = probe_state.id_mappings_from_index(index, index.path_backing(), case);
    let (effective_source, overlay) =
        prepare_info_attributes_overlay(repo, rules, source, case, workdir, &mut id_mappings)?;
    let attrs =
        gix::worktree::stack::state::Attributes::new(globals, None, effective_source, collection);
    let state = State::AttributesStack(attrs);
    let stack = gix::worktree::Stack::new(
        workdir.unwrap_or_else(|| repo.git_dir()),
        state,
        case,
        Vec::with_capacity(512),
        id_mappings,
    );
    Ok(PreparedAttributesStack { stack, overlay })
}

/// Build a combined attributes-and-excludes `gix::worktree::Stack` (used by
/// index-worktree status) consuming preflighted global and `info/{exclude,attributes}`
/// bytes without reopening them by path, anchoring worktree rule reads to
/// `workdir` (such as a kernel-pinned directory path).
pub(crate) fn build_attributes_and_excludes_stack_with_workdir(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
    attributes_source: AttrSource,
    ignore_source: IgnoreSource,
    exclude_overrides: Option<gix::ignore::Search>,
    workdir: &Path,
) -> Result<PreparedAttributesStack, String> {
    let case = effective_case(repo);
    let (globals, collection) = assemble_attribute_globals(rules)?;
    let ignore = assemble_ignore_state(repo, rules, exclude_overrides, ignore_source)?;
    let probe_attrs = gix::worktree::stack::state::Attributes::new(
        globals.clone(),
        None,
        attributes_source,
        collection.clone(),
    );
    let probe_state = State::AttributesAndIgnoreStack {
        attributes: probe_attrs,
        ignore: ignore.clone(),
    };
    let mut id_mappings = probe_state.id_mappings_from_index(index, index.path_backing(), case);
    let (effective_source, overlay) = prepare_info_attributes_overlay(
        repo,
        rules,
        attributes_source,
        case,
        Some(workdir),
        &mut id_mappings,
    )?;
    let attrs =
        gix::worktree::stack::state::Attributes::new(globals, None, effective_source, collection);
    let state = State::AttributesAndIgnoreStack {
        attributes: attrs,
        ignore,
    };
    let stack =
        gix::worktree::Stack::new(workdir, state, case, Vec::with_capacity(512), id_mappings);
    Ok(PreparedAttributesStack { stack, overlay })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{DiscoveryEnv, OpenHooks, open_fail_closed};
    use gix::objs::tree::EntryKind;
    use std::fs;
    use tempfile::TempDir;

    fn init_repo_with_commit(tmp: &TempDir) -> PathBuf {
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::run_git(&repo, &["init", "-b", "main"]);
        fs::write(repo.join("a.txt"), "hello\n").unwrap();
        fs::create_dir(repo.join("sub")).unwrap();
        fs::write(repo.join("sub/b.txt"), "world\n").unwrap();
        crate::test_git::run_git(&repo, &["add", "."]);
        crate::test_git::run_git(&repo, &["commit", "-m", "init"]);
        repo
    }

    fn clean_env() -> DiscoveryEnv {
        DiscoveryEnv {
            git_config_global: Some(PathBuf::from("/dev/null")),
            git_config_nosystem: true,
            ..DiscoveryEnv::default()
        }
    }

    #[test]
    fn combine_root_and_info_attributes_handles_boms_and_newlines() {
        assert_eq!(
            combine_root_and_info_attributes(b"", b"*.bin binary\n"),
            b"*.bin binary\n"
        );
        assert_eq!(
            combine_root_and_info_attributes(b"*.txt text", b""),
            b"*.txt text"
        );
        assert_eq!(
            combine_root_and_info_attributes(
                b"\xEF\xBB\xBF*.txt text",
                b"\xEF\xBB\xBF*.txt -text\n"
            ),
            b"*.txt text\n*.txt -text\n"
        );
        assert_eq!(
            combine_root_and_info_attributes(b"*.txt text\n", b"*.txt -text\n"),
            b"*.txt text\n*.txt -text\n"
        );
    }

    #[test]
    fn excludes_stack_preserves_precedence_and_ignores_post_open_mutations() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo_with_commit(&tmp);
        let global_excludes = tmp.path().join("global.ignore");
        fs::write(&global_excludes, "*.log\n!keep.log\nfrom-global.txt\n").unwrap();
        fs::write(
            repo.join(".git/info/exclude"),
            "!from-global.txt\nfrom-info.txt\n",
        )
        .unwrap();
        fs::write(repo.join(".gitignore"), "!from-info.txt\nfrom-wt.txt\n").unwrap();

        let mut cfg = fs::read_to_string(repo.join(".git/config")).unwrap();
        cfg.push_str(&format!(
            "[core]\n\texcludesFile = {}\n",
            global_excludes.display()
        ));
        fs::write(repo.join(".git/config"), cfg).unwrap();

        let opened = open_fail_closed(&repo, &clean_env(), &OpenHooks::default()).unwrap();

        // Remove both rule files after open to prove zero second pathname reads.
        fs::remove_file(repo.join(".git/info/exclude")).unwrap();
        fs::remove_file(&global_excludes).unwrap();

        let index = opened.repo.open_index().unwrap();
        let mut stack = build_excludes_stack(
            &opened.repo,
            &opened.info_rules,
            &index,
            None,
            IgnoreSource::WorktreeThenIdMappingIfNotSkipped,
        )
        .unwrap();

        let check = |stack: &mut gix::worktree::Stack, p: &str| {
            stack
                .at_entry(p.as_bytes().as_bstr(), None, &opened.repo.objects)
                .unwrap()
                .is_excluded()
        };
        assert!(check(&mut stack, "debug.log"));
        assert!(!check(&mut stack, "keep.log"));
        assert!(!check(&mut stack, "from-global.txt")); // info/exclude negates core.excludesFile
        assert!(!check(&mut stack, "from-info.txt")); // .gitignore negates info/exclude
        assert!(check(&mut stack, "from-wt.txt"));
    }

    #[test]
    fn attributes_stack_preserves_precedence_macros_and_worktree_fallback_without_reread() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo_with_commit(&tmp);
        let global_attrs = tmp.path().join("global.attrs");
        fs::write(&global_attrs, "*.txt custom=global only-global=yes\n").unwrap();
        fs::write(
            repo.join(".gitattributes"),
            "[attr]myrule custom=macro-root\n*.txt custom=root only-root=yes\n*.dat myrule\n",
        )
        .unwrap();
        fs::write(
            repo.join("sub/.gitattributes"),
            "*.txt sub-attr=committed\n",
        )
        .unwrap();
        crate::test_git::run_git(&repo, &["add", ".gitattributes", "sub/.gitattributes"]);
        crate::test_git::run_git(&repo, &["commit", "-m", "add gitattributes"]);

        fs::write(
            repo.join(".git/info/attributes"),
            "[attr]myrule custom=macro-info\n*.txt custom=info\n",
        )
        .unwrap();
        let mut cfg = fs::read_to_string(repo.join(".git/config")).unwrap();
        cfg.push_str(&format!(
            "[core]\n\tattributesFile = {}\n",
            global_attrs.display()
        ));
        fs::write(repo.join(".git/config"), cfg).unwrap();

        let opened = open_fail_closed(&repo, &clean_env(), &OpenHooks::default()).unwrap();

        // Remove both rule files after open to prove zero second pathname reads.
        fs::remove_file(repo.join(".git/info/attributes")).unwrap();
        fs::remove_file(&global_attrs).unwrap();

        // Modify sub/.gitattributes on disk to verify WorktreeThenIdMapping vs IdMapping.
        fs::write(repo.join("sub/.gitattributes"), "*.txt sub-attr=worktree\n").unwrap();

        let index = opened.repo.open_index().unwrap();

        // 1. IdMapping: committed sub/.gitattributes + info/attributes overriding root & global + macro redefinition.
        let mut prep_id = build_attributes_stack(
            &opened.repo,
            &opened.info_rules,
            &index,
            AttrSource::IdMapping,
        )
        .unwrap();
        let objs_id = prep_id.objects(&opened.repo);
        let mut out = prep_id.stack.selected_attribute_matches([
            "custom",
            "only-root",
            "only-global",
            "sub-attr",
        ]);

        prep_id
            .stack
            .at_entry(b"a.txt".as_bstr(), Some(EntryKind::Blob.into()), &objs_id)
            .unwrap()
            .matching_attributes(&mut out);
        let vals: Vec<_> = out
            .iter_selected()
            .map(|m| {
                m.assignment
                    .state
                    .as_bstr()
                    .map(|b| b.to_str_lossy().into_owned())
            })
            .collect();
        assert_eq!(
            vals,
            vec![
                Some("info".to_string()),
                Some("yes".to_string()),
                Some("yes".to_string()),
                None,
            ]
        );

        prep_id
            .stack
            .at_entry(b"x.dat".as_bstr(), Some(EntryKind::Blob.into()), &objs_id)
            .unwrap()
            .matching_attributes(&mut out);
        let macro_val = out
            .iter_selected()
            .next()
            .unwrap()
            .assignment
            .state
            .as_bstr()
            .map(|b| b.to_str_lossy().into_owned());
        assert_eq!(macro_val.as_deref(), Some("macro-info"));

        prep_id
            .stack
            .at_entry(
                b"sub/b.txt".as_bstr(),
                Some(EntryKind::Blob.into()),
                &objs_id,
            )
            .unwrap()
            .matching_attributes(&mut out);
        let sub_id_val = out
            .iter_selected()
            .nth(3)
            .unwrap()
            .assignment
            .state
            .as_bstr()
            .map(|b| b.to_str_lossy().into_owned());
        assert_eq!(sub_id_val.as_deref(), Some("committed"));

        // 2. WorktreeThenIdMapping: sees dirty worktree sub/.gitattributes AND preflighted info/attributes.
        let mut prep_wt = build_attributes_stack(
            &opened.repo,
            &opened.info_rules,
            &index,
            AttrSource::WorktreeThenIdMapping,
        )
        .unwrap();
        let objs_wt = prep_wt.objects(&opened.repo);
        let mut out_wt = prep_wt
            .stack
            .selected_attribute_matches(["custom", "sub-attr"]);
        prep_wt
            .stack
            .at_entry(
                b"sub/b.txt".as_bstr(),
                Some(EntryKind::Blob.into()),
                &objs_wt,
            )
            .unwrap()
            .matching_attributes(&mut out_wt);
        let wt_vals: Vec<_> = out_wt
            .iter_selected()
            .map(|m| {
                m.assignment
                    .state
                    .as_bstr()
                    .map(|b| b.to_str_lossy().into_owned())
            })
            .collect();
        assert_eq!(
            wt_vals,
            vec![Some("info".to_string()), Some("worktree".to_string())]
        );

        // Removing sub/.gitattributes from worktree falls back to index blob.
        fs::remove_file(repo.join("sub/.gitattributes")).unwrap();
        let mut prep_fb = build_attributes_stack(
            &opened.repo,
            &opened.info_rules,
            &index,
            AttrSource::WorktreeThenIdMapping,
        )
        .unwrap();
        let objs_fb = prep_fb.objects(&opened.repo);
        let mut out_fb = prep_fb
            .stack
            .selected_attribute_matches(["custom", "sub-attr"]);
        prep_fb
            .stack
            .at_entry(
                b"sub/b.txt".as_bstr(),
                Some(EntryKind::Blob.into()),
                &objs_fb,
            )
            .unwrap()
            .matching_attributes(&mut out_fb);
        let fb_vals: Vec<_> = out_fb
            .iter_selected()
            .map(|m| {
                m.assignment
                    .state
                    .as_bstr()
                    .map(|b| b.to_str_lossy().into_owned())
            })
            .collect();
        assert_eq!(
            fb_vals,
            vec![Some("info".to_string()), Some("committed".to_string())]
        );
    }
}
