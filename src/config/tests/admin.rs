use std::{error::Error as _, fs, path::Path};

use serde_json::Value;

use super::run_isolated;
use crate::config::{Config, ConfigBuilder, ConfigFileStatus};

fn admin_setting<'a>(settings: &'a Value, name: &str) -> &'a Value {
    settings
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|group| group["elements"].as_array().unwrap())
        .find(|setting| setting["name"] == name)
        .unwrap()
}

#[test]
fn admin_save_and_reset_keep_the_existing_json_format() {
    run_isolated(
        |root, command| {
            fs::write(root.join("data/preferences.json"), r#"{"signups_allowed":false}"#).unwrap();
            command
                .env("CONFIG_FILE", root.join("data/preferences.json"))
                .env("SIGNUPS_ALLOWED", "true")
                .env("DOMAIN", "https://environment.example.test");
        },
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert!(!config.signups_allowed());
            assert_eq!(config.get_overrides(), ["SIGNUPS_ALLOWED"]);

            let update = serde_json::from_str(
                r#"{"data_folder":"ignored","domain":"https://admin.example.test///","sends_allowed":false,"signups_allowed":false,"unrecognized":42}"#,
            )
            .unwrap();
            config.update_config(update, true).await.unwrap();
            assert_eq!(config.domain(), "https://admin.example.test");
            assert_eq!(config.data_folder(), "data");
            assert!(!config.sends_allowed());
            assert_eq!(config.get_overrides(), ["DOMAIN", "SIGNUPS_ALLOWED"]);
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));

            let settings = config.prepare_json();
            let domain = admin_setting(&settings, "domain");
            assert_eq!(domain["editable"], true);
            assert_eq!(domain["value"], "https://admin.example.test");
            assert_eq!(domain["default"], "https://environment.example.test");
            assert_eq!(domain["overridden"], true);
            let data_folder = admin_setting(&settings, "data_folder");
            assert_eq!(data_folder["editable"], false);
            assert_eq!(data_folder["value"], "data");
            assert_eq!(data_folder["overridden"], false);
            let sends_allowed = admin_setting(&settings, "sends_allowed");
            assert_eq!(sends_allowed["value"], false);
            assert_eq!(sends_allowed["default"], true);
            assert_eq!(sends_allowed["overridden"], false);

            let persisted = fs::read_to_string("data/preferences.json").unwrap();
            assert_eq!(
                persisted,
                "{\n  \"domain\": \"https://admin.example.test///\",\n  \"sends_allowed\": false,\n  \"signups_allowed\": false\n}"
            );
            assert!(!Path::new("data/config.json").exists());

            let invalid_update = serde_json::from_str(r#"{"domain":"invalid.example.test"}"#).unwrap();
            let error = config.update_config(invalid_update, true).await.unwrap_err();
            assert!(error.to_string().contains("DOMAIN variable needs to contain the protocol"));
            assert_eq!(config.domain(), "https://admin.example.test");
            assert_eq!(config.get_overrides(), ["DOMAIN", "SIGNUPS_ALLOWED"]);
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert_eq!(fs::read_to_string("data/preferences.json").unwrap(), persisted);

            let reloaded = Config::load().await.unwrap();
            assert!(matches!(reloaded.get_config_file_status(), ConfigFileStatus::Loaded));
            assert_eq!(reloaded.domain(), config.domain());
            assert_eq!(reloaded.sends_allowed(), config.sends_allowed());
            assert_eq!(reloaded.get_overrides(), config.get_overrides());

            config.delete_user_config().await.unwrap();
            assert_eq!(config.domain(), "https://environment.example.test");
            assert!(config.sends_allowed());
            assert!(config.signups_allowed());
            assert_eq!(config.get_overrides(), Vec::<&str>::new());
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::NotFound));
            let settings = config.prepare_json();
            let domain = admin_setting(&settings, "domain");
            assert_eq!(domain["value"], domain["default"]);
            assert_eq!(domain["overridden"], false);
            assert_eq!(admin_setting(&settings, "sends_allowed")["value"], true);
            assert!(!Path::new("data/preferences.json").exists());
            config.delete_user_config().await.unwrap();
            let reloaded = Config::load().await.unwrap();
            assert!(matches!(reloaded.get_config_file_status(), ConfigFileStatus::NotFound));
            assert_eq!(reloaded.domain(), config.domain());
        },
    );
}

#[test]
fn failed_save_changes_live_config_without_persisting() {
    run_isolated(
        |_, command| {
            command.env("SIGNUPS_ALLOWED", "true");
        },
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::NotFound));

            // A directory at the destination forces a write error even under elevated privileges.
            fs::create_dir("data/config.json").unwrap();
            fs::write("data/config.json/keep", "fixture").unwrap();
            let update = ConfigBuilder {
                signups_allowed: Some(false),
                ..ConfigBuilder::default()
            };
            let error = config.update_config(update, true).await.unwrap_err();
            assert!(matches!(error.source(), Some(source) if source.is::<opendal::Error>()));
            assert!(!config.signups_allowed());
            assert_eq!(config.get_overrides(), ["SIGNUPS_ALLOWED"]);
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert_eq!(fs::read_to_string("data/config.json/keep").unwrap(), "fixture");

            // Reset updates memory only after a successful delete. The destination is nonempty.
            let error = config.delete_user_config().await.unwrap_err();
            assert!(matches!(error.source(), Some(source) if source.is::<opendal::Error>()));
            assert!(!config.signups_allowed());
            assert_eq!(config.get_overrides(), ["SIGNUPS_ALLOWED"]);
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert_eq!(fs::read_to_string("data/config.json/keep").unwrap(), "fixture");

            let reloaded = Config::load().await.unwrap();
            assert!(reloaded.signups_allowed());
            assert!(matches!(reloaded.get_config_file_status(), ConfigFileStatus::Error));
        },
    );
}
