use std::collections::HashMap;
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

/// Map of synthesized in-memory `.gitattributes` blobs (keyed by content OID)
/// used when handing a concrete `gix::worktree::Stack` in `IdMapping` mode to
/// `gix_merge` or `gix_diff`.
#[derive(Clone, Default)]
pub(crate) struct BlobOverlay(Option<Arc<HashMap<gix::ObjectId, Arc<[u8]>>>>);

impl BlobOverlay {
    fn from_map(map: HashMap<gix::ObjectId, Arc<[u8]>>) -> Self {
        if map.is_empty() {
            Self(None)
        } else {
            Self(Some(Arc::new(map)))
        }
    }

    fn get(&self, id: &gix::hash::oid) -> Option<&[u8]> {
        self.0
            .as_ref()
            .and_then(|map| map.get(&id.to_owned()))
            .map(AsRef::as_ref)
    }
}

/// In-memory blob overlay on top of a `gix` object finder.
///
/// Serves synthesized `.gitattributes` blobs without writing to disk or
/// mutating the shared object database.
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
        if let Some(data) = self.overlay.get(id) {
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
        if let Some(data) = self.overlay.get(id) {
            return Ok(Some(gix::objs::Header {
                kind: gix::objs::Kind::Blob,
                size: data.len() as u64,
            }));
        }
        self.inner.try_header(id)
    }
}

/// A concrete `gix::worktree::Stack` (strictly `AttrSource::IdMapping`) paired
/// with any in-memory blob overlay required to supply preflighted
/// `info/attributes` with Git precedence to `gix` plumbing (`gix_merge` /
/// `gix_diff`) without touching disk.
pub(crate) struct PreparedWorktreeAttributesStack {
    pub(crate) stack: gix::worktree::Stack,
    pub(crate) overlay: BlobOverlay,
}

impl PreparedWorktreeAttributesStack {
    pub(crate) fn objects<'a>(
        &self,
        repo: &'a gix::Repository,
    ) -> OverlayObjects<&'a gix::OdbHandle> {
        OverlayObjects::new(&repo.objects, self.overlay.clone())
    }
}

/// `Send + Clone` blueprint for constructing an [`AttributesStack`] on a worker
/// thread (such as `gix::status`'s `CompareBlobs`) without re-reading root
/// `.gitattributes` or preflighted rule files.
#[derive(Clone)]
pub(crate) struct AttributesStackSeed {
    workdir: Option<PathBuf>,
    source: AttrSource,
    case: gix::glob::pattern::Case,
    rules: Arc<ValidatedInfoRules>,
    id_mappings: Arc<[(BString, gix::ObjectId)]>,
    root_bytes: Option<Arc<[u8]>>,
}

impl AttributesStackSeed {
    pub(crate) fn build(&self) -> Result<AttributesStack, String> {
        let (globals, mut collection) = assemble_attribute_globals(&self.rules)?;
        let mut dir_stack = gix::attrs::Search::default();
        if let Some(root_bytes) = &self.root_bytes {
            dir_stack
                .add_patterns_buffer(
                    root_bytes,
                    PathBuf::from(".gitattributes"),
                    Some(Path::new("")),
                    &mut collection,
                    true,
                )
                .map_err(|e| format!("parse root .gitattributes: {e}"))?;
        } else {
            dir_stack
                .add_patterns_buffer(
                    &[],
                    PathBuf::from("<empty root>"),
                    None,
                    &mut collection,
                    true,
                )
                .map_err(|e| format!("init empty root attributes: {e}"))?;
        }

        let info_search = if let Some(info_attr) = &self.rules.info_attributes {
            let mut search = gix::attrs::Search::default();
            search
                .add_patterns_buffer(
                    &info_attr.bytes,
                    info_attr.path.clone(),
                    None,
                    &mut collection,
                    true,
                )
                .map_err(|e| format!("parse info/attributes rules: {e}"))?;
            Some(search)
        } else {
            None
        };

        Ok(AttributesStack {
            workdir: self.workdir.clone(),
            source: self.source,
            case: self.case,
            id_mappings: self.id_mappings.clone(),
            globals,
            dir_stack,
            current_dirs: Vec::new(),
            info_search,
            collection,
            buf: Vec::with_capacity(512),
        })
    }
}

/// Lazy, fail-closed Git attributes evaluator backed by `gix::attrs::Search`
/// and `MetadataCollection`.
///
/// Preserves Git's true precedence order:
/// `info/attributes` (highest) > nested `.gitattributes` (deepest to root) >
/// `core.attributesFile` > system attributes > builtin (`[attr]binary`),
/// while reading nested worktree `.gitattributes` lazily only along actual
/// queried path ancestors and never reopening preflighted rule files by path.
#[derive(Clone)]
pub(crate) struct AttributesStack {
    workdir: Option<PathBuf>,
    source: AttrSource,
    case: gix::glob::pattern::Case,
    id_mappings: Arc<[(BString, gix::ObjectId)]>,
    globals: gix::attrs::Search,
    dir_stack: gix::attrs::Search,
    current_dirs: Vec<BString>,
    info_search: Option<gix::attrs::Search>,
    collection: gix::attrs::search::MetadataCollection,
    buf: Vec<u8>,
}

/// Query handle bound to a single repo-relative path on [`AttributesStack`].
pub(crate) struct AttributesPlatform<'a> {
    stack: &'a AttributesStack,
    relative_path: BString,
    is_dir: Option<bool>,
}

impl AttributesPlatform<'_> {
    pub(crate) fn matching_attributes(&self, out: &mut gix::attrs::search::Outcome) -> bool {
        out.initialize(&self.stack.collection);
        let rel = self.relative_path.as_bstr();
        let case = self.stack.case;
        let is_dir = self.is_dir;

        let mut has_match = false;
        if let Some(info_search) = &self.stack.info_search {
            has_match |= info_search.pattern_matching_relative_path(rel, case, is_dir, out);
            if out.is_done() {
                return has_match;
            }
        }
        has_match |= self
            .stack
            .dir_stack
            .pattern_matching_relative_path(rel, case, is_dir, out);
        if out.is_done() {
            return has_match;
        }
        has_match |= self
            .stack
            .globals
            .pattern_matching_relative_path(rel, case, is_dir, out);
        has_match
    }
}

impl AttributesStack {
    pub(crate) fn set_case(&mut self, case: gix::glob::pattern::Case) -> &mut Self {
        self.case = case;
        self
    }

    #[cfg(test)]
    pub(crate) fn attribute_matches(&self) -> gix::attrs::search::Outcome {
        let mut out = gix::attrs::search::Outcome::default();
        out.initialize(&self.collection);
        out
    }

    pub(crate) fn selected_attribute_matches<'a>(
        &self,
        given: impl IntoIterator<Item = impl Into<&'a str>>,
    ) -> gix::attrs::search::Outcome {
        let mut out = gix::attrs::search::Outcome::default();
        out.initialize_with_selection(&self.collection, given.into_iter().map(Into::into));
        out
    }

    pub(crate) fn at_entry<'a>(
        &'a mut self,
        relative: impl Into<&'a BStr>,
        mode: Option<gix::index::entry::Mode>,
        objects: &dyn gix::objs::Find,
    ) -> Result<AttributesPlatform<'a>, String> {
        let raw_relative = relative.into();
        let ends_with_slash = raw_relative.ends_with(b"/");
        let effective_mode =
            mode.or_else(|| ends_with_slash.then_some(gix::index::entry::Mode::DIR));
        let trimmed = raw_relative
            .strip_suffix(b"/")
            .unwrap_or(raw_relative.as_bytes());
        if trimmed.is_empty() || trimmed.starts_with(b"/") {
            return Err(format!(
                "invalid attribute path '{}'",
                raw_relative.to_str_lossy()
            ));
        }

        let components: Vec<&[u8]> = trimmed.split(|&b| b == b'/').collect();
        if components
            .iter()
            .any(|c| c.is_empty() || *c == b"." || *c == b".." || c.contains(&0))
        {
            return Err(format!(
                "invalid attribute path '{}'",
                raw_relative.to_str_lossy()
            ));
        }

        let ancestors = &components[..components.len() - 1];
        let common = self
            .current_dirs
            .iter()
            .zip(ancestors.iter())
            .take_while(|(existing, next)| existing.as_bytes() == **next)
            .count();

        while self.current_dirs.len() > common {
            self.dir_stack.pop_pattern_list();
            self.current_dirs.pop();
        }

        for depth in common..ancestors.len() {
            let dir_components = &ancestors[..=depth];
            self.push_nested_dir(dir_components, objects)?;
            self.current_dirs.push(BString::from(ancestors[depth]));
        }

        let is_dir = effective_mode.map(|m| m.is_sparse() || m.is_submodule());
        Ok(AttributesPlatform {
            stack: self,
            relative_path: BString::from(trimmed),
            is_dir,
        })
    }

    fn push_nested_dir(
        &mut self,
        dir_components: &[&[u8]],
        objects: &dyn gix::objs::Find,
    ) -> Result<(), String> {
        let mut attr_rel = BString::new(Vec::new());
        for comp in dir_components {
            attr_rel.extend_from_slice(comp);
            attr_rel.push(b'/');
        }
        attr_rel.extend_from_slice(b".gitattributes");

        let bytes = match (self.source, self.workdir.as_deref()) {
            (AttrSource::IdMapping, _) | (_, None) => read_mapped_blob(
                &self.id_mappings,
                attr_rel.as_bstr(),
                self.case,
                objects,
                &mut self.buf,
            )?,
            (AttrSource::WorktreeThenIdMapping, Some(workdir)) => {
                match read_worktree_gitattributes_at(workdir, dir_components)? {
                    Some(wt_bytes) => Some(wt_bytes),
                    None => read_mapped_blob(
                        &self.id_mappings,
                        attr_rel.as_bstr(),
                        self.case,
                        objects,
                        &mut self.buf,
                    )?,
                }
            }
            (AttrSource::IdMappingThenWorktree, Some(workdir)) => {
                match read_mapped_blob(
                    &self.id_mappings,
                    attr_rel.as_bstr(),
                    self.case,
                    objects,
                    &mut self.buf,
                )? {
                    Some(idx_bytes) => Some(idx_bytes),
                    None => read_worktree_gitattributes_at(workdir, dir_components)?,
                }
            }
        };

        if let Some(bytes) = bytes {
            let attr_path = gix::path::from_bstring(attr_rel)
                .map_err(|e| format!("decode nested .gitattributes path: {e}"))?;
            self.dir_stack
                .add_patterns_buffer(
                    &bytes,
                    attr_path,
                    Some(Path::new("")),
                    &mut self.collection,
                    false,
                )
                .map_err(|e| format!("parse nested .gitattributes: {e}"))?;
        } else {
            self.dir_stack
                .add_patterns_buffer(
                    &[],
                    PathBuf::from("<empty dummy>"),
                    None,
                    &mut self.collection,
                    false,
                )
                .map_err(|e| format!("push empty attribute layer: {e}"))?;
        }
        Ok(())
    }
}

fn read_mapped_blob(
    id_mappings: &[(BString, gix::ObjectId)],
    attr_rel: &BStr,
    case: gix::glob::pattern::Case,
    objects: &dyn gix::objs::Find,
    buf: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>, String> {
    let Some(oid) = lookup_id_mapping(id_mappings, attr_rel, case) else {
        return Ok(None);
    };
    buf.clear();
    let blob = objects
        .find_blob(&oid, buf)
        .map_err(|e| format!("read '{}' blob: {e}", attr_rel.to_str_lossy()))?;
    Ok(Some(blob.data.to_vec()))
}

fn lookup_id_mapping(
    id_mappings: &[(BString, gix::ObjectId)],
    attr_rel: &BStr,
    case: gix::glob::pattern::Case,
) -> Option<gix::ObjectId> {
    if let Ok(idx) = id_mappings.binary_search_by(|(p, _)| p.as_bstr().cmp(attr_rel)) {
        return Some(id_mappings[idx].1);
    }
    if matches!(case, gix::glob::pattern::Case::Fold) {
        return id_mappings
            .iter()
            .find(|(p, _)| p.as_bstr().eq_ignore_ascii_case(attr_rel))
            .map(|(_, oid)| *oid);
    }
    None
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

/// Combine optional base `.gitattributes` bytes with higher-precedence
/// attribute bytes so the latter follow the base lines.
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

/// Read `<workdir>/<dir_components>/.gitattributes` via FD-relative
/// `O_NOFOLLOW | O_NONBLOCK` bounded regular-file I/O. Missing files or
/// directories, symlinks, and directory-typed `.gitattributes` return `Ok(None)`
/// matching Git's `.gitattributes` rules; FIFOs, devices, oversized files, and
/// unreadable directories/regular files fail closed.
fn read_worktree_gitattributes_at(
    workdir: &Path,
    dir_components: &[&[u8]],
) -> Result<Option<Vec<u8>>, String> {
    let mut display_path = workdir.to_path_buf();
    for comp in dir_components {
        match gix::path::from_byte_slice(comp.as_bstr()) {
            Ok(p) => display_path.push(p),
            Err(_) => display_path.push(comp.as_bstr().to_str_lossy().as_ref()),
        }
    }
    display_path.push(".gitattributes");

    let mut cur_fd: OwnedFd = sys::open_dir_search(workdir)
        .map_err(|e| format!("open worktree root {}: {e}", workdir.display()))?;

    for &dir_comp in dir_components {
        let Ok(c_comp) = CString::new(dir_comp) else {
            return Ok(None);
        };
        match sys::openat_dir_search_nofollow(&cur_fd, &c_comp) {
            Ok(next_fd) => cur_fd = next_fd,
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    || matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) =>
            {
                return Ok(None);
            }
            Err(err) => {
                return Err(format!(
                    "cannot inspect Git .gitattributes directory for {}: {err}",
                    display_path.display()
                ));
            }
        }
    }

    let mut file = match sys::openat_readonly_nofollow(&cur_fd, c".gitattributes") {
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
        .map_err(|e| format!("read .gitattributes blob: {e}"))?;
    Ok(blob.data.to_vec())
}

struct PatSegment<'a> {
    start: usize,
    raw: &'a [u8],
    is_starstar: bool,
}

/// Split a root-anchored `gix::glob::Pattern` into slash-delimited segments
/// matching `gix_glob::wildmatch`'s `NO_MATCH_SLASH_LITERAL` rules (where only
/// unbracketed `/`, `\/`, and raw-slash-delimited `**` can cross a `/`).
fn split_pattern_segments(pat: &[u8]) -> Vec<PatSegment<'_>> {
    let mut segments = Vec::new();
    let mut seg_start = 0usize;
    let mut preceded_by_raw_slash = true;
    let mut i = 0usize;

    while i < pat.len() {
        match pat[i] {
            b'/' => {
                let raw = &pat[seg_start..i];
                let is_starstar =
                    preceded_by_raw_slash && raw.len() >= 2 && raw.iter().all(|&b| b == b'*');
                segments.push(PatSegment {
                    start: seg_start,
                    raw,
                    is_starstar,
                });
                seg_start = i + 1;
                preceded_by_raw_slash = true;
                i += 1;
            }
            b'\\' if i + 1 < pat.len() => {
                if pat[i + 1] == b'/' {
                    let raw = &pat[seg_start..i];
                    let is_starstar =
                        preceded_by_raw_slash && raw.len() >= 2 && raw.iter().all(|&b| b == b'*');
                    segments.push(PatSegment {
                        start: seg_start,
                        raw,
                        is_starstar,
                    });
                    seg_start = i + 2;
                    preceded_by_raw_slash = false;
                }
                i += 2;
            }
            b'[' => {
                i += 1;
                if i < pat.len() && matches!(pat[i], b'!' | b'^') {
                    i += 1;
                }
                if i < pat.len() && pat[i] == b']' {
                    i += 1;
                }
                while i < pat.len() {
                    if pat[i] == b'\\' && i + 1 < pat.len() {
                        i += 2;
                    } else if pat[i] == b'[' && pat.get(i + 1) == Some(&b':') {
                        i += 2;
                        while i + 1 < pat.len() && !(pat[i] == b':' && pat[i + 1] == b']') {
                            i += 1;
                        }
                        if i + 1 < pat.len() {
                            i += 2;
                        }
                    } else if pat[i] == b']' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
            }
            _ => i += 1,
        }
    }

    let raw = &pat[seg_start..];
    let is_starstar = preceded_by_raw_slash && raw.len() >= 2 && raw.iter().all(|&b| b == b'*');
    segments.push(PatSegment {
        start: seg_start,
        raw,
        is_starstar,
    });
    segments
}

fn push_encoded_attr_line(
    out: &mut Vec<u8>,
    anchored: bool,
    pattern_bytes: &[u8],
    must_be_dir: bool,
    assignments: &[gix::attrs::AssignmentRef<'_>],
) {
    let mut raw_pat = Vec::with_capacity(pattern_bytes.len() + 3);
    if anchored {
        raw_pat.push(b'/');
        raw_pat.extend_from_slice(pattern_bytes);
    } else {
        if pattern_bytes.starts_with(b"!") || pattern_bytes.starts_with(b"#") {
            raw_pat.push(b'\\');
        }
        raw_pat.extend_from_slice(pattern_bytes);
    }
    if must_be_dir {
        raw_pat.push(b'/');
    }

    let needs_quote = raw_pat.starts_with(b"\"")
        || raw_pat
            .iter()
            .any(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'"') || b < 0x20 || b == 0x7f);
    if needs_quote {
        out.push(b'"');
        for &b in &raw_pat {
            match b {
                b'\\' => out.extend_from_slice(b"\\\\"),
                b'"' => out.extend_from_slice(b"\\\""),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b'\t' => out.extend_from_slice(b"\\t"),
                c if c < 0x20 || c == 0x7f => {
                    out.push(b'\\');
                    out.push(b'0' + ((c >> 6) & 7));
                    out.push(b'0' + ((c >> 3) & 7));
                    out.push(b'0' + (c & 7));
                }
                c => out.push(c),
            }
        }
        out.push(b'"');
    } else {
        out.extend_from_slice(&raw_pat);
    }

    for assign in assignments {
        out.push(b' ');
        match assign.state {
            gix::attrs::StateRef::Set => out.extend_from_slice(assign.name.as_str().as_bytes()),
            gix::attrs::StateRef::Unset => {
                out.push(b'-');
                out.extend_from_slice(assign.name.as_str().as_bytes());
            }
            gix::attrs::StateRef::Unspecified => {
                out.push(b'!');
                out.extend_from_slice(assign.name.as_str().as_bytes());
            }
            gix::attrs::StateRef::Value(val) => {
                out.extend_from_slice(assign.name.as_str().as_bytes());
                out.push(b'=');
                out.extend_from_slice(val.as_bstr().as_bytes());
            }
        }
    }
    out.push(b'\n');
}

/// Project root-relative `info/attributes` rules (parsed via `gix::attrs::parse`
/// and matched via `gix::glob::wildmatch`) onto a nested directory `dir_rel`
/// (e.g. `sub` or `sub/deep`) so appending the result to `<dir_rel>/.gitattributes`
/// preserves Git's highest-priority `info/attributes` precedence inside
/// `gix::worktree::Stack`.
fn project_info_attributes_for_dir(
    info_bytes: &[u8],
    dir_rel: &BStr,
    case: gix::glob::pattern::Case,
) -> Vec<u8> {
    let dir_segments: Vec<&[u8]> = dir_rel.split(|&b| b == b'/').collect();
    if dir_segments.is_empty() || dir_segments.iter().any(|s| s.is_empty()) {
        return Vec::new();
    }

    let wild_flags = gix::glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL
        | match case {
            gix::glob::pattern::Case::Fold => gix::glob::wildmatch::Mode::IGNORE_CASE,
            gix::glob::pattern::Case::Sensitive => gix::glob::wildmatch::Mode::empty(),
        };

    let mut out = Vec::new();
    for line_res in gix::attrs::parse(info_bytes) {
        let Ok((kind, attrs_iter, _line_no)) = line_res else {
            continue;
        };
        let gix::attrs::parse::Kind::Pattern(pattern) = kind else {
            // Macros are already defined at root level with `allow_macros = true`.
            continue;
        };
        if pattern.is_negative() {
            continue;
        }
        let Ok(assignments): Result<Vec<_>, _> = attrs_iter.collect() else {
            continue;
        };
        if assignments.is_empty() {
            continue;
        }

        let must_be_dir = pattern.mode.contains(gix::glob::pattern::Mode::MUST_BE_DIR);
        if pattern.mode.contains(gix::glob::pattern::Mode::NO_SUB_DIR)
            && !pattern.mode.contains(gix::glob::pattern::Mode::ABSOLUTE)
        {
            push_encoded_attr_line(
                &mut out,
                false,
                pattern.text.as_bytes(),
                must_be_dir,
                &assignments,
            );
            continue;
        }

        let pat_bytes = pattern.text.as_bytes();
        let segments = split_pattern_segments(pat_bytes);
        let k = segments.len();
        if k == 0 {
            continue;
        }
        let mut cur = vec![false; k];
        cur[0] = true;

        for &dir_seg in &dir_segments {
            for j in 0..k {
                if cur[j] && segments[j].is_starstar && j + 1 < k {
                    cur[j + 1] = true;
                }
            }
            let mut next = vec![false; k];
            for j in 0..k {
                if !cur[j] {
                    continue;
                }
                if segments[j].is_starstar {
                    next[j] = true;
                } else if gix::glob::wildmatch(
                    segments[j].raw.as_bstr(),
                    dir_seg.as_bstr(),
                    wild_flags,
                ) && j + 1 < k
                {
                    next[j + 1] = true;
                }
            }
            cur = next;
        }

        for (j, &reachable) in cur.iter().enumerate() {
            if !reachable {
                continue;
            }
            let seg = &segments[j];
            let suffix = &pat_bytes[seg.start..];
            // A `**` segment immediately following `\/` did not match across `/`
            // in the original pattern; collapse it to `*` so anchoring it at the
            // start of the projected suffix cannot promote it into a cross-slash `**`.
            if !seg.is_starstar && seg.raw.len() >= 2 && seg.raw.iter().all(|&b| b == b'*') {
                let mut collapsed = Vec::with_capacity(1 + suffix.len() - seg.raw.len());
                collapsed.push(b'*');
                collapsed.extend_from_slice(&suffix[seg.raw.len()..]);
                push_encoded_attr_line(&mut out, true, &collapsed, must_be_dir, &assignments);
            } else {
                push_encoded_attr_line(&mut out, true, suffix, must_be_dir, &assignments);
            }
        }
    }

    out
}

/// Synthesize in-memory `IdMapping` `.gitattributes` blobs (root + projected
/// nested entries) so a `gix::worktree::Stack` in `AttrSource::IdMapping` mode
/// honors preflighted `info/attributes` with full Git precedence without
/// touching disk.
fn prepare_id_mapping_info_attributes_overlay(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    case: gix::glob::pattern::Case,
    id_mappings: &mut Vec<(BString, gix::ObjectId)>,
) -> Result<BlobOverlay, String> {
    let Some(info_attr) = &rules.info_attributes else {
        return Ok(BlobOverlay::default());
    };

    let mut overlay_map: HashMap<gix::ObjectId, Arc<[u8]>> = HashMap::new();
    let root_key = BStr::new(b".gitattributes");
    let index_root_bytes = match lookup_id_mapping(id_mappings, root_key, case) {
        Some(oid) => read_index_blob(repo, &oid)?,
        None => Vec::new(),
    };

    // Project `info/attributes` onto every non-root `.gitattributes` in `id_mappings`
    // so nested layers cannot override `info/attributes` inside `gix::worktree::Stack`.
    for (path, oid) in id_mappings.iter_mut() {
        let p = path.as_bstr();
        let Some(slash_pos) = p.rfind_byte(b'/') else {
            continue;
        };
        if !is_gitattributes_path(p, case) {
            continue;
        }
        let dir_rel = p[..slash_pos].as_bstr();
        let projected = project_info_attributes_for_dir(&info_attr.bytes, dir_rel, case);
        if projected.is_empty() {
            continue;
        }
        let nested_bytes = read_index_blob(repo, oid)?;
        let combined = combine_root_and_info_attributes(&nested_bytes, &projected);
        let synth_oid =
            gix::objs::compute_hash(repo.object_hash(), gix::objs::Kind::Blob, &combined)
                .map_err(|e| format!("hash combined nested attributes: {e}"))?;
        overlay_map.insert(synth_oid, Arc::from(combined));
        *oid = synth_oid;
    }

    // Root `.gitattributes` carries both root rules/macros and `info/attributes`
    // rules/macros (so `info/attributes` macros override root, global, and builtin).
    let combined_root = combine_root_and_info_attributes(&index_root_bytes, &info_attr.bytes);
    let root_oid =
        gix::objs::compute_hash(repo.object_hash(), gix::objs::Kind::Blob, &combined_root)
            .map_err(|e| format!("hash combined root attributes: {e}"))?;
    overlay_map.insert(root_oid, Arc::from(combined_root));

    match id_mappings.binary_search_by(|(p, _)| p.as_bstr().cmp(root_key)) {
        Ok(idx) => id_mappings[idx].1 = root_oid,
        Err(pos) => id_mappings.insert(pos, (BString::from(".gitattributes"), root_oid)),
    }

    Ok(BlobOverlay::from_map(overlay_map))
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

/// Build a `gix::worktree::Stack` for `gix::status`'s `resource_cache` that
/// supplies preflighted ignore rules (`core.excludesFile` + `info/exclude` +
/// worktree/index `.gitignore`) while keeping the embedded attributes state
/// inert (actual regular-file attribute resolution runs lazily through
/// [`AttributesStack`] inside our `CompareBlobs` implementation).
pub(crate) fn build_status_excludes_resource_stack_with_workdir(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
    ignore_source: IgnoreSource,
    exclude_overrides: Option<gix::ignore::Search>,
    workdir: &Path,
) -> Result<gix::worktree::Stack, String> {
    let case = effective_case(repo);
    let ignore = assemble_ignore_state(repo, rules, exclude_overrides, ignore_source)?;
    let ignore_probe = State::IgnoreStack(ignore.clone());
    let id_mappings = ignore_probe.id_mappings_from_index(index, index.path_backing(), case);
    let attrs = gix::worktree::stack::state::Attributes::new(
        gix::attrs::Search::default(),
        None,
        AttrSource::IdMapping,
        gix::attrs::search::MetadataCollection::default(),
    );
    let state = State::AttributesAndIgnoreStack {
        attributes: attrs,
        ignore,
    };
    Ok(gix::worktree::Stack::new(
        workdir,
        state,
        case,
        Vec::with_capacity(512),
        id_mappings,
    ))
}

/// Build a lazy, Git-precedence [`AttributesStack`] consuming preflighted
/// global and `info/attributes` bytes without reopening them by path.
pub(crate) fn build_attributes_stack(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
    source: AttrSource,
) -> Result<AttributesStack, String> {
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
) -> Result<AttributesStack, String> {
    build_attributes_stack_inner(repo, rules, index, source, Some(workdir))
}

/// Build a `Send + Clone` [`AttributesStackSeed`] anchored to `workdir` so
/// worker threads (such as `gix::status`'s `CompareBlobs`) can construct a lazy
/// [`AttributesStack`] without eagerly opening nested directories.
pub(crate) fn build_attributes_stack_seed_with_workdir(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
    source: AttrSource,
    workdir: &Path,
) -> Result<AttributesStackSeed, String> {
    build_attributes_stack_seed_inner(repo, rules, index, source, Some(workdir))
}

fn build_attributes_stack_seed_inner(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
    source: AttrSource,
    workdir: Option<&Path>,
) -> Result<AttributesStackSeed, String> {
    let case = effective_case(repo);
    let probe_attrs = gix::worktree::stack::state::Attributes::new(
        gix::attrs::Search::default(),
        None,
        source,
        gix::attrs::search::MetadataCollection::default(),
    );
    let probe_state = State::AttributesStack(probe_attrs);
    let id_mappings = probe_state.id_mappings_from_index(index, index.path_backing(), case);

    let root_key = BStr::new(b".gitattributes");
    let read_index_root = || -> Result<Option<Vec<u8>>, String> {
        match lookup_id_mapping(&id_mappings, root_key, case) {
            Some(oid) => Ok(Some(read_index_blob(repo, &oid)?)),
            None => Ok(None),
        }
    };

    // Load ONLY root `.gitattributes` (never nested directories) before
    // `info/attributes` so macro definitions follow Git's exact precedence
    // (`builtin` < `system` < `core.attributesFile` < root `.gitattributes` <
    // `info/attributes`) before any caller initializes an `Outcome`.
    let root_bytes = match (source, workdir) {
        (AttrSource::IdMapping, _) | (_, None) => read_index_root()?,
        (AttrSource::WorktreeThenIdMapping, Some(wd)) => {
            match read_worktree_gitattributes_at(wd, &[])? {
                Some(wt_bytes) => Some(wt_bytes),
                None => read_index_root()?,
            }
        }
        (AttrSource::IdMappingThenWorktree, Some(wd)) => match read_index_root()? {
            Some(idx_bytes) => Some(idx_bytes),
            None => read_worktree_gitattributes_at(wd, &[])?,
        },
    };

    Ok(AttributesStackSeed {
        workdir: workdir.map(Path::to_path_buf),
        source,
        case,
        rules: Arc::new(rules.clone()),
        id_mappings: Arc::from(id_mappings),
        root_bytes: root_bytes.map(Arc::from),
    })
}

fn build_attributes_stack_inner(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
    source: AttrSource,
    workdir: Option<&Path>,
) -> Result<AttributesStack, String> {
    build_attributes_stack_seed_inner(repo, rules, index, source, workdir)?.build()
}

/// Build an in-memory `AttrSource::IdMapping` `gix::worktree::Stack` +
/// [`BlobOverlay`] for `gix` plumbing (`gix_merge::blob::Platform` and
/// `gix::diff::resource_cache`) that honors preflighted `info/attributes` with
/// Git precedence over nested `.gitattributes` without touching disk.
pub(crate) fn build_id_mapping_worktree_attributes_stack(
    repo: &gix::Repository,
    rules: &ValidatedInfoRules,
    index: &gix::index::State,
) -> Result<PreparedWorktreeAttributesStack, String> {
    let case = effective_case(repo);
    let (globals, mut collection) = assemble_attribute_globals(rules)?;
    let probe_attrs = gix::worktree::stack::state::Attributes::new(
        globals.clone(),
        None,
        AttrSource::IdMapping,
        collection.clone(),
    );
    let probe_state = State::AttributesStack(probe_attrs);
    let mut id_mappings = probe_state.id_mappings_from_index(index, index.path_backing(), case);
    let overlay = prepare_id_mapping_info_attributes_overlay(repo, rules, case, &mut id_mappings)?;

    // Pre-seed `collection` with root `.gitattributes` (+ `info/attributes`)
    // macros before returning the stack so callers like `gix_merge::blob::Platform::new`
    // that call `selected_attribute_matches` before the first `at_entry` observe
    // macro redefinitions (e.g. `[attr]binary -diff`) even when no new attribute
    // names are added to `collection`.
    let root_key = BStr::new(b".gitattributes");
    if let Some(root_oid) = lookup_id_mapping(&id_mappings, root_key, case) {
        let root_bytes = match overlay.get(root_oid.as_ref()) {
            Some(bytes) => bytes.to_vec(),
            None => read_index_blob(repo, &root_oid)?,
        };
        let mut seed_search = gix::attrs::Search::default();
        seed_search
            .add_patterns_buffer(
                &root_bytes,
                PathBuf::from(".gitattributes"),
                Some(Path::new("")),
                &mut collection,
                true,
            )
            .map_err(|e| format!("pre-seed root attributes collection: {e}"))?;
    }

    let attrs = gix::worktree::stack::state::Attributes::new(
        globals,
        None,
        AttrSource::IdMapping,
        collection,
    );
    let state = State::AttributesStack(attrs);
    let stack = gix::worktree::Stack::new(
        repo.workdir().unwrap_or_else(|| repo.git_dir()),
        state,
        case,
        Vec::with_capacity(512),
        id_mappings,
    );
    Ok(PreparedWorktreeAttributesStack { stack, overlay })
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
        let mut out =
            prep_id.selected_attribute_matches(["custom", "only-root", "only-global", "sub-attr"]);

        prep_id
            .at_entry(
                b"a.txt".as_bstr(),
                Some(EntryKind::Blob.into()),
                &opened.repo.objects,
            )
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
            .at_entry(
                b"x.dat".as_bstr(),
                Some(EntryKind::Blob.into()),
                &opened.repo.objects,
            )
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
            .at_entry(
                b"sub/b.txt".as_bstr(),
                Some(EntryKind::Blob.into()),
                &opened.repo.objects,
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
        let mut out_wt = prep_wt.selected_attribute_matches(["custom", "sub-attr"]);
        prep_wt
            .at_entry(
                b"sub/b.txt".as_bstr(),
                Some(EntryKind::Blob.into()),
                &opened.repo.objects,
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
        let mut out_fb = prep_fb.selected_attribute_matches(["custom", "sub-attr"]);
        prep_fb
            .at_entry(
                b"sub/b.txt".as_bstr(),
                Some(EntryKind::Blob.into()),
                &opened.repo.objects,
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

    #[test]
    fn info_attributes_matches_git_check_attr_for_conflicting_nested_rules_macros_and_unsets() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo_with_commit(&tmp);
        fs::create_dir_all(repo.join("sub/deep")).unwrap();
        fs::write(repo.join("sub/deep/c.txt"), "deep\n").unwrap();
        fs::write(repo.join("sub/x.mac"), "mac\n").unwrap();
        fs::write(repo.join("sub/y.bin"), "bin\n").unwrap();
        fs::write(repo.join("sub/deep/only.txt"), "only\n").unwrap();

        fs::write(
            repo.join(".gitattributes"),
            "[attr]m1 a=root b=root\n[attr]rmac r=from-root\n*.txt a=root c=root\n",
        )
        .unwrap();
        fs::write(
            repo.join("sub/.gitattributes"),
            "*.txt a=sub b=sub c=sub d=sub r=from-sub\n*.mac m1\n*.bin binary\n",
        )
        .unwrap();
        fs::write(
            repo.join("sub/deep/.gitattributes"),
            "*.txt d=deep e=deep\n",
        )
        .unwrap();
        crate::test_git::run_git(&repo, &["add", "."]);
        crate::test_git::run_git(&repo, &["commit", "-m", "nested attrs"]);

        fs::write(
            repo.join(".git/info/attributes"),
            concat!(
                "[attr]m1 a=info-m1\n",
                "[attr]m2 e=info-m2\n",
                "*.txt a=info -b !c\n",
                "sub/deep/*.txt d=deep-info\n",
                "sub/**/only.txt rmac m2\n",
                "*.bin -binary\n",
            ),
        )
        .unwrap();

        let paths = [
            "a.txt",
            "sub/b.txt",
            "sub/deep/c.txt",
            "sub/deep/only.txt",
            "sub/x.mac",
            "sub/y.bin",
        ];
        let attrs = [
            "a", "b", "c", "d", "e", "r", "m1", "m2", "rmac", "binary", "text", "diff", "merge",
        ];

        // Collect ground-truth from `git check-attr` BEFORE removing info/attributes.
        let mut git_expected: HashMap<(&str, String), String> = HashMap::new();
        for &p in &paths {
            let mut args = vec!["check-attr"];
            args.extend(attrs.iter().copied());
            args.push("--");
            args.push(p);
            let out = crate::test_git::run_git(&repo, &args);
            for line in out.lines() {
                let mut parts = line.splitn(3, ": ");
                let _path = parts.next().unwrap();
                let attr = parts.next().unwrap().to_string();
                let state = parts.next().unwrap().trim().to_string();
                git_expected.insert((p, attr), state);
            }
        }

        let opened = open_fail_closed(&repo, &clean_env(), &OpenHooks::default()).unwrap();
        // Remove info/attributes after open to prove zero pathname reload.
        fs::remove_file(repo.join(".git/info/attributes")).unwrap();
        let index = opened.repo.open_index().unwrap();

        let format_state = |state: gix::attrs::StateRef<'_>| -> String {
            match state {
                gix::attrs::StateRef::Set => "set".to_string(),
                gix::attrs::StateRef::Unset => "unset".to_string(),
                gix::attrs::StateRef::Unspecified => "unspecified".to_string(),
                gix::attrs::StateRef::Value(v) => v.as_bstr().to_str_lossy().into_owned(),
            }
        };

        // Verify all three stacks: direct IdMapping, direct WorktreeThenIdMapping,
        // and the gix::worktree::Stack IdMapping overlay used by gix_merge/gix_diff.
        for source in [AttrSource::IdMapping, AttrSource::WorktreeThenIdMapping] {
            let mut stack =
                build_attributes_stack(&opened.repo, &opened.info_rules, &index, source).unwrap();
            let mut out = stack.selected_attribute_matches(attrs);
            for &p in &paths {
                stack
                    .at_entry(
                        p.as_bytes().as_bstr(),
                        Some(EntryKind::Blob.into()),
                        &opened.repo.objects,
                    )
                    .unwrap()
                    .matching_attributes(&mut out);
                for (attr, m) in attrs.iter().zip(out.iter_selected()) {
                    assert_eq!(
                        format_state(m.assignment.state),
                        git_expected[&(p, (*attr).to_string())],
                        "mismatch for source={source:?} path={p} attr={attr}"
                    );
                }
            }
        }

        let mut gix_prep =
            build_id_mapping_worktree_attributes_stack(&opened.repo, &opened.info_rules, &index)
                .unwrap();
        let gix_objs = gix_prep.objects(&opened.repo);
        let mut gix_out = gix_prep.stack.selected_attribute_matches(attrs);
        for &p in &paths {
            gix_prep
                .stack
                .at_entry(
                    p.as_bytes().as_bstr(),
                    Some(EntryKind::Blob.into()),
                    &gix_objs,
                )
                .unwrap()
                .matching_attributes(&mut gix_out);
            for (attr, m) in attrs.iter().zip(gix_out.iter_selected()) {
                assert_eq!(
                    format_state(m.assignment.state),
                    git_expected[&(p, (*attr).to_string())],
                    "mismatch for gix IdMapping overlay path={p} attr={attr}"
                );
            }
        }
    }

    #[test]
    fn worktree_attributes_stack_is_lazy_and_fails_closed_only_on_queried_unreadable_dir() {
        if crate::test_common::skip_if_root(
            "worktree_attributes_stack_is_lazy_and_fails_closed_only_on_queried_unreadable_dir",
        ) {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let mut perms = crate::test_common::PermissionsGuard::new();
        let repo = init_repo_with_commit(&tmp);
        fs::create_dir(repo.join("unrelated")).unwrap();
        fs::write(repo.join("unrelated/.gitattributes"), "*.txt x=1\n").unwrap();
        fs::write(repo.join("unrelated/u.txt"), "u\n").unwrap();
        crate::test_git::run_git(&repo, &["add", "."]);
        crate::test_git::run_git(&repo, &["commit", "-m", "add unrelated"]);

        fs::write(repo.join(".git/info/attributes"), "*.txt custom=info\n").unwrap();
        let opened = open_fail_closed(&repo, &clean_env(), &OpenHooks::default()).unwrap();
        fs::remove_file(repo.join(".git/info/attributes")).unwrap();

        let unrelated_dir = repo.join("unrelated");
        perms.set_mode(&unrelated_dir, 0o000, 0o755);

        let index = opened.repo.open_index().unwrap();
        let mut stack = build_attributes_stack(
            &opened.repo,
            &opened.info_rules,
            &index,
            AttrSource::WorktreeThenIdMapping,
        )
        .expect("building WorktreeThenIdMapping stack must not eagerly open unrelated dirs");

        // Querying `sub/b.txt` must succeed without touching `unrelated/`.
        let mut out = stack.attribute_matches();
        stack
            .at_entry(
                b"sub/b.txt".as_bstr(),
                Some(EntryKind::Blob.into()),
                &opened.repo.objects,
            )
            .expect("querying unrelated path sub/b.txt must succeed")
            .matching_attributes(&mut out);

        // Querying `unrelated/u.txt` itself must fail closed on the unreadable directory.
        let err = stack
            .at_entry(
                b"unrelated/u.txt".as_bstr(),
                Some(EntryKind::Blob.into()),
                &opened.repo.objects,
            )
            .err()
            .expect("querying path under unreadable dir must fail closed");
        perms.restore_now(&unrelated_dir);
        // macOS `O_SEARCH` fails with `EACCES` when opening `unrelated/`, while Linux `O_PATH`
        // opens `unrelated/` and fails with `EACCES` on the subsequent `openat` of `.gitattributes`.
        assert!(
            (err.contains("cannot inspect Git .gitattributes directory")
                || err.contains("cannot read Git .gitattributes file"))
                && err.contains("unrelated/.gitattributes"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn info_attributes_redefines_builtin_binary_macro_without_new_attr_names() {
        let tmp = TempDir::new().unwrap();
        let repo = init_repo_with_commit(&tmp);
        fs::write(repo.join("sub/.gitattributes"), "*.bin binary\n").unwrap();
        fs::write(repo.join("sub/data.bin"), "abc\n").unwrap();
        crate::test_git::run_git(&repo, &["add", "."]);
        crate::test_git::run_git(&repo, &["commit", "-m", "add bin rule"]);

        // Redefine builtin `binary` using only attribute names already in `collection`
        // (`binary`, `diff`, `merge`, `text`).
        fs::write(repo.join(".git/info/attributes"), "[attr]binary -diff\n").unwrap();

        let git_out = crate::test_git::run_git(
            &repo,
            &[
                "check-attr",
                "binary",
                "diff",
                "merge",
                "text",
                "--",
                "sub/data.bin",
            ],
        );
        let expected: Vec<String> = git_out
            .lines()
            .map(|l| l.splitn(3, ": ").nth(2).unwrap().trim().to_string())
            .collect();
        assert_eq!(expected, vec!["set", "unset", "unspecified", "unspecified"]);

        let opened = open_fail_closed(&repo, &clean_env(), &OpenHooks::default()).unwrap();
        fs::remove_file(repo.join(".git/info/attributes")).unwrap();
        let index = opened.repo.open_index().unwrap();

        let format_state = |state: gix::attrs::StateRef<'_>| -> String {
            match state {
                gix::attrs::StateRef::Set => "set".to_string(),
                gix::attrs::StateRef::Unset => "unset".to_string(),
                gix::attrs::StateRef::Unspecified => "unspecified".to_string(),
                gix::attrs::StateRef::Value(v) => v.as_bstr().to_str_lossy().into_owned(),
            }
        };

        // Initialize `selected_attribute_matches` BEFORE the first `at_entry`
        // (matching `gix_merge::blob::Platform::new`).
        let mut stack = build_attributes_stack(
            &opened.repo,
            &opened.info_rules,
            &index,
            AttrSource::IdMapping,
        )
        .unwrap();
        let mut out = stack.selected_attribute_matches(["binary", "diff", "merge", "text"]);
        stack
            .at_entry(
                b"sub/data.bin".as_bstr(),
                Some(EntryKind::Blob.into()),
                &opened.repo.objects,
            )
            .unwrap()
            .matching_attributes(&mut out);
        let actual: Vec<String> = out
            .iter_selected()
            .map(|m| format_state(m.assignment.state))
            .collect();
        assert_eq!(actual, expected);

        let mut gix_prep =
            build_id_mapping_worktree_attributes_stack(&opened.repo, &opened.info_rules, &index)
                .unwrap();
        let gix_objs = gix_prep.objects(&opened.repo);
        let mut gix_out = gix_prep
            .stack
            .selected_attribute_matches(["binary", "diff", "merge", "text"]);
        gix_prep
            .stack
            .at_entry(
                b"sub/data.bin".as_bstr(),
                Some(EntryKind::Blob.into()),
                &gix_objs,
            )
            .unwrap()
            .matching_attributes(&mut gix_out);
        let gix_actual: Vec<String> = gix_out
            .iter_selected()
            .map(|m| format_state(m.assignment.state))
            .collect();
        assert_eq!(gix_actual, expected);
    }
}
