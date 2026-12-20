use crate::core::{Job, UserError, detect_project, parse_duration};
use anyhow::{Context, Result, bail, ensure};
use std::env;
use std::path::PathBuf;

#[allow(clippy::fn_params_excessive_bools, clippy::too_many_arguments)]
pub fn execute(
    command: String,
    name: Option<String>,
    timeout: Option<String>,
    dir: Option<String>,
    key: Option<String>,
    wait: bool,
    follow: bool,
    json: bool,
) -> Result<i32> {
    if follow && json {
        bail!(UserError::new(
            "--follow cannot be combined with --json; use --wait --json"
        ));
    }
    let cwd = match dir {
        Some(dir) => {
            let cwd = PathBuf::from(&dir)
                .canonicalize()
                .with_context(|| format!("directory not found: {dir}"))?;
            ensure!(cwd.is_dir(), "not a directory: {dir}");
            cwd
        }
        None => env::current_dir()?,
    };
    let project = detect_project(&cwd);
    let timeout_secs = timeout
        .as_ref()
        .map(|value| parse_duration(value))
        .transpose()?;

    let job = crate::supervisor::submit(&crate::supervisor::Submission {
        command,
        cwd,
        project,
        name,
        timeout_secs,
        idempotency_key: key,
        retry_of: None,
    })?;
    if follow {
        crate::commands::logs::execute(&job.id, None, true, false)
    } else if wait {
        crate::commands::wait::execute(job.id, None, json)
    } else {
        print_job(&job, json)?;
        Ok(0)
    }
}

pub fn print_job(job: &Job, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(job)?);
    } else {
        println!("{}", job.id);
    }
    Ok(())
}
