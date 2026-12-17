use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

const PERSISTENT_DIRS: &[&str] = &[
    "IndexedDB",
    "Local Storage",
    "File System",
    "Storage",
    "Session Storage",
];

#[derive(Debug, Clone)]
pub struct SnapshotReport {
    pub snapshot_dir: PathBuf,
    pub hardlinked_files: usize,
    pub copied_files: usize,
    pub elapsed_ms: f64,
}

/// Resolves ASB's portable data root (`<exe_dir>/data` when writable,
/// falling back to `%LOCALAPPDATA%/ASB/data` only if the install dir is read-only).
pub fn resolve_portable_data_root(exe_dir: &Path, custom_dir: Option<&Path>) -> (PathBuf, bool) {
    if let Some(custom) = custom_dir {
        let _ = fs::create_dir_all(custom);
        return (custom.to_path_buf(), true);
    }

    let portable = exe_dir.join("data");
    if is_dir_writable(&portable) {
        return (portable, true);
    }

    let fallback = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("ASB")
        .join("data");
    let _ = fs::create_dir_all(&fallback);
    (fallback, false)
}

fn is_dir_writable(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(".asb_write_probe");
    if fs::write(&probe, b"ok").is_ok() {
        let _ = fs::remove_file(&probe);
        true
    } else {
        false
    }
}

/// Resolves the default download directory (`%USERPROFILE%\Downloads` unless overridden).
pub fn resolve_download_dir(custom_dir: Option<&Path>) -> PathBuf {
    if let Some(c) = custom_dir {
        let _ = fs::create_dir_all(c);
        return c.to_path_buf();
    }
    let dir = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Downloads");
    let _ = fs::create_dir_all(&dir);
    dir
}

/// Sanitizes a suggested download filename and auto-numbers collisions (`foo (1).png`).
pub fn dedupe_download_path(dir: &Path, suggested: &Path) -> PathBuf {
    let raw_name = suggested
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("download.bin");
    let clean: String = raw_name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    let clean_name = if clean.trim().is_empty() {
        "download.bin".to_string()
    } else {
        clean
    };

    let candidate = dir.join(&clean_name);
    if !candidate.exists() {
        return candidate;
    }

    let p = Path::new(&clean_name);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let ext = p.extension().and_then(|s| s.to_str());

    for n in 1..10_000u32 {
        let next_name = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let next = dir.join(next_name);
        if !next.exists() {
            return next;
        }
    }
    dir.join(format!(
        "{stem}_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    ))
}

/// Returns true if a file inside Chromium's IndexedDB/LevelDB storage is immutable
/// once written and therefore safe to NTFS-hardlink for zero-cost point-in-time snapshots.
fn is_immutable_storage_file(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if ext.eq_ignore_ascii_case("ldb") || ext.eq_ignore_ascii_case("sst") {
            return true;
        }
    }
    // Chromium stores immutable IndexedDB binary blobs under `*.indexeddb.blob/...`
    path.ancestors().any(|a| {
        a.file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.ends_with(".indexeddb.blob"))
            .unwrap_or(false)
    })
}

fn format_utc_stamp(secs: u64) -> String {
    // Civil date conversion from Unix epoch seconds (Howard Hinnant algorithm)
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;

    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };

    format!("{year:04}{m:02}{d:02}_{hh:02}{mm:02}{ss:02}")
}

/// Creates a sub-second rolling snapshot of IndexedDB, OPFS, and LocalStorage using
/// NTFS hardlinks for immutable LevelDB `.ldb`/`.blob` files and clean copies for
/// mutable metadata files. Retains the `max_keep` most recent snapshots.
pub fn create_hardlink_snapshot(
    profile_dir: &Path,
    snapshots_dir: &Path,
    max_keep: usize,
) -> Option<SnapshotReport> {
    let t0 = Instant::now();
    let default_dir = profile_dir.join("EBWebView").join("Default");
    if !default_dir.exists() {
        return None;
    }

    // Verify at least one persistent directory has actual files before rotating snapshots.
    let mut existing_dirs = Vec::new();
    for &sub in PERSISTENT_DIRS {
        let p = default_dir.join(sub);
        if p.is_dir() && dir_has_any_file(&p) {
            existing_dirs.push((sub, p));
        }
    }
    if existing_dirs.is_empty() {
        return None;
    }

    if fs::create_dir_all(snapshots_dir).is_err() {
        return None;
    }

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let snap_name = format!("snap_{}", format_utc_stamp(now_secs));
    let snap_dir = snapshots_dir.join(&snap_name);
    if fs::create_dir_all(&snap_dir).is_err() {
        return None;
    }

    let mut hardlinked = 0usize;
    let mut copied = 0usize;

    for (sub, src_sub) in existing_dirs {
        let dst_sub = snap_dir.join(sub);
        snapshot_tree(&src_sub, &dst_sub, &mut hardlinked, &mut copied);
    }

    if hardlinked == 0 && copied == 0 {
        let _ = fs::remove_dir_all(&snap_dir);
        return None;
    }

    prune_old_snapshots(snapshots_dir, max_keep.max(1));

    let report = SnapshotReport {
        snapshot_dir: snap_dir,
        hardlinked_files: hardlinked,
        copied_files: copied,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    };
    info!(
        dir = %report.snapshot_dir.display(),
        hardlinked = report.hardlinked_files,
        copied = report.copied_files,
        elapsed_ms = report.elapsed_ms,
        "ASB Vault snapshot completed"
    );
    Some(report)
}

fn dir_has_any_file(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            if p.file_name().and_then(|n| n.to_str()) != Some("LOCK") {
                return true;
            }
        } else if p.is_dir() && dir_has_any_file(&p) {
            return true;
        }
    }
    false
}

fn snapshot_tree(src: &Path, dst: &Path, hardlinked: &mut usize, copied: &mut usize) {
    let Ok(entries) = fs::read_dir(src) else {
        return;
    };
    if fs::create_dir_all(dst).is_err() {
        return;
    }
    for entry in entries.flatten() {
        let src_path = entry.path();
        let name = entry.file_name();
        if name == "LOCK" {
            continue;
        }
        let dst_path = dst.join(&name);
        if src_path.is_dir() {
            snapshot_tree(&src_path, &dst_path, hardlinked, copied);
        } else if src_path.is_file() {
            if is_immutable_storage_file(&src_path) && fs::hard_link(&src_path, &dst_path).is_ok() {
                *hardlinked += 1;
            } else if fs::copy(&src_path, &dst_path).is_ok() {
                *copied += 1;
            }
        }
    }
}

fn prune_old_snapshots(snapshots_dir: &Path, max_keep: usize) {
    let Ok(entries) = fs::read_dir(snapshots_dir) else {
        return;
    };
    let mut snaps: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("snap_"))
                    .unwrap_or(false)
        })
        .collect();
    snaps.sort();
    while snaps.len() > max_keep {
        let oldest = snaps.remove(0);
        if let Err(e) = fs::remove_dir_all(&oldest) {
            warn!(dir = %oldest.display(), err = %e, "Failed to prune old snapshot");
        }
    }
}

/// Restores the most recent vault snapshot back into `Profile/EBWebView/Default/`.
/// Moves any existing folders into `Default/__before_restore` first so nothing is lost.
pub fn restore_latest_snapshot(profile_dir: &Path, snapshots_dir: &Path) -> Result<PathBuf, String> {
    let entries = fs::read_dir(snapshots_dir)
        .map_err(|e| format!("Snapshots directory not found ({}): {e}", snapshots_dir.display()))?;
    let mut snaps: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("snap_"))
                    .unwrap_or(false)
        })
        .collect();
    snaps.sort();
    let latest = snaps
        .pop()
        .ok_or_else(|| "No snapshots available to restore".to_string())?;

    let default_dir = profile_dir.join("EBWebView").join("Default");
    fs::create_dir_all(&default_dir).map_err(|e| e.to_string())?;
    let backup_prev = default_dir.join("__before_restore");
    let _ = fs::remove_dir_all(&backup_prev);

    for &sub in PERSISTENT_DIRS {
        let snap_sub = latest.join(sub);
        if !snap_sub.is_dir() {
            continue;
        }
        let target_sub = default_dir.join(sub);
        if target_sub.exists() {
            let _ = fs::create_dir_all(&backup_prev);
            let _ = fs::rename(&target_sub, backup_prev.join(sub));
        }
        let mut c = 0;
        // Copy cleanly on restore so active DB writes never mutate snapshot files
        copy_tree_deep(&snap_sub, &target_sub, &mut c);
    }

    Ok(latest)
}

fn copy_tree_deep(src: &Path, dst: &Path, copied: &mut usize) {
    let Ok(entries) = fs::read_dir(src) else {
        return;
    };
    if fs::create_dir_all(dst).is_err() {
        return;
    }
    for entry in entries.flatten() {
        let sp = entry.path();
        let dp = dst.join(entry.file_name());
        if sp.is_dir() {
            copy_tree_deep(&sp, &dp, copied);
        } else if sp.is_file() && fs::copy(&sp, &dp).is_ok() {
            *copied += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardlink_snapshot_and_restore_work() {
        let base = std::env::temp_dir().join(format!("asb_vault_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let profile = base.join("Profile");
        let snaps = base.join("snapshots");
        let idb = profile
            .join("EBWebView")
            .join("Default")
            .join("IndexedDB")
            .join("https_risuai.net_0.indexeddb.leveldb");
        let blobs = profile
            .join("EBWebView")
            .join("Default")
            .join("IndexedDB")
            .join("https_risuai.net_0.indexeddb.blob")
            .join("1")
            .join("00");
        fs::create_dir_all(&idb).unwrap();
        fs::create_dir_all(&blobs).unwrap();
        fs::write(idb.join("000005.ldb"), b"immutable sstable bytes").unwrap();
        fs::write(idb.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
        fs::write(blobs.join("1"), b"fake character asset blob").unwrap();

        let report = create_hardlink_snapshot(&profile, &snaps, 5).expect("snapshot created");
        assert_eq!(report.hardlinked_files, 2); // 000005.ldb + blob/1
        assert_eq!(report.copied_files, 1); // CURRENT

        // Simulate catastrophic IndexedDB wipe!
        fs::remove_dir_all(profile.join("EBWebView").join("Default").join("IndexedDB")).unwrap();
        assert!(!idb.exists());

        // Restore from latest snapshot!
        let restored = restore_latest_snapshot(&profile, &snaps).expect("restore succeeded");
        assert!(restored.exists());
        assert_eq!(
            fs::read(idb.join("000005.ldb")).unwrap(),
            b"immutable sstable bytes"
        );
        assert_eq!(
            fs::read(blobs.join("1")).unwrap(),
            b"fake character asset blob"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn dedupe_download_handles_collisions() {
        let base = std::env::temp_dir().join(format!("asb_dl_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let p1 = dedupe_download_path(&base, Path::new("bot.charx"));
        assert_eq!(p1.file_name().unwrap(), "bot.charx");
        fs::write(&p1, b"1").unwrap();
        let p2 = dedupe_download_path(&base, Path::new("bot.charx"));
        assert_eq!(p2.file_name().unwrap(), "bot (1).charx");
        let _ = fs::remove_dir_all(&base);
    }
}
