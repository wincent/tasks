package git

/*
#include <git2.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include "raw_tree.h"

typedef struct {
	size_t name_offset;
	size_t name_len;
	git_oid id;
	uint32_t mode;
	uint8_t present;
} history_tree_change_entry;

typedef struct {
	history_tree_change_entry before;
	history_tree_change_entry after;
} history_tree_change_record;

typedef struct {
	history_tree_change_record *items;
	size_t count;
	size_t cap;
	char *names;
	size_t names_len;
	size_t names_cap;
	size_t limit;
} history_tree_change_buf;

static void history_tree_change_buf_free(history_tree_change_buf *buf) {
	free(buf->items);
	free(buf->names);
	buf->items = NULL;
	buf->names = NULL;
	buf->count = 0;
	buf->cap = 0;
	buf->names_len = 0;
	buf->names_cap = 0;
}

static int history_tree_change_append_name(history_tree_change_buf *buf,
                                           const char *name, size_t len,
                                           size_t *out_offset) {
	if (len > SIZE_MAX - buf->names_len) {
		return -1;
	}
	size_t needed = buf->names_len + len;
	if (needed > buf->names_cap) {
		size_t new_cap = buf->names_cap ? buf->names_cap : 256;
		while (new_cap < needed) {
			if (new_cap > SIZE_MAX / 2) {
				new_cap = needed;
				break;
			}
			new_cap *= 2;
		}
		char *next = (char *)realloc(buf->names, new_cap);
		if (!next) {
			return -1;
		}
		buf->names = next;
		buf->names_cap = new_cap;
	}
	*out_offset = buf->names_len;
	if (len > 0) {
		memcpy(buf->names + buf->names_len, name, len);
	}
	buf->names_len = needed;
	return 0;
}

// Returns 0 on success, 1 if limit exceeded, 2 on OOM.
static int history_tree_change_push(history_tree_change_buf *buf,
                                    const char *before_name, size_t before_len,
                                    const unsigned char *before_oid, uint32_t before_mode,
                                    const char *after_name, size_t after_len,
                                    const unsigned char *after_oid, uint32_t after_mode) {
	if (buf->count == buf->limit) {
		return 1;
	}
	if (buf->count == buf->cap) {
		size_t new_cap = buf->cap ? buf->cap * 2 : 16;
		if (new_cap < buf->cap || new_cap > buf->limit) {
			new_cap = buf->limit;
		}
		if (new_cap > SIZE_MAX / sizeof(history_tree_change_record)) {
			return 2;
		}
		history_tree_change_record *next = (history_tree_change_record *)realloc(
			buf->items, new_cap * sizeof(history_tree_change_record));
		if (!next) {
			return 2;
		}
		buf->items = next;
		buf->cap = new_cap;
	}

	history_tree_change_record rec;
	memset(&rec, 0, sizeof(rec));
	if (before_name != NULL) {
		size_t off = 0;
		if (history_tree_change_append_name(buf, before_name, before_len, &off) < 0) {
			return 2;
		}
		rec.before.name_offset = off;
		rec.before.name_len = before_len;
		memcpy(rec.before.id.id, before_oid, GIT_OID_SHA1_SIZE);
		rec.before.mode = before_mode;
		rec.before.present = 1;
	}
	if (after_name != NULL) {
		if (before_name != NULL && before_len == after_len &&
			memcmp(before_name, after_name, before_len) == 0) {
			rec.after.name_offset = rec.before.name_offset;
		} else {
			size_t off = 0;
			if (history_tree_change_append_name(buf, after_name, after_len, &off) < 0) {
				return 2;
			}
			rec.after.name_offset = off;
		}
		rec.after.name_len = after_len;
		memcpy(rec.after.id.id, after_oid, GIT_OID_SHA1_SIZE);
		rec.after.mode = after_mode;
		rec.after.present = 1;
	}
	buf->items[buf->count++] = rec;
	return 0;
}

// Compare two raw tree ODB buffers without descending into subtrees, skipping
// identical prefix and suffix bytes in 64-bit chunks and parsing only entries
// inside the differing window.
// Returns 0 on success (complete), 1 if limit exceeded, 2 on OOM, or -2 if raw
// tree data is malformed (caller should fall back to git_tree_lookup).
static int history_tree_changes_raw(history_tree_change_buf *buf,
                                    const unsigned char *a, size_t a_len,
                                    const unsigned char *b, size_t b_len) {
	size_t a_pos = 0;
	size_t b_pos = 0;
	size_t suffix_same = 0;
	if (a_len > 0 && b_len > 0) {
		size_t prefix_diff = task_common_prefix(a, a_len, b, b_len);
		while (a_pos < prefix_diff) {
			const unsigned char *nul = (const unsigned char *)memchr(a + a_pos, '\0', a_len - a_pos);
			if (!nul || nul == a + a_pos) {
				return -2;
			}
			size_t after_nul = (size_t)(nul - a) + 1;
			if (a_len - after_nul < GIT_OID_SHA1_SIZE) {
				return -2;
			}
			size_t next = after_nul + GIT_OID_SHA1_SIZE;
			if (next > prefix_diff) {
				break;
			}
			a_pos = next;
			b_pos = next;
		}
		size_t min_len = a_len < b_len ? a_len : b_len;
		suffix_same = task_common_suffix(a, a_len, b, b_len, min_len - a_pos);
	}

	task_raw_entry ea, eb;
	int have_a = 0;
	int have_b = 0;
	while (a_pos < a_len || b_pos < b_len) {
		if ((a_len - a_pos) == (b_len - b_pos) && (a_len - a_pos) <= suffix_same) {
			break;
		}
		if (a_pos < a_len && !have_a) {
			if (task_parse_raw_entry(a, a_len, a_pos, &ea) < 0) {
				return -2;
			}
			have_a = 1;
		}
		if (b_pos < b_len && !have_b) {
			if (task_parse_raw_entry(b, b_len, b_pos, &eb) < 0) {
				return -2;
			}
			have_b = 1;
		}
		int order;
		if (!have_a) {
			order = 1;
		} else if (!have_b) {
			order = -1;
		} else {
			order = task_tree_name_cmp(&ea, &eb);
		}
		if (order == 0) {
			a_pos = ea.next_pos;
			b_pos = eb.next_pos;
			have_a = 0;
			have_b = 0;
			if (ea.mode == eb.mode && memcmp(ea.oid, eb.oid, GIT_OID_SHA1_SIZE) == 0) {
				continue;
			}
			int rc = history_tree_change_push(buf,
				ea.name, ea.name_len, ea.oid, ea.mode,
				eb.name, eb.name_len, eb.oid, eb.mode);
			if (rc != 0) {
				return rc;
			}
		} else if (order < 0) {
			a_pos = ea.next_pos;
			have_a = 0;
			int rc = history_tree_change_push(buf,
				ea.name, ea.name_len, ea.oid, ea.mode,
				NULL, 0, NULL, 0);
			if (rc != 0) {
				return rc;
			}
		} else {
			b_pos = eb.next_pos;
			have_b = 0;
			int rc = history_tree_change_push(buf,
				NULL, 0, NULL, 0,
				eb.name, eb.name_len, eb.oid, eb.mode);
			if (rc != 0) {
				return rc;
			}
		}
	}
	return 0;
}

static int task_tree_changes_lookup(git_repository *repo,
                                    const git_oid *before_id,
                                    const git_oid *after_id,
                                    size_t limit,
                                    history_tree_change_record **out_changes,
                                    size_t *out_count,
                                    char **out_names,
                                    size_t *out_names_len,
                                    int *out_complete,
                                    const char **failed_op) {
	*out_changes = NULL;
	*out_count = 0;
	*out_names = NULL;
	*out_names_len = 0;
	*out_complete = 0;
	*failed_op = NULL;

	git_tree *left = NULL;
	git_tree *right = NULL;
	int rc = 0;

	if (before_id != NULL) {
		rc = git_tree_lookup(&left, repo, before_id);
		if (rc < 0) {
			*failed_op = "lookup history tree";
			return rc;
		}
	}
	if (after_id != NULL) {
		rc = git_tree_lookup(&right, repo, after_id);
		if (rc < 0) {
			git_tree_free(left);
			*failed_op = "lookup history tree";
			return rc;
		}
	}

	history_tree_change_buf buf;
	memset(&buf, 0, sizeof(buf));
	buf.limit = limit;

	size_t i = 0, j = 0;
	size_t a = left ? git_tree_entrycount(left) : 0;
	size_t b = right ? git_tree_entrycount(right) : 0;
	while (i < a || j < b) {
		const git_tree_entry *old = i < a ? git_tree_entry_byindex(left, i) : NULL;
		const git_tree_entry *new = j < b ? git_tree_entry_byindex(right, j) : NULL;
		int order = !old ? 1 : !new ? -1 : git_tree_entry_cmp(old, new);
		if (order <= 0) i++;
		if (order >= 0) j++;
		if (order == 0 &&
			git_oid_equal(git_tree_entry_id(old), git_tree_entry_id(new)) &&
			git_tree_entry_filemode_raw(old) == git_tree_entry_filemode_raw(new)) {
			continue;
		}
		const char *old_name = order <= 0 ? git_tree_entry_name(old) : NULL;
		size_t old_len = old_name ? strlen(old_name) : 0;
		const unsigned char *old_oid = order <= 0 ? git_tree_entry_id(old)->id : NULL;
		uint32_t old_mode = order <= 0 ? (uint32_t)git_tree_entry_filemode_raw(old) : 0;

		const char *new_name = order >= 0 ? git_tree_entry_name(new) : NULL;
		size_t new_len = new_name ? strlen(new_name) : 0;
		const unsigned char *new_oid = order >= 0 ? git_tree_entry_id(new)->id : NULL;
		uint32_t new_mode = order >= 0 ? (uint32_t)git_tree_entry_filemode_raw(new) : 0;

		int push_rc = history_tree_change_push(&buf,
			old_name, old_len, old_oid, old_mode,
			new_name, new_len, new_oid, new_mode);
		if (push_rc == 1) {
			git_tree_free(right);
			git_tree_free(left);
			history_tree_change_buf_free(&buf);
			*out_complete = 0;
			return 0;
		}
		if (push_rc != 0) {
			git_tree_free(right);
			git_tree_free(left);
			history_tree_change_buf_free(&buf);
			return 1;
		}
	}

	git_tree_free(right);
	git_tree_free(left);
	*out_changes = buf.items;
	*out_count = buf.count;
	*out_names = buf.names;
	*out_names_len = buf.names_len;
	*out_complete = 1;
	return 0;
}

#define TASK_RAW_TREE_CACHE_SLOTS 8
#define TASK_RAW_TREE_CACHE_MAX_OBJ_BYTES (1024 * 1024)
#define TASK_RAW_TREE_CACHE_MAX_TOTAL_BYTES (4 * 1024 * 1024)

typedef struct {
	git_oid id;
	git_odb_object *obj;
	size_t size;
} task_raw_tree_slot;

typedef struct {
	task_raw_tree_slot slots[TASK_RAW_TREE_CACHE_SLOTS];
	size_t count;
	size_t total_bytes;
} task_raw_tree_cache;

static task_raw_tree_cache *task_raw_tree_cache_new(void) {
	return (task_raw_tree_cache *)calloc(1, sizeof(task_raw_tree_cache));
}

static void task_raw_tree_cache_free(task_raw_tree_cache *cache) {
	if (!cache) {
		return;
	}
	for (size_t i = 0; i < cache->count; i++) {
		git_odb_object_free(cache->slots[i].obj);
	}
	free(cache);
}

static git_odb_object *task_raw_tree_cache_get(task_raw_tree_cache *cache, const git_oid *id) {
	if (!cache || !id) {
		return NULL;
	}
	for (size_t i = 0; i < cache->count; i++) {
		if (git_oid_equal(&cache->slots[i].id, id)) {
			task_raw_tree_slot hit = cache->slots[i];
			if (i > 0) {
				memmove(&cache->slots[1], &cache->slots[0], i * sizeof(task_raw_tree_slot));
				cache->slots[0] = hit;
			}
			return hit.obj;
		}
	}
	return NULL;
}

// Takes ownership of obj (either caches it or frees it).
static void task_raw_tree_cache_put(task_raw_tree_cache *cache, const git_oid *id, git_odb_object *obj) {
	if (!obj) {
		return;
	}
	if (!cache || !id) {
		git_odb_object_free(obj);
		return;
	}
	size_t size = git_odb_object_size(obj);
	if (size > TASK_RAW_TREE_CACHE_MAX_OBJ_BYTES) {
		git_odb_object_free(obj);
		return;
	}
	for (size_t i = 0; i < cache->count; i++) {
		if (git_oid_equal(&cache->slots[i].id, id)) {
			task_raw_tree_slot hit = cache->slots[i];
			if (i > 0) {
				memmove(&cache->slots[1], &cache->slots[0], i * sizeof(task_raw_tree_slot));
				cache->slots[0] = hit;
			}
			git_odb_object_free(obj);
			return;
		}
	}
	while (cache->count > 0 &&
		(cache->count == TASK_RAW_TREE_CACHE_SLOTS ||
			cache->total_bytes + size > TASK_RAW_TREE_CACHE_MAX_TOTAL_BYTES)) {
		cache->count--;
		cache->total_bytes -= cache->slots[cache->count].size;
		git_odb_object_free(cache->slots[cache->count].obj);
	}
	if (cache->count > 0) {
		memmove(&cache->slots[1], &cache->slots[0], cache->count * sizeof(task_raw_tree_slot));
	}
	cache->slots[0].id = *id;
	cache->slots[0].obj = obj;
	cache->slots[0].size = size;
	cache->count++;
	cache->total_bytes += size;
}

static int task_tree_changes(git_repository *repo,
                             task_raw_tree_cache *cache,
                             const git_oid *before_id,
                             const git_oid *after_id,
                             size_t limit,
                             history_tree_change_record **out_changes,
                             size_t *out_count,
                             char **out_names,
                             size_t *out_names_len,
                             int *out_complete,
                             const char **failed_op) {
	*out_changes = NULL;
	*out_count = 0;
	*out_names = NULL;
	*out_names_len = 0;
	*out_complete = 0;
	*failed_op = NULL;

	git_odb_object *after_obj = task_raw_tree_cache_get(cache, after_id);
	git_odb_object *before_obj = task_raw_tree_cache_get(cache, before_id);
	int before_owned = 0;
	int after_owned = 0;
	int need_fallback = 0;

	git_odb *odb = NULL;
	if ((before_id != NULL && before_obj == NULL) || (after_id != NULL && after_obj == NULL)) {
		int rc = git_repository_odb(&odb, repo);
		if (rc < 0) {
			*failed_op = "open object database";
			return rc;
		}
		if (before_id != NULL && before_obj == NULL) {
			if (git_odb_read(&before_obj, odb, before_id) < 0) {
				need_fallback = 1;
			} else {
				before_owned = 1;
				if (git_odb_object_type(before_obj) != GIT_OBJECT_TREE) {
					need_fallback = 1;
				}
			}
		}
		if (!need_fallback && after_id != NULL && after_obj == NULL) {
			if (git_odb_read(&after_obj, odb, after_id) < 0) {
				need_fallback = 1;
			} else {
				after_owned = 1;
				if (git_odb_object_type(after_obj) != GIT_OBJECT_TREE) {
					need_fallback = 1;
				}
			}
		}
		git_odb_free(odb);
	}

	if (!need_fallback) {
		history_tree_change_buf buf;
		memset(&buf, 0, sizeof(buf));
		buf.limit = limit;

		size_t a_len = before_obj ? git_odb_object_size(before_obj) : 0;
		const unsigned char *a_data = a_len > 0 ? (const unsigned char *)git_odb_object_data(before_obj) : NULL;
		size_t b_len = after_obj ? git_odb_object_size(after_obj) : 0;
		const unsigned char *b_data = b_len > 0 ? (const unsigned char *)git_odb_object_data(after_obj) : NULL;

		int raw_rc = history_tree_changes_raw(&buf, a_data, a_len, b_data, b_len);

		if (raw_rc == 0) {
			// Insert after first, then before, so before (the parent tree
			// typically needed as after on the next edge) sits at MRU.
			if (after_owned) {
				task_raw_tree_cache_put(cache, after_id, after_obj);
			}
			if (before_owned) {
				task_raw_tree_cache_put(cache, before_id, before_obj);
			}
			*out_changes = buf.items;
			*out_count = buf.count;
			*out_names = buf.names;
			*out_names_len = buf.names_len;
			*out_complete = 1;
			return 0;
		}
		if (after_owned) {
			git_odb_object_free(after_obj);
		}
		if (before_owned) {
			git_odb_object_free(before_obj);
		}
		history_tree_change_buf_free(&buf);
		if (raw_rc == 1) {
			return 0;
		}
		if (raw_rc == 2) {
			return 1;
		}
	} else {
		if (after_owned) {
			git_odb_object_free(after_obj);
		}
		if (before_owned) {
			git_odb_object_free(before_obj);
		}
	}

	return task_tree_changes_lookup(repo, before_id, after_id, limit,
		out_changes, out_count, out_names, out_names_len, out_complete, failed_op);
}
*/
import "C"

import (
	"errors"
	"fmt"
	"strings"
	"time"
	"unsafe"
)

func commitTreeID(repo *C.git_repository, id *C.git_oid) (ID, error) {
	var commit *C.git_commit
	if err := nativeError("lookup commit for tree comparison", C.git_commit_lookup(&commit, repo, id)); err != nil {
		return ID{}, err
	}
	defer C.git_commit_free(commit)
	return objectID(C.git_commit_tree_id(commit)), nil
}

// RootTreeID reads a commit's tree ID without walking its parents. A shallow
// commit can still be inspected as a candidate parent.
func (r *Repository) RootTreeID(revision ID) (ID, error) {
	var tree ID
	err := r.callNative("read root tree ID", false, func(repo *C.git_repository) error {
		id := nativeID(revision)
		var err error
		tree, err = commitTreeID(repo, &id)
		return err
	})
	return tree, err
}

type TreeChange struct {
	Before, After TreeEntry
}

func (r *Repository) closeRawTreeCache() {
	if r.rawTreeCache != nil {
		C.task_raw_tree_cache_free((*C.task_raw_tree_cache)(r.rawTreeCache))
		r.rawTreeCache = nil
	}
}

// rawTreeCacheLen reports the number of cached objects for tests.
func (r *Repository) rawTreeCacheLen() int {
	r.mu.Lock()
	defer r.mu.Unlock()
	cache := (*C.task_raw_tree_cache)(r.rawTreeCache)
	if cache == nil {
		return 0
	}
	return int(cache.count)
}

// TreeChanges compares two tree objects by entry, without descending into
// subtrees. Zero IDs denote absent trees; zero entries denote absent paths.
// If more than limit entries changed, complete is false and no changes are
// returned. Equal IDs need no comparison or object read.
//
// The raw-object fast path can skip identical prefixes and suffixes and stop
// at the limit, so it may not detect corruption in unparsed entries.
func (r *Repository) TreeChanges(before, after ID, limit int) (changes []TreeChange, complete bool, err error) {
	return r.treeChanges(before, after, limit, false)
}

func (r *Repository) treeChanges(before, after ID, limit int, forceLookup bool) (changes []TreeChange, complete bool, err error) {
	if before == after {
		return nil, true, nil
	}
	negativeLimit := limit < 0
	nativeLimit := C.size_t(0)
	if limit > 0 {
		nativeLimit = C.size_t(limit)
	}
	err = r.callNative("compare history trees", false, func(repo *C.git_repository) error {
		var beforeOID, afterOID C.git_oid
		var beforePtr, afterPtr *C.git_oid
		if before != (ID{}) {
			beforeOID = nativeID(before)
			beforePtr = &beforeOID
		}
		if after != (ID{}) {
			afterOID = nativeID(after)
			afterPtr = &afterOID
		}
		var outChanges *C.history_tree_change_record
		var outCount C.size_t
		var outNames *C.char
		var outNamesLen C.size_t
		var outComplete C.int
		var failedOp *C.char
		var rc C.int
		if forceLookup {
			rc = C.task_tree_changes_lookup(repo, beforePtr, afterPtr, nativeLimit,
				&outChanges, &outCount, &outNames, &outNamesLen, &outComplete, &failedOp)
		} else {
			if r.rawTreeCache == nil {
				r.rawTreeCache = unsafe.Pointer(C.task_raw_tree_cache_new())
			}
			rc = C.task_tree_changes(repo, (*C.task_raw_tree_cache)(r.rawTreeCache),
				beforePtr, afterPtr, nativeLimit,
				&outChanges, &outCount, &outNames, &outNamesLen, &outComplete, &failedOp)
		}
		if outChanges != nil {
			defer C.free(unsafe.Pointer(outChanges))
		}
		if outNames != nil {
			defer C.free(unsafe.Pointer(outNames))
		}
		if rc < 0 {
			op := "compare history trees"
			if failedOp != nil {
				op = C.GoString(failedOp)
			}
			return nativeError(op, rc)
		}
		if rc > 0 {
			return errors.New("compare history trees: out of memory")
		}
		if negativeLimit || outComplete == 0 {
			return nil
		}
		decoded, err := decodeTreeChanges(
			unsafe.Pointer(outChanges), uint64(outCount),
			unsafe.Pointer(outNames), uint64(outNamesLen),
		)
		if err != nil {
			return err
		}
		changes = decoded
		complete = true
		return nil
	})
	return
}

func decodeTreeChanges(outChanges unsafe.Pointer, outCount uint64, outNames unsafe.Pointer, outNamesLen uint64) ([]TreeChange, error) {
	count, err := nativeSliceCount(outChanges, outCount, "tree changes")
	if err != nil {
		return nil, err
	}
	if count == 0 {
		return nil, nil
	}
	rawNames, err := copyNativeBytes(outNames, outNamesLen, "tree change names")
	if err != nil {
		return nil, err
	}
	var blob string
	if len(rawNames) > 0 {
		blob = unsafe.String(unsafe.SliceData(rawNames), len(rawNames))
	}
	records := unsafe.Slice((*C.history_tree_change_record)(outChanges), count)
	changes := make([]TreeChange, 0, count)
	decodeEntry := func(entry C.history_tree_change_entry) (TreeEntry, error) {
		if entry.present == 0 {
			return TreeEntry{}, nil
		}
		off := uint64(entry.name_offset)
		length := uint64(entry.name_len)
		if off > uint64(len(blob)) || length > uint64(len(blob))-off {
			return TreeEntry{}, errors.New("tree change name out of bounds")
		}
		return TreeEntry{
			Name: blob[int(off) : int(off)+int(length)],
			ID:   objectID(&entry.id),
			Mode: uint32(entry.mode),
		}, nil
	}
	for i := range records {
		before, err := decodeEntry(records[i].before)
		if err != nil {
			return nil, err
		}
		after, err := decodeEntry(records[i].after)
		if err != nil {
			return nil, err
		}
		changes = append(changes, TreeChange{Before: before, After: after})
	}
	return changes, nil
}

type CommitInfo struct {
	Tree    ID
	Parents []ID
	Time    time.Time
}

// CommitInfo reads the tree ID, parent IDs, and the committer timestamp
// without using the checkout or invoking Git. A shallow boundary is not a
// root commit.
func (r *Repository) CommitInfo(revision ID) (CommitInfo, error) {
	var result CommitInfo
	err := r.callNative("read commit history", false, func(repo *C.git_repository) error {
		id := nativeID(revision)
		var commit *C.git_commit
		if err := nativeError("lookup history commit", C.git_commit_lookup(&commit, repo, &id)); err != nil {
			return err
		}
		defer C.git_commit_free(commit)
		parentCount := C.git_commit_parentcount(commit)
		if parentCount == 0 && strings.Contains(C.GoString(C.git_commit_raw_header(commit)), "\nparent ") {
			return fmt.Errorf("shallow history at %s", revision)
		}
		result.Tree = objectID(C.git_commit_tree_id(commit))
		result.Time = time.Unix(int64(C.git_commit_time(commit)), 0).UTC()
		if parentCount > 0 {
			result.Parents = make([]ID, 0, int(parentCount))
			for i := C.uint(0); i < parentCount; i++ {
				result.Parents = append(result.Parents, objectID(C.git_commit_parent_id(commit, i)))
			}
		}
		return nil
	})
	return result, err
}
