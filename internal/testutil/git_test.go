package testutil

import (
	"bytes"
	"compress/zlib"
	"crypto/sha1"
	"encoding/binary"
	"encoding/hex"
	"io"
	"path/filepath"
	"strings"
	"testing"
)

func TestRunGitAndTryGit(t *testing.T) {
	t.Parallel()
	dir := TempDir(t)
	RunGit(t, dir, "init", "-b", "main")
	if got := RunGit(t, dir, "rev-parse", "--is-inside-work-tree"); got != "true" {
		t.Fatalf("rev-parse = %q, want true", got)
	}
	if _, err := TryGit(dir, nil, "rev-parse", "--verify", "refs/heads/does-not-exist"); err == nil {
		t.Fatal("expected TryGit error for missing ref")
	}
}

func TestWriteGitIndex(t *testing.T) {
	t.Parallel()
	dir := TempDir(t)
	path := filepath.Join(dir, "index")

	var idA, idB [20]byte
	idA[0] = 0xaa
	idB[0] = 0xbb

	input := []GitIndexEntry{
		{Path: "b.txt", ID: idB, Mode: 0100644, SkipWorktree: true},
		{Path: "a.txt", ID: idA, Mode: 0100755, AssumeValid: true},
		{Path: "a.txt", ID: idB, Mode: 0100644, Stage: 2, IntentToAdd: true},
	}
	WriteGitIndex(t, path, input)

	// Input slice order must not be mutated.
	if input[0].Path != "b.txt" {
		t.Fatalf("WriteGitIndex mutated caller slice: %+v", input)
	}

	raw := ReadFile(t, path)
	if len(raw) < 32 {
		t.Fatalf("index too short: %d bytes", len(raw))
	}
	if string(raw[:4]) != "DIRC" {
		t.Fatalf("magic = %q, want DIRC", raw[:4])
	}
	if version := binary.BigEndian.Uint32(raw[4:8]); version != 3 {
		t.Fatalf("version = %d, want 3", version)
	}
	if count := binary.BigEndian.Uint32(raw[8:12]); count != 3 {
		t.Fatalf("count = %d, want 3", count)
	}
	sum := sha1.Sum(raw[:len(raw)-20])
	if !bytes.Equal(raw[len(raw)-20:], sum[:]) {
		t.Fatal("index SHA-1 trailer mismatch")
	}
}

func TestWriteLooseTag(t *testing.T) {
	t.Parallel()
	dir := TempDir(t)
	RunGit(t, dir, "init", "-b", "main")
	commonDir := filepath.Join(dir, ".git")

	var target [20]byte
	for i := range target {
		target[i] = byte(i + 1)
	}
	id := WriteLooseTag(t, commonDir, target, "commit", "v1.0")
	idHex := hex.EncodeToString(id[:])

	objectPath := filepath.Join(commonDir, "objects", idHex[:2], idHex[2:])
	zr, err := zlib.NewReader(bytes.NewReader(ReadFile(t, objectPath)))
	if err != nil {
		t.Fatal(err)
	}
	raw, err := io.ReadAll(zr)
	if err != nil {
		t.Fatal(err)
	}
	if err := zr.Close(); err != nil {
		t.Fatal(err)
	}
	if got := sha1.Sum(raw); got != id {
		t.Fatalf("object sha1 = %x, want %x", got, id)
	}
	if !bytes.HasPrefix(raw, []byte("tag ")) {
		t.Fatalf("unexpected loose object header: %q", raw)
	}

	if typ := RunGit(t, dir, "cat-file", "-t", idHex); typ != "tag" {
		t.Fatalf("git cat-file -t = %q, want tag", typ)
	}
	pretty := RunGit(t, dir, "cat-file", "-p", idHex)
	for _, want := range []string{
		"object " + hex.EncodeToString(target[:]),
		"type commit",
		"tag v1.0",
	} {
		if !strings.Contains(pretty, want) {
			t.Fatalf("git cat-file -p missing %q:\n%s", want, pretty)
		}
	}
}

func TestWriteLooseRef(t *testing.T) {
	t.Parallel()
	dir := TempDir(t)
	RunGit(t, dir, "init", "-b", "main")
	commonDir := filepath.Join(dir, ".git")

	oid := strings.Repeat("a", 40)
	WriteLooseRef(t, commonDir, "refs/remotes/origin/main", oid)
	gotDirect := string(ReadFile(t, filepath.Join(commonDir, "refs", "remotes", "origin", "main")))
	if gotDirect != oid+"\n" {
		t.Fatalf("direct ref content = %q, want %q", gotDirect, oid+"\n")
	}

	WriteLooseRef(t, commonDir, "refs/heads/alias", "ref: refs/heads/main")
	gotSym := string(ReadFile(t, filepath.Join(commonDir, "refs", "heads", "alias")))
	if gotSym != "ref: refs/heads/main\n" {
		t.Fatalf("symbolic ref content = %q, want %q", gotSym, "ref: refs/heads/main\n")
	}
	if got := RunGit(t, dir, "symbolic-ref", "refs/heads/alias"); got != "refs/heads/main" {
		t.Fatalf("git symbolic-ref = %q, want refs/heads/main", got)
	}

	// Trailing newline is not doubled when already present.
	WriteLooseRef(t, commonDir, "refs/heads/already-terminated", oid+"\n")
	gotTerminated := string(ReadFile(t, filepath.Join(commonDir, "refs", "heads", "already-terminated")))
	if gotTerminated != oid+"\n" {
		t.Fatalf("terminated ref content = %q, want %q", gotTerminated, oid+"\n")
	}
}
