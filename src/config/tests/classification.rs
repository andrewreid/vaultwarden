use std::{collections::BTreeSet, fmt::Write};

use serde_json::{Map, Value, json};

use crate::config::{
    FIELD_METADATA,
    schema::{Consistency, Field, LegacyDisplay, OverrideError, Refresh, Scope, Sensitivity, apply_site_overrides},
};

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
            // Existing S3 options can carry inline credentials. Standalone diagnostics still show the URI.
            (Sensitivity::Secret, LegacyDisplay::Plain) => matches!(
                field.name,
                "data_folder" | "icon_cache_folder" | "attachments_folder" | "sends_folder" | "rsa_key_filename"
            ),
            // These local path defaults can inherit URI options from data_folder.
            (Sensitivity::DerivedSensitive, LegacyDisplay::Plain) => {
                matches!(field.name, "tmp_folder" | "templates_folder")
            }
            _ => false,
        };
        assert!(valid_display, "{} has inconsistent secret handling and standalone display", field.name);
    }
}

#[test]
fn schema_matches_classification_golden() {
    let mut table = "name\tscope\tsensitivity\trefresh\tconsistency\tlegacy_display\teditable\n".to_owned();
    for Field {
        name,
        scope,
        sensitivity,
        refresh,
        consistency,
        legacy_display,
        editable,
    } in FIELD_METADATA
    {
        writeln!(
            table,
            "{name}\t{scope:?}\t{sensitivity:?}\t{refresh:?}\t{consistency:?}\t{legacy_display:?}\t{editable}"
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
    let policy = FIELD_METADATA.iter().find(|field| field.name == "signups_allowed").unwrap();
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
