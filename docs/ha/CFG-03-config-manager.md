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
| `save(saved, refresh)` | Validate and replace all saved settings. Call `refresh` after they are stored and active. On an error the active snapshot stays. |
| `reset(refresh)` | Delete the saved settings and return to the startup environment. Call `refresh` after that. On an error the active snapshot stays. |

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
| Failed save or reset | Unchanged |

## Evidence

| Behavior | Evidence |
| --- | --- |
| Assembly, validation before any change, activation, `refresh` after the change is stored and active, status, overrides, load failure and recovery, for both stores | `in_memory_config_manager_contract`, `json_file_config_manager_contract` in the [manager suite](../../src/config/tests/manager.rs) |
| Readers on other threads see whole snapshots only | `readers_only_see_whole_snapshots` |
| JSON format, precedence, startup output, guard order, exit codes and the admin operations | The CFG-01 and CFG-02 tests, startup fixtures and baseline expectations. The extraction commit passes all of them unchanged. |
| Settings are stored before they are active, and a failed save or reset changes nothing, for both stores | `*_changes_are_stored_before_they_are_active`, `*_failed_changes_keep_the_active_snapshot` |
| Concurrent changes reach the store one at a time, and the last one stored is the active one, for both stores | `*_concurrent_changes_reach_the_store_one_at_a_time` |
| The next change only continues after the one before it is active, for both stores | `*_next_change_waits_for_activation` |
| 40 overlapping saves leave one complete JSON document with the active settings | `overlapping_saves_leave_the_active_settings_in_the_json_file` |
| Response, settings page, status and overrides after a failed save or reset | `admin_sees_the_error_and_the_active_settings_after_a_failed_save`, `failed_save_and_reset_keep_the_active_config`, `bare_relative_config_file_loads_as_missing_and_rejects_save`, the [S3 tests](../../src/config/tests/s3.rs) |
| CSS requests during the write get the old styles, those after the save the new ones | `save_keeps_settings_and_cached_web_css_until_the_file_is_written` |

## Failed and concurrent changes

**This is the one intentional behavior change of CFG-03**, in a commit of its own. A save used to activate the new settings before it wrote them. They stayed active after a failed write, until the next start silently returned to the old ones. Now a save validates, writes, activates and then invalidates the CSS. A reset deletes, activates and then invalidates the CSS, as before.

| After a failed save, an admin sees | Before | Now |
| --- | --- | --- |
| Response | HTTP 400, `Unable to save config: …` with the storage error | The same |
| Settings page, which reloads after the message | The settings that weren't saved | The settings from before the save |
| Diagnostics | Status `Loaded` and the overrides of the settings that weren't saved | The status and overrides from before the save |
| Server | Uses the settings that weren't saved | Uses the settings from before the save |
| Web CSS | Cache kept. It no longer matched the active settings. | Cache kept. It matches the active settings. |

A failed reset already left the active settings alone. The response and the page after it are the same as before. While a save is being written, requests still get the previous settings.

Saves and resets now also wait for each other. Each holds the `changes` mutex from before it reaches the store until its settings are active. Validation comes first and doesn't need it, as it depends only on the request and the startup environment.

Overlapping saves used to truncate and write the same file at once. In 20 bursts of 40 saves, 8 at a time, against debug builds on macOS:

| Build | Bursts that left invalid JSON | Bursts that left other settings than the active ones | Saves that got HTTP 400 |
| --- | --- | --- | --- |
| `main` at `29627905` | 7 of 20 | 1 of 20 | 760 of 800 |
| CFG-03 | 0 of 20 | 0 of 20 | 0 of 800 |

### Cancellation and ambiguous outcomes

An error or a cancelled change **doesn't prove that nothing was stored**. If the future of a save or reset is dropped after the store has committed it but before the store has said so, the previous snapshot stays active, the CSS stays cached and the mutex is free again. A fresh load already sees the new settings, or that they are gone. The same applies if the response of an S3 request is lost. Another successful save or reset makes the store and the snapshot agree again, and so does a restart. `*_cancelled_changes_can_be_stored_without_being_active` pins this for both stores.

Rocket 0.5 runs a handler to its end when the client disconnects, so this takes a shutdown or the end of the process.

### Exception to the FND-05 lock rule

[FND-05](FND-05-provider-rules.md#rust-contracts) allows no config locks across an await. The `changes` mutex is held across the store's I/O. **The HA campaign orchestrator granted this as an exception for standalone admin changes**, because:

- The mutex is fair (FIFO) and gives the write or delete and the activation one order. Checking a version alone would still let an older write overwrite the file.
- The getters use a separate lock, which is only held to copy or replace an `Arc`. Startup and shutdown don't take the mutex.

A slow write delays the admin changes after it, and can use up Rocket's grace period at shutdown.

The exception doesn't cover the PostgreSQL store. CFG-06 and CFG-07 have to:

- Bound the time to get a connection, for each statement and for the whole change.
- Define how an ambiguous commit is resolved before another change is admitted.
- Order publication with a durable conditional revision.
- Test a stalled writer, cancellation and shutdown.

## Unchanged

- The JSON format, paths, permissions and the write itself, which truncates the file in place without a backup.
- A reset doesn't validate. If only a saved value made up for an invalid environment, the reset activates that environment and the next start fails.
- The last save wins. An admin isn't told that somebody else saved in between.
- A CSS request that started to render before a change can still cache its result after the invalidation.

## What is left to others

| Gap | Owner |
| --- | --- |
| A write that is interrupted or runs out of space can leave the local file empty or incomplete. The active settings and status stay, but the next start ignores the file. Only another successful save repairs it. This was so before CFG-03: a file size limit of 8 MiB leaves invalid JSON with both builds. | A follow-up for the standalone JSON store, see [below](#follow-up-atomic-writes-of-the-json-file). CFG-06 and CFG-07 use transactions, CFG-05 immutable releases. |
| An ambiguous outcome is neither detected nor resolved. The next start can load settings that the admin was told had failed. | CFG-07, with revisions |
| The mutex orders the changes of one process. Two processes with the same file can still overlap. | CFG-07, with conditional publication and explicit conflicts. It adds the revision to the store and the snapshot. |
| A failed load continues without saved settings, in `ConfigManager::load`. | CFG-05. Managed and distributed modes have to fail instead. |
| Which settings are shared, and which are only read at startup | CFG-04 |
| Selection of the store, and blocking `save` and `reset` for managed releases | CFG-05 |
| Activation across replicas. `refresh` runs in this process only. | CFG-08 and CFG-09 |

### Follow-up: atomic writes of the JSON file

Replacing the file with a complete one would close the gap of an interrupted write. Before that, such a change has to cover what the write in place does today:

- A `config.json` that is a symbolic link. The write updates the file it points to. A rename would replace the link.
- A bind mount of the single file, which can't always be replaced.
- The existing permissions of the file.
