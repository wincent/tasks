package state

import (
	"bytes"
	"context"
	"errors"
	"math"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"syscall"
	"testing"
	"time"
)

func TestPermanentLockAndCancellation(t *testing.T) {
	t.Parallel()
	path := filepath.Join(t.TempDir(), "lock")
	lock, err := Acquire(context.Background(), path)
	if err != nil {
		t.Fatal(err)
	}
	defer lock.Close()
	before, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	if other, err := TryLock(path); !errors.Is(err, ErrBusy) {
		if other != nil {
			other.Close()
		}
		t.Fatalf("contended lock: %v", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Millisecond)
	defer cancel()
	if other, err := Acquire(ctx, path); !errors.Is(err, context.DeadlineExceeded) {
		if other != nil {
			other.Close()
		}
		t.Fatalf("cancellation: %v", err)
	}
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	other, err := TryLock(path)
	if err != nil {
		t.Fatal(err)
	}
	defer other.Close()
	after, err := os.Stat(path)
	if err != nil || !os.SameFile(before, after) {
		t.Fatalf("lock inode replaced: %v", err)
	}
}

func TestLockRejectsSymlinkAndDirectory(t *testing.T) {
	t.Parallel()
	directory := t.TempDir()
	target := filepath.Join(directory, "target")
	if err := os.WriteFile(target, []byte("precious"), 0600); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(directory, "symlink")
	if err := os.Symlink(target, link); err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{link, directory} {
		if lock, err := TryLock(path); err == nil {
			lock.Close()
			t.Fatalf("locked nonregular path: %s", path)
		}
	}
	data, err := os.ReadFile(target)
	if err != nil || string(data) != "precious" {
		t.Fatalf("changed target: %q %v", data, err)
	}
}

func TestLentLockRetainsOwnershipUntilLastDescriptorCloses(t *testing.T) {
	t.Parallel()
	path := filepath.Join(t.TempDir(), "permanent")
	lock, err := TryLock(path)
	if err != nil {
		t.Fatal(err)
	}
	duplicate, err := lock.Lend()
	if err != nil {
		t.Fatal(err)
	}
	defer duplicate.Close()
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	if other, err := TryLock(path); !errors.Is(err, ErrBusy) {
		if other != nil {
			other.Close()
		}
		t.Fatalf("lost inherited lock: %v", err)
	}
	if err := duplicate.Close(); err != nil {
		t.Fatal(err)
	}
	other, err := TryLock(path)
	if err != nil {
		t.Fatal(err)
	}
	other.Close()
}

func TestLockReleaseUnlocksEvenAfterLend(t *testing.T) {
	t.Parallel()
	path := filepath.Join(t.TempDir(), "permanent")
	lock, err := TryLock(path)
	if err != nil {
		t.Fatal(err)
	}
	duplicate, err := lock.Lend()
	if err != nil {
		t.Fatal(err)
	}
	defer duplicate.Close()
	if err := lock.Release(); err != nil {
		t.Fatal(err)
	}
	other, err := TryLock(path)
	if err != nil {
		t.Fatalf("expected released lock to be acquirable: %v", err)
	}
	other.Close()
}

func TestLentLockDescriptorIsReadOnly(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name    string
		acquire func(string) (*Lock, error)
		probe   func(string) (*Probe, error)
	}{
		{"exclusive", TryLock, ProbeLock},
		{"shared", TrySharedLock, ProbeExclusiveLock},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			path := filepath.Join(t.TempDir(), "permanent")
			if err := os.WriteFile(path, []byte("keep"), 0600); err != nil {
				t.Fatal(err)
			}
			lock, err := tc.acquire(path)
			if err != nil {
				t.Fatal(err)
			}
			duplicate, err := lock.Lend()
			if err != nil {
				lock.Close()
				t.Fatal(err)
			}
			defer duplicate.Close()
			if err := lock.Close(); err != nil {
				t.Fatal(err)
			}

			if _, err := duplicate.Write([]byte("overwrite")); !errors.Is(err, syscall.EBADF) {
				t.Fatalf("Write on lent lock descriptor = %v, want EBADF", err)
			}
			if err := duplicate.Truncate(0); err == nil {
				t.Fatal("Truncate on lent lock descriptor succeeded, want error")
			}
			data, err := os.ReadFile(path)
			if err != nil || string(data) != "keep" {
				t.Fatalf("lock file mutated through lent descriptor: %q (%v)", data, err)
			}

			if other, err := TryLock(path); !errors.Is(err, ErrBusy) {
				if other != nil {
					other.Close()
				}
				t.Fatalf("TryLock while lent lock held = %v, want ErrBusy", err)
			}
			probe, err := tc.probe(path)
			if err != nil {
				t.Fatal(err)
			}
			held := probe.Held
			probe.Close()
			if !held {
				t.Fatal("probe reported lent lock not held")
			}

			if err := duplicate.Close(); err != nil {
				t.Fatal(err)
			}
			other, err := TryLock(path)
			if err != nil {
				t.Fatalf("TryLock after closing lent descriptor = %v", err)
			}
			other.Close()
		})
	}
}

func TestSharedAndExclusiveLockInteractions(t *testing.T) {
	t.Parallel()
	path := filepath.Join(t.TempDir(), "shared.lock")

	shared1, err := TrySharedLock(path)
	if err != nil {
		t.Fatal(err)
	}
	defer shared1.Close()

	shared2, err := TrySharedLock(path)
	if err != nil {
		t.Fatalf("second TrySharedLock failed: %v", err)
	}
	defer shared2.Close()

	if other, err := TryLock(path); !errors.Is(err, ErrBusy) {
		if other != nil {
			other.Close()
		}
		t.Fatalf("TryLock while shared locks held = %v, want ErrBusy", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Millisecond)
	defer cancel()
	if other, err := Acquire(ctx, path); !errors.Is(err, context.DeadlineExceeded) {
		if other != nil {
			other.Close()
		}
		t.Fatalf("Acquire while shared locks held = %v, want DeadlineExceeded", err)
	}

	probeSh, err := ProbeLock(path)
	if err != nil {
		t.Fatal(err)
	}
	if probeSh.Held {
		probeSh.Close()
		t.Fatal("ProbeLock reported held for shared locks")
	}
	probeSh.Close()

	probeEx, err := ProbeExclusiveLock(path)
	if err != nil {
		t.Fatal(err)
	}
	if !probeEx.Held {
		probeEx.Close()
		t.Fatal("ProbeExclusiveLock reported not held for shared locks")
	}
	probeEx.Close()

	if err := shared1.Close(); err != nil {
		t.Fatal(err)
	}
	if other, err := TryLock(path); !errors.Is(err, ErrBusy) {
		if other != nil {
			other.Close()
		}
		t.Fatalf("TryLock while second shared lock held = %v, want ErrBusy", err)
	}
	if err := shared2.Close(); err != nil {
		t.Fatal(err)
	}

	exclusive, err := Acquire(context.Background(), path)
	if err != nil {
		t.Fatalf("Acquire after shared locks released = %v", err)
	}
	defer exclusive.Close()

	if other, err := TrySharedLock(path); !errors.Is(err, ErrBusy) {
		if other != nil {
			other.Close()
		}
		t.Fatalf("TrySharedLock while exclusive lock held = %v, want ErrBusy", err)
	}
	probeSh, err = ProbeLock(path)
	if err != nil {
		t.Fatal(err)
	}
	if !probeSh.Held {
		probeSh.Close()
		t.Fatal("ProbeLock reported not held for exclusive lock")
	}
	probeSh.Close()

	probeEx, err = ProbeExclusiveLock(path)
	if err != nil {
		t.Fatal(err)
	}
	if !probeEx.Held {
		probeEx.Close()
		t.Fatal("ProbeExclusiveLock reported not held for exclusive lock")
	}
	probeEx.Close()

	if err := exclusive.Close(); err != nil {
		t.Fatal(err)
	}
	probeSh, err = ProbeLock(path)
	if err != nil {
		t.Fatal(err)
	}
	if probeSh.Held {
		probeSh.Close()
		t.Fatal("ProbeLock reported held after exclusive release")
	}
	probeSh.Close()

	probeEx, err = ProbeExclusiveLock(path)
	if err != nil {
		t.Fatal(err)
	}
	if probeEx.Held {
		probeEx.Close()
		t.Fatal("ProbeExclusiveLock reported held after exclusive release")
	}
	probeEx.Close()
}

func TestWaitingLockRejectsReplacedInode(t *testing.T) {
	t.Parallel()
	path := filepath.Join(t.TempDir(), "permanent")
	file, err := openLock(path)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	if err := os.Rename(path, path+".old"); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte("new owner"), 0600); err != nil {
		t.Fatal(err)
	}
	if err := try(file, syscall.LOCK_EX); err == nil {
		t.Fatal("acquired obsolete inode")
	}
	data, err := os.ReadFile(path)
	if err != nil || string(data) != "new owner" {
		t.Fatal("changed replacement lock", err)
	}
}

func TestAtomicStateReplacement(t *testing.T) {
	t.Parallel()
	path := filepath.Join(t.TempDir(), "state.json")
	for _, data := range [][]byte{[]byte("first"), {}, []byte("second\n")} {
		if err := AtomicWrite(path, data); err != nil {
			t.Fatal(err)
		}
		got, err := os.ReadFile(path)
		if err != nil || !bytes.Equal(got, data) {
			t.Fatalf("state: %q %v", got, err)
		}
	}
	entries, err := os.ReadDir(filepath.Dir(path))
	if err != nil || len(entries) != 1 {
		t.Fatalf("leaked temporary: %v %v", entries, err)
	}
}

func TestBatchDeduplicatesDirectoriesAndInstallsFiles(t *testing.T) {
	t.Parallel()
	root := t.TempDir()
	dirA := filepath.Join(root, "a")
	dirB := filepath.Join(root, "b")
	dirC := filepath.Join(root, "c")
	for _, dir := range []string{dirA, dirB, dirC} {
		if err := os.Mkdir(dir, 0755); err != nil {
			t.Fatal(err)
		}
	}
	existing := filepath.Join(dirC, "existing.txt")
	if err := os.WriteFile(existing, []byte("original"), 0600); err != nil {
		t.Fatal(err)
	}

	var batch Batch
	if err := batch.AtomicWrite(filepath.Join(dirA, "one.txt"), []byte("one")); err != nil {
		t.Fatal(err)
	}
	if err := batch.AtomicWrite(filepath.Join(dirA, "two.txt"), []byte("two")); err != nil {
		t.Fatal(err)
	}
	installed, err := batch.AtomicCreate(filepath.Join(dirB, "three.txt"), []byte("three"))
	if err != nil || !installed {
		t.Fatalf("AtomicCreate new file: installed=%v err=%v", installed, err)
	}
	installed, err = batch.AtomicCreate(filepath.Join(dirB, "four.txt"), []byte("four"))
	if err != nil || !installed {
		t.Fatalf("AtomicCreate second file: installed=%v err=%v", installed, err)
	}
	installed, err = batch.AtomicCreate(existing, []byte("overwrite"))
	if !errors.Is(err, os.ErrExist) || installed {
		t.Fatalf("AtomicCreate existing file: installed=%v err=%v", installed, err)
	}
	if got, err := os.ReadFile(existing); err != nil || string(got) != "original" {
		t.Fatalf("existing file changed: %q %v", got, err)
	}

	// Remove dirC before syncing: the failed AtomicCreate must not have
	// queued dirC for directory sync.
	if err := os.RemoveAll(dirC); err != nil {
		t.Fatal(err)
	}
	if err := batch.SyncDirectories(); err != nil {
		t.Fatal(err)
	}
	for path, want := range map[string]string{
		filepath.Join(dirA, "one.txt"):   "one",
		filepath.Join(dirA, "two.txt"):   "two",
		filepath.Join(dirB, "three.txt"): "three",
		filepath.Join(dirB, "four.txt"):  "four",
	} {
		if got, err := os.ReadFile(path); err != nil || string(got) != want {
			t.Fatalf("%s: got %q (%v), want %q", path, got, err, want)
		}
	}
	for _, dir := range []string{dirA, dirB} {
		entries, err := os.ReadDir(dir)
		if err != nil || len(entries) != 2 {
			t.Fatalf("unexpected entries in %s: %v %v", dir, entries, err)
		}
	}
	// Removing synced directories and syncing again must be a no-op, proving
	// completed directories were cleared from the batch.
	for _, dir := range []string{dirA, dirB} {
		if err := os.RemoveAll(dir); err != nil {
			t.Fatal(err)
		}
	}
	if err := batch.SyncDirectories(); err != nil {
		t.Fatalf("SyncDirectories after completion = %v, want nil", err)
	}

	ephemeral := filepath.Join(root, "removed")
	if err := os.Mkdir(ephemeral, 0755); err != nil {
		t.Fatal(err)
	}
	if err := batch.AtomicWrite(filepath.Join(ephemeral, "file.txt"), []byte("data")); err != nil {
		t.Fatal(err)
	}
	if err := os.RemoveAll(ephemeral); err != nil {
		t.Fatal(err)
	}
	if err := batch.SyncDirectories(); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("SyncDirectories on removed dir = %v, want os.ErrNotExist", err)
	}
}

func TestBatchSyncDirectoriesResumesAfterFailure(t *testing.T) {
	t.Parallel()
	root := t.TempDir()
	dirA := filepath.Join(root, "a")
	dirB := filepath.Join(root, "b")
	dirC := filepath.Join(root, "c")
	var batch Batch
	for _, dir := range []string{dirA, dirB, dirC} {
		if err := os.Mkdir(dir, 0755); err != nil {
			t.Fatal(err)
		}
		if err := batch.AtomicWrite(filepath.Join(dir, "file"), []byte("data")); err != nil {
			t.Fatal(err)
		}
	}
	// A second write to dirA must be deduplicated so dirA is not retried once synced.
	if err := batch.AtomicWrite(filepath.Join(dirA, "second"), []byte("data")); err != nil {
		t.Fatal(err)
	}

	movedA := filepath.Join(root, "moved-a")
	movedB := filepath.Join(root, "moved-b")
	movedC := filepath.Join(root, "moved-c")
	if err := os.Rename(dirB, movedB); err != nil {
		t.Fatal(err)
	}
	if err := batch.SyncDirectories(); !errors.Is(err, os.ErrNotExist) || !strings.Contains(err.Error(), dirB) {
		t.Fatalf("SyncDirectories with missing dirB = %v, want os.ErrNotExist for %s", err, dirB)
	}

	// Restore dirB, hide completed dirA and remaining dirC: retry must skip
	// completed dirA, sync restored dirB, and fail on pending dirC.
	if err := os.Rename(movedB, dirB); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(dirA, movedA); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(dirC, movedC); err != nil {
		t.Fatal(err)
	}
	if err := batch.SyncDirectories(); !errors.Is(err, os.ErrNotExist) || !strings.Contains(err.Error(), dirC) {
		t.Fatalf("SyncDirectories retry with missing dirC = %v, want os.ErrNotExist for %s", err, dirC)
	}

	// Restore dirC and hide already-synced dirB: retry must finish dirC alone.
	if err := os.Rename(movedC, dirC); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(dirB, movedB); err != nil {
		t.Fatal(err)
	}
	if err := batch.SyncDirectories(); err != nil {
		t.Fatalf("SyncDirectories final retry: %v", err)
	}

	// Hide dirC too and sync again: nothing remains pending.
	if err := os.Rename(dirC, movedC); err != nil {
		t.Fatal(err)
	}
	if err := batch.SyncDirectories(); err != nil {
		t.Fatalf("SyncDirectories after clearing batch: %v", err)
	}

	// Restore dirA and write again on the same batch: previously completed
	// directories must be eligible to be tracked and synced again.
	if err := os.Rename(movedA, dirA); err != nil {
		t.Fatal(err)
	}
	if err := batch.AtomicWrite(filepath.Join(dirA, "third"), []byte("data")); err != nil {
		t.Fatal(err)
	}
	if err := os.RemoveAll(dirA); err != nil {
		t.Fatal(err)
	}
	if err := batch.SyncDirectories(); !errors.Is(err, os.ErrNotExist) || !strings.Contains(err.Error(), dirA) {
		t.Fatalf("SyncDirectories after reusing batch for dirA = %v, want os.ErrNotExist for %s", err, dirA)
	}
}

func TestBatchRecordDirectoryAndSyncDirectoriesWith(t *testing.T) {
	t.Parallel()
	root := t.TempDir()
	storage := filepath.Join(root, "storage")
	leaf := filepath.Join(storage, "TASK-1")
	if err := os.MkdirAll(leaf, 0755); err != nil {
		t.Fatal(err)
	}

	var batch Batch
	if installed, err := batch.AtomicCreate(filepath.Join(leaf, "artifact.txt"), []byte("payload")); err != nil || !installed {
		t.Fatalf("AtomicCreate: installed=%v err=%v", installed, err)
	}
	// Duplicate leaf (with trailing slash) must deduplicate against AtomicCreate,
	// while storage and root remain ordered leaves-to-root.
	batch.RecordDirectory(leaf + string(filepath.Separator))
	batch.RecordDirectory(storage)
	batch.RecordDirectory(storage + string(filepath.Separator))
	batch.RecordDirectory(root)

	syncErr := errors.New("injected sync failure")
	var synced []string
	failOnce := true
	err := batch.SyncDirectoriesWith(func(dir string) error {
		synced = append(synced, dir)
		if failOnce && dir == storage {
			failOnce = false
			return syncErr
		}
		return SyncDirectory(dir)
	})
	if !errors.Is(err, syncErr) {
		t.Fatalf("SyncDirectoriesWith first attempt = %v, want %v", err, syncErr)
	}
	if !slices.Equal(synced, []string{leaf, storage}) {
		t.Fatalf("first attempt synced = %v, want %v", synced, []string{leaf, storage})
	}

	// Retrying resumes at the failed directory and finishes root without re-syncing leaf.
	synced = nil
	if err := batch.SyncDirectoriesWith(func(dir string) error {
		synced = append(synced, dir)
		return SyncDirectory(dir)
	}); err != nil {
		t.Fatalf("SyncDirectoriesWith retry = %v, want nil", err)
	}
	if !slices.Equal(synced, []string{storage, root}) {
		t.Fatalf("retry synced = %v, want %v", synced, []string{storage, root})
	}

	// Nil sync callback falls back to SyncDirectory, and empty paths fail closed.
	batch.RecordDirectory("")
	if err := batch.SyncDirectoriesWith(nil); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("SyncDirectoriesWith(nil) on empty path = %v, want os.ErrNotExist", err)
	}
}

func TestSyncDirectoryRejectsRegularFile(t *testing.T) {
	t.Parallel()
	path := filepath.Join(t.TempDir(), "sample.txt")
	if err := os.WriteFile(path, nil, 0600); err != nil {
		t.Fatal(err)
	}
	if err := SyncDirectory(path); err == nil {
		t.Fatal("SyncDirectory(regular file) with sync enabled succeeded, want error")
	}
}

func TestSyncDirectoryAndOpenDirectoryRejectFIFOAndSymlinks(t *testing.T) {
	t.Parallel()
	root := t.TempDir()

	realDir := filepath.Join(root, "real")
	if err := os.Mkdir(realDir, 0700); err != nil {
		t.Fatal(err)
	}
	regular := filepath.Join(root, "regular.txt")
	if err := os.WriteFile(regular, []byte("data"), 0600); err != nil {
		t.Fatal(err)
	}
	fifo := filepath.Join(root, "trap.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	linkDir := filepath.Join(root, "link-dir")
	if err := os.Symlink(realDir, linkDir); err != nil {
		t.Fatal(err)
	}
	linkFIFO := filepath.Join(root, "link-fifo")
	if err := os.Symlink(fifo, linkFIFO); err != nil {
		t.Fatal(err)
	}
	linkFile := filepath.Join(root, "link-file")
	if err := os.Symlink(regular, linkFile); err != nil {
		t.Fatal(err)
	}
	dangling := filepath.Join(root, "dangling")
	if err := os.Symlink(filepath.Join(root, "absent"), dangling); err != nil {
		t.Fatal(err)
	}
	missing := filepath.Join(root, "missing")

	// OpenDirectoryInfo must accept real directories and reject FIFOs, regular
	// files, and all symlinks (including with trailing slash).
	f, info, err := OpenDirectoryInfo(realDir)
	if err != nil {
		t.Fatalf("OpenDirectoryInfo(realDir) = %v", err)
	}
	f.Close()
	if info == nil || !info.IsDir() {
		t.Fatalf("OpenDirectoryInfo(realDir) info = %v, want dir", info)
	}
	if _, _, err := OpenDirectoryInfo(missing); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("OpenDirectoryInfo(missing) = %v, want os.ErrNotExist", err)
	}
	if _, _, err := OpenDirectoryInfo(""); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("OpenDirectoryInfo(\"\") = %v, want os.ErrNotExist", err)
	}
	for _, tc := range []struct {
		name string
		path string
	}{
		{"regular", regular},
		{"fifo", fifo},
		{"link-dir", linkDir},
		{"link-dir-trailing-slash", linkDir + string(filepath.Separator)},
		{"link-fifo", linkFIFO},
		{"link-file", linkFile},
		{"dangling", dangling},
	} {
		if dir, _, err := OpenDirectoryInfo(tc.path); err == nil {
			dir.Close()
			t.Fatalf("OpenDirectoryInfo(%s) succeeded, want error", tc.name)
		} else if tc.name == "dangling" && errors.Is(err, os.ErrNotExist) {
			t.Fatalf("OpenDirectoryInfo(dangling) = %v, want symlink error (not os.ErrNotExist)", err)
		}
	}

	// OpenDirectoryFollowing / SyncDirectory preserve symlinked root directories
	// while rejecting FIFOs, regular files, and dangling links without blocking.
	for _, valid := range []string{realDir, linkDir} {
		dir, info, err := OpenDirectoryFollowingInfo(valid)
		if err != nil {
			t.Fatalf("OpenDirectoryFollowingInfo(%s) = %v", valid, err)
		}
		dir.Close()
		if info == nil || !info.IsDir() {
			t.Fatalf("OpenDirectoryFollowingInfo(%s) info = %v, want dir", valid, info)
		}
		if err := SyncDirectory(valid); err != nil {
			t.Fatalf("SyncDirectory(%s) = %v", valid, err)
		}
	}
	for _, tc := range []struct {
		name string
		path string
	}{
		{"regular", regular},
		{"fifo", fifo},
		{"link-fifo", linkFIFO},
		{"link-file", linkFile},
		{"dangling", dangling},
		{"missing", missing},
	} {
		if dir, err := OpenDirectoryFollowing(tc.path); err == nil {
			dir.Close()
			t.Fatalf("OpenDirectoryFollowing(%s) succeeded, want error", tc.name)
		}
		if err := SyncDirectory(tc.path); err == nil {
			t.Fatalf("SyncDirectory(%s) succeeded, want error", tc.name)
		}
	}
}

func TestLockRejectsFIFOWithoutBlocking(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	fifo := filepath.Join(dir, "trap.lock")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	linkFIFO := filepath.Join(dir, "link-fifo.lock")
	if err := os.Symlink(fifo, linkFIFO); err != nil {
		t.Fatal(err)
	}
	absent := filepath.Join(dir, "absent.lock")
	dangling := filepath.Join(dir, "dangling.lock")
	if err := os.Symlink(absent, dangling); err != nil {
		t.Fatal(err)
	}

	for _, tc := range []struct {
		name string
		path string
	}{
		{"fifo", fifo},
		{"link-fifo", linkFIFO},
		{"dangling", dangling},
	} {
		if lock, err := TryLock(tc.path); err == nil {
			lock.Close()
			t.Fatalf("TryLock(%s) succeeded, want error", tc.name)
		}
		if lock, err := TrySharedLock(tc.path); err == nil {
			lock.Close()
			t.Fatalf("TrySharedLock(%s) succeeded, want error", tc.name)
		}
		ctx, cancel := context.WithTimeout(context.Background(), time.Second)
		lock, err := Acquire(ctx, tc.path)
		cancel()
		if err == nil {
			lock.Close()
			t.Fatalf("Acquire(%s) succeeded, want error", tc.name)
		}
		if probe, err := ProbeLock(tc.path); err == nil {
			probe.Close()
			t.Fatalf("ProbeLock(%s) succeeded, want error", tc.name)
		}
		if probe, err := ProbeExclusiveLock(tc.path); err == nil {
			probe.Close()
			t.Fatalf("ProbeExclusiveLock(%s) succeeded, want error", tc.name)
		}
	}
	if _, err := os.Lstat(absent); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("dangling lock target created: %v", err)
	}
}

func TestDisableSyncForTestingValidatesDescriptorsAndDirectories(t *testing.T) {
	// Intentionally non-parallel: mutates package-wide skipSync and restores it
	// before any parallel tests in this package run.
	if syncSkipped() {
		t.Fatal("real sync must remain enabled by default in internal/state tests")
	}
	defer skipSync.Store(false)
	DisableSyncForTesting()
	if !syncSkipped() {
		t.Fatal("DisableSyncForTesting did not enable skipSync")
	}

	if err := SyncFile(nil); !errors.Is(err, os.ErrInvalid) {
		t.Fatalf("SyncFile(nil) = %v, want os.ErrInvalid", err)
	}
	dir := t.TempDir()
	filePath := filepath.Join(dir, "sample.txt")
	file, err := os.Create(filePath)
	if err != nil {
		t.Fatal(err)
	}
	if err := SyncFile(file); err != nil {
		file.Close()
		t.Fatalf("SyncFile(open) = %v", err)
	}
	if err := file.Close(); err != nil {
		t.Fatal(err)
	}
	if err := SyncFile(file); !errors.Is(err, os.ErrClosed) {
		t.Fatalf("SyncFile(closed) = %v, want os.ErrClosed", err)
	}

	if err := SyncDirectory(filepath.Join(dir, "missing")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("SyncDirectory(missing) = %v, want os.ErrNotExist", err)
	}
	if err := SyncDirectory(filePath); err == nil {
		t.Fatal("SyncDirectory(regular file) succeeded, want error")
	}
	if err := SyncDirectory(dir); err != nil {
		t.Fatalf("SyncDirectory(valid) = %v", err)
	}

	target := filepath.Join(dir, "written.txt")
	if err := AtomicWrite(target, []byte("hello")); err != nil {
		t.Fatalf("AtomicWrite with sync disabled: %v", err)
	}
	if got, err := os.ReadFile(target); err != nil || string(got) != "hello" {
		t.Fatalf("AtomicWrite content: %q %v", got, err)
	}
}

func TestOpenAndReadRegularRejectsNonRegularFiles(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	regular := filepath.Join(dir, "regular.txt")
	if err := os.WriteFile(regular, []byte("hello"), 0600); err != nil {
		t.Fatal(err)
	}
	got, err := ReadRegular(regular)
	if err != nil || string(got) != "hello" {
		t.Fatalf("ReadRegular(regular) = %q, %v", got, err)
	}

	empty := filepath.Join(dir, "empty.txt")
	if err := os.WriteFile(empty, nil, 0600); err != nil {
		t.Fatal(err)
	}
	got, err = ReadRegular(empty)
	if err != nil || len(got) != 0 {
		t.Fatalf("ReadRegular(empty) = %q, %v", got, err)
	}

	if _, err := ReadRegular(filepath.Join(dir, "missing")); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("ReadRegular(missing) = %v, want os.ErrNotExist", err)
	}

	link := filepath.Join(dir, "link")
	if err := os.Symlink(regular, link); err != nil {
		t.Fatal(err)
	}
	if _, err := ReadRegular(link); !errors.Is(err, ErrNotRegularFile) || errors.Is(err, os.ErrNotExist) {
		t.Fatalf("ReadRegular(symlink) = %v, want ErrNotRegularFile", err)
	}

	dangling := filepath.Join(dir, "dangling")
	if err := os.Symlink(filepath.Join(dir, "absent"), dangling); err != nil {
		t.Fatal(err)
	}
	if _, err := ReadRegular(dangling); !errors.Is(err, ErrNotRegularFile) || errors.Is(err, os.ErrNotExist) {
		t.Fatalf("ReadRegular(dangling) = %v, want ErrNotRegularFile", err)
	}

	fifo := filepath.Join(dir, "trap.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := ReadRegular(fifo); !errors.Is(err, ErrNotRegularFile) {
		t.Fatalf("ReadRegular(fifo) = %v, want ErrNotRegularFile", err)
	}

	subdir := filepath.Join(dir, "subdir")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}
	if _, err := ReadRegular(subdir); !errors.Is(err, ErrNotRegularFile) {
		t.Fatalf("ReadRegular(dir) = %v, want ErrNotRegularFile", err)
	}
}

type errReader struct {
	data []byte
	err  error
}

func (r *errReader) Read(p []byte) (int, error) {
	n := copy(p, r.data)
	r.data = r.data[n:]
	return n, r.err
}

func TestReadRegularInfoPreallocation(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	for _, tc := range []struct {
		name    string
		content []byte
	}{
		{name: "empty", content: nil},
		{name: "small", content: []byte("hello, world\n")},
		{name: "over-512", content: bytes.Repeat([]byte("a"), 513)},
		{name: "large-4k", content: bytes.Repeat([]byte("0123456789abcdef"), 256)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			path := filepath.Join(dir, tc.name)
			if err := os.WriteFile(path, tc.content, 0600); err != nil {
				t.Fatal(err)
			}
			got, info, err := ReadRegularInfo(path)
			if err != nil {
				t.Fatalf("ReadRegularInfo(%s): %v", tc.name, err)
			}
			if !bytes.Equal(got, tc.content) {
				t.Fatalf("ReadRegularInfo(%s): got len=%d, want len=%d", tc.name, len(got), len(tc.content))
			}
			if info == nil || info.Size() != int64(len(tc.content)) {
				t.Fatalf("ReadRegularInfo(%s): info=%v, want size=%d", tc.name, info, len(tc.content))
			}
			if cap(got) != len(tc.content)+1 {
				t.Fatalf("ReadRegularInfo(%s): cap=%d, want %d", tc.name, cap(got), len(tc.content)+1)
			}
		})
	}

	// Concurrent growth after fstat still reads the entire file.
	growingPath := filepath.Join(dir, "growing.bin")
	initial := bytes.Repeat([]byte("x"), 128)
	if err := os.WriteFile(growingPath, initial, 0600); err != nil {
		t.Fatal(err)
	}
	file, staleInfo, err := OpenRegularInfo(growingPath)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	appended := append(append([]byte(nil), initial...), bytes.Repeat([]byte("y"), 4096)...)
	if err := os.WriteFile(growingPath, appended, 0600); err != nil {
		t.Fatal(err)
	}
	got, err := ReadPreallocated(file, staleInfo.Size())
	if err != nil {
		t.Fatalf("ReadPreallocated(growing): %v", err)
	}
	if !bytes.Equal(got, appended) {
		t.Fatalf("ReadPreallocated(growing): got len=%d, want %d", len(got), len(appended))
	}

	for _, tc := range []struct {
		name     string
		content  []byte
		sizeHint int64
		wantCap  int
	}{
		{name: "empty-zero-hint", content: nil, sizeHint: 0, wantCap: 1},
		{name: "grew-from-zero", content: bytes.Repeat([]byte("z"), 1024), sizeHint: 0},
		{name: "shrunk", content: []byte("short"), sizeHint: 4096, wantCap: 4097},
		{name: "negative-hint", content: []byte("fallback"), sizeHint: -1, wantCap: 512},
		{name: "max-int-hint", content: []byte("overflow-guard"), sizeHint: math.MaxInt, wantCap: 512},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got, err := ReadPreallocated(bytes.NewReader(tc.content), tc.sizeHint)
			if err != nil {
				t.Fatalf("ReadPreallocated(%s): %v", tc.name, err)
			}
			if !bytes.Equal(got, tc.content) {
				t.Fatalf("ReadPreallocated(%s): got %d bytes, want %d bytes", tc.name, len(got), len(tc.content))
			}
			if tc.wantCap > 0 && cap(got) != tc.wantCap {
				t.Fatalf("ReadPreallocated(%s): cap=%d, want %d", tc.name, cap(got), tc.wantCap)
			}
		})
	}

	readErr := errors.New("synthetic read error")
	if _, err := ReadPreallocated(&errReader{data: []byte("partial"), err: readErr}, 16); !errors.Is(err, readErr) {
		t.Fatalf("ReadPreallocated(error) = %v, want %v", err, readErr)
	}
}

func TestReadRegularLimit(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	regular := filepath.Join(dir, "regular.txt")
	if err := os.WriteFile(regular, []byte("hello"), 0600); err != nil {
		t.Fatal(err)
	}
	if got, err := ReadRegularLimit(regular, 10); err != nil || string(got) != "hello" || cap(got) != 6 {
		t.Fatalf("ReadRegularLimit(under) = %q (cap=%d), %v", got, cap(got), err)
	}
	if got, info, err := ReadRegularLimitInfo(regular, 5); err != nil || string(got) != "hello" || cap(got) != 6 || info == nil || info.Size() != 5 {
		t.Fatalf("ReadRegularLimitInfo(exact) = %q (cap=%d, info=%v), %v", got, cap(got), info, err)
	}
	if _, err := ReadRegularLimit(regular, 4); !errors.Is(err, ErrFileTooLarge) || !strings.Contains(err.Error(), regular) {
		t.Fatalf("ReadRegularLimit(over) = %v, want ErrFileTooLarge referencing %s", err, regular)
	}
	if _, err := ReadRegularLimit(regular, -1); !errors.Is(err, ErrFileTooLarge) {
		t.Fatalf("ReadRegularLimit(negative) = %v, want ErrFileTooLarge", err)
	}

	empty := filepath.Join(dir, "empty.txt")
	if err := os.WriteFile(empty, nil, 0600); err != nil {
		t.Fatal(err)
	}
	if got, err := ReadRegularLimit(empty, 0); err != nil || len(got) != 0 || cap(got) != 1 {
		t.Fatalf("ReadRegularLimit(empty, 0) = %q (cap=%d), %v", got, cap(got), err)
	}

	large := filepath.Join(dir, "large.txt")
	largeData := bytes.Repeat([]byte("abcdefgh"), 256) // 2048 bytes (> 512)
	if err := os.WriteFile(large, largeData, 0600); err != nil {
		t.Fatal(err)
	}
	if got, err := ReadRegularLimit(large, int64(len(largeData))+1024); err != nil || !bytes.Equal(got, largeData) || cap(got) != len(largeData)+1 {
		t.Fatalf("ReadRegularLimit(large under) = len %d cap %d, %v", len(got), cap(got), err)
	}
	if got, err := ReadRegularLimit(large, int64(len(largeData))); err != nil || !bytes.Equal(got, largeData) || cap(got) != len(largeData)+1 {
		t.Fatalf("ReadRegularLimit(large exact) = len %d cap %d, %v", len(got), cap(got), err)
	}
	if _, err := ReadRegularLimit(large, int64(len(largeData))-1); !errors.Is(err, ErrFileTooLarge) {
		t.Fatalf("ReadRegularLimit(large over) = %v, want ErrFileTooLarge", err)
	}

	sparse := filepath.Join(dir, "sparse.bin")
	f, err := os.Create(sparse)
	if err != nil {
		t.Fatal(err)
	}
	if err := f.Truncate(10 << 20); err != nil {
		f.Close()
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
	if _, err := ReadRegularLimit(sparse, 64); !errors.Is(err, ErrFileTooLarge) {
		t.Fatalf("ReadRegularLimit(sparse) = %v, want ErrFileTooLarge", err)
	}

	if _, err := ReadRegularLimit(filepath.Join(dir, "missing"), 64); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("ReadRegularLimit(missing) = %v, want os.ErrNotExist", err)
	}

	link := filepath.Join(dir, "link")
	if err := os.Symlink(regular, link); err != nil {
		t.Fatal(err)
	}
	if _, err := ReadRegularLimit(link, 64); !errors.Is(err, ErrNotRegularFile) || errors.Is(err, os.ErrNotExist) {
		t.Fatalf("ReadRegularLimit(symlink) = %v, want ErrNotRegularFile", err)
	}

	dangling := filepath.Join(dir, "dangling")
	if err := os.Symlink(filepath.Join(dir, "absent"), dangling); err != nil {
		t.Fatal(err)
	}
	if _, err := ReadRegularLimit(dangling, 64); !errors.Is(err, ErrNotRegularFile) || errors.Is(err, os.ErrNotExist) {
		t.Fatalf("ReadRegularLimit(dangling) = %v, want ErrNotRegularFile", err)
	}

	fifo := filepath.Join(dir, "trap.fifo")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := ReadRegularLimit(fifo, 64); !errors.Is(err, ErrNotRegularFile) {
		t.Fatalf("ReadRegularLimit(fifo) = %v, want ErrNotRegularFile", err)
	}

	subdir := filepath.Join(dir, "subdir")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}
	if _, err := ReadRegularLimit(subdir, 64); !errors.Is(err, ErrNotRegularFile) {
		t.Fatalf("ReadRegularLimit(dir) = %v, want ErrNotRegularFile", err)
	}

	// Concurrent growth after fstat: succeeds up to exact limit, rejects over limit.
	initial := bytes.Repeat([]byte("a"), 128)
	grownExact := append(append([]byte(nil), initial...), bytes.Repeat([]byte("b"), 1920)...) // 2048 bytes
	growingExact := filepath.Join(dir, "growing-exact.bin")
	if err := os.WriteFile(growingExact, initial, 0600); err != nil {
		t.Fatal(err)
	}
	fExact, staleExact, err := OpenRegularInfo(growingExact)
	if err != nil {
		t.Fatal(err)
	}
	defer fExact.Close()
	if err := os.WriteFile(growingExact, grownExact, 0600); err != nil {
		t.Fatal(err)
	}
	got, err := ReadBoundedPreallocated(fExact, staleExact.Size(), int64(len(grownExact)))
	if err != nil {
		t.Fatalf("ReadBoundedPreallocated(concurrent growth exact): %v", err)
	}
	if !bytes.Equal(got, grownExact) {
		t.Fatalf("ReadBoundedPreallocated(concurrent growth exact): got len=%d, want %d", len(got), len(grownExact))
	}

	growingOver := filepath.Join(dir, "growing-over.bin")
	if err := os.WriteFile(growingOver, initial, 0600); err != nil {
		t.Fatal(err)
	}
	fOver, staleOver, err := OpenRegularInfo(growingOver)
	if err != nil {
		t.Fatal(err)
	}
	defer fOver.Close()
	grownOver := append(append([]byte(nil), grownExact...), 'c') // 2049 bytes
	if err := os.WriteFile(growingOver, grownOver, 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := ReadBoundedPreallocated(fOver, staleOver.Size(), int64(len(grownExact))); !errors.Is(err, ErrFileTooLarge) {
		t.Fatalf("ReadBoundedPreallocated(concurrent growth over) = %v, want ErrFileTooLarge", err)
	}

	// Capacity clamping, overflow guards, and bounded consumption in ReadBoundedPreallocated.
	for _, tc := range []struct {
		name     string
		content  []byte
		sizeHint int64
		maxBytes int64
		wantCap  int
		wantErr  error
	}{
		{name: "empty-zero-limit", content: nil, sizeHint: 0, maxBytes: 0, wantCap: 1},
		{name: "grew-past-zero-limit", content: []byte("x"), sizeHint: 0, maxBytes: 0, wantErr: ErrFileTooLarge},
		{name: "exact-limit", content: []byte("12345"), sizeHint: 5, maxBytes: 5, wantCap: 6},
		{name: "over-limit", content: []byte("123456"), sizeHint: 5, maxBytes: 5, wantErr: ErrFileTooLarge},
		{name: "hint-clamped-to-max", content: bytes.Repeat([]byte("k"), 64), sizeHint: 10000, maxBytes: 64, wantCap: 65},
		{name: "negative-hint-clamped-to-max", content: []byte("0123456789"), sizeHint: -1, maxBytes: 16, wantCap: 17},
		{name: "negative-hint-large-max", content: []byte("0123456789"), sizeHint: -1, maxBytes: 4096, wantCap: 512},
		{name: "max-int-hint-max-int64-limit", content: []byte("overflow-guard"), sizeHint: math.MaxInt, maxBytes: math.MaxInt64, wantCap: 512},
		{name: "max-int-hint-small-limit", content: []byte("overflow-guard"), sizeHint: math.MaxInt, maxBytes: 16, wantCap: 17},
		{name: "negative-limit", content: nil, sizeHint: 0, maxBytes: -1, wantErr: ErrFileTooLarge},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			got, err := ReadBoundedPreallocated(bytes.NewReader(tc.content), tc.sizeHint, tc.maxBytes)
			if tc.wantErr != nil {
				if !errors.Is(err, tc.wantErr) {
					t.Fatalf("ReadBoundedPreallocated(%s) = %v, want %v", tc.name, err, tc.wantErr)
				}
				return
			}
			if err != nil {
				t.Fatalf("ReadBoundedPreallocated(%s): %v", tc.name, err)
			}
			if !bytes.Equal(got, tc.content) {
				t.Fatalf("ReadBoundedPreallocated(%s): got %d bytes, want %d bytes", tc.name, len(got), len(tc.content))
			}
			if tc.wantCap > 0 && cap(got) != tc.wantCap {
				t.Fatalf("ReadBoundedPreallocated(%s): cap=%d, want %d", tc.name, cap(got), tc.wantCap)
			}
		})
	}

	r := bytes.NewReader(bytes.Repeat([]byte("a"), 64))
	if _, err := ReadBoundedPreallocated(r, 16, 16); !errors.Is(err, ErrFileTooLarge) {
		t.Fatalf("ReadBoundedPreallocated(oversized stream) = %v, want ErrFileTooLarge", err)
	}
	if consumed := 64 - r.Len(); consumed != 17 {
		t.Fatalf("ReadBoundedPreallocated consumed %d bytes, want 17", consumed)
	}

	readErr := errors.New("synthetic read error")
	if _, err := ReadBoundedPreallocated(&errReader{data: []byte("partial"), err: readErr}, 16, 16); !errors.Is(err, readErr) {
		t.Fatalf("ReadBoundedPreallocated(error) = %v, want %v", err, readErr)
	}

	for _, err := range []error{syscall.ELOOP, syscall.ENXIO, syscall.EOPNOTSUPP, syscall.EISDIR} {
		if !IsNonRegularOpenError(err) {
			t.Fatalf("IsNonRegularOpenError(%v) = false, want true", err)
		}
	}
	for _, err := range []error{nil, syscall.ENOENT, syscall.EACCES} {
		if IsNonRegularOpenError(err) {
			t.Fatalf("IsNonRegularOpenError(%v) = true, want false", err)
		}
	}
}

func TestLockProbeCacheReuseAndSafety(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	path := filepath.Join(dir, "run-1.lock")

	cache := NewLockProbeCache()
	defer cache.Close()

	// Absent lock returns not held without caching a descriptor.
	if held, err := cache.Held(path); err != nil || held {
		t.Fatalf("absent Held = (%v, %v), want (false, nil)", held, err)
	}
	if cache.opens != 1 {
		t.Fatalf("opens after absent = %d, want 1", cache.opens)
	}

	// Acquire an exclusive lock; first probe opens and caches the descriptor.
	lock, err := TryLock(path)
	if err != nil {
		t.Fatal(err)
	}
	if held, err := cache.Held(path); err != nil || !held {
		t.Fatalf("held lock = (%v, %v), want (true, nil)", held, err)
	}
	if cache.opens != 2 {
		t.Fatalf("opens after first live probe = %d, want 2", cache.opens)
	}

	// Repeated probes reuse the cached descriptor with zero additional opens.
	for range 5 {
		if held, err := cache.Held(path); err != nil || !held {
			t.Fatalf("cached held lock = (%v, %v), want (true, nil)", held, err)
		}
	}
	if cache.opens != 2 {
		t.Fatalf("opens after repeated held probes = %d, want 2", cache.opens)
	}

	// Releasing the lock is observed immediately without reopening, and the
	// cache must not retain a shared lock that blocks a subsequent TryLock.
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	if held, err := cache.Held(path); err != nil || held {
		t.Fatalf("released lock = (%v, %v), want (false, nil)", held, err)
	}
	if cache.opens != 2 {
		t.Fatalf("opens after release probe = %d, want 2", cache.opens)
	}
	reacquired, err := TryLock(path)
	if err != nil {
		t.Fatalf("TryLock after cached probe failed: %v", err)
	}
	if held, err := cache.Held(path); err != nil || !held {
		t.Fatalf("reacquired lock = (%v, %v), want (true, nil)", held, err)
	}
	if cache.opens != 2 {
		t.Fatalf("opens after reacquire = %d, want 2", cache.opens)
	}
	if err := reacquired.Close(); err != nil {
		t.Fatal(err)
	}

	// Removing the file clears the cached entry.
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if held, err := cache.Held(path); err != nil || held {
		t.Fatalf("removed lock = (%v, %v), want (false, nil)", held, err)
	}

	// Recreating the file opens the new inode and caches it.
	if err := os.WriteFile(path, nil, 0600); err != nil {
		t.Fatal(err)
	}
	if held, err := cache.Held(path); err != nil || held {
		t.Fatalf("recreated lock = (%v, %v), want (false, nil)", held, err)
	}
	opensBeforeReplace := cache.opens

	// Atomic replacement with a new regular file detects the inode change.
	replacement := filepath.Join(dir, "replacement.lock")
	if err := os.WriteFile(replacement, nil, 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(replacement, path); err != nil {
		t.Fatal(err)
	}
	if held, err := cache.Held(path); err != nil || held {
		t.Fatalf("replaced lock = (%v, %v), want (false, nil)", held, err)
	}
	if cache.opens != opensBeforeReplace+1 {
		t.Fatalf("opens after atomic replace = %d, want %d", cache.opens, opensBeforeReplace+1)
	}

	// Replacing with a symlink must fail closed.
	target := filepath.Join(dir, "target.lock")
	if err := os.WriteFile(target, nil, 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(target, path); err != nil {
		t.Fatal(err)
	}
	if held, err := cache.Held(path); err == nil || held {
		t.Fatalf("symlink lock = (%v, %v), want error", held, err)
	}

	// Prune releases entries not in keep.
	kept := filepath.Join(dir, "kept.lock")
	pruned := filepath.Join(dir, "pruned.lock")
	for _, p := range []string{kept, pruned} {
		if err := os.WriteFile(p, nil, 0600); err != nil {
			t.Fatal(err)
		}
		if held, err := cache.Held(p); err != nil || held {
			t.Fatalf("Held(%s) = (%v, %v)", p, held, err)
		}
	}
	opensBeforePrune := cache.opens
	cache.Prune(map[string]struct{}{kept: {}})
	if _, err := cache.Held(kept); err != nil {
		t.Fatal(err)
	}
	if cache.opens != opensBeforePrune {
		t.Fatalf("kept path reopened: %d vs %d", cache.opens, opensBeforePrune)
	}
	if _, err := cache.Held(pruned); err != nil {
		t.Fatal(err)
	}
	if cache.opens != opensBeforePrune+1 {
		t.Fatalf("pruned path did not reopen: %d vs %d", cache.opens, opensBeforePrune+1)
	}
}

func TestUnlockFlockRetriesEINTRAndReturnsErrors(t *testing.T) {
	t.Parallel()

	// Retries EINTR until LOCK_UN succeeds.
	attempts := 0
	err := unlockFlockWith(42, func(fd, how int) error {
		if fd != 42 || how != syscall.LOCK_UN {
			t.Fatalf("flock(%d, %d), want (42, %d)", fd, how, syscall.LOCK_UN)
		}
		attempts++
		if attempts <= 3 {
			return syscall.EINTR
		}
		return nil
	})
	if err != nil {
		t.Fatalf("unlockFlockWith after EINTR retries = %v, want nil", err)
	}
	if attempts != 4 {
		t.Fatalf("unlockFlockWith attempts = %d, want 4", attempts)
	}

	// Retries EINTR and returns non-EINTR errors without further retries.
	attempts = 0
	err = unlockFlockWith(7, func(fd, how int) error {
		if fd != 7 || how != syscall.LOCK_UN {
			t.Fatalf("flock(%d, %d), want (7, %d)", fd, how, syscall.LOCK_UN)
		}
		attempts++
		if attempts == 1 {
			return syscall.EINTR
		}
		return syscall.EIO
	})
	if !errors.Is(err, syscall.EIO) {
		t.Fatalf("unlockFlockWith permanent error = %v, want EIO", err)
	}
	if attempts != 2 {
		t.Fatalf("unlockFlockWith attempts on permanent error = %d, want 2", attempts)
	}

	// Real file descriptor: releases a shared lock and reports EBADF on invalid fd.
	path := filepath.Join(t.TempDir(), "real.lock")
	if err := os.WriteFile(path, nil, 0600); err != nil {
		t.Fatal(err)
	}
	file, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	held, err := flockNonBlock(int(file.Fd()), syscall.LOCK_SH)
	if err != nil || held {
		t.Fatalf("flockNonBlock(LOCK_SH) = (%v, %v), want (false, nil)", held, err)
	}
	if other, err := TryLock(path); !errors.Is(err, ErrBusy) {
		if other != nil {
			other.Close()
		}
		t.Fatalf("TryLock while LOCK_SH held = %v, want ErrBusy", err)
	}
	if err := unlockFlock(int(file.Fd())); err != nil {
		t.Fatalf("unlockFlock(real fd) = %v, want nil", err)
	}
	lock, err := TryLock(path)
	if err != nil {
		t.Fatalf("TryLock after unlockFlock failed: %v", err)
	}
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	if err := unlockFlock(-1); !errors.Is(err, syscall.EBADF) {
		t.Fatalf("unlockFlock(-1) = %v, want EBADF", err)
	}
}

func TestLockProbeCacheHeldUnlockErrorHandling(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	// EINTR during LOCK_UN is retried on both slow and cached fast paths,
	// retaining the cached descriptor and releasing LOCK_SH.
	eintrPath := filepath.Join(dir, "eintr.lock")
	if err := os.WriteFile(eintrPath, nil, 0600); err != nil {
		t.Fatal(err)
	}
	cache := NewLockProbeCache()
	defer cache.Close()
	eintrInjections := 0
	cache.unlock = func(fd int) error {
		remaining := 2
		return unlockFlockWith(fd, func(fd, how int) error {
			if remaining > 0 {
				remaining--
				eintrInjections++
				return syscall.EINTR
			}
			return syscall.Flock(fd, how)
		})
	}
	if held, err := cache.Held(eintrPath); err != nil || held {
		t.Fatalf("slow path Held with EINTR = (%v, %v), want (false, nil)", held, err)
	}
	if _, ok := cache.entries[eintrPath]; !ok {
		t.Fatal("slow path Held with retried EINTR did not cache descriptor")
	}
	if eintrInjections != 2 {
		t.Fatalf("slow path EINTR retries = %d, want 2", eintrInjections)
	}
	opensAfterSlow := cache.opens
	lock, err := TryLock(eintrPath)
	if err != nil {
		t.Fatalf("TryLock after slow path EINTR unlock failed: %v", err)
	}
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	if held, err := cache.Held(eintrPath); err != nil || held {
		t.Fatalf("fast path Held with EINTR = (%v, %v), want (false, nil)", held, err)
	}
	if cache.opens != opensAfterSlow {
		t.Fatalf("fast path Held with EINTR reopened descriptor: %d vs %d", cache.opens, opensAfterSlow)
	}
	if eintrInjections != 4 {
		t.Fatalf("fast path EINTR retries = %d, want 4", eintrInjections)
	}
	lock, err = TryLock(eintrPath)
	if err != nil {
		t.Fatalf("TryLock after fast path EINTR unlock failed: %v", err)
	}
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}

	// Cached fast path: an unlock failure fails closed by evicting and closing
	// the cached descriptor so LOCK_SH is never retained across polls.
	fastPath := filepath.Join(dir, "fast-fail.lock")
	if err := os.WriteFile(fastPath, nil, 0600); err != nil {
		t.Fatal(err)
	}
	cache.unlock = nil
	if held, err := cache.Held(fastPath); err != nil || held {
		t.Fatalf("warm fastPath Held = (%v, %v), want (false, nil)", held, err)
	}
	cachedEntry, ok := cache.entries[fastPath]
	if !ok {
		t.Fatal("expected fastPath to be cached before unlock failure")
	}
	cachedFile := cachedEntry.file
	opensBeforeFail := cache.opens
	unlockErr := errors.New("synthetic unlock failure")
	cache.unlock = func(int) error {
		// Deliberately skip syscall.LOCK_UN to confirm closing the evicted
		// descriptor releases LOCK_SH in the kernel.
		return unlockErr
	}
	if held, err := cache.Held(fastPath); !errors.Is(err, unlockErr) || held {
		t.Fatalf("fast path Held on unlock failure = (%v, %v), want (false, %v)", held, err, unlockErr)
	}
	if _, ok := cache.entries[fastPath]; ok {
		t.Fatal("cached descriptor was retained after unlock failure")
	}
	if _, err := cachedFile.Stat(); !errors.Is(err, os.ErrClosed) {
		t.Fatalf("evicted cachedFile.Stat() = %v, want os.ErrClosed", err)
	}
	lock, err = TryLock(fastPath)
	if err != nil {
		t.Fatalf("TryLock after fast path unlock failure failed (LOCK_SH leaked): %v", err)
	}
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	cache.unlock = nil
	if held, err := cache.Held(fastPath); err != nil || held {
		t.Fatalf("fastPath Held after recovery = (%v, %v), want (false, nil)", held, err)
	}
	if cache.opens != opensBeforeFail+1 {
		t.Fatalf("opens after evicted fastPath recovery = %d, want %d", cache.opens, opensBeforeFail+1)
	}

	// Slow path: an unlock failure closes the newly opened descriptor and does
	// not cache it.
	slowPath := filepath.Join(dir, "slow-fail.lock")
	if err := os.WriteFile(slowPath, nil, 0600); err != nil {
		t.Fatal(err)
	}
	cache.unlock = func(int) error {
		return unlockErr
	}
	if held, err := cache.Held(slowPath); !errors.Is(err, unlockErr) || held {
		t.Fatalf("slow path Held on unlock failure = (%v, %v), want (false, %v)", held, err, unlockErr)
	}
	if _, ok := cache.entries[slowPath]; ok {
		t.Fatal("slow path cached descriptor after unlock failure")
	}
	lock, err = TryLock(slowPath)
	if err != nil {
		t.Fatalf("TryLock after slow path unlock failure failed (LOCK_SH leaked): %v", err)
	}
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
	cache.unlock = nil
	if held, err := cache.Held(slowPath); err != nil || held {
		t.Fatalf("slowPath Held after recovery = (%v, %v), want (false, nil)", held, err)
	}
	if _, ok := cache.entries[slowPath]; !ok {
		t.Fatal("expected slowPath to be cached after recovery")
	}
}

func TestProbeLockConcurrentUnlink(t *testing.T) {
	t.Parallel()
	for _, tc := range []struct {
		name string
		mode int
	}{
		{"shared", syscall.LOCK_SH},
		{"exclusive", syscall.LOCK_EX},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			dir := t.TempDir()

			// Unlocked file unlinked between OpenFile and Lstat returns an
			// unlocked empty Probe and releases its flock and descriptor.
			unlocked := filepath.Join(dir, "unlocked.lock")
			if err := os.WriteFile(unlocked, nil, 0600); err != nil {
				t.Fatal(err)
			}
			hardlink := filepath.Join(dir, "unlocked-hardlink.lock")
			if err := os.Link(unlocked, hardlink); err != nil {
				t.Fatal(err)
			}
			probe, err := probeLockWith(unlocked, tc.mode, func(p string) (os.FileInfo, error) {
				if err := os.Remove(p); err != nil {
					t.Fatal(err)
				}
				return os.Lstat(p)
			})
			if err != nil {
				t.Fatalf("probeLockWith(unlocked unlink) error = %v, want nil", err)
			}
			if probe == nil || probe.Held || probe.file != nil {
				t.Fatalf("probeLockWith(unlocked unlink) = %+v, want empty unlocked Probe", probe)
			}
			if err := probe.Close(); err != nil {
				t.Fatalf("probe.Close() = %v, want nil", err)
			}
			lock, err := TryLock(hardlink)
			if err != nil {
				t.Fatalf("TryLock on hardlink after probeLockWith unlink failed (lock leaked): %v", err)
			}
			if err := lock.Close(); err != nil {
				t.Fatal(err)
			}

			// Exclusively locked file unlinked between OpenFile and Lstat is
			// also treated as unlocked once the path no longer exists.
			heldPath := filepath.Join(dir, "held.lock")
			heldLock, err := TryLock(heldPath)
			if err != nil {
				t.Fatal(err)
			}
			defer heldLock.Close()
			probe, err = probeLockWith(heldPath, tc.mode, func(p string) (os.FileInfo, error) {
				if err := os.Remove(p); err != nil {
					t.Fatal(err)
				}
				return os.Lstat(p)
			})
			if err != nil {
				t.Fatalf("probeLockWith(held unlink) error = %v, want nil", err)
			}
			if probe == nil || probe.Held || probe.file != nil {
				t.Fatalf("probeLockWith(held unlink) = %+v, want empty unlocked Probe", probe)
			}
			if err := probe.Close(); err != nil {
				t.Fatalf("probe.Close() = %v, want nil", err)
			}

			// Non-ErrNotExist Lstat errors still fail closed and release locks.
			errPath := filepath.Join(dir, "lstat-err.lock")
			if err := os.WriteFile(errPath, nil, 0600); err != nil {
				t.Fatal(err)
			}
			probe, err = probeLockWith(errPath, tc.mode, func(string) (os.FileInfo, error) {
				return nil, syscall.EIO
			})
			if !errors.Is(err, syscall.EIO) || probe != nil {
				t.Fatalf("probeLockWith(EIO) = (%+v, %v), want (nil, EIO)", probe, err)
			}
			lock, err = TryLock(errPath)
			if err != nil {
				t.Fatalf("TryLock after probeLockWith(EIO) failed (lock leaked): %v", err)
			}
			if err := lock.Close(); err != nil {
				t.Fatal(err)
			}
		})
	}
}

func TestLockProbeCacheHeldConcurrentUnlink(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	// Cache-miss path: unlocked file unlinked between OpenFile and Lstat
	// unlocks, closes, leaves no cache entry, and returns (false, nil).
	unlocked := filepath.Join(dir, "unlocked.lock")
	if err := os.WriteFile(unlocked, nil, 0600); err != nil {
		t.Fatal(err)
	}
	hardlink := filepath.Join(dir, "unlocked-hardlink.lock")
	if err := os.Link(unlocked, hardlink); err != nil {
		t.Fatal(err)
	}
	cache := NewLockProbeCache()
	defer cache.Close()
	unlockCalls := 0
	cache.unlock = func(fd int) error {
		unlockCalls++
		return unlockFlock(fd)
	}
	cache.lstat = func(p string) (os.FileInfo, error) {
		if err := os.Remove(p); err != nil {
			t.Fatal(err)
		}
		return os.Lstat(p)
	}
	if held, err := cache.Held(unlocked); err != nil || held {
		t.Fatalf("cache-miss Held(unlocked unlink) = (%v, %v), want (false, nil)", held, err)
	}
	if unlockCalls != 1 {
		t.Fatalf("cache-miss unlock calls on unlocked unlink = %d, want 1", unlockCalls)
	}
	if _, ok := cache.entries[unlocked]; ok {
		t.Fatal("cache-miss Held cached unlinked path")
	}
	lock, err := TryLock(hardlink)
	if err != nil {
		t.Fatalf("TryLock on hardlink after cache-miss unlink failed (LOCK_SH leaked): %v", err)
	}
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}

	// Cache-miss path: exclusively locked file unlinked between OpenFile and
	// Lstat does not call unlock, closes, leaves no cache entry, and returns
	// (false, nil).
	heldPath := filepath.Join(dir, "held.lock")
	heldLock, err := TryLock(heldPath)
	if err != nil {
		t.Fatal(err)
	}
	defer heldLock.Close()
	unlockCalls = 0
	if held, err := cache.Held(heldPath); err != nil || held {
		t.Fatalf("cache-miss Held(held unlink) = (%v, %v), want (false, nil)", held, err)
	}
	if unlockCalls != 0 {
		t.Fatalf("cache-miss unlock calls on held unlink = %d, want 0", unlockCalls)
	}
	if _, ok := cache.entries[heldPath]; ok {
		t.Fatal("cache-miss Held cached unlinked held path")
	}

	// Cache-miss path: if unlock fails on an unlinked unlocked file, fail
	// closed by closing the descriptor (releasing LOCK_SH) and returning the
	// unlock error without caching.
	unlockFailPath := filepath.Join(dir, "unlock-fail.lock")
	if err := os.WriteFile(unlockFailPath, nil, 0600); err != nil {
		t.Fatal(err)
	}
	unlockFailLink := filepath.Join(dir, "unlock-fail-hardlink.lock")
	if err := os.Link(unlockFailPath, unlockFailLink); err != nil {
		t.Fatal(err)
	}
	unlockErr := errors.New("synthetic unlock failure")
	cache.unlock = func(int) error {
		return unlockErr
	}
	if held, err := cache.Held(unlockFailPath); !errors.Is(err, unlockErr) || held {
		t.Fatalf("cache-miss Held(unlink + unlock error) = (%v, %v), want (false, %v)", held, err, unlockErr)
	}
	if _, ok := cache.entries[unlockFailPath]; ok {
		t.Fatal("cache-miss Held cached path after unlock failure")
	}
	lock, err = TryLock(unlockFailLink)
	if err != nil {
		t.Fatalf("TryLock after unlink + unlock failure failed (LOCK_SH leaked): %v", err)
	}
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}

	// Cache-hit inode replacement followed by cache-miss unlink evicts the old
	// entry, leaves no stale cache entry, and returns (false, nil).
	replacedPath := filepath.Join(dir, "replaced.lock")
	if err := os.WriteFile(replacedPath, nil, 0600); err != nil {
		t.Fatal(err)
	}
	cache.unlock = nil
	cache.lstat = nil
	if held, err := cache.Held(replacedPath); err != nil || held {
		t.Fatalf("warm replacedPath Held = (%v, %v), want (false, nil)", held, err)
	}
	if _, ok := cache.entries[replacedPath]; !ok {
		t.Fatal("expected replacedPath to be cached")
	}
	replacement := filepath.Join(dir, "replacement.lock")
	if err := os.WriteFile(replacement, nil, 0600); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(replacement, replacedPath); err != nil {
		t.Fatal(err)
	}
	lstatCalls := 0
	cache.lstat = func(p string) (os.FileInfo, error) {
		lstatCalls++
		if lstatCalls == 2 {
			if err := os.Remove(p); err != nil {
				t.Fatal(err)
			}
		}
		return os.Lstat(p)
	}
	if held, err := cache.Held(replacedPath); err != nil || held {
		t.Fatalf("replaced + unlinked Held = (%v, %v), want (false, nil)", held, err)
	}
	if lstatCalls != 2 {
		t.Fatalf("lstat calls during replace + unlink = %d, want 2", lstatCalls)
	}
	if _, ok := cache.entries[replacedPath]; ok {
		t.Fatal("stale cache entry remained after replace + unlink")
	}

	// Cache-miss path: non-ErrNotExist Lstat errors still fail closed and
	// release LOCK_SH.
	errPath := filepath.Join(dir, "lstat-err.lock")
	if err := os.WriteFile(errPath, nil, 0600); err != nil {
		t.Fatal(err)
	}
	cache.lstat = func(string) (os.FileInfo, error) {
		return nil, syscall.EIO
	}
	if held, err := cache.Held(errPath); !errors.Is(err, syscall.EIO) || held {
		t.Fatalf("cache-miss Held(EIO) = (%v, %v), want (false, EIO)", held, err)
	}
	if _, ok := cache.entries[errPath]; ok {
		t.Fatal("cache-miss Held cached path after EIO")
	}
	lock, err = TryLock(errPath)
	if err != nil {
		t.Fatalf("TryLock after cache-miss Held(EIO) failed (LOCK_SH leaked): %v", err)
	}
	if err := lock.Close(); err != nil {
		t.Fatal(err)
	}
}

type syntheticFileInfo struct {
	modTime time.Time
}

func (f syntheticFileInfo) Name() string       { return "dir" }
func (f syntheticFileInfo) Size() int64        { return 0 }
func (f syntheticFileInfo) Mode() os.FileMode  { return os.ModeDir | 0700 }
func (f syntheticFileInfo) ModTime() time.Time { return f.modTime }
func (f syntheticFileInfo) IsDir() bool        { return true }
func (f syntheticFileInfo) Sys() any           { return nil }

func TestVersionSettled(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	info, err := os.Lstat(dir)
	if err != nil {
		t.Fatal(err)
	}
	ct, ok := statCtime(info)
	if !ok {
		t.Fatal("expected statCtime to succeed for real directory")
	}
	ctime := time.Unix(int64(ct.Sec), int64(ct.Nsec))
	latest := info.ModTime()
	if ctime.After(latest) {
		latest = ctime
	}

	if VersionSettled(nil, latest.Add(time.Second)) {
		t.Fatal("VersionSettled(nil) = true, want false")
	}
	if VersionSettled(info, time.Time{}) {
		t.Fatal("VersionSettled(zero capturedAt) = true, want false")
	}
	if VersionSettled(syntheticFileInfo{modTime: latest.Add(-time.Hour)}, latest.Add(time.Second)) {
		t.Fatal("VersionSettled(synthetic without Stat_t) = true, want false")
	}
	if VersionSettled(info, latest) {
		t.Fatal("VersionSettled at age 0 = true, want false")
	}
	if VersionSettled(info, latest.Add(RacyStatMargin/2)) {
		t.Fatal("VersionSettled within margin = true, want false")
	}
	if VersionSettled(info, latest.Add(RacyStatMargin)) {
		t.Fatal("VersionSettled at exact margin boundary = true, want false")
	}
	if !VersionSettled(info, latest.Add(RacyStatMargin+time.Nanosecond)) {
		t.Fatal("VersionSettled strictly past margin = false, want true")
	}
	if VersionSettled(info, latest.Add(-time.Second)) {
		t.Fatal("VersionSettled with future timestamps = true, want false")
	}

	// Backdating mtime via os.Chtimes leaves ctime fresh; VersionSettled must
	// still reject the directory until ctime ages past RacyStatMargin.
	past := latest.Add(-time.Hour)
	if err := os.Chtimes(dir, past, past); err != nil {
		t.Fatal(err)
	}
	chtimedInfo, err := os.Lstat(dir)
	if err != nil {
		t.Fatal(err)
	}
	newCT, ok := statCtime(chtimedInfo)
	if !ok {
		t.Fatal("expected statCtime after Chtimes")
	}
	newCtime := time.Unix(int64(newCT.Sec), int64(newCT.Nsec))
	if VersionSettled(chtimedInfo, newCtime.Add(RacyStatMargin)) {
		t.Fatal("VersionSettled accepted fresh ctime with backdated mtime")
	}
	if !VersionSettled(chtimedInfo, newCtime.Add(RacyStatMargin+time.Nanosecond)) {
		t.Fatal("VersionSettled rejected settled ctime with backdated mtime")
	}
}

func TestOpenRegularTruncate(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()

	// Creating a new regular file uses 0600 permissions.
	logPath := filepath.Join(dir, "run-1.log")
	f, err := OpenRegularTruncate(logPath, 0600)
	if err != nil {
		t.Fatalf("OpenRegularTruncate create: %v", err)
	}
	if _, err := f.WriteString("first run output\n"); err != nil {
		f.Close()
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
	info, err := os.Lstat(logPath)
	if err != nil {
		t.Fatal(err)
	}
	if perm := info.Mode().Perm(); perm != 0600 {
		t.Fatalf("permissions = %04o, want 0600", perm)
	}

	// Reopening truncates prior contents.
	f, err = OpenRegularTruncate(logPath, 0600)
	if err != nil {
		t.Fatalf("OpenRegularTruncate truncate: %v", err)
	}
	if _, err := f.WriteString("second\n"); err != nil {
		f.Close()
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
	got, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatal(err)
	}
	if string(got) != "second\n" {
		t.Fatalf("content after truncate = %q, want %q", got, "second\n")
	}

	// Symlink to an existing file is rejected without truncating its target.
	target := filepath.Join(dir, "target.txt")
	if err := os.WriteFile(target, []byte("precious\n"), 0600); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(dir, "link.log")
	if err := os.Symlink(target, link); err != nil {
		t.Fatal(err)
	}
	if bad, err := OpenRegularTruncate(link, 0600); !errors.Is(err, ErrNotRegularFile) {
		if bad != nil {
			bad.Close()
		}
		t.Fatalf("OpenRegularTruncate(symlink) = %v, want ErrNotRegularFile", err)
	}
	if got, err := os.ReadFile(target); err != nil || string(got) != "precious\n" {
		t.Fatalf("symlink target modified: %q, %v", got, err)
	}

	// Dangling symlink is rejected without creating its target.
	missingTarget := filepath.Join(dir, "never-created.txt")
	dangling := filepath.Join(dir, "dangling.log")
	if err := os.Symlink(missingTarget, dangling); err != nil {
		t.Fatal(err)
	}
	if bad, err := OpenRegularTruncate(dangling, 0600); !errors.Is(err, ErrNotRegularFile) {
		if bad != nil {
			bad.Close()
		}
		t.Fatalf("OpenRegularTruncate(dangling) = %v, want ErrNotRegularFile", err)
	}
	if _, err := os.Lstat(missingTarget); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("dangling symlink target should not exist: %v", err)
	}

	// Directory is rejected.
	subdir := filepath.Join(dir, "subdir.log")
	if err := os.Mkdir(subdir, 0700); err != nil {
		t.Fatal(err)
	}
	if bad, err := OpenRegularTruncate(subdir, 0600); !errors.Is(err, ErrNotRegularFile) {
		if bad != nil {
			bad.Close()
		}
		t.Fatalf("OpenRegularTruncate(dir) = %v, want ErrNotRegularFile", err)
	}

	// FIFO without reader is rejected without blocking.
	fifo := filepath.Join(dir, "fifo.log")
	if err := syscall.Mkfifo(fifo, 0600); err != nil {
		t.Fatal(err)
	}
	if bad, err := OpenRegularTruncate(fifo, 0600); !errors.Is(err, ErrNotRegularFile) {
		if bad != nil {
			bad.Close()
		}
		t.Fatalf("OpenRegularTruncate(fifo no reader) = %v, want ErrNotRegularFile", err)
	}

	// FIFO with an active reader is still rejected via fstat.
	reader, err := os.OpenFile(fifo, os.O_RDONLY|syscall.O_NONBLOCK, 0)
	if err != nil {
		t.Fatal(err)
	}
	defer reader.Close()
	if bad, err := OpenRegularTruncate(fifo, 0600); !errors.Is(err, ErrNotRegularFile) {
		if bad != nil {
			bad.Close()
		}
		t.Fatalf("OpenRegularTruncate(fifo with reader) = %v, want ErrNotRegularFile", err)
	}
}
