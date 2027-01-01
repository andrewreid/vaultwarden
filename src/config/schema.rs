//! Field classifications and override admission for managed configuration.
//! See docs/ha/CFG-04-config-classification.md.

use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Scope {
    Bootstrap,
    Shared,
    Site,
    Replica,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Sensitivity {
    Public,
    Secret,
    DerivedSensitive,
}

/// Compatibility projection for the standalone admin form and support output.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LegacyDisplay {
    Plain,
    PrivacyMask,
    Password,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Refresh {
    Live,
    Restart,
    Reinitialize(Component),
    FirstStartOnly,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Component {
    DatabasePool,
    IconClient,
    Logger,
    OidcCache,
    OidcClient,
    PushToken,
    RateLimiters,
    Scheduler,
    Templates,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Consistency {
    MustAgree,
    ShouldAgree,
    Free,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Field {
    pub(crate) name: &'static str,
    pub(crate) scope: Scope,
    pub(crate) sensitivity: Sensitivity,
    pub(crate) legacy_display: LegacyDisplay,
    pub(crate) refresh: Refresh,
    pub(crate) consistency: Consistency,
    pub(crate) editable: bool,
    pub(crate) generated: bool,
}

impl Field {
    pub(crate) fn allows_site_override(&self) -> bool {
        matches!(self.scope, Scope::Site | Scope::Replica) && self.consistency != Consistency::MustAgree
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum OverrideError {
    UnknownField,
    ForbiddenField(&'static str),
}

impl std::fmt::Display for OverrideError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownField => f.write_str("Unknown configuration override field"),
            Self::ForbiddenField(name) => write!(f, "Configuration field `{name}` cannot be overridden locally"),
        }
    }
}

impl std::error::Error for OverrideError {}

pub(super) fn validate_release(policy: &Map<String, Value>) -> Result<(), String> {
    for (key, value) in policy {
        let field = super::FIELD_METADATA.iter().find(|field| field.name == key).ok_or("unknown field")?;
        if field.scope == Scope::Bootstrap {
            return Err(format!("{} is a bootstrap input and can't be part of a release", field.name));
        }
        if field.generated {
            return Err(format!("{} is generated and can't be part of a release", field.name));
        }
        if value.is_null() {
            return Err(format!("{} can't be null in a release", field.name));
        }
    }

    // These Shared defaults depend on the local DATA_FOLDER.
    for path in ["icon_cache_folder", "attachments_folder", "sends_folder", "templates_folder", "rsa_key_filename"] {
        if !policy.contains_key(path) {
            return Err(format!("{path} must be stated in a release"));
        }
    }
    Ok(())
}

/// Validate canonical field names before deserializing into the permissive `ConfigBuilder`.
/// Both local scopes are accepted here. The caller checks the source's specific scope and
/// validates the shared base and the merged settings.
pub(crate) fn apply_site_overrides(
    mut shared: Map<String, Value>,
    overrides: Map<String, Value>,
) -> Result<Map<String, Value>, OverrideError> {
    for key in overrides.keys() {
        let field = super::FIELD_METADATA.iter().find(|field| field.name == key).ok_or(OverrideError::UnknownField)?;
        if !field.allows_site_override() {
            return Err(OverrideError::ForbiddenField(field.name));
        }
    }
    shared.extend(overrides);
    Ok(shared)
}
