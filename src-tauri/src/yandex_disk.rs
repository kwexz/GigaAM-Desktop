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
const DEFAULT_CLIENT_ID: &str = "f0ba01c8d8934df09052536909bd44fb";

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
            #[derive(Deserialize)]
            struct Token {
                access_token: String,
            }
            let response = http()?
                .post("https://oauth.yandex.ru/token")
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
            credential()?
                .set_password(&token.access_token)
                .map_err(|_| anyhow!("Не удалось сохранить токен"))?;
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
        let token = credential()?
            .get_password()
            .map_err(|_| anyhow!("Подключите Яндекс.Диск"))?;
        Ok(Self {
            client: http()?,
            token,
            api: API.to_owned(),
        })
    }

    fn request(&self, method: reqwest::Method, suffix: &str, path: &str) -> Result<Response> {
        self.client
            .request(method, format!("{}{suffix}", self.api))
            .header("Authorization", format!("OAuth {}", self.token))
            .query(&[("path", path)])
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
        checked(
            self.client
                .put(url)
                .body(body)
                .send()
                .map_err(|_| anyhow!("Загрузка на Яндекс.Диск прервана"))?,
        )?;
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
}

pub fn upload(
    manifest: &Manifest,
    sources: &[PathBuf],
    progress: &mut impl FnMut(&str, u64, u64),
) -> Result<()> {
    manifest.validate()?;
    ensure!(
        manifest.files.len() == sources.len(),
        "Некорректный список файлов копии"
    );
    let disk = Disk::new()?;
    for folder in [
        ROOT.to_owned(),
        format!("{ROOT}/objects"),
        format!("{ROOT}/manifests"),
    ] {
        let response = disk.request(reqwest::Method::PUT, "", &folder)?;
        if response.status() != StatusCode::CONFLICT {
            checked(response)?;
        }
    }
    manifest.start_progress(progress);
    for (file, source) in manifest.files.iter().zip(sources) {
        let path = format!("{ROOT}/objects/{}", file.sha256);
        progress(&file.path, 0, 1);
        if !disk.matches(&path, &file.sha256, file.size)? {
            ensure!(
                file.matches(source)?,
                "Файл изменился во время подготовки копии"
            );
            disk.put(&path, Body::sized(fs::File::open(source)?, file.size), true)?;
            ensure!(
                disk.matches(&path, &file.sha256, file.size)?,
                "Яндекс.Диск не подтвердил контрольную сумму файла"
            );
        }
        progress(&file.path, 1, 1);
    }
    let bytes = serde_json::to_vec(manifest)?;
    let hash = format!("{:x}", Sha256::digest(&bytes));
    let path = format!("{ROOT}/manifests/{hash}.json");
    if !disk.matches(&path, &hash, bytes.len() as u64)? {
        let size = bytes.len() as u64;
        disk.put(&path, bytes.into(), true)?;
        ensure!(
            disk.matches(&path, &hash, size)?,
            "Яндекс.Диск не подтвердил манифест"
        );
    }
    disk.put(&format!("{ROOT}/current"), hash.into(), true)
}

pub fn restore(
    staging: &Path,
    local: &Path,
    progress: &mut impl FnMut(&str, u64, u64),
) -> Result<()> {
    let disk = Disk::new()?;
    let mut hash = String::new();
    disk.get(&format!("{ROOT}/current"))?
        .take(65)
        .read_to_string(&mut hash)?;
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
            let response = disk.get(&format!("{ROOT}/objects/{}", file.sha256))?;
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
