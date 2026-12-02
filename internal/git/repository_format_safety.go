package git

/*
#include <git2.h>
*/
import "C"

import (
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
)

const (
	errOwnerCode             = int(C.GIT_EOWNER)
	maxAdmissionHeadBytes    = 64 << 10
	maxCommondirBytes        = 64 << 10
	maxRepositoryConfigBytes = configurationParseCacheBytes
)

var (
	errNotRegularFile = errors.New("not a regular file")
	errFileTooLarge   = errors.New("file exceeds maximum size")
)

func isNonRegularOpenError(err error) bool {
	return errors.Is(err, syscall.ELOOP) ||
		errors.Is(err, syscall.ENXIO) ||
		errors.Is(err, syscall.EOPNOTSUPP) ||
		errors.Is(err, syscall.EISDIR)
}

// openConfigurationFile opens path without blocking on FIFOs/devices and
// verifies via fstat that it refers to a regular file. When noFollow is true,
// O_NOFOLLOW is enforced on the final path component.
func openConfigurationFile(path string, noFollow bool) (*os.File, os.FileInfo, error) {
	flags := os.O_RDONLY | syscall.O_NONBLOCK
	if noFollow {
		flags |= syscall.O_NOFOLLOW
	}
	file, err := os.OpenFile(path, flags, 0)
	if err != nil {
		if isNonRegularOpenError(err) {
			return nil, nil, errNotRegularFile
		}
		return nil, nil, err
	}
	info, err := file.Stat()
	if err != nil {
		file.Close()
		return nil, nil, err
	}
	if !info.Mode().IsRegular() {
		file.Close()
		return nil, nil, errNotRegularFile
	}
	return file, info, nil
}

// openRegularFile opens path without following symlinks or blocking on
// FIFOs/devices and verifies via fstat that it refers to a regular file.
func openRegularFile(path string) (*os.File, os.FileInfo, error) {
	return openConfigurationFile(path, true)
}

func readRegularFile(path string) ([]byte, error) {
	file, info, err := openRegularFile(path)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	return readPreallocated(file, info.Size())
}

func readBoundedPreallocated(r io.Reader, sizeHint, maxBytes int64) ([]byte, error) {
	if maxBytes < 0 {
		return nil, errFileTooLarge
	}
	capacity := 512
	if sizeHint >= 0 {
		hint := sizeHint
		if hint > maxBytes {
			hint = maxBytes
		}
		if hint < math.MaxInt {
			capacity = int(hint) + 1
		}
	} else if maxBytes < 512 {
		capacity = int(maxBytes) + 1
	}
	reader := r
	if maxBytes < math.MaxInt64 {
		reader = io.LimitReader(r, maxBytes+1)
	}
	data := make([]byte, 0, capacity)
	for {
		n, err := reader.Read(data[len(data):cap(data)])
		data = data[:len(data)+n]
		if err != nil {
			if errors.Is(err, io.EOF) {
				break
			}
			return nil, err
		}
		if int64(len(data)) > maxBytes {
			return nil, errFileTooLarge
		}
		if len(data) >= cap(data) {
			d := append(data[:cap(data)], 0)
			data = d[:len(data)]
		}
	}
	if int64(len(data)) > maxBytes {
		return nil, errFileTooLarge
	}
	return data, nil
}

// readBoundedRegularFile opens path without following symlinks or blocking on
// FIFOs/devices, verifies it is a regular file, and reads at most maxBytes,
// returning the bytes along with the opened descriptor's FileInfo.
func readBoundedRegularFile(path string, maxBytes int64) ([]byte, os.FileInfo, error) {
	file, info, err := openRegularFile(path)
	if err != nil {
		return nil, nil, err
	}
	defer file.Close()
	if maxBytes < 0 || info.Size() > maxBytes {
		return nil, nil, errFileTooLarge
	}
	data, err := readBoundedPreallocated(file, info.Size(), maxBytes)
	if err != nil {
		return nil, nil, err
	}
	return data, info, nil
}

// repositoryPathOwnedByCurrentUser reports whether path itself (without
// following a trailing symlink) is owned by the current effective user (or
// SUDO_UID when running as root). Overridden only in package-internal tests to
// simulate foreign-owned repositories without root.
var repositoryPathOwnedByCurrentUser = pathOwnedByCurrentUser

func pathOwnedByCurrentUser(path string) (bool, error) {
	info, err := os.Lstat(path)
	if err != nil {
		return false, err
	}
	stat, ok := info.Sys().(*syscall.Stat_t)
	if !ok {
		return false, errors.New("cannot determine repository directory owner")
	}
	euid := os.Geteuid()
	if int(stat.Uid) == euid {
		return true, nil
	}
	if euid == 0 {
		if raw := os.Getenv("SUDO_UID"); raw != "" {
			if sudoUID, err := strconv.ParseUint(raw, 10, 32); err == nil && stat.Uid == uint32(sudoUID) {
				return true, nil
			}
		}
	}
	return false, nil
}

func ownershipRejectedError() error {
	return &Error{
		Operation: "validate repository ownership",
		Code:      errOwnerCode,
		Message:   "repository path is not owned by current user",
	}
}

func normalizeSafeDirectoryPath(path string) string {
	return filepath.ToSlash(filepath.Clean(path))
}

func safeDirectoryPathForms(path string) []string {
	if path == "" {
		return nil
	}
	cleaned := normalizeSafeDirectoryPath(path)
	forms := []string{cleaned}
	if resolved, err := filepath.EvalSymlinks(path); err == nil {
		if norm := normalizeSafeDirectoryPath(resolved); norm != cleaned {
			forms = append(forms, norm)
		}
	}
	return forms
}

func safeDirectoryAllows(values []*string, candidates ...string) bool {
	var normalized []string
	for _, candidate := range candidates {
		if candidate == "" {
			continue
		}
		if resolved, err := filepath.EvalSymlinks(candidate); err == nil {
			normalized = append(normalized, normalizeSafeDirectoryPath(resolved))
		} else {
			normalized = append(normalized, normalizeSafeDirectoryPath(candidate))
		}
	}
	if len(normalized) == 0 {
		return false
	}
	allowed := false
	for _, value := range values {
		if value == nil {
			continue
		}
		entry := *value
		if entry == "" {
			allowed = false
			continue
		}
		if entry == "*" {
			allowed = true
			continue
		}
		if strings.HasPrefix(entry, "%(prefix)/") {
			entry = strings.TrimPrefix(entry, "%(prefix)")
		}
		if strings.HasSuffix(entry, "/*") {
			prefix := strings.TrimSuffix(entry, "/*")
			if prefix == "" {
				prefix = "/"
			}
			for _, form := range safeDirectoryPathForms(prefix) {
				for _, candidate := range normalized {
					if candidate == form || (form == "/" && strings.HasPrefix(candidate, "/")) || strings.HasPrefix(candidate, form+"/") {
						allowed = true
					}
				}
			}
			continue
		}
		for _, form := range safeDirectoryPathForms(entry) {
			for _, candidate := range normalized {
				if candidate == form {
					allowed = true
				}
			}
		}
	}
	return allowed
}

func gitDirectorySafeCandidates(resolved string) []string {
	candidates := []string{resolved}
	if filepath.Base(resolved) == ".git" {
		if parent := filepath.Dir(resolved); parent != resolved {
			candidates = append(candidates, parent)
		}
	}
	return candidates
}

func validateRepositoryOwnership(configuration *environmentConfiguration, gitdir, workdir string, preOpen *preOpenConfiguration) error {
	resolvedGitDir, err := filepath.EvalSymlinks(gitdir)
	if err != nil {
		return errors.New("cannot validate repository ownership")
	}
	resolvedGitDir = filepath.Clean(resolvedGitDir)

	gitDirOwned, err := repositoryPathOwnedByCurrentUser(resolvedGitDir)
	if err != nil {
		return errors.New("cannot validate repository ownership")
	}

	var (
		values       []*string
		loadedValues bool
	)
	loadSafeDirectory := func() ([]*string, error) {
		if !loadedValues {
			var err error
			values, err = configuration.protectedValuesFrom(preOpen, "safe.directory")
			if err != nil {
				return nil, err
			}
			loadedValues = true
		}
		return values, nil
	}

	if workdir != "" {
		resolvedWorkDir, err := filepath.EvalSymlinks(workdir)
		if err != nil {
			return errors.New("cannot validate repository ownership")
		}
		resolvedWorkDir = filepath.Clean(resolvedWorkDir)
		dotGit := filepath.Join(resolvedWorkDir, ".git")

		workdirOwned, err := repositoryPathOwnedByCurrentUser(resolvedWorkDir)
		if err != nil {
			return errors.New("cannot validate repository ownership")
		}
		dotGitOwned := gitDirOwned
		if resolvedGitDir != dotGit {
			dotGitLinkOwned, err := repositoryPathOwnedByCurrentUser(dotGit)
			if err != nil {
				return errors.New("cannot validate repository ownership")
			}
			resolvedDotGit, err := filepath.EvalSymlinks(dotGit)
			if err != nil {
				return errors.New("cannot validate repository ownership")
			}
			resolvedDotGit = filepath.Clean(resolvedDotGit)
			dotGitTargetOwned := dotGitLinkOwned
			if resolvedDotGit != dotGit {
				if resolvedDotGit == resolvedGitDir {
					dotGitTargetOwned = gitDirOwned
				} else {
					dotGitTargetOwned, err = repositoryPathOwnedByCurrentUser(resolvedDotGit)
					if err != nil {
						return errors.New("cannot validate repository ownership")
					}
				}
			}
			dotGitOwned = dotGitLinkOwned && dotGitTargetOwned
		}
		if !workdirOwned || !dotGitOwned {
			safeValues, err := loadSafeDirectory()
			if err != nil {
				return err
			}
			if !safeDirectoryAllows(safeValues, resolvedWorkDir) {
				return ownershipRejectedError()
			}
		}
	}

	if gitDirOwned {
		return nil
	}
	safeValues, err := loadSafeDirectory()
	if err != nil {
		return err
	}
	if safeDirectoryAllows(safeValues, gitDirectorySafeCandidates(resolvedGitDir)...) {
		return nil
	}
	return ownershipRejectedError()
}

func validateCommonDirOwnership(configuration *environmentConfiguration, commonDir string, preOpen *preOpenConfiguration) (string, error) {
	resolved, err := filepath.EvalSymlinks(commonDir)
	if err != nil {
		return "", errors.New("cannot validate repository common directory ownership")
	}
	resolved = filepath.Clean(resolved)
	info, err := os.Stat(resolved)
	if err != nil || !info.IsDir() {
		return "", errors.New("cannot validate repository common directory ownership")
	}
	owned, err := repositoryPathOwnedByCurrentUser(resolved)
	if err != nil {
		return "", errors.New("cannot validate repository common directory ownership")
	}
	if owned {
		return resolved, nil
	}
	candidates := gitDirectorySafeCandidates(resolved)
	values, err := configuration.protectedValuesFrom(preOpen, "safe.directory")
	if err != nil {
		return "", err
	}
	if safeDirectoryAllows(values, candidates...) {
		return resolved, nil
	}
	return "", ownershipRejectedError()
}

// Inspect native config before opening the repository: the stable libgit2 ABI
// cannot represent SHA-256 OIDs and must never attempt format conversion.
func validateRepositoryFormat(gitdir string, configuration *environmentConfiguration) error {
	_, err := inspectRepositoryFormat(gitdir, configuration, nil)
	return err
}

func inspectRepositoryFormat(gitdir string, configuration *environmentConfiguration, preOpen *preOpenConfiguration) ([]hasconfigRecord, error) {
	dir := filepath.Clean(gitdir)
	if abs, err := filepath.Abs(dir); err == nil {
		dir = abs
	}
	if resolved, err := filepath.EvalSymlinks(dir); err == nil {
		dir = filepath.Clean(resolved)
	}
	common, _, err := readBoundedRegularFile(filepath.Join(dir, "commondir"), maxCommondirBytes)
	if err == nil {
		name := strings.TrimSpace(string(common))
		if name == "" || strings.ContainsRune(name, 0) {
			return nil, errors.New("cannot read repository common directory")
		}
		if filepath.IsAbs(name) {
			dir = filepath.Clean(name)
		} else {
			dir = filepath.Clean(filepath.Join(dir, name))
		}
		resolved, err := validateCommonDirOwnership(configuration, dir, preOpen)
		if err != nil {
			return nil, err
		}
		dir = resolved
	} else if !errors.Is(err, os.ErrNotExist) {
		return nil, errors.New("cannot read repository common directory")
	}
	configPath := filepath.Join(dir, "config")
	data, info, err := readBoundedRegularFile(configPath, maxRepositoryConfigBytes)
	if errors.Is(err, os.ErrNotExist) {
		configuration.parsedFiles.forget(configPath)
		return nil, nil
	}
	if err != nil {
		configuration.parsedFiles.forget(configPath)
		return nil, errors.New("cannot read repository format configuration")
	}
	parsed, _, err := configuration.parsedFiles.borrowFile(configPath, configPath, configurationFileContents{info: info, data: data})
	if err != nil {
		return nil, errors.New("cannot parse repository format configuration")
	}
	values := make(map[string]*string, 2)
	for _, record := range parsed.records {
		if record.name == "extensions.objectformat" || record.name == "extensions.refstorage" {
			values[record.name] = record.value
		}
	}
	for _, setting := range []struct{ key, supported, description string }{
		{"extensions.objectformat", "sha1", "SHA-256 object format"},
		{"extensions.refstorage", "files", "reftable reference storage"},
	} {
		value, ok := values[setting.key]
		if !ok {
			continue
		}
		if value == nil {
			return nil, fmt.Errorf("unsupported repository %s (%s); tasktool requires SHA-1 with files-based refs and leaves this repository unchanged; use a compatible checkout or your normal Git workflow", setting.description, setting.key)
		}
		format := *value
		if !strings.EqualFold(format, setting.supported) {
			return nil, fmt.Errorf("unsupported repository %s (%s=%q); tasktool requires SHA-1 with files-based refs and leaves this repository unchanged; use a compatible checkout or your normal Git workflow", setting.description, setting.key, format)
		}
	}
	return parsed.records, nil
}

// Preflight local includes referenced by <commondir>/config and
// <gitdir>/config.worktree before calling C.git_repository_open_ext so
// libgit2's git_config_add_file_ondisk cannot block on a FIFO or read
// unbounded special devices during repository open.
func validateRepositoryFormatAndConfig(gitdir string, context configurationContext, configuration *environmentConfiguration, preOpen *preOpenConfiguration) error {
	localRecords, err := inspectRepositoryFormat(gitdir, configuration, preOpen)
	if err != nil {
		return err
	}
	preflightMatches := func(condition, origin string) (bool, error) {
		matched, err := context.matchesOwnership(condition, origin)
		if err != nil || matched {
			return matched, err
		}
		rawGitDir := filepath.Clean(gitdir)
		if rawGitDir != context.gitdir && (strings.HasPrefix(condition, "gitdir:") || strings.HasPrefix(condition, "gitdir/i:")) {
			rawContext := configurationContext{gitdir: rawGitDir, branch: context.branch}
			return rawContext.matchesOwnership(condition, origin)
		}
		return false, nil
	}
	var (
		files       *configurationFileCapture
		baseSources []hasconfigSource
	)
	if preOpen != nil {
		files = preOpen.files
		baseSources = preOpen.sources
	} else {
		files = newConfigurationFileCapture(&configuration.parsedFiles)
		files.work = configuration.work
		baseSources, err = configuration.sources(files)
		if err != nil {
			return err
		}
	}
	// Drop command-scope records: libgit2 does not read them during open and
	// extensions.worktreeConfig is determined without command-scope overrides.
	// Copy into a fresh slice so preOpen.sources is never mutated.
	sources := make([]hasconfigSource, len(baseSources))
	copy(sources, baseSources[:len(baseSources)-1])
	sources[len(sources)-1] = hasconfigSource{
		records: localRecords,
		load:    files.borrowRecords,
		level:   int(C.GIT_CONFIG_LEVEL_LOCAL),
	}
	eval := &hasconfigEvaluation{matches: preflightMatches, work: configuration.work}
	worktreeEnabled := false
	nativeWorktreeEnabled := false
	var conversionErr error
	err = eval.evaluateEach(sources, func(record hasconfigRecord) error {
		if record.name != "extensions.worktreeconfig" || conversionErr != nil {
			return nil
		}
		parsed, err := parseConfigurationBool(record.value)
		if err != nil {
			conversionErr = errors.New("invalid extensions.worktreeConfig")
			return nil
		}
		worktreeEnabled = parsed
		if !eval.inHasconfig {
			nativeWorktreeEnabled = parsed
		}
		return nil
	})
	if err != nil {
		return err
	}
	if conversionErr != nil {
		return conversionErr
	}
	worktreePath := filepath.Join(context.gitdir, "config.worktree")
	if worktreeEnabled || nativeWorktreeEnabled {
		worktreeRecords, err := files.borrowRegularRecords(worktreePath)
		if err != nil {
			return err
		}
		return (&hasconfigEvaluation{matches: preflightMatches, work: configuration.work}).evaluateEach([]hasconfigSource{{
			records: worktreeRecords,
			load:    files.borrowRecords,
			level:   int(C.GIT_CONFIG_LEVEL_WORKTREE),
		}}, nil)
	}
	file, info, err := openConfigurationFile(worktreePath, true)
	if os.IsNotExist(err) {
		return nil
	}
	if err != nil {
		return errors.New("cannot read ordinary Git configuration")
	}
	oversized := info.Size() > maxRepositoryConfigBytes
	if err := file.Close(); err != nil || oversized {
		return errors.New("cannot read ordinary Git configuration")
	}
	return nil
}
