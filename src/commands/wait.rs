use crate::core::{Database, Job, Paths, parse_duration};
use anyhow::Result;
use std::time::{Duration, Instant};

pub fn wait(db: &Database, paths: &Paths, mut job: Job, timeout: Option<u64>) -> Result<Job> {
    let start = Instant::now();
    while !job.status.is_terminal() {
        if timeout.is_some_and(|s| start.elapsed().as_secs() >= s) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        job = db.observe(paths, &job.id)?;
    }
    Ok(job)
}

pub fn execute(id: String, timeout: Option<String>, json: bool) -> Result<i32> {
    let paths = Paths::new()?;
    let db = Database::open(&paths)?;
    let _history = paths.observe_history()?;
    let timeout = timeout.as_deref().map(parse_duration).transpose()?;
    let job = wait(&db, &paths, db.resolve(&id)?, timeout)?;
    if !job.status.is_terminal() {
        if json {
            println!("{}", serde_json::json!({"wait_timeout":true,"job":job}));
        } else {
            eprintln!("Wait timed out; job still active");
        }
        return Ok(124);
    }
    if json {
        super::run::print_job(&job, true)?;
    } else {
        eprintln!("Job {} finished: {}", job.id, job.status);
    }
    Ok(job.status.cli_exit_code(job.exit_code))
}
