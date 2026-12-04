package git

import (
	"bytes"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/testutil"
)

func TestConfigurationEffectiveCacheInvalidation(t *testing.T) {
	injectConfiguration(t)
	t.Setenv("GIT_CONFIG_PARAMETERS", "")
	repo, _ := fixture(t, false)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	top := filepath.Join(dir, "top")
	alias := filepath.Join(dir, "alias")
	first := filepath.Join(dir, "first")
	second := filepath.Join(dir, "second")
	optional := filepath.Join(dir, "optional")
	branchLeaf := filepath.Join(dir, "branch-leaf")

	writeCommandInclude(t, first, "[tasktool]\nvalue = first\nimplicit\nempty =\n")
	writeCommandInclude(t, second, "[tasktool]\nvalue = second\n")
	writeCommandInclude(t, branchLeaf, "[tasktool]\nbranch = main-only\n")
	if err := os.Symlink(first, alias); err != nil {
		t.Fatal(err)
	}
	writeCommandInclude(t, top, "[include]\npath = alias\n[include]\npath = optional\n[includeIf \"onbranch:main\"]\npath = branch-leaf\n")
	if err := repo.SetLocalConfig("include.path", top); err != nil {
		t.Fatal(err)
	}

	var work configurationWork
	repo.configuration.work = &work
	defer func() { repo.configuration.work = nil }()

	// First call after SetLocalConfig rebuilds once; repeated calls reuse cache.
	if got, err := repo.Config("tasktool.value"); err != nil || got != "first" {
		t.Fatalf("initial value: %q %v", got, err)
	}
	if work.assemblies != 1 || work.evaluations != 1 {
		t.Fatalf("expected 1 initial assembly/evaluation, got %+v", work)
	}
	for range 3 {
		if got, err := repo.Config("tasktool.value"); err != nil || got != "first" {
			t.Fatalf("cached value: %q %v", got, err)
		}
		if got, err := configBool(repo, "tasktool.implicit"); err != nil || !got {
			t.Fatalf("cached implicit bool: %v %v", got, err)
		}
		if got, err := repo.Config("tasktool.empty"); err != nil || got != "" {
			t.Fatalf("cached empty value: %q %v", got, err)
		}
		if got, err := repo.Config("tasktool.branch"); err != nil || got != "main-only" {
			t.Fatalf("cached branch value: %q %v", got, err)
		}
	}
	if work.assemblies != 1 || work.evaluations != 1 {
		t.Fatalf("repeated unchanged calls rebuilt config: %+v", work)
	}

	// Same-size, same-mtime edit invalidates cache.
	info, err := os.Stat(first)
	if err != nil {
		t.Fatal(err)
	}
	writeCommandInclude(t, first, "[tasktool]\nvalue = other\nimplicit\nempty =\n")
	if err := os.Chtimes(first, info.ModTime(), info.ModTime()); err != nil {
		t.Fatal(err)
	}
	if got, err := repo.Config("tasktool.value"); err != nil || got != "other" {
		t.Fatalf("same-mtime edit missed: %q %v", got, err)
	}
	if work.assemblies != 2 {
		t.Fatalf("same-mtime edit did not rebuild: %+v", work)
	}

	// Same-bytes inode replacement invalidates cache.
	replacement := filepath.Join(dir, "replacement")
	writeCommandInclude(t, replacement, "[tasktool]\nvalue = other\nimplicit\nempty =\n")
	if err := os.Chtimes(replacement, info.ModTime(), info.ModTime()); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(replacement, first); err != nil {
		t.Fatal(err)
	}
	if got, err := repo.Config("tasktool.value"); err != nil || got != "other" {
		t.Fatalf("inode replacement value: %q %v", got, err)
	}
	if work.assemblies != 3 {
		t.Fatalf("inode replacement did not invalidate cache: %+v", work)
	}

	// Symlink retargeting invalidates cache.
	if err := os.Remove(alias); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(second, alias); err != nil {
		t.Fatal(err)
	}
	if got, err := repo.Config("tasktool.value"); err != nil || got != "second" {
		t.Fatalf("retargeted symlink value: %q %v", got, err)
	}
	if work.assemblies != 4 {
		t.Fatalf("retargeted symlink did not invalidate cache: %+v", work)
	}

	// Previously missing include file appearing invalidates cache.
	writeCommandInclude(t, optional, "[tasktool]\noptional = appeared\n")
	if got, err := repo.Config("tasktool.optional"); err != nil || got != "appeared" {
		t.Fatalf("appeared optional include: %q %v", got, err)
	}
	if work.assemblies != 5 {
		t.Fatalf("appeared optional include did not invalidate cache: %+v", work)
	}

	// Deleting an existing include file invalidates cache.
	if err := os.Remove(optional); err != nil {
		t.Fatal(err)
	}
	if _, err := repo.Config("tasktool.optional"); !HasCode(err, NotFound) {
		t.Fatalf("deleted optional include remained visible: %v", err)
	}
	if work.assemblies != 6 {
		t.Fatalf("deleted optional include did not invalidate cache: %+v", work)
	}

	// Branch change invalidates cache, and an inactive branch's malformed file
	// must not fail validation once HEAD switched away.
	writeCommandInclude(t, filepath.Join(paths.GitDir, "HEAD"), "ref: refs/heads/topic\n")
	writeCommandInclude(t, branchLeaf, "[malformed")
	if _, err := repo.Config("tasktool.branch"); !HasCode(err, NotFound) {
		t.Fatalf("branch switch retained old branch include or failed on inactive file: %v", err)
	}
	if work.assemblies != 7 {
		t.Fatalf("branch switch did not invalidate cache: %+v", work)
	}

	// Switching back onto main sees the malformed file, invalidates cache,
	// and refuses both read and write operations without mutating local config.
	writeCommandInclude(t, filepath.Join(paths.GitDir, "HEAD"), "ref: refs/heads/main\n")
	if _, err := repo.Config("tasktool.branch"); err == nil {
		t.Fatal("malformed active include was bypassed by cache")
	}
	if repo.configuration.cached != nil {
		t.Fatal("failed apply retained stale cached config")
	}
	if _, err := repo.Paths(); err == nil {
		t.Fatal("Paths bypassed fresh malformed include")
	}
	if err := repo.SetLocalConfig("tasktool.mustnotwrite", "bad"); err == nil {
		t.Fatal("local mutation bypassed fresh malformed include")
	}
	writeCommandInclude(t, branchLeaf, "[tasktool]\nbranch = recovered\n")
	if _, err := repo.Config("tasktool.mustnotwrite"); !HasCode(err, NotFound) {
		t.Fatalf("refused mutation changed local configuration: %v", err)
	}
	if got, err := repo.Config("tasktool.branch"); err != nil || got != "recovered" {
		t.Fatalf("recovery after malformed include: %q %v", got, err)
	}

	// Unreadable active file invalidates cache and fails cleanly.
	if os.Geteuid() != 0 {
		if err := os.Chmod(branchLeaf, 0); err != nil {
			t.Fatal(err)
		}
		if _, err := repo.Config("tasktool.branch"); err == nil {
			t.Fatal("unreadable active include was bypassed by cache")
		}
		if err := os.Chmod(branchLeaf, 0600); err != nil {
			t.Fatal(err)
		}
		if got, err := repo.Config("tasktool.branch"); err != nil || got != "recovered" {
			t.Fatalf("recovery after chmod: %q %v", got, err)
		}
	}
}

func TestConfigurationEffectiveOperationWork(t *testing.T) {
	for _, mode := range []string{"ordinary", "command", "empty-command-include", "worktree", "empty-worktree"} {
		t.Run(mode, func(t *testing.T) {
			t.Setenv("GIT_CONFIG_COUNT", "0")
			t.Setenv("GIT_CONFIG_PARAMETERS", "")
			setup := time.Now()
			repo, root := fixture(t, false)
			paths, err := repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			leaf := filepath.Join(t.TempDir(), "leaf")
			writeCommandInclude(t, leaf, "[tasktool]\nvalue = ordinary\n")
			if err := repo.SetLocalConfig("include.path", leaf); err != nil {
				t.Fatal(err)
			}
			switch mode {
			case "command":
				injectConfiguration(t, [2]string{"tasktool.value", "command"})
			case "empty-command-include":
				empty := filepath.Join(t.TempDir(), "empty")
				writeCommandInclude(t, empty, "")
				injectConfiguration(t, [2]string{"include.path", empty})
			case "worktree", "empty-worktree":
				if err := repo.SetLocalConfig("extensions.worktreeConfig", "true"); err != nil {
					t.Fatal(err)
				}
				contents := ""
				if mode == "worktree" {
					contents = "[tasktool]\nvalue = worktree\n"
				}
				writeCommandInclude(t, filepath.Join(paths.GitDir, "config.worktree"), contents)
			}
			setupTime := time.Since(setup)
			start := time.Now()
			opened, err := Open(root)
			if err != nil {
				t.Fatal(err)
			}
			defer opened.Close()
			openTime := time.Since(start)
			var work configurationWork
			opened.configuration.work = &work
			parses := parseCacheCount(&opened.configuration.parsedFiles)
			start = time.Now()
			for range 2 {
				if got, err := opened.Paths(); err != nil || got != paths {
					t.Fatalf("paths changed: %+v %v", got, err)
				}
			}
			want := "ordinary"
			if mode == "command" || mode == "worktree" {
				want = mode
			}
			if got, err := opened.Config("tasktool.value"); err != nil || got != want {
				t.Fatalf("value = %q, want %q: %v", got, want, err)
			}
			operationTime := time.Since(start)
			if work.paths != 2 || work.evaluations != 0 || work.assemblies != 0 || work.nativeRecords != 0 || work.reads < 6 {
				t.Fatalf("unexpected cached operation work: %+v", work)
			}
			// Modifying an active ordinary source invalidates the cached
			// effective configuration and triggers one fresh re-evaluation and
			// native overlay assembly.
			work = configurationWork{}
			writeCommandInclude(t, leaf, "[tasktool]\nvalue = ordinary-updated\n")
			updatedWant := "ordinary-updated"
			if mode == "command" || mode == "worktree" {
				updatedWant = mode
			}
			if got, err := opened.Config("tasktool.value"); err != nil || got != updatedWant {
				t.Fatalf("updated value = %q, want %q: %v", got, updatedWant, err)
			}
			evaluations := uint64(2)
			if mode == "ordinary" {
				evaluations = 1
			}
			if work.evaluations != evaluations || work.assemblies != 1 || work.copies != work.nativeRecords || work.reads < 2 {
				t.Fatalf("unexpected miss operation work: %+v", work)
			}
			if got, err := opened.Config("tasktool.value"); err != nil || got != updatedWant {
				t.Fatalf("recached value = %q, want %q: %v", got, updatedWant, err)
			}
			if work.evaluations != evaluations || work.assemblies != 1 {
				t.Fatalf("second read after update did not reuse cached config: %+v", work)
			}
			if count := parseCacheCount(&opened.configuration.parsedFiles) - parses; count != 1 {
				t.Fatalf("expected exactly 1 parse miss for updated leaf, got %d", count)
			}
			t.Logf("setup=%s open/discovery/admission=%s opens=1 operations=%s work=%+v (capture/graph durations overlap)", setupTime, openTime, operationTime, work)
		})
	}
}

func TestConfigurationEffectiveReuseFreshnessAndRecords(t *testing.T) {
	injectConfiguration(t)
	t.Setenv("GIT_CONFIG_PARAMETERS", "")
	repo, _ := fixture(t, false)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	top, alias := filepath.Join(dir, "top"), filepath.Join(dir, "alias")
	first := filepath.Join(dir, "first")
	writeCommandInclude(t, first, "[tasktool]\nvalue = first\nimplicit\nempty =\n")
	if err := os.Symlink(first, alias); err != nil {
		t.Fatal(err)
	}
	writeCommandInclude(t, top, "[include]\npath = alias\n[includeIf \"onbranch:main\"]\npath = alias\n[includeIf \"gitdir:"+paths.GitDir+"\"]\npath = alias\n[includeIf \"hasconfig:remote.*.url:https://host/**\"]\npath = alias\n[remote \"later\"]\nurl = https://host/repo\n")
	if err := repo.SetLocalConfig("include.path", top); err != nil {
		t.Fatal(err)
	}
	// Compare the fast path to a complete final evaluation, including origins,
	// ordering, levels, depths, nil values, and independent duplicate values.
	func() {
		runtime.LockOSThread()
		defer runtime.UnlockOSThread()
		configuration := repo.configuration
		files := newConfigurationFileCapture(&configuration.parsedFiles)
		locations, err := findConfigurationLocations(repo.ptr, false)
		if err != nil {
			t.Fatal(err)
		}
		sources, err := configuration.sourcesFromLocations(files, locations)
		if err != nil {
			t.Fatal(err)
		}
		context := configurationContext{gitdir: paths.GitDir, branch: "refs/heads/main"}
		want, err := (&hasconfigEvaluation{matches: context.matches}).evaluate(sources)
		if err != nil {
			t.Fatal(err)
		}
		var work configurationWork
		configuration.work = &work
		defer func() { configuration.work = nil }()
		got, err := configuration.effectiveRecords(repo.ptr, nil)
		if err != nil || !reflect.DeepEqual(got, want) || work.evaluations != 1 {
			t.Fatalf("single evaluation differs: %v work=%+v", err, work)
		}
		found := 0
		for i := range got {
			if got[i].name == "tasktool.value" {
				if got[i].value == nil || *got[i].value != "first" || got[i].origin != alias {
					t.Fatalf("lost fresh value/lexical origin or aliased occurrence: %+v", got[i])
				}
				*got[i].value = "private mutation"
				found++
			}
		}
		if found < 3 {
			t.Fatalf("missing include occurrences: %d", found)
		}
		if again, err := configuration.effectiveRecords(repo.ptr, nil); err != nil || !reflect.DeepEqual(again, want) {
			t.Fatalf("output mutated a retained input: %v", err)
		}
	}()
	// The disabled worktree and false hasconfig closure remain validated with
	// exactly the old error precedence, even after a successful fast operation.
	writeCommandInclude(t, top, "[extensions]\nworktreeConfig = invalid\n[include]\npath\n")
	if _, err := repo.Paths(); err == nil || !strings.Contains(err.Error(), "active Git include.path requires a value") {
		t.Fatalf("value conversion masked graph failure: %v", err)
	}
	writeCommandInclude(t, top, "[extensions]\nworktreeConfig = invalid\n")
	if _, err := repo.Paths(); err == nil || err.Error() != "invalid extensions.worktreeConfig" {
		t.Fatalf("conversion failure lost: %v", err)
	}
	writeCommandInclude(t, top, "[extensions]\nworktreeConfig = false\n[includeIf \"hasconfig:remote.*.url:never\"]\npath = alias\n")
	writeCommandInclude(t, first, "[remote \"forbidden\"]\nurl = https://host/repo\n")
	if _, err := repo.Paths(); err == nil || !strings.Contains(err.Error(), "remote URLs cannot be configured") {
		t.Fatalf("false closure validation bypassed: %v", err)
	}
}

func TestConfigurationEffectiveReuseRequiresIdenticalSources(t *testing.T) {
	for _, scope := range []string{"command", "worktree"} {
		t.Run(scope, func(t *testing.T) {
			injectConfiguration(t)
			t.Setenv("GIT_CONFIG_PARAMETERS", "")
			repo, root := fixture(t, false)
			paths, err := repo.Paths()
			if err != nil {
				t.Fatal(err)
			}
			leaf := filepath.Join(t.TempDir(), "leaf")
			writeCommandInclude(t, leaf, "[tasktool]\nmatched = final\n")
			if err := repo.SetLocalConfig("includeIf.hasconfig:remote.*.url:https://later/**.path", leaf); err != nil {
				t.Fatal(err)
			}
			if scope == "command" {
				injectConfiguration(t, [2]string{"remote.later.url", "https://later/repo"})
			} else {
				if err := repo.SetLocalConfig("extensions.worktreeConfig", "true"); err != nil {
					t.Fatal(err)
				}
				writeCommandInclude(t, filepath.Join(paths.GitDir, "config.worktree"), "[remote \"later\"]\nurl = https://later/repo\n")
			}
			opened, err := Open(root)
			if err != nil {
				t.Fatal(err)
			}
			defer opened.Close()
			var work configurationWork
			opened.configuration.work = &work
			if got, err := opened.Config("tasktool.matched"); err != nil || got != "final" || work.evaluations != 0 || work.assemblies != 0 {
				t.Fatalf("cached config not reused on unchanged sources: %q %v %+v", got, err, work)
			}
			writeCommandInclude(t, leaf, "[tasktool]\nmatched = refreshed\n")
			if got, err := opened.Config("tasktool.matched"); err != nil || got != "refreshed" || work.evaluations != 2 || work.assemblies != 1 {
				t.Fatalf("ordinary graph reused despite later URL: %q %v %+v", got, err, work)
			}
		})
	}
}

func TestConfigurationBatchedNativeOverlaySnapshotsAndEntries(t *testing.T) {
	t.Parallel()
	if err := initialize(); err != nil {
		t.Fatal(err)
	}
	runtime.LockOSThread()
	defer runtime.UnlockOSThread()

	// Empty record set succeeds cleanly.
	empty, err := configurationNativeRecords(nil)
	if err != nil || empty == nil {
		t.Fatalf("empty native records: %v %v", empty, err)
	}
	// Verify empty overlay can be freed safely.
	repo, _ := fixture(t, false)
	defer repo.Close()
	if err := repo.SetLocalConfig("tasktool.dup", "first"); err != nil {
		t.Fatal(err)
	}
	// Exercise duplicate keys, valueless entries, empty values, and snapshots
	// across repeated ConfigurationEntries / Config calls.
	dir := t.TempDir()
	inc := filepath.Join(dir, "inc")
	writeCommandInclude(t, inc, "[tasktool]\ndup = second\nimplicit\nempty =\n")
	if err := repo.SetLocalConfig("include.path", inc); err != nil {
		t.Fatal(err)
	}
	entries, err := repo.ConfigurationEntries()
	if err != nil {
		t.Fatal(err)
	}
	var seen []ConfigurationEntry
	for _, entry := range entries {
		if strings.HasPrefix(entry.Name, "tasktool.") {
			seen = append(seen, entry)
		}
	}
	want := []ConfigurationEntry{
		{Name: "tasktool.dup", Value: "first", HasValue: true},
		{Name: "tasktool.dup", Value: "second", HasValue: true},
		{Name: "tasktool.implicit", Value: "", HasValue: false},
		{Name: "tasktool.empty", Value: "", HasValue: true},
	}
	if !reflect.DeepEqual(seen, want) {
		t.Fatalf("entries = %#v, want %#v", seen, want)
	}
	if got, err := repo.Config("tasktool.dup"); err != nil || got != "second" {
		t.Fatalf("last duplicate key did not win: %q %v", got, err)
	}
	if got, err := configBool(repo, "tasktool.implicit"); err != nil || !got {
		t.Fatalf("implicit bool: %v %v", got, err)
	}
	if got, err := configBool(repo, "tasktool.empty"); err != nil || got {
		t.Fatalf("empty bool: %v %v", got, err)
	}
	// Ensure empty native config can be freed via helper without leaking.
	tmp := &environmentConfiguration{cached: &cachedEffectiveConfig{config: empty}}
	tmp.close()
}

func TestPureODBOperationsSkipConfigurationRefresh(t *testing.T) {
	t.Parallel()
	repo, _ := fixture(t, false)
	var work configurationWork
	repo.configuration.work = &work
	defer func() { repo.configuration.work = nil }()

	blobA, err := repo.WriteBlob([]byte("alpha\n"))
	if err != nil {
		t.Fatal(err)
	}
	blobB, err := repo.WriteBlob([]byte("beta\n"))
	if err != nil {
		t.Fatal(err)
	}
	subTree, err := repo.WriteTree([]TreeEntry{{Name: "a.txt", ID: blobA, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	rootTree, err := repo.WriteTree([]TreeEntry{
		{Name: "dir", ID: subTree, Mode: 0040000},
		{Name: "b.txt", ID: blobB, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	first, err := repo.WriteCommit(rootTree, nil, testSignature, testSignature, "first\n")
	if err != nil {
		t.Fatal(err)
	}
	editedTree, err := repo.EditTree(first, []TreeEdit{{Path: "dir/c.txt", ID: blobB, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	second, err := repo.WriteCommit(editedTree, []ID{first}, testSignature, testSignature, "second\n")
	if err != nil {
		t.Fatal(err)
	}
	if got, err := repo.Tree(second); err != nil || len(got) != 2 {
		t.Fatalf("Tree: %+v %v", got, err)
	}
	if got, err := repo.TreeAt(second, "dir"); err != nil || len(got) != 2 {
		t.Fatalf("TreeAt: %+v %v", got, err)
	}
	if _, err := repo.TreeAt(second, "b.txt"); err == nil || !strings.Contains(err.Error(), "expected a directory") {
		t.Fatalf("TreeAt non-directory: %v", err)
	}
	if _, err := repo.TreeAt(second, "../escape"); err == nil {
		t.Fatal("TreeAt accepted unsafe path")
	}
	if got, err := repo.Entry(second, "dir/c.txt"); err != nil || got.ID != blobB {
		t.Fatalf("Entry: %+v %v", got, err)
	}
	if got, err := repo.Blob(blobA); err != nil || !bytes.Equal(got, []byte("alpha\n")) {
		t.Fatalf("Blob: %q %v", got, err)
	}
	if got, err := repo.IsAncestor(first, second); err != nil || !got {
		t.Fatalf("IsAncestor: %v %v", got, err)
	}
	if got, err := repo.MergeBases(first, second); err != nil || !reflect.DeepEqual(got, []ID{first}) {
		t.Fatalf("MergeBases: %+v %v", got, err)
	}
	if got, err := repo.PeelCommit(second); err != nil || got != second {
		t.Fatalf("PeelCommit: %s %v", got, err)
	}
	if got, err := repo.HistoryPathsUnsorted([]ID{second}, "dir", 1); err != nil || len(got) == 0 {
		t.Fatalf("HistoryPathsUnsorted: %+v %v", got, err)
	}
	payload, err := repo.CommitBuffer(editedTree, []ID{first}, testSignature, testSignature, "signed\n")
	if err != nil {
		t.Fatal(err)
	}
	signed, err := repo.WriteSignedCommit(payload, []byte("-----BEGIN TEST-----\nabc\n-----END TEST-----\n"))
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err := repo.ExtractCommitSignature(signed); err != nil {
		t.Fatal(err)
	}
	if work.captures != 0 || work.reads != 0 || work.evaluations != 0 || work.assemblies != 0 || work.paths != 0 {
		t.Fatalf("pure ODB operations triggered configuration work: %+v", work)
	}
}

func TestValidateIndexSingleApply(t *testing.T) {
	t.Parallel()
	repo, _ := fixture(t, false)
	first := commit(t, repo, "first")
	publish(t, repo, "refs/heads/main", first, ID{})

	var baseline configurationWork
	repo.configuration.work = &baseline
	if _, err := repo.Paths(); err != nil {
		t.Fatal(err)
	}
	oneApplyCaptures := baseline.captures
	if oneApplyCaptures == 0 {
		t.Fatal("expected nonzero baseline captures")
	}

	checkSingle := func(name string, op func() error) {
		t.Helper()
		var work configurationWork
		repo.configuration.work = &work
		if err := op(); err != nil {
			t.Fatalf("%s: %v", name, err)
		}
		if work.paths != 0 || work.captures != oneApplyCaptures {
			t.Fatalf("%s: expected 1 apply (%d captures, 0 paths), got %+v", name, oneApplyCaptures, work)
		}
	}

	checkSingle("Status", func() error {
		_, err := repo.Status(false)
		return err
	})
	checkSingle("StatusPaths", func() error {
		_, err := repo.StatusPaths([]string{"content.txt"}, true)
		return err
	})
	widePaths := make([]string, statusPathsLiteralThreshold+10)
	for i := range widePaths {
		widePaths[i] = fmt.Sprintf("missing-%03d.txt", i)
	}
	widePaths[0] = "content.txt"
	checkSingle("StatusPathsWide", func() error {
		_, err := repo.StatusPaths(widePaths, true)
		return err
	})
	checkSingle("StatusPathsAndFlaggedIndex", func() error {
		_, _, err := repo.StatusPathsAndFlaggedIndex([]string{"content.txt"}, true)
		return err
	})
	checkSingle("StatusPathsAndFlaggedIndexEmpty", func() error {
		_, _, err := repo.StatusPathsAndFlaggedIndex(nil, true)
		return err
	})
	checkSingle("StatusAndIndexFlags", func() error {
		_, _, err := repo.StatusAndIndexFlags([]string{"content.txt"}, true)
		return err
	})
	checkSingle("StatusAndIndexAudit", func() error {
		_, _, err := repo.StatusAndIndexAudit(false)
		return err
	})
	checkSingle("IndexEntries", func() error {
		_, err := repo.IndexEntries()
		return err
	})
	checkSingle("ValidateWorktreePaths", func() error {
		return repo.ValidateWorktreePaths([]string{"content.txt"})
	})
	checkSingle("ValidateWorktreeContents", func() error {
		return repo.ValidateWorktreeContents(map[string][]byte{"content.txt": []byte("hello\n")})
	})
	checkSingle("WorktreeBlobIDs", func() error {
		inputs := make([]WorktreeBlobInput, 10)
		for i := range inputs {
			inputs[i] = WorktreeBlobInput{Path: fmt.Sprintf("archive/0/TASK-%d.md", i+1), Data: []byte("hello\n")}
		}
		_, err := repo.WorktreeBlobIDs(inputs)
		return err
	})
	checkSingle("WriteWorktreeBlobs", func() error {
		contents := make(map[string][]byte, 10)
		for i := range 10 {
			contents[fmt.Sprintf("storage/1/artifact-%d.txt", i+1)] = []byte("hello\n")
		}
		_, err := repo.WriteWorktreeBlobs(contents)
		return err
	})
	checkSingle("IndexTree", func() error {
		_, err := repo.IndexTree()
		return err
	})
	isolated := filepath.Join(t.TempDir(), "isolated.index")
	checkSingle("EditIndexFile", func() error {
		return repo.EditIndexFile(isolated, first, nil)
	})
	repo.configuration.work = nil
}

func TestOpenRepositorySharesPreOpenConfigurationCapture(t *testing.T) {
	if testutil.RunWithGlobalGitConfig(t, map[string]string{
		"xdg/git/config": "[tasktool]\n\txdg = loaded\n",
		".gitconfig":     "[safe]\n\tdirectory = *\n[safe]\n\tbareRepository = all\n[tasktool]\n\tglobal = loaded\n",
	}) {
		return
	}
	if err := initialize(); err != nil {
		t.Fatal(err)
	}

	home := os.Getenv("HOME")
	globalConfig := filepath.Join(home, ".gitconfig")
	globalUnconditional := filepath.Join(home, "unconditional.cfg")
	writeCommandInclude(t, globalUnconditional, "[tasktool]\n\tunconditional = yes\n")
	baseGlobal := "[safe]\n\tdirectory = *\n[safe]\n\tbareRepository = all\n[include]\n\tpath = " + globalUnconditional + "\n[tasktool]\n\tglobal = loaded\n"
	writeCommandInclude(t, globalConfig, baseGlobal)

	// Measure a single pre-open capture baseline (system if present + XDG +
	// global + unconditional include).
	var baseline configurationWork
	cfg, _, err := prepareEnvironmentConfigurationWithPreOpen(&baseline)
	if err != nil {
		t.Fatal(err)
	}
	cfg.close()
	if baseline.locations != 1 || baseline.reads < 3 || baseline.captures != baseline.reads {
		t.Fatalf("unexpected single-capture baseline: %+v", baseline)
	}

	// Ordinary repo (owned, via .git).
	repo, root := fixture(t, false)
	tip := commitFiles(t, repo, ID{}, map[string]string{"file.txt": "line\n"})
	publish(t, repo, "refs/heads/main", tip, ID{})
	publish(t, repo, "refs/heads/wtbranch", tip, ID{})
	wtDir := filepath.Join(t.TempDir(), "wt")
	if err := repo.AddWorktree("wt", wtDir, "refs/heads/wtbranch"); err != nil {
		t.Fatal(err)
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	repo.Close()

	_, bareRoot := fixture(t, true)

	t.Run("ordinary", func(t *testing.T) {
		var work configurationWork
		opened, _, err := openRepositoryWithPreOpenWork(root, false, &work)
		if err != nil {
			t.Fatal(err)
		}
		defer opened.Close()
		if opened.configuration.work != nil {
			t.Fatal("pre-open work tracker leaked onto opened repository")
		}
		if work.locations != 1 || work.reads != baseline.reads || work.captures != baseline.captures {
			t.Fatalf("ordinary open repeated pre-open capture: got %+v, want locations=1 reads=%d captures=%d", work, baseline.reads, baseline.captures)
		}
		if got, err := opened.Config("tasktool.unconditional"); err != nil || got != "yes" {
			t.Fatalf("tasktool.unconditional = %q, %v", got, err)
		}
	})

	t.Run("bare", func(t *testing.T) {
		var work configurationWork
		opened, _, err := openRepositoryWithPreOpenWork(bareRoot, false, &work)
		if err != nil {
			t.Fatal(err)
		}
		defer opened.Close()
		if work.locations != 1 || work.reads != baseline.reads || work.captures != baseline.captures {
			t.Fatalf("bare open repeated pre-open capture: got %+v, want locations=1 reads=%d captures=%d", work, baseline.reads, baseline.captures)
		}
	})

	t.Run("unowned-allowed", func(t *testing.T) {
		withUnownedPaths(t, root)

		var work configurationWork
		opened, _, err := openRepositoryWithPreOpenWork(root, false, &work)
		if err != nil {
			t.Fatal(err)
		}
		defer opened.Close()
		if work.locations != 1 || work.reads != baseline.reads || work.captures != baseline.captures {
			t.Fatalf("unowned open repeated pre-open capture: got %+v, want locations=1 reads=%d captures=%d", work, baseline.reads, baseline.captures)
		}
	})

	t.Run("linked-unowned-commondir", func(t *testing.T) {
		withUnownedPaths(t, paths.CommonDir)

		var work configurationWork
		opened, _, err := openRepositoryWithPreOpenWork(wtDir, false, &work)
		if err != nil {
			t.Fatal(err)
		}
		defer opened.Close()
		if work.locations != 1 || work.reads != baseline.reads || work.captures != baseline.captures {
			t.Fatalf("linked worktree unowned commondir open repeated pre-open capture: got %+v, want locations=1 reads=%d captures=%d", work, baseline.reads, baseline.captures)
		}
	})

	t.Run("global-conditional-include", func(t *testing.T) {
		branchInc := filepath.Join(home, "branch.cfg")
		writeCommandInclude(t, branchInc, "[tasktool]\n\tbranchinc = active\n")
		writeCommandInclude(t, globalConfig, baseGlobal+"[includeIf \"onbranch:main\"]\n\tpath = "+branchInc+"\n")
		defer writeCommandInclude(t, globalConfig, baseGlobal)

		var work configurationWork
		opened, _, err := openRepositoryWithPreOpenWork(root, false, &work)
		if err != nil {
			t.Fatal(err)
		}
		defer opened.Close()
		// branch.cfg is loaded once during validateConditionalOwnership and
		// reused by validateRepositoryFormatAndConfig without re-reading.
		if work.locations != 1 || work.reads != baseline.reads+1 || work.captures != baseline.captures+1 {
			t.Fatalf("conditional include open repeated pre-open capture: got %+v, want locations=1 reads=%d captures=%d", work, baseline.reads+1, baseline.captures+1)
		}
		if got, err := opened.Config("tasktool.branchinc"); err != nil || got != "active" {
			t.Fatalf("tasktool.branchinc = %q, %v", got, err)
		}
	})

	t.Run("local-include-worktree-and-post-open-freshness", func(t *testing.T) {
		localInc := filepath.Join(paths.CommonDir, "local-inc.cfg")
		writeCommandInclude(t, localInc, "[tasktool]\n\tlocalinc = yes\n")
		wtConfig := filepath.Join(paths.GitDir, "config.worktree")
		writeCommandInclude(t, wtConfig, "[tasktool]\n\twt = initial\n")
		configPath := filepath.Join(paths.CommonDir, "config")
		originalConfig, err := os.ReadFile(configPath)
		if err != nil {
			t.Fatal(err)
		}
		defer func() {
			_ = os.Remove(wtConfig)
			_ = os.Remove(localInc)
			testutil.WriteFile(t, configPath, originalConfig)
		}()
		testutil.WriteFile(t, configPath, append(append([]byte{}, originalConfig...), []byte("\n[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = true\n[include]\n\tpath = "+localInc+"\n")...))

		var work configurationWork
		opened, _, err := openRepositoryWithPreOpenWork(root, false, &work)
		if err != nil {
			t.Fatal(err)
		}
		defer opened.Close()
		if work.locations != 1 || work.reads != baseline.reads+2 || work.captures != baseline.captures+2 {
			t.Fatalf("local include + worktree open repeated pre-open capture: got %+v, want locations=1 reads=%d captures=%d", work, baseline.reads+2, baseline.captures+2)
		}
		if got, err := opened.Config("tasktool.localinc"); err != nil || got != "yes" {
			t.Fatalf("tasktool.localinc = %q, %v", got, err)
		}
		if got, err := opened.Config("tasktool.wt"); err != nil || got != "initial" {
			t.Fatalf("tasktool.wt = %q, %v", got, err)
		}

		// Confirm configuration.apply(repo) built fresh witnesses rather than
		// retaining preOpen: modifying global config or replacing config.worktree
		// with a symlink is immediately observed on the live handle.
		writeCommandInclude(t, globalConfig, strings.Replace(baseGlobal, "global = loaded", "global = updated", 1))
		defer writeCommandInclude(t, globalConfig, baseGlobal)
		if got, err := opened.Config("tasktool.global"); err != nil || got != "updated" {
			t.Fatalf("post-open global update missed: %q, %v", got, err)
		}

		target := filepath.Join(t.TempDir(), "wt-symlink-target")
		writeCommandInclude(t, target, "[tasktool]\n\twt = initial\n")
		if err := os.Remove(wtConfig); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(target, wtConfig); err != nil {
			t.Fatal(err)
		}
		if _, err := opened.Config("tasktool.wt"); err == nil || err.Error() != "cannot read ordinary Git configuration" {
			t.Fatalf("post-open symlinked config.worktree was not rejected: %v", err)
		}
	})

	t.Run("global-include-cannot-bypass-worktree-config-nofollow", func(t *testing.T) {
		defer writeCommandInclude(t, globalConfig, baseGlobal)
		for _, enabled := range []bool{true, false} {
			name := "disabled"
			if enabled {
				name = "enabled"
			}
			t.Run(name, func(t *testing.T) {
				r, rRoot := fixture(t, false)
				rPaths, err := r.Paths()
				if err != nil {
					t.Fatal(err)
				}
				r.Close()

				configPath := filepath.Join(rPaths.CommonDir, "config")
				base, err := os.ReadFile(configPath)
				if err != nil {
					t.Fatal(err)
				}
				extra := "\n[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = false\n"
				if enabled {
					extra = "\n[core]\n\trepositoryformatversion = 1\n[extensions]\n\tworktreeConfig = true\n"
				}
				testutil.WriteFile(t, configPath, append(append([]byte{}, base...), []byte(extra)...))

				target := filepath.Join(t.TempDir(), "secret-wt-target")
				testutil.WriteFile(t, target, []byte("[tasktool]\n\tfromglobal = yes\n"))
				worktreePath := filepath.Join(rPaths.GitDir, "config.worktree")
				if err := os.Symlink(target, worktreePath); err != nil {
					t.Fatal(err)
				}

				// Pre-include the symlinked config.worktree from global config so
				// it enters the shared pre-open configurationFileCapture via a
				// regular (symlink-following) include before worktree validation.
				writeCommandInclude(t, globalConfig, baseGlobal+"[include]\n\tpath = "+worktreePath+"\n")
				opened, err := Open(rRoot)
				if opened != nil {
					opened.Close()
				}
				if err == nil || err.Error() != "cannot read ordinary Git configuration" || strings.Contains(err.Error(), "secret") {
					t.Fatalf("enabled=%v: symlinked config.worktree pre-included by global config got %v, want redacted ordinary config read error", enabled, err)
				}
			})
		}
	})
}

func TestOpenRepositoryEvaluatesGitDirSymlinksOncePreOpen(t *testing.T) {
	repo, root := fixture(t, false)
	tip := commitFiles(t, repo, ID{}, map[string]string{"file.txt": "line\n"})
	publish(t, repo, "refs/heads/main", tip, ID{})
	publish(t, repo, "refs/heads/wtbranch", tip, ID{})
	wtDir := filepath.Join(t.TempDir(), "wt")
	if err := repo.AddWorktree("wt", wtDir, "refs/heads/wtbranch"); err != nil {
		t.Fatal(err)
	}
	wtRepo, wtSummary, err := OpenCheckout(wtDir)
	if err != nil {
		t.Fatal(err)
	}
	wtRepo.Close()
	repoPaths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	repo.Close()

	_, bareRoot := fixture(t, true)

	symlinkParent := t.TempDir()
	symlinkRoot := filepath.Join(symlinkParent, "repo-link")
	if err := os.Symlink(root, symlinkRoot); err != nil {
		t.Fatal(err)
	}

	mustResolve := func(path string) string {
		t.Helper()
		resolved, err := filepath.EvalSymlinks(path)
		if err != nil {
			t.Fatal(err)
		}
		return filepath.Clean(resolved)
	}
	resolvedRoot := mustResolve(root)
	resolvedGitDir := mustResolve(repoPaths.GitDir)
	resolvedCommonDir := mustResolve(repoPaths.CommonDir)
	resolvedWtDir := mustResolve(wtDir)
	resolvedWtGitDir := mustResolve(wtSummary.Paths.GitDir)
	resolvedBareRoot := mustResolve(bareRoot)

	measure := func(t *testing.T, fn func() error) (preOpen, postOpen map[string]int) {
		t.Helper()
		preOpen = make(map[string]int)
		postOpen = make(map[string]int)
		afterPreOpen := false

		origEval := evalRepositorySymlinks
		origHook := beforeOpenRepositoryHook
		t.Cleanup(func() {
			evalRepositorySymlinks = origEval
			beforeOpenRepositoryHook = origHook
		})
		evalRepositorySymlinks = func(path string) (string, error) {
			resolved, err := origEval(path)
			if err == nil {
				cleaned := filepath.Clean(resolved)
				if afterPreOpen {
					postOpen[cleaned]++
				} else {
					preOpen[cleaned]++
				}
			}
			return resolved, err
		}
		beforeOpenRepositoryHook = func(path, gitdir string) error {
			afterPreOpen = true
			if origHook != nil {
				return origHook(path, gitdir)
			}
			return nil
		}
		if err := fn(); err != nil {
			t.Fatal(err)
		}
		if !afterPreOpen {
			t.Fatal("beforeOpenRepositoryHook did not run")
		}
		return preOpen, postOpen
	}

	for _, tc := range []struct {
		name         string
		target       string
		wantGitDir   string
		wantWorkDir  string
		wantCommon   string
		checkInspect bool
	}{
		{"ordinary", root, resolvedGitDir, resolvedRoot, "", true},
		{"symlinked-root", symlinkRoot, resolvedGitDir, resolvedRoot, "", true},
		{"bare", bareRoot, resolvedBareRoot, "", "", true},
		{"linked-worktree", wtDir, resolvedWtGitDir, resolvedWtDir, resolvedCommonDir, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			checkCounts := func(op string, preOpen, postOpen map[string]int) {
				t.Helper()
				if got := preOpen[tc.wantGitDir]; got != 1 {
					t.Fatalf("%s pre-open EvalSymlinks on gitdir (%s) = %d, want 1 (all=%v)", op, tc.wantGitDir, got, preOpen)
				}
				if got := postOpen[tc.wantGitDir]; got != 1 {
					t.Fatalf("%s post-open TOCTOU EvalSymlinks on gitdir (%s) = %d, want 1 (all=%v)", op, tc.wantGitDir, got, postOpen)
				}
				if tc.wantWorkDir != "" {
					if got := preOpen[tc.wantWorkDir]; got != 1 {
						t.Fatalf("%s pre-open EvalSymlinks on workdir (%s) = %d, want 1 (all=%v)", op, tc.wantWorkDir, got, preOpen)
					}
				}
				if tc.wantCommon != "" {
					if got := preOpen[tc.wantCommon]; got != 1 {
						t.Fatalf("%s pre-open EvalSymlinks on commondir (%s) = %d, want 1 (all=%v)", op, tc.wantCommon, got, preOpen)
					}
					if got := postOpen[tc.wantCommon]; got != 1 {
						t.Fatalf("%s post-open TOCTOU EvalSymlinks on commondir (%s) = %d, want 1 (all=%v)", op, tc.wantCommon, got, postOpen)
					}
				}
			}

			pre, post := measure(t, func() error {
				opened, err := Open(tc.target)
				if err != nil {
					return err
				}
				opened.Close()
				return nil
			})
			checkCounts("Open", pre, post)

			pre, post = measure(t, func() error {
				opened, _, err := OpenCheckout(tc.target)
				if err != nil {
					return err
				}
				opened.Close()
				return nil
			})
			checkCounts("OpenCheckout", pre, post)

			if tc.checkInspect {
				pre, post = measure(t, func() error {
					_, err := InspectCheckout(tc.target)
					return err
				})
				checkCounts("InspectCheckout", pre, post)
			}
		})
	}

	t.Run("inspect-checkouts-batch", func(t *testing.T) {
		baseRepo, err := Open(root)
		if err != nil {
			t.Fatal(err)
		}
		defer baseRepo.Close()

		total := make(map[string]int)
		origEval := evalRepositorySymlinks
		t.Cleanup(func() { evalRepositorySymlinks = origEval })
		evalRepositorySymlinks = func(path string) (string, error) {
			resolved, err := origEval(path)
			if err == nil {
				total[filepath.Clean(resolved)]++
			}
			return resolved, err
		}
		summaries, err := baseRepo.InspectCheckouts([]string{root, wtDir})
		if err != nil {
			t.Fatal(err)
		}
		if len(summaries) != 2 {
			t.Fatalf("len(summaries) = %d, want 2", len(summaries))
		}
		// root gitdir: 1 pre-open + 1 post-open (plus 1 pre-open and 1 post-open commondir check when inspecting wtDir) = 4.
		if got := total[resolvedGitDir]; got != 4 {
			t.Fatalf("InspectCheckouts total EvalSymlinks on root gitdir/commondir = %d, want 4 (all=%v)", got, total)
		}
		// wtDir gitdir: 1 pre-open + 1 post-open = 2.
		if got := total[resolvedWtGitDir]; got != 2 {
			t.Fatalf("InspectCheckouts total EvalSymlinks on wt gitdir = %d, want 2 (all=%v)", got, total)
		}
		if got := total[resolvedRoot]; got != 1 {
			t.Fatalf("InspectCheckouts total EvalSymlinks on root workdir = %d, want 1 (all=%v)", got, total)
		}
		if got := total[resolvedWtDir]; got != 1 {
			t.Fatalf("InspectCheckouts total EvalSymlinks on wt workdir = %d, want 1 (all=%v)", got, total)
		}
	})

	t.Run("raw-symlink-gitdir-preflight-preserved", func(t *testing.T) {
		base := mustResolve(t.TempDir())
		workdir := filepath.Join(base, "work")
		if err := os.MkdirAll(workdir, 0700); err != nil {
			t.Fatal(err)
		}
		realGitDir := filepath.Join(base, "real-gitdir")
		realRepo, err := Init(realGitDir, "", true)
		if err != nil {
			t.Fatal(err)
		}
		realRepo.Close()

		dotGit := filepath.Join(workdir, ".git")
		if err := os.Symlink(realGitDir, dotGit); err != nil {
			t.Fatal(err)
		}

		badInclude := filepath.Join(base, "bad.cfg")
		writeCommandInclude(t, badInclude, "[unterminated\n")
		configPath := filepath.Join(realGitDir, "config")
		originalConfig, err := os.ReadFile(configPath)
		if err != nil {
			t.Fatal(err)
		}
		// Match ONLY the raw symlink path (workdir/.git), not realGitDir.
		rawGitDir := filepath.ToSlash(dotGit) + "/"
		updated := append(append([]byte{}, originalConfig...), []byte("\n[includeIf \"gitdir:"+rawGitDir+"\"]\n\tpath = "+badInclude+"\n")...)
		testutil.WriteFile(t, configPath, updated)

		opened, err := Open(workdir)
		if opened != nil {
			opened.Close()
		}
		if err == nil {
			t.Fatal("Open(workdir) ignored includeIf matching raw symlinked .git gitdir")
		}
	})
}
