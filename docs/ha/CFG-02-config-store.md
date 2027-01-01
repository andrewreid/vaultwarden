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
| Read, parse, missing-file handling and success notice | [src/config.rs:287](https://github.com/andrewreid/vaultwarden/blob/1b54d2de/src/config.rs#L287) | [src/config/store.rs:48](../../src/config/store.rs#L48) |
| Status type | [src/config.rs:1628](https://github.com/andrewreid/vaultwarden/blob/1b54d2de/src/config.rs#L1628) | [src/config/store.rs:6](../../src/config/store.rs#L6) |
| OpenDAL write and delete | [src/config.rs:1722](https://github.com/andrewreid/vaultwarden/blob/1b54d2de/src/config.rs#L1722), [src/config.rs:1794](https://github.com/andrewreid/vaultwarden/blob/1b54d2de/src/config.rs#L1794) | [src/config/store.rs:68](../../src/config/store.rs#L68), [src/config/store.rs:74](../../src/config/store.rs#L74) |

| Preserved behavior | Evidence |
| --- | --- |
| Dotenv, `DATA_FOLDER`, `CONFIG_FILE`, `_FILE`, bare relative paths, and saved overrides before defaults | [CFG-01 input tests](../../src/config/tests.rs), [S3 configuration tests](../../src/config/tests/s3.rs) |
| Missing directories stay absent on load. Invalid JSON and storage errors keep their original error mapping and startup fallback. | `json_file_config_store_contract`, `config_file_parse_errors_fall_back_to_env_and_defaults`, [S3 configuration tests](../../src/config/tests/s3.rs), [startup fixtures](../../tests/provider_startup.rs) |
| Pretty JSON bytes, editable fields, validation before activation, reset to the original environment snapshot, and latched diagnostics | `admin_save_and_reset_keep_the_existing_json_format`, `admin_save_drops_non_editable_values_from_hand_written_config`, `admin_save_replaces_malformed_file_and_recovers_status` |
| Local writes truncate in place with the existing permissions and no backup file. | `local_save_overwrites_in_place_with_existing_permissions` |
| Save activates memory before the write. Reset deletes first. A failed write leaves the new live settings in effect and a failed delete leaves live settings as they were. | `failed_save_changes_live_config_without_persisting`, [S3 configuration tests](../../src/config/tests/s3.rs) |
| Successful save and reset refresh rendered web CSS. | `successful_save_refreshes_cached_web_css`, `successful_reset_refreshes_cached_web_css` |
| Startup output, guard order and legacy exit behavior | [Startup fixtures](../../tests/provider_startup.rs), [standalone baseline](../../tools/standalone-baseline/) |

CFG-03 owns configuration assembly in `ConfigManager`, immutable snapshots and the separate failed-write fix. CFG-04 owns field classification. CFG-05 owns provider selection, startup wiring and managed releases. [Later configuration packages](https://github.com/andrewreid/vaultwarden/wiki/HA-Configuration#cfg-03-separate-configmanager-from-persistence)
