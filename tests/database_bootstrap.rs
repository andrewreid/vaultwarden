//! Checks from the outside how a server brings its database to a usable state, and at which point of its start.
//! See docs/ha/DB-02-database-bootstrap.md.
//!
//! The query logger of the server shows each connection and statement in order. The golden files hold that from the first
//! line after the banner until the server listens. PostgreSQL and MySQL have the same in
//! tools/standalone-baseline/00-bootstrap.test.mjs, as they need a database server.

use std::{
    env, fs,
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(60);
const LAUNCHED: &str = "Rocket has launched from http://127.0.0.1:";

/// A server with an environment and a working directory of its own, whose jobs are off.
struct Fixture {
    root: PathBuf,
    command: Command,
    child: Option<Child>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.kill();
        let _cleanup = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new(env: &[(&str, &str)]) -> Self {
        let root = env::temp_dir().join(format!("vaultwarden-bootstrap-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("data")).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_vaultwarden"));
        command
            .current_dir(&root)
            .env_clear()
            .env("ROCKET_ADDRESS", "127.0.0.1")
            .env("ROCKET_PORT", "0")
            .env("WEB_VAULT_ENABLED", "false")
            .env("JOB_POLL_INTERVAL_MS", "0")
            .env("DB_CONNECTION_RETRIES", "1")
            .envs(env.iter().copied())
            .stdin(Stdio::null());
        Self {
            root,
            command,
            child: None,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn spawn(&mut self) {
        self.command.stdout(fs::File::create(self.path("stdout")).unwrap());
        self.command.stderr(fs::File::create(self.path("stderr")).unwrap());
        self.child = Some(self.command.spawn().unwrap());
    }

    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _killed = child.kill();
            let _status = child.wait();
        }
    }

    /// Waits until the server writes `marker`. Returns the status if it exits without doing so.
    fn wait_for(&mut self, marker: &str) -> Option<ExitStatus> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let status = self.child.as_mut().unwrap().try_wait().unwrap();
            if self.stdout().contains(marker) {
                return None;
            }
            if status.is_some() {
                return status;
            }
            assert!(Instant::now() < deadline, "timed out:\n{}", self.stdout());
            sleep(Duration::from_millis(10));
        }
    }

    /// Runs a server that has to give up by itself, without listening.
    fn run(&mut self) -> ExitStatus {
        self.spawn();
        let status = self.wait_for(LAUNCHED);
        status.unwrap_or_else(|| panic!("it serves:\n{}", self.stdout()))
    }

    fn stdout(&self) -> String {
        fs::read_to_string(self.path("stdout")).unwrap()
    }

    /// What the server wrote after the banner, without what differs between two runs. The backtrace of a panic is left
    /// out, and so are the times, the line in a source file, the port, and what the driver says about a failed connection.
    fn log(&self) -> String {
        let stdout = self.stdout();
        let (_, log) = stdout.split_once("-/\n\n").unwrap();
        let mut lines = Vec::new();
        let mut in_backtrace = false;
        for line in log.lines() {
            let is_entry = line.split_at_checked(25).is_some_and(|(time, _)| {
                time.replace(|c: char| c.is_ascii_digit(), "0") == "[0000-00-00 00:00:00.000]"
            });
            if !is_entry {
                if in_backtrace {
                    continue;
                }
                lines.push(if line.starts_with("    \"") {
                    "    \"<driver message>\",".to_owned()
                } else {
                    line.to_owned()
                });
                continue;
            }
            let line = &line[25..];
            // The test mode has a warning of its own
            if line.contains("`unsafe_test_mode`") {
                continue;
            }
            in_backtrace = line.starts_with("[panic]");
            lines.push(if in_backtrace {
                line.trim_end_matches(|c: char| c.is_ascii_digit()).to_owned()
            } else if let Some((before, _)) = line.split_once(LAUNCHED) {
                format!("{before}{LAUNCHED}<port>")
            } else if let Some((_, query)) = line.split_once("QUERY [").and_then(|(_, rest)| rest.split_once("]: ")) {
                // One that takes a second or more has another level
                format!("[vaultwarden::db::query_logger][DEBUG] QUERY: {query}")
            } else {
                line.to_owned()
            });
        }
        lines.join("\n") + "\n"
    }
}

const KEY_CREATED: &str = "[vaultwarden::auth][INFO] Private key 'data/rsa_key.pem' created correctly\n";

/// Checks that the server tries to connect twice, a second apart, and then exits with 1.
#[track_caller]
fn assert_gives_up_after_two_tries(url: &str, error: &str) -> Fixture {
    let mut fixture = Fixture::new(&[("DATABASE_URL", url), ("DB_CONNECTION_RETRIES", "2")]);
    let started = Instant::now();
    let status = fixture.run();
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(
        fixture.log(),
        format!(
            "{KEY_CREATED}[vaultwarden::util][WARN] Can't connect to database, retrying: {error}\n\
            [vaultwarden][ERROR] Error creating database pool: {error}\n"
        )
    );
    assert_eq!(status.code(), Some(1));
    fixture
}

const BAD_CONNECTION: &str = "DieselCon.\n[CAUSE] BadConnection(\n    \"<driver message>\",\n)";

#[cfg(postgresql)]
#[test]
fn unreachable_postgresql() {
    for scheme in ["postgresql", "postgres"] {
        assert_gives_up_after_two_tries(&format!("{scheme}://127.0.0.1:1/fixture"), BAD_CONNECTION);
    }
}

#[cfg(mysql)]
#[test]
fn unreachable_mysql() {
    for scheme in ["mysql", "mariadb"] {
        assert_gives_up_after_two_tries(&format!("{scheme}://127.0.0.1:1/fixture"), BAD_CONNECTION);
    }
}

/// With SQLite the validation of the config already looks at the URL. Without, only the bootstrap does.
#[test]
fn urls_that_no_backend_takes() {
    let unknown = if cfg!(sqlite) {
        "`DATABASE_URL` does not match any known database scheme (mysql://, mariadb://, postgresql://, sqlite://) and no \
            existing SQLite database was found at 'oracle://host/db'. If you intend to use SQLite, use an explicit \
            `sqlite://` scheme in your `DATABASE_URL`. Otherwise, check your DATABASE_URL for typos or quoting issues."
    } else {
        "`DATABASE_URL` does not match any known database scheme (mysql://, mariadb://, postgresql://, sqlite://)"
    };
    let mut rejected = vec![("oracle://host/db", unknown)];
    if !cfg!(mysql) {
        rejected.push(("mysql://h/db", "`DATABASE_URL` is a MySQL URL, but the 'mysql' feature is not enabled"));
    }
    if !cfg!(postgresql) {
        rejected.push((
            "postgresql://h/db",
            "`DATABASE_URL` is a PostgreSQL URL, but the 'postgresql' feature is not enabled",
        ));
    }
    if !cfg!(sqlite) {
        rejected.push(("sqlite://db", "`DATABASE_URL` is a SQLite URL, but the 'sqlite' feature is not enabled"));
    }
    for (url, error) in rejected {
        let mut fixture = Fixture::new(&[("DATABASE_URL", url)]);
        let status = fixture.run();
        if cfg!(sqlite) {
            assert_eq!(fixture.log(), format!("Error loading config:\n  {error}\n\n"));
            assert_eq!(status.code(), Some(12));
        } else {
            let logged = format!("[vaultwarden::db][ERROR] {error}\n");
            let failed = format!("[vaultwarden][ERROR] Error creating database pool: {error}\n");
            assert_eq!(fixture.log(), format!("{KEY_CREATED}{logged}{failed}"));
            assert_eq!(status.code(), Some(1));
        }
    }
}

#[cfg(sqlite)]
mod sqlite {
    use std::path::Path;

    use diesel::{Connection, QueryableByName, RunQueryDsl, connection::SimpleConnection, sql_types::Text};

    use super::*;

    const URL: &str = "sqlite://data/db.sqlite3";
    // One connection, as the pool opens several at the same time
    const SINGLE: [(&str, &str); 2] = [("DATABASE_MIN_CONNS", "1"), ("DATABASE_MAX_CONNS", "1")];
    const LOG_QUERIES: (&str, &str) = ("LOG_LEVEL", "info,vaultwarden::db::query_logger=debug");

    /// Whether a panic ended the process. The profile of the binary decides how it does that.
    fn panicked(status: ExitStatus) -> bool {
        #[cfg(unix)]
        let aborted = std::os::unix::process::ExitStatusExt::signal(&status) == Some(6);
        #[cfg(not(unix))]
        let aborted = status.code() != Some(0) && status.code() != Some(1);
        aborted || status.code() == Some(101)
    }

    #[derive(QueryableByName)]
    struct Value {
        #[diesel(sql_type = Text)]
        value: String,
    }

    fn connect(path: &Path) -> diesel::SqliteConnection {
        diesel::SqliteConnection::establish(path.to_str().unwrap()).unwrap()
    }

    fn values(path: &Path, sql: &str) -> Vec<String> {
        let rows = diesel::sql_query(sql).load::<Value>(&mut connect(path)).unwrap();
        rows.into_iter().map(|row| row.value).collect()
    }

    /// The migrations of this build in order, as their version and statements.
    fn migrations() -> Vec<(String, String)> {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations/sqlite");
        let mut folders: Vec<_> = fs::read_dir(folder).unwrap().map(|entry| entry.unwrap().path()).collect();
        folders.sort();
        let migration = |path: PathBuf| {
            let name = path.file_name().unwrap().to_str().unwrap();
            let version = name.split('_').next().unwrap().replace('-', "");
            (version, fs::read_to_string(path.join("up.sql")).unwrap())
        };
        folders.into_iter().map(migration).collect()
    }

    /// Replaces the migrations with one line, if each runs once, in order and in a transaction of its own. A new
    /// migration then doesn't change the golden file.
    fn fold_migrations(log: &str) -> String {
        let query = |query: &str| format!("[vaultwarden::db::query_logger][DEBUG] QUERY: {query}\n");
        let record = |version: &str| {
            format!(
                "Query {{ sql: \"INSERT INTO `__diesel_schema_migrations` (`version`) VALUES (?)\", \
                binds: [MigrationVersion({version:?})] }}"
            )
        };
        let all: String = migrations()
            .iter()
            .flat_map(|(version, sql)| {
                [query("\"BEGIN\""), query(&format!("{sql:?}")), query(&record(version)), query("\"COMMIT\"")]
            })
            .collect();
        log.replace(&all, "<each migration in order: BEGIN, its up.sql, the INSERT of its version, COMMIT>\n")
    }

    #[track_caller]
    fn assert_starts(fixture: &mut Fixture, golden: &str) {
        fixture.spawn();
        let status = fixture.wait_for(LAUNCHED);
        assert_eq!(status, None, "{}", fixture.stdout());
        fixture.kill();
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/database_bootstrap").join(golden);
        let log = fold_migrations(&fixture.log());
        if env::var_os("UPDATE_GOLDEN_FILES").is_some() {
            fs::write(&path, &log).unwrap();
        }
        assert_eq!(log, fs::read_to_string(path).unwrap().replace("\r\n", "\n"));
    }

    fn versions(fixture: &Fixture) -> Vec<String> {
        values(&fixture.path("data/db.sqlite3"), "SELECT version AS value FROM __diesel_schema_migrations ORDER BY 1")
    }

    #[test]
    fn statements_on_an_empty_and_on_a_migrated_database() {
        let mut fixture = Fixture::new(&[LOG_QUERIES, SINGLE[0], SINGLE[1]]);
        assert_starts(&mut fixture, "sqlite-empty.log");
        let expected: Vec<_> = migrations().into_iter().map(|(version, _)| version).collect();
        assert_eq!(versions(&fixture), expected);

        assert_starts(&mut fixture, "sqlite-migrated.log");
        assert_eq!(versions(&fixture), expected);
    }

    #[test]
    fn only_missing_migrations_run() {
        let mut fixture = Fixture::new(&[LOG_QUERIES, SINGLE[0], SINGLE[1]]);
        let all = migrations();
        let ((last, last_sql), applied) = all.split_last().unwrap();
        let mut database = connect(&fixture.path("data/db.sqlite3"));
        database
            .batch_execute(
                "CREATE TABLE __diesel_schema_migrations (version VARCHAR(50) PRIMARY KEY NOT NULL,
                run_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP);",
            )
            .unwrap();
        for (version, sql) in applied {
            database.batch_execute(sql).unwrap();
            let record = format!("INSERT INTO __diesel_schema_migrations (version) VALUES ('{version}')");
            database.batch_execute(&record).unwrap();
        }
        drop(database);

        fixture.spawn();
        assert_eq!(fixture.wait_for(LAUNCHED), None, "{}", fixture.stdout());
        fixture.kill();
        let log = fixture.log();
        assert_eq!(log.matches("INSERT INTO `__diesel_schema_migrations`").count(), 1, "{log}");
        assert!(log.contains(&format!("QUERY: {last_sql:?}\n")), "{log}");
        assert_eq!(versions(&fixture).last(), Some(last));
    }

    #[test]
    fn a_failed_migration_ends_the_start_without_a_retry() {
        let mut fixture = Fixture::new(&[("DB_CONNECTION_RETRIES", "3")]);
        let database = fixture.path("data/db.sqlite3");
        connect(&database).batch_execute("CREATE TABLE users (conflict TEXT)").unwrap();
        let status = fixture.run();
        let first = "QueryError(DieselMigrationName { name: \"2018-01-14-171611_create_tables\", version: \
            MigrationVersion(\"20180114171611\") }, DatabaseError(Unknown, \"table users already exists\"))";
        assert_eq!(
            fixture.log(),
            format!(
                "{KEY_CREATED}[panic][ERROR] thread 'main' panicked at 'Error running migrations: {first}': \
                src/db/mod.rs:\n"
            )
        );
        assert!(panicked(status), "{status}");
        assert_eq!(versions(&fixture), Vec::<String>::new());
    }

    #[test]
    fn a_locked_database_ends_the_start_without_a_wait_or_retry() {
        for (wal, error) in [("true", "Failed to turn on WAL: "), ("false", "Error running migrations: ")] {
            let mut fixture = Fixture::new(&[("DB_CONNECTION_RETRIES", "3"), ("ENABLE_DB_WAL", wal)]);
            let mut other = connect(&fixture.path("data/db.sqlite3"));
            other.batch_execute("CREATE TABLE other (id TEXT); BEGIN EXCLUSIVE").unwrap();
            let status = fixture.run();
            let log = fixture.log();
            let start = format!("{KEY_CREATED}[panic][ERROR] thread 'main' panicked at '{error}");
            assert!(log.starts_with(&start) && log.contains("\"database is locked\""), "{log}");
            assert!(log.ends_with("': src/db/mod.rs:\n"), "{log}");
            assert!(panicked(status), "{status}");
        }
    }

    #[test]
    fn a_read_only_connection() {
        // It can't create the database
        let read_only = format!("{URL}?mode=ro");
        let mut fixture = assert_gives_up_after_two_tries(&read_only, BAD_CONNECTION);
        assert!(!fixture.path("data/db.sqlite3").exists());

        // Nor migrate it. An empty file is an empty database.
        fs::write(fixture.path("data/db.sqlite3"), "").unwrap();
        let status = fixture.run();
        let log = fixture.log();
        assert!(log.contains("attempt to write a readonly database") && log.ends_with("': src/db/mod.rs:\n"), "{log}");
        assert!(panicked(status), "{status}");

        // One that is up to date needs neither
        fs::remove_file(fixture.path("data/db.sqlite3")).unwrap();
        for url in [URL, &read_only] {
            fixture.command.env("DATABASE_URL", url);
            fixture.spawn();
            assert_eq!(fixture.wait_for(LAUNCHED), None, "{}", fixture.stdout());
            fixture.kill();
        }
    }

    #[test]
    fn a_missing_folder_fails_the_validation_of_the_config() {
        let mut fixture = Fixture::new(&[("DATABASE_URL", "sqlite://missing/db.sqlite3")]);
        let status = fixture.run();
        let error = "SQLite database directory `missing` does not exist or is not a directory";
        assert_eq!(fixture.log(), format!("Error loading config:\n  {error}\n\n"));
        assert_eq!(status.code(), Some(12));
        assert!(!fixture.path("missing").exists());
    }

    /// Zero retries without an end, and each try starts from the beginning.
    #[test]
    fn a_database_that_appears_later() {
        let url = format!("{URL}?mode=rw");
        let mut fixture = Fixture::new(&[("DATABASE_URL", &url), ("DB_CONNECTION_RETRIES", "0")]);
        fixture.spawn();
        let retrying = format!("[vaultwarden::util][WARN] Can't connect to database, retrying: {BAD_CONNECTION}\n");
        assert_eq!(fixture.wait_for("retrying"), None, "{}", fixture.stdout());
        fs::write(fixture.path("data/db.sqlite3"), "").unwrap();
        assert_eq!(fixture.wait_for(LAUNCHED), None, "{}", fixture.stdout());
        let log = fixture.log();
        assert!(log.starts_with(&format!("{KEY_CREATED}{retrying}")) && !log.contains("ERROR"), "{log}");
        assert_eq!(versions(&fixture).len(), migrations().len());
    }

    /// A pool that can't be filled is an error that is retried, after the migrations.
    #[test]
    fn a_failed_statement_for_new_connections() {
        let init = [("DATABASE_CONN_INIT", "NONSENSE"), ("DATABASE_TIMEOUT", "1"), ("DB_CONNECTION_RETRIES", "2")];
        let mut fixture = Fixture::new(&init);
        let status = fixture.run();
        let log: String = fixture.log().split_inclusive('\n').filter(|line| !line.starts_with("[r2d2]")).collect();
        let error = "Failed to create pool.\n[CAUSE] Error(\n    Some(\n        \"near \\\"NONSENSE\\\": syntax error\",\n    ),\n)\n";
        assert_eq!(
            log,
            format!(
                "{KEY_CREATED}[vaultwarden::util][WARN] Can't connect to database, retrying: {error}\
                [vaultwarden][ERROR] Error creating database pool: {error}"
            )
        );
        assert_eq!(status.code(), Some(1));
        assert_eq!(versions(&fixture).len(), migrations().len());
    }

    /// The steps before the bootstrap stop the server while there is no database yet.
    #[test]
    fn checks_before_the_bootstrap() {
        let mut fixture = Fixture::new(&[("WEB_VAULT_ENABLED", "true")]);
        assert_eq!(fixture.run().code(), Some(1));
        assert!(fixture.log().contains("[vaultwarden][ERROR] Web vault is not found at 'web-vault/'."));
        assert!(!fixture.path("data/db.sqlite3").exists());

        let mut fixture = Fixture::new(&[("TMP_FOLDER", "file/tmp")]);
        fs::write(fixture.path("file"), "").unwrap();
        assert!(panicked(fixture.run()));
        assert!(fixture.log().contains("panicked at 'Error creating tmp folder directory 'file/tmp'"));
        assert!(!fixture.path("data/db.sqlite3").exists());

        // The data folder
        let mut fixture = Fixture::new(&[("DATA_FOLDER", "missing"), ("DATABASE_URL", "sqlite://data/db.sqlite3")]);
        assert_eq!(fixture.run().code(), Some(1));
        assert!(fixture.log().starts_with("[vaultwarden][ERROR] Data folder 'missing' doesn't exist.\n"));
        assert!(!fixture.path("data/db.sqlite3").exists());

        // The private key
        let mut fixture = Fixture::new(&[("RSA_KEY_FILENAME", "file/key")]);
        fs::write(fixture.path("file"), "").unwrap();
        assert_eq!(fixture.run().code(), Some(1));
        assert!(fixture.log().starts_with("[vaultwarden][ERROR] Error creating/reading private key"));
        assert!(!fixture.path("data/db.sqlite3").exists());
    }

    /// `backup` never bootstraps: it neither creates nor migrates a database.
    #[test]
    fn backup_command() {
        let mut fixture = Fixture::new(&[]);
        fixture.command.arg("backup");
        assert_eq!(fixture.run().code(), Some(1));
        assert!(
            fixture.stdout().starts_with("Backup failed. DieselCon.\n[CAUSE] BadConnection("),
            "{}",
            fixture.stdout()
        );
        assert_eq!(fs::read_dir(fixture.path("data")).unwrap().count(), 0);

        let database = fixture.path("data/db.sqlite3");
        connect(&database).batch_execute("CREATE TABLE users (kept TEXT); INSERT INTO users VALUES ('row')").unwrap();
        assert_eq!(fixture.run().code(), Some(0));
        let stdout = fixture.stdout();
        let backup =
            stdout.strip_prefix("Backup to '").and_then(|path| path.strip_suffix("' was successful\n")).unwrap();
        for path in [database, fixture.path(backup)] {
            assert_eq!(values(&path, "SELECT name AS value FROM sqlite_master"), ["users"]);
            assert_eq!(values(&path, "SELECT kept AS value FROM users"), ["row"]);
        }
    }
}
