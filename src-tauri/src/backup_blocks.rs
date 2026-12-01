//! Prototype for comparing fixed-size backup blocks without loading files into memory.
use sha2::{Digest, Sha256};
use std::{io::{self, Read, Write}, path::{Path, PathBuf}};
use serde::{Deserialize, Serialize};

pub const BLOCK_SIZE: usize = 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub struct FileManifest {
    pub version: u32,
    pub size: u64,
    pub blocks: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LibraryManifest {
    pub version: u32,
    pub files: Vec<LibraryFile>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LibraryFile {
    pub path: String,
    pub contents: FileManifest,
}

/// Select authoritative audio without silently omitting missing sources.
pub fn recording_audio_files(root: &Path, records: &[crate::domain::Transcription]) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let mut result = Vec::new();
    for record in records {
        anyhow::ensure!(!record.id.is_empty() && record.id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'), "invalid recording id");
        let directory = root.join("live").join(&record.id);
        let mut tracks = Vec::new();
        if directory.is_dir() {
            for entry in std::fs::read_dir(&directory)? {
                let entry = entry?;
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let track = path.file_stem().and_then(|stem| stem.to_str()).is_some_and(|stem| {
                    matches!(stem, "microphone" | "system") || stem.starts_with("microphone-") || stem.starts_with("system-")
                });
                if entry.file_type()?.is_file() && (crate::live::is_track_manifest(&name) || (track && matches!(path.extension().and_then(|v| v.to_str()), Some("wav" | "flac" | "mp3" | "ogg")))) {
                    anyhow::ensure!(valid_library_path(&name), "invalid archive name");
                    tracks.push((format!("live/{}/{name}", record.id), path));
                }
            }
            tracks.sort_by(|a, b| a.0.cmp(&b.0));
        }
        if tracks.iter().any(|(name, _)| !crate::live::is_track_manifest(name.rsplit('/').next().unwrap_or(name))) {
            let mixed = record.audio_path.as_deref().map(PathBuf::from).filter(|path| {
                path.parent() == Some(directory.as_path()) && crate::live::is_mixed_archive(path) && path.is_file()
            }).or_else(|| {
                let stem = crate::live::mixed_archive_stem(tracks.iter().map(|(_, path)| path.as_path()), record.created_ms);
                ["ogg", "flac", "wav", "mp3"].into_iter()
                    .flat_map(|extension| [directory.join(format!("{stem}.{extension}")), directory.join(format!("mixed.{extension}"))])
                    .find(|path| path.is_file())
            });
            if let Some(path) = mixed {
                let name = path.file_name().unwrap().to_string_lossy();
                tracks.push((format!("live/{}/{name}", record.id), path.clone()));
            }
            result.extend(tracks);
            continue;
        }
        let path = record.audio_path.as_deref().filter(|p| !p.is_empty()).unwrap_or(&record.source_path);
        if path.is_empty() { continue; }
        let source = PathBuf::from(path);
        anyhow::ensure!(source.is_file(), "recording audio unavailable: {}", record.id);
        let extension = source.extension().and_then(|v| v.to_str()).filter(|v| v.len() <= 10 && v.bytes().all(|b| b.is_ascii_alphanumeric())).unwrap_or("audio");
        result.push((format!("imports/{}.{}", record.id, extension.to_ascii_lowercase()), source));
    }
    Ok(result)
}

pub(crate) fn valid_library_path(path: &str) -> bool {
    !path.is_empty() && path.len() <= 1024 && path.split('/').all(|part| {
        let stem = part.split('.').next().unwrap_or_default().to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ["COM", "LPT"].into_iter().any(|prefix| stem.strip_prefix(prefix).is_some_and(|suffix| matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")));
        !reserved && !part.is_empty() && part != "." && part != ".." && !part.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
            && !part.ends_with([' ', '.']) && !part.chars().any(char::is_control)
    })
}

/// Build a manifest from explicit library paths, including externally located media.
pub fn store_library(files: &[(&str, &Path)], blocks: &Path) -> anyhow::Result<LibraryManifest> {
    let mut names = std::collections::HashSet::new();
    let mut manifest = Vec::with_capacity(files.len());
    for (name, source) in files {
        anyhow::ensure!(valid_library_path(name) && names.insert(name.to_ascii_lowercase()), "invalid or duplicate library path");
        manifest.push(LibraryFile { path: (*name).to_owned(), contents: store_file(source, blocks)? });
    }
    Ok(LibraryManifest { version: 1, files: manifest })
}

/// Populate an exclusively created staging directory, leaving a failed attempt for inspection.
pub fn restore_library(manifest: &LibraryManifest, blocks: &Path, destination: &Path, local: Option<&Path>) -> anyhow::Result<u64> {
    restore_library_with_fetch(manifest, blocks, destination, local, |_, _| Ok(()), &mut |_, _, _| {})
}

fn restore_library_with_fetch(manifest: &LibraryManifest, blocks: &Path, destination: &Path, local: Option<&Path>, mut fetch: impl FnMut(&str, usize) -> anyhow::Result<()>, progress: &mut impl FnMut(&str, u64, u64)) -> anyhow::Result<u64> {
    anyhow::ensure!(manifest.version == 1, "unsupported library version");
    let mut names = std::collections::HashSet::new();
    for file in &manifest.files {
        anyhow::ensure!(valid_library_path(&file.path) && names.insert(file.path.to_ascii_lowercase()), "invalid or duplicate library path");
    }
    std::fs::create_dir(destination)?;
    let mut reused = 0;
    for file in &manifest.files {
        let target = destination.join(&file.path);
        if let Some(parent) = target.parent() { std::fs::create_dir_all(parent)?; }
        let local_path = local.map(|root| root.join(&file.path)).filter(|path| path.is_file());
        let total = file.contents.blocks.len() as u64;
        progress(&file.path, 0, total);
        reused += restore_file_with_progress(&file.contents, blocks, &target, local_path.as_deref(), &mut fetch, |done| progress(&file.path, done, total))?;
    }
    Ok(reused)
}

pub fn snapshot_sqlite(source: &rusqlite::Connection, destination: &Path) -> anyhow::Result<()> {
    let file = std::fs::OpenOptions::new().write(true).create_new(true).open(destination)?;
    drop(file);
    let result = source.backup(rusqlite::MAIN_DB, destination, None);
    if result.is_err() { let _ = std::fs::remove_file(destination); }
    result.map_err(Into::into)
}

/// Verify and prepare a separate library without opening or modifying the active one.
pub fn stage_library_restore(
    manifest: &LibraryManifest,
    blocks: &Path,
    destination: &Path,
    local: Option<&Path>,
) -> anyhow::Result<u64> {
    stage_library_restore_with_fetch(manifest, blocks, destination, local, |_, _| Ok(()))
}

pub fn stage_library_restore_with_fetch(
    manifest: &LibraryManifest,
    blocks: &Path,
    destination: &Path,
    local: Option<&Path>,
    fetch: impl FnMut(&str, usize) -> anyhow::Result<()>,
) -> anyhow::Result<u64> {
    stage_library_restore_with_progress(manifest, blocks, destination, local, fetch, &mut |_, _, _| {})
}

// Inventory entries announce totals without starting work on the file.
pub(crate) const INVENTORY_ONLY: u64 = u64::MAX;

pub fn stage_library_restore_with_progress(
    manifest: &LibraryManifest, blocks: &Path, destination: &Path, local: Option<&Path>,
    fetch: impl FnMut(&str, usize) -> anyhow::Result<()>, progress: &mut impl FnMut(&str, u64, u64),
) -> anyhow::Result<u64> {
    anyhow::ensure!(manifest.files.iter().any(|file| file.path == "gigaam.sqlite3"), "missing library database");
    progress("", 0, manifest.files.iter().map(|file| file.contents.blocks.len() as u64).sum::<u64>() + 1);
    for file in &manifest.files {
        progress(&file.path, INVENTORY_ONLY, file.contents.blocks.len() as u64);
    }
    let reused = restore_library_with_fetch(manifest, blocks, destination, local, fetch, progress)?;
    progress("verify", 0, 1);
    verify_staged_library(destination, manifest.files.iter().map(|file| file.path.as_str()))?;
    progress("verify", 1, 1);
    Ok(reused)
}

pub(crate) fn verify_staged_library<'a>(destination: &Path, paths: impl IntoIterator<Item = &'a str>) -> anyhow::Result<()> {
    let database = destination.join("gigaam.sqlite3");
    {
        let connection = rusqlite::Connection::open_with_flags(&database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let check: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        anyhow::ensure!(check == "ok", "restored database failed integrity check");
        connection.prepare("SELECT id, source_path, audio_path FROM transcriptions LIMIT 0")?;
    }
    rebase_audio_paths(&database, destination, paths)?;
    Ok(())
}

/// Update paths only in the restored database copy, after all media exists.
pub fn rebase_restored_audio(database: &Path, library: &Path, manifest: &LibraryManifest) -> anyhow::Result<()> {
    rebase_audio_paths(database, library, manifest.files.iter().map(|file| file.path.as_str()))
}

fn rebase_audio_paths<'a>(database: &Path, library: &Path, paths: impl IntoIterator<Item = &'a str>) -> anyhow::Result<()> {
    let root = library.canonicalize()?;
    let mut connection = rusqlite::Connection::open(database)?;
    let transaction = connection.transaction()?;
    let mut live_tracks = std::collections::BTreeMap::<String, PathBuf>::new();
    for path in paths {
        if let Some(rest) = path.strip_prefix("live/") {
            anyhow::ensure!(valid_library_path(path), "invalid live path");
            let (id, name) = rest.split_once('/').ok_or_else(|| anyhow::anyhow!("invalid live path"))?;
            anyhow::ensure!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') && !name.contains('/'), "invalid live path");
            if !crate::live::is_track_manifest(name) {
                let target = root.join(path).canonicalize()?;
                anyhow::ensure!(target.starts_with(&root) && target.is_file(), "invalid restored audio");
                if crate::live::is_mixed_archive(Path::new(name)) {
                    live_tracks.insert(id.to_owned(), target);
                } else {
                    live_tracks.entry(id.to_owned()).or_insert(target);
                }
            }
            continue;
        }
        let Some(name) = path.strip_prefix("imports/") else { continue };
        anyhow::ensure!(valid_library_path(path) && !name.contains('/'), "invalid import path");
        let (id, _) = name.rsplit_once('.').ok_or_else(|| anyhow::anyhow!("invalid import filename"))?;
        anyhow::ensure!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'), "invalid recording id");
        let target = root.join(path).canonicalize()?;
        anyhow::ensure!(target.starts_with(&root) && target.is_file(), "invalid restored audio");
        let value = target.to_string_lossy();
        let changed = transaction.execute("UPDATE transcriptions SET source_path=?1, audio_path=?1 WHERE id=?2", rusqlite::params![value.as_ref(), id])?;
        anyhow::ensure!(changed == 1, "recording not found in restored database");
    }
    for (id, target) in live_tracks {
        let changed = transaction.execute("UPDATE transcriptions SET source_path=CASE WHEN kind='file' THEN ?1 ELSE source_path END, audio_path=?1 WHERE id=?2", rusqlite::params![target.to_string_lossy().as_ref(), id])?;
        anyhow::ensure!(changed == 1, "live recording not found in restored database");
    }
    transaction.commit()?;
    Ok(())
}

pub fn store_file(source: &Path, blocks: &Path) -> anyhow::Result<FileManifest> {
    std::fs::create_dir_all(blocks)?;
    let mut file = std::fs::File::open(source)?;
    let mut buffer = vec![0; BLOCK_SIZE];
    let mut size = 0_u64;
    let mut hashes = Vec::new();
    loop {
        let mut count = 0;
        while count < buffer.len() {
            match file.read(&mut buffer[count..]) {
                Ok(0) => break,
                Ok(n) => count += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        if count == 0 { break; }
        let hash = format!("{:x}", Sha256::digest(&buffer[..count]));
        let path = blocks.join(&hash);
        if path.exists() {
            anyhow::ensure!(format!("{:x}", Sha256::digest(std::fs::read(&path)?)) == hash, "corrupt existing block");
        } else {
            let temporary = blocks.join(format!(".{}.partial", crate::new_id()));
            let result = (|| -> anyhow::Result<()> {
                let mut output = std::fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
                output.write_all(&buffer[..count])?;
                output.sync_all()?;
                drop(output);
                match std::fs::hard_link(&temporary, &path) {
                    Ok(()) => {},
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        anyhow::ensure!(format!("{:x}", Sha256::digest(std::fs::read(&path)?)) == hash, "corrupt existing block");
                    },
                    Err(error) => return Err(error.into()),
                }
                Ok(())
            })();
            let _ = std::fs::remove_file(&temporary);
            result?;
        }
        size += count as u64;
        hashes.push(hash);
    }
    Ok(FileManifest { version: 1, size, blocks: hashes })
}

/// Restore only into a new destination; never overwrite an existing library.
pub fn restore_file(manifest: &FileManifest, blocks: &Path, destination: &Path) -> anyhow::Result<()> {
    restore_file_with_reuse(manifest, blocks, destination, None).map(|_| ())
}

/// Reuse matching blocks from a local copy by position; missing blocks come from the block store.
pub fn restore_file_with_reuse(manifest: &FileManifest, blocks: &Path, destination: &Path, local: Option<&Path>) -> anyhow::Result<u64> {
    restore_file_with_fetch(manifest, blocks, destination, local, &mut |_, _| Ok(()))
}

fn restore_file_with_fetch(manifest: &FileManifest, blocks: &Path, destination: &Path, local: Option<&Path>, fetch: &mut impl FnMut(&str, usize) -> anyhow::Result<()>) -> anyhow::Result<u64> {
    restore_file_with_progress(manifest, blocks, destination, local, fetch, |_| {})
}

fn restore_file_with_progress(manifest: &FileManifest, blocks: &Path, destination: &Path, local: Option<&Path>, fetch: &mut impl FnMut(&str, usize) -> anyhow::Result<()>, mut progress: impl FnMut(u64)) -> anyhow::Result<u64> {
    anyhow::ensure!(manifest.version == 1, "unsupported backup version");
    let expected = manifest.size.div_ceil(BLOCK_SIZE as u64);
    anyhow::ensure!(manifest.blocks.len() as u64 == expected, "invalid block count");
    let mut local_file = local.map(std::fs::File::open).transpose()?;
    let mut output = std::fs::OpenOptions::new().write(true).create_new(true).open(destination)?;
    let result = (|| {
        let mut size = 0_u64;
        let mut reused = 0_u64;
        for (index, hash) in manifest.blocks.iter().enumerate() {
            anyhow::ensure!(hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "invalid block hash");
            let wanted = (manifest.size - size).min(BLOCK_SIZE as u64) as usize;
            let mut candidate = vec![0; wanted];
            let local_matches = if let Some(file) = local_file.as_mut() {
                use std::io::{Seek, SeekFrom};
                file.seek(SeekFrom::Start(index as u64 * BLOCK_SIZE as u64))?;
                file.read_exact(&mut candidate).is_ok() && format!("{:x}", Sha256::digest(&candidate)) == *hash
            } else { false };
            let data = if local_matches {
                reused += wanted as u64;
                candidate
            } else {
                let path = blocks.join(hash);
                if !path.try_exists()? { fetch(hash, wanted)?; }
                std::fs::read(path)?
            };
            anyhow::ensure!(data.len() == wanted && format!("{:x}", Sha256::digest(&data)) == *hash, "corrupt block");
            output.write_all(&data)?;
            size += data.len() as u64;
            progress(index as u64 + 1);
        }
        anyhow::ensure!(size == manifest.size, "incorrect restored size");
        output.sync_all()?;
        Ok(reused)
    })();
    drop(output);
    if result.is_err() { let _ = std::fs::remove_file(destination); }
    result
}

pub fn block_hashes(mut source: impl Read) -> io::Result<Vec<[u8; 32]>> {
    let mut hashes = Vec::new();
    let mut buffer = vec![0; BLOCK_SIZE];
    loop {
        let mut used = 0;
        while used < buffer.len() {
            match source.read(&mut buffer[used..]) {
                Ok(0) => break,
                Ok(count) => used += count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        if used == 0 { break; }
        hashes.push(Sha256::digest(&buffer[..used]).into());
    }
    Ok(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sqlite_text_edit_measures_missing_upload_bytes() {
        let root = std::env::temp_dir().join(crate::new_id());
        std::fs::create_dir(&root).unwrap();
        let db = rusqlite::Connection::open(root.join("source.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE notes(text TEXT); INSERT INTO notes VALUES ('first'); CREATE TABLE media_metadata(data BLOB); INSERT INTO media_metadata VALUES (zeroblob(3145728));").unwrap();
        let blocks = root.join("blocks");
        let first = root.join("first.sqlite");
        snapshot_sqlite(&db, &first).unwrap();
        let before = store_file(&first, &blocks).unwrap();
        db.execute("UPDATE notes SET text='later'", []).unwrap();
        let second = root.join("second.sqlite");
        snapshot_sqlite(&db, &second).unwrap();
        let after = store_file(&second, &blocks).unwrap();
        let missing: std::collections::HashSet<_> = after.blocks.iter().filter(|hash| !before.blocks.contains(hash)).collect();
        let bytes: u64 = missing.iter().map(|hash| std::fs::metadata(blocks.join(hash)).unwrap().len()).sum();
        assert_eq!(bytes, BLOCK_SIZE as u64);
        println!("SQLite text edit: {bytes} missing block bytes out of {}", after.size);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn small_edit_changes_only_one_block() {
        let original = vec![42_u8; BLOCK_SIZE * 3 + 123];
        let mut edited = original.clone();
        edited[BLOCK_SIZE + 12] ^= 1;
        let before = block_hashes(&original[..]).unwrap();
        let after = block_hashes(&edited[..]).unwrap();
        assert_eq!(before.len(), 4);
        assert_eq!(before.iter().zip(&after).filter(|(a,b)| a != b).count(), 1);
        assert_eq!(after[0], before[0]);
        assert_eq!(after[2..], before[2..]);
    }

    #[test]
    fn sqlite_snapshot_blocks_restore_and_detect_corruption() {
        let dir = std::env::temp_dir().join(format!("gigaam-backup-test-{}", crate::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let database = dir.join("source.sqlite");
        let source = rusqlite::Connection::open(&database).unwrap();
        source.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE test(value TEXT); INSERT INTO test VALUES('first');").unwrap();
        let snapshot = dir.join("snapshot.sqlite");
        snapshot_sqlite(&source, &snapshot).unwrap();
        let original_snapshot = std::fs::read(&snapshot).unwrap();
        assert!(snapshot_sqlite(&source, &snapshot).is_err());
        assert_eq!(std::fs::read(&snapshot).unwrap(), original_snapshot);
        source.execute("INSERT INTO test VALUES('second')", []).unwrap();
        let blocks = dir.join("blocks");
        let manifest = store_file(&snapshot, &blocks).unwrap();
        let again = store_file(&snapshot, &blocks).unwrap();
        assert_eq!(manifest.blocks, again.blocks);
        let restored = dir.join("restored.sqlite");
        restore_file(&manifest, &blocks, &restored).unwrap();
        let copy = rusqlite::Connection::open(&restored).unwrap();
        assert_eq!(copy.query_row("SELECT count(*) FROM test", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
        drop(copy);
        std::fs::write(blocks.join(&manifest.blocks[0]), b"damaged").unwrap();
        let failed = dir.join("failed.sqlite");
        assert!(restore_file(&manifest, &blocks, &failed).is_err());
        assert!(!failed.exists());
        assert_eq!(source.query_row("SELECT count(*) FROM test", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        drop(source);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restore_reuses_local_blocks_and_preserves_existing_files_on_failure() {
        let dir = std::env::temp_dir().join(format!("gigaam-reuse-test-{}", crate::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let original = vec![17_u8; BLOCK_SIZE * 2 + 7];
        let mut old = original.clone(); old[BLOCK_SIZE + 5] = 42;
        let source = dir.join("source"); let local = dir.join("local");
        std::fs::write(&source, &original).unwrap(); std::fs::write(&local, &old).unwrap();
        let blocks = dir.join("blocks"); let manifest = store_file(&source, &blocks).unwrap();
        let restored = dir.join("restored");
        let missing = &manifest.blocks[1];
        let cached = std::fs::read(blocks.join(missing)).unwrap();
        std::fs::remove_file(blocks.join(missing)).unwrap();
        let mut requested = Vec::new();
        let reused = restore_file_with_fetch(&manifest, &blocks, &restored, Some(&local), &mut |hash, size| {
            requested.push(hash.to_owned());
            assert_eq!(hash, missing);
            assert_eq!(size, cached.len());
            std::fs::write(blocks.join(hash), &cached)?;
            Ok(())
        }).unwrap();
        assert_eq!(requested, vec![missing.clone()]);
        assert_eq!(reused, (BLOCK_SIZE + 7) as u64);
        assert_eq!(std::fs::read(&restored).unwrap(), original);
        assert_eq!(std::fs::read(&local).unwrap(), old);
        assert!(restore_file_with_reuse(&manifest, &blocks, &local, Some(&source)).is_err());
        assert_eq!(std::fs::read(&local).unwrap(), old);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn library_roundtrip_reuses_local_files_and_rejects_unsafe_paths() {
        let root = std::env::temp_dir().join(format!("gigaam-library-test-{}", crate::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("source.sqlite"); let audio = root.join("source.ogg");
        std::fs::write(&db, b"database").unwrap(); std::fs::write(&audio, vec![3_u8; BLOCK_SIZE + 1]).unwrap();
        let blocks = root.join("blocks");
        let manifest = store_library(&[("library.sqlite", &db), ("media/audio.ogg", &audio)], &blocks).unwrap();
        let first = root.join("first"); restore_library(&manifest, &blocks, &first, None).unwrap();
        let second = root.join("second");
        assert_eq!(restore_library(&manifest, &blocks, &second, Some(&first)).unwrap(), (BLOCK_SIZE + 9) as u64);
        assert_eq!(std::fs::read(second.join("media/audio.ogg")).unwrap(), std::fs::read(&audio).unwrap());
        let unsafe_manifest = LibraryManifest { version: 1, files: vec![LibraryFile { path: "../outside".into(), contents: FileManifest { version: 1, size: 0, blocks: vec![] } }] };
        let target = root.join("unsafe"); assert!(restore_library(&unsafe_manifest, &blocks, &target, None).is_err());
        assert!(!target.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_library_restore_leaves_source_untouched() {
        let root = std::env::temp_dir().join(format!("gigaam-interrupt-test-{}", crate::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("source"); std::fs::create_dir(&source).unwrap();
        let a = source.join("a"); let b = source.join("b");
        std::fs::write(&a, b"first").unwrap(); std::fs::write(&b, b"second").unwrap();
        let blocks = root.join("blocks");
        let manifest = store_library(&[("a", &a), ("b", &b)], &blocks).unwrap();
        std::fs::remove_file(blocks.join(&manifest.files[1].contents.blocks[0])).unwrap();
        let staging = root.join("staging");
        assert!(restore_library(&manifest, &blocks, &staging, None).is_err());
        assert_eq!(std::fs::read(&a).unwrap(), b"first");
        assert_eq!(std::fs::read(&b).unwrap(), b"second");
        assert!(staging.join("a").exists());
        assert!(!staging.join("b").exists());
        assert!(restore_library(&manifest, &blocks, &staging, None).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
