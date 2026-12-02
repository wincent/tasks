package git

import (
	"bytes"
	"os"
	"path/filepath"
	"reflect"
	"sort"
	"strings"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

func worktreeBlobID(t *testing.T, repo *Repository, path string, data []byte) ID {
	t.Helper()
	ids, err := repo.WorktreeBlobIDs([]WorktreeBlobInput{{Path: path, Data: data}})
	if err != nil {
		t.Fatalf("WorktreeBlobIDs(%q): %v", path, err)
	}
	if len(ids) != 1 {
		t.Fatalf("WorktreeBlobIDs(%q): got %d ids, want 1", path, len(ids))
	}
	return ids[0]
}

func TestNativeExternalFilterPreflightPreservesAffectedState(t *testing.T) {
	t.Parallel()
	for _, command := range []string{"clean", "smudge", "process"} {
		t.Run(command, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			base := commitFiles(t, repo, ID{}, map[string]string{"content.txt": "base\n", "unrelated": "untouched\n", ".gitattributes": "content.txt filter=custom\n"})
			next := commitFiles(t, repo, base, map[string]string{".gitattributes": "content.txt filter=custom\n", "content.txt": "next\n"})
			publish(t, repo, "refs/heads/main", base, ID{})
			publish(t, repo, "refs/heads/next", next, ID{})
			checkoutInitial(t, repo, base)
			if err := repo.SetLocalConfig("filter.custom."+command, "never-execute-this"); err != nil {
				t.Fatal(err)
			}
			paths, _ := repo.Paths()
			before := testutil.SnapshotTree(t, root)
			err := repo.Checkout(base, next)
			if err == nil || !strings.Contains(err.Error(), "external filter") || !strings.Contains(err.Error(), "content.txt") {
				t.Fatalf("%v", err)
			}
			if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
				t.Fatal("rejected checkout modified state")
			}
			destination := filepath.Join(t.TempDir(), "worktree")
			// New worktrees only smudge; clean-only filters are not invoked there.
			if command != "clean" {
				err = repo.AddWorktree("filtered", destination, "refs/heads/next")
				if err == nil || !strings.Contains(err.Error(), "external filter") {
					t.Fatalf("%v", err)
				}
				if _, err := os.Lstat(destination); !os.IsNotExist(err) {
					t.Fatalf("created affected worktree: %v", err)
				}
				if _, err := os.Lstat(filepath.Join(paths.CommonDir, "worktrees", "filtered")); !os.IsNotExist(err) {
					t.Fatalf("created worktree registration: %v", err)
				}
			}
			expectRef(t, repo, "refs/heads/main", base)
		})
	}
}

func TestNativeUnrelatedFiltersAndNativeLineEndings(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	// A fixture-specific driver avoids inheriting an installed Git LFS command
	// before the baseline checkout. The operation under test enables it below.
	base := commitFiles(t, repo, ID{}, map[string]string{"content.txt": "base\n", "large.bin": "pointer\n", ".gitattributes": "large.bin filter=tasktool-fixture-lfs\ncontent.txt text eol=crlf\n"})
	publish(t, repo, "refs/heads/main", base, ID{})
	checkoutInitial(t, repo, base)
	for _, key := range []string{"filter.tasktool-fixture-lfs.clean", "filter.tasktool-fixture-lfs.smudge", "filter.tasktool-fixture-lfs.process"} {
		if err := repo.SetLocalConfig(key, "external-lfs"); err != nil {
			t.Fatal(err)
		}
	}
	next := commitFiles(t, repo, base, map[string]string{"content.txt": "next\n"})
	if err := repo.Checkout(base, next); err != nil {
		t.Fatal(err)
	}
	if got := string(testutil.ReadFile(t, filepath.Join(root, "content.txt"))); got != "next\r\n" {
		t.Fatalf("native smudge bypassed: %q", got)
	}
	if err := repo.ValidateWorktreePaths([]string{"content.txt"}); err != nil {
		t.Fatal(err)
	}
	blob, err := repo.WriteWorktreeBlob("content.txt", []byte("clean\r\n"))
	if err != nil {
		t.Fatal(err)
	}
	data, err := repo.Blob(blob)
	if err != nil || string(data) != "clean\n" {
		t.Fatalf("native clean: %q %v", data, err)
	}
	before := testutil.SnapshotTree(t, root)
	if err := repo.ValidateWorktreePaths([]string{"content.txt", "large.bin"}); err == nil || !strings.Contains(err.Error(), "large.bin") {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
		t.Fatal("selected-path validation wrote state")
	}
}

func TestNativeExternalMergeDriverOnlyRejectsRequiredOperation(t *testing.T) {
	t.Parallel()
	for _, scenario := range []string{"conflict", "unrelated"} {
		t.Run(scenario, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			base := commitFiles(t, repo, ID{}, map[string]string{"content.txt": "one\ntwo\nthree\n", "other": "base\n", ".gitattributes": "content.txt merge=custom\n"})
			leftFiles, rightFiles := map[string]string{"content.txt": "left\ntwo\nthree\n"}, map[string]string{"content.txt": "right\ntwo\nthree\n"}
			if scenario == "unrelated" {
				leftFiles = map[string]string{"other": "left\n"}
				rightFiles = map[string]string{"new": "right\n"}
			}
			left, right := commitFiles(t, repo, base, leftFiles), commitFiles(t, repo, base, rightFiles)
			publish(t, repo, "refs/heads/main", left, ID{})
			checkoutInitial(t, repo, left)
			if err := repo.SetLocalConfig("merge.custom.driver", "external-merge %O %A %B"); err != nil {
				t.Fatal(err)
			}
			paths, _ := repo.Paths()
			index := testutil.ReadFile(t, filepath.Join(paths.GitDir, "index"))
			content := testutil.ReadFile(t, filepath.Join(root, "content.txt"))
			_, err := repo.MergeCleanIntoIndex(right)
			if scenario == "conflict" {
				if err == nil || !strings.Contains(err.Error(), "external merge driver") || !strings.Contains(err.Error(), "content.txt") {
					t.Fatalf("%v", err)
				}
				if !bytes.Equal(index, testutil.ReadFile(t, filepath.Join(paths.GitDir, "index"))) || !bytes.Equal(content, testutil.ReadFile(t, filepath.Join(root, "content.txt"))) {
					t.Fatal("rejected driver changed affected state")
				}
				if _, err := os.Lstat(filepath.Join(paths.GitDir, "MERGE_HEAD")); !os.IsNotExist(err) {
					t.Fatalf("created merge state: %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			expectRef(t, repo, "refs/heads/main", left)
		})
	}
}

func TestNativeUnsupportedRepositoryFormatsAreNonmutating(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct{ key, value, want string }{{"extensions.objectformat", "sha256", "SHA-256"}, {"extensions.refstorage", "reftable", "reftable"}} {
		t.Run(tc.value, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			if err := repo.SetLocalConfig("core.repositoryformatversion", "1"); err != nil {
				t.Fatal(err)
			}
			if err := repo.SetLocalConfig(tc.key, tc.value); err != nil {
				t.Fatal(err)
			}
			repo.Close()
			before := testutil.SnapshotTree(t, root)
			opened, err := Open(root)
			if opened != nil {
				opened.Close()
			}
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("%v", err)
			}
			if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
				t.Fatal("modified unsupported repository")
			}
		})
	}
}

func TestWorktreeBlobIDsBatchParityAndSafety(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	base := commitFiles(t, repo, ID{}, map[string]string{
		".gitattributes": "crlf.txt text eol=crlf\nbin.dat -text\nfiltered.txt filter=custom\nutf16.txt working-tree-encoding=UTF-16\nstrict.txt text eol=lf\n",
		"plain.txt":      "hello\n",
	})
	publish(t, repo, "refs/heads/main", base, ID{})
	checkoutInitial(t, repo, base)

	if ids, err := repo.WorktreeBlobIDs(nil); err != nil || ids != nil {
		t.Fatalf("empty batch = %v, %v; want nil, nil", ids, err)
	}

	inputs := []WorktreeBlobInput{
		{Path: "plain.txt", Data: []byte("plain\n")},
		{Path: "crlf.txt", Data: []byte("one\r\ntwo\r\n")},
		{Path: "bin.dat", Data: []byte("raw\r\nbytes\x00")},
		{Path: "archive/0/empty.md", Data: []byte{}},
		{Path: "archive/1000/nested.md", Data: []byte("nested content\n")},
	}
	before := testutil.SnapshotTree(t, root)
	got, err := repo.WorktreeBlobIDs(inputs)
	if err != nil {
		t.Fatalf("WorktreeBlobIDs: %v", err)
	}
	if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
		t.Fatal("WorktreeBlobIDs modified repository state")
	}
	if len(got) != len(inputs) {
		t.Fatalf("len(got) = %d, want %d", len(got), len(inputs))
	}
	for i, input := range inputs {
		want := worktreeBlobID(t, repo, input.Path, input.Data)
		if got[i] != want {
			t.Fatalf("input %d (%q): got %s, want %s", i, input.Path, got[i], want)
		}
	}

	// Clean filter on CRLF text must match LF blob hash.
	lfID := worktreeBlobID(t, repo, "plain.txt", []byte("one\ntwo\n"))
	if got[1] != lfID {
		t.Fatalf("crlf clean hash %s != LF hash %s", got[1], lfID)
	}

	// External filter driver on a later path rejects the batch.
	if err := repo.SetLocalConfig("filter.custom.clean", "never-execute"); err != nil {
		t.Fatal(err)
	}
	if _, err := repo.WorktreeBlobIDs([]WorktreeBlobInput{
		{Path: "plain.txt", Data: []byte("ok\n")},
		{Path: "filtered.txt", Data: []byte("blocked\n")},
	}); err == nil || !strings.Contains(err.Error(), "external filter") || !strings.Contains(err.Error(), "filtered.txt") {
		t.Fatalf("expected external filter rejection, got %v", err)
	}

	// Working-tree-encoding violation on a later path rejects the batch.
	if _, err := repo.WorktreeBlobIDs([]WorktreeBlobInput{
		{Path: "plain.txt", Data: []byte("ok\n")},
		{Path: "utf16.txt", Data: []byte("missing BOM")},
	}); err == nil || !strings.Contains(err.Error(), "BOM") {
		t.Fatalf("expected encoding rejection, got %v", err)
	}

	// core.safecrlf violation rejects the batch.
	for key, value := range map[string]string{"core.autocrlf": "false", "core.safecrlf": "true"} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := repo.WorktreeBlobIDs([]WorktreeBlobInput{
		{Path: "plain.txt", Data: []byte("ok\n")},
		{Path: "strict.txt", Data: []byte("one\r\ntwo\n")},
	}); err == nil || !strings.Contains(err.Error(), "LF") {
		t.Fatalf("expected safecrlf rejection, got %v", err)
	}

	// Unsafe path rejects the batch.
	if _, err := repo.WorktreeBlobIDs([]WorktreeBlobInput{
		{Path: "plain.txt", Data: []byte("ok\n")},
		{Path: "../escape", Data: []byte("bad\n")},
	}); err == nil {
		t.Fatal("accepted unsafe path in WorktreeBlobIDs")
	}
}

func TestWriteWorktreeBlobsBatchParityAndNoOrphanBlobs(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	base := commitFiles(t, repo, ID{}, map[string]string{
		".gitattributes": "crlf.txt text eol=crlf\nbin.dat -text\nz-filtered.txt filter=custom\nz-utf16.txt working-tree-encoding=UTF-16\nz-strict.txt text eol=lf\n",
		"plain.txt":      "hello\n",
	})
	publish(t, repo, "refs/heads/main", base, ID{})
	checkoutInitial(t, repo, base)

	if ids, err := repo.WriteWorktreeBlobs(nil); err != nil || ids != nil {
		t.Fatalf("nil batch = %v, %v; want nil, nil", ids, err)
	}
	if ids, err := repo.WriteWorktreeBlobs(map[string][]byte{}); err != nil || ids != nil {
		t.Fatalf("empty batch = %v, %v; want nil, nil", ids, err)
	}

	contents := map[string][]byte{
		"plain.txt":            []byte("plain\n"),
		"crlf.txt":             []byte("one\r\ntwo\r\n"),
		"bin.dat":              []byte("raw\r\nbytes\x00"),
		"storage/1/empty.md":   {},
		"storage/10/nested.md": []byte("nested content\n"),
	}
	got, err := repo.WriteWorktreeBlobs(contents)
	if err != nil {
		t.Fatalf("WriteWorktreeBlobs: %v", err)
	}
	if len(got) != len(contents) {
		t.Fatalf("len(got) = %d, want %d", len(got), len(contents))
	}
	wantBytes := map[string][]byte{
		"plain.txt":            []byte("plain\n"),
		"crlf.txt":             []byte("one\ntwo\n"),
		"bin.dat":              []byte("raw\r\nbytes\x00"),
		"storage/1/empty.md":   {},
		"storage/10/nested.md": []byte("nested content\n"),
	}
	for path, data := range contents {
		wantID := worktreeBlobID(t, repo, path, data)
		if got[path] != wantID {
			t.Fatalf("%q: got %s, want %s", path, got[path], wantID)
		}
		blob, err := repo.Blob(got[path])
		if err != nil {
			t.Fatalf("Blob(%q): %v", path, err)
		}
		if !bytes.Equal(blob, wantBytes[path]) {
			t.Fatalf("Blob(%q) = %q, want %q", path, blob, wantBytes[path])
		}
	}

	assertNoOrphanBlob := func(t *testing.T, label string, earlierData []byte, batch map[string][]byte, wantErr string) {
		t.Helper()
		earlierID := worktreeBlobID(t, repo, "a-valid.txt", earlierData)
		before := testutil.SnapshotTree(t, root)
		ids, err := repo.WriteWorktreeBlobs(batch)
		if err == nil || (wantErr != "" && !strings.Contains(err.Error(), wantErr)) {
			t.Fatalf("%s: got ids=%v err=%v, want error containing %q", label, ids, err, wantErr)
		}
		if ids != nil {
			t.Fatalf("%s: expected nil ids on error, got %v", label, ids)
		}
		if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
			t.Fatalf("%s: rejected WriteWorktreeBlobs wrote objects or modified repository state", label)
		}
		if _, err := repo.Blob(earlierID); !HasCode(err, NotFound) {
			t.Fatalf("%s: earlier valid blob %s was written to ODB (err=%v)", label, earlierID, err)
		}
	}

	// External filter driver (clean and process) on a later path leaves no orphan blobs.
	for _, key := range []string{"clean", "process"} {
		if err := repo.SetLocalConfig("filter.custom."+key, "never-execute"); err != nil {
			t.Fatal(err)
		}
		earlier := []byte("must-not-write-external-filter-" + key + "\n")
		assertNoOrphanBlob(t, "external-filter-"+key, earlier, map[string][]byte{
			"a-valid.txt":    earlier,
			"z-filtered.txt": []byte("blocked\n"),
		}, "external filter")
		if err := repo.SetLocalConfig("filter.custom."+key, ""); err != nil {
			t.Fatal(err)
		}
	}

	// Working-tree-encoding violation on a later path leaves no orphan blobs.
	encodingEarlier := []byte("must-not-write-encoding\n")
	assertNoOrphanBlob(t, "encoding", encodingEarlier, map[string][]byte{
		"a-valid.txt": encodingEarlier,
		"z-utf16.txt": []byte("missing BOM"),
	}, "BOM")

	// core.safecrlf violation on a later path leaves no orphan blobs.
	for key, value := range map[string]string{"core.autocrlf": "false", "core.safecrlf": "true"} {
		if err := repo.SetLocalConfig(key, value); err != nil {
			t.Fatal(err)
		}
	}
	safecrlfEarlier := []byte("must-not-write-safecrlf\n")
	assertNoOrphanBlob(t, "safecrlf", safecrlfEarlier, map[string][]byte{
		"a-valid.txt":  safecrlfEarlier,
		"z-strict.txt": []byte("one\r\ntwo\n"),
	}, "LF")

	// Unsafe path leaves no orphan blobs.
	unsafeEarlier := []byte("must-not-write-unsafe-path\n")
	assertNoOrphanBlob(t, "unsafe-path", unsafeEarlier, map[string][]byte{
		"a-valid.txt": unsafeEarlier,
		"../escape":   []byte("bad\n"),
	}, "")
}

func TestChangedOperationPathsDeduplicatesModifiedAndHandlesTypeChanges(t *testing.T) {
	t.Parallel()
	repo, _ := fixture(t, false)
	writeBlob := func(body string) ID {
		t.Helper()
		id, err := repo.WriteBlob([]byte(body))
		if err != nil {
			t.Fatal(err)
		}
		return id
	}
	makeCommit := func(parent ID, edits []TreeEdit) ID {
		t.Helper()
		tree, err := repo.EditTree(parent, edits)
		if err != nil {
			t.Fatal(err)
		}
		var parents []ID
		if parent != (ID{}) {
			parents = []ID{parent}
		}
		id, err := repo.WriteCommit(tree, parents, testSignature, testSignature, "commit\n")
		if err != nil {
			t.Fatal(err)
		}
		return id
	}

	base := makeCommit(ID{}, []TreeEdit{
		{Path: "mod.txt", ID: writeBlob("v1\n"), Mode: 0100644},
		{Path: "exec.sh", ID: writeBlob("#!/bin/sh\n"), Mode: 0100644},
		{Path: "deleted.txt", ID: writeBlob("bye\n"), Mode: 0100644},
		{Path: "unchanged.txt", ID: writeBlob("same\n"), Mode: 0100644},
		{Path: "link-to-file", ID: writeBlob("target"), Mode: 0120000},
		{Path: "file-to-link", ID: writeBlob("regular\n"), Mode: 0100644},
		{Path: "link-to-link", ID: writeBlob("old-target"), Mode: 0120000},
	})
	target := makeCommit(base, []TreeEdit{
		{Path: "mod.txt", ID: writeBlob("v2\n"), Mode: 0100644},
		{Path: "exec.sh", ID: writeBlob("#!/bin/sh\n"), Mode: 0100755},
		{Path: "deleted.txt"},
		{Path: "added.txt", ID: writeBlob("hi\n"), Mode: 0100644},
		{Path: "link-to-file", ID: writeBlob("now regular\n"), Mode: 0100644},
		{Path: "file-to-link", ID: writeBlob("target"), Mode: 0120000},
		{Path: "link-to-link", ID: writeBlob("new-target"), Mode: 0120000},
	})

	got, err := repo.changedOperationPathsForTesting(base, target)
	if err != nil {
		t.Fatalf("changedOperationPathsForTesting: %v", err)
	}
	want := []string{
		"added.txt",
		"deleted.txt",
		"exec.sh",
		"file-to-link",
		"link-to-file",
		"mod.txt",
	}
	sort.Strings(got)
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("changedOperationPathsForTesting = %v, want %v (no duplicates)", got, want)
	}
}

func TestWorktreeCleanBatchEncodingFiltersAndEdgeCases(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	longDriver := strings.Repeat("d", 140)
	attrs := strings.Join([]string{
		"crlf.txt text eol=crlf",
		"utf16.txt working-tree-encoding=UTF-16BE-BOM",
		"utf8.txt working-tree-encoding=UTF-8",
		"bool-enc.txt working-tree-encoding",
		"smudge-only.txt filter=smudgeonly",
		"long-filter.txt filter=" + longDriver,
	}, "\n") + "\n"
	base := commitFiles(t, repo, ID{}, map[string]string{
		".gitattributes": attrs,
		"plain.txt":      "hello\n",
	})
	publish(t, repo, "refs/heads/main", base, ID{})
	checkoutInitial(t, repo, base)

	// A smudge-only filter does not block clean operations.
	if err := repo.SetLocalConfig("filter.smudgeonly.smudge", "never-execute"); err != nil {
		t.Fatal(err)
	}
	if err := repo.SetLocalConfig("core.checkRoundtripEncoding", "UTF-16BE-BOM"); err != nil {
		t.Fatal(err)
	}

	// Empty ValidateWorktreeContents succeeds.
	if err := repo.ValidateWorktreeContents(nil); err != nil {
		t.Fatalf("ValidateWorktreeContents(nil): %v", err)
	}
	if err := repo.ValidateWorktreeContents(map[string][]byte{}); err != nil {
		t.Fatalf("ValidateWorktreeContents(empty): %v", err)
	}

	// Valid UTF-16BE with BOM, CRLF, plain, empty, explicit UTF-8, smudge-only,
	// plus adjacent inputs sharing the exact same backing slice (as in archive moves).
	shared := []byte("shared archive bytes\n")
	utf16Valid := []byte("\xfe\xff\x00A\x00\n")
	inputs := []WorktreeBlobInput{
		{Path: "plain.txt", Data: shared},
		{Path: "archive/0/plain.txt", Data: shared},
		{Path: "crlf.txt", Data: []byte("a\r\nb\r\n")},
		{Path: "utf16.txt", Data: utf16Valid},
		{Path: "utf8.txt", Data: []byte("utf8\n")},
		{Path: "smudge-only.txt", Data: []byte("clean ok\n")},
		{Path: "empty.txt", Data: []byte{}},
	}
	ids, err := repo.WorktreeBlobIDs(inputs)
	if err != nil {
		t.Fatalf("WorktreeBlobIDs: %v", err)
	}
	if ids[0] != ids[1] {
		t.Fatalf("shared backing slice hashes differ: %s vs %s", ids[0], ids[1])
	}
	contents := map[string][]byte{
		"plain.txt":       shared,
		"crlf.txt":        []byte("a\r\nb\r\n"),
		"utf16.txt":       utf16Valid,
		"utf8.txt":        []byte("utf8\n"),
		"smudge-only.txt": []byte("clean ok\n"),
		"empty.txt":       {},
	}
	if err := repo.ValidateWorktreeContents(contents); err != nil {
		t.Fatalf("ValidateWorktreeContents: %v", err)
	}
	written, err := repo.WriteWorktreeBlobs(contents)
	if err != nil {
		t.Fatalf("WriteWorktreeBlobs: %v", err)
	}
	for path, data := range contents {
		single, err := repo.WriteWorktreeBlob(path, data)
		if err != nil {
			t.Fatalf("WriteWorktreeBlob(%q): %v", path, err)
		}
		if written[path] != single {
			t.Fatalf("%q: batch %s != single %s", path, written[path], single)
		}
	}
	utf16Blob, err := repo.Blob(written["utf16.txt"])
	if err != nil || string(utf16Blob) != "A\n" {
		t.Fatalf("cleaned utf16 blob = %q, %v; want %q", utf16Blob, err, "A\n")
	}

	// Reject boolean working-tree-encoding attribute.
	for _, check := range []struct {
		name string
		fn   func() error
	}{
		{"WorktreeBlobIDs", func() error {
			_, err := repo.WorktreeBlobIDs([]WorktreeBlobInput{{Path: "bool-enc.txt", Data: []byte("x\n")}})
			return err
		}},
		{"ValidateWorktreeContents", func() error {
			return repo.ValidateWorktreeContents(map[string][]byte{"bool-enc.txt": []byte("x\n")})
		}},
		{"WriteWorktreeBlobs", func() error {
			_, err := repo.WriteWorktreeBlobs(map[string][]byte{"bool-enc.txt": []byte("x\n")})
			return err
		}},
	} {
		if err := check.fn(); err == nil || !strings.Contains(err.Error(), "unsupported") {
			t.Fatalf("%s on boolean working-tree-encoding = %v, want unsupported error", check.name, err)
		}
	}

	// Reject non-roundtrip UTF-16LE (BOM flips to BE on roundtrip) in batch.
	if err := repo.ValidateWorktreeContents(map[string][]byte{"utf16.txt": []byte("\xff\xfeA\x00")}); err == nil || !strings.Contains(err.Error(), "roundtrip") {
		t.Fatalf("ValidateWorktreeContents non-roundtrip UTF-16 = %v, want roundtrip error", err)
	}

	// Reject long driver name (>128 byte config key, heap path) and leave no orphan blobs.
	if err := repo.SetLocalConfig("filter."+longDriver+".clean", "never-execute"); err != nil {
		t.Fatal(err)
	}
	before := testutil.SnapshotTree(t, root)
	if _, err := repo.WriteWorktreeBlobs(map[string][]byte{
		"a-unique.txt":    []byte("must-not-persist-long-driver\n"),
		"long-filter.txt": []byte("blocked\n"),
	}); err == nil || !strings.Contains(err.Error(), "external filter") {
		t.Fatalf("long driver WriteWorktreeBlobs = %v, want external filter error", err)
	}
	if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
		t.Fatal("rejected long-driver WriteWorktreeBlobs modified repository state")
	}

	// Reject embedded NUL in path.
	if _, err := repo.WorktreeBlobIDs([]WorktreeBlobInput{{Path: "bad\x00path", Data: []byte("x\n")}}); err == nil {
		t.Fatal("accepted NUL byte in path")
	}
}
