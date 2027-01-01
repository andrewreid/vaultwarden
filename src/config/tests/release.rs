use std::{fs, num::NonZeroU32};

use serde_json::{Value, json};

use super::{super::run_isolated, json_file_fixture};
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

fn fixture() -> Value {
    json!({
        "$release": {
            "format": 1,
            "deployment": "fixture",
            "profile": "standalone",
            "providers": {"config": "json", "bus": "local", "jobs": "local", "availability": "standalone"},
            "contracts": {"config": 1, "database": 1, "bus": 1, "jobs": 1, "auth_state": 1, "availability": 1}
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
    let mut positional_providers = fixture();
    positional_providers["$release"]["providers"] = json!(["json", "local", "local", "standalone"]);
    let mut positional_header = fixture();
    let header = &fixture()["$release"];
    positional_header["$release"] = json!([1, "fixture", "standalone", header["providers"], header["contracts"]]);

    for document in [no_header, extra_header, extra_provider, missing_contract, positional_providers, positional_header]
    {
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
        ("database_url", json!("fixture-secret"), "database_url is a bootstrap input and can't be part of a release"),
        ("domain_set", json!(true), "domain_set is generated and can't be part of a release"),
        ("_icon_service_url", json!("fixture-secret"), "_icon_service_url is generated and can't be part of a release"),
        ("job_poll_interval_ms", json!("fixture-secret"), "invalid configuration field value"),
    ] {
        let mut changed = valid.clone();
        changed[field] = value;
        assert_refusal(decode(&serde_json::to_vec(&changed).unwrap()), 12, reason);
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
    for signups_allowed in [false, true] {
        assert_refusal(
            assemble_fixture(
                &ConfigBuilder {
                    signups_allowed: Some(signups_allowed),
                    ..ConfigBuilder::default()
                },
                &[],
            ),
            12,
            "SIGNUPS_ALLOWED is shared policy and can't be set in the environment",
        );
    }
    assert_refusal(
        assemble_fixture(&ConfigBuilder::default(), &["JOB_POLL_INTERVAL_MS"]),
        12,
        "invalid configuration value in the environment",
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
    let builder = assemble_fixture(&ConfigBuilder::default(), &[]).unwrap();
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
    assert!(
        ConfigManager::load(ConfigBuilder::default(), SelectedConfigStore::Managed(store()), "fixture").await.is_err()
    );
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
        "invalid effective configuration",
    );
}

#[tokio::test]
async fn managed_s3_paths_require_the_feature() {
    let bytes = fixture_bytes();
    let path = "s3://fixture/attachments?region=us-east-1&secret_access_key=fixture-secret".to_owned();
    let builder = ConfigBuilder {
        attachments_folder: Some(path.clone()),
        ..assemble_fixture(&ConfigBuilder::default(), &[]).unwrap()
    };
    let (_fixture, local_path, _) = json_file_fixture();
    let store = ManagedJsonRelease::new(local_path.to_str().unwrap().to_owned(), expectations(&bytes));
    let result = ConfigManager::activate(builder, store, ConfigFileStatus::Loaded);
    if cfg!(s3) {
        assert!(result.is_ok());
    } else {
        assert_refusal(result, 12, "ATTACHMENTS_FOLDER requires the s3 feature");
        let store = ManagedJsonRelease::new(path, expectations(&bytes));
        assert_refusal(store.load_release().await, 12, "CONFIG_FILE requires the s3 feature");
    }
}

#[test]
fn outbound_proxy_requires_explicit_policy_permission() {
    run_isolated(
        |_, command| {
            command.env("https_proxy", "http://fixture-secret@proxy.example:1234");
        },
        async || {
            let mut builder = assemble_fixture(&ConfigBuilder::default(), &[]).unwrap();
            let bytes = fixture_bytes();
            let store = || ManagedJsonRelease::new("unused.json".to_owned(), expectations(&bytes));
            builder.http_request_block_non_global_ips = None;
            assert_refusal(
                ConfigManager::activate(builder.clone(), store(), ConfigFileStatus::Loaded),
                12,
                "HTTPS_PROXY would bypass http_request_block_non_global_ips",
            );
            builder.icon_blacklist_non_global_ips = Some(false);
            assert_refusal(
                ConfigManager::activate(builder.clone(), store(), ConfigFileStatus::Loaded),
                12,
                "HTTPS_PROXY would bypass http_request_block_non_global_ips",
            );
            builder.http_request_block_non_global_ips = Some(false);
            assert!(ConfigManager::activate(builder, store(), ConfigFileStatus::Loaded).is_ok());
        },
    );
}
