package cli

import (
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/store"
)

func TestStoreArtifacts(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	ticket := strings.TrimSpace(run(t, root, "create", "Benchmark", "--body", "Evidence"))
	run(t, root, "create", "Other task", "--body", "No evidence")
	if out := run(t, root, "store", "1"); out != "" {
		t.Fatalf("expected an empty listing, got %q", out)
	}

	checkout := filepath.Join(root, ".agent-worktrees", "fixture")
	main, err := repo.ResolveCommit("refs/heads/main")
	if err != nil {
		t.Fatal(err)
	}
	if err := repo.AddDetachedWorktree("artifact-fixture", checkout, main, func() error {
		return os.Mkdir(filepath.Dir(checkout), 0755)
	}); err != nil {
		t.Fatal(err)
	}
	first := filepath.Join(checkout, "z result.json")
	second := filepath.Join(root, "a.bin")
	writeSafetyFile(t, first, "{}\n")
	writeSafetyFile(t, second, "\x00\xff\x01")

	tasks, err := store.Open(repo)
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()
	content, err := os.ReadFile(ticket)
	if err != nil {
		t.Fatal(err)
	}
	modified := string(content) + "\nunrelated unstaged changes\n"
	writeSafetyFile(t, ticket, modified)
	staged := git.TreeEdit{Path: "unrelated.txt", Mode: 0100644}
	staged.ID, err = tasks.Repository.WriteBlob([]byte("staged"))
	if err != nil {
		t.Fatal(err)
	}
	fixtureEditIndex(t, tasks.Repository, staged)
	ref := func() git.ID {
		t.Helper()
		value, err := repo.Reference(store.Branch)
		if err != nil {
			t.Fatal(err)
		}
		return value.ID
	}
	before := ref()
	const prefix = "tasks/storage/EXAMPLE-1/"
	const listing = prefix + "a.bin\n" + prefix + "z result.json\n"
	if out := run(t, checkout, "store", "example-1", "z result.json", second); out != "../../"+prefix+"z result.json\n../../"+prefix+"a.bin\n" {
		t.Fatalf("unexpected publication output: %q", out)
	}
	after := ref()
	parent, err := repo.ResolveCommit(after.String() + "^")
	if err != nil || parent != before {
		t.Fatalf("not one artifact commit: parent %s, %v", parent, err)
	}
	for name, data := range map[string]string{"a.bin": "\x00\xff\x01", "z result.json": "{}\n"} {
		entry, err := repo.Entry(after, "storage/EXAMPLE-1/"+name)
		if err != nil {
			t.Fatal(err)
		}
		if blob, err := repo.Blob(entry.ID); err != nil || string(blob) != data {
			t.Fatalf("%s: %q, %v", name, blob, err)
		}
	}
	if _, err := repo.Entry(after, staged.Path); !git.HasCode(err, git.NotFound) {
		t.Fatalf("unrelated edit made it into the commit: %v", err)
	}
	if entries, err := tasks.Repository.IndexEntries(); err != nil {
		t.Fatal(err)
	} else {
		found := false
		for _, entry := range entries {
			found = found || (entry.Path == staged.Path && entry.ID == staged.ID)
		}
		if !found {
			t.Fatal("lost unrelated staged entry")
		}
	}
	if got, err := os.ReadFile(ticket); err != nil || string(got) != modified {
		t.Fatalf("lost unrelated unstaged changes: %q, %v", got, err)
	}
	if out := run(t, root, "store", "1"); out != listing {
		t.Fatalf("unexpected listing: %q", out)
	}
	if out := run(t, root, "store", "2"); out != "" {
		t.Fatalf("another task listed these artifacts: %q", out)
	}
	if out := run(t, root, "list", "all"); !strings.Contains(out, "Benchmark") {
		t.Fatalf("storage disrupted task listing: %q", out)
	}

	// Collisions are checked for the entire batch before opening any inputs.
	out, stderr, err := invoke(checkout, "", "store", "1", "old/a.bin", "one/same", "two/same", "not-conflicting", "old/z result.json")
	if out != "" || err == nil || ref() != after {
		t.Fatalf("collision published something: stdout %q, stderr %q, error %v", out, stderr, err)
	}
	for _, want := range []string{`"old/a.bin"`, `"one/same"`, `"two/same"`, `"old/z result.json"`, "../../" + prefix + "a.bin\n", "../../" + prefix + "z result.json\n"} {
		if !strings.Contains(stderr, want) {
			t.Errorf("missing %q in stderr: %q", want, stderr)
		}
	}
	if strings.Contains(stderr, "not-conflicting") {
		t.Errorf("reported a non-colliding input: %q", stderr)
	}
	if out, _, err := invoke(root, "", "store", "2", second, "missing-input"); out != "" || err == nil || ref() != after {
		t.Fatalf("unreadable input did not abort the batch: %q, %v", out, err)
	}
}

func TestStoreArtifactsRefusesObstructions(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	ticket := strings.TrimSpace(run(t, root, "create", "Benchmark", "--body", "Evidence"))
	const input = "new.json"
	writeSafetyFile(t, filepath.Join(root, input), "{}\n")
	storage := filepath.Join(filepath.Dir(ticket), "storage")
	if err := os.Symlink(t.TempDir(), storage); err != nil {
		t.Fatal(err)
	}
	before, err := repo.Reference(store.Branch)
	if err != nil {
		t.Fatal(err)
	}
	fails(t, root, "artifact directory is obstructed", "store", "1", input)
	after, err := repo.Reference(store.Branch)
	if err != nil || after != before {
		t.Fatalf("task branch moved: %v, %v", after, err)
	}
}

func TestStoreArtifactsRejectsControlNamesAndSanitizesTTYListing(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Artifacts", "--body", "Evidence")

	for _, tc := range []struct {
		name     string
		filename string
	}{
		{"esc", "bad-\x1b[31m.txt"},
		{"bel", "bad-\x07.txt"},
		{"c1-csi", "bad-\u009b31m.txt"},
		{"c1-osc", "bad-\u009d0;evil\u009c.txt"},
	} {
		t.Run("reject-"+tc.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), tc.filename)
			writeSafetyFile(t, path, "data\n")
			fails(t, root, "invalid artifact filename", "store", "1", path)
		})
	}

	// Defense in depth: if a repository already committed an artifact name with
	// escape sequences, TTY listing sanitizes it while piped listing stays raw.
	tasks, err := store.Open(repo)
	if err != nil {
		t.Fatal(err)
	}
	defer tasks.Close()
	dirtyName := "evil-\x1b]52;c;ZGF0YQ==\x07\u009b31m.txt"
	artifactPath := filepath.Join(tasks.Path, "storage", "EXAMPLE-1", dirtyName)
	if err := os.MkdirAll(filepath.Dir(artifactPath), 0755); err != nil {
		t.Fatal(err)
	}
	writeSafetyFile(t, artifactPath, "data\n")
	commitFixtureFiles(t, tasks.Path, "commit control artifact", "storage/EXAMPLE-1/"+dirtyName)

	gotTTY, diag, err := outputTerminalEnv(t, root, withEnv(nil, "TERM=dumb"), "store", "1")
	if err != nil || diag != "" {
		t.Fatalf("store list tty = %q, %q, %v", gotTTY, diag, err)
	}
	if strings.ContainsAny(gotTTY, "\x1b\x07\u009b") || gotTTY != "tasks/storage/EXAMPLE-1/evil-.txt\n" {
		t.Fatalf("store list tty = %q; want sanitized path", gotTTY)
	}
	if gotPiped := run(t, root, "store", "1"); gotPiped != "tasks/storage/EXAMPLE-1/"+dirtyName+"\n" {
		t.Fatalf("store list piped = %q; want raw path", gotPiped)
	}
}

func TestStoreArtifactsRejectsSymlinkFIFOAndDirectory(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t)
	run(t, root, "create", "Artifacts", "--body", "Evidence")
	before, err := repo.Reference(store.Branch)
	if err != nil {
		t.Fatal(err)
	}

	dir := t.TempDir()
	target := filepath.Join(dir, "secret.txt")
	writeSafetyFile(t, target, "secret\n")

	link := filepath.Join(dir, "link.txt")
	if err := os.Symlink(target, link); err != nil {
		t.Fatal(err)
	}
	dangling := filepath.Join(dir, "dangling.txt")
	if err := os.Symlink(filepath.Join(dir, "absent"), dangling); err != nil {
		t.Fatal(err)
	}
	fifo := filepath.Join(dir, "trap.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	subdir := filepath.Join(dir, "subdir")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}

	for _, tc := range []struct {
		name string
		path string
	}{
		{"symlink", link},
		{"dangling", dangling},
		{"fifo", fifo},
		{"directory", subdir},
	} {
		t.Run(tc.name, func(t *testing.T) {
			fails(t, root, "artifact must be a regular file", "store", "1", tc.path)
			after, err := repo.Reference(store.Branch)
			if err != nil || after != before {
				t.Fatalf("task branch moved for %s: %v, %v", tc.name, after, err)
			}
		})
	}
}
