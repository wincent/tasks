package tail

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"time"
	"unicode/utf8"
)

func decode(data []byte) (any, error) {
	if !utf8.Valid(data) {
		return nil, errors.New("invalid UTF-8")
	}
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.UseNumber()
	var value any
	if err := decoder.Decode(&value); err != nil {
		return nil, err
	}
	var extra any
	if err := decoder.Decode(&extra); err != io.EOF {
		return nil, errors.New("trailing JSON data")
	}
	return value, nil
}

func ValidateHeader(line []byte, worktree, sessionID string) error {
	value, err := decode(line)
	if err != nil {
		return errors.New("invalid saved Pi session header")
	}
	header, ok := value.(map[string]any)
	if !ok {
		return errors.New("invalid saved Pi session header")
	}
	id, ok := header["id"].(string)
	if !ok || id == "" || header["type"] != "session" {
		return errors.New("invalid saved Pi session header")
	}
	cwd, ok := header["cwd"].(string)
	if !ok || !filepath.IsAbs(cwd) {
		return errors.New("invalid saved Pi session header")
	}
	// New launches record the same canonical checkout in both places.
	// Compare those paths directly so logs stay readable after cleanup.
	if filepath.Clean(cwd) != filepath.Clean(worktree) {
		actual, err := filepath.EvalSymlinks(cwd)
		if err != nil {
			return err
		}
		expected, err := filepath.EvalSymlinks(worktree)
		if err != nil {
			return err
		}
		if actual != expected {
			return errors.New("saved Pi session belongs to another worktree")
		}
	}
	if sessionID != "" && id != sessionID {
		return errors.New("saved Pi session does not match the active Pi session ID")
	}
	return nil
}

const (
	scanBufferSize        = 64 * 1024
	followMinPollInterval = 100 * time.Millisecond
	followMaxPollInterval = time.Second
)

func nextFollowWait(current time.Duration, hadData bool) time.Duration {
	if hadData || current < followMinPollInterval {
		return followMinPollInterval
	}
	next := current * 2
	if next > followMaxPollInterval {
		return followMaxPollInterval
	}
	return next
}

// scanHistoryWindow finds the starting byte offset of the last HistoryLines
// complete lines in [start, size) and the count of skipped complete lines,
// using ReadSlice and a fixed ring buffer to avoid per-line allocations.
func scanHistoryWindow(reader *bufio.Reader, start, size int64) (int64, int, error) {
	var offsets [HistoryLines]int64
	count := 0
	lineStart := start
	offset := start
	for offset < size {
		slice, err := reader.ReadSlice('\n')
		offset += int64(len(slice))
		if errors.Is(err, bufio.ErrBufferFull) {
			continue
		}
		if err != nil && err != io.EOF {
			return 0, 0, err
		}
		if len(slice) == 0 || slice[len(slice)-1] != '\n' {
			break
		}
		offsets[count%HistoryLines] = lineStart
		count++
		lineStart = offset
	}
	if count > HistoryLines {
		return offsets[count%HistoryLines], count - HistoryLines, nil
	}
	return start, 0, nil
}

// Follow consumes the header then a fixed initial window of complete physical
// lines. It follows the same file identity after task completion; it never picks
// a different session based on timestamps or the newest record.
func Follow(ctx context.Context, file *os.File, worktree, sessionID string, color bool, out, diagnostic io.Writer) error {
	identity, err := file.Stat()
	if err != nil {
		return err
	}
	reader := bufio.NewReaderSize(io.NewSectionReader(file, 0, identity.Size()), scanBufferSize)
	header, err := reader.ReadBytes('\n')
	if err != nil {
		return errors.New("invalid saved Pi session header")
	}
	if err := ValidateHeader(header, worktree, sessionID); err != nil {
		return err
	}
	start, skipped, err := scanHistoryWindow(reader, int64(len(header)), identity.Size())
	if err != nil {
		return err
	}
	lineNumber := 1 + skipped
	renderer := Renderer{Color: color}
	if skipped > 0 {
		if _, err := fmt.Fprintln(out, renderer.paint(fmt.Sprintf("[showing recent session activity; skipped %d lines]", skipped), "2")+"\n"); err != nil {
			return err
		}
	}
	if _, err := file.Seek(start, io.SeekStart); err != nil {
		return err
	}
	reader.Reset(file)
	offset := start
	var pending []byte
	var timer *time.Timer
	defer func() {
		if timer != nil {
			timer.Stop()
		}
	}()
	wait := followMinPollInterval
	atEOF := false
	for {
		if err := ctx.Err(); err != nil {
			return err
		}
		if atEOF {
			current, err := os.Lstat(file.Name())
			if err != nil {
				return err
			}
			if !os.SameFile(identity, current) {
				return errors.New("saved Pi session was replaced; restart `tasks tail` to inspect it")
			}
			if current.Size() < offset {
				return errors.New("saved Pi session was truncated; restart `tasks tail` to inspect it")
			}
			if current.Size() == offset {
				if timer == nil {
					timer = time.NewTimer(wait)
				} else {
					timer.Reset(wait)
				}
				select {
				case <-ctx.Done():
					return ctx.Err()
				case <-timer.C:
				}
				wait = nextFollowWait(wait, false)
				continue
			}
			atEOF = false
			wait = followMinPollInterval
		}
		line, readErr := reader.ReadBytes('\n')
		offset += int64(len(line))
		if len(line) > 0 {
			wait = followMinPollInterval
		}
		var record []byte
		if len(pending) == 0 {
			if len(line) > 0 && line[len(line)-1] == '\n' {
				record = line
			} else if len(line) > 0 {
				pending = append(pending, line...)
			}
		} else {
			pending = append(pending, line...)
			if pending[len(pending)-1] == '\n' {
				record = pending
			}
		}
		if record != nil {
			lineNumber++
			entry, err := decode(record)
			if err != nil {
				if _, err := fmt.Fprintf(diagnostic, "tasks tail: skipping malformed session record at line %d\n", lineNumber); err != nil {
					return err
				}
			} else if rendered := renderer.Entry(entry); rendered != "" {
				if _, err := fmt.Fprintln(out, rendered+"\n"); err != nil {
					return err
				}
			}
			if len(pending) > 0 {
				if cap(pending) > scanBufferSize {
					pending = nil
				} else {
					pending = pending[:0]
				}
			}
		}
		if readErr == nil {
			continue
		}
		if readErr != io.EOF {
			return readErr
		}
		atEOF = true
	}
}
