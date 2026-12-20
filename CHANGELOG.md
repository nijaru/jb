# Changelog

All notable changes to this project will be documented in this file.

## [0.0.18] - 2026-12-19

- Keep enforcing timeouts and stop requests when SQLite is busy after launch.

- Replaced the shared daemon with one detached supervisor per execution.
  Finish active jobs and stop the old daemon before upgrading.
- Jobs inherit the caller's environment. Retries record their parent ID,
  and interrupted jobs cannot be retried automatically.
- Added signal details and structured wait timeouts. Conflicting uses of
  an idempotency key now fail.
- Live logs honor `--tail` and display progress without waiting for a newline.
  Cleanup measures age from completion and refuses to race active readers.
- Hardened admission and finalization with the history lock so cleanup cannot
  race log creation or control-file removal; reused IDs cannot unlink another
  job's control file. Supervisors release the lock after short admission and
  terminal publication, so `clean` still works while a job runs.
- Log preparation now happens before a job becomes visible, avoiding a follower
  truncation race. Launch failures record `failed` instead of `interrupted`,
  and transient database locks during admission or completion are retried.
- Fixed `logs --pager` when colors are disabled, preserved non-UTF-8 logs,
  CRLF, and missing trailing newlines when colorizing, and made `status` line
  counting byte-safe. `--follow` now rejects `--json` and conflicts with `--wait`.
- Clean rejects out-of-range age thresholds without deleting recent jobs and
  only removes orphaned `.log` files. Schema migrations are idempotent, newer
  schemas are refused, and new commands hold the legacy daemon lock while active.
- Empty names and retries with missing original directories fail before a job
  is created. System status uses one grouped query instead of seven counts.

## [0.0.17] - 2026-07-30

### Changed

- Job lifecycle ownership now lives in one daemon task per job. Stop and
  shutdown wait for process-group termination and child reaping before
  publishing terminal state; surviving descendants are escalated even when the
  shell leader exits on SIGTERM.
- Terminal publication retries transient SQLite failures while preserving the
  actual outcome and waiting stop requests.
- Daemon startup uses an advisory singleton lock and performs stale-socket
  cleanup only after acquiring it; shutdown drains IPC handlers and job tasks.
- Private state directories and files are explicitly owner-only on Unix.
- Job selectors reject empty values and ambiguous prefixes instead of silently
  choosing a job.
- `run --wait`, `wait`, and `logs --follow` return meaningful exit codes for
  failed, timed-out, stopped, and interrupted jobs.

### Tests

- Added subprocess coverage for concurrent daemon startup, stop escalation,
  descendant cleanup on stop/timeout/shutdown, transient database locks,
  outcome exit codes, and state-file permissions.

## [0.0.16] - 2026-07-02

### Fixed

- **Stop/completion status race** — `stop_job` and `run_job` completion handler could overwrite each other's terminal status in the DB. `update_finished` now uses CAS (`WHERE status = 'running'`).
- **Pre-start failures stuck as Pending** — jobs that failed before reaching `running` (e.g. bad CWD) couldn't be marked Failed after the CAS change. Added `update_finished_direct` for unconditional transitions.
- **`Cargo.lock` was gitignored** on a binary crate — now tracked for reproducible builds.

### Changed

- `jb status` (system view) uses `COUNT(*)` queries instead of loading all jobs into memory.
- `db.list()` parameterizes `LIMIT` clause instead of string interpolation.
- `query_jobs` takes `Option<Status>` directly; `--failed` override resolved in `execute()`.
- Better error message when daemon is unreachable on `jb stop` — tells user to run `jb daemon` to recover.
- `ctrlc_handler` logs debug warning on duplicate registration instead of silently ignoring.

### Removed

- `CLAUDE.md` symlink (chezmoi artifact, not tracked).
- `ai/` review files, journal, stale brief — pruned to architecture/decisions/brief only.
- Personal patterns from `.gitignore` (swp, swo, idea, vscode).

## [0.0.15] - 2026-04-18

### Added

- `Status::Timeout` — jobs killed by `--timeout` now report a distinct status instead of `Stopped`, so `jb list` can tell a manual stop from a timeout kill.
- `Response::WaitTimeout` IPC variant — `jb wait --timeout` no longer string-matches the daemon's error prose.

### Fixed

- **Orphan recovery could signal a recycled PID** — on daemon restart, jobs in Running/Pending are now marked `Interrupted` unconditionally. `is_process_alive` is unreliable under PID reuse and the daemon has no child handle to reclaim the job with.
- **Orphan recovery clobbered live daemon-managed jobs** — `recover_orphans` is daemon-startup only now. Client commands (`list`, `status`, `wait`, `logs`) no longer call it; a client running concurrently with the daemon was marking active jobs `Interrupted`.
- **Timeout status lost when SIGTERM succeeded** — child exiting after SIGTERM was being reported as `Failed` via the signal exit code. Once timeout is decided, status is `Timeout` regardless of how the child exited.
- **`jb stop` could signal an unrelated process when daemon was unreachable** — the PID-signalling fallback in `stop_without_daemon` is gone; Running jobs now require the daemon and Pending jobs still mark `Stopped` directly.
- **`db.delete_old` could silently skip a new terminal status** — allowlist (unfiltered) and denylist (status filter) branches now derive from `Status::terminal_strs`, keeping them in sync if a variant is added.
- **`jb retry` on a non-terminal job returned an opaque name-collision error** — rejected up front with a clear UserError.
- **Child not awaited after SIGKILL** in the timeout escalation path — explicit `child.wait().await` instead of relying on tokio's drop-time reaping.
- **LIKE metacharacters in `db.get`** — `jb logs %` no longer glob-matches jobs; `%`, `_`, `\` are rejected.
- **Corrupt `created_at` silently swapped in `Utc::now()`** — now logs a warn with the job id and raw value before falling back.

### Changed

- `follow_logs` is async and uses `tokio::time::sleep`; `ctrlc_handler` uses `sigaction` instead of the legacy `signal(2)` API.
- Dead `context` column dropped from the `jobs` schema (feature removed in 0.0.14; old DBs keep a harmless NULL column).
- Clippy `collapsible_if` fix in a test helper, unblocking CI on Rust 1.95 stable.

## [0.0.14] - 2026-02-23

### Added

- `jb run --dir <path>` to specify working directory (defaults to current directory)
- `jb` with no arguments now shows the job list
- Comprehensive test suite: 96 tests (up from 55), covering spawner lifecycle, IPC protocol, and command handler logic

### Removed

- `jb run --context` metadata flag (unused, no workflows depended on it)

### Fixed

- **Non-deterministic job resolution by prefix** — prefix match query now always returns the most recently created job
- **`jb clean --status running` could delete running jobs** — non-terminal guard was dropped when a status filter was applied
- **Jobs stuck in Pending on spawn failure** — if process spawn fails (bad cwd, permission denied on log file), job is now marked Failed instead of left Pending forever
- **DB status updates silently swallowed** — `update_finished` errors in job result handler now logged rather than discarded with `let _ =`
- **PID 0 stored on spawn edge case** — propagates error instead of writing sentinel value that breaks orphan recovery
- **Panic in `jb stop`/`jb wait` with concurrent `jb clean`** — `unwrap()` on re-fetched job replaced with proper error
- **`Paths::new()` panicked if HOME unset** — now returns `Result` and propagates a clean error
- **Log file race in `jb clean`** — per-file DB query replaces snapshot HashSet, eliminating window where newly spawned job's log could be deleted

### Changed

- `Response::UserError` IPC variant for user-recoverable errors (name in use) — previously relied on string-matching prose error messages
- `spawn_job` is now a regular fn (was incorrectly marked `async`)
- Mutex acquisition order in shutdown fixed to prevent potential deadlock
- Dead oneshot completion channel removed from `RunningJob`
- `recover_orphans` logs errors via `warn!` instead of silently discarding
- `jb status` line count uses `BufReader` instead of loading full log into memory
- `PAGER` env var split on whitespace — `PAGER="less -R"` now works correctly

## [0.0.13] - 2026-01-06

### Added

- **Log colorization** — `jb logs` colorizes output by log level (error/warn/info/debug) when writing to a terminal; respects `NO_COLOR`
- `jb run --follow` and `jb logs --follow` print colorized output while streaming

### Fixed

- Race condition in follow mode where orphan recovery could interfere with the running job check

## [0.0.12] - 2025-12-23

### Removed

- `jb skill` subcommand (not effective enough to justify maintenance)

## [0.0.11] - 2025-12-23

### Changed

- **Names unique while running**
  - Can't create job with `--name X` if another job named X is pending/running
  - Name is released when job completes, can be reused
  - `jb logs <name>` returns most recent job with that name

### Removed

- `--latest` flag (no longer needed, name always resolves to most recent)

## [0.0.10] - 2025-12-22

### Changed

- **Event-based job monitoring** replaces 100ms polling
  - Uses `tokio::select!` for instant process exit detection
  - Lower CPU usage, instant completion detection

- **Graceful timeout escalation**
  - Previously: Immediate SIGKILL on timeout
  - Now: SIGTERM → 2s wait → SIGKILL
  - Processes that handle SIGTERM get time to cleanup

- **Efficient `--tail` for large logs**
  - Previously: Loaded entire file into memory
  - Now: Seek-based backward scan, works with GB files

### Fixed

- Deduplicated `kill_process_group` to `core/` shared module

## [0.0.9] - 2025-12-21

### Fixed

- **Process group signaling for reliable job termination**
  - `jb stop` now uses `killpg` to signal entire process group
  - Previously: Only killed shell wrapper, leaving child processes running
  - Now: `jb run "source .env && ./app"` works without `exec` workaround
  - Timeout (`-t`) kills all children on expiry
  - Daemon shutdown cleanly terminates all process groups

- **Smart orphan recovery on daemon restart**
  - Checks if orphaned job's PID is still alive before marking interrupted
  - Live processes: kept as "running", can be stopped normally
  - Dead processes: correctly marked as "interrupted"
  - Recovery runs on: list, status, logs, wait commands

## [0.0.8] - 2025-12-21

### Added

- `jb ls` alias for `jb list`
- `-t` short flag for `jb clean --older-than`
- `-a` short flag for `jb clean --all`

### Changed

- Improved `jb clean` help text and output
- Refactored job resolution into shared helper (internal)

### Fixed

- `jb logs --follow` no longer reopens database every poll

## [0.0.7] - 2025-12-20

### Added

- Graceful daemon shutdown on SIGTERM/SIGINT
- Running jobs marked as interrupted on shutdown

### Fixed

- Cleanup of socket and PID files on daemon exit

## [0.0.6] - 2025-12-20

### Added

- Color output for job status in `jb list`
- Shell completions via `jb completions <shell> [--install]` (bash, zsh, fish)

### Fixed

- UTF-8 truncation bug that could panic on multi-byte characters

## [0.0.5] - 2025-12-20

### Changed

- `jb list` now shows last 10 jobs by default (was all jobs)
- Removed project-scoped filtering for simpler mental model

### Added

- `-n` flag to limit number of jobs shown
- `-a` flag to show all jobs
- `--failed` filter shortcut for `--status failed`
- Comprehensive test suite (33 unit tests)
- CI now runs `cargo test`

## [0.0.4] - 2025-12-19

### Added

- Homebrew tap: `brew install nijaru/tap/jb`

## [0.0.3] - 2025-12-18

### Added

- `jb logs --follow` to stream output until job completes
- `jb run --follow` to start and stream output
- Exit code column in `jb list`

## [0.0.2] - 2025-12-17

### Changed

- Short 4-character alphanumeric IDs (e.g., `a3x9`)
- Orphan job recovery on daemon restart
- Multiple daemon prevention via PID lock

### Fixed

- All clippy pedantic warnings

## [0.0.1] - 2025-12-16

Initial release.

### Added

- `jb run <cmd>` to start background jobs
- `jb run --wait` to block until completion
- `jb run -t <duration>` for timeout
- `jb run -k <key>` for idempotency
- `jb list` to show jobs
- `jb status [id]` for system/job status
- `jb logs <id>` to view output
- `jb stop <id>` to terminate jobs
- `jb wait <id>` to wait for completion
- `jb retry <id>` to re-run jobs
- `jb clean` to remove old jobs
- `--json` flag for structured output
- Daemon auto-start on first command
