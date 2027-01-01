use std::{fs, path::Path};

use serde_json::Value;

use super::{assert_child_output, run_isolated, with_fixture};
use crate::config::{CONFIG, Config, ConfigFileStatus};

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
fn standalone_admin_and_support_keep_the_existing_secret_display() {
    run_isolated(
        |root, command| {
            fs::write(root.join("token"), "env-test-token\n").unwrap();
            fs::write(root.join("data/config.json"), r#"{"admin_token":"saved-test-token"}"#).unwrap();
            command
                .env("ADMIN_TOKEN_FILE", "token")
                .env("PUSH_INSTALLATION_KEY", "test-push-key")
                .env("DATABASE_URL", "sqlite://data/db")
                .env("SIGNUPS_DOMAINS_WHITELIST", "alpha.test,beta.test")
                .env("ICON_CACHE_FOLDER", "s3://test-bucket/icons?secret_access_key=synthetic");
        },
        async || {
            let config = Config::load().await.unwrap();
            let support = config.get_support_json();
            assert_eq!(support["admin_token"], "***");
            assert_eq!(support["push_installation_key"], "***");
            assert_eq!(support["smtp_password"], Value::Null);
            assert_eq!(support["smtp_username"], Value::Null);
            assert_eq!(support["database_url"], "******://*******");
            assert_eq!(support["signups_domains_whitelist"], "**********,*********");
            assert_eq!(support["icon_cache_folder"], "s3://test-bucket/icons?secret_access_key=synthetic");

            let settings = config.prepare_json();
            let token = admin_setting(&settings, "admin_token");
            assert_eq!(token["type"], "password");
            assert_eq!(token["value"], "saved-test-token");
            assert_eq!(token["default"], "env-test-token");
            let database = admin_setting(&settings, "database_url");
            assert_eq!(database["type"], "text"); // The template sets the read-only input to password.
            assert_eq!(database["value"], "sqlite://data/db");
            assert_eq!(admin_setting(&settings, "push_installation_key")["type"], "password");
        },
    );
}

#[test]
fn admin_save_and_reset_keep_the_existing_json_format() {
    run_isolated(
        |root, command| {
            fs::write(
                root.join("data/preferences.json"),
                r#"{"signups_allowed":false,"invitations_allowed":false,"trash_auto_delete_days":30}"#,
            )
            .unwrap();
            fs::write(root.join("domain"), "https://environment.example.test\n").unwrap();
            command
                .env("CONFIG_FILE", root.join("data/preferences.json"))
                .env("SIGNUPS_ALLOWED", "true")
                .env("TRASH_AUTO_DELETE_DAYS", "10")
                .env("DOMAIN_FILE", "domain");
        },
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert!(!config.signups_allowed());
            assert!(!config.invitations_allowed());
            assert_eq!(config.trash_auto_delete_days(), Some(30));
            assert_eq!(config.get_overrides(), ["TRASH_AUTO_DELETE_DAYS", "SIGNUPS_ALLOWED"]);

            let update = serde_json::from_str(
                r#"{"data_folder":"ignored","domain":"https://admin.example.test///","sends_allowed":false,"signups_allowed":false,"trash_auto_delete_days":null,"unrecognized":42}"#,
            )
            .unwrap();
            config.update_config(update, true).await.unwrap();
            assert_eq!(config.domain(), "https://admin.example.test");
            assert_eq!(config.data_folder(), "data");
            assert!(!config.sends_allowed());
            assert!(config.invitations_allowed());
            assert_eq!(config.trash_auto_delete_days(), Some(10));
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

            // Reset uses the original environment snapshot, including values read from files.
            fs::write("domain", "https://changed.example.test\n").unwrap();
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
            assert_eq!(reloaded.domain(), "https://changed.example.test");
        },
    );
}

#[test]
fn admin_save_drops_non_editable_values_from_hand_written_config() {
    run_isolated(
        |root, _| {
            fs::write(root.join("data/config.json"), r#"{"templates_folder":"custom-templates"}"#).unwrap();
        },
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert_eq!(config.templates_folder(), "custom-templates");

            let update =
                serde_json::from_str(r#"{"templates_folder":"custom-templates","signups_allowed":false}"#).unwrap();
            config.update_config(update, true).await.unwrap();
            assert_eq!(config.templates_folder(), "data/templates");
            assert!(!config.signups_allowed());
            let persisted: Value = serde_json::from_slice(&fs::read("data/config.json").unwrap()).unwrap();
            assert_eq!(persisted, serde_json::json!({"signups_allowed": false}));
        },
    );
}

#[test]
fn admin_save_replaces_malformed_file_and_recovers_status() {
    run_isolated(
        |root, _| {
            fs::write(root.join("data/config.json"), r#"{"signups_allowed":false"#).unwrap();
        },
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Error));
            assert!(config.signups_allowed());

            let update = serde_json::from_str(r#"{"signups_allowed":false}"#).unwrap();
            config.update_config(update, true).await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert!(!config.signups_allowed());
            let persisted: Value = serde_json::from_slice(&fs::read("data/config.json").unwrap()).unwrap();
            assert_eq!(persisted, serde_json::json!({"signups_allowed": false}));

            let reloaded = Config::load().await.unwrap();
            assert!(matches!(reloaded.get_config_file_status(), ConfigFileStatus::Loaded));
            assert!(!reloaded.signups_allowed());
        },
    );
}

#[test]
fn unknown_client_feature_flag_warns_on_load_and_rejects_save() {
    with_fixture(
        |_, command| {
            command.env("EXPERIMENTAL_CLIENT_FEATURE_FLAGS", "fixture-unknown-feature");
            assert_child_output(
                &command.output().unwrap(),
                0,
                "[WARNING] Unrecognized experimental client feature flags:",
            );
        },
        async || {
            let config = Config::load().await.unwrap();
            assert_eq!(config.experimental_client_feature_flags(), "fixture-unknown-feature");
            assert!(config.signups_allowed());

            let update = serde_json::from_str(r#"{"signups_allowed":false}"#).unwrap();
            let error = config.update_config(update, true).await.unwrap_err();
            assert!(error.to_string().contains("Unrecognized experimental client feature flags"));
            assert!(error.to_string().contains("fixture-unknown-feature"));
            assert!(config.signups_allowed());
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::NotFound));
            assert!(!Path::new("data/config.json").exists());
        },
    );
}

#[test]
fn successful_save_refreshes_cached_web_css() {
    run_isolated(
        |root, _| {
            let templates = root.join("data/templates/scss");
            fs::create_dir_all(&templates).unwrap();
            fs::write(
                templates.join("vaultwarden.scss.hbs"),
                "{{#if sends_allowed}}.sends-enabled{{else}}.sends-disabled{{/if}} { display: none; }",
            )
            .unwrap();
        },
        async || {
            use rocket::{http::Status, local::asynchronous::Client};

            let client = Client::tracked(rocket::build().mount("/", crate::api::web_routes())).await.unwrap();
            let path = "/css/vaultwarden.css";
            let before = client.get(path).dispatch().await;
            assert_eq!(before.status(), Status::Ok);
            assert!(before.into_string().await.unwrap().contains(".sends-enabled"));

            let update = serde_json::from_str(r#"{"sends_allowed":false}"#).unwrap();
            CONFIG.update_config(update, true).await.unwrap();

            let after = client.get(path).dispatch().await;
            assert_eq!(after.status(), Status::Ok);
            assert!(after.into_string().await.unwrap().contains(".sends-disabled"));
        },
    );
}

#[test]
fn successful_reset_refreshes_cached_web_css() {
    run_isolated(
        |root, command| {
            command.env("SENDS_ALLOWED", "true");
            fs::write(root.join("data/config.json"), r#"{"sends_allowed":false}"#).unwrap();
            let templates = root.join("data/templates/scss");
            fs::create_dir_all(&templates).unwrap();
            fs::write(
                templates.join("vaultwarden.scss.hbs"),
                "{{#if sends_allowed}}.sends-enabled{{else}}.sends-disabled{{/if}} { display: none; }",
            )
            .unwrap();
        },
        async || {
            use rocket::{http::Status, local::asynchronous::Client};

            let client = Client::tracked(rocket::build().mount("/", crate::api::web_routes())).await.unwrap();
            let path = "/css/vaultwarden.css";
            let before = client.get(path).dispatch().await;
            assert_eq!(before.status(), Status::Ok);
            assert!(before.into_string().await.unwrap().contains(".sends-disabled"));

            CONFIG.delete_user_config().await.unwrap();
            assert!(CONFIG.sends_allowed());

            let after = client.get(path).dispatch().await;
            assert_eq!(after.status(), Status::Ok);
            assert!(after.into_string().await.unwrap().contains(".sends-enabled"));
        },
    );
}

#[test]
fn save_keeps_settings_and_cached_web_css_until_the_file_is_written() {
    run_isolated(
        |root, _| {
            let templates = root.join("data/templates/scss");
            fs::create_dir_all(&templates).unwrap();
            fs::write(
                templates.join("vaultwarden.scss.hbs"),
                "{{#if sends_allowed}}.sends-enabled{{else}}.sends-disabled{{/if}} { display: none; }",
            )
            .unwrap();
        },
        async || {
            use futures::FutureExt as _;
            use rocket::local::asynchronous::Client;

            let client = Client::tracked(rocket::build().mount("/", crate::api::web_routes())).await.unwrap();
            let web_css = async || client.get("/css/vaultwarden.css").dispatch().await.into_string().await.unwrap();
            assert!(web_css().await.contains(".sends-enabled"));

            let update = serde_json::from_str(r#"{"sends_allowed":false}"#).unwrap();
            let (resume, paused) = std::sync::mpsc::channel::<()>();
            let pause = tokio::task::spawn_blocking(move || paused.recv());
            let mut save = std::pin::pin!(CONFIG.update_config(update, true));
            assert!(save.as_mut().now_or_never().is_none(), "the save didn't wait for the file");

            // Had the cache been cleared by now, this request would fill it with the old settings again.
            assert!(CONFIG.sends_allowed());
            assert!(web_css().await.contains(".sends-enabled"));
            assert!(!Path::new("data/config.json").exists());

            resume.send(()).unwrap();
            pause.await.unwrap().unwrap();
            save.await.unwrap();
            assert!(!CONFIG.sends_allowed());
            assert!(web_css().await.contains(".sends-disabled"));
        },
    );
}

#[test]
fn failed_save_and_reset_keep_the_active_config() {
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
            let update = serde_json::from_str(r#"{"signups_allowed":false}"#).unwrap();
            config.update_config(update, true).await.unwrap_err();
            assert!(config.signups_allowed());
            assert_eq!(config.get_overrides(), Vec::<&str>::new());
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::NotFound));
            assert_eq!(fs::read_to_string("data/config.json/keep").unwrap(), "fixture");

            // Save some settings, so that a failed reset has something to keep.
            fs::remove_dir_all("data/config.json").unwrap();
            let update = serde_json::from_str(r#"{"signups_allowed":false}"#).unwrap();
            config.update_config(update, true).await.unwrap();
            fs::remove_file("data/config.json").unwrap();
            fs::create_dir("data/config.json").unwrap();
            fs::write("data/config.json/keep", "fixture").unwrap();
            config.delete_user_config().await.unwrap_err();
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

#[test]
fn admin_sees_the_error_and_the_active_settings_after_a_failed_save() {
    run_isolated(
        |_, command| {
            command.env("DISABLE_ADMIN_TOKEN", "true").env("SIGNUPS_ALLOWED", "true");
        },
        async || {
            use rocket::{
                http::{ContentType, Status},
                local::asynchronous::Client,
            };

            // The other admin routes need a database.
            let mut routes = crate::api::admin_routes();
            routes
                .retain(|route| matches!(route.name.as_deref(), Some("admin_page" | "post_config" | "delete_config")));
            assert_eq!(routes.len(), 3);
            let client = Client::tracked(rocket::build().mount("/admin", routes)).await.unwrap();
            let settings_page = async || {
                let response = client.get("/admin").dispatch().await;
                assert_eq!(response.status(), Status::Ok);
                response.into_string().await.unwrap()
            };
            let post = async |path: &'static str| {
                let request = client.post(path).header(ContentType::JSON).body(r#"{"signups_allowed":false}"#);
                let response = request.dispatch().await;
                (response.status(), response.into_string().await.unwrap_or_default())
            };
            let before = settings_page().await;

            fs::create_dir("data/config.json").unwrap();
            fs::write("data/config.json/keep", "fixture").unwrap();
            let (status, body) = post("/admin/config").await;
            assert_eq!(status, Status::BadRequest);
            assert!(body.contains("Unable to save config: OpenDAL"), "{body}");
            assert!(settings_page().await == before, "a failed save changed the settings page");
            assert!(CONFIG.signups_allowed());

            fs::remove_dir_all("data/config.json").unwrap();
            assert_eq!(post("/admin/config").await.0, Status::Ok);
            let saved = settings_page().await;
            assert!(saved != before, "the settings page doesn't show the saved settings");

            fs::remove_file("data/config.json").unwrap();
            fs::create_dir("data/config.json").unwrap();
            fs::write("data/config.json/keep", "fixture").unwrap();
            let (status, body) = post("/admin/config/delete").await;
            assert_eq!(status, Status::BadRequest);
            assert!(body.contains("Unable to delete config: OpenDAL"), "{body}");
            assert!(settings_page().await == saved, "a failed reset changed the settings page");
            assert!(!CONFIG.signups_allowed());
        },
    );
}
