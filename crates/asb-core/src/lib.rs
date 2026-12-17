pub mod os_tune;
pub mod vault;

pub use os_tune::{apply_game_mode_tuning, boost_descendant_processes, HardwareTuneReport};
pub use vault::{
    create_hardlink_snapshot, dedupe_download_path, resolve_download_dir,
    resolve_portable_data_root, restore_latest_snapshot, SnapshotReport,
};
