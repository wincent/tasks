package testutil

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// TempDir returns a temporary directory whose symlinks have been resolved,
// matching canonical paths reported by Git and libgit2 on platforms where
// TMPDIR contains symlinks (such as /var -> /private/var on macOS).
func TempDir(t testing.TB) string {
	t.Helper()
	dir, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	return dir
}

// SocketTempDir creates a short-path temporary directory suitable for Unix
// domain sockets (honoring SOCKET_TMPDIR when set, falling back to /tmp) and
// registers its removal with t.Cleanup.
func SocketTempDir(t testing.TB, pattern string) string {
	t.Helper()
	base := os.Getenv("SOCKET_TMPDIR")
	if base == "" {
		base = "/tmp"
	}
	dir, err := os.MkdirTemp(base, pattern)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(dir) })
	return dir
}

// WriteFile writes data to path with 0600 permissions and fails t on error.
func WriteFile(t testing.TB, path string, data []byte) {
	t.Helper()
	if err := os.WriteFile(path, data, 0600); err != nil {
		t.Fatal(err)
	}
}

// ReadFile reads and returns the contents of path, failing t on error.
func ReadFile(t testing.TB, path string) []byte {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return data
}

// HasLiteralEntry reports whether dir directly contains an entry whose exact
// name matches name, without case-folding.
func HasLiteralEntry(t testing.TB, dir, name string) bool {
	t.Helper()
	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	for _, entry := range entries {
		if entry.Name() == name {
			return true
		}
	}
	return false
}

// IsCaseInsensitiveDir probes whether dir resides on a case-insensitive
// filesystem by creating a temporary mixed-case file and comparing it against
// its lowercase name.
func IsCaseInsensitiveDir(t testing.TB, dir string) bool {
	t.Helper()
	f, err := os.CreateTemp(dir, "CaseProbe-*.tmp")
	if err != nil {
		t.Fatal(err)
	}
	probe := f.Name()
	if err := f.Close(); err != nil {
		os.Remove(probe)
		t.Fatal(err)
	}
	defer os.Remove(probe)
	a, err := os.Lstat(probe)
	if err != nil {
		t.Fatal(err)
	}
	b, err := os.Lstat(filepath.Join(dir, strings.ToLower(filepath.Base(probe))))
	return err == nil && os.SameFile(a, b)
}

// SettledAfter returns a timestamp strictly past margin after both time.Now()
// and info.ModTime() (when info is non-nil), ensuring stat-based caches treat
// the entry as settled past a racy-stat window.
func SettledAfter(info os.FileInfo, margin time.Duration) time.Time {
	base := time.Now()
	if info != nil && info.ModTime().After(base) {
		base = info.ModTime()
	}
	return base.Add(margin + time.Second)
}

// RequireUnreadableDir removes all permissions from each directory, registers
// a cleanup to restore mode 0755, and skips t if the host can still read
// mode-000 directories (for example, when running with root capabilities).
func RequireUnreadableDir(t testing.TB, dirs ...string) {
	t.Helper()
	if len(dirs) == 0 {
		t.Fatal("RequireUnreadableDir requires at least one directory")
	}
	for _, dir := range dirs {
		info, err := os.Stat(dir)
		if err != nil {
			t.Fatal(err)
		}
		if !info.IsDir() {
			t.Fatalf("RequireUnreadableDir: %q is not a directory", dir)
		}
		if err := os.Chmod(dir, 0); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = os.Chmod(dir, 0o755) })
	}
	for _, dir := range dirs {
		if _, err := os.ReadDir(dir); err == nil {
			t.Skip("host can read mode-000 directories; unreadable-directory behavior cannot be exercised")
		} else if !errors.Is(err, os.ErrPermission) {
			t.Fatalf("RequireUnreadableDir: probing %q: %v", dir, err)
		}
	}
}

// RequireUnreadableFile removes all permissions from each file, registers a
// cleanup to restore mode 0600, and skips t if the host can still read
// mode-000 files (for example, when running with root capabilities).
func RequireUnreadableFile(t testing.TB, files ...string) {
	t.Helper()
	if len(files) == 0 {
		t.Fatal("RequireUnreadableFile requires at least one file")
	}
	for _, file := range files {
		info, err := os.Stat(file)
		if err != nil {
			t.Fatal(err)
		}
		if info.IsDir() {
			t.Fatalf("RequireUnreadableFile: %q is a directory", file)
		}
		if err := os.Chmod(file, 0); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { _ = os.Chmod(file, 0o600) })
	}
	for _, file := range files {
		if _, err := os.ReadFile(file); err == nil {
			t.Skip("host can read mode-000 files; unreadable-file behavior cannot be exercised")
		} else if !errors.Is(err, os.ErrPermission) {
			t.Fatalf("RequireUnreadableFile: probing %q: %v", file, err)
		}
	}
}
