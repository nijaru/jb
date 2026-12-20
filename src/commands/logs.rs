use crate::core::{Database, Paths};
use anyhow::Result;
use colored::Colorize;
use std::io::{BufRead, BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

fn should_colorize() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

pub fn execute(id: &str, tail: Option<usize>, follow: bool, pager: bool) -> Result<i32> {
    let paths = Paths::new()?;
    let db = Database::open(&paths)?;
    let _history = paths.observe_history()?;

    let job = db.resolve(id)?;
    let log_path = paths.log_file(&job.id);

    if follow {
        return follow_logs(&db, &paths, &job.id, &log_path, tail);
    }

    // Non-follow mode: read existing content
    if !log_path.exists() {
        println!("No output yet");
        return Ok(0);
    }

    let colorize = should_colorize();
    let mut file = open_log(&log_path, tail)?;
    if pager {
        output_with_pager(|writer| print_log(&mut file, writer, colorize))?;
    } else {
        print_log(&mut file, &mut std::io::stdout().lock(), colorize)?;
    }
    Ok(0)
}

fn colorize_line(line: &str) -> String {
    let lower = line.to_lowercase();
    if lower.contains("error") || lower.contains("fatal") || lower.contains("panic") {
        line.red().to_string()
    } else if lower.contains("warn") {
        line.yellow().to_string()
    } else if lower.contains("info") {
        line.blue().to_string()
    } else if lower.contains("debug") || lower.contains("trace") {
        line.dimmed().to_string()
    } else {
        line.to_string()
    }
}

fn output_with_pager<F>(content_fn: F) -> Result<()>
where
    F: FnOnce(&mut dyn Write) -> Result<()>,
{
    let pager_env = std::env::var("PAGER").unwrap_or_else(|_| "less".to_string());
    let mut parts = pager_env.split_whitespace();
    let pager_cmd = parts.next().unwrap_or("less");
    let mut pager_args: Vec<&str> = parts.collect();
    // Always pass -R to less so ANSI colors render correctly
    if pager_cmd == "less" && !pager_args.contains(&"-R") {
        pager_args.push("-R");
    }

    let mut child = match Command::new(pager_cmd)
        .args(&pager_args)
        .stdin(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => {
            // Pager not available, fall back to stdout
            let stdout = std::io::stdout();
            let mut writer = stdout.lock();
            return content_fn(&mut writer);
        }
    };

    let result = if let Some(mut stdin) = child.stdin.take() {
        content_fn(&mut stdin)
    } else {
        Ok(())
    };

    let _ = child.wait();
    if let Err(error) = result {
        let broken_pipe = error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
        });
        if !broken_pipe {
            return Err(error);
        }
    }
    Ok(())
}

fn print_log<R: Read>(file: R, writer: &mut dyn Write, colorize: bool) -> Result<()> {
    if !colorize {
        let mut file = file;
        std::io::copy(&mut file, writer)?;
        return Ok(());
    }

    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        match std::str::from_utf8(&line) {
            Ok(text) => {
                let (body, ending) = if let Some(body) = text.strip_suffix("\r\n") {
                    (body, "\r\n")
                } else if let Some(body) = text.strip_suffix('\n') {
                    (body, "\n")
                } else {
                    (text, "")
                };
                writer.write_all(colorize_line(body).as_bytes())?;
                writer.write_all(ending.as_bytes())?;
            }
            Err(_) => writer.write_all(&line)?,
        }
    }
    Ok(())
}

// Find the tail once, then use the same cursor for history and live output.
fn open_log(path: &Path, tail: Option<usize>) -> Result<std::fs::File> {
    let mut file = std::fs::File::open(path)?;
    let Some(mut remaining) = tail else {
        return Ok(file);
    };
    let len = file.seek(SeekFrom::End(0))?;
    let mut end = len;
    let mut buf = [0u8; 8192];
    while end > 0 && remaining > 0 {
        let start = end.saturating_sub(buf.len() as u64);
        let chunk = &mut buf[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(chunk)?;
        for (i, &byte) in chunk.iter().enumerate().rev() {
            let next = start + i as u64 + 1;
            if byte == b'\n' && next < len {
                remaining -= 1;
                if remaining == 0 {
                    file.seek(SeekFrom::Start(next))?;
                    return Ok(file);
                }
            }
        }
        end = start;
    }
    file.seek(SeekFrom::Start(end))?;
    Ok(file)
}

fn follow_logs(
    db: &Database,
    paths: &Paths,
    job_id: &str,
    log_path: &Path,
    tail: Option<usize>,
) -> Result<i32> {
    // Tail applies to existing output only. Stream new bytes without waiting for
    // line endings: progress bars and prompts often never emit a newline.
    let mut file = if log_path.try_exists()? {
        Some(open_log(log_path, tail)?)
    } else {
        None
    };
    let mut output = std::io::stdout().lock();
    loop {
        let job = db.observe(paths, job_id)?;
        if file.is_none() && log_path.try_exists()? {
            file = Some(std::fs::File::open(log_path)?);
        }
        if let Some(input) = &mut file {
            std::io::copy(input, &mut output)?;
            output.flush()?;
        }
        if job.status.is_terminal() {
            return Ok(job.status.cli_exit_code(job.exit_code));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use colored::control::set_override;
    use std::sync::Mutex;

    static COLOR_LOCK: Mutex<()> = Mutex::new(());

    fn with_colors<F: FnOnce()>(f: F) {
        let _guard = COLOR_LOCK.lock().unwrap();
        set_override(true);
        f();
        set_override(false);
    }

    #[test]
    fn print_log_preserves_binary_lines_and_endings() {
        with_colors(|| {
            let input = b"ERROR: bad\n\xff\xfe\r\nlast";
            let mut output = Vec::new();
            print_log(&input[..], &mut output, true).unwrap();
            let mut expected = colorize_line("ERROR: bad").into_bytes();
            expected.extend_from_slice(b"\n\xff\xfe\r\nlast");
            assert_eq!(output, expected);
        });
    }

    #[test]
    fn print_log_without_color_is_byte_exact() {
        let input = b"\xff\x00\npartial";
        let mut output = Vec::new();
        print_log(&input[..], &mut output, false).unwrap();
        assert_eq!(output, input);
    }

    #[test]
    fn test_colorize_line_error() {
        with_colors(|| {
            let result = colorize_line("ERROR: something failed");
            assert!(result.contains("\x1b[31m")); // red
            assert!(result.contains("ERROR: something failed"));
        });
    }

    #[test]
    fn test_colorize_line_error_lowercase() {
        with_colors(|| {
            let result = colorize_line("error: something failed");
            assert!(result.contains("\x1b[31m")); // red
        });
    }

    #[test]
    fn test_colorize_line_fatal() {
        with_colors(|| {
            let result = colorize_line("FATAL: crash");
            assert!(result.contains("\x1b[31m")); // red
        });
    }

    #[test]
    fn test_colorize_line_panic() {
        with_colors(|| {
            let result = colorize_line("thread panicked at...");
            assert!(result.contains("\x1b[31m")); // red
        });
    }

    #[test]
    fn test_colorize_line_warn() {
        with_colors(|| {
            let result = colorize_line("WARN: deprecated");
            assert!(result.contains("\x1b[33m")); // yellow
        });
    }

    #[test]
    fn test_colorize_line_warning() {
        with_colors(|| {
            let result = colorize_line("warning: unused variable");
            assert!(result.contains("\x1b[33m")); // yellow
        });
    }

    #[test]
    fn test_colorize_line_info() {
        with_colors(|| {
            let result = colorize_line("INFO: starting up");
            assert!(result.contains("\x1b[34m")); // blue
        });
    }

    #[test]
    fn test_colorize_line_debug() {
        with_colors(|| {
            let result = colorize_line("DEBUG: value = 42");
            assert!(result.contains("\x1b[2m")); // dimmed
        });
    }

    #[test]
    fn test_colorize_line_trace() {
        with_colors(|| {
            let result = colorize_line("TRACE: entering function");
            assert!(result.contains("\x1b[2m")); // dimmed
        });
    }

    #[test]
    fn test_colorize_line_normal() {
        // Without color override, should return unchanged
        let result = colorize_line("just a normal line");
        assert_eq!(result, "just a normal line");
    }

    #[test]
    fn test_colorize_line_empty() {
        let result = colorize_line("");
        assert_eq!(result, "");
    }

    #[test]
    fn test_colorize_line_priority() {
        with_colors(|| {
            // error takes priority over warn/info
            let result = colorize_line("error: warning about info");
            assert!(result.contains("\x1b[31m")); // red (error), not yellow (warn)
        });
    }

    #[test]
    fn test_colorize_line_case_insensitive() {
        with_colors(|| {
            let result = colorize_line("ErRoR: mixed case");
            assert!(result.contains("\x1b[31m")); // red
        });
    }
}
