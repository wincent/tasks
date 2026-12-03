package git

/*
#include <git2.h>
#include <git2/sys/errors.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

static int task_sparse_checkout(git_repository *repo, git_tree *base,
                                git_index *target, char **paths, size_t count) {
    git_checkout_options opts = GIT_CHECKOUT_OPTIONS_INIT;
    opts.checkout_strategy = GIT_CHECKOUT_SAFE |
        GIT_CHECKOUT_DONT_OVERWRITE_IGNORED | GIT_CHECKOUT_DONT_UPDATE_INDEX |
        GIT_CHECKOUT_DISABLE_PATHSPEC_MATCH | GIT_CHECKOUT_RECREATE_MISSING;
    opts.baseline = base;
    opts.paths.strings = paths;
    opts.paths.count = count;
    return git_checkout_index(repo, target, &opts);
}

static int task_ascii_strcasecmp(const char *a, const char *b) {
    while (*a && *b) {
        unsigned char ca = (unsigned char)*a++;
        unsigned char cb = (unsigned char)*b++;
        if (ca >= 'A' && ca <= 'Z') ca += 'a' - 'A';
        if (cb >= 'A' && cb <= 'Z') cb += 'a' - 'A';
        if (ca != cb) return (int)ca - (int)cb;
    }
    return (int)(unsigned char)*a - (int)(unsigned char)*b;
}

static const git_index_entry *task_index_get_exact(git_index *index, const char *path) {
    if (!index) return NULL;
    if ((git_index_caps(index) & GIT_INDEX_CAPABILITY_IGNORE_CASE) == 0) {
        return git_index_get_bypath(index, path, 0);
    }
    const git_index_entry *e = git_index_get_bypath(index, path, 0);
    if (e && strcmp(e->path, path) == 0) {
        return e;
    }
    size_t pos = 0;
    if (git_index_find(&pos, index, path) != 0) {
        return NULL;
    }
    size_t count = git_index_entrycount(index);
    for (size_t i = pos; i < count; i++) {
        e = git_index_get_byindex(index, i);
        if (task_ascii_strcasecmp(e->path, path) != 0) break;
        if (GIT_INDEX_ENTRY_STAGE(e) == 0 && strcmp(e->path, path) == 0) {
            return e;
        }
    }
    for (size_t i = pos; i > 0; i--) {
        e = git_index_get_byindex(index, i - 1);
        if (task_ascii_strcasecmp(e->path, path) != 0) break;
        if (GIT_INDEX_ENTRY_STAGE(e) == 0 && strcmp(e->path, path) == 0) {
            return e;
        }
    }
    return NULL;
}

static int task_sparse_valid(git_index *index, const char *path, int valid) {
    const git_index_entry *old = task_index_get_exact(index, path);
    if (!old) return 0;
    git_index_entry entry = *old;
    if (valid) entry.flags |= GIT_INDEX_ENTRY_VALID;
    else entry.flags &= ~GIT_INDEX_ENTRY_VALID;
    return git_index_add(index, &entry);
}

static int task_sparse_update(git_index *index, const git_index_entry *target,
                              int skip) {
    git_index_entry entry = *target;
    const git_index_entry *old = task_index_get_exact(index, target->path);
    if (old) {
        entry.flags = old->flags;
        entry.flags_extended = old->flags_extended;
    }
    entry.flags_extended &= ~GIT_INDEX_ENTRY_SKIP_WORKTREE;
    if (skip) {
        entry.flags |= GIT_INDEX_ENTRY_EXTENDED;
        entry.flags_extended |= GIT_INDEX_ENTRY_SKIP_WORKTREE;
    }
    return git_index_add(index, &entry);
}

static int task_sparse_remove(git_index *index, const char *path) {
    if (!task_index_get_exact(index, path)) {
        return 0;
    }
    int code = git_index_remove_bypath(index, path);
    return code == GIT_ENOTFOUND ? 0 : code;
}

static int task_sparse_entry_equal(const git_index_entry *a, const git_index_entry *b) {
    if (!a && !b) return 1;
    if (!a || !b) return 0;
    return a->mode == b->mode && git_oid_equal(&a->id, &b->id) != 0;
}

static const git_index_entry *task_next_stage0(git_index *index, size_t *pos, size_t count) {
    while (*pos < count) {
        const git_index_entry *e = git_index_get_byindex(index, *pos);
        if (GIT_INDEX_ENTRY_STAGE(e) == 0) {
            return e;
        }
        (*pos)++;
    }
    return NULL;
}

typedef struct {
    const char *path;
    size_t path_len;
    const git_index_entry *entry;
    unsigned char changed;
    unsigned char has_next;
    unsigned char next_regular;
    unsigned char staged_conflict;
} task_sparse_diff_item;

typedef struct {
    task_sparse_diff_item *items;
    size_t count;
    size_t cap;
    const char *staged_conflict_path;
} task_sparse_diff;

static void task_sparse_diff_free(task_sparse_diff *diff) {
    free(diff->items);
    diff->items = NULL;
    diff->count = 0;
    diff->cap = 0;
    diff->staged_conflict_path = NULL;
}

static int task_sparse_diff_push(task_sparse_diff *diff,
                                 const char *path,
                                 const git_index_entry *entry,
                                 int changed,
                                 int has_next,
                                 int next_regular,
                                 int staged_conflict) {
    if (diff->count == diff->cap) {
        size_t cap = diff->cap ? diff->cap : 16;
        if (diff->cap) {
            if (cap > SIZE_MAX / 2) {
                git_error_set_oom();
                return GIT_ERROR;
            }
            cap *= 2;
        }
        if (cap > SIZE_MAX / sizeof(task_sparse_diff_item)) {
            git_error_set_oom();
            return GIT_ERROR;
        }
        task_sparse_diff_item *next = realloc(diff->items, cap * sizeof(task_sparse_diff_item));
        if (!next) {
            git_error_set_oom();
            return GIT_ERROR;
        }
        diff->items = next;
        diff->cap = cap;
    }
    task_sparse_diff_item *item = &diff->items[diff->count++];
    item->path = path;
    item->path_len = strlen(path);
    item->entry = entry;
    item->changed = changed ? 1 : 0;
    item->has_next = has_next ? 1 : 0;
    item->next_regular = next_regular ? 1 : 0;
    item->staged_conflict = staged_conflict ? 1 : 0;
    return 0;
}

static int task_sparse_diff_visit(task_sparse_diff *out,
                                  const char *path,
                                  const git_index_entry *old,
                                  const git_index_entry *next,
                                  const git_index_entry *entry,
                                  int check_staged_all,
                                  int include_unchanged_after) {
    int staged_conflict = !task_sparse_entry_equal(old, entry) &&
                          !task_sparse_entry_equal(entry, next);
    if (check_staged_all && staged_conflict) {
        out->staged_conflict_path = path;
        return 1;
    }
    int changed = !task_sparse_entry_equal(old, next);
    if (!changed && (!include_unchanged_after || next == NULL)) {
        return 0;
    }
    int next_regular = next != NULL &&
                       (next->mode == GIT_FILEMODE_BLOB || next->mode == GIT_FILEMODE_BLOB_EXECUTABLE);
    return task_sparse_diff_push(out, path, entry, changed, next != NULL, next_regular, staged_conflict);
}

static int task_sparse_diff_item_cmp(const void *a, const void *b) {
    const task_sparse_diff_item *ia = (const task_sparse_diff_item *)a;
    const task_sparse_diff_item *ib = (const task_sparse_diff_item *)b;
    return strcmp(ia->path, ib->path);
}

static int task_sparse_walk(task_sparse_diff *out,
                            git_index *before,
                            git_index *after,
                            git_index *current,
                            int check_staged_all,
                            int include_unchanged_after) {
    memset(out, 0, sizeof(*out));
    int before_ic = before && (git_index_caps(before) & GIT_INDEX_CAPABILITY_IGNORE_CASE);
    int after_ic = after && (git_index_caps(after) & GIT_INDEX_CAPABILITY_IGNORE_CASE);
    int current_ic = current && (git_index_caps(current) & GIT_INDEX_CAPABILITY_IGNORE_CASE);

    size_t bn = before ? git_index_entrycount(before) : 0;
    size_t an = after ? git_index_entrycount(after) : 0;
    size_t cn = current ? git_index_entrycount(current) : 0;

    if (!before_ic && !after_ic && !current_ic) {
        size_t bi = 0, ai = 0, ci = 0;
        for (;;) {
            const git_index_entry *be = task_next_stage0(before, &bi, bn);
            const git_index_entry *ae = task_next_stage0(after, &ai, an);
            const git_index_entry *ce = task_next_stage0(current, &ci, cn);
            if (!be && !ae && !ce) break;

            const char *path = NULL;
            if (be) path = be->path;
            if (ae && (!path || strcmp(ae->path, path) < 0)) path = ae->path;
            if (ce && (!path || strcmp(ce->path, path) < 0)) path = ce->path;

            const git_index_entry *old = NULL, *next = NULL, *entry = NULL;
            if (be && strcmp(be->path, path) == 0) { old = be; bi++; }
            if (ae && strcmp(ae->path, path) == 0) { next = ae; ai++; }
            if (ce && strcmp(ce->path, path) == 0) { entry = ce; ci++; }

            int res = task_sparse_diff_visit(out, path, old, next, entry,
                                             check_staged_all, include_unchanged_after);
            if (res < 0) {
                task_sparse_diff_free(out);
                return res;
            }
            if (res > 0) return 0;
        }
        return 0;
    }

    if (!before_ic && !after_ic) {
        // before and after are case-sensitively sorted; current is case-insensitively
        // sorted (e.g. core.ignoreCase=true). Walk (before, after) in sorted order
        // and look up current via libgit2's index lookup.
        size_t bi = 0, ai = 0;
        size_t matched_exact = 0;
        for (;;) {
            const git_index_entry *be = task_next_stage0(before, &bi, bn);
            const git_index_entry *ae = task_next_stage0(after, &ai, an);
            if (!be && !ae) break;

            const char *path = NULL;
            if (be) path = be->path;
            if (ae && (!path || strcmp(ae->path, path) < 0)) path = ae->path;

            const git_index_entry *old = NULL, *next = NULL;
            if (be && strcmp(be->path, path) == 0) { old = be; bi++; }
            if (ae && strcmp(ae->path, path) == 0) { next = ae; ai++; }

            const git_index_entry *entry = task_index_get_exact(current, path);
            if (entry) {
                matched_exact++;
            }

            int res = task_sparse_diff_visit(out, path, old, next, entry,
                                             check_staged_all, include_unchanged_after);
            if (res < 0) {
                task_sparse_diff_free(out);
                return res;
            }
            if (res > 0) return 0;
        }
        if (check_staged_all && current &&
            (git_index_has_conflicts(current) != 0 || matched_exact != cn)) {
            const char *best = NULL;
            for (size_t ci = 0; ci < cn; ci++) {
                const git_index_entry *ce = git_index_get_byindex(current, ci);
                if (GIT_INDEX_ENTRY_STAGE(ce) != 0) continue;
                if (before && git_index_get_bypath(before, ce->path, 0) != NULL) continue;
                if (after && git_index_get_bypath(after, ce->path, 0) != NULL) continue;
                if (!best || strcmp(ce->path, best) < 0) {
                    best = ce->path;
                }
            }
            if (best) {
                out->staged_conflict_path = best;
            }
        }
        return 0;
    }

    // Defensive fallback if before or after ever had IGNORE_CASE set.
    const char *best_staged = NULL;
    for (size_t bi = 0; bi < bn; bi++) {
        const git_index_entry *be = git_index_get_byindex(before, bi);
        if (GIT_INDEX_ENTRY_STAGE(be) != 0) continue;
        const git_index_entry *next = task_index_get_exact(after, be->path);
        const git_index_entry *entry = task_index_get_exact(current, be->path);
        int res = task_sparse_diff_visit(out, be->path, be, next, entry,
                                         check_staged_all, include_unchanged_after);
        if (res < 0) {
            task_sparse_diff_free(out);
            return res;
        }
        if (res > 0) {
            if (!best_staged || strcmp(be->path, best_staged) < 0) best_staged = be->path;
            out->staged_conflict_path = NULL;
        }
    }
    for (size_t ai = 0; ai < an; ai++) {
        const git_index_entry *ae = git_index_get_byindex(after, ai);
        if (GIT_INDEX_ENTRY_STAGE(ae) != 0) continue;
        if (task_index_get_exact(before, ae->path) != NULL) continue;
        const git_index_entry *entry = task_index_get_exact(current, ae->path);
        int res = task_sparse_diff_visit(out, ae->path, NULL, ae, entry,
                                         check_staged_all, include_unchanged_after);
        if (res < 0) {
            task_sparse_diff_free(out);
            return res;
        }
        if (res > 0) {
            if (!best_staged || strcmp(ae->path, best_staged) < 0) best_staged = ae->path;
            out->staged_conflict_path = NULL;
        }
    }
    if (check_staged_all && current) {
        for (size_t ci = 0; ci < cn; ci++) {
            const git_index_entry *ce = git_index_get_byindex(current, ci);
            if (GIT_INDEX_ENTRY_STAGE(ce) != 0) continue;
            if (task_index_get_exact(before, ce->path) != NULL) continue;
            if (task_index_get_exact(after, ce->path) != NULL) continue;
            if (!best_staged || strcmp(ce->path, best_staged) < 0) best_staged = ce->path;
        }
    }
    if (best_staged) {
        out->staged_conflict_path = best_staged;
        return 0;
    }
    if (out->count > 1) {
        qsort(out->items, out->count, sizeof(task_sparse_diff_item), task_sparse_diff_item_cmp);
    }
    return 0;
}

typedef struct {
    const char **paths;
    size_t count;
    size_t cap;
    int has_case_collision;
} task_sparse_paths;

static void task_sparse_paths_free(task_sparse_paths *list) {
    free(list->paths);
    list->paths = NULL;
    list->count = 0;
    list->cap = 0;
}

static int task_sparse_collect_skip_candidates(task_sparse_paths *out, git_index *index) {
    memset(out, 0, sizeof(*out));
    const char *previous = NULL;
    int ignore_case = git_index_caps(index) & GIT_INDEX_CAPABILITY_IGNORE_CASE;
    size_t count = git_index_entrycount(index);
    for (size_t i = 0; i < count; i++) {
        const git_index_entry *e = git_index_get_byindex(index, i);
        if (GIT_INDEX_ENTRY_STAGE(e) != 0) continue;
        if (ignore_case && !out->has_case_collision) {
            // In an ignore-case index the aliases sort next to each other.
            out->has_case_collision = previous && task_ascii_strcasecmp(previous, e->path) == 0;
            previous = e->path;
        }
        if ((e->flags_extended & GIT_INDEX_ENTRY_SKIP_WORKTREE) == 0) continue;
        if ((e->flags & GIT_INDEX_ENTRY_VALID) != 0) continue;
        if (out->count == out->cap) {
            size_t cap = out->cap ? out->cap : 16;
            if (out->cap) {
                if (cap > SIZE_MAX / 2) {
                    git_error_set_oom();
                    task_sparse_paths_free(out);
                    return GIT_ERROR;
                }
                cap *= 2;
            }
            if (cap > SIZE_MAX / sizeof(const char *)) {
                git_error_set_oom();
                task_sparse_paths_free(out);
                return GIT_ERROR;
            }
            const char **next = realloc(out->paths, cap * sizeof(const char *));
            if (!next) {
                git_error_set_oom();
                task_sparse_paths_free(out);
                return GIT_ERROR;
            }
            out->paths = next;
            out->cap = cap;
        }
        out->paths[out->count++] = e->path;
    }
    return 0;
}

static int task_copy_index(git_index **out, git_index *source) {
    git_index *result = NULL;
    int error = git_index_new(&result);
    if (error < 0) return error;
    size_t count = git_index_entrycount(source);
    for (size_t i = 0; i < count; i++) {
        error = git_index_add(result, git_index_get_byindex(source, i));
        if (error < 0) {
            git_index_free(result);
            return error;
        }
    }
    *out = result;
    return 0;
}

static int task_index_has_sparse_flags(git_index *index) {
    size_t count = git_index_entrycount(index);
    for (size_t i = 0; i < count; i++) {
        const git_index_entry *e = git_index_get_byindex(index, i);
        if ((e->flags & GIT_INDEX_ENTRY_VALID) != 0 || e->flags_extended != 0) {
            return 1;
        }
    }
    return 0;
}

static int task_sparse_clean_matches(int *matches,
                                     git_repository *repo,
                                     const char *path,
                                     const git_oid *expected,
                                     const char *raw,
                                     size_t raw_len,
                                     const char **failed_op) {
    git_filter_list *filters = NULL;
    int error = git_filter_list_load(&filters, repo, NULL, path, GIT_FILTER_TO_ODB, 0);
    if (error < 0) {
        *failed_op = "load sparse clean filters";
        return error;
    }
    git_oid id;
    if (!filters) {
        error = git_odb_hash(&id, raw, raw_len, GIT_OBJECT_BLOB);
        if (error < 0) {
            *failed_op = "hash sparse content";
            return error;
        }
        *matches = git_oid_equal(&id, expected) != 0;
        return 0;
    }
    git_buf output = {0};
    error = git_filter_list_apply_to_buffer(&output, filters, raw, raw_len);
    git_filter_list_free(filters);
    if (error < 0) {
        git_buf_dispose(&output);
        *failed_op = "clean sparse content";
        return error;
    }
    error = git_odb_hash(&id, output.ptr, output.size, GIT_OBJECT_BLOB);
    git_buf_dispose(&output);
    if (error < 0) {
        *failed_op = "hash sparse content";
        return error;
    }
    *matches = git_oid_equal(&id, expected) != 0;
    return 0;
}
*/
import "C"

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"unsafe"

	"github.com/wincent/tasks/internal/state"
)

type sparsePolicy struct {
	enabled  bool
	patterns sparsePatterns
}

func readSparsePolicy(repo *C.git_repository) (sparsePolicy, error) {
	var policy sparsePolicy
	var config *C.git_config
	if err := nativeError("read sparse configuration", C.git_repository_config_snapshot(&config, repo)); err != nil {
		return policy, err
	}
	defer C.git_config_free(config)
	readBool := func(key string) (bool, error) {
		name, _ := cstring(key)
		defer free(name)
		var value C.int
		code := C.git_config_get_bool(&value, config, name)
		if code == C.GIT_ENOTFOUND {
			return false, nil
		}
		return value != 0, nativeError("read "+key, code)
	}
	var err error
	policy.enabled, err = readBool("core.sparseCheckout")
	if err != nil || !policy.enabled {
		return policy, err
	}
	ignoreCase, err := readBool("core.ignoreCase")
	if err != nil {
		return policy, err
	}
	// sparse-checkout is per-worktree, even when the ordinary info directory
	// comes from the common repository. Never fall back to another worktree's file.
	path := filepath.Join(C.GoString(C.git_repository_path(repo)), "info", "sparse-checkout")
	data, err := readRegularFile(path)
	if errors.Is(err, errNotRegularFile) {
		return policy, errors.New("sparse-checkout patterns must be a regular file")
	}
	if err != nil {
		return policy, fmt.Errorf("read sparse-checkout patterns: %w", err)
	}
	policy.patterns, err = parseSparsePatterns(string(data), ignoreCase)
	return policy, err
}

func sparseOmitted(policy sparsePolicy, index *C.git_index, path *C.char) bool {
	if policy.enabled {
		return !policy.patterns.includes(C.GoString(path))
	}
	entry := C.task_index_get_exact(index, path)
	if entry != nil && entry.flags_extended&C.GIT_INDEX_ENTRY_SKIP_WORKTREE != 0 {
		return true
	}
	return false
}

func sparseOperationPaths(repo *C.git_repository, paths []string, policy sparsePolicy, index *C.git_index) ([]string, error) {
	var selected []string
	if len(paths) > 0 {
		selected = make([]string, 0, len(paths))
		workdir := C.GoString(C.git_repository_workdir(repo))
		for _, path := range paths {
			p, _ := cstring(path)
			omitted := sparseOmitted(policy, index, p)
			free(p)
			_, presentErr := os.Lstat(filepath.Join(workdir, filepath.FromSlash(path)))
			if !omitted || presentErr == nil {
				selected = append(selected, path)
			} else if !errors.Is(presentErr, os.ErrNotExist) {
				return nil, presentErr
			}
		}
	}
	return selected, nil
}

// Include pattern transitions even when the tree content did not change.
func sparseCheckoutPaths(repo *C.git_repository, base, target *C.git_tree, policy sparsePolicy, index *C.git_index) ([]string, error) {
	paths, err := changedOperationPaths(repo, base, target)
	if err != nil {
		return nil, err
	}
	if !policy.enabled {
		return paths, nil
	}
	seen := make(map[string]struct{}, len(paths))
	for _, path := range paths {
		seen[path] = struct{}{}
	}
	matcher := newSparseMatcher(policy.patterns)
	count := C.git_index_entrycount(index)
	for i := C.size_t(0); i < count; i++ {
		e := C.git_index_get_byindex(index, i)
		path := C.GoString(e.path)
		if !matcher.includes(path) != (e.flags_extended&C.GIT_INDEX_ENTRY_SKIP_WORKTREE != 0) {
			if _, ok := seen[path]; !ok {
				seen[path] = struct{}{}
				paths = append(paths, path)
			}
		}
	}
	return paths, nil
}

func configuredBool(repo *C.git_repository, key string, fallback bool) (bool, error) {
	var config *C.git_config
	if err := nativeError("read operation configuration", C.git_repository_config_snapshot(&config, repo)); err != nil {
		return false, err
	}
	defer C.git_config_free(config)
	name, err := cstring(key)
	if err != nil {
		return false, err
	}
	defer free(name)
	var value C.int
	code := C.git_config_get_bool(&value, config, name)
	if code == C.GIT_ENOTFOUND {
		return fallback, nil
	}
	if err := nativeError("read "+key, code); err != nil {
		return false, err
	}
	return value != 0, nil
}

type sparseAliasEntry struct {
	path  string
	entry *C.git_index_entry
}

type sparseAliasLookup struct {
	items   []C.task_sparse_diff_item
	built   bool
	removed map[string][]sparseAliasEntry
}

func (l *sparseAliasLookup) init() {
	if l.built {
		return
	}
	l.built = true
	for _, item := range l.items {
		if item.entry == nil || item.path == nil || item.has_next != 0 {
			continue
		}
		path := C.GoString(item.path)
		key := strings.ToLower(path)
		if l.removed == nil {
			l.removed = make(map[string][]sparseAliasEntry)
		}
		l.removed[key] = append(l.removed[key], sparseAliasEntry{path: path, entry: item.entry})
	}
}

func (l *sparseAliasLookup) findRemoved(workdir, path string, info os.FileInfo) (sparseAliasEntry, bool, error) {
	if l == nil {
		return sparseAliasEntry{}, false, nil
	}
	l.init()
	for _, cand := range l.removed[strings.ToLower(path)] {
		if cand.path == path {
			continue
		}
		candInfo, err := os.Lstat(filepath.Join(workdir, filepath.FromSlash(cand.path)))
		if errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil {
			return sparseAliasEntry{}, false, err
		}
		if !os.SameFile(info, candInfo) {
			continue
		}
		both, err := pathsBothExistInParent(workdir, path, cand.path)
		if err != nil {
			return sparseAliasEntry{}, false, err
		}
		if !both {
			return cand, true, nil
		}
	}
	return sparseAliasEntry{}, false, nil
}

func pathsBothExistInParent(workdir, a, b string) (bool, error) {
	aParts := strings.Split(a, "/")
	bParts := strings.Split(b, "/")
	if len(aParts) != len(bParts) {
		return true, nil
	}
	for i := range aParts {
		if aParts[i] == bParts[i] {
			continue
		}
		parent := workdir
		if i > 0 {
			parent = filepath.Join(workdir, filepath.Join(aParts[:i]...))
		}
		entries, err := os.ReadDir(parent)
		if err != nil {
			return false, err
		}
		var seenA, seenB bool
		for _, e := range entries {
			name := e.Name()
			if name == aParts[i] {
				seenA = true
			} else if name == bParts[i] {
				seenB = true
			}
			if seenA && seenB {
				return true, nil
			}
		}
	}
	return false, nil
}

// Explicitly clean/hash flagged files without writing an object or trusting
// index stat caches. The complete plan is checked before checkout can mutate.
// Callers must flush libgit2's attribute cache and read core.filemode once
// before invoking sparseCheckClean across a batch of paths.
func sparseCheckClean(repo *C.git_repository, workdir string, entry *C.git_index_entry, path string, current *C.git_index, filemode, hasNext bool, aliases *sparseAliasLookup) (present bool, validated bool, err error) {
	full := filepath.Join(workdir, filepath.FromSlash(path))
	info, err := os.Lstat(full)
	if errors.Is(err, os.ErrNotExist) {
		return false, false, nil
	}
	if err != nil {
		return false, false, err
	}
	if entry == nil {
		if info.IsDir() {
			err := filepath.WalkDir(full, func(child string, d os.DirEntry, err error) error {
				if err != nil {
					return err
				}
				if d.IsDir() {
					return nil
				}
				name, err := filepath.Rel(workdir, child)
				if err != nil {
					return err
				}
				name = filepath.ToSlash(name)
				p, _ := cstring(name)
				tracked := C.git_index_get_bypath(current, p, 0)
				free(p)
				if tracked == nil {
					return fmt.Errorf("checkout would overwrite untracked or ignored path %q", name)
				}
				_, _, err = sparseCheckClean(repo, workdir, tracked, name, current, filemode, hasNext, nil)
				return err
			})
			return true, false, err
		}
		if hasNext {
			alias, ok, err := aliases.findRemoved(workdir, path, info)
			if err != nil {
				return true, false, err
			}
			if ok {
				return sparseCheckClean(repo, workdir, alias.entry, alias.path, current, filemode, false, nil)
			}
		}
		return true, false, fmt.Errorf("checkout would overwrite untracked or ignored path %q", path)
	}
	if entry.mode == 0120000 && info.Mode()&os.ModeSymlink != 0 {
		target, err := os.Readlink(full)
		if err != nil {
			return true, false, err
		}
		data := []byte(target)
		var id C.git_oid
		var input unsafe.Pointer
		if len(data) > 0 {
			input = unsafe.Pointer(&data[0])
		}
		if err := nativeError("hash sparse content", C.git_odb_hash(&id, input, C.size_t(len(data)), C.GIT_OBJECT_BLOB)); err != nil {
			return true, false, err
		}
		if C.git_oid_equal(&id, &entry.id) == 0 {
			return true, false, fmt.Errorf("checkout would overwrite dirty path %q", path)
		}
		return true, false, nil
	}
	if (entry.mode == 0100644 || entry.mode == 0100755) && info.Mode().IsRegular() {
		if err := validateOperationPathNoFlush(repo, path, cleanFilterKeys, false); err != nil {
			return true, false, err
		}
		file, openedInfo, err := openRegularFile(full)
		if err != nil {
			if errors.Is(err, errNotRegularFile) {
				return true, false, fmt.Errorf("checkout would overwrite changed file type at %q", path)
			}
			return true, false, err
		}
		raw, readErr := state.ReadPreallocated(file, openedInfo.Size())
		closeErr := file.Close()
		if readErr != nil {
			return true, false, readErr
		}
		if closeErr != nil {
			return true, false, closeErr
		}
		if err := validateEncodingContent(repo, path, raw, true, false); err != nil {
			return true, false, err
		}
		if filemode && ((openedInfo.Mode()&0111 != 0) != (entry.mode == 0100755)) {
			return true, false, fmt.Errorf("checkout would overwrite dirty mode at %q", path)
		}
		p, err := cstring(path)
		if err != nil {
			return true, false, err
		}
		defer free(p)
		var input *C.char
		if len(raw) > 0 {
			input = (*C.char)(unsafe.Pointer(&raw[0]))
		}
		var matches C.int
		var failedOp *C.char
		code := C.task_sparse_clean_matches(&matches, repo, p, &entry.id, input, C.size_t(len(raw)), &failedOp)
		if code < 0 {
			op := "clean sparse content"
			if failedOp != nil {
				op = C.GoString(failedOp)
			}
			return true, false, nativeError(op, code)
		}
		if matches == 0 {
			return true, false, fmt.Errorf("checkout would overwrite dirty path %q", path)
		}
		return true, true, nil
	}
	return true, false, fmt.Errorf("checkout would overwrite changed file type at %q", path)
}

type sparseUpdate struct {
	path    string
	omitted bool
}
type sparsePlan struct {
	updates  []sparseUpdate
	selected []string
}

func planSparseMerge(repo *C.git_repository, before, after, current *C.git_index) (sparsePlan, error) {
	var plan sparsePlan
	hasConflicts := C.git_index_has_conflicts(current) != 0 || C.git_index_has_conflicts(after) != 0
	var policy sparsePolicy
	var policyErr error
	if !hasConflicts {
		policy, policyErr = readSparsePolicy(repo)
	}
	var includeUnchanged C.int
	if !hasConflicts && policyErr == nil && policy.enabled {
		includeUnchanged = 1
	}
	var diff C.task_sparse_diff
	if err := nativeError("walk sparse merge index", C.task_sparse_walk(&diff, before, after, current, 1, includeUnchanged)); err != nil {
		return plan, err
	}
	defer C.task_sparse_diff_free(&diff)
	// Native merge refuses staging anywhere unless it already equals the result.
	// Check this before it can write MERGE_HEAD or produce source ODB objects.
	if diff.staged_conflict_path != nil {
		return plan, fmt.Errorf("merge would overwrite staged changes at %q", C.GoString(diff.staged_conflict_path))
	}
	if C.git_index_has_conflicts(current) != 0 {
		return plan, errors.New("checkout requires an index without conflicts")
	}
	if C.git_index_has_conflicts(after) != 0 {
		return plan, ErrMergeConflict
	}
	if policyErr != nil {
		return plan, policyErr
	}
	return planSparseIndexWithDiff(repo, policy, after, current, &diff)
}

func planSparseIndex(repo *C.git_repository, policy sparsePolicy, before, after, current *C.git_index) (sparsePlan, error) {
	var plan sparsePlan
	if C.git_index_has_conflicts(current) != 0 {
		return plan, errors.New("checkout requires an index without conflicts")
	}
	var includeUnchanged C.int
	if policy.enabled {
		includeUnchanged = 1
	}
	var diff C.task_sparse_diff
	if err := nativeError("walk sparse index", C.task_sparse_walk(&diff, before, after, current, 0, includeUnchanged)); err != nil {
		return plan, err
	}
	defer C.task_sparse_diff_free(&diff)
	return planSparseIndexWithDiff(repo, policy, after, current, &diff)
}

func planSparseIndexWithDiff(repo *C.git_repository, policy sparsePolicy, after, current *C.git_index, diff *C.task_sparse_diff) (sparsePlan, error) {
	var plan sparsePlan
	var remainingSelected []string
	var smudge []string
	diffCount, err := nativeSliceCount(unsafe.Pointer(diff.items), uint64(diff.count), "sparse diff")
	if err != nil {
		return plan, err
	}
	if diffCount > 0 {
		if err := nativeError("refresh attributes", C.git_attr_cache_flush(repo)); err != nil {
			return plan, err
		}
		filemode, err := configuredBool(repo, "core.filemode", true)
		if err != nil {
			return plan, err
		}
		workdir := C.GoString(C.git_repository_workdir(repo))
		items := unsafe.Slice(diff.items, diffCount)
		aliases := &sparseAliasLookup{items: items}
		matcher := newSparseMatcher(policy.patterns)
		for _, item := range items {
			wasOmitted := item.entry != nil && item.entry.flags_extended&C.GIT_INDEX_ENTRY_SKIP_WORKTREE != 0
			omitted := wasOmitted
			if policy.enabled {
				pathView, err := nativeStringView(unsafe.Pointer(item.path), uint64(item.path_len), "sparse diff path")
				if err != nil {
					return plan, err
				}
				omitted = !matcher.includes(pathView)
			}
			transition := item.has_next != 0 && omitted != wasOmitted
			if item.changed == 0 && !transition {
				continue
			}
			if item.path == nil {
				return plan, errors.New("sparse diff path is null")
			}
			name := C.GoString(item.path)
			if item.staged_conflict != 0 {
				return plan, fmt.Errorf("checkout would overwrite staged changes at %q", name)
			}
			present, validated, err := sparseCheckClean(repo, workdir, item.entry, name, current, filemode, item.has_next != 0, aliases)
			if err != nil {
				return plan, err
			}
			plan.updates = append(plan.updates, sparseUpdate{name, omitted})
			if !omitted || present {
				plan.selected = append(plan.selected, name)
				if !validated {
					remainingSelected = append(remainingSelected, name)
				}
			}
			if !omitted && item.next_regular != 0 {
				smudge = append(smudge, name)
			}
		}
	}
	if len(remainingSelected) > 0 {
		if err := validateWorktreeContentNoFlush(repo, remainingSelected); err != nil {
			return plan, err
		}
	}
	if len(smudge) > 0 {
		err = withAttributeIndex(repo, current, after, func() error {
			if err := validateOperationPaths(repo, smudge, "smudge", true); err != nil {
				return err
			}
			return validateIndexContent(repo, after, smudge)
		})
	}
	return plan, err
}

// Borrow a clean on-disk index for exact-case operations. The callback must
// write any changes it wants to keep before the original index is reloaded.
func withCaseSensitiveDiskIndex(index *C.git_index, f func() error) (err error) {
	caps := C.git_index_caps(index)
	if caps&C.GIT_INDEX_CAPABILITY_IGNORE_CASE == 0 {
		return f()
	}
	defer func() {
		restore := nativeError("restore index capabilities", C.git_index_set_caps(index, caps))
		reload := nativeError("reload restored index", C.git_index_read(index, 1))
		err = errors.Join(err, restore, reload)
	}()
	if err := nativeError("clear index ignore-case capability", C.git_index_set_caps(index, caps&^C.GIT_INDEX_CAPABILITY_IGNORE_CASE)); err != nil {
		return err
	}
	// Changing the capability re-sorts the entries but does not rehash
	// libgit2's path lookup table. Rebuild it before mutating the index.
	if err := nativeError("reload case-sensitive index", C.git_index_read(index, 1)); err != nil {
		return err
	}
	return f()
}

// libgit2's one-sided workdir diff honors assume-valid, but not skip-worktree.
// Temporarily mark only verified absent skipped entries for native merge's
// safety diff. The native dry run must never write this borrowed index.
func withSparseMergeFlags(repo *C.git_repository, index *C.git_index, f func() error) error {
	var candidates C.task_sparse_paths
	if err := nativeError("scan sparse merge flags", C.task_sparse_collect_skip_candidates(&candidates, index)); err != nil {
		return err
	}
	candidateCount, countErr := nativeSliceCount(unsafe.Pointer(candidates.paths), uint64(candidates.count), "sparse merge candidates")
	if countErr != nil {
		C.task_sparse_paths_free(&candidates)
		return countErr
	}
	hasCaseCollision := candidates.has_case_collision != 0
	if candidateCount == 0 && !hasCaseCollision {
		C.task_sparse_paths_free(&candidates)
		return f()
	}
	paths := make([]string, candidateCount)
	for i, cpath := range unsafe.Slice(candidates.paths, candidateCount) {
		if cpath == nil {
			C.task_sparse_paths_free(&candidates)
			return errors.New("sparse merge candidate path is null")
		}
		paths[i] = C.GoString(cpath)
	}
	C.task_sparse_paths_free(&candidates)

	if !hasCaseCollision {
		return maskSparseMergeFlags(repo, index, paths, f)
	}
	// Use exact casing for both the temporary flag edits and native merge's
	// index safety diff, which would otherwise conflate the colliding paths.
	return withCaseSensitiveDiskIndex(index, func() error {
		return maskSparseMergeFlags(repo, index, paths, f)
	})
}

func maskSparseMergeFlags(repo *C.git_repository, index *C.git_index, paths []string, f func() error) (err error) {
	var marked []string
	defer func() {
		for _, path := range marked {
			p, _ := cstring(path)
			err = errors.Join(err, nativeError("restore sparse merge flags", C.task_sparse_valid(index, p, 0)))
			free(p)
		}
	}()
	workdir := C.GoString(C.git_repository_workdir(repo))
	for _, path := range paths {
		_, statErr := os.Lstat(filepath.Join(workdir, filepath.FromSlash(path)))
		if errors.Is(statErr, os.ErrNotExist) {
			p, _ := cstring(path)
			maskErr := nativeError("mask absent sparse merge path", C.task_sparse_valid(index, p, 1))
			free(p)
			if maskErr != nil {
				return maskErr
			}
			marked = append(marked, path)
		} else if statErr != nil {
			return statErr
		}
	}
	return f()
}

func copySparseIndex(source *C.git_index) (*C.git_index, error) {
	var result *C.git_index
	if err := nativeError("copy index", C.task_copy_index(&result, source)); err != nil {
		return nil, err
	}
	return result, nil
}

func applySparseIndex(repo *C.git_repository, base *C.git_tree, after, current *C.git_index, plan sparsePlan) error {
	if len(plan.selected) > 0 {
		hasOmitted := false
		for _, u := range plan.updates {
			if u.omitted {
				hasOmitted = true
				break
			}
		}
		visible := after
		if hasOmitted {
			var err error
			visible, err = copySparseIndex(after)
			if err != nil {
				return err
			}
			defer C.git_index_free(visible)
			for _, u := range plan.updates {
				if u.omitted {
					p, _ := cstring(u.path)
					code := C.task_sparse_remove(visible, p)
					free(p)
					if err := nativeError("omit sparse target", code); err != nil {
						return err
					}
				}
			}
		}
		array := C.malloc(C.size_t(len(plan.selected)) * C.size_t(unsafe.Sizeof(uintptr(0))))
		if array == nil {
			return errors.New("allocate sparse paths")
		}
		defer C.free(array)
		pointers := unsafe.Slice((**C.char)(array), len(plan.selected))
		for i := range pointers {
			pointers[i] = nil
		}
		defer func() {
			for _, ptr := range pointers {
				free(ptr)
			}
		}()
		for i, p := range plan.selected {
			pointers[i], _ = cstring(p)
		}
		if err := nativeError("checkout sparse selection", C.task_sparse_checkout(repo, base, visible, (**C.char)(array), C.size_t(len(plan.selected)))); err != nil {
			return err
		}
	}
	if len(plan.updates) == 0 {
		return nativeError("write sparse index", C.git_index_write(current))
	}
	// Keep exact-case lookups through the write: libgit2 uses its path
	// lookup table during write-time stat checks as well as during edits.
	return withCaseSensitiveDiskIndex(current, func() error {
		if err := updateSparseIndex(after, current, plan.updates); err != nil {
			return err
		}
		return nativeError("write sparse index", C.git_index_write(current))
	})
}

func updateSparseIndex(after, current *C.git_index, updates []sparseUpdate) error {
	// Apply deletions before additions, including for case-only renames.
	for _, u := range updates {
		p, _ := cstring(u.path)
		next := C.task_index_get_exact(after, p)
		var code C.int
		if next == nil {
			code = C.task_sparse_remove(current, p)
		}
		free(p)
		if err := nativeError("update sparse index", code); err != nil {
			return err
		}
	}
	for _, u := range updates {
		p, _ := cstring(u.path)
		next := C.task_index_get_exact(after, p)
		var code C.int
		if next != nil {
			var skip C.int
			if u.omitted {
				skip = 1
			}
			code = C.task_sparse_update(current, next, skip)
		}
		free(p)
		if err := nativeError("update sparse index", code); err != nil {
			return err
		}
	}
	return nil
}

func checkoutPreservingSparse(repo *C.git_repository, base, target *C.git_tree, policy sparsePolicy, current *C.git_index, ordinary func() error) error {
	adapt := policy.enabled || C.task_index_has_sparse_flags(current) != 0
	if !adapt {
		return ordinary()
	}
	var before, after *C.git_index
	if err := nativeError("create sparse baseline", C.git_index_new(&before)); err != nil {
		return err
	}
	defer C.git_index_free(before)
	if base != nil {
		if err := nativeError("read sparse baseline", C.git_index_read_tree(before, base)); err != nil {
			return err
		}
	}
	if err := nativeError("create sparse target", C.git_index_new(&after)); err != nil {
		return err
	}
	defer C.git_index_free(after)
	if err := nativeError("read sparse target", C.git_index_read_tree(after, target)); err != nil {
		return err
	}
	plan, err := planSparseIndex(repo, policy, before, after, current)
	if err != nil {
		return err
	}
	return applySparseIndex(repo, base, after, current, plan)
}
