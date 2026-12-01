package testutil

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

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
