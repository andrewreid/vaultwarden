use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use super::{Config, ConfigFileStatus};

mod admin;
mod classification;
mod manager;
mod release;
mod s3;
mod store;

const CHILD: &str = "VAULTWARDEN_CONFIG_FIXTURE_CHILD";

struct FixtureDir(PathBuf);

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _cleanup = fs::remove_dir_all(&self.0);
    }
}

fn fixture_command() -> (FixtureDir, Command) {
    let root = env::temp_dir().canonicalize().unwrap().join(format!("vaultwarden-config-{}", crate::util::get_uuid()));
    fs::create_dir(&root).unwrap();
    let fixture = FixtureDir(root);
    fs::create_dir(fixture.0.join("data")).unwrap();

    // dotenv and the config path affect process-wide state. Run each fixture in its own environment.
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
        .current_dir(&fixture.0)
        .env_clear()
        .env(CHILD, &fixture.0);
    if !cfg!(sqlite) {
        let database_url = if cfg!(postgresql) {
            "postgresql://localhost/fixture"
        } else {
            "mysql://localhost/fixture"
        };
        command.env("DATABASE_URL", database_url);
    }
    (fixture, command)
}

fn with_fixture(check_child: impl FnOnce(&Path, &mut Command), test: impl AsyncFnOnce()) {
    if let Some(directory) = env::var_os(CHILD) {
        let current = env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(current, Path::new(&directory));
        assert!(current.file_name().unwrap().to_string_lossy().starts_with("vaultwarden-config-"));
        // With a single thread for file operations, a test that occupies it pauses them all.
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        runtime.enable_all().max_blocking_threads(1).build().unwrap().block_on(test());
        return;
    }

    let (fixture, mut command) = fixture_command();
    check_child(&fixture.0, &mut command);
}

fn run_isolated(configure: impl FnOnce(&Path, &mut Command), test: impl AsyncFnOnce()) {
    with_fixture(
        |root, command| {
            configure(root, command);
            assert_child_output(&command.output().unwrap(), 0, "1 passed; 0 failed");
        },
        test,
    );
}

fn assert_child_output(output: &Output, code: i32, message: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(code), "{stdout}\n{stderr}");
    assert!(stdout.contains(message) || stderr.contains(message), "{stdout}\n{stderr}");
}

#[test]
fn startup_prints_the_configured_saved_config_path() {
    const PATH: &str = "data/nested/preferences.json";
    const NOTICE: &str = "[INFO] Using saved config from `data/nested/preferences.json` for configuration.";

    with_fixture(
        |root, command| {
            fs::create_dir(root.join("data/nested")).unwrap();
            fs::write(root.join(PATH), r#"{"signups_allowed":false}"#).unwrap();
            command.env("CONFIG_FILE", PATH);

            let output = command.output().unwrap();
            assert_child_output(&output, 0, "1 passed; 0 failed");
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.lines().any(|line| line == NOTICE), "{stdout}");
        },
        async || {
            assert!(matches!(super::CONFIG.get_config_file_status(), ConfigFileStatus::Loaded));
            assert!(!super::CONFIG.signups_allowed());
        },
    );
}

#[test]
fn default_path_and_values() {
    run_isolated(
        |_, _| {},
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::NotFound));
            assert_eq!(config.data_folder(), "data");
            assert_eq!(config.attachments_folder(), "data/attachments");
            assert_eq!(config.domain(), "http://localhost");
            assert!(!config.domain_set());
            assert!(config.signups_allowed());
            assert_eq!(config.trash_auto_delete_days(), None);
            assert_eq!(config.get_overrides(), Vec::<&str>::new());
            if cfg!(sqlite) {
                assert_eq!(config.database_url(), "sqlite://data/db.sqlite3");
            }
            assert!(!Path::new("data/db.sqlite3").exists());
            assert!(!Path::new("data/config.json").exists());

            fs::write("data/config.json", r#"{"signups_allowed":false}"#).unwrap();
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert!(!config.signups_allowed());
        },
    );
}

#[test]
fn dotenv_data_folder_selects_default_config_file() {
    run_isolated(
        |root, _| {
            fs::write(root.join(".env"), "DATA_FOLDER=dotenv-data\n").unwrap();
            fs::create_dir(root.join("dotenv-data")).unwrap();
            fs::write(root.join("dotenv-data/config.json"), r#"{"signups_allowed":false}"#).unwrap();
        },
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert_eq!(config.data_folder(), "dotenv-data");
            assert!(!config.signups_allowed());
        },
    );
}

#[test]
fn load_does_not_create_missing_config_directory() {
    run_isolated(
        |_, command| {
            command.env("CONFIG_FILE", "missing/nested/preferences.json");
        },
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::NotFound));
            assert!(!Path::new("missing").exists());

            let update = serde_json::from_str(r#"{"signups_allowed":false}"#).unwrap();
            config.update_config(update, true).await.unwrap();
            assert!(Path::new("missing/nested/preferences.json").is_file());
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert!(!Path::new("data/config.json").exists());
        },
    );
}

#[test]
fn bare_relative_config_file_loads_as_missing_and_rejects_save() {
    run_isolated(
        |root, command| {
            fs::write(root.join("preferences.json"), r#"{"signups_allowed":false}"#).unwrap();
            command.env("CONFIG_FILE", "preferences.json");
        },
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::NotFound));
            assert!(config.signups_allowed());

            fs::remove_file("preferences.json").unwrap();
            let update = serde_json::from_str(r#"{"signups_allowed":false}"#).unwrap();
            let error = config.update_config(update, true).await.unwrap_err();
            assert!(format!("{error:?}").contains("root is not specified"), "{error:?}");
            assert!(config.signups_allowed());
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::NotFound));
            assert!(!Path::new("preferences.json").exists());
            assert!(!Path::new("data/config.json").exists());
        },
    );
}

#[test]
fn precedence_normalization_and_path_from_file() {
    run_isolated(
        |root, command| {
            fs::create_dir(root.join("dotenv-data")).unwrap();
            fs::create_dir(root.join("saved settings")).unwrap();
            fs::write(root.join(".env"), "INVITATION_ORG_NAME=unused\n").unwrap();
            fs::write(
                root.join("selected.env"),
                concat!(
                    "DATA_FOLDER=dotenv-data\n",
                    "INVITATION_ORG_NAME=dotenv\n",
                    "INVITATIONS_ALLOWED=no\n",
                    "SIGNUPS_ALLOWED=no\n",
                    "ORG_CREATION_USERS_FILE=organization-users\n",
                    "TRASH_AUTO_DELETE_DAYS_FILE=retention-days\n",
                    "INCOMPLETE_2FA_TIME_LIMIT=not-a-number\n",
                    "DISABLE_ICON_DOWNLOAD=not-a-boolean\n",
                ),
            )
            .unwrap();
            fs::write(root.join("organization-users"), "  OWNER@EXAMPLE.TEST \n").unwrap();
            fs::write(root.join("retention-days"), " 10\n").unwrap();
            fs::write(root.join("config-path"), "  saved settings/preferences.json \n").unwrap();
            fs::write(root.join("dotenv-data/config.json"), r#"{"invitation_org_name":"unused"}"#).unwrap();
            fs::write(
                root.join("saved settings/preferences.json"),
                r#"{
                    "domain":"https://vault.example.test:8443/path///",
                    "signups_allowed":true,
                    "signups_domains_whitelist":"  EXAMPLE.TEST, EXAMPLE.ORG  ",
                    "trash_auto_delete_days":30
                }"#,
            )
            .unwrap();
            command
                .env("ENV_FILE", "selected.env")
                .env("CONFIG_FILE_FILE", "config-path")
                .env("INVITATIONS_ALLOWED", "YES")
                .env("DOMAIN", "https://environment.example.test");
        },
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert_eq!(config.data_folder(), "dotenv-data");
            assert_eq!(config.domain(), "https://vault.example.test:8443/path");
            assert_eq!(config.domain_origin(), "https://vault.example.test:8443");
            assert_eq!(config.domain_path(), "/path");
            assert!(config.domain_set());
            assert!(config.signups_allowed());
            assert!(config.invitations_allowed());
            assert_eq!(config.invitation_org_name(), "dotenv");
            assert_eq!(config.org_creation_users(), "owner@example.test");
            assert_eq!(config.signups_domains_whitelist(), "example.test, example.org");
            assert_eq!(config.trash_auto_delete_days(), Some(30));
            assert_eq!(config.incomplete_2fa_time_limit(), 3);
            assert!(!config.disable_icon_download());
            assert_eq!(config.get_overrides(), ["DOMAIN", "TRASH_AUTO_DELETE_DAYS", "SIGNUPS_ALLOWED"]);
            let invalid_env = crate::util::INVALID_ENV_VARS.lock().unwrap();
            assert!(invalid_env.contains(&"INCOMPLETE_2FA_TIME_LIMIT"));
            assert!(invalid_env.contains(&"DISABLE_ICON_DOWNLOAD"));
        },
    );
}

#[test]
fn config_file_parse_errors_fall_back_to_env_and_defaults() {
    run_isolated(
        |root, _| {
            fs::write(root.join(".env"), "INVITATION_ORG_NAME=dotenv\n").unwrap();
        },
        async || {
            for malformed in [
                r#"{"invitations_allowed":false,"signups_allowed":false"#,
                r#"{"invitations_allowed":false,"signups_allowed":"yes"}"#,
                r#"{"invitations_allowed":false,"signups_allowed":false,"signups_allowed":true}"#,
            ] {
                fs::write("data/config.json", malformed).unwrap();
                let config = Config::load().await.unwrap();
                assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Error), "{malformed}");
                assert!(config.invitations_allowed(), "{malformed}");
                assert!(config.signups_allowed(), "{malformed}");
                assert_eq!(config.invitation_org_name(), "dotenv");
                assert_eq!(config.get_overrides(), Vec::<&str>::new());
            }

            // A null known field still counts as unset. Unknown fields and their values are ignored.
            fs::write(
                "data/config.json",
                r#"{"signups_allowed":null,"unrecognized":{"nested":[true]},"signups_allowed":false}"#,
            )
            .unwrap();
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert!(!config.signups_allowed());

            fs::write("data/config.json", r#"{"domain":"no-scheme.example.test"}"#).unwrap();
            assert!(matches!(Config::load().await, Err(err) if err.to_string().contains("DOMAIN variable")));
        },
    );
}

#[test]
fn deprecated_icon_blacklist_regex_is_used_only_without_a_replacement() {
    run_isolated(
        |_, command| {
            command.env("ICON_BLACKLIST_REGEX", "^legacy");
        },
        async || {
            let config = Config::load().await.unwrap();
            assert_eq!(config.http_request_block_regex().as_deref(), Some("^legacy"));

            fs::write("data/config.json", r#"{"http_request_block_regex":"^current"}"#).unwrap();
            let config = Config::load().await.unwrap();
            assert_eq!(config.http_request_block_regex().as_deref(), Some("^current"));
        },
    );
}

#[test]
fn missing_or_malformed_explicit_dotenv_stops_startup() {
    run_startup_failure(|root, command| {
        command.env("ENV_FILE", "fixture.env");
        assert_child_output(&command.output().unwrap(), 255, "The configured ENV_FILE `fixture.env` was not found!");

        fs::write(root.join("fixture.env"), "DOMAIN=\"unterminated\n").unwrap();
        assert_child_output(&command.output().unwrap(), 255, "Failed parsing environment file: `fixture.env`");
    });
}

#[test]
fn malformed_default_dotenv_and_explicit_dotenv_io_errors_stop_startup() {
    run_startup_failure(|root, command| {
        fs::write(root.join(".env"), "DOMAIN=\"unterminated\n").unwrap();
        assert_child_output(&command.output().unwrap(), 255, "Failed parsing environment file: `.env`");

        fs::create_dir(root.join("env-directory")).unwrap();
        command.env("ENV_FILE", "env-directory");
        assert_child_output(&command.output().unwrap(), 255, "Reading environment file `env-directory` failed:");
    });
}

#[test]
fn direct_and_file_environment_inputs_error_when_both_set() {
    run_startup_failure(|root, command| {
        command.env("INVITATION_ORG_NAME_FILE", "missing-org-name");
        assert_child_output(&command.output().unwrap(), 12, "Failed to load INVITATION_ORG_NAME");

        let conflict = "You should not define both INVITATION_ORG_NAME and INVITATION_ORG_NAME_FILE!";
        command.env("INVITATION_ORG_NAME", "literal");
        assert_child_output(&command.output().unwrap(), 12, conflict);

        command.env_remove("INVITATION_ORG_NAME").env("INVITATION_ORG_NAME_FILE", "organization-name");
        fs::write(root.join("organization-name"), "file value\n").unwrap();
        fs::write(root.join(".env"), "INVITATION_ORG_NAME=dotenv\n").unwrap();
        assert_child_output(&command.output().unwrap(), 12, conflict);
    });
}

fn run_startup_failure(check_child: impl FnOnce(&Path, &mut Command)) {
    with_fixture(check_child, async || {
        let _configuration = super::CONFIG.domain();
    });
}
