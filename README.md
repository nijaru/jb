# jb

[![Crates.io](https://img.shields.io/crates/v/jb)](https://crates.io/crates/jb)
[![CI](https://github.com/nijaru/jb/actions/workflows/ci.yml/badge.svg)](https://github.com/nijaru/jb/actions)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

> [!NOTE]
> Starting with 0.0.18, jb runs finite jobs without a shared daemon. For long-running services, use [Pitchfork](https://github.com/jdx/pitchfork).
> Finish existing jobs and stop the old daemon before upgrading. Don't run both versions against the same database; new commands hold the legacy lock while active.

Run background jobs that survive terminal disconnect. Track status and retrieve output anytime.

## Install

```bash
# Homebrew
brew install nijaru/tap/jb

# Cargo
cargo install jb
```

## Quick Start

```bash
$ jb run "cargo build --release"
a3x9

$ jb list
ID         STATUS       EXIT   NAME         COMMAND
a3x9       running      -      -            cargo build --release

$ jb logs a3x9 --follow
   Compiling foo v0.1.0
   ...

$ jb status a3x9
Status: completed
Exit: 0
```

## Commands

| Command | Purpose |
| --- | --- |
| `jb run <cmd>` | Start background job |
| `jb run <cmd> --follow` | Start and stream output |
| `jb run <cmd> --wait` | Start and wait silently |
| `jb run <cmd> --timeout 30s` | Set a timeout |
| `jb list` (or `jb ls`) | List last 10 jobs |
| `jb list -n 20` | List last 20 jobs |
| `jb list -a` | List all jobs |
| `jb list --failed` | List failed jobs |
| `jb logs <id>` | View output (colorized) |
| `jb logs <id> --tail` | Last 50 lines |
| `jb logs <id> --tail N` | Last N lines |
| `jb logs <id> --follow` | Stream output until done |
| `jb logs <id> --pager` | View in pager (`less -R`) |
| `jb status <id>` | Job details |
| `jb stop <id>` | Stop job (TERM, then KILL after 2s) |
| `jb stop <id> --force` | Skip graceful stop |
| `jb wait <id>` | Block until done |
| `jb wait <id> --timeout 5m` | Bound the wait |
| `jb retry <id>` | Re-run job |
| `jb clean` | Remove old jobs by completion time |

## Features

- Short memorable IDs (`a3x9`)
- Clean output (last 10 jobs by default)
- Color-coded status and logs (error/warn/info/debug)
- Shell completions (bash, zsh, fish)
- JSON output (`--json`)
- Survives terminal disconnect
- One detached supervisor per job, with no persistent daemon
- Uses private state and log files
- Rejects ambiguous job selectors instead of guessing
- `jb run --wait`, `jb wait`, and `jb logs --follow` return the job outcome: 0 for success, the recorded failure code for failed jobs, 124 for timeout, and 1 for stopped/interrupted jobs
- `--json` is supported by `list`, `status`, `run`, `wait`, `stop`, and `retry`; `run --follow` cannot be combined with it
- Respects `NO_COLOR` environment variable

Job IDs may be abbreviated only when the prefix matches one job. Exact names resolve to the most recent job with that name; empty or ambiguous selectors are errors.

Timeouts and manual stops terminate the whole process group. Leftover descendants are also terminated when the job leader exits. A timeout records `timeout`; a manual stop records `stopped`; `--force` skips the two-second graceful-stop window. If a supervisor dies, jb reports `interrupted` on the next observation. The command might still be running. Verify it has stopped before starting a new run; `retry` refuses interrupted jobs. jb never signals a stored PID.

Each job runs through `/bin/sh -c` with the submitter’s environment. A retry uses the original command, directory and timeout, but the current environment. It gets a new ID and records the original ID as `retry_of`. Reusing `--key` returns the existing job if the command, directory, name and timeout match; otherwise it fails.

`jb wait --timeout` only limits observation. Both kinds of timeout return 124. With `--json`, a wait deadline returns `{"wait_timeout":true,"job":...}` rather than a terminal job. If the shell dies by signal, the job records `signal` and returns 128 plus the signal number.

`clean` refuses to delete history while `wait`, `stop`, `logs`, or `status` is reading it, or while a job is being admitted or finalized. `logs --follow` streams raw bytes, including partial lines; `--tail` limits only the initial history. Non-UTF-8 log data is passed through. `retry` fails before creating a job if its original working directory no longer exists.

## vs nohup

```bash
nohup cmd > /tmp/log-$$.txt 2>&1 &
echo $!

jb run "cmd"
jb logs <id>
```

## Shell Completions

```bash
# Install once (recommended)
jb completions zsh --install
jb completions bash --install
jb completions fish --install

# Or generate to stdout
jb completions zsh > ~/.zsh/completions/_jb
```

## License

MIT
