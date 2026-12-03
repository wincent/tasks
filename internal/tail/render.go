// Package tail renders persisted Pi activity without starting or resuming Pi.
package tail

import (
	"encoding/json"
	"fmt"
	"regexp"
	"sort"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/wincent/tasks/internal/terminal"
)

const historyLines = 40

type renderer struct{ color bool }

func Safe(value any) string {
	var text string
	switch v := value.(type) {
	case nil:
		return ""
	case string:
		text = v
	default:
		text = fmt.Sprint(v)
	}
	return strings.Map(func(r rune) rune {
		if r == '\n' || r == '\t' || (r >= 32 && (r < 127 || r > 159)) {
			return r
		}
		return -1
	}, text)
}
func (r renderer) paintSafe(text, code string) string {
	if r.color {
		return "\x1b[" + code + "m" + text + "\x1b[0m"
	}
	return text
}
func (r renderer) paint(value any, code string) string {
	return r.paintSafe(Safe(value), code)
}
func (r renderer) heading(label, code string) string { return r.paint("["+label+"]", code) }

var markdownHeading = regexp.MustCompile(`^#{1,6} `)
var markdownInline = regexp.MustCompile("(`[^`\n]+`|\\*\\*[^*\n]+\\*\\*)")

func (r renderer) markdown(value any) string {
	text := Safe(value)
	if !r.color {
		return text
	}
	lines := strings.Split(text, "\n")
	fenced := false
	for i, line := range lines {
		if strings.HasPrefix(strings.TrimLeftFunc(line, unicode.IsSpace), "```") || strings.HasPrefix(strings.TrimLeftFunc(line, unicode.IsSpace), "~~~") {
			fenced = !fenced
			lines[i] = r.paintSafe(line, "2")
		} else if fenced {
			lines[i] = r.paintSafe(line, "36")
		} else if markdownHeading.MatchString(line) {
			lines[i] = r.paintSafe(line, "1;36")
		} else {
			lines[i] = markdownInline.ReplaceAllStringFunc(line, func(match string) string {
				code := "1"
				if strings.HasPrefix(match, "`") {
					code = "36"
				}
				return r.paintSafe(match, code)
			})
		}
	}
	return strings.Join(lines, "\n")
}
func (r renderer) preview(text string) string {
	if strings.IndexByte(text, 0x1b) >= 0 {
		text = terminal.Plain(text)
	}
	lines := strings.SplitN(text, "\n", 4)
	truncated := len(lines) > 3
	if truncated {
		lines = lines[:3]
	}
	joined := strings.Join(lines, "\n")
	preview := joined
	previewRunes := 0
	for i := range joined {
		if previewRunes == 300 {
			preview = joined[:i]
			truncated = true
			break
		}
		previewRunes++
	}
	if !truncated {
		return preview
	}
	omitted := utf8.RuneCountInString(text) - previewRunes
	if omitted > 0 {
		return preview + r.paintSafe(fmt.Sprintf("\n[… %d characters omitted]", omitted), "2")
	}
	return preview
}
func value(object map[string]any, key, fallback string) string {
	if v, ok := object[key]; ok {
		return Safe(v)
	}
	return fallback
}
func (r renderer) tool(block map[string]any) string {
	name := value(block, "name", "?")
	arguments := block["arguments"]
	if arguments == nil {
		arguments = map[string]any{}
	}
	detail := ""
	if args, ok := arguments.(map[string]any); ok {
		for _, key := range []string{"command", "path", "file_path", "query", "url", "task", "description", "code"} {
			if text := Safe(args[key]); text != "" {
				detail = strings.Join(strings.Fields(text), " ")
				break
			}
		}
		if edits, ok := args["edits"].([]any); ok {
			detail += fmt.Sprintf(" (%d edits)", len(edits))
		}
		if detail == "" && len(args) > 0 {
			keys := []string{}
			for key := range args {
				keys = append(keys, Safe(key))
			}
			sort.Strings(keys)
			detail = strings.Join(keys, ", ")
		}
	} else {
		detail = strings.Join(strings.Fields(Safe(arguments)), " ")
	}
	if chars := []rune(detail); len(chars) > 160 {
		detail = string(chars[:159]) + "…"
	}
	suffix := ""
	if detail != "" {
		suffix = " → " + detail
	}
	return r.heading("tool "+name+suffix, "1;33")
}
func (r renderer) content(content any, markdown bool) string {
	render := Safe
	if markdown {
		render = r.markdown
	}
	if text, ok := content.(string); ok {
		return render(text)
	}
	parts := []string{}
	if blocks, ok := content.([]any); ok {
		for _, entry := range blocks {
			block, ok := entry.(map[string]any)
			if !ok {
				continue
			}
			switch block["type"] {
			case "text":
				parts = append(parts, render(block["text"]))
			case "thinking":
				parts = append(parts, r.heading("thinking", "2;35")+"\n"+Safe(block["thinking"]))
			case "toolCall":
				parts = append(parts, r.tool(block))
			case "image":
				parts = append(parts, "[image]")
			}
		}
	}
	return strings.Join(parts, "\n\n")
}
func truth(value any) bool {
	switch v := value.(type) {
	case nil:
		return false
	case bool:
		return v
	case string:
		return v != ""
	case int:
		return v != 0
	case int64:
		return v != 0
	case float64:
		return v != 0
	case json.Number:
		n, err := v.Float64()
		return err != nil || n != 0
	case []any:
		return len(v) != 0
	case map[string]any:
		return len(v) != 0
	default:
		return true
	}
}
func displayed(entry map[string]any) bool { v, ok := entry["display"]; return !ok || truth(v) }
func (r renderer) body(entry map[string]any) string {
	switch entry["type"] {
	case "message":
		message, ok := entry["message"].(map[string]any)
		if !ok {
			return ""
		}
		role, _ := message["role"].(string)
		switch role {
		case "user", "assistant", "toolResult", "custom":
			if role == "custom" && !displayed(message) {
				return ""
			}
			label, code := role, "1;36"
			if role == "user" {
				code = "1;32"
			}
			content := r.content(message["content"], role == "assistant")
			if role == "toolResult" {
				failed := truth(message["isError"])
				status := "ok"
				code = "32"
				if failed {
					status = "ERROR"
					code = "1;31"
				}
				label = "result " + value(message, "toolName", "?") + ": " + status
				if !failed {
					content = r.preview(content)
				}
			} else if role == "custom" {
				label = "extension " + value(message, "customType", "?")
			}
			if truth(message["errorMessage"]) {
				content += "\n" + r.heading("ERROR", "1;31") + " " + Safe(message["errorMessage"])
			} else if role == "assistant" && (message["stopReason"] == "error" || message["stopReason"] == "aborted") {
				content += "\n" + r.heading(strings.ToUpper(message["stopReason"].(string)), "1;31")
			}
			return r.heading(label, code) + "\n" + content
		case "bashExecution":
			failed := truth(message["exitCode"]) || truth(message["cancelled"])
			label := "bash: "
			code := "32"
			if failed {
				label += "ERROR, "
				code = "1;31"
			}
			label += "exit " + value(message, "exitCode", "?")
			output := Safe(message["output"])
			if !failed {
				output = r.preview(output)
			}
			return r.heading(label, code) + " " + Safe(message["command"]) + "\n" + output
		}
	case "compaction", "branch_summary":
		return r.heading(entry["type"].(string), "1;36") + "\n" + Safe(entry["summary"])
	case "model_change":
		return r.heading("model", "2") + " " + value(entry, "provider", "?") + "/" + value(entry, "modelId", "?")
	case "thinking_level_change":
		return r.heading("thinking level", "2") + " " + value(entry, "thinkingLevel", "?")
	case "custom_message":
		if displayed(entry) {
			return r.heading("extension "+value(entry, "customType", "?"), "1;36") + "\n" + r.content(entry["content"], false)
		}
	}
	return ""
}
func (r renderer) entry(value any) string {
	entry, ok := value.(map[string]any)
	if !ok {
		return ""
	}
	body := r.body(entry)
	if body == "" {
		return ""
	}
	timestamp := entry["timestamp"]
	if !truth(timestamp) {
		if message, ok := entry["message"].(map[string]any); ok {
			timestamp = message["timestamp"]
		}
	}
	if truth(timestamp) {
		if rendered := Safe(timestamp); rendered != "" {
			heading, rest, ok := strings.Cut(body, "\n")
			body = heading + " " + r.paintSafe(rendered, "2")
			if ok {
				body += "\n" + rest
			}
		}
	}
	return strings.TrimRightFunc(body, unicode.IsSpace)
}
