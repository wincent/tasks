package testutil

import (
	"bytes"
	"compress/zlib"
	"crypto/sha1"
	"encoding/binary"
	"encoding/hex"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"testing"
)

// RunGit invokes the system Git CLI in dir with hooks and commit signing
// disabled, returning trimmed combined output and failing t on error.
// Use it strictly for fixtures and oracles that exercise Git CLI
// interoperability rather than routine in-process repository setup.
func RunGit(t testing.TB, dir string, args ...string) string {
	t.Helper()
	return RunGitEnv(t, dir, nil, args...)
}

// RunGitEnv invokes the system Git CLI in dir with the given environment
// (inheriting the current environment when env is nil), returning trimmed
// combined output and failing t on error.
func RunGitEnv(t testing.TB, dir string, env []string, args ...string) string {
	t.Helper()
	out, err := TryGit(dir, env, args...)
	if err != nil {
		t.Fatalf("git %v: %v\n%s", args, err, out)
	}
	return out
}

// TryGit invokes the system Git CLI in dir with hooks and commit signing
// disabled, returning trimmed combined output and any command error.
func TryGit(dir string, env []string, args ...string) (string, error) {
	cmd := exec.Command("git", append([]string{"-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"}, args...)...)
	cmd.Dir = dir
	if env != nil {
		cmd.Env = env
	}
	out, err := cmd.CombinedOutput()
	return strings.TrimSpace(string(out)), err
}

// GitIndexEntry describes a single entry written by WriteGitIndex.
type GitIndexEntry struct {
	Path         string
	ID           [20]byte
	Mode         uint32
	Stage        int
	AssumeValid  bool
	SkipWorktree bool
	IntentToAdd  bool
}

// WriteGitIndex writes a raw Git v3 index file at path containing entries
// sorted by (Path, Stage). It writes the binary format directly without
// invoking Git or libgit2.
func WriteGitIndex(t testing.TB, path string, entries []GitIndexEntry) {
	t.Helper()
	sorted := append([]GitIndexEntry(nil), entries...)
	sort.Slice(sorted, func(i, j int) bool {
		if sorted[i].Path != sorted[j].Path {
			return sorted[i].Path < sorted[j].Path
		}
		return sorted[i].Stage < sorted[j].Stage
	})
	var data bytes.Buffer
	data.WriteString("DIRC")
	binary.Write(&data, binary.BigEndian, uint32(3))
	binary.Write(&data, binary.BigEndian, uint32(len(sorted)))
	for _, entry := range sorted {
		start := data.Len()
		for i := range 10 {
			var value uint32
			if i == 6 {
				value = entry.Mode
			}
			binary.Write(&data, binary.BigEndian, value)
		}
		data.Write(entry.ID[:])
		nameLen := len(entry.Path)
		if nameLen > 0x0fff {
			nameLen = 0x0fff
		}
		flags := uint16(nameLen) | uint16((entry.Stage&0x3)<<12)
		var extended uint16
		if entry.AssumeValid {
			flags |= 0x8000
		}
		if entry.SkipWorktree {
			extended |= 0x4000
		}
		if entry.IntentToAdd {
			extended |= 0x2000
		}
		if extended != 0 {
			flags |= 0x4000
		}
		binary.Write(&data, binary.BigEndian, flags)
		if extended != 0 {
			binary.Write(&data, binary.BigEndian, extended)
		}
		data.WriteString(entry.Path)
		data.WriteByte(0)
		for (data.Len()-start)%8 != 0 {
			data.WriteByte(0)
		}
	}
	checksum := sha1.Sum(data.Bytes())
	data.Write(checksum[:])
	WriteFile(t, path, data.Bytes())
}

// WriteLooseTag writes an annotated Git tag loose object under commonDir
// targeting target (with Git object type targetType) and returns its SHA-1 ID.
func WriteLooseTag(t testing.TB, commonDir string, target [20]byte, targetType, name string) [20]byte {
	t.Helper()
	body := fmt.Sprintf("object %s\ntype %s\ntag %s\ntagger Test <test@example.invalid> 1700000000 +0000\n\nannotated tag\n", hex.EncodeToString(target[:]), targetType, name)
	raw := append([]byte(fmt.Sprintf("tag %d\x00", len(body))), body...)
	id := sha1.Sum(raw)
	idHex := hex.EncodeToString(id[:])
	objectPath := filepath.Join(commonDir, "objects", idHex[:2], idHex[2:])
	if err := os.MkdirAll(filepath.Dir(objectPath), 0o700); err != nil {
		t.Fatal(err)
	}
	var compressed bytes.Buffer
	zw := zlib.NewWriter(&compressed)
	if _, err := zw.Write(raw); err != nil {
		t.Fatal(err)
	}
	if err := zw.Close(); err != nil {
		t.Fatal(err)
	}
	WriteFile(t, objectPath, compressed.Bytes())
	return id
}

// WriteLooseRef writes a loose Git reference at name under commonDir, creating
// any missing parent directories and ensuring a trailing newline.
func WriteLooseRef(t testing.TB, commonDir, name, content string) {
	t.Helper()
	full := filepath.Join(commonDir, filepath.FromSlash(name))
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		t.Fatal(err)
	}
	if !strings.HasSuffix(content, "\n") {
		content += "\n"
	}
	WriteFile(t, full, []byte(content))
}
