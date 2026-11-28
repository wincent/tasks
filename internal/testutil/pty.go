// Package testutil contains native fixture adapters, not production backends.
package testutil

/*
#cgo linux LDFLAGS: -lutil
#if defined(__APPLE__)
#include <util.h>
#else
#include <pty.h>
#endif
#include <errno.h>
static int task_openpty(int *master, int *slave, unsigned short columns) {
 struct winsize size = {.ws_col = columns};
 if (openpty(master, slave, NULL, NULL, columns ? &size : NULL) < 0) return errno;
 return 0;
}
*/
import "C"

import (
	"bytes"
	"io"
	"os"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"
)

func OpenPTY() (*os.File, *os.File, error) {
	return OpenPTYWithWidth(0)
}

func OpenPTYWithWidth(columns uint16) (*os.File, *os.File, error) {
	syscall.ForkLock.RLock()
	var master, slave C.int
	if code := C.task_openpty(&master, &slave, C.ushort(columns)); code != 0 {
		syscall.ForkLock.RUnlock()
		return nil, nil, syscall.Errno(code)
	}
	syscall.CloseOnExec(int(master))
	syscall.CloseOnExec(int(slave))
	syscall.ForkLock.RUnlock()
	if err := syscall.SetNonblock(int(master), true); err != nil {
		syscall.Close(int(master))
		syscall.Close(int(slave))
		return nil, nil, err
	}
	return os.NewFile(uintptr(master), "pty master"), os.NewFile(uintptr(slave), "pty slave"), nil
}

// ClosePTY closes the master before the slave. On Darwin, closing the slave
// first can stall while waiting for undrained output.
func ClosePTY(master, slave *os.File) {
	master.Close()
	slave.Close()
}

// CapturePTY opens a PTY (with optional column width when columns > 0) and
// drains output from the master descriptor concurrently. Calling the returned
// function flushes up to an internal sentinel before closing the descriptors so
// Darwin PTYs do not drop unread trailing bytes.
func CapturePTY(t testing.TB, columns uint16) (*os.File, func() string) {
	t.Helper()
	master, slave, err := OpenPTYWithWidth(columns)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ClosePTY(master, slave) })
	const sentinel = "<<TASKS_TEST_PTY_EOF>>"
	if err := master.SetReadDeadline(time.Now().Add(10 * time.Second)); err != nil {
		t.Fatal(err)
	}
	done := make(chan string, 1)
	go func() {
		var buf bytes.Buffer
		tmp := make([]byte, 4096)
		for {
			n, err := master.Read(tmp)
			if n > 0 {
				buf.Write(tmp[:n])
				if idx := bytes.Index(buf.Bytes(), []byte(sentinel)); idx >= 0 {
					done <- strings.ReplaceAll(string(buf.Bytes()[:idx]), "\r\n", "\n")
					return
				}
			}
			if err != nil {
				done <- strings.ReplaceAll(buf.String(), "\r\n", "\n")
				return
			}
		}
	}()
	var once sync.Once
	var out string
	return slave, func() string {
		once.Do(func() {
			// Drain up to a sentinel before closing the last slave descriptor;
			// Darwin PTYs can drop unread trailing bytes when the slave closes.
			_, _ = io.WriteString(slave, sentinel)
			out = <-done
			ClosePTY(master, slave)
		})
		return out
	}
}
