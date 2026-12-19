use crate::config::PreserveRules;
use crate::core::events::CoreError;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const BUFFER_SIZE: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotArchiveStats {
    pub size_bytes: u64,
    pub sha256: String,
}

pub fn atomic_rename(from: &Path, to: &Path) -> Result<(), CoreError> {
    let delays_ms = [50u64, 150, 300];
    let mut attempt = 0usize;

    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if attempt < delays_ms.len() && is_transient_rename_error(&err) => {
                thread::sleep(Duration::from_millis(delays_ms[attempt]));
                attempt += 1;
            }
            Err(err) => {
                return Err(CoreError::new(
                    "Could not complete safe file write.",
                    format!("atomic_rename {} -> {} failed: {err}", from.display(), to.display()),
                ));
            }
        }
    }
}

fn is_transient_rename_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
        || matches!(err.raw_os_error(), Some(5) | Some(32))
}

pub fn write_bytes_atomic(path: &Path, bytes: &[u8], what: &str) -> Result<(), CoreError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| {
                CoreError::new(
                    format!("Could not save {what}."),
                    format!("create_dir_all {}: {e}", parent.display()),
                )
            })?;
        }
    }

    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp_path = PathBuf::from(tmp_os);

    let write_res = (|| -> Result<(), CoreError> {
        let mut file = File::create(&tmp_path).map_err(|e| {
            CoreError::new(
                format!("Could not save {what}."),
                format!("create {}: {e}", tmp_path.display()),
            )
        })?;
        file.write_all(bytes).map_err(|e| {
            CoreError::new(
                format!("Could not save {what}."),
                format!("write {}: {e}", tmp_path.display()),
            )
        })?;
        file.sync_all().map_err(|e| {
            CoreError::new(
                format!("Could not save {what}."),
                format!("sync_all {}: {e}", tmp_path.display()),
            )
        })?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = atomic_rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

pub fn write_json_atomic<T: Serialize>(
    path: &Path,
    value: &T,
    what: &str,
) -> Result<(), CoreError> {
    let json = serde_json::to_string_pretty(value).map_err(|e| {
        CoreError::new(
            format!("Could not save {what}."),
            format!("serde_json::to_string_pretty: {e}"),
        )
    })?;
    write_bytes_atomic(path, json.as_bytes(), what)
}

pub fn sha256_file(path: &Path) -> Result<String, CoreError> {
    let file = File::open(path).map_err(|e| {
        CoreError::new(
            "Could not open the file to verify its integrity.",
            format!("sha256_file open {}: {e}", path.display()),
        )
    })?;
    let mut reader = BufReader::with_capacity(BUFFER_SIZE, file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; BUFFER_SIZE];

    loop {
        let n = reader.read(&mut buf).map_err(|e| {
            CoreError::new(
                "Error reading the file during SHA-256 verification.",
                format!("sha256_file read {}: {e}", path.display()),
            )
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }

    Ok(hex_lower(&hasher.finalize()))
}

pub fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn extract_zip_to_staging(
    zip_path: &Path,
    staging_dir: &Path,
    cancel_flag: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<PathBuf, CoreError> {
    let file = File::open(zip_path).map_err(|e| {
        CoreError::new(
            "Could not open the ZIP package for extraction.",
            format!("extract open {}: {e}", zip_path.display()),
        )
    })?;
    let mut archive = ZipArchive::new(file).map_err(|e| {
        CoreError::new(
            "The ZIP package is corrupted or invalid.",
            format!("ZipArchive::new {}: {e}", zip_path.display()),
        )
    })?;

    fs::create_dir_all(staging_dir).map_err(|e| {
        CoreError::new(
            "Could not create the temporary extraction folder.",
            format!("create_dir_all {}: {e}", staging_dir.display()),
        )
    })?;

    let mut total_bytes: u64 = 0;
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            if !entry.is_dir() {
                total_bytes = total_bytes.saturating_add(entry.size());
            }
        }
    }

    let mut extracted_bytes: u64 = 0;
    let mut buf = vec![0u8; BUFFER_SIZE];

    for i in 0..archive.len() {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(CoreError::cancelled());
        }

        let mut entry = archive.by_index(i).map_err(|e| {
            CoreError::new(
                "Error reading an entry from the ZIP package.",
                format!("zip by_index({i}): {e}"),
            )
        })?;

        let rel_path = entry.enclosed_name().ok_or_else(|| {
            CoreError::new(
                "The ZIP package contains an unsafe path and was rejected.",
                format!("Zip-slip detected in entry: {}", entry.name().unwrap_or_default()),
            )
        })?;

        let out_path = staging_dir.join(&rel_path);

        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|e| {
                CoreError::new(
                    "Could not create a folder during extraction.",
                    format!("create_dir_all {}: {e}", out_path.display()),
                )
            })?;
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CoreError::new(
                    "Could not prepare the destination extraction folder.",
                    format!("create_dir_all {}: {e}", parent.display()),
                )
            })?;
        }

        let mut out_file = File::create(&out_path).map_err(|e| {
            CoreError::new(
                "Could not write an extracted file.",
                format!("create {}: {e}", out_path.display()),
            )
        })?;

        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err(CoreError::cancelled());
            }
            let n = entry.read(&mut buf).map_err(|e| {
                CoreError::new(
                    "Error decompressing a file from the package.",
                    format!("zip read {}: {e}", entry.name().unwrap_or_default()),
                )
            })?;
            if n == 0 {
                break;
            }
            out_file.write_all(&buf[..n]).map_err(|e| {
                CoreError::new(
                    "Error writing an extracted file to disk.",
                    format!("write {}: {e}", out_path.display()),
                )
            })?;
            extracted_bytes = extracted_bytes.saturating_add(n as u64);
            on_progress(extracted_bytes, Some(total_bytes));
        }
    }

    on_progress(extracted_bytes, Some(total_bytes));
    unwrap_single_root_dir(staging_dir)
}

fn unwrap_single_root_dir(staging_dir: &Path) -> Result<PathBuf, CoreError> {
    let entries: Vec<PathBuf> = fs::read_dir(staging_dir)
        .map_err(|e| {
            CoreError::new(
                "Could not inspect the extraction folder.",
                format!("read_dir {}: {e}", staging_dir.display()),
            )
        })?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();

    if entries.len() == 1 && entries[0].is_dir() {
        Ok(entries[0].clone())
    } else {
        Ok(staging_dir.to_path_buf())
    }
}

pub fn create_snapshot_zip(
    source_dir: &Path,
    dest_zip: &Path,
    preserve: &PreserveRules,
    cancel_flag: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<SnapshotArchiveStats, CoreError> {
    if let Some(parent) = dest_zip.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            CoreError::new(
                "Could not create the backups folder.",
                format!("create_dir_all {}: {e}", parent.display()),
            )
        })?;
    }

    let tmp_zip = PathBuf::from(format!("{}.tmp", dest_zip.display()));
    let result = create_snapshot_zip_inner(
        source_dir,
        &tmp_zip,
        preserve,
        cancel_flag,
        on_progress,
    );

    let (size_bytes, sha256) = match result {
        Ok(stats) => stats,
        Err(err) => {
            let _ = fs::remove_file(&tmp_zip);
            return Err(err);
        }
    };

    if let Err(err) = atomic_rename(&tmp_zip, dest_zip) {
        let _ = fs::remove_file(&tmp_zip);
        return Err(err);
    }

    Ok(SnapshotArchiveStats { size_bytes, sha256 })
}

fn create_snapshot_zip_inner(
    source_dir: &Path,
    tmp_zip: &Path,
    preserve: &PreserveRules,
    cancel_flag: &AtomicBool,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(u64, String), CoreError> {
    let mut entries = Vec::new();
    let mut total_bytes: u64 = 0;
    collect_packable_entries(source_dir, source_dir, preserve, true, &mut entries, &mut total_bytes)?;

    let file = File::create(tmp_zip).map_err(|e| {
        CoreError::new(
            "Could not create the temporary backup file.",
            format!("create {}: {e}", tmp_zip.display()),
        )
    })?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Zstd);

    let mut processed_bytes: u64 = 0;
    let mut buf = vec![0u8; BUFFER_SIZE];

    for (abs_path, rel_path, is_dir) in entries {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(CoreError::cancelled());
        }

        let zip_name = rel_path.to_string_lossy().replace('\\', "/");
        if is_dir {
            zip.add_directory(zip_name, options).map_err(|e| {
                CoreError::new(
                    "Error adding folder to the backup.",
                    format!("zip add_directory: {e}"),
                )
            })?;
            continue;
        }

        zip.start_file(zip_name, options).map_err(|e| {
            CoreError::new(
                "Error adding file to the backup.",
                format!("zip start_file: {e}"),
            )
        })?;

        let mut src = File::open(&abs_path).map_err(|e| {
            CoreError::new(
                "Could not read a file during backup.",
                format!("open {}: {e}", abs_path.display()),
            )
        })?;

        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err(CoreError::cancelled());
            }
            let n = src.read(&mut buf).map_err(|e| {
                CoreError::new(
                    "Error reading a file during backup.",
                    format!("read {}: {e}", abs_path.display()),
                )
            })?;
            if n == 0 {
                break;
            }
            zip.write_all(&buf[..n]).map_err(|e| {
                CoreError::new(
                    "Error compressing the backup.",
                    format!("zip write_all: {e}"),
                )
            })?;
            processed_bytes = processed_bytes.saturating_add(n as u64);
            on_progress(processed_bytes, Some(total_bytes));
        }
    }

    let file = zip.finish().map_err(|e| {
        CoreError::new(
            "Could not finalize the backup file.",
            format!("zip finish: {e}"),
        )
    })?;
    file.sync_all().map_err(|e| {
        CoreError::new(
            "Could not sync the backup to disk.",
            format!("sync_all {}: {e}", tmp_zip.display()),
        )
    })?;
    drop(file);

    on_progress(processed_bytes, Some(total_bytes));

    let size_bytes = fs::metadata(tmp_zip)
        .map_err(|e| {
            CoreError::new(
                "Could not read the size of the generated backup.",
                format!("metadata {}: {e}", tmp_zip.display()),
            )
        })?
        .len();
    let sha256 = sha256_file(tmp_zip)?;

    Ok((size_bytes, sha256))
}

fn collect_packable_entries(
    base_dir: &Path,
    current_dir: &Path,
    preserve: &PreserveRules,
    is_root: bool,
    out: &mut Vec<(PathBuf, PathBuf, bool)>,
    total_bytes: &mut u64,
) -> Result<(), CoreError> {
    let read_dir = fs::read_dir(current_dir).map_err(|e| {
        CoreError::new(
            "Could not scan the folder to create the backup.",
            format!("read_dir {}: {e}", current_dir.display()),
        )
    })?;

    for entry_res in read_dir {
        let entry = entry_res.map_err(|e| {
            CoreError::new(
                "Error listing files for the backup.",
                format!("read_dir entry: {e}"),
            )
        })?;
        let path = entry.path();
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();

        if is_root && preserve.contains(&name_str) {
            continue;
        }

        let rel_path = path
            .strip_prefix(base_dir)
            .map_err(|e| {
                CoreError::new(
                    "Internal path error while backing up.",
                    format!("strip_prefix: {e}"),
                )
            })?
            .to_path_buf();

        let meta = entry.metadata().map_err(|e| {
            CoreError::new(
                "Could not read metadata during backup.",
                format!("metadata {}: {e}", path.display()),
            )
        })?;

        if meta.is_dir() {
            out.push((path.clone(), rel_path, true));
            collect_packable_entries(base_dir, &path, preserve, false, out, total_bytes)?;
        } else if meta.is_file() {
            *total_bytes = total_bytes.saturating_add(meta.len());
            out.push((path, rel_path, false));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{create_snapshot_zip, extract_zip_to_staging, sha256_file};
    use crate::config::PreserveRules;
    use std::fs::{self, File};
    use std::io::Write;
    use std::sync::atomic::AtomicBool;
    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    #[test]
    fn extracts_zip_and_unwraps_single_root_directory() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("pkg.zip");
        let staging = dir.path().join("staging");

        let file = File::create(&zip_path).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        zip.add_directory("vectorcraft-1.0/", opts).unwrap();
        zip.start_file("vectorcraft-1.0/VectorCraft.exe", opts).unwrap();
        zip.write_all(b"binary-content").unwrap();
        zip.finish().unwrap();

        let cancel = AtomicBool::new(false);
        let content_root = extract_zip_to_staging(&zip_path, &staging, &cancel, &mut |_, _| {}).unwrap();
        assert_eq!(content_root, staging.join("vectorcraft-1.0"));
        assert!(content_root.join("VectorCraft.exe").is_file());
    }

    #[test]
    fn rejects_zip_slip_entries() {
        let dir = TempDir::new().unwrap();
        let zip_path = dir.path().join("evil.zip");
        let staging = dir.path().join("staging");

        let file = File::create(&zip_path).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        zip.start_file("../evil.txt", opts).unwrap();
        zip.write_all(b"boom").unwrap();
        zip.finish().unwrap();

        let cancel = AtomicBool::new(false);
        let err = extract_zip_to_staging(&zip_path, &staging, &cancel, &mut |_, _| {}).unwrap_err();
        assert!(!err.root_modified);
        assert!(err.user_message.contains("unsafe"));
    }

    #[test]
    fn packs_zstd_snapshot_excluding_preserved_and_cleans_tmp_on_cancel() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("root");
        fs::create_dir_all(root.join("VectorCraftData")).unwrap();
        fs::create_dir_all(root.join("backups")).unwrap();
        fs::write(root.join("VectorCraft.exe"), b"app-bytes").unwrap();
        fs::write(root.join("vc-updater.exe"), b"updater").unwrap();
        fs::write(root.join("VectorCraftData/ui.json"), b"{}").unwrap();

        let dest_zip = dir.path().join("out/snap.zip");
        let cancel = AtomicBool::new(false);
        let stats = create_snapshot_zip(&root, &dest_zip, &PreserveRules::for_tests(), &cancel, &mut |_, _| {}).unwrap();
        assert!(dest_zip.is_file());
        assert_eq!(stats.sha256, sha256_file(&dest_zip).unwrap());

        let extracted = dir.path().join("extracted");
        let content_root = extract_zip_to_staging(&dest_zip, &extracted, &cancel, &mut |_, _| {}).unwrap();
        assert!(content_root.join("VectorCraft.exe").is_file());
        assert!(!content_root.join("VectorCraftData").exists());
        assert!(!content_root.join("backups").exists());
        assert!(!content_root.join("vc-updater.exe").exists());

        let cancel_now = AtomicBool::new(true);
        let cancelled_zip = dir.path().join("out/cancelled.zip");
        let err = create_snapshot_zip(&root, &cancelled_zip, &PreserveRules::for_tests(), &cancel_now, &mut |_, _| {})
            .unwrap_err();
        assert!(err.cancelled);
        assert!(!cancelled_zip.exists());
        assert!(!dir.path().join("out/cancelled.zip.tmp").exists());
    }

    #[test]
    fn write_json_and_bytes_atomic_creates_parents_and_cleans_tmp_on_error() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("nested/dir/state.json");
        let payload = serde_json::json!({ "ok": true });
        super::write_json_atomic(&target, &payload, "the state").unwrap();
        assert!(target.is_file());
        assert!(!dir.path().join("nested/dir/state.json.tmp").exists());
        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
        assert_eq!(parsed, payload);

        let dir_target = dir.path().join("existing_dir");
        fs::create_dir_all(&dir_target).unwrap();
        let err = super::write_bytes_atomic(&dir_target, b"abc", "the file").unwrap_err();
        assert!(!err.user_message.is_empty());
        assert!(!dir.path().join("existing_dir.tmp").exists());

        let blocker = dir.path().join("file_blocker");
        fs::write(&blocker, b"x").unwrap();
        let err = super::write_bytes_atomic(&blocker.join("child.txt"), b"abc", "the profile")
            .unwrap_err();
        assert_eq!(err.user_message, "Could not save the profile.");
    }
}
