use std::io::Write;
use std::os::unix::io::AsRawFd;

pub fn is_terminal_fd(fd: i32) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

pub fn is_terminal<T: AsRawFd>(stream: &T) -> bool {
    is_terminal_fd(stream.as_raw_fd())
}

pub fn columns_fd(fd: i32) -> usize {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    if rc == 0 { ws.ws_col as usize } else { 0 }
}

pub fn color_enabled(fd: i32) -> bool {
    let no_color = std::env::var_os("NO_COLOR").is_some();
    let term_dumb = std::env::var("TERM").ok().as_deref() == Some("dumb");
    is_terminal_fd(fd) && !no_color && !term_dumb
}

/// Remove terminal controls including 7-bit and 8-bit CSI/OSC/DCS/APC/PM/SOS
/// sequences and incomplete escape sequences. Preserves `\n` and `\t`.
pub fn plain(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut first = 0;
    while first < bytes.len() {
        let b = bytes[first];
        if !(0x20..0x7f).contains(&b) && b != b'\n' && b != b'\t' {
            break;
        }
        first += 1;
    }
    if first == bytes.len() {
        return text.to_owned();
    }

    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..first]);
    let mut state: u8 = 0;

    for r in text[first..].chars() {
        let cp = r as u32;
        match state {
            1 => {
                state = match cp {
                    27 => 1,
                    0x5b | 0x9b => 2, // '[' or CSI
                    0x5d | 0x50 | 0x5e | 0x5f | 0x58 | 0x90 | 0x98 | 0x9d | 0x9e | 0x9f => 3,
                    _ => 0,
                };
                continue;
            }
            2 => {
                if cp == 27 {
                    state = 1;
                } else if cp == 0x9b {
                    state = 2;
                } else if matches!(cp, 0x90 | 0x98 | 0x9d | 0x9e | 0x9f) {
                    state = 3;
                } else if (0x40..=0x7e).contains(&cp) {
                    state = 0;
                }
                continue;
            }
            3 => {
                if cp == 7 || cp == 0x9c {
                    state = 0;
                } else if cp == 27 {
                    state = 4;
                }
                continue;
            }
            4 => {
                if cp == b'\\' as u32 || cp == 7 || cp == 0x9c {
                    state = 0;
                } else if cp == 27 {
                    state = 4;
                } else {
                    state = 3;
                }
                continue;
            }
            _ => {}
        }

        match cp {
            27 => {
                state = 1;
                continue;
            }
            0x9b => {
                state = 2;
                continue;
            }
            0x90 | 0x98 | 0x9d | 0x9e | 0x9f => {
                state = 3;
                continue;
            }
            _ => {}
        }

        if r == '\n' || r == '\t' || !r.is_control() {
            out.push(r);
        }
    }
    out
}

/// Emits OSC 7501 program status wrapped in tmux DCS passthrough when running
/// on an interactive terminal inside tmux with a non-dumb TERM.
pub struct ProgramStatus {
    id: String,
    enabled: bool,
    active: bool,
    last: String,
}

impl ProgramStatus {
    pub fn new(is_tty: bool, tmux: &str, term: &str) -> Self {
        if !is_tty || tmux.is_empty() || term == "dumb" {
            return Self {
                id: String::new(),
                enabled: false,
                active: false,
                last: String::new(),
            };
        }
        let pid = std::process::id();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Self {
            id: format!("tasks/{pid:08x}{now:024x}"),
            enabled: true,
            active: false,
            last: String::new(),
        }
    }

    pub fn working(&mut self, out: &mut dyn Write) {
        if !self.enabled {
            return;
        }
        self.active = true;
        self.emit(out, "working");
    }

    pub fn done(&mut self, out: &mut dyn Write) {
        if !self.enabled {
            return;
        }
        self.active = false;
        self.emit(out, "done");
    }

    pub fn error(&mut self, out: &mut dyn Write) {
        if !self.enabled {
            return;
        }
        self.active = false;
        self.emit(out, "error");
    }

    pub fn clear(&mut self, out: &mut dyn Write) {
        if !self.enabled {
            return;
        }
        self.active = false;
        if self.last.is_empty() {
            return;
        }
        self.emit(out, "clear");
    }

    pub fn finish(&mut self, out: &mut dyn Write, ok: bool, cancelled: bool) {
        if !self.active {
            return;
        }
        self.active = false;
        if ok {
            self.emit(out, "done");
        } else if cancelled {
            self.emit(out, "clear");
        } else {
            self.emit(out, "error");
        }
    }

    fn emit(&mut self, out: &mut dyn Write, state: &str) {
        let report = format!("\x1b]7501;state={state}:id={}:app=tasks\x1b\\", self.id);
        if report == self.last {
            return;
        }
        let escaped = report.replace('\x1b', "\x1b\x1b");
        let seq = format!("\x1bPtmux;{escaped}\x1b\\");
        if out.write_all(seq.as_bytes()).is_ok() {
            let _ = out.flush();
            self.last = report;
        }
    }
}
