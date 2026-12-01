package git

/*
#include <git2.h>
#include <git2/sys/errors.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

static int task_status_paths(git_status_list **out, git_repository *repo,
                             int ignored, int literal, char **paths, size_t count) {
    git_status_options options = GIT_STATUS_OPTIONS_INIT;
    options.show = GIT_STATUS_SHOW_INDEX_AND_WORKDIR;
    options.flags = GIT_STATUS_OPT_INCLUDE_UNTRACKED |
        GIT_STATUS_OPT_RECURSE_UNTRACKED_DIRS | GIT_STATUS_OPT_NO_REFRESH |
        GIT_STATUS_OPT_INCLUDE_UNREADABLE;
    if (ignored) options.flags |= GIT_STATUS_OPT_INCLUDE_IGNORED |
        GIT_STATUS_OPT_RECURSE_IGNORED_DIRS;
    if (count > 0) {
        if (literal) {
            options.flags |= GIT_STATUS_OPT_DISABLE_PATHSPEC_MATCH;
        }
        options.pathspec.strings = paths;
        options.pathspec.count = count;
    }
    return git_status_list_new(out, repo, &options);
}

typedef struct {
    uint64_t hash;
    size_t offset; // 1-based byte offset in data (0 = empty)
    size_t len;
} task_dir_slot;

typedef struct {
    task_dir_slot *slots;
    size_t cap;
    size_t count;
    char *data;
    size_t data_len;
    size_t data_cap;
} task_tracked_dirs;

static uint64_t task_dir_fnv1a(const char *ptr, size_t len) {
    const unsigned char *p = (const unsigned char *)ptr;
    uint64_t h = 14695981039346656037ULL;
    for (size_t i = 0; i < len; i++) {
        h ^= (uint64_t)p[i];
        h *= 1099511628211ULL;
    }
    return h;
}

static void task_tracked_dirs_free(task_tracked_dirs *d) {
    free(d->slots);
    free(d->data);
    d->slots = NULL;
    d->data = NULL;
    d->cap = 0;
    d->count = 0;
    d->data_len = 0;
    d->data_cap = 0;
}

static int task_tracked_dirs_grow(task_tracked_dirs *d) {
    if (d->cap > SIZE_MAX / 2) {
        return -1;
    }
    size_t new_cap = d->cap ? d->cap * 2 : 64;
    if (new_cap > SIZE_MAX / sizeof(task_dir_slot)) {
        return -1;
    }
    task_dir_slot *new_slots = (task_dir_slot *)calloc(new_cap, sizeof(task_dir_slot));
    if (!new_slots) {
        return -1;
    }
    size_t mask = new_cap - 1;
    for (size_t i = 0; i < d->cap; i++) {
        if (d->slots[i].offset == 0) {
            continue;
        }
        size_t idx = (size_t)d->slots[i].hash & mask;
        while (new_slots[idx].offset != 0) {
            idx = (idx + 1) & mask;
        }
        new_slots[idx] = d->slots[i];
    }
    free(d->slots);
    d->slots = new_slots;
    d->cap = new_cap;
    return 0;
}

// Returns 1 if newly inserted, 0 if already present, -1 on OOM.
static int task_tracked_dirs_add(task_tracked_dirs *d, const char *ptr, size_t len) {
    if (d->cap == 0 || d->count + 1 > d->cap / 2) {
        if (task_tracked_dirs_grow(d) < 0) {
            return -1;
        }
    }
    uint64_t hash = task_dir_fnv1a(ptr, len);
    size_t mask = d->cap - 1;
    size_t idx = (size_t)hash & mask;
    while (d->slots[idx].offset != 0) {
        if (d->slots[idx].hash == hash && d->slots[idx].len == len &&
            memcmp(d->data + (d->slots[idx].offset - 1), ptr, len) == 0) {
            return 0;
        }
        idx = (idx + 1) & mask;
    }
    if (len > SIZE_MAX - 1 || d->data_len > SIZE_MAX - len - 1) {
        return -1;
    }
    size_t needed = d->data_len + len + 1;
    if (needed > d->data_cap) {
        size_t new_cap = d->data_cap ? d->data_cap : 1024;
        while (new_cap < needed) {
            if (new_cap > SIZE_MAX / 2) {
                new_cap = needed;
                break;
            }
            new_cap *= 2;
        }
        char *new_data = (char *)realloc(d->data, new_cap);
        if (!new_data) {
            return -1;
        }
        d->data = new_data;
        d->data_cap = new_cap;
    }
    size_t offset = d->data_len;
    memcpy(d->data + offset, ptr, len);
    d->data[offset + len] = '\0';
    d->data_len = needed;
    d->slots[idx].hash = hash;
    d->slots[idx].offset = offset + 1;
    d->slots[idx].len = len;
    d->count++;
    return 1;
}

static int task_collect_tracked_dirs(git_index *index, task_tracked_dirs *out) {
    memset(out, 0, sizeof(*out));
    size_t count = git_index_entrycount(index);
    const char *last_dir = NULL;
    size_t last_dir_len = 0;
    for (size_t i = 0; i < count; i++) {
        const git_index_entry *entry = git_index_get_byindex(index, i);
        if (!entry || !entry->path) {
            continue;
        }
        const char *path = entry->path;
        const char *slash = strrchr(path, '/');
        if (!slash) {
            continue;
        }
        size_t len = (size_t)(slash - path);
        while (len > 0 && path[len - 1] == '/') {
            len--;
        }
        if (len == 0) {
            continue;
        }
        if (last_dir && len == last_dir_len && memcmp(path, last_dir, len) == 0) {
            continue;
        }
        last_dir = path;
        last_dir_len = len;
        while (len > 0) {
            int added = task_tracked_dirs_add(out, path, len);
            if (added < 0) {
                task_tracked_dirs_free(out);
                git_error_set_oom();
                return GIT_ERROR;
            }
            if (added == 0) {
                break;
            }
            while (len > 0 && path[len - 1] != '/') {
                len--;
            }
            while (len > 0 && path[len - 1] == '/') {
                len--;
            }
        }
    }
    return 0;
}

typedef struct {
    size_t name_offset;
    size_t name_len;
    git_oid id;
    uint32_t mode;
} task_packed_tree_entry;

typedef struct {
    task_packed_tree_entry *entries;
    size_t count;
    char *names;
    size_t names_len;
} task_packed_tree;

static void task_packed_tree_free(task_packed_tree *t) {
    free(t->entries);
    free(t->names);
    t->entries = NULL;
    t->count = 0;
    t->names = NULL;
    t->names_len = 0;
}

static int task_collect_tree_entries(git_tree *tree, task_packed_tree *out) {
    memset(out, 0, sizeof(*out));
    size_t count = git_tree_entrycount(tree);
    if (count == 0) {
        return 0;
    }
    if (count > SIZE_MAX / sizeof(task_packed_tree_entry)) {
        git_error_set_oom();
        return GIT_ERROR;
    }
    task_packed_tree_entry *entries = (task_packed_tree_entry *)malloc(count * sizeof(task_packed_tree_entry));
    if (!entries) {
        git_error_set_oom();
        return GIT_ERROR;
    }
    size_t names_len = 0;
    for (size_t i = 0; i < count; i++) {
        const git_tree_entry *entry = git_tree_entry_byindex(tree, i);
        if (!entry) {
            free(entries);
            git_error_set_str(GIT_ERROR_TREE, "tree entry missing at index");
            return GIT_ERROR;
        }
        const char *name = git_tree_entry_name(entry);
        size_t len = name ? strlen(name) : 0;
        if (len > SIZE_MAX - 1 || names_len > SIZE_MAX - len - 1) {
            free(entries);
            git_error_set_oom();
            return GIT_ERROR;
        }
        entries[i].name_offset = names_len;
        entries[i].name_len = len;
        const git_oid *oid = git_tree_entry_id(entry);
        if (oid) {
            entries[i].id = *oid;
        } else {
            memset(&entries[i].id, 0, sizeof(entries[i].id));
        }
        entries[i].mode = (uint32_t)git_tree_entry_filemode_raw(entry);
        names_len += len + 1;
    }
    char *names = (char *)malloc(names_len);
    if (!names) {
        free(entries);
        git_error_set_oom();
        return GIT_ERROR;
    }
    for (size_t i = 0; i < count; i++) {
        const git_tree_entry *entry = git_tree_entry_byindex(tree, i);
        const char *name = git_tree_entry_name(entry);
        size_t offset = entries[i].name_offset;
        size_t len = entries[i].name_len;
        if (len > 0) {
            memcpy(names + offset, name, len);
        }
        names[offset + len] = '\0';
    }
    out->entries = entries;
    out->count = count;
    out->names = names;
    out->names_len = names_len;
    return 0;
}
*/
import "C"

import (
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"unicode/utf8"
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

// PeelCommit validates that id refers to a commit or an annotated tag chain
// peeling to a commit, without refreshing repository configuration.
func (r *Repository) PeelCommit(id ID) (ID, error) {
	var result ID
	err := r.callNative("peel commit", false, func(repo *C.git_repository) error {
		oid := nativeID(id)
		var object *C.git_object
		if err := nativeError("lookup object", C.git_object_lookup(&object, repo, &oid, C.GIT_OBJECT_ANY)); err != nil {
			return err
		}
		defer C.git_object_free(object)
		if C.git_object_type(object) == C.GIT_OBJECT_COMMIT {
			result = objectID(C.git_object_id(object))
			return nil
		}
		var commit *C.git_object
		if err := nativeError("peel commit", C.git_object_peel(&commit, object, C.GIT_OBJECT_COMMIT)); err != nil {
			return err
		}
		defer C.git_object_free(commit)
		result = objectID(C.git_object_id(commit))
		return nil
	})
	return result, err
}

// ErrReferenceMismatch reports that a reference resolved by libgit2 did not
// match the exact on-disk reference name (for example on a case-insensitive
// filesystem) or changed concurrently during verification.
var ErrReferenceMismatch = errors.New("reference changed or does not match the exact reference name")

// ReferenceExact looks up name and verifies that its on-disk spelling matches
// name exactly, without enumerating unrelated loose refs.
func (r *Repository) ReferenceExact(name string) (Reference, error) {
	var result Reference
	err := r.call("lookup exact reference", func(repo *C.git_repository) error {
		ref, err := lookup(repo, name)
		if err != nil {
			return err
		}
		if err := verifyExactReference(repo, name, ref); err != nil {
			return err
		}
		result = ref
		return nil
	})
	return result, err
}

func isPerWorktreeRef(name string) bool {
	return !strings.HasPrefix(name, "refs/") ||
		strings.HasPrefix(name, "refs/bisect/") ||
		strings.HasPrefix(name, "refs/worktree/") ||
		strings.HasPrefix(name, "refs/rewritten/")
}

func isMissingLooseRef(err error) bool {
	return errors.Is(err, os.ErrNotExist) || errors.Is(err, syscall.ENOTDIR)
}

func looseRefExists(path string) (bool, error) {
	info, err := os.Lstat(path)
	if err != nil {
		if isMissingLooseRef(err) {
			return false, nil
		}
		return false, err
	}
	if info.IsDir() {
		return false, nil
	}
	return true, nil
}

func dirHasExactEntry(dir, target string) (bool, error) {
	f, err := os.OpenFile(dir, os.O_RDONLY|syscall.O_DIRECTORY|syscall.O_NONBLOCK, 0)
	if err != nil {
		return false, err
	}
	defer f.Close()
	for {
		names, err := f.Readdirnames(256)
		for _, name := range names {
			if name == target {
				return true, nil
			}
		}
		if err == io.EOF {
			return false, nil
		}
		if err != nil {
			return false, err
		}
	}
}

func verifyExactLoosePath(baseDir string, parts []string) (bool, error) {
	dir := baseDir
	for _, part := range parts {
		found, err := dirHasExactEntry(dir, part)
		if err != nil {
			return false, err
		}
		if !found {
			return false, nil
		}
		dir = filepath.Join(dir, part)
	}
	return true, nil
}

func verifyExactReference(repo *C.git_repository, name string, ref Reference) error {
	parts := strings.Split(name, "/")
	for _, part := range parts {
		if part == "" || part == "." || part == ".." {
			return fmt.Errorf("invalid reference name %q", name)
		}
	}
	paths := readPaths(repo)
	perWorktree := isPerWorktreeRef(name)
	baseDir := paths.CommonDir
	if perWorktree {
		baseDir = paths.GitDir
	}
	loosePath := filepath.Join(baseDir, filepath.FromSlash(name))
	exists, err := looseRefExists(loosePath)
	if err != nil {
		return err
	}
	if exists {
		matched, err := verifyExactLoosePath(baseDir, parts)
		if err == nil {
			if !matched {
				return ErrReferenceMismatch
			}
			return nil
		}
		if !isMissingLooseRef(err) {
			return err
		}
		// The loose ref or an ancestor directory vanished mid-check; fall
		// through to packed-ref verification in case it was concurrently packed.
	}

	// No loose ref file currently exists at loosePath. Symbolic and
	// per-worktree refs are never stored in packed-refs, so they must have
	// vanished concurrently.
	if ref.Symbolic != "" || perWorktree {
		return ErrReferenceMismatch
	}

	// Re-lookup via libgit2 while loosePath is absent. libgit2 compares
	// packed-refs entries case-sensitively (strcmp), so a matching lookup with
	// no loose ref confirms an exact packed-ref match without enumerating
	// unrelated loose refs.
	again, err := lookup(repo, name)
	if err != nil {
		if HasCode(err, NotFound) {
			return ErrReferenceMismatch
		}
		return err
	}
	if again != ref {
		return ErrReferenceMismatch
	}
	existsAfter, err := looseRefExists(loosePath)
	if err != nil {
		return err
	}
	if existsAfter {
		matched, err := verifyExactLoosePath(baseDir, parts)
		if err != nil {
			if isMissingLooseRef(err) {
				return ErrReferenceMismatch
			}
			return err
		}
		if !matched {
			return ErrReferenceMismatch
		}
	}
	return nil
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

func treeEntries(tree *C.git_tree) ([]TreeEntry, error) {
	var packed C.task_packed_tree
	if err := nativeError("collect tree entries", C.task_collect_tree_entries(tree, &packed)); err != nil {
		return nil, err
	}
	if packed.count == 0 {
		return make([]TreeEntry, 0), nil
	}
	defer C.task_packed_tree_free(&packed)
	if packed.count > C.size_t(math.MaxInt) {
		return nil, errors.New("tree entry count does not fit in memory")
	}
	if packed.entries == nil {
		return nil, errors.New("tree entries have null buffer with non-zero count")
	}
	rawNames, err := copyNativeBytes(unsafe.Pointer(packed.names), uint64(packed.names_len), "tree entry names")
	if err != nil {
		return nil, err
	}
	names := unsafe.String(unsafe.SliceData(rawNames), len(rawNames))
	nativeEntries := unsafe.Slice(packed.entries, int(packed.count))
	result := make([]TreeEntry, len(nativeEntries))
	for i := range nativeEntries {
		entry := &nativeEntries[i]
		if entry.name_offset > packed.names_len || entry.name_len > packed.names_len-entry.name_offset {
			return nil, errors.New("tree entry name out of bounds")
		}
		start := int(entry.name_offset)
		end := start + int(entry.name_len)
		result[i] = TreeEntry{
			Name: names[start:end],
			ID:   objectID(&entry.id),
			Mode: uint32(entry.mode),
		}
	}
	return result, nil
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
		result, err = treeEntries(tree)
		return err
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
		result, err = treeEntries(tree)
		return err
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

func trackedDirectories(index *C.git_index) (map[string]struct{}, error) {
	var dirs C.task_tracked_dirs
	if err := nativeError("collect tracked directories", C.task_collect_tracked_dirs(index, &dirs)); err != nil {
		return nil, err
	}
	defer C.task_tracked_dirs_free(&dirs)
	if dirs.count == 0 {
		return nil, nil
	}
	if dirs.count > C.size_t(math.MaxInt) {
		return nil, errors.New("tracked directory count does not fit in memory")
	}
	raw, err := copyNativeBytes(unsafe.Pointer(dirs.data), uint64(dirs.data_len), "tracked directories")
	if err != nil {
		return nil, err
	}
	slab := string(raw)
	tracked := make(map[string]struct{}, int(dirs.count))
	for start := 0; start < len(slab); {
		end := strings.IndexByte(slab[start:], 0)
		if end < 0 {
			end = len(slab) - start
		}
		if end > 0 {
			dir := slab[start : start+end]
			if filepath.Separator != '/' {
				dir = filepath.FromSlash(dir)
			}
			tracked[dir] = struct{}{}
		}
		start += end + 1
	}
	return tracked, nil
}

func openDirectory(path string, noFollow bool) (*os.File, error) {
	for len(path) > 1 && os.IsPathSeparator(path[len(path)-1]) {
		path = path[:len(path)-1]
	}
	flags := os.O_RDONLY | syscall.O_DIRECTORY | syscall.O_NONBLOCK
	if noFollow {
		flags |= syscall.O_NOFOLLOW
	}
	f, err := os.OpenFile(path, flags, 0)
	if err != nil {
		return nil, err
	}
	info, err := f.Stat()
	if err != nil {
		f.Close()
		return nil, err
	}
	if !info.IsDir() {
		f.Close()
		return nil, fmt.Errorf("not a directory: %s", path)
	}
	return f, nil
}

func readDirectoryEntries(path string, noFollow bool) ([]os.DirEntry, error) {
	f, err := openDirectory(path, noFollow)
	if err != nil {
		return nil, err
	}
	entries, readErr := f.ReadDir(-1)
	closeErr := f.Close()
	if readErr != nil {
		return nil, readErr
	}
	if closeErr != nil {
		return nil, closeErr
	}
	return entries, nil
}

// libgit2 1.9 can omit unreadable directories even with INCLUDE_UNREADABLE.
// Check directory access independently so an incomplete scan cannot report a
// clean checkout. Ignore rules may skip untracked trees, never tracked paths.
func readableDirectories(repo *C.git_repository, index *C.git_index, includeIgnored bool) error {
	root := C.GoString(C.git_repository_workdir(repo))
	var tracked map[string]struct{}
	if !includeIgnored {
		var err error
		tracked, err = trackedDirectories(index)
		if err != nil {
			return err
		}
	}
	var visit func(string) error
	visit = func(relative string) error {
		entries, err := readDirectoryEntries(filepath.Join(root, relative), relative != "")
		if err != nil {
			return fmt.Errorf("inspect worktree directories: %w", err)
		}
		for _, entry := range entries {
			if !entry.IsDir() || entry.Name() == ".git" {
				continue
			}
			path := filepath.Join(relative, entry.Name())
			if _, ok := tracked[path]; !includeIgnored && !ok {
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

func checkDirectoryExecutable(clean string) error {
	dot := clean + string(filepath.Separator) + "."
	if strings.HasSuffix(clean, string(filepath.Separator)) {
		dot = clean + "."
	}
	if _, err := os.Lstat(dot); err != nil {
		return fmt.Errorf("inspect worktree directories: %w", err)
	}
	return nil
}

func checkDirectoryReadable(path string, noFollow bool) error {
	clean := path
	if clean != "" {
		clean = filepath.Clean(clean)
	}
	f, err := openDirectory(clean, noFollow)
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
	return checkDirectoryExecutable(clean)
}

func readDirectoryChecked(path string, noFollow bool) ([]os.DirEntry, error) {
	clean := path
	if clean != "" {
		clean = filepath.Clean(clean)
	}
	entries, err := readDirectoryEntries(clean, noFollow)
	if err != nil {
		return nil, fmt.Errorf("inspect worktree directories: %w", err)
	}
	if err := checkDirectoryExecutable(clean); err != nil {
		return nil, err
	}
	return entries, nil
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

const (
	dirReadBatchThreshold       = 8
	statusPathsLiteralThreshold = 64
)

type dirListing struct {
	dirs    map[string]struct{}
	nonDirs map[string]struct{}
}

func listingFromEntries(entries []os.DirEntry) dirListing {
	listing := dirListing{
		nonDirs: make(map[string]struct{}, len(entries)),
	}
	for _, entry := range entries {
		name := entry.Name()
		if entry.IsDir() {
			if listing.dirs == nil {
				listing.dirs = make(map[string]struct{})
			}
			listing.dirs[name] = struct{}{}
		} else {
			listing.nonDirs[name] = struct{}{}
		}
	}
	return listing
}

func readablePathDirectories(repo *C.git_repository, index *C.git_index, paths []string, includeIgnored bool) (map[string]struct{}, error) {
	root := filepath.Clean(C.GoString(C.git_repository_workdir(repo)))
	childCount := make(map[string]int)
	for _, p := range paths {
		parent := ""
		if slash := strings.LastIndexByte(p, '/'); slash >= 0 {
			parent = p[:slash]
		}
		childCount[parent]++
	}
	listings := make(map[string]dirListing)
	if childCount[""] >= dirReadBatchThreshold || len(paths) > statusPathsLiteralThreshold {
		entries, err := readDirectoryChecked(root, false)
		if err != nil {
			return nil, err
		}
		listings[""] = listingFromEntries(entries)
	} else {
		if err := checkDirectoryReadable(root, false); err != nil {
			return nil, err
		}
	}
	checked := make(map[string]bool)
	recursed := make(map[string]bool)
	var visitSubtree func(slashDir string) error
	visitSubtree = func(slashDir string) error {
		if recursed[slashDir] {
			return nil
		}
		recursed[slashDir] = true
		var subdirs []string
		if listing, ok := listings[slashDir]; ok {
			for name := range listing.dirs {
				if name != ".git" {
					subdirs = append(subdirs, name)
				}
			}
		} else {
			full := filepath.Join(root, filepath.FromSlash(slashDir))
			entries, err := readDirectoryChecked(full, true)
			if err != nil {
				return err
			}
			for _, entry := range entries {
				if entry.IsDir() && entry.Name() != ".git" {
					subdirs = append(subdirs, entry.Name())
				}
			}
		}
		for _, name := range subdirs {
			child := slashDir + "/" + name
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
		skipped := false
		for i := strings.IndexByte(p, '/'); i >= 0; {
			dir := p[:i]
			if ok, seen := checked[dir]; seen {
				if !ok {
					skipped = true
					break
				}
			} else {
				full := filepath.Join(root, filepath.FromSlash(dir))
				info, err := os.Lstat(full)
				if errors.Is(err, os.ErrNotExist) {
					checked[dir] = false
					skipped = true
					break
				}
				if err != nil {
					return nil, fmt.Errorf("inspect worktree directories: %w", err)
				}
				if !info.IsDir() {
					checked[dir] = false
					skipped = true
					break
				}
				if !includeIgnored {
					tracked, err := directoryHasTrackedEntries(index, dir)
					if err != nil {
						return nil, err
					}
					if !tracked {
						ignored, err := directoryIsIgnored(repo, dir)
						if err != nil {
							return nil, err
						}
						if ignored {
							checked[dir] = false
							skipped = true
							break
						}
					}
				}
				if childCount[dir] >= dirReadBatchThreshold {
					entries, err := readDirectoryChecked(full, true)
					if err != nil {
						return nil, err
					}
					listings[dir] = listingFromEntries(entries)
				} else {
					if err := checkDirectoryReadable(full, true); err != nil {
						return nil, err
					}
				}
				checked[dir] = true
			}
			next := strings.IndexByte(p[i+1:], '/')
			if next < 0 {
				break
			}
			i += 1 + next
		}
		if skipped {
			continue
		}
		parent := ""
		base := p
		if slash := strings.LastIndexByte(p, '/'); slash >= 0 {
			parent = p[:slash]
			base = p[slash+1:]
		}
		isDir := false
		if listing, hasListing := listings[parent]; hasListing {
			if _, ok := listing.dirs[base]; ok {
				isDir = true
			} else if _, ok := listing.nonDirs[base]; ok {
				isDir = false
			} else if len(listing.dirs) > 0 {
				full := filepath.Join(root, filepath.FromSlash(p))
				info, err := os.Lstat(full)
				if errors.Is(err, os.ErrNotExist) {
					continue
				}
				if err != nil {
					return nil, fmt.Errorf("inspect worktree directories: %w", err)
				}
				isDir = info.IsDir()
			}
		} else {
			full := filepath.Join(root, filepath.FromSlash(p))
			info, err := os.Lstat(full)
			if errors.Is(err, os.ErrNotExist) {
				continue
			}
			if err != nil {
				return nil, fmt.Errorf("inspect worktree directories: %w", err)
			}
			isDir = info.IsDir()
		}
		if !isDir {
			continue
		}
		if !includeIgnored {
			tracked, err := directoryHasTrackedEntries(index, p)
			if err != nil {
				return nil, err
			}
			if !tracked {
				ignored, err := directoryIsIgnored(repo, p)
				if err != nil {
					return nil, err
				}
				if ignored {
					continue
				}
			}
		}
		if err := visitSubtree(p); err != nil {
			return nil, err
		}
	}
	return listings[""].dirs, nil
}

func pruneCoveredPaths(order []string, set map[string]struct{}) []string {
	result := make([]string, 0, len(order))
	for _, p := range order {
		covered := false
		for i := strings.IndexByte(p, '/'); i >= 0; {
			if _, ok := set[p[:i]]; ok {
				covered = true
				break
			}
			next := strings.IndexByte(p[i+1:], '/')
			if next < 0 {
				break
			}
			i += 1 + next
		}
		if !covered {
			result = append(result, p)
		}
	}
	return result
}

func escapePathspecLiteral(s string) string {
	if !strings.ContainsAny(s, `\*?[]`) {
		return s
	}
	var b strings.Builder
	b.Grow(len(s) + 4)
	for i := 0; i < len(s); i++ {
		switch s[i] {
		case '\\', '*', '?', '[', ']':
			b.WriteByte('\\')
		}
		b.WriteByte(s[i])
	}
	return b.String()
}

func prefixCollidesWithExcluded(prefix string, excludedLower []string) bool {
	if prefix == "" {
		return len(excludedLower) > 0
	}
	lower := strings.ToLower(prefix)
	for _, dir := range excludedLower {
		if strings.HasPrefix(dir, lower) {
			return true
		}
	}
	return false
}

func partitionRootPrefixes(rootFiles []string, excluded []string, budget int) ([]string, bool) {
	if budget <= 0 {
		return nil, false
	}
	excludedLower := make([]string, len(excluded))
	for i, dir := range excluded {
		excludedLower[i] = strings.ToLower(dir)
	}
	patterns := make([]string, 0, min(budget, len(rootFiles)))
	var split func(prefix string, names []string) bool
	split = func(prefix string, names []string) bool {
		if len(names) == 0 {
			return true
		}
		if !prefixCollidesWithExcluded(prefix, excludedLower) {
			if len(patterns) >= budget {
				return false
			}
			patterns = append(patterns, escapePathspecLiteral(prefix)+"*")
			return true
		}
		var exact []string
		buckets := make(map[string][]string)
		bucketOrder := make([]string, 0)
		for _, name := range names {
			if len(name) == len(prefix) {
				exact = append(exact, name)
				continue
			}
			_, size := utf8.DecodeRuneInString(name[len(prefix):])
			next := name[:len(prefix)+size]
			if _, ok := buckets[next]; !ok {
				bucketOrder = append(bucketOrder, next)
			}
			buckets[next] = append(buckets[next], name)
		}
		for _, name := range exact {
			if len(patterns) >= budget {
				return false
			}
			patterns = append(patterns, escapePathspecLiteral(name))
		}
		for _, next := range bucketOrder {
			if !split(next, buckets[next]) {
				return false
			}
		}
		return true
	}
	if !split("", rootFiles) {
		return nil, false
	}
	return patterns, true
}

func compactStatusScanPaths(unique []string, rootDirs map[string]struct{}) ([]string, bool, bool) {
	if len(unique) <= statusPathsLiteralThreshold {
		return unique, false, false
	}
	parentSet := make(map[string]struct{})
	parentOrder := make([]string, 0)
	for _, p := range unique {
		candidate := p
		if slash := strings.LastIndexByte(p, '/'); slash >= 0 {
			candidate = p[:slash]
		}
		if _, seen := parentSet[candidate]; !seen {
			parentSet[candidate] = struct{}{}
			parentOrder = append(parentOrder, candidate)
		}
	}
	compacted := pruneCoveredPaths(parentOrder, parentSet)
	if len(compacted) <= statusPathsLiteralThreshold {
		return compacted, false, true
	}

	topSet := make(map[string]struct{})
	topOrder := make([]string, 0)
	for _, p := range compacted {
		candidate := p
		if slash := strings.IndexByte(p, '/'); slash >= 0 {
			candidate = p[:slash]
		}
		if _, seen := topSet[candidate]; !seen {
			topSet[candidate] = struct{}{}
			topOrder = append(topOrder, candidate)
		}
	}
	if len(topOrder) <= statusPathsLiteralThreshold {
		return topOrder, false, true
	}

	// Level 3: group root-level file names into compact glob prefix patterns
	// that exclude unrequested top-level directories (such as storage/) so
	// libgit2 prunes them instead of walking or opening files inside them.
	dirSpecs := make([]string, 0)
	rootFiles := make([]string, 0, len(compacted))
	for _, p := range compacted {
		if strings.IndexByte(p, '/') >= 0 {
			dirSpecs = append(dirSpecs, p)
			continue
		}
		if _, isDir := rootDirs[p]; isDir {
			dirSpecs = append(dirSpecs, p)
			continue
		}
		rootFiles = append(rootFiles, p)
	}
	tryPrefixScan := func(specs []string) ([]string, bool) {
		if len(specs) >= statusPathsLiteralThreshold {
			return nil, false
		}
		dirSpecSet := make(map[string]struct{}, len(specs))
		for _, d := range specs {
			dirSpecSet[d] = struct{}{}
		}
		excluded := make([]string, 0, len(rootDirs))
		for dir := range rootDirs {
			if dir == ".git" {
				continue
			}
			if _, requested := dirSpecSet[dir]; !requested {
				excluded = append(excluded, dir)
			}
		}
		if len(excluded) == 0 {
			return nil, false
		}
		rootPatterns, ok := partitionRootPrefixes(rootFiles, excluded, statusPathsLiteralThreshold-len(specs))
		if !ok {
			return nil, false
		}
		scan := make([]string, 0, len(specs)+len(rootPatterns))
		for _, d := range specs {
			scan = append(scan, escapePathspecLiteral(d))
		}
		scan = append(scan, rootPatterns...)
		return scan, true
	}

	if len(rootFiles) > 0 && len(rootDirs) > 0 {
		if scan, ok := tryPrefixScan(dirSpecs); ok {
			return scan, true, true
		}
		// If narrow subdirectory specs left insufficient budget for root
		// prefixes, collapse dirSpecs to top-level directories and retry so
		// unrelated directories like storage/ remain excluded.
		seen := make(map[string]struct{}, len(dirSpecs))
		collapsed := make([]string, 0, len(dirSpecs))
		for _, p := range dirSpecs {
			top := p
			if slash := strings.IndexByte(p, '/'); slash >= 0 {
				top = p[:slash]
			}
			if _, ok := seen[top]; !ok {
				seen[top] = struct{}{}
				collapsed = append(collapsed, top)
			}
		}
		if len(collapsed) < len(dirSpecs) {
			if scan, ok := tryPrefixScan(collapsed); ok {
				return scan, true, true
			}
		}
	}

	return nil, false, true
}

func matchesLiteralPaths(path string, exact map[string]struct{}) bool {
	if _, ok := exact[path]; ok {
		return true
	}
	for i := strings.IndexByte(path, '/'); i >= 0; {
		if _, ok := exact[path[:i]]; ok {
			return true
		}
		next := strings.IndexByte(path[i+1:], '/')
		if next < 0 {
			break
		}
		i += 1 + next
	}
	return false
}

func filterChangesByLiteralPaths(changes []Change, paths []string) []Change {
	if len(changes) == 0 {
		return nil
	}
	exact := make(map[string]struct{}, len(paths))
	for _, p := range paths {
		exact[p] = struct{}{}
	}
	filtered := make([]Change, 0, min(len(changes), len(paths)))
	for _, change := range changes {
		if matchesLiteralPaths(change.Path, exact) {
			filtered = append(filtered, change)
		}
	}
	if len(filtered) == 0 {
		return nil
	}
	return filtered
}

func statusPathsWithIndex(repo *C.git_repository, index *C.git_index, unique []string, includeIgnored bool) ([]Change, error) {
	rootDirs, err := readablePathDirectories(repo, index, unique, includeIgnored)
	if err != nil {
		return nil, err
	}
	scanPaths, useGlob, filterInGo := compactStatusScanPaths(unique, rootDirs)
	changes, err := statusWithIndex(repo, index, scanPaths, includeIgnored, useGlob)
	if err != nil {
		return nil, err
	}
	if filterInGo {
		changes = filterChangesByLiteralPaths(changes, unique)
	}
	return changes, nil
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

func statusWithIndex(repo *C.git_repository, index *C.git_index, paths []string, includeIgnored bool, useGlob bool) ([]Change, error) {
	var flags, literal C.int
	if includeIgnored {
		flags = 1
	}
	if !useGlob {
		literal = 1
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
	if err := nativeError("read status", C.task_status_paths(&list, repo, flags, literal, cPaths, cCount)); err != nil {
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
		result, err = statusWithIndex(repo, index, nil, includeIgnored, false)
		if err != nil {
			return err
		}
		return readableDirectories(repo, index, includeIgnored)
	})
	return result, err
}

// StatusAndIndexAudit inspects full-worktree status and audits all index
// entries for safety-relevant flags and gitlinks in a single refreshed index
// pass, validating .git/index once and sharing the native index handle across
// status, directory checks, and index auditing.
func (r *Repository) StatusAndIndexAudit(includeIgnored bool) ([]Change, IndexAudit, error) {
	var changes []Change
	var audit IndexAudit
	err := r.call("read status and index audit", func(repo *C.git_repository) error {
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
		changes, err = statusWithIndex(repo, index, nil, includeIgnored, false)
		if err != nil {
			return err
		}
		if err := readableDirectories(repo, index, includeIgnored); err != nil {
			return err
		}
		audit, err = auditIndex(index)
		return err
	})
	return changes, audit, err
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
		result, err = statusPathsWithIndex(repo, index, unique, includeIgnored)
		return err
	})
	return result, err
}

// StatusPathsAndFlaggedIndex inspects path-scoped status (like StatusPaths)
// and returns all safety-flagged entries across the full index (like
// FlaggedIndexEntries) in a single refreshed index pass. When paths is empty,
// status and directory checks are skipped while flagged index entries are
// still returned.
func (r *Repository) StatusPathsAndFlaggedIndex(paths []string, includeIgnored bool) ([]Change, []IndexEntry, error) {
	var unique []string
	if len(paths) > 0 {
		var err error
		unique, err = deduplicateLiteralPaths(paths)
		if err != nil {
			return nil, nil, err
		}
	}
	var changes []Change
	var flagged []IndexEntry
	err := r.call("read status and flagged index", func(repo *C.git_repository) error {
		if err := validateRepositoryIndex(repo); err != nil {
			return err
		}
		var index *C.git_index
		if err := nativeError("open status index", C.git_repository_index(&index, repo)); err != nil {
			return err
		}
		defer C.git_index_free(index)
		if err := nativeError("refresh status index", C.git_index_read(index, 1)); err != nil {
			return err
		}
		if len(unique) > 0 {
			restore := encodingComparison(repo)
			defer restore()
			var err error
			changes, err = statusPathsWithIndex(repo, index, unique, includeIgnored)
			if err != nil {
				return err
			}
		}
		flagged = flaggedEntriesFromIndex(index)
		return nil
	})
	return changes, flagged, err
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
		changes, err = statusPathsWithIndex(repo, index, unique, includeIgnored)
		if err != nil {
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
