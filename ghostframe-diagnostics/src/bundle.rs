// SPDX-License-Identifier: MIT OR Apache-2.0
//! Diagnostics bundle manifest and writers.

use crate::runtime::CaptureStatus;
use flate2::Compression;
use flate2::GzBuilder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// One payload file recorded in a bundle manifest.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FileInfo {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// The `manifest.json` of a diagnostics bundle.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub schema_version: u32,
    pub tool_version: String,
    pub created_at_ms: u64,
    pub capture: CaptureStatus,
    pub sources: Vec<String>,
    pub files: Vec<FileInfo>,
    pub notes: Vec<String>,
}

/// A complete diagnostics bundle held in memory until written out.
#[derive(Clone, Debug)]
pub struct Bundle {
    pub manifest: Manifest,
    pub files: BTreeMap<String, Vec<u8>>,
}

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

const PRIVATE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;

impl Bundle {
    /// Create an empty bundle with schema version 1.
    pub fn new(tool_version: impl Into<String>, now_ms: u64, capture: CaptureStatus) -> Self {
        Self {
            manifest: Manifest {
                schema_version: 1,
                tool_version: tool_version.into(),
                created_at_ms: now_ms,
                capture,
                sources: Vec::new(),
                files: Vec::new(),
                notes: Vec::new(),
            },
            files: BTreeMap::new(),
        }
    }

    /// Add or replace a payload file. Manifest hashes are computed when the
    /// bundle is written.
    pub fn add(&mut self, path: impl Into<String>, bytes: Vec<u8>) {
        self.files.insert(path.into(), bytes);
    }

    /// Write `manifest.json` and every payload file under `dir`.
    ///
    /// Output is private by default: `dir`, its subdirectories and every
    /// member file are created 0700/0600 so another local user cannot read the
    /// diagnostics without the operator explicitly sharing them.
    pub fn write_dir(&self, dir: &Path) -> io::Result<()> {
        self.validate_files()?;
        create_private_dirs(dir)?;
        ensure_private_dir(dir)?;
        let manifest = self.manifest_for_write();
        let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(json_to_io)?;
        atomic_write_with(&dir.join("manifest.json"), PRIVATE_FILE_MODE, |file| {
            file.write_all(&manifest_bytes)?;
            file.write_all(b"\n")
        })?;
        for (path, bytes) in &self.files {
            if let Some(parent) = Path::new(path).parent()
                && !parent.as_os_str().is_empty()
            {
                let mut current = dir.to_path_buf();
                for component in parent.components() {
                    current.push(component);
                    create_private_dirs(&current)?;
                    ensure_private_dir(&current)?;
                }
            }
            atomic_write_with(&dir.join(path), PRIVATE_FILE_MODE, |file| {
                file.write_all(bytes)
            })?;
        }
        Ok(())
    }

    /// Write the bundle as a deterministic gzip-compressed tar archive with
    /// `manifest.json` as the first entry.
    pub fn write_tar_gz(&self, path: &Path) -> io::Result<()> {
        self.validate_files()?;
        let manifest = self.manifest_for_write();
        let manifest_bytes = serde_json::to_vec(&manifest).map_err(json_to_io)?;
        atomic_write_with(path, PRIVATE_FILE_MODE, |file| {
            let gz = GzBuilder::new()
                .mtime(0)
                .operating_system(3)
                .write(file, Compression::default());
            let mut archive = tar::Builder::new(gz);
            append_tar_entry(&mut archive, "manifest.json", &manifest_bytes)?;
            for (entry_path, bytes) in &self.files {
                append_tar_entry(&mut archive, entry_path, bytes)?;
            }
            let gz = archive.into_inner()?;
            gz.finish()?;
            Ok(())
        })
    }

    fn manifest_for_write(&self) -> Manifest {
        let mut manifest = self.manifest.clone();
        manifest.files = self
            .files
            .iter()
            .map(|(path, bytes)| FileInfo {
                path: path.clone(),
                size: bytes.len() as u64,
                sha256: hex::encode(Sha256::digest(bytes)),
            })
            .collect();
        manifest
    }

    fn validate_files(&self) -> io::Result<()> {
        for path in self.files.keys() {
            validate_entry_path(path)?;
        }
        Ok(())
    }
}

fn validate_entry_path(path: &str) -> io::Result<()> {
    if path.is_empty() || path == "manifest.json" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid bundle entry path",
        ));
    }
    let parsed = Path::new(path);
    if parsed.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bundle entry path must be relative",
        ));
    }
    for component in parsed.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bundle entry path must not traverse directories",
            ));
        }
    }
    Ok(())
}

fn append_tar_entry<W: Write>(
    archive: &mut tar::Builder<W>,
    path: &str,
    bytes: &[u8],
) -> io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(PRIVATE_FILE_MODE);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_size(bytes.len() as u64);
    archive.append_data(&mut header, path, bytes)
}

fn create_private_dirs(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    let mut current = PathBuf::new();
    for component in dir.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is not a directory", current.display()),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut builder = fs::DirBuilder::new();
                builder.mode(PRIVATE_DIR_MODE);
                match builder.create(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        let meta = fs::symlink_metadata(&current)?;
                        if !meta.file_type().is_dir() {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("{} is not a directory", current.display()),
                            ));
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory", dir.display()),
        ));
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(PRIVATE_DIR_MODE))
}

fn atomic_write_with<F>(path: &Path, mode: u32, write: F) -> io::Result<()>
where
    F: FnOnce(&mut File) -> io::Result<()>,
{
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    create_private_dirs(parent)?;
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let tmp = parent.join(format!(
        ".{}.tmp.{}.{}",
        file_name.to_string_lossy(),
        std::process::id(),
        NEXT_TMP.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    let result = write(&mut file).and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = result {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

fn json_to_io(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{CaptureStatus, Mode};
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let p = PathBuf::from("/tmp").join(format!(
                "ghostframe-bundle-test-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(bytes))
    }

    fn capture_status(mode: Mode) -> CaptureStatus {
        CaptureStatus {
            mode,
            window_start_ms: if mode == Mode::Capture {
                Some(1000)
            } else {
                None
            },
            window_end_ms: if mode == Mode::Capture {
                Some(61_000)
            } else {
                None
            },
            generation: 3,
        }
    }

    fn sample_bundle(mode: Mode) -> Bundle {
        let mut b = Bundle::new("0.1.0-test", 1_700_000_000_000, capture_status(mode));
        b.manifest.sources = vec!["server".into(), "client".into()];
        b.manifest.notes = vec!["synthetic fixture".into()];
        b.add("logs/server.jsonl", b"{\"hello\":\"world\"}\n".to_vec());
        b.add("metrics/metrics.jsonl", b"metric2\nmetric1\n".to_vec());
        b.add("nested/dir/data.bin", vec![0, 1, 2, 3, 255]);
        b
    }

    #[test]
    fn manifest_json_shape_and_mode_names() {
        for (mode, name) in [(Mode::Capture, "capture"), (Mode::Off, "off")] {
            let b = sample_bundle(mode);
            let value = serde_json::to_value(&b.manifest).unwrap();
            assert_eq!(value["schema_version"], 1);
            assert_eq!(value["tool_version"], "0.1.0-test");
            assert_eq!(value["created_at_ms"], 1_700_000_000_000u64);
            assert_eq!(value["capture"]["mode"], name);
            assert_eq!(value["sources"][0], "server");
            assert_eq!(value["notes"][0], "synthetic fixture");
            for key in [
                "schema_version",
                "tool_version",
                "created_at_ms",
                "capture",
                "sources",
                "files",
                "notes",
            ] {
                assert!(value.get(key).is_some(), "missing manifest key {key}");
            }
            let back: Manifest = serde_json::from_value(value).unwrap();
            assert_eq!(back, b.manifest);
        }
    }

    #[test]
    fn known_sha256_vector_and_hex() {
        let mut b = Bundle::new("t", 0, capture_status(Mode::Off));
        b.add("abc.txt", b"abc".to_vec());
        let manifest = b.manifest_for_write();
        assert_eq!(
            manifest.files[0].sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(manifest.files[0].size, 3);
    }

    #[test]
    fn write_dir_writes_manifest_and_files_and_hashes() {
        let tmp = TempDir::new();
        let out = tmp.path().join("bundle");
        let b = sample_bundle(Mode::Capture);
        b.write_dir(&out).unwrap();

        let manifest_bytes = fs::read(out.join("manifest.json")).unwrap();
        let manifest: Manifest = serde_json::from_slice(&manifest_bytes).unwrap();
        assert_eq!(manifest.schema_version, 1);
        assert_eq!(manifest.tool_version, "0.1.0-test");
        assert_eq!(manifest.created_at_ms, 1_700_000_000_000);
        assert_eq!(manifest.capture, capture_status(Mode::Capture));
        assert_eq!(manifest.sources, vec!["server", "client"]);
        assert_eq!(manifest.notes, vec!["synthetic fixture"]);
        assert_eq!(
            manifest
                .files
                .iter()
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>(),
            vec![
                "logs/server.jsonl",
                "metrics/metrics.jsonl",
                "nested/dir/data.bin"
            ]
        );
        for file in &manifest.files {
            let bytes = fs::read(out.join(&file.path)).unwrap();
            assert_eq!(file.size, bytes.len() as u64);
            assert_eq!(file.sha256, sha256_hex(&bytes));
            assert_eq!(file.sha256, sha256_hex(&b.files[&file.path]));
        }
        assert_eq!(
            fs::read(out.join("nested/dir/data.bin")).unwrap(),
            vec![0, 1, 2, 3, 255]
        );
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&out), 0o700);
        assert_eq!(mode(&out.join("logs")), 0o700);
        assert_eq!(mode(&out.join("metrics")), 0o700);
        assert_eq!(mode(&out.join("nested")), 0o700);
        assert_eq!(mode(&out.join("nested/dir")), 0o700);
        for file in [
            "manifest.json",
            "logs/server.jsonl",
            "metrics/metrics.jsonl",
            "nested/dir/data.bin",
        ] {
            assert_eq!(mode(&out.join(file)), 0o600, "{file}");
        }
        // No temporary files left behind.
        let mut leftovers = Vec::new();
        collect_entries(&out, &mut leftovers);
        for p in leftovers {
            let name = p.file_name().unwrap().to_string_lossy();
            assert!(!name.contains(".tmp"), "leftover {p:?}");
        }
    }

    fn collect_entries(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_entries(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    #[test]
    fn write_tar_gz_round_trips_and_is_deterministic() {
        let tmp = TempDir::new();
        let p1 = tmp.path().join("bundle1.tar.gz");
        let p2 = tmp.path().join("bundle2.tar.gz");
        let b = sample_bundle(Mode::Off);
        b.write_tar_gz(&p1).unwrap();
        b.write_tar_gz(&p2).unwrap();
        assert_eq!(fs::read(&p1).unwrap(), fs::read(&p2).unwrap());

        let file = File::open(&p1).unwrap();
        let gz = flate2::read::GzDecoder::new(file);
        let mut ar = tar::Archive::new(gz);
        let mut names = Vec::new();
        let mut contents = BTreeMap::new();
        for entry in ar.entries().unwrap() {
            let mut entry = entry.unwrap();
            assert_eq!(entry.header().mode().unwrap() & 0o777, 0o600);
            let name = entry.path().unwrap().to_string_lossy().into_owned();
            let mut data = Vec::new();
            entry.read_to_end(&mut data).unwrap();
            names.push(name.clone());
            contents.insert(name, data);
        }
        assert_eq!(names[0], "manifest.json");
        assert_eq!(
            &names[1..],
            &[
                "logs/server.jsonl",
                "metrics/metrics.jsonl",
                "nested/dir/data.bin"
            ]
        );
        let manifest: Manifest = serde_json::from_slice(&contents["manifest.json"]).unwrap();
        assert_eq!(manifest.capture.mode, Mode::Off);
        for file in &manifest.files {
            let bytes = &contents[&file.path];
            assert_eq!(file.size, bytes.len() as u64);
            assert_eq!(file.sha256, sha256_hex(bytes));
        }
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
        assert_eq!(
            fs::symlink_metadata(&p1).unwrap().permissions().mode() & 0o777,
            0o600,
            "archive output is private"
        );
    }

    #[test]
    fn fresh_bundle_has_expected_defaults_and_rejects_bad_paths() {
        let b = Bundle::new(String::from("v"), 42, capture_status(Mode::Off));
        assert_eq!(b.manifest.schema_version, 1);
        assert_eq!(b.manifest.tool_version, "v");
        assert_eq!(b.manifest.created_at_ms, 42);
        assert!(b.manifest.sources.is_empty());
        assert!(b.manifest.files.is_empty());
        assert!(b.manifest.notes.is_empty());
        assert!(b.files.is_empty());

        let tmp = TempDir::new();
        let missing_parent = tmp.path().join("missing/child.tar.gz");
        sample_bundle(Mode::Off)
            .write_tar_gz(&missing_parent)
            .unwrap();
        assert!(missing_parent.exists());

        let mut bad = Bundle::new("v", 0, capture_status(Mode::Off));
        bad.add("../escape", b"x".to_vec());
        let err = bad.write_dir(&tmp.path().join("bad")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let mut bad = Bundle::new("v", 0, capture_status(Mode::Off));
        bad.add("/absolute", b"x".to_vec());
        assert!(bad.write_tar_gz(&tmp.path().join("bad.tar.gz")).is_err());
        let mut bad = Bundle::new("v", 0, capture_status(Mode::Off));
        bad.add("manifest.json", b"x".to_vec());
        assert!(bad.write_dir(&tmp.path().join("bad2")).is_err());
    }
}
