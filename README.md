# ForgeWatch

A file-watching task runner for the terminal. Describe tasks in a `tripwire.toml`, and `trip` re-runs them whenever matching files change, cancelling stale runs, collapsing bursts of saves into one run, and showing the history in a TUI.

```
┌ runs ───────────────┐┌ output ─────────────────────────────┐
│ ✔ check  #3   1.2s  ││ ▸ [1/2] cargo clippy --all-targets  │
│ ✘ check  #2   0.9s  ││ ▸ [2/2] cargo test                  │
│ ⊘ check  #1  cancel ││ ...                                 │
└─────────────────────┘└─────────────────────────────────────┘
```

## Features

- **TOML config**: tasks, glob patterns, multi-step pipelines, per-task env and working directory.
- **Cancel-on-change**: a new change kills the in-flight run immediately (SIGTERM to the whole process group, SIGKILL after a grace period), so you never wait on a stale build.
- **Debouncing**: a burst of saves becomes a single fresh run.
- **Interactive TUI** with run history, per-run output, scrolling, and manual re-runs.
- **Plain log mode** for CI, pipes and redirects (selected automatically when stdout is not a terminal).
- **Safe by design**: changed file names reach your commands through environment variables, never spliced into the command string. Terminal escape sequences in task output are stripped so they can't corrupt the TUI.
- **Strict config validation**: unknown keys, duplicate task names, empty `watch`/`steps`, and bad globs are all rejected with clear errors.

## Requirements

- Rust (stable, edition 2021)
- A Unix-like OS (Linux or macOS). ForgeWatch relies on process groups and does not build on Windows.

## Installation

```bash
git clone https://github.com/Nikazuto/ForgeWatch.git
cd ForgeWatch
cargo build --release
# binary: target/release/trip
```

Or install it onto your `PATH`:

```bash
cargo install --path .
```

## Quick start

Create a `tripwire.toml` in your project root:

```toml
[settings]
debounce_ms = 150

[[task]]
name         = "check"
watch        = ["src/**/*.rs", "Cargo.toml"]
steps        = ["cargo clippy --all-targets", "cargo test"]
run_on_start = true
```

Then run:

```bash
trip
```

## Usage

```
trip [OPTIONS] [TASK]...

Arguments:
  [TASK]...         Only run these tasks (default: all)

Options:
  -c, --config <FILE>   Path to tripwire.toml (default: search the current
                        directory and its parents)
      --plain           Plain log output instead of the TUI
      --check           Validate the configuration, list the tasks, and exit
  -h, --help
  -V, --version
```

Examples:

```bash
trip                    # run every task, TUI if in a terminal
trip check docs         # only the "check" and "docs" tasks
trip --check            # validate config and list tasks
trip --plain | tee log  # plain output, e.g. for logging
trip -c ../other/tripwire.toml
```

### TUI keys

| Key                  | Action                         |
| -------------------- | ------------------------------ |
| `j` / `↓`, `k` / `↑` | Select run                     |
| `g` / `Home`         | Jump to the newest run         |
| `PageUp` / `PageDown`| Scroll output                  |
| `f` / `End`          | Follow output (jump to bottom) |
| `r`                  | Re-run the selected run's task |
| `R`                  | Re-run all tasks               |
| `c`                  | Clear finished runs            |
| `q` / `Esc` / `Ctrl-C` | Quit                         |

### Plain mode

When stdout isn't a terminal (or with `--plain`), every line is prefixed with `[task #run]` so interleaved tasks stay readable:

```
[check #1] run started
[check #1] changed: src/main.rs
[check #1] ▸ [1/2] cargo clippy --all-targets
[check #1] | warning: unused variable ...
[check #1] passed in 3.4s
```

## Configuration

`trip` looks for `tripwire.toml` in the current directory and then each parent directory. Relative paths and globs are resolved against the directory containing the config file.

### `[settings]` (all optional)

| Key           | Default | Description                                                             |
| ------------- | ------- | ----------------------------------------------------------------------- |
| `debounce_ms` | `150`   | Quiet period after the last change before a run starts                  |
| `grace_ms`    | `2000`  | Delay between SIGTERM and SIGKILL when cancelling a run                 |
| `history`     | `50`    | Number of runs kept in the TUI                                          |
| `ignore`      | see below | Global ignore globs. **Replaces** the defaults when set                |

Default ignores: `**/.git/**`, `**/target/**`, `**/node_modules/**`, `**/*.swp`, `**/*~`

### `[[task]]`

| Key            | Required | Description                                                              |
| -------------- | -------- | ------------------------------------------------------------------------ |
| `name`         | yes      | Unique task name (also used to select tasks on the command line)         |
| `watch`        | yes      | Glob patterns (relative to the config's directory) that trigger the task |
| `steps`        | yes      | Shell commands, run in order with `sh -c`; the first failure stops the run |
| `ignore`       | no       | Extra ignore globs, added to the global ones                             |
| `cwd`          | no       | Working directory, relative to the config's directory (default `.`)      |
| `env`          | no       | Extra environment variables, e.g. `{ NO_COLOR = "1" }`                   |
| `run_on_start` | no       | Run once immediately on startup (default `false`)                        |

Globs use `*` within a single path component and `**` across directories, so `src/**/*.rs` matches `src/a/b/c.rs` but `*.rs` does not match `src/main.rs`.

### Environment passed to steps

| Variable          | Value                                                        |
| ----------------- | ------------------------------------------------------------ |
| `TRIPWIRE_TASK`   | Name of the running task                                     |
| `TRIPWIRE_FILE`   | First changed file (empty on start / manual re-run)          |
| `TRIPWIRE_FILES`  | All files changed in this burst, newline-separated           |

```toml
[[task]]
name  = "docs"
watch = ["**/*.md"]
ignore = ["CHANGELOG.md"]
steps = ["echo \"changed: $TRIPWIRE_FILES\""]
env   = { NO_COLOR = "1" }
```

## How it works

```
tripwire.toml ─► watcher (notify) ─► one Worker per task ─► Job (sh -c step…)
                                          │                       │
                              debounce + cancel-on-change         ▼
                                                           UiEvents ─► TUI / plain log
```

| Module        | Role                                                                 |
| ------------- | -------------------------------------------------------------------- |
| `config.rs`   | Loads and validates `tripwire.toml`, compiles globs                  |
| `watcher.rs`  | One recursive `notify` watch; routes changed paths to matching tasks |
| `runner.rs`   | Per-task worker: cancel, debounce, spawn steps, stream output        |
| `event.rs`    | Events from runner to UI; output sanitising and formatting           |
| `tui.rs`      | `ratatui` interface with history and output panes                    |
| `headless.rs` | Plain-text front end                                                 |
| `main.rs`     | CLI, wiring, signal handling and graceful shutdown                   |

Each step runs in its own session (`setsid`), so the shell and everything it spawns can be signalled as one unit and can't write over the TUI. Ctrl-C / SIGTERM cancels all in-flight runs and waits for their process groups to exit.

## Development

ForgeWatch develops itself: the bundled `tripwire.toml` runs `cargo clippy` and `cargo test` on every change.

```bash
cargo run -- check     # watch and test ForgeWatch with itself
cargo test
```

## Built with

[tokio](https://tokio.rs) · [notify](https://github.com/notify-rs/notify) · [ratatui](https://ratatui.rs) · [crossterm](https://github.com/crossterm-rs/crossterm) · [clap](https://github.com/clap-rs/clap) · [globset](https://github.com/BurntSushi/ripgrep/tree/master/crates/globset) · [serde](https://serde.rs) / [toml](https://github.com/toml-rs/toml)

## License

Add a license of your choice (e.g. MIT) and update this section.
