package git

/*
#include <git2.h>
*/
import "C"

import (
	"errors"
	"fmt"
	"io"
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

// openRegularFile opens path without following symlinks or blocking on
// FIFOs/devices and verifies via fstat that it refers to a regular file.
func openRegularFile(path string) (*os.File, os.FileInfo, error) {
	file, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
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

func readRegularFile(path string) ([]byte, error) {
	file, _, err := openRegularFile(path)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	return io.ReadAll(file)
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
	if info.Size() > maxBytes {
		return nil, nil, errFileTooLarge
	}
	data, err := io.ReadAll(io.LimitReader(file, maxBytes+1))
	if err != nil {
		return nil, nil, err
	}
	if int64(len(data)) > maxBytes {
		return nil, nil, errFileTooLarge
	}
	return data, info, nil
}

// repositoryPathOwnedByCurrentUser reports whether path is owned by the current
// effective user (or SUDO_UID when running as root). Overridden only in
// package-internal tests to simulate foreign-owned repositories without root.
var repositoryPathOwnedByCurrentUser = pathOwnedByCurrentUser

func pathOwnedByCurrentUser(path string) (bool, error) {
	info, err := os.Stat(path)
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

func validateRepositoryOwnership(configuration *environmentConfiguration, gitdir, workdir string) error {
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
			values, err = configuration.protectedValues("safe.directory")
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
			dotGitOwned, err = repositoryPathOwnedByCurrentUser(dotGit)
			if err != nil {
				return errors.New("cannot validate repository ownership")
			}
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

func validateCommonDirOwnership(configuration *environmentConfiguration, commonDir string) (string, error) {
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
	values, err := configuration.protectedValues("safe.directory")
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
			return errors.New("cannot read repository common directory")
		}
		if filepath.IsAbs(name) {
			dir = filepath.Clean(name)
		} else {
			dir = filepath.Clean(filepath.Join(dir, name))
		}
		resolved, err := validateCommonDirOwnership(configuration, dir)
		if err != nil {
			return err
		}
		dir = resolved
	} else if !errors.Is(err, os.ErrNotExist) {
		return errors.New("cannot read repository common directory")
	}
	configPath := filepath.Join(dir, "config")
	data, info, err := readBoundedRegularFile(configPath, maxRepositoryConfigBytes)
	if errors.Is(err, os.ErrNotExist) {
		configuration.parsedFiles.forget(configPath)
		return nil
	}
	if err != nil {
		configuration.parsedFiles.forget(configPath)
		return errors.New("cannot read repository format configuration")
	}
	parsed, _, err := configuration.parsedFiles.borrowFile(configPath, configPath, configurationFileContents{info: info, data: data})
	if err != nil {
		return errors.New("cannot parse repository format configuration")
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
			return fmt.Errorf("unsupported repository %s (%s); tasktool requires SHA-1 with files-based refs and leaves this repository unchanged; use a compatible checkout or your normal Git workflow", setting.description, setting.key)
		}
		format := *value
		if !strings.EqualFold(format, setting.supported) {
			return fmt.Errorf("unsupported repository %s (%s=%q); tasktool requires SHA-1 with files-based refs and leaves this repository unchanged; use a compatible checkout or your normal Git workflow", setting.description, setting.key, format)
		}
	}
	return nil
}
