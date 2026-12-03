package testutil

import (
	"bytes"
	"errors"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestTempDirAndFileHelpers(t *testing.T) {
	t.Parallel()
	dir := TempDir(t)
	resolved, err := filepath.EvalSymlinks(dir)
	if err != nil {
		t.Fatal(err)
	}
	if dir != resolved {
		t.Fatalf("TempDir = %q, want resolved %q", dir, resolved)
	}

	file := filepath.Join(dir, "sample.txt")
	want := []byte("hello world\n")
	WriteFile(t, file, want)
	if got := ReadFile(t, file); !bytes.Equal(got, want) {
		t.Fatalf("ReadFile = %q, want %q", got, want)
	}
}

func TestSocketTempDir(t *testing.T) {
	base := t.TempDir()
	t.Setenv("SOCKET_TMPDIR", base)

	var created string
	t.Run("honors SOCKET_TMPDIR and cleans up", func(t *testing.T) {
		created = SocketTempDir(t, "tasks-sock-")
		if filepath.Dir(created) != base {
			t.Fatalf("SocketTempDir dir = %q, want parent %q", created, base)
		}
		if info, err := os.Stat(created); err != nil || !info.IsDir() {
			t.Fatalf("SocketTempDir %q not created as directory: %v", created, err)
		}
	})
	if _, err := os.Stat(created); !os.IsNotExist(err) {
		t.Fatalf("SocketTempDir %q was not cleaned up: %v", created, err)
	}

	t.Setenv("SOCKET_TMPDIR", "")
	t.Run("falls back to /tmp when unset", func(t *testing.T) {
		dir := SocketTempDir(t, "tasks-sock-")
		if filepath.Dir(dir) != "/tmp" {
			t.Fatalf("SocketTempDir fallback dir = %q, want parent /tmp", dir)
		}
	})
}

func TestHasLiteralEntry(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, "MixedCase.txt"), []byte("x"), 0600); err != nil {
		t.Fatal(err)
	}
	if !HasLiteralEntry(t, dir, "MixedCase.txt") {
		t.Fatal("HasLiteralEntry returned false for exact match")
	}
	if HasLiteralEntry(t, dir, "mixedcase.txt") {
		t.Fatal("HasLiteralEntry returned true for different-case name")
	}
	if HasLiteralEntry(t, dir, "missing.txt") {
		t.Fatal("HasLiteralEntry returned true for missing entry")
	}
}

func TestIsCaseInsensitiveDirCleansUpProbe(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	_ = IsCaseInsensitiveDir(t, dir)
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 0 {
		t.Fatalf("IsCaseInsensitiveDir left probe entries behind: %v", entries)
	}
}

func TestSettledAfter(t *testing.T) {
	t.Parallel()
	margin := 100 * time.Millisecond

	before := time.Now()
	gotNil := SettledAfter(nil, margin)
	if !gotNil.After(before.Add(margin)) {
		t.Fatalf("SettledAfter(nil) = %v, want after %v", gotNil, before.Add(margin))
	}

	dir := t.TempDir()
	path := filepath.Join(dir, "future.txt")
	if err := os.WriteFile(path, []byte("x"), 0600); err != nil {
		t.Fatal(err)
	}
	future := time.Now().Add(5 * time.Minute).Truncate(time.Second)
	if err := os.Chtimes(path, future, future); err != nil {
		t.Fatal(err)
	}
	info, err := os.Lstat(path)
	if err != nil {
		t.Fatal(err)
	}
	gotFuture := SettledAfter(info, margin)
	if !gotFuture.After(info.ModTime().Add(margin)) {
		t.Fatalf("SettledAfter(future) = %v, want after %v", gotFuture, info.ModTime().Add(margin))
	}
}

func TestRequireUnreadableDir(t *testing.T) {
	t.Parallel()
	base := t.TempDir()
	dirA := filepath.Join(base, "a")
	dirB := filepath.Join(base, "b")
	for _, dir := range []string{dirA, dirB} {
		if err := os.Mkdir(dir, 0o700); err != nil {
			t.Fatal(err)
		}
		WriteFile(t, filepath.Join(dir, "secret.txt"), []byte("hidden\n"))
	}

	t.Run("chmods to 000 and restores on cleanup", func(t *testing.T) {
		RequireUnreadableDir(t, dirA, dirB)
		for _, dir := range []string{dirA, dirB} {
			info, err := os.Stat(dir)
			if err != nil {
				t.Fatal(err)
			}
			if perm := info.Mode().Perm(); perm != 0 {
				t.Fatalf("%s perm = %#o, want 0", dir, perm)
			}
			if _, err := os.ReadDir(dir); !errors.Is(err, os.ErrPermission) {
				t.Fatalf("ReadDir(%q) = %v, want permission error", dir, err)
			}
		}
	})

	for _, dir := range []string{dirA, dirB} {
		info, err := os.Stat(dir)
		if err != nil {
			t.Fatal(err)
		}
		if perm := info.Mode().Perm(); perm != 0o755 {
			t.Fatalf("restored %s perm = %#o, want 0755", dir, perm)
		}
		if _, err := os.ReadDir(dir); err != nil {
			t.Fatalf("ReadDir(%q) after cleanup: %v", dir, err)
		}
	}
}

func TestRequireUnreadableFile(t *testing.T) {
	t.Parallel()
	base := t.TempDir()
	fileA := filepath.Join(base, "a.txt")
	fileB := filepath.Join(base, "b.txt")
	WriteFile(t, fileA, []byte("alpha\n"))
	WriteFile(t, fileB, []byte("beta\n"))

	t.Run("chmods to 000 and restores on cleanup", func(t *testing.T) {
		RequireUnreadableFile(t, fileA, fileB)
		for _, file := range []string{fileA, fileB} {
			info, err := os.Stat(file)
			if err != nil {
				t.Fatal(err)
			}
			if perm := info.Mode().Perm(); perm != 0 {
				t.Fatalf("%s perm = %#o, want 0", file, perm)
			}
			if _, err := os.ReadFile(file); !errors.Is(err, os.ErrPermission) {
				t.Fatalf("ReadFile(%q) = %v, want permission error", file, err)
			}
		}
	})

	for _, file := range []string{fileA, fileB} {
		info, err := os.Stat(file)
		if err != nil {
			t.Fatal(err)
		}
		if perm := info.Mode().Perm(); perm != 0o600 {
			t.Fatalf("restored %s perm = %#o, want 0600", file, perm)
		}
		if _, err := os.ReadFile(file); err != nil {
			t.Fatalf("ReadFile(%q) after cleanup: %v", file, err)
		}
	}
}
