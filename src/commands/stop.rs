use crate::core::{Database, Paths, Status};
use anyhow::{Result, ensure};

pub fn execute(id: String, force: bool, json: bool) -> Result<()> {
    let paths = Paths::new()?;
    let db = Database::open(&paths)?;
    let _history = paths.observe_history()?;
    let mut job = db.resolve(&id)?;
    if !job.status.is_terminal() {
        if let Err(err) = crate::supervisor::request_stop(&paths, &job.id, force)
            && !db.get(&job.id)?.is_some_and(|j| j.status.is_terminal())
        {
            return Err(err);
        }
        job = super::wait::wait(&db, &paths, job, None)?;
    }
    if json {
        super::run::print_job(&job, true)?;
    } else {
        println!("{}: {}", job.id, job.status);
    }
    ensure!(
        job.status != Status::Interrupted,
        "supervision lost; command may still be running"
    );
    Ok(())
}
