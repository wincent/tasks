package git

/*
#include <git2.h>
#include <git2/sys/errors.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

static int task_index_add(git_index *index, const char *path,
                          const git_oid *id, unsigned int mode) {
    git_index_entry entry = {0};
    const git_index_entry *previous = git_index_get_bypath(index, path, 0);
    if (previous) {
        entry.flags = previous->flags;
        entry.flags_extended = previous->flags_extended;
    }
    entry.path = path;
    entry.id = *id;
    entry.mode = mode;
    return git_index_add(index, &entry);
}

static int task_index_is_flagged(const git_index_entry *entry) {
    return entry && (
        (entry->flags & GIT_INDEX_ENTRY_VALID) ||
        (entry->flags_extended & (GIT_INDEX_ENTRY_SKIP_WORKTREE | GIT_INDEX_ENTRY_INTENT_TO_ADD)) ||
        git_index_entry_stage(entry) != 0
    );
}

static size_t task_index_collect_flagged(git_index *index, size_t *positions, size_t cap) {
    size_t count = git_index_entrycount(index);
    size_t found = 0;
    for (size_t i = 0; i < count; i++) {
        const git_index_entry *entry = git_index_get_byindex(index, i);
        if (task_index_is_flagged(entry)) {
            if (positions && found < cap) {
                positions[found] = i;
            }
            found++;
        }
    }
    return found;
}

static size_t task_index_flagged_bypath(git_index *index, const char *path,
                                        const git_index_entry **out) {
    size_t n = 0;
    const git_index_entry *stage0 = git_index_get_bypath(index, path, 0);
    if (task_index_is_flagged(stage0)) {
        out[n++] = stage0;
    }
    const git_index_entry *ancestor = NULL, *ours = NULL, *theirs = NULL;
    if (git_index_conflict_get(&ancestor, &ours, &theirs, index, path) == 0) {
        if (ancestor) out[n++] = ancestor;
        if (ours) out[n++] = ours;
        if (theirs) out[n++] = theirs;
    }
    return n;
}

typedef struct {
    int has_assume_valid;
    const char *first_assume_valid;
    size_t first_assume_valid_len;
    int has_skip_worktree;
    int has_intent_to_add;
    int has_conflicts;
    int has_gitlink;
} task_index_audit_result;

static void task_index_audit(git_index *index, task_index_audit_result *out) {
    out->has_assume_valid = 0;
    out->first_assume_valid = NULL;
    out->first_assume_valid_len = 0;
    out->has_skip_worktree = 0;
    out->has_intent_to_add = 0;
    out->has_conflicts = 0;
    out->has_gitlink = 0;
    size_t count = git_index_entrycount(index);
    for (size_t i = 0; i < count; i++) {
        const git_index_entry *entry = git_index_get_byindex(index, i);
        if (!entry) {
            continue;
        }
        if (entry->flags & GIT_INDEX_ENTRY_VALID) {
            if (!out->has_assume_valid) {
                out->has_assume_valid = 1;
                out->first_assume_valid = entry->path;
                out->first_assume_valid_len = entry->path ? strlen(entry->path) : 0;
            }
        }
        if (entry->flags_extended & GIT_INDEX_ENTRY_SKIP_WORKTREE) {
            out->has_skip_worktree = 1;
        }
        if (entry->flags_extended & GIT_INDEX_ENTRY_INTENT_TO_ADD) {
            out->has_intent_to_add = 1;
        }
        if (git_index_entry_stage(entry) != 0) {
            out->has_conflicts = 1;
        }
        if (entry->mode == GIT_FILEMODE_COMMIT) {
            out->has_gitlink = 1;
        }
    }
}

typedef struct {
    size_t name_offset;
    size_t name_len;
    git_oid id;
    uint32_t mode;
    int stage;
    uint16_t flags;
    uint16_t flags_extended;
} task_packed_index_entry;

typedef struct {
    task_packed_index_entry *entries;
    size_t count;
    char *names;
    size_t names_len;
} task_packed_index;

static void task_packed_index_free(task_packed_index *p) {
    free(p->entries);
    free(p->names);
    p->entries = NULL;
    p->count = 0;
    p->names = NULL;
    p->names_len = 0;
}

static int task_collect_index_entries(git_index *index, task_packed_index *out) {
    memset(out, 0, sizeof(*out));
    size_t count = git_index_entrycount(index);
    if (count == 0) {
        return 0;
    }
    if (count > SIZE_MAX / sizeof(task_packed_index_entry)) {
        git_error_set_oom();
        return GIT_ERROR;
    }
    task_packed_index_entry *entries = (task_packed_index_entry *)malloc(count * sizeof(task_packed_index_entry));
    if (!entries) {
        git_error_set_oom();
        return GIT_ERROR;
    }
    size_t names_len = 0;
    for (size_t i = 0; i < count; i++) {
        const git_index_entry *entry = git_index_get_byindex(index, i);
        if (!entry) {
            free(entries);
            git_error_set_str(GIT_ERROR_INDEX, "index entry missing at index");
            return GIT_ERROR;
        }
        const char *path = entry->path;
        size_t len = path ? strlen(path) : 0;
        if (len > SIZE_MAX - 1 || names_len > SIZE_MAX - len - 1) {
            free(entries);
            git_error_set_oom();
            return GIT_ERROR;
        }
        entries[i].name_offset = names_len;
        entries[i].name_len = len;
        entries[i].id = entry->id;
        entries[i].mode = entry->mode;
        entries[i].stage = git_index_entry_stage(entry);
        entries[i].flags = entry->flags;
        entries[i].flags_extended = entry->flags_extended;
        names_len += len + 1;
    }
    char *names = (char *)malloc(names_len);
    if (!names) {
        free(entries);
        git_error_set_oom();
        return GIT_ERROR;
    }
    for (size_t i = 0; i < count; i++) {
        const git_index_entry *entry = git_index_get_byindex(index, i);
        if (!entry) {
            free(names);
            free(entries);
            git_error_set_str(GIT_ERROR_INDEX, "index entry missing at index");
            return GIT_ERROR;
        }
        const char *path = entry->path;
        size_t offset = entries[i].name_offset;
        size_t len = entries[i].name_len;
        if (len > 0) {
            memcpy(names + offset, path, len);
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
	"math"
	"os"
	"path/filepath"
	"unsafe"
)

// IndexAudit summarizes safety-relevant flags and gitlink entries across an
// index without copying index entries across cgo.
type IndexAudit struct {
	HasAssumeValid  bool
	AssumeValidPath string
	HasSkipWorktree bool
	HasIntentToAdd  bool
	HasConflicts    bool
	HasGitlink      bool
}

// IndexEntry retains the safety-relevant flags in addition to mode/object/path.
// A nonzero stage is a conflict; AssumeValid and SkipWorktree hide local content
// from ordinary status and must be checked before destructive cleanup.
type IndexEntry struct {
	Path         string
	ID           ID
	Mode         uint32
	Stage        int
	AssumeValid  bool
	SkipWorktree bool
	IntentToAdd  bool
}

func repositoryIndexPath(repo *C.git_repository) string {
	return filepath.Clean(C.GoString(C.git_repository_path(repo))) + "/index"
}

func validateRepositoryIndex(repo *C.git_repository) error {
	return validateIndexFormat(repositoryIndexPath(repo))
}

func (r *Repository) validateIndexFormat(path string) error {
	if r.indexCache != nil {
		return r.indexCache.validate(path)
	}
	return validateIndexFormat(path)
}

func (r *Repository) validateRepositoryIndex(repo *C.git_repository) error {
	return r.validateIndexFormat(repositoryIndexPath(repo))
}

func indexEntryFromNative(entry *C.git_index_entry) IndexEntry {
	return IndexEntry{
		Path:         C.GoString(entry.path),
		ID:           objectID(&entry.id),
		Mode:         uint32(entry.mode),
		Stage:        int(C.git_index_entry_stage(entry)),
		AssumeValid:  entry.flags&C.GIT_INDEX_ENTRY_VALID != 0,
		SkipWorktree: entry.flags_extended&C.GIT_INDEX_ENTRY_SKIP_WORKTREE != 0,
		IntentToAdd:  entry.flags_extended&C.GIT_INDEX_ENTRY_INTENT_TO_ADD != 0,
	}
}

func flaggedEntriesFromIndex(index *C.git_index) []IndexEntry {
	var inline [64]C.size_t
	found := C.task_index_collect_flagged(index, &inline[0], C.size_t(len(inline)))
	if found == 0 {
		return nil
	}
	var positions []C.size_t
	if int(found) <= len(inline) {
		positions = inline[:int(found)]
	} else {
		positions = make([]C.size_t, int(found))
		C.task_index_collect_flagged(index, &positions[0], found)
	}
	result := make([]IndexEntry, 0, len(positions))
	for _, pos := range positions {
		result = append(result, indexEntryFromNative(C.git_index_get_byindex(index, pos)))
	}
	return result
}

func flaggedEntriesForPaths(index *C.git_index, paths []string) ([]IndexEntry, error) {
	var result []IndexEntry
	var out [4]*C.git_index_entry
	for _, path := range paths {
		p, err := cstring(path)
		if err != nil {
			return nil, err
		}
		n := C.task_index_flagged_bypath(index, p, &out[0])
		free(p)
		for i := C.size_t(0); i < n; i++ {
			result = append(result, indexEntryFromNative(out[i]))
			out[i] = nil
		}
	}
	return result, nil
}

func auditIndex(index *C.git_index) (IndexAudit, error) {
	var raw C.task_index_audit_result
	C.task_index_audit(index, &raw)
	audit := IndexAudit{
		HasAssumeValid:  raw.has_assume_valid != 0,
		HasSkipWorktree: raw.has_skip_worktree != 0,
		HasIntentToAdd:  raw.has_intent_to_add != 0,
		HasConflicts:    raw.has_conflicts != 0,
		HasGitlink:      raw.has_gitlink != 0,
	}
	if audit.HasAssumeValid {
		data, err := copyNativeBytes(unsafe.Pointer(raw.first_assume_valid), uint64(raw.first_assume_valid_len), "assume-valid index path")
		if err != nil {
			return IndexAudit{}, err
		}
		audit.AssumeValidPath = string(data)
	}
	return audit, nil
}

// AuditIndex opens a fresh handle to the on-disk index and audits all entries
// for safety-relevant flags and gitlinks in a single C scan without copying
// index entries to Go. It never creates, refreshes, or writes the real index.
func (r *Repository) AuditIndex() (IndexAudit, error) {
	var result IndexAudit
	err := r.call("audit index", func(repo *C.git_repository) error {
		if err := r.validateRepositoryIndex(repo); err != nil {
			return err
		}
		var cached, index *C.git_index
		if err := nativeError("locate index", C.git_repository_index(&cached, repo)); err != nil {
			return err
		}
		defer C.git_index_free(cached)
		if err := nativeError("open fresh index", C.git_index_open(&index, C.git_index_path(cached))); err != nil {
			return err
		}
		defer C.git_index_free(index)
		var err error
		result, err = auditIndex(index)
		return err
	})
	return result, err
}

func indexEntries(index *C.git_index) ([]IndexEntry, error) {
	var packed C.task_packed_index
	if err := nativeError("collect index entries", C.task_collect_index_entries(index, &packed)); err != nil {
		return nil, err
	}
	if packed.count == 0 {
		return nil, nil
	}
	defer C.task_packed_index_free(&packed)
	if packed.count > C.size_t(math.MaxInt) {
		return nil, errors.New("index entry count does not fit in memory")
	}
	if packed.entries == nil {
		return nil, errors.New("index entries have null buffer with non-zero count")
	}
	rawNames, err := copyNativeBytes(unsafe.Pointer(packed.names), uint64(packed.names_len), "index entry paths")
	if err != nil {
		return nil, err
	}
	names := unsafe.String(unsafe.SliceData(rawNames), len(rawNames))
	nativeEntries := unsafe.Slice(packed.entries, int(packed.count))
	result := make([]IndexEntry, len(nativeEntries))
	for i := range nativeEntries {
		entry := &nativeEntries[i]
		if entry.name_offset > packed.names_len || entry.name_len > packed.names_len-entry.name_offset {
			return nil, errors.New("index entry path out of bounds")
		}
		start := int(entry.name_offset)
		end := start + int(entry.name_len)
		result[i] = IndexEntry{
			Path:         names[start:end],
			ID:           objectID(&entry.id),
			Mode:         uint32(entry.mode),
			Stage:        int(entry.stage),
			AssumeValid:  entry.flags&C.GIT_INDEX_ENTRY_VALID != 0,
			SkipWorktree: entry.flags_extended&C.GIT_INDEX_ENTRY_SKIP_WORKTREE != 0,
			IntentToAdd:  entry.flags_extended&C.GIT_INDEX_ENTRY_INTENT_TO_ADD != 0,
		}
	}
	return result, nil
}

// IndexEntries opens a new handle to the on-disk index, not a repository-cached
// copy. It never creates, refreshes or writes the real index.
func (r *Repository) IndexEntries() ([]IndexEntry, error) {
	var result []IndexEntry
	err := r.call("read index entries", func(repo *C.git_repository) error {
		if err := r.validateRepositoryIndex(repo); err != nil {
			return err
		}
		var cached, index *C.git_index
		if err := nativeError("locate index", C.git_repository_index(&cached, repo)); err != nil {
			return err
		}
		defer C.git_index_free(cached)
		if err := nativeError("open fresh index", C.git_index_open(&index, C.git_index_path(cached))); err != nil {
			return err
		}
		defer C.git_index_free(index)
		var err error
		result, err = indexEntries(index)
		return err
	})
	return result, err
}

// FlaggedIndexEntries opens a fresh handle to the on-disk index and returns
// only entries with safety-relevant flags (AssumeValid, SkipWorktree,
// IntentToAdd) or conflict stages, scanning clean entries in C without copying
// them to Go.
func (r *Repository) FlaggedIndexEntries() ([]IndexEntry, error) {
	var result []IndexEntry
	err := r.call("read flagged index entries", func(repo *C.git_repository) error {
		if err := r.validateRepositoryIndex(repo); err != nil {
			return err
		}
		var cached, index *C.git_index
		if err := nativeError("locate index", C.git_repository_index(&cached, repo)); err != nil {
			return err
		}
		defer C.git_index_free(cached)
		if err := nativeError("open fresh index", C.git_index_open(&index, C.git_index_path(cached))); err != nil {
			return err
		}
		defer C.git_index_free(index)
		result = flaggedEntriesFromIndex(index)
		return nil
	})
	return result, err
}

// TreeEdit uses a literal root-relative path. Zero mode deletes an entry;
// otherwise ID must already exist in the repository's object database.
type TreeEdit struct {
	Path string
	ID   ID
	Mode uint32
}

func editIndex(repo *C.git_repository, index *C.git_index, edits []TreeEdit) error {
	seen := make(map[string]bool)
	for _, edit := range edits {
		if err := literalPath(edit.Path); err != nil {
			return err
		}
		if seen[edit.Path] {
			return fmt.Errorf("duplicate index edit: %q", edit.Path)
		}
		seen[edit.Path] = true
		path, _ := cstring(edit.Path)
		if edit.Mode == 0 {
			code := C.git_index_remove_bypath(index, path)
			free(path)
			if code != C.GIT_ENOTFOUND {
				if err := nativeError("remove index entry", code); err != nil {
					return err
				}
			}
			continue
		}
		var kind C.git_object_t
		switch edit.Mode {
		case 0100644, 0100755, 0120000:
			kind = C.GIT_OBJECT_BLOB
		case 0160000:
			kind = C.GIT_OBJECT_COMMIT
		default:
			free(path)
			return fmt.Errorf("invalid index entry mode: %o", edit.Mode)
		}
		id := nativeID(edit.ID)
		// Gitlinks refer to another repository and need not exist in this ODB.
		if kind != C.GIT_OBJECT_COMMIT {
			var object *C.git_object
			if err := nativeError("validate index object", C.git_object_lookup(&object, repo, &id, kind)); err != nil {
				free(path)
				return err
			}
			C.git_object_free(object)
		}
		code := C.task_index_add(index, path, &id, C.uint(edit.Mode))
		free(path)
		if err := nativeError("update index entry", code); err != nil {
			return err
		}
	}
	return nil
}

// EditTree constructs a tree from a commit plus selected edits entirely in
// memory. A zero base starts an empty tree. The real index is never involved.
func (r *Repository) EditTree(base ID, edits []TreeEdit) (ID, error) {
	var result ID
	err := r.callNative("edit tree", false, func(repo *C.git_repository) error {
		var index *C.git_index
		if err := nativeError("create memory index", C.git_index_new(&index)); err != nil {
			return err
		}
		defer C.git_index_free(index)
		if base != (ID{}) {
			tree, err := commitTree(repo, base)
			if err != nil {
				return err
			}
			defer C.git_tree_free(tree)
			if err := nativeError("read base tree", C.git_index_read_tree(index, tree)); err != nil {
				return err
			}
		}
		if err := editIndex(repo, index, edits); err != nil {
			return err
		}
		var id C.git_oid
		if err := nativeError("write edited tree", C.git_index_write_tree_to(&id, index, repo)); err != nil {
			return err
		}
		result = objectID(&id)
		return nil
	})
	return result, err
}

// EditIndexFile edits an isolated index prepared by the caller. It refuses the
// real index path; callers own real-index locking and atomic installation. The
// optional base initializes a missing index from a commit. Existing conflict
// stages and unrelated entry flags survive edits to other paths.
func (r *Repository) EditIndexFile(path string, base ID, edits []TreeEdit) error {
	absolute, err := filepath.Abs(path)
	if err != nil {
		return err
	}
	return r.call("edit isolated index", func(repo *C.git_repository) error {
		if err := r.validateRepositoryIndex(repo); err != nil {
			return err
		}
		if err := r.validateIndexFormat(path); err != nil {
			return err
		}
		var real *C.git_index
		if err := nativeError("locate real index", C.git_repository_index(&real, repo)); err != nil {
			return err
		}
		defer C.git_index_free(real)
		realPath := filepath.Clean(C.GoString(C.git_index_path(real)))
		parent, err := filepath.EvalSymlinks(filepath.Dir(absolute))
		if err != nil {
			return err
		}
		absolute = filepath.Join(parent, filepath.Base(absolute))
		realParent, err := filepath.EvalSymlinks(filepath.Dir(realPath))
		if err != nil {
			return err
		}
		if absolute == filepath.Join(realParent, filepath.Base(realPath)) {
			return errors.New("refusing to edit real index without publication protocol")
		}
		info, err := os.Lstat(absolute)
		if err != nil && !errors.Is(err, os.ErrNotExist) {
			return err
		}
		if info != nil {
			if !info.Mode().IsRegular() {
				return errors.New("isolated index must be a regular file, not a symlink or directory")
			}
			realInfo, err := os.Stat(realPath)
			if err != nil && !errors.Is(err, os.ErrNotExist) {
				return err
			}
			if realInfo != nil && os.SameFile(info, realInfo) {
				return errors.New("isolated index aliases the real index")
			}
			if base != (ID{}) {
				return errors.New("refusing to replace an existing isolated index with a base tree")
			}
		}
		name, err := cstring(absolute)
		if err != nil {
			return err
		}
		defer free(name)
		var index *C.git_index
		if err := nativeError("open isolated index", C.git_index_open(&index, name)); err != nil {
			return err
		}
		defer C.git_index_free(index)
		if base != (ID{}) {
			tree, err := commitTree(repo, base)
			if err != nil {
				return err
			}
			defer C.git_tree_free(tree)
			if err := nativeError("initialize isolated index", C.git_index_read_tree(index, tree)); err != nil {
				return err
			}
		}
		if err := editIndex(repo, index, edits); err != nil {
			return err
		}
		return nativeError("write isolated index", C.git_index_write(index))
	})
}
