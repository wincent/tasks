package cli

import (
	"fmt"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
)

// Use systemGit strictly for fixtures that exercise Git CLI interoperability
// (e.g. merge --squash, revert, cherry-pick, pack-refs,
// config --worktree, mv, or conflict resolution).
func systemGit(t *testing.T, dir string, args ...string) string {
	t.Helper()
	return systemGitEnv(t, dir, nil, args...)
}

func systemGitEnv(t *testing.T, dir string, env []string, args ...string) string {
	t.Helper()
	out, err := runSystemGit(dir, env, args...)
	if err != nil {
		t.Fatalf("git %v: %v\n%s", args, err, out)
	}
	return out
}

func runSystemGit(dir string, env []string, args ...string) (string, error) {
	cmd := exec.Command("git", append([]string{"-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"}, args...)...)
	cmd.Dir = dir
	if env != nil {
		cmd.Env = env
	}
	out, err := cmd.CombinedOutput()
	return strings.TrimSpace(string(out)), err
}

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
	writeSafetyFile(t, path, id.String()+"\n")
}

func writeFixtureSymbolicRef(t *testing.T, repo *git.Repository, name, target string) {
	t.Helper()
	path := filepath.Join(fixturePaths(t, repo).CommonDir, filepath.FromSlash(name))
	if err := os.MkdirAll(filepath.Dir(path), 0755); err != nil {
		t.Fatal(err)
	}
	writeSafetyFile(t, path, "ref: "+target+"\n")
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
	writeSafetyFile(t, filepath.Join(fixturePaths(t, repo).GitDir, "config.worktree"), content)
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
	lines := strings.Split(string(uiBytes(t, configPath)), "\n")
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
	writeSafetyFile(t, configPath, strings.Join(kept, "\n"))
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
	setRef(t, repo, "refs/heads/"+branch, base, git.ID{})
	fixtureAddWorktree(t, repo, path, branch)
}

func fixtureAddDetachedWorktree(t *testing.T, repo *git.Repository, path, baseRevision string) {
	t.Helper()
	base := fixtureRevision(t, repo, baseRevision)
	if err := repo.AddDetachedWorktree(nextFixtureWorktreeName(), path, base, func() error {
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
	writeSafetyFile(t, filepath.Join(fixturePaths(t, repo).GitDir, "HEAD"), "ref: "+refName+"\n")
}

func fixtureCreateAndSwitchBranch(t *testing.T, repo *git.Repository, branch, baseRevision string) {
	t.Helper()
	target := fixtureRevision(t, repo, baseRevision)
	setRef(t, repo, "refs/heads/"+branch, target, git.ID{})
	fixtureSwitchBranch(t, repo, branch)
}

func fixtureDetachHead(t *testing.T, repo *git.Repository) {
	t.Helper()
	current := fixtureHead(t, repo)
	writeSafetyFile(t, filepath.Join(fixturePaths(t, repo).GitDir, "HEAD"), current.ID.String()+"\n")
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

func fixtureEditIndex(t *testing.T, repo *git.Repository, edits ...git.TreeEdit) {
	t.Helper()
	paths := fixturePaths(t, repo)
	index := filepath.Join(paths.GitDir, "index")
	pending := filepath.Join(paths.GitDir, "fixture-index")
	defer os.Remove(pending)
	if err := os.WriteFile(pending, uiBytes(t, index), 0600); err != nil {
		t.Fatal(err)
	}
	if err := repo.EditIndexFile(pending, git.ID{}, edits); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(pending, index); err != nil {
		t.Fatal(err)
	}
}

func fixtureUnstageFile(t *testing.T, repo *git.Repository, name string) {
	t.Helper()
	fixtureEditIndex(t, repo, git.TreeEdit{Path: name})
}

func fixtureRestoreFile(t *testing.T, repo *git.Repository, name string) {
	t.Helper()
	entry, ok := fixtureEntry(t, repo, "HEAD", name)
	if !ok {
		t.Fatalf("missing HEAD entry %s", name)
	}
	data, err := repo.Blob(entry.ID)
	if err != nil {
		t.Fatal(err)
	}
	writeSafetyFile(t, filepath.Join(fixturePaths(t, repo).WorkDir, name), string(data))
	fixtureEditIndex(t, repo, git.TreeEdit{Path: name, ID: entry.ID, Mode: entry.Mode})
}

// Stage regular fixture files without checking out or disturbing other entries.
func stageFixtureFiles(t *testing.T, repo *git.Repository, names ...string) {
	t.Helper()
	if len(names) == 0 {
		return
	}
	paths := fixturePaths(t, repo)
	var edits []git.TreeEdit
	for _, name := range names {
		path := filepath.Join(paths.WorkDir, name)
		info, err := os.Lstat(path)
		if err != nil {
			t.Fatal(err)
		}
		if !info.Mode().IsRegular() {
			t.Fatalf("expected a regular fixture file: %s", path)
		}
		mode := uint32(0100644)
		if info.Mode()&0100 != 0 {
			mode = 0100755
		}
		blob, err := repo.WriteWorktreeBlob(name, uiBytes(t, path))
		if err != nil {
			t.Fatal(err)
		}
		edits = append(edits, git.TreeEdit{Path: name, ID: blob, Mode: mode})
	}
	fixtureEditIndex(t, repo, edits...)
}

// Make an ordinary one-parent commit. Tests completing a real Git merge or
// simulating an external Git writer should still use the Git CLI.
func commitFixtureFiles(t *testing.T, dir, message string, names ...string) git.ID {
	t.Helper()
	return commitFixtureFilesAt(t, dir, message, time.Time{}, names...)
}

func commitFixtureFilesAt(t *testing.T, dir, message string, when time.Time, names ...string) git.ID {
	t.Helper()
	repo := openFixtureRepo(t, dir)
	if err := repo.RequireIdle(); err != nil {
		t.Fatal(err)
	}
	head := fixtureHead(t, repo)
	if head.ID == (git.ID{}) {
		t.Fatal("fixture commit requires a parent")
	}
	stageFixtureFiles(t, repo, names...)
	tree, err := repo.IndexTree()
	if err != nil {
		t.Fatal(err)
	}
	who, err := repo.Signatures()
	if err != nil {
		t.Fatal(err)
	}
	if !when.IsZero() {
		who.Author.When = when
		who.Committer.When = when
	}
	id, err := repo.WriteCommit(tree, []git.ID{head.ID}, who.Author, who.Committer, message+"\n")
	if err != nil {
		t.Fatal(err)
	}
	ref := head.Branch
	if ref == "" {
		ref = "HEAD"
	}
	setRef(t, repo, ref, id, head.ID)
	return id
}

func commitImplementation(t *testing.T, dir, name, text string) git.ID {
	t.Helper()
	writeSafetyFile(t, filepath.Join(dir, name), text)
	return commitFixtureFiles(t, dir, "implement "+name, name)
}
