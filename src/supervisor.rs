//! One detached owner per execution. A locked file proves ownership without
//! trusting a saved PID. Only the owner ever signals the child's process group.
use crate::core::{Database, Job, Paths, Status, kill_process_group, process_group_exists};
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
    serde_json::to_writer(owner.stdin.take().unwrap(), job)?;
    let mut line = String::new();
    BufReader::new(owner.stdout.take().unwrap()).read_line(&mut line)?;
    ensure!(
        !line.is_empty(),
        "supervisor exited before confirming submission"
    );
    let reply: Result<Job, String> = serde_json::from_str(&line)?;
    reply.map_err(anyhow::Error::msg)
}

// A disconnected submitter must not abort an admitted job.
fn reply(value: Result<&Job, String>) {
    let _ = writeln!(
        std::io::stdout(),
        "{}",
        serde_json::to_string(&value).unwrap()
    );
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
    db.insert(&job)?;
    tx.commit()?;
    reply(Ok(&job));

    let outcome = execute(&db, &paths, &job, &lease, &shutdown);
    let (status, code, signal) = match outcome {
        Ok(result) => result,
        Err(error) => {
            if let Ok(mut log) = File::options().append(true).open(paths.log_file(&job.id)) {
                let _ = writeln!(log, "jb: {error:#}");
            }
            (Status::Interrupted, None, None)
        }
    };
    loop {
        match db.finish_with_signal(&job.id, status, code, signal) {
            Ok(_) => break,
            Err(e)
                if e.downcast_ref::<rusqlite::Error>()
                    .and_then(rusqlite::Error::sqlite_error_code)
                    == Some(rusqlite::ErrorCode::DatabaseBusy) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    std::fs::remove_file(control)?;
    Ok(())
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
    Ok(if shutdown.load(Ordering::Relaxed) {
        Some((Status::Interrupted, false))
    } else if flags != [0, 0] {
        Some((Status::Stopped, flags[1] != 0))
    } else {
        None
    })
}

fn execute(
    db: &Database,
    paths: &Paths,
    job: &Job,
    lease: &File,
    shutdown: &AtomicBool,
) -> Result<(Status, Option<i32>, Option<i32>)> {
    let log = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(paths.log_file(&job.id))?;
    if let Some((status, _)) = cancellation(lease, shutdown)? {
        return Ok((status, None, None));
    }
    let mut child = Command::new("/bin/sh")
        .args(["-c", &job.command])
        .current_dir(&job.cwd)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .context("launch command")?;
    let started = Instant::now();
    let pid = child.id();
    let result = (|| {
        ensure!(db.mark_running(&job.id, pid)?, "job no longer pending");
        loop {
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
    if process_group_exists(pid)? {
        kill_process_group(pid, true)?;
    }
    child.wait()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while process_group_exists(pid)? && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    result
}

fn graceful(child: &mut Child, lease: &File) -> Result<()> {
    kill_process_group(child.id(), false)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        child.try_wait()?;
        if !process_group_exists(child.id())? || lease.metadata()?.len() > 1 {
            break;
        }
        std::thread::sleep(POLL);
    }
    Ok(())
}
