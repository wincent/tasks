package gittest

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/testutil"
)

func TestMain(m *testing.M) {
	os.Exit(testutil.RunWithIsolatedHome(m.Run))
}

func TestSeedAndIndexHelpers(t *testing.T) {
	t.Parallel()
	root := filepath.Join(testutil.TempDir(t), "repo")
	repo, err := git.Init(root, "", false)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)

	mainID := SeedMain(t, repo)
	head, err := repo.Head()
	if err != nil || head.Branch != MainBranch || head.ID != mainID {
		t.Fatalf("Head = %+v, %v; want %s at %s", head, err, MainBranch, mainID)
	}

	tasksID := SeedLocalTasks(t, repo, "prefix: DEMO\n")
	ref, err := repo.Reference(TasksBranch)
	if err != nil || ref.ID != tasksID {
		t.Fatalf("tasks ref = %+v, %v; want %s", ref, err, tasksID)
	}
	entry, err := repo.Entry(tasksID, ".tasks.yml")
	if err != nil {
		t.Fatalf("missing .tasks.yml: %v", err)
	}
	blob, err := repo.Blob(entry.ID)
	if err != nil || string(blob) != "prefix: DEMO\n" {
		t.Fatalf(".tasks.yml = %q, %v", blob, err)
	}

	// Stage, commit, modify, reset index, restore file, unstage, and detach.
	filePath := filepath.Join(root, "file.txt")
	testutil.WriteFile(t, filePath, []byte("v1\n"))
	StageFiles(t, repo, "file.txt")
	tree, err := repo.IndexTree()
	if err != nil {
		t.Fatal(err)
	}
	v1, err := repo.WriteCommit(tree, []git.ID{mainID}, Signature, Signature, "add file\n")
	if err != nil {
		t.Fatal(err)
	}
	PublishRef(t, repo, MainBranch, v1, mainID)

	testutil.WriteFile(t, filePath, []byte("v2\n"))
	StageFiles(t, repo, "file.txt")
	ResetIndexEntry(t, repo, "file.txt")
	if got := string(testutil.ReadFile(t, filePath)); got != "v2\n" {
		t.Fatalf("ResetIndexEntry overwrote worktree: %q", got)
	}
	RestoreFile(t, repo, "file.txt")
	if got := string(testutil.ReadFile(t, filePath)); got != "v1\n" {
		t.Fatalf("RestoreFile worktree = %q, want v1\\n", got)
	}

	UnstageFile(t, repo, "file.txt")
	entries, err := repo.IndexEntries()
	if err != nil || len(entries) != 0 {
		t.Fatalf("IndexEntries after UnstageFile = %+v, %v", entries, err)
	}

	DetachHead(t, repo)
	head, err = repo.Head()
	if err != nil || head.Branch != "" || head.ID != v1 {
		t.Fatalf("Head after DetachHead = %+v, %v; want detached at %s", head, err, v1)
	}
}
