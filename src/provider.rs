//! Startup selection, capabilities and process identity shared by the provider boundaries.
//! See docs/ha/FND-05-provider-rules.md.

use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    num::NonZeroU32,
    process::exit,
    string::FromUtf8Error,
    sync::{LazyLock, OnceLock, atomic::AtomicBool},
    time::Duration,
};

use crate::{
    api::LocalNotificationBus,
    auth::state::SqlAuthenticationStateStore,
    config::{JsonFileConfigStore, ManagedJsonRelease},
    db::{
        DbConnType,
        bootstrap::{InputError, WriterUrl, check_libpq_environment},
    },
    jobs::LocalJobStore,
};

/// What an implementation guarantees, independent of its topology and health.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Capability {
    Durable,
    Shared,
    Conditional,
    Fenced,
    Broadcast,
    Writer,
    Managed,
    PerOperation,
}

/// Identifies this process as bus origin and job owner. It is different after each start.
pub(crate) static INSTANCE_ID: LazyLock<uuid::Uuid> = LazyLock::new(uuid::Uuid::new_v4);

macro_rules! selector {
    ($name:ident, $key:literal, $default:ident, $($variant:ident => $value:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(crate) enum $name {
            $($variant),+
        }

        impl $name {
            const KEY: &'static str = $key;
            const DEFAULT: Self = Self::$default;

            fn parse(input: Option<String>) -> Result<Self, Refusal> {
                match input.as_deref() {
                    None => Ok(Self::DEFAULT),
                    $(Some($value) => Ok(Self::$variant),)+
                    Some(_) => Err(Refusal::config(format!(
                        "{} has an unsupported value, expected {}",
                        $key,
                        [$($value),+].join(", "),
                    ))),
                }
            }

            pub(crate) const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $value),+
                }
            }
        }
    };
}

selector!(ConfigProvider, "VW_PROVIDER_CONFIG", Json, Json => "json", Postgresql => "postgresql");
selector!(BusProvider, "VW_PROVIDER_BUS", Local, Local => "local", Postgresql => "postgresql");
selector!(JobsProvider, "VW_PROVIDER_JOBS", Local, Local => "local", Postgresql => "postgresql");
selector!(
    AvailabilityProvider, "VW_PROVIDER_AVAILABILITY", Standalone,
    Standalone => "standalone", Verified => "verified",
);
selector!(
    Profile, "VW_HA_PROFILE", Standalone,
    Standalone => "standalone", OneSite => "one-site", ActivePassive => "active-passive", ActiveActive => "active-active",
);
selector!(ConfigMode, "VW_HA_CONFIG_MODE", Standalone,
    Standalone => "standalone", Managed => "managed", Distributed => "distributed",
);

const DEPLOYMENT_ID: &str = "VW_HA_DEPLOYMENT_ID";
const SITE_ID: &str = "VW_HA_SITE_ID";
const POLICY_REVISION: &str = "VW_HA_POLICY_REVISION";

const INPUTS: [&str; 9] = [
    ConfigProvider::KEY,
    BusProvider::KEY,
    JobsProvider::KEY,
    AvailabilityProvider::KEY,
    Profile::KEY,
    ConfigMode::KEY,
    DEPLOYMENT_ID,
    SITE_ID,
    POLICY_REVISION,
];

pub(crate) const CONFIG_CONTRACT_VERSION: u16 = 1;
pub(crate) const DATABASE_CONTRACT_VERSION: u16 = 1;
pub(crate) const BUS_CONTRACT_VERSION: u16 = 1;
pub(crate) const JOBS_CONTRACT_VERSION: u16 = 1;
pub(crate) const AUTH_STATE_CONTRACT_VERSION: u16 = 1;
pub(crate) const AVAILABILITY_CONTRACT_VERSION: u16 = 1;

pub(crate) struct Revision(String);

pub(crate) struct Independent {
    pub deployment_id: String,
    pub site_id: String,
    pub policy_revision: Option<Revision>,
    pub database: WriterUrl,
    pub db_attempts: NonZeroU32,
    pub db_timeout: Duration,
}

pub(crate) struct Selection {
    pub profile: Profile,
    pub config_mode: ConfigMode,
    pub config: ConfigProvider,
    pub bus: BusProvider,
    pub jobs: JobsProvider,
    pub availability: AvailabilityProvider,
    pub independent: Option<Independent>,
}

const DEFAULT: Selection = Selection {
    profile: Profile::DEFAULT,
    config_mode: ConfigMode::DEFAULT,
    config: ConfigProvider::DEFAULT,
    bus: BusProvider::DEFAULT,
    jobs: JobsProvider::DEFAULT,
    availability: AvailabilityProvider::DEFAULT,
    independent: None,
};

#[derive(Clone, Debug)]
pub(crate) struct Refusal {
    pub code: i32,
    pub reason: String,
}

impl Refusal {
    /// For an input or a database that has to change before the server can start.
    pub(crate) fn config(reason: impl Into<String>) -> Self {
        Self {
            code: 12,
            reason: reason.into(),
        }
    }

    /// For a dependency that failed, where the next start can succeed.
    pub(crate) fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            code: 1,
            reason: reason.into(),
        }
    }
}

impl From<InputError> for Refusal {
    fn from(error: InputError) -> Self {
        Self::config(format!("database: {error}"))
    }
}

/// Set for a command that only prints or copies something. It loads the config, but never connects to the database of a
/// deployment, let alone migrates it.
pub(crate) static OFFLINE_COMMAND: AtomicBool = AtomicBool::new(false);

static SELECTION: OnceLock<Result<Selection, Refusal>> = OnceLock::new();

/// Rejects process inputs that dotenv could otherwise replace. Report the result after loading dotenv.
pub(crate) fn check_input_encoding() -> Result<(), Refusal> {
    for key in INPUTS {
        for name in [key, &format!("{key}_FILE")] {
            if let Some(value) = env::var_os(name) {
                unicode(name, value)?;
            }
        }
    }
    Ok(())
}

/// Resolve once after dotenv and before configuration assembly or access to any provider.
pub(crate) fn resolve() -> Result<&'static Selection, Refusal> {
    SELECTION
        .get_or_init(|| {
            let selected = Selection::read(read_input)?;
            if selected.independent.is_some() {
                check_libpq_environment(env::vars_os().map(|(name, _)| name))?;
            }
            Ok(selected)
        })
        .as_ref()
        .map_err(Refusal::clone)
}

pub(crate) fn selection() -> &'static Selection {
    SELECTION.get().and_then(|result| result.as_ref().ok()).expect("provider selection must resolve at startup")
}

/// What a managed server runs with, next to its selection.
pub(crate) struct Report {
    /// Identifies the effective shared policy, without its secrets. See docs/ha/CFG-05-provider-selection.md.
    pub policy_fingerprint: String,
    /// The names of the settings that this process takes from its environment
    pub local_settings: Vec<&'static str>,
}

static REPORT: OnceLock<Report> = OnceLock::new();

/// Called once, when the release is active.
pub(crate) fn record(report: Report) {
    assert!(REPORT.set(report).is_ok(), "a release is only activated once");
}

/// None if the server isn't managed.
pub(crate) fn report() -> Option<&'static Report> {
    REPORT.get()
}

/// Logs what a managed server runs with, once it is admitted and before it starts any work.
pub(crate) fn announce() {
    let (Some(report), Some(independent)) = (report(), &selection().independent) else {
        return;
    };
    info!(
        "Managed release {} active: deployment {}, site {}, policy {}, set locally: {}",
        independent.policy_revision.as_ref().map_or("none", Revision::as_str),
        independent.deployment_id,
        independent.site_id,
        report.policy_fingerprint,
        if report.local_settings.is_empty() {
            "nothing".to_owned()
        } else {
            report.local_settings.join(", ")
        },
    );
    warn!("Managed mode isn't qualified for production yet, see REL-01");
}

/// What a message calls a path. On a managed server that is the name of its setting, as an `s3://` path can have
/// credentials.
pub(crate) fn path_label<'a>(setting: &'a str, path: &'a str) -> &'a str {
    if report().is_some() {
        setting
    } else {
        path
    }
}

/// What a message says of an error that can have a path or a credential of a storage service too.
pub(crate) fn error_label(error: &impl std::fmt::Debug) -> String {
    if report().is_some() {
        "The cause isn't shown on a managed server, as it can have a credential.".to_owned()
    } else {
        format!("{error:?}")
    }
}

pub(crate) fn refuse(
    Refusal {
        code,
        reason,
    }: Refusal,
) -> ! {
    // A closed stderr must not turn a configuration refusal into a panic.
    let _written = writeln!(io::stderr(), "Error loading config:\n  {reason}\n");
    exit(code)
}

impl Selection {
    fn read(read: impl Fn(&str) -> Result<Option<String>, Refusal>) -> Result<Self, Refusal> {
        // Collect all input errors before interpreting values. Keep the guard's input order.
        let [config, bus, jobs, availability, profile, mode, deployment, site, revision] = collect_inputs(&read)?;

        let mut selected = Self {
            config: ConfigProvider::parse(config)?,
            bus: BusProvider::parse(bus)?,
            jobs: JobsProvider::parse(jobs)?,
            availability: AvailabilityProvider::parse(availability)?,
            profile: Profile::parse(profile)?,
            config_mode: ConfigMode::parse(mode)?,
            independent: None,
        };
        check_id(DEPLOYMENT_ID, deployment.as_deref())?;
        check_id(SITE_ID, site.as_deref())?;
        let revision = revision.map(Revision::parse).transpose()?;

        match (selected.config_mode, selected.config) {
            (ConfigMode::Managed, ConfigProvider::Postgresql) => {
                return Err(Refusal::config("VW_HA_CONFIG_MODE=managed requires VW_PROVIDER_CONFIG=json"));
            }
            (ConfigMode::Distributed, ConfigProvider::Json) => {
                return Err(Refusal::config("VW_HA_CONFIG_MODE=distributed requires VW_PROVIDER_CONFIG=postgresql"));
            }
            _ => {}
        }

        let Some((key, value)) = selected.independent_trigger() else {
            reject_unused(DEPLOYMENT_ID, deployment.is_some())?;
            reject_unused(SITE_ID, site.is_some())?;
            reject_unused(POLICY_REVISION, revision.is_some())?;
            return Ok(selected);
        };

        let deployment_id = required(deployment, DEPLOYMENT_ID, key, value)?;
        let site_id = required(site, SITE_ID, key, value)?;
        let policy_revision = if selected.config_mode == ConfigMode::Managed {
            Some(required(revision, POLICY_REVISION, ConfigMode::KEY, selected.config_mode.name())?)
        } else {
            reject_unused(POLICY_REVISION, revision.is_some())?;
            None
        };

        selected.check_adapters()?;

        // Only independent bootstrap has an explicit database binding and positive retry budget.
        let database = read("DATABASE_URL")?.ok_or_else(|| Refusal::config("database: DATABASE_URL is required"))?;
        let database = WriterUrl::parse(&database)?;
        let db_attempts = read_positive(&read, "DB_CONNECTION_RETRIES", 15)?;
        let timeout = read_positive(&read, "DATABASE_TIMEOUT", 30)?;
        selected.independent = Some(Independent {
            deployment_id,
            site_id,
            policy_revision,
            database,
            db_attempts,
            db_timeout: Duration::from_secs(u64::from(timeout.get())),
        });
        Ok(selected)
    }

    fn check_adapters(&self) -> Result<(), Refusal> {
        let config = match (self.config, self.config_mode) {
            (ConfigProvider::Json, ConfigMode::Managed) => MANAGED_JSON,
            (ConfigProvider::Json, _) => JSON_FILE,
            (ConfigProvider::Postgresql, _) => Adapter::pending("ConfigStore", self.config.name()),
        };
        let bus = match self.bus {
            BusProvider::Local => LOCAL_BUS,
            BusProvider::Postgresql => Adapter::pending("Bus", self.bus.name()),
        };
        let jobs = match self.jobs {
            JobsProvider::Local => LOCAL_JOBS,
            JobsProvider::Postgresql => Adapter::pending("JobStore", self.jobs.name()),
        };
        let availability = match self.availability {
            AvailabilityProvider::Standalone => STANDALONE_AVAILABILITY,
            AvailabilityProvider::Verified => Adapter::pending("Availability", self.availability.name()),
        };
        let selected = [config, bus, jobs, availability];
        for adapter in selected.into_iter().chain([POSTGRESQL]) {
            if adapter.is_postgresql() && !cfg!(postgresql) {
                return Err(adapter.refusal("requires feature postgresql"));
            }
        }
        for adapter in selected {
            if !adapter.implemented {
                return Err(adapter.refusal("is not implemented"));
            }
        }

        self.check_capabilities(&[config, POSTGRESQL, bus, jobs, SQL_AUTH_STATE, availability])
    }

    fn check_capabilities(&self, adapters: &[Adapter; 6]) -> Result<(), Refusal> {
        use Capability::{Broadcast, Conditional, Durable, Fenced, Managed, PerOperation, Shared, Writer};

        const WRITER: &[Capability] = &[Durable, Shared, Writer];
        let &[config, database, bus, jobs, auth_state, availability] = adapters;
        for extension in [config, bus, jobs].into_iter().filter(Adapter::is_postgresql) {
            if let Some(need) = database.missing(WRITER) {
                return Err(
                    extension.refusal(format!("needs {need:?} from Database, which postgresql does not declare"))
                );
            }
        }

        let ha = self.profile != Profile::Standalone;
        for (adapter, required, extended) in [
            (config, &[Managed][..], self.config_mode != ConfigMode::Standalone || self.config != ConfigProvider::Json),
            (database, WRITER, false),
            (bus, &[Broadcast][..], self.bus != BusProvider::Local),
            (jobs, &[Durable, Shared, Conditional, Fenced][..], self.jobs != JobsProvider::Local),
            (auth_state, &[Durable, Shared, Conditional][..], false),
            (availability, &[PerOperation][..], self.availability != AvailabilityProvider::Standalone),
        ] {
            if (ha || extended)
                && let Some(need) = adapter.missing(required)
            {
                return Err(adapter.refusal(format!("does not declare {need:?}")));
            }
        }
        Ok(())
    }

    fn independent_trigger(&self) -> Option<(&'static str, &'static str)> {
        [
            (Profile::KEY, self.profile.name(), self.profile != DEFAULT.profile),
            (ConfigMode::KEY, self.config_mode.name(), self.config_mode != DEFAULT.config_mode),
            (ConfigProvider::KEY, self.config.name(), self.config != DEFAULT.config),
            (BusProvider::KEY, self.bus.name(), self.bus != DEFAULT.bus),
            (JobsProvider::KEY, self.jobs.name(), self.jobs != DEFAULT.jobs),
            (AvailabilityProvider::KEY, self.availability.name(), self.availability != DEFAULT.availability),
        ]
        .into_iter()
        .find_map(|(key, value, selected)| selected.then_some((key, value)))
    }
}

#[derive(Clone, Copy)]
struct Adapter {
    boundary: &'static str,
    name: &'static str,
    capabilities: &'static [Capability],
    implemented: bool,
}

impl Adapter {
    const fn available(boundary: &'static str, name: &'static str, capabilities: &'static [Capability]) -> Self {
        Self {
            boundary,
            name,
            capabilities,
            implemented: true,
        }
    }

    const fn pending(boundary: &'static str, name: &'static str) -> Self {
        Self {
            implemented: false,
            ..Self::available(boundary, name, &[])
        }
    }

    fn is_postgresql(&self) -> bool {
        self.name == "postgresql"
    }

    fn missing(&self, required: &[Capability]) -> Option<Capability> {
        required.iter().copied().find(|capability| !self.capabilities.contains(capability))
    }

    fn refusal(&self, reason: impl std::fmt::Display) -> Refusal {
        Refusal::config(format!("{} {} {reason}", self.boundary, self.name))
    }
}

const JSON_FILE: Adapter = Adapter::available("ConfigStore", "json", JsonFileConfigStore::CAPABILITIES);
const MANAGED_JSON: Adapter = Adapter::available("ConfigStore", "managed", ManagedJsonRelease::CAPABILITIES);
const POSTGRESQL: Adapter = Adapter::available("Database", "postgresql", DbConnType::CAPABILITIES);
const LOCAL_BUS: Adapter = Adapter::available("Bus", "local", LocalNotificationBus::CAPABILITIES);
const LOCAL_JOBS: Adapter = Adapter::available("JobStore", "local", LocalJobStore::CAPABILITIES);
const SQL_AUTH_STATE: Adapter = Adapter::available("AuthState", "sql", SqlAuthenticationStateStore::CAPABILITIES);
// What a server does without `src/availability.rs`, which only tests compile until AVL-03
const STANDALONE_AVAILABILITY: Adapter = Adapter::available("Availability", "standalone", &[]);

fn collect_inputs(
    read: impl Fn(&str) -> Result<Option<String>, Refusal>,
) -> Result<[Option<String>; INPUTS.len()], Refusal> {
    let mut inputs = [const { None }; INPUTS.len()];
    for (key, value) in INPUTS.into_iter().zip(&mut inputs) {
        *value = read(key)?;
    }
    Ok(inputs)
}

fn check_id(key: &str, value: Option<&str>) -> Result<(), Refusal> {
    if let Some(value) = value {
        let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
        if value.len() > 63
            || !value.bytes().next().is_some_and(alphanumeric)
            || !value.bytes().all(|byte| alphanumeric(byte) || byte == b'-')
        {
            return Err(Refusal::config(format!("{key} must match [a-z0-9][a-z0-9-]{{0,62}}")));
        }
    }
    Ok(())
}

impl Revision {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    fn parse(value: String) -> Result<Self, Refusal> {
        if value.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }) {
            Ok(Self(value))
        } else {
            Err(Refusal::config(format!("{POLICY_REVISION} must be sha256: followed by 64 lowercase hex digits")))
        }
    }
}

fn required<T>(value: Option<T>, key: &str, trigger: &str, setting: &str) -> Result<T, Refusal> {
    value.ok_or_else(|| Refusal::config(format!("{key} is required by {trigger}={setting}")))
}

fn reject_unused(key: &str, present: bool) -> Result<(), Refusal> {
    if present {
        return Err(Refusal::config(format!("{key} is unused by this selection")));
    }
    Ok(())
}

fn read_positive(
    read: impl Fn(&str) -> Result<Option<String>, Refusal>,
    key: &str,
    default: u32,
) -> Result<NonZeroU32, Refusal> {
    let invalid = || Refusal::config(format!("database: {key} must be a positive integer"));
    match read(key)? {
        Some(value) if value.bytes().all(|byte| byte.is_ascii_digit()) => value.parse().map_err(|_| invalid()),
        Some(_) => Err(invalid()),
        // These are the independent-bootstrap equivalents of the defaults in make_config!.
        None => Ok(NonZeroU32::new(default).expect("positive bootstrap default")),
    }
}

/// Whether the environment asks for a server that isn't standalone. While dotenv fails, that is what the process got and what
/// the file has before the error. `resolve` reads the same input later, so this leaves alone what can only be read once.
/// A mode that `resolve` will refuse isn't standalone either.
pub(crate) fn asks_for_managed() -> bool {
    let is_standalone = |mode: String| ConfigMode::parse(Some(mode)).is_ok_and(|mode| mode == ConfigMode::Standalone);
    if let Some(mode) = env::var_os(ConfigMode::KEY) {
        return !mode.into_string().is_ok_and(is_standalone);
    }
    env::var_os(format!("{}_FILE", ConfigMode::KEY)).is_some_and(|path| {
        fs::metadata(&path).is_ok_and(|file| file.is_file())
            && fs::read(path).is_ok_and(|content| !file_value(content).is_ok_and(is_standalone))
    })
}

/// Reads an input from the variable `key` or from the file that `{key}_FILE` names.
/// Unlike `util::get_env_str_value` this doesn't panic, nor does it take a value that isn't Unicode for a missing one.
pub(crate) fn read_input(key: &str) -> Result<Option<String>, Refusal> {
    match read_source(key)? {
        Some((source, value)) if value.is_empty() => Err(Refusal::config(format!("{source} is empty"))),
        input => Ok(input.map(|(_, value)| value)),
    }
}

/// The same for an input that may be empty. Returns the name of the variable that has it too.
pub(crate) fn read_source(key: &str) -> Result<Option<(String, String)>, Refusal> {
    let key_file = format!("{key}_FILE");

    match (env::var_os(key), env::var_os(&key_file)) {
        (None, None) => Ok(None),
        (Some(_), Some(_)) => Err(Refusal::config(format!("{key} and {key_file} are both set"))),
        (Some(value), None) => Ok(Some((key.to_owned(), unicode(key, value)?))),
        (None, Some(path)) => {
            let content = fs::read(unicode(&key_file, path)?)
                .map_err(|e| Refusal::config(format!("{key_file} can't be read: {}", e.kind())))?;
            let value =
                file_value(content).map_err(|_| Refusal::config(format!("{key_file} doesn't contain valid UTF-8")))?;
            Ok(Some((key_file, value)))
        }
    }
}

/// The value that the content of a `_FILE` stands for.
fn file_value(content: Vec<u8>) -> Result<String, FromUtf8Error> {
    String::from_utf8(content).map(|content| content.trim().to_owned())
}

fn unicode(name: &str, value: OsString) -> Result<String, Refusal> {
    value.into_string().map_err(|_| Refusal::config(format!("{name} is not valid Unicode")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIN: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn default_selection() {
        assert!(
            Selection::read(|key| {
                assert!(INPUTS.contains(&key));
                Ok(None)
            })
            .is_ok_and(|selected| is_default(&selected))
        );
    }

    fn is_default(selected: &Selection) -> bool {
        selected.independent_trigger().is_none() && selected.independent.is_none()
    }

    #[test]
    fn resolve_reads_inputs_once() {
        const CHILD: &str = "VW_TEST_RESOLVE_ONCE_CHILD";
        if env::var_os(CHILD).is_some() {
            let initial = resolve().unwrap();
            assert!(is_default(initial));
            dotenvy::from_read("VW_HA_PROFILE=active-active\n".as_bytes()).unwrap();
            assert!(Selection::read(read_input).is_err());
            assert!(std::ptr::eq(resolve().unwrap(), initial));
            assert!(std::ptr::eq(selection(), initial));
            return;
        }

        // Change dotenv inputs only in a child that runs this test alone.
        let mut child = std::process::Command::new(env::current_exe().unwrap());
        for key in INPUTS {
            child.env_remove(key).env_remove(format!("{key}_FILE"));
        }
        let output =
            child.env(CHILD, "1").args(["--exact", "provider::tests::resolve_reads_inputs_once"]).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{:?}", output.stderr);
    }

    #[test]
    fn every_selector_combination() {
        for profile in ["standalone", "one-site", "active-passive", "active-active"] {
            for mode in ["standalone", "managed", "distributed"] {
                for config in ["json", "postgresql"] {
                    for bus in ["local", "postgresql"] {
                        for jobs in ["local", "postgresql"] {
                            for availability in ["standalone", "verified"] {
                                check_combination(profile, mode, config, bus, jobs, availability);
                            }
                        }
                    }
                }
            }
        }
    }

    fn check_combination(profile: &str, mode: &str, config: &str, bus: &str, jobs: &str, availability: &str) {
        let selectors = [config, bus, jobs, availability, profile, mode];
        let independent = selectors != ["json", "local", "local", "standalone", "standalone", "standalone"];
        let inputs = [
            (DEPLOYMENT_ID, independent.then_some("prod-1")),
            (SITE_ID, independent.then_some("site-1")),
            (POLICY_REVISION, (mode == "managed").then_some(PIN)),
            ("DATABASE_URL", independent.then_some("postgresql://user:secret@localhost/vault?sslmode=disable")),
        ];

        let selected = Selection::read(|key| {
            let value = INPUTS[..6].iter().position(|input| *input == key).map(|index| selectors[index]);
            Ok(value
                .or_else(|| inputs.iter().find(|(input, _)| *input == key).and_then(|(_, value)| *value))
                .map(str::to_owned))
        });

        let postgres = [(config, "ConfigStore"), (bus, "Bus"), (jobs, "JobStore")]
            .into_iter()
            .find(|(name, _)| *name == "postgresql");
        let reason = match (mode, config, postgres, availability, profile) {
            ("managed", "postgresql", _, _, _) => {
                Some("VW_HA_CONFIG_MODE=managed requires VW_PROVIDER_CONFIG=json".to_owned())
            }
            ("distributed", "json", _, _, _) => {
                Some("VW_HA_CONFIG_MODE=distributed requires VW_PROVIDER_CONFIG=postgresql".to_owned())
            }
            (_, _, Some((_, boundary)), _, _) => {
                let suffix = if cfg!(postgresql) {
                    "is not implemented"
                } else {
                    "requires feature postgresql"
                };
                Some(format!("{boundary} postgresql {suffix}"))
            }
            _ if independent && !cfg!(postgresql) => Some("Database postgresql requires feature postgresql".to_owned()),
            (_, _, _, "verified", _) => Some("Availability verified is not implemented".to_owned()),
            ("managed", _, _, _, profile) if profile != "standalone" => {
                Some("Database postgresql does not declare Durable".to_owned())
            }
            (_, _, _, _, profile) if profile != "standalone" => {
                Some("ConfigStore json does not declare Managed".to_owned())
            }
            _ => None,
        };

        match reason {
            Some(expected) => {
                let refusal = selected.err().unwrap_or_else(|| panic!("admitted {selectors:?}"));
                assert_eq!((refusal.code, refusal.reason), (12, expected), "{selectors:?}");
            }
            None if mode == "managed" => {
                let boot = selected.unwrap().independent.unwrap();
                assert_eq!(boot.deployment_id, "prod-1");
                assert_eq!(boot.site_id, "site-1");
                assert_eq!(boot.policy_revision.as_ref().map(Revision::as_str), Some(PIN));
                assert_eq!(boot.database.parts().database, "vault");
                assert_eq!(boot.db_attempts.get(), 15);
                assert_eq!(boot.db_timeout, Duration::from_secs(30));
            }
            None => assert!(selected.is_ok_and(|selected| is_default(&selected)), "{selectors:?}"),
        }
    }

    #[test]
    fn capability_declarations() {
        for (adapter, expected) in [
            (JSON_FILE, &[][..]),
            (MANAGED_JSON, &[Capability::Managed][..]),
            (POSTGRESQL, &[]),
            (LOCAL_BUS, &[]),
            (LOCAL_JOBS, &[]),
            (SQL_AUTH_STATE, &[]),
            (STANDALONE_AVAILABILITY, &[]),
        ] {
            assert_eq!(adapter.capabilities, expected, "{}", adapter.boundary);
        }
    }

    const QUALIFIED: [Adapter; 6] = {
        use Capability::{Broadcast, Conditional, Durable, Fenced, PerOperation, Shared, Writer};

        [
            MANAGED_JSON,
            Adapter::available("Database", "postgresql", &[Durable, Shared, Writer]),
            Adapter::available("Bus", "local", &[Broadcast]),
            Adapter::available("JobStore", "local", &[Durable, Shared, Conditional, Fenced]),
            Adapter::available("AuthState", "sql", &[Durable, Shared, Conditional]),
            Adapter::available("Availability", "standalone", &[PerOperation]),
        ]
    };

    #[test]
    fn ha_requires_each_boundary_capability() {
        let selected = Selection {
            profile: Profile::OneSite,
            ..DEFAULT
        };
        assert!(selected.check_capabilities(&QUALIFIED).is_ok());

        for (index, adapter) in QUALIFIED.iter().enumerate() {
            let (omitted, remaining) = adapter.capabilities.split_last().unwrap();
            let mut unqualified = QUALIFIED;
            unqualified[index].capabilities = remaining;
            let refusal = selected.check_capabilities(&unqualified).unwrap_err();
            assert_eq!(refusal.reason, format!("{} {} does not declare {omitted:?}", adapter.boundary, adapter.name));
        }
    }

    #[test]
    fn single_process_extensions_require_their_boundary_capabilities() {
        for (selected, index, name, capability) in [
            (
                Selection {
                    config_mode: ConfigMode::Managed,
                    ..DEFAULT
                },
                0,
                "managed",
                Capability::Managed,
            ),
            (
                Selection {
                    config: ConfigProvider::Postgresql,
                    ..DEFAULT
                },
                0,
                "postgresql",
                Capability::Managed,
            ),
            (
                Selection {
                    bus: BusProvider::Postgresql,
                    ..DEFAULT
                },
                2,
                "postgresql",
                Capability::Broadcast,
            ),
            (
                Selection {
                    jobs: JobsProvider::Postgresql,
                    ..DEFAULT
                },
                3,
                "postgresql",
                Capability::Fenced,
            ),
            (
                Selection {
                    availability: AvailabilityProvider::Verified,
                    ..DEFAULT
                },
                5,
                "verified",
                Capability::PerOperation,
            ),
        ] {
            let mut adapters = QUALIFIED;
            adapters[index].name = name;
            assert!(selected.check_capabilities(&adapters).is_ok());
            let (_, remaining) = adapters[index].capabilities.split_last().unwrap();
            adapters[index].capabilities = remaining;
            let refusal = selected.check_capabilities(&adapters).unwrap_err();
            assert_eq!(refusal.reason, format!("{} {name} does not declare {capability:?}", adapters[index].boundary));
        }
    }

    #[test]
    fn postgresql_extensions_require_a_database_writer_declaration() {
        use Capability::{Durable, Shared};

        for (selected, index) in [
            (
                Selection {
                    config: ConfigProvider::Postgresql,
                    ..DEFAULT
                },
                0,
            ),
            (
                Selection {
                    bus: BusProvider::Postgresql,
                    ..DEFAULT
                },
                2,
            ),
            (
                Selection {
                    jobs: JobsProvider::Postgresql,
                    ..DEFAULT
                },
                3,
            ),
        ] {
            let mut adapters = QUALIFIED;
            adapters[index].name = "postgresql";
            adapters[1].capabilities = &[Durable, Shared];
            let refusal = selected.check_capabilities(&adapters).unwrap_err();
            assert_eq!(
                refusal.reason,
                format!(
                    "{} postgresql needs Writer from Database, which postgresql does not declare",
                    adapters[index].boundary
                )
            );
        }
    }

    #[test]
    fn identity_grammar_bounds() {
        assert!(check_id(SITE_ID, Some("a")).is_ok());
        assert!(check_id(SITE_ID, Some(&"a".repeat(63))).is_ok());
        for invalid in ["a".repeat(64), "Ü".to_owned(), "UPPERCASE".to_owned(), "west_1".to_owned()] {
            assert!(check_id(SITE_ID, Some(&invalid)).is_err());
        }
        assert!(Revision::parse(PIN.to_owned()).is_ok());
        assert!(Revision::parse(format!("{PIN}0")).is_err());
        assert!(Revision::parse(PIN.replace('f', "F")).is_err());
        assert!(Revision::parse(PIN[..PIN.len() - 1].to_owned()).is_err());
        assert!(Revision::parse("sha256:0".to_owned()).is_err());
        assert!(Revision::parse(PIN.replace('f', "g")).is_err());
    }

    #[test]
    fn id_grammar_precedes_mode_store_pair() {
        let result = Selection::read(|key| {
            Ok(match key {
                SITE_ID => Some("west_1".to_owned()),
                "VW_HA_CONFIG_MODE" => Some("distributed".to_owned()),
                "VW_PROVIDER_CONFIG" => Some("json".to_owned()),
                _ => None,
            })
        });
        assert_eq!(result.err().unwrap().reason, "VW_HA_SITE_ID must match [a-z0-9][a-z0-9-]{0,62}");
    }
}
