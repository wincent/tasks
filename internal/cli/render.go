package cli

import (
	"context"
	"fmt"
	"io"
	"os/exec"
	"strings"
	"unicode"

	"github.com/rivo/uniseg"

	"github.com/wincent/tasks/internal/store"
	"github.com/wincent/tasks/internal/terminal"
)

func renderMarkdown(ctx context.Context, cwd, content string, raw bool, streams IO) error {
	interactive := !raw && terminal.IsTerminal(streams.Out)
	if interactive {
		content = terminal.Plain(content)
		if binary, err := streams.lookPath("glow"); err == nil {
			command := exec.CommandContext(ctx, binary, "-")
			command.Dir = cwd
			command.Env = streams.Env
			command.Stdin = strings.NewReader(content)
			command.Stdout = streams.Out
			command.Stderr = streams.Err
			err := command.Run()
			if err == nil {
				return nil
			}
			if ctx.Err() != nil {
				return ctx.Err()
			}
			errText := err.Error()
			if terminal.IsTerminal(streams.Err) {
				errText = terminal.Plain(errText)
			}
			fmt.Fprintf(streams.Err, "tasks: glow failed (%s); showing raw Markdown\n", errText)
		}
	}
	_, err := fmt.Fprint(streams.Out, content)
	return err
}

// Base presentation on the destination stream: stdout can be redirected
// while prompts and progress on stderr still go to a terminal.
type presentation struct {
	out         io.Writer
	interactive bool
	styled      bool
}

func (p presentation) inline(value string) string {
	if p.interactive {
		// Don't interpret escape sequences or control characters from task
		// titles, paths, or other data.
		return withoutControls(terminal.Plain(value))
	}
	return value
}

func (p presentation) text(value string) string {
	if p.interactive {
		return terminal.Plain(value)
	}
	return value
}

func (p presentation) paint(value, code string) string {
	value = p.inline(value)
	if p.styled && code != "" && value != "" {
		return "\x1b[" + code + "m" + value + "\x1b[0m"
	}
	return value
}

func (p presentation) label(value, icon, code string) string {
	if p.styled && icon != "" {
		return icon + " " + p.paint(value, code)
	}
	return p.paint(value, code)
}

func (p presentation) task(id, title, separator string) string {
	return p.paint(id, "4") + separator + p.paint(title, "3")
}

// printTaskHeadline fits the title around the fixed parts of a progress or
// result line. The ID and message stay visible even on very narrow terminals.
func (p presentation) printTaskHeadline(task store.Task, icon, prefix, suffix string) {
	if p.styled && icon != "" {
		prefix = icon + " " + prefix
	}
	id := p.paint(task.ID(), "4")
	title := withoutControls(terminal.Plain(task.Title))
	if p.interactive {
		if columns := terminal.Columns(p.out); columns > 0 {
			fixed := uniseg.StringWidth(terminal.Plain(prefix+id+suffix)) + len(" ()")
			title = ellipsize(title, columns-fixed)
		}
	}
	if title != "" {
		id += " (" + p.paint(title, "3") + ")"
	}
	fmt.Fprintln(p.out, prefix+id+suffix)
}

func (p presentation) printMergeConflict(task store.Task, conflict *mergeConflictError) {
	prefix := ""
	if p.styled {
		prefix = "🚫 "
	}
	fmt.Fprintf(p.out, "%s%s needs attention: %s. %s\n",
		prefix,
		task.ID(),
		p.paint(conflict.summary(), "4"),
		p.paint(conflict.instructions(), ""),
	)
}

func withoutControls(text string) string {
	return strings.Map(func(r rune) rune {
		if unicode.IsControl(r) {
			return -1
		}
		return r
	}, text)
}

func ellipsize(title string, width int) string {
	if width < 1 {
		return ""
	}
	if uniseg.StringWidth(title) <= width {
		return title
	}
	// Leave a column for the ellipsis and don't split a grapheme cluster.
	g := uniseg.NewGraphemes(title)
	used, end := 0, 0
	for g.Next() {
		used += g.Width()
		if used >= width {
			break
		}
		_, end = g.Positions()
	}
	return strings.TrimRightFunc(title[:end], unicode.IsSpace) + "…"
}

func (p presentation) status(value string) string {
	switch value {
	case "active":
		return p.paint(value, "36")
	case "blocked":
		return p.paint(value, "33")
	case "done", "merged":
		return p.paint(value, "32")
	case "closed":
		return p.paint(value, "2")
	}
	return value
}

func (p presentation) changeMarker(value string) string {
	if value == "?" {
		return p.paint(value, "34")
	}
	return p.paint(value, "31")
}

func taskResult(streams IO, action, id, title, path string) error {
	out := streams.Out
	p := streams.presentation(out)
	if !p.interactive {
		_, err := fmt.Fprintln(out, path)
		return err
	}
	icon, color := "✅", "32"
	if action == "Unchanged" {
		icon, color = "ℹ️", "36"
	}
	_, err := fmt.Fprintf(out, "%s %s %s\n",
		p.label(action+":", icon, "1;"+color), p.paint(id, "4;"+color), p.paint(title, "3;"+color))
	return err
}
