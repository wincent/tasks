package testutil

import (
	"fmt"
	"io"
	"os"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"
)

type captureStubTB struct {
	testing.TB
	fatalMsg string
	cleanups []func()
}

func (s *captureStubTB) Helper() {}

func (s *captureStubTB) Cleanup(fn func()) {
	s.cleanups = append(s.cleanups, fn)
}

func (s *captureStubTB) Fatalf(format string, args ...any) {
	s.fatalMsg = fmt.Sprintf(format, args...)
	runtime.Goexit()
}

func (s *captureStubTB) runCleanups() {
	for i := len(s.cleanups) - 1; i >= 0; i-- {
		s.cleanups[i]()
	}
}

func TestCapturePTY(t *testing.T) {
	t.Parallel()
	slave, readOut := CapturePTY(t, 80)
	if _, err := io.WriteString(slave, "first line\nsecond line\n"); err != nil {
		t.Fatal(err)
	}
	want := "first line\nsecond line\n"
	if got := readOut(); got != want {
		t.Fatalf("CapturePTY first read = %q, want %q", got, want)
	}
	if got := readOut(); got != want {
		t.Fatalf("CapturePTY second read = %q, want %q", got, want)
	}
}

func TestCapturePTYWithObserver(t *testing.T) {
	t.Parallel()
	seen := make(chan struct{})
	var once sync.Once
	slave, readOut := CapturePTYWithObserver(t, 80, func(output string) {
		if strings.Count(output, "frame\n") >= 2 {
			once.Do(func() { close(seen) })
		}
	})
	if _, err := io.WriteString(slave, "frame\n"); err != nil {
		t.Fatal(err)
	}
	if _, err := io.WriteString(slave, "frame\n"); err != nil {
		t.Fatal(err)
	}
	select {
	case <-seen:
	case <-time.After(5 * time.Second):
		t.Fatal("CapturePTYWithObserver did not observe expected frames")
	}
	if got, want := readOut(), "frame\nframe\n"; got != want {
		t.Fatalf("CapturePTYWithObserver read = %q, want %q", got, want)
	}
}

func TestCapturePTYCleanupWithoutDrainUnblocksReader(t *testing.T) {
	t.Parallel()
	stub := &captureStubTB{TB: t}
	slave, _ := CapturePTY(stub, 80)
	if _, err := io.WriteString(slave, "undrained output\n"); err != nil {
		t.Fatal(err)
	}

	cleaned := make(chan struct{})
	go func() {
		defer close(cleaned)
		stub.runCleanups()
	}()
	select {
	case <-cleaned:
	case <-time.After(5 * time.Second):
		t.Fatal("CapturePTY cleanup stalled waiting for reader goroutine")
	}
	if stub.fatalMsg != "" {
		t.Fatalf("unexpected fatal during cleanup: %s", stub.fatalMsg)
	}
}

func TestCapturePTYReportsReadErrorBeforeSentinel(t *testing.T) {
	t.Parallel()
	master, slave, err := OpenPTY()
	if err != nil {
		t.Fatal(err)
	}
	if err := master.SetReadDeadline(time.Unix(1, 0)); err != nil {
		ClosePTY(master, slave)
		t.Fatal(err)
	}

	stub := &captureStubTB{TB: t}
	_, readOut := capturePTY(stub, master, slave, nil)
	defer stub.runCleanups()

	if _, err := io.WriteString(slave, "partial output"); err != nil {
		t.Fatal(err)
	}

	exited := make(chan struct{})
	go func() {
		defer close(exited)
		readOut()
	}()
	<-exited

	if !strings.Contains(stub.fatalMsg, os.ErrDeadlineExceeded.Error()) {
		t.Fatalf("CapturePTY fatal = %q, want %q", stub.fatalMsg, os.ErrDeadlineExceeded.Error())
	}
}

func TestCapturePTYReportsPrematureSlaveClose(t *testing.T) {
	t.Parallel()
	stub := &captureStubTB{TB: t}
	slave, readOut := CapturePTY(stub, 80)
	defer stub.runCleanups()

	if _, err := io.WriteString(slave, "partial output"); err != nil {
		t.Fatal(err)
	}
	if err := slave.Close(); err != nil {
		t.Fatal(err)
	}

	exited := make(chan struct{})
	go func() {
		defer close(exited)
		readOut()
	}()
	<-exited

	if !strings.Contains(stub.fatalMsg, "capture PTY:") {
		t.Fatalf("CapturePTY fatal = %q, want capture PTY error", stub.fatalMsg)
	}
}

func TestSetPTYColumns(t *testing.T) {
	t.Parallel()
	master, slave, err := OpenPTYWithWidth(80)
	if err != nil {
		t.Fatal(err)
	}
	defer ClosePTY(master, slave)

	if err := SetPTYColumns(master, 42); err != nil {
		t.Fatalf("SetPTYColumns(master, 42): %v", err)
	}
	if err := SetPTYColumns(slave, 100); err != nil {
		t.Fatalf("SetPTYColumns(slave, 100): %v", err)
	}

	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	defer w.Close()
	if err := SetPTYColumns(w, 80); err == nil {
		t.Fatal("SetPTYColumns on pipe unexpectedly succeeded")
	}
}
