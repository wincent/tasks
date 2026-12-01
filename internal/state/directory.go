package state

import (
	"fmt"
	"os"
	"syscall"
)

func openDirectoryInfo(path string, noFollow bool) (*os.File, os.FileInfo, error) {
	for len(path) > 1 && os.IsPathSeparator(path[len(path)-1]) {
		path = path[:len(path)-1]
	}
	flags := os.O_RDONLY | syscall.O_DIRECTORY | syscall.O_NONBLOCK
	if noFollow {
		flags |= syscall.O_NOFOLLOW
	}
	directory, err := os.OpenFile(path, flags, 0)
	if err != nil {
		return nil, nil, err
	}
	info, err := directory.Stat()
	if err != nil {
		directory.Close()
		return nil, nil, err
	}
	if !info.IsDir() {
		directory.Close()
		return nil, nil, fmt.Errorf("not a directory: %s", path)
	}
	return directory, info, nil
}

// OpenDirectory opens path as a directory without following a final symlink or
// blocking on FIFOs/devices, and verifies via fstat that the opened descriptor
// refers to a directory.
func OpenDirectory(path string) (*os.File, error) {
	directory, _, err := openDirectoryInfo(path, true)
	return directory, err
}

// OpenDirectoryInfo opens path as a directory without following a final symlink
// or blocking on FIFOs/devices and returns the FileInfo observed on the opened
// descriptor.
func OpenDirectoryInfo(path string) (*os.File, os.FileInfo, error) {
	return openDirectoryInfo(path, true)
}

// OpenDirectoryFollowing opens path as a directory without blocking on
// FIFOs/devices while allowing the final component to be a symlink to a
// directory. Use for top-level roots that may traverse symlinks.
func OpenDirectoryFollowing(path string) (*os.File, error) {
	directory, _, err := openDirectoryInfo(path, false)
	return directory, err
}

// OpenDirectoryFollowingInfo opens path as a directory without blocking on
// FIFOs/devices while allowing the final component to be a symlink to a
// directory, and returns the FileInfo observed on the opened descriptor.
func OpenDirectoryFollowingInfo(path string) (*os.File, os.FileInfo, error) {
	return openDirectoryInfo(path, false)
}
