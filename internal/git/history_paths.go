package git

/*
#include <git2.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
	uint64_t hash;
	size_t offset; // 1-based byte offset in data (0 = empty)
	size_t len;
} task_byteset_slot;

typedef struct {
	task_byteset_slot *slots;
	size_t cap;
	size_t count;
	char *data;
	size_t data_len;
	size_t data_cap;
} task_byteset;

typedef struct {
	char *data;
	size_t cap;
} task_scratch;

typedef struct {
	git_repository *repo;
	git_odb *odb;
	task_byteset paths;
	task_byteset seen_roots;
	task_byteset seen_subtrees;
	task_scratch path_buf;
	task_scratch key_buf;
	const char *directory;
	size_t dir_len;
	const char **failed_op;
} task_history_ctx;

static uint64_t task_fnv1a(const void *ptr, size_t len) {
	const unsigned char *p = (const unsigned char *)ptr;
	uint64_t h = 14695981039346656037ULL;
	for (size_t i = 0; i < len; i++) {
		h ^= (uint64_t)p[i];
		h *= 1099511628211ULL;
	}
	return h;
}

static void task_byteset_free(task_byteset *s) {
	free(s->slots);
	free(s->data);
	s->slots = NULL;
	s->data = NULL;
	s->cap = 0;
	s->count = 0;
	s->data_len = 0;
	s->data_cap = 0;
}

static int task_byteset_grow_slots(task_byteset *s) {
	size_t new_cap = s->cap ? s->cap * 2 : 64;
	if (new_cap < s->cap || new_cap > SIZE_MAX / sizeof(task_byteset_slot)) {
		return -1;
	}
	task_byteset_slot *new_slots = (task_byteset_slot *)calloc(new_cap, sizeof(task_byteset_slot));
	if (!new_slots) {
		return -1;
	}
	size_t mask = new_cap - 1;
	for (size_t i = 0; i < s->cap; i++) {
		if (s->slots[i].offset == 0) {
			continue;
		}
		size_t idx = (size_t)s->slots[i].hash & mask;
		while (new_slots[idx].offset != 0) {
			idx = (idx + 1) & mask;
		}
		new_slots[idx] = s->slots[i];
	}
	free(s->slots);
	s->slots = new_slots;
	s->cap = new_cap;
	return 0;
}

// Returns 1 if newly inserted, 0 if already present, -1 on OOM.
static int task_byteset_add(task_byteset *s, const void *ptr, size_t len, int nul_terminate) {
	if (s->cap == 0 || s->count + 1 > s->cap / 2) {
		if (task_byteset_grow_slots(s) < 0) {
			return -1;
		}
	}
	uint64_t hash = task_fnv1a(ptr, len);
	size_t mask = s->cap - 1;
	size_t idx = (size_t)hash & mask;
	while (s->slots[idx].offset != 0) {
		if (s->slots[idx].hash == hash && s->slots[idx].len == len &&
			(len == 0 || memcmp(s->data + (s->slots[idx].offset - 1), ptr, len) == 0)) {
			return 0;
		}
		idx = (idx + 1) & mask;
	}
	size_t extra = nul_terminate ? 1 : 0;
	if (len > SIZE_MAX - extra || s->data_len > SIZE_MAX - len - extra) {
		return -1;
	}
	size_t needed = s->data_len + len + extra;
	if (needed > s->data_cap) {
		size_t new_cap = s->data_cap ? s->data_cap : 1024;
		while (new_cap < needed) {
			if (new_cap > SIZE_MAX / 2) {
				new_cap = needed;
				break;
			}
			new_cap *= 2;
		}
		char *new_data = (char *)realloc(s->data, new_cap);
		if (!new_data) {
			return -1;
		}
		s->data = new_data;
		s->data_cap = new_cap;
	}
	size_t offset = s->data_len;
	if (len > 0) {
		memcpy(s->data + offset, ptr, len);
	}
	if (nul_terminate) {
		s->data[offset + len] = '\0';
	}
	s->data_len = needed;
	s->slots[idx].hash = hash;
	s->slots[idx].offset = offset + 1;
	s->slots[idx].len = len;
	s->count++;
	return 1;
}

static int task_scratch_reserve(task_scratch *b, size_t needed) {
	if (needed <= b->cap) {
		return 0;
	}
	size_t new_cap = b->cap ? b->cap : 256;
	while (new_cap < needed) {
		if (new_cap > SIZE_MAX / 2) {
			new_cap = needed;
			break;
		}
		new_cap *= 2;
	}
	char *next = (char *)realloc(b->data, new_cap);
	if (!next) {
		return -1;
	}
	b->data = next;
	b->cap = new_cap;
	return 0;
}

typedef struct {
	const char *name;
	size_t name_len;
	const unsigned char *oid;
	int is_tree;
	size_t next_pos;
} task_raw_entry;

static int task_parse_raw_entry(const unsigned char *data, size_t len, size_t pos, task_raw_entry *out) {
	unsigned int mode = 0;
	size_t p = pos;
	while (p < len && data[p] != ' ') {
		if (data[p] < '0' || data[p] > '7') {
			return -1;
		}
		mode = (mode << 3) | (unsigned int)(data[p] - '0');
		p++;
	}
	if (p == pos || p >= len) {
		return -1;
	}
	p++; // skip ' '
	const unsigned char *nul = (const unsigned char *)memchr(data + p, '\0', len - p);
	if (!nul) {
		return -1;
	}
	size_t name_len = (size_t)(nul - (data + p));
	if (name_len == 0) {
		return -1;
	}
	size_t oid_pos = p + name_len + 1;
	if (oid_pos > len || len - oid_pos < GIT_OID_SHA1_SIZE) {
		return -1;
	}
	out->name = (const char *)(data + p);
	out->name_len = name_len;
	out->oid = data + oid_pos;
	out->is_tree = (mode == GIT_FILEMODE_TREE);
	out->next_pos = oid_pos + GIT_OID_SHA1_SIZE;
	return 0;
}

static int task_tree_name_cmp(const task_raw_entry *a, const task_raw_entry *b) {
	size_t min_len = a->name_len < b->name_len ? a->name_len : b->name_len;
	int cmp = memcmp(a->name, b->name, min_len);
	if (cmp != 0) {
		return cmp;
	}
	if (a->name_len == b->name_len) {
		if (a->is_tree == b->is_tree) {
			return 0;
		}
		return a->is_tree ? 1 : -1;
	}
	int ac = a->name_len > min_len ? (unsigned char)a->name[min_len] : (a->is_tree ? '/' : 0);
	int bc = b->name_len > min_len ? (unsigned char)b->name[min_len] : (b->is_tree ? '/' : 0);
	return ac - bc;
}

static size_t task_common_prefix(const unsigned char *a, size_t a_len,
                                 const unsigned char *b, size_t b_len) {
	size_t limit = a_len < b_len ? a_len : b_len;
	size_t i = 0;
	while (i + sizeof(uint64_t) <= limit) {
		uint64_t wa, wb;
		memcpy(&wa, a + i, sizeof(wa));
		memcpy(&wb, b + i, sizeof(wb));
		if (wa != wb) {
			break;
		}
		i += sizeof(uint64_t);
	}
	while (i < limit && a[i] == b[i]) {
		i++;
	}
	return i;
}

static size_t task_common_suffix(const unsigned char *a, size_t a_len,
                                 const unsigned char *b, size_t b_len,
                                 size_t max_len) {
	size_t i = 0;
	while (i + sizeof(uint64_t) <= max_len) {
		uint64_t wa, wb;
		memcpy(&wa, a + a_len - i - sizeof(uint64_t), sizeof(wa));
		memcpy(&wb, b + b_len - i - sizeof(uint64_t), sizeof(wb));
		if (wa != wb) {
			break;
		}
		i += sizeof(uint64_t);
	}
	while (i < max_len && a[a_len - 1 - i] == b[b_len - 1 - i]) {
		i++;
	}
	return i;
}

static int task_history_visit_subtree(task_history_ctx *ctx, const unsigned char *oid_bytes,
                                      const unsigned char *prev_oid_bytes,
                                      size_t prefix_len, int depth);

static int task_history_visit_tree_fallback(task_history_ctx *ctx, const git_oid *oid,
                                            size_t prefix_len, int depth, int is_root,
                                            const char *lookup_op) {
	git_tree *tree = NULL;
	int rc = git_tree_lookup(&tree, ctx->repo, oid);
	if (rc < 0) {
		*ctx->failed_op = lookup_op;
		return rc;
	}
	size_t count = git_tree_entrycount(tree);
	for (size_t i = 0; i < count; i++) {
		const git_tree_entry *entry = git_tree_entry_byindex(tree, i);
		const char *name = git_tree_entry_name(entry);
		size_t name_len = strlen(name);
		int is_tree = (git_tree_entry_filemode_raw(entry) == GIT_FILEMODE_TREE);
		if (is_root) {
			if (task_byteset_add(&ctx->paths, name, name_len, 1) < 0) {
				git_tree_free(tree);
				return 1;
			}
			if (ctx->dir_len > 0 && depth > 0 && is_tree && name_len == ctx->dir_len &&
				memcmp(name, ctx->directory, ctx->dir_len) == 0) {
				if (task_scratch_reserve(&ctx->path_buf, ctx->dir_len) < 0) {
					git_tree_free(tree);
					return 1;
				}
				memcpy(ctx->path_buf.data, ctx->directory, ctx->dir_len);
				rc = task_history_visit_subtree(ctx, git_tree_entry_id(entry)->id, NULL, ctx->dir_len, depth);
				if (rc != 0) {
					git_tree_free(tree);
					return rc;
				}
			}
		} else {
			if (name_len > SIZE_MAX - prefix_len - 1) {
				git_tree_free(tree);
				return 1;
			}
			size_t child_len = prefix_len + 1 + name_len;
			if (task_scratch_reserve(&ctx->path_buf, child_len) < 0) {
				git_tree_free(tree);
				return 1;
			}
			ctx->path_buf.data[prefix_len] = '/';
			memcpy(ctx->path_buf.data + prefix_len + 1, name, name_len);
			if (task_byteset_add(&ctx->paths, ctx->path_buf.data, child_len, 1) < 0) {
				git_tree_free(tree);
				return 1;
			}
			if (depth > 1 && is_tree) {
				rc = task_history_visit_subtree(ctx, git_tree_entry_id(entry)->id, NULL, child_len, depth - 1);
				if (rc != 0) {
					git_tree_free(tree);
					return rc;
				}
			}
		}
	}
	git_tree_free(tree);
	return 0;
}

static int task_history_emit_entry(task_history_ctx *ctx, const task_raw_entry *ea,
                                   const unsigned char *prev_child_oid, int matched_in_b,
                                   size_t prefix_len, int depth, int is_root) {
	if (is_root) {
		if (!matched_in_b) {
			if (task_byteset_add(&ctx->paths, ea->name, ea->name_len, 1) < 0) {
				return 1;
			}
		}
		if (ctx->dir_len > 0 && depth > 0 && ea->is_tree && ea->name_len == ctx->dir_len &&
			memcmp(ea->name, ctx->directory, ctx->dir_len) == 0) {
			if (prev_child_oid != NULL && memcmp(ea->oid, prev_child_oid, GIT_OID_SHA1_SIZE) == 0) {
				return 0;
			}
			if (task_scratch_reserve(&ctx->path_buf, ctx->dir_len) < 0) {
				return 1;
			}
			memcpy(ctx->path_buf.data, ctx->directory, ctx->dir_len);
			return task_history_visit_subtree(ctx, ea->oid, prev_child_oid, ctx->dir_len, depth);
		}
		return 0;
	}

	int descend = (depth > 1 && ea->is_tree &&
		(prev_child_oid == NULL || memcmp(ea->oid, prev_child_oid, GIT_OID_SHA1_SIZE) != 0));
	if (matched_in_b && !descend) {
		return 0;
	}
	if (ea->name_len > SIZE_MAX - prefix_len - 1) {
		return 1;
	}
	size_t child_len = prefix_len + 1 + ea->name_len;
	if (task_scratch_reserve(&ctx->path_buf, child_len) < 0) {
		return 1;
	}
	ctx->path_buf.data[prefix_len] = '/';
	memcpy(ctx->path_buf.data + prefix_len + 1, ea->name, ea->name_len);
	if (!matched_in_b) {
		if (task_byteset_add(&ctx->paths, ctx->path_buf.data, child_len, 1) < 0) {
			return 1;
		}
	}
	if (descend) {
		return task_history_visit_subtree(ctx, ea->oid, prev_child_oid, child_len, depth - 1);
	}
	return 0;
}

// Returns 0 on success, -2 if raw tree data is malformed (caller should fall
// back to git_tree_lookup), or another non-zero code on error/OOM.
static int task_history_scan_raw_tree(task_history_ctx *ctx,
                                      const unsigned char *a, size_t a_len,
                                      const unsigned char *b, size_t b_len,
                                      size_t prefix_len, int depth, int is_root) {
	if (a_len == 0) {
		return 0;
	}
	size_t a_pos = 0;
	size_t b_pos = 0;
	size_t suffix_same = 0;
	if (b != NULL && b_len > 0) {
		size_t prefix_diff = task_common_prefix(a, a_len, b, b_len);
		size_t min_len = a_len < b_len ? a_len : b_len;
		suffix_same = task_common_suffix(a, a_len, b, b_len, min_len - prefix_diff);
		while (a_pos < prefix_diff) {
			const unsigned char *nul = (const unsigned char *)memchr(a + a_pos, '\0', a_len - a_pos);
			if (!nul) {
				return -2;
			}
			size_t next = (size_t)(nul - a) + 1 + GIT_OID_SHA1_SIZE;
			if (next > a_len) {
				return -2;
			}
			if (next > prefix_diff) {
				break;
			}
			a_pos = next;
			b_pos = next;
		}
	}

	task_raw_entry ea, eb;
	int have_a = 0;
	int have_b = 0;
	while (a_pos < a_len) {
		if (b != NULL && (a_len - a_pos) == (b_len - b_pos) && (a_len - a_pos) <= suffix_same) {
			break;
		}
		if (!have_a) {
			if (task_parse_raw_entry(a, a_len, a_pos, &ea) < 0) {
				return -2;
			}
			have_a = 1;
		}
		if (b == NULL || b_pos >= b_len) {
			int rc = task_history_emit_entry(ctx, &ea, NULL, 0, prefix_len, depth, is_root);
			if (rc != 0) {
				return rc;
			}
			a_pos = ea.next_pos;
			have_a = 0;
			continue;
		}
		if (!have_b) {
			if (task_parse_raw_entry(b, b_len, b_pos, &eb) < 0) {
				b = NULL;
				b_pos = b_len;
				continue;
			}
			have_b = 1;
		}
		int order = task_tree_name_cmp(&ea, &eb);
		if (order == 0) {
			int rc = task_history_emit_entry(ctx, &ea, eb.oid, 1, prefix_len, depth, is_root);
			if (rc != 0) {
				return rc;
			}
			a_pos = ea.next_pos;
			b_pos = eb.next_pos;
			have_a = 0;
			have_b = 0;
		} else if (order < 0) {
			int rc = task_history_emit_entry(ctx, &ea, NULL, 0, prefix_len, depth, is_root);
			if (rc != 0) {
				return rc;
			}
			a_pos = ea.next_pos;
			have_a = 0;
		} else {
			b_pos = eb.next_pos;
			have_b = 0;
		}
	}
	return 0;
}

static int task_history_visit_subtree(task_history_ctx *ctx, const unsigned char *oid_bytes,
                                      const unsigned char *prev_oid_bytes,
                                      size_t prefix_len, int depth) {
	if (depth <= 0) {
		return 0;
	}
	if (prefix_len > SIZE_MAX - GIT_OID_SHA1_SIZE) {
		return 1;
	}
	size_t key_len = GIT_OID_SHA1_SIZE + prefix_len;
	if (task_scratch_reserve(&ctx->key_buf, key_len) < 0) {
		return 1;
	}
	memcpy(ctx->key_buf.data, oid_bytes, GIT_OID_SHA1_SIZE);
	memcpy(ctx->key_buf.data + GIT_OID_SHA1_SIZE, ctx->path_buf.data, prefix_len);
	int added = task_byteset_add(&ctx->seen_subtrees, ctx->key_buf.data, key_len, 0);
	if (added < 0) {
		return 1;
	}
	if (added == 0) {
		return 0;
	}

	git_oid oid;
	memcpy(oid.id, oid_bytes, GIT_OID_SHA1_SIZE);
	git_odb_object *curr_obj = NULL;
	int rc = git_odb_read(&curr_obj, ctx->odb, &oid);
	if (rc < 0) {
		*ctx->failed_op = "read historical subtree";
		return rc;
	}
	if (git_odb_object_type(curr_obj) != GIT_OBJECT_TREE) {
		git_odb_object_free(curr_obj);
		return task_history_visit_tree_fallback(ctx, &oid, prefix_len, depth, 0, "read historical subtree");
	}

	git_odb_object *prev_obj = NULL;
	const unsigned char *prev_data = NULL;
	size_t prev_len = 0;
	if (prev_oid_bytes != NULL) {
		git_oid prev_oid;
		memcpy(prev_oid.id, prev_oid_bytes, GIT_OID_SHA1_SIZE);
		if (git_odb_read(&prev_obj, ctx->odb, &prev_oid) == 0) {
			if (git_odb_object_type(prev_obj) == GIT_OBJECT_TREE) {
				prev_len = git_odb_object_size(prev_obj);
				if (prev_len > 0) {
					prev_data = (const unsigned char *)git_odb_object_data(prev_obj);
				}
			} else {
				git_odb_object_free(prev_obj);
				prev_obj = NULL;
			}
		}
	}

	size_t curr_len = git_odb_object_size(curr_obj);
	const unsigned char *curr_data = curr_len > 0 ? (const unsigned char *)git_odb_object_data(curr_obj) : NULL;
	rc = task_history_scan_raw_tree(ctx, curr_data, curr_len, prev_data, prev_len, prefix_len, depth, 0);
	git_odb_object_free(prev_obj);
	git_odb_object_free(curr_obj);
	if (rc == -2) {
		return task_history_visit_tree_fallback(ctx, &oid, prefix_len, depth, 0, "read historical subtree");
	}
	return rc;
}

static int task_history_paths(git_repository *repo, const git_oid *tips, size_t tip_count,
                              const char *directory, size_t dir_len, int depth,
                              char **out_data, size_t *out_len, size_t *out_count,
                              const char **failed_op) {
	*out_data = NULL;
	*out_len = 0;
	*out_count = 0;
	*failed_op = NULL;

	git_revwalk *walk = NULL;
	int rc = git_revwalk_new(&walk, repo);
	if (rc < 0) {
		*failed_op = "create history walker";
		return rc;
	}
	for (size_t i = 0; i < tip_count; i++) {
		rc = git_revwalk_push(walk, &tips[i]);
		if (rc < 0) {
			*failed_op = "add history tip";
			git_revwalk_free(walk);
			return rc;
		}
	}

	git_odb *odb = NULL;
	rc = git_repository_odb(&odb, repo);
	if (rc < 0) {
		*failed_op = "open object database";
		git_revwalk_free(walk);
		return rc;
	}

	task_history_ctx ctx;
	memset(&ctx, 0, sizeof(ctx));
	ctx.repo = repo;
	ctx.odb = odb;
	ctx.directory = directory;
	ctx.dir_len = dir_len;
	ctx.failed_op = failed_op;

	git_odb_object *prev_obj = NULL;
	const unsigned char *prev_data = NULL;
	size_t prev_len = 0;

	git_oid oid;
	for (;;) {
		rc = git_revwalk_next(&oid, walk);
		if (rc == GIT_ITEROVER) {
			rc = 0;
			break;
		}
		if (rc < 0) {
			*failed_op = "walk history";
			break;
		}
		git_commit *commit = NULL;
		rc = git_commit_lookup(&commit, repo, &oid);
		if (rc < 0) {
			*failed_op = "lookup commit";
			break;
		}
		git_oid tree_id = *git_commit_tree_id(commit);
		git_commit_free(commit);

		int unseen_root = task_byteset_add(&ctx.seen_roots, tree_id.id, GIT_OID_SHA1_SIZE, 0);
		if (unseen_root < 0) {
			rc = 1;
			break;
		}
		if (unseen_root == 0) {
			continue;
		}

		git_odb_object *curr_obj = NULL;
		rc = git_odb_read(&curr_obj, odb, &tree_id);
		if (rc < 0) {
			*failed_op = "read commit tree";
			break;
		}
		if (git_odb_object_type(curr_obj) != GIT_OBJECT_TREE) {
			git_odb_object_free(curr_obj);
			rc = task_history_visit_tree_fallback(&ctx, &tree_id, 0, depth, 1, "read commit tree");
			if (rc != 0) {
				break;
			}
			continue;
		}
		size_t curr_len = git_odb_object_size(curr_obj);
		const unsigned char *curr_data = curr_len > 0 ? (const unsigned char *)git_odb_object_data(curr_obj) : NULL;
		rc = task_history_scan_raw_tree(&ctx, curr_data, curr_len, prev_data, prev_len, 0, depth, 1);
		if (rc == -2) {
			git_odb_object_free(curr_obj);
			rc = task_history_visit_tree_fallback(&ctx, &tree_id, 0, depth, 1, "read commit tree");
			if (rc != 0) {
				break;
			}
			continue;
		}
		if (rc != 0) {
			git_odb_object_free(curr_obj);
			break;
		}
		if (curr_len > 0) {
			git_odb_object_free(prev_obj);
			prev_obj = curr_obj;
			prev_data = curr_data;
			prev_len = curr_len;
		} else {
			git_odb_object_free(curr_obj);
		}
	}

	git_odb_object_free(prev_obj);
	git_odb_free(odb);
	git_revwalk_free(walk);
	task_byteset_free(&ctx.seen_roots);
	task_byteset_free(&ctx.seen_subtrees);
	free(ctx.path_buf.data);
	free(ctx.key_buf.data);

	if (rc != 0) {
		task_byteset_free(&ctx.paths);
		return rc;
	}

	*out_data = ctx.paths.data;
	*out_len = ctx.paths.data_len;
	*out_count = ctx.paths.count;
	free(ctx.paths.slots);
	return 0;
}
*/
import "C"

import (
	"errors"
	"math"
	"sort"
	"strings"
	"unsafe"
)

// HistoryPaths observes every root entry in every reachable commit, plus
// entries up to depth levels within directory (if nonempty), returning the
// deduplicated paths in sorted order. Visiting trees includes deleted files
// and both sides of merges.
func (r *Repository) HistoryPaths(tips []ID, directory string, depth int) ([]string, error) {
	result, err := r.HistoryPathsUnsorted(tips, directory, depth)
	if err != nil {
		return nil, err
	}
	sort.Strings(result)
	return result, nil
}

// HistoryPathsUnsorted behaves like HistoryPaths without sorting the returned
// slice.
func (r *Repository) HistoryPathsUnsorted(tips []ID, directory string, depth int) ([]string, error) {
	if depth < 0 {
		depth = 0
	} else if depth > math.MaxInt32 {
		depth = math.MaxInt32
	}
	var result []string
	err := r.callNative("read historical paths", false, func(repo *C.git_repository) error {
		var nativeTips []C.git_oid
		var tipsPtr *C.git_oid
		if len(tips) > 0 {
			nativeTips = make([]C.git_oid, len(tips))
			for i, tip := range tips {
				nativeTips[i] = nativeID(tip)
			}
			tipsPtr = &nativeTips[0]
		}
		var dirBytes []byte
		var dirPtr *C.char
		var dirLen C.size_t
		if directory != "" && !strings.ContainsRune(directory, 0) {
			dirBytes = []byte(directory)
			dirPtr = (*C.char)(unsafe.Pointer(&dirBytes[0]))
			dirLen = C.size_t(len(dirBytes))
		}
		var outData *C.char
		var outLen, outCount C.size_t
		var failedOp *C.char
		rc := C.task_history_paths(repo, tipsPtr, C.size_t(len(nativeTips)), dirPtr, dirLen, C.int(depth), &outData, &outLen, &outCount, &failedOp)
		if outData != nil {
			defer C.free(unsafe.Pointer(outData))
		}
		if rc < 0 {
			op := "read historical paths"
			if failedOp != nil {
				op = C.GoString(failedOp)
			}
			return nativeError(op, rc)
		}
		if rc > 0 {
			return errors.New("read historical paths: out of memory")
		}
		var err error
		result, err = decodeHistoryPaths(unsafe.Pointer(outData), uint64(outLen), uint64(outCount))
		return err
	})
	if err != nil {
		return nil, err
	}
	return result, nil
}

func decodeHistoryPaths(outData unsafe.Pointer, outLen, outCount uint64) ([]string, error) {
	count, err := nativeSliceCount(outData, outCount, "historical path count")
	if err != nil {
		return nil, err
	}
	raw, err := copyNativeBytes(outData, outLen, "historical paths")
	if err != nil {
		return nil, err
	}
	if count > len(raw) {
		return nil, errors.New("historical path count exceeds buffer length")
	}
	result := make([]string, 0, count)
	if len(raw) > 0 {
		blob := unsafe.String(unsafe.SliceData(raw), len(raw))
		for len(blob) > 0 {
			end := strings.IndexByte(blob, 0)
			if end < 0 {
				break
			}
			result = append(result, blob[:end])
			blob = blob[end+1:]
		}
	}
	return result, nil
}
