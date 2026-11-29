package git

/*
#include <git2.h>
#include <git2/sys/errors.h>
#include <git2/sys/repository.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
 char *data;
 size_t len;
 size_t cap;
} task_path_buf;

static int task_path_buf_append(task_path_buf *buf, const char *name, size_t name_len, int slash) {
 size_t extra = name_len + (slash ? 1 : 0);
 if (extra < name_len || buf->len > SIZE_MAX - extra - 1) {
  git_error_set_oom();
  return GIT_ERROR;
 }
 size_t needed = buf->len + extra + 1;
 if (needed > buf->cap) {
  size_t cap = buf->cap ? buf->cap : 256;
  while (cap < needed) {
   if (cap > SIZE_MAX / 2) {
    cap = needed;
    break;
   }
   cap *= 2;
  }
  char *next = realloc(buf->data, cap);
  if (!next) {
   git_error_set_oom();
   return GIT_ERROR;
  }
  buf->data = next;
  buf->cap = cap;
 }
 memcpy(buf->data + buf->len, name, name_len);
 buf->len += name_len;
 if (slash) {
  buf->data[buf->len++] = '/';
 }
 buf->data[buf->len] = '\0';
 return 0;
}

static int task_tree_entry_cmp(const git_tree_entry *a, const git_tree_entry *b) {
 const char *na = git_tree_entry_name(a);
 const char *nb = git_tree_entry_name(b);
 size_t la = strlen(na), lb = strlen(nb);
 size_t minlen = la < lb ? la : lb;
 int cmp = memcmp(na, nb, minlen);
 if (cmp != 0) return cmp;
 unsigned char ca = (la > minlen) ? (unsigned char)na[minlen] : (git_tree_entry_type(a) == GIT_OBJECT_TREE ? '/' : 0);
 unsigned char cb = (lb > minlen) ? (unsigned char)nb[minlen] : (git_tree_entry_type(b) == GIT_OBJECT_TREE ? '/' : 0);
 return (int)ca - (int)cb;
}

static int task_tree_entry_same(const git_tree_entry *a, const git_tree_entry *b) {
 if (!a || !b) return a == b;
 return git_tree_entry_filemode_raw(a) == git_tree_entry_filemode_raw(b) &&
  git_oid_equal(git_tree_entry_id(a), git_tree_entry_id(b));
}

static int task_walk_changed_merge_attrs(
 git_repository *repo,
 const git_tree *base,
 const git_tree *ours,
 const git_tree *theirs,
 int flags,
 task_path_buf *buf,
 size_t *checked) {
 if (!ours && !theirs) return 0;
 if (base && ours && theirs &&
  git_oid_equal(git_tree_id(base), git_tree_id(ours)) &&
  git_oid_equal(git_tree_id(base), git_tree_id(theirs))) {
  return 0;
 }
 size_t bi = 0, oi = 0, ti = 0;
 size_t bn = base ? git_tree_entrycount(base) : 0;
 size_t on = ours ? git_tree_entrycount(ours) : 0;
 size_t tn = theirs ? git_tree_entrycount(theirs) : 0;

 while (oi < on || ti < tn) {
  const git_tree_entry *be = bi < bn ? git_tree_entry_byindex(base, bi) : NULL;
  const git_tree_entry *oe = oi < on ? git_tree_entry_byindex(ours, oi) : NULL;
  const git_tree_entry *te = ti < tn ? git_tree_entry_byindex(theirs, ti) : NULL;

  const git_tree_entry *min = be;
  if (oe && (!min || task_tree_entry_cmp(oe, min) < 0)) min = oe;
  if (te && (!min || task_tree_entry_cmp(te, min) < 0)) min = te;

  const git_tree_entry *b = NULL, *o = NULL, *t = NULL;
  if (be && task_tree_entry_cmp(be, min) == 0) { b = be; bi++; }
  if (oe && task_tree_entry_cmp(oe, min) == 0) { o = oe; oi++; }
  if (te && task_tree_entry_cmp(te, min) == 0) { t = te; ti++; }

  if (!o && !t) continue;
  if (task_tree_entry_same(b, o) && task_tree_entry_same(b, t)) continue;

  const char *name = git_tree_entry_name(min);
  size_t name_len = strlen(name);
  size_t saved_len = buf->len;

  if (git_tree_entry_type(min) == GIT_OBJECT_TREE) {
   if (task_path_buf_append(buf, name, name_len, 1) < 0) return GIT_ERROR;
   git_tree *b_sub = NULL, *o_sub = NULL, *t_sub = NULL;
   int error = 0;
   if (b) error = git_tree_lookup(&b_sub, repo, git_tree_entry_id(b));
   if (!error && o) error = git_tree_lookup(&o_sub, repo, git_tree_entry_id(o));
   if (!error && t) error = git_tree_lookup(&t_sub, repo, git_tree_entry_id(t));
   if (!error) {
    error = task_walk_changed_merge_attrs(repo, b_sub, o_sub, t_sub, flags, buf, checked);
   }
   if (b_sub) git_tree_free(b_sub);
   if (o_sub) git_tree_free(o_sub);
   if (t_sub) git_tree_free(t_sub);
   buf->len = saved_len;
   if (buf->data) buf->data[saved_len] = '\0';
   if (error) return error;
  } else {
   if (task_path_buf_append(buf, name, name_len, 0) < 0) return GIT_ERROR;
   const char *value = NULL;
   int error = git_attr_get(&value, repo, flags, buf->data, "merge");
   (*checked)++;
   if (!error && GIT_ATTR_HAS_VALUE(value)) {
    git_error_set(GIT_ERROR_MERGE, "unsupported cleanup merge attribute at '%s'", buf->data);
    error = GIT_ERROR;
   }
   buf->len = saved_len;
   if (buf->data) buf->data[saved_len] = '\0';
   if (error) return error;
  }
 }
 return 0;
}

static int task_check_changed_merge_attrs(
 git_repository *repo,
 const git_tree *base,
 const git_tree *ours,
 const git_tree *theirs,
 int flags,
 size_t *checked) {
 task_path_buf buf = { NULL, 0, 0 };
 *checked = 0;
 int error = task_walk_changed_merge_attrs(repo, base, ours, theirs, flags, &buf, checked);
 free(buf.data);
 return error;
}
*/
import "C"

import (
	"fmt"
	"strings"
)

// MergeWouldKeepTree tests the default three-way merge, not the history of
// destination snapshots. Callers should check literal ancestry first.
func (r *Repository) MergeWouldKeepTree(source, destination ID, destinationRef string) (bool, error) {
	same, _, err := r.mergeWouldKeepTree(source, destination, destinationRef)
	return same, err
}

func (r *Repository) mergeWouldKeepTree(source, destination ID, destinationRef string) (bool, uint64, error) {
	mergeDriverRegistry.Lock()
	defer mergeDriverRegistry.Unlock()
	var same bool
	var attrChecks uint64
	err := r.call("simulate cleanup merge", func(repo *C.git_repository) error {
		if C.git_repository_is_shallow(repo) != 0 {
			return fmt.Errorf("cannot simulate cleanup merge with shallow history")
		}
		if err := checkCleanupMergeConfig(repo, destinationRef); err != nil {
			return err
		}
		return withMergeQuarantine(repo, func(quarantine *C.git_repository) error {
			var ours, theirs *C.git_commit
			dst, src := nativeID(destination), nativeID(source)
			if err := nativeError("read cleanup destination", C.git_commit_lookup(&ours, quarantine, &dst)); err != nil {
				return err
			}
			defer C.git_commit_free(ours)
			if err := nativeError("read cleanup source", C.git_commit_lookup(&theirs, quarantine, &src)); err != nil {
				return err
			}
			defer C.git_commit_free(theirs)
			var base C.git_oid
			if err := nativeError("find cleanup merge base", C.git_merge_base(&base, quarantine, &dst, &src)); err != nil {
				return err
			}
			var options C.git_merge_options
			if err := nativeError("initialize cleanup merge", C.git_merge_options_init(&options, C.GIT_MERGE_OPTIONS_VERSION)); err != nil {
				return err
			}
			var index *C.git_index
			if err := nativeError("simulate cleanup merge", C.git_merge_commits(&index, quarantine, ours, theirs, &options)); err != nil {
				return err
			}
			defer C.git_index_free(index)
			if C.git_index_has_conflicts(index) != 0 {
				return nil
			}
			var tree C.git_oid
			if err := nativeError("write simulated cleanup tree", C.git_index_write_tree_to(&tree, index, quarantine)); err != nil {
				return err
			}
			if C.git_oid_equal(&tree, C.git_commit_tree_id(ours)) == 0 {
				return nil
			}
			// No external drivers are registered and the snapshot rejected
			// driver configuration. Check attributes on paths changed from the
			// merge base before accepting even an apparently unchanged result
			// (e.g., a custom or union driver).
			var baseCommit *C.git_commit
			if err := nativeError("read cleanup merge base", C.git_commit_lookup(&baseCommit, quarantine, &base)); err != nil {
				return err
			}
			defer C.git_commit_free(baseCommit)
			var baseTree, oursTree, theirsTree *C.git_tree
			if err := nativeError("read merge base attribute tree", C.git_commit_tree(&baseTree, baseCommit)); err != nil {
				return err
			}
			defer C.git_tree_free(baseTree)
			if err := nativeError("read destination attribute tree", C.git_commit_tree(&oursTree, ours)); err != nil {
				return err
			}
			defer C.git_tree_free(oursTree)
			if err := nativeError("read source attribute tree", C.git_commit_tree(&theirsTree, theirs)); err != nil {
				return err
			}
			defer C.git_tree_free(theirsTree)
			checked, err := checkCleanupMergeAttrs(quarantine, baseTree, oursTree, theirsTree)
			attrChecks = checked
			if err != nil {
				return err
			}
			same = true
			return nil
		})
	})
	return same && err == nil, attrChecks, err
}

func checkCleanupMergeAttrs(repo *C.git_repository, base, ours, theirs *C.git_tree) (uint64, error) {
	var checked C.size_t
	err := nativeError("verify cleanup merge attributes", C.task_check_changed_merge_attrs(repo, base, ours, theirs, 0, &checked))
	total := uint64(checked)
	if err != nil || checked == 0 {
		return total, err
	}
	// The destination need not be checked out. Check its attributes in
	// isolation from the working checkout, using a disposable index.
	var index *C.git_index
	if err := nativeError("create cleanup attribute index", C.git_index_new(&index)); err != nil {
		return total, err
	}
	defer C.git_index_free(index)
	if err := nativeError("load cleanup attribute index", C.git_index_read_tree(index, ours)); err != nil {
		return total, err
	}
	if err := nativeError("select cleanup attribute index", C.git_repository_set_index(repo, index)); err != nil {
		return total, err
	}
	if err := nativeError("refresh cleanup attributes", C.git_attr_cache_flush(repo)); err != nil {
		return total, err
	}
	var indexChecked C.size_t
	err = nativeError("verify cleanup merge attributes", C.task_check_changed_merge_attrs(repo, base, ours, theirs, C.GIT_ATTR_CHECK_INDEX_ONLY, &indexChecked))
	total += uint64(indexChecked)
	return total, err
}

func checkCleanupMergeConfig(repo *C.git_repository, destinationRef string) error {
	var config *C.git_config
	if err := nativeError("read cleanup merge configuration", C.git_repository_config_snapshot(&config, repo)); err != nil {
		return err
	}
	defer C.git_config_free(config)
	var iterator *C.git_config_iterator
	if err := nativeError("iterate cleanup merge configuration", C.git_config_iterator_new(&iterator, config)); err != nil {
		return err
	}
	defer C.git_config_iterator_free(iterator)
	branchOptions := "branch." + strings.TrimPrefix(destinationRef, "refs/heads/") + ".mergeoptions"
	for {
		var entry *C.git_config_entry
		code := C.git_config_next(&entry, iterator)
		if code == C.GIT_ITEROVER {
			return nil
		}
		if err := nativeError("read cleanup merge configuration entry", code); err != nil {
			return err
		}
		key := C.GoString(entry.name)
		switch key {
		case "merge.autostash",
			"merge.branchdesc",
			"merge.conflictstyle",
			"merge.defaulttoupstream",
			"merge.ff",
			"merge.guitool",
			"merge.log",
			"merge.stat",
			"merge.summary",
			"merge.suppressdest",
			"merge.tool",
			"merge.verbosity",
			"merge.verifysignatures":
			continue // These do not select a content merge policy.
		}
		if key == branchOptions || strings.HasPrefix(key, "merge.") {
			return fmt.Errorf("unsupported cleanup merge policy: %s", key)
		}
	}
}
