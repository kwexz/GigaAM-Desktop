use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, path::Path};

const PREFIX: &str = "gigaam-image:";
const TYPES: [&str; 4] = ["png", "jpeg", "gif", "webp"];

pub fn externalize(root: &Path, text: &str) -> anyhow::Result<String> {
    let mut output = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("data:image/") {
        output.push_str(before);
        rest = after;
        if let Some((kind, payload)) = TYPES.into_iter().find_map(|kind| {
            after.strip_prefix(kind)?.strip_prefix(";base64,").map(|payload| (kind, payload))
        }) {
            if before.ends_with(['(', '<', '"', '\'']) {
                let len = payload.bytes().take_while(|b| b.is_ascii_alphanumeric() || b"+/=".contains(b)).count();
                if let Ok(bytes) = STANDARD.decode(&payload[..len]) {
                    if !bytes.is_empty() {
                        let name = format!("{:x}.{kind}", Sha256::digest(&bytes));
                        let directory = root.join("images");
                        fs::create_dir_all(&directory)?;
                        let path = directory.join(&name);
                        if !path.try_exists()? {
                            let temporary = directory.join(format!(".{}.partial", crate::new_id()));
                            let result = (|| -> std::io::Result<()> {
                                let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
                                file.write_all(&bytes)?;
                                file.sync_all()?;
                                drop(file);
                                fs::hard_link(&temporary, &path)
                            })();
                            let _ = fs::remove_file(temporary);
                            if let Err(error) = result {
                                if error.kind() != std::io::ErrorKind::AlreadyExists { return Err(error.into()); }
                            }
                        }
                        anyhow::ensure!(fs::read(path)? == bytes, "Stored image is damaged");
                        output.push_str(PREFIX);
                        output.push_str(&name);
                        rest = &payload[len..];
                        continue;
                    }
                }
            }
        }
        output.push_str("data:image/");
    }
    output.push_str(rest);
    Ok(output)
}

fn reference(text: &str) -> Option<(&str, &str)> {
    let hash = text.get(..64)?;
    if !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) { return None; }
    let extension = text.get(64..)?.strip_prefix('.')?;
    let kind = TYPES.into_iter().find(|kind| extension.starts_with(kind) && !extension.as_bytes().get(kind.len()).is_some_and(u8::is_ascii_alphanumeric))?;
    Some((&text[..65 + kind.len()], kind))
}

pub fn references(text: &str) -> impl Iterator<Item = &str> {
    text.split(PREFIX).skip(1).filter_map(|tail| reference(tail).map(|(name, _)| name))
}

pub fn hydrate(root: &Path, text: &str) -> anyhow::Result<String> {
    let mut parts = text.split(PREFIX);
    let mut output = parts.next().unwrap_or_default().to_owned();
    for tail in parts {
        if let Some((name, kind)) = reference(tail) {
            let bytes = fs::read(root.join("images").join(name))?;
            anyhow::ensure!(format!("{:x}", Sha256::digest(&bytes)) == name[..64], "Stored image is damaged");
            output.push_str(&format!("data:image/{kind};base64,{}", STANDARD.encode(bytes)));
            output.push_str(&tail[name.len()..]);
        } else {
            output.push_str(PREFIX);
            output.push_str(tail);
        }
    }
    Ok(output)
}
