package terminal

import (
	"strings"
	"unicode"
)

// Plain removes terminal controls, including 7-bit and 8-bit CSI/OSC/DCS/APC/PM/SOS
// sequences and incomplete escape sequences. Newlines and tabs remain usable in
// redirected diagnostics.
func Plain(text string) string {
	first := 0
	for ; first < len(text); first++ {
		b := text[first]
		if (b < 0x20 || b >= 0x7f) && b != '\n' && b != '\t' {
			break
		}
	}
	if first == len(text) {
		return text
	}

	var out strings.Builder
	out.Grow(len(text))
	out.WriteString(text[:first])
	state := byte(0)
	for _, r := range strings.ToValidUTF8(text[first:], "�") {
		switch state {
		case 1:
			switch r {
			case 27:
				state = 1
			case '[', 0x9b:
				state = 2
			case ']', 'P', '^', '_', 'X', 0x90, 0x98, 0x9d, 0x9e, 0x9f:
				state = 3
			default:
				state = 0
			}
			continue
		case 2:
			switch {
			case r == 27:
				state = 1
			case r == 0x9b:
				state = 2
			case r == 0x90 || r == 0x98 || r == 0x9d || r == 0x9e || r == 0x9f:
				state = 3
			case r >= 0x40 && r <= 0x7e:
				state = 0
			}
			continue
		case 3:
			switch r {
			case 7, 0x9c:
				state = 0
			case 27:
				state = 4
			}
			continue
		case 4:
			switch r {
			case '\\', 7, 0x9c:
				state = 0
			case 27:
				state = 4
			default:
				state = 3
			}
			continue
		}
		switch r {
		case 27:
			state = 1
			continue
		case 0x9b:
			state = 2
			continue
		case 0x90, 0x98, 0x9d, 0x9e, 0x9f:
			state = 3
			continue
		}
		if r == '\n' || r == '\t' || !unicode.IsControl(r) {
			out.WriteRune(r)
		}
	}
	return out.String()
}
