package gittest

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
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
	ref, err := repo.Reference(tasksBranch)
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

func TestIndexFlagHelpersAndGitInterop(t *testing.T) {
	t.Parallel()
	root := filepath.Join(testutil.TempDir(t), "repo")
	repo, err := git.Init(root, "", false)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)

	mainID := SeedMain(t, repo)
	testutil.WriteFile(t, filepath.Join(root, "a.txt"), []byte("a\n"))
	testutil.WriteFile(t, filepath.Join(root, "b.txt"), []byte("b\n"))
	StageFiles(t, repo, "a.txt", "b.txt")
	tree, err := repo.IndexTree()
	if err != nil {
		t.Fatal(err)
	}
	tip, err := repo.WriteCommit(tree, []git.ID{mainID}, Signature, Signature, "seed\n")
	if err != nil {
		t.Fatal(err)
	}
	PublishRef(t, repo, MainBranch, tip, mainID)

	SetAssumeValid(t, repo, "a.txt", true)
	SetSkipWorktree(t, repo, "b.txt", true)
	changes, audit, err := repo.StatusAndIndexAudit(false)
	if err != nil {
		t.Fatal(err)
	}
	if len(changes) != 0 || !audit.HasAssumeValid || audit.AssumeValidPath != "a.txt" || !audit.HasSkipWorktree {
		t.Fatalf("StatusAndIndexAudit = changes=%+v audit=%+v, want clean with assume-valid on a.txt and skip-worktree", changes, audit)
	}
	if got := testutil.RunGit(t, root, "ls-files", "-v"); got != "h a.txt\nS b.txt" {
		t.Fatalf("git ls-files -v = %q, want %q", got, "h a.txt\nS b.txt")
	}

	SetAssumeValid(t, repo, "a.txt", false)
	SetSkipWorktree(t, repo, "b.txt", false)
	changes, audit, err = repo.StatusAndIndexAudit(false)
	if err != nil {
		t.Fatal(err)
	}
	if len(changes) != 0 || audit != (git.IndexAudit{}) {
		t.Fatalf("StatusAndIndexAudit after clearing flags = changes=%+v audit=%+v, want empty", changes, audit)
	}

	// Verify real `git update-index` produces the same flags observed by StatusAndIndexAudit.
	testutil.RunGit(t, root, "update-index", "--assume-unchanged", "a.txt")
	testutil.RunGit(t, root, "update-index", "--skip-worktree", "b.txt")
	changes, audit, err = repo.StatusAndIndexAudit(false)
	if err != nil {
		t.Fatal(err)
	}
	if len(changes) != 0 || !audit.HasAssumeValid || audit.AssumeValidPath != "a.txt" || !audit.HasSkipWorktree {
		t.Fatalf("StatusAndIndexAudit after git update-index = changes=%+v audit=%+v, want clean with assume-valid on a.txt and skip-worktree", changes, audit)
	}
}

func TestPackRefs(t *testing.T) {
	t.Parallel()
	root := filepath.Join(testutil.TempDir(t), "repo")
	repo, err := git.Init(root, "", false)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)

	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}

	mainID := SeedMain(t, repo)
	tasksID := SeedLocalTasks(t, repo, "")
	tree, err := repo.WriteTree(nil)
	if err != nil {
		t.Fatal(err)
	}
	secondID, err := repo.WriteCommit(tree, []git.ID{mainID}, Signature, Signature, "second\n")
	if err != nil {
		t.Fatal(err)
	}

	PublishRef(t, repo, "refs/heads/topic/sub", secondID, git.ID{})
	if err := os.MkdirAll(filepath.Join(paths.CommonDir, "refs", "remotes", "origin"), 0755); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "refs", "remotes", "origin", "main"), []byte(secondID.String()+"\n"))
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "refs", "heads", "alias"), []byte("ref: refs/heads/main\n"))
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "refs", "remotes", "origin", "HEAD"), []byte("ref: refs/remotes/origin/main\n"))
	tagID := git.ID(testutil.WriteLooseTag(t, paths.CommonDir, mainID, "commit", "v1"))
	const remoteTag = "refs/remotes/origin/tagged"
	testutil.WriteLooseRef(t, paths.CommonDir, remoteTag, tagID.String())

	// Seed pre-existing packed-refs entries: one preserved tag with a peeled
	// line, one preserved packed-only branch, and one stale branch overridden
	// by its newer loose ref.
	testutil.WriteFile(t, filepath.Join(paths.CommonDir, "packed-refs"), []byte(
		"# pack-refs with: peeled fully-peeled sorted\n"+
			mainID.String()+" refs/heads/existing-packed\n"+
			mainID.String()+" refs/heads/topic/sub\n"+
			tagID.String()+" refs/tags/v1\n"+
			"^"+mainID.String()+"\n",
	))

	PackRefs(t, repo)

	// Git must peel the packed remote ref even though it has no ^ line.
	wantDeref := tagID.String() + " " + remoteTag + "\n" + mainID.String() + " " + remoteTag + "^{}"
	if got := testutil.RunGit(t, root, "show-ref", "--dereference", remoteTag); got != wantDeref {
		t.Fatalf("git show-ref --dereference = %q, want %q", got, wantDeref)
	}

	wantPacked := "# pack-refs with: sorted\n" +
		mainID.String() + " refs/heads/existing-packed\n" +
		mainID.String() + " refs/heads/main\n" +
		tasksID.String() + " refs/heads/tasks\n" +
		secondID.String() + " refs/heads/topic/sub\n" +
		secondID.String() + " refs/remotes/origin/main\n" +
		tagID.String() + " " + remoteTag + "\n" +
		tagID.String() + " refs/tags/v1\n" +
		"^" + mainID.String() + "\n"
	if got := string(testutil.ReadFile(t, filepath.Join(paths.CommonDir, "packed-refs"))); got != wantPacked {
		t.Fatalf("packed-refs =\n%s\nwant:\n%s", got, wantPacked)
	}

	// Direct loose refs under refs/heads/ and refs/remotes/ are removed, along
	// with now-empty subdirectories.
	for _, rel := range []string{
		"refs/heads/main",
		"refs/heads/tasks",
		"refs/heads/topic/sub",
		"refs/heads/topic",
		"refs/remotes/origin/main",
		remoteTag,
	} {
		if _, err := os.Lstat(filepath.Join(paths.CommonDir, filepath.FromSlash(rel))); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("expected %s to be removed, stat err = %v", rel, err)
		}
	}

	// Symbolic refs remain loose and untouched.
	for _, tc := range []struct {
		rel  string
		want string
	}{
		{rel: "refs/heads/alias", want: "ref: refs/heads/main\n"},
		{rel: "refs/remotes/origin/HEAD", want: "ref: refs/remotes/origin/main\n"},
	} {
		if got := string(testutil.ReadFile(t, filepath.Join(paths.CommonDir, filepath.FromSlash(tc.rel)))); got != tc.want {
			t.Fatalf("%s = %q, want %q", tc.rel, got, tc.want)
		}
	}

	// All packed and symbolic refs resolve through libgit2 and real git.
	for _, tc := range []struct {
		name string
		want git.Reference
	}{
		{name: "refs/heads/existing-packed", want: git.Reference{ID: mainID}},
		{name: "refs/heads/main", want: git.Reference{ID: mainID}},
		{name: "refs/heads/tasks", want: git.Reference{ID: tasksID}},
		{name: "refs/heads/topic/sub", want: git.Reference{ID: secondID}},
		{name: "refs/heads/alias", want: git.Reference{Symbolic: "refs/heads/main"}},
		{name: "refs/remotes/origin/main", want: git.Reference{ID: secondID}},
		{name: "refs/remotes/origin/HEAD", want: git.Reference{Symbolic: "refs/remotes/origin/main"}},
		{name: remoteTag, want: git.Reference{ID: tagID}},
		{name: "refs/tags/v1", want: git.Reference{ID: tagID}},
	} {
		got, err := repo.Reference(tc.name)
		if err != nil || got != tc.want {
			t.Fatalf("Reference(%q) = %+v, %v; want %+v", tc.name, got, err, tc.want)
		}
	}

	if got := testutil.RunGit(t, root, "rev-parse", "refs/heads/topic/sub"); got != secondID.String() {
		t.Fatalf("git rev-parse refs/heads/topic/sub = %q, want %q", got, secondID)
	}
	if got := testutil.RunGit(t, root, "symbolic-ref", "refs/heads/alias"); got != "refs/heads/main" {
		t.Fatalf("git symbolic-ref refs/heads/alias = %q, want refs/heads/main", got)
	}
	if got := testutil.RunGit(t, root, "show-ref"); !strings.Contains(got, secondID.String()+" refs/remotes/origin/main") {
		t.Fatalf("git show-ref missing packed remote ref:\n%s", got)
	}

	// Advancing a packed ref and repacking updates packed-refs and removes the
	// newly created loose ref.
	PublishRef(t, repo, MainBranch, secondID, mainID)
	PackRefs(t, repo)
	if _, err := os.Lstat(filepath.Join(paths.CommonDir, "refs", "heads", "main")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("expected loose refs/heads/main to be removed after repack, err = %v", err)
	}
	if got, err := repo.Reference(MainBranch); err != nil || got.ID != secondID {
		t.Fatalf("Reference(%q) after repack = %+v, %v; want %s", MainBranch, got, err, secondID)
	}
}
