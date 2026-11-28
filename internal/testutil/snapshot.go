package testutil

import (
	"os"
	"path/filepath"
	"testing"
)

// TreeEntry captures a directory entry's mode, modification time, and content
// (file bytes for regular files, link target for symlinks). Including
// directories and mtimes ensures empty fanout directories or freshened objects
// are detected as mutations; access times are not a write guarantee.
type TreeEntry struct {
	Mode     os.FileMode
	Modified int64
	Content  string
}

// SnapshotTree recursively walks roots and returns a map from path to entry
// metadata and content for non-mutation assertions.
func SnapshotTree(t testing.TB, roots ...string) map[string]TreeEntry {
	t.Helper()
	result := map[string]TreeEntry{}
	for _, root := range roots {
		err := filepath.WalkDir(root, func(path string, entry os.DirEntry, err error) error {
			if err != nil {
				return err
			}
			info, err := entry.Info()
			if err != nil {
				return err
			}
			value := TreeEntry{Mode: info.Mode(), Modified: info.ModTime().UnixNano()}
			if info.Mode()&os.ModeSymlink != 0 {
				value.Content, err = os.Readlink(path)
			} else if info.Mode().IsRegular() {
				var data []byte
				data, err = os.ReadFile(path)
				value.Content = string(data)
			}
			result[path] = value
			return err
		})
		if err != nil {
			t.Fatal(err)
		}
	}
	return result
}
