package tail

import (
	"bufio"
	"encoding/json"
	"errors"
	"io"
	"math"
	"os"
	"strings"
	"time"

	"github.com/wincent/tasks/internal/terminal"
)

var (
	// ErrSessionReplaced reports that the session path now refers to a different file.
	ErrSessionReplaced = errors.New("saved Pi session was replaced")
	// ErrSessionTruncated reports that the session file shrank below the read offset.
	ErrSessionTruncated = errors.New("saved Pi session was truncated")
)

// Activity describes the latest observed activity in a saved Pi session.
type Activity struct {
	Description string
	At          time.Time
}

type pendingToolCall struct {
	id   string
	name string
	at   time.Time
}

// ActivityTracker incrementally reads a validated Pi session file and tracks
// its latest single-line activity and initiation timestamp.
type ActivityTracker struct {
	file        *os.File
	identity    os.FileInfo
	reader      *bufio.Reader
	offset      int64
	pending     []byte
	started     bool
	activity    Activity
	hasActivity bool
	calls       []pendingToolCall
}

// NewActivityTracker creates an incremental activity tracker for an opened and
// header-validated session file positioned at byte 0.
func NewActivityTracker(file *os.File) (*ActivityTracker, error) {
	identity, err := file.Stat()
	if err != nil {
		return nil, err
	}
	return &ActivityTracker{
		file:     file,
		identity: identity,
		reader:   bufio.NewReaderSize(file, scanBufferSize),
	}, nil
}

// Close closes the underlying session file.
func (t *ActivityTracker) Close() error {
	if t == nil || t.file == nil {
		return nil
	}
	err := t.file.Close()
	t.file = nil
	return err
}

// Poll reads any newly appended complete JSONL records and returns the latest
// observed activity. Malformed lines are skipped.
func (t *ActivityTracker) Poll(now time.Time) (Activity, bool, error) {
	if t == nil || t.file == nil {
		return Activity{}, false, os.ErrClosed
	}
	info, err := t.file.Stat()
	if err != nil {
		return Activity{}, false, err
	}
	current, err := os.Lstat(t.file.Name())
	if err != nil {
		return Activity{}, false, err
	}
	if !os.SameFile(t.identity, current) {
		return Activity{}, false, ErrSessionReplaced
	}
	if info.Size() < t.offset {
		return Activity{}, false, ErrSessionTruncated
	}
	if !t.started || info.Size() > t.offset {
		fallback := info.ModTime()
		if fallback.IsZero() {
			fallback = now
		}
		for {
			line, readErr := t.reader.ReadBytes('\n')
			t.offset += int64(len(line))
			var record []byte
			if len(t.pending) == 0 {
				if len(line) > 0 && line[len(line)-1] == '\n' {
					record = line
				} else if len(line) > 0 {
					t.pending = append(t.pending, line...)
				}
			} else {
				t.pending = append(t.pending, line...)
				if len(t.pending) > 0 && t.pending[len(t.pending)-1] == '\n' {
					record = t.pending
				}
			}
			if record != nil {
				t.started = true
				if entry, err := decode(record); err == nil {
					t.Apply(entry, fallback)
				}
				if len(t.pending) > 0 {
					if cap(t.pending) > scanBufferSize {
						t.pending = nil
					} else {
						t.pending = t.pending[:0]
					}
				}
			}
			if readErr == nil {
				continue
			}
			if readErr == io.EOF {
				t.started = true
				break
			}
			return t.activity, t.hasActivity, readErr
		}
	}
	return t.activity, t.hasActivity, nil
}

// Activity returns the latest tracked activity without reading from disk.
func (t *ActivityTracker) Activity() (Activity, bool) {
	if t == nil {
		return Activity{}, false
	}
	return t.activity, t.hasActivity
}

// Apply updates the tracked activity from a single decoded session record.
func (t *ActivityTracker) Apply(raw any, fallback time.Time) {
	entry, ok := raw.(map[string]any)
	if !ok {
		return
	}
	at := entryTimestamp(entry, fallback)
	switch entry["type"] {
	case "session":
		if !t.hasActivity && !at.IsZero() {
			t.set("Starting session...", at)
		}
	case "message":
		msg, ok := entry["message"].(map[string]any)
		if !ok {
			return
		}
		role, _ := msg["role"].(string)
		switch role {
		case "user":
			t.calls = nil
			t.set("Sent prompt.", at)
		case "assistant":
			t.calls = nil
			if truth(msg["errorMessage"]) {
				if line := singleLine(rawString(msg["errorMessage"])); line != "" {
					t.set("Error: "+line, at)
					return
				}
			}
			if stop, _ := msg["stopReason"].(string); stop == "error" || stop == "aborted" || stop == "length" {
				t.set("Pi stopped: "+stop, at)
				return
			}
			t.applyAssistantContent(msg["content"], at)
		case "toolResult":
			toolName := singleLine(rawValue(msg, "toolName", "?"))
			if toolName == "" {
				toolName = "?"
			}
			callID := value(msg, "toolCallId", "")
			t.completeToolCall(callID, toolName)
			if truth(msg["isError"]) {
				t.set(toolName+" reported an error (see `tasks tail`).", at)
			} else if len(t.calls) > 0 {
				t.set(runningToolsDescription(t.calls), t.calls[0].at)
			} else {
				t.set("Finished "+toolName+".", at)
			}
		case "bashExecution":
			t.calls = nil
			if truth(msg["exitCode"]) || truth(msg["cancelled"]) {
				t.set("bash reported an error (see `tasks tail`).", at)
			} else if cmd := singleLine(rawValue(msg, "command", "")); cmd != "" {
				t.set("Ran bash: "+cmd, at)
			} else {
				t.set("Finished bash.", at)
			}
		case "custom":
			if !displayed(msg) {
				return
			}
			if line := contentFirstLine(msg["content"]); line != "" {
				t.set(line, at)
			} else if name := singleLine(rawValue(msg, "customType", "?")); name != "" {
				t.set("Extension "+name, at)
			}
		}
	case "compaction":
		t.calls = nil
		t.set("Compacted session.", at)
	case "branch_summary":
		t.calls = nil
		if line := singleLine(rawValue(entry, "summary", "")); line != "" {
			t.set("Branch summary: "+line, at)
		} else {
			t.set("Summarized branch.", at)
		}
	case "model_change":
		provider := singleLine(rawValue(entry, "provider", "?"))
		modelID := singleLine(rawValue(entry, "modelId", "?"))
		t.set("Switched model to "+provider+"/"+modelID+".", at)
	case "thinking_level_change":
		level := singleLine(rawValue(entry, "thinkingLevel", "?"))
		t.set("Set thinking level to "+level+".", at)
	case "custom_message":
		if !displayed(entry) {
			return
		}
		if line := contentFirstLine(entry["content"]); line != "" {
			t.set(line, at)
		} else if name := singleLine(rawValue(entry, "customType", "?")); name != "" {
			t.set("Extension "+name, at)
		}
	}
}

func (t *ActivityTracker) set(description string, at time.Time) {
	description = singleLine(description)
	if description == "" {
		return
	}
	t.activity = Activity{Description: description, At: at}
	t.hasActivity = true
}

func (t *ActivityTracker) applyAssistantContent(content any, at time.Time) {
	if text, ok := content.(string); ok {
		t.set(text, at)
		return
	}
	blocks, ok := content.([]any)
	if !ok {
		return
	}
	var calls []pendingToolCall
	var firstText string
	hasThinking := false
	hasImage := false
	for _, item := range blocks {
		block, ok := item.(map[string]any)
		if !ok {
			continue
		}
		switch block["type"] {
		case "toolCall":
			name := singleLine(rawValue(block, "name", "?"))
			if name == "" {
				name = "?"
			}
			calls = append(calls, pendingToolCall{
				id:   value(block, "id", ""),
				name: name,
				at:   at,
			})
		case "text":
			if firstText == "" {
				firstText = singleLine(rawString(block["text"]))
			}
		case "thinking":
			hasThinking = true
		case "image":
			hasImage = true
		}
	}
	switch {
	case len(calls) > 0:
		t.calls = calls
		t.set(runningToolsDescription(t.calls), at)
	case firstText != "":
		t.set(firstText, at)
	case hasThinking:
		t.set("Thinking...", at)
	case hasImage:
		t.set("[image]", at)
	}
}

func (t *ActivityTracker) completeToolCall(callID, toolName string) {
	if len(t.calls) == 0 {
		return
	}
	if callID != "" {
		for i, call := range t.calls {
			if call.id == callID {
				t.calls = append(t.calls[:i], t.calls[i+1:]...)
				return
			}
		}
	}
	for i, call := range t.calls {
		if call.name == toolName {
			t.calls = append(t.calls[:i], t.calls[i+1:]...)
			return
		}
	}
	t.calls = t.calls[1:]
}

func runningToolsDescription(calls []pendingToolCall) string {
	seen := make(map[string]struct{}, len(calls))
	names := make([]string, 0, len(calls))
	for _, call := range calls {
		if _, ok := seen[call.name]; ok {
			continue
		}
		seen[call.name] = struct{}{}
		names = append(names, call.name)
	}
	return "Running " + strings.Join(names, ", ") + "..."
}

func contentFirstLine(content any) string {
	if text, ok := content.(string); ok {
		return singleLine(text)
	}
	blocks, ok := content.([]any)
	if !ok {
		return ""
	}
	for _, item := range blocks {
		block, ok := item.(map[string]any)
		if !ok {
			continue
		}
		if block["type"] == "text" {
			if line := singleLine(rawString(block["text"])); line != "" {
				return line
			}
		}
	}
	return ""
}

func rawString(v any) string {
	switch s := v.(type) {
	case nil:
		return ""
	case string:
		return s
	default:
		return Safe(v)
	}
}

func rawValue(object map[string]any, key, fallback string) string {
	if v, ok := object[key]; ok {
		return rawString(v)
	}
	return fallback
}

func singleLine(s string) string {
	plain := terminal.Plain(s)
	for _, line := range strings.Split(plain, "\n") {
		if fields := strings.Fields(line); len(fields) > 0 {
			return strings.Join(fields, " ")
		}
	}
	return ""
}

func entryTimestamp(entry map[string]any, fallback time.Time) time.Time {
	if ts, ok := parseTimestamp(entry["timestamp"]); ok {
		return ts
	}
	if msg, ok := entry["message"].(map[string]any); ok {
		if ts, ok := parseTimestamp(msg["timestamp"]); ok {
			return ts
		}
	}
	return fallback
}

func parseTimestamp(raw any) (time.Time, bool) {
	switch v := raw.(type) {
	case string:
		if v == "" {
			return time.Time{}, false
		}
		t, err := time.Parse(time.RFC3339Nano, v)
		if err != nil {
			return time.Time{}, false
		}
		return t, true
	case json.Number:
		if ms, err := v.Int64(); err == nil && ms > 0 {
			return time.UnixMilli(ms), true
		}
		if f, err := v.Float64(); err == nil && !math.IsNaN(f) && !math.IsInf(f, 0) && f > 0 {
			return time.UnixMilli(int64(f)), true
		}
	case float64:
		if !math.IsNaN(v) && !math.IsInf(v, 0) && v > 0 {
			return time.UnixMilli(int64(v)), true
		}
	case int64:
		if v > 0 {
			return time.UnixMilli(v), true
		}
	}
	return time.Time{}, false
}
