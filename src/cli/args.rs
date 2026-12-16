use std::collections::{BTreeMap, HashMap};

use crate::query::{QueryExpr, parse_query};
use crate::store::{parse_number, valid_status, valid_topic};
use crate::tail::now_unix_secs;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptKind {
    Flag,
    Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumberedArgs {
    None,
    /// First positional argument is a task number, if given.
    First,
    /// All positional arguments are task numbers.
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoCorrect {
    /// Suggest the closest command without executing it.
    Never,
    /// Autocorrect a unique single-typo subcommand and execute it.
    Always,
    /// Autocorrect `cleanup` only in preview mode (without `--apply`).
    WithoutApply,
    /// Autocorrect `store` only when listing artifacts (1 positional arg).
    SinglePositional,
    /// Autocorrect `create`/`comment`/`close` only when opening the interactive editor.
    BodyEditor,
    /// Autocorrect `edit` only when opening the interactive editor.
    EditEditor,
}

impl AutoCorrect {
    pub(crate) fn allows(self, parsed: &ParsedArgs) -> bool {
        match self {
            Self::Never => false,
            Self::Always => true,
            Self::WithoutApply => !parsed.flag("--apply"),
            Self::SinglePositional => parsed.positional.len() == 1,
            Self::BodyEditor => {
                !parsed.values.contains_key("--body") && !parsed.values.contains_key("--body-file")
            }
            Self::EditEditor => {
                !parsed.values.contains_key("--title")
                    && !parsed.values.contains_key("--body")
                    && !parsed.values.contains_key("--body-file")
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub name: &'static str,
    pub alias: bool,
    pub hidden: bool,
    pub auto_correct: AutoCorrect,
    pub numbered: NumberedArgs,
    pub usage: &'static str,
    pub summary: &'static str,
    pub details: &'static str,
    pub positional_error: Option<&'static str>,
    pub min_pos: usize,
    pub max_pos: usize,
    pub pass_args_after: Option<usize>,
    pub options: &'static [(&'static str, OptKind)],
    pub short_aliases: &'static [(&'static str, &'static str)],
    pub rejected_flags: &'static [(&'static str, &'static str)],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskArg {
    pub prefix: Option<String>,
    pub number: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedArgs {
    pub corrected_from: Option<String>,
    pub positional: Vec<String>,
    pub tasks: Vec<TaskArg>,
    pub query: Option<QueryExpr>,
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

pub const DETACHED_COMMAND_NAME: &str = "__run-detached";

const BODY_HELP: &str = concat!(
    "Options:\n",
    "  --body TEXT       Use the given text.\n",
    "  --body-file FILE  Read text from FILE, or use - to read from standard input.\n\n",
    "Without either option, open your editor in an interactive terminal.\n",
    "Leave the draft empty to cancel."
);

const STATUS_HELP: &str = concat!(
    "Options:\n",
    "  --json   Print the status report as JSON.\n",
    "  --watch  Watch status continuously in an interactive terminal.\n\n",
    "Press Ctrl-C to stop watching.\n\n",
    "If any task or state files are invalid, valid results still appear on standard\n",
    "output, errors go to standard error, and the command exits with status 1."
);

#[expect(
    clippy::too_many_lines,
    reason = "literal static CLI command specification table kept together for grep-ability per ADR-0015"
)]
pub fn all_commands() -> &'static [CommandSpec] {
    &[
        CommandSpec {
            name: "archive",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Always,
            numbered: NumberedArgs::All,
            usage: "NUMBER [NUMBER ...] | --query EXPR",
            summary: "Hide tasks from the default working set.",
            details: concat!(
                "Move one or more tickets to the archive in a single local tasks-branch\n",
                "commit. If any listed ticket cannot be moved, none are moved. A running task\n",
                "cannot be archived. Task status, artifacts, checkouts and sessions are\n",
                "unchanged. Use `tasks unarchive NUMBER [NUMBER ...]` to restore tickets.\n\n",
                "Options:\n",
                "  -q, --query EXPR  Preview matching unarchived tasks in list format.\n\n",
                "Archive only the previewed tickets in a single commit after you type yes in a\n",
                "terminal. Without a terminal, print the preview without changing any tickets.\n\n",
                "Queries use recorded status (status:merged), a case-insensitive title\n",
                "substring (title:\"export report\"), or the last committed ticket edit\n",
                "(updated:<30.days.ago). Combine predicates with NOT, AND, OR (in that order\n",
                "of precedence) and parentheses. Use quotes around the whole expression\n",
                "at the shell. Dates use UTC: YYYY, YYYY-MM, YYYY-MM-DD, today, or yesterday\n",
                "match the whole period. < and >= compare to its start; <= and > compare\n",
                "to its end. Relative values accept minutes, hours, days, weeks, and 30-day\n",
                "months (for example, 30 days ago or 30.days.ago). Comparators use the\n",
                "exact cutoff; without one, match its UTC day, hour, or minute.\n\n",
                "Example:\n",
                "  tasks archive -q 'updated: < 3 days ago'"
            ),
            positional_error: None,
            min_pos: 0,
            max_pos: usize::MAX,
            pass_args_after: None,
            options: &[("--query", OptKind::Value)],
            short_aliases: &[("-q", "--query")],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "check",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Always,
            numbered: NumberedArgs::None,
            usage: "",
            summary: "Check task files for errors.",
            details: "Checks filenames, headings, task numbers, file types and statuses, including\nthose of archived tickets. Does not edit task files or run application tests.",
            positional_error: None,
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "cleanup",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::WithoutApply,
            numbered: NumberedArgs::First,
            usage: "[NUMBER] [--apply]",
            summary: "Preview removal of merged task checkouts and branches.",
            details: concat!(
                "Omit NUMBER to consider all tasks. Run from outside any checkout you want\n",
                "to remove. The recorded topic (the configured default_target_branch, or main\n",
                "by default) must contain the task tip or remain unchanged after a conflict-free\n",
                "merge of the task tip. This applies even to archived tasks. Missing topics,\n",
                "branches in use, and saved sessions are kept.\n\n",
                "Options:\n",
                "  --apply  Remove eligible branches and checkouts (including ignored files)."
            ),
            positional_error: None,
            min_pos: 0,
            max_pos: 1,
            pass_args_after: None,
            options: &[("--apply", OptKind::Flag)],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "close",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::BodyEditor,
            numbered: NumberedArgs::First,
            usage: "NUMBER [--body TEXT | --body-file FILE]",
            summary: "Close a task with a note, without merging or discarding work.",
            details: BODY_HELP,
            positional_error: None,
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[("--body", OptKind::Value), ("--body-file", OptKind::Value)],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "comment",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::BodyEditor,
            numbered: NumberedArgs::First,
            usage: "NUMBER [--body TEXT | --body-file FILE]",
            summary: "Add a Markdown comment to a task.",
            details: BODY_HELP,
            positional_error: None,
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[("--body", OptKind::Value), ("--body-file", OptKind::Value)],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "config",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Always,
            numbered: NumberedArgs::None,
            usage: "",
            summary: "Show parsed user configuration.",
            details: concat!(
                "Reads $XDG_CONFIG_HOME/tasks/config.yml when XDG_CONFIG_HOME is an\n",
                "absolute path, or ~/.config/tasks/config.yml otherwise. Prints nothing if\n",
                "the file is missing or has no configured settings, and exits with an error\n",
                "if it is invalid."
            ),
            positional_error: None,
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "create",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::BodyEditor,
            numbered: NumberedArgs::None,
            usage: "TITLE [--topic BRANCH] [--body TEXT | --body-file FILE]",
            summary: "Create a task.",
            details: concat!(
                "Quote a title that contains spaces. Forward slashes (/) are allowed in titles\n",
                "and are stored as U+2215 (\u{2215}) in task filenames; backslashes (\\) and U+2215 (\u{2215})\n",
                "are disallowed. On a terminal, print a creation confirmation; when stdout is\n",
                "redirected, print the task's file path.\n\n",
                "Options:\n",
                "  --topic BRANCH    Record a local branch to start from and merge into.\n",
                "                    If missing, create it from the default target branch on\n",
                "                    first launch.\n",
                "  --body TEXT       Use the given text.\n",
                "  --body-file FILE  Read text from FILE, or use - to read from standard input.\n\n",
                "Without --body or --body-file, open your editor in an interactive terminal.\n",
                "Leave the draft empty to cancel."
            ),
            positional_error: None,
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[
                ("--topic", OptKind::Value),
                ("--body", OptKind::Value),
                ("--body-file", OptKind::Value),
            ],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "edit",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::EditEditor,
            numbered: NumberedArgs::First,
            usage: "NUMBER [--title TEXT] [--body TEXT | --body-file FILE]",
            summary: "Edit a task's title, description, or Markdown.",
            details: concat!(
                "Without options, open the task's Markdown in an interactive editor using\n",
                "$VISUAL, then $EDITOR, then vi. Save and quit to commit the edit, or leave\n",
                "it unchanged to cancel. Editing the '# <ID>: <title>' heading automatically\n",
                "renames the task file. If saving fails, print the path to the saved draft.\n\n",
                "With --title, --body, or --body-file, update the task non-interactively in a\n",
                "single commit while preserving status, topic, comments, and stored artifacts.\n",
                "Forward slashes (/) are allowed in titles (stored as U+2215 (\u{2215}) in filenames);\n",
                "backslashes (\\) and U+2215 (\u{2215}) are disallowed.\n\n",
                "Options:\n",
                "  --title TEXT      Rename the task file and update its top-level heading.\n",
                "  --body TEXT       Replace the Description section with the given text.\n",
                "  --body-file FILE  Replace the Description section from FILE, or - for stdin."
            ),
            positional_error: None,
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[
                ("--title", OptKind::Value),
                ("--body", OptKind::Value),
                ("--body-file", OptKind::Value),
            ],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "go",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Never,
            numbered: NumberedArgs::None,
            usage: "TITLE [--background] [--model MODEL] [--prompt TEXT]\n                [--topic BRANCH]",
            summary: "Create and run a task from its title alone.",
            details: concat!(
                "Quote a title that contains spaces. Create a task with \"None provided.\" as its\n",
                "description, then run Pi non-interactively and merge successful work into the\n",
                "recorded topic (default_target_branch, or main by default).\n",
                "To run an existing task, use `tasks run NUMBER`.\n\n",
                "Options:\n",
                "  --background     Detach from the terminal and run in the background.\n",
                "  --model MODEL    Override Pi's model for this launch.\n",
                "                   Uses Pi syntax (e.g. openai-codex/gpt-6.2-sol:high) or an\n",
                "                   alias from $XDG_CONFIG_HOME/tasks/config.yml (default:\n",
                "                   ~/.config/tasks/config.yml) under models.aliases. Append\n",
                "                   :THINKING to an alias to set or override its thinking\n",
                "                   level. If omitted, Pi chooses the default for new sessions.\n",
                "  --prompt TEXT    Append instructions to Pi for this run only.\n",
                "                   Use --prompt=TEXT if TEXT looks like an option.\n",
                "  --topic BRANCH   Record a local branch to start from and merge into.\n",
                "                   If missing, create it from the default target branch on\n",
                "                   first launch."
            ),
            positional_error: None,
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
            rejected_flags: &[("--parallel", "--parallel cannot be used with `tasks go`")],
        },
        CommandSpec {
            name: "help",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Always,
            numbered: NumberedArgs::None,
            usage: "[COMMAND]",
            summary: "Show help for tasks or a specific command.",
            details: "",
            positional_error: None,
            min_pos: 0,
            max_pos: 1,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "init",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Never,
            numbered: NumberedArgs::None,
            usage: "",
            summary: "Set up the local tasks checkout.",
            details: concat!(
                "Use the existing local tasks branch. If it is missing, follow the setup\n",
                "instructions printed by init or see:\n",
                "  https://github.com/wincent/tasks/blob/main/docs/usage/getting-started.md\n\n",
                "This command does not fetch, push, or reset the branch."
            ),
            positional_error: None,
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "list",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Always,
            numbered: NumberedArgs::None,
            usage: "[S|--status S] [--query EXPR] [--include-archived]\n                  [--json] [--verbose]",
            summary: "List tasks by status.",
            details: concat!(
                "By default, show open, active and blocked tasks in task number order.\n",
                "Status (S): open, active, blocked, done, merged, closed, or all.\n",
                "Archived tickets are hidden unless --include-archived is passed.\n\n",
                "Options:\n",
                "  --status STATUS     Filter by status. You can also pass STATUS on its own.\n",
                "  --include-archived  Include archived tickets in the status filter.\n",
                "  -q, --query EXPR    Narrow these results. Use `list all` for all statuses.\n",
                "  --json              Print the results as JSON.\n",
                "  -v, --verbose       Include saved checkout and Pi session details.\n\n",
                "Queries use recorded status (status:merged), a case-insensitive title\n",
                "substring (title:\"export report\"), or the last committed ticket edit\n",
                "(updated:<30.days.ago). Combine predicates with NOT, AND, OR (in that order\n",
                "of precedence) and parentheses. Use quotes around the whole expression\n",
                "at the shell. Dates use UTC: YYYY, YYYY-MM, YYYY-MM-DD, today, or yesterday\n",
                "match the whole period. < and >= compare to its start; <= and > compare\n",
                "to its end. Relative values accept minutes, hours, days, weeks, and 30-day\n",
                "months (for example, 30 days ago or 30.days.ago). Comparators use the\n",
                "exact cutoff; without one, match its UTC day, hour, or minute.\n\n",
                "Example:\n",
                "  tasks list all -q 'status:merged AND updated: < 30 days ago'\n\n",
                "In text output, (M) marks modified tasks and (?) marks untracked tasks.\n",
                "If any task files are invalid, valid results still appear on standard output.\n",
                "Errors go to standard error and the command exits with status 1."
            ),
            positional_error: None,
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
            rejected_flags: &[],
        },
        CommandSpec {
            name: "merge",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Never,
            numbered: NumberedArgs::First,
            usage: "[NUMBER] [--worktree PATH]",
            summary: "Merge into the recorded topic without pushing.",
            details: concat!(
                "Omit NUMBER when running from the task branch. The task checkout must\n",
                "be clean. The destination defaults to the configured default_target_branch\n",
                "(local main by default). After merging, the command removes the checkout if\n",
                "it is safe.\n\n",
                "If there is a conflict, merge the destination into the task branch, resolve\n",
                "and commit there, then retry this command.\n\n",
                "Options:\n",
                "  --worktree PATH  Select an existing checkout for this task."
            ),
            positional_error: None,
            min_pos: 0,
            max_pos: 1,
            pass_args_after: None,
            options: &[("--worktree", OptKind::Value)],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "pi",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Never,
            numbered: NumberedArgs::First,
            usage: "NUMBER [--model MODEL] [--prompt TEXT] [--worktree PATH]",
            summary: "Open a task in interactive Pi without merging.",
            details: concat!(
                "Requires a terminal and Pi on PATH. Resumes the saved session if available.\n",
                "Fresh checkouts start from the recorded topic (default_target_branch, or main\n",
                "by default). When ready, use `tasks merge NUMBER` to merge committed work.\n\n",
                "Options:\n",
                "  --model MODEL    Override Pi's model for this launch, including on resume.\n",
                "                   Uses Pi syntax (e.g. openai-codex/gpt-6.2-sol:high) or an\n",
                "                   alias from $XDG_CONFIG_HOME/tasks/config.yml (default:\n",
                "                   ~/.config/tasks/config.yml) under models.aliases. Append\n",
                "                   :THINKING to an alias to set or override its thinking\n",
                "                   level. If omitted, Pi chooses the default for new sessions\n",
                "                   or tries to restore the previous model on resume.\n",
                "  --prompt TEXT    Append instructions to Pi for this run only.\n",
                "                   Use --prompt=TEXT if TEXT looks like an option.\n",
                "  --worktree PATH  Select an existing checkout for this task."
            ),
            positional_error: None,
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[
                ("--model", OptKind::Value),
                ("--prompt", OptKind::Value),
                ("--worktree", OptKind::Value),
            ],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "run",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Never,
            numbered: NumberedArgs::All,
            usage: "NUMBER [NUMBER ...] [--background] [--parallel] [--no-merge]\n                 [--model MODEL] [--prompt TEXT] [--worktree PATH]",
            summary: "Run Pi non-interactively and merge into the recorded topic.",
            details: concat!(
                "Uses a separate checkout and resumes the saved Pi session when available.\n",
                "If interrupted, run the same task again to continue. Fresh checkouts\n",
                "start from the recorded topic (default_target_branch, or main by default).\n",
                "A successful run merges clean, committed work there without pushing.\n\n",
                "When given multiple task numbers, runs them in order one at a time with a\n",
                "separate Pi session for each, stopping at the first task that needs attention.\n",
                "Use --parallel to launch each task concurrently in its own worker, staying in\n",
                "the foreground with a scoped watch view until all finish. Add --background to\n",
                "detach and monitor with `tasks status` or `tasks tail`.\n\n",
                "Options:\n",
                "  --background     Detach from the terminal and run in the background.\n",
                "  --parallel       Launch multiple tasks concurrently in separate workers.\n",
                "  --model MODEL    Override Pi's model for this launch, including on resume.\n",
                "                   Uses Pi syntax (e.g. openai-codex/gpt-6.2-sol:high) or an\n",
                "                   alias from $XDG_CONFIG_HOME/tasks/config.yml (default:\n",
                "                   ~/.config/tasks/config.yml) under models.aliases. Append\n",
                "                   :THINKING to an alias to set or override its thinking\n",
                "                   level. If omitted, Pi chooses the default for new sessions\n",
                "                   or tries to restore the previous model on resume.\n",
                "  --no-merge       Keep the work for review. Use `tasks merge NUMBER` later.\n",
                "                   Single task or --parallel only; set --topic BRANCH on the\n",
                "                   tasks for serial work.\n",
                "  --prompt TEXT    Append instructions to Pi for this run only.\n",
                "                   Use --prompt=TEXT if TEXT looks like an option.\n",
                "  --worktree PATH  Select an existing checkout for this task.\n",
                "                   Single task only."
            ),
            positional_error: None,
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
            rejected_flags: &[],
        },
        CommandSpec {
            name: "search",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Always,
            numbered: NumberedArgs::None,
            usage: "PATTERN [--status S] [--query EXPR] [--include-archived]\n                    [--json] [--verbose]",
            summary: "Search task titles.",
            details: concat!(
                "Matches part of a title, ignoring case. Does not search descriptions.\n",
                "PATTERN is literal text. Quote it if it contains spaces. For a leading dash,\n",
                "put -- before it (for example, `tasks search -- \"-draft\"`).\n",
                "Archived tasks are hidden by default.\n\n",
                "Options:\n",
                "  --status STATUS     Filter by status (see `tasks list --help` for values).\n",
                "                      The default is all statuses.\n",
                "  --include-archived  Include archived tasks that match the filters.\n",
                "  -q, --query EXPR    Narrow results that match PATTERN and the status filter.\n",
                "  --json              Print the results as JSON.\n",
                "  -v, --verbose       Include saved checkout and Pi session details.\n\n",
                "If nothing matches, the command succeeds with no results (or [] in JSON).\n\n",
                "Queries use recorded status (status:merged), a case-insensitive title\n",
                "substring (title:\"export report\"), or the last committed ticket edit\n",
                "(updated:<30.days.ago). Combine predicates with NOT, AND, OR (in that order\n",
                "of precedence) and parentheses. Use quotes around the whole expression\n",
                "at the shell. Dates use UTC: YYYY, YYYY-MM, YYYY-MM-DD, today, or yesterday\n",
                "match the whole period. < and >= compare to its start; <= and > compare\n",
                "to its end. Relative values accept minutes, hours, days, weeks, and 30-day\n",
                "months (for example, 30 days ago or 30.days.ago). Comparators use the\n",
                "exact cutoff; without one, match its UTC day, hour, or minute.\n\n",
                "Example:\n",
                "  tasks search \"export report\" -q 'status:open'\n\n",
                "In text output, (M) marks modified tasks and (?) marks untracked tasks.\n",
                "If any task files are invalid, valid results still appear on standard output.\n",
                "Errors go to standard error and the command exits with status 1."
            ),
            positional_error: Some("`tasks search` requires one literal title pattern (PATTERN)"),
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
            rejected_flags: &[],
        },
        CommandSpec {
            name: "sh",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Never,
            numbered: NumberedArgs::First,
            usage: "[--worktree PATH] NUMBER [--] COMMAND [ARG ...]",
            summary: "Run a command in a task's existing checkout.",
            details: concat!(
                "Examples:\n",
                "  tasks sh 29 -- git status --short\n",
                "  tasks sh 29 -- ./run-checks\n\n",
                "Put tasks options before NUMBER. After NUMBER and an optional --, the command\n",
                "and its arguments are passed as-is. For shell syntax, use sh -c '...'.\n\n",
                "Options:\n",
                "  --worktree PATH  Select an existing checkout for this task."
            ),
            positional_error: Some("`tasks sh` expects a task number and a command"),
            min_pos: 1,
            max_pos: 1,
            pass_args_after: Some(1),
            options: &[("--worktree", OptKind::Value)],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "show",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Always,
            numbered: NumberedArgs::First,
            usage: "[NUMBER] [--raw]",
            summary: "Show the Markdown for a task.",
            details: concat!(
                "Omit NUMBER to show the highest-numbered task outside the archive.\n",
                "Pass NUMBER to show a specific task, even if archived. On a terminal, use\n",
                "Glow if available; otherwise print Markdown.\n\n",
                "Options:\n",
                "  --raw  Print the original Markdown even on a terminal."
            ),
            positional_error: None,
            min_pos: 0,
            max_pos: 1,
            pass_args_after: None,
            options: &[("--raw", OptKind::Flag)],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "st",
            alias: true,
            hidden: false,
            auto_correct: AutoCorrect::Never,
            numbered: NumberedArgs::None,
            usage: "[--json|--watch]",
            summary: "Alias for `tasks status`.",
            details: STATUS_HELP,
            positional_error: None,
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[("--json", OptKind::Flag), ("--watch", OptKind::Flag)],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "status",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Always,
            numbered: NumberedArgs::None,
            usage: "[--json|--watch]",
            summary: "Show running agents, merges and tasks that need attention.",
            details: STATUS_HELP,
            positional_error: None,
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[("--json", OptKind::Flag), ("--watch", OptKind::Flag)],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "stop",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Never,
            numbered: NumberedArgs::All,
            usage: "NUMBER [NUMBER ...] [--no-wait]",
            summary: "Gracefully stop active task runs.",
            details: concat!(
                "Send SIGTERM to the active task runner for each listed task and wait for it\n",
                "to stop Pi, mark the task blocked, and release its locks. Worktrees, branches,\n",
                "commits, and saved Pi sessions are preserved; resume later with `tasks run`.\n\n",
                "Options:\n",
                "  --no-wait  Return immediately after signaling without waiting for shutdown."
            ),
            positional_error: None,
            min_pos: 1,
            max_pos: usize::MAX,
            pass_args_after: None,
            options: &[("--no-wait", OptKind::Flag)],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "store",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::SinglePositional,
            numbered: NumberedArgs::First,
            usage: "NUMBER [PATH ...]",
            summary: "Save or list retained task artifacts.",
            details: concat!(
                "Save small, sanitized files in one local tasks-branch commit. Files keep\n",
                "their original names. If names collide, nothing is saved. Use -- before\n",
                "paths starting with a dash.\n\n",
                "With no paths, list committed artifacts for the task. Printed paths are\n",
                "relative to the directory you ran the command from."
            ),
            positional_error: None,
            min_pos: 1,
            max_pos: usize::MAX,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "tail",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Always,
            numbered: NumberedArgs::First,
            usage: "[NUMBER]",
            summary: "Follow a task's saved Pi session.",
            details: "Omit NUMBER to follow the only active task. Works after the task finishes.\nPress Ctrl-C to stop viewing without interrupting the task.",
            positional_error: None,
            min_pos: 0,
            max_pos: 1,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "unarchive",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Never,
            numbered: NumberedArgs::All,
            usage: "NUMBER [NUMBER ...]",
            summary: "Restore archived tasks to the working set.",
            details: concat!(
                "Move one or more tickets back to the tasks-branch root in a single local\n",
                "commit. If any listed ticket cannot be moved, none are moved. Task status,\n",
                "artifacts, checkouts and sessions are unchanged."
            ),
            positional_error: None,
            min_pos: 1,
            max_pos: usize::MAX,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "version",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Always,
            numbered: NumberedArgs::None,
            usage: "",
            summary: "Print the version and exit.",
            details: "",
            positional_error: None,
            min_pos: 0,
            max_pos: 0,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: "worktree",
            alias: false,
            hidden: false,
            auto_correct: AutoCorrect::Always,
            numbered: NumberedArgs::First,
            usage: "NUMBER",
            summary: "Print the path to a task's checkout.",
            details: "The path is relative to the current directory. If no checkout exists,\nnothing is printed. This command does not create or switch checkouts.",
            positional_error: None,
            min_pos: 1,
            max_pos: 1,
            pass_args_after: None,
            options: &[],
            short_aliases: &[],
            rejected_flags: &[],
        },
        CommandSpec {
            name: DETACHED_COMMAND_NAME,
            alias: false,
            hidden: true,
            auto_correct: AutoCorrect::Never,
            numbered: NumberedArgs::All,
            usage: "",
            summary: "",
            details: "",
            positional_error: None,
            min_pos: 1,
            max_pos: usize::MAX,
            pass_args_after: None,
            options: &[
                ("--ready-fd", OptKind::Value),
                ("--worktree", OptKind::Value),
                ("--no-merge", OptKind::Flag),
                ("--prompt", OptKind::Value),
                ("--model", OptKind::Value),
            ],
            short_aliases: &[],
            rejected_flags: &[],
        },
    ]
}

pub(crate) fn find_command(name: &str) -> Option<&'static CommandSpec> {
    all_commands().iter().find(|c| c.name == name)
}

pub(crate) fn closest_command(name: &str) -> Option<&'static CommandSpec> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let mut best: Option<&'static CommandSpec> = None;
    for spec in all_commands() {
        if spec.hidden || spec.alias || !one_typo_apart(name, spec.name) {
            continue;
        }
        if best.is_some() {
            return None; // ambiguous
        }
        best = Some(spec);
    }
    best
}

pub(crate) fn one_typo_apart(a: &str, b: &str) -> bool {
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

fn is_negative_number(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let mut saw_dot = false;
    let mut saw_digit_after_dot = false;
    let mut saw_digit = false;
    for b in rest.bytes() {
        if b.is_ascii_digit() {
            saw_digit = true;
            if saw_dot {
                saw_digit_after_dot = true;
            }
        } else if b == b'.' && !saw_dot {
            saw_dot = true;
        } else {
            return false;
        }
    }
    if saw_dot {
        saw_digit_after_dot
    } else {
        saw_digit
    }
}

fn looks_like_option(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    !rest.is_empty() && !rest.starts_with(char::is_whitespace) && !is_negative_number(arg)
}

fn reject_go_task_reference(raw_title: &str) -> Result<(), String> {
    let title = raw_title.trim();
    let digits = match title.split_once('-') {
        Some((prefix, rest)) => {
            let pb = prefix.as_bytes();
            if pb.is_empty()
                || !pb[0].is_ascii_alphabetic()
                || !pb.iter().all(|b| b.is_ascii_alphanumeric())
            {
                return Ok(());
            }
            rest
        }
        None => title,
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(());
    }
    match digits.parse::<isize>() {
        Ok(n) if n > 0 => Err(format!(
            "`tasks go` expects a title, not a task reference; use `tasks run {n}` instead"
        )),
        _ => Err(
            "`tasks go` expects a title, not a task reference; use `tasks run NUMBER` with a valid positive task number"
                .to_string(),
        ),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "single linear CLI argument parsing loop kept cohesive for auditability"
)]
pub(crate) fn parse_command_args_with_correction(
    spec: &CommandSpec,
    argv: &[String],
    corrected_from: Option<&str>,
) -> Result<ParsedArgs, String> {
    let mut parsed = ParsedArgs {
        corrected_from: corrected_from.map(str::to_owned),
        ..Default::default()
    };
    let opt_map: BTreeMap<&str, OptKind> = spec.options.iter().copied().collect();
    let short_map: BTreeMap<&str, &str> = spec.short_aliases.iter().copied().collect();
    let rejected_map: BTreeMap<&str, &str> = spec.rejected_flags.iter().copied().collect();

    let mut i = 0;
    let mut end_of_opts = false;
    while i < argv.len() {
        if let Some(after) = spec.pass_args_after {
            if parsed.positional.len() >= after {
                if argv[i] == "--" && !end_of_opts {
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
            if arg.starts_with('-') && arg != "-" && !is_negative_number(arg) {
                let (raw_name, inline_val) = match arg.split_once('=') {
                    Some((k, v)) => (k, Some(v)),
                    None => (arg.as_str(), None),
                };
                if (raw_name == "-h" || raw_name == "--help") && inline_val.is_none() {
                    parsed.help = true;
                    i += 1;
                    continue;
                }
                let canon = short_map.get(raw_name).copied().unwrap_or(raw_name);
                if inline_val.is_none() {
                    if let Some(&msg) = rejected_map.get(canon) {
                        return Err(msg.to_owned());
                    }
                }
                let Some(&kind) = opt_map.get(canon) else {
                    return Err(format!("unrecognized argument: {arg}"));
                };
                match kind {
                    OptKind::Flag => {
                        if inline_val.is_some() {
                            return Err(format!("unrecognized argument: {arg}"));
                        }
                        parsed.flags.insert(canon.to_owned(), true);
                        i += 1;
                    }
                    OptKind::Value => {
                        let val = if let Some(v) = inline_val {
                            v.to_owned()
                        } else {
                            i += 1;
                            if i >= argv.len() || looks_like_option(&argv[i]) {
                                return Err(format!("{canon} requires a value"));
                            }
                            argv[i].clone()
                        };
                        if parsed.values.contains_key(canon) {
                            return Err(format!("{canon} may only be supplied once"));
                        }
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

    if parsed.help {
        return Ok(parsed);
    }

    if let Some(from) = corrected_from {
        if !spec.auto_correct.allows(&parsed) {
            return Err(format!(
                "subcommand `{from}` does not exist; did you mean `{}`?",
                spec.name
            ));
        }
    }

    if spec.name == "sh" && (parsed.positional.is_empty() || parsed.passthrough.is_empty()) {
        return Err("`tasks sh` expects a task number and a command".to_string());
    }

    if let Some(custom_err) = spec.positional_error {
        if parsed.positional.len() < spec.min_pos || parsed.positional.len() > spec.max_pos {
            return Err(custom_err.to_owned());
        }
    } else if parsed.positional.len() < spec.min_pos && spec.min_pos != spec.max_pos {
        return Err(format!(
            "`tasks {}` expects at least {} positional argument(s)",
            spec.name, spec.min_pos
        ));
    } else if parsed.positional.len() < spec.min_pos || parsed.positional.len() > spec.max_pos {
        return Err(format!(
            "`tasks {}` expects {} positional argument(s)",
            spec.name, spec.max_pos
        ));
    }

    if parsed.values.contains_key("--body") && parsed.values.contains_key("--body-file") {
        return Err(
            "--body and --body-file are mutually exclusive (--body-file is not allowed with argument --body)"
                .to_string(),
        );
    }

    match spec.name {
        "help" => {
            if let Some(cmd) = parsed.positional.first() {
                if !find_command(cmd).is_some_and(|c| !c.hidden) {
                    return Err(format!("unknown command: {cmd}"));
                }
            }
        }
        "list" => {
            if !parsed.positional.is_empty() && parsed.values.contains_key("--status") {
                return Err("positional status and --status are mutually exclusive".to_string());
            }
            if let Some(s) = parsed
                .value("--status")
                .or_else(|| parsed.positional.first().map(String::as_str))
            {
                if !s.is_empty() && s != "all" && !valid_status(s) {
                    return Err(format!("invalid status: {s}"));
                }
            }
        }
        "search" => {
            if let Some(s) = parsed.value("--status") {
                if !s.is_empty() && s != "all" && !valid_status(s) {
                    return Err(format!("invalid status: {s}"));
                }
            }
            if parsed.positional[0].is_empty() {
                return Err(
                    "`tasks search` requires a nonempty literal title pattern (PATTERN)"
                        .to_string(),
                );
            }
        }
        "archive" => {
            let has_query = parsed.values.contains_key("--query");
            if has_query && !parsed.positional.is_empty() {
                return Err("NUMBER and --query are mutually exclusive".to_string());
            }
            if !has_query && parsed.positional.is_empty() {
                return Err(
                    "`tasks archive` expects at least 1 positional argument (NUMBER) or --query EXPR"
                        .to_string(),
                );
            }
        }
        "create" | "go" => {
            if spec.name == "go" {
                reject_go_task_reference(&parsed.positional[0])?;
            }
            if let Some(topic) = parsed.value("--topic") {
                if !valid_topic(topic) {
                    return Err(format!(
                        "--topic requires a local implementation branch name; got {topic:?}"
                    ));
                }
            }
        }
        "sh" => {
            if parsed.passthrough[0].is_empty() {
                return Err("command must not be empty".to_string());
            }
            if parsed.value("--worktree").is_some_and(str::is_empty) {
                return Err("--worktree requires a nonempty path".to_string());
            }
        }
        "merge" | "pi" => {
            if parsed.value("--worktree").is_some_and(str::is_empty) {
                return Err("--worktree requires a nonempty path".to_string());
            }
        }
        "run" => {
            if parsed.positional.len() > 1 {
                if parsed.flag("--no-merge") && !parsed.flag("--parallel") {
                    return Err(
                        "--no-merge cannot be used with multiple task numbers; use `--topic BRANCH` on the tasks for serial work on a branch"
                            .to_string(),
                    );
                }
                if parsed.values.contains_key("--worktree") {
                    return Err("--worktree cannot be used with multiple task numbers".to_string());
                }
            }
            if parsed.value("--worktree").is_some_and(str::is_empty) {
                return Err("--worktree requires a nonempty path".to_string());
            }
        }
        DETACHED_COMMAND_NAME => {
            if let Some(raw) = parsed.value("--ready-fd") {
                if raw.is_empty() {
                    return Err("--ready-fd is required".to_string());
                }
                match raw.parse::<i32>() {
                    Ok(fd) if fd >= 3 => {}
                    _ => return Err(format!("invalid --ready-fd value: {raw}")),
                }
            }
            if parsed.positional.len() > 1 {
                if parsed.flag("--no-merge") {
                    return Err(
                        "--no-merge cannot be used with multiple task numbers; use `--topic BRANCH` on the tasks for serial work on a branch"
                            .to_string(),
                    );
                }
                if parsed.values.contains_key("--worktree") {
                    return Err("--worktree cannot be used with multiple task numbers".to_string());
                }
            }
            if parsed.value("--worktree").is_some_and(str::is_empty) {
                return Err("--worktree requires a nonempty path".to_string());
            }
        }
        "status" | "st" if parsed.flag("--json") && parsed.flag("--watch") => {
            return Err("--json and --watch are mutually exclusive".to_string());
        }
        _ => {}
    }

    let task_args: &[String] = match spec.numbered {
        NumberedArgs::All => &parsed.positional,
        NumberedArgs::First if !parsed.positional.is_empty() => &parsed.positional[..1],
        _ => &[],
    };
    for raw in task_args {
        let (prefix, number) = parse_number(raw)?;
        parsed.tasks.push(TaskArg { prefix, number });
    }

    if let Some(q) = parsed.value("--query") {
        let expr = parse_query(q, now_unix_secs(), valid_status)?;
        parsed.query = Some(expr);
    }

    Ok(parsed)
}

pub(crate) fn format_general_help() -> String {
    let mut out = String::from("Usage: tasks [COMMAND]\n\nCommands:\n");
    let visible: Vec<&CommandSpec> = all_commands().iter().filter(|c| !c.hidden).collect();
    let width = visible.iter().map(|c| c.name.len()).max().unwrap_or(8);
    for c in visible {
        out.push_str(&format!("  {:<width$}  {}\n", c.name, c.summary));
    }
    out.push_str(concat!(
        "\nWithout a command, show recent tasks. Use 123 or PREFIX-123. Repository\n",
        "settings (prefix, optional default_target_branch defaulting to main, and\n",
        "optional task_branch_prefix defaulting to task/) come from .tasks.yml on\n",
        "refs/heads/tasks.\n\n",
        "For a quick task, use `tasks go \"Task title\"` to create and run it.\n",
        "To write a description first, use `tasks create \"Task title\"`, then\n",
        "`tasks run NUMBER`. To review before merging, use `tasks run NUMBER --no-merge`,\n",
        "then use `tasks merge NUMBER` when ready.\n",
        "Use --topic BRANCH with create or go to target another branch.\n\n",
        "Options:\n",
        "  -h, --help  Show this help.\n",
        "  --version   Print the version and exit.\n\n",
        "Use `tasks help COMMAND` or `tasks COMMAND --help` for options.\n",
        "For repository setup, see:\n",
        "  https://github.com/wincent/tasks/blob/main/docs/usage/getting-started.md\n",
    ));
    out
}

pub(crate) fn format_command_help(spec: &CommandSpec) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn stop_command_arg_parsing_and_mutating_typo_guard() {
        let spec = find_command("stop").expect("stop command registered");
        assert_eq!(spec.auto_correct, AutoCorrect::Never);
        assert_eq!(closest_command("stpo").map(|c| c.name), Some("stop"));

        let parsed = parse_command_args_with_correction(spec, &s(&["1"]), None).unwrap();
        assert!(!parsed.flag("--no-wait"));
        assert_eq!(
            parsed.tasks,
            vec![TaskArg {
                prefix: None,
                number: 1,
            }]
        );

        let parsed_multi =
            parse_command_args_with_correction(spec, &s(&["--no-wait", "DEMO-2", "3"]), None)
                .unwrap();
        assert!(parsed_multi.flag("--no-wait"));
        assert_eq!(
            parsed_multi.tasks,
            vec![
                TaskArg {
                    prefix: Some("DEMO".to_string()),
                    number: 2,
                },
                TaskArg {
                    prefix: None,
                    number: 3,
                },
            ]
        );

        // Missing positional args, unknown flags, inline flag values, and invalid numbers fail.
        for bad in [
            &[][..],
            &["--no-wait"][..],
            &["1", "--bogus"][..],
            &["1", "--no-wait=true"][..],
            &["0"][..],
            &["abc"][..],
        ] {
            assert!(
                parse_command_args_with_correction(spec, &s(bad), None).is_err(),
                "expected parse error for {bad:?}"
            );
        }

        // Typo-corrected invocation is refused because stop has AutoCorrect::Never.
        let typo_err =
            parse_command_args_with_correction(spec, &s(&["1"]), Some("stpo")).unwrap_err();
        assert_eq!(
            typo_err,
            "subcommand `stpo` does not exist; did you mean `stop`?"
        );

        // Help text follows style conventions (unquoted standalone flag, 2-space indent).
        let help = format_command_help(spec);
        assert!(help.starts_with("Usage: tasks stop NUMBER [NUMBER ...] [--no-wait]\n"));
        assert!(help.contains("\n  --no-wait  Return immediately"));
        assert!(!help.contains("`--no-wait`"));
    }
}
