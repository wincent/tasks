package cli

import (
	"fmt"
	"maps"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/testutil"
)

func openFixtureRepo(t *testing.T, dir string) *git.Repository {
	t.Helper()
	repo, err := git.Open(dir)
	if err != nil {
		t.Fatalf("open fixture repository %s: %v", dir, err)
	}
	t.Cleanup(repo.Close)
	// Do not mistake a containing repository for the requested worktree.
	workdir := fixturePaths(t, repo).WorkDir
	want, err := filepath.EvalSymlinks(dir)
	if err != nil {
		t.Fatal(err)
	}
	if workdir != want {
		t.Fatalf("opened worktree %s, want %s", workdir, want)
	}
	return repo
}

func fixtureRevision(t *testing.T, repo *git.Repository, revision string) git.ID {
	t.Helper()
	id, err := repo.ResolveCommit(revision)
	if err != nil {
		t.Fatalf("resolve fixture revision %q: %v", revision, err)
	}
	return id
}

func fixtureRootTree(t *testing.T, repo *git.Repository, id git.ID) git.ID {
	t.Helper()
	tree, err := repo.RootTreeID(id)
	if err != nil {
		t.Fatal(err)
	}
	return tree
}

func fixtureHead(t *testing.T, repo *git.Repository) git.Head {
	t.Helper()
	head, err := repo.Head()
	if err != nil {
		t.Fatal(err)
	}
	return head
}

func fixturePaths(t *testing.T, repo *git.Repository) git.Paths {
	t.Helper()
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	return paths
}

func fixtureBranchNames(t *testing.T, repo *git.Repository) []string {
	t.Helper()
	refs, err := repo.References("refs/heads/")
	if err != nil {
		t.Fatal(err)
	}
	return slices.Sorted(maps.Keys(refs))
}

func fixtureHasBranch(t *testing.T, repo *git.Repository, name string) bool {
	t.Helper()
	_, err := repo.Reference("refs/heads/" + name)
	if err != nil && !git.HasCode(err, git.NotFound) {
		t.Fatal(err)
	}
	return err == nil
}

// Seed a non-branch ref in a private fixture. Prepare only publishes branches
// and detached HEAD, so write the loose ref directly for tags and tracking refs.
func writeFixtureLooseRef(t *testing.T, repo *git.Repository, name string, id git.ID) {
	t.Helper()
	path := filepath.Join(fixturePaths(t, repo).CommonDir, filepath.FromSlash(name))
	if err := os.MkdirAll(filepath.Dir(path), 0755); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, path, []byte(id.String()+"\n"))
}

func writeFixtureSymbolicRef(t *testing.T, repo *git.Repository, name, target string) {
	t.Helper()
	path := filepath.Join(fixturePaths(t, repo).CommonDir, filepath.FromSlash(name))
	if err := os.MkdirAll(filepath.Dir(path), 0755); err != nil {
		t.Fatal(err)
	}
	testutil.WriteFile(t, path, []byte("ref: "+target+"\n"))
}

func setFixtureConfig(t *testing.T, repo *git.Repository, key, value string) {
	t.Helper()
	if err := repo.SetLocalConfig(key, value); err != nil {
		t.Fatal(err)
	}
}

func writeFixtureWorktreeConfig(t *testing.T, dir, content string) {
	t.Helper()
	repo := openFixtureRepo(t, dir)
	testutil.WriteFile(t, filepath.Join(fixturePaths(t, repo).GitDir, "config.worktree"), []byte(content))
}

func unsetFixtureLocalConfig(t *testing.T, repo *git.Repository, keys ...string) {
	t.Helper()
	want := make(map[string]bool, len(keys))
	for _, key := range keys {
		section, name, ok := strings.Cut(key, ".")
		if !ok || section == "" || name == "" || strings.Contains(name, ".") {
			t.Fatalf("unsetFixtureLocalConfig requires section.key without subsection, got %q", key)
		}
		want[strings.ToLower(key)] = true
	}
	configPath := filepath.Join(fixturePaths(t, repo).CommonDir, "config")
	lines := strings.Split(string(testutil.ReadFile(t, configPath)), "\n")
	kept := make([]string, 0, len(lines))
	removed := make(map[string]bool, len(want))
	var section string
	for _, line := range lines {
		trimmed := strings.TrimSpace(line)
		if strings.HasPrefix(trimmed, "[") {
			section = ""
			if end := strings.IndexByte(trimmed, ']'); end > 1 {
				header := strings.TrimSpace(trimmed[1:end])
				if !strings.ContainsAny(header, " \t\"") {
					section = strings.ToLower(header)
				}
			}
			kept = append(kept, line)
			continue
		}
		if section != "" && trimmed != "" && trimmed[0] != '#' && trimmed[0] != ';' {
			name := trimmed
			if eq := strings.IndexByte(name, '='); eq >= 0 {
				name = name[:eq]
			} else if comment := strings.IndexAny(name, "#;"); comment >= 0 {
				name = name[:comment]
			}
			full := section + "." + strings.ToLower(strings.TrimSpace(name))
			if want[full] {
				removed[full] = true
				continue
			}
		}
		kept = append(kept, line)
	}
	for key := range want {
		if !removed[key] {
			t.Fatalf("local config key %q not found in %s", key, configPath)
		}
	}
	testutil.WriteFile(t, configPath, []byte(strings.Join(kept, "\n")))
}

var fixtureWorktreeCounter atomic.Uint64

func nextFixtureWorktreeName() string {
	return fmt.Sprintf("fixture-wt-%d", fixtureWorktreeCounter.Add(1))
}

func fixtureAddWorktree(t *testing.T, repo *git.Repository, path, branch string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0755); err != nil {
		t.Fatal(err)
	}
	if err := repo.AddWorktree(nextFixtureWorktreeName(), path, "refs/heads/"+branch); err != nil {
		t.Fatalf("add fixture worktree %s (%s): %v", path, branch, err)
	}
}

func fixtureAddBranchWorktree(t *testing.T, repo *git.Repository, branch, path, baseRevision string) {
	t.Helper()
	base := fixtureRevision(t, repo, baseRevision)
	gittest.PublishRef(t, repo, "refs/heads/"+branch, base, git.ID{})
	fixtureAddWorktree(t, repo, path, branch)
}

func fixtureAddDetachedWorktree(t *testing.T, repo *git.Repository, path, baseRevision string) {
	t.Helper()
	base := fixtureRevision(t, repo, baseRevision)
	if err := repo.AddDetachedWorktreeWithCommitter(nextFixtureWorktreeName(), path, base, gittest.Signature, func() error {
		return os.MkdirAll(filepath.Dir(path), 0755)
	}); err != nil {
		t.Fatalf("add detached fixture worktree %s: %v", path, err)
	}
}

func fixtureRemoveWorktree(t *testing.T, repo *git.Repository, dir string) {
	t.Helper()
	want, err := filepath.EvalSymlinks(dir)
	if err != nil {
		t.Fatal(err)
	}
	trees, err := repo.Worktrees()
	if err != nil {
		t.Fatal(err)
	}
	for _, tree := range trees {
		actual, err := filepath.EvalSymlinks(tree.Path)
		if err != nil {
			continue
		}
		if actual == want {
			wtRepo, err := git.Open(dir)
			if err != nil {
				t.Fatal(err)
			}
			expected := fixturePaths(t, wtRepo)
			head := fixtureHead(t, wtRepo)
			wtRepo.Close()
			if err := repo.RemoveWorktree(tree.Name, expected, head, false); err != nil {
				t.Fatalf("remove fixture worktree %s: %v", dir, err)
			}
			return
		}
	}
	t.Fatalf("fixture worktree not registered: %s", dir)
}

func fixtureSwitchBranch(t *testing.T, repo *git.Repository, branch string) {
	t.Helper()
	current := fixtureHead(t, repo)
	refName := "refs/heads/" + branch
	target := fixtureRevision(t, repo, refName)
	if err := repo.Checkout(current.ID, target); err != nil {
		t.Fatalf("switch fixture branch %s: %v", branch, err)
	}
	testutil.WriteFile(t, filepath.Join(fixturePaths(t, repo).GitDir, "HEAD"), []byte("ref: "+refName+"\n"))
}

func fixtureCreateAndSwitchBranch(t *testing.T, repo *git.Repository, branch, baseRevision string) {
	t.Helper()
	target := fixtureRevision(t, repo, baseRevision)
	gittest.PublishRef(t, repo, "refs/heads/"+branch, target, git.ID{})
	fixtureSwitchBranch(t, repo, branch)
}

func fixtureParents(t *testing.T, repo *git.Repository, revision string) []git.ID {
	t.Helper()
	info, err := repo.CommitInfo(fixtureRevision(t, repo, revision))
	if err != nil {
		t.Fatalf("read parents of %q: %v", revision, err)
	}
	return info.Parents
}

func fixtureEntry(t *testing.T, repo *git.Repository, revision, path string) (git.TreeEntry, bool) {
	t.Helper()
	entry, err := repo.Entry(fixtureRevision(t, repo, revision), path)
	if err != nil {
		if git.HasCode(err, git.NotFound) {
			return git.TreeEntry{}, false
		}
		t.Fatalf("read entry %s:%s: %v", revision, path, err)
	}
	return entry, true
}

func fixtureBlobText(t *testing.T, repo *git.Repository, revision, path string) string {
	t.Helper()
	entry, ok := fixtureEntry(t, repo, revision, path)
	if !ok {
		t.Fatalf("missing entry %s:%s", revision, path)
	}
	data, err := repo.Blob(entry.ID)
	if err != nil {
		t.Fatalf("read blob %s:%s: %v", revision, path, err)
	}
	return string(data)
}

func fixtureIndexEntry(t *testing.T, repo *git.Repository, path string) (git.IndexEntry, bool) {
	t.Helper()
	entries, err := repo.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	for _, entry := range entries {
		if entry.Path == path {
			return entry, true
		}
	}
	return git.IndexEntry{}, false
}

func assertFixtureClean(t *testing.T, dir string) {
	t.Helper()
	repo := openFixtureRepo(t, dir)
	changes, err := repo.Status(false)
	if err != nil {
		t.Fatal(err)
	}
	if len(changes) != 0 {
		t.Fatalf("expected clean checkout %s, got changes: %+v", dir, changes)
	}
}

// Make an ordinary one-parent commit. Tests completing a real Git merge or
// simulating an external Git writer should still use the Git CLI.
func commitFixtureFiles(t *testing.T, dir, message string, names ...string) git.ID {
	t.Helper()
	return commitFixtureFilesAt(t, dir, message, time.Time{}, names...)
}

func commitFixtureFilesAt(t *testing.T, dir, message string, when time.Time, names ...string) git.ID {
	t.Helper()
	return commitFixtureFilesWithTimes(t, dir, message, when, when, names...)
}

func commitFixtureFilesWithTimes(t *testing.T, dir, message string, authorWhen, committerWhen time.Time, names ...string) git.ID {
	t.Helper()
	repo := openFixtureRepo(t, dir)
	if err := repo.RequireIdle(); err != nil {
		t.Fatal(err)
	}
	head := fixtureHead(t, repo)
	if head.ID == (git.ID{}) {
		t.Fatal("fixture commit requires a parent")
	}
	gittest.StageFiles(t, repo, names...)
	tree, err := repo.IndexTree()
	if err != nil {
		t.Fatal(err)
	}
	who, err := repo.Signatures()
	if err != nil {
		t.Fatal(err)
	}
	if !authorWhen.IsZero() {
		who.Author.When = authorWhen
	}
	if !committerWhen.IsZero() {
		who.Committer.When = committerWhen
	}
	id, err := repo.WriteCommit(tree, []git.ID{head.ID}, who.Author, who.Committer, message+"\n")
	if err != nil {
		t.Fatal(err)
	}
	ref := head.Branch
	if ref == "" {
		ref = "HEAD"
	}
	gittest.PublishRef(t, repo, ref, id, head.ID)
	return id
}

func fixtureCommitTree(t *testing.T, repo *git.Repository, tree git.ID, message string) git.ID {
	t.Helper()
	head := fixtureHead(t, repo)
	if head.ID == (git.ID{}) {
		t.Fatal("fixture tree commit requires a parent")
	}
	who, err := repo.Signatures()
	if err != nil {
		t.Fatal(err)
	}
	id, err := repo.WriteCommit(tree, []git.ID{head.ID}, who.Author, who.Committer, message+"\n")
	if err != nil {
		t.Fatal(err)
	}
	if err := repo.Checkout(head.ID, id); err != nil {
		t.Fatal(err)
	}
	ref := head.Branch
	if ref == "" {
		ref = "HEAD"
	}
	gittest.PublishRef(t, repo, ref, id, head.ID)
	return id
}

func commitImplementation(t *testing.T, dir, name, text string) git.ID {
	t.Helper()
	testutil.WriteFile(t, filepath.Join(dir, name), []byte(text))
	return commitFixtureFiles(t, dir, "implement "+name, name)
}
