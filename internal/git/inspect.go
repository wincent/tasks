package git

/*
#include <git2.h>
#include <stdlib.h>

static int task_status_paths(git_status_list **out, git_repository *repo,
                             int ignored, char **paths, size_t count) {
    git_status_options options = GIT_STATUS_OPTIONS_INIT;
    options.show = GIT_STATUS_SHOW_INDEX_AND_WORKDIR;
    options.flags = GIT_STATUS_OPT_INCLUDE_UNTRACKED |
        GIT_STATUS_OPT_RECURSE_UNTRACKED_DIRS | GIT_STATUS_OPT_NO_REFRESH |
        GIT_STATUS_OPT_INCLUDE_UNREADABLE;
    if (ignored) options.flags |= GIT_STATUS_OPT_INCLUDE_IGNORED |
        GIT_STATUS_OPT_RECURSE_IGNORED_DIRS;
    if (count > 0) {
        options.flags |= GIT_STATUS_OPT_DISABLE_PATHSPEC_MATCH;
        options.pathspec.strings = paths;
        options.pathspec.count = count;
    }
    return git_status_list_new(out, repo, &options);
}
*/
import "C"

import (
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"unsafe"
)

// Head reports both the checked-out branch and resolved commit. An unborn
// branch has a name and zero ID; a detached HEAD has an ID and empty branch.
// Symbolic branch aliases are rejected, not silently treated as their targets.
type Head struct {
	Branch string
	ID     ID
}

func (r *Repository) Head() (Head, error) {
	var result Head
	err := r.call("read HEAD", func(repo *C.git_repository) error {
		var err error
		result, err = readHead(repo)
		return err
	})
	return result, err
}

func readHead(repo *C.git_repository) (Head, error) {
	var result Head
	head, err := lookup(repo, "HEAD")
	if err != nil {
		return result, err
	}
	if head.Symbolic == "" {
		result.ID = head.ID
	} else {
		if !strings.HasPrefix(head.Symbolic, "refs/heads/") {
			return result, fmt.Errorf("HEAD refers to a non-branch reference: %s", head.Symbolic)
		}
		result.Branch = head.Symbolic
		target, err := lookup(repo, result.Branch)
		if HasCode(err, NotFound) {
			return result, nil
		}
		if err != nil {
			return result, err
		}
		if target.Symbolic != "" {
			return result, fmt.Errorf("HEAD branch is symbolic: %s", result.Branch)
		}
		result.ID = target.ID
	}
	id := nativeID(result.ID)
	var commit *C.git_commit
	if err := nativeError("resolve HEAD commit", C.git_commit_lookup(&commit, repo, &id)); err != nil {
		return result, err
	}
	C.git_commit_free(commit)
	return result, nil
}

// ResolveCommit accepts Git revision expressions, but never command-line
// options. It peels annotated tags and refuses non-commit objects.
func (r *Repository) ResolveCommit(revision string) (ID, error) {
	var result ID
	err := r.call("resolve commit", func(repo *C.git_repository) error {
		name, err := cstring(revision)
		if err != nil {
			return err
		}
		defer free(name)
		var object, commit *C.git_object
		if err := nativeError("parse revision", C.git_revparse_single(&object, repo, name)); err != nil {
			return err
		}
		defer C.git_object_free(object)
		if err := nativeError("peel commit", C.git_object_peel(&commit, object, C.GIT_OBJECT_COMMIT)); err != nil {
			return err
		}
		defer C.git_object_free(commit)
		result = objectID(C.git_object_id(commit))
		return nil
	})
	return result, err
}

// referenceGlob turns a literal reference prefix into a libgit2 wildmatch glob.
// It escapes glob metacharacters so prefixes are matched literally, and limits
// libgit2's loose-ref directory shortcut to canonical top-level namespaces so
// case-insensitive filesystems still enumerate user-named ref directories with
// their true on-disk casing.
func referenceGlob(prefix string) string {
	namespace := ""
	for _, root := range []string{"refs/heads/", "refs/tags/", "refs/remotes/", "refs/notes/", "refs/"} {
		if strings.HasPrefix(prefix, root) {
			namespace = root
			break
		}
	}
	rest := prefix[len(namespace):]
	var b strings.Builder
	b.Grow(len(prefix) + 4)
	b.WriteString(namespace)
	escapeFirst := strings.ContainsRune(rest, '/')
	for i := 0; i < len(rest); i++ {
		c := rest[i]
		if (i == 0 && escapeFirst) || c == '*' || c == '?' || c == '[' || c == ']' || c == '\\' {
			b.WriteByte('\\')
		}
		b.WriteByte(c)
	}
	b.WriteByte('*')
	return b.String()
}

// References returns an independent, freshly enumerated snapshot. Prefixes
// are literal: "refs/heads/main" also matches "refs/heads/main-extra".
func (r *Repository) References(prefix string) (map[string]Reference, error) {
	result := make(map[string]Reference)
	if strings.ContainsRune(prefix, 0) {
		return result, nil
	}
	err := r.call("list references", func(repo *C.git_repository) error {
		var iterator *C.git_reference_iterator
		if prefix == "" {
			if err := nativeError("create reference iterator", C.git_reference_iterator_new(&iterator, repo)); err != nil {
				return err
			}
		} else {
			glob, err := cstring(referenceGlob(prefix))
			if err != nil {
				return err
			}
			defer free(glob)
			if err := nativeError("create reference iterator", C.git_reference_iterator_glob_new(&iterator, repo, glob)); err != nil {
				return err
			}
		}
		defer C.git_reference_iterator_free(iterator)
		for {
			var ref *C.git_reference
			code := C.git_reference_next(&ref, iterator)
			if code == C.GIT_ITEROVER {
				return nil
			}
			if err := nativeError("iterate references", code); err != nil {
				return err
			}
			name := C.GoString(C.git_reference_name(ref))
			if strings.HasPrefix(name, prefix) {
				value := Reference{}
				if C.git_reference_type(ref) == C.GIT_REFERENCE_SYMBOLIC {
					value.Symbolic = C.GoString(C.git_reference_symbolic_target(ref))
				} else {
					value.ID = objectID(C.git_reference_target(ref))
				}
				result[name] = value
			}
			C.git_reference_free(ref)
		}
	})
	return result, err
}

// MergeBases returns all best common ancestors, including criss-cross merges.
// An empty result means independent histories; missing objects remain errors.
func (r *Repository) MergeBases(a, b ID) ([]ID, error) {
	var result []ID
	err := r.callNative("find merge bases", false, func(repo *C.git_repository) error {
		left, right := nativeID(a), nativeID(b)
		// ENOTFOUND can mean either unrelated histories or a missing object.
		for _, id := range []*C.git_oid{&left, &right} {
			var commit *C.git_commit
			if err := nativeError("lookup merge input", C.git_commit_lookup(&commit, repo, id)); err != nil {
				return err
			}
			C.git_commit_free(commit)
		}
		var ids C.git_oidarray
		defer C.git_oidarray_dispose(&ids)
		code := C.git_merge_bases(&ids, repo, &left, &right)
		if code == C.GIT_ENOTFOUND {
			return nil
		}
		if err := nativeError("find merge bases", code); err != nil {
			return err
		}
		if ids.count > 0 {
			result = make([]ID, 0, int(ids.count))
			for _, id := range unsafe.Slice(ids.ids, int(ids.count)) {
				result = append(result, objectID(&id))
			}
		}
		return nil
	})
	return result, err
}

func commitTree(repo *C.git_repository, revision ID) (*C.git_tree, error) {
	id := nativeID(revision)
	var commit *C.git_commit
	if err := nativeError("lookup commit", C.git_commit_lookup(&commit, repo, &id)); err != nil {
		return nil, err
	}
	defer C.git_commit_free(commit)
	var tree *C.git_tree
	if err := nativeError("read commit tree", C.git_commit_tree(&tree, commit)); err != nil {
		return nil, err
	}
	return tree, nil
}

func treeEntries(tree *C.git_tree) []TreeEntry {
	count := C.git_tree_entrycount(tree)
	result := make([]TreeEntry, 0, int(count))
	for i := C.size_t(0); i < count; i++ {
		entry := C.git_tree_entry_byindex(tree, i)
		result = append(result, TreeEntry{
			Name: C.GoString(C.git_tree_entry_name(entry)),
			ID:   objectID(C.git_tree_entry_id(entry)),
			Mode: uint32(C.git_tree_entry_filemode_raw(entry)),
		})
	}
	return result
}

// Tree returns root entries of a commit, without touching its checkout/index.
func (r *Repository) Tree(revision ID) ([]TreeEntry, error) {
	var result []TreeEntry
	err := r.callNative("read tree", false, func(repo *C.git_repository) error {
		tree, err := commitTree(repo, revision)
		if err != nil {
			return err
		}
		defer C.git_tree_free(tree)
		result = treeEntries(tree)
		return nil
	})
	return result, err
}

func lookupTreeEntry(repo *C.git_repository, revision ID, path string) (TreeEntry, error) {
	tree, err := commitTree(repo, revision)
	if err != nil {
		return TreeEntry{}, err
	}
	defer C.git_tree_free(tree)
	name, _ := cstring(path)
	defer free(name)
	var entry *C.git_tree_entry
	if err := nativeError("lookup tree path", C.git_tree_entry_bypath(&entry, tree, name)); err != nil {
		return TreeEntry{}, err
	}
	defer C.git_tree_entry_free(entry)
	return TreeEntry{Name: path, ID: objectID(C.git_tree_entry_id(entry)), Mode: uint32(C.git_tree_entry_filemode_raw(entry))}, nil
}

// TreeAt returns the immediate entries of a literal directory in a commit.
func (r *Repository) TreeAt(revision ID, path string) ([]TreeEntry, error) {
	if err := literalPath(path); err != nil {
		return nil, err
	}
	var result []TreeEntry
	err := r.callNative("read subtree", false, func(repo *C.git_repository) error {
		entry, err := lookupTreeEntry(repo, revision, path)
		if err != nil {
			return err
		}
		if entry.Mode != 0040000 {
			return fmt.Errorf("expected a directory in the committed tree: %q", path)
		}
		var tree *C.git_tree
		id := nativeID(entry.ID)
		if err := nativeError("lookup subtree", C.git_tree_lookup(&tree, repo, &id)); err != nil {
			return err
		}
		defer C.git_tree_free(tree)
		result = treeEntries(tree)
		return nil
	})
	return result, err
}

func literalPath(path string) error {
	if path == "" || strings.ContainsRune(path, 0) || strings.HasPrefix(path, "/") {
		return fmt.Errorf("expected a literal repository-relative path: %q", path)
	}
	for _, part := range strings.Split(path, "/") {
		if part == "" || part == "." || part == ".." || strings.EqualFold(part, ".git") {
			return fmt.Errorf("unsafe repository-relative path: %q", path)
		}
	}
	return nil
}

// Entry reads one literal path at a commit; no revision/pathspec parsing is
// applied to path, and symlinks are entries, never followed on the filesystem.
func (r *Repository) Entry(revision ID, path string) (TreeEntry, error) {
	var result TreeEntry
	if err := literalPath(path); err != nil {
		return result, err
	}
	err := r.callNative("read tree entry", false, func(repo *C.git_repository) error {
		var err error
		result, err = lookupTreeEntry(repo, revision, path)
		return err
	})
	return result, err
}

// Blob returns uninterpreted object bytes (no filters, text decoding or CRLF
// conversion), for metadata and revision-pinned completion evidence.
func (r *Repository) Blob(id ID) ([]byte, error) {
	var result []byte
	err := r.callNative("read blob", false, func(repo *C.git_repository) error {
		native := nativeID(id)
		var blob *C.git_blob
		if err := nativeError("lookup blob", C.git_blob_lookup(&blob, repo, &native)); err != nil {
			return err
		}
		defer C.git_blob_free(blob)
		data, err := copyNativeBytes(C.git_blob_rawcontent(blob), uint64(C.git_blob_rawsize(blob)), "blob")
		if err != nil {
			return err
		}
		result = data
		return nil
	})
	return result, err
}

// Status flags keep index changes separate from worktree changes. Renames are
// deliberately not coalesced: both literal paths must be protected by callers.
type Status uint32

const (
	IndexNew           Status = C.GIT_STATUS_INDEX_NEW
	IndexModified      Status = C.GIT_STATUS_INDEX_MODIFIED
	IndexDeleted       Status = C.GIT_STATUS_INDEX_DELETED
	IndexRenamed       Status = C.GIT_STATUS_INDEX_RENAMED
	IndexTypeChange    Status = C.GIT_STATUS_INDEX_TYPECHANGE
	WorktreeNew        Status = C.GIT_STATUS_WT_NEW
	WorktreeModified   Status = C.GIT_STATUS_WT_MODIFIED
	WorktreeDeleted    Status = C.GIT_STATUS_WT_DELETED
	WorktreeTypeChange Status = C.GIT_STATUS_WT_TYPECHANGE
	WorktreeRenamed    Status = C.GIT_STATUS_WT_RENAMED
	WorktreeUnreadable Status = C.GIT_STATUS_WT_UNREADABLE
	Ignored            Status = C.GIT_STATUS_IGNORED
	Conflicted         Status = C.GIT_STATUS_CONFLICTED
)

type Change struct {
	Path   string
	Status Status
}

// DescribeChanges names the actual status categories, with bounded path samples.
func DescribeChanges(changes []Change) string {
	groups := []struct {
		name string
		mask Status
	}{
		{"conflicted", Conflicted},
		{"staged", IndexNew | IndexModified | IndexDeleted | IndexRenamed | IndexTypeChange},
		{"unstaged", WorktreeModified | WorktreeDeleted | WorktreeTypeChange | WorktreeRenamed},
		{"untracked", WorktreeNew},
		{"unreadable", WorktreeUnreadable},
		{"ignored", Ignored},
	}
	parts := []string{}
	for _, group := range groups {
		count := 0
		paths := []string{}
		for _, change := range changes {
			if change.Status&group.mask == 0 {
				continue
			}
			count++
			if len(paths) < 3 {
				paths = append(paths, fmt.Sprintf("%q", change.Path))
			}
		}
		if count > 0 {
			if count > len(paths) {
				paths = append(paths, fmt.Sprintf("and %d more", count-len(paths)))
			}
			parts = append(parts, fmt.Sprintf("%d %s (%s)", count, group.name, strings.Join(paths, ", ")))
		}
	}
	if len(parts) == 0 && len(changes) != 0 {
		return fmt.Sprintf("%d changes with unknown status", len(changes))
	}
	return strings.Join(parts, "; ")
}

// libgit2 1.9 can omit unreadable directories even with INCLUDE_UNREADABLE.
// Check directory access independently so an incomplete scan cannot report a
// clean checkout. Ignore rules may skip untracked trees, never tracked paths.
func readableDirectories(repo *C.git_repository, index *C.git_index, includeIgnored bool) error {
	root := C.GoString(C.git_repository_workdir(repo))
	var tracked map[string]bool
	if !includeIgnored {
		tracked = make(map[string]bool)
		count := C.git_index_entrycount(index)
		for i := C.size_t(0); i < count; i++ {
			entry := C.git_index_get_byindex(index, i)
			for parent := filepath.Dir(C.GoString(entry.path)); parent != "." && parent != string(filepath.Separator); parent = filepath.Dir(parent) {
				if tracked[parent] {
					break
				}
				tracked[parent] = true
			}
		}
	}
	var visit func(string) error
	visit = func(relative string) error {
		entries, err := os.ReadDir(filepath.Join(root, relative))
		if err != nil {
			return fmt.Errorf("inspect worktree directories: %w", err)
		}
		for _, entry := range entries {
			if !entry.IsDir() || entry.Name() == ".git" {
				continue
			}
			path := filepath.Join(relative, entry.Name())
			if !includeIgnored && !tracked[path] {
				name, err := cstring(filepath.ToSlash(path) + "/")
				if err != nil {
					return err
				}
				var ignored C.int
				code := C.git_ignore_path_is_ignored(&ignored, repo, name)
				free(name)
				if err := nativeError("check directory ignore rules", code); err != nil {
					return err
				}
				if ignored != 0 {
					continue
				}
			}
			if err := visit(path); err != nil {
				return err
			}
		}
		return nil
	}
	return visit("")
}

func checkDirectoryReadable(path string) error {
	clean := filepath.Clean(path)
	f, err := os.Open(clean)
	if err != nil {
		return fmt.Errorf("inspect worktree directories: %w", err)
	}
	_, readErr := f.Readdirnames(1)
	closeErr := f.Close()
	if readErr != nil && !errors.Is(readErr, io.EOF) {
		return fmt.Errorf("inspect worktree directories: %w", readErr)
	}
	if closeErr != nil {
		return fmt.Errorf("inspect worktree directories: %w", closeErr)
	}
	dot := clean + string(filepath.Separator) + "."
	if strings.HasSuffix(clean, string(filepath.Separator)) {
		dot = clean + "."
	}
	if _, err := os.Lstat(dot); err != nil {
		return fmt.Errorf("inspect worktree directories: %w", err)
	}
	return nil
}

func directoryHasTrackedEntries(index *C.git_index, slashDir string) (bool, error) {
	prefix, err := cstring(slashDir + "/")
	if err != nil {
		return false, err
	}
	defer free(prefix)
	code := C.git_index_find_prefix(nil, index, prefix)
	if code == 0 {
		return true, nil
	}
	if code == C.GIT_ENOTFOUND {
		return false, nil
	}
	return false, nativeError("check tracked directory prefix", code)
}

func directoryIsIgnored(repo *C.git_repository, slashDir string) (bool, error) {
	name, err := cstring(slashDir + "/")
	if err != nil {
		return false, err
	}
	defer free(name)
	var ignored C.int
	code := C.git_ignore_path_is_ignored(&ignored, repo, name)
	if err := nativeError("check directory ignore rules", code); err != nil {
		return false, err
	}
	return ignored != 0, nil
}

func readablePathDirectories(repo *C.git_repository, index *C.git_index, paths []string, includeIgnored bool) error {
	root := filepath.Clean(C.GoString(C.git_repository_workdir(repo)))
	if err := checkDirectoryReadable(root); err != nil {
		return err
	}
	checked := make(map[string]bool)
	recursed := make(map[string]bool)
	var visitSubtree func(slashDir string) error
	visitSubtree = func(slashDir string) error {
		if recursed[slashDir] {
			return nil
		}
		recursed[slashDir] = true
		full := filepath.Join(root, filepath.FromSlash(slashDir))
		if err := checkDirectoryReadable(full); err != nil {
			return err
		}
		entries, err := os.ReadDir(full)
		if err != nil {
			return fmt.Errorf("inspect worktree directories: %w", err)
		}
		for _, entry := range entries {
			if !entry.IsDir() || entry.Name() == ".git" {
				continue
			}
			child := slashDir + "/" + entry.Name()
			if !includeIgnored {
				tracked, err := directoryHasTrackedEntries(index, child)
				if err != nil {
					return err
				}
				if !tracked {
					ignored, err := directoryIsIgnored(repo, child)
					if err != nil {
						return err
					}
					if ignored {
						continue
					}
				}
			}
			if err := visitSubtree(child); err != nil {
				return err
			}
		}
		return nil
	}

	for _, p := range paths {
		parts := strings.Split(p, "/")
		skipped := false
		for i := 0; i < len(parts)-1; i++ {
			dir := strings.Join(parts[:i+1], "/")
			if ok, seen := checked[dir]; seen {
				if !ok {
					skipped = true
					break
				}
				continue
			}
			full := filepath.Join(root, filepath.FromSlash(dir))
			info, err := os.Lstat(full)
			if errors.Is(err, os.ErrNotExist) {
				checked[dir] = false
				skipped = true
				break
			}
			if err != nil {
				return fmt.Errorf("inspect worktree directories: %w", err)
			}
			if !info.IsDir() {
				checked[dir] = false
				skipped = true
				break
			}
			if !includeIgnored {
				tracked, err := directoryHasTrackedEntries(index, dir)
				if err != nil {
					return err
				}
				if !tracked {
					ignored, err := directoryIsIgnored(repo, dir)
					if err != nil {
						return err
					}
					if ignored {
						checked[dir] = false
						skipped = true
						break
					}
				}
			}
			if err := checkDirectoryReadable(full); err != nil {
				return err
			}
			checked[dir] = true
		}
		if skipped {
			continue
		}
		full := filepath.Join(root, filepath.FromSlash(p))
		info, err := os.Lstat(full)
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return fmt.Errorf("inspect worktree directories: %w", err)
		}
		if !info.IsDir() {
			continue
		}
		if !includeIgnored {
			tracked, err := directoryHasTrackedEntries(index, p)
			if err != nil {
				return err
			}
			if !tracked {
				ignored, err := directoryIsIgnored(repo, p)
				if err != nil {
					return err
				}
				if ignored {
					continue
				}
			}
		}
		if err := visitSubtree(p); err != nil {
			return err
		}
	}
	return nil
}

func deduplicateLiteralPaths(paths []string) ([]string, error) {
	seen := make(map[string]bool, len(paths))
	unique := make([]string, 0, len(paths))
	for _, path := range paths {
		if err := literalPath(path); err != nil {
			return nil, err
		}
		if seen[path] {
			continue
		}
		seen[path] = true
		unique = append(unique, path)
	}
	return unique, nil
}

func statusWithIndex(repo *C.git_repository, index *C.git_index, paths []string, includeIgnored bool) ([]Change, error) {
	var flags C.int
	if includeIgnored {
		flags = 1
	}
	var cPaths **C.char
	var cCount C.size_t
	if len(paths) > 0 {
		array := C.calloc(C.size_t(len(paths)), C.size_t(unsafe.Sizeof((*C.char)(nil))))
		if array == nil {
			return nil, errors.New("allocate status paths")
		}
		defer C.free(array)
		pointers := unsafe.Slice((**C.char)(array), len(paths))
		defer func() {
			for _, ptr := range pointers {
				if ptr != nil {
					free(ptr)
				}
			}
		}()
		for i, path := range paths {
			p, err := cstring(path)
			if err != nil {
				return nil, err
			}
			pointers[i] = p
		}
		cPaths = (**C.char)(array)
		cCount = C.size_t(len(paths))
	}
	var list *C.git_status_list
	if err := nativeError("read status", C.task_status_paths(&list, repo, flags, cPaths, cCount)); err != nil {
		return nil, err
	}
	defer C.git_status_list_free(list)
	count := C.git_status_list_entrycount(list)
	var result []Change
	if count > 0 {
		result = make([]Change, 0, int(count))
		workdir := C.GoString(C.git_repository_workdir(repo))
		for i := C.size_t(0); i < count; i++ {
			entry := C.git_status_byindex(list, i)
			delta := entry.index_to_workdir
			if delta == nil {
				delta = entry.head_to_index
			}
			if delta == nil {
				return nil, errors.New("status entry has no path")
			}
			path := C.GoString(delta.old_file.path)
			status := Status(entry.status)
			tracked := C.git_index_get_bypath(index, delta.old_file.path, 0)
			if tracked != nil && tracked.flags_extended&C.GIT_INDEX_ENTRY_SKIP_WORKTREE != 0 {
				if _, err := os.Lstat(filepath.Join(workdir, filepath.FromSlash(path))); errors.Is(err, os.ErrNotExist) {
					// Absence is intentional, but staged deltas remain visible.
					status &^= WorktreeDeleted
				}
			}
			if status != 0 {
				result = append(result, Change{Path: path, Status: status})
			}
		}
	}
	return result, nil
}

// Status never refreshes/writes the real index, including on read-only query
// paths. A fresh index read avoids cached state on a long-lived native handle.
func (r *Repository) Status(includeIgnored bool) ([]Change, error) {
	var result []Change
	err := r.call("read status", func(repo *C.git_repository) error {
		if err := validateRepositoryIndex(repo); err != nil {
			return err
		}
		restore := encodingComparison(repo)
		defer restore()
		var index *C.git_index
		if err := nativeError("open status index", C.git_repository_index(&index, repo)); err != nil {
			return err
		}
		defer C.git_index_free(index)
		if err := nativeError("refresh status index", C.git_index_read(index, 1)); err != nil {
			return err
		}
		var err error
		result, err = statusWithIndex(repo, index, nil, includeIgnored)
		if err != nil {
			return err
		}
		return readableDirectories(repo, index, includeIgnored)
	})
	return result, err
}

// StatusPaths inspects worktree and index status scoped to literal repository-
// relative paths (or literal directory prefixes), checking directory
// readability only along parent directories of the requested paths and any
// requested directory subtrees. An empty slice returns nil without scanning.
func (r *Repository) StatusPaths(paths []string, includeIgnored bool) ([]Change, error) {
	if len(paths) == 0 {
		return nil, nil
	}
	unique, err := deduplicateLiteralPaths(paths)
	if err != nil {
		return nil, err
	}
	var result []Change
	err = r.call("read status", func(repo *C.git_repository) error {
		if err := validateRepositoryIndex(repo); err != nil {
			return err
		}
		restore := encodingComparison(repo)
		defer restore()
		var index *C.git_index
		if err := nativeError("open status index", C.git_repository_index(&index, repo)); err != nil {
			return err
		}
		defer C.git_index_free(index)
		if err := nativeError("refresh status index", C.git_index_read(index, 1)); err != nil {
			return err
		}
		var err error
		result, err = statusWithIndex(repo, index, unique, includeIgnored)
		if err != nil {
			return err
		}
		return readablePathDirectories(repo, index, unique, includeIgnored)
	})
	return result, err
}

// StatusAndIndexFlags inspects status and safety-relevant index flags
// (AssumeValid, SkipWorktree, IntentToAdd, or conflict stages) scoped to
// literal repository-relative paths in a single refreshed index pass.
func (r *Repository) StatusAndIndexFlags(paths []string, includeIgnored bool) ([]Change, []IndexEntry, error) {
	if len(paths) == 0 {
		return nil, nil, nil
	}
	unique, err := deduplicateLiteralPaths(paths)
	if err != nil {
		return nil, nil, err
	}
	var changes []Change
	var flagged []IndexEntry
	err = r.call("read status and index flags", func(repo *C.git_repository) error {
		if err := validateRepositoryIndex(repo); err != nil {
			return err
		}
		restore := encodingComparison(repo)
		defer restore()
		var index *C.git_index
		if err := nativeError("open status index", C.git_repository_index(&index, repo)); err != nil {
			return err
		}
		defer C.git_index_free(index)
		if err := nativeError("refresh status index", C.git_index_read(index, 1)); err != nil {
			return err
		}
		var err error
		changes, err = statusWithIndex(repo, index, unique, includeIgnored)
		if err != nil {
			return err
		}
		if err := readablePathDirectories(repo, index, unique, includeIgnored); err != nil {
			return err
		}
		flagged, err = flaggedEntriesForPaths(index, unique)
		return err
	})
	return changes, flagged, err
}

// Config reads a fresh effective configuration snapshot. NotFound is distinct
// from a configured empty string. Callers choose their own fallback policy.
func (r *Repository) Config(key string) (string, error) {
	var result string
	err := r.call("read configuration", func(repo *C.git_repository) error {
		var config *C.git_config
		if err := nativeError("open configuration", C.git_repository_config_snapshot(&config, repo)); err != nil {
			return err
		}
		defer C.git_config_free(config)
		name, err := cstring(key)
		if err != nil {
			return err
		}
		defer free(name)
		var value *C.char
		if err := nativeError("read configuration value", C.git_config_get_string(&value, config, name)); err != nil {
			return err
		}
		result = C.GoString(value)
		return nil
	})
	return result, err
}

// SetLocalConfig updates only this repository's local configuration, never
// a user's system/global settings. libgit2 owns its config-file lock protocol.
func (r *Repository) SetLocalConfig(key, value string) error {
	return r.call("write local configuration", func(repo *C.git_repository) error {
		var effective, local *C.git_config
		if err := nativeError("open configuration", C.git_repository_config(&effective, repo)); err != nil {
			return err
		}
		defer C.git_config_free(effective)
		if err := nativeError("open local configuration", C.git_config_open_level(&local, effective, C.GIT_CONFIG_LEVEL_LOCAL)); err != nil {
			return err
		}
		defer C.git_config_free(local)
		name, err := cstring(key)
		if err != nil {
			return err
		}
		defer free(name)
		text, err := cstring(value)
		if err != nil {
			return err
		}
		defer free(text)
		return nativeError("set local configuration", C.git_config_set_string(local, name, text))
	})
}
