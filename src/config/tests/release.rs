use std::{env, fs, num::NonZeroU32};

use serde_json::{Value, json};

use super::{assert_child_output, store::json_file_fixture, with_fixture};
use crate::{
    config::{
        ConfigBuilder, ConfigFileStatus, FIELD_METADATA,
        manager::ConfigManager,
        release::{
            BootstrapConfig, Contracts, ExpectedRelease, Providers, Release, ReleaseError, assemble,
            effective_policy_fingerprint,
        },
        schema::{Scope, Sensitivity},
        store::{ConfigStore, ManagedJsonRelease, SelectedConfigStore},
    },
    crypto::sha256_hex,
};

const SIGNING_KEY: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn fixture() -> Value {
    json!({
        "$release": {
            "format": 1,
            "deployment": "fixture",
            "profile": "standalone",
            "providers": {"config": "json", "bus": "local", "jobs": "local", "availability": "standalone"},
            "contracts": {"config": 1, "database": 1, "bus": 1, "jobs": 1, "auth_state": 1, "availability": 1},
            "signing_key": SIGNING_KEY
        },
        "domain": "https://fixture.example",
        "signups_allowed": false,
        "icon_cache_folder": "shared/icons",
        "attachments_folder": "shared/attachments",
        "sends_folder": "shared/sends",
        "templates_folder": "shared/templates",
        "rsa_key_filename": "shared/key",
        "dns_prefer_ipv6": false,
        "job_poll_interval_ms": 500,
        "http_request_block_non_global_ips": false
    })
}

pub(super) fn fixture_bytes() -> Vec<u8> {
    serde_json::to_vec(&fixture()).unwrap()
}

pub(super) fn expectations(bytes: &[u8]) -> ExpectedRelease {
    ExpectedRelease {
        revision: format!("sha256:{}", sha256_hex(bytes)),
        deployment: "fixture".to_owned(),
        profile: "standalone".to_owned(),
        providers: Providers {
            config: "json".to_owned(),
            bus: "local".to_owned(),
            jobs: "local".to_owned(),
            availability: "standalone".to_owned(),
        },
        contracts: Contracts {
            config: 1,
            database: 1,
            bus: 1,
            jobs: 1,
            auth_state: 1,
            availability: 1,
        },
    }
}

fn bootstrap(site: &str, attempts: u32, timeout: u32) -> BootstrapConfig {
    BootstrapConfig {
        data_folder: format!("data-{site}"),
        database_url: if cfg!(postgresql) {
            format!("postgresql://{site}.example/fixture")
        } else if cfg!(mysql) && !cfg!(sqlite) {
            format!("mysql://{site}.example/fixture")
        } else {
            format!("sqlite://{site}.sqlite3")
        },
        db_connection_retries: NonZeroU32::new(attempts).unwrap(),
        database_timeout: NonZeroU32::new(timeout).unwrap(),
    }
}

fn decode(bytes: &[u8]) -> Result<Release, ReleaseError> {
    Release::from_bytes(bytes, &expectations(bytes))
}

fn assemble_fixture(env: &ConfigBuilder, invalid_env: &[&'static str]) -> Result<ConfigBuilder, ReleaseError> {
    assemble(decode(&fixture_bytes()).unwrap(), env, invalid_env, &bootstrap("test", 3, 5))
}

fn assert_refusal<T>(result: Result<T, ReleaseError>, exit: i32, reason: &str) {
    let Err(error) = result else {
        panic!("accepted configuration that should have been refused with {reason}");
    };
    assert_eq!(error.exit_code(), exit);
    assert_eq!(error.to_string(), format!("policy: {reason}"));
}

#[test]
fn revision_is_verified_before_parsing() {
    let bytes = fixture_bytes();
    let pin = expectations(&bytes);
    let mismatch = format!("the release is not revision {}", pin.revision);
    assert_refusal(Release::from_bytes(b"{", &pin), 12, &mismatch);
    let mut changed = bytes;
    changed.push(b' ');
    assert_refusal(Release::from_bytes(&changed, &pin), 12, &mismatch);
    assert_refusal(decode(b"{"), 12, "invalid JSON or $release object");
}

#[test]
fn revision_requires_all_lowercase_hex_digits_to_match() {
    let bytes = fixture_bytes();
    let mut pin = expectations(&bytes);
    let valid = pin.revision.clone();
    for i in "sha256:".len()..valid.len() {
        let digit = if valid.as_bytes()[i] == b'0' {
            "1"
        } else {
            "0"
        };
        pin.revision = [&valid[..i], digit, &valid[i + 1..]].concat();
        assert_refusal(Release::from_bytes(&bytes, &pin), 12, &format!("the release is not revision {}", pin.revision));
    }

    let uppercase = format!("sha256:{}", valid["sha256:".len()..].to_ascii_uppercase());
    assert_ne!(uppercase, valid);
    for invalid in [uppercase, "sha256:fixture-secret".to_owned()] {
        pin.revision = invalid;
        assert_refusal(Release::from_bytes(&bytes, &pin), 12, "invalid revision pin");
    }
}

#[test]
fn release_rejects_missing_malformed_and_extended_metadata() {
    let malformed = "invalid JSON or $release object";
    let mut no_header = fixture();
    no_header.as_object_mut().unwrap().remove("$release");
    let mut extra_header = fixture();
    extra_header["$release"]["unrecognized"] = json!("fixture-secret");
    let mut extra_provider = fixture();
    extra_provider["$release"]["providers"]["database"] = json!("fixture-secret");
    let mut missing_contract = fixture();
    missing_contract["$release"]["contracts"].as_object_mut().unwrap().remove("auth_state");
    let mut extra_contract = fixture();
    extra_contract["$release"]["contracts"]["unrecognized"] = json!(1);
    let mut positional_contracts = fixture();
    positional_contracts["$release"]["contracts"] = json!([1, 1, 1, 1, 1, 1]);
    let mut positional_providers = fixture();
    positional_providers["$release"]["providers"] = json!(["json", "local", "local", "standalone"]);
    let mut positional_header = fixture();
    let header = &fixture()["$release"];
    positional_header["$release"] =
        json!([1, "fixture", "standalone", header["providers"], header["contracts"], SIGNING_KEY]);
    let mut no_signing_key = fixture();
    no_signing_key["$release"].as_object_mut().unwrap().remove("signing_key");

    for document in [
        no_header,
        extra_header,
        extra_provider,
        missing_contract,
        extra_contract,
        positional_contracts,
        positional_providers,
        positional_header,
        no_signing_key,
    ] {
        assert_refusal(decode(&serde_json::to_vec(&document).unwrap()), 12, malformed);
    }
}

#[test]
fn release_checks_every_pin_without_echoing_unknown_values() {
    let valid = fixture();
    for (pointer, replacement, reason) in [
        ("/format", json!(2), "unsupported $release format"),
        ("/deployment", json!("fixture-secret"), "release belongs to another deployment"),
        ("/profile", json!("fixture-secret"), "release pins a different profile"),
        ("/providers/config", json!("postgresql"), "release pins config=postgresql, this server selected json"),
        ("/providers/bus", json!("postgresql"), "release pins bus=postgresql, this server selected local"),
        ("/providers/jobs", json!("fixture-secret"), "release pins a different jobs provider"),
        ("/providers/availability", json!("fixture-secret"), "release pins a different availability provider"),
        (
            "/signing_key",
            json!("sha256:fixture-secret"),
            "signing_key in $release must be sha256: followed by 64 lowercase hex digits",
        ),
    ] {
        let mut changed = valid.clone();
        *changed["$release"].pointer_mut(pointer).unwrap() = replacement;
        assert_refusal(decode(&serde_json::to_vec(&changed).unwrap()), 12, reason);
    }
    for contract in ["config", "database", "bus", "jobs", "auth_state", "availability"] {
        let mut changed = valid.clone();
        changed["$release"]["contracts"][contract] = json!(2);
        assert_refusal(
            decode(&serde_json::to_vec(&changed).unwrap()),
            12,
            &format!("release pins a different {contract} contract version"),
        );
    }
}

#[test]
fn release_rejects_unknown_null_bootstrap_generated_and_invalid_fields() {
    let valid = fixture();
    for (field, value, reason) in [
        ("fixture-secret", json!(true), "unknown field"),
        ("vW_hA_sItE_iD", json!("fixture-secret"), "unknown field"),
        ("signups_allowed", Value::Null, "signups_allowed can't be null in a release"),
        ("domain_set", json!(true), "domain_set is generated and can't be part of a release"),
        ("_icon_service_url", json!("fixture-secret"), "_icon_service_url is generated and can't be part of a release"),
        ("job_poll_interval_ms", json!("fixture-secret"), "job_poll_interval_ms has an invalid value"),
    ] {
        let mut changed = valid.clone();
        changed[field] = value;
        assert_refusal(decode(&serde_json::to_vec(&changed).unwrap()), 12, reason);
    }
    let defaults = serde_json::to_value(ConfigBuilder::default().build()).unwrap();
    for field in FIELD_METADATA.iter().filter(|field| field.scope == Scope::Bootstrap) {
        let mut changed = valid.clone();
        changed[field.name] = defaults[field.name].clone();
        assert_refusal(
            decode(&serde_json::to_vec(&changed).unwrap()),
            12,
            &format!("{} is a bootstrap input and can't be part of a release", field.name),
        );
    }
    for path in ["icon_cache_folder", "attachments_folder", "sends_folder", "templates_folder", "rsa_key_filename"] {
        let mut changed = valid.clone();
        changed.as_object_mut().unwrap().remove(path);
        assert_refusal(
            decode(&serde_json::to_vec(&changed).unwrap()),
            12,
            &format!("{path} must be stated in a release"),
        );
    }

    let without_brace = String::from_utf8(fixture_bytes()).unwrap();
    let duplicate = format!("{},\"signups_allowed\":null}}", without_brace.trim_end_matches('}'));
    assert_refusal(decode(duplicate.as_bytes()), 12, "invalid JSON or $release object");
}

#[test]
fn managed_environment_refuses_shared_and_invalid_values() {
    let defaults = serde_json::to_value(ConfigBuilder::default().build()).unwrap();
    for field in FIELD_METADATA.iter().filter(|field| field.scope == Scope::Shared) {
        let value = &defaults[field.name];
        let env: ConfigBuilder = if value.is_null() {
            // An unset optional field has no type in the effective JSON. Try the supported scalar types.
            [json!("fixture"), json!(true), json!(1)]
                .into_iter()
                .find_map(|value| serde_json::from_value(json!({(field.name): value})).ok())
                .unwrap_or_else(|| panic!("no test value for {}", field.name))
        } else {
            serde_json::from_value(json!({(field.name): value})).unwrap()
        };
        assert!(!serde_json::to_value(&env).unwrap()[field.name].is_null(), "{}", field.name);
        assert_refusal(
            assemble_fixture(&env, &[]),
            12,
            &format!("{} is shared policy and can't be set in the environment", field.name.to_ascii_uppercase()),
        );
    }
    assert_refusal(
        assemble_fixture(&ConfigBuilder::default(), &["JOB_POLL_INTERVAL_MS"]),
        12,
        "JOB_POLL_INTERVAL_MS contains an invalid value in the environment",
    );
}

#[test]
fn two_sites_with_distinct_bootstrap_have_identical_policy() {
    let bytes = fixture_bytes();
    let build = |site, ipv6, poll_interval, attempts, timeout| {
        let boot = bootstrap(site, attempts, timeout);
        let env = ConfigBuilder {
            // Bootstrap comes from the verified bindings, not a second read of the environment.
            data_folder: Some(format!("environment-data-{site}")),
            database_url: Some(format!("postgresql://environment-{site}.example/fixture")),
            db_connection_retries: Some(1),
            database_timeout: Some(1),
            dns_prefer_ipv6: Some(ipv6),
            job_poll_interval_ms: Some(poll_interval),
            ..ConfigBuilder::default()
        };
        let effective = assemble(decode(&bytes).unwrap(), &env, &[], &boot).unwrap().build();
        assert_eq!(effective.data_folder, boot.data_folder);
        assert_eq!(effective.database_url, boot.database_url);
        assert_eq!(effective.db_connection_retries, attempts);
        assert_eq!(effective.database_timeout, timeout);
        assert_eq!(effective.dns_prefer_ipv6, ipv6);
        assert_eq!(effective.job_poll_interval_ms, poll_interval);
        assert!(!effective.signups_allowed);
        effective
    };

    let a = build("site-a", true, 0, 3, 5);
    let b = build("site-b", false, 2_000, 4, 7);
    assert_ne!(a.tmp_folder, b.tmp_folder);
    let values_a = serde_json::to_value(&a).unwrap();
    let values_b = serde_json::to_value(&b).unwrap();
    for field in FIELD_METADATA.iter().filter(|field| field.scope == Scope::Shared) {
        assert_eq!(values_a[field.name], values_b[field.name], "{}", field.name);
    }
    assert_eq!(effective_policy_fingerprint(&a), effective_policy_fingerprint(&b));
}

#[test]
fn fingerprint_hashes_canonical_effective_shared_policy() {
    let builder = ConfigBuilder {
        admin_token: Some(String::new()),
        sso_client_secret: Some(String::new()),
        ..assemble_fixture(&ConfigBuilder::default(), &[]).unwrap()
    };
    let effective = builder.build();
    let raw = serde_json::to_value(&effective).unwrap();
    let expected: std::collections::BTreeMap<_, _> = FIELD_METADATA
        .iter()
        .filter(|field| field.scope == Scope::Shared)
        .map(|field| {
            let value = &raw[field.name];
            let projected = if field.sensitivity == Sensitivity::Secret {
                json!(value.as_str().is_some_and(|s| !s.is_empty()))
            } else {
                value.clone()
            };
            (field.name, projected)
        })
        .collect();
    let canonical = format!("vaultwarden-policy-fingerprint-v1\n{}", serde_json::to_string(&expected).unwrap());
    assert_eq!(effective_policy_fingerprint(&effective), format!("sha256:{}", sha256_hex(canonical.as_bytes())));
    let changed = ConfigBuilder {
        signups_allowed: Some(true),
        ..builder
    }
    .build();
    assert_ne!(effective_policy_fingerprint(&changed), effective_policy_fingerprint(&effective));
}

#[test]
fn fingerprint_tracks_only_whether_a_secret_is_set() {
    let fingerprint = |secret: Option<&str>, client_secret: Option<&str>| {
        let mut document = fixture();
        if let Some(secret) = secret {
            document["admin_token"] = json!(secret);
        }
        if let Some(secret) = client_secret {
            document["sso_client_secret"] = json!(secret);
        }
        let release = decode(&serde_json::to_vec(&document).unwrap()).unwrap();
        let builder = assemble(release, &ConfigBuilder::default(), &[], &bootstrap("test", 3, 5)).unwrap();
        effective_policy_fingerprint(&builder.build())
    };
    let unset = fingerprint(None, None);
    assert_eq!(fingerprint(Some(""), Some("")), unset);
    let with_secrets = fingerprint(Some("first-token"), Some("first-client-secret"));
    assert_ne!(fingerprint(Some("first-token"), None), unset);
    assert_ne!(fingerprint(None, Some("first-client-secret")), unset);
    assert_eq!(with_secrets, fingerprint(Some("second-token"), Some("second-client-secret")));
}

#[tokio::test]
async fn managed_load_refuses_storage_failure_and_has_no_legacy_fallback() {
    let (_fixture, path, _) = json_file_fixture();
    let bytes = fixture_bytes();
    let store = || ManagedJsonRelease::new(path.to_str().unwrap().to_owned(), expectations(&bytes));
    assert_refusal(store().load_release().await, 12, "no release at the configured location");
    let env = ConfigBuilder {
        database_url: Some(bootstrap("test", 3, 5).database_url),
        ..ConfigBuilder::default()
    };
    let Err(error) = ConfigManager::load(env, SelectedConfigStore::Managed(store()), "fixture").await else {
        panic!("the legacy loader activated a managed store");
    };
    assert!(error.to_string().contains("Managed configuration requires release assembly"), "{error}");
    fs::create_dir_all(&path).unwrap();
    assert_refusal(store().load_release().await, 1, "store unavailable");
    fs::remove_dir(&path).unwrap();
    fs::write(&path, b"{").unwrap();
    let mismatch = format!("the release is not revision {}", expectations(&bytes).revision);
    assert_refusal(store().load_release().await, 12, &mismatch);
    assert!(store().load().await.is_err());
}

#[tokio::test]
async fn activation_validates_the_assembled_builder_without_rereading_the_store() {
    let (_fixture, path, _) = json_file_fixture();
    let bytes = fixture_bytes();
    let store = || ManagedJsonRelease::new(path.to_str().unwrap().to_owned(), expectations(&bytes));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, &bytes).unwrap();
    let release = store().load_release().await.unwrap();
    fs::remove_file(&path).unwrap();
    let builder = assemble(release, &ConfigBuilder::default(), &[], &bootstrap("test", 3, 5)).unwrap();
    let manager =
        ConfigManager::activate(builder.clone(), SelectedConfigStore::Managed(store()), ConfigFileStatus::Loaded)
            .unwrap();
    let snapshot = manager.active();
    assert!(matches!(snapshot.status, ConfigFileStatus::Loaded));
    assert!(!snapshot.config.signups_allowed);
    assert!(!path.exists());
    assert!(
        manager
            .save(
                ConfigBuilder {
                    signups_allowed: Some(true),
                    ..ConfigBuilder::default()
                },
                || panic!("refreshed after failed save")
            )
            .await
            .is_err()
    );
    assert!(manager.reset(|| panic!("refreshed after failed delete")).await.is_err());
    assert!(std::sync::Arc::ptr_eq(&snapshot, &manager.active()));
    assert!(!path.exists());

    let invalid = ConfigBuilder {
        passkey_login_extra_origins: Some("https://fixture-secret.example/invalid-origin".to_owned()),
        ..builder
    };
    assert_refusal(
        ConfigManager::activate(invalid, store(), ConfigFileStatus::Loaded),
        12,
        "invalid effective configuration: passkey_login_extra_origins",
    );
}

/// A value that isn't valid, for each check of `validate_config`. The refusal has the setting, and nothing of the value.
#[test]
fn a_refused_configuration_names_the_setting() {
    const SECRET: &str = "fixture-secret";
    let smtp = json!({"smtp_host": "mail.example", "smtp_from": "fixture@mail.example"});
    let sso = json!({
        "sso_enabled": true,
        "sso_client_id": "fixture",
        "sso_client_secret": SECRET,
        "sso_authority": "https://sso.example",
    });
    let push = json!({"push_enabled": true, "push_installation_id": "fixture", "push_installation_key": SECRET});
    let none = json!({});
    for (setting, base, changes) in [
        ("ip_header_trusted_proxies", &none, json!({"ip_header_trusted_proxies": SECRET})),
        ("database_max_conns", &none, json!({"database_max_conns": 0})),
        ("database_min_conns", &none, json!({"database_min_conns": 300})),
        ("database_min_conns", &none, json!({"database_min_conns": 3, "database_max_conns": 2})),
        ("database_idle_timeout", &none, json!({"database_idle_timeout": 0})),
        ("log_file", &none, json!({"log_file": "missing-folder/fixture-secret"})),
        ("log_level", &none, json!({"log_level": SECRET})),
        ("domain", &none, json!({"domain": SECRET})),
        ("fill_assist_rules_url", &none, json!({"fill_assist_rules_url": "https://fixture-secret@rules.example"})),
        ("allowed_connect_src", &none, json!({"allowed_connect_src": SECRET})),
        ("signups_domains_whitelist", &none, json!({"signups_domains_whitelist": "fixture-secret,,"})),
        ("passkey_login_extra_origins", &none, json!({"passkey_login_extra_origins": "https://domain/fixture-secret"})),
        ("org_creation_users", &none, json!({"org_creation_users": SECRET})),
        ("push_installation_id", &none, json!({"push_enabled": true})),
        ("push_relay_uri", &push, json!({"push_relay_uri": SECRET})),
        ("push_relay_uri", &push, json!({"push_relay_uri": "https://fixture-secret:x"})),
        ("push_identity_uri", &push, json!({"push_identity_uri": SECRET})),
        ("experimental_client_feature_flags", &none, json!({"experimental_client_feature_flags": SECRET})),
        ("user_attachment_limit", &none, json!({"user_attachment_limit": -1})),
        ("org_attachment_limit", &none, json!({"org_attachment_limit": -1})),
        ("user_send_limit", &none, json!({"user_send_limit": -1})),
        ("duo_host", &none, json!({"duo_ikey": SECRET})),
        ("sso_client_id", &none, json!({"sso_enabled": true})),
        ("sso_authority", &sso, json!({"sso_authority": SECRET})),
        ("sso_master_password_policy", &sso, json!({"sso_master_password_policy": "[\"fixture-secret\"]"})),
        ("sso_master_password_policy", &sso, json!({"sso_master_password_policy": "{fixture-secret"})),
        ("yubico_client_id", &none, json!({"yubico_secret_key": SECRET})),
        ("yubico_server", &none, json!({"yubico_server": SECRET})),
        ("smtp_security", &smtp, json!({"smtp_security": SECRET})),
        ("sendmail_command", &smtp, json!({"use_sendmail": true, "sendmail_command": SECRET})),
        ("sendmail_command", &smtp, json!({"use_sendmail": true, "sendmail_command": "/missing/fixture-secret"})),
        ("smtp_host", &none, json!({"smtp_host": "mail.example"})),
        ("smtp_username", &smtp, json!({"smtp_password": SECRET})),
        ("smtp_from", &smtp, json!({"smtp_from": SECRET})),
        ("email_token_size", &smtp, json!({"email_token_size": 5})),
        ("_enable_email_2fa", &none, json!({"_enable_email_2fa": true})),
        ("email_2fa_enforce_on_verified_invite", &none, json!({"email_2fa_enforce_on_verified_invite": true})),
        ("email_2fa_auto_fallback", &none, json!({"email_2fa_auto_fallback": true})),
        ("http_request_block_regex", &none, json!({"http_request_block_regex": "fixture-secret("})),
        ("icon_service", &none, json!({"icon_service": SECRET})),
        ("icon_service", &none, json!({"icon_service": "https://fixture-secret.example"})),
        ("icon_redirect_code", &none, json!({"icon_redirect_code": 200})),
        ("invitation_expiration_hours", &none, json!({"invitation_expiration_hours": 0})),
        ("two_factor_remember_days", &none, json!({"two_factor_remember_days": 0})),
        ("send_purge_schedule", &none, json!({"send_purge_schedule": SECRET})),
        ("trash_purge_schedule", &none, json!({"trash_purge_schedule": SECRET})),
        ("incomplete_2fa_schedule", &none, json!({"incomplete_2fa_schedule": SECRET})),
        (
            "emergency_notification_reminder_schedule",
            &none,
            json!({"emergency_notification_reminder_schedule": SECRET}),
        ),
        ("emergency_request_timeout_schedule", &none, json!({"emergency_request_timeout_schedule": SECRET})),
        ("event_cleanup_schedule", &none, json!({"event_cleanup_schedule": SECRET})),
        ("auth_request_purge_schedule", &none, json!({"auth_request_purge_schedule": SECRET})),
        ("duo_context_purge_schedule", &none, json!({"duo_context_purge_schedule": SECRET})),
        ("purge_incomplete_sso_auth", &none, json!({"purge_incomplete_sso_auth": SECRET})),
        ("purge_sends_otp", &none, json!({"purge_sends_otp": SECRET})),
        ("login_ratelimit_seconds", &none, json!({"login_ratelimit_seconds": 0})),
        ("login_ratelimit_max_burst", &none, json!({"login_ratelimit_max_burst": 0})),
        ("admin_ratelimit_seconds", &none, json!({"admin_ratelimit_seconds": 0})),
        ("admin_ratelimit_max_burst", &none, json!({"admin_ratelimit_max_burst": 0})),
        ("unauthenticated_ratelimit_seconds", &none, json!({"unauthenticated_ratelimit_seconds": 0})),
        ("unauthenticated_ratelimit_max_burst", &none, json!({"unauthenticated_ratelimit_max_burst": 0})),
        ("admin_token", &none, json!({"admin_token": "$argon2id$v=fixture-secret"})),
    ] {
        let mut fields = serde_json::to_value(assemble_fixture(&ConfigBuilder::default(), &[]).unwrap()).unwrap();
        for (name, value) in base.as_object().unwrap().iter().chain(changes.as_object().unwrap()) {
            fields[name] = value.clone();
        }
        let builder = serde_json::from_value(fields).unwrap();
        let store = ManagedJsonRelease::new("unused.json".to_owned(), expectations(&fixture_bytes()));
        assert_refusal(
            ConfigManager::activate(builder, store, ConfigFileStatus::Loaded),
            12,
            &format!("invalid effective configuration: {setting}"),
        );
    }
}

/// Admission doesn't run these statements, so it could migrate another schema than the one that the pool uses.
#[test]
fn statements_for_each_connection_are_refused() {
    for statements in ["SET search_path = fixture_secret", " "] {
        let mut release = fixture();
        release["database_conn_init"] = json!(statements);
        let release = decode(&serde_json::to_vec(&release).unwrap()).unwrap();
        let builder = assemble(release, &ConfigBuilder::default(), &[], &bootstrap("test", 3, 5)).unwrap();
        let store = ManagedJsonRelease::new("unused.json".to_owned(), expectations(&fixture_bytes()));
        assert_refusal(
            ConfigManager::activate(builder, store, ConfigFileStatus::Loaded),
            12,
            "database_conn_init isn't supported on a managed server",
        );
    }
    let mut empty = fixture();
    empty["database_conn_init"] = json!("");
    let release = decode(&serde_json::to_vec(&empty).unwrap()).unwrap();
    let builder = assemble(release, &ConfigBuilder::default(), &[], &bootstrap("test", 3, 5)).unwrap();
    let store = ManagedJsonRelease::new("unused.json".to_owned(), expectations(&fixture_bytes()));
    assert!(ConfigManager::activate(builder, store, ConfigFileStatus::Loaded).is_ok());
}

#[tokio::test]
async fn managed_s3_paths_require_the_feature() {
    let bytes = fixture_bytes();
    let path = "s3://fixture/attachments?region=us-east-1&secret_access_key=fixture-secret".to_owned();
    let (_fixture, local_path, _) = json_file_fixture();
    let valid = serde_json::to_value(assemble_fixture(&ConfigBuilder::default(), &[]).unwrap()).unwrap();
    for field in [
        "data_folder",
        "icon_cache_folder",
        "attachments_folder",
        "sends_folder",
        "tmp_folder",
        "templates_folder",
        "rsa_key_filename",
        "web_vault_folder",
    ] {
        let mut fields = valid.clone();
        fields[field] = json!(path);
        let builder = serde_json::from_value(fields).unwrap();
        let store = ManagedJsonRelease::new(local_path.to_str().unwrap().to_owned(), expectations(&bytes));
        let result = ConfigManager::activate(builder, store, ConfigFileStatus::Loaded);
        if cfg!(s3) {
            assert!(result.is_ok(), "{field}");
        } else {
            assert_refusal(result, 12, &format!("{} requires the s3 feature", field.to_ascii_uppercase()));
        }
    }
    if !cfg!(s3) {
        let store = ManagedJsonRelease::new(path, expectations(&bytes));
        assert_refusal(store.load_release().await, 12, "CONFIG_FILE requires the s3 feature");
    }
}

#[test]
fn outbound_proxy_requires_explicit_policy_permission() {
    const PROXY_NAME: &str = "MANAGED_PROXY_FIXTURE";
    with_fixture(
        |_, command| {
            for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
                command.env(PROXY_NAME, name).env(name, "http://fixture-secret@proxy.example:1234");
                assert_child_output(&command.output().unwrap(), 0, "1 passed; 0 failed");
                command.env_remove(name);
            }
        },
        async || {
            let name = env::var(PROXY_NAME).unwrap().to_ascii_uppercase();
            let reason = format!("{name} would bypass http_request_block_non_global_ips");
            let mut builder = assemble_fixture(&ConfigBuilder::default(), &[]).unwrap();
            let bytes = fixture_bytes();
            let store = || ManagedJsonRelease::new("unused.json".to_owned(), expectations(&bytes));
            builder.http_request_block_non_global_ips = None;
            assert_refusal(ConfigManager::activate(builder.clone(), store(), ConfigFileStatus::Loaded), 12, &reason);
            builder.icon_blacklist_non_global_ips = Some(false);
            assert_refusal(ConfigManager::activate(builder.clone(), store(), ConfigFileStatus::Loaded), 12, &reason);
            builder.http_request_block_non_global_ips = Some(false);
            assert!(ConfigManager::activate(builder, store(), ConfigFileStatus::Loaded).is_ok());
        },
    );
}

#[test]
fn managed_activation_refuses_invalid_feature_flags_without_printing_values() {
    const INVALID_FLAG: &str = "fixture-private-feature-flag";
    with_fixture(
        |_, command| {
            let output = command.output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(!stdout.contains(INVALID_FLAG), "managed validation printed the flag value: {stdout}");
            assert_child_output(&output, 0, "1 passed; 0 failed");
        },
        async || {
            let builder = ConfigBuilder {
                experimental_client_feature_flags: Some(INVALID_FLAG.to_owned()),
                ..assemble_fixture(&ConfigBuilder::default(), &[]).unwrap()
            };
            let store = ManagedJsonRelease::new("unused.json".to_owned(), expectations(&fixture_bytes()));
            assert_refusal(
                ConfigManager::activate(builder, store, ConfigFileStatus::Loaded),
                12,
                "invalid effective configuration: experimental_client_feature_flags",
            );
        },
    );
}
