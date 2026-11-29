package store

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
)

func TestNumberingAccountsForIndexAndWorktree(t *testing.T) {
	t.Parallel()
	repo, store, _ := fixture(t)
	blob, err := repo.WriteBlob([]byte("Status: open\n"))
	if err != nil {
		t.Fatal(err)
	}
	editIndex(t, store, git.TreeEdit{Path: "EXAMPLE-12 Staged.md", ID: blob, Mode: 0100644})
	manual := filepath.Join(store.Path, "EXAMPLE-20 Manual.md")
	mustWrite(t, manual, []byte("Status: open\n"))
	withSession(t, repo, func(session *Session) {
		if n, err := session.NextTaskNumber("EXAMPLE"); err != nil || n != 21 {
			t.Fatalf("next number %d %v", n, err)
		}
		if err := os.Remove(manual); err != nil {
			t.Fatal(err)
		}
		if n, err := session.NextTaskNumber("EXAMPLE"); err != nil || n != 13 {
			t.Fatalf("next number %d %v", n, err)
		}
	})
}

func TestScanIgnoresDotfiles(t *testing.T) {
	t.Parallel()
	repo, err := git.Init(filepath.Join(t.TempDir(), "repository"), "", false)
	if err != nil {
		t.Fatal(err)
	}
	defer repo.Close()

	files := map[string]string{
		".gitignore":           "ignored\n",
		".mailmap":             "<public@example.invalid> <old@example.invalid>\n",
		"EXAMPLE-1 Example.md": "# EXAMPLE-1: Example\n\nStatus: open\n",
	}
	var entries []git.TreeEntry
	for name, content := range files {
		id, err := repo.WriteBlob([]byte(content))
		if err != nil {
			t.Fatal(err)
		}
		entries = append(entries, git.TreeEntry{Name: name, ID: id, Mode: 0100644})
	}
	tree, err := repo.WriteTree(entries)
	if err != nil {
		t.Fatal(err)
	}
	revision, err := repo.WriteCommit(tree, nil, signature, signature, "tasks\n")
	if err != nil {
		t.Fatal(err)
	}
	path := t.TempDir()
	for name, content := range files {
		mustWrite(t, filepath.Join(path, name), []byte(content))
	}
	for _, tc := range []struct {
		name        string
		prospective bool
	}{{"checkout", false}, {"tree", true}} {
		t.Run(tc.name, func(t *testing.T) {
			store := Store{Prefix: "EXAMPLE", Path: path, Repository: repo, prospective: tc.prospective, revision: revision}
			tasks, err := store.Scan(true)
			if err != nil || len(tasks) != 1 || tasks[0].Number != 1 {
				t.Fatalf("Scan() found %d tasks, err = %v; want only EXAMPLE-1", len(tasks), err)
			}
		})
	}

	mustWrite(t, filepath.Join(path, "unexpected"), []byte("not a ticket\n"))
	store := Store{Prefix: "EXAMPLE", Path: path}
	if _, err := store.Scan(true); err == nil || !strings.Contains(err.Error(), "unexpected") {
		t.Fatalf("Scan() error = %v; want a diagnostic for unexpected", err)
	}
}

func TestStatusAndWithStatusCRLF(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name    string
		content string
		want    string
		next    string
		updated string
	}{
		{
			name:    "lf",
			content: "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nBody\n",
			want:    "open",
			next:    "active",
			updated: "# EXAMPLE-1: Title\n\nStatus: active\n\n## Description\n\nBody\n",
		},
		{
			name:    "crlf",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nBody\r\n",
			want:    "open",
			next:    "active",
			updated: "# EXAMPLE-1: Title\r\n\r\nStatus: active\r\n\r\n## Description\r\n\r\nBody\r\n",
		},
		{
			name:    "crlf-adjacent-heading-and-body-status",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n## Description\r\n\r\nStatus: closed\r\n",
			want:    "open",
			next:    "merged",
			updated: "# EXAMPLE-1: Title\r\n\r\nStatus: merged\r\n## Description\r\n\r\nStatus: closed\r\n",
		},
		{
			name:    "crlf-no-heading",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: blocked\r\nTopic: feat\r\n",
			want:    "blocked",
			next:    "done",
			updated: "# EXAMPLE-1: Title\r\n\r\nStatus: done\r\nTopic: feat\r\n",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got, err := Status(tc.content)
			if err != nil || got != tc.want {
				t.Fatalf("Status() = %q, %v; want %q", got, err, tc.want)
			}
			updated, err := WithStatus(tc.content, tc.next)
			if err != nil || updated != tc.updated {
				t.Fatalf("WithStatus(%q) = %q, %v; want %q", tc.next, updated, err, tc.updated)
			}
		})
	}

	for _, tc := range []struct {
		name    string
		content string
	}{
		{"double-cr", "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\r\n"},
		{"trailing-space-before-cr", "# EXAMPLE-1: Title\r\n\r\nStatus: open \r\n"},
		{"duplicate-crlf", "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\nStatus: active\r\n"},
		{"duplicate-with-double-cr", "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\nStatus: open\r\r\n"},
		{"embedded-cr", "# EXAMPLE-1: Title\r\n\r\nStatus: open\rStatus: closed\r\n"},
	} {
		t.Run("reject-"+tc.name, func(t *testing.T) {
			t.Parallel()
			if got, err := Status(tc.content); err == nil {
				t.Fatalf("Status() accepted %s: %q", tc.name, got)
			}
			if got, err := WithStatus(tc.content, "active"); err == nil {
				t.Fatalf("WithStatus() accepted %s: %q", tc.name, got)
			}
		})
	}
}

func TestTopicCRLF(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name    string
		content string
		want    string
	}{
		{
			name:    "crlf-topic",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\nTopic: feature/crlf\r\n\r\n## Description\r\n\r\nBody\r\n",
			want:    "feature/crlf",
		},
		{
			name:    "crlf-adjacent-heading-and-body-topic",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\nTopic: delivery\r\n## Description\r\n\r\nTopic: ignored\r\n",
			want:    "delivery",
		},
		{
			name:    "crlf-omitted",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nBody\r\n",
			want:    "",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got, err := Topic(tc.content)
			if err != nil || got != tc.want {
				t.Fatalf("Topic() = %q, %v; want %q", got, err, tc.want)
			}
		})
	}

	for _, tc := range []struct {
		name    string
		content string
	}{
		{"double-cr", "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\nTopic: delivery\r\r\n"},
		{"trailing-space-before-cr", "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\nTopic: delivery \r\n"},
		{"empty-crlf", "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\nTopic: \r\n"},
		{"missing-space-crlf", "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\nTopic:\r\n"},
		{"duplicate-crlf", "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\nTopic: a\r\nTopic: b\r\n"},
	} {
		t.Run("reject-"+tc.name, func(t *testing.T) {
			t.Parallel()
			if got, err := Topic(tc.content); err == nil {
				t.Fatalf("Topic() accepted %s: %q", tc.name, got)
			}
		})
	}
}

func TestScanCRLFTaskFiles(t *testing.T) {
	t.Parallel()
	repo, err := git.Init(filepath.Join(t.TempDir(), "repository"), "", false)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)

	content := "# EXAMPLE-1: CRLF task\r\n\r\nStatus: open\r\nTopic: feature/crlf\r\n\r\n## Description\r\n\r\nBody\r\n"
	blob, err := repo.WriteBlob([]byte(content))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := repo.WriteTree([]git.TreeEntry{{Name: "EXAMPLE-1 CRLF task.md", ID: blob, Mode: 0100644}})
	if err != nil {
		t.Fatal(err)
	}
	revision, err := repo.WriteCommit(tree, nil, signature, signature, "tasks\n")
	if err != nil {
		t.Fatal(err)
	}
	publish(t, repo, Branch, revision, git.ID{})
	path := t.TempDir()
	mustWrite(t, filepath.Join(path, "EXAMPLE-1 CRLF task.md"), []byte(content))

	for _, tc := range []struct {
		name        string
		prospective bool
		revision    git.ID
	}{
		{"checkout", false, git.ID{}},
		{"tree", true, revision},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s := Store{Prefix: "EXAMPLE", Path: path, Repository: repo, prospective: tc.prospective, revision: tc.revision}
			tasks, err := s.Scan(true)
			if err != nil || len(tasks) != 1 || tasks[0].Number != 1 || tasks[0].Status != "open" {
				t.Fatalf("Scan() = %+v, err = %v; want EXAMPLE-1 open", tasks, err)
			}
			topic, err := Topic(tasks[0].Content)
			if err != nil || topic != "feature/crlf" {
				t.Fatalf("Topic() = %q, %v; want %q", topic, err, "feature/crlf")
			}
		})
	}
}

func TestValidTitleAndArtifactNameRejectControls(t *testing.T) {
	t.Parallel()
	for _, valid := range []string{"Simple title", "Unicode title — café"} {
		if !ValidTitle(valid) {
			t.Errorf("ValidTitle(%q) = false; want true", valid)
		}
	}
	for _, invalid := range []string{
		"",
		" leading",
		"trailing ",
		"slash/title",
		`back\slash`,
		"nul\x00title",
		"bel\x07title",
		"tab\ttitle",
		"lf\ntitle",
		"cr\rtitle",
		"esc\x1b[31mtitle",
		"del\x7ftitle",
		"c1-pad\u0080title",
		"c1-nel\u0085title",
		"c1-csi\u009b31mtitle",
		"c1-osc\u009d0;title\u009c",
		"c1-apc\u009ftitle",
		"bad-utf8-\xff",
	} {
		if ValidTitle(invalid) {
			t.Errorf("ValidTitle(%q) = true; want false", invalid)
		}
	}

	for _, valid := range []string{"result.json", "z result.json", "report-ü.txt"} {
		if !validArtifactName(valid) {
			t.Errorf("validArtifactName(%q) = false; want true", valid)
		}
	}
	for _, invalid := range []string{
		"",
		".",
		"..",
		".git",
		".GIT",
		".gitattributes",
		"dir/file",
		`dir\file`,
		"nul\x00.txt",
		"bel\x07.txt",
		"tab\t.txt",
		"lf\n.txt",
		"cr\r.txt",
		"esc\x1b[31m.txt",
		"del\x7f.txt",
		"c1-pad\u0080.txt",
		"c1-nel\u0085.txt",
		"c1-csi\u009b31m.txt",
		"c1-osc\u009d0;evil\u009c.txt",
		"c1-apc\u009f.txt",
		"bad-utf8-\xff.txt",
	} {
		if validArtifactName(invalid) {
			t.Errorf("validArtifactName(%q) = true; want false", invalid)
		}
	}
}

func TestReadRejectsInvalidCommittedTitle(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name     string
		filename string
	}{
		{"c0-esc", "EXAMPLE-1 Bad\x1b[31mTitle.md"},
		{"c1-csi", "EXAMPLE-1 Bad\u009b31mTitle.md"},
		{"c1-osc", "EXAMPLE-1 Bad\u009d0;evil\u009cTitle.md"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, err := git.Init(filepath.Join(t.TempDir(), "repository"), "", false)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(repo.Close)

			content := "# EXAMPLE-1: Evil\n\nStatus: open\n"
			blob, err := repo.WriteBlob([]byte(content))
			if err != nil {
				t.Fatal(err)
			}
			tree, err := repo.WriteTree([]git.TreeEntry{{Name: tc.filename, ID: blob, Mode: 0100644}})
			if err != nil {
				t.Fatal(err)
			}
			revision, err := repo.WriteCommit(tree, nil, signature, signature, "tasks\n")
			if err != nil {
				t.Fatal(err)
			}
			publish(t, repo, Branch, revision, git.ID{})
			path := t.TempDir()
			mustWrite(t, filepath.Join(path, tc.filename), []byte(content))

			for _, mode := range []struct {
				name        string
				prospective bool
				revision    git.ID
			}{
				{"checkout", false, git.ID{}},
				{"tree", true, revision},
			} {
				t.Run(mode.name, func(t *testing.T) {
					s := Store{Prefix: "EXAMPLE", Path: path, Repository: repo, prospective: mode.prospective, revision: mode.revision}
					if _, err := s.Read(1); err == nil || !strings.Contains(err.Error(), "invalid task title") {
						t.Fatalf("Read(1) error = %v; want invalid task title", err)
					}
					if _, err := s.ReadForDisplay(1); err == nil || !strings.Contains(err.Error(), "invalid task title") {
						t.Fatalf("ReadForDisplay(1) error = %v; want invalid task title", err)
					}
					if _, err := s.ReadLatest(); err == nil || !strings.Contains(err.Error(), "invalid task title") {
						t.Fatalf("ReadLatest() error = %v; want invalid task title", err)
					}
					if _, err := s.Scan(true); err == nil || !strings.Contains(err.Error(), "invalid task title") {
						t.Fatalf("Scan() error = %v; want invalid task title", err)
					}
				})
			}
		})
	}
}
