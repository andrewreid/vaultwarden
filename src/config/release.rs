//! Verify and assemble an immutable configuration release before startup activation.

use std::{env, fmt, num::NonZeroU32};

use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor, value::MapAccessDeserializer};
use serde_json::{Map, Value};

use super::{
    ConfigBuilder, ConfigItems, FIELD_METADATA,
    schema::{self, Scope},
};
use crate::crypto::sha256_hex;

/// Values supplied by provider selection once managed startup is wired.
pub(super) struct ExpectedRelease {
    pub(super) revision: String,
    pub(super) deployment: String,
    pub(super) profile: String,
    pub(super) providers: Providers,
    pub(super) contracts: Contracts,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Providers {
    pub(super) config: String,
    pub(super) bus: String,
    pub(super) jobs: String,
    pub(super) availability: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Contracts {
    pub(super) config: u16,
    pub(super) database: u16,
    pub(super) bus: u16,
    pub(super) jobs: u16,
    pub(super) auth_state: u16,
    pub(super) availability: u16,
}

/// The local bindings already resolved and verified by independent bootstrap.
pub(super) struct BootstrapConfig {
    pub(super) data_folder: String,
    pub(super) database_url: String,
    pub(super) db_connection_retries: NonZeroU32,
    pub(super) database_timeout: NonZeroU32,
}

#[derive(Deserialize)]
struct Document {
    #[serde(rename = "$release", deserialize_with = "deserialize_object")]
    header: Header,
    #[serde(flatten, deserialize_with = "deserialize_policy")]
    policy: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    format: u16,
    deployment: String,
    profile: String,
    #[serde(deserialize_with = "deserialize_object")]
    providers: Providers,
    #[serde(deserialize_with = "deserialize_object")]
    contracts: Contracts,
}

// Serde's struct visitor also accepts positional arrays. The release format requires objects.
fn deserialize_object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<T, D::Error> {
    struct ObjectVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
}

fn deserialize_policy<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Map<String, Value>, D::Error> {
    struct PolicyVisitor;

    impl<'de> Visitor<'de> for PolicyVisitor {
        type Value = Map<String, Value>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("configuration fields")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut fields = Map::new();
            while let Some((key, value)) = map.next_entry()? {
                if fields.insert(key, value).is_some() {
                    return Err(de::Error::custom("duplicate configuration field"));
                }
            }
            Ok(fields)
        }
    }

    deserializer.deserialize_map(PolicyVisitor)
}

pub(super) struct Release {
    policy: ConfigBuilder,
}

#[derive(Debug)]
pub(super) enum ReleaseError {
    NotFound,
    Unavailable,
    Policy(String),
}

impl ReleaseError {
    pub(super) fn policy(reason: impl Into<String>) -> Self {
        Self::Policy(reason.into())
    }

    pub(super) fn exit_code(&self) -> i32 {
        match self {
            Self::Unavailable => 1,
            Self::NotFound | Self::Policy(_) => 12,
        }
    }
}

impl fmt::Display for ReleaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::NotFound => "no release at the configured location",
            Self::Unavailable => "store unavailable",
            Self::Policy(reason) => reason,
        };
        write!(f, "policy: {reason}")
    }
}

impl Release {
    pub(super) fn from_bytes(bytes: &[u8], expected: &ExpectedRelease) -> Result<Self, ReleaseError> {
        // The pin normally comes from selection. Restrict its grammar here before including it in any error.
        let valid_pin = expected.revision.strip_prefix("sha256:").is_some_and(|digest| {
            digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !valid_pin {
            return Err(ReleaseError::policy("invalid revision pin"));
        }
        if revision(bytes) != expected.revision {
            return Err(ReleaseError::policy(format!("the release is not revision {}", expected.revision)));
        }

        let Document {
            header,
            policy,
        } = serde_json::from_slice(bytes).map_err(|_| ReleaseError::policy("invalid JSON or $release object"))?;
        header.check(expected)?;
        schema::validate_release(&policy).map_err(ReleaseError::policy)?;
        Ok(Self {
            policy: decode_policy(policy)?,
        })
    }

    pub(super) fn into_policy(self) -> ConfigBuilder {
        self.policy
    }
}

impl Header {
    fn check(&self, expected: &ExpectedRelease) -> Result<(), ReleaseError> {
        if self.format != 1 {
            return Err(ReleaseError::policy("unsupported $release format"));
        }
        if self.deployment != expected.deployment {
            return Err(ReleaseError::policy("release belongs to another deployment"));
        }
        if self.profile != expected.profile {
            return Err(ReleaseError::policy("release pins a different profile"));
        }

        for (name, pinned, selected, known) in [
            ("config", &self.providers.config, &expected.providers.config, &["json", "postgresql"][..]),
            ("bus", &self.providers.bus, &expected.providers.bus, &["local", "postgresql"]),
            ("jobs", &self.providers.jobs, &expected.providers.jobs, &["local", "postgresql"]),
            (
                "availability",
                &self.providers.availability,
                &expected.providers.availability,
                &["standalone", "verified"],
            ),
        ] {
            if pinned != selected {
                let reason = if known.contains(&pinned.as_str()) && known.contains(&selected.as_str()) {
                    format!("release pins {name}={pinned}, this server selected {selected}")
                } else {
                    format!("release pins a different {name} provider")
                };
                return Err(ReleaseError::policy(reason));
            }
        }

        for (name, pinned, selected) in [
            ("config", self.contracts.config, expected.contracts.config),
            ("database", self.contracts.database, expected.contracts.database),
            ("bus", self.contracts.bus, expected.contracts.bus),
            ("jobs", self.contracts.jobs, expected.contracts.jobs),
            ("auth_state", self.contracts.auth_state, expected.contracts.auth_state),
            ("availability", self.contracts.availability, expected.contracts.availability),
        ] {
            if pinned != selected {
                return Err(ReleaseError::policy(format!("release pins a different {name} contract version")));
            }
        }
        Ok(())
    }
}

fn decode_policy(policy: Map<String, Value>) -> Result<ConfigBuilder, ReleaseError> {
    serde_json::from_value(Value::Object(policy)).map_err(|_| ReleaseError::policy("invalid configuration field value"))
}

fn builder_fields(builder: &ConfigBuilder) -> Map<String, Value> {
    let Value::Object(fields) = serde_json::to_value(builder).expect("configuration builders serialize to JSON") else {
        unreachable!("configuration builders serialize as objects")
    };
    fields
}

/// Assemble with the environment and parse failures captured by the caller. This step performs no I/O.
pub(super) fn assemble(
    release: Release,
    env: &ConfigBuilder,
    invalid_env_vars: &[&'static str],
    boot: &BootstrapConfig,
) -> Result<ConfigBuilder, ReleaseError> {
    let mut local = builder_fields(env);
    for field in FIELD_METADATA {
        match field.scope {
            Scope::Shared if local.contains_key(field.name) => {
                return Err(ReleaseError::policy(format!(
                    "{} is shared policy and can't be set in the environment",
                    field.name.to_ascii_uppercase()
                )));
            }
            Scope::Bootstrap => {
                local.remove(field.name);
            }
            _ => {}
        }
    }
    if let Some(name) = invalid_env_vars.first() {
        return Err(ReleaseError::policy(format!("{name} contains an invalid value in the environment")));
    }

    let merged = schema::apply_site_overrides(builder_fields(&release.into_policy()), local)
        .map_err(|error| ReleaseError::policy(error.to_string()))?;
    let mut builder = decode_policy(merged)?;
    builder.data_folder = Some(boot.data_folder.clone());
    builder.database_url = Some(boot.database_url.clone());
    builder.db_connection_retries = Some(boot.db_connection_retries.get());
    builder.database_timeout = Some(boot.database_timeout.get());
    Ok(builder)
}

pub(super) fn check_s3_path(name: &str, path: &str) -> Result<(), ReleaseError> {
    if !cfg!(s3) && path.starts_with("s3://") {
        return Err(ReleaseError::policy(format!("{name} requires the s3 feature")));
    }
    Ok(())
}

pub(super) fn validate_managed(config: &ConfigItems, proxy_allowed_by_release: bool) -> Result<(), ReleaseError> {
    for (name, path) in [
        ("DATA_FOLDER", &config.data_folder),
        ("ICON_CACHE_FOLDER", &config.icon_cache_folder),
        ("ATTACHMENTS_FOLDER", &config.attachments_folder),
        ("SENDS_FOLDER", &config.sends_folder),
        ("TMP_FOLDER", &config.tmp_folder),
        ("TEMPLATES_FOLDER", &config.templates_folder),
        ("RSA_KEY_FILENAME", &config.rsa_key_filename),
        ("WEB_VAULT_FOLDER", &config.web_vault_folder),
    ] {
        check_s3_path(name, path)?;
    }
    if !proxy_allowed_by_release {
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            if env::var_os(name).is_some() || env::var_os(name.to_ascii_lowercase()).is_some() {
                return Err(ReleaseError::policy(format!("{name} would bypass http_request_block_non_global_ips")));
            }
        }
    }

    // Managed activation runs before logging starts. Strict validation also avoids the legacy stdout
    // warning that includes unrecognized feature flag values. Never propagate legacy error details.
    super::validate_config(config, true).map_err(|_| ReleaseError::policy("invalid effective configuration"))
}

pub(super) fn effective_policy_fingerprint(config: &ConfigItems) -> String {
    let mut bytes = b"vaultwarden-policy-fingerprint-v1\n".to_vec();
    serde_json::to_writer(&mut bytes, &config.fingerprint_values()).expect("effective policy serializes to JSON");
    revision(&bytes)
}

fn revision(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}
