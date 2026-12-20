use crate::core::{Database, Paths, Status};
use anyhow::{Result, ensure};

pub fn execute(id: String, json: bool) -> Result<()> {
    let paths = Paths::new()?;
    let db = Database::open(&paths)?;
    let resolved = db.resolve(&id)?;
    let job = db.observe(&paths, &resolved.id)?;
    ensure!(
        job.status.is_terminal(),
        "job {} is still {}",
        job.id,
        job.status
    );
    ensure!(
        job.status != Status::Interrupted,
        "cannot retry an interrupted job: verify the original command has stopped before submitting a new run"
    );
    ensure!(
        job.cwd.is_dir(),
        "working directory no longer exists: {}",
        job.cwd.display()
    );
    let request = crate::supervisor::Submission {
        command: job.command,
        cwd: job.cwd,
        project: job.project,
        name: job.name,
        timeout_secs: job.timeout_secs,
        idempotency_key: None,
        retry_of: Some(job.id),
    };
    super::run::print_job(&crate::supervisor::submit(&request)?, json)
}
