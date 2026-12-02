package store

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"strconv"
	"strings"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/testutil"
)

var ticketName = regexp.MustCompile(`^([A-Z][A-Z0-9]*)-([1-9][0-9]*) (.+)\.md$`)

func TestNumberingAccountsForIndexAndWorktree(t *testing.T) {
	t.Parallel()
	repo, store, _ := fixture(t)
	blob, err := repo.WriteBlob([]byte("Status: open\n"))
	if err != nil {
		t.Fatal(err)
	}
	gittest.EditIndex(t, store.Repository, git.TreeEdit{Path: "EXAMPLE-12 Staged.md", ID: blob, Mode: 0100644})
	manual := filepath.Join(store.Path, "EXAMPLE-20 Manual.md")
	testutil.WriteFile(t, manual, []byte("Status: open\n"))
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
		testutil.WriteFile(t, filepath.Join(path, name), []byte(content))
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

	testutil.WriteFile(t, filepath.Join(path, "unexpected"), []byte("not a ticket\n"))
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
	gittest.PublishRef(t, repo, Branch, revision, git.ID{})
	path := t.TempDir()
	testutil.WriteFile(t, filepath.Join(path, "EXAMPLE-1 CRLF task.md"), []byte(content))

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
	for _, valid := range []string{"Simple title", "Unicode title — café", "slash/title", "Move ADRs from docs/adr/ to docs/adrs/", "/", "//"} {
		if !ValidTitle(valid) {
			t.Errorf("ValidTitle(%q) = false; want true", valid)
		}
	}
	for _, invalid := range []string{
		"",
		" leading",
		"trailing ",
		"division\u2215slash",
		"\u2215",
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
			gittest.PublishRef(t, repo, Branch, revision, git.ID{})
			path := t.TempDir()
			testutil.WriteFile(t, filepath.Join(path, tc.filename), []byte(content))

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

func TestWithTitle(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name    string
		content string
		id      string
		title   string
		want    string
	}{
		{
			name:    "standard-lf",
			content: "# EXAMPLE-1: Old title\n\nStatus: open\nTopic: feat/x\n\n## Description\n\nBody.\n\n## Comment (2026-01-01T00:00:00Z)\n\nNote.\n",
			id:      "EXAMPLE-1",
			title:   "New title",
			want:    "# EXAMPLE-1: New title\n\nStatus: open\nTopic: feat/x\n\n## Description\n\nBody.\n\n## Comment (2026-01-01T00:00:00Z)\n\nNote.\n",
		},
		{
			name:    "noop",
			content: "# EXAMPLE-1: Same\n\nStatus: open\n\n## Description\n\nBody.\n",
			id:      "EXAMPLE-1",
			title:   "Same",
			want:    "# EXAMPLE-1: Same\n\nStatus: open\n\n## Description\n\nBody.\n",
		},
		{
			name:    "crlf",
			content: "# EXAMPLE-1: Old\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nBody.\r\n",
			id:      "EXAMPLE-1",
			title:   "New",
			want:    "# EXAMPLE-1: New\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nBody.\r\n",
		},
		{
			name:    "missing-heading-does-not-touch-body-comment",
			content: "Status: open\n\n## Description\n\n# shell comment\n",
			id:      "EXAMPLE-1",
			title:   "Added",
			want:    "# EXAMPLE-1: Added\n\nStatus: open\n\n## Description\n\n# shell comment\n",
		},
		{
			name:    "slash-title",
			content: "# EXAMPLE-1: Old title\n\nStatus: open\n\n## Description\n\nBody.\n",
			id:      "EXAMPLE-1",
			title:   "Move ADRs from docs/adr/ to docs/adrs/",
			want:    "# EXAMPLE-1: Move ADRs from docs/adr/ to docs/adrs/\n\nStatus: open\n\n## Description\n\nBody.\n",
		},
		{
			name:    "missing-heading-crlf",
			content: "Status: open\r\n\r\n## Description\r\n\r\nBody.\r\n",
			id:      "EXAMPLE-1",
			title:   "Added",
			want:    "# EXAMPLE-1: Added\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nBody.\r\n",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got, err := WithTitle(tc.content, tc.id, tc.title)
			if err != nil || got != tc.want {
				t.Fatalf("WithTitle() = %q, %v; want %q", got, err, tc.want)
			}
		})
	}

	if _, err := WithTitle("# EXAMPLE-1: Old\n\nStatus: open\n", "EXAMPLE-1", `bad\title`); err == nil {
		t.Fatal("accepted backslash title")
	}
	if _, err := WithTitle("# EXAMPLE-1: Old\n\nStatus: open\n", "EXAMPLE-1", "bad\u2215title"); err == nil {
		t.Fatal("accepted division slash title")
	}
	if _, err := WithTitle("# EXAMPLE-1: Old\n\nStatus: open\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n", "EXAMPLE-1", "Valid"); err == nil {
		t.Fatal("accepted unresolved conflict markers")
	}
}

func TestWithDescription(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name    string
		content string
		body    string
		want    string
	}{
		{
			name:    "replace-only-description",
			content: "# EXAMPLE-1: Title\n\nStatus: open\nTopic: feat\n\n## Description\n\nOld body.\n",
			body:    "New body.\n\n- Item 1\n- Item 2\n",
			want:    "# EXAMPLE-1: Title\n\nStatus: open\nTopic: feat\n\n## Description\n\nNew body.\n\n- Item 1\n- Item 2\n",
		},
		{
			name:    "preserve-comments-and-ignore-fenced-headings",
			content: "# EXAMPLE-1: Title\n\nStatus: blocked\n\n## Description\n\nOld intro.\n\n### Subheading\n\n```markdown\n## Heading inside backtick fence\n```\n\n~~~\n## Heading inside tilde fence\n~~~\n\nOld outro.\n\n## Comment (2026-01-01T00:00:00Z)\n\nKeep comment.\n\n## Run result (2026-01-02T00:00:00Z)\n\nKeep result.\n",
			body:    "Fresh description.",
			want:    "# EXAMPLE-1: Title\n\nStatus: blocked\n\n## Description\n\nFresh description.\n\n## Comment (2026-01-01T00:00:00Z)\n\nKeep comment.\n\n## Run result (2026-01-02T00:00:00Z)\n\nKeep result.\n",
		},
		{
			name:    "noop-exact",
			content: "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nSame body.\n\n## Comment (2026-01-01T00:00:00Z)\n\nNote.\n",
			body:    "  Same body.\n\n",
			want:    "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nSame body.\n\n## Comment (2026-01-01T00:00:00Z)\n\nNote.\n",
		},
		{
			name:    "crlf-preserved",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nOld\r\n\r\n## Comment (2026-01-01T00:00:00Z)\r\n\r\nNote\r\n",
			body:    "Line 1\nLine 2",
			want:    "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nLine 1\r\nLine 2\r\n\r\n## Comment (2026-01-01T00:00:00Z)\r\n\r\nNote\r\n",
		},
		{
			name:    "crlf-noop",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nLine 1\r\nLine 2\r\n",
			body:    "Line 1\nLine 2",
			want:    "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nLine 1\r\nLine 2\r\n",
		},
		{
			name:    "insert-missing-description-before-comment",
			content: "# EXAMPLE-1: Title\n\nStatus: open\n\n## Comment (2026-01-01T00:00:00Z)\n\nNote.\n",
			body:    "Added description.",
			want:    "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nAdded description.\n\n## Comment (2026-01-01T00:00:00Z)\n\nNote.\n",
		},
		{
			name:    "insert-missing-description-at-eof",
			content: "# EXAMPLE-1: Title\n\nStatus: open\n",
			body:    "Added description.",
			want:    "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nAdded description.\n",
		},
		{
			name:    "fenced-conflict-example-allowed",
			content: "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nOld.\n",
			body:    "```diff\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n```",
			want:    "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\n```diff\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n```\n",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got, err := WithDescription(tc.content, tc.body)
			if err != nil || got != tc.want {
				t.Fatalf("WithDescription() = %q, %v; want %q", got, err, tc.want)
			}
		})
	}

	for _, tc := range []struct {
		name    string
		content string
		body    string
	}{
		{"empty-body", "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nOld.\n", "   \n\t"},
		{"invalid-utf8", "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nOld.\n", "bad-\xff"},
		{"existing-conflict", "# EXAMPLE-1: Title\n\nStatus: open\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n", "New"},
		{"introduced-conflict", "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nOld.\n", "<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other"},
	} {
		t.Run("reject-"+tc.name, func(t *testing.T) {
			t.Parallel()
			if got, err := WithDescription(tc.content, tc.body); err == nil {
				t.Fatalf("WithDescription() accepted %s: %q", tc.name, got)
			}
		})
	}
}

func TestWithDescriptionEOLNormalization(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name    string
		content string
		body    string
		want    string
		wantEOL string
	}{
		{
			name:    "lf-file-normalizes-crlf-input",
			content: "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nOld\n\n## Comment (2026-01-01T00:00:00Z)\n\nNote\n",
			body:    "Line 1\r\n\r\nLine 2\r\nLine 3\r\n",
			want:    "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nLine 1\n\nLine 2\nLine 3\n\n## Comment (2026-01-01T00:00:00Z)\n\nNote\n",
			wantEOL: "\n",
		},
		{
			name:    "lf-file-normalizes-mixed-eol-input",
			content: "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nOld\n",
			body:    "Line 1\r\nLine 2\nLine 3\r\n",
			want:    "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nLine 1\nLine 2\nLine 3\n",
			wantEOL: "\n",
		},
		{
			name:    "lf-file-crlf-noop",
			content: "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nLine 1\nLine 2\n",
			body:    "Line 1\r\nLine 2\r\n",
			want:    "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nLine 1\nLine 2\n",
			wantEOL: "\n",
		},
		{
			name:    "lf-file-insert-missing-description-normalizes-crlf",
			content: "# EXAMPLE-1: Title\n\nStatus: open\n\n## Comment (2026-01-01T00:00:00Z)\n\nNote\n",
			body:    "Line 1\r\nLine 2\r\n",
			want:    "# EXAMPLE-1: Title\n\nStatus: open\n\n## Description\n\nLine 1\nLine 2\n\n## Comment (2026-01-01T00:00:00Z)\n\nNote\n",
			wantEOL: "\n",
		},
		{
			name:    "crlf-file-normalizes-lf-input",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nOld\r\n\r\n## Comment (2026-01-01T00:00:00Z)\r\n\r\nNote\r\n",
			body:    "Line 1\n\nLine 2\nLine 3\n",
			want:    "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nLine 1\r\n\r\nLine 2\r\nLine 3\r\n\r\n## Comment (2026-01-01T00:00:00Z)\r\n\r\nNote\r\n",
			wantEOL: "\r\n",
		},
		{
			name:    "crlf-file-normalizes-mixed-eol-input",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nOld\r\n",
			body:    "Line 1\r\nLine 2\nLine 3",
			want:    "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nLine 1\r\nLine 2\r\nLine 3\r\n",
			wantEOL: "\r\n",
		},
		{
			name:    "crlf-file-lf-noop",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nLine 1\r\nLine 2\r\n",
			body:    "Line 1\nLine 2\n",
			want:    "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nLine 1\r\nLine 2\r\n",
			wantEOL: "\r\n",
		},
		{
			name:    "crlf-file-crlf-noop",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nLine 1\r\nLine 2\r\n",
			body:    "Line 1\r\nLine 2\r\n",
			want:    "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nLine 1\r\nLine 2\r\n",
			wantEOL: "\r\n",
		},
		{
			name:    "crlf-file-insert-missing-description-normalizes-lf",
			content: "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n",
			body:    "Line 1\nLine 2",
			want:    "# EXAMPLE-1: Title\r\n\r\nStatus: open\r\n\r\n## Description\r\n\r\nLine 1\r\nLine 2\r\n",
			wantEOL: "\r\n",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got, err := WithDescription(tc.content, tc.body)
			if err != nil || got != tc.want {
				t.Fatalf("WithDescription() = %q, %v; want %q", got, err, tc.want)
			}
			if eol := contentEOL(got); eol != tc.wantEOL {
				t.Fatalf("contentEOL(got) = %q; want %q", eol, tc.wantEOL)
			}
			// Re-applying with either EOL style must be an idempotent no-op.
			for _, repeat := range []string{normalizeLF(tc.body), strings.ReplaceAll(normalizeLF(tc.body), "\n", "\r\n")} {
				again, err := WithDescription(got, repeat)
				if err != nil || again != got {
					t.Fatalf("idempotent WithDescription(%q) = %q, %v; want %q", repeat, again, err, got)
				}
			}
		})
	}
}

func TestTaskFilenameSlashBijection(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		title    string
		wantFile string
	}{
		{"Simple title", "EXAMPLE-1 Simple title.md"},
		{"Move ADRs from docs/adr/ to docs/adrs/", "EXAMPLE-1 Move ADRs from docs\u2215adr\u2215 to docs\u2215adrs\u2215.md"},
		{"/", "EXAMPLE-1 \u2215.md"},
		{"//", "EXAMPLE-1 \u2215\u2215.md"},
		{"a//b/", "EXAMPLE-1 a\u2215\u2215b\u2215.md"},
	} {
		if !ValidTitle(tc.title) {
			t.Fatalf("ValidTitle(%q) = false; want true", tc.title)
		}
		got := TaskFilename("EXAMPLE-1", tc.title)
		if got != tc.wantFile {
			t.Fatalf("TaskFilename(%q) = %q; want %q", tc.title, got, tc.wantFile)
		}
		match := ticketName.FindStringSubmatch(got)
		if match == nil || match[1] != "EXAMPLE" || match[2] != "1" {
			t.Fatalf("ticketName did not match %q: %v", got, match)
		}
		if !validFilenameTitle(match[3]) {
			t.Fatalf("validFilenameTitle(%q) = false; want true", match[3])
		}
		if decoded := decodeFilenameTitle(match[3]); decoded != tc.title {
			t.Fatalf("decodeFilenameTitle(%q) = %q; want %q", match[3], decoded, tc.title)
		}
	}

	for _, invalidSegment := range []string{"", " leading", "trailing ", "a/b", `a\b`, "bad\x1b", "bad-\xff"} {
		if validFilenameTitle(invalidSegment) {
			t.Errorf("validFilenameTitle(%q) = true; want false", invalidSegment)
		}
	}
}

func TestTitleHeaderAndStrictScan(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name    string
		content string
		want    string
	}{
		{"simple", "# EXAMPLE-1: Simple\n\nStatus: open\n", "Simple"},
		{"slashes", "# EXAMPLE-1: Move docs/adr/ to docs/adrs/\n\nStatus: open\n", "Move docs/adr/ to docs/adrs/"},
		{"slash-only", "# EXAMPLE-1: /\n\nStatus: open\n", "/"},
		{"crlf", "# EXAMPLE-1: CRLF/title\r\n\r\nStatus: open\r\n", "CRLF/title"},
		{"body-hash-ignored", "# EXAMPLE-1: Real\n\nStatus: open\n\n## Description\n\n# not a heading\n", "Real"},
	} {
		t.Run("valid/"+tc.name, func(t *testing.T) {
			t.Parallel()
			got, err := Title(tc.content, "EXAMPLE-1")
			if err != nil || got != tc.want {
				t.Fatalf("Title() = (%q, %v); want (%q, nil)", got, err, tc.want)
			}
		})
	}

	for _, tc := range []struct {
		name    string
		content string
		wantErr string
	}{
		{"missing", "Status: open\n\n## Description\n\n# body comment\n", "missing '# EXAMPLE-1: <title>' heading"},
		{"wrong-id", "# EXAMPLE-2: Wrong\n\nStatus: open\n", "expected '# EXAMPLE-1: <title>' heading"},
		{"duplicate", "# EXAMPLE-1: First\n# EXAMPLE-1: Second\n\nStatus: open\n", "expected exactly one '# EXAMPLE-1: <title>' heading"},
		{"division-slash", "# EXAMPLE-1: Bad\u2215Title\n\nStatus: open\n", "invalid task title"},
		{"backslash", "# EXAMPLE-1: Bad\\Title\n\nStatus: open\n", "invalid task title"},
		{"control", "# EXAMPLE-1: Bad\x1bTitle\n\nStatus: open\n", "invalid task title"},
		{"double-cr", "# EXAMPLE-1: Bad\r\r\n\r\nStatus: open\r\n", "invalid task title"},
		{"empty-title", "# EXAMPLE-1: \n\nStatus: open\n", "invalid task title"},
		{"leading-space", "# EXAMPLE-1:  Spaced\n\nStatus: open\n", "invalid task title"},
		{"trailing-space", "# EXAMPLE-1: Spaced \n\nStatus: open\n", "invalid task title"},
		{"conflict", "# EXAMPLE-1: Good\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n", "unresolved merge conflict"},
	} {
		t.Run("invalid/"+tc.name, func(t *testing.T) {
			t.Parallel()
			if got, err := Title(tc.content, "EXAMPLE-1"); err == nil || !strings.Contains(err.Error(), tc.wantErr) {
				t.Fatalf("Title() = (%q, %v); want error containing %q", got, err, tc.wantErr)
			}
		})
	}

	// Verify Scan strictness and Read/ReadForDisplay fallback in both checkout
	// and prospective tree modes.
	for _, tc := range []struct {
		name      string
		filename  string
		content   string
		wantScan  string // empty means Scan must succeed
		wantTitle string
	}{
		{
			name:      "valid-slash-title",
			filename:  "EXAMPLE-1 Move docs\u2215adr\u2215 to docs\u2215adrs\u2215.md",
			content:   "# EXAMPLE-1: Move docs/adr/ to docs/adrs/\n\nStatus: open\n",
			wantTitle: "Move docs/adr/ to docs/adrs/",
		},
		{
			name:      "missing-heading-fallback",
			filename:  "EXAMPLE-1 Move docs\u2215adr\u2215.md",
			content:   "Status: open\n",
			wantScan:  "missing '# EXAMPLE-1: <title>' heading",
			wantTitle: "Move docs/adr/",
		},
		{
			name:      "invalid-heading-u2215-fallback",
			filename:  "EXAMPLE-1 Move docs\u2215adr\u2215.md",
			content:   "# EXAMPLE-1: Move docs\u2215adr\u2215\n\nStatus: open\n",
			wantScan:  "invalid task title",
			wantTitle: "Move docs/adr/",
		},
		{
			name:      "mismatch-heading-preferred-on-read",
			filename:  "EXAMPLE-1 Old title.md",
			content:   "# EXAMPLE-1: New/title\n\nStatus: open\n",
			wantScan:  "does not match filename",
			wantTitle: "New/title",
		},
		{
			name:      "case-mismatch",
			filename:  "EXAMPLE-1 Old Title.md",
			content:   "# EXAMPLE-1: old title\n\nStatus: open\n",
			wantScan:  "does not match filename",
			wantTitle: "old title",
		},
	} {
		t.Run("store/"+tc.name, func(t *testing.T) {
			t.Parallel()
			repo, err := git.Init(filepath.Join(t.TempDir(), "repository"), "", false)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(repo.Close)
			blob, err := repo.WriteBlob([]byte(tc.content))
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
			gittest.PublishRef(t, repo, Branch, revision, git.ID{})
			path := t.TempDir()
			testutil.WriteFile(t, filepath.Join(path, tc.filename), []byte(tc.content))

			for _, mode := range []struct {
				name        string
				prospective bool
				revision    git.ID
			}{{"checkout", false, git.ID{}}, {"tree", true, revision}} {
				t.Run(mode.name, func(t *testing.T) {
					s := Store{Prefix: "EXAMPLE", Path: path, Repository: repo, prospective: mode.prospective, revision: mode.revision}
					scanned, err := s.Scan(true)
					if tc.wantScan == "" {
						if err != nil || len(scanned) != 1 || scanned[0].Title != tc.wantTitle {
							t.Fatalf("Scan() = (%+v, %v); want title %q", scanned, err, tc.wantTitle)
						}
					} else if err == nil || !strings.Contains(err.Error(), tc.wantScan) || len(scanned) != 0 {
						t.Fatalf("Scan() = (%+v, %v); want error containing %q", scanned, err, tc.wantScan)
					}
					for _, read := range []struct {
						label string
						fn    func(int) (Task, error)
					}{{"Read", s.Read}, {"ReadForDisplay", s.ReadForDisplay}} {
						task, err := read.fn(1)
						if err != nil || task.Title != tc.wantTitle {
							t.Fatalf("%s(1) = (%+v, %v); want title %q", read.label, task, err, tc.wantTitle)
						}
					}
				})
			}
		})
	}
}

func TestScanAndReadFilesystemEntriesRejectFIFOAndSymlinks(t *testing.T) {
	t.Parallel()
	external := t.TempDir()
	testutil.WriteFile(t, filepath.Join(external, "EXAMPLE-99 External.md"), []byte("# EXAMPLE-99: External\n\nStatus: closed\n"))
	externalBucket := filepath.Join(external, "0")
	if err := os.Mkdir(externalBucket, 0700); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(externalBucket, "EXAMPLE-98 Archived external.md"), []byte("# EXAMPLE-98: Archived external\n\nStatus: closed\n"))

	// Top-level store.Path (dir == "") rejects a FIFO without blocking while
	// preserving a symlinked top-level store root.
	fifoRoot := filepath.Join(t.TempDir(), "root.fifo")
	if err := syscall.Mkfifo(fifoRoot, 0600); err != nil {
		t.Fatal(err)
	}
	if _, _, err := (&Store{Prefix: "EXAMPLE", Path: fifoRoot}).readFilesystemEntriesInfo(""); err == nil {
		t.Fatal("readFilesystemEntriesInfo(\"\") on FIFO root succeeded, want error")
	}

	symlinkRoot := filepath.Join(t.TempDir(), "link-root")
	if err := os.Symlink(external, symlinkRoot); err != nil {
		t.Fatal(err)
	}
	entries, info, err := (&Store{Prefix: "EXAMPLE", Path: symlinkRoot}).readFilesystemEntriesInfo("")
	if err != nil || info == nil || !info.IsDir() || len(entries) != 2 {
		t.Fatalf("readFilesystemEntriesInfo(\"\") on symlink root = (%+v, %v, %v)", entries, info, err)
	}

	// Child archive and archive/<bucket> directories must reject FIFOs, symlinks
	// to directories, and dangling symlinks without blocking or following.
	cases := []struct {
		name  string
		dir   string
		setup func(t *testing.T, root string)
	}{
		{
			name: "archive-fifo",
			dir:  archiveDirectory,
			setup: func(t *testing.T, root string) {
				if err := syscall.Mkfifo(filepath.Join(root, archiveDirectory), 0600); err != nil {
					t.Fatal(err)
				}
			},
		},
		{
			name: "archive-symlink",
			dir:  archiveDirectory,
			setup: func(t *testing.T, root string) {
				if err := os.Symlink(external, filepath.Join(root, archiveDirectory)); err != nil {
					t.Fatal(err)
				}
			},
		},
		{
			name: "archive-dangling-symlink",
			dir:  archiveDirectory,
			setup: func(t *testing.T, root string) {
				if err := os.Symlink(filepath.Join(root, "absent"), filepath.Join(root, archiveDirectory)); err != nil {
					t.Fatal(err)
				}
			},
		},
		{
			name: "bucket-fifo",
			dir:  filepath.Join(archiveDirectory, "0"),
			setup: func(t *testing.T, root string) {
				if err := os.Mkdir(filepath.Join(root, archiveDirectory), 0700); err != nil {
					t.Fatal(err)
				}
				if err := syscall.Mkfifo(filepath.Join(root, archiveDirectory, "0"), 0600); err != nil {
					t.Fatal(err)
				}
			},
		},
		{
			name: "bucket-symlink",
			dir:  filepath.Join(archiveDirectory, "0"),
			setup: func(t *testing.T, root string) {
				if err := os.Mkdir(filepath.Join(root, archiveDirectory), 0700); err != nil {
					t.Fatal(err)
				}
				if err := os.Symlink(externalBucket, filepath.Join(root, archiveDirectory, "0")); err != nil {
					t.Fatal(err)
				}
			},
		},
		{
			name: "bucket-dangling-symlink",
			dir:  filepath.Join(archiveDirectory, "0"),
			setup: func(t *testing.T, root string) {
				if err := os.Mkdir(filepath.Join(root, archiveDirectory), 0700); err != nil {
					t.Fatal(err)
				}
				if err := os.Symlink(filepath.Join(root, "absent"), filepath.Join(root, archiveDirectory, "0")); err != nil {
					t.Fatal(err)
				}
			},
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			root := t.TempDir()
			testutil.WriteFile(t, filepath.Join(root, "EXAMPLE-1 Active.md"), []byte("# EXAMPLE-1: Active\n\nStatus: open\n"))
			tc.setup(t, root)
			s := &Store{Prefix: "EXAMPLE", Path: root}
			if _, _, err := s.readFilesystemEntriesInfo(tc.dir); err == nil {
				t.Fatalf("readFilesystemEntriesInfo(%q) succeeded, want error", tc.dir)
			}
			scanned, err := s.Scan(true)
			if err == nil {
				t.Fatalf("Scan(true) with %s succeeded (%+v), want error", tc.name, scanned)
			}
			for _, task := range scanned {
				if task.Number == 98 || task.Number == 99 {
					t.Fatalf("Scan(true) followed symlink into external task: %+v", task)
				}
			}
			if errors.Is(err, os.ErrNotExist) {
				t.Fatalf("Scan(true) with %s returned os.ErrNotExist: %v", tc.name, err)
			}
		})
	}
}

func TestParseTicketBaseMatchesRegex(t *testing.T) {
	t.Parallel()
	samples := []string{
		"",
		".md",
		" .md",
		"EXAMPLE-1 Title.md",
		"A-1 x.md",
		"A9-100 a b c.md",
		"EXAMPLE-0 Title.md",
		"EXAMPLE-01 Title.md",
		"9A-1 Title.md",
		"example-1 Title.md",
		"EXAMPLE-1 .md",
		"EXAMPLE-1  .md",
		"EXAMPLE-1 a\nb.md",
		"EXAMPLE-1 a\rb.md",
		"EXAMPLE-999999999999999999999999999 Title.md",
		"EXAMPLE-1.md",
		"EXAMPLE-1 Title.md ",
		"EXAMPLE-1 Title.txt",
		"EXAMPLE--1 Title.md",
		"EXAMPLE-1-2 Title.md",
		"EXAMPLE-1 ",
		"EXAMPLE-1 Café/slash\u2215ok.md",
	}
	for _, base := range samples {
		match := ticketName.FindStringSubmatch(base)
		var wantRawOK bool
		var wantRawPrefix Prefix
		var wantRawDigits string
		var wantRawTitle string
		if match != nil {
			wantRawOK = true
			wantRawPrefix = Prefix(match[1])
			wantRawDigits = match[2]
			wantRawTitle = match[3]
		}
		gotRawPrefix, gotRawDigits, gotRawTitle, gotRawOK := parseTicketBaseRaw(base)
		if gotRawOK != wantRawOK || gotRawPrefix != wantRawPrefix || gotRawDigits != wantRawDigits || gotRawTitle != wantRawTitle {
			t.Errorf("parseTicketBaseRaw(%q) = (%q, %q, %q, %v), want (%q, %q, %q, %v)",
				base, gotRawPrefix, gotRawDigits, gotRawTitle, gotRawOK, wantRawPrefix, wantRawDigits, wantRawTitle, wantRawOK)
		}

		var wantOK bool
		var wantPrefix Prefix
		var wantNum int
		var wantTitle string
		if match != nil {
			if n, err := strconv.Atoi(match[2]); err == nil {
				wantOK = true
				wantPrefix = Prefix(match[1])
				wantNum = n
				wantTitle = match[3]
			}
		}
		gotPrefix, gotNum, gotTitle, gotOK := parseTicketBase(base)
		if gotOK != wantOK || gotPrefix != wantPrefix || gotNum != wantNum || gotTitle != wantTitle {
			t.Errorf("parseTicketBase(%q) = (%q, %d, %q, %v), want (%q, %d, %q, %v)",
				base, gotPrefix, gotNum, gotTitle, gotOK, wantPrefix, wantNum, wantTitle, wantOK)
		}
	}
}

func TestParseStatusHeaderMatchesRegex(t *testing.T) {
	t.Parallel()
	statusLineRegex := regexp.MustCompile(`(?m)^Status: (.*?)(\r?)$`)
	samples := []string{
		"",
		"Status: open",
		"Status: open\n",
		"Status: open\r\n",
		"Status: open\r",
		"Status: active\n",
		"Status: blocked\r\n",
		"Status: done\n",
		"Status: merged\n",
		"Status: closed\n",
		"Status: bogus\n",
		"Status:\n",
		"Status: \n",
		"Status: open \n",
		"Status: open \r\n",
		"Status: open\r\r\n",
		"Status: open\rStatus: closed\r\n",
		"# EXAMPLE-1: Title\n\nStatus: open\nTopic: feat\n",
		"# EXAMPLE-1: Title\r\n\r\nStatus: open\r\nStatus: active\r\n",
		"Status: bogus\nStatus: open\n",
		"Status: open\nStatus: bogus\n",
		"Status:\nStatus: open\n",
		" Status: open\n",
		"Status: open\nStatus:\n",
	}
	for _, header := range samples {
		matches := statusLineRegex.FindAllStringSubmatch(header, -1)
		var wantStatus string
		var wantOK bool
		if len(matches) == 1 {
			wantStatus, wantOK = canonicalStatus(matches[0][1])
		}
		gotStatus, err := parseStatusHeader(header)
		gotOK := err == nil
		if gotOK != wantOK || gotStatus != wantStatus {
			t.Errorf("parseStatusHeader(%q) = (%q, %v), want (%q, ok=%v)", header, gotStatus, err, wantStatus, wantOK)
		}
	}
}

func TestParseTaskRecordHeaderErrorPrecedence(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name    string
		header  string
		id      string
		base    string
		wantErr string
	}{
		{
			name:    "missing-heading-beats-invalid-status-and-topic",
			header:  "Status: bogus\nTopic:\n",
			id:      "EXAMPLE-1",
			base:    "EXAMPLE-1 Title.md",
			wantErr: "missing '# EXAMPLE-1: <title>' heading",
		},
		{
			name:    "wrong-heading-beats-invalid-status",
			header:  "Status: bogus\n# EXAMPLE-2: Title\n",
			id:      "EXAMPLE-1",
			base:    "EXAMPLE-1 Title.md",
			wantErr: "expected '# EXAMPLE-1: <title>' heading",
		},
		{
			name:    "duplicate-heading-beats-invalid-status",
			header:  "Status: bogus\n# EXAMPLE-1: Title\n# EXAMPLE-1: Second\n",
			id:      "EXAMPLE-1",
			base:    "EXAMPLE-1 Title.md",
			wantErr: "expected exactly one '# EXAMPLE-1: <title>' heading",
		},
		{
			name:    "filename-mismatch-beats-invalid-status-and-topic",
			header:  "Status: bogus\nTopic:\n# EXAMPLE-1: Other\n",
			id:      "EXAMPLE-1",
			base:    "EXAMPLE-1 Title.md",
			wantErr: "does not match filename",
		},
		{
			name:    "status-error-beats-topic-error",
			header:  "# EXAMPLE-1: Title\nTopic:\nStatus: bogus\n",
			id:      "EXAMPLE-1",
			base:    "EXAMPLE-1 Title.md",
			wantErr: "expected exactly one Status:",
		},
		{
			name:    "topic-error-reported-when-title-and-status-valid",
			header:  "# EXAMPLE-1: Title\r\nStatus: open\r\nTopic: refs/heads/tasks\r\n",
			id:      "EXAMPLE-1",
			base:    "EXAMPLE-1 Title.md",
			wantErr: "expected at most one Topic:",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			_, _, err := parseTaskRecordHeader(tc.header, tc.id, tc.base)
			if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
				t.Fatalf("parseTaskRecordHeader() err = %v; want substring %q", err, tc.wantErr)
			}
		})
	}
}

func TestNumberingOverflowPrefixDistinction(t *testing.T) {
	t.Parallel()
	repo, tasks, _ := fixture(t)
	if _, err := commitTestFiles(context.Background(), repo, map[string][]byte{
		"OLD-999999999999999999999999999 Retired.md": []byte("# OLD-999999999999999999999999999: Retired\n\nStatus: done\n"),
		"OLD-5 Retired.md":                           []byte("# OLD-5: Retired\n\nStatus: done\n"),
	}, options()); err != nil {
		t.Fatal(err)
	}
	withSession(t, repo, func(session *Session) {
		n, err := session.NextTaskNumber("EXAMPLE")
		if err != nil || n != 6 {
			t.Fatalf("NextTaskNumber(EXAMPLE) with retired overflow = %d, %v; want 6, nil", n, err)
		}
	})
	testutil.WriteFile(t, filepath.Join(tasks.Path, "EXAMPLE-999999999999999999999999999 Overflow.md"), []byte("# EXAMPLE-999999999999999999999999999: Overflow\n\nStatus: open\n"))
	withSession(t, repo, func(session *Session) {
		_, err := session.NextTaskNumber("EXAMPLE")
		if !errors.Is(err, strconv.ErrRange) {
			t.Fatalf("NextTaskNumber(EXAMPLE) with active overflow err = %v; want strconv.ErrRange", err)
		}
	})
}

func TestReadAndSnapshotErrorParity(t *testing.T) {
	t.Parallel()

	t.Run("checkout", func(t *testing.T) {
		t.Parallel()
		repo, tasks, _ := fixture(t)
		tasks.Prefix = "EXAMPLE"
		for key, value := range map[string]string{"user.name": signature.Name, "user.email": signature.Email} {
			if err := repo.SetLocalConfig(key, value); err != nil {
				t.Fatal(err)
			}
		}
		ctx := context.Background()
		if _, err := commitTestFiles(ctx, repo, map[string][]byte{
			"EXAMPLE-1 Root.md":      []byte("# EXAMPLE-1: Root\n\nStatus: open\n"),
			"EXAMPLE-2 Archived.md":  []byte("# EXAMPLE-2: Archived\n\nStatus: merged\n"),
			"EXAMPLE-3 Deleted.md":   []byte("# EXAMPLE-3: Deleted\n\nStatus: open\n"),
			"EXAMPLE-4 Renamed.md":   []byte("# EXAMPLE-4: Renamed\n\nStatus: open\n"),
			"EXAMPLE-5 DupA.md":      []byte("# EXAMPLE-5: DupA\n\nStatus: open\n"),
			"EXAMPLE-1001 Bucket.md": []byte("# EXAMPLE-1001: Bucket\n\nStatus: merged\n"),
		}, options()); err != nil {
			t.Fatal(err)
		}
		withSession(t, repo, func(s *Session) {
			if _, err := s.MoveTasks("EXAMPLE", []int{2, 1001}, true); err != nil {
				t.Fatal(err)
			}
		})

		// Local mutations to exercise every error branch:
		// 3: committed in root, deleted locally.
		if err := os.Remove(filepath.Join(tasks.Path, "EXAMPLE-3 Deleted.md")); err != nil {
			t.Fatal(err)
		}
		// 4: committed in root, replaced locally with a different filename.
		if err := os.Remove(filepath.Join(tasks.Path, "EXAMPLE-4 Renamed.md")); err != nil {
			t.Fatal(err)
		}
		testutil.WriteFile(t, filepath.Join(tasks.Path, "EXAMPLE-4 Local.md"), []byte("# EXAMPLE-4: Local\n\nStatus: open\n"))
		// 5: duplicated across root and archive/0 locally.
		testutil.WriteFile(t, filepath.Join(tasks.Path, "EXAMPLE-5 DupB.md"), []byte("# EXAMPLE-5: DupB\n\nStatus: open\n"))
		testutil.WriteFile(t, filepath.Join(tasks.Path, "archive", "0", "EXAMPLE-5 DupC.md"), []byte("# EXAMPLE-5: DupC\n\nStatus: open\n"))

		head, err := tasks.Head()
		if err != nil {
			t.Fatal(err)
		}
		snap := tasks.TicketSnapshot(head.ID)

		for _, n := range []int{1, 2, 3, 4, 5, 1001, 999} {
			gotDirect, errDirect := tasks.Read(n)
			gotSnap, errSnap := snap.Read(n)
			if !reflect.DeepEqual(gotDirect, gotSnap) || (errDirect == nil) != (errSnap == nil) || (errDirect != nil && errDirect.Error() != errSnap.Error()) {
				t.Fatalf("Read(%d) mismatch:\n direct = (%+v, %v)\n snap   = (%+v, %v)", n, gotDirect, errDirect, gotSnap, errSnap)
			}

			gotDispDirect, errDispDirect := tasks.ReadForDisplay(n)
			gotDispSnap, errDispSnap := snap.ReadForDisplay(n)
			if !reflect.DeepEqual(gotDispDirect, gotDispSnap) || (errDispDirect == nil) != (errDispSnap == nil) || (errDispDirect != nil && errDispDirect.Error() != errDispSnap.Error()) {
				t.Fatalf("ReadForDisplay(%d) mismatch:\n direct = (%+v, %v)\n snap   = (%+v, %v)", n, gotDispDirect, errDispDirect, gotDispSnap, errDispSnap)
			}

			gotWorkDirect, errWorkDirect := tasks.ReadWorking(n)
			gotWorkSnap, errWorkSnap := snap.ReadWorking(n)
			if !reflect.DeepEqual(gotWorkDirect, gotWorkSnap) || (errWorkDirect == nil) != (errWorkSnap == nil) || (errWorkDirect != nil && errWorkDirect.Error() != errWorkSnap.Error()) {
				t.Fatalf("ReadWorking(%d) mismatch:\n direct = (%+v, %v)\n snap   = (%+v, %v)", n, gotWorkDirect, errWorkDirect, gotWorkSnap, errWorkSnap)
			}
		}

		// Verify exact error semantics for each failure mode.
		if _, err := tasks.Read(3); err == nil || !strings.Contains(err.Error(), "EXAMPLE-3 Deleted.md is missing from the shared checkout") {
			t.Fatalf("Read(3) = %v", err)
		}
		if _, err := tasks.Read(4); err == nil || !strings.Contains(err.Error(), "ambiguous EXAMPLE-4: EXAMPLE-4 Renamed.md is committed but missing from the shared checkout") {
			t.Fatalf("Read(4) = %v", err)
		}
		if task4, err := tasks.ReadForDisplay(4); err != nil || task4.Title != "Local" {
			t.Fatalf("ReadForDisplay(4) = (%+v, %v), want Local", task4, err)
		}
		if _, err := tasks.Read(5); err == nil || !strings.Contains(err.Error(), "expected one EXAMPLE-5 task in the shared store; found 3") {
			t.Fatalf("Read(5) = %v", err)
		}
		if _, err := tasks.Read(999); !errors.Is(err, ErrTaskNotFound) {
			t.Fatalf("Read(999) = %v, want ErrTaskNotFound", err)
		}
		if _, err := tasks.ReadWorking(2); err == nil || !strings.Contains(err.Error(), "is archived") {
			t.Fatalf("ReadWorking(2) = %v", err)
		}
		// Snapshot should have scanned only root, archive/0, and archive/1000 once each.
		if snap.workingScans != 3 || snap.committedScans != 3 {
			t.Fatalf("snapshot scans = (working=%d, committed=%d), want (3, 3)", snap.workingScans, snap.committedScans)
		}
	})

	t.Run("prospective-duplicates-nonregular-and-obstructions", func(t *testing.T) {
		t.Parallel()
		repo := emptyRepository(t)
		writeBlob := func(body string) git.ID {
			id, err := repo.WriteBlob([]byte(body))
			if err != nil {
				t.Fatal(err)
			}
			return id
		}
		writeTree := func(entries ...git.TreeEntry) git.ID {
			id, err := repo.WriteTree(entries)
			if err != nil {
				t.Fatal(err)
			}
			return id
		}
		b1 := writeBlob("# EXAMPLE-1: Root\n\nStatus: open\n")
		b2 := writeBlob("# EXAMPLE-2: Archived\n\nStatus: merged\n")
		b3 := writeBlob("# EXAMPLE-3: Dup\n\nStatus: open\n")
		bSym := writeBlob("EXAMPLE-1 Root.md")

		bucket0 := writeTree(
			git.TreeEntry{Name: "EXAMPLE-2 Archived.md", ID: b2, Mode: 0100644},
			git.TreeEntry{Name: "EXAMPLE-3 Dup.md", ID: b3, Mode: 0100644},
		)
		archiveTree := writeTree(
			git.TreeEntry{Name: "0", ID: bucket0, Mode: 0040000},
			git.TreeEntry{Name: "1000", ID: b1, Mode: 0100644}, // obstructed bucket
		)
		rootTree := writeTree(
			git.TreeEntry{Name: "EXAMPLE-1 Root.md", ID: b1, Mode: 0100644},
			git.TreeEntry{Name: "EXAMPLE-3 Dup.md", ID: b3, Mode: 0100644},
			git.TreeEntry{Name: "EXAMPLE-4 Link.md", ID: bSym, Mode: 0120000},
			git.TreeEntry{Name: "archive", ID: archiveTree, Mode: 0040000},
		)
		commit, err := repo.WriteCommit(rootTree, nil, signature, signature, "seed\n")
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, repo, Branch, commit, git.ID{})

		tasks, err := Inspect(repo, "EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		defer tasks.Close()
		if !tasks.Prospective() {
			t.Fatal("expected prospective store")
		}
		head, err := tasks.Head()
		if err != nil {
			t.Fatal(err)
		}
		snap := tasks.TicketSnapshot(head.ID)

		for _, n := range []int{1, 2, 3, 4, 999, 1001} {
			gotDirect, errDirect := tasks.Read(n)
			gotSnap, errSnap := snap.Read(n)
			if !reflect.DeepEqual(gotDirect, gotSnap) || (errDirect == nil) != (errSnap == nil) || (errDirect != nil && errDirect.Error() != errSnap.Error()) {
				t.Fatalf("prospective Read(%d) mismatch:\n direct = (%+v, %v)\n snap   = (%+v, %v)", n, gotDirect, errDirect, gotSnap, errSnap)
			}
		}
		if _, err := tasks.Read(3); err == nil || !strings.Contains(err.Error(), "found 2") {
			t.Fatalf("prospective Read(3) = %v, want found 2", err)
		}
		if _, err := tasks.Read(4); err == nil || !strings.Contains(err.Error(), "task must be a regular file") {
			t.Fatalf("prospective Read(4) = %v, want regular file error", err)
		}
		if _, err := tasks.Read(1001); err == nil || !strings.Contains(err.Error(), `expected a directory in the committed tree: "archive/1000"`) {
			t.Fatalf("prospective Read(1001) = %v, want obstructed bucket error", err)
		}

		// Obstructed top-level archive in committed tree.
		obstructedTree := writeTree(
			git.TreeEntry{Name: "EXAMPLE-1 Root.md", ID: b1, Mode: 0100644},
			git.TreeEntry{Name: "archive", ID: b1, Mode: 0100644},
		)
		obsCommit, err := repo.WriteCommit(obstructedTree, []git.ID{commit}, signature, signature, "obstruct archive\n")
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, repo, Branch, obsCommit, commit)
		obsTasks, err := Inspect(repo, "EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		defer obsTasks.Close()
		if _, err := obsTasks.Read(1); err == nil || !strings.Contains(err.Error(), "archive directory is obstructed in tasks: archive") {
			t.Fatalf("obstructed archive Read(1) = %v", err)
		}
		// ReadLatest ignores archive, so it still succeeds despite obstructed archive.
		if latest, err := obsTasks.ReadLatest(); err != nil || latest.Number != 1 {
			t.Fatalf("obstructed archive ReadLatest() = (%+v, %v), want EXAMPLE-1", latest, err)
		}
	})
}

func TestCheckCleanBatchParityAndIsolation(t *testing.T) {
	t.Parallel()
	repo := emptyRepository(t)
	for key, value := range map[string]string{"user.name": signature.Name, "user.email": signature.Email} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	gittest.SeedLocalTasks(t, repo, "")

	var tasksPath, tasksGitDir string
	withSession(t, repo, func(session *Session) {
		opened, err := session.Ensure()
		if err != nil {
			t.Fatal(err)
		}
		tasksPath = opened.Path
		tasksGitDir = opened.Paths.GitDir
		opened.Close()

		files := map[string][]byte{
			"EXAMPLE-1 Clean.md":         []byte("# EXAMPLE-1: Clean\n\nStatus: open\n"),
			"EXAMPLE-2 Dirty.md":         []byte("# EXAMPLE-2: Dirty\n\nStatus: open\n"),
			"EXAMPLE-3 Staged.md":        []byte("# EXAMPLE-3: Staged\n\nStatus: open\n"),
			"EXAMPLE-4 AssumeValid.md":   []byte("# EXAMPLE-4: AssumeValid\n\nStatus: open\n"),
			"EXAMPLE-5 SkipWorktree.md":  []byte("# EXAMPLE-5: SkipWorktree\n\nStatus: open\n"),
			"EXAMPLE-6 ArchivedClean.md": []byte("# EXAMPLE-6: ArchivedClean\n\nStatus: merged\n"),
			"EXAMPLE-7 ArchivedDirty.md": []byte("# EXAMPLE-7: ArchivedDirty\n\nStatus: merged\n"),
			"EXAMPLE-8 Filtered.md":      []byte("# EXAMPLE-8: Filtered\n\nStatus: open\n"),
			"EXAMPLE-99 Unrelated.md":    []byte("# EXAMPLE-99: Unrelated\n\nStatus: open\n"),
		}
		if _, err := session.CommitFiles(files, CommitOptions{Signature: signature, Message: "seed"}); err != nil {
			t.Fatal(err)
		}
		if _, err := session.MoveTasks("EXAMPLE", []int{6, 7}, true); err != nil {
			t.Fatal(err)
		}
	})

	tasks, err := Inspect(repo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()

	// Create diverse working-tree and index states.
	testutil.WriteFile(t, filepath.Join(tasksPath, "EXAMPLE-2 Dirty.md"), []byte("# EXAMPLE-2: Dirty\n\nStatus: active\n"))
	testutil.WriteFile(t, filepath.Join(tasksPath, "EXAMPLE-3 Staged.md"), []byte("# EXAMPLE-3: Staged\n\nStatus: active\n"))
	gittest.StageFiles(t, tasks.Repository, "EXAMPLE-3 Staged.md")
	gittest.SetAssumeValid(t, tasks.Repository, "EXAMPLE-4 AssumeValid.md", true)
	gittest.SetSkipWorktree(t, tasks.Repository, "EXAMPLE-5 SkipWorktree.md", true)
	testutil.WriteFile(t, filepath.Join(tasksPath, "archive", "0", "EXAMPLE-7 ArchivedDirty.md"), []byte("# EXAMPLE-7: ArchivedDirty\n\nStatus: closed\n"))
	testutil.WriteFile(t, filepath.Join(tasksPath, "EXAMPLE-10 Untracked.md"), []byte("# EXAMPLE-10: Untracked\n\nStatus: open\n"))
	testutil.WriteFile(t, filepath.Join(tasksPath, ".gitignore"), []byte("EXAMPLE-11 Ignored.md\n"))
	testutil.WriteFile(t, filepath.Join(tasksPath, "EXAMPLE-11 Ignored.md"), []byte("# EXAMPLE-11: Ignored\n\nStatus: open\n"))
	// Dirty unrelated ticket must not affect selected paths.
	testutil.WriteFile(t, filepath.Join(tasksPath, "EXAMPLE-99 Unrelated.md"), []byte("# EXAMPLE-99: Unrelated\n\nStatus: blocked\n"))

	// Unreadable directory under storage/ must not break CheckClean.
	storageHidden := filepath.Join(tasksPath, "storage", "EXAMPLE-1", "hidden")
	if err := os.MkdirAll(storageHidden, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Chmod(storageHidden, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(storageHidden, 0700) })

	selected := []string{
		"EXAMPLE-1 Clean.md",
		"EXAMPLE-2 Dirty.md",
		"EXAMPLE-3 Staged.md",
		"EXAMPLE-4 AssumeValid.md",
		"EXAMPLE-5 SkipWorktree.md",
		"archive/0/EXAMPLE-6 ArchivedClean.md",
		"archive/0/EXAMPLE-7 ArchivedDirty.md",
		"EXAMPLE-8 Filtered.md",
		"EXAMPLE-10 Untracked.md",
		"EXAMPLE-11 Ignored.md",
	}

	assertParity := func(label string) {
		t.Helper()
		batch := tasks.CheckClean(selected)
		for _, path := range selected {
			want := tasks.RequireClean(path)
			got := batch[path]
			if (got == nil) != (want == nil) || (want != nil && got.Error() != want.Error()) {
				t.Fatalf("%s path %q: CheckClean=%v, RequireClean=%v", label, path, got, want)
			}
		}
	}

	assertParity("without-filter")
	if err := tasks.CheckClean(selected)["EXAMPLE-1 Clean.md"]; err != nil {
		t.Fatalf("clean root ticket rejected: %v", err)
	}
	if err := tasks.CheckClean(selected)["archive/0/EXAMPLE-6 ArchivedClean.md"]; err != nil {
		t.Fatalf("clean archived ticket rejected: %v", err)
	}

	// External filter on EXAMPLE-8 isolates the validation error to EXAMPLE-8
	// without failing clean paths or altering dirty/flagged errors on others.
	attrPath := filepath.Join(tasksPath, ".gitattributes")
	testutil.WriteFile(t, attrPath, []byte("EXAMPLE-8* filter=custom\n"))
	if err := repo.SetLocalConfig("filter.custom.clean", "never-run"); err != nil {
		t.Fatal(err)
	}
	assertParity("with-external-filter")
	if err := tasks.CheckClean(selected)["EXAMPLE-8 Filtered.md"]; err == nil || !strings.Contains(err.Error(), "external filter") {
		t.Fatalf("expected external filter error on EXAMPLE-8, got %v", err)
	}
	if err := tasks.CheckClean(selected)["EXAMPLE-1 Clean.md"]; err != nil {
		t.Fatalf("clean ticket affected by sibling filter error: %v", err)
	}

	// Operation marker (MERGE_HEAD) fails all non-filter-rejected paths while
	// preserving filter error precedence on EXAMPLE-8.
	mergeHead := filepath.Join(tasksGitDir, "MERGE_HEAD")
	head, err := tasks.Head()
	if err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, mergeHead, []byte(head.ID.String()+"\n"))
	assertParity("with-merge-head")
	if err := os.Remove(mergeHead); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(attrPath); err != nil {
		t.Fatal(err)
	}

	// Prospective store CheckClean isolates external filter to the affected path.
	prospRepo := emptyRepository(t)
	if err := prospRepo.SetLocalConfig("filter.custom.clean", "never-run"); err != nil {
		t.Fatal(err)
	}
	seed := gittest.SeedLocalTasks(t, prospRepo, "")
	bClean, err := prospRepo.WriteBlob([]byte("# EXAMPLE-1: Clean\n\nStatus: open\n"))
	if err != nil {
		t.Fatal(err)
	}
	bFilt, err := prospRepo.WriteBlob([]byte("# EXAMPLE-2: Filtered\n\nStatus: open\n"))
	if err != nil {
		t.Fatal(err)
	}
	bAttr, err := prospRepo.WriteBlob([]byte("EXAMPLE-2* filter=custom\n"))
	if err != nil {
		t.Fatal(err)
	}
	tree, err := prospRepo.EditTree(seed, []git.TreeEdit{
		{Path: "EXAMPLE-1 Clean.md", ID: bClean, Mode: 0100644},
		{Path: "EXAMPLE-2 Filtered.md", ID: bFilt, Mode: 0100644},
		{Path: ".gitattributes", ID: bAttr, Mode: 0100644},
	})
	if err != nil {
		t.Fatal(err)
	}
	prospCommit, err := prospRepo.WriteCommit(tree, []git.ID{seed}, signature, signature, "seed prospective\n")
	if err != nil {
		t.Fatal(err)
	}
	gittest.PublishRef(t, prospRepo, Branch, prospCommit, seed)
	prospTasks, err := Inspect(prospRepo, "EXAMPLE")
	if err != nil {
		t.Fatal(err)
	}
	defer prospTasks.Close()
	prospPaths := []string{"EXAMPLE-1 Clean.md", "EXAMPLE-2 Filtered.md"}
	prospBatch := prospTasks.CheckClean(prospPaths)
	for _, p := range prospPaths {
		want := prospTasks.RequireClean(p)
		got := prospBatch[p]
		if (got == nil) != (want == nil) || (want != nil && got.Error() != want.Error()) {
			t.Fatalf("prospective %q: CheckClean=%v, RequireClean=%v", p, got, want)
		}
	}
	if prospBatch["EXAMPLE-1 Clean.md"] != nil {
		t.Fatalf("prospective clean ticket rejected: %v", prospBatch["EXAMPLE-1 Clean.md"])
	}
	if prospBatch["EXAMPLE-2 Filtered.md"] == nil || !strings.Contains(prospBatch["EXAMPLE-2 Filtered.md"].Error(), "external filter") {
		t.Fatalf("prospective filtered ticket = %v, want external filter error", prospBatch["EXAMPLE-2 Filtered.md"])
	}
}

func TestScanSummariesMatchesScan(t *testing.T) {
	t.Parallel()

	assertParity := func(t *testing.T, label string, s Store, includeArchived bool) {
		t.Helper()
		full, fullErr := s.Scan(includeArchived)
		summary, summaryErr := s.ScanSummaries(includeArchived)
		if (fullErr == nil) != (summaryErr == nil) || (fullErr != nil && fullErr.Error() != summaryErr.Error()) {
			t.Fatalf("%s (includeArchived=%v): error mismatch:\n Scan          = %v\n ScanSummaries = %v", label, includeArchived, fullErr, summaryErr)
		}
		want := make([]Task, len(full))
		for i, task := range full {
			if task.Content == "" {
				t.Fatalf("%s (includeArchived=%v): Scan returned empty Content for %s", label, includeArchived, task.ID())
			}
			task.Content = ""
			want[i] = task
		}
		for _, task := range summary {
			if task.Content != "" {
				t.Fatalf("%s (includeArchived=%v): ScanSummaries retained Content (%d bytes) for %s", label, includeArchived, len(task.Content), task.ID())
			}
		}
		if !reflect.DeepEqual(summary, want) {
			t.Fatalf("%s (includeArchived=%v): tasks mismatch:\n got  = %+v\n want = %+v", label, includeArchived, summary, want)
		}
	}

	buildStores := func(t *testing.T, files map[string][]byte, symlinks map[string]string) (Store, Store) {
		t.Helper()
		repo, err := git.Init(filepath.Join(t.TempDir(), "repository"), "", false)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(repo.Close)

		path := t.TempDir()
		var edits []git.TreeEdit
		for rel, body := range files {
			fullPath := filepath.Join(path, filepath.FromSlash(rel))
			if err := os.MkdirAll(filepath.Dir(fullPath), 0700); err != nil {
				t.Fatal(err)
			}
			testutil.WriteFile(t, fullPath, body)
			blob, err := repo.WriteBlob(body)
			if err != nil {
				t.Fatal(err)
			}
			edits = append(edits, git.TreeEdit{Path: rel, ID: blob, Mode: 0100644})
		}
		for rel, target := range symlinks {
			fullPath := filepath.Join(path, filepath.FromSlash(rel))
			if err := os.MkdirAll(filepath.Dir(fullPath), 0700); err != nil {
				t.Fatal(err)
			}
			if err := os.Symlink(target, fullPath); err != nil {
				t.Fatal(err)
			}
			blob, err := repo.WriteBlob([]byte(target))
			if err != nil {
				t.Fatal(err)
			}
			edits = append(edits, git.TreeEdit{Path: rel, ID: blob, Mode: 0120000})
		}
		emptyTree, err := repo.WriteTree(nil)
		if err != nil {
			t.Fatal(err)
		}
		emptyCommit, err := repo.WriteCommit(emptyTree, nil, signature, signature, "init\n")
		if err != nil {
			t.Fatal(err)
		}
		tree, err := repo.EditTree(emptyCommit, edits)
		if err != nil {
			t.Fatal(err)
		}
		revision, err := repo.WriteCommit(tree, []git.ID{emptyCommit}, signature, signature, "seed\n")
		if err != nil {
			t.Fatal(err)
		}
		checkout := Store{Prefix: "EXAMPLE", Path: path, Repository: repo}
		prospective := Store{Prefix: "EXAMPLE", Path: path, Repository: repo, prospective: true, revision: revision}
		return checkout, prospective
	}

	t.Run("valid-records", func(t *testing.T) {
		t.Parallel()
		largeBody := strings.Repeat("Detailed markdown body line.\n", 2048)
		files := map[string][]byte{
			".gitignore":              []byte("ignored\n"),
			"EXAMPLE-1 Large body.md": []byte("# EXAMPLE-1: Large body\n\nStatus: open\nTopic: feat/summaries\n\n## Description\n\n" + largeBody),
			"EXAMPLE-2 Move docs\u2215adr\u2215 to docs\u2215adrs\u2215.md": []byte("# EXAMPLE-2: Move docs/adr/ to docs/adrs/\n\nStatus: active\n\n## Description\n\nSlash title.\n"),
			"EXAMPLE-3 CRLF no body.md":                                     []byte("# EXAMPLE-3: CRLF no body\r\n\r\nStatus: blocked\r\n"),
			"EXAMPLE-4 Fenced conflict.md":                                  []byte("# EXAMPLE-4: Fenced conflict\n\nStatus: done\n\n## Description\n\n```text\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n```\n"),
			"archive/0/EXAMPLE-5 Archived zero.md":                          []byte("# EXAMPLE-5: Archived zero\n\nStatus: merged\n\n## Description\n\n" + largeBody),
			"archive/1000/EXAMPLE-1001 Archived thousand.md":                []byte("# EXAMPLE-1001: Archived thousand\n\nStatus: closed\n\n## Description\n\nDone.\n"),
		}
		checkout, prospective := buildStores(t, files, nil)
		for _, mode := range []struct {
			name  string
			store Store
		}{{"checkout", checkout}, {"prospective", prospective}} {
			for _, includeArchived := range []bool{false, true} {
				assertParity(t, mode.name, mode.store, includeArchived)
			}
			gotActive, err := mode.store.ScanSummaries(false)
			if err != nil || len(gotActive) != 4 {
				t.Fatalf("%s ScanSummaries(false) = (%d tasks, %v); want 4 tasks", mode.name, len(gotActive), err)
			}
			gotAll, err := mode.store.ScanSummaries(true)
			if err != nil || len(gotAll) != 6 {
				t.Fatalf("%s ScanSummaries(true) = (%d tasks, %v); want 6 tasks", mode.name, len(gotAll), err)
			}
		}
	})

	t.Run("validation-errors-and-partial-results", func(t *testing.T) {
		t.Parallel()
		files := map[string][]byte{
			"EXAMPLE-1 Valid.md":                      []byte("# EXAMPLE-1: Valid\n\nStatus: open\n\n## Description\n\nBody.\n"),
			"EXAMPLE-2 Invalid UTF8.md":               []byte("# EXAMPLE-2: Invalid UTF8\n\nStatus: open\n\n## Description\n\n\xff\xfe\n"),
			"EXAMPLE-3 Missing heading.md":            []byte("Status: open\n\n## Description\n\nBody.\n"),
			"EXAMPLE-4 Filename mismatch.md":          []byte("# EXAMPLE-4: Different title\n\nStatus: open\n"),
			"EXAMPLE-5 Duplicate heading.md":          []byte("# EXAMPLE-5: Duplicate heading\n# EXAMPLE-5: Again\n\nStatus: open\n"),
			"EXAMPLE-6 Bad status.md":                 []byte("# EXAMPLE-6: Bad status\n\nStatus: bogus\n"),
			"EXAMPLE-7 Duplicate status.md":           []byte("# EXAMPLE-7: Duplicate status\n\nStatus: open\nStatus: active\n"),
			"EXAMPLE-8 Bad topic.md":                  []byte("# EXAMPLE-8: Bad topic\n\nStatus: open\nTopic: refs/heads/tasks\n"),
			"EXAMPLE-9 Conflict in body.md":           []byte("# EXAMPLE-9: Conflict in body\n\nStatus: open\n\n## Description\n\n<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n"),
			"EXAMPLE-10 Duplicate.md":                 []byte("# EXAMPLE-10: Duplicate\n\nStatus: open\n"),
			"unexpected.txt":                          []byte("not a ticket\n"),
			"archive/0/EXAMPLE-10 Duplicate.md":       []byte("# EXAMPLE-10: Duplicate\n\nStatus: merged\n"),
			"archive/0/EXAMPLE-1002 Wrong bucket.md":  []byte("# EXAMPLE-1002: Wrong bucket\n\nStatus: merged\n"),
			"archive/1000/EXAMPLE-1003 Valid arch.md": []byte("# EXAMPLE-1003: Valid arch\n\nStatus: merged\n\n## Description\n\nArchived.\n"),
		}
		symlinks := map[string]string{
			"EXAMPLE-11 Symlink.md": "EXAMPLE-1 Valid.md",
		}
		checkout, prospective := buildStores(t, files, symlinks)
		for _, mode := range []struct {
			name  string
			store Store
		}{{"checkout", checkout}, {"prospective", prospective}} {
			for _, includeArchived := range []bool{false, true} {
				assertParity(t, mode.name, mode.store, includeArchived)
			}
			got, err := mode.store.ScanSummaries(true)
			if err == nil {
				t.Fatalf("%s ScanSummaries(true) succeeded unexpectedly", mode.name)
			}
			for _, want := range []string{
				"task must be UTF-8",
				"missing '# EXAMPLE-3: <title>' heading",
				"does not match filename",
				"expected exactly one '# EXAMPLE-5: <title>' heading",
				"expected exactly one Status:",
				"expected at most one Topic:",
				"unresolved merge conflict markers",
				"duplicate EXAMPLE-10",
				"expected archive bucket archive/1000",
				"unexpected.txt",
				"task must be a regular file",
			} {
				if !strings.Contains(err.Error(), want) {
					t.Errorf("%s ScanSummaries(true) error missing %q:\n%v", mode.name, want, err)
				}
			}
			// Only EXAMPLE-1 and EXAMPLE-1003 are valid (EXAMPLE-10 is duplicated).
			if len(got) != 2 || got[0].Number != 1 || got[1].Number != 1003 {
				t.Fatalf("%s ScanSummaries(true) partial valid tasks = %+v; want [1, 1003]", mode.name, got)
			}
		}
	})
}
