package state

import (
	"errors"
	"fmt"
	"io"
	"os"
	"syscall"
)

// ErrNotRegularFile indicates that a path is a symlink, FIFO, directory, or
// other non-regular file.
var ErrNotRegularFile = errors.New("not a regular file")

func isNonRegularOpenError(err error) bool {
	return errors.Is(err, syscall.ELOOP) ||
		errors.Is(err, syscall.ENXIO) ||
		errors.Is(err, syscall.EOPNOTSUPP) ||
		errors.Is(err, syscall.EISDIR)
}

// OpenRegular opens path for reading without following a final symlink or
// blocking on FIFOs/devices, and verifies via fstat that the opened descriptor
// refers to a regular file.
func OpenRegular(path string) (*os.File, error) {
	file, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if err != nil {
		if isNonRegularOpenError(err) {
			return nil, fmt.Errorf("%w: %s", ErrNotRegularFile, path)
		}
		return nil, err
	}
	info, err := file.Stat()
	if err != nil {
		file.Close()
		return nil, err
	}
	if !info.Mode().IsRegular() {
		file.Close()
		return nil, fmt.Errorf("%w: %s", ErrNotRegularFile, path)
	}
	return file, nil
}

// ReadRegular reads the contents of a regular non-symlink file without
// blocking on FIFOs/devices.
func ReadRegular(path string) ([]byte, error) {
	file, err := OpenRegular(path)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	return io.ReadAll(file)
}
