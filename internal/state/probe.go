//go:build darwin || linux

package state

import (
	"errors"
	"os"
	"syscall"
)

// Probe keeps a shared observation lock when no exclusive writer exists. It
// never creates or unlinks a file, and concurrent readers cannot masquerade as
// exclusive owners. Held describes the kernel lock, never PID liveness.
type Probe struct {
	Held bool
	file *os.File
}

func ProbeLock(path string) (*Probe, error) {
	return probeLock(path, syscall.LOCK_SH)
}

// ProbeExclusiveLock also detects shared owners, without creating the file.
func ProbeExclusiveLock(path string) (*Probe, error) {
	return probeLock(path, syscall.LOCK_EX)
}

const maxCachedLockProbes = 128

func flockNonBlock(fd int, mode int) (bool, error) {
	for {
		err := syscall.Flock(fd, mode|syscall.LOCK_NB)
		if errors.Is(err, syscall.EINTR) {
			continue
		}
		if errors.Is(err, syscall.EWOULDBLOCK) {
			return true, nil
		}
		return false, err
	}
}

func unlockFlock(fd int) error {
	return unlockFlockWith(fd, syscall.Flock)
}

func unlockFlockWith(fd int, flock func(int, int) error) error {
	for {
		err := flock(fd, syscall.LOCK_UN)
		if errors.Is(err, syscall.EINTR) {
			continue
		}
		return err
	}
}

func probeLock(path string, mode int) (*Probe, error) {
	return probeLockWith(path, mode, os.Lstat)
}

func probeLockWith(path string, mode int, lstat func(string) (os.FileInfo, error)) (*Probe, error) {
	file, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if errors.Is(err, os.ErrNotExist) {
		return &Probe{}, nil
	}
	if err != nil {
		return nil, err
	}
	closeError := func(err error) (*Probe, error) { file.Close(); return nil, err }
	info, err := file.Stat()
	if err != nil {
		return closeError(err)
	}
	if !info.Mode().IsRegular() {
		return closeError(errors.New("lock probe requires a regular file"))
	}
	held, lockErr := flockNonBlock(int(file.Fd()), mode)
	if lockErr != nil {
		return closeError(lockErr)
	}
	actual, err := lstat(path)
	if err != nil {
		if !held {
			_ = unlockFlock(int(file.Fd()))
		}
		if errors.Is(err, os.ErrNotExist) {
			_ = file.Close()
			return &Probe{}, nil
		}
		return closeError(err)
	}
	if !actual.Mode().IsRegular() || !os.SameFile(info, actual) {
		if !held {
			_ = unlockFlock(int(file.Fd()))
		}
		return closeError(errors.New("lock identity changed during probe"))
	}
	return &Probe{Held: held, file: file}, nil
}

func (probe *Probe) Close() error {
	if probe.file == nil {
		return nil
	}
	file := probe.file
	probe.file = nil
	if !probe.Held {
		_ = unlockFlock(int(file.Fd()))
	}
	return file.Close()
}

type cachedLockProbe struct {
	file *os.File
	info os.FileInfo
}

// LockProbeCache reuses read-only descriptors for repeated non-blocking shared
// lock probes against permanent lock inodes without opening or closing on every
// poll. Descriptors never hold locks between calls, and removal, replacement,
// or swap to a non-regular file is detected fail-closed.
type LockProbeCache struct {
	entries map[string]*cachedLockProbe
	opens   int
	unlock  func(int) error
	lstat   func(string) (os.FileInfo, error)
}

// NewLockProbeCache creates an empty reusable lock probe cache.
func NewLockProbeCache() *LockProbeCache {
	return &LockProbeCache{entries: map[string]*cachedLockProbe{}}
}

func (c *LockProbeCache) unlockFD(fd int) error {
	if c != nil && c.unlock != nil {
		return c.unlock(fd)
	}
	return unlockFlock(fd)
}

func (c *LockProbeCache) lstatPath(path string) (os.FileInfo, error) {
	if c != nil && c.lstat != nil {
		return c.lstat(path)
	}
	return os.Lstat(path)
}

// Held reports whether path currently has an exclusive kernel lock held.
func (c *LockProbeCache) Held(path string) (bool, error) {
	if c != nil {
		if entry, ok := c.entries[path]; ok {
			held, err := flockNonBlock(int(entry.file.Fd()), syscall.LOCK_SH)
			if err != nil {
				c.delete(path)
				return false, err
			}
			actual, lstatErr := c.lstatPath(path)
			if !held {
				if err := c.unlockFD(int(entry.file.Fd())); err != nil {
					c.delete(path)
					return false, err
				}
			}
			if errors.Is(lstatErr, os.ErrNotExist) {
				c.delete(path)
				return false, nil
			}
			if lstatErr != nil {
				c.delete(path)
				return false, lstatErr
			}
			if actual.Mode().IsRegular() && os.SameFile(entry.info, actual) {
				return held, nil
			}
			c.delete(path)
		}
	}

	if c != nil {
		c.opens++
	}
	file, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if errors.Is(err, os.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	info, err := file.Stat()
	if err != nil {
		file.Close()
		return false, err
	}
	if !info.Mode().IsRegular() {
		file.Close()
		return false, errors.New("lock probe requires a regular file")
	}
	held, err := flockNonBlock(int(file.Fd()), syscall.LOCK_SH)
	if err != nil {
		file.Close()
		return false, err
	}
	actual, lstatErr := c.lstatPath(path)
	if !held {
		if err := c.unlockFD(int(file.Fd())); err != nil {
			file.Close()
			c.delete(path)
			return false, err
		}
	}
	if errors.Is(lstatErr, os.ErrNotExist) {
		file.Close()
		c.delete(path)
		return false, nil
	}
	if lstatErr != nil {
		file.Close()
		return false, lstatErr
	}
	if !actual.Mode().IsRegular() || !os.SameFile(info, actual) {
		file.Close()
		return false, errors.New("lock identity changed during probe")
	}
	if c != nil && len(c.entries) < maxCachedLockProbes {
		if c.entries == nil {
			c.entries = map[string]*cachedLockProbe{}
		}
		c.entries[path] = &cachedLockProbe{file: file, info: info}
	} else {
		_ = file.Close()
	}
	return held, nil
}

func (c *LockProbeCache) delete(path string) {
	if c == nil {
		return
	}
	if entry, ok := c.entries[path]; ok {
		_ = entry.file.Close()
		delete(c.entries, path)
	}
}

// Prune closes and removes cached descriptors not present in keep.
func (c *LockProbeCache) Prune(keep map[string]struct{}) {
	if c == nil {
		return
	}
	for path := range c.entries {
		if _, ok := keep[path]; !ok {
			c.delete(path)
		}
	}
}

// Close releases all cached file descriptors.
func (c *LockProbeCache) Close() {
	if c == nil {
		return
	}
	for path := range c.entries {
		c.delete(path)
	}
}
