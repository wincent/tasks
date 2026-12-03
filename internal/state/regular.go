package state

import (
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"syscall"
)

// ErrNotRegularFile indicates that a path is a symlink, FIFO, directory, or
// other non-regular file.
var ErrNotRegularFile = errors.New("not a regular file")

// ErrFileTooLarge indicates that a regular file exceeds the caller's byte limit.
var ErrFileTooLarge = errors.New("file exceeds maximum size")

// IsNonRegularOpenError reports whether err is a syscall open error indicating
// a non-regular file (symlink with O_NOFOLLOW or symlink loop, FIFO/device
// with O_NONBLOCK, socket, or directory).
func IsNonRegularOpenError(err error) bool {
	return errors.Is(err, syscall.ELOOP) ||
		errors.Is(err, syscall.ENXIO) ||
		errors.Is(err, syscall.EOPNOTSUPP) ||
		errors.Is(err, syscall.EISDIR)
}

// OpenRegularInfo opens path for reading without following a final symlink or
// blocking on FIFOs/devices, verifies via fstat that the opened descriptor
// refers to a regular file, and returns the observed FileInfo.
func OpenRegularInfo(path string) (*os.File, os.FileInfo, error) {
	file, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if err != nil {
		if IsNonRegularOpenError(err) {
			return nil, nil, fmt.Errorf("%w: %s", ErrNotRegularFile, path)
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
		return nil, nil, fmt.Errorf("%w: %s", ErrNotRegularFile, path)
	}
	return file, info, nil
}

// OpenRegular opens path for reading without following a final symlink or
// blocking on FIFOs/devices, and verifies via fstat that the opened descriptor
// refers to a regular file.
func OpenRegular(path string) (*os.File, error) {
	file, _, err := OpenRegularInfo(path)
	return file, err
}

// OpenRegularTruncate opens or creates path for writing with perm without
// following a final symlink or blocking on FIFOs/devices, verifies via fstat
// that the opened descriptor refers to a regular file, and truncates it to
// zero length only after regular-file verification succeeds.
func OpenRegularTruncate(path string, perm os.FileMode) (*os.File, error) {
	file, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, perm)
	if err != nil {
		if IsNonRegularOpenError(err) {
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
	if err := file.Truncate(0); err != nil {
		file.Close()
		return nil, err
	}
	return file, nil
}

// ReadPreallocated reads all bytes from r, preallocating a buffer sized for
// sizeHint+1 bytes when sizeHint is a valid non-negative int below math.MaxInt.
func ReadPreallocated(r io.Reader, sizeHint int64) ([]byte, error) {
	capacity := 512
	if sizeHint >= 0 && sizeHint < math.MaxInt {
		capacity = int(sizeHint) + 1
	}
	data := make([]byte, 0, capacity)
	for {
		n, err := r.Read(data[len(data):cap(data)])
		data = data[:len(data)+n]
		if err != nil {
			if errors.Is(err, io.EOF) {
				return data, nil
			}
			return nil, err
		}
		if len(data) >= cap(data) {
			d := append(data[:cap(data)], 0)
			data = d[:len(data)]
		}
	}
}

// ReadBoundedPreallocated reads at most maxBytes from r, preallocating a buffer
// sized for min(sizeHint, maxBytes)+1 bytes when sizeHint is valid. If r yields
// more than maxBytes bytes or maxBytes is negative, it returns ErrFileTooLarge.
func ReadBoundedPreallocated(r io.Reader, sizeHint, maxBytes int64) ([]byte, error) {
	if maxBytes < 0 {
		return nil, ErrFileTooLarge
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
			return nil, ErrFileTooLarge
		}
		if len(data) >= cap(data) {
			d := append(data[:cap(data)], 0)
			data = d[:len(data)]
		}
	}
	if int64(len(data)) > maxBytes {
		return nil, ErrFileTooLarge
	}
	return data, nil
}

// ReadRegularInfo reads the contents of a regular non-symlink file without
// blocking on FIFOs/devices and returns the FileInfo observed on the opened
// descriptor before reading.
func ReadRegularInfo(path string) ([]byte, os.FileInfo, error) {
	file, info, err := OpenRegularInfo(path)
	if err != nil {
		return nil, nil, err
	}
	defer file.Close()
	data, err := ReadPreallocated(file, info.Size())
	if err != nil {
		return nil, nil, err
	}
	return data, info, nil
}

// ReadRegular reads the contents of a regular non-symlink file without
// blocking on FIFOs/devices.
func ReadRegular(path string) ([]byte, error) {
	data, _, err := ReadRegularInfo(path)
	return data, err
}

// ReadRegularLimitInfo reads the contents of a regular non-symlink file without
// blocking on FIFOs/devices, failing with ErrFileTooLarge if the file exceeds
// maxBytes, and returns the FileInfo observed on the opened descriptor before
// reading.
func ReadRegularLimitInfo(path string, maxBytes int64) ([]byte, os.FileInfo, error) {
	file, info, err := OpenRegularInfo(path)
	if err != nil {
		return nil, nil, err
	}
	defer file.Close()
	if maxBytes < 0 || info.Size() > maxBytes {
		return nil, nil, fmt.Errorf("%w: %s", ErrFileTooLarge, path)
	}
	data, err := ReadBoundedPreallocated(file, info.Size(), maxBytes)
	if err != nil {
		if errors.Is(err, ErrFileTooLarge) {
			return nil, nil, fmt.Errorf("%w: %s", ErrFileTooLarge, path)
		}
		return nil, nil, err
	}
	return data, info, nil
}

// ReadRegularLimit reads the contents of a regular non-symlink file without
// blocking on FIFOs/devices, failing with ErrFileTooLarge if the file exceeds
// maxBytes.
func ReadRegularLimit(path string, maxBytes int64) ([]byte, error) {
	data, _, err := ReadRegularLimitInfo(path, maxBytes)
	return data, err
}
