# tasks

A command-line task tracker that stores tickets on a separate branch in your Git repository.

## Usage

### Common commands

| Command        | Description                                                 |
| -------------- | ----------------------------------------------------------- |
| `tasks create` | Create a task.                                              |
| `tasks show`   | Show the Markdown for a task.                               |
| `tasks list`   | List tasks by status.                                       |
| `tasks run`    | Run Pi non-interactively and merge into the recorded topic. |
| `tasks pi`     | Open a task in interactive Pi without merging.              |
| `tasks merge`  | Merge into the recorded topic without pushing.              |

### Other commands

| Command           | Description                                                   |
| ----------------- | ------------------------------------------------------------- |
| `tasks archive`   | Hide tasks from the default working set.                      |
| `tasks check`     | Check task files for errors.                                  |
| `tasks cleanup`   | Preview removal of merged task checkouts and branches.        |
| `tasks close`     | Close a task with a note, without merging or discarding work. |
| `tasks comment`   | Add a Markdown comment to a task.                             |
| `tasks config`    | Show parsed user configuration.                               |
| `tasks edit`      | Edit a task's title, description, or Markdown.                |
| `tasks go`        | Create and run a task from its title alone.                   |
| `tasks help`      | Show help for tasks or a specific command.                    |
| `tasks init`      | Set up the local tasks checkout.                              |
| `tasks search`    | Search task titles.                                           |
| `tasks sh`        | Run a command in a task's existing checkout.                  |
| `tasks st`        | Alias for `tasks status`.                                     |
| `tasks status`    | Show running agents, merges and tasks that need attention.    |
| `tasks stop`      | Gracefully stop active task runs.                             |
| `tasks store`     | Save or list retained task artifacts.                         |
| `tasks tail`      | Follow a task's saved Pi session.                             |
| `tasks unarchive` | Restore archived tasks to the working set.                    |
| `tasks version`   | Print the version and exit.                                   |
| `tasks worktree`  | Print the path to a task's checkout.                          |

## Prerequisites

- Rust 1.100.1 or later with `cargo` (macOS or Linux, arm64 or amd64) to build from source. Prebuilt binaries are self-contained and require no external Git library at runtime.
- Git for repository setup, and Pi (`pi` on your `PATH`) for `tasks run`, `tasks pi`, and `tasks go`.

## Install

### From release archives

Prebuilt archives are available on [GitHub Releases](https://github.com/wincent/tasks/releases); [verify an archive before extracting](docs/adrs/0002-provenance-based-releases.md#verify-a-download). The binary is self-contained and requires only standard OS system libraries.

### From a repository clone

From the root of this source repository:

```sh
bin/install
```

This builds and installs `tasks` into `~/.local/bin`. Make sure that directory is on your `PATH`.

### From GitHub with `cargo install`

To install from GitHub without cloning:

```sh
cargo install --git https://github.com/wincent/tasks --locked
```

For the Cargo install, make sure `~/.cargo/bin` is on your `PATH`.

## Documentation

For users of `tasks`:

- [Getting started](docs/usage/getting-started.md): Set up a repository and create your first task.
- [Configuration](docs/usage/configuration.md): Configure per-repository and global (user) settings.
- [CHANGES.md](CHANGES.md): Project changelog.

For developers and their agents working on `tasks` itself:

- [Architecture decision records](docs/adrs/): Info on project design decisions.
- [CONTRIBUTING.md](CONTRIBUTING.md): Instructions for maintainers and contributors.
- [AGENTS.md](AGENTS.md): Agent-specific instructions.

## License

[The Unlicense](UNLICENSE.md) applies to code that the project has the rights to dedicate to the public domain. Third-party dependencies remain subject to their own license terms.
