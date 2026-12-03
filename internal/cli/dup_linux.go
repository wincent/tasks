//go:build linux

package cli

import (
	"errors"
	"os"
	"syscall"
)

func dupStderr(file *os.File) error {
	oldfd, newfd := int(file.Fd()), int(os.Stderr.Fd())
	if oldfd == newfd {
		return nil
	}
	for {
		err := syscall.Dup3(oldfd, newfd, 0)
		if !errors.Is(err, syscall.EINTR) {
			return err
		}
	}
}
