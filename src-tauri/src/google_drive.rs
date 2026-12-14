//! Desktop public-client OAuth. Credentials never cross the IPC boundary.
use std::{io::{Read, Write}, net::TcpListener, time::{Duration, Instant}};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use sha2::{Digest, Sha256};
use serde::Deserialize;

pub const CLIENT_ID: &str = "591054714419-laosoks26n377qioh8pfr0dirhamocsq.apps.googleusercontent.com";
const SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
fn client_secret() -> Option<String> {
    if let Some(secret) = std::env::var("GIGAAM_GOOGLE_DESKTOP_CLIENT_SECRET").ok().filter(|value| !value.trim().is_empty()) { return Some(secret); }
    // Desktop credential downloaded by the owner; never read Web credentials
    // or expose this file through IPC/logging.
    let root = std::env::var_os("APPDATA")?;
    let path = std::path::PathBuf::from(root).join("ru.gigaam.desktop").join(format!("client_secret_{CLIENT_ID}.json"));
    let metadata = std::fs::metadata(&path).ok()?;
    if metadata.len() > 16384 { return None; }
    let value: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    if value["installed"]["client_id"].as_str()? != CLIENT_ID { return None; }
    value["installed"]["client_secret"].as_str().filter(|value| !value.trim().is_empty()).map(str::to_owned)
}
fn token_error(status: reqwest::StatusCode, body: &str) -> String {
    let code = serde_json::from_str::<serde_json::Value>(body).ok().and_then(|value| value["error"].as_str().map(str::to_owned));
    match code.as_deref() {
        Some("invalid_client") => "Google token exchange: invalid_client. Configure the Desktop OAuth client's client_secret locally; do not use Web client credentials.".into(),
        Some("invalid_grant") => "Google token exchange: invalid_grant. Start a new sign-in; the code may have expired or PKCE/redirect did not match.".into(),
        _ => format!("Google token exchange failed (HTTP {}). No authorization code or tokens were logged.", status.as_u16()),
    }
}

fn drive_error(status:reqwest::StatusCode,operation:&str)->String {
    if status==reqwest::StatusCode::UNAUTHORIZED {"Google access expired or was revoked. Reconnect Drive.".into()}
    else {format!("{operation} (HTTP {})",status.as_u16())}
}

#[cfg(test)]
pub fn validate_manifest(value:&serde_json::Value)->Result<(),String>{
    if value["version"]!=1{return Err("Unsupported backup version".into());}
    if let Some(parents)=value.get("merge_parents") {
        let parents=parents.as_array().ok_or("Invalid merge parents")?;
        if parents.len()<2||parents.len()>32{return Err("Invalid merge parent count".into());}
        let revision=value["revision"].as_str().ok_or("Merge revision missing")?;
        let mut seen=std::collections::HashSet::new();
        for parent in parents{
            let parent=parent.as_str().filter(|v|!v.is_empty()&&v.len()<=256).ok_or("Invalid merge parent")?;
            if parent==revision||!seen.insert(parent){return Err("Cyclic or duplicate merge parent".into());}
        }
    }
    let audio=value["audio"].as_array().ok_or("Backup audio missing")?;
    if audio.is_empty()||audio.len()>8{return Err("Invalid backup track count".into());}
    let mut names=std::collections::HashSet::new();
    for track in audio{
        let name=track["original_filename"].as_str().ok_or("Track filename missing")?;
        if name.is_empty()||name.len()>240||name.contains(['/', '\\'])||name.contains("..")||!names.insert(name){return Err("Unsafe or duplicate backup filename".into());}
        let hash=track["sha256"].as_str().ok_or("Backup hash missing")?;
        if hash.len()!=64||!hash.bytes().all(|c|c.is_ascii_hexdigit()){return Err("Invalid backup hash".into());}
        if track["bytes"].as_u64().filter(|size|*size<=512*1024*1024).is_none(){return Err("Invalid backup audio size".into());}
        let id=track["file_id"].as_str().ok_or("Track ID missing")?;
        if id.is_empty()||!id.bytes().all(|c|c.is_ascii_alphanumeric()||c==b'_'||c==b'-'){return Err("Invalid Drive file ID".into());}
    }
    if let Some(tracks)=value["tracks"].as_array(){for track in tracks{
        let name=track["file"].as_str().ok_or("Offset filename missing")?;
        if !names.contains(name)||track["offset_seconds"].as_f64().filter(|v|v.is_finite()&&*v>=0.0).is_none(){return Err("Invalid track offset".into());}
    }}
    Ok(())
}
fn random_secret() -> String { let mut bytes = [0u8;32]; rand::rng().fill_bytes(&mut bytes); URL_SAFE_NO_PAD.encode(bytes) }
fn credential() -> Result<keyring::Entry,String> { keyring::Entry::new("GigaAM Desktop", "google-drive-refresh-token").map_err(|_| "Credential store unavailable".into()) }

pub fn connected() -> bool { credential().and_then(|entry| entry.get_password().map_err(|_| "No credential".into())).is_ok() }

fn access_token(client: &reqwest::blocking::Client) -> Result<String,String> {
    let refresh = credential()?.get_password().map_err(|_| "Connect Google Drive first")?;
    refresh_access(client,"https://oauth2.googleapis.com/token",&refresh,client_secret().as_deref())
}

fn refresh_access(client:&reqwest::blocking::Client,endpoint:&str,refresh:&str,secret:Option<&str>)->Result<String,String>{
    let mut form = vec![("client_id",CLIENT_ID.to_owned()),("grant_type","refresh_token".into()),("refresh_token",refresh.to_owned())];
    if let Some(secret) = secret { form.push(("client_secret",secret.to_owned())); }
    let response = client.post(endpoint).form(&form).send().map_err(|_| "Google token refresh unavailable")?;
    if !response.status().is_success() { let status=response.status();let body=response.text().unwrap_or_default();return Err(token_error(status,&body)); }
    #[derive(Deserialize)] struct Access { access_token: String }
    let access: Access = serde_json::from_str(&response.text().map_err(|_| "Token response unavailable")?).map_err(|_| "Invalid token response")?;
    Ok(access.access_token)
}

/// Creates only an application-owned folder; never requests broad Drive access.
#[cfg(test)]
pub fn ensure_folder() -> Result<String,String> {
    ensure_app_folder("root-v1", "GigaAM Desktop")
}

pub fn ensure_library_backup_folder() -> Result<String, String> {
    ensure_app_folder("library-backup-v1", "GigaAM Desktop — Library Backup")
}

fn lookup_whole_file(client: &reqwest::blocking::Client, token: &str, base: &str, folder: &str, key: &str, sha256: &str, size: u64) -> Result<Option<String>, String> {
    if folder.is_empty() || !folder.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) { return Err("Invalid backup folder".into()); }
    let query = format!("'{folder}' in parents and trashed = false and appProperties has {{ key='gigaamSnapshot' and value='{key}' }}");
    let mut endpoint = url::Url::parse(&format!("{base}/drive/v3/files")).map_err(|_| "Invalid Drive endpoint")?;
    endpoint.query_pairs_mut().extend_pairs([("q", query.as_str()), ("fields", "files(id,size,sha256Checksum)"), ("pageSize", "100")]);
    let response = client.get(endpoint).bearer_auth(token)
        .send().map_err(|_| "Backup file lookup unavailable")?;
    if !response.status().is_success() { return Err(drive_error(response.status(), "Backup file lookup failed")); }
    let result: serde_json::Value = serde_json::from_reader(response).map_err(|_| "Invalid backup file lookup")?;
    let files = result["files"].as_array().ok_or("Missing backup file lookup results")?;
    if files.is_empty() { return Ok(None); }
    Ok(files.iter().find_map(|file| {
        let id = file["id"].as_str()?;
        (file["sha256Checksum"].as_str() == Some(sha256)
            && file["size"].as_str()?.parse::<u64>().ok() == Some(size)
            && !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))).then(|| id.to_owned())
    }))
}

fn backup_folder_for_path(
    client: &reqwest::blocking::Client, token: &str, base: &str, root: &str,
    path: &str, create: bool, cache: &mut std::collections::HashMap<String, String>,
) -> Result<Option<String>, String> {
    let Some((directory, _)) = path.rsplit_once('/') else { return Ok(Some(root.into())); };
    if let Some(id) = cache.get(directory) { return Ok(Some(id.clone())); }
    let mut parent = root.to_owned();
    let mut prefix = String::new();
    for name in directory.split('/') {
        if !prefix.is_empty() { prefix.push('/'); }
        prefix.push_str(name);
        if let Some(id) = cache.get(&prefix) {
            parent = id.clone();
            continue;
        }
        if parent.is_empty() || !parent.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)) {
            return Err("Invalid backup parent folder".into());
        }
        let key = format!("{:x}", Sha256::digest(prefix.as_bytes()));
        let query = format!("'{parent}' in parents and trashed = false and mimeType = 'application/vnd.google-apps.folder' and appProperties has {{ key='gigaamPath' and value='{key}' }}");
        let endpoint = format!("{base}/drive/v3/files");
        let mut lookup = url::Url::parse(&endpoint).map_err(|_| "Invalid Drive endpoint")?;
        lookup.query_pairs_mut().extend_pairs([("q", query.as_str()), ("fields", "files(id)"), ("pageSize", "1")]);
        let response = client.get(lookup).bearer_auth(token).send().map_err(|_| "Backup folder lookup unavailable")?;
        if !response.status().is_success() { return Err(drive_error(response.status(), "Backup folder lookup failed")); }
        let result: serde_json::Value = serde_json::from_reader(response).map_err(|_| "Invalid backup folder lookup")?;
        let files = result["files"].as_array().ok_or("Missing backup folders")?;
        parent = if let Some(folder) = files.first() {
            folder["id"].as_str().ok_or("Drive folder ID missing")?.to_owned()
        } else if create {
            let metadata = serde_json::json!({"name":name,"parents":[parent],"mimeType":"application/vnd.google-apps.folder","appProperties":{"gigaamPath":key}});
            let response = client.post(&endpoint).bearer_auth(token).header("Content-Type", "application/json").body(metadata.to_string())
                .send().map_err(|_| "Could not create backup folder")?;
            if !response.status().is_success() { return Err(drive_error(response.status(), "Backup folder creation failed")); }
            let result: serde_json::Value = serde_json::from_reader(response).map_err(|_| "Invalid backup folder response")?;
            result["id"].as_str().ok_or("Drive folder ID missing")?.to_owned()
        } else {
            return Ok(None);
        };
        cache.insert(prefix.clone(), parent.clone());
    }
    Ok(Some(parent))
}

fn backup_drive_filename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_owned()
}

fn is_library_backup_key(key: &str) -> bool {
    ["file-", "path-", "manifest-", "block-"].into_iter().any(|prefix| {
        key.strip_prefix(prefix).is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

fn write_mirror_file(client: &reqwest::blocking::Client, token: &str, base: &str, parent: &str,
    key: &str, name: &str, source: &std::path::Path, workspace: Option<&std::path::Path>,
    progress: std::sync::Arc<dyn Fn(&str, u64, u64) + Send + Sync>) -> Result<String, String> {
    let escaped = name.replace('\\', "\\\\").replace('\'', "\\'");
    let mut endpoint = url::Url::parse(&format!("{base}/drive/v3/files")).map_err(|_| "Invalid Drive endpoint")?;
    endpoint.query_pairs_mut().extend_pairs([
        ("q", format!("'{parent}' in parents and trashed = false and name = '{escaped}'").as_str()),
        ("fields", "nextPageToken,files(id,appProperties)"), ("orderBy", "createdTime desc"), ("pageSize", "100"),
    ]);
    let id = loop {
        let response = client.get(endpoint.clone()).bearer_auth(token).send().map_err(|_| "Drive lookup failed")?;
        if !response.status().is_success() { return Err(drive_error(response.status(), "Drive lookup failed")); }
        let page: serde_json::Value = serde_json::from_reader(response).map_err(|_| "Invalid Drive inventory")?;
        if let Some(id) = page["files"].as_array().ok_or("Missing Drive inventory")?.iter().find_map(|file| {
            file["appProperties"]["gigaamSnapshot"].as_str().filter(|key| is_library_backup_key(key))?;
            file["id"].as_str().filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)))
        }) { break Some(id.to_owned()); }
        let Some(next) = page["nextPageToken"].as_str() else { break None; };
        let pairs: Vec<_> = endpoint.query_pairs().into_owned().filter(|(key, _)| key != "pageToken").collect();
        endpoint.query_pairs_mut().clear().extend_pairs(pairs).append_pair("pageToken", next);
    };
    let size = std::fs::metadata(source).map_err(|_| "Backup source unavailable")?.len();
    if let Some(workspace) = workspace.filter(|_| size > DRIVE_CHUNK_SIZE) {
        let target = id.as_deref().unwrap_or_default();
        let identity = format!("{parent}\n{name}\n{key}\n{size}\n{target}");
        let session = workspace.join(format!("upload-{:x}.session", Sha256::digest(identity.as_bytes())));
        return resume_large_upload(client, token, parent, key, name, source, base, id.as_deref(), size, &session, &|bytes| progress("uploading", bytes, size));
    }
    upload_snapshot_content(client, token, parent, key, name, source, base, progress, id.as_deref())
}

fn backup_file_key(path: &str, sha256: &str) -> String {
    if path.contains('/') {
        format!("path-{:x}", Sha256::digest(format!("{path}\n{sha256}").as_bytes()))
    } else {
        format!("file-{sha256}")
    }
}

#[test]
fn backup_preserves_local_names_and_distinguishes_full_paths() {
    assert_eq!(backup_drive_filename("live/session-a/mixed.ogg"), "mixed.ogg");
    assert_eq!(backup_drive_filename("live/session-b/mixed.ogg"), "mixed.ogg");
    assert_ne!(backup_file_key("live/session-a/mixed.ogg", "hash"), backup_file_key("live/session-b/mixed.ogg", "hash"));
    assert_eq!(backup_drive_filename("imports/session-a.ogg"), "session-a.ogg");
}

pub(crate) fn upload_whole_library(manifest: &crate::backup_files::Manifest, workspace: &std::path::Path, sources: &[std::path::PathBuf], progress: impl Fn(&str, u64, u64) + Send + Sync + 'static) -> Result<(), String> {
    manifest.validate().map_err(|error| error.to_string())?;
    if sources.len() != manifest.files.len() { return Err("Invalid backup source list".into()); }
    let folder = ensure_library_backup_folder()?;
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(1800))
        .redirect(reqwest::redirect::Policy::none()).build().map_err(|_| "HTTP setup failed")?;
    let base = "https://www.googleapis.com";
    let progress = std::sync::Arc::new(progress);
    let overall = manifest.start_upload_progress(progress.as_ref()).map_err(|error| error.to_string())?;
    let mut folders = std::collections::HashMap::new();
    let mut token = access_token(&client)?;
    let mut refreshed = std::time::Instant::now();
    for (file, source) in manifest.files.iter().zip(sources) {
        let total = file.size + 1;
        progress(&file.path, 0, total);
        if refreshed.elapsed() >= Duration::from_secs(1800) {
            token = access_token(&client)?;
            refreshed = std::time::Instant::now();
        }
        let key = backup_file_key(&file.path, &file.sha256);
        let parent = backup_folder_for_path(&client, &token, base, &folder, &file.path, true, &mut folders)?
            .ok_or("Backup folder unavailable")?;
        if lookup_whole_file(&client, &token, base, &parent, &key, &file.sha256, file.size)?.is_none() {
            if !file.matches(source).map_err(|error| error.to_string())? { return Err("Local backup file checksum mismatch".into()); }
            let name = backup_drive_filename(&file.path);
            let report = progress.clone();
            let path = file.path.clone();
            let size = file.size;
            let id = write_mirror_file(&client, &token, base, &parent, &key, &name, source, Some(workspace),
                std::sync::Arc::new(move |phase, done, _| {
                    if phase == "uploading" { report(&path, done.min(size), total); }
                }))?;
            progress(&file.path, file.size, total);
            let response = client.get(format!("{base}/drive/v3/files/{id}?fields=size,sha256Checksum"))
                .bearer_auth(&token).send().map_err(|_| "Backup checksum unavailable")?;
            if !response.status().is_success() { return Err(drive_error(response.status(), "Backup checksum unavailable")); }
            let metadata: serde_json::Value = serde_json::from_reader(response).map_err(|_| "Invalid backup checksum response")?;
            if metadata["sha256Checksum"].as_str() != Some(&file.sha256)
                || metadata["size"].as_str().and_then(|size| size.parse().ok()) != Some(file.size) {
                return Err("Uploaded file differs from the saved backup plan".into());
            }
        }
        progress(&file.path, total, total);
    }
    progress("library.json", 0, 1);
    let token = access_token(&client)?;
    let path = workspace.join("manifest.json");
    let (hash, size) = crate::backup_files::fingerprint(&path).map_err(|error| error.to_string())?;
    let key = format!("manifest-{hash}");
    let id = match lookup_whole_file(&client, &token, base, &folder, &key, &hash, size)? {
        Some(id) => id,
        None => write_mirror_file(&client, &token, base, &folder, &key, "library.json", &path, None, std::sync::Arc::new(|_, _, _| {}))?,
    };
    set_current_library_manifest(&client, &token, base, &folder, &id)?;
    progress("library.json", 1, 1);
    progress("", overall, overall);
    Ok(())
}

// Read-only compatibility for backups created by the previous release.
const ARCHIVE_PROBE: &str = "Previous versions/library.json";

/// Upload a content-addressed block only if Drive does not already hold it.
#[cfg(test)]
fn upload_library_block(
    client: &reqwest::blocking::Client,
    token: &str,
    base: &str,
    folder: &str,
    blocks: &std::path::Path,
    hash: &str,
) -> Result<(), String> {
    if hash.len() != 64 || !hash.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("Invalid backup block hash".into());
    }
    let key = format!("block-{hash}");
    let query = format!("'{folder}' in parents and trashed = false and appProperties has {{ key='gigaamSnapshot' and value='{key}' }}");
    let mut endpoint = url::Url::parse(&format!("{base}/drive/v3/files")).map_err(|_| "Invalid Drive endpoint")?;
    endpoint.query_pairs_mut().extend_pairs([("q", query.as_str()), ("fields", "files(sha256Checksum)"), ("pageSize", "1")]);
    let response = client.get(endpoint)
        .bearer_auth(token).send().map_err(|_| "Backup block discovery unavailable")?;
    if !response.status().is_success() {
        return Err(drive_error(response.status(), "Backup block discovery failed"));
    }
    let result: serde_json::Value = serde_json::from_str(&response.text().map_err(|_| "Backup block discovery unavailable")?)
        .map_err(|_| "Invalid backup block discovery response")?;
    let files = result["files"].as_array().ok_or("Missing backup block discovery results")?;
    if let Some(file) = files.first() {
        return if file["sha256Checksum"].as_str() == Some(hash) { Ok(()) } else { Err("Remote backup block checksum mismatch".into()) };
    }
    let path = blocks.join(hash);
    let data = std::fs::read(&path).map_err(|_| "Local backup block unavailable")?;
    if data.len() > crate::backup_blocks::BLOCK_SIZE || format!("{:x}", Sha256::digest(&data)) != hash {
        return Err("Local backup block checksum mismatch".into());
    }
    upload_snapshot_api(client, token, folder, &key, hash, &path, base)?;
    Ok(())
}

#[cfg(test)]
fn upload_library_manifest_at(
    client: &reqwest::blocking::Client,
    token: &str,
    base: &str,
    folder: &str,
    manifest: &crate::backup_blocks::LibraryManifest,
    blocks: &std::path::Path,
    workspace: &std::path::Path,
    progress: &mut impl FnMut(&str, u64, u64),
) -> Result<String, String> {
    let mut checked = std::collections::HashSet::new();
    progress("", 0, manifest.files.iter().map(|file| file.contents.blocks.len() as u64).sum::<u64>() + 1);
    for file in &manifest.files {
        progress(&file.path, crate::backup_blocks::INVENTORY_ONLY, file.contents.blocks.len() as u64);
    }
    for file in &manifest.files {
        let total = file.contents.blocks.len() as u64;
        progress(&file.path, 0, total);
        for (index, hash) in file.contents.blocks.iter().enumerate() {
            if checked.insert(hash) {
                upload_library_block(client, token, base, folder, blocks, hash)?;
            }
            progress(&file.path, index as u64 + 1, total);
        }
    }
    progress("library.json", 0, 1);
    let bytes = serde_json::to_vec(manifest).map_err(|_| "Could not serialize library manifest")?;
    let key = format!("manifest-{:x}", Sha256::digest(&bytes));
    let path = workspace.join(format!("{}.json", crate::new_id()));
    std::fs::write(&path, bytes).map_err(|_| "Could not write library manifest")?;
    let result = upload_snapshot_api(client, token, folder, &key, "library.json", &path, base);
    let _ = std::fs::remove_file(path);
    let id = result?;
    set_current_library_manifest(client, token, base, folder, &id)?;
    progress("library.json", 1, 1);
    Ok(id)
}

// Updating one property on the dedicated folder leaves the previous pointer
// intact until the replacement manifest has passed upload readback.
fn set_current_library_manifest(
    client: &reqwest::blocking::Client,
    token: &str,
    base: &str,
    folder: &str,
    manifest: &str,
) -> Result<(), String> {
    for id in [folder, manifest] {
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)) {
            return Err("Invalid Drive file ID".into());
        }
    }
    let body = serde_json::json!({"appProperties": {"currentLibraryManifest": manifest}});
    let response = client.patch(format!("{base}/drive/v3/files/{folder}?fields=appProperties"))
        .bearer_auth(token)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .send().map_err(|_| "Current backup update unavailable")?;
    if !response.status().is_success() {
        return Err(drive_error(response.status(), "Current backup update failed"));
    }
    let result: serde_json::Value = serde_json::from_str(&response.text().map_err(|_| "Current backup response unavailable")?)
        .map_err(|_| "Invalid current backup response")?;
    if result["appProperties"]["currentLibraryManifest"].as_str() != Some(manifest) {
        return Err("Drive did not confirm the current backup".into());
    }
    Ok(())
}

fn read_current_library_manifest(
    client: &reqwest::blocking::Client,
    token: &str,
    base: &str,
    folder: &str,
) -> Result<serde_json::Value, String> {
    let valid_id = |id: &str| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte));
    if !valid_id(folder) { return Err("Invalid backup folder ID".into()); }
    let get = |path: &str| {
        let response = client.get(format!("{base}/drive/v3/files/{path}"))
            .bearer_auth(token).send().map_err(|_| "Library backup unavailable")?;
        if !response.status().is_success() {
            return Err(drive_error(response.status(), "Could not read library backup"));
        }
        Ok(response)
    };
    let metadata: serde_json::Value = serde_json::from_reader(get(&format!("{folder}?fields=appProperties"))?)
        .map_err(|_| "Invalid backup folder metadata")?;
    let id = metadata["appProperties"]["currentLibraryManifest"].as_str()
        .filter(|id| valid_id(id)).ok_or("No current library backup")?;
    let metadata: serde_json::Value = serde_json::from_reader(get(&format!("{id}?fields=parents,appProperties,trashed"))?)
        .map_err(|_| "Invalid backup manifest metadata")?;
    if metadata["trashed"].as_bool() != Some(false) || !metadata["parents"].as_array()
        .is_some_and(|parents| parents.iter().any(|parent| parent.as_str() == Some(folder))) {
        return Err("Current manifest is not in the backup folder".into());
    }
    const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;
    let mut bytes = Vec::new();
    get(&format!("{id}?alt=media"))?.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes)
        .map_err(|_| "Library manifest download interrupted")?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES { return Err("Library manifest is too large".into()); }
    let key = format!("manifest-{:x}", Sha256::digest(&bytes));
    if metadata["appProperties"]["gigaamSnapshot"].as_str() != Some(key.as_str()) {
        return Err("Library manifest checksum mismatch".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "Invalid library manifest".into())
}

pub fn restore_current_library(
    blocks: &std::path::Path,
    staging: &std::path::Path,
    local: Option<&std::path::Path>,
    progress: &mut impl FnMut(&str, u64, u64),
) -> anyhow::Result<u64> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(1800)).redirect(reqwest::redirect::Policy::none()).build()?;
    let token = access_token(&client).map_err(anyhow::Error::msg)?;
    let base = "https://www.googleapis.com";
    let folder = ensure_library_backup_folder().map_err(anyhow::Error::msg)?;
    let raw: serde_json::Value = read_current_library_manifest(&client, &token, base, &folder).map_err(anyhow::Error::msg)?;
    if raw["version"].as_u64() == Some(2) {
        let manifest = serde_json::from_value(raw)?;
        let mut folders = std::collections::HashMap::new();
        let archive = backup_folder_for_path(&client, &token, base, &folder, ARCHIVE_PROBE, false, &mut folders)
            .map_err(anyhow::Error::msg)?;
        return crate::backup_files::restore(&manifest, staging, local, |file, target| {
            let key = backup_file_key(&file.path, &file.sha256);
            let parent = backup_folder_for_path(&client, &token, base, &folder, &file.path, false, &mut folders)
                .map_err(anyhow::Error::msg)?;
            let lookup = |parent: &str, key: &str| lookup_whole_file(&client, &token, base, parent, key, &file.sha256, file.size)
                .map_err(anyhow::Error::msg);
            let nested = match parent.as_deref() {
                Some(parent) if parent != folder => lookup(parent, &key)?,
                _ => None,
            };
            let flat_key = format!("file-{}", file.sha256);
            let id = match nested {
                Some(id) => id,
                None => match lookup(&folder, &flat_key)? {
                    Some(id) => id,
                    None => {
                        let archived = if let Some(archive) = archive.as_deref() {
                            match lookup(archive, &key)? {
                                None if key != flat_key => lookup(archive, &flat_key)?,
                                found => found,
                            }
                        } else { None };
                        archived.ok_or_else(|| anyhow::anyhow!("Backup file unavailable: {}", file.path))?
                    }
                },
            };
            let response = client.get(format!("{base}/drive/v3/files/{id}?alt=media")).bearer_auth(&token).send()?;
            anyhow::ensure!(response.status().is_success(), drive_error(response.status(), "Backup file download failed"));
            store_download(response, target, file.size).map_err(anyhow::Error::msg)
        }, progress);
    }
    let manifest = serde_json::from_value(raw)?;
    std::fs::create_dir_all(blocks)?;
    crate::backup_blocks::stage_library_restore_with_progress(&manifest, blocks, staging, local, |hash, size| {
        download_library_block(&client, &token, base, &folder, blocks, hash, size)
    }, progress)
}

fn download_library_block(
    client: &reqwest::blocking::Client, token: &str, base: &str, folder: &str,
    blocks: &std::path::Path, hash: &str, size: usize,
) -> anyhow::Result<()> {
    let mut endpoint = url::Url::parse(&format!("{base}/drive/v3/files"))?;
    let query = format!("'{folder}' in parents and trashed = false and appProperties has {{ key='gigaamSnapshot' and value='block-{hash}' }}");
    endpoint.query_pairs_mut().extend_pairs([("q", query.as_str()), ("fields", "files(id)"), ("pageSize", "1")]);
    let response = client.get(endpoint).bearer_auth(token).send()?;
    anyhow::ensure!(response.status().is_success(), drive_error(response.status(), "Backup block lookup failed"));
    let metadata: serde_json::Value = serde_json::from_reader(response)?;
    let id = metadata["files"][0]["id"].as_str()
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)))
        .ok_or_else(|| anyhow::anyhow!("Backup block unavailable"))?;
    let response = client.get(format!("{base}/drive/v3/files/{id}?alt=media")).bearer_auth(token).send()?;
    anyhow::ensure!(response.status().is_success(), drive_error(response.status(), "Backup block download failed"));
    let mut data = Vec::with_capacity(size);
    response.take(size as u64 + 1).read_to_end(&mut data)?;
    anyhow::ensure!(data.len() == size && format!("{:x}", Sha256::digest(&data)) == hash, "Remote backup block checksum mismatch");
    store_download(data.as_slice(), &blocks.join(hash), size as u64).map_err(anyhow::Error::msg)
}

fn ensure_app_folder(namespace: &str, name: &str) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(30)).redirect(reqwest::redirect::Policy::none()).build().map_err(|_| "HTTP setup failed")?;
    let token = access_token(&client)?;
    let mut endpoint = url::Url::parse("https://www.googleapis.com/drive/v3/files").unwrap();
    let query = format!("trashed = false and mimeType = 'application/vnd.google-apps.folder' and appProperties has {{ key='gigaam' and value='{namespace}' }}");
    endpoint.query_pairs_mut().extend_pairs([("q",query.as_str()),("fields","files(id)"),("pageSize","1")]);
    let response = client.get(endpoint)
        .bearer_auth(&token)
        .send().map_err(|_| "Google Drive unavailable")?;
    if !response.status().is_success() { return Err(drive_error(response.status(),"Could not discover application folder")); }
    let result: serde_json::Value = serde_json::from_str(&response.text().map_err(|_| "Drive response unavailable")?).map_err(|_| "Invalid Drive response")?;
    if let Some(id) = result["files"][0]["id"].as_str() { return Ok(id.to_owned()); }
    let body = serde_json::json!({"name":name,"mimeType":"application/vnd.google-apps.folder","appProperties":{"gigaam":namespace}});
    let response = client.post("https://www.googleapis.com/drive/v3/files").bearer_auth(&token).header("Content-Type","application/json").body(body.to_string()).send().map_err(|_| "Could not create Drive folder")?;
    if !response.status().is_success() { return Err(drive_error(response.status(),"Google rejected application folder creation")); }
    let result: serde_json::Value = serde_json::from_str(&response.text().map_err(|_| "Drive response unavailable")?).map_err(|_| "Invalid Drive response")?;
    result["id"].as_str().map(str::to_owned).ok_or("Drive folder ID missing".into())
}

/// Resumable streaming upload with content verification. Existing snapshots are
/// immutable: a failed attempt cannot overwrite a previously valid backup.
#[cfg(test)]
pub fn upload_snapshot(folder: &str, key: &str, name: &str, path: &std::path::Path) -> Result<String,String> {
    upload_snapshot_progress(folder,key,name,path,|_,_,_|{})
}
#[cfg(test)]
pub fn upload_snapshot_progress(folder: &str, key: &str, name: &str, path: &std::path::Path, progress:impl Fn(&str,u64,u64)+Send+Sync+'static) -> Result<String,String> {
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(600)).redirect(reqwest::redirect::Policy::none()).build().map_err(|_| "HTTP setup failed")?;
    let token = access_token(&client)?;
    upload_snapshot_api_progress(&client,&token,folder,key,name,path,"https://www.googleapis.com",std::sync::Arc::new(progress))
}

fn upload_snapshot_api(client:&reqwest::blocking::Client,token:&str,folder:&str,key:&str,name:&str,path:&std::path::Path,base:&str)->Result<String,String>{
    upload_snapshot_api_progress(client,token,folder,key,name,path,base,std::sync::Arc::new(|_,_,_|{}))
}
fn upload_snapshot_api_progress(client:&reqwest::blocking::Client,token:&str,folder:&str,key:&str,name:&str,path:&std::path::Path,base:&str,progress:std::sync::Arc<dyn Fn(&str,u64,u64)+Send+Sync>)->Result<String,String>{
    let size = std::fs::metadata(path).map_err(|_| "Backup source unavailable")?.len();
    // Reconcile a previous successful PUT whose response was lost before the
    // durable local acknowledgement. Never invent a new snapshot identity.
    if !key.bytes().all(|c|c.is_ascii_alphanumeric()||b":-_".contains(&c)) {return Err("Invalid snapshot identity".into());}
    let mut lookup=url::Url::parse(&format!("{base}/drive/v3/files")).map_err(|_|"Invalid Drive endpoint")?;
    lookup.query_pairs_mut().append_pair("q",&format!("'{folder}' in parents and trashed = false and appProperties has {{ key='gigaamSnapshot' and value='{key}' }}")).append_pair("fields","files(id,size)").append_pair("pageSize","2");
    let previous=client.get(lookup).bearer_auth(&token).send().map_err(|_|"Could not reconcile snapshot retry")?;
    if !previous.status().is_success(){return Err(drive_error(previous.status(),"Snapshot retry discovery failed"));}
    let previous:serde_json::Value=serde_json::from_str(&previous.text().map_err(|_|"Snapshot discovery unavailable")?).map_err(|_|"Invalid snapshot discovery")?;
    if let Some(id)=previous["files"][0]["id"].as_str(){
        // Existing object is not accepted solely by matching metadata. Download
        // it and compare to the immutable local payload before acknowledging.
        let temporary=path.with_extension(format!("verify-{}",crate::new_id()));
        let response=client.get(format!("{base}/drive/v3/files/{id}?alt=media")).bearer_auth(token).send().map_err(|_|"Remote verification unavailable")?;
        if !response.status().is_success(){return Err(drive_error(response.status(),"Remote verification failed"));}
        store_download(response,&temporary,size)?;
        let compare=(||->Result<bool,String>{
            let mut left=std::fs::File::open(path).map_err(|_|"Local payload unavailable")?;let mut right=std::fs::File::open(&temporary).map_err(|_|"Remote payload unavailable")?;
            let mut a=[0u8;65536];let mut b=[0u8;65536];
            loop{let n=left.read(&mut a).map_err(|_|"Local verification failed")?;right.read_exact(&mut b[..n]).map_err(|_|"Remote payload truncated")?;if a[..n]!=b[..n]{return Ok(false);}if n==0{return Ok(right.read(&mut b[..1]).map_err(|_|"Remote verification failed")?==0);}}
        })();let _=std::fs::remove_file(temporary);
        if compare?{return Ok(id.to_owned());}return Err("Snapshot identity conflict; both copies retained".into());
    }
    upload_snapshot_content(client, token, folder, key, name, path, base, progress, None)
}

const DRIVE_CHUNK_SIZE: u64 = 8 * 1024 * 1024;

fn resume_large_upload(
    client: &reqwest::blocking::Client, token: &str, folder: &str, key: &str, name: &str,
    source: &std::path::Path, base: &str, replace_id: Option<&str>, size: u64,
    checkpoint: &std::path::Path, progress: &impl Fn(u64),
) -> Result<String, String> {
    use std::io::{Seek, SeekFrom};

    let mut offset = 0;
    let mut session = match std::fs::read_to_string(checkpoint) {
        Ok(location) => {
            let location = upload_session_url(&location, base)?;
            let response = client.put(location.clone()).bearer_auth(token)
                .header("Content-Range", format!("bytes */{size}"))
                .header("Content-Length", 0).send().map_err(|_| "Drive upload status unavailable")?;
            match response.status().as_u16() {
                404 | 410 => {
                    std::fs::remove_file(checkpoint).map_err(|_| "Could not clear expired upload session")?;
                    None
                }
                308 => {
                    offset = confirmed_upload_offset(&response, size)?;
                    Some(location)
                }
                200 | 201 => {
                    let id = completed_upload_id(response, replace_id)?;
                    progress(size);
                    return Ok(id);
                }
                _ => return Err(drive_error(response.status(), "Drive upload status failed")),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err("Could not read saved upload session".into()),
    };
    if session.is_none() {
        let location = start_upload_session(client, token, folder, key, name, base, replace_id, size)?;
        let temporary = checkpoint.with_extension("tmp");
        let mut file = std::fs::File::create(&temporary).map_err(|_| "Could not save upload session")?;
        file.write_all(location.as_str().as_bytes()).and_then(|_| file.sync_all())
            .map_err(|_| "Could not save upload session")?;
        drop(file);
        std::fs::rename(temporary, checkpoint).map_err(|_| "Could not publish upload session")?;
        session = Some(location);
    }
    let location = session.unwrap();
    progress(offset);
    let mut file = std::fs::File::open(source).map_err(|_| "Backup source unavailable")?;
    loop {
        let length = DRIVE_CHUNK_SIZE.min(size - offset);
        let end = offset + length - 1;
        file.seek(SeekFrom::Start(offset)).map_err(|_| "Could not seek to Drive upload offset")?;
        let chunk = file.try_clone().map_err(|_| "Could not open Drive upload chunk")?.take(length);
        let response = client.put(location.clone()).bearer_auth(token)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Range", format!("bytes {offset}-{end}/{size}"))
            .header("Content-Length", length)
            .body(reqwest::blocking::Body::sized(chunk, length))
            .send().map_err(|_| "Drive upload interrupted; upload session retained")?;
        match response.status().as_u16() {
            200 | 201 if end + 1 == size => {
                let id = completed_upload_id(response, replace_id)?;
                progress(size);
                return Ok(id);
            }
            308 => {
                let next = confirmed_upload_offset(&response, size)?;
                if next <= offset || next > end + 1 { return Err("Invalid Drive upload progress".into()); }
                offset = next;
                progress(offset);
            }
            _ => return Err(drive_error(response.status(), "Drive chunk upload failed")),
        }
    }
}

fn confirmed_upload_offset(response: &reqwest::blocking::Response, size: u64) -> Result<u64, String> {
    let Some(range) = response.headers().get(reqwest::header::RANGE) else { return Ok(0); };
    range.to_str().ok().and_then(|range| range.strip_prefix("bytes=0-"))
        .and_then(|end| end.parse::<u64>().ok()).and_then(|end| end.checked_add(1))
        .filter(|offset| *offset < size).ok_or_else(|| "Invalid Drive upload range".into())
}

fn completed_upload_id(response: reqwest::blocking::Response, expected: Option<&str>) -> Result<String, String> {
    let result: serde_json::Value = serde_json::from_reader(response).map_err(|_| "Invalid upload response")?;
    let id = result["id"].as_str().filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)))
        .ok_or("Uploaded file ID missing or invalid")?;
    if expected.is_some_and(|expected| expected != id) { return Err("Drive returned a different file ID".into()); }
    Ok(id.to_owned())
}

fn start_upload_session(client: &reqwest::blocking::Client, token: &str, folder: &str, key: &str, name: &str, base: &str, replace_id: Option<&str>, size: u64) -> Result<url::Url, String> {
    let mut metadata = serde_json::json!({"name":name,"appProperties":{"gigaamSnapshot":key}});
    let response = if let Some(id) = replace_id {
        client.patch(format!("{base}/upload/drive/v3/files/{id}?uploadType=resumable&fields=id,size"))
            .bearer_auth(token).header("Content-Type", "application/json")
            .header("X-Upload-Content-Length", size).body(metadata.to_string()).send()
            .map_err(|_| "Drive update initialization failed")?
    } else {
        metadata["parents"] = serde_json::json!([folder]);
        initialize_upload(client,&format!("{base}/upload/drive/v3/files?uploadType=resumable&fields=id,size"),token,&metadata,size)?
    };
    if !response.status().is_success() { return Err(drive_error(response.status(),"Drive rejected upload initialization")); }
    let location = response.headers().get(reqwest::header::LOCATION).and_then(|value| value.to_str().ok()).ok_or("Drive upload URL missing")?;
    upload_session_url(location, base)
}

fn upload_session_url(location: &str, base: &str) -> Result<url::Url, String> {
    if cfg!(test) && base.starts_with("http://127.0.0.1:") {
        let url = url::Url::parse(location).map_err(|_| "Invalid test session")?;
        if url.origin() != url::Url::parse(base).unwrap().origin() { return Err("Untrusted test session".into()); }
        return Ok(url);
    }
    validate_upload_destination(location)
}

fn upload_snapshot_content(client: &reqwest::blocking::Client, token: &str, folder: &str, key: &str, name: &str, path: &std::path::Path, base: &str, progress: std::sync::Arc<dyn Fn(&str,u64,u64)+Send+Sync>, replace_id: Option<&str>) -> Result<String,String> {
    let size = std::fs::metadata(path).map_err(|_| "Backup source unavailable")?.len();
    let location = start_upload_session(client, token, folder, key, name, base, replace_id, size)?;
    let response = put_upload_body_progress(&client,location,&token,path,size,progress.clone())?;
    if !response.status().is_success() { return Err(drive_error(response.status(),"Drive upload failed; local backup retained")); }
    let result: serde_json::Value = serde_json::from_str(&response.text().map_err(|_| "Upload response unavailable")?).map_err(|_| "Invalid upload response")?;
    let id = result["id"].as_str().ok_or("Uploaded file ID missing")?.to_owned();
    if replace_id.is_some_and(|expected| expected != id) { return Err("Drive returned a different file ID".into()); }
    // Independent remote readback: count and SHA256 compare without holding audio in RAM.
    let mut local = std::fs::File::open(path).map_err(|_| "Backup source unavailable")?;
    let mut expected = Sha256::new(); let mut buffer = [0u8;65536];
    loop { let n=local.read(&mut buffer).map_err(|_| "Local verification failed")?; if n==0 {break;} expected.update(&buffer[..n]); }
    let mut response = client.get(format!("{base}/drive/v3/files/{id}?alt=media")).bearer_auth(token).send().map_err(|_| "Remote verification unavailable")?;
    if !response.status().is_success() { return Err(drive_error(response.status(),"Remote verification failed")); }
    let mut actual=Sha256::new(); let mut received=0u64;
    progress("verifying",0,size);let mut last=std::time::Instant::now();
    loop { let n=response.read(&mut buffer).map_err(|_| "Remote verification interrupted")?; if n==0 {break;} received+=n as u64; if received>size{return Err("Remote file size mismatch".into());} actual.update(&buffer[..n]); if last.elapsed().as_millis()>=200{progress("verifying",received,size);last=std::time::Instant::now();} }
    if received!=size || actual.finalize()!=expected.finalize() { return Err("Remote integrity mismatch; local data retained".into()); }
    Ok(id)
}

#[cfg(test)]
fn put_upload_body(client:&reqwest::blocking::Client,location:url::Url,token:&str,path:&std::path::Path,size:u64)->Result<reqwest::blocking::Response,String>{
    put_upload_body_progress(client,location,token,path,size,std::sync::Arc::new(|_,_,_|{}))
}
struct ProgressReader { file:std::fs::File, read:u64, size:u64, progress:std::sync::Arc<dyn Fn(&str,u64,u64)+Send+Sync>, last:std::time::Instant }
impl Read for ProgressReader { fn read(&mut self,buf:&mut [u8])->std::io::Result<usize>{let n=self.file.read(buf)?;self.read+=n as u64;if n==0||self.last.elapsed().as_millis()>=200{(self.progress)("uploading",self.read,self.size);self.last=std::time::Instant::now();}Ok(n)} }
fn put_upload_body_progress(client:&reqwest::blocking::Client,location:url::Url,token:&str,path:&std::path::Path,size:u64,progress:std::sync::Arc<dyn Fn(&str,u64,u64)+Send+Sync>)->Result<reqwest::blocking::Response,String>{
    let file=std::fs::File::open(path).map_err(|_|"Backup source unavailable")?;
    let reader=ProgressReader{file,read:0,size,progress,last:std::time::Instant::now()};
    client.put(location).bearer_auth(token).header(reqwest::header::CONTENT_TYPE,"application/octet-stream").header(reqwest::header::CONTENT_LENGTH,size).body(reqwest::blocking::Body::sized(reader,size)).send().map_err(|_|"Drive upload interrupted; local backup retained".into())
}

fn initialize_upload(client:&reqwest::blocking::Client,endpoint:&str,token:&str,metadata:&serde_json::Value,size:u64)->Result<reqwest::blocking::Response,String>{
    client.post(endpoint).bearer_auth(token).header("Content-Type","application/json").header("X-Upload-Content-Length",size).body(metadata.to_string()).send().map_err(|_|"Drive upload initialization failed".into())
}

#[derive(Deserialize, serde::Serialize, Clone)]
pub struct RemoteFile { pub id: String, pub name: String }

#[derive(serde::Serialize)]
pub struct SnapshotBranch { pub file_id:String,pub original_id:String,pub revision:String,pub concurrent:bool,pub is_head:bool,pub name:String,pub organization:serde_json::Value,pub organization_recording_id:String }

#[cfg(test)]
fn branches_for_group(original:&str,values:Vec<(String,serde_json::Value)>)->Vec<SnapshotBranch>{
    let manifests:Vec<_>=values.iter().map(|(_,value)|value.clone()).collect();
    let heads=crate::drive_outbox::conflict_heads(&manifests);let concurrent=heads.len()>1;
    values.into_iter().filter_map(|(file_id,value)|{
        let revision=value["revision"].as_str()?;
        let is_head=heads.iter().any(|head|head==revision);
        Some(SnapshotBranch{file_id,original_id:original.into(),revision:revision.into(),concurrent:concurrent&&is_head,is_head,name:value["recording"]["source_filename"].as_str().unwrap_or("Recording").to_owned(),organization:value["organization"].clone(),organization_recording_id:value["organization_recording_id"].as_str().or_else(||value["recording"]["id"].as_str()).unwrap_or(original).to_owned()})
    }).collect()
}

#[cfg(test)]
fn validate_revision_graph(values:&[(String,serde_json::Value)])->Result<(),String>{
    let mut parents:std::collections::HashMap<&str,Vec<&str>>=Default::default();
    let mut snapshots:std::collections::HashMap<&str,&serde_json::Value>=Default::default();
    for(_,value)in values{
        let revision=value["revision"].as_str().filter(|revision|!revision.trim().is_empty()).ok_or("Snapshot revision missing")?;
        if let Some(previous)=snapshots.insert(revision,value){if previous!=value{return Err("Conflicting duplicate snapshot revision".into());}}
        let edges:Vec<_>=value["parent_revision"].as_str().into_iter().chain(value["merge_parents"].as_array().into_iter().flatten().filter_map(|v|v.as_str())).collect();
        if let Some(previous)=parents.insert(revision,edges.clone()){if previous!=edges{return Err("Conflicting duplicate snapshot revision".into());}}
    }
    let mut total_visits=0usize;
    for start in parents.keys(){
        let mut stack=vec![(*start,std::collections::HashSet::new())];
        let mut visited=0;
        while let Some((revision,mut path))=stack.pop(){
            visited+=1;total_visits+=1;if visited>100000||total_visits>1000000{return Err("Snapshot ancestry exceeds validation budget".into());}
            if !path.insert(revision){return Err("Cyclic snapshot ancestry".into());}
            if let Some(edges)=parents.get(revision){for parent in edges{stack.push((*parent,path.clone()));}}
        }
    }
    Ok(())
}

fn validate_upload_destination(location:&str)->Result<url::Url,String>{
    let url=url::Url::parse(location).map_err(|_|"Invalid upload URL")?;
    if url.scheme()!="https"||url.host_str()!=Some("www.googleapis.com")||!url.username().is_empty()||url.password().is_some()||url.port_or_known_default()!=Some(443)||!url.path().starts_with("/upload/"){
        return Err("Untrusted Drive upload URL".into());
    }
    Ok(url)
}

#[cfg(test)]
fn snapshot_original_id(value:&serde_json::Value)->Result<&str,String>{
    let valid=|id:&&str| !id.trim().is_empty();
    value["original_recording_id"].as_str().filter(valid)
        .or_else(||value["recording"]["id"].as_str().filter(valid))
        .ok_or_else(||"Snapshot identity missing".into())
}

#[cfg(test)]
pub fn discover_branches()->Result<Vec<SnapshotBranch>,String>{
    Ok(discover_snapshot_tree()?.branches)
}

#[derive(serde::Serialize)]
pub struct SnapshotTree { pub snapshots:Vec<RemoteFile>,pub branches:Vec<SnapshotBranch> }

#[cfg(test)]
pub fn discover_snapshot_tree()->Result<SnapshotTree,String>{
    let files=list_snapshots()?;
    let root=std::env::temp_dir().join(format!("gigaam-drive-discovery-{}",crate::new_id()));
    std::fs::create_dir_all(&root).map_err(|_|"Could not stage snapshot discovery")?;
    let result=(||{
        let mut groups:std::collections::HashMap<String,Vec<(String,serde_json::Value)>>=Default::default();
        let mut manifest_bytes=0u64;
        for file in &files{
            let path=root.join(crate::new_id());download_file(&file.id,&path,8*1024*1024)?;
            manifest_bytes=manifest_bytes.saturating_add(std::fs::metadata(&path).map_err(|_|"Discovery manifest unavailable")?.len());
            if manifest_bytes>64*1024*1024{return Err("Snapshot discovery exceeds 64 MiB metadata budget; no partial conflict result was accepted".into());}
            let value:serde_json::Value=serde_json::from_slice(&std::fs::read(&path).map_err(|_|"Discovery manifest unavailable")?).map_err(|_|"Invalid snapshot manifest")?;
            validate_manifest(&value)?;
            let _=std::fs::remove_file(&path);
            let original=snapshot_original_id(&value)?.to_owned();
            groups.entry(original).or_default().push((file.id.clone(),value));
        }
    let mut branches=Vec::new();
        for(original,values)in groups{
            validate_revision_graph(&values)?;
            branches.extend(branches_for_group(&original,values));
        }
        Ok(SnapshotTree{snapshots:files,branches})
    })();
    let _=std::fs::remove_dir_all(root);result
}

#[cfg(test)]
pub fn list_snapshots() -> Result<Vec<RemoteFile>,String> {
    let folder = ensure_folder()?;
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(60)).redirect(reqwest::redirect::Policy::none()).build().map_err(|_|"HTTP setup failed")?;
    let token = access_token(&client)?;
    list_snapshot_pages(&client,&token,&folder,"https://www.googleapis.com/drive/v3/files")
}

/// Trash only the selected manifest; audio may be shared and is never deleted here.
#[cfg(test)]
pub fn trash_snapshot(id:&str)->Result<(),String>{
    if !list_snapshots()?.iter().any(|file|file.id==id){return Err("Snapshot not found in GigaAM Drive folder".into());}
    let client=reqwest::blocking::Client::builder().timeout(Duration::from_secs(60)).redirect(reqwest::redirect::Policy::none()).build().map_err(|_|"HTTP setup failed")?;
    let token=access_token(&client)?;
    trash_snapshot_api(&client,&token,id,"https://www.googleapis.com/drive/v3/files")
}

#[cfg(test)]
fn trash_snapshot_api(client:&reqwest::blocking::Client,token:&str,id:&str,base:&str)->Result<(),String>{
    if id.is_empty() || !id.bytes().all(|c|c.is_ascii_alphanumeric() || c==b'_' || c==b'-'){return Err("Invalid snapshot ID".into());}
    let endpoint=format!("{base}/{id}");
    let response=client.patch(endpoint).bearer_auth(token).header("Content-Type","application/json").body(r#"{"trashed":true}"#).send().map_err(|_|"Could not move snapshot to Drive trash")?;
    if !response.status().is_success(){return Err(drive_error(response.status(),"Could not move snapshot to Drive trash"));}
    Ok(())
}

#[cfg(test)]
fn list_snapshot_pages(client:&reqwest::blocking::Client,token:&str,folder:&str,base:&str)->Result<Vec<RemoteFile>,String>{
    let mut files = Vec::new(); let mut next = String::new();
    let mut seen=std::collections::HashSet::new();
    loop {
        let mut endpoint=url::Url::parse(base).map_err(|_|"Invalid discovery endpoint")?;
        endpoint.query_pairs_mut().append_pair("q",&format!("'{folder}' in parents and trashed = false and mimeType != 'application/vnd.google-apps.folder'"))
            .append_pair("fields","nextPageToken,files(id,name)").append_pair("pageSize","100");
        if !next.is_empty(){endpoint.query_pairs_mut().append_pair("pageToken",&next);}
        let response=client.get(endpoint).bearer_auth(&token).send().map_err(|_|"Drive discovery unavailable")?;
        if !response.status().is_success(){return Err(drive_error(response.status(),"Drive discovery rejected"));}
        #[derive(Deserialize)] struct Page { files:Vec<RemoteFile>, #[serde(rename="nextPageToken")] next:Option<String> }
        let page:Page=serde_json::from_str(&response.text().map_err(|_|"Drive discovery unavailable")?).map_err(|_|"Invalid discovery response")?;
        files.extend(page.files.into_iter().filter(|file|file.name.ends_with(".json")));
        if seen.len()>1000{return Err("Drive discovery exceeds page budget".into());}
        if files.len()>10000{return Err("Too many snapshots; discovery limit reached".into());}
        match page.next {Some(value)=>{if !seen.insert(value.clone()){return Err("Repeated Drive page cursor".into());}next=value;},None=>break}
    }
    Ok(files)
}

#[cfg(test)]
pub fn download_file(id:&str, destination:&std::path::Path, max_bytes:u64) -> Result<(),String> {
    download_file_with_progress(id,destination,max_bytes,|_,_|{})
}
#[cfg(test)]
pub fn download_file_with_progress(id:&str, destination:&std::path::Path, max_bytes:u64, progress:impl FnMut(u64,Option<u64>)) -> Result<(),String> {
    if id.is_empty() || !id.bytes().all(|c|c.is_ascii_alphanumeric()||c==b'_'||c==b'-'){return Err("Invalid Drive file ID".into());}
    let client=reqwest::blocking::Client::builder().timeout(Duration::from_secs(600)).redirect(reqwest::redirect::Policy::none()).build().map_err(|_|"HTTP setup failed")?;
    let token=access_token(&client)?;
    let response=client.get(format!("https://www.googleapis.com/drive/v3/files/{id}?alt=media")).bearer_auth(token).send().map_err(|_|"Drive download unavailable")?;
    if !response.status().is_success(){return Err(drive_error(response.status(),"Drive download rejected"));}
    let total=response.content_length();
    store_download_with_progress(response,destination,max_bytes,total,progress)
}

fn store_download(mut response:impl Read,destination:&std::path::Path,max_bytes:u64)->Result<(),String>{
    store_download_with_progress(&mut response,destination,max_bytes,None,|_,_|{})
}
fn store_download_with_progress(mut response:impl Read,destination:&std::path::Path,max_bytes:u64,total_hint:Option<u64>,mut progress:impl FnMut(u64,Option<u64>))->Result<(),String>{
    let staged=destination.with_extension(format!("{}.download.partial",crate::new_id()));
    let result=(||{
        let mut output=std::fs::File::create(&staged).map_err(|_|"Could not create download")?;
        let mut buffer=[0u8;65536];let mut total=0u64;
        let mut last=std::time::Instant::now();progress(0,total_hint);
        loop{let n=response.read(&mut buffer).map_err(|_|"Download interrupted")?;if n==0{break;}total+=n as u64;if total>max_bytes{return Err("Download exceeds configured size limit".into());}output.write_all(&buffer[..n]).map_err(|_|"Download write failed")?;if last.elapsed().as_millis()>=200{progress(total,total_hint);last=std::time::Instant::now();}}
        progress(total,total_hint);
        output.sync_all().map_err(|_|"Download flush failed")?;
        if destination.exists(){return Err("Restore destination already exists".into());}
        // Atomic no-clobber publication even if another restore creates the
        // destination after exists() above. Rename replaces files on Unix.
        std::fs::hard_link(&staged,destination).map_err(|_|"Download publication failed or destination exists")?;
        std::fs::remove_file(&staged).map_err(|_|"Download staging cleanup failed")?;Ok(())
    })();
    if result.is_err(){let _=std::fs::remove_file(staged);}result
}

#[cfg(test)]
pub fn validate_merge_selection(original:&str,parents:&[String],branches:&[SnapshotBranch])->Result<(),String>{
    let unique:std::collections::HashSet<_>=parents.iter().collect();
    if parents.len()<2||parents.len()>32||unique.len()!=parents.len(){return Err("Select at least two distinct current revisions".into());}
    if parents.iter().any(|revision|!branches.iter().any(|branch|branch.original_id==original&&branch.revision==*revision&&branch.concurrent)){
        return Err("Conflict changed; refresh Drive backups before resolving".into());
    }
    Ok(())
}

pub fn connect(open: impl FnOnce(String) -> Result<(),String>) -> Result<(),String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|_| "Could not open local callback")?;
    listener.set_nonblocking(true).map_err(|_| "Callback setup failed")?;
    let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr().map_err(|_| "Callback address unavailable")?.port());
    let state = random_secret(); let verifier = random_secret();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut auth = url::Url::parse("https://accounts.google.com/o/oauth2/v2/auth").unwrap();
    auth.query_pairs_mut().extend_pairs([("client_id",CLIENT_ID),("redirect_uri",redirect.as_str()),("response_type","code"),("scope",SCOPE),("state",state.as_str()),("code_challenge",challenge.as_str()),("code_challenge_method","S256"),("access_type","offline"),("prompt","consent")]);
    open(auth.into())?;
    let deadline = Instant::now() + Duration::from_secs(180);
    while Instant::now() < deadline {
        match listener.accept() {
            Ok((mut socket,_)) => {
                socket.set_read_timeout(Some(Duration::from_secs(3))).map_err(|_| "Callback timeout setup failed")?;
                let mut bytes = [0u8;8192]; let size = socket.read(&mut bytes).map_err(|_| "Could not read callback")?;
                let request = String::from_utf8_lossy(&bytes[..size]);
                let target = request.lines().next().and_then(|line| line.strip_prefix("GET ")).and_then(|line| line.strip_suffix(" HTTP/1.1")).unwrap_or("");
                let callback = url::Url::parse(&format!("http://127.0.0.1{target}")).map_err(|_| "Invalid callback")?;
                let params: std::collections::HashMap<_,_> = callback.query_pairs().into_owned().collect();
                if callback.path() != "/callback" || params.get("state") != Some(&state) {
                    let _ = socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"); continue;
                }
                let code = params.get("code").ok_or("Google authorization declined")?;
                #[derive(Deserialize)] struct Tokens { refresh_token: Option<String> }
                let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(30)).redirect(reqwest::redirect::Policy::none()).build().map_err(|_| "HTTP setup failed")?;
                let mut form = vec![("client_id",CLIENT_ID.to_owned()),("redirect_uri",redirect.clone()),("grant_type","authorization_code".into()),("code",code.clone()),("code_verifier",verifier.clone())];
                if let Some(secret) = client_secret() { form.push(("client_secret",secret)); }
                let response = client.post("https://oauth2.googleapis.com/token").form(&form).send().map_err(|_| "Google token exchange unavailable")?;
                if !response.status().is_success() {
                    let status = response.status(); let body = response.text().unwrap_or_default();
                    let message = token_error(status, &body);
                    let page = "Sign-in did not complete. Return to GigaAM Desktop for the error details.";
                    let _ = write!(socket,"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",page.len(),page);
                    return Err(message);
                }
                let tokens: Tokens = serde_json::from_str(&response.text().map_err(|_| "Token response unavailable")?).map_err(|_| "Invalid token response")?;
                credential()?.set_password(&tokens.refresh_token.ok_or("Google did not grant offline access")?).map_err(|_| "Could not save credential securely")?;
                let body = "Connected. You may close this tab and return to GigaAM Desktop.";
                let _ = write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body);
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return Err("Local callback failed".into()),
        }
    }
    Err("Google sign-in timed out".into())
}

pub fn disconnect() -> Result<(),String> {
    let entry = credential()?;
    if let Ok(token) = entry.get_password() {
        let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(15)).build().map_err(|_| "HTTP setup failed")?;
        let response = client.post("https://oauth2.googleapis.com/revoke").form(&[("token",token)]).send().map_err(|_| "Could not revoke Google access; retry or revoke from Google Account")?;
        if !response.status().is_success() { return Err("Google revocation failed".into()); }
        entry.delete_credential().map_err(|_| "Could not delete credential")?;
    }
    Ok(())
}

#[cfg(test)] mod tests {
    #[test]
    fn large_upload_resumes_from_drive_confirmed_byte() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let offset = super::DRIVE_CHUNK_SIZE;
        let size = offset + 3;
        let server = std::thread::spawn(move || {
            for (range, payload, reply) in [
                (format!("bytes */{size}"), &b""[..], format!("308 Resume Incomplete\r\nRange: bytes=0-{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", offset - 1)),
                (format!("bytes {offset}-{}/{size}", size - 1), &b"end"[..], "200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\n{\"id\":\"file\"}".to_owned()),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("PUT /session "));
                let mut actual_range = String::new();
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() { break; }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-range:") {
                        actual_range = value.trim().to_owned();
                    }
                }
                assert_eq!(actual_range, range);
                let mut body = vec![0; payload.len()];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(body, payload);
                write!(stream, "HTTP/1.1 {reply}").unwrap();
            }
        });
        let source = std::env::temp_dir().join(format!("resume-test-{}", crate::new_id()));
        let checkpoint = source.with_extension("session");
        let mut bytes = vec![0; offset as usize];
        bytes.extend_from_slice(b"end");
        std::fs::write(&source, bytes).unwrap();
        std::fs::write(&checkpoint, format!("{base}/session")).unwrap();
        let client = reqwest::blocking::Client::builder().timeout(std::time::Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none()).build().unwrap();
        let offsets = std::cell::RefCell::new(Vec::new());
        let result = super::resume_large_upload(&client, "token", "root", "key", "audio.ogg", &source, &base, Some("file"), size, &checkpoint, &|offset| offsets.borrow_mut().push(offset));
        assert_eq!(offsets.into_inner(), [offset, size]);
        std::fs::remove_file(source).unwrap();
        std::fs::remove_file(checkpoint).unwrap();
        assert_eq!(result.unwrap(), "file");
        server.join().unwrap();
    }
    #[test]
    fn mirror_replaces_existing_file_by_id() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let session = format!("{base}/session");
        let server = std::thread::spawn(move || {
            let key = format!("file-{}", "a".repeat(64));
            let inventory = serde_json::json!({"files": [
                {"id":"personal"},
                {"id":"current", "appProperties":{"gigaamSnapshot":key}}
            ]}).to_string();
            for (expected, response) in [("GET /drive/v3/files?", inventory.as_str()), ("PATCH /upload/drive/v3/files/current?", ""), ("PUT /session ", r#"{"id":"current"}"#), ("GET /drive/v3/files/current?alt=media", "payload")] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                let mut reader = BufReader::new(&stream);
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(expected), "{line}");
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() { break; }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                if expected.starts_with("PUT") { assert_eq!(body, b"payload"); }
                let location = if expected.starts_with("PATCH") { format!("Location: {session}\r\n") } else { String::new() };
                write!(stream, "HTTP/1.1 200 OK\r\n{location}Content-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            }
        });
        let client = reqwest::blocking::Client::builder().timeout(std::time::Duration::from_secs(5)).build().unwrap();
        let path = std::env::temp_dir().join(format!("mirror-test-{}", crate::new_id()));
        std::fs::write(&path, b"payload").unwrap();
        assert_eq!(super::write_mirror_file(&client, "token", &base, "root", "file-new", "gigaam.sqlite3", &path, None, std::sync::Arc::new(|_, _, _| {})).unwrap(), "current");
        std::fs::remove_file(path).unwrap();
        server.join().unwrap();
    }
    #[test]
    fn interrupted_library_upload_reuses_completed_block_before_publication() {
        use super::upload_library_manifest_at;
        use crate::backup_blocks::{store_file, LibraryFile, LibraryManifest};
        use std::{fs, io::{BufRead, BufReader, Read, Write}, net::TcpListener, time::Duration};

        let root = std::env::temp_dir().join(format!("library-upload-{}", crate::new_id()));
        fs::create_dir(&root).unwrap();
        let source = root.join("source");
        let blocks = root.join("blocks");
        let db = rusqlite::Connection::open(&source).unwrap();
        db.execute_batch("CREATE TABLE notes(text TEXT); INSERT INTO notes VALUES ('first'); CREATE TABLE metadata(data BLOB); INSERT INTO metadata VALUES (zeroblob(3145728));").unwrap();
        let snapshot = root.join("snapshot");
        crate::backup_blocks::snapshot_sqlite(&db, &snapshot).unwrap();
        let before = store_file(&snapshot, &blocks).unwrap();
        db.execute("UPDATE notes SET text='later'", []).unwrap();
        fs::remove_file(&snapshot).unwrap();
        crate::backup_blocks::snapshot_sqlite(&db, &snapshot).unwrap();
        drop(db);
        let contents = store_file(&snapshot, &blocks).unwrap();
        let missing: Vec<_> = contents.blocks.iter().filter(|hash| !before.blocks.contains(hash)).collect();
        assert_eq!(missing.len(), 1);
        let hash = missing[0].clone();
        let edited_block = fs::read(blocks.join(&hash)).unwrap();
        assert_eq!(edited_block.len(), crate::backup_blocks::BLOCK_SIZE);
        let manifest_hashes = contents.blocks.clone();
        let manifest = LibraryManifest { version: 1, files: vec![LibraryFile { path: "gigaam.sqlite3".into(), contents }] };
        let manifest_bytes = serde_json::to_string(&manifest).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server_base = base.clone();
        let server = std::thread::spawn(move || {
            let present = format!(r#"{{"files":[{{"sha256Checksum":"{hash}"}}]}}"#);
            let mut steps = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let unique: Vec<_> = manifest_hashes.iter().filter(|item| seen.insert(*item)).collect();
            let split = unique.iter().position(|item| **item == hash).unwrap();
            let unchanged = unique.into_iter().filter(|other| *other != &hash);
            let replies: Vec<_> = unchanged.clone().map(|hash| format!(r#"{{"files":[{{"sha256Checksum":"{hash}"}}]}}"#)).collect();
            let lookups: Vec<_> = unchanged.into_iter().zip(&replies).collect();

            for (_, reply) in &lookups[..split] { steps.push(("GET /drive/v3/files?", "", reply.as_str(), "")); }
            steps.extend([
                ("GET /drive/v3/files?", "", r#"{"files":[]}"#, ""),
                ("GET /drive/v3/files?", "", r#"{"files":[]}"#, ""),
                ("POST /upload/drive/v3/files?", "", "", "/block-session"),
                ("PUT /block-session", "", "", "disconnect"),
            ]);
            for (_, reply) in &lookups[..split] { steps.push(("GET /drive/v3/files?", "", reply.as_str(), "")); }
            steps.push(("GET /drive/v3/files?", "", present.as_str(), ""));
            for (_, reply) in &lookups[split..] { steps.push(("GET /drive/v3/files?", "", reply.as_str(), "")); }
            steps.extend([
                ("GET /drive/v3/files?", "", r#"{"files":[]}"#, ""),
                ("POST /upload/drive/v3/files?", "", "", "/manifest-session"),
                ("PUT /manifest-session", manifest_bytes.as_str(), r#"{"id":"manifest"}"#, ""),
                ("GET /drive/v3/files/manifest?alt=media", "", manifest_bytes.as_str(), ""),
                ("PATCH /drive/v3/files/folder?", r#"{"appProperties":{"currentLibraryManifest":"manifest"}}"#, r#"{"appProperties":{"currentLibraryManifest":"manifest"}}"#, ""),
            ]);
            for (request, expected, response, action) in steps {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(request), "unexpected request: {line}");
                let mut length = 0;
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" { break; }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                if !expected.is_empty() { assert_eq!(body, expected.as_bytes()); }
                if action == "disconnect" {
                    assert_eq!(body, edited_block);
                    println!("SQLite edit HTTP upload: {} block bytes", body.len());
                    continue;
                }
                let location = if action.is_empty() { String::new() } else { format!("Location: {server_base}{action}\r\n") };
                write!(socket, "HTTP/1.1 200 OK\r\n{location}Content-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            }
        });
        let upload = |events: &mut Vec<(String, u64, u64)>| {
            let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
            upload_library_manifest_at(&client, "mock-token", &base, "folder", &manifest, &blocks, &root,
                &mut |path, done, total| events.push((path.to_owned(), done, total)))
        };
        let mut events = Vec::new();
        assert!(upload(&mut events).is_err());
        assert!(!events.iter().any(|(path, _, _)| path == "library.json"));
        events.clear();
        assert_eq!(upload(&mut events).unwrap(), "manifest");
        assert_eq!(events.last(), Some(&("library.json".into(), 1, 1)));
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn partial_library_restore_downloads_only_missing_block() {
        use crate::backup_blocks::{store_file, LibraryFile, LibraryManifest, stage_library_restore_with_fetch};
        use super::download_library_block;
        use std::{fs, io::{BufRead, BufReader, Write}, net::TcpListener, time::Duration};

        let root = std::env::temp_dir().join(format!("library-drive-{}", crate::new_id()));
        let local = root.join("local");
        let blocks = root.join("blocks");
        fs::create_dir_all(&local).unwrap();
        let db = local.join("gigaam.sqlite3");
        rusqlite::Connection::open(&db).unwrap().execute_batch("CREATE TABLE transcriptions (id TEXT, source_path TEXT, audio_path TEXT)").unwrap();
        let database = store_file(&db, &blocks).unwrap();
        fs::remove_file(blocks.join(&database.blocks[0])).unwrap();
        let media = root.join("media");
        fs::write(&media, b"missing media").unwrap();
        let contents = store_file(&media, &blocks).unwrap();
        let hash = contents.blocks[0].clone();
        fs::remove_file(blocks.join(&hash)).unwrap();
        let manifest = LibraryManifest { version: 1, files: vec![
            LibraryFile { path: "gigaam.sqlite3".into(), contents: database },
            LibraryFile { path: "media".into(), contents },
        ]};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (path, body) in [("/drive/v3/files?", r#"{"files":[{"id":"block-id"}]}"#), ("/drive/v3/files/block-id?alt=media", "missing media")] {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("GET {path}")));
                if path.ends_with('?') { assert!(line.contains(&hash)); }
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" { break; }
                }
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
        let staging = root.join("staging");
        let reused = stage_library_restore_with_fetch(&manifest, &blocks, &staging, Some(&local), |hash, size| {
            download_library_block(&client, "mock-token", &base, "folder", &blocks, hash, size)
        }).unwrap();
        assert_eq!(reused, fs::metadata(&db).unwrap().len());
        assert_eq!(fs::read(staging.join("media")).unwrap(), b"missing media");
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn reads_current_library_manifest_and_rejects_corrupt_payload() {
        use super::read_current_library_manifest;
        use sha2::{Digest, Sha256};
        use std::{io::{BufRead, BufReader, Write}, net::TcpListener, time::Duration};

        let manifest = r#"{"version":1,"files":[]}"#;
        for payload in [manifest, r#"{"version":2,"files":[]}"#] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let metadata = serde_json::json!({
                "parents": ["folder"], "trashed": false,
                "appProperties": {"gigaamSnapshot": format!("manifest-{:x}", Sha256::digest(manifest))}
            });
            let server = std::thread::spawn(move || {
                for (path, body) in [
                    ("folder?fields=appProperties", r#"{"appProperties":{"currentLibraryManifest":"current"}}"#.to_owned()),
                    ("current?fields=parents,appProperties,trashed", metadata.to_string()),
                    ("current?alt=media", payload.to_owned()),
                ] {
                    let (mut socket, _) = listener.accept().unwrap();
                    socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut reader = BufReader::new(&mut socket);
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    assert!(line.starts_with(&format!("GET /drive/v3/files/{path} ")));
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" { break; }
                    }
                    write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            });
            let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
            let result = read_current_library_manifest(&client, "mock-token", &base, "folder");
            if payload == manifest {
                assert_eq!(result.unwrap()["version"], 1);
            } else {
                assert_eq!(result.unwrap_err(), "Library manifest checksum mismatch");
            }
            server.join().unwrap();
        }
    }
    #[test]
    fn library_pointer_updates_only_the_dedicated_folder_property() {
        use super::set_current_library_manifest;
        use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener, time::Duration};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("PATCH /drive/v3/files/backup-folder?fields=appProperties "));
            let mut length = None;
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" { break; }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            let expected = serde_json::json!({"appProperties": {"currentLibraryManifest": "manifest-id"}});
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap(), expected);
            let response = expected.to_string();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
        });
        let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
        set_current_library_manifest(&client, "mock-token", &base, "backup-folder", "manifest-id").unwrap();
        server.join().unwrap();
    }
    #[test]
    fn library_block_already_on_drive_needs_no_transfer() {
        use super::upload_library_block;
        use std::{io::Write, net::TcpListener, time::Duration};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hash = "a".repeat(64);
        let remote_hash = hash.clone();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut request = String::new();
            let mut reader = std::io::BufReader::new(&mut socket);
            use std::io::BufRead;
            reader.read_line(&mut request).unwrap();
            assert!(request.starts_with("GET /drive/v3/files?"));
            assert!(request.contains(&format!("block-{remote_hash}")));
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" { break; }
            }
            let body = serde_json::json!({"files": [{"sha256Checksum": remote_hash}]}).to_string();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
        upload_library_block(&client, "mock-token", &base, "folder", std::path::Path::new("unused"), &hash).unwrap();
        server.join().unwrap();
    }
    #[test]
    fn upload_progress_reports_bytes_read_not_remote_acknowledgement() {
        use std::io::Read;
        use std::sync::{Arc,Mutex};
        let path=std::env::temp_dir().join(format!("gigaam-progress-{}",crate::new_id()));
        std::fs::write(&path,b"test payload").unwrap();
        let seen=Arc::new(Mutex::new(Vec::new()));let captured=seen.clone();
        let progress=Arc::new(move|phase:&str,bytes:u64,total:u64|captured.lock().unwrap().push((phase.to_owned(),bytes,total)));
        let mut reader=super::ProgressReader{file:std::fs::File::open(&path).unwrap(),read:0,size:12,progress,last:std::time::Instant::now()};
        let mut bytes=Vec::new();reader.read_to_end(&mut bytes).unwrap();drop(reader);
        assert_eq!(bytes,b"test payload");
        assert_eq!(seen.lock().unwrap().last().unwrap(),&("uploading".to_owned(),12,12));
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn download_progress_reports_received_bytes_and_keeps_destination() {
        let path=std::env::temp_dir().join(format!("gigaam-download-progress-{}",crate::new_id()));
        let mut events=Vec::new();
        super::store_download_with_progress(std::io::Cursor::new(b"example"),&path,32,Some(7),|bytes,total|events.push((bytes,total))).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(),b"example");
        assert_eq!(events.first(),Some(&(0,Some(7))));
        assert_eq!(events.last(),Some(&(7,Some(7))));
        let mut ignored=Vec::new();
        assert!(super::store_download_with_progress(std::io::Cursor::new(b"new"),&path,32,Some(3),|bytes,total|ignored.push((bytes,total))).is_err());
        assert_eq!(std::fs::read(&path).unwrap(),b"example");
        std::fs::remove_file(path).unwrap();
    }
    #[test]fn complete_upload_api_reconciles_retry_without_second_creation(){
        use std::io::{Read,Write};let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();let base=format!("http://{address}");let server_base=base.clone();
        let server=std::thread::spawn(move||{for step in 0..6{
            let(mut socket,_)=listener.accept().unwrap();socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();let mut headers=Vec::new();let mut byte=[0u8;1];while !headers.ends_with(b"\r\n\r\n"){socket.read_exact(&mut byte).unwrap();headers.push(byte[0]);}let headers=String::from_utf8(headers).unwrap().to_lowercase();let length:usize=headers.lines().find_map(|line|line.strip_prefix("content-length: ")).unwrap_or("0").trim().parse().unwrap();let mut body=vec![0;length];socket.read_exact(&mut body).unwrap();
            let(body,extra)=match step{
                0=>{assert!(headers.starts_with("get /drive/v3/files?"));("{\"files\":[]}".to_owned(),String::new())},
                1=>{assert!(headers.starts_with("post /upload/"));let metadata:serde_json::Value=serde_json::from_slice(&body).unwrap();assert_eq!(metadata["appProperties"]["gigaamSnapshot"],"record:rev:0");(String::new(),format!("Location: {server_base}/upload/session\r\n"))},
                2=>{assert!(headers.starts_with("put /upload/session"));assert_eq!(body,b"audio");("{\"id\":\"remote-id\"}".into(),String::new())},
                3|5=>{assert!(headers.starts_with("get /drive/v3/files/remote-id?alt=media"));("audio".into(),String::new())},
                _=>{assert!(headers.starts_with("get /drive/v3/files?"));("{\"files\":[{\"id\":\"remote-id\",\"size\":\"5\"}]}".into(),String::new())}
            };write!(socket,"HTTP/1.1 200 OK\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        }});
        let path=std::env::temp_dir().join(format!("gigaam-api-{}",crate::new_id()));std::fs::write(&path,b"audio").unwrap();let client=reqwest::blocking::Client::new();for _ in 0..2{assert_eq!(super::upload_snapshot_api(&client,"test-token","folder","record:rev:0","audio.ogg",&path,&base).unwrap(),"remote-id");}server.join().unwrap();std::fs::remove_file(path).unwrap();
    }
    #[test]fn http_upload_retry_survives_queue_reopen_and_requires_readback(){
        use std::io::{Read,Write};
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
        let server=std::thread::spawn(move||{
            for step in 0..3{
                let(mut socket,_)=listener.accept().unwrap();socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut request=Vec::new();let mut byte=[0u8;1];while !request.ends_with(b"\r\n\r\n"){socket.read_exact(&mut byte).unwrap();request.push(byte[0]);}
                let headers=String::from_utf8(request).unwrap().to_lowercase();
                if step<2{
                    assert!(headers.starts_with("put /session"));let length:usize=headers.lines().find_map(|line|line.strip_prefix("content-length: ")).unwrap().trim().parse().unwrap();let mut body=vec![0;length];socket.read_exact(&mut body).unwrap();assert_eq!(body,b"immutable audio");
                    let status=if step==0{"503 Service Unavailable"}else{"200 OK"};write!(socket,"HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }else{
                    assert!(headers.starts_with("get /media"));socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\nimmutable audio").unwrap();
                }
            }
        });
        let root=std::env::temp_dir().join(format!("gigaam-http-retry-{}",crate::new_id()));std::fs::create_dir_all(&root).unwrap();let source=root.join("source.ogg");std::fs::write(&source,b"immutable audio").unwrap();let queue_path=root.join("queue.sqlite");
        let client=reqwest::blocking::Client::builder().timeout(std::time::Duration::from_secs(5)).build().unwrap();
        let upload_url=url::Url::parse(&format!("http://{address}/session")).unwrap();
        {let mut queue=crate::drive_outbox::Outbox::open(&queue_path).unwrap();queue.enqueue("revision","immutable").unwrap();queue.run_one(0,|_|{let response=super::put_upload_body(&client,upload_url.clone(),"test-token",&source,15).unwrap();assert_eq!(response.status(),reqwest::StatusCode::SERVICE_UNAVAILABLE);Err(false)}).unwrap();assert_eq!(queue.status().unwrap().synced,0);}
        let mut queue=crate::drive_outbox::Outbox::open(&queue_path).unwrap();
        assert!(!queue.run_one(1,|_|panic!("backoff bypassed")).unwrap());
        queue.run_one(2000,|job|{
            assert_eq!(job.attempts,1);assert_eq!(job.id,"revision");let response=super::put_upload_body(&client,upload_url.clone(),"test-token",&source,15).unwrap();assert!(response.status().is_success());
            let response=client.get(format!("http://{address}/media")).send().unwrap();let restored=root.join("readback.ogg");super::store_download(response,&restored,15).unwrap();assert_eq!(std::fs::read(restored).unwrap(),std::fs::read(&source).unwrap());Ok(())
        }).unwrap();assert_eq!(queue.status().unwrap().synced,1);server.join().unwrap();drop(queue);std::fs::remove_dir_all(root).unwrap();
    }
    #[test]fn cyclic_remote_revision_graph_is_rejected_not_hidden(){
        let cycle=vec![("one".into(),serde_json::json!({"revision":"a","parent_revision":"b"})),("two".into(),serde_json::json!({"revision":"b","parent_revision":"a"}))];assert!(super::validate_revision_graph(&cycle).is_err());
        let valid=vec![("one".into(),serde_json::json!({"revision":"a"})),("two".into(),serde_json::json!({"revision":"b","parent_revision":"a"}))];assert!(super::validate_revision_graph(&valid).is_ok());
    }
    #[test]fn duplicate_revision_requires_identical_snapshot_content(){
        let first=serde_json::json!({"revision":"same","recording":{"id":"a"},"audio":[{"sha256":"one"}]});
        let second=serde_json::json!({"revision":"same","recording":{"id":"a"},"audio":[{"sha256":"two"}]});
        assert!(super::validate_revision_graph(&[("one".into(),first.clone()),("two".into(),second)]).is_err());
        assert!(super::validate_revision_graph(&[("one".into(),first.clone()),("two".into(),first)]).is_ok());
        assert!(super::validate_revision_graph(&[("one".into(),serde_json::json!({"revision":""}))]).is_err());
    }
    #[test]fn historical_snapshots_keep_identity_without_becoming_conflict_heads(){
        let values=vec![("base-file".into(),serde_json::json!({"revision":"base"})),("left-file".into(),serde_json::json!({"revision":"left","parent_revision":"base"})),("right-file".into(),serde_json::json!({"revision":"right","parent_revision":"base"}))];
        let branches=super::branches_for_group("original",values);
        assert_eq!(branches.len(),3);
        let base=branches.iter().find(|item|item.file_id=="base-file").unwrap();assert_eq!(base.original_id,"original");assert_eq!(base.revision,"base");assert!(!base.is_head&&!base.concurrent);
        assert_eq!(branches.iter().filter(|item|item.is_head&&item.concurrent).count(),2);
    }
    #[test]fn snapshot_identity_never_uses_empty_original_id(){
        assert_eq!(super::snapshot_original_id(&serde_json::json!({"original_recording_id":" ","recording":{"id":"recording"}})).unwrap(),"recording");
        assert!(super::snapshot_original_id(&serde_json::json!({"original_recording_id":"","recording":{"id":" "}})).is_err());
        assert_eq!(super::snapshot_original_id(&serde_json::json!({"original_recording_id":"original","recording":{"id":"copy"}})).unwrap(),"original");
    }
    #[test]fn trash_snapshot_sends_only_selected_manifest_to_trash(){
        use std::io::{Read,Write};
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
        let server=std::thread::spawn(move||{let(mut socket,_)=listener.accept().unwrap();socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();let mut data=Vec::new();let mut byte=[0u8;1];while !data.ends_with(b"\r\n\r\n"){socket.read_exact(&mut byte).unwrap();data.push(byte[0]);}let headers=String::from_utf8(data).unwrap();assert!(headers.starts_with("PATCH /files/snapshot-id "));let length=headers.lines().find_map(|line|line.to_lowercase().strip_prefix("content-length: ").and_then(|v|v.parse::<usize>().ok())).unwrap();let mut body=vec![0;length];socket.read_exact(&mut body).unwrap();assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap(),serde_json::json!({"trashed":true}));socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();});
        let client=reqwest::blocking::Client::new();assert!(super::trash_snapshot_api(&client,"token","../bad",&format!("http://{address}/files")).is_err());super::trash_snapshot_api(&client,"token","snapshot-id",&format!("http://{address}/files")).unwrap();server.join().unwrap();
    }
    #[test]fn upload_initialization_contract_sends_snapshot_identity_and_size(){
        use std::io::{Read,Write};let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
        let server=std::thread::spawn(move||{let(mut socket,_)=listener.accept().unwrap();socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();let mut headers=Vec::new();let mut byte=[0u8;1];while !headers.ends_with(b"\r\n\r\n"){socket.read_exact(&mut byte).unwrap();headers.push(byte[0]);}let headers=String::from_utf8(headers).unwrap().to_lowercase();assert!(headers.contains("x-upload-content-length: 5"));assert!(headers.contains("content-type: application/json"));let size:usize=headers.lines().find_map(|s|s.strip_prefix("content-length: ")).unwrap().trim().parse().unwrap();let mut body=vec![0;size];socket.read_exact(&mut body).unwrap();let value:serde_json::Value=serde_json::from_slice(&body).unwrap();assert_eq!(value["appProperties"]["gigaamSnapshot"],"record:revision:0");assert_eq!(value["parents"][0],"folder");socket.write_all(b"HTTP/1.1 200 OK\r\nLocation: https://www.googleapis.com/upload/drive/v3/files?upload_id=test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();});
        let response=super::initialize_upload(&reqwest::blocking::Client::new(),&format!("http://{address}/upload"),"test-token",&serde_json::json!({"name":"audio.ogg","parents":["folder"],"appProperties":{"gigaamSnapshot":"record:revision:0"}}),5).unwrap();assert!(response.status().is_success());assert!(super::validate_upload_destination(response.headers()[reqwest::header::LOCATION].to_str().unwrap()).is_ok());server.join().unwrap();
    }
    #[test]fn token_refresh_http_contract_uses_form_and_redacts_invalid_grant(){
        use std::io::{Read,Write};let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
        let server=std::thread::spawn(move||{for attempt in 0..2{let(mut socket,_)=listener.accept().unwrap();socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();let mut request=Vec::new();let mut byte=[0u8;1];while !request.ends_with(b"\r\n\r\n"){socket.read_exact(&mut byte).unwrap();request.push(byte[0]);}let headers=String::from_utf8(request).unwrap().to_lowercase();let length:usize=headers.lines().find_map(|line|line.strip_prefix("content-length: ")).unwrap().trim().parse().unwrap();let mut body=vec![0;length];socket.read_exact(&mut body).unwrap();let form:std::collections::HashMap<_,_>=url::form_urlencoded::parse(&body).into_owned().collect();assert_eq!(form["grant_type"],"refresh_token");assert_eq!(form["refresh_token"],"test-refresh");assert_eq!(form["client_secret"],"test-secret");let(status,body)=if attempt==0{("200 OK",r#"{"access_token":"test-access"}"#)}else{("400 Bad Request",r#"{"error":"invalid_grant","error_description":"test-secret"}"#)};write!(socket,"HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();}});
        let client=reqwest::blocking::Client::new();let endpoint=format!("http://{address}/token");assert_eq!(super::refresh_access(&client,&endpoint,"test-refresh",Some("test-secret")).unwrap(),"test-access");let error=super::refresh_access(&client,&endpoint,"test-refresh",Some("test-secret")).unwrap_err();assert!(error.contains("invalid_grant"));assert!(!error.contains("test-secret"));server.join().unwrap();
    }
    #[test]fn discovery_http_contract_follows_next_page_and_filters_audio(){
        use std::io::{Read,Write};let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
        let server=std::thread::spawn(move||{for index in 0..2{let(mut socket,_)=listener.accept().unwrap();let mut request=Vec::new();let mut byte=[0u8;1];while !request.ends_with(b"\r\n\r\n"){socket.read_exact(&mut byte).unwrap();request.push(byte[0]);}let request=String::from_utf8(request).unwrap();assert!(request.contains("pageSize=100"));if index==1{assert!(request.contains("pageToken=next-page"));}let body=if index==0{r#"{"files":[{"id":"one","name":"one.json"},{"id":"audio","name":"audio.ogg"}],"nextPageToken":"next-page"}"#}else{r#"{"files":[{"id":"two","name":"two.json"}]}"#};write!(socket,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();}});
        let files=super::list_snapshot_pages(&reqwest::blocking::Client::new(),"test-token","folder",&format!("http://{address}/files")).unwrap();server.join().unwrap();assert_eq!(files.iter().map(|file|file.id.as_str()).collect::<Vec<_>>(),vec!["one","two"]);
    }
    #[test]fn resumable_body_contract_sends_exact_length_and_bytes_over_http(){
        use std::io::{Read,Write};
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
        let server=std::thread::spawn(move||{let(mut socket,_)=listener.accept().unwrap();socket.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();let mut data=Vec::new();let mut byte=[0u8;1];while !data.ends_with(b"\r\n\r\n"){socket.read_exact(&mut byte).unwrap();data.push(byte[0]);}let headers=String::from_utf8(data).unwrap().to_lowercase();assert!(headers.starts_with("put /upload-session"));assert!(headers.contains("authorization: bearer test-only-token"));assert!(headers.contains("content-length: 5"));let mut body=[0u8;5];socket.read_exact(&mut body).unwrap();assert_eq!(&body,b"audio");socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"id\":\"x\"}").unwrap();});
        let path=std::env::temp_dir().join(format!("gigaam-put-{}",crate::new_id()));std::fs::write(&path,b"audio").unwrap();let client=reqwest::blocking::Client::new();let response=super::put_upload_body(&client,url::Url::parse(&format!("http://{address}/upload-session")).unwrap(),"test-only-token",&path,5).unwrap();assert!(response.status().is_success());server.join().unwrap();std::fs::remove_file(path).unwrap();
    }
    #[test]fn upload_session_never_forwards_bearer_to_untrusted_destination(){
        assert!(super::validate_upload_destination("https://www.googleapis.com/upload/drive/v3/files?upload_id=test").is_ok());
        for url in ["http://www.googleapis.com/upload/drive/v3/files","https://evil.example/upload/drive/v3/files","https://www.googleapis.com:8443/upload/drive/v3/files","https://user@www.googleapis.com/upload/drive/v3/files","https://www.googleapis.com/not-upload"]{assert!(super::validate_upload_destination(url).is_err(),"{url}");}
    }
    #[test]fn all_drive_operations_pause_on_unauthorized_not_on_rate_limit(){
        for operation in ["Snapshot retry discovery failed","Remote verification failed","Drive discovery rejected","Drive download rejected"]{
            let unauthorized=super::drive_error(reqwest::StatusCode::UNAUTHORIZED,operation);assert!(unauthorized.contains("revoked"));assert!(!unauthorized.contains("token="));
            let limited=super::drive_error(reqwest::StatusCode::TOO_MANY_REQUESTS,operation);assert!(limited.contains("429"));assert!(!limited.contains("revoked"));
        }
    }
    #[test]fn download_contract_streams_http_body_and_keeps_existing_destination(){
        use std::io::Write;
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();let address=listener.local_addr().unwrap();
        let server=std::thread::spawn(move||{let(mut stream,_)=listener.accept().unwrap();let mut request=[0u8;1024];let _=std::io::Read::read(&mut stream,&mut request);stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\naudio").unwrap();});
        let root=std::env::temp_dir().join(format!("gigaam-http-download-{}",crate::new_id()));std::fs::create_dir_all(&root).unwrap();let path=root.join("audio.ogg");
        let response=reqwest::blocking::get(format!("http://{address}/media")).unwrap();super::store_download(response,&path,5).unwrap();server.join().unwrap();assert_eq!(std::fs::read(&path).unwrap(),b"audio");
        assert!(super::store_download(std::io::Cursor::new(b"other"),&path,5).is_err());assert_eq!(std::fs::read(&path).unwrap(),b"audio");
        assert!(super::store_download(std::io::Cursor::new(b"too large"),&root.join("oversized"),2).is_err());assert!(!root.join("oversized").exists());assert_eq!(std::fs::read_dir(&root).unwrap().count(),1);std::fs::remove_dir_all(root).unwrap();
    }
    #[test]fn concurrent_downloads_publish_exactly_one_complete_payload(){
        let root=std::env::temp_dir().join(format!("gigaam-download-race-{}",crate::new_id()));std::fs::create_dir_all(&root).unwrap();
        let path=root.join("audio.ogg");let barrier=std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles:Vec<_>=[b"left".to_vec(),b"right".to_vec()].into_iter().map(|bytes|{let path=path.clone();let barrier=barrier.clone();std::thread::spawn(move||{barrier.wait();super::store_download(std::io::Cursor::new(bytes),&path,16)})}).collect();
        let results:Vec<_>=handles.into_iter().map(|handle|handle.join().unwrap()).collect();assert_eq!(results.iter().filter(|result|result.is_ok()).count(),1);
        let actual=std::fs::read(&path).unwrap();assert!(actual==b"left"||actual==b"right");assert_eq!(std::fs::read_dir(&root).unwrap().count(),1);std::fs::remove_dir_all(root).unwrap();
    }
    #[test]fn merge_selection_rejects_other_recordings_stale_heads_and_duplicates(){
        let branches=vec![super::SnapshotBranch{file_id:"a".into(),original_id:"record".into(),revision:"left".into(),concurrent:true,is_head:true,name:String::new(),organization:serde_json::Value::Null,organization_recording_id:String::new()},super::SnapshotBranch{file_id:"b".into(),original_id:"record".into(),revision:"right".into(),concurrent:true,is_head:true,name:String::new(),organization:serde_json::Value::Null,organization_recording_id:String::new()}];
        assert!(super::validate_merge_selection("record",&["left".into(),"right".into()],&branches).is_ok());
        assert!(super::validate_merge_selection("other",&["left".into(),"right".into()],&branches).is_err());
        assert!(super::validate_merge_selection("record",&["left".into(),"left".into()],&branches).is_err());
        assert!(super::validate_merge_selection("record",&["left".into(),"stale".into()],&branches).is_err());
    }
    #[test]fn rejects_self_referencing_and_duplicate_merge_parents(){
        let mut value=serde_json::json!({"version":1,"revision":"merged","merge_parents":["left","right"],"audio":[{"original_filename":"audio.ogg","sha256":"a".repeat(64),"bytes":1,"file_id":"id"}]});
        assert!(super::validate_manifest(&value).is_ok());value["merge_parents"]=serde_json::json!(["merged","left"]);assert!(super::validate_manifest(&value).is_err());value["merge_parents"]=serde_json::json!(["left","left"]);assert!(super::validate_manifest(&value).is_err());
    }
    #[test]fn discovery_returns_conflicting_heads_and_historical_ancestor(){
        let values=vec![("base-file".into(),serde_json::json!({"revision":"base"})),("left-file".into(),serde_json::json!({"revision":"left","parent_revision":"base"})),("right-file".into(),serde_json::json!({"revision":"right","parent_revision":"base"}))];
        let branches=super::branches_for_group("recording",values);assert_eq!(branches.len(),3);assert_eq!(branches.iter().filter(|branch|branch.concurrent&&branch.original_id=="recording").count(),2);assert!(branches.iter().any(|branch|branch.file_id=="base-file"&&!branch.is_head));
    }
    #[test]fn rejects_malformed_restore_before_downloading_audio(){
        let mut value=serde_json::json!({"version":1,"audio":[{"original_filename":"microphone.ogg","sha256":"a".repeat(64),"bytes":12,"file_id":"safe-id"}],"tracks":[{"file":"microphone.ogg","offset_seconds":0.5}]});
        assert!(super::validate_manifest(&value).is_ok());
        value["audio"][0]["original_filename"]="../private".into();assert!(super::validate_manifest(&value).is_err());
        value["audio"][0]["original_filename"]="microphone.ogg".into();value["tracks"][0]["offset_seconds"]=(-1).into();assert!(super::validate_manifest(&value).is_err());
    }
    #[test] fn token_error_does_not_expose_response_secrets() {
        let text = super::token_error(reqwest::StatusCode::UNAUTHORIZED, r#"{"error":"invalid_client","error_description":"secret-value","access_token":"private-token"}"#);
        assert!(text.contains("invalid_client")); assert!(!text.contains("secret-value")); assert!(!text.contains("private-token"));
    }
    #[test] fn pkce_secrets_are_unique_and_valid() { let a=super::random_secret();let b=super::random_secret();assert_ne!(a,b);assert_eq!(a.len(),43);assert!(a.bytes().all(|c| c.is_ascii_alphanumeric() || c==b'-' || c==b'_')); }
}
