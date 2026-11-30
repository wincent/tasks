package cli

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"strings"

	"github.com/wincent/tasks/internal/tail"
)

const attentionLabel = "Needs attention:"

func needsAttention(summary string) bool {
	return len(summary) >= len(attentionLabel) && strings.EqualFold(summary[:len(attentionLabel)], attentionLabel)
}

var (
	piEventToolStart  = []byte(`"tool_execution_start"`)
	piEventToolEnd    = []byte(`"tool_execution_end"`)
	piEventMessageEnd = []byte(`"message_end"`)
)

const (
	piProgressMaxLine   = 1024 * 1024
	piProgressRetainCap = 64 * 1024
)

func mayMatchPiProgressEvent(line []byte) bool {
	return bytes.Contains(line, piEventToolStart) ||
		bytes.Contains(line, piEventToolEnd) ||
		bytes.Contains(line, piEventMessageEnd)
}

// Pi's JSON mode streams native events instead of waiting until the final
// response. Display compact progress and keep the exact transcript on disk.
type piProgress struct {
	out              io.Writer
	env              []string
	pending          []byte
	skip             bool
	summary, failure string
	unmarshals       int
}

func (p *piProgress) Write(data []byte) (int, error) {
	length := len(data)
	for len(data) > 0 {
		line, rest, end := bytes.Cut(data, []byte{'\n'})
		if len(p.pending)+len(line) > piProgressMaxLine {
			p.skip = true
			p.pending = nil
		}
		if !p.skip {
			if end && len(p.pending) == 0 {
				if err := p.event(line); err != nil {
					return 0, err
				}
				data = rest
				continue
			}
			p.pending = append(p.pending, line...)
		}
		if end {
			if !p.skip {
				if err := p.event(p.pending); err != nil {
					return 0, err
				}
			}
			if cap(p.pending) > piProgressRetainCap {
				p.pending = nil
			} else {
				p.pending = p.pending[:0]
			}
			p.skip = false
		}
		data = rest
	}
	return length, nil
}

func shortResult(s string) string {
	r := []rune(tail.Safe(strings.TrimSpace(s)))
	if len(r) > 1200 {
		return string(r[:1200]) + "\n(See the session for the rest.)"
	}
	return string(r)
}

func (p *piProgress) event(line []byte) error {
	if !mayMatchPiProgressEvent(line) {
		return nil
	}
	p.unmarshals++
	var e struct {
		Type     string `json:"type"`
		ToolName string `json:"toolName"`
		IsError  bool   `json:"isError"`
		Message  struct {
			Role       string                        `json:"role"`
			StopReason string                        `json:"stopReason"`
			Error      string                        `json:"errorMessage"`
			Content    []struct{ Type, Text string } `json:"content"`
		} `json:"message"`
	}
	if err := json.Unmarshal(line, &e); err != nil {
		return nil
	}
	var output string
	var attention bool
	switch e.Type {
	case "tool_execution_start":
		output = "Running " + e.ToolName + "..."
	case "tool_execution_end":
		if e.IsError {
			output = e.ToolName + " reported an error (see `tasks tail`)."
		}
	case "message_end":
		if e.Message.Role != "assistant" {
			break
		}
		p.failure = ""
		switch e.Message.StopReason {
		case "error", "aborted", "length":
			p.failure = e.Message.Error
			if p.failure == "" {
				p.failure = "Pi stopped: " + e.Message.StopReason
			}
		}
		var text []string
		for _, c := range e.Message.Content {
			if c.Type == "text" {
				text = append(text, c.Text)
			}
		}
		output = strings.TrimSpace(strings.Join(text, "\n"))
		p.summary = output
		attention = needsAttention(output)
	}
	if output != "" {
		output = tail.Safe(output)
		if attention {
			label := output[:len(attentionLabel)]
			output = (IO{Env: p.env}).presentation(p.out).paint(label, "1;4") + output[len(label):]
		}
		_, err := fmt.Fprintln(p.out, output)
		return err
	}
	return nil
}
