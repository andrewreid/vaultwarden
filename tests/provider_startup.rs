//! Checks the guard on the provider and HA inputs from the outside, see "FND-05a scope" in
//! docs/ha/FND-05-provider-rules.md.
//!
//! The golden files hold all that the binary wrote to stdout before it had the guard. Only the version in the banner, the
//! time of a log line and the port that the server listens on have a placeholder, as they differ between builds or runs.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(60);
const UNSUPPORTED_JOBS: &str = "VW_PROVIDER_JOBS has an unsupported value, only `local` is supported";
// The build script passes it to this test as well
const VERSION: Option<&str> = option_env!("VW_VERSION");
const INPUTS: [&str; 9] = [
    "VW_PROVIDER_CONFIG",
    "VW_PROVIDER_BUS",
    "VW_PROVIDER_JOBS",
    "VW_PROVIDER_AVAILABILITY",
    "VW_HA_PROFILE",
    "VW_HA_CONFIG_MODE",
    "VW_HA_DEPLOYMENT_ID",
    "VW_HA_SITE_ID",
    "VW_HA_POLICY_REVISION",
];

/// The binary with an environment and a working directory of its own.
struct Fixture {
    root: PathBuf,
    command: Command,
    child: Option<Child>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _killed = child.kill();
            let _status = child.wait();
        }
        let _cleanup = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new(args: &[&str]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vaultwarden"));
        command.args(args);
        Self::with_command(command)
    }

    fn with_command(mut command: Command) -> Self {
        let root = env::temp_dir().join(format!("vaultwarden-startup-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("cwd/data")).unwrap();

        command
            .current_dir(root.join("cwd"))
            .env_clear()
            .env("ROCKET_ADDRESS", "127.0.0.1")
            .env("ROCKET_PORT", "0")
            .env("WEB_VAULT_ENABLED", "false")
            .stdin(Stdio::null())
            .stdout(fs::File::create(root.join("stdout")).unwrap())
            .stderr(fs::File::create(root.join("stderr")).unwrap());
        if !cfg!(sqlite) {
            // Nothing listens there
            let scheme = if cfg!(postgresql) {
                "postgresql"
            } else {
                "mysql"
            };
            command.env("DATABASE_URL", format!("{scheme}://127.0.0.1:1/fixture")).env("DB_CONNECTION_RETRIES", "1");
        }

        Self {
            root,
            command,
            child: None,
        }
    }

    fn write(&self, name: &str, content: impl AsRef<[u8]>) {
        fs::write(self.root.join("cwd").join(name), content).unwrap();
    }

    fn spawn(&mut self) {
        self.child = Some(self.command.spawn().unwrap());
    }

    /// Waits until the process writes `marker` to stdout. Returns the status if it exits without doing so.
    fn wait_for(&mut self, marker: &str) -> Option<ExitStatus> {
        self.poll(|stdout, _| stdout.contains(marker))
    }

    /// Waits until the process exits.
    fn wait(&mut self) -> ExitStatus {
        self.poll(|_, _| false).unwrap()
    }

    /// Calls `done` with stdout so far and whether the process still runs, until it is or the process has exited.
    fn poll(&mut self, done: impl Fn(&str, bool) -> bool) -> Option<ExitStatus> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let status = self.child.as_mut().unwrap().try_wait().unwrap();
            if done(&self.stream("stdout"), status.is_none()) {
                return None;
            }
            if status.is_some() {
                return status;
            }
            assert!(Instant::now() < deadline, "timed out:\n{}\n{}", self.stream("stdout"), self.stream("stderr"));
            sleep(Duration::from_millis(10));
        }
    }

    /// Runs a process that has to exit by itself, without serving.
    fn run(&mut self) -> ExitStatus {
        self.spawn();
        let status = self.wait_for("Rocket has launched");
        status.unwrap_or_else(|| panic!("it serves:\n{}", self.stream("stdout")))
    }

    fn exit_code(&mut self) -> Option<i32> {
        self.run().code()
    }

    fn stream(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap()
    }

    /// Everything in the working directory of the process.
    fn files(&self) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn visit(directory: &Path, files: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, files);
                    files.insert(path, None);
                } else {
                    let content = fs::read(&path).unwrap();
                    files.insert(path, Some(content));
                }
            }
        }

        let mut files = BTreeMap::new();
        visit(&self.root.join("cwd"), &mut files);
        files
    }
}

fn golden(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/provider_startup").join(name);
    fs::read_to_string(path).unwrap().replace("\r\n", "\n")
}

/// All that a server writes to stdout, as this build does it.
fn server_golden(name: &str) -> String {
    let version = VERSION.map_or_else(String::new, |version| format!("|{:^68}|\n", format!("Version {version}")));
    let mut expected = golden(name).replacen("<version>\n", &version, 1);
    if cfg!(feature = "unsafe_test_mode") {
        let warning = "[<time>][vaultwarden][WARN] This build has `unsafe_test_mode`: its test seeder at /test/seeder \
            creates accounts without any checks. Never use it outside of tests!\n";
        expected.insert_str(expected.find("[<time>][start]").unwrap(), warning);
    }
    expected
}

/// All that a server writes before it loads the config.
fn banner() -> String {
    server_golden("server.stdout").split_inclusive("-/\n\n").next().unwrap().to_owned()
}

/// Puts the placeholders of the golden files in the place of the time of each log line and the port of the server.
fn normalize(stdout: &str) -> String {
    let normalize_line = |line: &str| {
        let Some(log) = line.split_at_checked(25).and_then(|(time, log)| is_log_time(time).then_some(log)) else {
            return line.to_owned();
        };
        let launched = "[start][INFO] Rocket has launched from http://127.0.0.1:";
        match log.strip_prefix(launched) {
            Some(port) if port.parse::<u16>().is_ok() => format!("[<time>]{launched}<port>"),
            _ => format!("[<time>]{log}"),
        }
    };
    stdout.split('\n').map(normalize_line).collect::<Vec<_>>().join("\n")
}

fn is_log_time(time: &str) -> bool {
    mask_digits(time) == "[0000-00-00 00:00:00.000]"
}

fn mask_digits(text: &str) -> String {
    text.replace(|c: char| c.is_ascii_digit(), "0")
}

/// Checks that an input stops the process before it reads the saved config, touches a store or serves.
#[track_caller]
fn assert_rejected(args: &[&str], stdout: &str, reason: &str, configure: impl FnOnce(&mut Fixture)) {
    let mut fixture = Fixture::new(args);
    // Both would show up in the output once they are read
    fixture.write("data/config.json", r#"{"signups_allowed":false}"#);
    fixture.command.env("ICON_CACHE_TTL", "not-a-number");
    configure(&mut fixture);

    let files = fixture.files();
    let code = fixture.exit_code();
    assert_eq!(fixture.stream("stderr"), format!("Error loading config:\n  {reason}\n\n"));
    assert_eq!(normalize(&fixture.stream("stdout")), stdout, "{reason}");
    assert_eq!(code, Some(12), "{reason}");
    assert_eq!(fixture.files(), files, "{reason}");
}

#[track_caller]
fn assert_server_rejected(reason: &str, configure: impl FnOnce(&mut Fixture)) {
    assert_rejected(&[], &banner(), reason, configure);
}

#[test]
fn unsupported_and_invalid_values_are_rejected() {
    for (key, accepted, values) in [
        ("VW_PROVIDER_CONFIG", "json", ["postgresql", "JSON", "json "].as_slice()),
        ("VW_PROVIDER_BUS", "local", &["postgresql", "Local", " local"]),
        ("VW_PROVIDER_JOBS", "local", &["postgresql", "none", "local\n"]),
        ("VW_PROVIDER_AVAILABILITY", "standalone", &["verified", "local"]),
        ("VW_HA_PROFILE", "standalone", &["one-site", "active-passive", "active-active", "secret-typo"]),
        ("VW_HA_CONFIG_MODE", "standalone", &["managed", "distributed", "json"]),
    ] {
        let reason = format!("has an unsupported value, only `{accepted}` is supported");
        for value in values {
            assert_server_rejected(&format!("{key} {reason}"), |fixture| {
                fixture.command.env(key, value);
            });
        }
        assert_server_rejected(&format!("{key} {reason}"), |fixture| {
            fixture.write("input", format!("{}\n", values[0]));
            fixture.command.env(format!("{key}_FILE"), "input");
        });
    }
}

#[test]
fn ha_identity_and_revision_are_rejected() {
    for key in ["VW_HA_DEPLOYMENT_ID", "VW_HA_SITE_ID", "VW_HA_POLICY_REVISION"] {
        let reason = format!("{key} is not supported by a standalone server");
        assert_server_rejected(&reason, |fixture| {
            fixture.command.env(key, "standalone");
        });
        assert_server_rejected(&reason, |fixture| {
            fixture.write("input", "standalone\n");
            fixture.command.env(format!("{key}_FILE"), "input").env("VW_HA_PROFILE", "standalone");
        });
    }
}

#[test]
fn postgresql_jobs_are_rejected_with_polling_on_and_off() {
    for interval in ["30000", "0"] {
        assert_server_rejected(UNSUPPORTED_JOBS, |fixture| {
            fixture.command.env("VW_PROVIDER_JOBS", "postgresql").env("JOB_POLL_INTERVAL_MS", interval);
        });
    }
}

#[test]
fn conflicting_inputs_are_rejected() {
    for key in INPUTS {
        let key_file = format!("{key}_FILE");
        assert_server_rejected(&format!("{key} and {key_file} are both set"), |fixture| {
            fixture.write("input", "local");
            fixture.command.env(key, "local").env(&key_file, "input");
        });
    }
}

#[test]
fn unreadable_files_are_rejected() {
    for key in INPUTS {
        assert_server_rejected(&format!("{key}_FILE can't be read: entity not found"), |fixture| {
            fixture.command.env(format!("{key}_FILE"), "secret-path");
        });
    }
    #[cfg(unix)]
    assert_server_rejected("VW_PROVIDER_JOBS_FILE can't be read: is a directory", |fixture| {
        fixture.command.env("VW_PROVIDER_JOBS_FILE", "data");
    });
}

#[test]
fn empty_inputs_are_rejected() {
    for key in INPUTS {
        assert_server_rejected(&format!("{key} is empty"), |fixture| {
            fixture.command.env(key, "");
        });
        assert_server_rejected(&format!("{key}_FILE is empty"), |fixture| {
            fixture.write("input", " \n");
            fixture.command.env(format!("{key}_FILE"), "input");
        });
    }
}

#[test]
fn inputs_that_are_not_unicode_are_rejected() {
    for key in INPUTS {
        let key_file = format!("{key}_FILE");
        assert_server_rejected(&format!("{key_file} doesn't contain valid UTF-8"), |fixture| {
            fixture.write("input", b"local\xff");
            fixture.command.env(&key_file, "input");
        });
        #[cfg(unix)]
        {
            use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

            for name in [key, &key_file] {
                assert_server_rejected(&format!("{name} is not valid Unicode"), |fixture| {
                    fixture.command.env(name, OsStr::from_bytes(b"local\xff"));
                });
            }
        }
    }
}

#[test]
fn inputs_from_dotenv_are_rejected() {
    let stdout = banner() + "[INFO] Using environment file `.env` for configuration.\n\n";
    assert_rejected(&[], &stdout, UNSUPPORTED_JOBS, |fixture| {
        fixture.write(".env", "VW_PROVIDER_JOBS=postgresql\n");
    });
    assert_rejected(&[], &stdout, "VW_PROVIDER_BUS and VW_PROVIDER_BUS_FILE are both set", |fixture| {
        fixture.write(".env", "VW_PROVIDER_BUS_FILE=input\n");
        fixture.command.env("VW_PROVIDER_BUS", "local");
    });
}

#[cfg(unix)]
#[test]
fn dotenv_does_not_hide_inputs_that_are_not_unicode() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let stdout = banner() + "[INFO] Using environment file `.env` for configuration.\n\n";
    for (name, dotenv) in
        [("VW_PROVIDER_JOBS", "VW_PROVIDER_JOBS=local\n"), ("VW_PROVIDER_JOBS_FILE", "VW_PROVIDER_JOBS_FILE=input\n")]
    {
        assert_rejected(&[], &stdout, &format!("{name} is not valid Unicode"), |fixture| {
            fixture.write("input", "local");
            fixture.write(".env", dotenv);
            fixture.command.env(name, OsStr::from_bytes(b"postgresql\xff"));
        });

        // An error of dotenv itself still comes first
        let mut fixture = Fixture::new(&[]);
        fixture.command.env("ENV_FILE", "missing").env(name, OsStr::from_bytes(b"postgresql\xff"));
        assert_eq!(fixture.exit_code(), Some(255));
        let missing = banner() + "[ERROR] The configured ENV_FILE `missing` was not found!\n\n";
        assert_eq!(fixture.stream("stdout"), missing);
        assert_eq!(fixture.stream("stderr"), "");
    }

    // Without a dotenv file nothing is replaced, but the encoding still comes before the conflict
    for (name, other) in [("VW_PROVIDER_JOBS", "VW_PROVIDER_JOBS_FILE"), ("VW_PROVIDER_JOBS_FILE", "VW_PROVIDER_JOBS")]
    {
        assert_server_rejected(&format!("{name} is not valid Unicode"), |fixture| {
            fixture.write("input", "local");
            fixture.command.env(name, OsStr::from_bytes(b"postgresql\xff")).env(other, "input");
        });
    }
}

#[test]
fn inputs_are_rejected_when_nobody_reads_stderr() {
    let mut fixture = Fixture::new(&[]);
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    fixture.command.env("VW_PROVIDER_JOBS", "postgresql").stderr(writer);
    assert_eq!(fixture.exit_code(), Some(12));
    assert_eq!(fixture.stream("stdout"), banner());
}

/// Runs `--version` with both forms of `key`, which panics, and checks what that writes to stderr.
fn run_conflict(key: &str, others: &[(&str, &str)]) -> (ExitStatus, String) {
    let key_file = format!("{key}_FILE");
    let mut fixture = Fixture::new(&["--version"]);
    fixture.command.env(key, "a").env(&key_file, "b").envs(others.iter().copied());
    let status = fixture.run();

    // The thread ID and the position in the file vary
    let stderr = fixture.stream("stderr");
    let (header, message) = stderr.trim_start_matches('\n').split_once(":\n").unwrap();
    assert!(header.starts_with("thread '<unnamed>' "), "{stderr}");
    let (_, site) = header.split_once(" panicked at ").unwrap();
    assert_eq!(mask_digits(site).trim_end_matches(['0', ':']), "src/util.rs", "{stderr}");
    assert_eq!(
        message,
        format!(
            "You should not define both {key} and {key_file}!\n\
            note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n"
        )
    );
    (status, fixture.stream("stdout"))
}

#[test]
fn conflict_on_the_dotenv_file_still_panics() {
    // The profile of the binary decides how a panic ends it. One in the config itself, after the guard, shows which it is.
    let (control, _) = run_conflict("DOMAIN", &[]);
    #[cfg(unix)]
    let aborts = std::os::unix::process::ExitStatusExt::signal(&control) == Some(6);
    #[cfg(not(unix))]
    let aborts = control.code() != Some(12);

    let (status, stdout) = run_conflict("ENV_FILE", &[("VW_PROVIDER_JOBS", "postgresql")]);
    if aborts {
        #[cfg(unix)]
        assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(6), "{status}");
        assert_eq!(status.code(), control.code());
        assert_eq!(stdout, "");
    } else {
        assert_eq!((control.code(), status.code()), (Some(12), Some(12)));
        assert_eq!(stdout, "Error loading config:\n  Any { .. }\n\n");
    }
}

#[test]
fn version_without_inputs() {
    let mut fixture = Fixture::new(&["--version"]);
    let files = fixture.files();
    assert_eq!(fixture.exit_code(), Some(0));
    let version = VERSION.unwrap_or("(Version info from Git not present)");
    assert_eq!(fixture.stream("stdout"), format!("Vaultwarden {version}\nWeb-Vault Version file missing\n"));
    assert_eq!(fixture.stream("stderr"), "");
    assert_eq!(fixture.files(), files);
}

#[cfg(sqlite)]
#[test]
fn backup_without_inputs() {
    let mut fixture = Fixture::new(&["backup"]);
    // SQLite takes an empty file for an empty database
    fixture.write("data/db.sqlite3", "");
    let files = fixture.files();
    assert_eq!(fixture.exit_code(), Some(0));

    let created: Vec<_> = fixture.files().into_keys().filter(|path| !files.contains_key(path)).collect();
    let [backup] = created.as_slice() else {
        panic!("{created:?}");
    };
    let name = backup.file_name().unwrap().to_str().unwrap();
    let time = name.strip_prefix("db_").and_then(|name| name.strip_suffix(".sqlite3"));
    assert_eq!(time.map(mask_digits).as_deref(), Some("00000000_000000"), "{name}");
    let path = Path::new("data").join(name);
    assert_eq!(fixture.stream("stdout"), format!("Backup to '{}' was successful\n", path.display()));
    assert_eq!(fixture.stream("stderr"), "");
}

#[test]
fn commands_that_load_the_config_reject_inputs() {
    let commands: &[_] = if cfg!(sqlite) {
        &["--version", "backup"]
    } else {
        &["--version"]
    };
    for command in commands {
        assert_rejected(&[command], "", UNSUPPORTED_JOBS, |fixture| {
            fixture.command.env("VW_PROVIDER_JOBS", "postgresql");
        });
    }
}

#[test]
fn help_is_the_same_with_rejected_inputs() {
    let version = VERSION.unwrap_or("(Version info from Git not present)");
    for jobs in [None, Some("postgresql")] {
        let mut fixture = Fixture::new(&["--help"]);
        fixture.command.envs(jobs.map(|jobs| ("VW_PROVIDER_JOBS", jobs)));
        assert_eq!(fixture.exit_code(), Some(0));
        assert_eq!(fixture.stream("stdout"), format!("Vaultwarden {version}\n{}\n", golden("help.stdout")));
        assert_eq!(fixture.stream("stderr"), "");
    }
}

#[cfg(not(sqlite))]
#[test]
fn backup_without_sqlite_ignores_rejected_inputs() {
    let mut fixture = Fixture::new(&["backup"]);
    fixture.command.env("VW_PROVIDER_JOBS", "postgresql");
    assert_eq!(fixture.exit_code(), Some(1));
    assert_eq!(
        fixture.stream("stdout"),
        "Backup failed. The database type is not SQLite. Backups only works for SQLite databases\n"
    );
    assert_eq!(fixture.stream("stderr"), "");
}

/// Enters a password at both prompts of `hash`, which reads it from a terminal. `script` provides one.
#[cfg(unix)]
#[test]
fn hash_does_not_load_the_config() {
    use std::io::Write;

    const HASH: &str = r#"exec "$FIXTURE_BINARY" hash >../hash-stdout 2>../hash-stderr"#;

    for (name, value) in [("VW_PROVIDER_JOBS", "postgresql"), ("ENV_FILE", "missing")] {
        let mut command = Command::new("script");
        if cfg!(any(target_os = "linux", target_os = "android")) {
            command.args(["-q", "-e", "-c", HASH, "/dev/null"]);
        } else {
            command.args(["-q", "/dev/null", "/bin/sh", "-c", HASH]);
        }
        let mut fixture = Fixture::with_command(command);
        fixture.command.env("FIXTURE_BINARY", env!("CARGO_BIN_EXE_vaultwarden")).env(name, value);
        fixture.command.stdin(Stdio::piped());
        let files = fixture.files();

        fixture.spawn();
        for prompt in ["Password: ", "Confirm Password: "] {
            let status = fixture.wait_for(prompt);
            assert_eq!(status, None, "{}\n{}", fixture.stream("hash-stdout"), fixture.stream("hash-stderr"));
            // This stays open, as the end of the input would end the terminal
            fixture.child.as_mut().unwrap().stdin.as_mut().unwrap().write_all(b"synthetic password\n").unwrap();
        }
        assert_eq!(fixture.wait().code(), Some(0), "{name}");

        assert_eq!(fixture.stream("hash-stderr"), "", "{name}");
        let stdout = fixture.stream("hash-stdout");
        let [intro, "", "", token, "", duration, ""] = stdout.split('\n').collect::<Vec<_>>()[..] else {
            panic!("{name}: {stdout}");
        };
        assert_eq!(intro, "Generate an Argon2id PHC string using the 'bitwarden' preset:");
        let token = token.strip_prefix("ADMIN_TOKEN='$argon2id$v=19$m=65540,t=3,p=4$").unwrap();
        let (salt, hash) = token.strip_suffix('\'').unwrap().split_once('$').unwrap();
        assert_eq!((salt.len(), hash.len()), (43, 43), "{stdout}");
        let duration = duration.strip_prefix("Generation of the Argon2id PHC string took: ").unwrap();
        assert!(duration.ends_with('s') && !duration.contains(' '), "{stdout}");
        assert_eq!(fixture.files(), files, "{name}");
    }
}

#[cfg(sqlite)]
mod server {
    #[cfg(unix)]
    use std::process::Command;

    use super::{Fixture, normalize, server_golden};

    const DEFAULTS: [(&str, &str); 6] = [
        ("VW_PROVIDER_CONFIG", "json"),
        ("VW_PROVIDER_BUS", "local"),
        ("VW_PROVIDER_JOBS", "local"),
        ("VW_PROVIDER_AVAILABILITY", "standalone"),
        ("VW_HA_PROFILE", "standalone"),
        ("VW_HA_CONFIG_MODE", "standalone"),
    ];

    /// Starts a server, stops it once it serves and checks all that it wrote.
    #[track_caller]
    fn assert_serves(expected: &str, configure: impl FnOnce(&mut Fixture)) {
        #[cfg(unix)]
        let mut fixture = {
            // It can serve before it handles signals. Until then it ignores SIGTERM, as it inherits that from the shell.
            let mut command = Command::new("/bin/sh");
            command.args(["-c", r#"trap "" TERM; exec "$0""#, env!("CARGO_BIN_EXE_vaultwarden")]);
            Fixture::with_command(command)
        };
        #[cfg(not(unix))]
        let mut fixture = Fixture::new(&[]);
        configure(&mut fixture);
        fixture.spawn();
        let status = fixture.wait_for("Rocket has launched from http://127.0.0.1:");
        assert_eq!(status, None, "{}\n{}", fixture.stream("stdout"), fixture.stream("stderr"));

        let expected = server_golden(expected);
        #[cfg(unix)]
        {
            let pid = fixture.child.as_ref().unwrap().id().to_string();
            fixture.poll(|stdout, running| {
                let received = stdout.contains("Received SIGTERM");
                if !received && running {
                    Command::new("kill").args(["-TERM", &pid]).status().unwrap();
                }
                received
            });
            assert_eq!(fixture.wait().code(), Some(0), "{}", fixture.stream("stdout"));
        }
        // There is no signal for a graceful shutdown elsewhere
        #[cfg(not(unix))]
        let expected = expected.split_inclusive('\n').take_while(|line| !line.contains("SIGTERM")).collect::<String>();

        assert_eq!(normalize(&fixture.stream("stdout")), expected);
        assert_eq!(fixture.stream("stderr"), "");
    }

    #[test]
    fn omitted_inputs() {
        assert_serves("server.stdout", |_| {});
    }

    #[test]
    fn explicit_defaults() {
        assert_serves("server.stdout", |fixture| {
            fixture.command.envs(DEFAULTS);
        });
    }

    #[test]
    fn explicit_defaults_from_files() {
        assert_serves("server.stdout", |fixture| {
            for (key, value) in DEFAULTS {
                fixture.write(key, format!("  {value} \n"));
                fixture.command.env(format!("{key}_FILE"), key);
            }
        });
    }

    #[test]
    fn explicit_defaults_from_dotenv() {
        assert_serves("server-dotenv.stdout", |fixture| {
            fixture.write("config", "json\n");
            fixture.write("bus", " local\n");
            fixture.write(
                ".env",
                concat!(
                    "VW_PROVIDER_BUS_FILE=bus\n",
                    "VW_PROVIDER_JOBS=local\n",
                    "VW_PROVIDER_AVAILABILITY=standalone\n",
                    "VW_HA_CONFIG_MODE=standalone\n",
                    // The environment of the process wins
                    "VW_PROVIDER_CONFIG_FILE=missing\n",
                    "VW_HA_PROFILE=active-active\n",
                ),
            );
            fixture.command.env("VW_PROVIDER_CONFIG_FILE", "config").env("VW_HA_PROFILE", "standalone");
        });
    }

    #[test]
    fn unrelated_names() {
        assert_serves("server.stdout", |fixture| {
            // What Kubernetes sets for the services `vw-ha`, `vw-ha-postgres`, `vw-ha-profile` and `vw-provider-jobs`
            for service in ["VW_HA", "VW_HA_POSTGRES", "VW_HA_PROFILE", "VW_PROVIDER_JOBS"] {
                for (name, value) in [
                    ("SERVICE_HOST", "10.0.0.11"),
                    ("SERVICE_PORT", "5432"),
                    ("PORT", "tcp://10.0.0.11:5432"),
                    ("PORT_5432_TCP", "tcp://10.0.0.11:5432"),
                    ("PORT_5432_TCP_PROTO", "tcp"),
                    ("PORT_5432_TCP_PORT", "5432"),
                    ("PORT_5432_TCP_ADDR", "10.0.0.11"),
                ] {
                    fixture.command.env(format!("{service}_{name}"), value);
                }
            }
            // Misspelled, and inputs of boundaries without a selector
            for name in ["VW_PROVIDER_JOB", "VW_PROVIDER_DATABASE", "VW_PROVIDER_AUTH", "VW_HA_MODE", "VW_HA_SITE"] {
                fixture.command.env(name, "postgresql").env(format!("{name}_FILE"), "missing");
            }
        });
    }

    #[test]
    fn malformed_saved_config() {
        assert_serves("server-malformed-config.stdout", |fixture| {
            fixture.write("data/config.json", r#"{"signups_allowed":"#);
            fixture.command.envs(DEFAULTS);
        });
    }

    #[test]
    fn disabled_job_scheduler() {
        assert_serves("server-jobs-disabled.stdout", |fixture| {
            fixture.command.env("JOB_POLL_INTERVAL_MS", "0");
        });
        assert!(
            server_golden("server-jobs-disabled.stdout")
                .contains("[<time>][vaultwarden][INFO] Job scheduler disabled.\n")
        );
    }
}
