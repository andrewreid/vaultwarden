//! Checks the guard on the provider and HA inputs from the outside, see "FND-05a scope" in
//! docs/ha/FND-05-provider-rules.md.
//!
//! The golden files hold what the binary wrote to stdout before it had the guard. What differs between builds and runs
//! isn't part of them: timestamps, the port and the lines about the version and about `unsafe_test_mode`.

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(60);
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
        let root = env::temp_dir().join(format!("vaultwarden-startup-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("cwd/data")).unwrap();

        let mut command = Command::new(env!("CARGO_BIN_EXE_vaultwarden"));
        command
            .args(args)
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
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let status = self.child.as_mut().unwrap().try_wait().unwrap();
            if self.stream("stdout").contains(marker) {
                return None;
            }
            if status.is_some() {
                return status;
            }
            assert!(Instant::now() < deadline, "{}\n{}", self.stream("stdout"), self.stream("stderr"));
            sleep(Duration::from_millis(10));
        }
    }

    /// Runs a process that has to exit by itself, without serving.
    fn exit_code(&mut self) -> Option<i32> {
        self.spawn();
        let status = self.wait_for("Rocket has launched");
        status.unwrap_or_else(|| panic!("it serves:\n{}", self.stream("stdout"))).code()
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

/// All that a server writes before it loads the config.
fn banner() -> String {
    golden("server.stdout").split_inclusive("-/\n\n").next().unwrap().to_owned()
}

/// Leaves out what differs between builds and runs.
fn stable(stdout: &str) -> String {
    let mut stable = String::new();
    for line in stdout.lines() {
        if line.trim_start_matches(['|', ' ']).starts_with("Version ")
            || line.contains("This build has `unsafe_test_mode`")
        {
            continue;
        }
        // Only log lines start with a date
        let line = match line.split_once("][") {
            Some((date, log)) if date.starts_with("[2") => format!("[{log}"),
            _ => line.to_owned(),
        };
        let line = match line.split_once("http://127.0.0.1:") {
            Some((before, _port)) => format!("{before}http://127.0.0.1:<port>"),
            None => line,
        };
        stable.push_str(&line);
        stable.push('\n');
    }
    stable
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
    assert_eq!(stable(&fixture.stream("stdout")), stdout, "{reason}");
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
        assert_server_rejected("VW_PROVIDER_JOBS has an unsupported value, only `local` is supported", |fixture| {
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
        assert_server_rejected(&format!("{key_file} is not valid Unicode"), |fixture| {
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
    assert_rejected(&[], &stdout, "VW_PROVIDER_JOBS has an unsupported value, only `local` is supported", |fixture| {
        fixture.write(".env", "VW_PROVIDER_JOBS=postgresql\n");
    });
    assert_rejected(&[], &stdout, "VW_PROVIDER_BUS and VW_PROVIDER_BUS_FILE are both set", |fixture| {
        fixture.write(".env", "VW_PROVIDER_BUS_FILE=input\n");
        fixture.command.env("VW_PROVIDER_BUS", "local");
    });
}

#[test]
fn commands_that_load_the_config_reject_inputs() {
    let commands: &[_] = if cfg!(sqlite) {
        &["--version", "backup"]
    } else {
        &["--version"]
    };
    for command in commands {
        assert_rejected(
            &[command],
            "",
            "VW_PROVIDER_JOBS has an unsupported value, only `local` is supported",
            |fixture| {
                fixture.command.env("VW_PROVIDER_JOBS", "postgresql");
            },
        );
    }
}

#[test]
fn commands_that_do_not_load_the_config_ignore_rejected_inputs() {
    let commands: &[_] = if cfg!(sqlite) {
        &[("--help", 0, "USAGE:")]
    } else {
        &[("--help", 0, "USAGE:"), ("backup", 1, "Backup failed. ")]
    };
    for (command, code, marker) in commands {
        let [without, with] = [None, Some("postgresql")].map(|jobs| {
            let mut fixture = Fixture::new(&[command]);
            fixture.command.envs(jobs.map(|jobs| ("VW_PROVIDER_JOBS", jobs)));
            (fixture.exit_code(), fixture.stream("stdout"), fixture.stream("stderr"))
        });
        assert_eq!(with, without);
        assert_eq!(with.0, Some(*code), "{command}");
        assert!(with.1.contains(marker), "{}", with.1);
        assert_eq!(with.2, "", "{command}");
    }
}

#[test]
fn hash_ignores_rejected_inputs() {
    let mut fixture = Fixture::new(&["hash"]);
    fixture.command.env("VW_PROVIDER_JOBS", "postgresql");
    // It asks for the password on the terminal, if there is one. In the background it can't take that of the caller.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut fixture.command, 0);

    fixture.spawn();
    let status = fixture.wait_for("Generate an Argon2id PHC string using the 'bitwarden' preset:\n");
    assert_eq!(status, None, "{}", fixture.stream("stderr"));
}

#[cfg(sqlite)]
mod server {
    use super::{Fixture, golden, stable};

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
        let mut fixture = Fixture::new(&[]);
        configure(&mut fixture);
        fixture.spawn();
        let status = fixture.wait_for("Rocket has launched from http://127.0.0.1:");
        assert_eq!(status, None, "{}\n{}", fixture.stream("stdout"), fixture.stream("stderr"));

        let expected = golden(expected);
        #[cfg(unix)]
        {
            let pid = fixture.child.as_ref().unwrap().id().to_string();
            assert!(std::process::Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
            fixture.wait_for("Vaultwarden process exited!");
            let status = fixture.child.as_mut().unwrap().wait().unwrap();
            assert_eq!(status.code(), Some(0), "{}", fixture.stream("stdout"));
        }
        // There is no signal for a graceful shutdown elsewhere
        #[cfg(not(unix))]
        let expected = expected.split_inclusive('\n').take_while(|line| !line.contains("SIGTERM")).collect::<String>();

        assert_eq!(stable(&fixture.stream("stdout")), expected);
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
        assert!(golden("server-jobs-disabled.stdout").contains("[vaultwarden][INFO] Job scheduler disabled.\n"));
    }
}
