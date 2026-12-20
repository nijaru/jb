use crate::core::{Database, Paths, Status};
use anyhow::Result;

pub fn execute(id: Option<String>, json: bool) -> Result<()> {
    let paths = Paths::new()?;
    let db = Database::open(&paths)?;
    let _history = paths.observe_history()?;

    match id {
        Some(id) => show_job_status(&db, &paths, &id, json),
        None => show_system_status(&db, json),
    }
}

fn show_job_status(db: &Database, paths: &Paths, id: &str, json: bool) -> Result<()> {
    let resolved = db.resolve(id)?;
    let job = db.observe(paths, &resolved.id)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&job)?);
        return Ok(());
    }

    println!("ID:       {}", job.id);
    if let Some(name) = &job.name {
        println!("Name:     {name}");
    }
    println!("Status:   {}", job.status);
    println!("Command:  {}", job.command);
    println!("Project:  {}", job.project.display());
    println!("CWD:      {}", job.cwd.display());
    println!("Created:  {}", job.created_at);
    if let Some(started) = job.started_at {
        println!("Started:  {started}");
    }
    if let Some(finished) = job.finished_at {
        println!("Finished: {finished}");
    }
    if let Some(pid) = job.pid {
        println!("PID:      {pid}");
    }
    if let Some(parent) = job.retry_of {
        println!("Retry of: {parent}");
    }
    if let Some(signal) = job.signal {
        println!("Signal:   {signal}");
    }
    if let Some(code) = job.exit_code {
        println!("Exit:     {code}");
    }
    if let Some(lines) = count_lines(&paths.log_file(&job.id))? {
        println!("Output:   {lines} lines");
    }

    Ok(())
}

fn count_lines(path: &std::path::Path) -> Result<Option<u64>> {
    use std::io::Read;

    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut buf = [0u8; 8192];
    let mut lines = 0u64;
    let mut last = None;
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        for &byte in &buf[..read] {
            if byte == b'\n' {
                lines += 1;
            }
            last = Some(byte);
        }
    }
    if last.is_some_and(|byte| byte != b'\n') {
        lines += 1;
    }
    Ok(Some(lines))
}

fn show_system_status(db: &Database, json: bool) -> Result<()> {
    let counts = db.counts()?;
    let count = |status: Status| counts.get(&status).copied().unwrap_or(0);
    let pending = count(Status::Pending);
    let running = count(Status::Running);
    let completed = count(Status::Completed);
    let failed = count(Status::Failed);
    let stopped = count(Status::Stopped);
    let interrupted = count(Status::Interrupted);
    let timeout = count(Status::Timeout);
    let total: usize = counts.values().sum();

    if json {
        let status = serde_json::json!({
            "jobs": {
                "pending": pending,
                "running": running,
                "completed": completed,
                "failed": failed,
                "stopped": stopped,
                "interrupted": interrupted,
                "timeout": timeout,
                "total": total
            }
        });
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }

    println!(
        "Jobs:     {} pending, {} running, {} completed, {} failed, {} stopped, {} interrupted, {} timeout ({} total)",
        pending, running, completed, failed, stopped, interrupted, timeout, total
    );

    Ok(())
}
