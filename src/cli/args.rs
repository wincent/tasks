use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptKind {
    Flag,
    Value,
}

#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub name: &'static str,
    pub alias: bool,
    pub usage: &'static str,
    pub summary: &'static str,
    pub details: &'static str,
    pub min_pos: usize,
    pub max_pos: usize,
    pub pass_args_after: Option<usize>,
    pub options: &'static [(&'static str, OptKind)],
    pub short_aliases: &'static [(&'static str, &'static str)],
}

#[derive(Debug, Clone, Default)]
pub struct ParsedArgs {
    pub command: String,
    pub positional: Vec<String>,
    pub flags: HashMap<String, bool>,
    pub values: HashMap<String, String>,
    pub passthrough: Vec<String>,
    pub help: bool,
}

impl ParsedArgs {
    pub fn flag(&self, name: &str) -> bool {
        self.flags.get(name).copied().unwrap_or(false)
    }

    pub fn value(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }
}

pub fn all_commands() -> &'static [CommandSpec] {
    &[
        CommandSpec {
            name: "archive",
            alias: false,
            usage: "NUMBER [NUMBER ...] | --query EXPR",
            summary: "Hide tasks from the default working set.",
            details: "Move one or more tickets to the archive in a single local tasks-branch commit.\n\nOptions:\n  -q, --query EXPR  Preview matching unarchived tasks in list format.",
            min_pos: 0,
            max_pos: usize::MAX,
            pass_args_after: None,
            options: &[("--query", OptKind::Value)],
            short_aliases: &[("-q", "--query")],
        },
        CommandSpec {
            name: "check",
            alias: false,
            usage: "",
            summary: "Check task files for errors.",
            details: "Checks filenames, headings, task numbers, file types and statuses, including archived tickets.",
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
        },
        CommandSpec {
            name: "cleanup",
            alias: false,
            usage: "[NUMBER] [--apply]",
            summary: "Preview removal of merged task checkouts and branches.",
            details: "Omit NUMBER to consider all tasks.\n\nOptions:\n  --apply  Remove eligible branches and checkouts (including ignored files).",
            min_pos: 0,
            max_pos: 1,
            pass_args_after: None,
            options: &[("--apply", OptKind::Flag)],
            short_aliases: &[],
        },
        CommandSpec {
            name: "close",
            alias: false,
            usage: "NUMBER [--body TEXT | --body-file FILE]",
            summary: "Close a task with a note, without merging or discarding work.",
            details: "Options:\n  --body TEXT       Use the given text.\n  --body-file FILE  Read text from FILE, or use - to read from standard input.",
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[("--body", OptKind::Value), ("--body-file", OptKind::Value)],
            short_aliases: &[],
        },
        CommandSpec {
            name: "comment",
            alias: false,
            usage: "NUMBER [--body TEXT | --body-file FILE]",
            summary: "Add a Markdown comment to a task.",
            details: "Options:\n  --body TEXT       Use the given text.\n  --body-file FILE  Read text from FILE, or use - to read from standard input.",
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[("--body", OptKind::Value), ("--body-file", OptKind::Value)],
            short_aliases: &[],
        },
        CommandSpec {
            name: "config",
            alias: false,
            usage: "",
            summary: "Show parsed user configuration.",
            details: "Reads $XDG_CONFIG_HOME/tasks/config.yml when XDG_CONFIG_HOME is absolute, or ~/.config/tasks/config.yml otherwise.",
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
        },
        CommandSpec {
            name: "create",
            alias: false,
            usage: "TITLE [--topic BRANCH] [--body TEXT | --body-file FILE]",
            summary: "Create a task.",
            details: "Options:\n  --topic BRANCH    Record a local branch to start from and merge into.\n  --body TEXT       Use the given text.\n  --body-file FILE  Read text from FILE, or use - to read from standard input.",
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[
                ("--topic", OptKind::Value),
                ("--body", OptKind::Value),
                ("--body-file", OptKind::Value),
            ],
            short_aliases: &[],
        },
        CommandSpec {
            name: "edit",
            alias: false,
            usage: "NUMBER [--title TEXT] [--body TEXT | --body-file FILE]",
            summary: "Edit a task's title, description, or Markdown.",
            details: "Without options, open the task's Markdown in an interactive editor.\nWith --title, --body, or --body-file, update non-interactively in a single commit.",
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[
                ("--title", OptKind::Value),
                ("--body", OptKind::Value),
                ("--body-file", OptKind::Value),
            ],
            short_aliases: &[],
        },
        CommandSpec {
            name: "go",
            alias: false,
            usage: "TITLE [--background] [--model MODEL] [--prompt TEXT] [--topic BRANCH]",
            summary: "Create and run a task from its title alone.",
            details: "Creates a task with \"None provided.\" as its description, then runs Pi non-interactively and merges successful work.",
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[
                ("--background", OptKind::Flag),
                ("--model", OptKind::Value),
                ("--prompt", OptKind::Value),
                ("--topic", OptKind::Value),
            ],
            short_aliases: &[],
        },
        CommandSpec {
            name: "help",
            alias: false,
            usage: "[COMMAND]",
            summary: "Show help for tasks or a specific command.",
            details: "",
            min_pos: 0,
            max_pos: 1,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
        },
        CommandSpec {
            name: "init",
            alias: false,
            usage: "[--prefix PREFIX] [--default-target-branch BRANCH]",
            summary: "Set up the local tasks checkout.",
            details: "Uses the existing local tasks branch, or initializes it when --prefix is provided.",
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[
                ("--prefix", OptKind::Value),
                ("--default-target-branch", OptKind::Value),
            ],
            short_aliases: &[],
        },
        CommandSpec {
            name: "list",
            alias: false,
            usage: "[S|--status S] [--query Q --include-archived --json --verbose]",
            summary: "List tasks by status.",
            details: "By default, show open, active and blocked tasks in task number order.\nStatus (S): open, active, blocked, done, merged, closed, or all.",
            min_pos: 0,
            max_pos: 1,
            pass_args_after: None,
            options: &[
                ("--status", OptKind::Value),
                ("--query", OptKind::Value),
                ("--include-archived", OptKind::Flag),
                ("--json", OptKind::Flag),
                ("--verbose", OptKind::Flag),
            ],
            short_aliases: &[("-q", "--query"), ("-v", "--verbose")],
        },
        CommandSpec {
            name: "merge",
            alias: false,
            usage: "[NUMBER] [--worktree PATH]",
            summary: "Merge into the recorded topic without pushing.",
            details: "Omit NUMBER when running from the task branch. The task checkout must be clean.",
            min_pos: 0,
            max_pos: 1,
            pass_args_after: None,
            options: &[("--worktree", OptKind::Value)],
            short_aliases: &[],
        },
        CommandSpec {
            name: "pi",
            alias: false,
            usage: "NUMBER [--model MODEL] [--prompt TEXT] [--worktree PATH]",
            summary: "Open a task in interactive Pi without merging.",
            details: "Requires a terminal and Pi on PATH. Resumes the saved session if available.",
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[
                ("--model", OptKind::Value),
                ("--prompt", OptKind::Value),
                ("--worktree", OptKind::Value),
            ],
            short_aliases: &[],
        },
        CommandSpec {
            name: "run",
            alias: false,
            usage: "NUMBER [NUMBER ...] [--background] [--parallel] [--no-merge] [--model MODEL] [--prompt TEXT] [--worktree PATH]",
            summary: "Run Pi non-interactively and merge into the recorded topic.",
            details: "Uses a separate checkout and resumes the saved Pi session when available.",
            min_pos: 1,
            max_pos: usize::MAX,
            pass_args_after: None,
            options: &[
                ("--background", OptKind::Flag),
                ("--parallel", OptKind::Flag),
                ("--no-merge", OptKind::Flag),
                ("--model", OptKind::Value),
                ("--prompt", OptKind::Value),
                ("--worktree", OptKind::Value),
            ],
            short_aliases: &[],
        },
        CommandSpec {
            name: "search",
            alias: false,
            usage: "PATTERN [--status S] [--query EXPR] [--include-archived] [--json] [--verbose]",
            summary: "Search task titles.",
            details: "Matches part of a title, ignoring case. Does not search descriptions.",
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[
                ("--status", OptKind::Value),
                ("--query", OptKind::Value),
                ("--include-archived", OptKind::Flag),
                ("--json", OptKind::Flag),
                ("--verbose", OptKind::Flag),
            ],
            short_aliases: &[("-q", "--query"), ("-v", "--verbose")],
        },
        CommandSpec {
            name: "sh",
            alias: false,
            usage: "[--worktree PATH] NUMBER [--] COMMAND [ARG ...]",
            summary: "Run a command in a task's existing checkout.",
            details: "Put tasks options before NUMBER. After NUMBER and an optional --, the command and its arguments are passed as-is.",
            min_pos: 1,
            max_pos: 1,
            pass_args_after: Some(1),
            options: &[("--worktree", OptKind::Value)],
            short_aliases: &[],
        },
        CommandSpec {
            name: "show",
            alias: false,
            usage: "[NUMBER] [--raw]",
            summary: "Show the Markdown for a task.",
            details: "Omit NUMBER to show the highest-numbered task outside the archive.\n\nOptions:\n  --raw  Print the original Markdown even on a terminal.",
            min_pos: 0,
            max_pos: 1,
            pass_args_after: None,
            options: &[("--raw", OptKind::Flag)],
            short_aliases: &[],
        },
        CommandSpec {
            name: "st",
            alias: true,
            usage: "[--json|--watch]",
            summary: "Alias for `tasks status`.",
            details: "Options:\n  --json   Print the status report as JSON.\n  --watch  Watch status continuously in an interactive terminal.\n\nPress Ctrl-C to stop watching.",
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[("--json", OptKind::Flag), ("--watch", OptKind::Flag)],
            short_aliases: &[],
        },
        CommandSpec {
            name: "status",
            alias: false,
            usage: "[--json|--watch]",
            summary: "Show running agents, merges and tasks that need attention.",
            details: "Options:\n  --json   Print the status report as JSON.\n  --watch  Watch status continuously in an interactive terminal.\n\nPress Ctrl-C to stop watching.",
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[("--json", OptKind::Flag), ("--watch", OptKind::Flag)],
            short_aliases: &[],
        },
        CommandSpec {
            name: "store",
            alias: false,
            usage: "NUMBER [PATH ...]",
            summary: "Save or list retained task artifacts.",
            details: "Save small, sanitized files in one local tasks-branch commit. With no paths, list committed artifacts for the task.",
            min_pos: 1,
            max_pos: usize::MAX,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
        },
        CommandSpec {
            name: "tail",
            alias: false,
            usage: "[NUMBER]",
            summary: "Follow a task's saved Pi session.",
            details: "Omit NUMBER to follow the only active task. Works after the task finishes.",
            min_pos: 0,
            max_pos: 1,
            pass_args_after: None,
            options: &[("--no-follow", OptKind::Flag)],
            short_aliases: &[],
        },
        CommandSpec {
            name: "unarchive",
            alias: false,
            usage: "NUMBER [NUMBER ...]",
            summary: "Restore archived tasks to the working set.",
            details: "Move one or more tickets back to the tasks-branch root in a single local commit.",
            min_pos: 1,
            max_pos: usize::MAX,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
        },
        CommandSpec {
            name: "version",
            alias: false,
            usage: "",
            summary: "Print the version and exit.",
            details: "",
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
        },
        CommandSpec {
            name: "worktree",
            alias: false,
            usage: "NUMBER",
            summary: "Print the path to a task's checkout.",
            details: "The path is relative to the current directory. If no checkout exists, nothing is printed.",
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
        },
    ]
}

pub fn find_command(name: &str) -> Option<&'static CommandSpec> {
    all_commands().iter().find(|c| c.name == name)
}

pub fn closest_command(name: &str) -> Option<&'static CommandSpec> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let mut best: Option<&'static CommandSpec> = None;
    for spec in all_commands() {
        if spec.alias || !one_typo_apart(name, spec.name) {
            continue;
        }
        if best.is_some() {
            return None; // ambiguous
        }
        best = Some(spec);
    }
    best
}

pub fn one_typo_apart(a: &str, b: &str) -> bool {
    let (a, b) = if a.len() > b.len() { (b, a) } else { (a, b) };
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if bb.len() - ab.len() > 1 {
        return false;
    }
    let mut i = 0;
    while i < ab.len() && ab[i] == bb[i] {
        i += 1;
    }
    if ab.len() != bb.len() {
        return ab[i..] == bb[i + 1..];
    }
    if i == ab.len() {
        return false;
    }
    let mut j = ab.len() - 1;
    while ab[j] == bb[j] {
        j -= 1;
    }
    i == j
        || (ab[i] == bb[j] && ab[i + 1..=j] == bb[i..j])
        || (bb[i] == ab[j] && bb[i + 1..=j] == ab[i..j])
}

pub fn parse_command_args(spec: &CommandSpec, argv: &[String]) -> Result<ParsedArgs, String> {
    let mut parsed = ParsedArgs {
        command: spec.name.to_owned(),
        ..Default::default()
    };
    let opt_map: BTreeMap<&str, OptKind> = spec.options.iter().copied().collect();
    let short_map: BTreeMap<&str, &str> = spec.short_aliases.iter().copied().collect();

    let mut i = 0;
    let mut end_of_opts = false;
    while i < argv.len() {
        if let Some(after) = spec.pass_args_after {
            if parsed.positional.len() >= after {
                if argv[i] == "--" {
                    i += 1;
                }
                parsed.passthrough.extend_from_slice(&argv[i..]);
                break;
            }
        }
        let arg = &argv[i];
        if !end_of_opts {
            if arg == "--" {
                end_of_opts = true;
                i += 1;
                continue;
            }
            if arg == "-h" || arg == "--help" {
                parsed.help = true;
                return Ok(parsed);
            }
            if arg.starts_with('-') && arg.len() > 1 {
                let (raw_name, inline_val) = match arg.split_once('=') {
                    Some((k, v)) => (k, Some(v)),
                    None => (arg.as_str(), None),
                };
                let canon = short_map.get(raw_name).copied().unwrap_or(raw_name);
                let Some(&kind) = opt_map.get(canon) else {
                    return Err(format!("unknown option: {raw_name}"));
                };
                match kind {
                    OptKind::Flag => {
                        if inline_val.is_some() {
                            return Err(format!("option {canon} does not take a value"));
                        }
                        parsed.flags.insert(canon.to_owned(), true);
                        i += 1;
                    }
                    OptKind::Value => {
                        let val = if let Some(v) = inline_val {
                            v.to_owned()
                        } else {
                            i += 1;
                            if i >= argv.len() {
                                return Err(format!("option {canon} requires a value"));
                            }
                            argv[i].clone()
                        };
                        parsed.values.insert(canon.to_owned(), val);
                        i += 1;
                    }
                }
                continue;
            }
        }
        parsed.positional.push(arg.clone());
        i += 1;
    }

    if parsed.positional.len() < spec.min_pos {
        return Err(format!("usage: tasks {} {}", spec.name, spec.usage));
    }
    if parsed.positional.len() > spec.max_pos {
        return Err(format!(
            "too many arguments for {}; usage: tasks {} {}",
            spec.name, spec.name, spec.usage
        ));
    }
    if spec.name == "list"
        && !parsed.positional.is_empty()
        && parsed.values.contains_key("--status")
    {
        return Err("positional status and --status are mutually exclusive".to_string());
    }
    if matches!(spec.name, "status" | "st") && parsed.flag("--json") && parsed.flag("--watch") {
        return Err("--json and --watch are mutually exclusive".to_string());
    }
    Ok(parsed)
}

pub fn format_general_help() -> String {
    let mut out = String::from("Usage: tasks [COMMAND]\n\nCommands:\n");
    let width = all_commands()
        .iter()
        .map(|c| c.name.len())
        .max()
        .unwrap_or(8);
    for c in all_commands() {
        out.push_str(&format!("  {:<width$}  {}\n", c.name, c.summary));
    }
    out.push_str(concat!(
        "\nWithout a command, show recent tasks. Use 123 or PREFIX-123. Repository\n",
        "settings (prefix and optional default_target_branch, defaulting to main)\n",
        "come from .tasks.yml on refs/heads/tasks.\n\n",
        "For a quick task, use `tasks go \"Task title\"` to create and run it.\n",
        "To write a description first, use `tasks create \"Task title\"`, then\n",
        "`tasks run NUMBER`. To review before merging, use `tasks run NUMBER --no-merge`,\n",
        "then use `tasks merge NUMBER` when ready.\n",
        "Use `--topic BRANCH` with create or go to target another branch.\n\n",
        "Options:\n",
        "  -h, --help  Show this help.\n",
        "  --version   Print the version and exit.\n\n",
        "Use `tasks help COMMAND` or `tasks COMMAND --help` for options.\n",
        "For repository setup, see:\n",
        "  https://github.com/wincent/tasks/blob/main/docs/usage/getting-started.md\n",
    ));
    out
}

pub fn format_command_help(spec: &CommandSpec) -> String {
    let mut out = if spec.usage.is_empty() {
        format!("Usage: tasks {}\n\n{}\n", spec.name, spec.summary)
    } else {
        format!(
            "Usage: tasks {} {}\n\n{}\n",
            spec.name, spec.usage, spec.summary
        )
    };
    if !spec.details.is_empty() {
        out.push('\n');
        out.push_str(spec.details);
        out.push('\n');
    }
    out
}
