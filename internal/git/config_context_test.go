package git

import (
	"fmt"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func TestConfigurationWildmatch(t *testing.T) {
	t.Parallel()
	cases := []struct {
		pattern, subject string
		fold, want       bool
	}{
		{"a/*/c", "a/b/c", false, true},
		{"a/*/c", "a/b/d/c", false, false},
		{"a/*/c", "a//c", false, true},
		{"a/**/c", "a/c", false, true},
		{"a/**/c", "a/x/y/c/extra", false, false},
		{"a/***/c", "a/b/d/c", false, true},
		{"a/**b/c", "a/x/y/b/c", false, false},
		{"a/\\* ", "a/* ", false, true},
		{`a/\*/c`, "a/*/c", false, true},
		{`a/**\/c`, "a/c", false, true},
		{`a/**\/c`, "a/b/c", false, true},
		{`a/\?/c`, "a/?/c", false, true},
		{`a/\[x\]/c`, "a/[x]/c", false, true},
		{`a/[\]]/c`, "a/]/c", false, true},
		{`a/[]x]/c`, "a/]/c", false, true},
		{`a/[[:digit:]]/c`, "a/2/c", false, true},
		{`a/[[:unknown:]]/c`, "a/2/c", false, false},
		{`a/[x/c`, "a/x/c", false, false},
		{`a/[]/c`, "a/]/c", false, false},
		{"a/c\\", "a/c", false, false},
		{"[[:upper:]]", "a", true, true},
		{"[[:upper:]]", "A", true, true},
		{"[![:upper:]]", "a", true, false},
		{"[![:upper:]]", "9", true, true},
		{"[D]", "d", true, false},
		{"[D]", "D", true, false},
		{"[D]", "D", false, true},
		{"[!D]", "d", true, true},
		{"[!D]", "D", true, true},
		{"[!D]", "/", true, false},
		{`[\D]`, "d", true, false},
		{"[Ad]", "a", true, false},
		{"[Ad]", "D", true, true},
		{"[D-]", "d", true, false},
		{"[D-]", "-", true, true},
		{"[-D]", "D", true, false},
		{"[-D]", "-", true, true},
		{"[D-A]", "d", true, false},
		{"[D-A]", "D", true, false},
		{"[d-a]", "D", true, true},
		{"[a-C]", "A", true, true},
		{"[a-C]", "b", true, false},
		{"[D-D]", "d", true, true},
		{"[A-c]", "d", true, true},
		{"[A-c]", "_", true, true},
		{"[Z-a]", "z", true, true},
		{"[Z-a]", "A", true, true},
		{"[Z-a]", "_", true, true},
		{"[Z-a]", "b", true, false},
		{"[B-a]", "A", true, true},
		{"[Z-y]", "z", true, true},
		{"[A-_]", "m", true, true},
		{"[A-_]", "`", true, false},
		{"[D-a]", "c", true, false},
		{"[D-a]", "D", true, true},
		{"[^x]", "/", false, false},
		{"?", "é", false, false},
		{"??", "é", false, true},
		{"!x", "!x", false, true},
		{"#x", "#x", false, true},
		{"x ", "x", false, false},
		{"a", "x/a", false, false},
		{"A/**", "a/b/c", true, true},
		{"**/repo/**", "/a/b/repo/c/d", false, true},
		{"**/REPO/**", "/a/b/repo/c/d", true, true},
		{"**/REPO/**", "/a/b/repo/c/d", false, false},
		{"a?c", "abc", false, true},
		{"a?c", "a/c", false, false},
		{"prefix\\*", "prefix*", false, true},
		{"trailing\\", "trailing\\", false, false},
		{"[unclosed", "a", false, false},
		{"[a-z]", "m", false, true},
		{"raw/\xff/*", "raw/\xff/file", false, true},
		{"raw/\xff/*", "raw/\xfe/file", false, false},
	}
	// Run twice so both cache miss and cache hit paths are exercised.
	for range 2 {
		for _, tc := range cases {
			got, err := configurationWildmatch(tc.pattern, tc.subject, tc.fold)
			if err != nil || got != tc.want {
				t.Errorf("wildmatch(%q, %q, %v) = %v, %v; want %v", tc.pattern, tc.subject, tc.fold, got, err, tc.want)
			}
		}
	}
	if matched, err := hasconfigMatches("https://host/**", nil); err != nil || matched {
		t.Fatalf("hasconfigMatches empty urls: %v %v", matched, err)
	}
	if matched, err := hasconfigMatches("https://host/**", []string{"https://other/repo", "https://host/repo"}); err != nil || !matched {
		t.Fatalf("hasconfigMatches multi urls: %v %v", matched, err)
	}
	// Oversized patterns are not cached but still match accurately.
	huge := strings.Repeat("a", configurationWildmatchCacheMaxPattern+10)
	if got, err := configurationWildmatch(huge, huge, false); err != nil || !got {
		t.Fatalf("oversized pattern: %v %v", got, err)
	}
	// Concurrent matching and cache bound eviction remain race-free.
	var workers sync.WaitGroup
	for g := range 8 {
		workers.Add(1)
		go func(id int) {
			defer workers.Done()
			for i := range configurationWildmatchCacheEntries/4 + 16 {
				pattern := fmt.Sprintf("**/group-%d/item-%d/**", id, i)
				subject := fmt.Sprintf("/root/group-%d/item-%d/file", id, i)
				if got, err := configurationWildmatch(pattern, subject, i%2 == 0); err != nil || !got {
					t.Errorf("concurrent wildmatch %q: %v %v", pattern, got, err)
					return
				}
			}
		}(g)
	}
	workers.Wait()
	configurationWildmatchCache.mu.RLock()
	size := len(configurationWildmatchCache.entries)
	configurationWildmatchCache.mu.RUnlock()
	if size > configurationWildmatchCacheEntries {
		t.Fatalf("wildmatch cache exceeded bound: %d > %d", size, configurationWildmatchCacheEntries)
	}
}

func TestConfigurationContextMatches(t *testing.T) {
	t.Parallel()
	context := configurationContext{gitdir: "/repo/.git/worktrees/child", branch: "refs/heads/topic/child"}
	for _, test := range []struct {
		condition, origin string
		want              bool
	}{
		{"gitdir:./worktrees/child", "/repo/.git/config", true},
		{"gitdir/i:/REPO/.GIT/WORKTREES/CHILD", "", true},
		{"gitdir/i:/repo/.git/worktrees/[C]hild", "", false},
		{"gitdir/i:/repo/.git/worktrees/[C-C]hild", "", true},
		{"gitdir/i:/repo/.git/worktrees/[C-A]hild", "", false},
		{"gitdir/i:/repo/.git/worktrees/[c-A]hild", "", true},
		{"gitdir/i:/repo/.git/worktrees/[A-c]hild", "", true},
		{"gitdir/i:/repo/.git/worktrees/[!C]hild", "", true},
		{"gitdir:worktrees/", "", true},
		{"gitdir:/repo/.git/worktrees/[", "", false},
		{"onbranch:topic/", "", true},
		{"onbranch:topic/*", "", true},
		{"onbranch:topic/[", "", false},
		{"onbranch:topic/child\\", "", false},
	} {
		got, err := context.matches(test.condition, test.origin)
		if err != nil || got != test.want {
			t.Errorf("%q: %v %v; want %v", test.condition, got, err, test.want)
		}
	}
}

func TestProspectiveConfigurationNormalGlobalContext(t *testing.T) {
	if testutil.RunWithGlobalGitConfig(t, map[string]string{
		".gitconfig": "[tasktool]\nsource = global\n[includeIf \"onbranch:tasks\"]\npath = future\n",
		"future":     "[core]\nautocrlf = true\n[tasktool]\nfuture = global-conditional\n",
	}) {
		return
	}
	repo, _ := fixture(t, false)
	if err := repo.SetLocalConfig("core.autocrlf", "false"); err != nil {
		t.Fatal(err)
	}
	if err := repo.WithProspectiveWorktree("child", "refs/heads/tasks", func(view *Repository) error {
		for key, want := range map[string]string{"tasktool.source": "global", "tasktool.future": "global-conditional", "core.autocrlf": "false"} {
			got, err := view.Config(key)
			if err != nil || got != want {
				t.Fatalf("%s: %q %v; want %q", key, got, err, want)
			}
		}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
}

func TestProspectiveConfigurationFromLinkedWorktree(t *testing.T) {
	t.Parallel()
	repo, _ := fixture(t, false)
	tip := commitFiles(t, repo, ID{}, map[string]string{"file.txt": "line\n"})
	publish(t, repo, "refs/heads/parent", tip, ID{})
	parentPath := filepath.Join(t.TempDir(), "parent")
	if err := repo.AddWorktree("parent", parentPath, "refs/heads/parent"); err != nil {
		t.Fatal(err)
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	if err := repo.SetLocalConfig("extensions.worktreeConfig", "true"); err != nil {
		t.Fatal(err)
	}
	writeCommandInclude(t, filepath.Join(paths.CommonDir, "worktrees", "parent", "config.worktree"), "[tasktool]\nparentOnly = must-not-inherit\n")
	future := filepath.Join(t.TempDir(), "future")
	writeCommandInclude(t, future, "[tasktool]\nfuture = child\n")
	if err := repo.SetLocalConfig("includeIf.gitdir:"+filepath.Join(paths.CommonDir, "worktrees", "child")+".path", future); err != nil {
		t.Fatal(err)
	}
	linked, err := Open(parentPath)
	if err != nil {
		t.Fatal(err)
	}
	defer linked.Close()
	if err := linked.WithProspectiveWorktree("child", "refs/heads/tasks", func(view *Repository) error {
		if got, err := view.Config("tasktool.future"); err != nil || got != "child" {
			t.Fatalf("common-dir future context: %q %v", got, err)
		}
		if got, err := view.Config("tasktool.parentonly"); !HasCode(err, NotFound) {
			t.Fatalf("inherited parent's worktree config: %q %v", got, err)
		}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
}
