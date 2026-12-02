package tail

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"math"
	"os"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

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
		defer func() {
			if len(t.pending) == 0 && cap(t.pending) > scanBufferSize {
				t.pending = nil
			}
		}()
		fallback := info.ModTime()
		if fallback.IsZero() {
			fallback = now
		}
		var entry activityEntry
		for {
			line, readErr := t.reader.ReadSlice('\n')
			t.offset += int64(len(line))
			var record []byte
			if len(t.pending) == 0 {
				if readErr == nil && len(line) > 0 && line[len(line)-1] == '\n' {
					record = line
				} else if len(line) > 0 {
					t.pending = append(t.pending, line...)
				}
			} else {
				t.pending = append(t.pending, line...)
				if readErr == nil && len(t.pending) > 0 && t.pending[len(t.pending)-1] == '\n' {
					record = t.pending
				}
			}
			if record != nil {
				t.started = true
				t.applyJSONRecord(&entry, record, fallback)
				if len(t.pending) > 0 {
					t.pending = t.pending[:0]
				}
			}
			if readErr == nil || errors.Is(readErr, bufio.ErrBufferFull) {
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

// set records a singleLine-normalized activity description.
func (t *ActivityTracker) set(description string, at time.Time) {
	if description == "" {
		return
	}
	t.activity = Activity{Description: description, At: at}
	t.hasActivity = true
}

func (t *ActivityTracker) applyAssistantContent(content any, at time.Time) {
	if text, ok := content.(string); ok {
		t.set(singleLine(text), at)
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
	rest := s
	for len(rest) > 0 {
		line := rest
		found := false
		unsafe := false
		normalizedASCII := true
		prevSpace := true
		for i := 0; i < len(rest); i++ {
			b := rest[i]
			if b == '\n' {
				line = rest[:i]
				rest = rest[i+1:]
				found = true
				break
			}
			// ESC (0x1b) and C1 control sequences (UTF-8 lead byte 0xc2) can
			// span newlines in terminal.Plain, so fall back to scanning the
			// remaining text as a whole.
			if b == 0x1b || b == 0xc2 {
				unsafe = true
				break
			}
			if normalizedASCII {
				if b == ' ' {
					if prevSpace {
						normalizedASCII = false
					} else {
						prevSpace = true
					}
				} else if b >= 0x21 && b < 0x7f {
					prevSpace = false
				} else {
					normalizedASCII = false
				}
			}
		}
		if unsafe {
			return singleLinePlain(rest)
		}
		if len(line) > 0 {
			if normalizedASCII && !prevSpace {
				return line
			}
			if normalized := collapseLine(terminal.Plain(line)); normalized != "" {
				return normalized
			}
		}
		if !found {
			break
		}
	}
	return ""
}

func singleLinePlain(s string) string {
	plain := terminal.Plain(s)
	for len(plain) > 0 {
		line, rest, found := strings.Cut(plain, "\n")
		if normalized := collapseLine(line); normalized != "" {
			return normalized
		}
		if !found {
			break
		}
		plain = rest
	}
	return ""
}

func collapseLine(line string) string {
	if isNormalizedASCII(line) {
		return line
	}
	if fields := strings.Fields(line); len(fields) > 0 {
		return strings.Join(fields, " ")
	}
	return ""
}

func isNormalizedASCII(s string) bool {
	if len(s) == 0 {
		return false
	}
	prevSpace := true
	for i := 0; i < len(s); i++ {
		b := s[i]
		if b == ' ' {
			if prevSpace {
				return false
			}
			prevSpace = true
			continue
		}
		if b < 0x21 || b >= 0x7f {
			return false
		}
		prevSpace = false
	}
	return !prevSpace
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

// rawJSON borrows a subslice of the input buffer passed to json.Unmarshal
// without copying. Borrowed slices must not outlive the buffer.
type rawJSON []byte

func (r *rawJSON) UnmarshalJSON(data []byte) error {
	*r = data
	return nil
}

type activityEntry struct {
	Type          rawJSON         `json:"type"`
	Timestamp     rawJSON         `json:"timestamp"`
	Message       activityMessage `json:"message"`
	Summary       rawJSON         `json:"summary"`
	Provider      rawJSON         `json:"provider"`
	ModelID       rawJSON         `json:"modelId"`
	ThinkingLevel rawJSON         `json:"thinkingLevel"`
	Display       rawJSON         `json:"display"`
	CustomType    rawJSON         `json:"customType"`
	Content       rawJSON         `json:"content"`
}

type activityMessage struct {
	Timestamp    rawJSON `json:"timestamp"`
	Role         rawJSON `json:"role"`
	ErrorMessage rawJSON `json:"errorMessage"`
	StopReason   rawJSON `json:"stopReason"`
	Content      rawJSON `json:"content"`
	ToolName     rawJSON `json:"toolName"`
	ToolCallID   rawJSON `json:"toolCallId"`
	IsError      rawJSON `json:"isError"`
	ExitCode     rawJSON `json:"exitCode"`
	Cancelled    rawJSON `json:"cancelled"`
	Command      rawJSON `json:"command"`
	Display      rawJSON `json:"display"`
	CustomType   rawJSON `json:"customType"`
}

type activityContentBlock struct {
	Type rawJSON `json:"type"`
	ID   rawJSON `json:"id"`
	Name rawJSON `json:"name"`
	Text rawJSON `json:"text"`
}

func (t *ActivityTracker) applyJSONRecord(entry *activityEntry, record []byte, fallback time.Time) {
	if !utf8.Valid(record) {
		return
	}
	*entry = activityEntry{}
	if err := json.Unmarshal(record, entry); err != nil {
		var typeErr *json.UnmarshalTypeError
		if errors.As(err, &typeErr) && firstNonSpace(record) == '{' {
			if raw, decErr := decode(record); decErr == nil {
				t.Apply(raw, fallback)
			}
		}
		return
	}
	t.applyRecord(entry, fallback)
}

func (t *ActivityTracker) applyRecord(entry *activityEntry, fallback time.Time) {
	typ, ok := rawTokenUnquoted(entry.Type)
	if !ok {
		return
	}
	switch string(typ) {
	case "session":
		if !t.hasActivity {
			if at := entryRecordTimestamp(entry, fallback); !at.IsZero() {
				t.set("Starting session...", at)
			}
		}
	case "message":
		msg := &entry.Message
		role, ok := rawTokenUnquoted(msg.Role)
		if !ok {
			return
		}
		switch string(role) {
		case "user":
			t.calls = nil
			t.set("Sent prompt.", entryRecordTimestamp(entry, fallback))
		case "assistant":
			at := entryRecordTimestamp(entry, fallback)
			t.calls = nil
			if rawTruth(msg.ErrorMessage) {
				if line := singleLine(rawJSONString(msg.ErrorMessage)); line != "" {
					t.set("Error: "+line, at)
					return
				}
			}
			if stop, ok := rawTokenUnquoted(msg.StopReason); ok {
				switch string(stop) {
				case "error", "aborted", "length":
					t.set("Pi stopped: "+string(stop), at)
					return
				}
			}
			t.applyAssistantContentRaw(msg.Content, at)
		case "toolResult":
			at := entryRecordTimestamp(entry, fallback)
			toolName := singleLine(rawJSONValue(msg.ToolName, "?"))
			if toolName == "" {
				toolName = "?"
			}
			callID := safeJSONValue(msg.ToolCallID, "")
			t.completeToolCall(callID, toolName)
			if rawTruth(msg.IsError) {
				t.set(toolName+" reported an error (see `tasks tail`).", at)
			} else if len(t.calls) > 0 {
				t.set(runningToolsDescription(t.calls), t.calls[0].at)
			} else {
				t.set("Finished "+toolName+".", at)
			}
		case "bashExecution":
			at := entryRecordTimestamp(entry, fallback)
			t.calls = nil
			if rawTruth(msg.ExitCode) || rawTruth(msg.Cancelled) {
				t.set("bash reported an error (see `tasks tail`).", at)
			} else if cmd := singleLine(rawJSONValue(msg.Command, "")); cmd != "" {
				t.set("Ran bash: "+cmd, at)
			} else {
				t.set("Finished bash.", at)
			}
		case "custom":
			if !rawDisplayed(msg.Display) {
				return
			}
			at := entryRecordTimestamp(entry, fallback)
			if line := contentFirstLineRaw(msg.Content); line != "" {
				t.set(line, at)
			} else if name := singleLine(rawJSONValue(msg.CustomType, "?")); name != "" {
				t.set("Extension "+name, at)
			}
		}
	case "compaction":
		t.calls = nil
		t.set("Compacted session.", entryRecordTimestamp(entry, fallback))
	case "branch_summary":
		at := entryRecordTimestamp(entry, fallback)
		t.calls = nil
		if line := singleLine(rawJSONValue(entry.Summary, "")); line != "" {
			t.set("Branch summary: "+line, at)
		} else {
			t.set("Summarized branch.", at)
		}
	case "model_change":
		at := entryRecordTimestamp(entry, fallback)
		provider := singleLine(rawJSONValue(entry.Provider, "?"))
		modelID := singleLine(rawJSONValue(entry.ModelID, "?"))
		t.set("Switched model to "+provider+"/"+modelID+".", at)
	case "thinking_level_change":
		at := entryRecordTimestamp(entry, fallback)
		level := singleLine(rawJSONValue(entry.ThinkingLevel, "?"))
		t.set("Set thinking level to "+level+".", at)
	case "custom_message":
		if !rawDisplayed(entry.Display) {
			return
		}
		at := entryRecordTimestamp(entry, fallback)
		if line := contentFirstLineRaw(entry.Content); line != "" {
			t.set(line, at)
		} else if name := singleLine(rawJSONValue(entry.CustomType, "?")); name != "" {
			t.set("Extension "+name, at)
		}
	}
}

func (t *ActivityTracker) applyAssistantContentRaw(content rawJSON, at time.Time) {
	if len(content) == 0 {
		return
	}
	if content[0] == '"' {
		t.set(singleLine(rawJSONString(content)), at)
		return
	}
	if content[0] != '[' {
		return
	}
	blocks, ok := decodeActivityContentBlocks(content)
	if !ok {
		return
	}
	var calls []pendingToolCall
	hasText := false
	hasThinking := false
	hasImage := false
	for _, block := range blocks {
		typ, ok := rawTokenUnquoted(block.Type)
		if !ok {
			continue
		}
		switch string(typ) {
		case "toolCall":
			name := singleLine(rawJSONValue(block.Name, "?"))
			if name == "" {
				name = "?"
			}
			calls = append(calls, pendingToolCall{
				id:   safeJSONValue(block.ID, ""),
				name: name,
				at:   at,
			})
		case "text":
			hasText = true
		case "thinking":
			hasThinking = true
		case "image":
			hasImage = true
		}
	}
	if len(calls) > 0 {
		t.calls = calls
		t.set(runningToolsDescription(t.calls), at)
		return
	}
	if hasText {
		for _, block := range blocks {
			if typ, ok := rawTokenUnquoted(block.Type); ok && string(typ) == "text" {
				if firstText := singleLine(rawJSONString(block.Text)); firstText != "" {
					t.set(firstText, at)
					return
				}
			}
		}
	}
	switch {
	case hasThinking:
		t.set("Thinking...", at)
	case hasImage:
		t.set("[image]", at)
	}
}

func contentFirstLineRaw(content rawJSON) string {
	if len(content) == 0 {
		return ""
	}
	if content[0] == '"' {
		return singleLine(rawJSONString(content))
	}
	if content[0] != '[' {
		return ""
	}
	blocks, ok := decodeActivityContentBlocks(content)
	if !ok {
		return ""
	}
	for _, block := range blocks {
		if typ, ok := rawTokenUnquoted(block.Type); ok && string(typ) == "text" {
			if line := singleLine(rawJSONString(block.Text)); line != "" {
				return line
			}
		}
	}
	return ""
}

func decodeActivityContentBlocks(content rawJSON) ([]activityContentBlock, bool) {
	var blocks []activityContentBlock
	if err := json.Unmarshal(content, &blocks); err == nil {
		return blocks, true
	}
	var rawBlocks []rawJSON
	if json.Unmarshal(content, &rawBlocks) != nil {
		return nil, false
	}
	blocks = make([]activityContentBlock, 0, len(rawBlocks))
	for _, rawBlock := range rawBlocks {
		if len(rawBlock) == 0 || rawBlock[0] != '{' {
			continue
		}
		var block activityContentBlock
		if json.Unmarshal(rawBlock, &block) == nil {
			blocks = append(blocks, block)
		}
	}
	return blocks, true
}

func isJSONSpace(b byte) bool {
	return b == ' ' || b == '\t' || b == '\r' || b == '\n'
}

func firstNonSpace(data []byte) byte {
	for _, b := range data {
		if !isJSONSpace(b) {
			return b
		}
	}
	return 0
}

func rawTokenUnquoted(raw rawJSON) ([]byte, bool) {
	if len(raw) < 2 || raw[0] != '"' || raw[len(raw)-1] != '"' {
		return nil, false
	}
	inner := raw[1 : len(raw)-1]
	if bytes.IndexByte(inner, '\\') >= 0 {
		var s string
		if err := json.Unmarshal(raw, &s); err != nil {
			return nil, false
		}
		return []byte(s), true
	}
	return inner, true
}

func rawJSONString(raw rawJSON) string {
	if len(raw) == 0 {
		return ""
	}
	switch raw[0] {
	case '"':
		if len(raw) < 2 || raw[len(raw)-1] != '"' {
			return ""
		}
		inner := raw[1 : len(raw)-1]
		if bytes.IndexByte(inner, '\\') < 0 {
			return string(inner)
		}
		var s string
		if err := json.Unmarshal(raw, &s); err == nil {
			return s
		}
		return ""
	case 'n':
		return ""
	default:
		if v, err := decode(raw); err == nil {
			return Safe(v)
		}
		return ""
	}
}

func rawJSONValue(raw rawJSON, fallback string) string {
	if len(raw) == 0 {
		return fallback
	}
	return rawJSONString(raw)
}

func safeJSONValue(raw rawJSON, fallback string) string {
	if len(raw) == 0 {
		return fallback
	}
	return Safe(rawJSONString(raw))
}

func rawTruth(raw rawJSON) bool {
	if len(raw) == 0 {
		return false
	}
	switch raw[0] {
	case 'n', 'f':
		return false
	case 't':
		return true
	case '"':
		return len(raw) > 2
	case '[':
		for i := 1; i < len(raw); i++ {
			if !isJSONSpace(raw[i]) {
				return raw[i] != ']'
			}
		}
		return false
	case '{':
		for i := 1; i < len(raw); i++ {
			if !isJSONSpace(raw[i]) {
				return raw[i] != '}'
			}
		}
		return false
	default:
		if len(raw) == 1 && raw[0] == '0' {
			return false
		}
		n, err := strconv.ParseFloat(string(raw), 64)
		return err != nil || n != 0
	}
}

func rawDisplayed(raw rawJSON) bool {
	if len(raw) == 0 {
		return true
	}
	return rawTruth(raw)
}

func entryRecordTimestamp(entry *activityEntry, fallback time.Time) time.Time {
	if ts, ok := parseRawTimestamp(entry.Timestamp); ok {
		return ts
	}
	if ts, ok := parseRawTimestamp(entry.Message.Timestamp); ok {
		return ts
	}
	return fallback
}

func parseRawTimestamp(raw rawJSON) (time.Time, bool) {
	if len(raw) == 0 {
		return time.Time{}, false
	}
	switch raw[0] {
	case '"':
		s := rawJSONString(raw)
		if s == "" {
			return time.Time{}, false
		}
		t, err := time.Parse(time.RFC3339Nano, s)
		if err != nil {
			return time.Time{}, false
		}
		return t, true
	case '-', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9':
		if ms, err := strconv.ParseInt(string(raw), 10, 64); err == nil && ms > 0 {
			return time.UnixMilli(ms), true
		}
		if f, err := strconv.ParseFloat(string(raw), 64); err == nil && !math.IsNaN(f) && !math.IsInf(f, 0) && f > 0 {
			return time.UnixMilli(int64(f)), true
		}
	}
	return time.Time{}, false
}
