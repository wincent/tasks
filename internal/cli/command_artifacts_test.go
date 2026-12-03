package cli

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/testutil"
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
	if err := repo.AddDetachedWorktreeWithCommitter("artifact-fixture", checkout, main, gittest.Signature, func() error {
		return os.Mkdir(filepath.Dir(checkout), 0755)
	}); err != nil {
		t.Fatal(err)
	}
	first := filepath.Join(checkout, "z result.json")
	second := filepath.Join(root, "a.bin")
	testutil.WriteFile(t, first, []byte("{}\n"))
	testutil.WriteFile(t, second, []byte("\x00\xff\x01"))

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
	testutil.WriteFile(t, ticket, []byte(modified))
	staged := git.TreeEdit{Path: "unrelated.txt", Mode: 0100644}
	staged.ID, err = tasks.Repository.WriteBlob([]byte("staged"))
	if err != nil {
		t.Fatal(err)
	}
	gittest.EditIndex(t, tasks.Repository, staged)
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
	testutil.WriteFile(t, filepath.Join(root, input), []byte("{}\n"))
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
			testutil.WriteFile(t, path, []byte("data\n"))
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
	testutil.WriteFile(t, artifactPath, []byte("data\n"))
	commitFixtureFiles(t, tasks.Path, "commit control artifact", "storage/EXAMPLE-1/"+dirtyName)

	gotTTY, diag, err := outputTerminalEnv(t, root, testutil.EnvWithOverrides(nil, "TERM=dumb"), "store", "1")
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
	testutil.WriteFile(t, target, []byte("secret\n"))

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

func TestStoreArtifactsOnProspectiveCheckout(t *testing.T) {
	t.Parallel()

	seedTicket := func(t *testing.T, repo *git.Repository, extra map[string]string) git.ID {
		t.Helper()
		base, err := repo.ResolveCommit(store.Branch)
		if err != nil {
			t.Fatal(err)
		}
		who, err := repo.CommitterSignature()
		if err != nil {
			t.Fatal(err)
		}
		files := map[string]string{
			"EXAMPLE-1 Prospective.md": "# EXAMPLE-1: Prospective\n\nStatus: open\n",
		}
		for name, content := range extra {
			files[name] = content
		}
		edits := make([]git.TreeEdit, 0, len(files))
		for name, content := range files {
			blob, err := repo.WriteBlob([]byte(content))
			if err != nil {
				t.Fatal(err)
			}
			edits = append(edits, git.TreeEdit{Path: name, ID: blob, Mode: 0100644})
		}
		tree, err := repo.EditTree(base, edits)
		if err != nil {
			t.Fatal(err)
		}
		tip, err := repo.WriteCommit(tree, []git.ID{base}, who, who, "seed ticket\n")
		if err != nil {
			t.Fatal(err)
		}
		gittest.PublishRef(t, repo, store.Branch, tip, base)
		return tip
	}

	t.Run("bootstraps-and-stores", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		before := seedTicket(t, repo, nil)
		tasksDir := filepath.Join(root, "tasks")
		if _, err := os.Lstat(tasksDir); !os.IsNotExist(err) {
			t.Fatalf("tasks/ unexpectedly exists before store: %v", err)
		}
		if out := run(t, root, "store", "1"); out != "" {
			t.Fatalf("expected empty listing, got %q", out)
		}
		if _, err := os.Lstat(tasksDir); !os.IsNotExist(err) {
			t.Fatalf("store listing materialized tasks/: %v", err)
		}

		first := filepath.Join(root, "result.json")
		second := filepath.Join(root, "raw.bin")
		testutil.WriteFile(t, first, []byte("{}\n"))
		testutil.WriteFile(t, second, []byte("\x00\xff\x01"))

		const wantOut = "tasks/storage/EXAMPLE-1/result.json\ntasks/storage/EXAMPLE-1/raw.bin\n"
		if out := run(t, root, "store", "1", first, second); out != wantOut {
			t.Fatalf("store output = %q; want %q", out, wantOut)
		}
		if info, err := os.Lstat(tasksDir); err != nil || !info.IsDir() {
			t.Fatalf("expected tasks/ worktree after store: %v, %v", info, err)
		}
		ref, err := repo.Reference(store.Branch)
		if err != nil {
			t.Fatal(err)
		}
		parent, err := repo.ResolveCommit(ref.ID.String() + "^")
		if err != nil || parent != before {
			t.Fatalf("expected one artifact commit over %s, got parent %s (%v)", before, parent, err)
		}
		for name, want := range map[string]string{"result.json": "{}\n", "raw.bin": "\x00\xff\x01"} {
			entry, err := repo.Entry(ref.ID, "storage/EXAMPLE-1/"+name)
			if err != nil {
				t.Fatal(err)
			}
			if blob, err := repo.Blob(entry.ID); err != nil || string(blob) != want {
				t.Fatalf("committed %s = %q, %v; want %q", name, blob, err, want)
			}
			if disk, err := os.ReadFile(filepath.Join(tasksDir, "storage", "EXAMPLE-1", name)); err != nil || string(disk) != want {
				t.Fatalf("worktree %s = %q, %v; want %q", name, disk, err, want)
			}
		}
		const wantList = "tasks/storage/EXAMPLE-1/raw.bin\ntasks/storage/EXAMPLE-1/result.json\n"
		if out := run(t, root, "store", "1"); out != wantList {
			t.Fatalf("store listing = %q; want %q", out, wantList)
		}
	})

	t.Run("rejects-filtered-artifact-without-bootstrapping", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t)
		before := seedTicket(t, repo, map[string]string{".gitattributes": "storage/** filter=custom\n"})
		if err := repo.SetLocalConfig("filter.custom.clean", "must-not-run"); err != nil {
			t.Fatal(err)
		}
		input := filepath.Join(root, "result.txt")
		testutil.WriteFile(t, input, []byte("data\n"))

		fails(t, root, "external filter", "store", "1", input)
		if _, err := os.Lstat(filepath.Join(root, "tasks")); !os.IsNotExist(err) {
			t.Fatalf("rejected store materialized tasks/: %v", err)
		}
		ref, err := repo.Reference(store.Branch)
		if err != nil || ref.ID != before {
			t.Fatalf("task branch moved on rejection: %v, %v", ref, err)
		}
	})
}

func TestSaveArtifactsRejectsConcurrentExternalTaskArchiveOrDelete(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name    string
		archive bool
	}{
		{name: "archived", archive: true},
		{name: "deleted", archive: false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t)
			ticket := strings.TrimSpace(run(t, root, "create", "Evidence target", "--body", "Initial"))
			input := filepath.Join(root, "report.txt")
			testutil.WriteFile(t, input, []byte("benchmark output\n"))

			metadata := filepath.Dir(ticket)
			ticketBase := filepath.Base(ticket)
			ticketBytes := testutil.ReadFile(t, ticket)

			a, err := parse([]string{"store", "1", input})
			if err != nil {
				t.Fatal(err)
			}
			a.prefix = "EXAMPLE"
			a.defaultTarget = "main"

			session, err := store.Begin(context.Background(), repo)
			if err != nil {
				t.Fatal(err)
			}
			defer session.Close()

			var externalTip git.ID
			var stdout, stderr bytes.Buffer
			err = saveArtifactsWithBeforeCommit(root, a, IO{Out: &stdout, Err: &stderr}, storeInvocation{session: session}, func() error {
				tasksRepo := openFixtureRepo(t, metadata)
				head := fixtureHead(t, tasksRepo)
				edits := []git.TreeEdit{{Path: ticketBase}}
				if tc.archive {
					blob, err := tasksRepo.WriteBlob(ticketBytes)
					if err != nil {
						return err
					}
					archivePath := filepath.Join(metadata, "archive", "0", ticketBase)
					if err := os.MkdirAll(filepath.Dir(archivePath), 0755); err != nil {
						return err
					}
					testutil.WriteFile(t, archivePath, ticketBytes)
					edits = append(edits, git.TreeEdit{Path: "archive/0/" + ticketBase, ID: blob, Mode: 0100644})
				}
				if err := os.Remove(ticket); err != nil {
					return err
				}
				gittest.EditIndex(t, tasksRepo, edits...)
				tree, err := tasksRepo.IndexTree()
				if err != nil {
					return err
				}
				who, err := tasksRepo.Signatures()
				if err != nil {
					return err
				}
				externalTip, err = tasksRepo.WriteCommit(tree, []git.ID{head.ID}, who.Author, who.Committer, "external "+tc.name+"\n")
				if err != nil {
					return err
				}
				gittest.PublishRef(t, tasksRepo, store.Branch, externalTip, head.ID)
				return nil
			})
			if err == nil || !strings.Contains(err.Error(), "tasks ref differs from caller expectation") {
				t.Fatalf("saveArtifacts error = %v; want stale ref rejection", err)
			}
			if stdout.Len() != 0 {
				t.Fatalf("unexpected stdout on failure: %q", stdout.String())
			}
			ref, err := repo.Reference(store.Branch)
			if err != nil || ref.ID != externalTip {
				t.Fatalf("tasks ref = %+v (%v); want external tip %s", ref, err, externalTip)
			}
			if _, err := repo.Entry(externalTip, "storage/EXAMPLE-1/report.txt"); !git.HasCode(err, git.NotFound) {
				t.Fatalf("artifact unexpectedly committed: %v", err)
			}
			if _, err := os.Lstat(filepath.Join(metadata, "storage")); !errors.Is(err, os.ErrNotExist) {
				t.Fatalf("storage directory unexpectedly exists: %v", err)
			}
		})
	}
}
