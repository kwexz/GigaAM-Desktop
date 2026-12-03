pub mod capture_recovery;
pub mod domain;
pub mod export;
pub mod google_drive;
#[cfg(test)]
pub mod drive_outbox;
pub mod backup_blocks;
mod backup_files;
mod note_images;
pub mod finalization;
pub mod live;
pub mod model_manager;
pub mod pipeline;
mod stream_asr;
pub mod queue;
pub mod server;
pub mod storage;
pub mod streaming;
pub mod summarization;
pub mod gguf_runtime;

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use domain::{
    TranscriptSegment, Transcription, TranscriptionKind, TranscriptionStatus,
    suppress_microphone_echo,
};
use export::ExportFormat;
use live::{ArchiveFormat, LiveCapture, LiveSource, LiveStatus, clamp_gain};
mod yandex_disk;
use model_manager::{ModelManager, ModelStatus};
use pipeline::{LiveScanner, NativeFileProcessor};
use queue::process_next;
use storage::Store;
use tauri::Manager;
use tauri::Emitter;

static ID_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static SUMMARY_TASK: Mutex<Option<(String, Arc<AtomicBool>, Option<tokio::sync::oneshot::Sender<()>>)>> = Mutex::new(None);

fn begin_summary(id: &str) -> Result<(Arc<AtomicBool>, tokio::sync::oneshot::Receiver<()>), String> {
    let mut task = SUMMARY_TASK.lock().map_err(|_| "Ошибка суммаризации")?;
    if task.is_some() { return Err("Суммаризация уже выполняется".into()); }
    let cancel = Arc::new(AtomicBool::new(false)); let (tx, rx) = tokio::sync::oneshot::channel();
    *task = Some((id.to_owned(), cancel.clone(), Some(tx))); Ok((cancel, rx))
}
fn end_summary() { if let Ok(mut task) = SUMMARY_TASK.lock() { *task = None; } }
#[tauri::command]
fn cancel_summary(id: String) -> Result<(), String> {
    let mut task = SUMMARY_TASK.lock().map_err(|_| "Ошибка суммаризации")?;
    if let Some((active, cancel, signal)) = task.as_mut() {
        if active == &id { cancel.store(true, Ordering::Release); if let Some(signal) = signal.take() { let _ = signal.send(()); } }
    }
    Ok(())
}
#[cfg(test)]
mod summary_task_tests {
    #[test]
    fn cancellation_is_scoped_and_blocks_restart_until_cleanup() {
        let (cancel, mut rx) = super::begin_summary("one").unwrap();
        super::cancel_summary("other".into()).unwrap();
        assert!(!cancel.load(std::sync::atomic::Ordering::Acquire));
        super::cancel_summary("one".into()).unwrap();
        assert!(cancel.load(std::sync::atomic::Ordering::Acquire));
        assert!(rx.try_recv().is_ok());
        assert!(super::begin_summary("two").is_err());
        super::end_summary();
        assert!(super::begin_summary("two").is_ok());
        super::end_summary();
    }
    #[test]
    fn cancelled_gguf_does_not_start_runtime() {
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let result = crate::gguf_runtime::summarize_cancellable(std::path::Path::new("."), std::path::Path::new("missing.gguf"), "text", "prompt", &cancel);
        assert_eq!(result.unwrap_err(), "Суммаризация остановлена");
    }
}

#[tauri::command]
async fn download_summary_model(app:tauri::AppHandle)->Result<String,String>{let root=app.path().app_data_dir().map_err(|_|"App data unavailable")?;tauri::async_runtime::spawn_blocking(move||gguf_runtime::download_model(&root,|downloaded,total|{let _=app.emit("summary-model-progress",serde_json::json!({"downloaded":downloaded,"total":total}));})).await.map_err(|_|"Model download failed")?}

#[tauri::command]
async fn installed_summary_model(app:tauri::AppHandle)->Result<Option<String>,String>{let root=app.path().app_data_dir().map_err(|_|"App data unavailable")?;tauri::async_runtime::spawn_blocking(move||gguf_runtime::managed_model(&root)).await.map_err(|_|"Model check failed".into())}

#[tauri::command]
async fn summarize_gguf(id:String,model_path:String,prompt:String,app:tauri::AppHandle,state:tauri::State<'_,Arc<Mutex<Store>>>)->Result<String,String>{
    let root=app.path().app_data_dir().map_err(|_|"App data unavailable")?;
    let text=lock_store(&state)?.segments(&id).map_err(|_|"Расшифровка недоступна")?.into_iter().map(|s|s.text).collect::<Vec<_>>().join("\n");
    let (cancel, _rx)=begin_summary(&id)?;
    let result=tauri::async_runtime::spawn_blocking(move||gguf_runtime::summarize_cancellable(&root,std::path::Path::new(&model_path),&text,&prompt,&cancel)).await.map_err(|_|"GGUF task failed".to_owned());
    end_summary(); result?
}

#[tauri::command]
async fn install_summary_runtime(app:tauri::AppHandle)->Result<(),String>{let root=app.path().app_data_dir().map_err(|_|"App data unavailable")?;tauri::async_runtime::spawn_blocking(move||gguf_runtime::install(&root)).await.map_err(|_|"Runtime install task failed")?}

#[tauri::command]
fn set_summary_api_key(key:String,endpoint:String)->Result<(),String>{
    let url=summarization::api_url(&endpoint)?;
    let account=format!("summary-api:{}",url.origin().ascii_serialization());
    let entry=keyring::Entry::new("GigaAM Desktop",&account).map_err(|_|"Хранилище ключей недоступно")?;
    if key.is_empty(){match entry.delete_credential(){Ok(())|Err(keyring::Error::NoEntry)=>Ok(()),Err(_)=>Err("Не удалось удалить ключ".into())}}else{entry.set_password(&key).map_err(|_|"Не удалось сохранить ключ".into())}
}
#[tauri::command]
async fn summarize_api(id:String,endpoint:String,model:String,prompt:String,state:tauri::State<'_,Arc<Mutex<Store>>>)->Result<String,String>{
    let text=lock_store(&state)?.segments(&id).map_err(|_|"Расшифровка недоступна")?.into_iter().map(|s|s.text).collect::<Vec<_>>().join("\n");
    let (_,rx)=begin_summary(&id)?;
    let result=tokio::select! { result=summarization::summarize_http_async(&text,&endpoint,&model,&prompt,false)=>result, _=rx=>Err("Суммаризация остановлена".into()) };
    end_summary(); result
}

#[tauri::command]
async fn list_summary_api_models(endpoint:String,key:String)->Result<Vec<String>,String>{
    tauri::async_runtime::spawn_blocking(move||summarization::list_api_models(&endpoint,&key)).await.map_err(|_|"Ошибка проверки API")?
}

#[tauri::command]
fn load_summary(id: String, app: tauri::AppHandle, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<String, String> {
    let text = lock_store(&state)?.load_summary(&id).map_err(|e| e.to_string())?;
    load_note_images(&app, &text)
}
#[tauri::command]
fn save_summary(id: String, text: String, app: tauri::AppHandle, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<(), String> {
    let text = save_note_images(&app, &text)?;
    lock_store(&state)?.save_summary(&id, &text).map_err(|e| e.to_string())
}
#[tauri::command]
fn load_comments(id: String, app: tauri::AppHandle, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<String, String> {
    let text = lock_store(&state)?.load_comments(&id).map_err(|e| e.to_string())?;
    load_note_images(&app, &text)
}
#[tauri::command]
fn save_comments(id: String, text: String, app: tauri::AppHandle, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<(), String> {
    let text = save_note_images(&app, &text)?;
    lock_store(&state)?.save_comments(&id, &text).map_err(|e| e.to_string())
}
#[tauri::command]
fn save_summary_export(id: String, path: String, app: tauri::AppHandle, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<(), String> {
    std::fs::write(path, load_summary(id, app, state)?).map_err(|e| e.to_string())
}

fn save_note_images(app: &tauri::AppHandle, text: &str) -> Result<String, String> {
    let root = app.path().app_data_dir().map_err(|e| e.to_string())?;
    note_images::externalize(&root, text).map_err(|e| e.to_string())
}

fn load_note_images(app: &tauri::AppHandle, text: &str) -> Result<String, String> {
    let root = app.path().app_data_dir().map_err(|e| e.to_string())?;
    note_images::hydrate(&root, text).map_err(|e| e.to_string())
}

#[tauri::command]
async fn summarize_ollama(id:String,model:Option<String>,prompt:String,state:tauri::State<'_,Arc<Mutex<Store>>>)->Result<String,String>{
    let text=lock_store(&state)?.segments(&id).map_err(|_|"Не удалось прочитать расшифровку")?
        .into_iter().map(|segment|segment.text).collect::<Vec<_>>().join("\n");
    let (_,rx)=begin_summary(&id)?;
    let result=tokio::select! { result=summarization::summarize_http_async(&text,"",model.as_deref().unwrap_or("qwen3.5:4b"),&prompt,true)=>result, _=rx=>Err("Суммаризация остановлена".into()) };
    end_summary(); result
}

#[tauri::command]
async fn list_summary_models()->Result<Vec<String>,String>{
    tauri::async_runtime::spawn_blocking(summarization::local_ollama_models).await.map_err(|_|"Ошибка списка моделей")?
}

#[tauri::command]
async fn google_drive_connect(app: tauri::AppHandle) -> Result<(),String> {
    tauri::async_runtime::spawn_blocking(move || { google_drive::connect(|url| {
        use tauri_plugin_opener::OpenerExt;
        app.opener().open_url(url, None::<String>).map_err(|_| "Could not open system browser".into())
    }) }).await.map_err(|_| "Google connection task failed")?
}
#[tauri::command]
async fn google_drive_disconnect() -> Result<(),String> {
    tauri::async_runtime::spawn_blocking(google_drive::disconnect).await.map_err(|_| "Google disconnect task failed")?
}
#[tauri::command]
fn google_drive_connected() -> bool { google_drive::connected() }

#[tauri::command]
async fn yandex_disk_connection(app: tauri::AppHandle, state: tauri::State<'_, LibraryBackupState>, enabled: bool) -> Result<(), String> {
    let root = app.path().app_data_dir().map_err(|error| error.to_string())?;
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _operation = LibraryBackupOperation::begin(&state)?;
        // Consent to automatic uploads does not carry over to another account.
        std::fs::write(root.join("yandex-backup-automatic"), "0").map_err(|error| error.to_string())?;
        {
            let mut status = state.lock().map_err(|_| "Backup status unavailable")?;
            status.yandex_automatic = false;
            status.yandex_connection_generation = status.yandex_connection_generation.wrapping_add(1);
            status.yandex_last_success_ms = None;
            status.prepared_restore = None;
        }
        if enabled {
            yandex_disk::connect(|url| {
                use tauri_plugin_opener::OpenerExt;
                app.opener().open_url(url, None::<String>).map_err(|_| anyhow::anyhow!("Не удалось открыть браузер"))
            })
        } else { yandex_disk::disconnect() }.map_err(|error| error.to_string())
    }).await.map_err(|_| "Ошибка подключения Яндекс.Диска")?
}

#[tauri::command]
fn yandex_disk_connected() -> bool { yandex_disk::connected() }

#[derive(Default, Clone, serde::Serialize)]
struct LibraryBackupStatus {
    yandex: bool,
    pending_backup: bool,
    progress: LibraryProgress,
    prepared_restore: Option<String>,
    automatic: bool,
    yandex_automatic: bool,
    #[serde(skip)]
    yandex_connection_generation: u64,
    yandex_last_success_ms: Option<i64>,
    running: bool,
    last_success_ms: Option<i64>,
    error: Option<String>,
}

#[derive(Default, Clone, serde::Serialize)]
struct LibraryProgress {
    operation: &'static str,
    current: String,
    total: u64,
    done: u64,
    files: std::collections::BTreeMap<String, (u64, u64)>,
}

fn library_progress(state: &LibraryBackupState, path: &str, done: u64, total: u64) {
    if let Ok(mut status) = state.lock() {
        let progress = &mut status.progress;
        if path.is_empty() {
            progress.total = total;
            if done == total {
                progress.done = total;
            }
        } else {
            // Initial inventory entries don't mark a file as active.
            if done != backup_blocks::INVENTORY_ONLY {
                progress.current = path.into();
            }
            let done = if done == backup_blocks::INVENTORY_ONLY { 0 } else { done };
            let previous = progress.files.insert(path.into(), (done, total));
            progress.done = progress.done.saturating_sub(previous.map_or(0, |entry| entry.0)).saturating_add(done);
        }
    }
}

type LibraryBackupState = Arc<Mutex<LibraryBackupStatus>>;

#[tauri::command]
fn library_backup_status(app: tauri::AppHandle, state: tauri::State<'_, LibraryBackupState>) -> Result<LibraryBackupStatus, String> {
    let mut status = state.lock().map_err(|_| "Backup status unavailable")?.clone();
    status.pending_backup = app.path().app_data_dir().is_ok_and(|root| pending_library_manifest(&root).is_file());
    Ok(status)
}

#[tauri::command]
async fn library_backup_save_now(app: tauri::AppHandle, state: tauri::State<'_, LibraryBackupState>, yandex: Option<bool>) -> Result<(), String> {
    let root = app.path().app_data_dir().map_err(|error| error.to_string())?;
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        if yandex == Some(true) { run_yandex_backup(&root, &state, false) }
        else { run_library_backup(&root, &state, false) }
    }).await.map_err(|_| "Library backup task failed")?
}

fn run_yandex_backup(root: &std::path::Path, state: &LibraryBackupState, automatic: bool) -> Result<(), String> {
        let _operation = LibraryBackupOperation::begin(state)?;
        {
            let mut status = state.lock().map_err(|_| "Backup status unavailable")?;
            if automatic && !status.yandex_automatic { return Err("Автобэкап Яндекс.Диска выключен".into()); }
            status.yandex = true;
            status.progress.operation = "upload";
        }
        let workspace = root.join("library-backup/yandex-capture");
        let result = (|| -> anyhow::Result<()> {
            std::fs::create_dir_all(&workspace)?;
            let store = Store::open_read_only(&root.join("gigaam.sqlite3"))?;
            anyhow::ensure!(!store.has_active()?, "Дождитесь завершения записи и распознавания");
            let capture = workspace.join(new_id());
            std::fs::create_dir(&capture)?;
            let result = (|| {
                let inventory = store.backup_inventory(root, &capture)?;
                let manifest = backup_files::Manifest::from_sources(&inventory)?;
                let sources: Vec<_> = inventory.into_iter().map(|(_, path)| path).collect();
                let progress_state = state.clone();
                yandex_disk::upload(&manifest, &sources, move |path, done, total| library_progress(&progress_state, path, done, total))
            })();
            let _ = std::fs::remove_dir_all(capture);
            result
        })().map_err(|error| error.to_string());
        let mut status = state.lock().map_err(|_| "Backup status unavailable")?;
        match &result {
            Ok(()) => status.yandex_last_success_ms = Some(now_ms()),
            Err(error) => status.error = Some(error.clone()),
        }
        result
}

#[tauri::command]
async fn library_backup_prepare_restore(app: tauri::AppHandle, state: tauri::State<'_, LibraryBackupState>, yandex: Option<bool>) -> Result<String, String> {
    let root = app.path().app_data_dir().map_err(|error| error.to_string())?;
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _operation = LibraryBackupOperation::begin(&state)?;
        {
            let mut status = state.lock().map_err(|_| "Backup status unavailable")?;
            status.yandex = yandex == Some(true);
            status.progress.operation = "restore";
        }
        let cache = root.join("library-backup");
        let parent = cache.join("restores");
        std::fs::create_dir_all(&parent).map_err(|error| error.to_string())?;
        let id = new_id();
        let staging = parent.join(&id);
        let mut progress = |path: &str, done, total| library_progress(&state, path, done, total);
        let result = if yandex == Some(true) { yandex_disk::restore(&staging, &root, &mut progress) } else { google_drive::restore_current_library(
            &cache.join("blocks"), &staging, Some(&root),
            &mut progress,
        ).map(|_| ()).map_err(|error| anyhow::anyhow!(error)) };
        if let Err(error) = result {
            let _ = std::fs::remove_dir_all(&staging);
            let error = error.to_string();
            state.lock().map_err(|_| "Backup status unavailable")?.error = Some(error.clone());
            return Err(error);
        }
        state.lock().map_err(|_| "Backup status unavailable")?.prepared_restore = Some(id.clone());
        Ok(id)
    }).await.map_err(|_| "Library restore task failed")?
}

#[tauri::command]
fn library_backup_apply_restore(app: tauri::AppHandle, state: tauri::State<'_, LibraryBackupState>, store: tauri::State<'_, Arc<Mutex<Store>>>, id: String) -> Result<(), String> {
    let operation = LibraryBackupOperation::begin(state.inner())?;
    let root = app.path().app_data_dir().map_err(|error| error.to_string())?;
    if state.lock().map_err(|_| "Backup status unavailable")?.prepared_restore.as_deref() != Some(&id) {
        return Err("Restore has not been prepared".into());
    }
    if lock_store(&store)?.has_active().map_err(|error| error.to_string())? {
        return Err("Wait for recording and recognition to finish".into());
    }
    let cache = root.join("library-backup");
    let temporary = cache.join(format!("{id}.pending"));
    std::fs::write(&temporary, &id).and_then(|()| std::fs::rename(&temporary, cache.join("pending-restore")))
        .map_err(|error| error.to_string())?;
    std::mem::forget(operation);
    app.restart();
}

// Resume a confirmed switch before any worker opens the library. An existing
// rollback directory records which original entries have already been moved.
fn apply_pending_library_restore(root: &std::path::Path) -> anyhow::Result<()> {
    let cache = root.join("library-backup");
    let pending = cache.join("pending-restore");
    let id = match std::fs::read_to_string(&pending) {
        Ok(id) => id,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "Invalid restore identifier");
    let staging = cache.join("restores").join(&id);
    let rollback = cache.join(format!("previous-{id}"));
    let original_saved = rollback.join("original-saved");
    if !original_saved.try_exists()? {
        anyhow::ensure!(staging.join("gigaam.sqlite3").is_file(), "Prepared library database is missing");
    }
    let old_prefix = staging.canonicalize()?.to_string_lossy().into_owned();
    std::fs::create_dir_all(&rollback)?;
    let entries = ["gigaam.sqlite3-wal", "gigaam.sqlite3-shm", "gigaam.sqlite3-journal", "live", "imports", "images", "gigaam.sqlite3"];
    if !original_saved.try_exists()? {
        let unfinished_backup = pending_library_manifest(root);
        if unfinished_backup.try_exists()? {
            std::fs::rename(unfinished_backup.parent().unwrap(), rollback.join("pending-files-v2"))?;
        }
        for name in entries {
            let source = root.join(name);
            if source.try_exists()? {
                let saved = rollback.join(name);
                anyhow::ensure!(!saved.try_exists()?, "Original and rollback entries both exist: {name}");
                std::fs::rename(source, saved)?;
            }
        }
        std::fs::create_dir(&original_saved)?;
    }
    for name in ["live", "imports", "images", "gigaam.sqlite3"] {
        let source = staging.join(name);
        if source.try_exists()? { std::fs::rename(source, root.join(name))?; }
    }
    let new_prefix = root.canonicalize()?.to_string_lossy().into_owned();
    let mut database = rusqlite::Connection::open_with_flags(root.join("gigaam.sqlite3"), rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let transaction = database.transaction()?;
    let old_prefix = format!("{old_prefix}{}", std::path::MAIN_SEPARATOR);
    let new_prefix = format!("{new_prefix}{}", std::path::MAIN_SEPARATOR);
    for column in ["source_path", "audio_path"] {
        transaction.execute(&format!("UPDATE transcriptions SET {column}=?2 || substr({column},length(?1)+1) WHERE substr({column},1,length(?1))=?1"), rusqlite::params![old_prefix, new_prefix])?;
    }
    transaction.commit()?;
    std::fs::remove_file(pending)?;
    Ok(())
}

#[cfg(test)]
#[test]
fn confirmed_library_restore_resumes_and_preserves_previous_library() {
    use std::fs;
    let root = std::env::temp_dir().join(new_id());
    let cache = root.join("library-backup");
    let staging = cache.join("restores/test");
    let previous = cache.join("previous-test");
    fs::create_dir_all(staging.join("imports")).unwrap();
    fs::create_dir_all(&previous).unwrap();
    fs::write(previous.join("gigaam.sqlite3-wal"), b"already moved").unwrap();
    fs::write(root.join("gigaam.sqlite3"), b"previous database").unwrap();
    let audio = staging.join("imports/test.wav");
    fs::write(&audio, b"restored audio").unwrap();
    let database = rusqlite::Connection::open(staging.join("gigaam.sqlite3")).unwrap();
    database.execute_batch("CREATE TABLE transcriptions (source_path TEXT, audio_path TEXT)").unwrap();
    database.execute("INSERT INTO transcriptions VALUES (?1, ?1)", [audio.canonicalize().unwrap().to_str().unwrap()]).unwrap();
    drop(database);
    apply_pending_library_restore(&root).unwrap();
    assert_eq!(fs::read(root.join("gigaam.sqlite3")).unwrap(), b"previous database");
    fs::write(cache.join("pending-restore"), "test").unwrap();
    apply_pending_library_restore(&root).unwrap();
    assert_eq!(fs::read(previous.join("gigaam.sqlite3")).unwrap(), b"previous database");
    assert_eq!(fs::read(previous.join("gigaam.sqlite3-wal")).unwrap(), b"already moved");
    let database = rusqlite::Connection::open(root.join("gigaam.sqlite3")).unwrap();
    let path: String = database.query_row("SELECT audio_path FROM transcriptions", [], |row| row.get(0)).unwrap();
    assert_eq!(fs::read(path).unwrap(), b"restored audio");
    assert!(!cache.join("pending-restore").exists());
    drop(database);
    fs::remove_dir_all(root).unwrap();
}

struct LibraryBackupOperation<'a>(&'a LibraryBackupState);

impl<'a> LibraryBackupOperation<'a> {
    fn begin(state: &'a LibraryBackupState) -> Result<Self, String> {
        let mut status = state.lock().map_err(|_| "Backup status unavailable")?;
        if status.running { return Err("A library backup or restore is already running".into()); }
        status.running = true;
        status.yandex = false;
        status.error = None;
        status.progress = LibraryProgress::default();
        Ok(Self(state))
    }
}

impl Drop for LibraryBackupOperation<'_> {
    fn drop(&mut self) {
        if let Ok(mut status) = self.0.lock() {
            status.running = false;
            status.progress.current.clear();
        }
    }
}

#[tauri::command]
fn library_backup_set_automatic(app: tauri::AppHandle, state: tauri::State<'_, LibraryBackupState>, enabled: bool, yandex: Option<bool>) -> Result<(), String> {
    let root = app.path().app_data_dir().map_err(|error| error.to_string())?;
    let mut status = state.lock().map_err(|_| "Backup status unavailable")?;
    if yandex == Some(true) && enabled && (status.running || !yandex_disk::connected()) {
        return Err("Подключите Яндекс.Диск и дождитесь завершения текущей операции".into());
    }
    let path = root.join(if yandex == Some(true) { "yandex-backup-automatic" } else { "library-backup-automatic" });
    std::fs::write(path, if enabled { "1" } else { "0" }).map_err(|error| error.to_string())?;
    if yandex == Some(true) { status.yandex_automatic = enabled; }
    else { status.automatic = enabled; }
    Ok(())
}

fn start_library_backup_worker(root: std::path::PathBuf, state: LibraryBackupState) {
    std::thread::spawn(move || {
        let Ok(store) = Store::open_read_only(&root.join("gigaam.sqlite3")) else { return };
        let mut observed = None;
        let mut saved = None;
        let mut yandex_observed = None;
        let mut yandex_saved = None;
        let mut yandex_generation = 0;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(30));
            let pending = pending_library_manifest(&root).is_file();
            let (automatic, yandex_automatic, generation) = state.lock()
                .map(|status| (status.automatic, status.yandex_automatic, status.yandex_connection_generation))
                .unwrap_or_default();
            if generation != yandex_generation {
                yandex_observed = None;
                yandex_saved = None;
                yandex_generation = generation;
            }
            let Ok(version) = store.data_version() else { continue };
            if yandex_automatic && yandex_disk::connected() {
                if library_backup_due(yandex_observed, yandex_saved, version)
                    && run_yandex_backup(&root, &state, true).is_ok() {
                    yandex_saved = Some(version);
                }
                yandex_observed = Some(version);
            } else {
                yandex_observed = None;
                yandex_saved = None;
            }
            if !automatic && !pending {
                observed = None;
                saved = None;
                continue;
            }
            if (pending || library_backup_due(observed, saved, version))
                && google_drive::connected() && run_library_backup(&root, &state, pending).is_ok() {
                if !pending { saved = Some(version); }
            }
            observed = Some(version);
        }
    });
}

fn library_backup_due(observed: Option<i64>, saved: Option<i64>, version: i64) -> bool {
    observed == Some(version) && saved != Some(version)
}

#[cfg(test)]
#[test]
fn library_backup_coalesces_changes_and_retries_unsaved_versions() {
    assert!(!library_backup_due(None, None, 1));
    assert!(!library_backup_due(Some(1), None, 2));
    assert!(library_backup_due(Some(2), None, 2));
    assert!(library_backup_due(Some(2), Some(1), 2));
    assert!(!library_backup_due(Some(2), Some(2), 2));
}

#[cfg(test)]
#[test]
fn library_backup_operation_excludes_parallel_restore_and_releases_on_drop() {
    let state = LibraryBackupState::default();
    let operation = LibraryBackupOperation::begin(&state).unwrap();
    assert!(state.lock().unwrap().running);
    assert!(LibraryBackupOperation::begin(&state).is_err());
    drop(operation);
    assert!(!state.lock().unwrap().running);
    assert!(LibraryBackupOperation::begin(&state).is_ok());
}

fn run_library_backup(root: &std::path::Path, state: &LibraryBackupState, resume_only: bool) -> Result<(), String> {
    let _operation = LibraryBackupOperation::begin(state)?;
    if resume_only && !pending_library_manifest(root).is_file() { return Ok(()); }
    state.lock().map_err(|_| "Backup status unavailable")?.progress.operation = "upload";
    let result = save_library_backup(root, |manifest, workspace, sources| {
        let progress_state = state.clone();
        google_drive::upload_whole_library(manifest, workspace, sources, move |path, done, total| library_progress(&progress_state, path, done, total))
    }).and_then(|()| {
        let verified_at = now_ms();
        let directory = root.join("library-backup");
        let temporary = directory.join(format!("{}.timestamp", new_id()));
        let saved = std::fs::write(&temporary, verified_at.to_string())
            .and_then(|()| std::fs::rename(&temporary, directory.join("last-success-v2")));
        if let Err(error) = saved {
            let _ = std::fs::remove_file(temporary);
            return Err(format!("Backup verified on Drive, but the timestamp could not be saved: {error}"));
        }
        Ok(verified_at)
    });
    let mut status = state.lock().map_err(|_| "Backup status unavailable")?;
    match &result {
        Ok(verified_at) => status.last_success_ms = Some(*verified_at),
        Err(error) => status.error = Some(error.clone()),
    }
    result.map(|_| ())
}

fn pending_library_manifest(root: &std::path::Path) -> std::path::PathBuf {
    root.join("library-backup/pending-files-v2/manifest.json")
}

fn save_library_backup(
    root: &std::path::Path,
    upload: impl FnOnce(&backup_files::Manifest, &std::path::Path, &[PathBuf]) -> Result<(), String>,
) -> Result<(), String> {
    let cache = root.join("library-backup");
    std::fs::create_dir_all(&cache).map_err(|error| error.to_string())?;
    let pending = pending_library_manifest(root);
    let workspace = pending.parent().unwrap();
    let mut previous = None;
    match std::fs::read(&pending) {
        Ok(bytes) => {
            let manifest: backup_files::Manifest = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            manifest.validate().map_err(|error| error.to_string())?;
            let sources = match std::fs::read(workspace.join("sources.json")) {
                Ok(bytes) => {
                    let mut paths: Vec<PathBuf> = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
                    if paths.len() != manifest.files.len() { return Err("Invalid backup source list".into()); }
                    for (file, path) in manifest.files.iter().zip(&mut paths) {
                        if file.path == "gigaam.sqlite3" { *path = workspace.join("gigaam.sqlite3"); }
                    }
                    paths
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound =>
                    (0..manifest.files.len()).map(|index| workspace.join("files").join(index.to_string())).collect(),
                Err(error) => return Err(error.to_string()),
            };
            if manifest.files.iter().zip(&sources).all(|(file, path)| file.matches(path).unwrap_or(false)) {
                previous = Some((manifest, sources));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.to_string()),
    }
    let (manifest, sources) = match previous {
            Some(plan) => plan,
            None => {
                let store = Store::open_read_only(&root.join("gigaam.sqlite3"))
                    .map_err(|error| error.to_string())?;
                if store.has_active().map_err(|error| error.to_string())? {
                    return Err("Library backup will be available when recording and recognition finish".into());
                }
                let staging = cache.join(format!("capture-{}", new_id()));
                std::fs::create_dir(&staging).map_err(|error| error.to_string())?;
                let result = (|| -> anyhow::Result<_> {
                    let inventory = store.backup_inventory(root, &staging)?;
                    let manifest = backup_files::Manifest::from_sources(&inventory)?;
                    let mut sources: Vec<_> = inventory.into_iter().map(|(_, path)| path).collect();
                    std::fs::write(staging.join("sources.json"), serde_json::to_vec(&sources)?)?;
                    std::fs::write(staging.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
                    let obsolete = cache.join(format!("obsolete-{}", new_id()));
                    if pending.is_file() { std::fs::rename(workspace, &obsolete)?; }
                    if let Err(error) = std::fs::rename(&staging, workspace) {
                        if obsolete.is_dir() { std::fs::rename(&obsolete, workspace)?; }
                        return Err(error.into());
                    }
                    if obsolete.is_dir() { let _ = std::fs::remove_dir_all(obsolete); }
                    for (file, path) in manifest.files.iter().zip(&mut sources) {
                        if file.path == "gigaam.sqlite3" { *path = workspace.join("gigaam.sqlite3"); }
                    }
                    Ok((manifest, sources))
                })();
                if result.is_err() { let _ = std::fs::remove_dir_all(staging); }
                result.map_err(|error| error.to_string())?
            }
    };
    upload(&manifest, workspace, &sources)?;
    let completed = cache.join(format!("published-{}", new_id()));
    std::fs::rename(workspace, &completed).map_err(|error| error.to_string())?;
    let _ = std::fs::remove_dir_all(completed);
    Ok(())
}

#[cfg(test)]
#[test]
fn interrupted_backup_reuses_the_same_manifest_until_publication_succeeds() {
    let root = std::env::temp_dir().join(new_id());
    let pending = pending_library_manifest(&root);
    std::fs::create_dir_all(pending.parent().unwrap()).unwrap();
    let workspace = pending.parent().unwrap();
    let database = workspace.join("gigaam.sqlite3");
    std::fs::write(&database, b"snapshot").unwrap();
    let audio = root.join("original.ogg");
    std::fs::write(&audio, b"audio").unwrap();
    let manifest = backup_files::Manifest::from_sources(&[
        ("gigaam.sqlite3".into(), database.clone()),
        ("imports/recording.ogg".into(), audio.clone()),
    ]).unwrap();
    let snapshot = serde_json::to_vec(&manifest).unwrap();
    std::fs::write(&pending, &snapshot).unwrap();
    std::fs::write(workspace.join("sources.json"), serde_json::to_vec(&[&database, &audio]).unwrap()).unwrap();

    // No live database is present: both attempts must use the saved snapshot.
    assert_eq!(save_library_backup(&root, |_, _, _| Err("interrupted".into())), Err("interrupted".into()));
    assert_eq!(std::fs::read(&pending).unwrap(), snapshot);
    save_library_backup(&root, |manifest, workspace, sources| {
        assert_eq!(serde_json::to_vec(manifest).unwrap(), snapshot);
        assert_eq!(sources, &[database, audio.clone()]);
        assert!(!workspace.join("files").exists());
        Ok(())
    }).unwrap();
    assert!(!pending.exists());
    assert_eq!(std::fs::read(audio).unwrap(), b"audio");
    std::fs::remove_dir_all(root).unwrap();
}

struct WorkerHandle(Sender<()>);

struct LiveState {
    lifecycle: Mutex<()>,
    capture: Arc<Mutex<Option<Arc<Mutex<LiveCapture>>>>>,
    handle: Arc<Mutex<Option<live::platform::CaptureHandle>>>,
    inference_stop: Arc<Mutex<Option<Sender<()>>>>,
    inference_thread: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    error: Arc<Mutex<Option<String>>>,
    model_ready: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
    finalizing: AtomicBool,
    finalization_cancel: Mutex<Option<(String, Arc<AtomicBool>)>>,
}

impl LiveState {
    fn new() -> Self {
        Self {
            lifecycle: Mutex::new(()),
            capture: Arc::new(Mutex::new(None)),
            handle: Arc::new(Mutex::new(None)),
            inference_stop: Arc::new(Mutex::new(None)),
            inference_thread: Arc::new(Mutex::new(None)),
            error: Arc::new(Mutex::new(None)),
            model_ready: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            paused: Arc::new(AtomicBool::new(false)),
            finalizing: AtomicBool::new(false),
            finalization_cancel: Mutex::new(None),
        }
    }
}

static BUILD_TAG: &str = "b20261007-26";

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn live_timestamp(now_ms: i64) -> String {
    // Convert Unix time to UTC calendar components without pulling a date-time
    // dependency into the desktop binary.
    let seconds = now_ms.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    let hour = seconds_of_day / 3_600;
    let minute = seconds_of_day / 60 % 60;
    let second = seconds_of_day % 60;
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// Best-effort debug log for the recording lifecycle.
/// Written to `<app_data>/gigaam-debug.log`; failures are silently ignored
/// so logging can never break recording.
pub(crate) fn debug_log(path: &Path, message: &str) {
    use std::io::Write as _;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let _ = writeln!(
            file,
            "[{}.{:03}] {message}",
            now.as_secs(),
            now.subsec_millis()
        );
    }
}

pub(crate) fn debug_log_path(app: &tauri::AppHandle) -> Option<PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|dir| dir.join("gigaam-debug.log"))
}

fn new_id() -> String {
    format!(
        "{}-{}-{}",
        now_ms(),
        std::process::id(),
        ID_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

fn new_live_id(now: i64) -> String {
    let timestamp = live_timestamp(now);
    let sequence = ID_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    if sequence == 0 {
        timestamp
    } else {
        format!("{timestamp}-{sequence}")
    }
}

fn lock_store<'a>(
    state: &'a tauri::State<'_, Arc<Mutex<Store>>>,
) -> Result<MutexGuard<'a, Store>, String> {
    state.lock().map_err(|_| "database lock is poisoned".into())
}

#[tauri::command]
fn enqueue_files(
    paths: Vec<String>,
    use_v4: Option<bool>,
    v4: tauri::State<'_, V4Models>,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
) -> Result<Vec<Transcription>, String> {
    let version = selected_ctc(use_v4, &v4)?.1;
    let mut queued = Vec::with_capacity(paths.len());
    for path in paths {
        let path = PathBuf::from(path);
        let metadata = std::fs::metadata(&path).map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            return Err(format!("not a file: {}", path.display()));
        }
        let created_ms = now_ms();
        let transcription = Transcription {
            id: new_id(),
            kind: TranscriptionKind::File,
            source_filename: path
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or_else(|| "source filename is not valid UTF-8".to_string())?
                .to_owned(),
            source_path: path.to_string_lossy().into_owned(),
            source_size_bytes: metadata.len(),
            source_modified_ms: metadata
                .modified()
                .ok()
                .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
                .map(|value| value.as_millis() as i64)
                .unwrap_or(created_ms),
            created_ms,
            started_ms: None,
            completed_ms: None,
            status: TranscriptionStatus::Queued,
            duration_seconds: None,
            model_version: version.into(),
            error: None,
            audio_path: Some(path.to_string_lossy().into_owned()),
            completed_chunks: 0,
            total_chunks: None,
            queue_visible: true,
        };
        queued.push(transcription);
    }
    lock_store(&state)?
        .enqueue_batch(&queued)
        .map_err(|error| error.to_string())?;
    Ok(queued)
}

#[tauri::command]
async fn installed_diarization_model(app: tauri::AppHandle) -> Result<Option<String>, String> {
    let path = app.path().app_data_dir().map_err(|_| "App data unavailable")?.join("diarization").join("wespeaker-resnet34.onnx");
    tauri::async_runtime::spawn_blocking(move || if diarization::verify_speaker_model(&path).is_ok() { Some(path.to_string_lossy().into_owned()) } else { None })
        .await.map_err(|_| "Model check failed".to_owned())
}

#[tauri::command]
async fn download_diarization_model(app: tauri::AppHandle) -> Result<String, String> {
    let directory = app.path().app_data_dir().map_err(|_| "App data unavailable")?.join("diarization");
    tauri::async_runtime::spawn_blocking(move || diarization::download_speaker_model(&directory).map(|path| path.to_string_lossy().into_owned()).map_err(|error| error.to_string()))
        .await.map_err(|_| "Model download failed".to_owned())?
}

#[tauri::command]
async fn diarize_recording(id: String, model_path: String, speaker_count: Option<usize>, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<(), String> {
    let store = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        diarization::verify_speaker_model(Path::new(&model_path)).map_err(|_| "Модель говорящих не прошла проверку; загрузите поддерживаемую модель".to_owned())?;
        let (record, segments) = {
            let db = store.lock().map_err(|_| "database unavailable")?;
            let record = db.get(&id).map_err(|_| "recording unavailable")?.ok_or("recording not found")?;
            if record.status != TranscriptionStatus::Completed { return Err("Дождитесь завершения распознавания".to_owned()); }
            let segments = db.segments(&id).map_err(|_| "transcript unavailable")?;
            (record, segments)
        };
        let path = record.audio_path.as_deref().unwrap_or(&record.source_path);
        let speakers = diarization::analyze_file_with_count(Path::new(path), Path::new(&model_path), &segments, speaker_count).map_err(|error| format!("Диаризация не выполнена: {error}"))?;
        let mut db = store.lock().map_err(|_| "database unavailable")?;
        if !db.set_speakers_if_unchanged(&segments, &speakers).map_err(|_| "could not save speaker labels")? {
            return Err("Транскрипт изменился во время обработки; повторите попытку".to_owned());
        }
        Ok(())
    }).await.map_err(|_| "diarization worker failed".to_owned())?
}

#[tauri::command]
fn set_phrase_recognition(enabled: bool, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<(), String> {
    lock_store(&state)?.set_phrase_recognition(enabled).map_err(|error| error.to_string())
}

#[tauri::command]
fn get_phrase_recognition(state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<bool, String> {
    lock_store(&state)?.phrase_recognition().map_err(|error| error.to_string())
}

#[tauri::command]
fn start_transcription(
    id: String,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
    worker: tauri::State<'_, WorkerHandle>,
) -> Result<(), String> {
    lock_store(&state)?
        .request_start(&id)
        .map_err(|error| error.to_string())?;
    worker.0.send(()).map_err(|error| error.to_string())
}

fn start_worker(store: Arc<Mutex<Store>>, model_dir: PathBuf) -> WorkerHandle {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut processor = DesktopFileProcessor {
            model_dir,
            loaded: None,
            phrases: true,
        };
        while receiver.recv().is_ok() {
            loop {
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    process_next(&store, &mut processor, now_ms())
                }));
                match outcome {
                    Ok(Ok(true)) => {}
                    Ok(Ok(false)) | Ok(Err(_)) => break,
                    Err(_) => {
                        let _ = store.lock().unwrap().recover_interrupted(now_ms());
                        processor.loaded = None;
                        break;
                    }
                }
            }
        }
    });
    WorkerHandle(sender)
}

const V4_VERSION: &str = "v4_e2e_ctc.int8";

struct V4Models(ModelManager);

#[tauri::command]
async fn stream_model_installed(app: tauri::AppHandle) -> Result<bool, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?.join("models-stream");
    tauri::async_runtime::spawn_blocking(move || model_manager::stream_verified(&dir))
        .await.map_err(|error| error.to_string())
}

#[tauri::command]
async fn download_stream_model(app: tauri::AppHandle) -> Result<(), String> {
    static INSTALL: Mutex<()> = Mutex::new(());
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?.join("models-stream");
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = INSTALL.try_lock().map_err(|_| "Streaming model download already active".to_owned())?;
        model_manager::install_stream(&dir).map_err(|error| error.to_string())
    }).await.map_err(|error| error.to_string())?
}

fn selected_ctc(use_v4: Option<bool>, v4: &V4Models) -> Result<(model_manager::CtcModel, &'static str), String> {
    if use_v4 == Some(true) {
        if !v4.0.status().installed {
            return Err("GigaAM v4 is not installed".into());
        }
        Ok((model_manager::CtcModel::V4, V4_VERSION))
    } else {
        Ok((model_manager::CtcModel::V3, "v3_e2e_ctc.int8"))
    }
}

struct DesktopFileProcessor {
    model_dir: PathBuf,
    loaded: Option<(bool, NativeFileProcessor)>,
    phrases: bool,
}

impl queue::FileProcessor for DesktopFileProcessor {
    fn set_phrase_recognition(&mut self, enabled: bool) {
        self.phrases = enabled;
    }

    fn process(
        &mut self,
        job: &Transcription,
        set_total: &mut dyn FnMut(usize) -> Result<(), String>,
        emit: &mut dyn FnMut(domain::TranscriptSegment) -> Result<(), String>,
        is_cancelled: &dyn Fn() -> Result<bool, String>,
    ) -> Result<f64, String> {
        let use_v4 = job.model_version == V4_VERSION;
        if !self.loaded.as_ref().is_some_and(|(version, _)| *version == use_v4) {
            self.loaded = None;
            let processor = if use_v4 {
                NativeFileProcessor::load_model(&self.model_dir.with_file_name("models-v4"), model_manager::CtcModel::V4, None)
            } else {
                NativeFileProcessor::load(&self.model_dir)
            }.map_err(|error| error.to_string())?;
            self.loaded = Some((use_v4, processor));
        }
        let (_, processor) = self.loaded.as_mut().unwrap();
        queue::FileProcessor::set_phrase_recognition(processor, self.phrases);
        queue::FileProcessor::process(processor, job, set_total, emit, is_cancelled)
    }
}

#[tauri::command]
fn list_queue(state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<Vec<Transcription>, String> {
    lock_store(&state)?
        .list_queue()
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn load_organization(state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<serde_json::Value, String> {
    lock_store(&state)?.load_organization().map_err(|error| error.to_string())
}

#[tauri::command]
fn save_organization(nodes: serde_json::Value, previous: serde_json::Value, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<(), String> {
    let mut store = lock_store(&state)?;
    store.save_organization_if_unchanged(previous, nodes)
}

#[tauri::command]
fn list_history(state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<Vec<Transcription>, String> {
    lock_store(&state)?
        .list_history()
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn search_history(
    query: String,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
) -> Result<Vec<Transcription>, String> {
    lock_store(&state)?
        .search(&query)
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn get_segments(
    id: String,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
) -> Result<Vec<TranscriptSegment>, String> {
    let segments = lock_store(&state)?
        .segments(&id)
        .map_err(|error| error.to_string())?;
    Ok(suppress_microphone_echo(segments))
}

#[tauri::command]
async fn cancel_transcription(
    id: String,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
    live: tauri::State<'_, LiveState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    lock_store(&state)?
        .request_cancel(&id, now_ms())
        .map_err(|error| error.to_string())?;
    if let Some((session, cancel)) = live.finalization_cancel.lock().unwrap().as_ref() {
        if session == &id {
            cancel.store(true, Ordering::Release);
        }
    }
    let active_capture = live.capture.lock().unwrap().as_ref().cloned();
    let active_live = active_capture.is_some_and(|capture| capture.lock().unwrap().id == id);
    if active_live {
        if !live.finalizing.load(Ordering::SeqCst) {
            let _ = stop_live(app).await?;
        }
    }
    Ok(())
}

#[tauri::command]
async fn retry_transcription(
    id: String,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
    worker: tauri::State<'_, WorkerHandle>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    // A live session re-transcribes from its MIXED archive audio (both
    // tracks); reset_for_retry then turns the row into a regular file job.
    let live = lock_store(&state)?
        .get(&id)
        .map_err(|error| error.to_string())?
        .is_some_and(|record| record.kind == TranscriptionKind::Live);
    if live {
        let mix_id = id.clone();
        let mixed = tauri::async_runtime::spawn_blocking(move || mixed_session_audio(mix_id, app))
            .await.map_err(|_| "Audio preparation task failed")??;
        lock_store(&state)?
            .set_audio_path(&id, Some(&mixed))
            .map_err(|error| error.to_string())?;
    }
    lock_store(&state)?
        .reset_for_retry(&id)
        .map_err(|error| error.to_string())?;
    worker.0.send(()).map_err(|error| error.to_string())
}

#[tauri::command]
fn remove_queue_item(id: String, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<(), String> {
    lock_store(&state)?
        .remove_from_queue(&id, now_ms())
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn delete_history(
    id: String,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return Err("invalid transcription ID".into());
    }
    let record = lock_store(&state)?
        .get(&id)
        .map_err(|error| error.to_string())?
        .ok_or("transcription not found")?;
    if matches!(
        record.status,
        TranscriptionStatus::Queued
            | TranscriptionStatus::Preparing
            | TranscriptionStatus::Transcribing
    ) {
        return Err("active transcription cannot be deleted".into());
    }
    if let Ok(data_dir) = app.path().app_data_dir() {
        let directory = data_dir.join("live").join(&id);
        if directory.exists() {
            std::fs::remove_dir_all(directory).map_err(|error| error.to_string())?;
        }
    }
    lock_store(&state)?
        .delete_history(&id)
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn export_transcription(
    id: String,
    format: String,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
) -> Result<String, String> {
    let segments = lock_store(&state)?
        .segments(&id)
        .map_err(|error| error.to_string())?;
    let segments = suppress_microphone_echo(segments);
    let format = match format.as_str() {
        "txt" => ExportFormat::Txt,
        "srt" => ExportFormat::Srt,
        "vtt" => ExportFormat::Vtt,
        "json" => ExportFormat::Json,
        _ => return Err("unsupported export format".into()),
    };
    export::export(&segments, format).map_err(|error| error.to_string())
}

#[tauri::command]
fn save_export(
    id: String,
    format: String,
    path: String,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
) -> Result<(), String> {
    let contents = export_transcription(id, format, state)?;
    std::fs::write(path, contents).map_err(|error| error.to_string())
}

#[tauri::command]
fn session_audio_files(
    id: String,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
    app: tauri::AppHandle,
) -> Result<Vec<String>, String> {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return Err("invalid transcription ID".into());
    }
    let record = lock_store(&state)?
        .get(&id)
        .map_err(|error| error.to_string())?
        .ok_or("transcription not found")?;
    let mut files = Vec::new();
    if let Ok(data_dir) = app.path().app_data_dir() {
        let directory = data_dir.join("live").join(&id);
        if let Ok(entries) = std::fs::read_dir(&directory) {
            for entry in entries.flatten() {
                let path = entry.path();
                if matches!(
                    path.extension().and_then(|ext| ext.to_str()),
                    Some("flac" | "wav" | "mp3" | "ogg")
                ) && !live::is_mixed_archive(&path)
                {
                    files.push(path.to_string_lossy().into_owned());
                }
            }
            files.sort();
        }
    }
    if files.is_empty() {
        if let Some(audio) = record.audio_path.clone().filter(|path| !path.is_empty()) {
            files.push(audio);
        }
    }
    if files.is_empty() && !record.source_path.is_empty() && Path::new(&record.source_path).exists()
    {
        files.push(record.source_path);
    }
    Ok(files)
}

#[tauri::command]
fn clear_transcript(id: String, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<(), String> {
    lock_store(&state)?.clear_transcript(&id).map_err(|error| error.to_string())
}

#[tauri::command]
fn update_segment_group(transcription_id: String, segments: Vec<(usize, String)>, text: String, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<(), String> {
    if text.trim().is_empty() { return Err("Текст не может быть пустым".into()); }
    if !lock_store(&state)?.update_segment_group(&transcription_id, &segments, text.trim()).map_err(|error| error.to_string())? { return Err("Текст изменился, повторите редактирование".into()); }
    Ok(())
}

#[tauri::command]
fn rename_speaker(transcription_id: String, track: domain::SourceTrack, old: Option<String>, name: String, state: tauri::State<'_, Arc<Mutex<Store>>>) -> Result<(), String> {
    let name = name.trim();
    if name.chars().count() > 100 { return Err("Некорректное имя говорящего".into()); }
    lock_store(&state)?.rename_speaker(&transcription_id, track, old.as_deref(), (!name.is_empty()).then_some(name)).map_err(|error| error.to_string())
}

#[tauri::command]
fn update_segment_text(
    transcription_id: String,
    index: usize,
    text: String,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
) -> Result<(), String> {
    let text = text.trim();
    if text.is_empty() || text.len() > 4000 {
        return Err("segment text is empty or too long".into());
    }
    lock_store(&state)?
        .update_segment_text(&transcription_id, index, text)
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn rename_transcription(
    id: String,
    name: String,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 240 || name.contains(['\r', '\n']) {
        return Err("name is empty or too long".into());
    }
    lock_store(&state)?
        .rename(&id, name)
        .map_err(|error| error.to_string())
}

#[derive(serde::Deserialize)]
struct TrackOffset {
    file: String,
    #[serde(default)]
    offset_seconds: f64,
}

#[tauri::command]
async fn prepare_mixed_session_audio(id: String, app: tauri::AppHandle) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || mixed_session_audio(id, app)).await.map_err(|_| "Audio preparation task failed")?
}

fn mixed_session_audio(id: String, app: tauri::AppHandle) -> Result<String, String> {
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return Err("invalid transcription ID".into());
    }
    let directory = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?
        .join("live")
        .join(&id);
    let mut inputs: Vec<PathBuf> = std::fs::read_dir(&directory)
        .map_err(|error| error.to_string())?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("flac" | "wav" | "mp3" | "ogg")
            ) && !live::is_mixed_archive(path)
        })
        .collect();
    inputs.sort();
    if inputs.is_empty() {
        return Err("no archived audio".into());
    }
    if inputs.len() == 1 {
        return Ok(inputs[0].to_string_lossy().into_owned());
    }
    let offsets: std::collections::HashMap<String, f64> =
        live::read_track_manifest(&directory)
            .ok()
            .and_then(|text| serde_json::from_str::<Vec<TrackOffset>>(&text).ok())
            .map(|tracks| {
                tracks
                    .into_iter()
                    .map(|track| (track.file, track.offset_seconds.max(0.0)))
                    .collect()
            })
            .unwrap_or_default();
    let extension = inputs
        .first()
        .and_then(|path| path.extension())
        .and_then(|extension| extension.to_str())
        .unwrap_or("wav")
        .to_ascii_lowercase();
    let tracks: Vec<(PathBuf, f64)> = inputs
        .into_iter()
        .map(|path| {
            let offset = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| offsets.get(name).copied())
                .unwrap_or(0.0);
            (path, offset)
        })
        .collect();
    let started_ms = app.state::<Arc<Mutex<Store>>>().lock().map_err(|error| error.to_string())?
        .get(&id).map_err(|error| error.to_string())?
        .map_or_else(now_ms, |record| record.created_ms);
    let stem = live::mixed_archive_stem(tracks.iter().map(|(path, _)| path.as_path()), started_ms);
    let output = directory.join(format!("{stem}.{extension}"));
    let log_path = debug_log_path(&app);
    let log = |message: &str| {
        if let Some(path) = log_path.as_ref() {
            debug_log(path, message);
        }
    };
    let newest_input = tracks
        .iter()
        .filter_map(|(path, _)| std::fs::metadata(path).ok()?.modified().ok())
        .max();
    let output_fresh = std::fs::metadata(&output)
        .ok()
        .and_then(|meta| meta.modified().ok());
    let rebuild = match (newest_input, output_fresh) {
        (Some(input), Some(output)) => input > output,
        _ => true,
    };
    if rebuild {
        let format = match extension.as_str() {
            "flac" => ArchiveFormat::Flac,
            "mp3" => ArchiveFormat::Mp3,
            "ogg" => ArchiveFormat::Ogg,
            _ => ArchiveFormat::Wav,
        };
        let raw = output.with_extension("mix.raw.partial");
        let result = pipeline::mix_mono_48k_to_raw(&tracks, &raw)
            .and_then(|_| live::encode_raw_48k(&raw, &output, format));
        let _ = std::fs::remove_file(&raw);
        if let Err(error) = result {
            log(&format!("mixed_session_audio failed for {id}: {error}"));
            return Err(error.to_string());
        }
        log(&format!("mixed_session_audio ok for {id}"));
    }
    Ok(output.to_string_lossy().into_owned())
}

#[tauri::command]
fn model_status(models: tauri::State<'_, ModelManager>) -> ModelStatus {
    models.status()
}

#[tauri::command]
fn v4_model_status(models: tauri::State<'_, V4Models>) -> ModelStatus {
    models.0.status()
}

#[tauri::command]
fn download_v4_model(models: tauri::State<'_, V4Models>) -> Result<(), String> {
    models.0.start(None).map_err(|error| error.to_string())
}

#[tauri::command]
fn cancel_v4_model_download(models: tauri::State<'_, V4Models>) {
    models.0.cancel();
}

#[tauri::command]
fn model_directory(models: tauri::State<'_, ModelManager>, v4: tauri::State<'_, V4Models>, use_v4: Option<bool>) -> String {
    let manager = if use_v4 == Some(true) { &v4.0 } else { models.inner() };
    manager.directory().to_string_lossy().into_owned()
}

#[tauri::command]
fn load_summary_settings(state:tauri::State<'_,Arc<Mutex<Store>>>)->Result<Option<serde_json::Value>,String>{
    lock_store(&state)?.summary_settings().map_err(|_|"Settings unavailable")?.map(|value|serde_json::from_str(&value).map_err(|_|"Settings invalid".to_owned())).transpose()
}

#[tauri::command]
fn save_summary_settings(settings:serde_json::Value,state:tauri::State<'_,Arc<Mutex<Store>>>)->Result<(),String>{
    let allowed=["source","endpoint","model","ollama","gguf"];
    let object=settings.as_object().ok_or("Settings invalid")?;
    if object.keys().any(|key|!allowed.contains(&key.as_str()))||object.values().any(|value|!value.is_string())||settings.to_string().len()>16384{return Err("Settings invalid".into());}
    lock_store(&state)?.save_summary_settings(&settings.to_string()).map_err(|_|"Could not save settings".into())
}

#[tauri::command]
fn download_model(
    models: tauri::State<'_, ModelManager>,
    worker: tauri::State<'_, WorkerHandle>,
) -> Result<(), String> {
    let sender = worker.0.clone();
    let (completion_tx, completion_rx) = mpsc::channel();
    models
        .start(Some(completion_tx))
        .map_err(|error| error.to_string())?;
    std::thread::spawn(move || {
        if matches!(completion_rx.recv(), Ok(true)) {
            let _ = sender.send(());
        }
    });
    Ok(())
}

#[tauri::command]
fn cancel_model_download(models: tauri::State<'_, ModelManager>) {
    models.cancel();
}

#[tauri::command]
fn start_live(
    source: LiveSource,
    use_v4: Option<bool>,
    streaming: Option<bool>,
    v4: tauri::State<'_, V4Models>,
    microphone: String,
    archive_format: Option<ArchiveFormat>,
    live_name: Option<String>,
    mic_gain: f32,
    state: tauri::State<'_, Arc<Mutex<Store>>>,
    live: tauri::State<'_, LiveState>,
    app: tauri::AppHandle,
) -> Result<LiveStatus, String> {
    let (ctc, version) = selected_ctc(use_v4, &v4)?;
    let _lifecycle = live
        .lifecycle
        .try_lock()
        .map_err(|_| "live lifecycle transition in progress")?;
    if live.finalizing.load(Ordering::SeqCst) {
        return Err("previous recording is finalizing".into());
    }
    if live.capture.lock().unwrap().is_some() {
        return Err("recording already active".into());
    }
    *live.error.lock().unwrap() = None;
    live.model_ready.store(false, Ordering::Relaxed);
    let log_path = debug_log_path(&app);
    if let Some(path) = log_path.as_ref() {
        if std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0) > 512 * 1024 {
            let _ = std::fs::remove_file(path);
        }
        debug_log(path, "start_live begin");
    }
    if lock_store(&state)?
        .has_active()
        .map_err(|error| error.to_string())?
    {
        return Err("another transcription is active".into());
    }
    let started_ms = now_ms();
    let id = new_live_id(started_ms);
    let directory = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?
        .join("live")
        .join(&id);
    let mut capture_state = LiveCapture::new(
        id.clone(),
        started_ms,
        source,
        (!microphone.is_empty()).then_some(microphone),
        true,
        archive_format.unwrap_or_default(),
        mic_gain,
        directory,
        debug_log_path(&app),
    );
    capture_state
        .initialize_paths()
        .map_err(|error| error.to_string())?;
    let capture = Arc::new(Mutex::new(capture_state));
    let source_filename = live_name
        .filter(|name| {
            !name.trim().is_empty() && name.chars().count() <= 240 && !name.contains(['\r', '\n'])
        })
        .unwrap_or_else(|| format!("Live session {}", live_timestamp(started_ms)));
    let transcription = Transcription {
        id,
        kind: TranscriptionKind::Live,
        source_filename,
        source_path: String::new(),
        source_size_bytes: 0,
        source_modified_ms: started_ms,
        created_ms: started_ms,
        started_ms: Some(started_ms),
        completed_ms: None,
        status: TranscriptionStatus::Transcribing,
        duration_seconds: None,
        model_version: version.into(),
        error: None,
        audio_path: None,
        completed_chunks: 0,
        total_chunks: None,
        queue_visible: true,
    };
    lock_store(&state)?
        .insert_live_session(&transcription)
        .map_err(|error| error.to_string())?;
    let handle = match live::platform::start(capture.clone()) {
        Ok(handle) => handle,
        Err(error) => {
            let mut store = lock_store(&state)?;
            let _ = store.fail_if_not_cancelled(&transcription.id, &error.to_string(), now_ms());
            return Err(error.to_string());
        }
    };
    let status = capture.lock().unwrap().status();
    *live.capture.lock().unwrap() = Some(capture.clone());
    *live.handle.lock().unwrap() = Some(handle);
    if let Some(path) = log_path.as_ref() {
        debug_log(path, "capture threads spawned");
    }
    let store = state.inner().clone();
    let model_dir = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?
        .join(if use_v4 == Some(true) { "models-v4" } else { "models" });
    let (stop_tx, stop_rx) = mpsc::channel();
    let live_id = transcription.id.clone();
    let live_error = live.error.clone();
    let live_ready = live.model_ready.clone();
    let live_gen = live.generation.clone();
    let my_gen = live.generation.fetch_add(1, Ordering::Relaxed) + 1;
    let inference_thread = std::thread::spawn(move || {
        let mut draft = if streaming == Some(true) {
            let result = (|| -> anyhow::Result<_> {
                let mut model = stream_asr::StreamAsr::load(&model_dir.with_file_name("models-stream"))?;
                let mic = model.state(0)?;
                let system = model.state(0)?;
                Ok((model, mic, system))
            })();
            match result {
                Ok(draft) => Some(draft),
                Err(error) => {
                    let _ = app.emit("live-stream-error", error.to_string());
                    None
                }
            }
        } else { None };
        let log = |message: &str| {
            if let Some(path) = log_path.as_ref() {
                debug_log(path, message);
            }
        };
        let mut mic_scanner = match LiveScanner::new() {
            Ok(scanner) => scanner,
            Err(error) => {
                *live_error.lock().unwrap() = Some(error.to_string());
                log("inference thread: scanner init failed");
                return;
            }
        };
        let mut system_scanner = match LiveScanner::new() {
            Ok(scanner) => scanner,
            Err(error) => {
                *live_error.lock().unwrap() = Some(error.to_string());
                log("inference thread: scanner init failed");
                return;
            }
        };
        log("model load begin");
        let load_started = std::time::Instant::now();
        let Ok(mut processor) = NativeFileProcessor::load_model(&model_dir, ctc, Some(2)) else {
            *live_error.lock().unwrap() = Some("Live transcription model is unavailable".into());
            log("model load FAILED");
            return;
        };
        if let Some(enabled) = store.lock().ok().and_then(|store| store.phrase_recognition().ok()) {
            queue::FileProcessor::set_phrase_recognition(&mut processor, enabled);
        }
        log(&format!(
            "model load done in {}s",
            load_started.elapsed().as_secs()
        ));
        live_ready.store(true, Ordering::Relaxed);
        if live_gen.load(Ordering::Relaxed) != my_gen {
            log("stale generation after load, exit");
            return;
        }
        let mut mic_emitted = 0.0;
        let mut system_emitted = 0.0;
        let mut mic_quiet = 0.0;
        let mut system_quiet = 0.0;
        let mut previous_fed = (0_usize, 0_usize);
        let mut last_ctc_tick = std::time::Instant::now();
        let mut last_stats = std::time::Instant::now();
        loop {
            if live_gen.load(Ordering::Relaxed) != my_gen {
                log("stale generation, exit");
                break;
            }
            let stopping = stop_rx.try_recv().is_ok();
            if store
                .lock()
                .unwrap()
                .is_cancelled(&live_id)
                .unwrap_or(false)
            {
                break;
            }
            let (microphone, system, mic_base, system_base) = {
                let capture = capture.lock().unwrap();
                (
                    capture.microphone.clone(),
                    capture.system.clone(),
                    capture.microphone_base_sample,
                    capture.system_base_sample,
                )
            };
            if last_stats.elapsed() > std::time::Duration::from_secs(10) {
                last_stats = std::time::Instant::now();
                let capture = capture.lock().unwrap();
                let avg = |total: u64, n: u64| {
                    if n == 0 { 0 } else { total / 1000 / n }
                };
                log(&format!(
                    "stats mic_fed={} sys_fed={} mic_raw={} sys_raw={} mic_fmt={} sys_fmt={} mic_pkt={} sys_pkt={} mic_it={} sys_it={} mic_ph={}/{}/{}ms+{}to sys_ph={}/{}/{}ms+{}to mic_gap_ms={} sys_gap_ms={} mic_err={} sys_err={} resyncs={}",
                    capture.microphone_base_sample + capture.microphone.len(),
                    capture.system_base_sample + capture.system.len(),
                    capture.mic_raw,
                    capture.sys_raw,
                    capture.mic_format,
                    capture.sys_format,
                    capture.mic_packets,
                    capture.sys_packets,
                    capture.mic_iters,
                    capture.sys_iters,
                    avg(capture.mic_read_us, capture.mic_iters),
                    avg(capture.mic_work_us, capture.mic_iters),
                    avg(capture.mic_lock_us, capture.mic_iters),
                    capture.mic_wait_to,
                    avg(capture.sys_read_us, capture.sys_iters),
                    avg(capture.sys_work_us, capture.sys_iters),
                    avg(capture.sys_lock_us, capture.sys_iters),
                    capture.sys_wait_to,
                    capture.mic_gap_ms,
                    capture.sys_gap_ms,
                    capture.mic_error_packets,
                    capture.sys_error_packets,
                    capture.gap_resyncs
                ));
            }
            if let Err(error) = mic_scanner.push(&microphone, mic_base) {
                *live_error.lock().unwrap() = Some(error.to_string());
                return;
            }
            if let Err(error) = system_scanner.push(&system, system_base) {
                *live_error.lock().unwrap() = Some(error.to_string());
                return;
            }
            let fed = (mic_scanner.fed_input(), system_scanner.fed_input());
            if stopping {
                if let Err(error) = mic_scanner.finish().and_then(|()| system_scanner.finish()) {
                    *live_error.lock().unwrap() = Some(error.to_string());
                    return;
                }
            } else if fed == previous_fed && (draft.is_none() || last_ctc_tick.elapsed().as_millis() < 1000) {
                std::thread::sleep(std::time::Duration::from_millis(if draft.is_some() { 80 } else { 250 }));
                continue;
            }
            previous_fed = fed;
            if let Some((model, mic, system)) = draft.as_mut() {
                let result = model.advance(mic, &mic_scanner, stopping)
                    .and_then(|mic_changed| model.advance(system, &system_scanner, stopping)
                        .map(|system_changed| mic_changed || system_changed));
                match result {
                    Ok(true) => {
                        let _ = app.emit("live-stream-draft", (&live_id, [&mic.text, &system.text]));
                    }
                    Ok(false) => {}
                    Err(error) => {
                        let _ = app.emit("live-stream-error", error.to_string());
                        draft = None;
                    }
                }
            }
            if draft.is_some() && !stopping && last_ctc_tick.elapsed().as_millis() < 1000 {
                std::thread::sleep(std::time::Duration::from_millis(80));
                continue;
            }
            last_ctc_tick = std::time::Instant::now();
            let tick_started = std::time::Instant::now();
            let mut emitted_counts = (0_usize, 0_usize);
            for (scanner, track, emitted, quiet) in [
                (
                    &mut mic_scanner,
                    domain::SourceTrack::Microphone,
                    &mut mic_emitted,
                    &mut mic_quiet,
                ),
                (
                    &mut system_scanner,
                    domain::SourceTrack::System,
                    &mut system_emitted,
                    &mut system_quiet,
                ),
            ] {
                if (track == domain::SourceTrack::Microphone && microphone.is_empty())
                    || (track == domain::SourceTrack::System && system.is_empty())
                {
                    continue;
                }
                let next_index = match store.lock().unwrap().segments(&live_id) {
                    Ok(value) => value.len(),
                    Err(error) => {
                        *live_error.lock().unwrap() = Some(error.to_string());
                        return;
                    }
                };
                match processor.transcribe_live_ready(
                    scanner, &live_id, track, next_index, *emitted, *quiet, stopping,
                ) {
                    Ok((segments, next_emitted, next_quiet)) => {
                        let mut storage = store.lock().unwrap();
                        let count = segments.len();
                        for segment in segments {
                            if let Err(error) = storage.append_segment(&segment) {
                                *live_error.lock().unwrap() = Some(error.to_string());
                                return;
                            }
                        }
                        if track == domain::SourceTrack::Microphone {
                            emitted_counts.0 = count;
                        } else {
                            emitted_counts.1 = count;
                        }
                        *emitted = next_emitted;
                        *quiet = next_quiet;
                    }
                    Err(error) => {
                        *live_error.lock().unwrap() = Some(error.to_string());
                        return;
                    }
                }
            }
            if let Some((_, mic, system)) = draft.as_mut() {
                let before = (mic.text.len(), system.text.len());
                mic.discard_draft_before(mic_emitted);
                system.discard_draft_before(system_emitted);
                if before != (mic.text.len(), system.text.len()) {
                    let _ = app.emit("live-stream-draft", (&live_id, [&mic.text, &system.text]));
                }
            }
            let tick_ms = tick_started.elapsed().as_millis();
            if stopping {
                log(&format!("final flush took {tick_ms}ms"));
            } else if tick_ms > 1500 {
                log(&format!(
                    "slow tick: {tick_ms}ms (mic+{} sys+{} segments)",
                    emitted_counts.0, emitted_counts.1
                ));
            }
            if stopping {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(if draft.is_some() { 80 } else { 1000 }));
        }
        log("inference loop exit");
    });
    *live.inference_stop.lock().unwrap() = Some(stop_tx);
    *live.inference_thread.lock().unwrap() = Some(inference_thread);
    Ok(status)
}

#[tauri::command]
fn list_microphones() -> Result<Vec<String>, String> {
    live::platform::microphones().map_err(|error| error.to_string())
}

#[tauri::command]
fn set_mic_gain(mic_gain: f32, live: tauri::State<'_, LiveState>) -> Result<(), String> {
    let gain = clamp_gain(mic_gain);
    if let Some(capture) = live.capture.lock().unwrap().as_ref() {
        capture
            .lock()
            .map_err(|_| "capture lock is poisoned")?
            .mic_gain = gain;
    }
    Ok(())
}

#[tauri::command]
fn pause_live(live: tauri::State<'_, LiveState>) -> Result<(), String> {
    let _lifecycle = live
        .lifecycle
        .try_lock()
        .map_err(|_| "live lifecycle transition in progress")?;
    if live.finalizing.load(Ordering::SeqCst) {
        return Err("recording is finalizing".into());
    }
    if live.capture.lock().unwrap().is_none() {
        return Err("no active recording".into());
    }
    if let Some(handle) = live.handle.lock().unwrap().take() {
        handle.stop();
        live.paused.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[tauri::command]
fn resume_live(live: tauri::State<'_, LiveState>) -> Result<(), String> {
    let _lifecycle = live
        .lifecycle
        .try_lock()
        .map_err(|_| "live lifecycle transition in progress")?;
    if live.finalizing.load(Ordering::SeqCst) {
        return Err("recording is finalizing".into());
    }
    if live.handle.lock().unwrap().is_some() {
        return Ok(());
    }
    let capture = live
        .capture
        .lock()
        .unwrap()
        .as_ref()
        .cloned()
        .ok_or("no active recording")?;
    let handle = live::platform::start(capture).map_err(|error| error.to_string())?;
    *live.handle.lock().unwrap() = Some(handle);
    live.paused.store(false, Ordering::Relaxed);
    Ok(())
}

#[tauri::command]
fn live_status(live: tauri::State<'_, LiveState>) -> Option<LiveStatus> {
    let capture = live.capture.lock().unwrap().as_ref().cloned()?;
    let mut status = capture.lock().unwrap().status();
    if let Some(error) = live.error.lock().unwrap().clone() {
        status.error = Some(error);
    }
    status.model_ready = live.model_ready.load(Ordering::Relaxed);
    status.paused = live.paused.load(Ordering::Relaxed);
    Some(status)
}

#[tauri::command]
fn live_finalizing(live: tauri::State<'_, LiveState>) -> bool {
    live.finalizing.load(Ordering::SeqCst)
}

#[tauri::command]
async fn stop_live(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    let stop_requested = std::time::Instant::now();
    // Native joins and archive encoding must never execute on the webview
    // command thread. The session remains guarded until durable completion.
    let (acknowledge, acknowledgement) = tokio::sync::oneshot::channel();
    tauri::async_runtime::spawn_blocking(move || {
        let mut acknowledge = Some(acknowledge);
        let result = (|| -> Result<Vec<String>, String> {
            let live = app.state::<LiveState>();
            let lifecycle = live
                .lifecycle
                .try_lock()
                .map_err(|_| "live lifecycle transition in progress")?;
            let _guard = finalization::FinalizationClaim::acquire(&live.finalizing)
                .ok_or("recording is already finalizing")?;
            let capture = live
                .capture
                .lock()
                .map_err(|_| "capture lock poisoned")?
                .as_ref()
                .cloned()
                .ok_or("no active recording")?;
            let id = capture
                .lock()
                .map_err(|_| "capture lock poisoned")?
                .id
                .clone();
            let cancel = capture
                .lock()
                .map_err(|_| "capture lock poisoned")?
                .finalization_cancel
                .clone();
            *live.finalization_cancel.lock().unwrap() = Some((id.clone(), cancel.clone()));
            if app
                .state::<Arc<Mutex<Store>>>()
                .lock()
                .map_err(|_| "store lock poisoned")?
                .is_cancelled(&id)
                .map_err(|error| error.to_string())?
            {
                cancel.store(true, Ordering::Release);
            }
            drop(lifecycle);
            // Stop device ingress even if writing finalization metadata fails.
            // Otherwise an error could leave an invisible recording running.
            if let Some(handle) = live.handle.lock().unwrap().as_ref() {
                handle.request_stop();
            }
            let persistence_start = app
                .state::<Arc<Mutex<Store>>>()
                .lock()
                .map_err(|_| "store lock poisoned")?
                .begin_live_finalization(&id, now_ms())
                .map_err(|error| error.to_string());
            let result = finalization::finish_after_acknowledgement(
                || {
                    if let Some(path) = debug_log_path(&app) {
                        debug_log(
                            &path,
                            &format!(
                                "stop_ack_ms={} session={id} persistence_started={}",
                                stop_requested.elapsed().as_millis(),
                                persistence_start.is_ok()
                            ),
                        );
                    }
                    // Device ingress is already stopping, so the UI may regain control even
                    // when the finalization marker could not be written. The background
                    // finalizer still attempts the archive and reports/persists its error.
                    if let Some(sender) = acknowledge.take() {
                        let _ = sender.send(Ok(Vec::new()));
                    }
                },
                || {
                    stop_live_blocking(
                        app.state::<Arc<Mutex<Store>>>(),
                        app.state::<LiveState>(),
                        app.state::<WorkerHandle>(),
                        app.clone(),
                    )
                },
            );
            if let Err(error) = &result {
                // No new session can start while this claim is held. Clear only
                // the failed session, recovering a poisoned slot for future use.
                {
                    let mut slot = live
                        .capture
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if slot.as_ref().is_some_and(|capture| {
                        capture
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .id
                            == id
                    }) {
                        slot.take();
                    }
                }
                live.capture.clear_poison();
                *live
                    .error
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.clone());
                if let Ok(mut store) = app.state::<Arc<Mutex<Store>>>().lock() {
                    let _ = store.fail_if_not_cancelled(&id, error, now_ms());
                }
            }
            let status_result = app
                .state::<Arc<Mutex<Store>>>()
                .lock()
                .map_err(|_| "store lock poisoned")?
                .finish_live_finalization(&id, result.is_ok(), now_ms())
                .map_err(|error| error.to_string());
            *live.finalization_cancel.lock().unwrap() = None;
            status_result?;
            if let Some(path) = debug_log_path(&app) {
                debug_log(
                    &path,
                    &format!(
                        "stop_finalization_ms={} session={id}",
                        stop_requested.elapsed().as_millis()
                    ),
                );
            }
            persistence_start?;
            result
        })();
        if let Some(sender) = acknowledge.take() {
            let _ = sender.send(result.clone());
        }
        if let Err(error) = result {
            if let Some(path) = debug_log_path(&app) {
                debug_log(&path, &format!("Live finalization failed: {error}"));
            }
        }
    });
    acknowledgement
        .await
        .map_err(|_| "Live finalizer stopped before acknowledging capture shutdown".to_string())?
}

fn stop_live_blocking(
    state: tauri::State<'_, Arc<Mutex<Store>>>,
    live: tauri::State<'_, LiveState>,
    worker: tauri::State<'_, WorkerHandle>,
    app: tauri::AppHandle,
) -> Result<Vec<String>, String> {
    struct NotifyWorkerOnExit(Sender<()>);
    impl Drop for NotifyWorkerOnExit {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    let _notify = NotifyWorkerOnExit(worker.0.clone());
    let log_path = debug_log_path(&app);
    let log = |message: &str| {
        if let Some(path) = log_path.as_ref() {
            debug_log(path, message);
        }
    };
    log("stop_live begin");
    live.paused.store(false, Ordering::Relaxed);
    if let Some(handle) = live.handle.lock().unwrap().take() {
        handle.stop();
    }
    log("capture stopped");
    if let Some(stop) = live.inference_stop.lock().unwrap().take() {
        let _ = stop.send(());
    }
    if let Some(thread) = live.inference_thread.lock().unwrap().take() {
        // Completion is reported only after the final inference flush. The
        // previous three-second detach left live records visibly incomplete.
        let waited = std::time::Instant::now();
        if thread.join().is_err() {
            *live.error.lock().unwrap() =
                Some("Live inference worker panicked; audio archive preserved".into());
        }
        log(&format!(
            "inference final flush joined in {}ms",
            waited.elapsed().as_millis()
        ));
    }
    let live_error = live.error.lock().unwrap().take();
    let capture = live
        .capture
        .lock()
        .unwrap()
        .take()
        .ok_or("no active recording")?;
    let mut capture = capture.lock().map_err(|_| "capture lock is poisoned")?;
    let id = capture.id.clone();
    let capture_error = capture.error.clone();
    let duration = (now_ms() - capture.started_ms) as f64 / 1000.0;
    let files = match capture.finish() {
        Ok(files) => files,
        Err(error) => {
            let mut store = lock_store(&state)?;
            if store.is_cancelled(&id).unwrap_or(false) {
                let _ = store.acknowledge_cancel(&id, now_ms());
            } else {
                let _ = store.fail_if_not_cancelled(&id, &error.to_string(), now_ms());
            }
            // LiveCapture owns exact staged-output rollback. Do not delete
            // legacy filenames here: they may be valid recovery archives.
            drop(capture);
            *live.capture.lock().unwrap() = None;
            let _ = worker.0.send(());
            return Err(error.to_string());
        }
    }
    .into_iter()
    .map(|path| path.to_string_lossy().into_owned())
    .collect();
    let mut store = lock_store(&state)?;
    if let Some(error) = live_error.or(capture_error) {
        if store.is_cancelled(&id).unwrap_or(false) {
            let _ = store.acknowledge_cancel(&id, now_ms());
        } else {
            let _ = store.fail_if_not_cancelled(&id, &error, now_ms());
        }
        drop(capture);
        *live.capture.lock().unwrap() = None;
        let _ = worker.0.send(());
        return Err(error);
    }
    if store.is_cancelled(&id).unwrap_or(false) {
        let _ = store.acknowledge_cancel(&id, now_ms());
        drop(capture);
        *live.capture.lock().unwrap() = None;
        let _ = worker.0.send(());
        return Ok(files);
    }
    if let Err(error) =
        store.complete_live_archive(&id, duration, files.first().map(String::as_str), now_ms())
    {
        let message = format!("Audio archive saved but final metadata commit failed: {error}");
        let _ = store.fail_if_not_cancelled(&id, &message, now_ms());
        let _ = worker.0.send(());
        return Err(message);
    }
    if let Err(error) = capture.cleanup_committed_raw() {
        log(&format!("committed archive raw cleanup deferred: {error}"));
    }
    drop(capture);
    *live.capture.lock().unwrap() = None;
    let _ = worker.0.send(());
    log("stop_live completed");
    Ok(files)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir)?;
            apply_pending_library_restore(&data_dir)?;
            let mut store = Store::open(data_dir.join("gigaam.sqlite3"))?;
            store.recover_interrupted(now_ms())?;
            store.migrate_mixed_archives(&data_dir)?;
            let store = Arc::new(Mutex::new(store));
            let model_dir = data_dir.join("models");
            let worker = start_worker(store.clone(), model_dir.clone());
            worker.0.send(()).map_err(std::io::Error::other)?;
            app.manage(store);
            let last_success_ms = std::fs::read_to_string(data_dir.join("library-backup/last-success-v2"))
                .ok().and_then(|value| value.parse().ok());
            let automatic = std::fs::read_to_string(data_dir.join("library-backup-automatic")).is_ok_and(|value| value == "1");
            let yandex_automatic = std::fs::read_to_string(data_dir.join("yandex-backup-automatic")).is_ok_and(|value| value == "1");
            let backup = Arc::new(Mutex::new(LibraryBackupStatus { last_success_ms, automatic, yandex_automatic, ..Default::default() }));
            start_library_backup_worker(data_dir.clone(), backup.clone());
            app.manage(backup);
            app.manage(worker);
            app.manage(ModelManager::new(model_dir));
            app.manage(V4Models(ModelManager::for_model(data_dir.join("models-v4"), model_manager::CtcModel::V4)));
            app.manage(LiveState::new());
            if let Some(path) = app
                .path()
                .app_data_dir()
                .ok()
                .map(|dir| dir.join("gigaam-debug.log"))
            {
                debug_log(&path, &format!("app started {BUILD_TAG}"));
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            library_backup_status,
            library_backup_prepare_restore,
            library_backup_apply_restore,
            library_backup_set_automatic,
            library_backup_save_now,
            summarize_ollama,
            cancel_summary,
            list_summary_models,
            install_summary_runtime,
            download_summary_model,
            installed_summary_model,
            summarize_gguf,
            summarize_api,
            list_summary_api_models,
            set_summary_api_key,
            load_summary,
            save_summary,
            load_comments,
            save_comments,
            save_summary_export,
            google_drive_connect,
            google_drive_disconnect,
            google_drive_connected,
            yandex_disk_connection,
            yandex_disk_connected,
            load_organization,
            save_organization,
            enqueue_files,
            start_transcription,
            set_phrase_recognition,
            get_phrase_recognition,
            diarize_recording,
            download_diarization_model,
            installed_diarization_model,
            list_queue,
            list_history,
            search_history,
            get_segments,
            cancel_transcription,
            retry_transcription,
            remove_queue_item,
            delete_history,
            export_transcription,
            save_export,
            session_audio_files,
            prepare_mixed_session_audio,
            update_segment_text,
            rename_speaker,
            update_segment_group,
            clear_transcript,
            rename_transcription,
            start_live,
            set_mic_gain,
            pause_live,
            resume_live,
            list_microphones,
            live_status,
            stop_live,
            live_finalizing,
            model_status,
            v4_model_status,
            download_v4_model,
            download_stream_model,
            stream_model_installed,
            cancel_v4_model_download,
            model_directory,
            load_summary_settings,
            save_summary_settings,
            download_model,
            cancel_model_download,
        ])
        .run(tauri::generate_context!())
        .expect("error while building tauri application");
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;


    #[test]
    fn generated_ids_are_unique() {
        let ids: HashSet<_> = (0..100).map(|_| super::new_id()).collect();
        assert_eq!(ids.len(), 100);
    }

    #[test]
    fn live_timestamp_has_filename_safe_utc_shape() {
        assert_eq!(super::live_timestamp(0), "19700101-000000");
        assert_eq!(super::live_timestamp(1_700_000_000_000), "20231114-221320");
    }
}
mod speaker_features;
mod diarization;
