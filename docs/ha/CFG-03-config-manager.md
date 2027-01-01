# CFG-03 · Separate ConfigManager from persistence

CFG-03 requires the existing builder, validation and getters to work with an immutable effective snapshot, verified against JSON and an in-memory test double. [CFG-03 acceptance criteria](https://github.com/andrewreid/vaultwarden/wiki/HA-Configuration#cfg-03-separate-configmanager-from-persistence) · [CFG-02 store](CFG-02-config-store.md) · [FND-05 contract](FND-05-provider-rules.md#rust-contracts)

## Responsibilities

| Part | Owns |
| --- | --- |
| [`ConfigStore`](../../src/config/store.rs) | Load, save and delete of the saved settings. It reports the outcome of a single load and remembers nothing. |
| [`ConfigManager<S: ConfigStore>`](../../src/config/manager.rs) | The startup environment, assembly with the existing builder, validation, activation, and the status and overrides that belong to the active settings. |
| [`Config`](../../src/config.rs) | The `CONFIG` getters, admin JSON, removal of values that admins can't edit, templates, CSS invalidation and the Rocket shutdown handle. It uses the concrete `ConfigManager<JsonFileConfigStore>`. |

| Manager API | Contract |
| --- | --- |
| `load(env, store, location)` | Merge the saved settings over `env`, validate and activate. If the store returns an error, print the existing notice with `location` and continue without saved settings. |
| `active()` | The current `Arc<EffectiveConfig>`. |
| `environment()` | The settings without anything saved, which the admin page shows as defaults. |
| `save(saved, refresh)` | Validate and replace all saved settings. Call `refresh` after they are stored and active. |
| `reset(refresh)` | Delete the saved settings and return to the startup environment. Call `refresh` after that. |

`refresh` is where `Config` invalidates the rendered CSS. The manager doesn't depend on the web code.

## Snapshots

`EffectiveConfig` holds the built settings, the names of the overridden environment variables and the status. Nothing changes a snapshot after activation. A save or reset builds the next one aside and swaps the `Arc` in a single assignment, so a reader gets the old or the new snapshot with its own overrides and status. A snapshot that a reader still holds stays as it was.

Each `CONFIG` getter reads the snapshot that is active at that moment, as before. Code that calls several getters can still see a save in between. `prepare_json`, `get_support_json` and `mail_enabled` use one snapshot each.

Templates and the shutdown handle were in the same lock as the settings, but no save or reset ever changed them. They are now plain members of `Config`.

## Status

The manager is the only owner of the reported status, as part of the snapshot. It says what the saved settings **of the active snapshot** were based on, not what the store contains now.

| Event | Status |
| --- | --- |
| Load | `Loaded` or `NotFound` as the store reports it, `Error` if the store returns an error |
| Save | `Loaded` |
| Reset | `NotFound` |

## Evidence

| Behavior | Evidence |
| --- | --- |
| Assembly, validation before any change, activation, `refresh` after the change is stored and active, status, overrides, load failure and recovery, for both stores | `in_memory_config_manager_contract`, `json_file_config_manager_contract` in the [manager suite](../../src/config/tests/manager.rs) |
| Readers on other threads see whole snapshots only | `readers_only_see_whole_snapshots` |
| JSON format, precedence, startup output, guard order, exit codes and the admin operations | The CFG-01 and CFG-02 tests, startup fixtures and baseline expectations, all unchanged |
