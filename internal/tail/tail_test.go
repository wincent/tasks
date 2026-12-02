package tail

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/wincent/tasks/internal/terminal"
)

func record(role, text string) string {
	data, _ := json.Marshal(map[string]any{"type": "message", "message": map[string]any{"role": role, "content": text}})
	return string(data) + "\n"
}

func session(t *testing.T, body string) (*os.File, string) {
	t.Helper()
	directory := t.TempDir()
	header, _ := json.Marshal(map[string]any{"type": "session", "id": "exact-session", "cwd": directory})
	path := filepath.Join(directory, "session.jsonl")
	if err := os.WriteFile(path, append(append(header, '\n'), []byte(body)...), 0600); err != nil {
		t.Fatal(err)
	}
	file, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { file.Close() })
	return file, directory
}

type callbackWriter struct {
	buffer   bytes.Buffer
	callback func([]byte)
}

func (w *callbackWriter) Write(data []byte) (int, error) {
	n, err := w.buffer.Write(data)
	w.callback(data)
	return n, err
}

func followUntil(t *testing.T, file *os.File, root, sentinel string) (string, string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	writer := &callbackWriter{callback: func(data []byte) {
		if bytes.Contains(data, []byte(sentinel)) {
			cancel()
		}
	}}
	var diagnostic bytes.Buffer
	err := Follow(ctx, file, root, "exact-session", false, writer, &diagnostic)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("Follow: %v", err)
	}
	return writer.buffer.String(), diagnostic.String()
}

type failingWriter struct{ err error }

func (w failingWriter) Write([]byte) (int, error) { return 0, w.err }

func TestFollowDetectsReplacementTruncationAndCancellation(t *testing.T) {
	t.Parallel()
	for _, mode := range []string{"replacement", "symlink", "truncation", "cancel"} {
		t.Run(mode, func(t *testing.T) {
			t.Parallel()
			file, root := session(t, record("assistant", "first"))
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
			defer cancel()
			writer := &callbackWriter{callback: func([]byte) {
				switch mode {
				case "replacement":
					if err := os.Rename(file.Name(), file.Name()+".old"); err != nil {
						t.Fatal(err)
					}
					if err := os.WriteFile(file.Name(), []byte("new"), 0600); err != nil {
						t.Fatal(err)
					}
				case "symlink":
					moved := file.Name() + ".old"
					if err := os.Rename(file.Name(), moved); err != nil {
						t.Fatal(err)
					}
					if err := os.Symlink(moved, file.Name()); err != nil {
						t.Fatal(err)
					}
				case "truncation":
					if err := os.Truncate(file.Name(), 0); err != nil {
						t.Fatal(err)
					}
				case "cancel":
					cancel()
				}
			}}
			var diagnostic bytes.Buffer
			err := Follow(ctx, file, root, "exact-session", false, writer, &diagnostic)
			if err == nil {
				t.Fatal("follow did not stop")
			}
			want := map[string]string{"replacement": "replaced", "symlink": "replaced", "truncation": "truncated", "cancel": "context canceled"}[mode]
			if !strings.Contains(err.Error(), want) {
				t.Fatal(err)
			}
		})
	}
}

func TestFollowCompletesPartialRecordWithoutSwitchingSession(t *testing.T) {
	t.Parallel()
	const first = "first"
	const final = "late final output"
	partial := strings.TrimSuffix(record("assistant", final), "\n")
	file, root := session(t, record("assistant", first)+partial)
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	writer := &callbackWriter{callback: func(data []byte) {
		switch {
		case bytes.Contains(data, []byte(final)):
			cancel()
		case bytes.Contains(data, []byte(first)):
			f, err := os.OpenFile(file.Name(), os.O_WRONLY|os.O_APPEND, 0600)
			if err != nil {
				t.Fatal(err)
			}
			defer f.Close()
			if _, err := f.WriteString("\n"); err != nil {
				t.Fatal(err)
			}
		}
	}}
	var diagnostic bytes.Buffer
	err := Follow(ctx, file, root, "exact-session", false, writer, &diagnostic)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("expected follow to stop after writing %q, got %v", final, err)
	}
	if strings.Count(writer.buffer.String(), final) != 1 {
		t.Fatal(writer.buffer.String())
	}
}

func TestFollowPropagatesWriterFailures(t *testing.T) {
	t.Parallel()
	sentinel := errors.New("consumer gone")
	for _, diagnostic := range []bool{false, true} {
		body := record("assistant", "text")
		if diagnostic {
			body = "broken\n"
		}
		file, root := session(t, body)
		var out, errout io.Writer = io.Discard, io.Discard
		if diagnostic {
			errout = failingWriter{sentinel}
		} else {
			out = failingWriter{sentinel}
		}
		if err := Follow(context.Background(), file, root, "exact-session", false, out, errout); !errors.Is(err, sentinel) {
			t.Fatal(err)
		}
	}
}

func TestHistoryBoundaryMatrix(t *testing.T) {
	t.Parallel()
	for _, count := range []int{0, 1, 39, 40, 41, 83} {
		t.Run(fmt.Sprint(count), func(t *testing.T) {
			t.Parallel()
			var body strings.Builder
			for i := 0; i < count; i++ {
				body.WriteString(record("assistant", fmt.Sprintf("Activity %d\nsecond line", i)))
			}
			body.WriteString(strings.TrimSuffix(record("assistant", "PARTIAL"), "\n"))
			file, root := session(t, body.String())
			var out, diagnostic string
			if count == 0 {
				ctx, cancel := context.WithCancel(context.Background())
				cancel()
				var outBuf, diagBuf bytes.Buffer
				if err := Follow(ctx, file, root, "exact-session", false, &outBuf, &diagBuf); !errors.Is(err, context.Canceled) {
					t.Fatalf("Follow: %v", err)
				}
				out, diagnostic = outBuf.String(), diagBuf.String()
			} else {
				out, diagnostic = followUntil(t, file, root, fmt.Sprintf("Activity %d\n", count-1))
			}
			skipped := 0
			if count > HistoryLines {
				skipped = count - HistoryLines
			}
			if strings.Contains(out, "PARTIAL") || diagnostic != "" {
				t.Fatalf("%s %s", out, diagnostic)
			}
			if strings.Contains(out, "skipped") != (skipped > 0) {
				t.Fatal(out)
			}
			if skipped > 0 && !strings.Contains(out, fmt.Sprintf("[showing recent session activity; skipped %d lines]", skipped)) {
				t.Fatal(out)
			}
			for i := 0; i < count; i++ {
				present := strings.Contains(out, fmt.Sprintf("Activity %d\n", i))
				if present != (i >= skipped) {
					t.Fatalf("record %d present=%v skipped=%d", i, present, skipped)
				}
			}
		})
	}
}

func TestFollowPhysicalHiddenAndCorruptHistory(t *testing.T) {
	t.Parallel()
	var body strings.Builder
	body.WriteString(record("assistant", "OMITTED"))
	body.WriteString("bad omitted json\n")
	body.WriteString(record("system", "HIDDEN"))
	body.WriteString("{\"type\":\"unknown\"}\n")
	body.WriteString("bad visible json\n")
	for i := 0; i < 37; i++ {
		body.WriteString(record("assistant", fmt.Sprintf("Visible %d", i)))
	}
	file, root := session(t, body.String())
	out, diagnostic := followUntil(t, file, root, "Visible 36")
	if !strings.Contains(out, "[showing recent session activity; skipped 2 lines]") ||
		strings.Contains(out, "OMITTED") ||
		strings.Contains(out, "HIDDEN") ||
		!strings.Contains(diagnostic, "malformed session record at line 6") ||
		strings.Contains(diagnostic, "at line 3") {
		t.Fatalf("%s\n%s", out, diagnostic)
	}
}

func TestDecodeRejectsCorruptionWithoutDiscardingNextRecord(t *testing.T) {
	t.Parallel()
	for _, bad := range []string{"{", "{} {}", "null true", string([]byte{0xff}), ""} {
		t.Run(fmt.Sprintf("%q", bad), func(t *testing.T) {
			t.Parallel()
			file, root := session(t, bad+"\n"+record("assistant", "survives"))
			out, diagnostic := followUntil(t, file, root, "survives")
			if !strings.Contains(out, "survives") || diagnostic != "tasks tail: skipping malformed session record at line 2\n" {
				t.Fatalf("%q %q", out, diagnostic)
			}
		})
	}
	t.Run("controls-and-incomplete-snapshot", func(t *testing.T) {
		t.Parallel()
		file, root := session(t, "not json\nnull\n{\"type\":\"future_type\"}\n"+record("assistant", "safe\x1b]52;c;unsafe\a\u009b31m\rsafe")+"{\"type\":")
		out, diagnostic := followUntil(t, file, root, "safe")
		if !strings.Contains(out, "safe") || strings.Contains(out, "{\"type\":") || !strings.Contains(diagnostic, "skipping malformed session record at line 2") {
			t.Fatalf("%q %q", out, diagnostic)
		}
		for _, r := range out {
			if r < 32 && r != '\n' && r != '\t' || r >= 127 && r <= 159 {
				t.Fatalf("unsafe rune %U", r)
			}
		}
	})
}

func TestHeaderRequiresExactOwnerAndID(t *testing.T) {
	t.Parallel()
	root := t.TempDir()
	other := t.TempDir()
	for _, header := range []map[string]any{
		{"type": "session", "id": "wrong", "cwd": root},
		{"type": "session", "id": "exact-session", "cwd": other},
		{"type": "session", "id": "exact-session", "cwd": "relative"},
		{"type": "other", "id": "exact-session", "cwd": root},
	} {
		data, _ := json.Marshal(header)
		if err := ValidateHeader(data, root, "exact-session"); err == nil {
			t.Fatal(header)
		}
	}
	for _, input := range []string{
		"null",
		"[]",
		"{}",
		`{"type":"session","id":1,"cwd":"relative"}`,
		`{"type":"session","id":"","cwd":"/"}`,
		"{} {}",
	} {
		if err := ValidateHeader([]byte(input), root, ""); err == nil {
			t.Fatalf("accepted %s", input)
		}
	}
	valid, _ := json.Marshal(map[string]any{"type": "session", "id": "saved", "cwd": root})
	if err := ValidateHeader(valid, root, "saved"); err != nil {
		t.Fatal(err)
	}
}

func TestRendererSafetyVisibilityAndPreview(t *testing.T) {
	t.Parallel()
	renderer := Renderer{}
	for _, value := range []any{
		nil,
		[]any{},
		map[string]any{"type": "message", "message": map[string]any{"role": "system", "content": "secret"}},
		map[string]any{"type": "custom", "data": "HIDDEN STATE"},
		map[string]any{"type": "custom_message", "display": false, "content": "secret"},
	} {
		if got := renderer.Entry(value); got != "" {
			t.Fatal(got)
		}
	}
	entry := map[string]any{"type": "message", "timestamp": "now", "message": map[string]any{"role": "assistant", "content": []any{
		map[string]any{"type": "thinking", "thinking": "visible thought"},
		map[string]any{"type": "text", "text": "\x1b[2J**bold**\x00\u009b"},
		map[string]any{"type": "toolCall", "name": "bash", "id": "raw-id", "arguments": map[string]any{"command": "npm run check", "timeout": 60}},
		map[string]any{"type": "toolCall", "name": "read", "arguments": map[string]any{"path": "src/main.ts", "offset": 42}},
		map[string]any{"type": "toolCall", "name": "edit", "arguments": map[string]any{"path": "a\nb", "edits": []any{map[string]any{"oldText": "old", "newText": "new"}, map[string]any{"oldText": "a", "newText": "b"}}}},
		map[string]any{"type": "toolCall", "name": "unknown", "arguments": map[string]any{"custom": "payload"}},
		map[string]any{"type": "image", "data": "HIDDEN BASE64"},
	}}}
	got := renderer.Entry(entry)
	for _, want := range []string{
		"[assistant] now",
		"[thinking]\nvisible thought",
		"**bold**",
		"[tool bash → npm run check]",
		"[tool read → src/main.ts]",
		"[tool edit → a b (2 edits)]",
		"[tool unknown → custom]",
		"[image]",
	} {
		if !strings.Contains(got, want) {
			t.Fatalf("missing %q in %s", want, got)
		}
	}
	for _, hidden := range []string{"raw-id", "\"timeout\"", "\"oldText\"", "HIDDEN BASE64"} {
		if strings.Contains(got, hidden) {
			t.Fatalf("leaked %s in %s", hidden, got)
		}
	}
	if strings.ContainsAny(got, "\x1b\x00\u009b") {
		t.Fatal("session controls escaped sanitizer")
	}

	linePreview := renderer.Entry(map[string]any{"type": "message", "message": map[string]any{"role": "toolResult", "toolName": "bash", "toolCallId": "raw-id", "content": "one\ntwo\nthree\nfour\nfive"}})
	if !strings.Contains(linePreview, "[result bash: ok]\none\ntwo\nthree\n[… 10 characters omitted]") || strings.Contains(linePreview, "four") || strings.Contains(linePreview, "raw-id") {
		t.Fatal(linePreview)
	}
	charPreview := renderer.Entry(map[string]any{"type": "message", "message": map[string]any{"role": "toolResult", "toolName": "read", "content": strings.Repeat("x", 350)}})
	if !strings.Contains(charPreview, "[… 50 characters omitted]") {
		t.Fatal(charPreview)
	}
	long := strings.Repeat("雪", 400) + "\nfour\nfive\nsix"
	result := map[string]any{"type": "message", "message": map[string]any{"role": "toolResult", "toolName": "bash", "toolCallId": "id", "content": long}}
	got = renderer.Entry(result)
	if !strings.Contains(got, "characters omitted") || strings.Contains(got, "six") {
		t.Fatal(got)
	}
	diagnostic := strings.Repeat("failure context\n", 30) + "LAST DIAGNOSTIC"
	result["message"].(map[string]any)["content"] = diagnostic
	result["message"].(map[string]any)["isError"] = true
	got = renderer.Entry(result)
	if !strings.Contains(got, "[result bash: ERROR]") || !strings.Contains(got, diagnostic) || strings.Contains(got, "omitted") {
		t.Fatal(got)
	}
	bashErr := renderer.Entry(map[string]any{"type": "message", "message": map[string]any{"role": "bashExecution", "command": "false", "exitCode": 1, "output": diagnostic}})
	if !strings.Contains(bashErr, "[bash: ERROR, exit 1] false") || !strings.Contains(bashErr, diagnostic) {
		t.Fatal(bashErr)
	}
	color := Renderer{Color: true}
	if got := color.Entry(entry); !strings.Contains(got, "\x1b[1m**bold**\x1b[0m") {
		t.Fatal(got)
	}

	// Preview edge cases: exact boundaries, trailing newline, multi-byte runes, color footer, and many lines.
	for _, tc := range []struct {
		name  string
		color bool
		text  string
		want  string
	}{
		{"three-lines-exact", false, "a\nb\nc", "a\nb\nc"},
		{"three-lines-trailing-newline", false, "a\nb\nc\n", "a\nb\nc\n[… 1 characters omitted]"},
		{"three-hundred-multibyte", false, strings.Repeat("雪", 300), strings.Repeat("雪", 300)},
		{"three-hundred-one-multibyte", false, strings.Repeat("雪", 301), strings.Repeat("雪", 300) + "\n[… 1 characters omitted]"},
		{"color-footer", true, "a\nb\nc\nd", "a\nb\nc\x1b[2m\n[… 2 characters omitted]\x1b[0m"},
		{"strip-full-ansi-before-count", true, "\x1b[2;35m[thinking]\x1b[0m\nline2\nline3\nline4", "[thinking]\nline2\nline3\x1b[2m\n[… 6 characters omitted]\x1b[0m"},
		{"many-lines", false, "l1\nl2\nl3" + strings.Repeat("\nmore", 5000), "l1\nl2\nl3\n[… 25000 characters omitted]"},
	} {
		t.Run("preview-"+tc.name, func(t *testing.T) {
			r := Renderer{Color: tc.color}
			if got := r.preview(tc.text); got != tc.want {
				t.Fatalf("preview = %q, want %q", got, tc.want)
			}
		})
	}
}

func assertBalancedANSI(t *testing.T, rendered string) {
	t.Helper()
	open := false
	for i := 0; i < len(rendered); i++ {
		if rendered[i] != 0x1b {
			continue
		}
		if i+1 >= len(rendered) || rendered[i+1] != '[' {
			t.Fatalf("broken ANSI escape at offset %d in %q", i, rendered)
		}
		j := i + 2
		for j < len(rendered) && ((rendered[j] >= '0' && rendered[j] <= '9') || rendered[j] == ';') {
			j++
		}
		if j == i+2 || j >= len(rendered) || rendered[j] != 'm' {
			t.Fatalf("unterminated ANSI escape at offset %d in %q", i, rendered)
		}
		code := rendered[i+2 : j]
		if code == "0" {
			if !open {
				t.Fatalf("unexpected ANSI reset at offset %d in %q", i, rendered)
			}
			open = false
		} else {
			if open {
				t.Fatalf("nested/unclosed ANSI escape before offset %d in %q", i, rendered)
			}
			open = true
		}
		i = j
	}
	if open {
		t.Fatalf("unclosed ANSI escape in %q", rendered)
	}
}

func TestRendererColorToolResultPreviewNoBrokenANSI(t *testing.T) {
	t.Parallel()
	color := Renderer{Color: true}
	plain := Renderer{Color: false}
	cases := []struct {
		name      string
		content   []any
		truncated bool
	}{
		{
			name: "thinking-short",
			content: []any{
				map[string]any{"type": "thinking", "thinking": "visible thought"},
			},
		},
		{
			name: "toolCall-short",
			content: []any{
				map[string]any{"type": "toolCall", "name": "bash", "arguments": map[string]any{"command": "echo hi"}},
			},
		},
		{
			name:      "thinking-mid-escape",
			truncated: true,
			content: []any{
				map[string]any{"type": "text", "text": strings.Repeat("a", 295)},
				map[string]any{"type": "thinking", "thinking": strings.Repeat("t", 40)},
			},
		},
		{
			name:      "thinking-unclosed-reset",
			truncated: true,
			content: []any{
				map[string]any{"type": "text", "text": strings.Repeat("a", 285)},
				map[string]any{"type": "thinking", "thinking": strings.Repeat("t", 40)},
			},
		},
		{
			name:      "toolCall-mid-escape",
			truncated: true,
			content: []any{
				map[string]any{"type": "text", "text": strings.Repeat("a", 295)},
				map[string]any{"type": "toolCall", "name": "bash", "arguments": map[string]any{"command": "echo hi"}},
			},
		},
		{
			name:      "toolCall-unclosed-reset",
			truncated: true,
			content: []any{
				map[string]any{"type": "toolCall", "name": strings.Repeat("n", 300), "arguments": map[string]any{"command": "echo hi"}},
			},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			entry := map[string]any{
				"type": "message",
				"message": map[string]any{
					"role":     "toolResult",
					"toolName": "nested",
					"content":  tc.content,
				},
			}
			got := color.Entry(entry)
			wantPlain := plain.Entry(entry)
			assertBalancedANSI(t, got)
			if stripped := terminal.Plain(got); stripped != wantPlain {
				t.Fatalf("Plain(color.Entry) = %q, want %q", stripped, wantPlain)
			}
			wantHeading := "\x1b[32m[result nested: ok]\x1b[0m\n"
			if !strings.HasPrefix(got, wantHeading) {
				t.Fatalf("missing colored heading in %q", got)
			}
			body := strings.TrimPrefix(got, wantHeading)
			if tc.truncated {
				if !strings.Contains(got, "\x1b[2m\n[… ") || !strings.HasSuffix(got, " characters omitted]\x1b[0m") {
					t.Fatalf("missing colored truncation footer in %q", got)
				}
				footerStart := strings.LastIndex(body, "\x1b[2m\n[… ")
				body = body[:footerStart]
			}
			if strings.ContainsRune(body, '\x1b') {
				t.Fatalf("preview body retained raw ESC byte: %q", body)
			}
			for _, fragment := range []string{"[2;35m", "[1;33m", "[0m"} {
				if strings.Contains(body, fragment) {
					t.Fatalf("preview body leaked CSI fragment %q: %q", fragment, body)
				}
			}
		})
	}
}

func TestRendererRecordMatrix(t *testing.T) {
	t.Parallel()
	cases := []struct{ input, want string }{
		{`{"type":"message","message":{"role":"user","content":"literal **text**"}}`, "[user]\nliteral **text**"},
		{`{"type":"message","message":{"role":"assistant","content":"partial","stopReason":"error"}}`, "[assistant]\npartial\n[ERROR]"},
		{`{"type":"message","message":{"role":"assistant","content":"partial","stopReason":"aborted"}}`, "[assistant]\npartial\n[ABORTED]"},
		{`{"type":"message","message":{"role":"assistant","errorMessage":"provider failed"}}`, "[assistant]\n\n[ERROR] provider failed"},
		{`{"type":"message","message":{"role":"custom","customType":"notice","content":"shown"}}`, "[extension notice]\nshown"},
		{`{"type":"custom_message","display":true,"customType":"notice","content":"Visible extension"}`, "[extension notice]\nVisible extension"},
		{`{"type":"compaction","summary":"compact"}`, "[compaction]\ncompact"},
		{`{"type":"branch_summary","summary":"branch"}`, "[branch_summary]\nbranch"},
		{`{"type":"model_change","provider":"vendor","modelId":"model"}`, "[model] vendor/model"},
		{`{"type":"thinking_level_change","thinkingLevel":"high"}`, "[thinking level] high"},
		{`{"type":"message","message":{"role":"bashExecution","command":"true","exitCode":0.0,"output":"ok"}}`, "[bash: exit 0.0] true\nok"},
		{`{"type":"message","message":{"role":"bashExecution","command":"false","exitCode":1,"output":"failure"}}`, "[bash: ERROR, exit 1] false\nfailure"},
		{`{"type":"message","message":{"role":"bashExecution","command":"sleep","exitCode":0,"cancelled":true,"output":"cancelled"}}`, "[bash: ERROR, exit 0] sleep\ncancelled"},
		{`{"type":"message","timestamp":"outer","message":{"role":"assistant","timestamp":"inner","content":"text"}}`, "[assistant] outer\ntext"},
		{`{"type":"message","message":{"role":"assistant","timestamp":"inner","content":"text"}}`, "[assistant] inner\ntext"},
	}
	for _, test := range cases {
		entry, err := decode([]byte(test.input))
		if err != nil {
			t.Fatal(err)
		}
		if got := (Renderer{}).Entry(entry); got != test.want {
			t.Fatalf("%s: %q != %q", test.input, got, test.want)
		}
	}
}

func TestRendererFalsyTimestampsOmitted(t *testing.T) {
	t.Parallel()
	falsyJSON := []string{`""`, `0`, `0.0`, `false`, `null`, `[]`, `{}`}
	records := []struct {
		name      string
		template  string
		wantPlain string
		wantColor string
	}{
		{
			name:      "model_change",
			template:  `{"type":"model_change","timestamp":%s,"provider":"vendor","modelId":"model"}`,
			wantPlain: "[model] vendor/model",
			wantColor: "\x1b[2m[model]\x1b[0m vendor/model",
		},
		{
			name:      "compaction",
			template:  `{"type":"compaction","timestamp":%s,"summary":"compact"}`,
			wantPlain: "[compaction]\ncompact",
			wantColor: "\x1b[1;36m[compaction]\x1b[0m\ncompact",
		},
		{
			name:      "branch_summary",
			template:  `{"type":"branch_summary","timestamp":%s,"summary":"branch"}`,
			wantPlain: "[branch_summary]\nbranch",
			wantColor: "\x1b[1;36m[branch_summary]\x1b[0m\nbranch",
		},
		{
			name:      "thinking_level_change",
			template:  `{"type":"thinking_level_change","timestamp":%s,"thinkingLevel":"high"}`,
			wantPlain: "[thinking level] high",
			wantColor: "\x1b[2m[thinking level]\x1b[0m high",
		},
		{
			name:      "message-falsy-outer-no-inner",
			template:  `{"type":"message","timestamp":%s,"message":{"role":"assistant","content":"text"}}`,
			wantPlain: "[assistant]\ntext",
			wantColor: "\x1b[1;36m[assistant]\x1b[0m\ntext",
		},
		{
			name:      "message-falsy-inner",
			template:  `{"type":"message","message":{"role":"assistant","timestamp":%s,"content":"text"}}`,
			wantPlain: "[assistant]\ntext",
			wantColor: "\x1b[1;36m[assistant]\x1b[0m\ntext",
		},
	}
	for _, rec := range records {
		for _, ts := range falsyJSON {
			input := fmt.Sprintf(rec.template, ts)
			entry, err := decode([]byte(input))
			if err != nil {
				t.Fatalf("%s (%s): %v", rec.name, ts, err)
			}
			if got := (Renderer{Color: false}).Entry(entry); got != rec.wantPlain {
				t.Fatalf("%s (%s) plain = %q, want %q", rec.name, ts, got, rec.wantPlain)
			}
			gotColor := (Renderer{Color: true}).Entry(entry)
			assertBalancedANSI(t, gotColor)
			if gotColor != rec.wantColor {
				t.Fatalf("%s (%s) color = %q, want %q", rec.name, ts, gotColor, rec.wantColor)
			}
		}
	}

	// Go-constructed maps with int(0), float64(0), "", and control-only timestamps.
	for _, ts := range []any{"", 0, int64(0), float64(0), "\x00"} {
		entry := map[string]any{
			"type":      "model_change",
			"timestamp": ts,
			"provider":  "vendor",
			"modelId":   "model",
		}
		if got := (Renderer{Color: false}).Entry(entry); got != "[model] vendor/model" {
			t.Fatalf("map timestamp %#v plain = %q", ts, got)
		}
		if got := (Renderer{Color: true}).Entry(entry); got != "\x1b[2m[model]\x1b[0m vendor/model" {
			t.Fatalf("map timestamp %#v color = %q", ts, got)
		}
	}

	// Falsy outer timestamp falls back to truthy inner message timestamp.
	for _, ts := range []string{`""`, `0`} {
		input := fmt.Sprintf(`{"type":"message","timestamp":%s,"message":{"role":"assistant","timestamp":"inner","content":"text"}}`, ts)
		entry, err := decode([]byte(input))
		if err != nil {
			t.Fatal(err)
		}
		if got := (Renderer{Color: false}).Entry(entry); got != "[assistant] inner\ntext" {
			t.Fatalf("fallback (%s) plain = %q", ts, got)
		}
		if got := (Renderer{Color: true}).Entry(entry); got != "\x1b[1;36m[assistant]\x1b[0m \x1b[2minner\x1b[0m\ntext" {
			t.Fatalf("fallback (%s) color = %q", ts, got)
		}
	}
}

func TestFalseDisplayValuesRemainHidden(t *testing.T) {
	t.Parallel()
	for _, value := range []string{"false", "null", `""`, "0", "0.0", "-0", "0e5", "[]", "{}"} {
		for _, kind := range []string{"custom_message", "message"} {
			input := fmt.Sprintf(`{"type":"custom_message","display":%s,"content":"secret"}`, value)
			if kind == "message" {
				input = fmt.Sprintf(`{"type":"message","message":{"role":"custom","display":%s,"content":"secret"}}`, value)
			}
			entry, err := decode([]byte(input))
			if err != nil {
				t.Fatal(err)
			}
			if got := (Renderer{}).Entry(entry); got != "" {
				t.Fatalf("%s: %q", input, got)
			}
		}
	}
}

func TestFollowHandlesLinesLargerThanScanBuffer(t *testing.T) {
	t.Parallel()
	// Exercise lines that span multiple 64 KiB bufio reads in the skipped
	// prefix, inside the retained window, and as a trailing partial line of
	// exact and non-exact buffer multiples.
	const oversize = 70 * 1024
	bigPayload := strings.Repeat("x", oversize)

	for _, tc := range []struct {
		name     string
		trailing string
	}{
		{"none", ""},
		{"exact-buffer", strings.Repeat("p", scanBufferSize)}, // exact buffer-sized partial line without '\n'
		{"oversize", strings.Repeat("q", oversize)},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Parallel()
			var body strings.Builder
			// 5 skipped lines, including an oversized line.
			body.WriteString(record("assistant", "skip-0"))
			body.WriteString(record("assistant", "skip-big "+bigPayload))
			for range 3 {
				body.WriteString(record("assistant", "skip-more"))
			}
			// 40 retained lines: include a malformed line and an oversized line.
			body.WriteString(record("assistant", "keep-0"))
			body.WriteString("malformed\n")
			body.WriteString(record("assistant", "keep-big "+bigPayload))
			for i := 3; i < HistoryLines-1; i++ {
				body.WriteString(record("assistant", "keep-mid"))
			}
			body.WriteString(record("assistant", "keep-last"))
			body.WriteString(tc.trailing)

			file, root := session(t, body.String())
			got, diagnostic := followUntil(t, file, root, "keep-last")
			if !strings.Contains(got, "[showing recent session activity; skipped 5 lines]") {
				t.Fatalf("missing skipped banner:\n%s", got)
			}
			if strings.Contains(got, "skip-0") || strings.Contains(got, "skip-big") {
				t.Fatalf("emitted skipped line")
			}
			if !strings.Contains(got, "keep-0") || !strings.Contains(got, "keep-big") || !strings.Contains(got, "keep-last") {
				t.Fatalf("missing retained lines")
			}
			// Line 1 = header, lines 2..6 = 5 skipped, line 7 = keep-0, line 8 = malformed.
			if diagnostic != "tasks tail: skipping malformed session record at line 8\n" {
				t.Fatalf("diagnostic: %q", diagnostic)
			}
		})
	}

	t.Run("split-oversize-partial-then-normal", func(t *testing.T) {
		t.Parallel()
		fullBig := record("assistant", "split-big "+bigPayload)
		splitAt := len(fullBig) / 2
		file, root := session(t, record("assistant", "before-split")+fullBig[:splitAt])
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()
		appended := false
		writer := &callbackWriter{callback: func(data []byte) {
			switch {
			case bytes.Contains(data, []byte("after-split")):
				cancel()
			case !appended && bytes.Contains(data, []byte("before-split")):
				appended = true
				f, err := os.OpenFile(file.Name(), os.O_WRONLY|os.O_APPEND, 0600)
				if err != nil {
					t.Fatal(err)
				}
				defer f.Close()
				if _, err := f.WriteString(fullBig[splitAt:] + record("assistant", "after-split")); err != nil {
					t.Fatal(err)
				}
			}
		}}
		var diagnostic bytes.Buffer
		err := Follow(ctx, file, root, "exact-session", false, writer, &diagnostic)
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("Follow: %v", err)
		}
		got := writer.buffer.String()
		if !strings.Contains(got, "split-big "+bigPayload) || !strings.Contains(got, "after-split") || diagnostic.Len() != 0 {
			t.Fatalf("got len=%d diagnostic=%q", len(got), diagnostic.String())
		}
	})
}

func TestNextFollowWait(t *testing.T) {
	t.Parallel()
	cases := []struct {
		current time.Duration
		hadData bool
		want    time.Duration
	}{
		{0, false, 100 * time.Millisecond},
		{100 * time.Millisecond, false, 200 * time.Millisecond},
		{200 * time.Millisecond, false, 400 * time.Millisecond},
		{400 * time.Millisecond, false, 800 * time.Millisecond},
		{800 * time.Millisecond, false, time.Second},
		{time.Second, false, time.Second},
		{time.Second, true, 100 * time.Millisecond},
		{400 * time.Millisecond, true, 100 * time.Millisecond},
	}
	for _, tc := range cases {
		if got := nextFollowWait(tc.current, tc.hadData); got != tc.want {
			t.Errorf("nextFollowWait(%v, %v) = %v, want %v", tc.current, tc.hadData, got, tc.want)
		}
	}
}

func BenchmarkFollowInitialScan(b *testing.B) {
	var body strings.Builder
	payload := strings.Repeat("a", 200)
	for range 5000 {
		body.WriteString(record("assistant", payload))
	}
	body.WriteString(record("assistant", "END-MARKER"))
	directory := b.TempDir()
	header, _ := json.Marshal(map[string]any{"type": "session", "id": "exact-session", "cwd": directory})
	path := filepath.Join(directory, "session.jsonl")
	if err := os.WriteFile(path, append(append(header, '\n'), []byte(body.String())...), 0600); err != nil {
		b.Fatal(err)
	}
	file, err := os.Open(path)
	if err != nil {
		b.Fatal(err)
	}
	defer file.Close()

	b.ResetTimer()
	for b.Loop() {
		if _, err := file.Seek(0, io.SeekStart); err != nil {
			b.Fatal(err)
		}
		ctx, cancel := context.WithCancel(context.Background())
		writer := &callbackWriter{callback: func(data []byte) {
			if bytes.Contains(data, []byte("END-MARKER")) {
				cancel()
			}
		}}
		err := Follow(ctx, file, directory, "exact-session", false, writer, io.Discard)
		cancel()
		if !errors.Is(err, context.Canceled) {
			b.Fatalf("Follow: %v", err)
		}
	}
}
