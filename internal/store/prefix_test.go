package store

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
)

func TestParseConfigValid(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name string
		data string
		want Config
	}{
		{
			name: "prefix only defaults to main",
			data: "prefix: DEMO\n",
			want: Config{Prefix: "DEMO", DefaultTargetBranch: "main"},
		},
		{
			name: "prefix and default_target_branch",
			data: "prefix: APP2\ndefault_target_branch: master\n",
			want: Config{Prefix: "APP2", DefaultTargetBranch: "master"},
		},
		{
			name: "reversed key order with slash branch",
			data: "default_target_branch: release/v1\nprefix: REL\n",
			want: Config{Prefix: "REL", DefaultTargetBranch: "release/v1"},
		},
		{
			name: "quoted keys values comments blank lines and CRLF",
			data: "\r\n# Repository configuration\r\n'prefix': 'RUN' # ticket prefix\r\n\"default_target_branch\": \"trunk\" # primary branch\r\n",
			want: Config{Prefix: "RUN", DefaultTargetBranch: "trunk"},
		},
		{
			name: "single quote escape and inline hash without space",
			data: "prefix: \"DEMO\"\ndefault_target_branch: 'feat''s/branch'\n",
			want: Config{Prefix: "DEMO", DefaultTargetBranch: "feat's/branch"},
		},
		{
			name: "plain inline comment with tab",
			data: "prefix: DEMO\t# tab comment\ndefault_target_branch: main\t# explicit default\n",
			want: Config{Prefix: "DEMO", DefaultTargetBranch: "main"},
		},
		{
			name: "tabs and CRLF in blank lines full-line comments and inline comments",
			data: " \t \r\n\t# comment\twith\ttabs\r\nprefix:\tDEMO\t# inline\tcomment\r\ndefault_target_branch:\t\"main\"\t# quoted\tinline\r\n\t\r\n",
			want: Config{Prefix: "DEMO", DefaultTargetBranch: "main"},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got, err := parseConfig([]byte(tc.data))
			if err != nil {
				t.Fatalf("parseConfig(%q): %v", tc.data, err)
			}
			if got != tc.want {
				t.Fatalf("parseConfig(%q) = %+v, want %+v", tc.data, got, tc.want)
			}
		})
	}
}

func TestParseConfigInvalid(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name string
		data string
		want string
	}{
		{"empty", "", "missing prefix"},
		{"comments only", "# nothing here\n\n", "missing prefix"},
		{"missing prefix with target", "default_target_branch: master\n", "missing prefix"},
		{"duplicate prefix", "prefix: A\nprefix: B\n", "duplicate key"},
		{"duplicate target", "prefix: A\ndefault_target_branch: main\ndefault_target_branch: master\n", "duplicate key"},
		{"unknown key", "prefix: A\nother: value\n", "unknown key"},
		{"lowercase prefix", "prefix: demo\n", "invalid prefix"},
		{"prefix with dash", "prefix: DEMO-\n", "invalid prefix"},
		{"prefix starting with digit", "prefix: 1DEMO\n", "invalid prefix"},
		{"empty target branch", "prefix: A\ndefault_target_branch: \"\"\n", "invalid default_target_branch"},
		{"refs prefix target", "prefix: A\ndefault_target_branch: refs/heads/master\n", "invalid default_target_branch"},
		{"tasks branch target", "prefix: A\ndefault_target_branch: tasks\n", "invalid default_target_branch"},
		{"TASKS case-insensitive target", "prefix: A\ndefault_target_branch: TASKS\n", "invalid default_target_branch"},
		{"reserved task namespace", "prefix: A\ndefault_target_branch: task/demo-1\n", "invalid default_target_branch"},
		{"reserved Task namespace uppercase", "prefix: A\ndefault_target_branch: Task/custom\n", "invalid default_target_branch"},
		{"HEAD target", "prefix: A\ndefault_target_branch: HEAD\n", "invalid default_target_branch"},
		{"caret target", "prefix: A\ndefault_target_branch: master^\n", "invalid default_target_branch"},
		{"leading dash target", "prefix: A\ndefault_target_branch: -master\n", "invalid default_target_branch"},
		{"space in target", "prefix: A\ndefault_target_branch: two words\n", "invalid default_target_branch"},
		{"list syntax", "prefix: [A, B]\n", "unsupported YAML value syntax"},
		{"indented key", "  prefix: A\n", "unexpected indentation"},
		{"missing space after colon", "prefix:A\n", "expected whitespace"},
		{"trailing text after quoted scalar", "prefix: \"A\" extra\n", "unexpected trailing characters"},
		{"hash without space after quoted scalar", "prefix: \"A\"#comment\n", "unexpected trailing characters"},
		{"unterminated single quote", "prefix: 'A\n", "unterminated single-quoted scalar"},
		{"unterminated double quote", "prefix: \"A\n", "unterminated double-quoted scalar"},
		{"invalid utf8", "prefix: A\n# \xff\n", "UTF-8"},
		{"blank line C0 NUL", "\x00\nprefix: DEMO\n", "at line 1: unsupported control character 0x00"},
		{"blank line C0 ESC", "  \x1b \nprefix: DEMO\n", "at line 1: unsupported control character 0x1b"},
		{"blank line double CR", "\r\r\nprefix: DEMO\n", "at line 1: unsupported control character 0x0d"},
		{"blank line C1 NEL", "\u0085\nprefix: DEMO\n", "at line 1: unsupported control character 0x85"},
		{"blank line C1 CSI", " \u009b31m\nprefix: DEMO\n", "at line 1: unsupported control character 0x9b"},
		{"full-line comment C0 NUL", "# comment\x00\nprefix: DEMO\n", "at line 1: unsupported control character 0x00"},
		{"full-line comment C0 ESC", "prefix: DEMO\n# \x1b[31mred\n", "at line 2: unsupported control character 0x1b"},
		{"full-line comment DEL", "# comment\x7f\nprefix: DEMO\n", "at line 1: unsupported control character 0x7f"},
		{"full-line comment C1 OSC", "# \u009d0;title\u009c\nprefix: DEMO\n", "at line 1: unsupported control character 0x9d"},
		{"inline comment plain value C0 ESC", "prefix: DEMO # \x1b[31m\n", "at line 1: unsupported control character 0x1b"},
		{"inline comment plain value C1 CSI", "prefix: DEMO # \u009b31m\n", "at line 1: unsupported control character 0x9b"},
		{"inline comment quoted value C0 NUL", "prefix: \"DEMO\" # \x00\n", "at line 1: unsupported control character 0x00"},
		{"inline comment quoted value C1 OSC", "prefix: 'DEMO' # \u009d0;title\u009c\n", "at line 1: unsupported control character 0x9d"},
		{"bare CR embedded in line", "prefix: DEMO\rdefault_target_branch: main\n", "at line 1: unsupported control character 0x0d"},
		{"double CR after value", "prefix: DEMO\r\r\n", "at line 1: unsupported control character 0x0d"},
		{"CR before trailing space", "prefix: DEMO\r \n", "at line 1: unsupported control character 0x0d"},
		{"default_target_branch raw C1 CSI", "prefix: DEMO\ndefault_target_branch: main\u009b31m\n", "at line 2: unsupported control character 0x9b"},
		{"default_target_branch raw C1 OSC", "prefix: DEMO\ndefault_target_branch: main\u009d0;title\u009c\n", "at line 2: unsupported control character 0x9d"},
		{"default_target_branch escaped NUL", "prefix: DEMO\ndefault_target_branch: \"main\\0\"\n", "at line 2: unsupported control character 0x00"},
		{"default_target_branch escaped BEL", "prefix: DEMO\ndefault_target_branch: \"main\\a\"\n", "at line 2: unsupported control character 0x07"},
		{"default_target_branch escaped BS", "prefix: DEMO\ndefault_target_branch: \"main\\b\"\n", "at line 2: unsupported control character 0x08"},
		{"default_target_branch escaped TAB", "prefix: DEMO\ndefault_target_branch: \"main\\t\"\n", "at line 2: unsupported control character 0x09"},
		{"default_target_branch raw TAB in double quotes", "prefix: DEMO\ndefault_target_branch: \"main\t\"\n", "at line 2: unsupported control character 0x09"},
		{"default_target_branch raw TAB in single quotes", "prefix: DEMO\ndefault_target_branch: 'main\t'\n", "at line 2: unsupported control character 0x09"},
		{"default_target_branch escaped VT", "prefix: DEMO\ndefault_target_branch: \"main\\v\"\n", "at line 2: unsupported control character 0x0b"},
		{"default_target_branch escaped FF", "prefix: DEMO\ndefault_target_branch: \"main\\f\"\n", "at line 2: unsupported control character 0x0c"},
		{"default_target_branch escaped ESC", "prefix: DEMO\ndefault_target_branch: \"main\\e[31m\"\n", "at line 2: unsupported control character 0x1b"},
		{"default_target_branch escaped hex ESC", "prefix: DEMO\ndefault_target_branch: \"main\\x1b[31m\"\n", "at line 2: unsupported control character 0x1b"},
		{"default_target_branch escaped hex DEL", "prefix: DEMO\ndefault_target_branch: \"main\\x7f\"\n", "at line 2: unsupported control character 0x7f"},
		{"default_target_branch escaped hex C1 CSI", "prefix: DEMO\ndefault_target_branch: \"main\\x9b31m\"\n", "at line 2: unsupported control character 0x9b"},
		{"default_target_branch escaped u009b", "prefix: DEMO\ndefault_target_branch: \"main\\u009b31m\"\n", "at line 2: unsupported control character 0x9b"},
		{"default_target_branch escaped u009d", "prefix: DEMO\ndefault_target_branch: \"main\\u009d0;title\\u009c\"\n", "at line 2: unsupported control character 0x9d"},
		{"default_target_branch escaped U0000009b", "prefix: DEMO\ndefault_target_branch: \"main\\U0000009b31m\"\n", "at line 2: unsupported control character 0x9b"},
		{"prefix escaped BEL", "prefix: \"DEMO\\a\"\n", "at line 1: unsupported control character 0x07"},
		{"prefix escaped ESC", "prefix: \"DEMO\\e\"\n", "at line 1: unsupported control character 0x1b"},
		{"prefix escaped DEL", "prefix: \"DEMO\\x7f\"\n", "at line 1: unsupported control character 0x7f"},
		{"prefix escaped u009b", "prefix: \"DEMO\\u009b\"\n", "at line 1: unsupported control character 0x9b"},
		{"key escaped BEL", "\"prefix\\a\": DEMO\n", "at line 1: unsupported control character 0x07"},
		{"key escaped ESC", "\"prefix\\e\": DEMO\n", "at line 1: unsupported control character 0x1b"},
		{"key escaped hex ESC", "\"prefix\\x1b\": DEMO\n", "at line 1: unsupported control character 0x1b"},
		{"key escaped DEL", "\"prefix\\x7f\": DEMO\n", "at line 1: unsupported control character 0x7f"},
		{"key escaped u009b", "\"prefix\\u009b\": DEMO\n", "at line 1: unsupported control character 0x9b"},
		{"key escaped u009d", "\"prefix\\u009d\": DEMO\n", "at line 1: unsupported control character 0x9d"},
		{"key raw TAB in single quotes", "'prefix\t': DEMO\n", "at line 1: unsupported control character 0x09"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			_, err := parseConfig([]byte(tc.data))
			if err == nil || !strings.Contains(err.Error(), tc.want) || !strings.Contains(err.Error(), Branch) {
				t.Fatalf("parseConfig(%q) error = %v; want substring %q and %q", tc.data, err, tc.want, Branch)
			}
		})
	}
}

func TestLoadConfigValidation(t *testing.T) {
	t.Parallel()
	repo, err := git.Init(filepath.Join(t.TempDir(), "repo"), "", false)
	if err != nil {
		t.Fatal(err)
	}
	defer repo.Close()

	// Missing refs/heads/tasks returns ErrMissingLocalHistory.
	if _, err := LoadConfig(repo); !errors.Is(err, ErrMissingLocalHistory) {
		t.Fatalf("missing tasks branch: got %v, want ErrMissingLocalHistory", err)
	}

	// Empty refs/heads/tasks (no .tasks.yml).
	emptyTree, err := repo.WriteTree(nil)
	if err != nil {
		t.Fatal(err)
	}
	emptyCommit, err := repo.WriteCommit(emptyTree, nil, signature, signature, "empty tasks\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, Branch, emptyCommit, git.ID{})
	if _, err := LoadConfig(repo); err == nil || !strings.Contains(err.Error(), ".tasks.yml is missing from refs/heads/tasks") {
		t.Fatalf("missing .tasks.yml: %v", err)
	}

	// Non-regular .tasks.yml (symlink).
	targetBlob, err := repo.WriteBlob([]byte("other.yml"))
	if err != nil {
		t.Fatal(err)
	}
	symlinkTree, err := repo.WriteTree([]git.TreeEntry{{Name: ".tasks.yml", ID: targetBlob, Mode: 0120000}})
	if err != nil {
		t.Fatal(err)
	}
	symlinkCommit, err := repo.WriteCommit(symlinkTree, []git.ID{emptyCommit}, signature, signature, "symlink config\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, Branch, symlinkCommit, emptyCommit)
	if _, err := LoadConfig(repo); err == nil || !strings.Contains(err.Error(), ".tasks.yml on refs/heads/tasks must be a regular file") {
		t.Fatalf("symlink .tasks.yml: %v", err)
	}

	// Valid .tasks.yml.
	cfgBlob, err := repo.WriteBlob([]byte("prefix: DEMO\ndefault_target_branch: master\n"))
	if err != nil {
		t.Fatal(err)
	}
	cfgTree, err := repo.WriteTree([]git.TreeEntry{{Name: ".tasks.yml", ID: cfgBlob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	cfgCommit, err := repo.WriteCommit(cfgTree, []git.ID{symlinkCommit}, signature, signature, "valid config\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, Branch, cfgCommit, symlinkCommit)
	cfg, err := LoadConfig(repo)
	if err != nil {
		t.Fatalf("valid .tasks.yml: %v", err)
	}
	if cfg != (Config{Prefix: "DEMO", DefaultTargetBranch: "master"}) {
		t.Fatalf("LoadConfig() = %+v", cfg)
	}
}

func TestTopicPreservesMain(t *testing.T) {
	t.Parallel()
	got, err := Topic("# DEMO-1: Title\n\nStatus: open\nTopic: main\n\n## Description\n\nBody\n")
	if err != nil || got != "main" {
		t.Fatalf("Topic(Topic: main) = %q, %v; want %q", got, err, "main")
	}
	got, err = Topic("# DEMO-1: Title\n\nStatus: open\n\n## Description\n\nBody\n")
	if err != nil || got != "" {
		t.Fatalf("Topic(omitted) = %q, %v; want empty", got, err)
	}
}

func TestOrphanHistoryCheckUsesDefaultTargetBranch(t *testing.T) {
	t.Parallel()
	repo, err := git.Init(filepath.Join(t.TempDir(), "repo"), "", false)
	if err != nil {
		t.Fatal(err)
	}
	defer repo.Close()

	// Create refs/heads/master (no refs/heads/main).
	emptyTree, err := repo.WriteTree(nil)
	if err != nil {
		t.Fatal(err)
	}
	master, err := repo.WriteCommit(emptyTree, nil, signature, signature, "master\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, "refs/heads/master", master, git.ID{})

	// Make refs/heads/tasks descend from master with default_target_branch: master.
	cfgBlob, err := repo.WriteBlob([]byte("prefix: DEMO\ndefault_target_branch: master\n"))
	if err != nil {
		t.Fatal(err)
	}
	cfgTree, err := repo.WriteTree([]git.TreeEntry{{Name: ".tasks.yml", ID: cfgBlob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	shared, err := repo.WriteCommit(cfgTree, []git.ID{master}, signature, signature, "shared history\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, Branch, shared, git.ID{})

	if _, err := Inspect(repo, "DEMO"); err == nil || !strings.Contains(err.Error(), "tasks shares implementation history with master") {
		t.Fatalf("Inspect shared with master: %v", err)
	}
	withSession(t, repo, func(session *Session) {
		if opened, err := session.Ensure(); err == nil || !strings.Contains(err.Error(), "tasks shares implementation history with master") {
			if opened != nil {
				opened.Close()
			}
			t.Fatalf("Ensure shared with master: %v", err)
		}
	})

	// Replace refs/heads/tasks with a true orphan commit configuring master.
	orphan, err := repo.WriteCommit(cfgTree, nil, signature, signature, "orphan tasks\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, repo, Branch, orphan, shared)

	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatalf("Ensure orphan with master: %v", err)
		}
		opened.Close()
	})

	// Open also checks independence against master (not main).
	gittest.PublishRef(t, repo, "refs/heads/master", orphan, master)
	if opened, err := Open(repo); err == nil || !strings.Contains(err.Error(), "tasks shares implementation history with master") {
		if opened != nil {
			opened.Close()
		}
		t.Fatalf("Open shared with master: %v", err)
	}
	gittest.PublishRef(t, repo, "refs/heads/master", master, orphan)
	opened, err := Open(repo)
	if err != nil {
		t.Fatalf("Open independent from master: %v", err)
	}
	opened.Close()
}

func TestStoreDefaultTargetBranchAtCommit(t *testing.T) {
	t.Parallel()
	repo, err := git.Init(filepath.Join(t.TempDir(), "repo"), "", false)
	if err != nil {
		t.Fatal(err)
	}
	defer repo.Close()

	commitConfig := func(parent git.ID, entries []git.TreeEntry, message string) git.ID {
		t.Helper()
		tree, err := repo.WriteTree(entries)
		if err != nil {
			t.Fatal(err)
		}
		var parents []git.ID
		if parent != (git.ID{}) {
			parents = []git.ID{parent}
		}
		id, err := repo.WriteCommit(tree, parents, signature, signature, message+"\n")
		if err != nil {
			t.Fatal(err)
		}
		return id
	}
	blobEntry := func(data string, mode uint32) []git.TreeEntry {
		t.Helper()
		blob, err := repo.WriteBlob([]byte(data))
		if err != nil {
			t.Fatal(err)
		}
		return []git.TreeEntry{{Name: ".tasks.yml", ID: blob, Mode: mode}}
	}

	missingCommit := commitConfig(git.ID{}, nil, "missing config")
	defaultMainCommit := commitConfig(missingCommit, blobEntry("prefix: DEMO\n", 0100644), "default main")
	masterCommit := commitConfig(defaultMainCommit, blobEntry("prefix: DEMO\ndefault_target_branch: master\n", 0100644), "master target")
	releaseCommit := commitConfig(masterCommit, blobEntry("prefix: DEMO\ndefault_target_branch: release/v2\n", 0100644), "release target")
	symlinkCommit := commitConfig(releaseCommit, blobEntry("other.yml", 0120000), "symlink config")
	invalidCommit := commitConfig(symlinkCommit, blobEntry("prefix: DEMO\ndefault_target_branch: task/bad\n", 0100644), "invalid target")

	// Point refs/heads/tasks at releaseCommit so both prospective and checked-out
	// stores can inspect historical and non-HEAD commits.
	gittest.PublishRef(t, repo, Branch, releaseCommit, git.ID{})

	verify := func(label string, st *Store) {
		t.Helper()
		for _, tc := range []struct {
			name   string
			commit git.ID
			want   string
		}{
			{"omitted defaults to main", defaultMainCommit, "main"},
			{"explicit master", masterCommit, "master"},
			{"explicit release/v2", releaseCommit, "release/v2"},
		} {
			got, err := st.DefaultTargetBranch(tc.commit)
			if err != nil || got != tc.want {
				t.Fatalf("%s %s: DefaultTargetBranch(%s) = %q, %v; want %q", label, tc.name, tc.commit, got, err, tc.want)
			}
		}
		for _, tc := range []struct {
			name   string
			commit git.ID
			want   string
		}{
			{"zero commit", git.ID{}, "missing commit revision"},
			{"missing config", missingCommit, ".tasks.yml is missing from refs/heads/tasks"},
			{"symlink config", symlinkCommit, ".tasks.yml on refs/heads/tasks must be a regular file"},
			{"invalid target", invalidCommit, "invalid default_target_branch"},
		} {
			if got, err := st.DefaultTargetBranch(tc.commit); err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("%s %s: DefaultTargetBranch(%s) = %q, %v; want error containing %q", label, tc.name, tc.commit, got, err, tc.want)
			}
		}
	}

	prospective, err := Inspect(repo, "DEMO")
	if err != nil {
		t.Fatalf("Inspect prospective: %v", err)
	}
	verify("prospective", prospective)
	prospective.Close()

	withSession(t, repo, func(session *Session) {
		checkedOut, err := session.Ensure()
		if err != nil {
			t.Fatalf("Ensure: %v", err)
		}
		defer checkedOut.Close()
		// An uncommitted worktree edit to .tasks.yml must not affect commit-pinned lookups.
		if err := os.WriteFile(filepath.Join(checkedOut.Path, ".tasks.yml"), []byte("prefix: DEMO\ndefault_target_branch: dirty\n"), 0644); err != nil {
			t.Fatal(err)
		}
		verify("checked-out", checkedOut)
	})
}
