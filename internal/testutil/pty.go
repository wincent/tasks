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
#include <sys/ioctl.h>
#include <unistd.h>
static int task_openpty(int *master, int *slave, unsigned short columns) {
 struct winsize size = {.ws_col = columns};
 if (openpty(master, slave, NULL, NULL, columns ? &size : NULL) < 0) return errno;
 return 0;
}
static int task_setptycolumns(int fd, unsigned short columns) {
 struct winsize size = {.ws_col = columns};
 if (ioctl(fd, TIOCSWINSZ, &size) < 0) return errno;
 return 0;
}
*/
import "C"

import (
	"bytes"
	"errors"
	"io"
	"os"
	"strings"
	"sync"
	"syscall"
	"testing"
)

func OpenPTY() (*os.File, *os.File, error) {
	return OpenPTYWithWidth(0)
}

// ProcessSessionID returns the POSIX session ID of pid via getsid(2).
func ProcessSessionID(pid int) (int, error) {
	sid, err := C.getsid(C.pid_t(pid))
	if sid < 0 {
		return -1, err
	}
	return int(sid), nil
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

// SetPTYColumns updates a PTY descriptor's column width via TIOCSWINSZ without
// disturbing non-blocking mode on the Go file descriptor.
func SetPTYColumns(file *os.File, columns uint16) error {
	raw, err := file.SyscallConn()
	if err != nil {
		return err
	}
	var ioctlErr error
	if err := raw.Control(func(fd uintptr) {
		if code := C.task_setptycolumns(C.int(fd), C.ushort(columns)); code != 0 {
			ioctlErr = syscall.Errno(code)
		}
	}); err != nil {
		return err
	}
	return ioctlErr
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
	return CapturePTYWithObserver(t, columns, nil)
}

// CapturePTYWithObserver opens a PTY like CapturePTY and invokes onOutput with
// the accumulated normalized output after each read from the master descriptor.
// onOutput runs on the internal reader goroutine, so it must not call testing.TB
// failure methods directly.
func CapturePTYWithObserver(t testing.TB, columns uint16, onOutput func(string)) (*os.File, func() string) {
	t.Helper()
	master, slave, err := OpenPTYWithWidth(columns)
	if err != nil {
		t.Fatal(err)
	}
	return capturePTY(t, master, slave, onOutput)
}

func capturePTY(t testing.TB, master, slave *os.File, onOutput func(string)) (*os.File, func() string) {
	t.Helper()
	const sentinel = "<<TASKS_TEST_PTY_EOF>>"
	done := make(chan struct{})
	var (
		captured string
		readErr  error
	)
	go func() {
		defer close(done)
		var buf bytes.Buffer
		tmp := make([]byte, 4096)
		for {
			n, err := master.Read(tmp)
			if n > 0 {
				buf.Write(tmp[:n])
				if idx := bytes.Index(buf.Bytes(), []byte(sentinel)); idx >= 0 {
					captured = strings.ReplaceAll(string(buf.Bytes()[:idx]), "\r\n", "\n")
					return
				}
				if onOutput != nil {
					onOutput(strings.ReplaceAll(buf.String(), "\r\n", "\n"))
				}
			}
			if err != nil {
				readErr = err
				captured = strings.ReplaceAll(buf.String(), "\r\n", "\n")
				return
			}
		}
	}()
	t.Cleanup(func() {
		ClosePTY(master, slave)
		<-done
	})
	var once sync.Once
	var out string
	return slave, func() string {
		t.Helper()
		once.Do(func() {
			// Drain up to a sentinel before closing the last slave descriptor;
			// Darwin PTYs can drop unread trailing bytes when the slave closes.
			_, writeErr := io.WriteString(slave, sentinel)
			if writeErr != nil {
				ClosePTY(master, slave)
				<-done
				if readErr != nil && !errors.Is(readErr, os.ErrClosed) {
					t.Fatalf("capture PTY: write EOF sentinel: %v (read error: %v)", writeErr, readErr)
				}
				t.Fatalf("capture PTY: write EOF sentinel: %v", writeErr)
			}
			<-done
			ClosePTY(master, slave)
			if readErr != nil {
				t.Fatalf("capture PTY: read before EOF sentinel: %v", readErr)
			}
			out = captured
		})
		return out
	}
}
