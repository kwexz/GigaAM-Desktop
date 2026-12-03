use std::{fs, io, path::Path};

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::backup_blocks::{self, INVENTORY_ONLY};

#[derive(Serialize, Deserialize)]
pub(crate) struct Manifest {
    version: u32,
    pub files: Vec<File>,
}

#[cfg(test)]
#[test]
fn captures_one_object_per_file_and_rejects_corrupt_restore() {
    let root = std::env::temp_dir().join(crate::new_id());
    fs::create_dir(&root).unwrap();
    let database = root.join("db");
    rusqlite::Connection::open(&database).unwrap()
        .execute_batch("CREATE TABLE transcriptions (id TEXT, source_path TEXT, audio_path TEXT);").unwrap();
    let image = root.join("image");
    let bytes = vec![42; 2 * 1024 * 1024 + 1];
    fs::write(&image, &bytes).unwrap();
    let manifest = Manifest::capture(vec![
        ("gigaam.sqlite3".into(), database),
        ("images/photo.png".into(), image),
    ], &root).unwrap();
    assert_eq!(manifest.files.len(), 2);
    assert_eq!(manifest.files[1].size, bytes.len() as u64);
    let fetch = |file: &File, target: &Path| {
        let index = usize::from(file.path != "gigaam.sqlite3");
        fs::copy(root.join("files").join(index.to_string()), target)?;
        Ok(())
    };
    let staging = root.join("staging");
    restore(&manifest, &staging, None, fetch, &mut |_, _, _| {}).unwrap();
    assert_eq!(fs::read(staging.join("images/photo.png")).unwrap(), bytes);
    let result = restore(&manifest, &root.join("bad"), None, |file, target| {
        if file.path.starts_with("images/") { fs::write(target, b"corrupt")?; Ok(()) }
        else { fetch(file, target) }
    }, &mut |_, _, _| {});
    assert!(result.unwrap_err().to_string().contains("checksum mismatch"));
    fs::remove_dir_all(root).unwrap();
}

#[derive(Serialize, Deserialize)]
pub(crate) struct File {
    pub path: String,
    pub sha256: String,
    pub size: u64,
}

pub(crate) fn fingerprint(path: &Path) -> Result<(String, u64)> {
    let mut digest = Sha256::new();
    let size = io::copy(&mut fs::File::open(path)?, &mut digest)?;
    Ok((format!("{:x}", digest.finalize()), size))
}

impl File {
    pub fn matches(&self, path: &Path) -> Result<bool> {
        let (sha256, size) = fingerprint(path)?;
        Ok(size == self.size && sha256 == self.sha256)
    }
}

impl Manifest {
    pub fn from_sources(inventory: &[(String, std::path::PathBuf)]) -> Result<Self> {
        let files = inventory.iter().map(|(path, source)| {
            let (sha256, size) = fingerprint(source)?;
            Ok(File { path: path.clone(), sha256, size })
        }).collect::<Result<Vec<_>>>()?;
        let manifest = Self { version: 2, files };
        manifest.validate()?;
        Ok(manifest)
    }

    #[cfg(test)]
    pub fn capture(inventory: Vec<(String, std::path::PathBuf)>, workspace: &Path) -> Result<Self> {
        let payloads = workspace.join("files");
        fs::create_dir(&payloads)?;
        let mut files = Vec::new();
        for (index, (path, source)) in inventory.into_iter().enumerate() {
            let target = payloads.join(index.to_string());
            fs::copy(source, &target)?;
            let (sha256, size) = fingerprint(&target)?;
            files.push(File { path, sha256, size });
        }
        let manifest = Self { version: 2, files };
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.version == 2, "Unsupported whole-file backup version");
        let mut paths = std::collections::HashSet::new();
        for file in &self.files {
            let allowed = matches!(file.path.split('/').collect::<Vec<_>>().as_slice(),
                ["gigaam.sqlite3"] | ["imports" | "images", _] | ["live", _, _]);
            ensure!(allowed && backup_blocks::valid_library_path(&file.path)
                && paths.insert(file.path.to_ascii_lowercase()), "Invalid or duplicate backup path");
            ensure!(file.sha256.len() == 64 && file.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "Invalid file checksum");
        }
        ensure!(self.files.iter().any(|file| file.path == "gigaam.sqlite3"), "Missing library database");
        Ok(())
    }

    pub fn start_progress(&self, progress: &mut impl FnMut(&str, u64, u64)) {
        progress("", 0, self.files.len() as u64 + 1);
        for file in &self.files {
            progress(&file.path, INVENTORY_ONLY, 1);
        }
    }

    /// Reserve one unit per file for verification and one for manifest publication.
    pub fn start_upload_progress(&self, progress: &dyn Fn(&str, u64, u64)) -> Result<u64> {
        let total = self.files.iter().try_fold(1u64, |total, file| {
            total.checked_add(file.size)?.checked_add(1)
        }).ok_or_else(|| anyhow::anyhow!("Backup size exceeds progress counter capacity"))?;
        progress("", 0, total);
        for file in &self.files {
            progress(&file.path, INVENTORY_ONLY, file.size + 1);
        }
        Ok(total)
    }
}

pub(crate) fn restore(
    manifest: &Manifest, staging: &Path, local: Option<&Path>,
    mut fetch: impl FnMut(&File, &Path) -> Result<()>,
    progress: &mut impl FnMut(&str, u64, u64),
) -> Result<u64> {
    manifest.validate()?;
    manifest.start_progress(progress);
    fs::create_dir(staging)?;
    let mut reused = 0u64;
    for file in &manifest.files {
        progress(&file.path, 0, 1);
        let target = staging.join(&file.path);
        fs::create_dir_all(target.parent().unwrap())?;
        let candidate = local.map(|root| root.join(&file.path));
        if let Some(candidate) = candidate.filter(|path| path.is_file()) {
            fs::copy(candidate, &target)?;
            if file.matches(&target)? {
                reused = reused.saturating_add(file.size);
                progress(&file.path, 1, 1);
                continue;
            }
            fs::remove_file(&target)?;
        }
        fetch(file, &target)?;
        ensure!(file.matches(&target)?, "Restored file checksum mismatch: {}", file.path);
        progress(&file.path, 1, 1);
    }
    progress("verify", 0, 1);
    backup_blocks::verify_staged_library(staging, manifest.files.iter().map(|file| file.path.as_str()))?;
    progress("verify", 1, 1);
    Ok(reused)
}
