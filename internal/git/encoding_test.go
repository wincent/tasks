package git

import (
	"bytes"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"syscall"
	"testing"

	"github.com/wincent/tasks/internal/testutil"
)

// These are independently specified byte fixtures, not output captured from a
// Git subprocess. No Git executable or additional encoding library is needed.
func TestNativeEncodingKnownBytes(t *testing.T) {
	t.Parallel()
	for _, tt := range []struct {
		encoding string
		worktree string
		utf8     string
	}{
		{"ISO-8859-1", "caf\xe9\n", "café\n"},
		{"latin-1", "caf\xe9\n", "café\n"},
		{"WINDOWS-1252", "\x80\n", "€\n"},
		{"SHIFT-JIS", "\x82\xa0\n", "あ\n"},
		{"UTF-16LE", "A\x00\xe9\x00\n\x00", "Aé\n"},
		{"UTF-16BE", "\x00A\x00\xe9\x00\n", "Aé\n"},
		{"UTF-16LE-BOM", "\xff\xfeA\x00\xe9\x00\n\x00", "Aé\n"},
		{"UTF-16BE-BOM", "\xfe\xff\x00A\x00\xe9\x00\n", "Aé\n"},
		{"UTF-32LE", "A\x00\x00\x00\xe9\x00\x00\x00\n\x00\x00\x00", "Aé\n"},
		{"UTF-32BE", "\x00\x00\x00A\x00\x00\x00\xe9\x00\x00\x00\n", "Aé\n"},
	} {
		t.Run(tt.encoding, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			attributes := "content.txt working-tree-encoding=" + tt.encoding + " -text\n"
			tip := commitFiles(t, repo, ID{}, map[string]string{".gitattributes": attributes, "content.txt": tt.utf8})
			publish(t, repo, "refs/heads/main", tip, ID{})
			checkoutInitial(t, repo, tip)
			if got := testutil.ReadFile(t, filepath.Join(root, "content.txt")); string(got) != tt.worktree {
				t.Fatalf("smudge: %x, want %x", got, tt.worktree)
			}
			id, err := repo.WriteWorktreeBlob("content.txt", []byte(tt.worktree))
			if err != nil {
				t.Fatal(err)
			}
			got, err := repo.Blob(id)
			if err != nil || string(got) != tt.utf8 {
				t.Fatalf("clean: %x %v, want %x", got, err, tt.utf8)
			}
		})
	}
}

func TestNativeEncodingBOMAndInvalidClean(t *testing.T) {
	t.Parallel()
	for _, tt := range []struct {
		name, encoding, data, want, errorText string
	}{
		{"utf16-le", "UTF-16", "\xff\xfeA\x00", "A", ""},
		{"utf16-be", "UTF-16", "\xfe\xff\x00A", "A", ""},
		{"utf32-le", "UTF-32", "\xff\xfe\x00\x00A\x00\x00\x00", "A", ""},
		{"utf32-be", "UTF-32", "\x00\x00\xfe\xff\x00\x00\x00A", "A", ""},
		{"empty-utf16", "UTF-16", "", "", ""},
		{"empty-unknown", "not-a-real-encoding", "", "", ""},
		{"required16", "UTF-16", "A\x00", "", "BOM is required"},
		{"required32", "utf32", "A\x00\x00\x00", "", "BOM is required"},
		{"prohibited16le", "UTF-16LE", "\xff\xfeA\x00", "", "BOM is prohibited"},
		{"prohibited16be", "utf16be", "\xff\xfeA\x00", "", "BOM is prohibited"},
		{"prohibited32le", "UTF-32LE", "\xff\xfe\x00\x00A\x00\x00\x00", "", "BOM is prohibited"},
		{"prohibited32be", "UTF-32BE", "\x00\x00\xfe\xff\x00\x00\x00A", "", "BOM is prohibited"},
		{"truncated", "UTF-16LE", "A", "", "invalid"},
		{"surrogate", "UTF-16LE", "\x00\xd8", "", "invalid"},
		{"invalid-scalar", "UTF-32LE", "\x00\x00\x11\x00", "", "invalid"},
		{"invalid-scalar-be", "UTF-32BE", "\x00\x11\x00\x00", "", "invalid"},
		{"surrogate32", "UTF-32LE", "\x00\xd8\x00\x00", "", "invalid"},
		{"max-scalar", "UTF-32LE", "\xff\xff\x10\x00", "\xf4\x8f\xbf\xbf", ""},
		{"unknown", "not-a-real-encoding", "A", "", "does not support"},
		// Git treats this spelling as UTF-16 on input, including opposite-endian BOMs.
		{"le-bom-accepts-be", "UTF-16LE-BOM", "\xfe\xff\x00A", "A", ""},
		{"be-bom-accepts-le", "UTF-16BE-BOM", "\xff\xfeA\x00", "A", ""},
	} {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("content.txt working-tree-encoding="+tt.encoding+" -text\n"))
			before := testutil.SnapshotTree(t, root)
			id, err := repo.WriteWorktreeBlob("content.txt", []byte(tt.data))
			if tt.errorText != "" {
				if err == nil || !strings.Contains(err.Error(), tt.errorText) || !strings.Contains(err.Error(), "content.txt") {
					t.Fatalf("expected %s for content.txt, got %v", tt.errorText, err)
				}
				if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
					t.Fatal("failed clean wrote repository state")
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			got, err := repo.Blob(id)
			if err != nil || string(got) != tt.want {
				t.Fatalf("%x %v, want %x", got, err, tt.want)
			}
		})
	}
}

func TestNativeEncodingAttributeStates(t *testing.T) {
	t.Parallel()
	for _, attribute := range []string{"", "!working-tree-encoding", "working-tree-encoding=", "working-tree-encoding=UTF-8", "working-tree-encoding=uTf8", "working-tree-encoding", "-working-tree-encoding"} {
		t.Run(attribute, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("content.txt -text "+attribute+"\n"))
			input := []byte{0xff, 0, '\r', '\n'} // UTF-8 is a bypass, not validation.
			id, err := repo.WriteWorktreeBlob("content.txt", input)
			if attribute == "working-tree-encoding" || attribute == "-working-tree-encoding" || attribute == "working-tree-encoding=" {
				if err == nil || !strings.Contains(err.Error(), "true/false and empty assignments") ||
					!strings.Contains(err.Error(), "working-tree-encoding=UTF-8") || !strings.Contains(err.Error(), "!working-tree-encoding") {
					t.Fatalf("expected boolean/empty encoding refusal with bypass guidance: %v", err)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			got, err := repo.Blob(id)
			if err != nil || !bytes.Equal(got, input) {
				t.Fatalf("bypass: %x %v", got, err)
			}
		})
	}
}

func TestNativeEncodingRoundtripConfigurationIsPerHandle(t *testing.T) {
	t.Parallel()
	// Reading a BE BOM through UTF-16LE-BOM is valid, but writing it back
	// produces LE bytes. This provides a deterministic lossy roundtrip.
	for _, list := range []string{"", "SHIFT-JIS", "UTF-16LE", "XUTF-16LE-BOM", "utf-16le-bom", "ASCII,\tUTF-16LE-BOM, SHIFT-JIS"} {
		t.Run(list, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("content.txt working-tree-encoding=UTF-16LE-BOM -text\n"))
			if err := repo.SetLocalConfig("core.checkRoundtripEncoding", list); err != nil {
				t.Fatal(err)
			}
			_, err := repo.WriteWorktreeBlob("content.txt", []byte("\xfe\xff\x00A"))
			wantError := list == "utf-16le-bom" || strings.HasPrefix(list, "ASCII,")
			if wantError {
				if err == nil || !strings.Contains(err.Error(), "roundtrip") {
					t.Fatalf("expected roundtrip error, got %v", err)
				}
			} else if err != nil {
				t.Fatal(err)
			}
			other, otherRoot := fixture(t, false)
			testutil.WriteFile(t, filepath.Join(otherRoot, ".gitattributes"), []byte("content.txt working-tree-encoding=UTF-16LE-BOM -text\n"))
			if _, err := other.WriteWorktreeBlob("content.txt", []byte("\xfe\xff\x00A")); err != nil {
				t.Fatalf("configuration leaked across handles: %v", err)
			}
		})
	}
}

func TestNativeEncodingUTF16BEBOMStatusAndRoundtrip(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	tip := commitFiles(t, repo, ID{}, map[string]string{
		".gitattributes": "content.txt working-tree-encoding=UTF-16BE-BOM -text\n",
		"content.txt":    "Aé\n",
	})
	publish(t, repo, "refs/heads/main", tip, ID{})
	checkoutInitial(t, repo, tip)
	if got := testutil.ReadFile(t, filepath.Join(root, "content.txt")); string(got) != "\xfe\xff\x00A\x00\xe9\x00\n" {
		t.Fatalf("smudge: %x", got)
	}
	if changes, err := repo.Status(false); err != nil || len(changes) != 0 {
		t.Fatalf("status after UTF-16BE-BOM checkout: %+v %v", changes, err)
	}
	if err := repo.SetLocalConfig("core.checkRoundtripEncoding", "UTF-16BE-BOM"); err != nil {
		t.Fatal(err)
	}
	id, err := repo.WriteWorktreeBlob("content.txt", []byte("\xfe\xff\x00A\x00\xe9\x00\n"))
	if err != nil {
		t.Fatalf("clean BE BOM with roundtrip enabled: %v", err)
	}
	if got, err := repo.Blob(id); err != nil || string(got) != "Aé\n" {
		t.Fatalf("cleaned blob: %x %v", got, err)
	}
	if _, err := repo.WriteWorktreeBlob("content.txt", []byte("\xff\xfeA\x00")); err == nil || !strings.Contains(err.Error(), "roundtrip") {
		t.Fatalf("expected roundtrip error for LE BOM under UTF-16BE-BOM, got %v", err)
	}
}

func TestNativeEncodingCRLFIdentAndSymlink(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	attrs := "content.txt working-tree-encoding=UTF-16LE text eol=crlf ident\nlink working-tree-encoding=not-a-real-encoding\nplain.txt text eol=crlf\n"
	blob, err := repo.WriteBlob([]byte("$Id$\ncafé\n"))
	if err != nil {
		t.Fatal(err)
	}
	link, err := repo.WriteBlob([]byte("content.txt"))
	if err != nil {
		t.Fatal(err)
	}
	base := commitFiles(t, repo, ID{}, map[string]string{".gitattributes": attrs, "plain.txt": "plain\n"})
	tree, err := repo.EditTree(base, []TreeEdit{{Path: "content.txt", ID: blob, Mode: 0100644}, {Path: "link", ID: link, Mode: 0120000}})
	if err != nil {
		t.Fatal(err)
	}
	tip, err := repo.WriteCommit(tree, []ID{base}, testSignature, testSignature, "encoded fixture\n")
	if err != nil {
		t.Fatal(err)
	}
	publish(t, repo, "refs/heads/main", tip, ID{})
	checkoutInitial(t, repo, tip)
	want := "$Id: " + blob.String() + " $\r\ncafé\r\n"
	var encoded []byte
	for _, r := range want {
		encoded = append(encoded, byte(r), byte(r>>8))
	}
	got := testutil.ReadFile(t, filepath.Join(root, "content.txt"))
	if !bytes.Equal(got, encoded) {
		t.Fatalf("CRLF/ident/encoding smudge ordering: %x, want %x", got, encoded)
	}
	cleaned, err := repo.WriteWorktreeBlob("content.txt", got)
	if err != nil || cleaned != blob {
		t.Fatalf("encoding/ident/CRLF clean ordering: %s %v, want %s", cleaned, err, blob)
	}
	if got := string(testutil.ReadFile(t, filepath.Join(root, "plain.txt"))); got != "plain\r\n" {
		t.Fatalf("unrelated native transform: %q", got)
	}
	if got, err := os.Readlink(filepath.Join(root, "link")); err != nil || got != "content.txt" {
		t.Fatalf("symlink transformed: %q %v", got, err)
	}
}

func TestNativeEncodingCheckoutFailurePreflight(t *testing.T) {
	t.Parallel()
	for _, data := range []string{"unrepresentable €\n", "invalid \xff\n", "overlong \xc0\xaf", "surrogate \xed\xa0\x80", "out-of-range \xf4\x90\x80\x80"} {
		t.Run(data, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			base := commitFiles(t, repo, ID{}, map[string]string{"a.txt": "before\n", "z.txt": "before\n"})
			publish(t, repo, "refs/heads/main", base, ID{})
			checkoutInitial(t, repo, base)
			next := commitFiles(t, repo, base, map[string]string{"a.txt": "after\n", "z.txt": data, ".gitattributes": "z.txt working-tree-encoding=ISO-8859-1\n"})
			publish(t, repo, "refs/heads/next", next, ID{})
			before := testutil.SnapshotTree(t, root)
			if err := repo.Checkout(base, next); err == nil || !strings.Contains(err.Error(), "working-tree-encoding") {
				t.Fatalf("expected encoding failure, got %v", err)
			}
			if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
				t.Fatal("failed encoding checkout mutated files/index/objects/refs")
			}
			destination := filepath.Join(t.TempDir(), "encoded-worktree")
			if err := repo.AddWorktree("encoded", destination, "refs/heads/next"); err == nil || !strings.Contains(err.Error(), "working-tree-encoding") {
				t.Fatalf("expected worktree encoding failure, got %v", err)
			}
			if _, err := os.Lstat(destination); !os.IsNotExist(err) {
				t.Fatalf("failed preflight created worktree: %v", err)
			}
			if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
				t.Fatal("failed encoding preflight created worktree registration")
			}
		})
	}
}

func TestNativeEncodingMergeConflictAndPreflight(t *testing.T) {
	t.Parallel()
	t.Run("conflict", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": "content.txt working-tree-encoding=ISO-8859-1 -text\n",
			"content.txt":    "base\n",
		})
		left := commitFiles(t, repo, base, map[string]string{"content.txt": "left\n"})
		right := commitFiles(t, repo, base, map[string]string{"content.txt": "right €\n"})
		publish(t, repo, "refs/heads/main", left, ID{})
		checkoutInitial(t, repo, left)
		before := testutil.SnapshotTree(t, root)
		if _, err := repo.MergeCleanIntoIndex(right); !errors.Is(err, ErrMergeConflict) {
			t.Fatalf("expected ErrMergeConflict, got %v", err)
		}
		if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
			t.Fatal("conflicted merge with unrepresentable encoding mutated state")
		}
	})
	t.Run("clean-preflight", func(t *testing.T) {
		t.Parallel()
		repo, root := fixture(t, false)
		base := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": "content.txt working-tree-encoding=ISO-8859-1 -text\n",
			"content.txt":    "base\n",
			"other.txt":      "base\n",
		})
		left := commitFiles(t, repo, base, map[string]string{"other.txt": "left\n"})
		right := commitFiles(t, repo, base, map[string]string{"content.txt": "right €\n"})
		publish(t, repo, "refs/heads/main", left, ID{})
		checkoutInitial(t, repo, left)
		before := testutil.SnapshotTree(t, root)
		if _, err := repo.MergeCleanIntoIndex(right); err == nil || !strings.Contains(err.Error(), "working-tree-encoding") {
			t.Fatalf("expected encoding failure on clean merge, got %v", err)
		}
		if !reflect.DeepEqual(before, testutil.SnapshotTree(t, root)) {
			t.Fatal("failed encoding merge preflight mutated state")
		}
	})
}

func TestNativeEncodingIndexPreflightSkipsUnattributedBlobs(t *testing.T) {
	t.Parallel()
	looseObjectPath := func(t *testing.T, repo *Repository, id ID) string {
		t.Helper()
		paths, err := repo.Paths()
		if err != nil {
			t.Fatal(err)
		}
		hex := id.String()
		return filepath.Join(paths.GitDir, "objects", hex[:2], hex[2:])
	}

	t.Run("skips-unattributed-and-utf8-reads-encoded", func(t *testing.T) {
		t.Parallel()
		repo, _ := fixture(t, false)
		attrs := strings.Join([]string{
			"utf8.txt working-tree-encoding=UTF-8",
			"unset.txt !working-tree-encoding",
			"encoded.txt working-tree-encoding=ISO-8859-1 -text",
			"link working-tree-encoding=not-a-real-encoding",
		}, "\n") + "\n"
		base := commitFiles(t, repo, ID{}, map[string]string{
			".gitattributes": attrs,
			"plain.txt":      "plain content\n",
			"utf8.txt":       "utf8 content\n",
			"unset.txt":      "unset content\n",
			"encoded.txt":    "café\n",
		})
		linkBlob, err := repo.WriteBlob([]byte("plain.txt"))
		if err != nil {
			t.Fatal(err)
		}
		tree, err := repo.EditTree(base, []TreeEdit{{Path: "link", ID: linkBlob, Mode: 0120000}})
		if err != nil {
			t.Fatal(err)
		}
		tip, err := repo.WriteCommit(tree, []ID{base}, testSignature, testSignature, "mixed attributes\n")
		if err != nil {
			t.Fatal(err)
		}
		publish(t, repo, "refs/heads/main", tip, ID{})

		// Remove loose objects for blobs that should not be read during preflight.
		for _, name := range []string{"plain.txt", "utf8.txt", "unset.txt", "link"} {
			entry, err := repo.Entry(tip, name)
			if err != nil {
				t.Fatal(err)
			}
			if err := os.Remove(looseObjectPath(t, repo, entry.ID)); err != nil {
				t.Fatalf("remove loose object for %s: %v", name, err)
			}
		}

		if err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/main", nil); err != nil {
			t.Fatalf("preflight read unattributed/UTF-8/symlink blob: %v", err)
		}

		// Removing the encoded blob must fail because encoded files are still validated.
		encodedEntry, err := repo.Entry(tip, "encoded.txt")
		if err != nil {
			t.Fatal(err)
		}
		if err := os.Remove(looseObjectPath(t, repo, encodedEntry.ID)); err != nil {
			t.Fatal(err)
		}
		if err := repo.ValidateProspectiveWorktreeContents("child", "refs/heads/main", nil); !HasCode(err, NotFound) {
			t.Fatalf("expected missing encoded blob error, got %v", err)
		}
	})

	for _, attr := range []string{"working-tree-encoding", "-working-tree-encoding", "working-tree-encoding="} {
		t.Run("invalid-attr-checked-before-blob-read/"+attr, func(t *testing.T) {
			t.Parallel()
			repo, _ := fixture(t, false)
			tip := commitFiles(t, repo, ID{}, map[string]string{
				".gitattributes": "content.txt " + attr + "\n",
				"content.txt":    "hello\n",
			})
			publish(t, repo, "refs/heads/main", tip, ID{})
			entry, err := repo.Entry(tip, "content.txt")
			if err != nil {
				t.Fatal(err)
			}
			if err := os.Remove(looseObjectPath(t, repo, entry.ID)); err != nil {
				t.Fatal(err)
			}
			err = repo.ValidateProspectiveWorktreeContents("child", "refs/heads/main", nil)
			if err == nil || !strings.Contains(err.Error(), "true/false and empty assignments") {
				t.Fatalf("expected invalid attribute error before blob lookup, got %v", err)
			}
		})
	}
}

func TestNativeEncodingWorktreePreflightSkipsUnattributedFiles(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	attrs := strings.Join([]string{
		"utf8.txt working-tree-encoding=UTF-8",
		"unset.txt !working-tree-encoding",
		"encoded.txt working-tree-encoding=UTF-16LE -text",
		"bool-true.txt working-tree-encoding",
		"bool-false.txt -working-tree-encoding",
		"empty-attr.txt working-tree-encoding=",
		"link working-tree-encoding=not-a-real-encoding",
	}, "\n") + "\n"
	testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte(attrs))
	for _, name := range []string{"plain.txt", "utf8.txt", "unset.txt", "bool-true.txt", "bool-false.txt", "empty-attr.txt"} {
		testutil.WriteFile(t, filepath.Join(root, name), []byte("data\n"))
	}
	testutil.WriteFile(t, filepath.Join(root, "encoded.txt"), []byte("A\x00"))
	if err := os.Symlink("encoded.txt", filepath.Join(root, "link")); err != nil {
		t.Fatal(err)
	}

	// Valid encoded file and symlink pass.
	if err := repo.ValidateWorktreePaths([]string{"encoded.txt", "encoded.txt", "link"}); err != nil {
		t.Fatalf("valid encoded file and symlink rejected: %v", err)
	}
	// Invalid encoded content fails.
	testutil.WriteFile(t, filepath.Join(root, "encoded.txt"), []byte("x"))
	if err := repo.ValidateWorktreePaths([]string{"encoded.txt"}); err == nil || !strings.Contains(err.Error(), "working-tree-encoding") {
		t.Fatalf("expected encoding failure for invalid UTF-16LE file, got %v", err)
	}
	testutil.WriteFile(t, filepath.Join(root, "encoded.txt"), []byte("A\x00"))

	// Invalid boolean/empty attributes fail even before reading the file.
	for _, name := range []string{"bool-true.txt", "bool-false.txt", "empty-attr.txt"} {
		full := filepath.Join(root, name)
		if err := os.Chmod(full, 0); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.Chmod(full, 0600) })
		if err := repo.ValidateWorktreePaths([]string{name}); err == nil || !strings.Contains(err.Error(), "true/false and empty assignments") {
			t.Fatalf("%s: expected invalid attribute error, got %v", name, err)
		}
	}

	// Unattributed and UTF-8 worktree files must not be read.
	for _, name := range []string{"plain.txt", "utf8.txt", "unset.txt"} {
		full := filepath.Join(root, name)
		if err := os.Chmod(full, 0); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.Chmod(full, 0600) })
	}
	if _, err := os.ReadFile(filepath.Join(root, "plain.txt")); err == nil {
		t.Skip("host can read mode-000 files; unreadable-file behavior cannot be exercised")
	}
	if err := repo.ValidateWorktreePaths([]string{"plain.txt", "utf8.txt", "unset.txt"}); err != nil {
		t.Fatalf("preflight read unattributed/UTF-8 worktree file: %v", err)
	}

	// Encoded worktree file must still be read and fail when unreadable.
	encodedPath := filepath.Join(root, "encoded.txt")
	if err := os.Chmod(encodedPath, 0); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chmod(encodedPath, 0600) })
	if err := repo.ValidateWorktreePaths([]string{"encoded.txt"}); err == nil {
		t.Fatal("expected unreadable encoded worktree file to fail")
	}
}

func TestValidateEncodingWorktreeRejectsSymlinkFIFOAndDirectory(t *testing.T) {
	t.Parallel()
	repo, root := fixture(t, false)
	testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("*.txt working-tree-encoding=UTF-16LE -text\n"))

	validTarget := filepath.Join(t.TempDir(), "valid.txt")
	testutil.WriteFile(t, validTarget, []byte("A\x00"))
	insideTarget := filepath.Join(root, "inside.bin")
	testutil.WriteFile(t, insideTarget, []byte("A\x00"))

	linkOutside := filepath.Join(root, "link-outside.txt")
	if err := os.Symlink(validTarget, linkOutside); err != nil {
		t.Fatal(err)
	}
	linkInside := filepath.Join(root, "link-inside.txt")
	if err := os.Symlink(insideTarget, linkInside); err != nil {
		t.Fatal(err)
	}
	dangling := filepath.Join(root, "dangling.txt")
	if err := os.Symlink(filepath.Join(t.TempDir(), "absent"), dangling); err != nil {
		t.Fatal(err)
	}
	fifo := filepath.Join(root, "trap.txt")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	subdir := filepath.Join(root, "dir.txt")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}

	// ValidateWorktreePaths skips non-regular worktree entries without blocking.
	if err := repo.ValidateWorktreePaths([]string{"link-outside.txt", "link-inside.txt", "dangling.txt", "trap.txt", "dir.txt"}); err != nil {
		t.Fatalf("ValidateWorktreePaths with non-regular entries: %v", err)
	}

	// Simulate post-Lstat TOCTOU swaps directly at validateEncodingWorktree:
	// O_NOFOLLOW|O_NONBLOCK + fstat must reject symlinks, FIFOs, and directories
	// without following links or blocking.
	regular := filepath.Join(root, "regular.txt")
	testutil.WriteFile(t, regular, []byte("A\x00"))
	for _, tc := range []struct {
		label string
		name  string
		full  string
	}{
		{"symlink-outside", "regular.txt", linkOutside},
		{"symlink-inside", "link-inside.txt", linkInside},
		{"dangling", "dangling.txt", dangling},
		{"fifo", "trap.txt", fifo},
		{"directory", "dir.txt", subdir},
	} {
		t.Run(tc.label, func(t *testing.T) {
			err := repo.validateEncodingWorktreePathForTesting(tc.name, tc.full)
			if !errors.Is(err, errNotRegularFile) {
				t.Fatalf("validateEncodingWorktreePathForTesting(%s) = %v, want errNotRegularFile", tc.label, err)
			}
		})
	}
}

func BenchmarkNativeEncodingPreflightSkipsUnattributedReads(b *testing.B) {
	root := filepath.Join(b.TempDir(), "repository")
	repo, err := Init(root, "", false)
	if err != nil {
		b.Fatal(err)
	}
	b.Cleanup(repo.Close)

	payload := bytes.Repeat([]byte("a"), 64*1024)
	blob, err := repo.WriteBlob(payload)
	if err != nil {
		b.Fatal(err)
	}
	const fileCount = 200
	edits := make([]TreeEdit, 0, fileCount)
	paths := make([]string, 0, fileCount)
	for i := range fileCount {
		name := fmt.Sprintf("file-%03d.bin", i)
		edits = append(edits, TreeEdit{Path: name, ID: blob, Mode: 0100644})
		paths = append(paths, name)
		if err := os.WriteFile(filepath.Join(root, name), payload, 0600); err != nil {
			b.Fatal(err)
		}
	}
	tree, err := repo.EditTree(ID{}, edits)
	if err != nil {
		b.Fatal(err)
	}
	tip, err := repo.WriteCommit(tree, nil, testSignature, testSignature, "benchmark fixture\n")
	if err != nil {
		b.Fatal(err)
	}
	tx, err := repo.Prepare("refs/heads/main", tip, map[string]ID{"refs/heads/main": {}}, testSignature, "publish")
	if err != nil {
		b.Fatal(err)
	}
	if err := tx.Commit(); err != nil {
		tx.Close()
		b.Fatal(err)
	}
	tx.Close()

	b.Run("index-preflight", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			if err := repo.ValidateProspectiveWorktreeContents("bench", "refs/heads/main", nil); err != nil {
				b.Fatal(err)
			}
		}
	})
	b.Run("worktree-preflight", func(b *testing.B) {
		b.ReportAllocs()
		for b.Loop() {
			if err := repo.ValidateWorktreePaths(paths); err != nil {
				b.Fatal(err)
			}
		}
	})
}

func TestNativeEncodingGenericBOMSmudge(t *testing.T) {
	t.Parallel()
	for _, tt := range []struct {
		encoding string
		le, be   []byte
	}{
		{"UTF-16", []byte{0xff, 0xfe, 'A', 0}, []byte{0xfe, 0xff, 0, 'A'}},
		{"UTF-32", []byte{0xff, 0xfe, 0, 0, 'A', 0, 0, 0}, []byte{0, 0, 0xfe, 0xff, 0, 0, 0, 'A'}},
	} {
		t.Run(tt.encoding, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			tip := commitFiles(t, repo, ID{}, map[string]string{
				".gitattributes": "content.txt working-tree-encoding=" + tt.encoding + " -text\n",
				"content.txt":    "A",
			})
			publish(t, repo, "refs/heads/main", tip, ID{})
			checkoutInitial(t, repo, tip)
			// Git preserves the host iconv's endian choice, but requires a BOM.
			got := testutil.ReadFile(t, filepath.Join(root, "content.txt"))
			if !bytes.Equal(got, tt.le) && !bytes.Equal(got, tt.be) {
				t.Fatalf("missing/incorrect BOM or encoded content: %x", got)
			}
			id, err := repo.WriteWorktreeBlob("content.txt", got)
			if err != nil {
				t.Fatal(err)
			}
			clean, err := repo.Blob(id)
			if err != nil || string(clean) != "A" {
				t.Fatalf("BOM roundtrip: %x %v", clean, err)
			}
		})
	}
}

func TestNativeEncodingLargeAndStatefulContent(t *testing.T) {
	t.Parallel()
	for _, tt := range []struct {
		name, encoding, utf8, encoded string
	}{
		{"buffer-growth", "UTF-32LE", strings.Repeat("A", 100000), strings.Repeat("A\x00\x00\x00", 100000)},
		{"stateful", "ISO-2022-JP", "あ\n", "\x1b$B$\x22\x1b(B\n"},
		// Git does not flush a state-reset escape at EOF.
		{"stateful-eof", "ISO-2022-JP", "あ", "\x1b$B$\x22"},
	} {
		t.Run(tt.name, func(t *testing.T) {
			t.Parallel()
			repo, root := fixture(t, false)
			tip := commitFiles(t, repo, ID{}, map[string]string{
				".gitattributes": "content.txt working-tree-encoding=" + tt.encoding + " -text\n",
				"content.txt":    tt.utf8,
			})
			publish(t, repo, "refs/heads/main", tip, ID{})
			checkoutInitial(t, repo, tip)
			got := testutil.ReadFile(t, filepath.Join(root, "content.txt"))
			if string(got) != tt.encoded {
				t.Fatalf("smudge mismatch: got %d bytes, want %d", len(got), len(tt.encoded))
			}
			id, err := repo.WriteWorktreeBlob("content.txt", got)
			if err != nil {
				t.Fatal(err)
			}
			clean, err := repo.Blob(id)
			if err != nil || string(clean) != tt.utf8 {
				t.Fatalf("clean mismatch: got %d bytes, want %d: %v", len(clean), len(tt.utf8), err)
			}
		})
	}
}

func TestNativeEncodingConcurrentConversions(t *testing.T) {
	t.Parallel()
	const workers = 8
	const iterations = 16
	repos := make([]*Repository, workers)
	for i := range workers {
		repo, root := fixture(t, false)
		// SHIFT-JIS has core.checkRoundtripEncoding enabled by default,
		// exercising both clean and recursive smudge conversions.
		testutil.WriteFile(t, filepath.Join(root, ".gitattributes"), []byte("content.txt working-tree-encoding=SHIFT-JIS -text\n"))
		repos[i] = repo
	}
	errs := make(chan error, workers)
	var wg sync.WaitGroup
	for i := range workers {
		wg.Add(1)
		go func(repo *Repository) {
			defer wg.Done()
			for range iterations {
				id, err := repo.WriteWorktreeBlob("content.txt", []byte("\x82\xa0\n"))
				if err != nil {
					errs <- err
					return
				}
				got, err := repo.Blob(id)
				if err != nil {
					errs <- err
					return
				}
				if string(got) != "あ\n" {
					errs <- fmt.Errorf("clean mismatch: %x", got)
					return
				}
			}
		}(repos[i])
	}
	wg.Wait()
	close(errs)
	for err := range errs {
		t.Fatal(err)
	}
}
