//go:build darwin

package state

import (
	"os"
	"syscall"
)

func statCtime(info os.FileInfo) (syscall.Timespec, bool) {
	if info == nil {
		return syscall.Timespec{}, false
	}
	st, ok := info.Sys().(*syscall.Stat_t)
	if !ok {
		return syscall.Timespec{}, false
	}
	return st.Ctimespec, true
}
