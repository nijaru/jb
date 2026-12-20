//! One detached owner per execution. A locked file proves ownership without
//! trusting a saved PID. Only the owner ever signals the child's process group.
use crate::core::{
    Database, Job, Paths, Status, kill_process_group, process_group_exists, remove_file_if_same,
};
use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::{
    fs::{FileExt, OpenOptionsExt},
    process::{CommandExt, ExitStatusExt},
};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(50);

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Submission {
    pub command: String,
    pub cwd: std::path::PathBuf,
    pub project: std::path::PathBuf,
    pub name: Option<String>,
    pub timeout_secs: Option<u64>,
    pub idempotency_key: Option<String>,
    pub retry_of: Option<String>,
}

pub fn submit(job: &Submission) -> Result<Job> {
    let mut owner = Command::new(std::env::current_exe()?)
        .arg("supervise")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = owner.stdin.take().expect("piped supervisor stdin");
    serde_json::to_writer(&mut input, job)?;
    drop(input);
    let mut line = String::new();
    BufReader::new(owner.stdout.take().expect("piped supervisor stdout")).read_line(&mut line)?;
    ensure!(
        !line.is_empty(),
        "supervisor exited before confirming submission"
    );
    let reply: Result<Job, String> = serde_json::from_str(&line)?;
    reply.map_err(anyhow::Error::msg)
}

// A disconnected submitter must not abort an admitted job.
fn reply(value: Result<&Job, String>) {
    if let Ok(encoded) = serde_json::to_string(&value) {
        let _ = writeln!(std::io::stdout(), "{encoded}");
    }
}

pub fn serve() -> Result<()> {
    let result = supervise();
    if let Err(error) = &result {
        reply(Err(format!("{error:#}")));
    }
    result
}

fn supervise() -> Result<()> {
    nix::unistd::setsid()?;
    let shutdown = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGTERM, shutdown.clone())?;
    let request: Submission = serde_json::from_reader(std::io::stdin())?;
    let paths = Paths::new()?;
    let db = Database::open(&paths)?;
    // Clean takes the exclusive directory lock before removing log files.
    // Holding it across admission keeps a newly committed log row visible to
    // clean before the lock is released.
    let history = paths.observe_history()?;
    let tx = db.admission()?;
    if let Some(key) = &request.idempotency_key
        && let Some(existing) = db.get_by_idempotency_key(key)?
    {
        ensure!(
            existing.command == request.command
                && existing.cwd == request.cwd
                && existing.name == request.name
                && existing.timeout_secs == request.timeout_secs,
            "idempotency key already used for a different request"
        );
        drop(tx);
        reply(Ok(&existing));
        return Ok(());
    }
    if let Some(name) = &request.name {
        ensure!(!name.is_empty(), "job name cannot be empty");
        ensure!(
            db.name_in_use(name)?.is_none(),
            "name '{name}' is already active"
        );
    }
    let mut job = Job::new(
        db.generate_id()?,
        request.command,
        request.cwd,
        request.project,
    );
    job.name = request.name;
    job.timeout_secs = request.timeout_secs;
    job.idempotency_key = request.idempotency_key;
    job.retry_of = request.retry_of;
    let control = paths.control(&job.id);
    let lease = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&control)?;
    lease.try_lock()?;
    lease.set_len(0)?;
    if let Err(error) = paths.secure_file(&control) {
        let _ = std::fs::remove_file(&control);
        return Err(error);
    }

    // Prepare the log before the caller can observe the job. Opening it after
    // replying would race a follower against truncation of a reused filename.
    let log_path = paths.log_file(&job.id);
    let log = match File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&log_path)
    {
        Ok(log) => match paths.secure_file(&log_path) {
            Ok(()) => log,
            Err(error) => {
                let _ = std::fs::remove_file(&log_path);
                let _ = std::fs::remove_file(&control);
                return Err(error);
            }
        },
        Err(error) => {
            let _ = std::fs::remove_file(&control);
            return Err(error.into());
        }
    };
    if let Err(error) = db.insert(&job) {
        let _ = std::fs::remove_file(&log_path);
        let _ = std::fs::remove_file(&control);
        return Err(error);
    }
    if let Err(error) = tx.commit() {
        let _ = std::fs::remove_file(&log_path);
        let _ = std::fs::remove_file(&control);
        return Err(error.into());
    }
    drop(history);
    reply(Ok(&job));

    let outcome = execute(&db, &job, &lease, &shutdown, log);
    let (status, code, signal) = match outcome {
        Ok(result) => result,
        Err(error) => {
            if let Ok(mut log) = File::options().append(true).open(paths.log_file(&job.id)) {
                let _ = writeln!(log, "jb: {error:#}");
            }
            (Status::Interrupted, None, None)
        }
    };
    // Keep clean from deleting the terminal row until its control file is
    // gone, so the same ID cannot be admitted while we still hold the lease.
    let _history = paths.observe_history()?;
    loop {
        match db.finish_with_signal(&job.id, status, code, signal) {
            Ok(_) => break,
            Err(error) if is_transient_db_lock(&error) => {
                std::thread::sleep(POLL);
            }
            Err(error) => return Err(error),
        }
    }
    remove_file_if_same(&control, &lease)?;
    Ok(())
}

fn is_transient_db_lock(error: &anyhow::Error) -> bool {
    matches!(
        error
            .downcast_ref::<rusqlite::Error>()
            .and_then(rusqlite::Error::sqlite_error_code),
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    )
}

// Independent bytes let force escalate a graceful stop without a lost update.
pub fn request_stop(paths: &Paths, id: &str, force: bool) -> Result<()> {
    let lease = File::options().write(true).open(paths.control(id))?;
    lease.write_all_at(&[1], u64::from(force))?;
    Ok(())
}

fn cancellation(lease: &File, shutdown: &AtomicBool) -> Result<Option<(Status, bool)>> {
    let mut flags = [0; 2];
    lease.read_at(&mut flags, 0)?;
    Ok(if shutdown.load(Ordering::Acquire) {
        Some((Status::Interrupted, false))
    } else if flags != [0, 0] {
        Some((Status::Stopped, flags[1] != 0))
    } else {
        None
    })
}

fn execute(
    db: &Database,
    job: &Job,
    lease: &File,
    shutdown: &AtomicBool,
    mut log: File,
) -> Result<(Status, Option<i32>, Option<i32>)> {
    if let Some((status, _)) = cancellation(lease, shutdown)? {
        return Ok((status, None, None));
    }
    db.use_nonblocking_writes()?;
    let spawned = (|| -> std::io::Result<Child> {
        let stdout = log.try_clone()?;
        let stderr = log.try_clone()?;
        Command::new("/bin/sh")
            .args(["-c", &job.command])
            .current_dir(&job.cwd)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .process_group(0)
            .spawn()
    })();
    let mut child = match spawned {
        Ok(child) => {
            drop(log);
            child
        }
        Err(error) => {
            let _ = writeln!(&mut log, "jb: launch command: {error}");
            return Ok((Status::Failed, None, None));
        }
    };
    let started = Instant::now();
    let pid = child.id();
    let result = (|| {
        let mut pending = true;
        loop {
            if pending {
                match db.mark_running(&job.id, pid) {
                    Ok(true) => pending = false,
                    Ok(false) => anyhow::bail!("job no longer pending"),
                    Err(error) if is_transient_db_lock(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            if let Some(exit) = child.try_wait()? {
                let code = exit.code().or_else(|| exit.signal().map(|s| 128 + s));
                return Ok((
                    if exit.success() {
                        Status::Completed
                    } else {
                        Status::Failed
                    },
                    code,
                    exit.signal(),
                ));
            }
            let cancel = cancellation(lease, shutdown)?.or_else(|| {
                job.timeout_secs
                    .filter(|&s| started.elapsed().as_secs() >= s)
                    .map(|_| (Status::Timeout, false))
            });
            if let Some((status, force)) = cancel {
                if !force {
                    graceful(&mut child, lease)?;
                }
                return Ok((status, None, None));
            }
            std::thread::sleep(POLL);
        }
    })();
    // Also reap descendants left in the group after a normal leader exit.
    if process_group_exists(pid).with_context(|| format!("check process group {pid}"))? {
        kill_process_group(pid, true).with_context(|| format!("kill process group {pid}"))?;
    }
    child.wait()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_group_exists(pid).with_context(|| format!("check process group {pid}"))? {
        if Instant::now() >= deadline {
            anyhow::bail!("process group {pid} survived termination");
        }
        std::thread::sleep(POLL);
    }
    result
}

fn graceful(child: &mut Child, lease: &File) -> Result<()> {
    kill_process_group(child.id(), false)
        .with_context(|| format!("send TERM to process group {}", child.id()))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        child.try_wait()?;
        let exists = process_group_exists(child.id())
            .with_context(|| format!("check process group {}", child.id()))?;
        if !exists || lease.metadata()?.len() > 1 {
            break;
        }
        std::thread::sleep(POLL);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_does_not_wait_for_running_update() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths::with_root(tmp.path().to_owned());
        let db = Database::open(&paths)?;
        let cwd = tmp.path().to_owned();
        let mut job = Job::new("abcd".into(), "sleep 3".into(), cwd.clone(), cwd);
        job.timeout_secs = Some(1);
        db.insert(&job)?;
        let writer = rusqlite::Connection::open(paths.database())?;
        writer.execute_batch("BEGIN IMMEDIATE")?;
        // Release even on regression so the test fails instead of hanging.
        let (release, done) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _ = done.recv_timeout(Duration::from_secs(5));
            drop(writer);
        });
        let outcome = execute(
            &db,
            &job,
            &tempfile::tempfile()?,
            &AtomicBool::new(false),
            tempfile::tempfile()?,
        )?;
        drop(release);
        holder.join().unwrap();
        assert_eq!(outcome.0, Status::Timeout);
        Ok(())
    }
}
