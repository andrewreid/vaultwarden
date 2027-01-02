//! Verify and assemble an immutable configuration release before startup activation.

use std::{
    cell::Cell,
    env, fmt, fs,
    io::{self, Read},
    num::NonZeroU32,
    sync::atomic::Ordering,
};

use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor, value::MapAccessDeserializer};
use serde_json::{Map, Value};

use super::{
    ConfigBuilder, ConfigItems, FIELD_METADATA,
    manager::ConfigManager,
    schema::{self, Scope},
    store::{ConfigFileStatus, ManagedJsonRelease, SelectedConfigStore, read_file},
};
use crate::{
    auth::accept_signing_key,
    crypto::sha256_hex,
    db::bootstrap::admit,
    error::Error,
    provider::{self, Independent, Refusal, Selection},
    storage,
    util::INVALID_ENV_VARS,
};

/// What `Config::database_url` returns on a managed server. Only `Independent::database` has the URL, which has a password
/// and which nothing else needs.
const DATABASE_URL: &str = "postgresql://***";

/// The name of the first variable with configuration that isn't valid Unicode. dotenv would replace it.
pub(super) fn garbled_input() -> Option<String> {
    let fields = FIELD_METADATA.iter().map(|field| field.name.to_ascii_uppercase());
    fields.chain(["CONFIG_FILE", "ENV_FILE"].map(String::from)).find_map(|name| {
        [format!("{name}_FILE"), name]
            .into_iter()
            .find(|name| env::var_os(name).is_some_and(|value| value.to_str().is_none()))
    })
}

/// The last line of the first entry that dotenv can't parse or set. Its error has the entry, which can be a secret, but not
/// the line.
pub(super) fn malformed_dotenv_line(path: &str) -> Option<usize> {
    /// Passes on one line at a time, so that no line is counted before dotenv needs it.
    struct Lines<'a> {
        rest: &'a [u8],
        count: &'a Cell<usize>,
    }

    impl Read for Lines<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let line = self.rest.iter().position(|byte| *byte == b'\n').map_or(self.rest.len(), |end| end + 1);
            let (chunk, rest) = self.rest.split_at(line.min(buffer.len()));
            buffer[..chunk.len()].copy_from_slice(chunk);
            self.rest = rest;
            if !chunk.is_empty() && chunk.len() == line {
                self.count.set(self.count.get() + 1);
            }
            Ok(chunk.len())
        }
    }

    // Anything else, such as a pipe, can only be read once
    if !fs::metadata(path).is_ok_and(|file| file.is_file()) {
        return None;
    }
    let content = fs::read(path).ok()?;
    let count = Cell::new(0);
    let lines = Lines {
        rest: content.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&content),
        count: &count,
    };
    dotenvy::from_read_iter(lines)
        .find(|entry| entry.as_ref().map_or(true, |(_, value)| value.contains('\0')))
        .map(|_| count.get())
}

/// Refuses what a standalone server ignores or panics on, before `ConfigBuilder::from_env` reads the same variables.
/// `garbled` is from before dotenv.
pub(super) fn check_environment(garbled: Option<String>) -> Result<(), Refusal> {
    if let Some(name) = garbled {
        return Err(Refusal::config(format!("{name} is not valid Unicode")));
    }
    for field in FIELD_METADATA {
        let name = field.name.to_ascii_uppercase();
        if field.scope != Scope::Shared {
            // `ConfigBuilder::from_env` reads the file again, and a pipe would then be empty or never answer
            let file = format!("{name}_FILE");
            if env::var_os(&file).is_some_and(|path| fs::metadata(path).is_ok_and(|file| !file.is_file())) {
                return Err(Refusal::config(format!("{file} must name a regular file, as it is read more than once")));
            }
            provider::read_source(&name)?;
        } else if let Some(name) = [format!("{name}_FILE"), name].iter().find(|name| env::var_os(name).is_some()) {
            return Err(shared_in_environment(name).into());
        }
    }
    Ok(())
}

fn shared_in_environment(name: &str) -> ReleaseError {
    ReleaseError::policy(format!("{name} is shared policy and can't be set in the environment"))
}

/// Activates the release that the bootstrap inputs pin, takes the signing key that it names, and then admits the server to
/// its database. Neither needs the database, so a server with a wrong one never connects.
pub(super) async fn start(
    env: &ConfigBuilder,
    selection: &Selection,
    independent: &Independent,
) -> Result<ConfigManager<SelectedConfigStore>, Refusal> {
    // Saved settings don't say which of them are safe to keep for a deployment, so for now only a release is
    let Some(revision) = &independent.policy_revision else {
        return Err(Refusal::config("VW_HA_CONFIG_MODE=standalone isn't implemented for this selection"));
    };
    let data_folder = provider::read_input("DATA_FOLDER")?.unwrap_or_else(|| "data".to_owned());
    let path = provider::read_input("CONFIG_FILE")?.unwrap_or_else(|| storage::join_path(&data_folder, "config.json"));

    let store = ManagedJsonRelease::new(
        path,
        ExpectedRelease {
            revision: revision.as_str().to_owned(),
            deployment: independent.deployment_id.clone(),
            profile: selection.profile.name().to_owned(),
            providers: Providers {
                config: selection.config.name().to_owned(),
                bus: selection.bus.name().to_owned(),
                jobs: selection.jobs.name().to_owned(),
                availability: selection.availability.name().to_owned(),
            },
            contracts: Contracts {
                config: provider::CONFIG_CONTRACT_VERSION,
                database: provider::DATABASE_CONTRACT_VERSION,
                bus: provider::BUS_CONTRACT_VERSION,
                jobs: provider::JOBS_CONTRACT_VERSION,
                auth_state: provider::AUTH_STATE_CONTRACT_VERSION,
                availability: provider::AVAILABILITY_CONTRACT_VERSION,
            },
        },
    );
    let release = store.load_release().await?;
    let signing_key = release.signing_key().to_owned();
    let boot = BootstrapConfig {
        data_folder,
        database_url: DATABASE_URL.to_owned(),
        db_connection_retries: independent.db_attempts,
        database_timeout: u32::try_from(independent.db_timeout.as_secs())
            .ok()
            .and_then(NonZeroU32::new)
            .expect("selection read it as a positive u32"),
    };
    let invalid = INVALID_ENV_VARS.lock().unwrap().clone();
    let builder = assemble(release, env, &invalid, &boot)?;
    let manager = ConfigManager::activate(builder, SelectedConfigStore::Managed(store), ConfigFileStatus::Loaded)?;

    if !provider::OFFLINE_COMMAND.load(Ordering::Relaxed) {
        take_signing_key(&manager.active().config.rsa_key_filename, &signing_key).await?;
        admit(independent)?;
    }
    provider::record(provider::Report {
        policy_fingerprint: effective_policy_fingerprint(&manager.active().config),
        local_settings: local_settings(env),
    });
    Ok(manager)
}

/// `CONFIG` isn't there yet, so this has the name of the file from `Config::private_rsa_key`.
async fn take_signing_key(rsa_key_filename: &str, pinned: &str) -> Result<(), Refusal> {
    let pem = match read_file(&storage::with_extension(rsa_key_filename, "pem")).await {
        Ok(pem) => Some(pem),
        Err(ReleaseError::NotFound) => None,
        Err(_) => return Err(Refusal::unavailable("signing key: the file at rsa_key_filename can't be read")),
    };
    accept_signing_key(pem, pinned)
}

fn local_settings(env: &ConfigBuilder) -> Vec<&'static str> {
    let fields = builder_fields(env);
    FIELD_METADATA
        .iter()
        .filter(|field| field.scope != Scope::Bootstrap && fields.contains_key(field.name))
        .map(|field| field.name)
        .collect()
}

/// What provider selection expects of a release.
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
    /// The SHA-256 of the file `rsa_key_filename` names, in the form of a revision. All replicas sign with this key, so none
    /// of them may create one.
    signing_key: String,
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
    signing_key: String,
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

impl From<ReleaseError> for Refusal {
    fn from(error: ReleaseError) -> Self {
        Self {
            code: error.exit_code(),
            reason: error.to_string(),
        }
    }
}

fn is_revision(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

impl Release {
    pub(super) fn from_bytes(bytes: &[u8], expected: &ExpectedRelease) -> Result<Self, ReleaseError> {
        // The pin normally comes from selection. Restrict its grammar here before including it in any error.
        if !is_revision(&expected.revision) {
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
            policy: decode_policy(&policy)?,
            signing_key: header.signing_key,
        })
    }

    pub(super) fn signing_key(&self) -> &str {
        &self.signing_key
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
        if !is_revision(&self.signing_key) {
            return Err(ReleaseError::policy(
                "signing_key in $release must be sha256: followed by 64 lowercase hex digits",
            ));
        }
        Ok(())
    }
}

fn decode_policy(policy: &Map<String, Value>) -> Result<ConfigBuilder, ReleaseError> {
    // The error of serde can have the value, so look for the field instead
    let invalid = |(name, value): (&String, &Value)| {
        let field = Map::from_iter([(name.clone(), value.clone())]);
        serde_json::from_value::<ConfigBuilder>(Value::Object(field)).is_err().then(|| name.clone())
    };
    serde_json::from_value(Value::Object(policy.clone())).map_err(|_| {
        ReleaseError::policy(match policy.iter().find_map(invalid) {
            Some(name) => format!("{name} has an invalid value"),
            None => "invalid configuration field value".to_owned(),
        })
    })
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
                return Err(shared_in_environment(&field.name.to_ascii_uppercase()));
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
    let mut builder = decode_policy(&merged)?;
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

    // Only the pool would run these statements. One that sets `search_path` would give it other tables than those that the
    // admission migrated.
    if !config.database_conn_init.is_empty() {
        return Err(ReleaseError::policy("database_conn_init isn't supported on a managed server"));
    }

    // Managed activation runs before logging starts. Strict validation also avoids the legacy stdout
    // warning that includes unrecognized feature flag values. Never propagate legacy error details, which can have the value.
    super::validate_config(config, true).map_err(|error| {
        let setting = failing_setting(&error).unwrap_or("unknown setting");
        ReleaseError::policy(format!("invalid effective configuration: {setting}"))
    })?;
    // Else this would only fail in `init_logging`, which shows the value
    if !super::log_level_format().is_ok_and(|format| format.is_match(&config.log_level.to_lowercase())) {
        return Err(ReleaseError::policy("invalid effective configuration: log_level"));
    }
    Ok(())
}

/// The setting that an error of `validate_config` is about. Most of them name it, and do so before they show a value.
fn failing_setting(error: &Error) -> Option<&'static str> {
    const OTHERS: [(&str, &str); 10] = [
        ("Unable to write to log file", "log_file"),
        ("Misconfigured Push Notification service", "push_installation_id"),
        ("Unrecognized experimental client feature flags", "experimental_client_feature_flags"),
        ("All Duo options", "duo_host"),
        ("sendmail command", "sendmail_command"),
        ("failed to access sendmail command", "sendmail_command"),
        ("To enforce email 2FA", "email_2fa_enforce_on_verified_invite"),
        ("To use email 2FA", "email_2fa_auto_fallback"),
        ("Icon service URL", "icon_service"),
        ("Only HTTP 301/302", "icon_redirect_code"),
    ];

    let message = error.message();
    let field = |name: &str| FIELD_METADATA.iter().map(|field| field.name).find(|field| *field == name);
    if let Some((_, name)) = OTHERS.iter().find(|(start, _)| message.starts_with(start)) {
        return field(name);
    }
    if message.starts_with("To enable email 2FA") {
        return field("_enable_email_2fa");
    }
    message.split(|c: char| c != '_' && !c.is_ascii_alphanumeric()).find_map(|word| field(&word.to_ascii_lowercase()))
}

pub(super) fn effective_policy_fingerprint(config: &ConfigItems) -> String {
    let mut bytes = b"vaultwarden-policy-fingerprint-v1\n".to_vec();
    serde_json::to_writer(&mut bytes, &config.fingerprint_values()).expect("effective policy serializes to JSON");
    revision(&bytes)
}

fn revision(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}
