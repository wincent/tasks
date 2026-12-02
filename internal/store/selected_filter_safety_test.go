package store

import (
	"context"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/testutil"
)

func snapshotWithoutLockDirMtime(t *testing.T, tasks *Store) map[string]testutil.TreeEntry {
	t.Helper()
	snap := testutil.SnapshotTree(t, tasks.Paths.CommonDir, tasks.Path)
	// CommitFiles acquires and removes index.lock in tasks.Paths.GitDir
	// before preflight validation, bumping that directory's mtime.
	if entry, ok := snap[tasks.Paths.GitDir]; ok {
		entry.Modified = 0
		snap[tasks.Paths.GitDir] = entry
	}
	return snap
}

func TestSelectedFilterCommitPreflightsEntireSelection(t *testing.T) {
	t.Parallel()
	for _, command := range []string{"clean", "process"} {
		t.Run(command, func(t *testing.T) {
			t.Parallel()
			repo, tasks, _ := fixture(t)
			session, err := Begin(context.Background(), repo)
			if err != nil {
				t.Fatal(err)
			}
			defer session.Close()
			testutil.WriteFile(t, filepath.Join(tasks.Path, ".gitattributes"), []byte("EXAMPLE-2* filter=custom\n"))
			if err := repo.SetLocalConfig("filter.custom."+command, "never-execute-this"); err != nil {
				t.Fatal(err)
			}
			before := snapshotWithoutLockDirMtime(t, tasks)
			_, err = session.CommitFiles(map[string][]byte{
				"EXAMPLE-1 Allowed.md":  []byte("must not write even this first blob\n"),
				"EXAMPLE-2 Filtered.md": []byte("must not bypass filter\n"),
			}, options())
			if err == nil || !strings.Contains(err.Error(), "external filter") || !strings.Contains(err.Error(), "EXAMPLE-2 Filtered.md") {
				t.Fatalf("expected selected-filter refusal: %v", err)
			}
			if !reflect.DeepEqual(before, snapshotWithoutLockDirMtime(t, tasks)) {
				t.Fatal("refusal changed objects, index, refs, metadata or worktree content")
			}
		})
	}
}

func TestSelectedContentPreflightDoesNotWriteEarlierBlobs(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct{ name, attribute, content, diagnostic string }{
		{"encoding", "working-tree-encoding=UTF-16", "missing BOM", "BOM"},
		{"line-endings", "text eol=lf", "first\r\nsecond\n", "LF"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, tasks, _ := fixture(t)
			session, err := Begin(context.Background(), repo)
			if err != nil {
				t.Fatal(err)
			}
			defer session.Close()
			testutil.WriteFile(t, filepath.Join(tasks.Path, ".gitattributes"), []byte("EXAMPLE-2* "+tc.attribute+"\n"))
			for key, value := range map[string]string{"core.autocrlf": "false", "core.safecrlf": "true"} {
				if err := repo.SetLocalConfig(key, value); err != nil {
					t.Fatal(err)
				}
			}
			before := snapshotWithoutLockDirMtime(t, tasks)
			_, err = session.CommitFiles(map[string][]byte{
				"EXAMPLE-1 Allowed.md": []byte("must not persist this earlier valid blob\n"),
				"EXAMPLE-2 Invalid.md": []byte(tc.content),
			}, options())
			if err == nil || !strings.Contains(err.Error(), tc.diagnostic) || !strings.Contains(err.Error(), "EXAMPLE-2 Invalid.md") {
				t.Fatalf("expected complete-selection conversion refusal: %v", err)
			}
			if !reflect.DeepEqual(before, snapshotWithoutLockDirMtime(t, tasks)) {
				t.Fatal("invalid later content changed objects, index, refs, metadata or worktree")
			}
		})
	}
}

func TestSelectedFilterCommitCleansCRLFAndPreservesUnrelatedStaging(t *testing.T) {
	t.Parallel()
	repo, tasks, _ := fixture(t)
	ctx := context.Background()
	name := "EXAMPLE-1 Native.md"
	if _, err := commitTestFiles(ctx, repo, map[string][]byte{name: []byte("before\n"), "large.bin": []byte("pointer\n")}, options()); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(tasks.Path, ".gitattributes"), []byte("*.md text eol=crlf\nlarge.bin filter=lfs\n"))
	for _, command := range []string{"clean", "smudge", "process"} {
		if err := repo.SetLocalConfig("filter.lfs."+command, "never-execute-this"); err != nil {
			t.Fatal(err)
		}
	}
	staged, err := repo.WriteBlob([]byte("staged pointer\n"))
	if err != nil {
		t.Fatal(err)
	}
	gittest.EditIndex(t, tasks.Repository, git.TreeEdit{Path: "large.bin", ID: staged, Mode: 0100755})
	testutil.WriteFile(t, filepath.Join(tasks.Path, "large.bin"), []byte("unrelated manual content\n"))
	content := []byte("native\r\nline endings\r\n")
	revision, err := commitTestFiles(ctx, repo, map[string][]byte{name: content}, options())
	if err != nil {
		t.Fatal(err)
	}
	entries, err := tasks.Repository.IndexEntries()
	if err != nil || len(entries) != 2 {
		t.Fatalf("index: %+v %v", entries, err)
	}
	if entries[1].Path != "large.bin" || entries[1].ID != staged || entries[1].Mode != 0100755 {
		t.Fatalf("unrelated staging changed: %+v", entries)
	}
	data, err := repo.Blob(entries[0].ID)
	if err != nil || string(data) != "native\nline endings\n" {
		t.Fatalf("selected index blob was not cleaned: %q %v", data, err)
	}
	tree, err := repo.Tree(revision)
	if err != nil || len(tree) != 2 || tree[0].ID != entries[0].ID {
		t.Fatalf("committed tree differs from cleaned index: %+v %v", tree, err)
	}
	if got := string(testutil.ReadFile(t, filepath.Join(tasks.Path, name))); got != string(content) {
		t.Fatalf("worktree CRLF bytes changed: %q", got)
	}
	if got := string(testutil.ReadFile(t, filepath.Join(tasks.Path, "large.bin"))); got != "unrelated manual content\n" {
		t.Fatalf("unrelated content changed: %q", got)
	}
	if err := tasks.RequireClean(name); err != nil {
		t.Fatalf("native CRLF commit left selected file dirty: %v", err)
	}
}

func TestArchiveMovePreflightRejectsFiltersAndEncodingsWithoutWrites(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name       string
		content    string
		attributes string
		config     map[string]string
		wantErr    []string
	}{
		{
			name:       "external-clean-filter",
			content:    "# EXAMPLE-1001: Bucket\n\nStatus: merged\n",
			attributes: "archive/1000/* filter=custom\n",
			config:     map[string]string{"filter.custom.clean": "never-execute-this"},
			wantErr:    []string{"external filter", "archive/1000/EXAMPLE-1001 Bucket.md"},
		},
		{
			name:       "external-process-filter",
			content:    "# EXAMPLE-1001: Bucket\n\nStatus: merged\n",
			attributes: "archive/1000/* filter=custom\n",
			config:     map[string]string{"filter.custom.process": "never-execute-this"},
			wantErr:    []string{"external filter", "archive/1000/EXAMPLE-1001 Bucket.md"},
		},
		{
			name:       "working-tree-encoding",
			content:    "# EXAMPLE-1001: Bucket\n\nStatus: merged\n",
			attributes: "archive/1000/* working-tree-encoding=UTF-16\n",
			wantErr:    []string{"BOM", "archive/1000/EXAMPLE-1001 Bucket.md"},
		},
		{
			name:       "safecrlf-line-endings",
			content:    "# EXAMPLE-1001: Bucket\r\n\nStatus: merged\n",
			attributes: "archive/1000/* text eol=lf\n",
			config:     map[string]string{"core.autocrlf": "false", "core.safecrlf": "true"},
			wantErr:    []string{"LF", "archive/1000/EXAMPLE-1001 Bucket.md"},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, tasks, _ := fixture(t)
			for key, value := range map[string]string{"user.name": signature.Name, "user.email": signature.Email} {
				if err := repo.SetLocalConfig(key, value); err != nil {
					t.Fatal(err)
				}
			}
			if _, err := commitTestFiles(context.Background(), repo, map[string][]byte{
				"EXAMPLE-1 First.md":     []byte("# EXAMPLE-1: First\n\nStatus: merged\n"),
				"EXAMPLE-1001 Bucket.md": []byte(tc.content),
			}, options()); err != nil {
				t.Fatal(err)
			}
			testutil.WriteFile(t, filepath.Join(tasks.Path, ".gitattributes"), []byte(tc.attributes))
			for key, value := range tc.config {
				if err := repo.SetLocalConfig(key, value); err != nil {
					t.Fatal(err)
				}
			}
			session, err := Begin(context.Background(), repo)
			if err != nil {
				t.Fatal(err)
			}
			defer session.Close()

			before := snapshotWithoutLockDirMtime(t, tasks)
			_, err = session.MoveTasks("EXAMPLE", []int{1, 1001}, true)
			if err == nil {
				t.Fatal("expected archive move preflight rejection")
			}
			for _, want := range tc.wantErr {
				if !strings.Contains(err.Error(), want) {
					t.Fatalf("archive move error = %v, want substring %q", err, want)
				}
			}
			if !reflect.DeepEqual(before, snapshotWithoutLockDirMtime(t, tasks)) {
				t.Fatal("rejected archive move changed objects, index, refs, metadata or worktree")
			}
		})
	}
}

func TestRenameTaskPreflightRejectsFiltersAndEncodingsWithoutWrites(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name       string
		attributes string
		config     map[string]string
		newContent string
		wantErr    []string
	}{
		{
			name:       "external-clean-filter",
			attributes: "*New.md filter=custom\n",
			config:     map[string]string{"filter.custom.clean": "never-execute-this"},
			newContent: "# EXAMPLE-1: New\n\nStatus: open\n",
			wantErr:    []string{"external filter", "EXAMPLE-1 New.md"},
		},
		{
			name:       "external-process-filter",
			attributes: "*New.md filter=custom\n",
			config:     map[string]string{"filter.custom.process": "never-execute-this"},
			newContent: "# EXAMPLE-1: New\n\nStatus: open\n",
			wantErr:    []string{"external filter", "EXAMPLE-1 New.md"},
		},
		{
			name:       "working-tree-encoding",
			attributes: "*New.md working-tree-encoding=UTF-16\n",
			newContent: "# EXAMPLE-1: New\n\nStatus: open\n",
			wantErr:    []string{"BOM", "EXAMPLE-1 New.md"},
		},
		{
			name:       "safecrlf-line-endings",
			attributes: "*New.md text eol=lf\n",
			config:     map[string]string{"core.autocrlf": "false", "core.safecrlf": "true"},
			newContent: "# EXAMPLE-1: New\r\n\nStatus: open\n",
			wantErr:    []string{"LF", "EXAMPLE-1 New.md"},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, tasks, _ := fixture(t)
			for key, value := range map[string]string{"user.name": signature.Name, "user.email": signature.Email} {
				if err := repo.SetLocalConfig(key, value); err != nil {
					t.Fatal(err)
				}
			}
			if _, err := commitTestFiles(context.Background(), repo, map[string][]byte{
				"EXAMPLE-1 Old.md": []byte("# EXAMPLE-1: Old\n\nStatus: open\n"),
			}, options()); err != nil {
				t.Fatal(err)
			}
			testutil.WriteFile(t, filepath.Join(tasks.Path, ".gitattributes"), []byte(tc.attributes))
			for key, value := range tc.config {
				if err := repo.SetLocalConfig(key, value); err != nil {
					t.Fatal(err)
				}
			}
			session, err := Begin(context.Background(), repo)
			if err != nil {
				t.Fatal(err)
			}
			defer session.Close()
			preview, err := session.Preview("EXAMPLE")
			if err != nil {
				t.Fatal(err)
			}
			defer preview.Close()
			head, err := preview.Head()
			if err != nil {
				t.Fatal(err)
			}
			task, err := preview.ReadWorking(1)
			if err != nil {
				t.Fatal(err)
			}

			before := snapshotWithoutLockDirMtime(t, tasks)
			_, err = session.RenameTask(preview, head.ID, task, "EXAMPLE-1 New.md", []byte(tc.newContent), "chore: edit EXAMPLE-1")
			if err == nil {
				t.Fatal("expected task rename preflight rejection")
			}
			for _, want := range tc.wantErr {
				if !strings.Contains(err.Error(), want) {
					t.Fatalf("rename error = %v, want substring %q", err, want)
				}
			}
			if !reflect.DeepEqual(before, snapshotWithoutLockDirMtime(t, tasks)) {
				t.Fatal("rejected task rename changed objects, index, refs, metadata or worktree")
			}
		})
	}
}
