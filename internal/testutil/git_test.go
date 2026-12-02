package testutil

import (
	"bytes"
	"crypto/sha1"
	"encoding/binary"
	"path/filepath"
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
