//! Checks what stops a managed server before it serves, as far as that needs no database. The commands that only load the
//! config never connect to one, so they show what a server does with its release. What a server does with its database is in
//! tools/fault-environment/cfg-05.test.mjs. See docs/ha/CFG-05-provider-selection.md.
#![cfg(all(unix, postgresql))]

use std::{
    env,
    ffi::OsStr,
    fs,
    io::{Read, Write},
    net::TcpListener,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU32, Ordering},
    },
    thread,
};

use aws_lc_rs::{
    digest::{SHA256, digest},
    encoding::{AsDer, Pkcs8V1Der},
    rsa::{KeyPair, KeySize},
};
use serde_json::{Value, json};

/// It is part of the database URL, and of each other value that must not be shown.
const SECRET: &str = "fixture-secret";

/// The signing key of each fixture.
static KEY: LazyLock<String> = LazyLock::new(|| {
    let key: Pkcs8V1Der<'_> = KeyPair::generate(KeySize::Rsa2048).unwrap().as_der().unwrap();
    let mut pem = "-----BEGIN PRIVATE KEY-----\n".to_owned();
    for line in key.as_ref().chunks(48) {
        pem += &data_encoding::BASE64.encode(line);
        pem += "\n";
    }
    pem + "-----END PRIVATE KEY-----\n"
});

fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{}", data_encoding::HEXLOWER.encode(digest(&SHA256, bytes).as_ref()))
}

fn release() -> Value {
    json!({
        "$release": {
            "format": 1,
            "deployment": "prod",
            "profile": "standalone",
            "providers": {"config": "json", "bus": "local", "jobs": "local", "availability": "standalone"},
            "contracts": {"config": 1, "database": 1, "bus": 1, "jobs": 1, "auth_state": 1, "availability": 1},
            "signing_key": sha256(KEY.as_bytes()),
        },
        "domain": "https://vault.example",
        "admin_token": "$argon2id$v=19$m=19456,t=2,p=1$Zml4dHVyZS1zYWx0$Zml4dHVyZS1oYXNoLWZpeHR1cmUtaGFzaC0xMjM0NTY",
        "icon_cache_folder": "data/icons",
        "attachments_folder": "data/attachments",
        "sends_folder": "data/sends",
        "templates_folder": "data/templates",
        "rsa_key_filename": "data/rsa_key",
        "web_vault_enabled": false,
    })
}

/// The binary as a managed server, with a release that is valid and a database that refuses every login.
struct Fixture {
    root: PathBuf,
    command: Command,
    connections: Arc<AtomicU32>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _cleanup = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new(args: &[&str]) -> Self {
        let root = env::temp_dir().join(format!("vaultwarden-managed-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("data")).unwrap();
        let (address, connections) = database();
        let mut command = Command::new(env!("CARGO_BIN_EXE_vaultwarden"));
        command
            .args(args)
            .current_dir(&root)
            .env_clear()
            .env("ROCKET_ADDRESS", "127.0.0.1")
            .env("ROCKET_PORT", "0")
            .env("VW_HA_CONFIG_MODE", "managed")
            .env("VW_HA_DEPLOYMENT_ID", "prod")
            .env("VW_HA_SITE_ID", "site-1")
            .env("DATABASE_URL", format!("postgresql://{SECRET}-user:{SECRET}@{address}/{SECRET}-db?sslmode=disable"))
            .env("DB_CONNECTION_RETRIES", "2")
            .stdin(Stdio::null());
        let mut fixture = Self {
            root,
            command,
            connections,
        };
        fixture.write("data/rsa_key.pem", KEY.as_bytes());
        fixture.deploy(&release());
        fixture
    }

    fn write(&self, name: &str, content: impl AsRef<[u8]>) {
        fs::write(self.root.join(name), content).unwrap();
    }

    /// Stores a release and pins it.
    fn deploy(&mut self, release: &Value) {
        let bytes = serde_json::to_vec(release).unwrap();
        self.command.env("VW_HA_POLICY_REVISION", sha256(&bytes));
        self.write("data/config.json", bytes);
    }

    /// Returns the exit code, and what was written to stdout and stderr. None of it has a secret.
    #[track_caller]
    fn run(&mut self) -> (Option<i32>, String, String) {
        let output = self.command.output().unwrap();
        let [stdout, stderr] = [output.stdout, output.stderr].map(|text| String::from_utf8(text).unwrap());
        for text in [&stdout, &stderr] {
            for hidden in [SECRET, "postgresql://", "127.0.0.1:", "FATAL", "28P01"] {
                assert!(!text.contains(hidden), "{hidden}: {text}");
            }
        }
        (output.status.code(), stdout, stderr)
    }

    fn connections(&self) -> u32 {
        self.connections.load(Ordering::SeqCst)
    }
}

/// Answers each login as PostgreSQL does if the password is wrong, and counts them.
fn database() -> (String, Arc<AtomicU32>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let connections = Arc::new(AtomicU32::new(0));
    let counter = Arc::clone(&connections);
    thread::spawn(move || {
        for connection in listener.incoming() {
            let mut connection = connection.unwrap();
            counter.fetch_add(1, Ordering::SeqCst);
            let mut length = [0; 4];
            connection.read_exact(&mut length).unwrap();
            connection.read_exact(&mut vec![0; u32::from_be_bytes(length) as usize - 4]).unwrap();
            let text =
                format!("SFATAL\0VFATAL\0C28P01\0Mpassword authentication failed for user \"{SECRET}-user\"\0\0");
            let length = u32::try_from(text.len() + 4).unwrap().to_be_bytes();
            connection.write_all(&[b"E", &length[..], text.as_bytes()].concat()).unwrap();
        }
    });
    (address, connections)
}

/// Checks that nothing was created either, such as a signing key.
#[track_caller]
fn assert_refused(args: &[&str], code: i32, reason: &str, configure: impl FnOnce(&mut Fixture)) {
    let mut fixture = Fixture::new(args);
    configure(&mut fixture);
    let entries = |fixture: &Fixture| {
        let mut entries: Vec<_> = ["", "data"]
            .iter()
            .flat_map(|folder| fs::read_dir(fixture.root.join(folder)).unwrap())
            .map(|entry| entry.unwrap().path())
            .collect();
        entries.sort();
        entries
    };
    let before = entries(&fixture);
    let (found, stdout, stderr) = fixture.run();
    assert_eq!(stderr, format!("Error loading config:\n  {reason}\n\n"), "{stdout}");
    assert_eq!(found, Some(code), "{reason}");
    assert!(!stdout.contains("Vaultwarden v") && !stdout.contains("Rocket"), "{stdout}");
    assert_eq!(entries(&fixture), before, "{reason}");
    if reason != UNAVAILABLE {
        assert_eq!(fixture.connections(), 0, "{reason}");
    }
}

const UNAVAILABLE: &str = "database: unavailable";

/// The server connects once its release is valid.
#[test]
fn a_database_that_refuses_the_login() {
    for log_level in ["info", "trace,vaultwarden::db::query_logger=debug"] {
        assert_refused(&[], 1, UNAVAILABLE, |fixture| {
            let mut release = release();
            release["log_level"] = json!(log_level);
            fixture.deploy(&release);
        });
    }
    let mut fixture = Fixture::new(&[]);
    fixture.run();
    assert_eq!(fixture.connections(), 2);
}

/// Neither command connects, and only `--version` also works with a release whose settings aren't valid.
#[test]
fn offline_commands_do_not_connect() {
    let mut fixture = Fixture::new(&["--version"]);
    let mut invalid = release();
    invalid["log_level"] = json!(SECRET);
    fixture.deploy(&invalid);
    let (code, stdout, stderr) = fixture.run();
    assert_eq!((code, stderr.as_str()), (Some(0), ""), "{stdout}");
    assert!(stdout.starts_with("Vaultwarden ") && stdout.contains("\nWeb-Vault "), "{stdout}");
    assert_eq!(fixture.connections(), 0);

    let mut fixture = Fixture::new(&["backup"]);
    let (code, stdout, stderr) = fixture.run();
    assert_eq!((code, stderr.as_str()), (Some(1), ""), "{stdout}");
    assert!(stdout.starts_with("Backup failed. The database type is not SQLite."), "{stdout}");
    assert_eq!(fixture.connections(), 0);
}

/// A server that would serve finds all of these before it connects, as it would migrate the database next.
#[test]
fn a_release_that_is_not_the_pinned_one() {
    for args in [&[][..], &["--version"]] {
        refuses_releases_other_than_the_pinned_one(args);
    }
}

fn refuses_releases_other_than_the_pinned_one(args: &[&str]) {
    assert_refused(args, 12, "policy: no release at the configured location", |fixture| {
        fs::remove_file(fixture.root.join("data/config.json")).unwrap();
    });
    assert_refused(args, 12, "policy: no release at the configured location", |fixture| {
        fixture.command.env("CONFIG_FILE", "data/fixture-secret.json");
    });
    assert_refused(args, 1, "policy: store unavailable", |fixture| {
        fixture.command.env("CONFIG_FILE", "data");
    });
    let pin = format!("sha256:{}", "0".repeat(64));
    assert_refused(args, 12, &format!("policy: the release is not revision {pin}"), |fixture| {
        fixture.command.env("VW_HA_POLICY_REVISION", &pin);
    });

    for (reason, parent, field, value) in [
        ("release belongs to another deployment", "/$release", "deployment", Some(json!(SECRET))),
        (
            "release pins bus=postgresql, this server selected local",
            "/$release/providers",
            "bus",
            Some(json!("postgresql")),
        ),
        ("release pins a different database contract version", "/$release/contracts", "database", Some(json!(2))),
        ("invalid JSON or $release object", "/$release", "signing_key", None),
        ("attachments_folder must be stated in a release", "", "attachments_folder", None),
        ("database_url is a bootstrap input and can't be part of a release", "", "database_url", Some(json!(SECRET))),
        ("unknown field", "", SECRET, Some(json!(SECRET))),
        ("signups_allowed has an invalid value", "", "signups_allowed", Some(json!(SECRET))),
    ] {
        assert_refused(args, 12, &format!("policy: {reason}"), |fixture| {
            let mut release = release();
            let parent = release.pointer_mut(parent).unwrap().as_object_mut().unwrap();
            match value {
                Some(value) => parent.insert(field.to_owned(), value),
                None => parent.remove(field),
            };
            fixture.deploy(&release);
        });
    }
}

/// A server that can't sign as its peers do finds that before it connects, as it would migrate the database next.
#[test]
fn a_signing_key_that_the_release_does_not_name() {
    let key = |fixture: &Fixture| fixture.root.join("data/rsa_key.pem");
    let missing = "signing key: no file at rsa_key_filename, and a managed server doesn't create one";
    assert_refused(&[], 12, missing, |fixture| fs::remove_file(key(fixture)).unwrap());
    assert_refused(&[], 12, missing, |fixture| {
        let mut release = release();
        release["rsa_key_filename"] = json!("data/fixture-secret/rsa_key");
        fixture.deploy(&release);
    });
    assert_refused(
        &[],
        12,
        "signing key: the file at rsa_key_filename isn't the one that the release names",
        |fixture| {
            fixture.write("data/rsa_key.pem", format!("{}\n", *KEY));
        },
    );
    assert_refused(&[], 1, "signing key: the file at rsa_key_filename can't be read", |fixture| {
        fs::remove_file(key(fixture)).unwrap();
        fs::create_dir(key(fixture)).unwrap();
    });
    assert_refused(&[], 1, "signing key: the file at rsa_key_filename isn't an RSA key", |fixture| {
        let mut release = release();
        release["$release"]["signing_key"] = json!(sha256(b"fixture-secret"));
        fixture.deploy(&release);
        fixture.write("data/rsa_key.pem", "fixture-secret");
    });
    // These don't sign anything
    for (args, code) in [("--version", 0), ("backup", 1)] {
        let mut fixture = Fixture::new(&[args]);
        fs::remove_file(key(&fixture)).unwrap();
        let (found, stdout, stderr) = fixture.run();
        assert_eq!((found, stderr.as_str()), (Some(code), ""), "{stdout}");
        assert!(!key(&fixture).exists());
        assert_eq!(fixture.connections(), 0);
    }
}

/// All of these are before the server connects.
#[test]
fn an_environment_that_is_not_for_a_managed_server() {
    let garbled = OsStr::from_bytes(b"fixture-secret\xff");
    for (reason, environment) in [
        (
            "policy: SIGNUPS_ALLOWED is shared policy and can't be set in the environment",
            vec![("SIGNUPS_ALLOWED", OsStr::new("fixture-secret"))],
        ),
        (
            "policy: ADMIN_TOKEN_FILE is shared policy and can't be set in the environment",
            vec![("ADMIN_TOKEN_FILE", OsStr::new("fixture-secret"))],
        ),
        ("DATABASE_MAX_CONNS and DATABASE_MAX_CONNS_FILE are both set", {
            vec![("DATABASE_MAX_CONNS", OsStr::new("3")), ("DATABASE_MAX_CONNS_FILE", OsStr::new("fixture-secret"))]
        }),
        (
            "DATABASE_MAX_CONNS_FILE can't be read: entity not found",
            vec![("DATABASE_MAX_CONNS_FILE", OsStr::new("fixture-secret"))],
        ),
        (
            "DATABASE_MAX_CONNS_FILE must name a regular file, as it is read more than once",
            vec![("DATABASE_MAX_CONNS_FILE", OsStr::new("/dev/stdin"))],
        ),
        ("CONFIG_FILE is empty", vec![("CONFIG_FILE", OsStr::new(""))]),
        ("DATA_FOLDER is empty", vec![("DATA_FOLDER", OsStr::new(""))]),
        (
            "database: PGPASSWORD must not be set, as only DATABASE_URL may describe the connection",
            vec![("PGPASSWORD", OsStr::new("fixture-secret"))],
        ),
        (
            "database: DATABASE_URL parameter sslmode must be verify-full",
            vec![("DATABASE_URL", OsStr::new("postgresql://fixture-secret:fixture-secret@fixture-secret/db"))],
        ),
        ("SIGNUPS_ALLOWED is not valid Unicode", vec![("SIGNUPS_ALLOWED", garbled)]),
        ("SMTP_PASSWORD_FILE is not valid Unicode", vec![("SMTP_PASSWORD_FILE", garbled)]),
        ("DATABASE_MAX_CONNS is not valid Unicode", vec![("DATABASE_MAX_CONNS", garbled)]),
        ("DATA_FOLDER is not valid Unicode", vec![("DATA_FOLDER", garbled)]),
        ("CONFIG_FILE is not valid Unicode", vec![("CONFIG_FILE", garbled)]),
        ("ENV_FILE is not valid Unicode", vec![("ENV_FILE", garbled)]),
    ] {
        assert_refused(&[], 12, reason, |fixture| {
            fixture.command.envs(environment);
        });
    }
}

/// dotenv sets a variable that isn't valid Unicode as if it was missing, and the server would use the wrong value.
#[test]
fn dotenv_does_not_replace_what_is_not_unicode() {
    for (name, dotenv) in [
        ("DATABASE_URL", "postgresql://other:other@127.0.0.1:1/other?sslmode=disable"),
        ("DB_CONNECTION_RETRIES", "1"),
        ("DATABASE_TIMEOUT", "1"),
        ("DATABASE_TIMEOUT_FILE", "timeout"),
        ("SIGNUPS_ALLOWED", "false"),
        ("JOB_POLL_INTERVAL_MS", "1"),
    ] {
        assert_refused(&[], 12, &format!("{name} is not valid Unicode"), |fixture| {
            fixture.write("timeout", "1");
            fixture.write(".env", format!("{name}={dotenv}\n"));
            fixture.command.env(name, OsStr::from_bytes(b"fixture-secret\xff"));
        });
    }
    // From dotenv alone they are inputs as any other
    assert_refused(
        &[],
        12,
        "policy: INVITATION_ORG_NAME is shared policy and can't be set in the environment",
        |fixture| {
            fixture.write(".env", "INVITATION_ORG_NAME=fixture-secret\n");
        },
    );
}

/// The error of dotenv has the entry that it can't parse, which a standalone server shows.
#[test]
fn a_malformed_dotenv_file_is_not_shown() {
    let mode = "VW_HA_CONFIG_MODE=managed";
    let long = "x".repeat(20_000);
    // The mode is known if the process has it, or if it is in the file before the error
    for (from_process, content, line) in [
        (true, format!("fixture-secret\n{mode}\n"), 1),
        (true, format!("\u{feff}A={long}\n\n# fixture-secret\r\nADMIN_TOKEN='a' fixture-secret\r\nB=1\n"), 4),
        (true, "A='1\n2'\nSMTP_PASSWORD=fixture-secret word".to_owned(), 3),
        (true, "ADMIN_TOKEN=\"fixture-secret\nB=1\nC=2\n".to_owned(), 3),
        (true, "A=1\nADMIN_TOKEN=fixture-secret\0\n".to_owned(), 2),
        (false, format!("{mode}\nDATABASE_URL=\"fixture-secret\\q\"\n"), 2),
    ] {
        let mut fixture = Fixture::new(&[]);
        if !from_process {
            fixture.command.env_remove("VW_HA_CONFIG_MODE");
        } else if line == 1 {
            // The other form of the same input
            fixture.write("mode", "managed\n");
            fixture.command.env_remove("VW_HA_CONFIG_MODE").env("VW_HA_CONFIG_MODE_FILE", "mode");
        }
        fixture.write(".env", content);
        let (code, stdout, stderr) = fixture.run();
        assert_eq!((code, stderr.as_str()), (Some(255), ""), "{stdout}");
        let expected = format!(
            "[ERROR] Failed parsing environment file: `.env`\nIn the entry that ends on line {line}\nThe text isn't shown \
             on a managed server, as it can have a credential.\nPlease fix and restart!\n\n"
        );
        assert!(stdout.ends_with(&expected), "{stdout}");
        assert_eq!(fixture.connections(), 0);
    }

    // Nothing says that these servers are managed, or only what follows the error does
    let (key, file) = (("VW_HA_CONFIG_MODE", "standalone"), ("VW_HA_CONFIG_MODE_FILE", "mode"));
    for (inputs, content) in [
        (&[][..], format!("marker\n{mode}\n")),
        (&[key], "marker\n".to_owned()),
        (&[file], "marker\n".to_owned()),
        (&[key, file], "marker\n".to_owned()),
    ] {
        let mut fixture = Fixture::new(&[]);
        fixture.command.env_remove("VW_HA_CONFIG_MODE").envs(inputs.iter().copied());
        fixture.write("mode", " standalone\n");
        fixture.write(".env", content);
        let (code, stdout, _) = fixture.run();
        assert_eq!(code, Some(255));
        let expected = "[ERROR] Failed parsing environment file: `.env`\nNear \"marker\" on position 6\nPlease fix and restart!\n\n";
        assert!(stdout.ends_with(expected), "{stdout}");
    }
}

#[test]
fn a_local_setting_that_is_not_valid() {
    let reason = "policy: JOB_POLL_INTERVAL_MS contains an invalid value in the environment";
    assert_refused(&["--version"], 12, reason, |fixture| {
        fixture.command.env("JOB_POLL_INTERVAL_MS", "fixture-secret");
    });
}

/// These are before the server connects too.
#[test]
fn a_release_whose_settings_are_not_valid() {
    for (reason, name, value) in [
        ("invalid effective configuration: domain", "domain", json!("fixture-secret")),
        ("invalid effective configuration: log_level", "log_level", json!("fixture-secret")),
        ("HTTPS_PROXY would bypass http_request_block_non_global_ips", "signups_allowed", json!(false)),
        (
            "database_conn_init isn't supported on a managed server",
            "database_conn_init",
            json!("SET search_path = \"fixture-secret\""),
        ),
    ] {
        assert_refused(&[], 12, &format!("policy: {reason}"), |fixture| {
            let mut release = release();
            release[name] = value;
            fixture.deploy(&release);
            if reason.starts_with("HTTPS_PROXY") {
                fixture.command.env("https_proxy", "http://fixture-secret@proxy.example");
            }
        });
    }

    // Builds for tests have this setting, and the others say that they don't
    let mut fixture = Fixture::new(&[]);
    let mut release = release();
    release["client_kdf_iter"] = json!(700_000);
    fixture.deploy(&release);
    let (_, stdout, _) = fixture.run();
    let warning = "[WARNING] CLIENT_KDF_ITER is only read by builds with the `unsafe_test_mode` feature, ignoring it.";
    assert_eq!(stdout.contains(warning), !cfg!(feature = "unsafe_test_mode"), "{stdout}");
}
