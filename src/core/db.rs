use crate::core::error::UserError;
use crate::core::job::{Job, Status};
use crate::core::{Paths, remove_file_if_same};
use anyhow::{Result, bail};
use rand::Rng;
use rusqlite::{Connection, OptionalExtension, params};
use std::fs::{File, TryLockError};
use std::path::PathBuf;

const SCHEMA_VERSION: i64 = 2;

pub struct Database {
    conn: Connection,
    // A shared lock keeps a legacy daemon from starting while new-format
    // clients or supervisors are using the database.
    _legacy_lock: File,
}

impl Database {
    pub fn open(paths: &Paths) -> Result<Self> {
        paths.ensure_dirs()?;
        let legacy_lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(paths.legacy_lock())?;
        paths.secure_file(&paths.legacy_lock())?;
        match legacy_lock.try_lock_shared() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                bail!("stop the legacy jb daemon before upgrading");
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }

        let conn = Connection::open(paths.database())?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        paths.secure_file(&paths.database())?;
        let db = Self {
            conn,
            _legacy_lock: legacy_lock,
        };
        db.init_schema()?;
        db.recover_orphans(paths)?;
        Ok(db)
    }

    pub fn admission(&self) -> Result<rusqlite::Transaction<'_>> {
        Ok(rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?)
    }

    fn user_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?)
    }

    fn init_schema(&self) -> Result<()> {
        let version = self.user_version()?;
        if version > SCHEMA_VERSION {
            bail!(
                "database schema version {version} is newer than supported version {SCHEMA_VERSION}"
            );
        }
        if version == SCHEMA_VERSION {
            return Ok(());
        }
        let tx = self.admission()?;
        let version = self.user_version()?;
        if version > SCHEMA_VERSION {
            bail!(
                "database schema version {version} is newer than supported version {SCHEMA_VERSION}"
            );
        }
        if version < 1 {
            tx.execute_batch(
                r"
                CREATE TABLE IF NOT EXISTS jobs (
                    id TEXT PRIMARY KEY,
                    name TEXT,
                    command TEXT NOT NULL,
                    status TEXT NOT NULL,
                    project TEXT NOT NULL,
                    cwd TEXT NOT NULL,
                    pid INTEGER,
                    exit_code INTEGER,
                    created_at TEXT NOT NULL,
                    started_at TEXT,
                    finished_at TEXT,
                    timeout_secs INTEGER,
                    idempotency_key TEXT UNIQUE,
                    retry_of TEXT,
                    signal INTEGER
                );
                ",
            )?;
            let columns = {
                let mut stmt = tx.prepare("PRAGMA table_info(jobs)")?;
                let mut columns = std::collections::HashSet::new();
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    columns.insert(row.get::<_, String>(1)?);
                }
                columns
            };
            if !columns.contains("retry_of") {
                tx.execute_batch("ALTER TABLE jobs ADD COLUMN retry_of TEXT;")?;
            }
            if !columns.contains("signal") {
                tx.execute_batch("ALTER TABLE jobs ADD COLUMN signal INTEGER;")?;
            }
            tx.execute_batch(
                r"
                CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status);
                CREATE INDEX IF NOT EXISTS idx_jobs_project ON jobs(project);
                CREATE INDEX IF NOT EXISTS idx_jobs_created_at ON jobs(created_at);
                PRAGMA user_version = 1;
                ",
            )?;
        }
        if version < 2 {
            tx.execute_batch(
                r"
                CREATE INDEX IF NOT EXISTS idx_jobs_name_created_at
                    ON jobs(name, created_at DESC);
                PRAGMA user_version = 2;
                ",
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn insert(&self, job: &Job) -> Result<()> {
        self.conn.execute(
            r"
            INSERT INTO jobs (
                id, name, command, status, project, cwd, pid, exit_code,
                created_at, started_at, finished_at, timeout_secs, idempotency_key, retry_of
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
            ",
            params![
                job.id,
                job.name,
                job.command,
                job.status.as_str(),
                job.project.to_string_lossy(),
                job.cwd.to_string_lossy(),
                job.pid,
                job.exit_code,
                job.created_at.to_rfc3339(),
                job.started_at.map(|t| t.to_rfc3339()),
                job.finished_at.map(|t| t.to_rfc3339()),
                job.timeout_secs,
                job.idempotency_key,
                job.retry_of,
            ],
        )?;
        Ok(())
    }

    /// Look up one job by its complete ID.
    pub fn get(&self, id: &str) -> Result<Option<Job>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM jobs WHERE id = ?1",
                params![id],
                Self::row_to_job,
            )
            .optional()?)
    }

    fn get_prefix(&self, prefix: &str) -> Result<Vec<Job>> {
        if prefix.contains(['%', '_', '\\']) {
            return Ok(Vec::new());
        }

        let mut stmt = self.conn.prepare(
            "SELECT * FROM jobs WHERE id LIKE ?1 || '%' ORDER BY created_at DESC LIMIT 2",
        )?;
        Ok(stmt
            .query_map(params![prefix], Self::row_to_job)?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub fn get_by_name(&self, name: &str) -> Result<Vec<Job>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM jobs WHERE name = ?1 ORDER BY created_at DESC")?;
        let jobs = stmt
            .query_map(params![name], Self::row_to_job)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(jobs)
    }

    /// Check if a name is in use by an active (pending/running) job. Returns the job if so.
    pub fn name_in_use(&self, name: &str) -> Result<Option<Job>> {
        let job = self
            .conn
            .query_row(
                "SELECT * FROM jobs WHERE name = ?1 AND status IN ('pending', 'running')",
                params![name],
                Self::row_to_job,
            )
            .optional()?;
        Ok(job)
    }

    pub fn get_by_idempotency_key(&self, key: &str) -> Result<Option<Job>> {
        let job = self
            .conn
            .query_row(
                "SELECT * FROM jobs WHERE idempotency_key = ?1",
                params![key],
                Self::row_to_job,
            )
            .optional()?;
        Ok(job)
    }

    pub fn list(&self, status: Option<Status>, limit: Option<usize>) -> Result<Vec<Job>> {
        let mut sql = String::from("SELECT * FROM jobs WHERE 1=1");
        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

        if let Some(s) = status {
            sql.push_str(" AND status = ?");
            params_vec.push(Box::new(s.as_str().to_string()));
        }

        // SQLite treats LIMIT -1 as no limit, so we can always parameterize
        sql.push_str(" ORDER BY created_at DESC LIMIT ?");
        let limit_val: i64 = match limit {
            Some(n) => i64::try_from(n).unwrap_or(i64::MAX),
            None => -1,
        };
        params_vec.push(Box::new(limit_val));

        let mut stmt = self.conn.prepare(&sql)?;
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            params_vec.iter().map(std::convert::AsRef::as_ref).collect();
        let jobs = stmt
            .query_map(params_refs.as_slice(), Self::row_to_job)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(jobs)
    }

    /// The supervisor polls for contention alongside child exit and cancellation.
    pub fn use_nonblocking_writes(&self) -> Result<()> {
        self.conn.busy_timeout(std::time::Duration::ZERO)?;
        Ok(())
    }

    /// Claim a pending job for a child process.
    pub fn mark_running(&self, id: &str, pid: u32) -> Result<bool> {
        let updated = self.conn.execute(
            "UPDATE jobs SET status = 'running', started_at = ?1, pid = ?2 WHERE id = ?3 AND status = 'pending'",
            params![chrono::Utc::now().to_rfc3339(), pid, id],
        )?;
        Ok(updated > 0)
    }

    /// Publish a terminal state exactly once. Both pending setup failures and
    /// running children use this transition; terminal rows are immutable.
    pub fn finish(&self, id: &str, status: Status, exit_code: Option<i32>) -> Result<bool> {
        self.finish_with_signal(id, status, exit_code, None)
    }

    pub fn finish_with_signal(
        &self,
        id: &str,
        status: Status,
        exit_code: Option<i32>,
        signal: Option<i32>,
    ) -> Result<bool> {
        if !status.is_terminal() {
            bail!("cannot finish a job with non-terminal status {status}");
        }

        let updated = self.conn.execute(
            "UPDATE jobs SET status = ?1, finished_at = ?2, exit_code = ?3, signal = ?5 WHERE id = ?4 AND status IN ('pending', 'running')",
            params![
                status.as_str(),
                chrono::Utc::now().to_rfc3339(),
                exit_code,
                id,
                signal
            ],
        )?;
        Ok(updated > 0)
    }

    pub fn delete_old(
        &self,
        before: Option<chrono::DateTime<chrono::Utc>>,
        status: Option<Status>,
    ) -> Result<usize> {
        // If a specific status is requested, verify it's a terminal status; otherwise
        // match any terminal status. Both branches derive the set from Status::terminal_strs.
        let terminal = Status::terminal_strs();
        let mut params_vec: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        let mut clauses = Vec::new();
        if let Some(before) = before {
            params_vec.push(Box::new(before.to_rfc3339()));
            clauses.push(format!(
                "COALESCE(finished_at, created_at) < ?{}",
                params_vec.len()
            ));
        }
        match status {
            Some(s) => {
                if !s.is_terminal() {
                    return Ok(0);
                }
                params_vec.push(Box::new(s.as_str().to_string()));
                clauses.push(format!("status = ?{}", params_vec.len()));
            }
            None => {
                let start = params_vec.len() + 1;
                let placeholders = (start..start + terminal.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                for t in terminal {
                    params_vec.push(Box::new((*t).to_string()));
                }
                clauses.push(format!("status IN ({placeholders})"));
            }
        }

        let sql = format!("DELETE FROM jobs WHERE {}", clauses.join(" AND "));
        let params_refs: Vec<&dyn rusqlite::ToSql> =
            params_vec.iter().map(std::convert::AsRef::as_ref).collect();
        let count = self.conn.execute(&sql, params_refs.as_slice())?;
        Ok(count)
    }

    fn row_to_job(row: &rusqlite::Row) -> rusqlite::Result<Job> {
        let status_raw = row.get::<_, String>("status")?;
        let status = status_raw.parse::<Status>().map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                row.as_ref().column_index("status").unwrap_or(3),
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    error.to_string(),
                )),
            )
        })?;

        let parse_time = |value: Option<String>, column: &str| {
            value
                .map(|raw| {
                    chrono::DateTime::parse_from_rfc3339(&raw)
                        .map(|time| time.with_timezone(&chrono::Utc))
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                row.as_ref().column_index(column).unwrap_or(0),
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })
                })
                .transpose()
        };

        Ok(Job {
            id: row.get("id")?,
            name: row.get("name")?,
            command: row.get("command")?,
            status,
            project: PathBuf::from(row.get::<_, String>("project")?),
            cwd: PathBuf::from(row.get::<_, String>("cwd")?),
            pid: row.get("pid")?,
            exit_code: row.get("exit_code")?,
            signal: row.get("signal")?,
            retry_of: row.get("retry_of")?,
            created_at: chrono::DateTime::parse_from_rfc3339(&row.get::<_, String>("created_at")?)
                .map(|time| time.with_timezone(&chrono::Utc))
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        row.as_ref().column_index("created_at").unwrap_or(8),
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })?,
            started_at: parse_time(row.get("started_at")?, "started_at")?,
            finished_at: parse_time(row.get("finished_at")?, "finished_at")?,
            timeout_secs: row.get("timeout_secs")?,
            idempotency_key: row.get("idempotency_key")?,
        })
    }

    pub fn job_exists(&self, id: &str) -> Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM jobs WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn counts(&self) -> Result<std::collections::HashMap<Status, usize>> {
        let mut stmt = self
            .conn
            .prepare("SELECT status, COUNT(*) FROM jobs GROUP BY status")?;
        let rows = stmt.query_map([], |row| {
            let raw = row.get::<_, String>(0)?;
            let status = raw.parse::<Status>().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        error.to_string(),
                    )),
                )
            })?;
            let count = row.get::<_, i64>(1)?;
            Ok((status, count))
        })?;
        let mut counts = std::collections::HashMap::new();
        for row in rows {
            let (status, count) = row?;
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            counts.insert(status, count as usize);
        }
        Ok(counts)
    }

    /// Resolve a user selector without silently choosing an ambiguous ID.
    /// Exact IDs win, followed by exact names (latest first), then unique IDs.
    pub fn resolve(&self, selector: &str) -> Result<Job> {
        if selector.is_empty() {
            bail!(UserError::new("job selector cannot be empty"));
        }

        if let Some(job) = self.get(selector)? {
            return Ok(job);
        }

        let by_name = self.get_by_name(selector)?;
        if let Some(job) = by_name.into_iter().next() {
            return Ok(job);
        }

        let matches = self.get_prefix(selector)?;
        match matches.as_slice() {
            [] => bail!(UserError::new(format!(
                "No job found with ID or name '{selector}'"
            ))),
            [job] => Ok(job.clone()),
            _ => bail!(UserError::new(format!(
                "Job selector '{selector}' is ambiguous; use a full ID"
            ))),
        }
    }

    pub fn generate_id(&self) -> Result<String> {
        const CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
        let mut rng = rand::rng();

        for _ in 0..100 {
            let id: String = (0..4)
                .map(|_| CHARS[rng.random_range(0..36)] as char)
                .collect();
            if !self.job_exists(&id)? {
                return Ok(id);
            }
        }

        bail!("Too many jobs - run `jb clean` to remove old jobs")
    }

    fn recover_orphans(&self, paths: &Paths) -> Result<()> {
        let ids = self
            .conn
            .prepare("SELECT id FROM jobs WHERE status IN ('pending','running')")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for id in ids {
            self.owner_active(paths, &id)?;
        }
        Ok(())
    }

    pub fn observe(&self, paths: &Paths, id: &str) -> Result<Job> {
        let read = || {
            self.get(id)?
                .ok_or_else(|| anyhow::anyhow!("job {id} disappeared"))
        };
        let job = read()?;
        if job.status.is_terminal() || self.owner_active(paths, id)? {
            return Ok(job);
        }
        read()
    }

    fn owner_active(&self, paths: &Paths, id: &str) -> Result<bool> {
        let path = paths.control(id);
        let _lease = match File::open(&path) {
            Ok(file) => match file.try_lock() {
                Ok(()) => Some(file),
                Err(TryLockError::WouldBlock) => return Ok(true),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        // Serialize with clean before publishing and unlinking the lease.
        let _history = paths.observe_history()?;
        let _ = self.finish(id, Status::Interrupted, None)?;
        if let Some(lease) = &_lease {
            remove_file_if_same(&path, lease)?;
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::job::Job;
    use tempfile::TempDir;

    fn test_db() -> (Database, TempDir) {
        let tmp = TempDir::new().unwrap();
        let paths = Paths::with_root(tmp.path().to_path_buf());
        let db = Database::open(&paths).unwrap();
        (db, tmp)
    }

    fn create_test_job(id: &str, status: Status) -> Job {
        let mut job = Job::new(
            id.to_string(),
            format!("echo {id}"),
            PathBuf::from("/tmp"),
            PathBuf::from("/project"),
        );
        job.status = status;
        job
    }

    #[test]
    fn test_insert_and_get() {
        let (db, _tmp) = test_db();
        let job = create_test_job("abc1", Status::Pending);

        db.insert(&job).unwrap();
        let retrieved = db.get("abc1").unwrap().unwrap();

        assert_eq!(retrieved.id, "abc1");
        assert_eq!(retrieved.status, Status::Pending);
    }

    #[test]
    fn test_get_nonexistent() {
        let (db, _tmp) = test_db();
        let result = db.get("nonexistent").unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_resolve_unique_prefix() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("xyz9", Status::Running))
            .unwrap();

        assert_eq!(db.resolve("xyz9").unwrap().id, "xyz9");
        assert_eq!(db.resolve("xyz").unwrap().id, "xyz9");
        assert_eq!(db.resolve("xy").unwrap().id, "xyz9");
    }

    #[test]
    fn test_resolve_rejects_empty_and_ambiguous_prefixes() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("abcd", Status::Completed))
            .unwrap();
        db.insert(&create_test_job("abce", Status::Completed))
            .unwrap();

        assert!(db.resolve("").is_err());
        let error = db.resolve("abc").unwrap_err().to_string();
        assert!(error.contains("ambiguous"), "error: {error}");
    }

    #[test]
    fn test_get_by_name() {
        let (db, _tmp) = test_db();
        let job = create_test_job("abc1", Status::Running).with_name("my-job");
        db.insert(&job).unwrap();

        let jobs = db.get_by_name("my-job").unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "abc1");

        let jobs = db.get_by_name("nonexistent").unwrap();
        assert!(jobs.is_empty());
    }

    #[test]
    fn test_list_no_filter() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("a", Status::Running)).unwrap();
        db.insert(&create_test_job("b", Status::Completed)).unwrap();
        db.insert(&create_test_job("c", Status::Failed)).unwrap();

        let jobs = db.list(None, None).unwrap();
        assert_eq!(jobs.len(), 3);
    }

    #[test]
    fn test_list_with_status_filter() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("a", Status::Running)).unwrap();
        db.insert(&create_test_job("b", Status::Running)).unwrap();
        db.insert(&create_test_job("c", Status::Failed)).unwrap();
        db.insert(&create_test_job("d", Status::Completed)).unwrap();

        let running = db.list(Some(Status::Running), None).unwrap();
        assert_eq!(running.len(), 2);

        let failed = db.list(Some(Status::Failed), None).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].id, "c");
    }

    #[test]
    fn test_list_with_limit() {
        let (db, _tmp) = test_db();
        for i in 0..20 {
            db.insert(&create_test_job(&format!("job{i:02}"), Status::Completed))
                .unwrap();
        }

        let jobs = db.list(None, Some(10)).unwrap();
        assert_eq!(jobs.len(), 10);

        let jobs = db.list(None, Some(5)).unwrap();
        assert_eq!(jobs.len(), 5);
    }

    #[test]
    fn test_list_with_status_and_limit() {
        let (db, _tmp) = test_db();
        for i in 0..10 {
            db.insert(&create_test_job(&format!("f{i}"), Status::Failed))
                .unwrap();
        }
        for i in 0..10 {
            db.insert(&create_test_job(&format!("c{i}"), Status::Completed))
                .unwrap();
        }

        let failed = db.list(Some(Status::Failed), Some(3)).unwrap();
        assert_eq!(failed.len(), 3);
        assert!(failed.iter().all(|j| j.status == Status::Failed));
    }

    #[test]
    fn test_list_ordered_by_created_at_desc() {
        let (db, _tmp) = test_db();
        // Insert in order a, b, c
        db.insert(&create_test_job("a", Status::Completed)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        db.insert(&create_test_job("b", Status::Completed)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        db.insert(&create_test_job("c", Status::Completed)).unwrap();

        let jobs = db.list(None, None).unwrap();
        // Should be in reverse order (newest first)
        assert_eq!(jobs[0].id, "c");
        assert_eq!(jobs[1].id, "b");
        assert_eq!(jobs[2].id, "a");
    }

    #[test]
    fn test_mark_running_is_cas() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("abc1", Status::Pending))
            .unwrap();

        assert!(db.mark_running("abc1", 12345).unwrap());
        assert!(!db.mark_running("abc1", 12346).unwrap());
        let job = db.get("abc1").unwrap().unwrap();
        assert_eq!(job.status, Status::Running);
        assert_eq!(job.pid, Some(12345));
        assert!(job.started_at.is_some());
    }

    #[test]
    fn test_finish_is_cas_and_terminal_only() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("abc1", Status::Running))
            .unwrap();

        assert!(db.finish("abc1", Status::Completed, Some(0)).unwrap());
        assert!(!db.finish("abc1", Status::Failed, Some(1)).unwrap());
        let job = db.get("abc1").unwrap().unwrap();
        assert_eq!(job.status, Status::Completed);
        assert_eq!(job.exit_code, Some(0));
        assert!(job.finished_at.is_some());
    }

    #[test]
    fn upgrades_legacy_history_in_place() {
        let (db, tmp) = test_db();
        db.insert(&create_test_job("hist", Status::Completed))
            .unwrap();
        db.conn.execute_batch("ALTER TABLE jobs DROP COLUMN signal; ALTER TABLE jobs DROP COLUMN retry_of; PRAGMA user_version=0;").unwrap();
        drop(db);
        let db = Database::open(&Paths::with_root(tmp.path().to_owned())).unwrap();
        let job = db.get("hist").unwrap().unwrap();
        assert_eq!(job.status, Status::Completed);
        assert_eq!(job.signal, None);
        assert_eq!(job.retry_of, None);
    }

    #[test]
    fn test_recover_orphans_marks_active_rows_interrupted() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("run1", Status::Running))
            .unwrap();
        db.insert(&create_test_job("pend", Status::Pending))
            .unwrap();
        db.recover_orphans(&Paths::with_root(_tmp.path().to_owned()))
            .unwrap();

        for id in ["run1", "pend"] {
            let job = db.get(id).unwrap().unwrap();
            assert_eq!(job.status, Status::Interrupted);
            assert!(job.finished_at.is_some());
        }
    }

    #[test]
    fn rejects_newer_schema_versions() {
        let (db, tmp) = test_db();
        db.conn.execute_batch("PRAGMA user_version = 99;").unwrap();
        drop(db);
        let error = Database::open(&Paths::with_root(tmp.path().to_owned()))
            .err()
            .expect("newer schema must be rejected");
        assert!(error.to_string().contains("newer"), "error: {error}");
    }

    #[test]
    fn migration_is_idempotent_when_columns_already_exist() {
        let (db, tmp) = test_db();
        db.insert(&create_test_job("keep", Status::Completed))
            .unwrap();
        db.conn.execute_batch("PRAGMA user_version = 0;").unwrap();
        drop(db);
        let db = Database::open(&Paths::with_root(tmp.path().to_owned())).unwrap();
        assert_eq!(db.user_version().unwrap(), SCHEMA_VERSION);
        assert!(db.get("keep").unwrap().is_some());
    }

    #[test]
    fn legacy_daemon_lock_is_respected_and_held() {
        let tmp = TempDir::new().unwrap();
        let paths = Paths::with_root(tmp.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let daemon_lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(paths.legacy_lock())
            .unwrap();
        daemon_lock.try_lock().unwrap();
        let error = Database::open(&Paths::with_root(tmp.path().to_path_buf()))
            .err()
            .expect("legacy daemon must block new clients");
        assert!(error.to_string().contains("legacy"), "error: {error}");
        drop(daemon_lock);

        let db = Database::open(&Paths::with_root(tmp.path().to_path_buf())).unwrap();
        let second = File::open(paths.legacy_lock()).unwrap();
        assert!(matches!(
            second.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(db);
        second.try_lock().unwrap();
    }

    #[test]
    fn test_corrupt_status_is_rejected() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("abc1", Status::Completed))
            .unwrap();
        db.conn
            .execute("UPDATE jobs SET status = 'future' WHERE id = 'abc1'", [])
            .unwrap();
        assert!(db.get("abc1").is_err());
    }

    #[test]
    fn test_job_exists() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("abc1", Status::Pending))
            .unwrap();

        assert!(db.job_exists("abc1").unwrap());
        assert!(!db.job_exists("xyz9").unwrap());
    }

    #[test]
    fn test_generate_id() {
        let (db, _tmp) = test_db();
        let id = db.generate_id().unwrap();

        assert_eq!(id.len(), 4);
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn test_generate_id_unique() {
        let (db, _tmp) = test_db();
        let mut ids = std::collections::HashSet::new();

        for _ in 0..100 {
            let id = db.generate_id().unwrap();
            assert!(ids.insert(id.clone()), "Generated duplicate ID");
            db.insert(&create_test_job(&id, Status::Pending)).unwrap();
        }
    }

    #[test]
    fn test_idempotency_key() {
        let (db, _tmp) = test_db();
        let job = create_test_job("abc1", Status::Pending).with_idempotency_key("unique-key");
        db.insert(&job).unwrap();

        let found = db.get_by_idempotency_key("unique-key").unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().id, "abc1");

        let not_found = db.get_by_idempotency_key("other-key").unwrap();
        assert!(not_found.is_none());
    }

    #[test]
    fn test_idempotency_key_unique_constraint() {
        let (db, _tmp) = test_db();
        let job1 = create_test_job("abc1", Status::Pending).with_idempotency_key("same-key");
        let job2 = create_test_job("abc2", Status::Pending).with_idempotency_key("same-key");

        db.insert(&job1).unwrap();
        assert!(db.insert(&job2).is_err());
    }

    #[test]
    fn test_counts() {
        let (db, _tmp) = test_db();
        assert!(db.counts().unwrap().is_empty());

        db.insert(&create_test_job("a", Status::Running)).unwrap();
        db.insert(&create_test_job("b", Status::Running)).unwrap();
        db.insert(&create_test_job("c", Status::Failed)).unwrap();

        let counts = db.counts().unwrap();
        assert_eq!(counts.get(&Status::Running), Some(&2));
        assert_eq!(counts.get(&Status::Failed), Some(&1));
        assert_eq!(counts.get(&Status::Completed), None);
        assert_eq!(counts.values().sum::<usize>(), 3);
    }

    #[test]
    fn test_resolve_by_id() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("abc1", Status::Running))
            .unwrap();

        let job = db.resolve("abc1").unwrap();
        assert_eq!(job.id, "abc1");

        // Prefix also works
        let job = db.resolve("abc").unwrap();
        assert_eq!(job.id, "abc1");
    }

    #[test]
    fn test_resolve_by_name() {
        let (db, _tmp) = test_db();
        let job = create_test_job("abc1", Status::Running).with_name("my-job");
        db.insert(&job).unwrap();

        let resolved = db.resolve("my-job").unwrap();
        assert_eq!(resolved.id, "abc1");
    }

    #[test]
    fn test_resolve_not_found() {
        let (db, _tmp) = test_db();
        let result = db.resolve("nonexistent");
        assert!(result.is_err());
    }

    #[test]
    fn test_resolve_returns_most_recent() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("a", Status::Completed).with_name("same-name"))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        db.insert(&create_test_job("b", Status::Completed).with_name("same-name"))
            .unwrap();

        // Should pick the most recent (b)
        let result = db.resolve("same-name");
        assert!(result.is_ok());
        assert_eq!(result.unwrap().id, "b");
    }

    #[test]
    fn test_name_in_use_running() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("a", Status::Running).with_name("my-job"))
            .unwrap();
        db.insert(&create_test_job("b", Status::Completed).with_name("my-job"))
            .unwrap();

        // Running job should be detected as in-use
        let in_use = db.name_in_use("my-job").unwrap();
        assert!(in_use.is_some());
        assert_eq!(in_use.unwrap().id, "a");

        // Non-existent name should not be in use
        let not_in_use = db.name_in_use("other-name").unwrap();
        assert!(not_in_use.is_none());
    }

    #[test]
    fn test_name_in_use_pending() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("a", Status::Pending).with_name("my-job"))
            .unwrap();

        // Pending job should also be detected as in-use
        let in_use = db.name_in_use("my-job").unwrap();
        assert!(in_use.is_some());
        assert_eq!(in_use.unwrap().id, "a");
    }

    #[test]
    fn test_name_not_in_use_when_completed() {
        let (db, _tmp) = test_db();
        db.insert(&create_test_job("a", Status::Completed).with_name("my-job"))
            .unwrap();

        // Completed job should NOT be detected as in-use
        let in_use = db.name_in_use("my-job").unwrap();
        assert!(in_use.is_none());
    }
}
