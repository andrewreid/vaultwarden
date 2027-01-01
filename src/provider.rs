//! Capabilities, the process identity and the startup guard shared by the provider boundaries.
//! See docs/ha/FND-05-provider-rules.md.

use std::{env, ffi::OsString, fs, sync::LazyLock};

/// What an implementation guarantees, independent of its topology and health.
#[allow(dead_code, reason = "pending provider integration")]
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
#[allow(dead_code, reason = "pending provider integration")]
pub(crate) static INSTANCE_ID: LazyLock<uuid::Uuid> = LazyLock::new(uuid::Uuid::new_v4);

/// The provider and HA inputs, each with the only value that a standalone server accepts, if any.
const STANDALONE_INPUTS: [(&str, Option<&str>); 9] = [
    ("VW_PROVIDER_CONFIG", Some("json")),
    ("VW_PROVIDER_BUS", Some("local")),
    ("VW_PROVIDER_JOBS", Some("local")),
    ("VW_PROVIDER_AVAILABILITY", Some("standalone")),
    ("VW_HA_PROFILE", Some("standalone")),
    ("VW_HA_CONFIG_MODE", Some("standalone")),
    ("VW_HA_DEPLOYMENT_ID", None),
    ("VW_HA_SITE_ID", None),
    ("VW_HA_POLICY_REVISION", None),
];

/// Rejects inputs of the process that aren't valid Unicode.
/// This has to run before the dotenv file is loaded, which replaces such a value if it has the variable as well.
pub(crate) fn check_input_encoding() -> Result<(), String> {
    for (key, _) in STANDALONE_INPUTS {
        for name in [key, &format!("{key}_FILE")] {
            if let Some(value) = env::var_os(name) {
                unicode(name, value)?;
            }
        }
    }
    Ok(())
}

/// Rejects every request for something else than a standalone server, as nothing implements it yet.
/// The dotenv file has to be loaded. An error names the input, but never contains its value.
pub(crate) fn check_standalone_inputs() -> Result<(), String> {
    for (key, accepted) in STANDALONE_INPUTS {
        let Some(value) = read_input(key)? else {
            continue;
        };
        match accepted {
            Some(accepted) if value == accepted => {}
            Some(accepted) => return Err(format!("{key} has an unsupported value, only `{accepted}` is supported")),
            None => return Err(format!("{key} is not supported by a standalone server")),
        }
    }
    Ok(())
}

/// Reads an input from the variable `key` or from the file that `{key}_FILE` names.
/// Unlike `util::get_env_str_value` this doesn't panic, nor does it take a value that isn't Unicode for a missing one.
fn read_input(key: &str) -> Result<Option<String>, String> {
    let key_file = format!("{key}_FILE");

    let (source, value) = match (env::var_os(key), env::var_os(&key_file)) {
        (None, None) => return Ok(None),
        (Some(_), Some(_)) => return Err(format!("{key} and {key_file} are both set")),
        (Some(value), None) => (key, unicode(key, value)?),
        (None, Some(path)) => {
            let content =
                fs::read(unicode(&key_file, path)?).map_err(|e| format!("{key_file} can't be read: {}", e.kind()))?;
            let content = String::from_utf8(content).map_err(|_| format!("{key_file} doesn't contain valid UTF-8"))?;
            (key_file.as_str(), content.trim().to_owned())
        }
    };

    if value.is_empty() {
        return Err(format!("{source} is empty"));
    }
    Ok(Some(value))
}

fn unicode(name: &str, value: OsString) -> Result<String, String> {
    value.into_string().map_err(|_| format!("{name} is not valid Unicode"))
}
