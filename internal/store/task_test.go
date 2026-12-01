package store

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"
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
			publish(t, repo, Branch, revision, git.ID{})
			path := t.TempDir()
			mustWrite(t, filepath.Join(path, tc.filename), []byte(tc.content))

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
	mustWrite(t, filepath.Join(external, "EXAMPLE-99 External.md"), []byte("# EXAMPLE-99: External\n\nStatus: closed\n"))
	externalBucket := filepath.Join(external, "0")
	if err := os.Mkdir(externalBucket, 0700); err != nil {
		t.Fatal(err)
	}
	mustWrite(t, filepath.Join(externalBucket, "EXAMPLE-98 Archived external.md"), []byte("# EXAMPLE-98: Archived external\n\nStatus: closed\n"))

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
			mustWrite(t, filepath.Join(root, "EXAMPLE-1 Active.md"), []byte("# EXAMPLE-1: Active\n\nStatus: open\n"))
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
