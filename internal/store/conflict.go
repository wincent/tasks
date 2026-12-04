package store

import (
	"bytes"
	"strings"
)

var mergeConflictPrefix = []byte("<<<<<<<")

type markdownFence struct {
	char  byte
	width int
}

// step updates fence state for line (without trailing CR/LF) and reports
// whether line is inside or delimiting a fenced code block.
func (f *markdownFence) step(line string) bool {
	trimmed := strings.TrimLeft(line, " ")
	if len(line)-len(trimmed) <= 3 && len(trimmed) > 0 && (trimmed[0] == '`' || trimmed[0] == '~') {
		width := markerRun(trimmed)
		if f.char != 0 {
			if trimmed[0] == f.char && width >= f.width && strings.TrimSpace(trimmed[width:]) == "" {
				f.char, f.width = 0, 0
			}
			return true
		}
		if width >= 3 && (trimmed[0] != '`' || !strings.Contains(trimmed[width:], "`")) {
			f.char, f.width = trimmed[0], width
			return true
		}
	}
	return f.char != 0
}

// HasMergeConflict reports whether content contains an unfenced Git conflict
// marker group. Fenced Markdown examples are treated as literal text.
func HasMergeConflict(content string) bool {
	return hasMergeConflict(content)
}

// Recognize complete Git conflict groups, including diff3 and custom marker
// widths. Fenced Markdown examples are literal text, not unresolved metadata.
func hasMergeConflict(content string) bool {
	if !strings.Contains(content, "<<<<<<<") {
		return false
	}
	var fence markdownFence
	markerWidth, state := 0, 0
	for line := range strings.SplitSeq(content, "\n") {
		line = strings.TrimSuffix(line, "\r")
		if state == 0 && fence.step(line) {
			continue
		}
		if len(line) < 7 {
			continue
		}
		width := markerRun(line)
		if width < 7 || (width < len(line) && line[width] != ' ') {
			continue
		}
		switch {
		case state == 0 && line[0] == '<':
			markerWidth, state = width, 1
		case state == 1 && line[0] == '=' && width == markerWidth && width == len(line):
			state = 2
		case state == 2 && line[0] == '>' && width == markerWidth:
			return true
		}
	}
	return false
}

func hasMergeConflictBytes(content []byte) bool {
	if !bytes.Contains(content, mergeConflictPrefix) {
		return false
	}
	return hasMergeConflict(string(content))
}

func markerRun(line string) int {
	width := 1
	for width < len(line) && line[width] == line[0] {
		width++
	}
	return width
}
