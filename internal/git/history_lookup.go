package git

/*
#include <git2.h>
#include <git2/sys/errors.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

// Git sorts a directory as if its basename ends in '/'. Include that
// implicit byte when comparing a shorter name to the search prefix.
static int history_prefix_cmp(const git_tree_entry *entry, const char *prefix, size_t n) {
 const char *name = git_tree_entry_name(entry);
 size_t len = strlen(name);
 if (len >= n) return memcmp(name, prefix, n);
 int order = memcmp(name, prefix, len);
 if (order) return order;
 return (git_tree_entry_type(entry) == GIT_OBJECT_TREE ? '/' : 0) - (unsigned char)prefix[len];
}

static size_t history_prefix_lower_bound(git_tree *tree, const char *prefix, size_t n) {
 size_t count = git_tree_entrycount(tree);
 size_t lo = 0, hi = count;
 while (lo < hi) {
  size_t mid = lo + (hi - lo) / 2;
  if (history_prefix_cmp(git_tree_entry_byindex(tree, mid), prefix, n) < 0)
   lo = mid + 1;
  else
   hi = mid;
 }
 return lo;
}

static const git_tree_entry *history_next_record(git_tree *tree, size_t *index,
 const char *prefix, size_t n) {
 size_t count = git_tree_entrycount(tree);
 for (size_t i = *index; i < count; i++) {
  const git_tree_entry *entry = git_tree_entry_byindex(tree, i);
  if (history_prefix_cmp(entry, prefix, n)) {
   *index = count;
   return NULL;
  }
  const char *entry_name = git_tree_entry_name(entry);
  size_t full_len = strlen(entry_name);
  if (full_len < n)
   continue;
  const char *name = entry_name + n;
  size_t len = full_len - n;
  // Match the rest of the ticket filename: .+\.md (no linefeed).
  if (len <= 3 || memcmp(name + len - 3, ".md", 3) || strchr(name, '\n'))
   continue;
  *index = i + 1;
  return entry;
 }
 *index = count;
 return NULL;
}

static size_t history_find_record(const git_tree_entry **out, git_tree *tree,
 const char *prefix, size_t n) {
 size_t idx = history_prefix_lower_bound(tree, prefix, n);
 const git_tree_entry *first = history_next_record(tree, &idx, prefix, n);
 if (!first) return 0;
 *out = first;
 if (history_next_record(tree, &idx, prefix, n)) return 2;
 return 1;
}

typedef struct {
 size_t offset;
 size_t len;
} history_prefix_span;

typedef struct {
 size_t count;
 size_t name_offset;
 size_t name_len;
 git_oid id;
 uint32_t mode;
} history_find_result;

typedef struct {
 history_find_result *results;
 size_t results_count;
 size_t results_cap;
 char *names;
 size_t names_len;
 size_t names_cap;
} history_find_slab;

static void history_find_slab_free(history_find_slab *slab) {
 free(slab->results);
 free(slab->names);
 slab->results = NULL;
 slab->results_count = 0;
 slab->results_cap = 0;
 slab->names = NULL;
 slab->names_len = 0;
 slab->names_cap = 0;
}

static int history_find_slab_append_name(history_find_slab *slab,
 const char *name, size_t len, size_t *out_offset) {
 if (len > SIZE_MAX - slab->names_len) {
  return -1;
 }
 size_t needed = slab->names_len + len;
 if (needed > slab->names_cap) {
  size_t new_cap = slab->names_cap ? slab->names_cap : 256;
  while (new_cap < needed) {
   if (new_cap > SIZE_MAX / 2) {
    new_cap = needed;
    break;
   }
   new_cap *= 2;
  }
  char *next = (char *)realloc(slab->names, new_cap);
  if (!next) {
   return -1;
  }
  slab->names = next;
  slab->names_cap = new_cap;
 }
 *out_offset = slab->names_len;
 if (len > 0) {
  memcpy(slab->names + slab->names_len, name, len);
 }
 slab->names_len = needed;
 return 0;
}

static int history_find_records(history_find_slab *slab, git_tree *tree,
 const char *prefixes, const history_prefix_span *spans, size_t count) {
 slab->results_count = 0;
 slab->names_len = 0;
 if (count == 0) {
  return 0;
 }
 if (count > slab->results_cap) {
  if (count > SIZE_MAX / sizeof(history_find_result)) {
   git_error_set_oom();
   return GIT_ERROR;
  }
  history_find_result *next = (history_find_result *)realloc(
   slab->results, count * sizeof(history_find_result));
  if (!next) {
   git_error_set_oom();
   return GIT_ERROR;
  }
  slab->results = next;
  slab->results_cap = count;
 }
 for (size_t i = 0; i < count; i++) {
  history_find_result *out = &slab->results[i];
  memset(out, 0, sizeof(*out));
  const git_tree_entry *entry = NULL;
  size_t found = history_find_record(&entry, tree,
   prefixes + spans[i].offset, spans[i].len);
  out->count = found;
  if (found != 1 || !entry) {
   continue;
  }
  const char *name = git_tree_entry_name(entry);
  size_t name_len = name ? strlen(name) : 0;
  size_t name_offset = 0;
  if (history_find_slab_append_name(slab, name, name_len, &name_offset) < 0) {
   git_error_set_oom();
   return GIT_ERROR;
  }
  out->name_offset = name_offset;
  out->name_len = name_len;
  const git_oid *oid = git_tree_entry_id(entry);
  if (oid) {
   out->id = *oid;
  }
  out->mode = (uint32_t)git_tree_entry_filemode_raw(entry);
 }
 slab->results_count = count;
 return 0;
}
*/
import "C"

import (
	"errors"
	"fmt"
	"strings"
	"unsafe"
)

func validateHistoryPrefix(prefix string) error {
	if strings.ContainsRune(prefix, 0) {
		return errors.New("Git argument contains NUL")
	}
	if strings.ContainsRune(prefix, '/') {
		return fmt.Errorf("ticket filename prefix must not contain '/': %q", prefix)
	}
	return nil
}

// HistoryRecord searches the immediate root and the given archive bucket,
// using a literal "PREFIX-N " prefix and a nonempty title followed by ".md".
// It checks uniqueness and file mode without walking unrelated directories
// or building a whole-tree index for a single ticket.
func (r *Repository) HistoryRecord(root ID, bucket, prefix string) (TreeEntry, error) {
	if err := validateHistoryPrefix(prefix); err != nil {
		return TreeEntry{}, err
	}
	return r.historyRecord(root, bucket, prefix)
}

func (r *Repository) historyRecord(root ID, bucket, prefix string) (TreeEntry, error) {
	var found TreeEntry
	err := r.callNative("look up historical record", false, func(repo *C.git_repository) error {
		p, err := cstring(prefix)
		if err != nil {
			return err
		}
		defer free(p)
		load := func(id *C.git_oid) (*C.git_tree, error) {
			var tree *C.git_tree
			err := nativeError("load history lookup tree", C.git_tree_lookup(&tree, repo, id))
			return tree, err
		}
		id := nativeID(root)
		tree, err := load(&id)
		if err != nil {
			return err
		}
		defer C.git_tree_free(tree)
		search := func(tree *C.git_tree) error {
			var entry *C.git_tree_entry
			count := C.history_find_record(&entry, tree, p, C.size_t(len(prefix)))
			if count > 1 || count == 1 && found.Name != "" {
				return fmt.Errorf("ambiguous committed record")
			}
			if count == 1 {
				mode := uint32(C.git_tree_entry_filemode_raw(entry))
				if mode != 0100644 && mode != 0100755 {
					return fmt.Errorf("not a regular committed record")
				}
				found = TreeEntry{
					Name: C.GoString(C.git_tree_entry_name(entry)),
					ID:   objectID(C.git_tree_entry_id(entry)),
					Mode: mode,
				}
			}
			return nil
		}
		if err := search(tree); err != nil {
			return err
		}
		dir := tree
		var path string
		for part := range strings.SplitSeq(bucket, "/") {
			if path == "" {
				path = part
			} else {
				path += "/" + part
			}
			name, err := cstring(part)
			if err != nil {
				return err
			}
			entry := C.git_tree_entry_byname(dir, name)
			free(name)
			if entry == nil {
				return nil
			}
			if C.git_tree_entry_filemode_raw(entry) != 0040000 {
				if path == "archive" {
					return fmt.Errorf("archive directory is obstructed in tasks: %s", path)
				}
				return fmt.Errorf("expected a directory in the committed tree: %q", path)
			}
			dir, err = load(C.git_tree_entry_id(entry))
			if err != nil {
				return err
			}
			defer C.git_tree_free(dir)
		}
		return search(dir)
	})
	return found, err
}

type HistoryRecordRequest struct {
	Bucket string
	Prefix string
}

type HistoryRecordResult struct {
	Entry TreeEntry
	Err   error
}

type historyFindSpec struct {
	count      uint64
	nameOffset uint64
	nameLen    uint64
	id         ID
	mode       uint32
}

func makeHistoryFindResults(specs ...historyFindSpec) []C.history_find_result {
	out := make([]C.history_find_result, len(specs))
	for i, spec := range specs {
		out[i] = C.history_find_result{
			count:       C.size_t(spec.count),
			name_offset: C.size_t(spec.nameOffset),
			name_len:    C.size_t(spec.nameLen),
			id:          nativeID(spec.id),
			mode:        C.uint32_t(spec.mode),
		}
	}
	return out
}

func applyHistoryFindings(results []HistoryRecordResult, indices []int, findingsPtr unsafe.Pointer, findingCount uint64, namesPtr unsafe.Pointer, namesLen uint64) error {
	count, err := nativeSliceCount(findingsPtr, findingCount, "history record findings")
	if err != nil {
		return err
	}
	if len(indices) == 0 {
		return nil
	}
	if count < len(indices) {
		return errors.New("history record findings count shorter than request batch")
	}
	rawNames, err := copyNativeBytes(namesPtr, namesLen, "history record names")
	if err != nil {
		return err
	}
	var names string
	if len(rawNames) > 0 {
		names = unsafe.String(unsafe.SliceData(rawNames), len(rawNames))
	}
	findings := unsafe.Slice((*C.history_find_result)(findingsPtr), count)
	for j, reqIdx := range indices {
		if reqIdx < 0 || reqIdx >= len(results) {
			return errors.New("history record index out of bounds")
		}
		found := &findings[j]
		if found.count > 1 || found.count == 1 && results[reqIdx].Entry.Name != "" {
			results[reqIdx].Entry = TreeEntry{}
			results[reqIdx].Err = errors.New("ambiguous committed record")
			continue
		}
		if found.count == 1 {
			mode := uint32(found.mode)
			if mode != 0100644 && mode != 0100755 {
				results[reqIdx].Entry = TreeEntry{}
				results[reqIdx].Err = errors.New("not a regular committed record")
				continue
			}
			off := uint64(found.name_offset)
			length := uint64(found.name_len)
			if off > uint64(len(names)) || length > uint64(len(names))-off {
				return errors.New("history record name out of bounds")
			}
			results[reqIdx].Entry = TreeEntry{
				Name: names[int(off) : int(off)+int(length)],
				ID:   objectID(&found.id),
				Mode: mode,
			}
		}
	}
	return nil
}

// HistoryRecords resolves a batch of historical ticket lookups against one
// root tree, loading the root, archive, and each referenced bucket tree once.
// Per-request errors preserve HistoryRecord's root-before-archive ordering and
// isolate obstructed buckets to the requests targeting them.
func (r *Repository) HistoryRecords(root ID, requests []HistoryRecordRequest) ([]HistoryRecordResult, error) {
	if len(requests) == 0 {
		return nil, nil
	}
	results := make([]HistoryRecordResult, len(requests))
	err := r.callNative("look up historical records", false, func(repo *C.git_repository) error {
		load := func(id *C.git_oid) (*C.git_tree, error) {
			var tree *C.git_tree
			err := nativeError("load history lookup tree", C.git_tree_lookup(&tree, repo, id))
			return tree, err
		}
		id := nativeID(root)
		rootTree, err := load(&id)
		if err != nil {
			return err
		}
		defer C.git_tree_free(rootTree)

		totalPrefixBytes := 0
		for _, req := range requests {
			totalPrefixBytes += len(req.Prefix)
		}
		prefixBytes := make([]byte, 0, totalPrefixBytes)
		spans := make([]C.history_prefix_span, 0, len(requests))
		active := make([]int, 0, len(requests))
		for i, req := range requests {
			if err := validateHistoryPrefix(req.Prefix); err != nil {
				results[i].Err = err
				continue
			}
			spans = append(spans, C.history_prefix_span{
				offset: C.size_t(len(prefixBytes)),
				len:    C.size_t(len(req.Prefix)),
			})
			prefixBytes = append(prefixBytes, req.Prefix...)
			active = append(active, i)
		}
		if len(active) == 0 {
			return nil
		}

		// Ensure non-nil pointer for C even if all prefixes were empty.
		if len(prefixBytes) == 0 {
			prefixBytes = []byte{0}
		}
		prefixPtr := (*C.char)(unsafe.Pointer(&prefixBytes[0]))

		var slab C.history_find_slab
		defer C.history_find_slab_free(&slab)

		applyFindings := func(tree *C.git_tree, indices []int, groupSpans []C.history_prefix_span) error {
			if len(indices) == 0 {
				return nil
			}
			if err := nativeError("find historical records", C.history_find_records(
				&slab, tree, prefixPtr, &groupSpans[0], C.size_t(len(indices)),
			)); err != nil {
				return err
			}
			return applyHistoryFindings(
				results,
				indices,
				unsafe.Pointer(slab.results), uint64(slab.results_count),
				unsafe.Pointer(slab.names), uint64(slab.names_len),
			)
		}

		if err := applyFindings(rootTree, active, spans); err != nil {
			return err
		}

		// Group surviving requests by archive bucket so each intermediate
		// directory and bucket tree is loaded at most once.
		type bucketGroup struct {
			indices []int
			spans   []C.history_prefix_span
		}
		groups := make(map[string]*bucketGroup)
		var bucketOrder []string
		for j, reqIdx := range active {
			if results[reqIdx].Err != nil {
				continue
			}
			bucket := requests[reqIdx].Bucket
			g, ok := groups[bucket]
			if !ok {
				g = &bucketGroup{}
				groups[bucket] = g
				bucketOrder = append(bucketOrder, bucket)
			}
			g.indices = append(g.indices, reqIdx)
			g.spans = append(g.spans, spans[j])
		}
		if len(bucketOrder) == 0 {
			return nil
		}

		dirTrees := map[string]*C.git_tree{"": rootTree}
		dirErrs := map[string]error{}
		var loadedTrees []*C.git_tree
		defer func() {
			for _, tree := range loadedTrees {
				C.git_tree_free(tree)
			}
		}()

		resolveDir := func(bucket string) (*C.git_tree, error) {
			if bucket == "" {
				return nil, nil
			}
			dir := rootTree
			var path string
			for part := range strings.SplitSeq(bucket, "/") {
				if path == "" {
					path = part
				} else {
					path += "/" + part
				}
				if cachedErr, failed := dirErrs[path]; failed {
					return nil, cachedErr
				}
				if cachedTree, ok := dirTrees[path]; ok {
					if cachedTree == nil {
						return nil, nil
					}
					dir = cachedTree
					continue
				}
				name, err := cstring(part)
				if err != nil {
					dirErrs[path] = err
					return nil, err
				}
				entry := C.git_tree_entry_byname(dir, name)
				free(name)
				if entry == nil {
					dirTrees[path] = nil
					return nil, nil
				}
				if C.git_tree_entry_filemode_raw(entry) != 0040000 {
					var err error
					if path == "archive" {
						err = fmt.Errorf("archive directory is obstructed in tasks: %s", path)
					} else {
						err = fmt.Errorf("expected a directory in the committed tree: %q", path)
					}
					dirErrs[path] = err
					return nil, err
				}
				child, err := load(C.git_tree_entry_id(entry))
				if err != nil {
					dirErrs[path] = err
					return nil, err
				}
				loadedTrees = append(loadedTrees, child)
				dirTrees[path] = child
				dir = child
			}
			return dir, nil
		}

		for _, bucket := range bucketOrder {
			g := groups[bucket]
			dir, err := resolveDir(bucket)
			if err != nil {
				for _, reqIdx := range g.indices {
					results[reqIdx].Err = err
				}
				continue
			}
			if dir == nil {
				continue
			}
			if err := applyFindings(dir, g.indices, g.spans); err != nil {
				return err
			}
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	return results, nil
}

// TreeTicketEntries returns all committed tree entries matching prefix
// ("PREFIX-N ") and a nonempty ".md" title in the root of revision and, when
// bucket is nonempty, in the specified literal archive bucket directory.
// Returned TreeEntry.Name values are slash-separated paths relative to the
// repository root. Unlike HistoryRecord, duplicate matches and non-regular
// modes are returned to the caller so single-ticket reads preserve exact
// duplicate counts and mode diagnostics without loading unrelated entries.
func (r *Repository) TreeTicketEntries(revision ID, bucket, prefix string) ([]TreeEntry, error) {
	if bucket != "" {
		if err := literalPath(bucket); err != nil {
			return nil, err
		}
	}
	if err := validateHistoryPrefix(prefix); err != nil {
		return nil, err
	}
	return r.treeTicketEntries(revision, bucket, prefix)
}

func (r *Repository) treeTicketEntries(revision ID, bucket, prefix string) ([]TreeEntry, error) {
	var result []TreeEntry
	err := r.callNative("look up committed ticket entries", false, func(repo *C.git_repository) error {
		p, err := cstring(prefix)
		if err != nil {
			return err
		}
		defer free(p)
		rootTree, err := commitTree(repo, revision)
		if err != nil {
			return err
		}
		defer C.git_tree_free(rootTree)

		collect := func(tree *C.git_tree, dir string) {
			idx := C.history_prefix_lower_bound(tree, p, C.size_t(len(prefix)))
			for {
				entry := C.history_next_record(tree, &idx, p, C.size_t(len(prefix)))
				if entry == nil {
					break
				}
				name := C.GoString(C.git_tree_entry_name(entry))
				if dir != "" {
					name = dir + "/" + name
				}
				result = append(result, TreeEntry{
					Name: name,
					ID:   objectID(C.git_tree_entry_id(entry)),
					Mode: uint32(C.git_tree_entry_filemode_raw(entry)),
				})
			}
		}

		collect(rootTree, "")
		if bucket == "" {
			return nil
		}

		dir := rootTree
		var path string
		for part := range strings.SplitSeq(bucket, "/") {
			if path == "" {
				path = part
			} else {
				path += "/" + part
			}
			name, err := cstring(part)
			if err != nil {
				return err
			}
			entry := C.git_tree_entry_byname(dir, name)
			free(name)
			if entry == nil {
				return nil
			}
			if C.git_tree_entry_filemode_raw(entry) != 0040000 {
				if path == "archive" {
					return fmt.Errorf("archive directory is obstructed in tasks: %s", path)
				}
				return fmt.Errorf("expected a directory in the committed tree: %q", path)
			}
			var child *C.git_tree
			if err := nativeError("lookup subtree", C.git_tree_lookup(&child, repo, C.git_tree_entry_id(entry))); err != nil {
				return err
			}
			defer C.git_tree_free(child)
			dir = child
		}
		collect(dir, bucket)
		return nil
	})
	return result, err
}
