use std::{collections::BTreeSet, fmt::Write};

use serde_json::{Map, Value, json};

use crate::config::{
    FIELD_METADATA,
    schema::{
        Component, Consistency, Field, LegacyDisplay, OverrideError, Refresh, Scope, Sensitivity, apply_site_overrides,
    },
};

const LEGACY_PLAIN_SECRETS: &[&str] = &[
    "data_folder",
    "icon_cache_folder",
    "attachments_folder",
    "sends_folder",
    "rsa_key_filename",
    "tmp_folder",
    "templates_folder",
];

#[test]
fn schema_uses_consistent_classifications() {
    let mut names = BTreeSet::new();
    for field in FIELD_METADATA {
        assert!(names.insert(field.name), "duplicate field {}", field.name);
        assert!(
            !matches!(
                (field.scope, field.consistency),
                (Scope::Shared, Consistency::Free)
                    | (Scope::Site | Scope::Replica, Consistency::MustAgree | Consistency::ShouldAgree)
            ),
            "{} has contradictory scope and consistency",
            field.name
        );
        if field.scope == Scope::Bootstrap {
            assert!(matches!(field.refresh, Refresh::Restart | Refresh::FirstStartOnly), "{}", field.name);
            assert!(!field.editable, "{}", field.name);
        }
        if field.refresh == Refresh::FirstStartOnly {
            assert!(!field.editable, "{}", field.name);
        }

        let valid_display = match (field.sensitivity, field.legacy_display) {
            (Sensitivity::Public, LegacyDisplay::Plain)
            | (Sensitivity::Secret, LegacyDisplay::Password)
            | (Sensitivity::DerivedSensitive, LegacyDisplay::PrivacyMask) => true,
            (Sensitivity::Secret, LegacyDisplay::PrivacyMask) => field.name == "database_url",
            // Standalone diagnostics still show these URIs, including credentials inherited through path defaults.
            (Sensitivity::Secret, LegacyDisplay::Plain) => LEGACY_PLAIN_SECRETS.contains(&field.name),
            (Sensitivity::DerivedSensitive, LegacyDisplay::Plain) => matches!(
                field.name,
                "database_conn_init"
                    | "ip_header_trusted_proxies"
                    | "http_request_block_regex"
                    | "icon_blacklist_regex"
                    | "sso_authorize_extra_params"
                    | "sso_audience_trusted"
            ),
            _ => false,
        };
        assert!(valid_display, "{} has inconsistent secret handling and standalone display", field.name);
    }
}

fn field(name: &str) -> &Field {
    FIELD_METADATA.iter().find(|field| field.name == name).unwrap_or_else(|| panic!("missing field {name}"))
}

#[test]
fn schema_pins_security_invariants_independently_of_the_golden() {
    for name in ["domain", "admin_token", "signups_allowed", "sso_only", "ip_header_trusted_proxies"] {
        let field = field(name);
        assert_eq!((field.scope, field.consistency), (Scope::Shared, Consistency::MustAgree), "{name}");
    }
    for name in ["admin_token", "database_url", "smtp_password", "sso_client_secret"]
        .into_iter()
        .chain(LEGACY_PLAIN_SECRETS.iter().copied())
    {
        assert_eq!(field(name).sensitivity, Sensitivity::Secret, "{name}");
    }
    assert_eq!(field("domain").refresh, Refresh::Restart);
    assert_eq!(field("sso_client_secret").refresh, Refresh::Reinitialize(Component::OidcClient));
}

#[test]
fn schema_matches_classification_golden() {
    let mut table = "name\tscope\tsensitivity\trefresh\tconsistency\tlegacy_display\teditable\tgenerated\n".to_owned();
    for Field {
        name,
        scope,
        sensitivity,
        refresh,
        consistency,
        legacy_display,
        editable,
        generated,
    } in FIELD_METADATA
    {
        writeln!(
            table,
            "{name}\t{scope:?}\t{sensitivity:?}\t{refresh:?}\t{consistency:?}\t{legacy_display:?}\t{editable}\t{generated}"
        )
        .unwrap();
    }
    assert_eq!(table, include_str!("classification.tsv"));
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => panic!("expected an object"),
    }
}

#[test]
fn overrides_merge_site_and_replica_values() {
    let shared = object(json!({"signups_allowed": false, "dns_prefer_ipv6": false}));
    let merged = apply_site_overrides(shared, object(json!({"dns_prefer_ipv6": true, "log_file": "/local/vw.log"})));
    assert_eq!(
        merged,
        Ok(object(json!({"signups_allowed": false, "dns_prefer_ipv6": true, "log_file": "/local/vw.log"})))
    );
}

#[test]
fn overrides_admit_exactly_the_local_fields() {
    let admitted: BTreeSet<_> = FIELD_METADATA
        .iter()
        .filter_map(|field| {
            let input = Map::from_iter([(field.name.to_owned(), Value::Null)]);
            apply_site_overrides(Map::new(), input).is_ok().then_some(field.name)
        })
        .collect();
    assert_eq!(
        admitted,
        BTreeSet::from([
            "database_idle_timeout",
            "database_max_conns",
            "database_min_conns",
            "dns_prefer_ipv6",
            "enable_db_wal",
            "extended_logging",
            "icon_download_timeout",
            "job_poll_interval_ms",
            "log_file",
            "log_timestamp_format",
            "tmp_folder",
            "use_syslog",
        ])
    );
}

#[test]
fn overrides_reject_environment_key_spellings() {
    for key in ["LOG_FILE", "LOG_FILE_FILE", "log_file_FILE", "log_file_file"] {
        let input = Map::from_iter([(key.to_owned(), Value::String("/local/vw.log".to_owned()))]);
        assert_eq!(apply_site_overrides(Map::new(), input), Err(OverrideError::UnknownField), "{key}");
    }
}

#[test]
fn overrides_reject_shared_and_bootstrap_fields() {
    let shared = object(json!({"signups_allowed": false, "invitation_org_name": "Shared"}));
    for (key, value) in
        [("signups_allowed", json!(true)), ("invitation_org_name", json!("Local")), ("database_url", json!(null))]
    {
        // Policy inputs are rejected even if the proposed value is identical or null.
        for value in [value, shared.get(key).cloned().unwrap_or(Value::Null)] {
            let policy_and_local = object(json!({"log_file": "/local/vw.log", (key): value}));
            assert_eq!(apply_site_overrides(shared.clone(), policy_and_local), Err(OverrideError::ForbiddenField(key)));
        }
    }
}

#[test]
fn overrides_deny_must_agree_even_if_scope_allows_it() {
    let policy = field("signups_allowed");
    for scope in [Scope::Site, Scope::Replica] {
        assert!(
            !Field {
                scope,
                ..*policy
            }
            .allows_site_override()
        );
    }
}

#[test]
fn overrides_reject_unknown_fields_without_echoing_input() {
    let error =
        apply_site_overrides(Map::new(), object(json!({"synthetic-secret-as-key": "synthetic-secret-as-value"})))
            .unwrap_err();
    assert_eq!(error, OverrideError::UnknownField);
    assert_eq!(error.to_string(), "Unknown configuration override field");
}

#[test]
fn overrides_reject_credentials_without_echoing_values() {
    let error = apply_site_overrides(
        object(json!({"admin_token": "synthetic-shared-secret"})),
        object(json!({"admin_token": "synthetic-local-secret"})),
    )
    .unwrap_err();
    assert_eq!(error, OverrideError::ForbiddenField("admin_token"));
    assert_eq!(error.to_string(), "Configuration field `admin_token` cannot be overridden locally");
}
