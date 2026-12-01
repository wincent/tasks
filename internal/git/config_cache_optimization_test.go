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
	if got, err := repo.HistoryPaths([]ID{second}, "dir", 1); err != nil || len(got) == 0 {
		t.Fatalf("HistoryPaths: %+v %v", got, err)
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
	checkSingle("FlaggedIndexEntries", func() error {
		_, err := repo.FlaggedIndexEntries()
		return err
	})
	checkSingle("AuditIndex", func() error {
		_, err := repo.AuditIndex()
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
