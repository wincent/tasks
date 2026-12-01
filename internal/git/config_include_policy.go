package git

import (
	"bytes"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"time"
)

// The cache retains only Go-owned, unevaluated parser records. Every operation
// still captures current file bytes and identity before looking anything up.
// Bound both entry count and retained bytes; oversized files are parsed normally
// but not retained. Eviction affects cost only, never configuration semantics.
const configurationParseCacheEntries = 128
const configurationParseCacheBytes = 8 << 20

type configurationParsedFile struct {
	identity string
	contents configurationFileContents
	records  []hasconfigRecord
	size     int
}

// Only prepared repository handles opt into this process-lifetime pool. Its
// zero-value cache has no parent, so standalone local-cache semantics stay local.
// No native resource, evaluated graph, or command capture enters either layer.
var sharedConfigurationParses configurationParseCache

type configurationParseCache struct {
	shared     *configurationParseCache // immutable after construction; parent has no parent
	maxEntries int                      // optional override; zero defaults to configurationParseCacheEntries
	maxBytes   int                      // optional override; zero defaults to configurationParseCacheBytes
	mu         sync.Mutex
	entries    map[string]configurationParsedFile
	bytes      int
	parses     uint64 // parser attempts on misses, including malformed inputs
}

func (cache *configurationParseCache) entryLimit() int {
	if cache.maxEntries > 0 {
		return cache.maxEntries
	}
	return configurationParseCacheEntries
}

func (cache *configurationParseCache) byteLimit() int {
	if cache.maxBytes > 0 {
		return cache.maxBytes
	}
	return configurationParseCacheBytes
}

func (cache *configurationParseCache) clear() {
	cache.mu.Lock()
	defer cache.mu.Unlock()
	cache.entries, cache.bytes = nil, 0
}

func (cache *configurationParseCache) forget(path string) {
	cache.mu.Lock()
	defer cache.mu.Unlock()
	cache.bytes -= cache.entries[path].size
	delete(cache.entries, path)
}

// Lock order is handle then pool; the pool never calls back into a handle.
// Holding the pool lock through parsing coalesces concurrent identical misses.
// Returned references remain live Go objects after eviction or handle close.
func (cache *configurationParseCache) borrowFile(path, identity string, contents configurationFileContents) (configurationParsedFile, bool, error) {
	cache.mu.Lock()
	defer cache.mu.Unlock()
	previous, ok := cache.entries[path]
	if ok && previous.identity == identity && os.SameFile(previous.contents.info, contents.info) && bytes.Equal(previous.contents.data, contents.data) {
		return previous, false, nil
	}
	// A failed replacement never becomes a hit on a previous successful parse.
	cache.bytes -= previous.size
	delete(cache.entries, path)
	var file configurationParsedFile
	var err error
	parsed := true
	if cache.shared != nil {
		file, parsed, err = cache.shared.borrowFile(path, identity, contents)
	} else {
		var records []hasconfigRecord
		records, err = configurationParseFileRecords(path, contents.data)
		if err == nil {
			// Own the exact-byte witness, even if the caller later reuses its
			// capture buffer. Account slice capacity and record/string storage.
			data := bytes.Clone(contents.data)
			size := 512 + len(path) + len(identity) + cap(data) + cap(records)*128
			for _, record := range records {
				size += len(record.name) + len(record.origin) + len(record.backend)
				if record.value != nil {
					size += len(*record.value)
				}
			}
			file = configurationParsedFile{identity: identity, contents: configurationFileContents{data: data, info: contents.info}, records: records, size: size}
		}
	}
	if parsed {
		cache.parses++ // actual parser attempts attributable to this handle
	}
	if err != nil {
		return configurationParsedFile{}, parsed, err
	}
	size := file.size
	maxBytes := cache.byteLimit()
	if size <= maxBytes {
		if len(cache.entries) >= cache.entryLimit() || cache.bytes+size > maxBytes {
			cache.entries, cache.bytes = nil, 0
		}
		if cache.entries == nil {
			cache.entries = make(map[string]configurationParsedFile)
		}
		cache.entries[path] = file
		cache.bytes += size
	}
	return file, parsed, nil
}

type configurationFileContents struct {
	data []byte
	info os.FileInfo
}

type configurationFileWitness struct {
	path     string
	identity string
	exists   bool
	noFollow bool
	info     os.FileInfo
	data     []byte
	records  []hasconfigRecord
}

func readConfigurationFile(file *os.File, info os.FileInfo) ([]byte, error) {
	if !info.Mode().IsRegular() {
		return nil, errNotRegularFile
	}
	size := info.Size()
	if size > maxRepositoryConfigBytes {
		return nil, errFileTooLarge
	}
	if size < 0 {
		size = 0
	}
	// Preallocate size+1 so an unchanged regular file completes in one Read + EOF,
	// while LimitReader bounds concurrent growth past maxRepositoryConfigBytes.
	data := make([]byte, 0, int(size)+1)
	limited := io.LimitReader(file, maxRepositoryConfigBytes+1)
	for {
		if len(data) == cap(data) {
			rest, err := io.ReadAll(limited)
			if err != nil {
				return nil, err
			}
			data = append(data, rest...)
			break
		}
		n, err := limited.Read(data[len(data):cap(data)])
		data = data[:len(data)+n]
		if err == io.EOF {
			break
		}
		if err != nil {
			return nil, err
		}
	}
	if int64(len(data)) > maxRepositoryConfigBytes {
		return nil, errFileTooLarge
	}
	return data, nil
}

// A fresh capture is created at each operation boundary. Aliases share captured
// bytes, but retain distinct lexical origins for relative includes and gitdir:./.
// Neither condition results nor missing files survive the operation boundary.
type configurationFileCapture struct {
	work            *configurationWork
	cache           *configurationParseCache
	contents        map[string]configurationFileContents
	records         map[string][]hasconfigRecord
	noFollowChecked map[string]struct{}
	dirIdentity     map[string]string
	witnessOrder    []configurationFileWitness
	witnessed       map[string]int
}

func newConfigurationFileCapture(cache *configurationParseCache) *configurationFileCapture {
	return &configurationFileCapture{cache: cache, contents: make(map[string]configurationFileContents), records: make(map[string][]hasconfigRecord)}
}

func (capture *configurationFileCapture) resolveDir(dir string) (string, bool) {
	if capture.dirIdentity == nil {
		capture.dirIdentity = make(map[string]string, 4)
	}
	if resolved, ok := capture.dirIdentity[dir]; ok {
		return resolved, true
	}
	resolved, err := filepath.EvalSymlinks(dir)
	if err != nil {
		return "", false
	}
	capture.dirIdentity[dir] = resolved
	return resolved, true
}

func (capture *configurationFileCapture) captureFile(path string, noFollow bool) (string, configurationFileContents, error, error) {
	if filepath.IsAbs(path) && path != "/" && filepath.Clean(path) == path {
		dir, base := filepath.Dir(path), filepath.Base(path)
		if resolvedDir, ok := capture.resolveDir(dir); ok {
			candidate := filepath.Join(resolvedDir, base)
			if existing, ok := capture.contents[candidate]; ok {
				if info, err := os.Lstat(candidate); err == nil && info.Mode()&os.ModeSymlink == 0 || os.IsNotExist(err) {
					return candidate, existing, nil, nil
				}
				if noFollow {
					return candidate, configurationFileContents{}, nil, errNotRegularFile
				}
			} else {
				file, err := os.OpenFile(candidate, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
				if err == nil {
					if capture.work != nil {
						capture.work.reads++
					}
					var contents configurationFileContents
					contents.info, err = file.Stat()
					if err == nil {
						contents.data, err = readConfigurationFile(file, contents.info)
					}
					err = errors.Join(err, file.Close())
					if err != nil {
						return candidate, configurationFileContents{}, nil, err
					}
					capture.contents[candidate] = contents
					return candidate, contents, nil, nil
				}
				if os.IsNotExist(err) {
					if capture.work != nil {
						capture.work.reads++
					}
					var contents configurationFileContents
					capture.contents[candidate] = contents
					return candidate, contents, nil, nil
				}
				if noFollow {
					if isNonRegularOpenError(err) {
						err = errNotRegularFile
					}
					return candidate, configurationFileContents{}, nil, err
				}
				if errors.Is(err, syscall.ENXIO) || errors.Is(err, syscall.EOPNOTSUPP) || errors.Is(err, syscall.EISDIR) {
					return candidate, configurationFileContents{}, nil, errNotRegularFile
				}
			}
		}
	}
	if noFollow {
		file, info, err := openConfigurationFile(path, true)
		if os.IsNotExist(err) {
			identity, resolveErr := configurationIncludeIdentity(path)
			if resolveErr != nil {
				return "", configurationFileContents{}, resolveErr, nil
			}
			if capture.work != nil {
				capture.work.reads++
			}
			var contents configurationFileContents
			capture.contents[identity] = contents
			return identity, contents, nil, nil
		}
		if err != nil {
			return "", configurationFileContents{}, nil, err
		}
		if capture.work != nil {
			capture.work.reads++
		}
		var contents configurationFileContents
		contents.info = info
		contents.data, err = readConfigurationFile(file, info)
		err = errors.Join(err, file.Close())
		if err != nil {
			return "", configurationFileContents{}, nil, err
		}
		identity, resolveErr := configurationIncludeIdentity(path)
		if resolveErr != nil {
			return "", configurationFileContents{}, resolveErr, nil
		}
		capture.contents[identity] = contents
		return identity, contents, nil, nil
	}
	identity, err := configurationIncludeIdentity(path)
	if err != nil {
		return "", configurationFileContents{}, err, nil
	}
	contents, ok := capture.contents[identity]
	if !ok {
		if capture.work != nil {
			capture.work.reads++
		}
		file, info, err := openConfigurationFile(path, false)
		if os.IsNotExist(err) {
			capture.contents[identity] = contents
		} else if err != nil {
			return identity, configurationFileContents{}, nil, err
		} else {
			contents.info = info
			contents.data, err = readConfigurationFile(file, info)
			err = errors.Join(err, file.Close())
			if err != nil {
				return identity, configurationFileContents{}, nil, err
			}
			capture.contents[identity] = contents
		}
	}
	return identity, contents, nil, nil
}

func (capture *configurationFileCapture) recordWitness(w configurationFileWitness) {
	if capture.witnessed == nil {
		capture.witnessed = make(map[string]int)
	}
	if idx, ok := capture.witnessed[w.path]; ok {
		if w.noFollow {
			capture.witnessOrder[idx].noFollow = true
		}
		return
	}
	capture.witnessed[w.path] = len(capture.witnessOrder)
	capture.witnessOrder = append(capture.witnessOrder, w)
}

// validateWitness re-captures w.path at the current operation boundary and
// checks that its resolved identity, file identity, and exact bytes match w.
// Errors and mismatches return false without poisoning capture state so full
// evaluation can run and produce canonical errors.
func (capture *configurationFileCapture) validateWitness(w configurationFileWitness) bool {
	if work := capture.work; work != nil {
		work.captures++
		start := time.Now()
		defer func() { work.captureTime += time.Since(start) }()
	}
	identity, contents, resolveErr, readErr := capture.captureFile(w.path, w.noFollow)
	if resolveErr != nil || readErr != nil || identity != w.identity {
		return false
	}
	if !w.exists {
		if contents.info != nil {
			return false
		}
		capture.records[w.path] = nil
		if w.noFollow {
			if capture.noFollowChecked == nil {
				capture.noFollowChecked = make(map[string]struct{})
			}
			capture.noFollowChecked[w.path] = struct{}{}
		}
		capture.recordWitness(configurationFileWitness{path: w.path, identity: identity, noFollow: w.noFollow})
		return true
	}
	if contents.info == nil {
		capture.cache.forget(w.path)
		return false
	}
	if !os.SameFile(w.info, contents.info) || !bytes.Equal(w.data, contents.data) {
		return false
	}
	capture.records[w.path] = w.records
	if w.noFollow {
		if capture.noFollowChecked == nil {
			capture.noFollowChecked = make(map[string]struct{})
		}
		capture.noFollowChecked[w.path] = struct{}{}
	}
	capture.recordWitness(w)
	return true
}

// The capture and parse cache share immutable records; callers must treat
// returned slices and value pointers as read-only.
func (capture *configurationFileCapture) borrowRecords(path string) ([]hasconfigRecord, error) {
	return capture.borrowRecordsWithPolicy(path, false)
}

// borrowRegularRecords enforces O_NOFOLLOW unconditionally on path (used for
// <commondir>/config and <gitdir>/config.worktree).
func (capture *configurationFileCapture) borrowRegularRecords(path string) ([]hasconfigRecord, error) {
	return capture.borrowRecordsWithPolicy(path, true)
}

func (capture *configurationFileCapture) borrowRecordsWithPolicy(path string, noFollow bool) ([]hasconfigRecord, error) {
	path, err := configurationAbsoluteIncludePath(path)
	if err != nil {
		return nil, err
	}
	if records, ok := capture.records[path]; ok {
		if !noFollow {
			return records, nil
		}
		if _, checked := capture.noFollowChecked[path]; checked {
			return records, nil
		}
	}
	if work := capture.work; work != nil {
		work.captures++
		start := time.Now()
		defer func() { work.captureTime += time.Since(start) }()
	}
	identity, contents, resolveErr, readErr := capture.captureFile(path, noFollow)
	if resolveErr != nil {
		capture.cache.forget(path)
		return nil, errors.New("cannot resolve ordinary Git configuration")
	}
	if readErr != nil {
		capture.cache.forget(path)
		return nil, errors.New("cannot read ordinary Git configuration")
	}
	if noFollow {
		if capture.noFollowChecked == nil {
			capture.noFollowChecked = make(map[string]struct{})
		}
		capture.noFollowChecked[path] = struct{}{}
	}
	if contents.info == nil {
		capture.cache.forget(path)
		capture.records[path] = nil
		capture.recordWitness(configurationFileWitness{path: path, identity: identity, noFollow: noFollow})
		return nil, nil
	}
	file, _, err := capture.cache.borrowFile(path, identity, contents)
	if err != nil {
		return nil, err
	}
	capture.records[path] = file.records
	capture.recordWitness(configurationFileWitness{
		path:     path,
		identity: identity,
		exists:   true,
		noFollow: noFollow,
		info:     file.contents.info,
		data:     file.contents.data,
		records:  file.records,
	})
	return file.records, nil
}

// Resolve existing aliases, including an existing parent of a missing target.
// The caller remembers this mapping before any later deletion or replacement.
func configurationIncludeIdentity(path string) (string, error) {
	resolved, err := filepath.EvalSymlinks(path)
	if err == nil {
		return resolved, nil
	}
	if !os.IsNotExist(err) {
		return "", err
	}
	if info, statErr := os.Lstat(path); statErr == nil && info.Mode()&os.ModeSymlink != 0 {
		target, err := os.Readlink(path)
		if err != nil {
			return "", err
		}
		if !filepath.IsAbs(target) {
			target = filepath.Dir(path) + string(filepath.Separator) + target
		}
		return configurationIncludeIdentity(target)
	}
	parent := filepath.Dir(path)
	if parent == path {
		return path, nil
	}
	resolved, err = configurationIncludeIdentity(parent)
	return filepath.Join(resolved, filepath.Base(path)), err
}

// Rename all include sections without interpreting their values.
// Only a header at the beginning of a logical line, or immediately after
// another section header on the same line, can start a section; quoted
// values, comments and continued lines remain byte-for-byte parser inputs.
// Pick a namespace absent from the input so real user keys cannot collide.
func configurationWithoutIncludes(input string) (string, string) {
	prefix := "tasktool-frozen-include"
	for strings.Contains(strings.ToLower(input), prefix) {
		prefix += "x"
	}
	var out strings.Builder
	quoted, comment, escaped, header, headerStart := false, false, false, false, true
	for i := 0; i < len(input); i++ {
		if i == 0 && strings.HasPrefix(input, "\xef\xbb\xbf") {
			out.WriteString(input[:3])
			i = 2
			continue
		}
		c := input[i]
		if headerStart && !quoted && !comment && !escaped {
			if c == '[' {
				header = true
				headerStart = false
				if len(input)-i >= 8 && strings.EqualFold(input[i+1:i+8], "include") &&
					(i+8 == len(input) || strings.ContainsRune("]. \t\r\n\v\f", rune(input[i+8])) ||
						len(input)-i >= 10 && strings.EqualFold(input[i+8:i+10], "if") &&
							(i+10 == len(input) || strings.ContainsRune("]. \t\r\n\v\f", rune(input[i+10])))) {
					out.WriteByte('[')
					out.WriteString(prefix)
					i += 7
					continue
				}
			} else if !strings.ContainsRune(" \t\r\v\f", rune(c)) {
				headerStart = false
			}
		}
		out.WriteByte(c)
		if c == '\n' {
			headerStart = !escaped
			if !escaped {
				quoted = false
			}
			header, escaped, comment = false, false, false
			continue
		}
		if comment {
			continue
		}
		if escaped && c == '\r' && i+1 < len(input) && input[i+1] == '\n' {
			continue
		}
		if escaped {
			escaped = false
			continue
		}
		switch c {
		case '\\':
			escaped = true
		case '"':
			quoted = !quoted
		case '#', ';':
			if !quoted {
				comment = true
				header = false
			}
		case ']':
			if header && !quoted {
				header = false
				headerStart = true
			}
		}
	}
	return out.String(), prefix
}

// Command configuration has no originating file against which to resolve a
// relative include. Included files themselves retain their native file context.
func commandIncludePath(value *string) (string, error) {
	if value == nil {
		return "", errors.New("command Git include.path requires a value")
	}
	if !filepath.IsAbs(*value) && !strings.HasPrefix(*value, "~/") {
		return "", errors.New("relative command Git include.path has no originating configuration file")
	}
	return *value, nil
}
