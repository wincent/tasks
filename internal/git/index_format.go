package git

import (
	"bytes"
	"encoding/binary"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"time"

	"github.com/wincent/tasks/internal/state"
)

const indexFormatCacheEntries = 64

var sharedIndexFormatCache indexFormatCache

type indexFormatCache struct {
	maxEntries int
	now        func() time.Time
	mu         sync.Mutex
	entries    map[string]os.FileInfo
	order      []string
	reads      uint64
}

func (c *indexFormatCache) entryLimit() int {
	if c.maxEntries > 0 {
		return c.maxEntries
	}
	return indexFormatCacheEntries
}

func (c *indexFormatCache) currentTime() time.Time {
	if c.now != nil {
		return c.now()
	}
	return time.Now()
}

func (c *indexFormatCache) hit(key string, info os.FileInfo, capturedAt time.Time) bool {
	if !state.VersionSettled(info, capturedAt) {
		return false
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	cached, ok := c.entries[key]
	return ok && state.SameVersion(cached, info)
}

func (c *indexFormatCache) removeLocked(key string) {
	if _, ok := c.entries[key]; !ok {
		return
	}
	delete(c.entries, key)
	for i, existing := range c.order {
		if existing == key {
			copy(c.order[i:], c.order[i+1:])
			c.order[len(c.order)-1] = ""
			c.order = c.order[:len(c.order)-1]
			break
		}
	}
}

func (c *indexFormatCache) record(key string, info os.FileInfo, capturedAt time.Time) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if !state.VersionSettled(info, capturedAt) {
		c.removeLocked(key)
		return
	}
	if c.entries == nil {
		c.entries = make(map[string]os.FileInfo)
	}
	if _, exists := c.entries[key]; !exists {
		limit := c.entryLimit()
		for len(c.entries) >= limit && len(c.order) > 0 {
			oldest := c.order[0]
			copy(c.order, c.order[1:])
			c.order[len(c.order)-1] = ""
			c.order = c.order[:len(c.order)-1]
			delete(c.entries, oldest)
		}
		c.order = append(c.order, key)
	}
	c.entries[key] = info
}

func (c *indexFormatCache) forget(key string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.removeLocked(key)
}

func canonicalIndexFormatPath(path string) string {
	dir, base := filepath.Split(path)
	if base == "" || base == "." || base == ".." {
		if abs, err := filepath.Abs(path); err == nil {
			return abs
		}
		return filepath.Clean(path)
	}
	if dir == "" {
		dir = "."
	}
	if !filepath.IsAbs(dir) {
		if wd, err := os.Getwd(); err == nil {
			dir = wd + string(filepath.Separator) + dir
		}
	}
	if resolvedDir, err := filepath.EvalSymlinks(dir); err == nil {
		return filepath.Join(resolvedDir, base)
	}
	if abs, err := filepath.Abs(path); err == nil {
		return abs
	}
	return filepath.Clean(path)
}

// Validate extensions before libgit2 can discard an optional extension on write.
// v4 prefix compression is parsed only to locate extension boundaries; libgit2
// remains responsible for checksum, entry semantics and object validation.
func validateIndexFormat(path string) error {
	return sharedIndexFormatCache.validate(path)
}

func (c *indexFormatCache) validate(path string) error {
	capturedAt := c.currentTime()
	file, info, err := openRegularFile(path)
	key := canonicalIndexFormatPath(path)
	if errors.Is(err, os.ErrNotExist) {
		c.forget(key)
		return nil
	}
	if errors.Is(err, errNotRegularFile) {
		c.forget(key)
		return errors.New("Git index must be a regular non-symlink file")
	}
	if err != nil {
		c.forget(key)
		return err
	}
	defer file.Close()

	if c.hit(key, info, capturedAt) {
		return nil
	}

	c.mu.Lock()
	c.reads++
	c.mu.Unlock()

	data, err := state.ReadPreallocated(file, info.Size())
	if err != nil {
		c.forget(key)
		return err
	}
	if err := validateIndexFormatBytes(data); err != nil {
		c.forget(key)
		return err
	}
	c.record(key, info, capturedAt)
	return nil
}

func validateIndexFormatBytes(data []byte) error {
	if len(data) < 32 || string(data[:4]) != "DIRC" {
		return errors.New("invalid Git index header")
	}
	version := binary.BigEndian.Uint32(data[4:8])
	if version < 2 || version > 4 {
		return fmt.Errorf("unsupported Git index version %d; preserve the index and convert it explicitly before retrying", version)
	}
	count := binary.BigEndian.Uint32(data[8:12])
	end, offset := len(data)-20, 12
	malformed := errors.New("malformed Git index entries or extensions")
	for i := uint32(0); i < count; i++ {
		start := offset
		if offset+62 > end {
			return malformed
		}
		flags := binary.BigEndian.Uint16(data[offset+60 : offset+62])
		offset += 62
		if flags&0x4000 != 0 {
			if version == 2 || offset+2 > end {
				return malformed
			}
			offset += 2
		}
		if version == 4 {
			// Strip-count uses Git's OFS_DELTA variable-length encoding.
			for n := 0; ; n++ {
				if offset >= end || n > 9 {
					return malformed
				}
				b := data[offset]
				offset++
				if b&0x80 == 0 {
					break
				}
			}
		}
		if offset >= end {
			return malformed
		}
		n := bytes.IndexByte(data[offset:end], 0)
		if n < 0 {
			return malformed
		}
		offset += n + 1
		if version != 4 {
			offset = start + ((offset-start+7)/8)*8
		}
		if offset > end {
			return malformed
		}
	}
	for offset < end {
		if offset+8 > end {
			return malformed
		}
		name := string(data[offset : offset+4])
		size := uint64(binary.BigEndian.Uint32(data[offset+4 : offset+8]))
		offset += 8
		if size > uint64(end-offset) {
			return malformed
		}
		switch name {
		case "link":
			return errors.New("unsupported split Git index (link extension); preserve it and disable split index explicitly before retrying")
		case "sdir":
			return errors.New("unsupported sparse Git index (sdir extension); preserve it and expand to a full index explicitly before retrying")
		case "TREE", "REUC", "NAME", "EOIE", "IEOT", "UNTR", "FSMN":
			// Known cache extensions are optional; libgit2 may invalidate them.
		default:
			return fmt.Errorf("unsupported Git index extension %q; preserving the index rather than dropping unknown state", name)
		}
		offset += int(size)
	}
	return nil
}
