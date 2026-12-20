#![cfg(unix)]

use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;
use tempfile::TempDir;
use tokio::process::Command;

struct Sandbox {
    home: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        Self {
            home: TempDir::new().expect("create test home"),
        }
    }

    fn home_path(&self) -> &Path {
        self.home.path()
    }

    fn jb_dir(&self) -> PathBuf {
        self.home.path().join(".jb")
    }

    async fn run(&self, args: &[&str]) -> Output {
        tokio::time::timeout(
            Duration::from_secs(15),
            Command::new(env!("CARGO_BIN_EXE_jb"))
                .args(args)
                .env("HOME", self.home_path())
                .env("NO_COLOR", "1")
                .env("RUST_LOG", "off")
                .output(),
        )
        .await
        .expect("jb command timed out")
        .expect("run jb command")
    }
}

fn pid_alive(pid: i32) -> bool {
    match kill(Pid::from_raw(pid), None) {
        Ok(()) | Err(Errno::EPERM) => true,
        Err(Errno::ESRCH) => false,
        Err(_) => true,
    }
}

fn process_group_alive(pid: i32) -> bool {
    match killpg(Pid::from_raw(pid), None) {
        Ok(()) | Err(Errno::EPERM) => true,
        Err(Errno::ESRCH) => false,
        Err(_) => true,
    }
}

fn job_id(output: &Output) -> String {
    assert!(output.status.success(), "jb failed: {output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

async fn running_job(sandbox: &Sandbox, id: &str) -> Value {
    for _ in 0..100 {
        let status = sandbox.run(&["status", id, "--json"]).await;
        assert!(status.status.success(), "status failed: {status:?}");
        let job: Value = serde_json::from_slice(&status.stdout).expect("status JSON");
        if job["pid"].is_number() {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("job {id} did not start");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_submissions_are_independent() {
    let sandbox = Sandbox::new();
    let (a, b, c, d, e, f, g, h) = tokio::join!(
        sandbox.run(&["run", "true"]),
        sandbox.run(&["run", "true"]),
        sandbox.run(&["run", "true"]),
        sandbox.run(&["run", "true"]),
        sandbox.run(&["run", "true"]),
        sandbox.run(&["run", "true"]),
        sandbox.run(&["run", "true"]),
        sandbox.run(&["run", "true"]),
    );
    let outputs = [a, b, c, d, e, f, g, h];

    assert!(
        outputs.iter().all(|output| output.status.success()),
        "concurrent jb run failed: {outputs:?}"
    );
    for output in outputs {
        assert!(
            sandbox
                .run(&["wait", &job_id(&output)])
                .await
                .status
                .success()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_propagates_failure_and_timeout_exit_codes() {
    let sandbox = Sandbox::new();

    let failed = sandbox.run(&["run", "exit 7", "--wait"]).await;
    assert_eq!(failed.status.code(), Some(7), "failure output: {failed:?}");

    let json_failed = sandbox.run(&["run", "exit 7", "--wait", "--json"]).await;
    assert_eq!(json_failed.status.code(), Some(7));
    let json_job: Value = serde_json::from_slice(&json_failed.stdout)
        .expect("--wait --json should emit one JSON document");
    assert_eq!(json_job["status"], "failed");

    let timed_out = sandbox
        .run(&["run", "sleep 10", "--timeout", "1s", "--wait"])
        .await;
    assert_eq!(
        timed_out.status.code(),
        Some(124),
        "timeout output: {timed_out:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_waits_for_a_term_ignoring_process_group() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(&["run", "trap '' TERM; sleep 60"]).await;
    let id = job_id(&output);

    let job = running_job(&sandbox, &id).await;
    let pid = job["pid"].as_u64().expect("job PID") as i32;

    let stopped = sandbox.run(&["stop", &id]).await;
    assert!(stopped.status.success(), "stop failed: {stopped:?}");

    let final_status = sandbox.run(&["status", &id, "--json"]).await;
    let final_job: Value = serde_json::from_slice(&final_status.stdout).expect("final status JSON");
    assert_eq!(final_job["status"], "stopped");

    for _ in 0..50 {
        if !pid_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("job process {pid} survived stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_retries_terminal_publish_after_transient_database_lock() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(&["run", "sleep 60"]).await;
    let id = job_id(&output);
    let _ = running_job(&sandbox, &id).await;

    let db_path = sandbox.jb_dir().join("job.db");
    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
    let lock_task = tokio::task::spawn_blocking(move || {
        let connection = rusqlite::Connection::open(db_path).expect("open lock database");
        connection
            .execute_batch("BEGIN EXCLUSIVE")
            .expect("acquire exclusive database lock");
        locked_tx.send(()).expect("signal lock acquisition");
        std::thread::sleep(Duration::from_secs(6));
        connection
            .execute_batch("COMMIT")
            .expect("release exclusive database lock");
    });
    locked_rx.await.expect("wait for database lock");

    std::fs::write(sandbox.jb_dir().join(format!("{id}.control")), [1]).unwrap();
    lock_task.await.expect("database lock task");
    sandbox.run(&["wait", &id]).await;

    let final_status = sandbox.run(&["status", &id, "--json"]).await;
    let final_job: Value = serde_json::from_slice(&final_status.stdout).expect("final status JSON");
    assert_eq!(final_job["status"], "stopped");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_kills_descendants_when_leader_exits_on_term() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .run(&["run", "trap 'exit 0' TERM; (trap '' TERM; sleep 60) & wait"])
        .await;
    let id = job_id(&output);

    let job = running_job(&sandbox, &id).await;
    let pid = job["pid"].as_u64().expect("job PID") as i32;

    let stopped = sandbox.run(&["stop", &id]).await;
    assert!(stopped.status.success(), "stop failed: {stopped:?}");

    for _ in 0..150 {
        if !process_group_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("process group {pid} survived stop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_kills_descendants_when_leader_exits_on_term() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .run(&[
            "run",
            "trap 'exit 0' TERM; (trap '' TERM; sleep 60) & wait",
            "--timeout",
            "1s",
        ])
        .await;
    let id = job_id(&output);

    let job = running_job(&sandbox, &id).await;
    let pid = job["pid"].as_u64().expect("job PID") as i32;

    let waited = sandbox.run(&["wait", &id]).await;
    assert_eq!(waited.status.code(), Some(124), "wait failed: {waited:?}");

    for _ in 0..150 {
        if !process_group_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("process group {pid} survived timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_owner_is_not_retried() {
    check_owner_death(Signal::SIGKILL).await;
}

#[tokio::test]
async fn graceful_owner_shutdown_stops_child() {
    check_owner_death(Signal::SIGTERM).await;
}

async fn check_owner_death(signal: Signal) {
    let sandbox = Sandbox::new();
    let output = sandbox.run(&["run", "echo $PPID; exec sleep 5"]).await;
    let id = job_id(&output);
    let job = running_job(&sandbox, &id).await;
    let path = sandbox.jb_dir().join(format!("logs/{id}.log"));
    let owner = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(pid) = std::fs::read_to_string(&path)
                .unwrap_or_default()
                .trim()
                .parse::<i32>()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    kill(Pid::from_raw(owner), Some(signal)).unwrap();
    let result = sandbox.run(&["wait", &id, "--json"]).await;
    let state: Value = serde_json::from_slice(&result.stdout).unwrap();
    let alive = process_group_alive(job["pid"].as_i64().unwrap() as i32);
    let _ = killpg(
        Pid::from_raw(job["pid"].as_i64().unwrap() as i32),
        Some(Signal::SIGKILL),
    );
    if signal == Signal::SIGTERM {
        assert!(!alive, "graceful shutdown left the command running");
    }
    assert_eq!(state["status"], "interrupted");
    assert!(!sandbox.run(&["retry", &id]).await.status.success());
}

#[tokio::test]
async fn state_files_have_private_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new();
    let output = sandbox.run(&["run", "true"]).await;
    let id = job_id(&output);
    sandbox.run(&["wait", &id]).await;

    let root_mode = std::fs::metadata(sandbox.jb_dir())
        .expect("jb directory")
        .permissions()
        .mode()
        & 0o777;
    let logs_mode = std::fs::metadata(sandbox.jb_dir().join("logs"))
        .expect("logs directory")
        .permissions()
        .mode()
        & 0o777;
    let log_mode = std::fs::metadata(sandbox.jb_dir().join(format!("logs/{id}.log")))
        .expect("log file")
        .permissions()
        .mode()
        & 0o777;
    let db_mode = std::fs::metadata(sandbox.jb_dir().join("job.db"))
        .expect("database")
        .permissions()
        .mode()
        & 0o777;

    assert_eq!(root_mode, 0o700);
    assert_eq!(logs_mode, 0o700);
    assert_eq!(log_mode, 0o600);
    assert_eq!(db_mode, 0o600);
}

#[tokio::test]
async fn concurrent_key_is_atomic_and_conflicting_reuse_fails() {
    let sandbox = Sandbox::new();
    let args = ["run", "echo once", "--key", "k"];
    let (a, b) = tokio::join!(sandbox.run(&args), sandbox.run(&args));
    let id = job_id(&a);
    assert_eq!(id, job_id(&b));
    assert!(sandbox.run(&["wait", &id]).await.status.success());
    assert!(
        !sandbox
            .run(&["run", "false", "--key", "k"])
            .await
            .status
            .success()
    );
    assert_eq!(sandbox.run(&["logs", &id]).await.stdout, b"once\n");
}

#[tokio::test]
async fn retry_uses_current_environment_and_preserves_history() {
    let sandbox = Sandbox::new();
    let mut original = String::new();
    for value in ["one", "two"] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jb"));
        if original.is_empty() {
            cmd.args(["run", "echo $JB_TEST_VALUE; exit 23"]);
        } else {
            cmd.args(["retry", &original]);
        }
        let output = cmd
            .env("HOME", sandbox.home_path())
            .env("JB_TEST_VALUE", value)
            .output()
            .await
            .unwrap();
        let id = job_id(&output);
        let result = sandbox.run(&["wait", &id, "--json"]).await;
        assert_eq!(result.status.code(), Some(23));
        let record: Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(
            sandbox.run(&["logs", &id]).await.stdout,
            format!("{value}\n").as_bytes()
        );
        if original.is_empty() {
            original = id;
        } else {
            assert_ne!(id, original);
            assert_eq!(record["retry_of"], original);
        }
    }
    assert_eq!(
        sandbox.run(&["wait", &original]).await.status.code(),
        Some(23)
    );
}

#[tokio::test]
async fn wait_timeout_does_not_cancel_and_signal_is_preserved() {
    let sandbox = Sandbox::new();
    let id = job_id(&sandbox.run(&["run", "sleep 2; kill -TERM $$"]).await);
    let early = sandbox
        .run(&["wait", &id, "--timeout", "1s", "--json"])
        .await;
    assert_eq!(early.status.code(), Some(124));
    assert_eq!(
        serde_json::from_slice::<Value>(&early.stdout).unwrap()["wait_timeout"],
        true
    );
    let end = sandbox.run(&["wait", &id, "--json"]).await;
    assert_eq!(end.status.code(), Some(143));
    assert_eq!(
        serde_json::from_slice::<Value>(&end.stdout).unwrap()["signal"],
        15
    );
}

#[tokio::test]
async fn follow_drains_unterminated_output_and_returns_failure() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .run(&["run", "printf 'first\\nlast'; exit 9", "--follow"])
        .await;
    assert_eq!(output.stdout, b"first\nlast");
    assert_eq!(output.status.code(), Some(9));
}

#[tokio::test]
async fn follow_honors_tail_and_preserves_partial_lines() {
    let sandbox = Sandbox::new();
    let id = job_id(
        &sandbox
            .run(&["run", "printf 'skip\\nkeep\\npartial'"])
            .await,
    );
    assert!(sandbox.run(&["wait", &id]).await.status.success());
    for (n, expected) in [
        ("0", ""),
        ("1", "partial"),
        ("2", "keep\npartial"),
        ("3", "skip\nkeep\npartial"),
    ] {
        let output = sandbox.run(&["logs", &id, "--tail", n, "--follow"]).await;
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, expected.as_bytes());
    }
}

#[tokio::test]
async fn status_and_logs_handle_binary_output() {
    let sandbox = Sandbox::new();
    let id = job_id(&sandbox.run(&["run", r"printf '\377\npartial'"]).await);
    assert!(sandbox.run(&["wait", &id]).await.status.success());

    let status = sandbox.run(&["status", &id]).await;
    assert!(status.status.success(), "status failed: {status:?}");
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("Output:   2 lines"), "status: {text}");

    let logs = sandbox.run(&["logs", &id]).await;
    assert!(logs.status.success(), "logs failed: {logs:?}");
    assert_eq!(logs.stdout, b"\xff\npartial");
}

#[tokio::test]
async fn retry_rejects_missing_working_directory_without_adding_a_job() {
    let sandbox = Sandbox::new();
    let work = sandbox.home_path().join("work");
    std::fs::create_dir(&work).unwrap();
    let work_arg = work.to_str().unwrap();
    let id = job_id(
        &sandbox
            .run(&["run", "true", "--dir", work_arg, "--wait"])
            .await,
    );
    let before = sandbox.run(&["list", "--all", "--json"]).await;
    let before_count = serde_json::from_slice::<Vec<Value>>(&before.stdout)
        .unwrap()
        .len();
    std::fs::remove_dir(&work).unwrap();

    let retry = sandbox.run(&["retry", &id]).await;
    assert!(!retry.status.success(), "retry should fail: {retry:?}");
    let after = sandbox.run(&["list", "--all", "--json"]).await;
    let after_count = serde_json::from_slice::<Vec<Value>>(&after.stdout)
        .unwrap()
        .len();
    assert_eq!(before_count, after_count);
}

#[tokio::test]
async fn clean_keeps_active_job_logs_and_succeeds_while_job_runs() {
    let sandbox = Sandbox::new();
    let id = job_id(&sandbox.run(&["run", "sleep 30"]).await);
    let _ = running_job(&sandbox, &id).await;

    let clean = sandbox.run(&["clean", "--all"]).await;
    assert!(clean.status.success(), "clean failed: {clean:?}");
    let status = sandbox.run(&["status", &id, "--json"]).await;
    assert!(status.status.success());
    let job: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(job["status"], "running");
    assert!(sandbox.run(&["stop", &id]).await.status.success());
}

#[tokio::test]
async fn empty_names_are_rejected_without_creating_jobs() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(&["run", "true", "--name", ""]).await;
    assert!(!output.status.success());
    let list = sandbox.run(&["list", "--all", "--json"]).await;
    assert_eq!(
        serde_json::from_slice::<Vec<Value>>(&list.stdout)
            .unwrap()
            .len(),
        0
    );
}

#[tokio::test]
async fn pager_runs_even_without_color_or_a_tty() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new();
    let id = job_id(&sandbox.run(&["run", "echo hello"]).await);
    assert!(sandbox.run(&["wait", &id]).await.status.success());

    let marker = sandbox.home_path().join("pager-ran");
    let pager = sandbox.home_path().join("pager.sh");
    std::fs::write(
        &pager,
        format!("#!/bin/sh\nprintf ran > '{}'\ncat\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&pager, std::fs::Permissions::from_mode(0o755)).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_jb"))
        .args(["logs", &id, "--pager"])
        .env("HOME", sandbox.home_path())
        .env("NO_COLOR", "1")
        .env("PAGER", &pager)
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "pager failed: {output:?}");
    assert_eq!(output.stdout, b"hello\n");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ran");
}
