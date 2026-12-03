package store

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/git"
	"github.com/wincent/tasks/internal/gittest"
	"github.com/wincent/tasks/internal/testutil"
)

func literalDirNames(t *testing.T, dir string) []string {
	t.Helper()
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	names := make([]string, 0, len(entries))
	for _, entry := range entries {
		names = append(names, entry.Name())
	}
	return names
}

func TestInstallTaskRenameRollbackNonAlias(t *testing.T) {
	t.Parallel()
	for _, failure := range []string{"destination-sync", "source-changed", "source-sync", "post-install"} {
		t.Run(failure, func(t *testing.T) {
			t.Parallel()
			root := t.TempDir()
			srcName := "EXAMPLE-1 Old.md"
			dstName := "EXAMPLE-1 New.md"
			original := []byte("# EXAMPLE-1: Old\n\nStatus: open\n")
			updated := []byte("# EXAMPLE-1: New\n\nStatus: open\n")
			srcPath := filepath.Join(root, srcName)
			dstPath := filepath.Join(root, dstName)
			testutil.WriteFile(t, srcPath, original)
			srcInfo, err := os.Lstat(srcPath)
			if err != nil {
				t.Fatal(err)
			}

			rename := &taskRename{source: srcName, destination: dstName, alias: false, srcInfo: srcInfo}
			syncErr := errors.New("injected sync failure")
			syncCalls := 0
			installed, err := installTaskRename(root, rename, updated, original, func(string) error {
				syncCalls++
				switch {
				case failure == "destination-sync" && syncCalls == 1:
					return syncErr
				case failure == "source-changed" && syncCalls == 1:
					if err := os.Rename(srcPath, srcPath+".orig"); err != nil {
						t.Fatal(err)
					}
					testutil.WriteFile(t, srcPath, []byte("replaced\n"))
				case failure == "source-sync" && syncCalls == 2:
					return syncErr
				}
				return nil
			})
			if failure == "post-install" {
				if err != nil {
					t.Fatalf("installTaskRename() unexpected error: %v", err)
				}
			} else if err == nil {
				t.Fatalf("installTaskRename() expected error for %s", failure)
			}
			installed.syncDirectory = func(string) error { return nil }
			if err := installed.rollback(); err != nil {
				t.Fatalf("rollback() failed: %v", err)
			}
			if _, err := os.Lstat(dstPath); !errors.Is(err, os.ErrNotExist) {
				t.Fatalf("destination remained after rollback: %v", err)
			}
			if failure == "source-changed" {
				if got := string(testutil.ReadFile(t, srcPath)); got != "replaced\n" {
					t.Fatalf("rollback overwrote replacement source: %q", got)
				}
				return
			}
			if got := string(testutil.ReadFile(t, srcPath)); got != string(original) {
				t.Fatalf("source after rollback = %q, want %q", got, original)
			}
		})
	}
}

func TestInstallTaskRenameRollbackAlias(t *testing.T) {
	t.Parallel()
	for _, failure := range []string{"backup-sync", "destination-sync", "final-sync", "post-install"} {
		t.Run(failure, func(t *testing.T) {
			t.Parallel()
			root := t.TempDir()
			srcName := "EXAMPLE-1 Old.md"
			dstName := "EXAMPLE-1 old.md"
			original := []byte("# EXAMPLE-1: Old\n\nStatus: open\n")
			updated := []byte("# EXAMPLE-1: old\n\nStatus: open\n")
			srcPath := filepath.Join(root, srcName)
			testutil.WriteFile(t, srcPath, original)
			srcInfo, err := os.Lstat(srcPath)
			if err != nil {
				t.Fatal(err)
			}

			rename := &taskRename{source: srcName, destination: dstName, alias: true, srcInfo: srcInfo}
			syncErr := errors.New("injected sync failure")
			syncCalls := 0
			installed, err := installTaskRename(root, rename, updated, original, func(string) error {
				syncCalls++
				switch {
				case failure == "backup-sync" && syncCalls == 1:
					return syncErr
				case failure == "destination-sync" && syncCalls == 2:
					return syncErr
				case failure == "final-sync" && syncCalls == 3:
					return syncErr
				}
				return nil
			})
			if failure == "post-install" {
				if err != nil {
					t.Fatalf("installTaskRename() unexpected error: %v", err)
				}
				if !testutil.HasLiteralEntry(t, root, dstName) {
					t.Fatalf("missing literal destination %q in %v", dstName, literalDirNames(t, root))
				}
			} else if err == nil {
				t.Fatalf("installTaskRename() expected error for %s", failure)
			}
			installed.syncDirectory = func(string) error { return nil }
			if err := installed.rollback(); err != nil {
				t.Fatalf("rollback() failed: %v", err)
			}
			if !testutil.HasLiteralEntry(t, root, srcName) {
				t.Fatalf("missing literal source %q after rollback in %v", srcName, literalDirNames(t, root))
			}
			if testutil.HasLiteralEntry(t, root, dstName) {
				t.Fatalf("destination %q remained after rollback in %v", dstName, literalDirNames(t, root))
			}
			for _, name := range literalDirNames(t, root) {
				if strings.HasPrefix(name, ".task-") {
					t.Fatalf("temporary file %q leaked after rollback", name)
				}
			}
			if got := string(testutil.ReadFile(t, srcPath)); got != string(original) {
				t.Fatalf("source after rollback = %q, want %q", got, original)
			}
		})
	}
}

func TestSessionRenameTaskAndCaseOnly(t *testing.T) {
	t.Parallel()
	repo, st, _ := fixture(t)
	ctx := context.Background()
	initial := "# EXAMPLE-1: Old Title\n\nStatus: open\n\n## Description\n\nOriginal.\n"
	other := "# EXAMPLE-2: Other\n\nStatus: open\n\n## Description\n\nUntouched.\n"
	if _, err := commitTestFiles(ctx, repo, map[string][]byte{
		"EXAMPLE-1 Old Title.md": []byte(initial),
		"EXAMPLE-2 Other.md":     []byte(other),
	}, options()); err != nil {
		t.Fatal(err)
	}
	// Leave unrelated local edit on EXAMPLE-2; rename of EXAMPLE-1 must preserve it.
	dirtyOther := other + "\nManual edit\n"
	testutil.WriteFile(t, filepath.Join(st.Path, "EXAMPLE-2 Other.md"), []byte(dirtyOther))

	withSession(t, repo, func(session *Session) {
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
		// Rename to a case-only variant first.
		caseTitle := "old title"
		caseName := TaskFilename("EXAMPLE-1", caseTitle)
		caseContent := "# EXAMPLE-1: old title\n\nStatus: open\n\n## Description\n\nOriginal.\n"
		if _, err := session.CommitFiles(map[string][]byte{
			filepath.Base(task.Path): nil,
			caseName:                 []byte(caseContent),
		}, CommitOptions{
			Signature:    signature,
			Message:      "chore: edit EXAMPLE-1",
			ExpectedRefs: map[string]git.ID{Branch: head.ID},
			rename: &taskRename{
				prefix:      "EXAMPLE",
				number:      1,
				source:      filepath.Base(task.Path),
				destination: caseName,
			},
		}); err != nil {
			t.Fatalf("case-only rename failed: %v", err)
		}
		if !testutil.HasLiteralEntry(t, st.Path, caseName) || testutil.HasLiteralEntry(t, st.Path, "EXAMPLE-1 Old Title.md") {
			t.Fatalf("unexpected entries after case-only rename: %v", literalDirNames(t, st.Path))
		}
		if got := string(testutil.ReadFile(t, filepath.Join(st.Path, caseName))); got != caseContent {
			t.Fatalf("case-only renamed content = %q", got)
		}
		if got := string(testutil.ReadFile(t, filepath.Join(st.Path, "EXAMPLE-2 Other.md"))); got != dirtyOther {
			t.Fatalf("unrelated dirty file changed: %q", got)
		}
		changes, err := st.Repository.Status(true)
		if err != nil {
			t.Fatal(err)
		}
		for _, change := range changes {
			if change.Path != "EXAMPLE-2 Other.md" {
				t.Fatalf("unexpected status entry after case-only rename: %+v", change)
			}
		}
	})
}

func TestSessionRenameCollisionsAndDirtyRejected(t *testing.T) {
	t.Parallel()
	repo, st, _ := fixture(t)
	ctx := context.Background()
	initial := "# EXAMPLE-1: First\n\nStatus: open\n\n## Description\n\nBody.\n"
	if _, err := commitTestFiles(ctx, repo, map[string][]byte{
		"EXAMPLE-1 First.md": []byte(initial),
	}, options()); err != nil {
		t.Fatal(err)
	}

	// Collision with a distinct existing file on case-insensitive FS (lowercase prefix).
	if testutil.IsCaseInsensitiveDir(t, st.Path) {
		blocker := filepath.Join(st.Path, "example-1 second.md")
		testutil.WriteFile(t, blocker, []byte("keep me\n"))
		withSession(t, repo, func(session *Session) {
			preview, err := session.Preview("EXAMPLE")
			if err != nil {
				t.Fatal(err)
			}
			defer preview.Close()
			head, err := preview.Head()
			if err != nil {
				t.Fatal(err)
			}
			_, err = session.CommitFiles(map[string][]byte{
				"EXAMPLE-1 First.md":  nil,
				"EXAMPLE-1 Second.md": []byte("# EXAMPLE-1: Second\n\nStatus: open\n\n## Description\n\nBody.\n"),
			}, CommitOptions{
				Signature:    signature,
				Message:      "chore: edit EXAMPLE-1",
				ExpectedRefs: map[string]git.ID{Branch: head.ID},
				rename: &taskRename{
					prefix:      "EXAMPLE",
					number:      1,
					source:      "EXAMPLE-1 First.md",
					destination: "EXAMPLE-1 Second.md",
				},
			})
			if err == nil || !strings.Contains(err.Error(), "destination path already exists") {
				t.Fatalf("expected collision error, got %v", err)
			}
		})
		if got := string(testutil.ReadFile(t, blocker)); got != "keep me\n" {
			t.Fatalf("collision blocker modified: %q", got)
		}
		if err := os.Remove(blocker); err != nil {
			t.Fatal(err)
		}
	}

	// Collision with a staged-only index entry at destination.
	blob, err := repo.WriteBlob([]byte("staged collision\n"))
	if err != nil {
		t.Fatal(err)
	}
	gittest.EditIndex(t, st.Repository, git.TreeEdit{Path: "EXAMPLE-1 Staged.md", ID: blob, Mode: 0100644})
	withSession(t, repo, func(session *Session) {
		preview, err := session.Preview("EXAMPLE")
		if err != nil {
			t.Fatal(err)
		}
		defer preview.Close()
		head, err := preview.Head()
		if err != nil {
			t.Fatal(err)
		}
		_, err = session.CommitFiles(map[string][]byte{
			"EXAMPLE-1 First.md":  nil,
			"EXAMPLE-1 Staged.md": []byte("# EXAMPLE-1: Staged\n\nStatus: open\n\n## Description\n\nBody.\n"),
		}, CommitOptions{
			Signature:    signature,
			Message:      "chore: edit EXAMPLE-1",
			ExpectedRefs: map[string]git.ID{Branch: head.ID},
			rename: &taskRename{
				prefix:      "EXAMPLE",
				number:      1,
				source:      "EXAMPLE-1 First.md",
				destination: "EXAMPLE-1 Staged.md",
			},
		})
		if err == nil || !strings.Contains(err.Error(), "duplicate path in the task index") {
			t.Fatalf("expected index collision error, got %v", err)
		}
	})
}

func TestSessionRenameTaskSlashFilenameValidation(t *testing.T) {
	t.Parallel()
	repo, st, _ := fixture(t)
	for key, value := range map[string]string{"user.name": "Task Test", "user.email": "task@example.invalid"} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	ctx := context.Background()
	initial := "# EXAMPLE-1: Plain title\n\nStatus: open\n\n## Description\n\nBody.\n"
	if _, err := commitTestFiles(ctx, repo, map[string][]byte{
		"EXAMPLE-1 Plain title.md": []byte(initial),
	}, options()); err != nil {
		t.Fatal(err)
	}

	withSession(t, repo, func(session *Session) {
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

		// Reject literal forward slash and backslash in destination filenames.
		for _, badName := range []string{
			"EXAMPLE-1 bad/name.md",
			`EXAMPLE-1 bad\name.md`,
		} {
			if _, err := session.RenameTask(preview, head.ID, task, badName, []byte(initial), "chore: edit EXAMPLE-1"); err == nil {
				t.Fatalf("RenameTask accepted %q", badName)
			}
		}

		// Accept encoded U+2215 filename produced by TaskFilename.
		slashTitle := "Move ADRs from docs/adr/ to docs/adrs/"
		encodedName := TaskFilename("EXAMPLE-1", slashTitle)
		updated := "# EXAMPLE-1: " + slashTitle + "\n\nStatus: open\n\n## Description\n\nBody.\n"
		gotPath, err := session.RenameTask(preview, head.ID, task, encodedName, []byte(updated), "chore: edit EXAMPLE-1")
		if err != nil {
			t.Fatalf("RenameTask(%q) failed: %v", encodedName, err)
		}
		if filepath.Base(gotPath) != encodedName {
			t.Fatalf("RenameTask path = %q; want basename %q", gotPath, encodedName)
		}
		if !testutil.HasLiteralEntry(t, st.Path, encodedName) {
			t.Fatalf("missing literal encoded file %q in %v", encodedName, literalDirNames(t, st.Path))
		}
		scanned, err := preview.scanFull(true)
		if err != nil || len(scanned) != 1 || scanned[0].Title != slashTitle {
			t.Fatalf("scanFull() after slash rename = (%+v, %v); want title %q", scanned, err, slashTitle)
		}
	})
}
