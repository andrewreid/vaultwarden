# CFG-02 · Extract the standalone JSON configuration store

CFG-02 requires routing load, save, reset and status through the JSON adapter using OpenDAL. The existing JSON format, paths and admin UI work without a database for config loading. [CFG-02 acceptance criteria](https://github.com/andrewreid/vaultwarden/wiki/HA-Configuration#cfg-02-introduce-configstore-with-jsonfileconfigstore) · [FND-05 contract](FND-05-provider-rules.md#rust-contracts)

```rust
pub(crate) trait ConfigStore: Send + Sync {
    fn load(&self) -> impl Future<Output = Result<(ConfigBuilder, ConfigFileStatus), Error>> + Send;
    fn save(&self, config_json: String) -> impl Future<Output = Result<(), Error>> + Send;
    fn delete(&self) -> impl Future<Output = Result<(), Error>> + Send;
    fn capabilities(&self) -> &'static [Capability];
}
```

`Config` calls the concrete `JsonFileConfigStore`, which declares `&[]`. Load returns the raw saved overrides and status, or the original error. The synchronous diagnostics getter reads the latched status. The save call takes the already-serialized JSON so preparation, validation and activation keep their existing order.

| Moved code | Before (`1b54d2de`) | After |
| --- | --- | --- |
| Parent and file name resolution | [src/config.rs:33](https://github.com/andrewreid/vaultwarden/blob/1b54d2de/src/config.rs#L33) | [src/config/store.rs:32](../../src/config/store.rs#L32) |
| Read, parse, missing-file handling and success notice | [src/config.rs:287](https://github.com/andrewreid/vaultwarden/blob/1b54d2de/src/config.rs#L287) | [src/config/store.rs:44](../../src/config/store.rs#L44) |
| Status type | [src/config.rs:1628](https://github.com/andrewreid/vaultwarden/blob/1b54d2de/src/config.rs#L1628) | [src/config/store.rs:6](../../src/config/store.rs#L6) |
| OpenDAL write and delete | [src/config.rs:1722](https://github.com/andrewreid/vaultwarden/blob/1b54d2de/src/config.rs#L1722), [src/config.rs:1794](https://github.com/andrewreid/vaultwarden/blob/1b54d2de/src/config.rs#L1794) | [src/config/store.rs:64](../../src/config/store.rs#L64), [src/config/store.rs:70](../../src/config/store.rs#L70) |

| Preserved behavior | Evidence |
| --- | --- |
| Dotenv, `DATA_FOLDER`, `CONFIG_FILE`, `_FILE`, bare relative paths, and saved overrides before defaults | [CFG-01 input tests](../../src/config/tests.rs), [S3 configuration tests](../../src/config/tests/s3.rs) |
| The JSON adapter and an in-memory test double share the capability, load, save, overwrite and repeated-delete checks. | [Shared `ConfigStore` contract suite](../../src/config/tests/store.rs) |
| Missing directories stay absent on load. Invalid JSON and storage errors keep their original error mapping and startup fallback. | `json_file_load_handles_missing_valid_and_malformed_files`, `json_file_storage_errors_keep_the_opendal_source`, `config_file_parse_errors_fall_back_to_env_and_defaults`, [S3 configuration tests](../../src/config/tests/s3.rs) |
| Pretty JSON bytes, editable fields, validation before activation, reset to the original environment snapshot, and latched diagnostics | `admin_save_and_reset_keep_the_existing_json_format`, `admin_save_drops_non_editable_values_from_hand_written_config`, `admin_save_replaces_malformed_file_and_recovers_status` |
| Local writes truncate in place with the existing permissions and no backup file. | `local_save_overwrites_in_place_with_existing_permissions` |
| Save activates memory before the write. Reset deletes first. A failed write leaves the new live settings in effect and a failed delete leaves live settings as they were. | Fixture `failed_save_changes_live_config_without_persisting` at [29627905](https://github.com/andrewreid/vaultwarden/blob/29627905/src/config/tests/admin.rs#L252). [CFG-03 changed the failed save](CFG-03-config-manager.md#failed-and-concurrent-changes). [S3 configuration tests](../../src/config/tests/s3.rs) |
| Successful save and reset refresh rendered web CSS. | `successful_save_refreshes_cached_web_css`, `successful_reset_refreshes_cached_web_css` |
| Successful saved-config startup notice includes the full configured path. | [`startup_prints_the_configured_saved_config_path`](../../src/config/tests.rs), confirmed against pre-extraction behavior |
| Guard order, legacy exit behavior and the malformed-file startup transcript | [Provider startup fixtures](../../tests/provider_startup.rs), [standalone baseline](../../tools/standalone-baseline/) |

## Compatibility follow-ups

[CFG-03](CFG-03-config-manager.md) has since settled its three items below.

- CFG-03 owns concurrent saves and failed-write behavior. Overlapping admin saves to the same local file can return HTTP 400 with `writer got too little data` and leave invalid JSON on disk. The compatibility review reproduced invalid files with 40 saves at a concurrency of eight on both sides of the extraction. The next startup ignores the invalid file and falls back to environment and defaults.
- CFG-03 owns save-side CSS timing. Save invalidates CSS after a successful write. The existing save fixture verifies the refreshed result after save and leaves the ordering relative to the write unpinned.
- CFG-03 owns status reporting. The store reports load status. `Config` sets `Loaded` before a save writes and sets `NotFound` after a reset deletes the file.
- CFG-07 owns conditional revisions and will change the store signatures to carry a revision and support compare-and-swap. The current interface carries neither.

CFG-03 owns configuration assembly in `ConfigManager`, immutable snapshots and the separate failed-write fix. CFG-04 owns field classification. CFG-05 owns provider selection, startup wiring and managed releases. [Later configuration packages](https://github.com/andrewreid/vaultwarden/wiki/HA-Configuration#cfg-03-separate-configmanager-from-persistence)
