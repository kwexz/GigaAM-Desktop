use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{
    StatusCode,
    blocking::{Body, Client, Response},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::backup_files::{self, Manifest};

const REDIRECT: &str = "http://127.0.0.1:49173/callback";
const API: &str = "https://cloud-api.yandex.net/v1/disk/resources";
const ROOT: &str = "app:/gigaam-library-v2";
const MIRROR: &str = "app:/gigaam-library-v2/library";
const MIRROR_POINTER_PREFIX: &str = "library:";

struct UploadReader<R, F> {
    reader: R,
    report: F,
    sent: u64,
    size: u64,
    last_report: Instant,
}

impl<R: Read, F: FnMut(u64)> Read for UploadReader<R, F> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.reader.read(buffer)?;
        self.sent += count as u64;
        if self.sent == self.size || self.last_report.elapsed() >= Duration::from_millis(200) {
            (self.report)(self.sent);
            self.last_report = Instant::now();
        }
        Ok(count)
    }
}

#[test]
fn upload_reports_progress_before_the_entire_body_is_read() {
    let updates = std::cell::RefCell::new(Vec::new());
    let mut reader = UploadReader {
        reader: &b"abcdefgh"[..],
        report: |sent| updates.borrow_mut().push(sent),
        sent: 0,
        size: 8,
        last_report: Instant::now() - Duration::from_secs(1),
    };
    let mut buffer = [0; 4];
    reader.read_exact(&mut buffer).unwrap();
    assert_eq!(*updates.borrow(), [4]);
    reader.read_exact(&mut buffer).unwrap();
    assert_eq!(*updates.borrow(), [4, 8]);
}
const DEFAULT_CLIENT_ID: &str = "f0ba01c8d8934df09052536909bd44fb";
const TOKEN_URL: &str = "https://oauth.yandex.ru/token";

#[derive(Deserialize)]
struct Token {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
}

#[derive(serde::Serialize, Deserialize)]
struct Authorization {
    access_token: String,
    refresh_token: Option<String>,
    expires_at_ms: Option<i64>,
    client_id: String,
}

#[test]
fn refresh_preserves_token_when_provider_does_not_rotate_it() {
    let token = serde_json::from_str(r#"{"access_token":"new","expires_in":3600}"#).unwrap();
    let auth = Authorization::from_token(token, "client".into(), Some("previous".into()));
    assert_eq!(auth.access_token, "new");
    assert_eq!(auth.refresh_token.as_deref(), Some("previous"));
    assert!(auth.expires_at_ms.unwrap() > crate::now_ms());
}

impl Authorization {
    fn from_token(token: Token, client_id: String, previous_refresh: Option<String>) -> Self {
        Self {
            access_token: token.access_token,
            refresh_token: token.refresh_token.or(previous_refresh),
            expires_at_ms: token
                .expires_in
                .map(|seconds| crate::now_ms().saturating_add(seconds.saturating_mul(1000))),
            client_id,
        }
    }

    fn save(&self) -> Result<()> {
        credential()?
            .set_password(&serde_json::to_string(self)?)
            .map_err(|_| anyhow!("Не удалось сохранить токен Яндекс.Диска"))
    }

    fn refresh(self, client: &Client, endpoint: &str) -> Result<Self> {
        let refresh_token = self
            .refresh_token
            .ok_or_else(|| anyhow!("Подключите Яндекс.Диск заново, чтобы обновить доступ"))?;
        let response = client
            .post(endpoint)
            .timeout(Duration::from_secs(30))
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &self.client_id),
                ("refresh_token", &refresh_token),
            ])
            .send()
            .map_err(|_| anyhow!("Не удалось связаться с Яндекс OAuth"))?;
        if matches!(response.status().as_u16(), 400 | 401 | 403) {
            return Err(anyhow!(
                "Яндекс OAuth не обновил доступ. Подключите Яндекс.Диск заново"
            ));
        }
        let token = checked(response)?
            .json()
            .map_err(|_| anyhow!("Некорректный ответ Яндекс OAuth"))?;
        Ok(Self::from_token(token, self.client_id, Some(refresh_token)))
    }
}

fn client_id() -> String {
    std::env::var("GIGAAM_YANDEX_CLIENT_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            option_env!("GIGAAM_YANDEX_CLIENT_ID")
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| DEFAULT_CLIENT_ID.to_owned())
}

fn credential() -> Result<keyring::Entry> {
    keyring::Entry::new("GigaAM Desktop", "yandex-disk-access-token")
        .map_err(|_| anyhow!("Хранилище учётных данных недоступно"))
}

pub fn connected() -> bool {
    credential()
        .and_then(|entry| Ok(entry.get_password()?))
        .is_ok()
}

pub fn disconnect() -> Result<()> {
    match credential()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => Err(anyhow!("Не удалось удалить токен Яндекс.Диска")),
    }
}

fn http() -> Result<Client> {
    Ok(Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(3600))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

pub fn connect(open: impl FnOnce(String) -> Result<()>) -> Result<()> {
    let id = client_id();
    let listener =
        TcpListener::bind("127.0.0.1:49173").map_err(|_| anyhow!("Порт OAuth 49173 занят"))?;
    listener.set_nonblocking(true)?;
    let state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let verifier = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = url::Url::parse("https://oauth.yandex.ru/authorize")?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", id.as_str()),
        ("redirect_uri", REDIRECT),
        ("response_type", "code"),
        ("scope", "cloud_api:disk.app_folder"),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("force_confirm", "yes"),
    ]);
    open(url.into())?;
    let deadline = Instant::now() + Duration::from_secs(180);
    while Instant::now() < deadline {
        let mut socket = match listener.accept() {
            Ok((socket, _)) => socket,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        socket.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut bytes = [0; 8192];
        let Ok(size) = socket.read(&mut bytes) else {
            continue;
        };
        let request = String::from_utf8_lossy(&bytes[..size]);
        let Some(target) = request
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("GET "))
            .and_then(|line| line.split_once(' '))
            .map(|(target, _)| target)
        else {
            continue;
        };
        let Ok(callback) = url::Url::parse(&format!("http://127.0.0.1:49173{target}")) else {
            continue;
        };
        let params: std::collections::HashMap<_, _> = callback.query_pairs().collect();
        if callback.path() != "/callback"
            || params.get("state").map(|value| value.as_ref()) != Some(state.as_str())
        {
            continue;
        }
        let result = (|| -> Result<()> {
            let code = params
                .get("code")
                .ok_or_else(|| anyhow!("Доступ к Яндекс.Диску не предоставлен"))?;
            let response = http()?
                .post(TOKEN_URL)
                .timeout(Duration::from_secs(30))
                .form(&[
                    ("client_id", id.as_str()),
                    ("grant_type", "authorization_code"),
                    ("code", code.as_ref()),
                    ("redirect_uri", REDIRECT),
                    ("code_verifier", &verifier),
                ])
                .send()
                .map_err(|_| anyhow!("Не удалось связаться с Яндекс OAuth"))?;
            let token: Token = checked(response)?
                .json()
                .map_err(|_| anyhow!("Некорректный ответ Яндекс OAuth"))?;
            Disk {
                client: http()?,
                token: token.access_token.clone(),
                api: API.to_owned(),
            }
            .request(reqwest::Method::GET, "", "app:/")?
            .error_for_status()
            .map_err(|_| anyhow!("Нет доступа к папке приложения Яндекс.Диска"))?;
            Authorization::from_token(token, id.clone(), None).save()?;
            Ok(())
        })();
        let message = if result.is_ok() {
            "Connected. Return to GigaAM Desktop."
        } else {
            "Authorization failed. Return to GigaAM Desktop."
        };
        let _ = write!(
            socket,
            "HTTP/1.1 200 OK\r\nCache-Control: no-store\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
            message.len()
        );
        return result;
    }
    Err(anyhow!("Время подключения Яндекс.Диска истекло"))
}

fn checked(response: Response) -> Result<Response> {
    let status = response.status();
    ensure!(
        status != StatusCode::UNAUTHORIZED,
        "Подключите Яндекс.Диск заново: доступ истёк или отозван"
    );
    ensure!(status.is_success(), "Яндекс.Диск: HTTP {status}");
    Ok(response)
}

struct Disk {
    client: Client,
    token: String,
    api: String,
}

#[cfg(test)]
#[test]
fn metadata_contract_distinguishes_missing_expired_and_verified_objects() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}/resources", server.local_addr().unwrap());
    let mock = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader};
        for (status, body) in [
            ("404 Not Found", ""),
            ("401 Unauthorized", "private response"),
            ("200 OK", r#"{"sha256":"abc","size":3}"#),
        ] {
            let (mut socket, _) = server.accept().unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut request = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                request.push_str(&line);
            }
            assert!(request.starts_with("GET /resources?path=app%3A%2Fobject HTTP/1.1"));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: oauth fixture\r\n")
            );
            write!(
                socket,
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let disk = Disk {
        client: http().unwrap(),
        token: "fixture".into(),
        api,
    };
    assert!(!disk.matches("app:/object", "abc", 3).unwrap());
    let error = disk
        .matches("app:/object", "abc", 3)
        .unwrap_err()
        .to_string();
    assert!(error.contains("Подключите Яндекс.Диск заново"));
    assert!(!error.contains("private response"));
    assert!(disk.matches("app:/object", "abc", 3).unwrap());
    mock.join().unwrap();
}

impl Disk {
    fn new() -> Result<Self> {
        let stored = credential()?
            .get_password()
            .map_err(|_| anyhow!("Подключите Яндекс.Диск"))?;
        let client = http()?;
        // Existing installations stored only the access token.
        let token = if stored.starts_with('{') {
            let mut auth: Authorization = serde_json::from_str(&stored)
                .map_err(|_| anyhow!("Подключите Яндекс.Диск заново"))?;
            ensure!(
                auth.client_id == client_id(),
                "OAuth-клиент изменился. Подключите Яндекс.Диск заново"
            );
            let expires_soon = auth
                .expires_at_ms
                .is_some_and(|expires| expires <= crate::now_ms().saturating_add(60_000));
            let rejected = if expires_soon {
                false
            } else {
                let response = client
                    .get(API)
                    .query(&[("path", "app:/")])
                    .header("Authorization", format!("OAuth {}", auth.access_token))
                    .timeout(Duration::from_secs(30))
                    .send()
                    .map_err(|_| anyhow!("Яндекс.Диск недоступен"))?;
                if response.status() == StatusCode::UNAUTHORIZED {
                    true
                } else {
                    checked(response)?;
                    false
                }
            };
            if expires_soon || rejected {
                auth = auth.refresh(&client, TOKEN_URL)?;
                auth.save()?;
            }
            auth.access_token
        } else {
            stored
        };
        Ok(Self {
            client,
            token,
            api: API.to_owned(),
        })
    }

    fn request(&self, method: reqwest::Method, suffix: &str, path: &str) -> Result<Response> {
        self.client
            .request(method, format!("{}{suffix}", self.api))
            .header("Authorization", format!("OAuth {}", self.token))
            .query(&[("path", path)])
            .timeout(Duration::from_secs(30))
            .send()
            .map_err(|_| anyhow!("Яндекс.Диск недоступен"))
    }

    fn link(&self, suffix: &str, path: &str, overwrite: bool) -> Result<url::Url> {
        #[derive(Deserialize)]
        struct Link {
            href: String,
        }
        let mut request = self
            .client
            .get(format!("{}{suffix}", self.api))
            .timeout(Duration::from_secs(30))
            .header("Authorization", format!("OAuth {}", self.token))
            .query(&[("path", path)]);
        if suffix == "/upload" {
            request = request.query(&[("overwrite", overwrite)]);
        }
        let link: Link = checked(
            request
                .send()
                .map_err(|_| anyhow!("Не удалось получить ссылку Яндекс.Диска"))?,
        )?
        .json()
        .map_err(|_| anyhow!("Некорректная ссылка Яндекс.Диска"))?;
        let url =
            url::Url::parse(&link.href).map_err(|_| anyhow!("Некорректная ссылка Яндекс.Диска"))?;
        ensure!(
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.host_str().is_some_and(
                    |host| host.ends_with(".yandex.net") || host.ends_with(".yandex.ru")
                ),
            "Неизвестный адрес передачи Яндекс.Диска"
        );
        Ok(url)
    }

    fn put(&self, path: &str, body: Body, overwrite: bool) -> Result<()> {
        let url = self.link("/upload", path, overwrite)?;
        checked(self.client.put(url).body(body).send().map_err(|error| {
            if error.is_timeout() {
                anyhow!("Истекло время ожидания отправки файла на Яндекс.Диск")
            } else {
                anyhow!("Загрузка на Яндекс.Диск прервана")
            }
        })?)?;
        Ok(())
    }

    fn get(&self, path: &str) -> Result<Response> {
        let url = self.link("/download", path, false)?;
        checked(
            self.client
                .get(url)
                .send()
                .map_err(|_| anyhow!("Скачивание с Яндекс.Диска прервано"))?,
        )
    }

    fn matches(&self, path: &str, sha: &str, size: u64) -> Result<bool> {
        #[derive(Deserialize)]
        struct Metadata {
            sha256: Option<String>,
            size: Option<u64>,
        }
        let response = self.request(reqwest::Method::GET, "", path)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        let meta: Metadata = checked(response)?
            .json()
            .map_err(|_| anyhow!("Некорректные метаданные Яндекс.Диска"))?;
        Ok(meta.sha256.as_deref() == Some(sha) && meta.size == Some(size))
    }

    fn verify_upload(&self, path: &str, sha: &str, size: u64) -> Result<()> {
        // A successful PUT can be HTTP 202: wait for verified metadata before publication.
        for delay in [0, 1, 2, 4, 8, 15] {
            if delay != 0 {
                std::thread::sleep(Duration::from_secs(delay));
            }
            if self.matches(path, sha, size)? {
                return Ok(());
            }
        }
        Err(anyhow!(
            "Яндекс.Диск не подтвердил контрольную сумму загрузки"
        ))
    }
}

pub fn upload(
    manifest: &Manifest,
    sources: &[PathBuf],
    progress: impl Fn(&str, u64, u64) + Send + Sync + 'static,
) -> Result<()> {
    manifest.validate()?;
    ensure!(
        manifest.files.len() == sources.len(),
        "Некорректный список файлов копии"
    );
    let disk = Disk::new()?;
    let mut folders = std::collections::BTreeSet::from([
        ROOT.to_owned(),
        MIRROR.to_owned(),
        format!("{ROOT}/manifests"),
    ]);
    for file in &manifest.files {
        for (index, _) in file.path.match_indices('/') {
            folders.insert(format!("{MIRROR}/{}", &file.path[..index]));
        }
    }
    // A parent is a strict prefix of each child and sorts before it.
    for folder in folders {
        let response = disk.request(reqwest::Method::PUT, "", &folder)?;
        if response.status() != StatusCode::CONFLICT {
            checked(response)?;
        }
    }
    let progress = std::sync::Arc::new(progress);
    let total = manifest
        .files
        .iter()
        .try_fold(1u64, |total, file| {
            total.checked_add(file.size)?.checked_add(1)
        })
        .ok_or_else(|| anyhow!("Слишком большой объём резервной копии"))?;
    progress("", 0, total);
    for file in &manifest.files {
        progress(
            &file.path,
            crate::backup_blocks::INVENTORY_ONLY,
            file.size + 1,
        );
    }
    for (file, source) in manifest.files.iter().zip(sources) {
        let path = format!("{MIRROR}/{}", file.path);
        let total = file.size + 1;
        progress(&file.path, 0, total);
        if !disk.matches(&path, &file.sha256, file.size)? {
            ensure!(
                file.matches(source)?,
                "Файл изменился во время подготовки копии"
            );
            let report = progress.clone();
            let name = file.path.clone();
            let reader = UploadReader {
                reader: fs::File::open(source)?,
                report: move |sent| report(&name, sent, total),
                sent: 0,
                size: file.size,
                last_report: Instant::now(),
            };
            disk.put(&path, Body::sized(reader, file.size), true)?;
            progress(&file.path, file.size, total);
            disk.verify_upload(&path, &file.sha256, file.size)?;
        }
        progress(&file.path, total, total);
    }
    let bytes = serde_json::to_vec(manifest)?;
    let hash = format!("{:x}", Sha256::digest(&bytes));
    let path = format!("{ROOT}/manifests/{hash}.json");
    if !disk.matches(&path, &hash, bytes.len() as u64)? {
        let size = bytes.len() as u64;
        disk.put(&path, bytes.into(), true)?;
        disk.verify_upload(&path, &hash, size)?;
    }
    let pointer = format!("{ROOT}/current");
    let value = format!("{MIRROR_POINTER_PREFIX}{hash}");
    let checksum = format!("{:x}", Sha256::digest(value.as_bytes()));
    let size = value.len() as u64;
    disk.put(&pointer, value.into(), true)?;
    disk.verify_upload(&pointer, &checksum, size)?;
    progress("", total, total);
    Ok(())
}

pub fn restore(
    staging: &Path,
    local: &Path,
    progress: &mut impl FnMut(&str, u64, u64),
) -> Result<()> {
    let disk = Disk::new()?;
    let mut pointer = String::new();
    disk.get(&format!("{ROOT}/current"))?
        .take((MIRROR_POINTER_PREFIX.len() + 65) as u64)
        .read_to_string(&mut pointer)?;
    let mirror_hash = pointer.strip_prefix(MIRROR_POINTER_PREFIX);
    let hash = mirror_hash.unwrap_or(&pointer);
    ensure!(
        hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "Некорректный указатель резервной копии"
    );
    let mut data = Vec::new();
    disk.get(&format!("{ROOT}/manifests/{hash}.json"))?
        .take(32 * 1024 * 1024)
        .read_to_end(&mut data)?;
    ensure!(
        format!("{:x}", Sha256::digest(&data)) == hash,
        "Контрольная сумма манифеста не совпала"
    );
    let manifest = serde_json::from_slice(&data)?;
    backup_files::restore(
        &manifest,
        staging,
        Some(local),
        |file, target| {
            let path = if mirror_hash.is_some() {
                format!("{MIRROR}/{}", file.path)
            } else {
                format!("{ROOT}/objects/{}", file.sha256)
            };
            let response = disk.get(&path)?;
            let mut output = fs::File::create(target)?;
            let written =
                std::io::copy(&mut response.take(file.size.saturating_add(1)), &mut output)?;
            ensure!(
                written == file.size,
                "Размер восстановленного файла не совпал"
            );
            Ok(())
        },
        progress,
    )?;
    Ok(())
}
