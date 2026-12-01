package git

import (
	"bytes"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"sync"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func parseCacheLoad(t *testing.T, cache *configurationParseCache, path string) []hasconfigRecord {
	t.Helper()
	records, err := newConfigurationFileCapture(cache).borrowRecords(path)
	if err != nil {
		t.Fatal(err)
	}
	return records
}

func parseCacheCount(cache *configurationParseCache) uint64 {
	cache.mu.Lock()
	defer cache.mu.Unlock()
	return cache.parses
}

func cloneConfigurationRecords(records []hasconfigRecord) []hasconfigRecord {
	result := append([]hasconfigRecord(nil), records...)
	for i := range result {
		if result[i].value != nil {
			value := *result[i].value
			result[i].value = &value
		}
	}
	return result
}

type parseCacheHarness struct {
	root   *configurationParseCache
	shared bool
}

func (h parseCacheHarness) next() *configurationParseCache {
	if h.shared {
		return &configurationParseCache{
			shared:     h.root,
			maxEntries: h.root.maxEntries,
			maxBytes:   h.root.maxBytes,
		}
	}
	return h.root
}

func forEachParseCacheMode(t *testing.T, parallel bool, fn func(t *testing.T, h parseCacheHarness)) {
	for _, shared := range []bool{false, true} {
		name := "handle-local"
		if shared {
			name = "shared-pool"
		}
		t.Run(name, func(t *testing.T) {
			if parallel {
				t.Parallel()
			}
			var root configurationParseCache
			fn(t, parseCacheHarness{root: &root, shared: shared})
		})
	}
}

func TestConfigurationParseCacheReuseIdentityAndErrors(t *testing.T) {
	if err := initialize(); err != nil {
		t.Fatal(err)
	}
	forEachParseCacheMode(t, false, func(t *testing.T, h parseCacheHarness) {
		dir := t.TempDir()
		path := filepath.Join(dir, "config")

		missing := newConfigurationFileCapture(h.next())
		if got, err := missing.borrowRecords(path); err != nil || len(got) != 0 {
			t.Fatalf("missing: %#v %v", got, err)
		}
		writeCommandInclude(t, path, "[tasktool]\nvalue = first\nimplicit\nempty =\nvalue = again\n")
		if got, err := missing.borrowRecords(path); err != nil || len(got) != 0 {
			t.Fatalf("operation capture changed: %#v %v", got, err)
		}

		before := parseCacheLoad(t, h.next(), path)
		if len(before) != 4 || before[1].value != nil || before[2].value == nil || *before[2].value != "" || before[0].origin != path || before[3].name != before[0].name || before[3].value == nil || *before[3].value != "again" {
			t.Fatalf("lost duplicate/nil/empty/origin records: %#v", before)
		}
		if parseCacheCount(h.root) != 1 {
			t.Fatalf("initial parse count = %d, want 1", parseCacheCount(h.root))
		}

		// Caller mutation of evaluated output must not contaminate cached records.
		capture := newConfigurationFileCapture(h.next())
		borrowed, err := capture.borrowRecords(path)
		if err != nil {
			t.Fatal(err)
		}
		owned, err := (&hasconfigEvaluation{}).evaluate([]hasconfigSource{{records: borrowed, load: capture.borrowRecords}})
		if err != nil {
			t.Fatal(err)
		}
		*owned[0].value, owned[0].origin, owned[0].level, owned[0].depth = "corrupted", "wrong", 999, 10

		t.Run("hit-without-parser-input", func(t *testing.T) {
			t.Setenv("TMPDIR", filepath.Join(dir, "nonexistent"))
			cache := h.next()
			got := parseCacheLoad(t, cache, path)
			if !reflect.DeepEqual(got, before) || *got[0].value != "first" || got[0].origin != path || got[0].level == 999 || got[0].depth != 0 {
				t.Fatalf("cached records changed or corrupted: %#v", got)
			}
			if parseCacheCount(h.root) != 1 || h.shared && parseCacheCount(cache) != 0 {
				t.Fatalf("cache hit attempted parsing: root=%d handle=%d", parseCacheCount(h.root), parseCacheCount(cache))
			}
		})

		// Same-size, same-mtime edit must be reparsed.
		info, err := os.Stat(path)
		if err != nil {
			t.Fatal(err)
		}
		writeCommandInclude(t, path, "[tasktool]\nvalue = other\nimplicit\nempty =\nvalue = again\n")
		if err := os.Chtimes(path, info.ModTime(), info.ModTime()); err != nil {
			t.Fatal(err)
		}
		parses := parseCacheCount(h.root)
		cache := h.next()
		if got := parseCacheLoad(t, cache, path); *got[0].value != "other" || parseCacheCount(h.root) != parses+1 || h.shared && parseCacheCount(cache) != 1 {
			t.Fatal("same-size, same-mtime edit was not reparsed")
		}

		// Same-bytes, same-mtime inode replacement changes file identity.
		replacement := filepath.Join(dir, "replacement")
		writeCommandInclude(t, replacement, "[tasktool]\nvalue = other\nimplicit\nempty =\nvalue = again\n")
		if err := os.Chtimes(replacement, info.ModTime(), info.ModTime()); err != nil {
			t.Fatal(err)
		}
		if err := os.Rename(replacement, path); err != nil {
			t.Fatal(err)
		}
		parses = parseCacheCount(h.root)
		cache = h.next()
		parseCacheLoad(t, cache, path)
		if parseCacheCount(h.root) != parses+1 || h.shared && parseCacheCount(cache) != 1 {
			t.Fatal("same-byte replacement reused old file identity")
		}

		// Distinct lexical symlink origins do not share records, and retargeting revalidates identity.
		alias := filepath.Join(dir, "alias")
		if err := os.Symlink(path, alias); err != nil {
			t.Fatal(err)
		}
		parses = parseCacheCount(h.root)
		cache = h.next()
		firstAlias := parseCacheLoad(t, cache, alias)
		if firstAlias[0].origin != alias || parseCacheCount(h.root) != parses+1 || h.shared && parseCacheCount(cache) != 1 {
			t.Fatal("distinct lexical origins shared parser records")
		}
		writeCommandInclude(t, replacement, "[tasktool]\nvalue = other\nimplicit\nempty =\nvalue = again\n")
		if err := os.Remove(alias); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(replacement, alias); err != nil {
			t.Fatal(err)
		}
		parses = parseCacheCount(h.root)
		cache = h.next()
		secondAlias := parseCacheLoad(t, cache, alias)
		if !reflect.DeepEqual(firstAlias, secondAlias) || secondAlias[0].origin != alias || parseCacheCount(h.root) != parses+1 || h.shared && parseCacheCount(cache) != 1 {
			t.Fatal("retargeted symlink reused previous identity")
		}

		// Deleted file becomes empty; directory and unreadable files fail cleanly.
		if err := os.Remove(path); err != nil {
			t.Fatal(err)
		}
		if got := parseCacheLoad(t, h.next(), path); len(got) != 0 {
			t.Fatal("deleted file remained effective")
		}
		if err := os.Mkdir(path, 0700); err != nil {
			t.Fatal(err)
		}
		if _, err := newConfigurationFileCapture(h.next()).borrowRecords(path); err == nil || err.Error() != "cannot read ordinary Git configuration" {
			t.Fatalf("read failure accepted or wrong error: %v", err)
		}
		if err := os.Remove(path); err != nil {
			t.Fatal(err)
		}

		writeCommandInclude(t, path, "[tasktool]\nvalue = restored\n")
		parseCacheLoad(t, h.next(), path)
		if os.Geteuid() != 0 {
			if err := os.Chmod(path, 0); err != nil {
				t.Fatal(err)
			}
			if _, err := newConfigurationFileCapture(h.next()).borrowRecords(path); err == nil {
				t.Fatal("unreadable file reused cached records")
			}
			if err := os.Chmod(path, 0600); err != nil {
				t.Fatal(err)
			}
			if got := parseCacheLoad(t, h.next(), path); *got[0].value != "restored" {
				t.Fatal("readable-again file not freshly captured")
			}
		}

		// Hits need no parser input, but input-creation failures on misses must
		// invalidate previous success and never be cached.
		t.Run("unavailable-temporary-parser-input", func(t *testing.T) {
			t.Setenv("TMPDIR", filepath.Join(dir, "nonexistent"))
			parses := parseCacheCount(h.root)
			if got := parseCacheLoad(t, h.next(), path); *got[0].value != "restored" || parseCacheCount(h.root) != parses {
				t.Fatal("cache hit attempted parsing")
			}
			writeCommandInclude(t, path, "[tasktool]\nvalue = third\n")
			for range 2 {
				parses = parseCacheCount(h.root)
				cache := h.next()
				if _, err := newConfigurationFileCapture(cache).borrowRecords(path); err == nil || parseCacheCount(h.root) != parses+1 || h.shared && parseCacheCount(cache) != 1 {
					t.Fatal("parser input failure reused old success or was cached")
				}
			}
		})

		// Parse errors must not reuse old success, must not be cached, and must be redacted.
		writeCommandInclude(t, path, "[secret-malformed")
		for range 2 {
			parses = parseCacheCount(h.root)
			cache := h.next()
			if _, err := newConfigurationFileCapture(cache).borrowRecords(path); err == nil || strings.Contains(err.Error(), "secret") || parseCacheCount(h.root) != parses+1 || h.shared && parseCacheCount(cache) != 1 {
				t.Fatalf("parse error cached, bypassed, or unredacted: %v", err)
			}
		}

		// Valid content recovers cleanly after failures.
		writeCommandInclude(t, path, "[tasktool]\nvalue = recovered\n")
		parses = parseCacheCount(h.root)
		if got := parseCacheLoad(t, h.next(), path); *got[0].value != "recovered" || parseCacheCount(h.root) != parses+1 {
			t.Fatal("failed parse poisoned later recovery")
		}

		// Identity resolution errors are reported cleanly.
		if err := os.Remove(alias); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(alias, alias); err != nil {
			t.Fatal(err)
		}
		if _, err := newConfigurationFileCapture(h.next()).borrowRecords(alias); err == nil || err.Error() != "cannot resolve ordinary Git configuration" {
			t.Fatalf("identity resolution error bypassed: %v", err)
		}

		// Ordinary parse cache stays independent from frozen command captures.
		command := &environmentConfiguration{}
		defer command.close()
		if _, err := command.loadRecords(path); err != nil {
			t.Fatal(err)
		}
		writeCommandInclude(t, path, "[tasktool]\nvalue = fourth\n")
		if got := parseCacheLoad(t, h.next(), path); *got[0].value != "fourth" {
			t.Fatal("ordinary cache inherited frozen command capture")
		}
		if got, err := command.loadRecords(path); err != nil || *got[0].value != "recovered" {
			t.Fatalf("ordinary refresh mutated independent command capture: %#v %v", got, err)
		}
	})
}

func TestConfigurationParseCacheReevaluatesGraph(t *testing.T) {
	t.Parallel()
	if err := initialize(); err != nil {
		t.Fatal(err)
	}
	forEachParseCacheMode(t, true, func(t *testing.T, h parseCacheHarness) {
		dir := t.TempDir()
		root, remote, leaf := filepath.Join(dir, "config"), filepath.Join(dir, "remote"), filepath.Join(dir, "leaf")
		writeCommandInclude(t, root, "[includeIf \"onbranch:tasks\"]\npath = remote\n[includeIf \"hasconfig:remote.*.url:https://host/**\"]\npath = leaf\n")
		writeCommandInclude(t, remote, "[remote \"origin\"]\nurl = https://host/repo\n")
		writeCommandInclude(t, leaf, "[tasktool]\nvalue = leaf\n")
		evaluate := func(branch string, want bool) {
			t.Helper()
			capture := newConfigurationFileCapture(h.next())
			records, err := capture.borrowRecords(root)
			if err != nil {
				t.Fatal(err)
			}
			context := configurationContext{gitdir: dir, branch: branch}
			got, err := (&hasconfigEvaluation{matches: context.matches}).evaluate([]hasconfigSource{{records: records, load: capture.borrowRecords}})
			if err != nil {
				t.Fatal(err)
			}
			found := false
			for _, record := range got {
				if record.name == "tasktool.value" {
					found = true
					if record.origin != leaf || record.depth != 1 {
						t.Fatal("lost evaluated origin/depth")
					}
				}
			}
			if found != want {
				t.Fatalf("branch %q: leaf=%v, want %v", branch, found, want)
			}
		}
		evaluate("refs/heads/tasks", true)
		evaluate("", false)
		evaluate("refs/heads/tasks", true)
		if parseCacheCount(h.root) != 3 {
			t.Fatal("branch change reparsed unchanged files")
		}
		writeCommandInclude(t, remote, "[remote \"origin\"]\nurl = https://else/repo\n")
		evaluate("refs/heads/tasks", false)
		if parseCacheCount(h.root) != 4 {
			t.Fatal("URL edit did not reparse only the changed source")
		}
		// False hasconfig closures must still be validated after warm hits.
		writeCommandInclude(t, leaf, "[remote \"forbidden\"]\nurl = https://secret/repo\n")
		for attempt := range 2 {
			cache := h.next()
			capture := newConfigurationFileCapture(cache)
			records, err := capture.borrowRecords(root)
			if err != nil {
				t.Fatal(err)
			}
			_, err = (&hasconfigEvaluation{}).evaluate([]hasconfigSource{{records: records, load: capture.borrowRecords}})
			if err == nil || err.Error() != "remote URLs cannot be configured directly or indirectly inside hasconfig includes" {
				t.Fatalf("attempt %d: cached graph skipped false-closure validation: %v", attempt, err)
			}
			if parseCacheCount(h.root) != 5 || attempt == 1 && h.shared && parseCacheCount(cache) != 0 {
				t.Fatalf("attempt %d: unexpected parse count root=%d handle=%d", attempt, parseCacheCount(h.root), parseCacheCount(cache))
			}
		}
	})
}

func TestConfigurationParseCacheBoundsAndLifetime(t *testing.T) {
	t.Parallel()
	if err := initialize(); err != nil {
		t.Fatal(err)
	}
	var defaultCache configurationParseCache
	if configurationParseCacheEntries != 128 || configurationParseCacheBytes != 8<<20 ||
		defaultCache.entryLimit() != configurationParseCacheEntries || defaultCache.byteLimit() != configurationParseCacheBytes {
		t.Fatalf("unexpected default parse cache bounds: entries=%d/%d bytes=%d/%d",
			defaultCache.entryLimit(), configurationParseCacheEntries,
			defaultCache.byteLimit(), configurationParseCacheBytes)
	}
	forEachParseCacheMode(t, true, func(t *testing.T, h parseCacheHarness) {
		const (
			testEntries = 4
			testBytes   = 16 << 10
		)
		h.root.maxEntries = testEntries
		h.root.maxBytes = testBytes
		checkBounds := func() {
			t.Helper()
			h.root.mu.Lock()
			defer h.root.mu.Unlock()
			size := 0
			for _, file := range h.root.entries {
				size += file.size
			}
			if len(h.root.entries) > testEntries || size != h.root.bytes || size > testBytes {
				t.Fatal("cache exceeded entry/byte accounting bounds")
			}
		}
		dir := t.TempDir()
		first := filepath.Join(dir, "first")
		writeCommandInclude(t, first, "[tasktool]\nvalue = original\n")
		h1 := h.next()
		capture := newConfigurationFileCapture(h1)
		borrowed, err := capture.borrowRecords(first)
		if err != nil {
			t.Fatal(err)
		}
		h2 := h.next()
		parseCacheLoad(t, h2, first)

		for i := range testEntries {
			name := filepath.Join(dir, fmt.Sprint(i))
			writeCommandInclude(t, name, "[tasktool]\nvalue = bounded\n")
			parseCacheLoad(t, h.next(), name)
			checkBounds()
			if i < testEntries-1 {
				if _, ok := h.root.entries[first]; !ok {
					t.Fatalf("initial file evicted early at entry %d/%d", i+2, testEntries)
				}
			}
		}
		if _, ok := h.root.entries[first]; ok {
			t.Fatal("entry limit did not evict initial file")
		}
		if h.shared {
			count := parseCacheCount(h2)
			parseCacheLoad(t, h2, first)
			if parseCacheCount(h2) != count {
				t.Fatal("pool eviction invalidated handle-local retention")
			}
		}
		count := parseCacheCount(h.root)
		parseCacheLoad(t, h.next(), first)
		if parseCacheCount(h.root) != count+1 {
			t.Fatal("evicted file did not use parser")
		}
		parseCacheLoad(t, h.next(), first)
		if parseCacheCount(h.root) != count+1 {
			t.Fatal("reinserted file did not reuse parse")
		}

		h1.clear()
		h2.clear()
		h.root.clear()
		if len(h.root.entries) != 0 || h.root.bytes != 0 {
			t.Fatal("clear did not release Go cache")
		}
		if *borrowed[0].value != "original" || borrowed[0].origin != first {
			t.Fatal("eviction/close invalidated borrowed records")
		}

		for i := range testEntries - 1 {
			name := filepath.Join(dir, fmt.Sprintf("bytes-%d", i))
			writeCommandInclude(t, name, "#"+strings.Repeat("x", testBytes/3)+"\n[tasktool]\nvalue = bytes\n")
			parseCacheLoad(t, h.next(), name)
			checkBounds()
		}
		if _, ok := h.root.entries[filepath.Join(dir, "bytes-0")]; ok {
			t.Fatal("byte limit did not evict earlier files")
		}
		if _, ok := h.root.entries[filepath.Join(dir, fmt.Sprintf("bytes-%d", testEntries-2))]; !ok {
			t.Fatal("latest byte-bounded file was not retained")
		}

		// A file within maxRepositoryConfigBytes whose retained cache entry size
		// (raw bytes + record/metadata overhead) exceeds the cache byte budget
		// is parsed normally without being retained in the cache.
		large := filepath.Join(dir, "large")
		writeCommandInclude(t, large, "#"+strings.Repeat("x", testBytes-128)+"\n[tasktool]\nvalue = large\n")
		count = parseCacheCount(h.root)
		for i := range 2 {
			cache := h.next()
			if got := parseCacheLoad(t, cache, large); *got[0].value != "large" {
				t.Fatal("oversized uncached file changed semantics")
			}
			if h.shared && (len(cache.entries) != 0 || parseCacheCount(cache) != 1) {
				t.Fatal("oversized input retained locally or did not reparse")
			}
			if parseCacheCount(h.root) != count+uint64(i+1) {
				t.Fatal("oversized input was reused")
			}
			checkBounds()
		}
		if _, ok := h.root.entries[large]; ok {
			t.Fatal("oversized input was retained")
		}

		// Files exceeding maxRepositoryConfigBytes are rejected before parsing.
		tooLarge := filepath.Join(dir, "too-large")
		f, err := os.Create(tooLarge)
		if err != nil {
			t.Fatal(err)
		}
		if err := f.Truncate(maxRepositoryConfigBytes + 1); err != nil {
			f.Close()
			t.Fatal(err)
		}
		if err := f.Close(); err != nil {
			t.Fatal(err)
		}
		if _, err := newConfigurationFileCapture(h.next()).borrowRecords(tooLarge); err == nil || err.Error() != "cannot read ordinary Git configuration" {
			t.Fatalf("oversized config file accepted or wrong error: %v", err)
		}

		// A caller-owned capture buffer must not become a mutable exact-byte witness.
		data, err := os.ReadFile(first)
		if err != nil {
			t.Fatal(err)
		}
		info, err := os.Stat(first)
		if err != nil {
			t.Fatal(err)
		}
		identity, err := configurationIncludeIdentity(first)
		if err != nil {
			t.Fatal(err)
		}
		h.root.clear()
		if _, _, err := h.root.borrowFile(first, identity, configurationFileContents{data: data, info: info}); err != nil {
			t.Fatal(err)
		}
		copy(data, bytes.Repeat([]byte{'x'}, len(data)))
		count = parseCacheCount(h.root)
		cache := h.next()
		if got := parseCacheLoad(t, cache, first); *got[0].value != "original" || parseCacheCount(h.root) != count || h.shared && parseCacheCount(cache) != 0 {
			t.Fatal("caller modified retained byte witness")
		}
	})
}

func TestConfigurationParseCacheConcurrent(t *testing.T) {
	t.Parallel()
	if err := initialize(); err != nil {
		t.Fatal(err)
	}
	forEachParseCacheMode(t, true, func(t *testing.T, h parseCacheHarness) {
		path := filepath.Join(t.TempDir(), "config")
		writeCommandInclude(t, path, "[tasktool]\nvalue = original\n")
		var workers sync.WaitGroup
		for range 16 {
			workers.Add(1)
			go func() {
				defer workers.Done()
				runtime.LockOSThread()
				defer runtime.UnlockOSThread()
				cache := h.next()
				if h.shared {
					defer cache.clear()
				}
				for range 4 {
					capture := newConfigurationFileCapture(cache)
					borrowed, err := capture.borrowRecords(path)
					if err != nil {
						t.Error("concurrent capture failed", err)
						return
					}
					records, err := (&hasconfigEvaluation{}).evaluate([]hasconfigSource{{records: borrowed, load: capture.borrowRecords, level: 2}})
					if err != nil || len(records) != 1 || records[0].value == nil || *records[0].value != "original" {
						t.Error("concurrent capture changed records", err)
						return
					}
					*records[0].value = "private"
					records[0].level, records[0].depth = 999, 99
				}
			}()
		}
		workers.Wait()
		if parseCacheCount(h.root) != 1 {
			t.Fatal("concurrent captures did not coalesce into one parse")
		}
		if fresh := parseCacheLoad(t, h.next(), path); len(fresh) != 1 || *fresh[0].value != "original" || fresh[0].depth != 0 {
			t.Fatalf("concurrent mutations corrupted cached records: %#v", fresh)
		}
	})
}

func TestConfigurationParseCacheOperationFreshness(t *testing.T) {
	repo, root := fixture(t, false)
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	command := filepath.Join(t.TempDir(), "command")
	writeCommandInclude(t, command, "[tasktool]\ncommand = frozen\n")
	injectConfiguration(t, [2]string{"include.path", command})
	t.Setenv("GIT_CONFIG_PARAMETERS", "")
	opened, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	defer opened.Close()
	check := func(key, want string) {
		t.Helper()
		if got, err := opened.Config(key); err != nil || got != want {
			t.Fatalf("%s = %q, want %q: %v", key, got, want, err)
		}
	}
	check("tasktool.command", "frozen")
	cache := &opened.configuration.parsedFiles
	count := parseCacheCount(cache)
	for range 3 {
		check("tasktool.command", "frozen")
	}
	if parseCacheCount(cache) != count {
		t.Fatal("unchanged repository operations reparsed ordinary sources")
	}
	writeCommandInclude(t, command, "[malformed")
	check("tasktool.command", "frozen")
	if err := opened.SetLocalConfig("tasktool.local", "fresh"); err != nil {
		t.Fatal(err)
	}
	check("tasktool.local", "fresh")
	if parseCacheCount(cache) != count+1 {
		t.Fatal("local write did not reparse exactly the changed local config")
	}
	worktree := filepath.Join(paths.GitDir, "config.worktree")
	writeCommandInclude(t, worktree, "[tasktool]\nworktree = first\n")
	if err := opened.SetLocalConfig("extensions.worktreeConfig", "true"); err != nil {
		t.Fatal(err)
	}
	check("tasktool.worktree", "first")
	count = parseCacheCount(cache)
	check("tasktool.worktree", "first")
	if parseCacheCount(cache) != count {
		t.Fatal("unchanged worktree config reparsed")
	}
	writeCommandInclude(t, worktree, "[tasktool]\nworktree = later\n")
	check("tasktool.worktree", "later")
	if parseCacheCount(cache) != count+1 {
		t.Fatal("worktree edit not reparsed")
	}
	if err := opened.WithProspectiveWorktree("child", "refs/heads/tasks", func(view *Repository) error {
		if _, err := view.Config("tasktool.worktree"); !HasCode(err, NotFound) {
			t.Fatalf("prospective context inherited cached current worktree: %v", err)
		}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	if err := opened.SetLocalConfig("extensions.worktreeConfig", "false"); err != nil {
		t.Fatal(err)
	}
	writeCommandInclude(t, worktree, "[malformed")
	if _, err := opened.Config("tasktool.worktree"); !HasCode(err, NotFound) {
		t.Fatalf("disabled worktree config was still read: %v", err)
	}
}

func TestConfigurationSharedParseHandlesAndContexts(t *testing.T) {
	repo, root := fixture(t, false)
	include := filepath.Join(t.TempDir(), "ordinary")
	writeCommandInclude(t, include, "[tasktool]\nvalue = ordinary\n[includeIf \"onbranch:tasks\"]\npath = future\n")
	writeCommandInclude(t, filepath.Join(filepath.Dir(include), "future"), "[tasktool]\nfuture = prospective\n")
	if err := repo.SetLocalConfig("include.path", include); err != nil {
		t.Fatal(err)
	}
	// Warm both current and prospective file parses before opening new handles.
	if _, err := repo.Config("tasktool.value"); err != nil {
		t.Fatal(err)
	}
	future := func(r *Repository) {
		t.Helper()
		if err := r.WithProspectiveWorktree("child", "refs/heads/tasks", func(view *Repository) error {
			if got, err := view.Config("tasktool.future"); err != nil || got != "prospective" {
				t.Fatalf("prospective: %q %v", got, err)
			}
			return nil
		}); err != nil {
			t.Fatal(err)
		}
	}
	future(repo)
	command := filepath.Join(t.TempDir(), "command")
	writeCommandInclude(t, command, "[tasktool]\ncommand = first\n")
	parseCacheLoad(t, &configurationParseCache{shared: &sharedConfigurationParses}, command)
	injectConfiguration(t, [2]string{"include.path", command}, [2]string{"tasktool.value", "first-command"})
	t.Setenv("GIT_CONFIG_PARAMETERS", "")
	first, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	defer first.Close()
	writeCommandInclude(t, command, "[tasktool]\ncommand = second\n")
	injectConfiguration(t, [2]string{"include.path", command}, [2]string{"tasktool.value", "second-command"})
	second, err := Open(root)
	if err != nil {
		t.Fatal(err)
	}
	defer second.Close()
	for i, r := range []*Repository{first, second} {
		want := []string{"first", "second"}[i]
		for key, expected := range map[string]string{"tasktool.value": want + "-command", "tasktool.command": want} {
			if got, err := r.Config(key); err != nil || got != expected {
				t.Fatalf("handle %d %s: %q %v", i, key, got, err)
			}
		}
		if _, err := r.Config("tasktool.future"); !HasCode(err, NotFound) {
			t.Fatal("current context inherited prospective condition", err)
		}
		future(r)
		if n := parseCacheCount(&r.configuration.parsedFiles); n != 0 {
			t.Fatalf("new handle reparsed warmed ordinary files: %d", n)
		}
	}
	first.Close()
	if got, err := second.Config("tasktool.command"); err != nil || got != "second" {
		t.Fatal("closing first handle invalidated second", got, err)
	}
}

func TestConfigurationSharedParseOwnershipRechecked(t *testing.T) {
	if testutil.RunWithGlobalGitConfig(t, map[string]string{
		".gitconfig": "[tasktool]\nvalue = global\n",
	}) {
		return
	}
	_, root := fixture(t, false)
	global := filepath.Join(os.Getenv("HOME"), ".gitconfig")
	leaf := filepath.Join(os.Getenv("HOME"), "policy")
	writeCommandInclude(t, leaf, "[safe]\ndirectory =\n")
	for _, condition := range []string{"hasconfig:remote.*.url:never", "onbranch:main"} {
		text := "[includeIf \"" + condition + "\"]\npath = policy\n"
		if condition == "onbranch:main" {
			writeCommandInclude(t, filepath.Join(os.Getenv("HOME"), "nested"), "[includeIf \"hasconfig:remote.*.url:never\"]\npath = policy\n")
			text = "[includeIf \"onbranch:main\"]\npath = nested\n"
		}
		writeCommandInclude(t, global, text)
		// Warm pure parses without performing admission or condition evaluation.
		for _, path := range []string{global, leaf} {
			parseCacheLoad(t, &configurationParseCache{shared: &sharedConfigurationParses}, path)
		}
		for range 2 {
			opened, err := Open(root)
			if opened != nil {
				opened.Close()
			}
			if err == nil || err.Error() != conditionalOwnershipPolicyError().Error() {
				t.Fatal("warm parses bypassed conditional global policy rejection", err)
			}
		}
	}
	writeCommandInclude(t, global, "[tasktool]\nvalue = global\n")
	injectConfiguration(t, [2]string{"include.path", leaf})
	if opened, err := Open(root); err == nil {
		opened.Close()
		t.Fatal("ordinary parse reused as command ownership admission")
	} else if err.Error() != commandOwnershipPolicyError().Error() {
		t.Fatal("wrong command policy error", err)
	}
}

func TestConfigurationNativeParserPreservesCapturedRecords(t *testing.T) {
	t.Parallel()
	if err := initialize(); err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	path, leaf := filepath.Join(dir, "config"), filepath.Join(dir, "leaf")
	writeCommandInclude(t, leaf, "[malformed")
	input := "[tasktool]\nimplicit\nempty =\nvalue = first\nvalue = second\n[include]\npath = leaf\n[includeIf \"onbranch:tasks\"]\npath = leaf\n[tasktool-frozen-include]\npath = literal\n"
	writeCommandInclude(t, path, input)
	records, err := configurationParseFileRecords(path, []byte(input))
	if err != nil {
		t.Fatal(err)
	}
	wantNames := []string{"tasktool.implicit", "tasktool.empty", "tasktool.value", "tasktool.value", "include.path", "includeif.onbranch:tasks.path", "tasktool-frozen-include.path"}
	wantValues := []string{"", "", "first", "second", "leaf", "leaf", "literal"}
	if len(records) != len(wantNames) {
		t.Fatalf("records: %#v", records)
	}
	for i, record := range records {
		if record.name != wantNames[i] || record.origin != path || record.backend != "file" || record.depth != 0 || record.level == 0 || record.level != records[0].level {
			t.Fatalf("record %d metadata: %#v", i, record)
		}
		if i == 0 {
			if record.value != nil {
				t.Fatal("implicit value became non-nil")
			}
		} else if record.value == nil || *record.value != wantValues[i] {
			t.Fatalf("record %d value: %#v", i, record)
		}
	}
	for _, input := range [][]byte{nil, {}} {
		if got, err := configurationParseFileRecords(path, input); err != nil || len(got) != 0 {
			t.Fatalf("empty input: %#v %v", got, err)
		}
	}
	if _, err := configurationParseFileRecords("secret-origin", []byte("[secret-section\nsecret-value")); err == nil || strings.Contains(err.Error(), "secret") {
		t.Fatalf("parser failure missing or unredacted: %v", err)
	}
	var cache configurationParseCache
	if got := parseCacheLoad(t, &cache, path); !reflect.DeepEqual(got, records) {
		t.Fatal("ordinary file parse differs from captured input parse")
	}
	// Cached parsing must not hide genuine source read failures.
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(path, 0700); err != nil {
		t.Fatal(err)
	}
	if _, err := newConfigurationFileCapture(&cache).borrowRecords(path); err == nil {
		t.Fatal("ordinary read failure reused previous success")
	}
	command := &environmentConfiguration{}
	defer command.close()
	if _, err := command.loadRecords(path); err == nil {
		t.Fatal("command read failure accepted")
	}
}

func TestConfigurationBorrowedTraversalOwnership(t *testing.T) {
	t.Parallel()
	if err := initialize(); err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	root, leaf := filepath.Join(dir, "config"), filepath.Join(dir, "leaf")
	writeCommandInclude(t, root, "[include]\npath = leaf\n[includeIf \"hasconfig:remote.*.url:https://host/**\"]\npath = leaf\n[remote \"origin\"]\nurl = https://host/repo\n")
	writeCommandInclude(t, leaf, "[tasktool]\nvalue = original\nimplicit\nempty =\n")
	var cache configurationParseCache
	capture := newConfigurationFileCapture(&cache)
	roots, err := capture.borrowRecords(root)
	if err != nil {
		t.Fatal(err)
	}
	leaves, err := capture.borrowRecords(leaf)
	if err != nil {
		t.Fatal(err)
	}
	beforeRoots, beforeLeaves := cloneConfigurationRecords(roots), cloneConfigurationRecords(leaves)
	sources := []hasconfigSource{
		{records: roots, load: capture.borrowRecords, level: 2},
		{records: roots, load: capture.borrowRecords, level: 5},
	}
	evaluate := func() []hasconfigRecord {
		t.Helper()
		got, err := (&hasconfigEvaluation{}).evaluate(sources)
		if err != nil {
			t.Fatal(err)
		}
		return got
	}
	got := evaluate()
	if len(got) != 18 {
		t.Fatalf("lost flattened records: %#v", got)
	}
	for i, record := range got {
		level := 2
		if i >= 9 {
			level = 5
		}
		position := i % 9
		included := position >= 1 && position <= 3 || position >= 5 && position <= 7
		depth := uint(0)
		if included {
			depth = 1
		}
		if record.level != level || record.depth != depth {
			t.Fatalf("record %d inheritance: %#v", i, record)
		}
	}
	want := cloneConfigurationRecords(got)
	*got[1].value = "private"
	got[1].level, got[1].depth = 999, 99
	if *got[5].value != "original" || *got[10].value != "original" {
		t.Fatal("duplicate include results share mutable values")
	}
	if !reflect.DeepEqual(evaluate(), want) || !reflect.DeepEqual(roots, beforeRoots) || !reflect.DeepEqual(leaves, beforeLeaves) {
		t.Fatal("evaluation or returned records mutated borrowed inputs")
	}
	// Captures keep immutable references valid across cache eviction.
	cache.clear()
	if !reflect.DeepEqual(evaluate(), want) {
		t.Fatal("eviction changed an existing capture")
	}
}
