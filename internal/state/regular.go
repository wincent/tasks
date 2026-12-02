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

func isNonRegularOpenError(err error) bool {
	return errors.Is(err, syscall.ELOOP) ||
		errors.Is(err, syscall.ENXIO) ||
		errors.Is(err, syscall.EOPNOTSUPP) ||
		errors.Is(err, syscall.EISDIR)
}

func openRegularInfo(path string) (*os.File, os.FileInfo, error) {
	file, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if err != nil {
		if isNonRegularOpenError(err) {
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
	file, _, err := openRegularInfo(path)
	return file, err
}

func readPreallocated(r io.Reader, sizeHint int64) ([]byte, error) {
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

// ReadRegularInfo reads the contents of a regular non-symlink file without
// blocking on FIFOs/devices and returns the FileInfo observed on the opened
// descriptor before reading.
func ReadRegularInfo(path string) ([]byte, os.FileInfo, error) {
	file, info, err := openRegularInfo(path)
	if err != nil {
		return nil, nil, err
	}
	defer file.Close()
	data, err := readPreallocated(file, info.Size())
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

func readLimited(r io.Reader, maxBytes int64, path string) ([]byte, error) {
	if maxBytes < 0 {
		return nil, fmt.Errorf("%w: %s", ErrFileTooLarge, path)
	}
	reader := r
	if maxBytes < math.MaxInt64 {
		reader = io.LimitReader(r, maxBytes+1)
	}
	data, err := io.ReadAll(reader)
	if err != nil {
		return nil, err
	}
	if int64(len(data)) > maxBytes {
		return nil, fmt.Errorf("%w: %s", ErrFileTooLarge, path)
	}
	return data, nil
}

// ReadRegularLimit reads the contents of a regular non-symlink file without
// blocking on FIFOs/devices, failing with ErrFileTooLarge if the file exceeds
// maxBytes.
func ReadRegularLimit(path string, maxBytes int64) ([]byte, error) {
	file, info, err := openRegularInfo(path)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	if maxBytes < 0 || info.Size() > maxBytes {
		return nil, fmt.Errorf("%w: %s", ErrFileTooLarge, path)
	}
	return readLimited(file, maxBytes, path)
}
