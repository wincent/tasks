package cli

import (
	"bytes"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/state"
	"github.com/wincent/tasks/internal/tail"
)

func TestPrepareSessionCreatesDurableHeaderAtomically(t *testing.T) {
	t.Parallel()
	// Confirm DisableSyncForTesting (already enabled in TestMain) is idempotent
	// and respected by prepareSession's state.Batch durability path.
	state.DisableSyncForTesting()

	base := t.TempDir()
	stateDir := filepath.Join(base, "state")
	scope := filepath.Join(base, "repo")
	worktree := filepath.Join(scope, "wt-1")
	agentDir := filepath.Join(base, "agent")
	for _, dir := range []string{stateDir, worktree} {
		if err := os.MkdirAll(dir, 0700); err != nil {
			t.Fatal(err)
		}
	}

	fixedTime := time.Date(2026, 4, 15, 12, 34, 56, 789012345, time.FixedZone("UTC+2", 2*3600))
	streams := IO{
		Env: []string{"PI_CODING_AGENT_DIR=" + agentDir},
		now: func() time.Time { return fixedTime },
	}

	const branch = "refs/heads/task/example-1-abc"
	record, err := prepareSession(stateDir, scope, worktree, branch, 1, nil, streams)
	if err != nil {
		t.Fatalf("prepareSession: %v", err)
	}
	if record.Worktree != worktree || record.Branch != branch {
		t.Fatalf("record checkout = (%q, %q), want (%q, %q)", record.Worktree, record.Branch, worktree, branch)
	}
	if record.SessionID == nil || *record.SessionID == "" {
		t.Fatalf("record.SessionID = %v, want non-empty UUID", record.SessionID)
	}
	wantDir := filepath.Join(agentDir, "sessions", "dev.wincent.tasks")
	wantPath := filepath.Join(wantDir, *record.SessionID+".jsonl")
	if record.SessionFile != wantPath {
		t.Fatalf("record.SessionFile = %q, want %q", record.SessionFile, wantPath)
	}

	info, err := os.Lstat(record.SessionFile)
	if err != nil {
		t.Fatalf("Lstat(%s): %v", record.SessionFile, err)
	}
	if !info.Mode().IsRegular() {
		t.Fatalf("session file mode = %v, want regular file", info.Mode())
	}
	if perm := info.Mode().Perm(); perm != 0600 {
		t.Fatalf("session file permissions = %04o, want 0600", perm)
	}

	entries, err := os.ReadDir(wantDir)
	if err != nil {
		t.Fatalf("ReadDir(%s): %v", wantDir, err)
	}
	if len(entries) != 1 || entries[0].Name() != filepath.Base(record.SessionFile) {
		names := make([]string, len(entries))
		for i, entry := range entries {
			names[i] = entry.Name()
		}
		t.Fatalf("session directory entries = %q, want only [%q] (no leftover temp files)", names, filepath.Base(record.SessionFile))
	}

	raw, err := os.ReadFile(record.SessionFile)
	if err != nil {
		t.Fatalf("ReadFile(%s): %v", record.SessionFile, err)
	}
	if !bytes.HasSuffix(raw, []byte("\n")) {
		t.Fatalf("session header missing trailing newline: %q", raw)
	}
	lines := strings.Split(strings.TrimSuffix(string(raw), "\n"), "\n")
	if len(lines) != 1 {
		t.Fatalf("session header line count = %d, want 1 (%q)", len(lines), raw)
	}
	var header map[string]any
	if err := json.Unmarshal([]byte(lines[0]), &header); err != nil {
		t.Fatalf("json.Unmarshal(%q): %v", lines[0], err)
	}
	if header["type"] != "session" || header["version"] != float64(3) || header["id"] != *record.SessionID || header["cwd"] != worktree || header["timestamp"] != fixedTime.UTC().Format(time.RFC3339Nano) {
		t.Fatalf("session header = %#v, want valid v3 session header", header)
	}

	opened, err := openSession(record)
	if err != nil {
		t.Fatalf("openSession: %v", err)
	}
	if err := opened.Close(); err != nil {
		t.Fatalf("opened.Close: %v", err)
	}

	reused, err := prepareSession(stateDir, scope, worktree, branch, 1, &record, streams)
	if err != nil {
		t.Fatalf("prepareSession reuse: %v", err)
	}
	if reused.SessionFile != record.SessionFile || reused.SessionID == nil || *reused.SessionID != *record.SessionID {
		t.Fatalf("reused session = %+v, want %+v", reused, record)
	}
}

func TestPrepareSessionSyncsDirectoryAfterAtomicInstall(t *testing.T) {
	t.Parallel()

	t.Run("syncs-after-file-installed", func(t *testing.T) {
		t.Parallel()
		base := t.TempDir()
		stateDir := filepath.Join(base, "state")
		scope := filepath.Join(base, "repo")
		worktree := filepath.Join(scope, "wt-1")
		agentDir := filepath.Join(base, "agent")
		for _, dir := range []string{stateDir, worktree} {
			if err := os.MkdirAll(dir, 0700); err != nil {
				t.Fatal(err)
			}
		}

		wantDir := filepath.Join(agentDir, "sessions", "dev.wincent.tasks")
		streams := IO{
			Env: []string{"PI_CODING_AGENT_DIR=" + agentDir},
			now: func() time.Time { return time.Unix(1700000000, 0).UTC() },
		}

		var synced []string
		record, err := prepareSessionWithSync(stateDir, scope, worktree, "refs/heads/task/example-1-a", 1, nil, streams, func(dir string) error {
			synced = append(synced, dir)
			entries, err := os.ReadDir(dir)
			if err != nil {
				return err
			}
			if len(entries) != 1 || !strings.HasSuffix(entries[0].Name(), ".jsonl") {
				t.Fatalf("directory entries during sync = %d, want 1 installed .jsonl file", len(entries))
			}
			installedPath := filepath.Join(dir, entries[0].Name())
			info, err := os.Lstat(installedPath)
			if err != nil {
				t.Fatalf("Lstat during sync: %v", err)
			}
			if perm := info.Mode().Perm(); perm != 0600 {
				t.Fatalf("permissions during sync = %04o, want 0600", perm)
			}
			data, err := os.ReadFile(installedPath)
			if err != nil {
				t.Fatalf("ReadFile during sync: %v", err)
			}
			if err := tail.ValidateHeader(data, worktree, strings.TrimSuffix(entries[0].Name(), ".jsonl")); err != nil {
				t.Fatalf("ValidateHeader during sync: %v (data=%q)", err, data)
			}
			return state.SyncDirectory(dir)
		})
		if err != nil {
			t.Fatalf("prepareSessionWithSync: %v", err)
		}
		if !slices.Equal(synced, []string{wantDir}) {
			t.Fatalf("synced directories = %q, want [%q]", synced, wantDir)
		}
		if filepath.Dir(record.SessionFile) != wantDir {
			t.Fatalf("record.SessionFile = %q, want directory %q", record.SessionFile, wantDir)
		}
	})

	t.Run("propagates-directory-sync-error", func(t *testing.T) {
		t.Parallel()
		base := t.TempDir()
		stateDir := filepath.Join(base, "state")
		scope := filepath.Join(base, "repo")
		worktree := filepath.Join(scope, "wt-1")
		agentDir := filepath.Join(base, "agent")
		for _, dir := range []string{stateDir, worktree} {
			if err := os.MkdirAll(dir, 0700); err != nil {
				t.Fatal(err)
			}
		}

		streams := IO{
			Env: []string{"PI_CODING_AGENT_DIR=" + agentDir},
			now: func() time.Time { return time.Unix(1700000000, 0).UTC() },
		}
		syncErr := errors.New("injected session directory sync failure")
		_, err := prepareSessionWithSync(stateDir, scope, worktree, "refs/heads/task/example-1-b", 1, nil, streams, func(string) error {
			return syncErr
		})
		if !errors.Is(err, syncErr) {
			t.Fatalf("prepareSessionWithSync error = %v, want %v", err, syncErr)
		}
	})
}
