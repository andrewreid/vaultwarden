//! Checks selection and refusals at startup. See docs/ha/CFG-05-provider-selection.md.
//!
//! The golden files hold all that the binary wrote to stdout before it had the guard. Only the version in the banner, the
//! time of a log line and the port that the server listens on have a placeholder, as they differ between builds or runs.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread::{self, sleep},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(60);
const POSTGRESQL_CONFIG: &str = if cfg!(postgresql) {
    "ConfigStore postgresql is not implemented"
} else {
    "ConfigStore postgresql requires feature postgresql"
};
const POSTGRESQL_BUS: &str = if cfg!(postgresql) {
    "Bus postgresql is not implemented"
} else {
    "Bus postgresql requires feature postgresql"
};
const POSTGRESQL_JOBS: &str = if cfg!(postgresql) {
    "JobStore postgresql is not implemented"
} else {
    "JobStore postgresql requires feature postgresql"
};
const DATABASE_FEATURE: &str = "Database postgresql requires feature postgresql";
/// For `configure_managed`. What comes after the selection is in tests/managed_startup.rs.
const MANAGED_REFUSAL: &str = if cfg!(postgresql) {
    "database: PGSERVICE must not be set, as only DATABASE_URL may describe the connection"
} else {
    DATABASE_FEATURE
};
const HA_DEFAULT_REFUSAL: &str = if cfg!(postgresql) {
    "ConfigStore json does not declare Managed"
} else {
    DATABASE_FEATURE
};
const REVISION: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const DATABASE_URL: &str = "postgresql://fixture:fixture@127.0.0.1:1/fixture?sslmode=disable";
const IDENTITIES: [(&str, &str); 2] = [("VW_HA_DEPLOYMENT_ID", "prod"), ("VW_HA_SITE_ID", "site-1")];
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
fn unknown_selector_values_are_rejected() {
    for (key, expected, values) in [
        ("VW_PROVIDER_CONFIG", "json, postgresql", ["JSON", "json "].as_slice()),
        ("VW_PROVIDER_BUS", "local, postgresql", &["Local", " local"]),
        ("VW_PROVIDER_JOBS", "local, postgresql", &["none", "local\n"]),
        ("VW_PROVIDER_AVAILABILITY", "standalone, verified", &["local"]),
        ("VW_HA_PROFILE", "standalone, one-site, active-passive, active-active", &["secret-typo"]),
        ("VW_HA_CONFIG_MODE", "standalone, managed, distributed", &["json"]),
    ] {
        for value in values {
            assert_server_rejected(&format!("{key} has an unsupported value, expected {expected}"), |fixture| {
                fixture.command.env(key, value);
            });
        }
    }
}

#[test]
fn selectors_refuse_precisely_in_both_input_forms() {
    for (key, value, reason) in [
        ("VW_PROVIDER_CONFIG", "postgresql", POSTGRESQL_CONFIG),
        ("VW_PROVIDER_BUS", "postgresql", POSTGRESQL_BUS),
        ("VW_PROVIDER_JOBS", "postgresql", POSTGRESQL_JOBS),
        (
            "VW_PROVIDER_AVAILABILITY",
            "verified",
            if cfg!(postgresql) {
                "Availability verified is not implemented"
            } else {
                DATABASE_FEATURE
            },
        ),
        ("VW_HA_CONFIG_MODE", "managed", MANAGED_REFUSAL),
        ("VW_HA_CONFIG_MODE", "distributed", "VW_HA_CONFIG_MODE=distributed requires VW_PROVIDER_CONFIG=postgresql"),
        ("VW_HA_PROFILE", "one-site", HA_DEFAULT_REFUSAL),
        ("VW_HA_PROFILE", "active-passive", HA_DEFAULT_REFUSAL),
        ("VW_HA_PROFILE", "active-active", HA_DEFAULT_REFUSAL),
    ] {
        for from_file in [false, true] {
            assert_server_rejected(reason, |fixture| {
                fixture.command.envs(IDENTITIES).env("DATABASE_URL", DATABASE_URL);
                if value == "managed" {
                    fixture.command.env("VW_HA_POLICY_REVISION", REVISION).env("PGSERVICE", "marker");
                }
                if from_file {
                    fixture.write("input", format!("  {value} \n"));
                    fixture.command.env(format!("{key}_FILE"), "input");
                } else {
                    fixture.command.env(key, value);
                }
            });
        }
    }
}

#[test]
fn selection_validation_order() {
    for (inputs, reason) in [
        ([("VW_PROVIDER_BUS", "invalid"), ("VW_HA_SITE_ID", "")], "VW_HA_SITE_ID is empty"),
        (
            [("VW_PROVIDER_BUS", "invalid"), ("VW_HA_CONFIG_MODE", "distributed")],
            "VW_PROVIDER_BUS has an unsupported value, expected local, postgresql",
        ),
        (
            [("VW_PROVIDER_CONFIG", "postgresql"), ("VW_HA_CONFIG_MODE", "managed")],
            "VW_HA_CONFIG_MODE=managed requires VW_PROVIDER_CONFIG=json",
        ),
        (
            [("VW_PROVIDER_CONFIG", "postgresql"), ("VW_HA_CONFIG_MODE", "distributed")],
            "VW_HA_DEPLOYMENT_ID is required by VW_HA_CONFIG_MODE=distributed",
        ),
        (
            [("VW_HA_CONFIG_MODE", "managed"), ("VW_HA_DEPLOYMENT_ID", "prod")],
            "VW_HA_SITE_ID is required by VW_HA_CONFIG_MODE=managed",
        ),
    ] {
        assert_server_rejected(reason, |fixture| {
            fixture.command.envs(inputs);
        });
    }

    assert_server_rejected("VW_HA_POLICY_REVISION is required by VW_HA_CONFIG_MODE=managed", |fixture| {
        fixture.command.envs(IDENTITIES).env("VW_HA_CONFIG_MODE", "managed");
    });
    assert_server_rejected(POSTGRESQL_CONFIG, |fixture| {
        fixture
            .command
            .envs(IDENTITIES)
            .env("VW_HA_CONFIG_MODE", "distributed")
            .env("VW_PROVIDER_CONFIG", "postgresql");
    });
}

#[test]
fn profiles_do_not_select_providers() {
    for typo in [false, true] {
        assert_server_rejected(HA_DEFAULT_REFUSAL, |fixture| {
            fixture.command.envs(IDENTITIES).env("DATABASE_URL", DATABASE_URL).env("VW_HA_PROFILE", "active-active");
            if typo {
                fixture.command.env("VW_PROVIDER_JOB", "postgresql").env("VW_PROVIDER_JOB_FILE", "missing");
            }
        });
    }
    let reason = if cfg!(postgresql) {
        "Database postgresql does not declare Durable"
    } else {
        DATABASE_FEATURE
    };
    assert_server_rejected(reason, |fixture| {
        fixture.command.envs(IDENTITIES).env("VW_HA_PROFILE", "active-active").env("VW_HA_CONFIG_MODE", "managed");
        fixture.command.env("VW_HA_POLICY_REVISION", REVISION);
    });
}

#[test]
fn identity_forms_grammar_and_usage() {
    for (key, valid, invalid, grammar) in [
        ("VW_HA_DEPLOYMENT_ID", "prod", "prod/secret", "must match [a-z0-9][a-z0-9-]{0,62}"),
        ("VW_HA_SITE_ID", "0-west", "-west", "must match [a-z0-9][a-z0-9-]{0,62}"),
        ("VW_HA_POLICY_REVISION", REVISION, "sha256:secret", "must be sha256: followed by 64 lowercase hex digits"),
    ] {
        assert_server_rejected(&format!("{key} {grammar}"), |fixture| {
            fixture.command.env(key, invalid);
        });
        assert_server_rejected(&format!("{key} is unused by this selection"), |fixture| {
            fixture.command.env(key, valid);
        });
        assert_server_rejected(&format!("{key} is unused by this selection"), |fixture| {
            fixture.write("input", format!(" {valid}\n"));
            fixture.command.env(format!("{key}_FILE"), "input");
        });
    }

    assert_server_rejected("VW_HA_POLICY_REVISION is unused by this selection", |fixture| {
        fixture.command.envs(IDENTITIES).env("VW_PROVIDER_BUS", "postgresql").env("VW_HA_POLICY_REVISION", REVISION);
    });

    assert_server_rejected(MANAGED_REFUSAL, |fixture| {
        fixture.command.env("VW_HA_CONFIG_MODE", "managed").env("PGSERVICE", "marker");
        for (key, value) in
            IDENTITIES.into_iter().chain([("VW_HA_POLICY_REVISION", REVISION), ("DATABASE_URL", DATABASE_URL)])
        {
            fixture.write(key, format!(" {value}\n"));
            fixture.command.env_remove(key).env(format!("{key}_FILE"), key);
        }
    });
}

#[cfg(postgresql)]
#[test]
fn independent_bootstrap_requires_explicit_database_and_positive_limits() {
    assert_server_rejected("database: DATABASE_URL is required", |fixture| {
        configure_managed(fixture);
        fixture.command.env_remove("DATABASE_URL");
    });

    for key in ["DB_CONNECTION_RETRIES", "DATABASE_TIMEOUT"] {
        let reason = format!("database: {key} must be a positive integer");
        for invalid in ["0", "+5", "secret", "4294967296"] {
            assert_server_rejected(&reason, |fixture| {
                configure_managed(fixture);
                fixture.command.env(key, invalid);
            });
        }

        assert_server_rejected(&reason, |fixture| {
            configure_managed(fixture);
            fixture.write("input", "0\n");
            fixture.command.env_remove(key).env(format!("{key}_FILE"), "input");
        });
    }
}

#[cfg(postgresql)]
fn configure_managed(fixture: &mut Fixture) {
    fixture
        .command
        .envs(IDENTITIES)
        .env("VW_HA_CONFIG_MODE", "managed")
        .env("VW_HA_POLICY_REVISION", REVISION)
        .env("DATABASE_URL", DATABASE_URL);
}

#[test]
fn postgresql_jobs_are_rejected_with_polling_on_and_off() {
    for interval in ["30000", "0"] {
        assert_server_rejected(POSTGRESQL_JOBS, |fixture| {
            fixture
                .command
                .envs(IDENTITIES)
                .env("VW_PROVIDER_JOBS", "postgresql")
                .env("JOB_POLL_INTERVAL_MS", interval);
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
    assert_rejected(&[], &stdout, POSTGRESQL_JOBS, |fixture| {
        fixture.command.envs(IDENTITIES);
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

/// A pipe gives its content once. Only the selection may take it, whatever looks at the mode before.
#[cfg(unix)]
#[test]
fn the_mode_can_come_from_a_pipe() {
    use std::io::Write;

    fn start(mode: &str, is_fifo: bool, configure: impl FnOnce(&mut Fixture)) -> Fixture {
        let mut fixture = Fixture::new(&["--version"]);
        configure(&mut fixture);
        if is_fifo {
            let path = fixture.root.join("fifo");
            assert!(Command::new("mkfifo").arg(&path).status().unwrap().success());
            fixture.command.env("VW_HA_CONFIG_MODE_FILE", &path);
            fixture.spawn();
            // Waits until the process opens it, and ends with this thread or with the test
            let mode = mode.to_owned();
            thread::spawn(move || fs::write(path, mode));
        } else {
            fixture.command.env("VW_HA_CONFIG_MODE_FILE", "/dev/stdin").stdin(Stdio::piped());
            fixture.spawn();
            let mut stdin = fixture.child.as_mut().unwrap().stdin.take().unwrap();
            // It may have exited without reading this
            let _written = stdin.write_all(mode.as_bytes());
        }
        fixture
    }

    let mut plain = Fixture::new(&["--version"]);
    assert_eq!(plain.exit_code(), Some(0));
    for is_fifo in [false, true] {
        for dotenv in [None, Some("ICON_CACHE_TTL=1\n")] {
            let mut fixture = start("standalone\n", is_fifo, |fixture| {
                if let Some(dotenv) = dotenv {
                    fixture.write(".env", dotenv);
                }
            });
            assert_eq!(fixture.wait().code(), Some(0), "{}", fixture.stream("stderr"));
            assert_eq!(fixture.stream("stderr"), "");
            let stdout = fixture.stream("stdout");
            assert!(stdout.ends_with(&plain.stream("stdout")), "{stdout}");
        }

        let mut fixture = start("managed\n", is_fifo, |fixture| {
            fixture.command.envs(IDENTITIES).env("VW_HA_POLICY_REVISION", REVISION);
            fixture.command.env("DATABASE_URL", DATABASE_URL).env("PGSERVICE", "marker");
        });
        assert_eq!(fixture.wait().code(), Some(12));
        assert_eq!(fixture.stream("stderr"), format!("Error loading config:\n  {MANAGED_REFUSAL}\n\n"));

        // dotenv fails before the selection reads anything
        let mut fixture = start("standalone\n", is_fifo, |fixture| fixture.write(".env", "marker\n"));
        assert_eq!(fixture.wait().code(), Some(255));
        assert_eq!(
            fixture.stream("stdout"),
            "[ERROR] Failed parsing environment file: `.env`\nNear \"marker\" on position 6\nPlease fix and restart!\n\n"
        );
    }
}

/// What looks at the mode while dotenv fails has to understand it as the selection does. Otherwise a standalone server
/// reports the error as a managed one, or a managed server shows the line.
#[cfg(unix)]
#[test]
fn a_dotenv_error_follows_the_mode_of_the_selection() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    const SHOWN: &str =
        "[ERROR] Failed parsing environment file: `.env`\nNear \"marker\" on position 6\nPlease fix and restart!\n\n";
    const HIDDEN: &str = "[ERROR] Failed parsing environment file: `.env`\nIn the entry that ends on line 1\nThe text isn't \
                          shown on a managed server, as it can have a credential.\nPlease fix and restart!\n\n";
    const UNSUPPORTED: &str = "VW_HA_CONFIG_MODE has an unsupported value, expected standalone, managed, distributed";
    const EMPTY: &str = " is empty";
    const ENCODING_OF_VARIABLE: &str = "VW_HA_CONFIG_MODE is not valid Unicode";
    const ENCODING_OF_FILE: &str = "VW_HA_CONFIG_MODE_FILE doesn't contain valid UTF-8";
    const MANAGED: &str = "VW_HA_DEPLOYMENT_ID is required by VW_HA_CONFIG_MODE=managed";
    const DISTRIBUTED: &str = "VW_HA_CONFIG_MODE=distributed requires VW_PROVIDER_CONFIG=postgresql";

    // The refusal of the selection, if it has one: of the content of a file, and of the same value in the variable, which
    // isn't trimmed
    let cases: [(&[u8], Option<&str>, Option<&str>); 23] = [
        (b"standalone", None, None),
        (b"standalone\n", None, Some(UNSUPPORTED)),
        (b"standalone\r\n", None, Some(UNSUPPORTED)),
        (b" \t\r\nstandalone\x0B\x0C ", None, Some(UNSUPPORTED)),
        ("\u{a0}standalone\u{a0}".as_bytes(), None, Some(UNSUPPORTED)),
        ("\u{2003}standalone\u{85}\u{3000}\n".as_bytes(), None, Some(UNSUPPORTED)),
        ("\u{feff}standalone".as_bytes(), Some(UNSUPPORTED), Some(UNSUPPORTED)),
        ("standalone\u{200b}".as_bytes(), Some(UNSUPPORTED), Some(UNSUPPORTED)),
        (b"Standalone", Some(UNSUPPORTED), Some(UNSUPPORTED)),
        (b"STANDALONE\n", Some(UNSUPPORTED), Some(UNSUPPORTED)),
        (b"stand alone", Some(UNSUPPORTED), Some(UNSUPPORTED)),
        // A variable can't have this
        (b"standalone\0", Some(UNSUPPORTED), None),
        (b"standalone\xff", Some(ENCODING_OF_FILE), Some(ENCODING_OF_VARIABLE)),
        (b"standalone\xa0", Some(ENCODING_OF_FILE), Some(ENCODING_OF_VARIABLE)),
        (b"\xff\xfes\0t\0", Some(ENCODING_OF_FILE), None),
        (b"", Some(EMPTY), Some(EMPTY)),
        ("\u{a0}\r\n".as_bytes(), Some(EMPTY), Some(UNSUPPORTED)),
        (b"managed", Some(MANAGED), Some(MANAGED)),
        (b"managed\r\n", Some(MANAGED), Some(UNSUPPORTED)),
        ("\u{a0}managed\u{a0}".as_bytes(), Some(MANAGED), Some(UNSUPPORTED)),
        ("\u{feff}managed".as_bytes(), Some(UNSUPPORTED), Some(UNSUPPORTED)),
        (b"Managed", Some(UNSUPPORTED), Some(UNSUPPORTED)),
        (b"distributed", Some(DISTRIBUTED), Some(DISTRIBUTED)),
    ];
    for (mode, of_file, of_variable) in cases {
        for (is_file, refusal) in [(true, of_file), (false, of_variable)] {
            if !is_file && mode.contains(&0) {
                continue;
            }
            let fixture = |args: &[&str]| {
                let mut fixture = Fixture::new(args);
                if is_file {
                    fixture.write("mode", mode);
                    fixture.command.env("VW_HA_CONFIG_MODE_FILE", "mode");
                } else {
                    fixture.command.env("VW_HA_CONFIG_MODE", OsStr::from_bytes(mode));
                }
                fixture
            };
            let case = format!("{:?}, from a file: {is_file}", mode.escape_ascii().to_string());

            let mut selection = fixture(&["--version"]);
            let code = selection.exit_code();
            let stderr = selection.stream("stderr");
            if let Some(refusal) = refusal {
                assert_eq!(code, Some(12), "{case}");
                assert!(stderr.ends_with(&format!("{refusal}\n\n")), "{case}: {stderr}");
            } else {
                assert_eq!((code, stderr.as_str()), (Some(0), ""), "{case}");
            }

            for args in [&["--version"][..], &["backup"], &[]] {
                // Without SQLite this doesn't load the configuration
                if args == ["backup"] && !cfg!(sqlite) {
                    continue;
                }
                let mut fixture = fixture(args);
                fixture.write(".env", "marker\n");
                assert_eq!(fixture.exit_code(), Some(255), "{case}, {args:?}");
                let expected = if refusal.is_none() {
                    SHOWN
                } else {
                    HIDDEN
                };
                let start = if args.is_empty() {
                    banner()
                } else {
                    String::new()
                };
                assert_eq!(normalize(&fixture.stream("stdout")), start + expected, "{case}, {args:?}");
                assert_eq!(fixture.stream("stderr"), "", "{case}, {args:?}");
            }
        }
    }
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
        assert_rejected(&[command], "", POSTGRESQL_JOBS, |fixture| {
            fixture.command.envs(IDENTITIES).env("VW_PROVIDER_JOBS", "postgresql");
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
        let has_saved_config = fixture.root.join("cwd/data/config.json").is_file();
        fixture.spawn();
        let status = fixture.wait_for("Rocket has launched from http://127.0.0.1:");
        assert_eq!(status, None, "{}\n{}", fixture.stream("stdout"), fixture.stream("stderr"));

        assert_data_entries(&fixture, has_saved_config);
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
            assert_data_entries(&fixture, has_saved_config);
        }
        // There is no signal for a graceful shutdown elsewhere
        #[cfg(not(unix))]
        let expected = expected.split_inclusive('\n').take_while(|line| !line.contains("SIGTERM")).collect::<String>();

        assert_eq!(normalize(&fixture.stream("stdout")), expected);
        assert_eq!(fixture.stream("stderr"), "");
    }

    #[track_caller]
    fn assert_data_entries(fixture: &Fixture, has_saved_config: bool) {
        let mut actual: Vec<_> = std::fs::read_dir(fixture.root.join("cwd/data"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        // SQLite can retire its WAL and shared-memory files when it closes the last connection.
        actual.retain(|name| !matches!(name.as_str(), "db.sqlite3-wal" | "db.sqlite3-shm"));
        actual.sort_unstable();
        let mut expected = vec!["db.sqlite3", "rsa_key.pem", "tmp"];
        if has_saved_config {
            expected.insert(0, "config.json");
        }
        assert_eq!(actual, expected);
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
