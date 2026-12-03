package gittest

import (
	"encoding/hex"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/testutil"
)

const (
	// MainBranch is the default implementation branch reference used in fixtures.
	MainBranch = "refs/heads/main"
	// tasksBranch is the local tasks branch reference.
	tasksBranch = "refs/heads/tasks"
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
	PublishRef(t, repo, tasksBranch, id, git.ID{})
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

// writeIndex atomically writes entries to repo's Git v3 index file without
// invoking the Git CLI.
func writeIndex(t testing.TB, repo *git.Repository, entries []git.IndexEntry) {
	t.Helper()
	raw := make([]testutil.GitIndexEntry, len(entries))
	for i, entry := range entries {
		raw[i] = testutil.GitIndexEntry{
			Path:         entry.Path,
			ID:           entry.ID,
			Mode:         entry.Mode,
			Stage:        entry.Stage,
			AssumeValid:  entry.AssumeValid,
			SkipWorktree: entry.SkipWorktree,
			IntentToAdd:  entry.IntentToAdd,
		}
	}
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}
	index := filepath.Join(paths.GitDir, "index")
	pending := filepath.Join(paths.GitDir, "fixture-index")
	defer os.Remove(pending)
	testutil.WriteGitIndex(t, pending, raw)
	if err := os.Rename(pending, index); err != nil {
		t.Fatal(err)
	}
}

// UpdateIndexFlags loads repo's current index entries, invokes mutate on the
// stage-0 entry for name (failing t if absent), and atomically writes the
// updated Git v3 index without invoking the Git CLI.
func UpdateIndexFlags(t testing.TB, repo *git.Repository, name string, mutate func(*git.IndexEntry)) {
	t.Helper()
	gitPath := filepath.ToSlash(name)
	entries, err := repo.IndexEntries()
	if err != nil {
		t.Fatal(err)
	}
	found := false
	for i := range entries {
		if entries[i].Path == gitPath && entries[i].Stage == 0 {
			mutate(&entries[i])
			found = true
			break
		}
	}
	if !found {
		t.Fatalf("index entry not found: %q", gitPath)
	}
	writeIndex(t, repo, entries)
}

// SetAssumeValid sets or clears the assume-unchanged (valid) index flag on name
// in repo without invoking the Git CLI.
func SetAssumeValid(t testing.TB, repo *git.Repository, name string, value bool) {
	t.Helper()
	UpdateIndexFlags(t, repo, name, func(entry *git.IndexEntry) {
		entry.AssumeValid = value
	})
}

// SetSkipWorktree sets or clears the skip-worktree index flag on name in repo
// without invoking the Git CLI.
func SetSkipWorktree(t testing.TB, repo *git.Repository, name string, value bool) {
	t.Helper()
	UpdateIndexFlags(t, repo, name, func(entry *git.IndexEntry) {
		entry.SkipWorktree = value
	})
}

// PackRefs packs direct loose references under refs/heads/ and refs/remotes/
// into <commondir>/packed-refs and removes the packed loose ref files,
// preserving existing packed refs and leaving symbolic refs untouched.
func PackRefs(t testing.TB, repo *git.Repository) {
	t.Helper()
	paths, err := repo.Paths()
	if err != nil {
		t.Fatal(err)
	}

	type packedEntry struct {
		id     string
		peeled string
	}
	entries := map[string]packedEntry{}

	packedPath := filepath.Join(paths.CommonDir, "packed-refs")
	if raw, err := os.ReadFile(packedPath); err == nil {
		var last string
		for line := range strings.SplitSeq(string(raw), "\n") {
			line = strings.TrimSuffix(line, "\r")
			if line == "" || strings.HasPrefix(line, "#") {
				continue
			}
			if strings.HasPrefix(line, "^") {
				if last == "" {
					t.Fatalf("unexpected peeled packed-refs entry: %q", line)
				}
				entry := entries[last]
				entry.peeled = strings.TrimSpace(line[1:])
				entries[last] = entry
				continue
			}
			id, name, ok := strings.Cut(line, " ")
			if !ok || id == "" || name == "" {
				t.Fatalf("malformed packed-refs entry: %q", line)
			}
			entries[name] = packedEntry{id: id}
			last = name
		}
	} else if !errors.Is(err, os.ErrNotExist) {
		t.Fatal(err)
	}

	type looseRef struct {
		path string
		root string
	}
	var loose []looseRef
	for _, namespace := range []string{"refs/heads", "refs/remotes"} {
		root := filepath.Join(paths.CommonDir, filepath.FromSlash(namespace))
		if _, err := os.Stat(root); errors.Is(err, os.ErrNotExist) {
			continue
		} else if err != nil {
			t.Fatal(err)
		}
		if err := filepath.WalkDir(root, func(path string, d fs.DirEntry, walkErr error) error {
			if walkErr != nil {
				return walkErr
			}
			if d.IsDir() {
				return nil
			}
			raw, err := os.ReadFile(path)
			if err != nil {
				return err
			}
			value := strings.TrimSpace(string(raw))
			if strings.HasPrefix(value, "ref:") {
				return nil
			}
			if len(value) != 40 {
				return fmt.Errorf("unexpected loose ref %s content: %q", path, value)
			}
			if _, err := hex.DecodeString(value); err != nil {
				return fmt.Errorf("invalid loose ref %s object ID %q: %w", path, value, err)
			}
			rel, err := filepath.Rel(root, path)
			if err != nil {
				return err
			}
			name := namespace + "/" + filepath.ToSlash(rel)
			entries[name] = packedEntry{id: strings.ToLower(value)}
			loose = append(loose, looseRef{path: path, root: root})
			return nil
		}); err != nil {
			t.Fatal(err)
		}
	}

	names := make([]string, 0, len(entries))
	for name := range entries {
		names = append(names, name)
	}
	slices.Sort(names)

	var buf strings.Builder
	// Preserve existing peeled lines without claiming refs without one are
	// already peeled: a loose ref outside refs/tags/ can also point to a tag.
	buf.WriteString("# pack-refs with: sorted\n")
	for _, name := range names {
		entry := entries[name]
		buf.WriteString(entry.id)
		buf.WriteByte(' ')
		buf.WriteString(name)
		buf.WriteByte('\n')
		if entry.peeled != "" {
			buf.WriteByte('^')
			buf.WriteString(entry.peeled)
			buf.WriteByte('\n')
		}
	}

	pending := filepath.Join(paths.CommonDir, "fixture-packed-refs")
	defer os.Remove(pending)
	testutil.WriteFile(t, pending, []byte(buf.String()))
	if err := os.Rename(pending, packedPath); err != nil {
		t.Fatal(err)
	}

	for _, item := range loose {
		if err := os.Remove(item.path); err != nil {
			t.Fatal(err)
		}
		for dir := filepath.Dir(item.path); dir != item.root && dir != "." && dir != string(filepath.Separator); dir = filepath.Dir(dir) {
			if err := os.Remove(dir); err != nil {
				break
			}
		}
	}
}
