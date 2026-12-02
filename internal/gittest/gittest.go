package gittest

import (
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/testutil"
)

const (
	// MainBranch is the default implementation branch reference used in fixtures.
	MainBranch = "refs/heads/main"
	// TasksBranch is the local tasks branch reference.
	TasksBranch = "refs/heads/tasks"
)

// Signature is the deterministic Git signature used by repository fixtures.
var Signature = git.Signature{
	Name:  "Task Test",
	Email: "task@example.invalid",
	When:  time.Unix(1700000000, 0).UTC(),
}

// PublishRef publishes a single reference update via repo.Prepare and fails t
// on error.
func PublishRef(t testing.TB, repo *git.Repository, name string, next, previous git.ID) {
	t.Helper()
	tx, err := repo.Prepare(name, next, map[string]git.ID{name: previous}, Signature, "fixture")
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Close()
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
}

// SeedBranch creates an initial empty commit, checks it out when repo is not
// bare, and publishes ref to point to it.
func SeedBranch(t testing.TB, repo *git.Repository, ref string) git.ID {
	t.Helper()
	empty, err := repo.WriteTree(nil)
	if err != nil {
		t.Fatal(err)
	}
	base, err := repo.WriteCommit(empty, nil, Signature, Signature, "initial\n")
	if err != nil {
		t.Fatal(err)
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	if !paths.Bare {
		if err := repo.Checkout(base, base); err != nil {
			t.Fatal(err)
		}
	}
	PublishRef(t, repo, ref, base, git.ID{})
	return base
}

// SeedMain creates an initial empty commit on refs/heads/main.
func SeedMain(t testing.TB, repo *git.Repository) git.ID {
	t.Helper()
	return SeedBranch(t, repo, MainBranch)
}

// SeedLocalTasks creates an orphan commit on refs/heads/tasks and publishes it.
// When config is non-empty, the commit tree contains .tasks.yml with that
// content; otherwise the commit tree is empty.
func SeedLocalTasks(t testing.TB, repo *git.Repository, config string) git.ID {
	t.Helper()
	var entries []git.TreeEntry
	if config != "" {
		blob, err := repo.WriteBlob([]byte(config))
		if err != nil {
			t.Fatal(err)
		}
		entries = []git.TreeEntry{{Name: ".tasks.yml", ID: blob, Mode: 0100644}}
	}
	tree, err := repo.WriteTree(entries)
	if err != nil {
		t.Fatal(err)
	}
	id, err := repo.WriteCommit(tree, nil, Signature, Signature, "orphan tasks\n")
	if err != nil {
		t.Fatal(err)
	}
	PublishRef(t, repo, TasksBranch, id, git.ID{})
	return id
}

// EditIndex applies edits to repo's index via a temporary copy and atomically
// replaces the index file.
func EditIndex(t testing.TB, repo *git.Repository, edits ...git.TreeEdit) {
	t.Helper()
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	index := filepath.Join(paths.GitDir, "index")
	pending := filepath.Join(paths.GitDir, "fixture-index")
	defer os.Remove(pending)
	testutil.WriteFile(t, pending, testutil.ReadFile(t, index))
	if err := repo.EditIndexFile(pending, git.ID{}, edits); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(pending, index); err != nil {
		t.Fatal(err)
	}
}

// StageFiles hashes regular worktree files and stages them in repo's index
// without checking out or disturbing other index entries.
func StageFiles(t testing.TB, repo *git.Repository, names ...string) {
	t.Helper()
	if len(names) == 0 {
		return
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	var edits []git.TreeEdit
	for _, name := range names {
		gitPath := filepath.ToSlash(name)
		path := filepath.Join(paths.WorkDir, filepath.FromSlash(gitPath))
		info, err := os.Lstat(path)
		if err != nil {
			t.Fatal(err)
		}
		if !info.Mode().IsRegular() {
			t.Fatalf("expected regular file to stage: %s", path)
		}
		mode := uint32(0100644)
		if info.Mode()&0100 != 0 {
			mode = 0100755
		}
		blob, err := repo.WriteWorktreeBlob(gitPath, testutil.ReadFile(t, path))
		if err != nil {
			t.Fatal(err)
		}
		edits = append(edits, git.TreeEdit{Path: gitPath, ID: blob, Mode: mode})
	}
	EditIndex(t, repo, edits...)
}

// UnstageFile removes name from repo's index.
func UnstageFile(t testing.TB, repo *git.Repository, name string) {
	t.Helper()
	EditIndex(t, repo, git.TreeEdit{Path: filepath.ToSlash(name)})
}

// ResetIndexEntry resets name's index entry to match HEAD without modifying
// the working-tree file.
func ResetIndexEntry(t testing.TB, repo *git.Repository, name string) {
	t.Helper()
	head, err := repo.Head()
	if err != nil {
		t.Fatal(err)
	}
	gitPath := filepath.ToSlash(name)
	entry, err := repo.Entry(head.ID, gitPath)
	if err != nil {
		t.Fatal(err)
	}
	EditIndex(t, repo, git.TreeEdit{Path: gitPath, ID: entry.ID, Mode: entry.Mode})
}

// RestoreFile restores both the working-tree file and index entry for name to
// match HEAD.
func RestoreFile(t testing.TB, repo *git.Repository, name string) {
	t.Helper()
	head, err := repo.Head()
	if err != nil {
		t.Fatal(err)
	}
	gitPath := filepath.ToSlash(name)
	entry, err := repo.Entry(head.ID, gitPath)
	if err != nil {
		t.Fatal(err)
	}
	data, err := repo.Blob(entry.ID)
	if err != nil {
		t.Fatal(err)
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(paths.WorkDir, filepath.FromSlash(gitPath)), data)
	EditIndex(t, repo, git.TreeEdit{Path: gitPath, ID: entry.ID, Mode: entry.Mode})
}

// DetachHead writes repo's current HEAD commit ID directly into HEAD.
func DetachHead(t testing.TB, repo *git.Repository) {
	t.Helper()
	head, err := repo.Head()
	if err != nil {
		t.Fatal(err)
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(paths.GitDir, "HEAD"), []byte(head.ID.String()+"\n"))
}
