//! Portable user images captured from exact-key native cache entries.

use crate::adapter::{
    UserImage,
    native_snapshot::{self as native, Limits, Unavailable},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

const FILE_MAGIC: u64 = 0xfcfb6d1ba7725c30;
const EOF_MAGIC: u64 = 0xf4fa6f45970d41d8;
const MAX_IMAGE: usize = 16 * 1024 * 1024;
const MAX_KEY: usize = 16 * 1024;

fn crc(bytes: &[u8]) -> u32 {
    let mut value = !0u32;
    for byte in bytes {
        value ^= u32::from(*byte);
        for _ in 0..8 {
            value = (value >> 1) ^ (0xedb88320 & (0u32.wrapping_sub(value & 1)));
        }
    }
    !value
}
fn u32le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes.try_into().expect("fixed integer"))
}
fn u64le(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().expect("fixed integer"))
}

fn png(bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() <= MAX_IMAGE && bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "Trae image is not a supported PNG"
    );
    let mut offset = 8usize;
    let mut header = false;
    let mut data = false;
    while offset.checked_add(12).is_some_and(|end| end <= bytes.len()) {
        let len = u32::from_be_bytes(bytes[offset..offset + 4].try_into()?) as usize;
        let end = offset
            .checked_add(12)
            .and_then(|v| v.checked_add(len))
            .context("invalid PNG size")?;
        ensure!(end <= bytes.len(), "truncated PNG chunk");
        let kind = &bytes[offset + 4..offset + 8];
        ensure!(
            crc(&bytes[offset + 4..end - 4]) == u32::from_be_bytes(bytes[end - 4..end].try_into()?),
            "PNG checksum mismatch"
        );
        if !header {
            ensure!(kind == b"IHDR" && len == 13, "missing PNG header");
            let w = u32::from_be_bytes(bytes[offset + 8..offset + 12].try_into()?);
            let h = u32::from_be_bytes(bytes[offset + 12..offset + 16].try_into()?);
            ensure!(
                w > 0 && h > 0 && u64::from(w) * u64::from(h) <= 64 * 1024 * 1024,
                "PNG dimensions exceed budget"
            );
            header = true;
        } else {
            ensure!(kind != b"IHDR", "duplicate PNG header");
        }
        data |= kind == b"IDAT";
        if kind == b"IEND" {
            ensure!(len == 0 && data && end == bytes.len(), "invalid PNG end");
            return Ok(());
        }
        offset = end;
    }
    anyhow::bail!("incomplete PNG")
}
fn carrier(bytes: &[u8]) -> Result<Value> {
    png(bytes)?;
    Ok(
        json!({"type":"base64","media_type":"image/png","data":STANDARD.encode(bytes),"sha256":hex::encode(Sha256::digest(bytes))}),
    )
}
pub(super) fn image(block: &Value) -> Result<UserImage> {
    let source = &block["source"];
    ensure!(
        source.as_object().is_some_and(|m| m
            .keys()
            .all(|k| matches!(k.as_str(), "type" | "media_type" | "data" | "sha256"))),
        "unsupported captured image source fields"
    );
    ensure!(
        source["type"] == "base64" && source["media_type"] == "image/png",
        "Trae user image is unavailable; open the original image in Trae, then capture again"
    );
    let encoded = source["data"]
        .as_str()
        .context("missing captured image data")?;
    ensure!(
        encoded.len() <= MAX_IMAGE.div_ceil(3) * 4,
        "image exceeds budget"
    );
    let bytes = STANDARD.decode(encoded).context("invalid image base64")?;
    png(&bytes)?;
    ensure!(
        source["sha256"].as_str() == Some(hex::encode(Sha256::digest(&bytes)).as_str()),
        "captured image digest mismatch"
    );
    Ok(UserImage {
        mime_type: "image/png".into(),
        data: encoded.into(),
    })
}
pub(super) fn validate_user(image: &UserImage) -> Result<String> {
    ensure!(
        image.mime_type == "image/png",
        "Trae registration supports user PNG images only"
    );
    ensure!(
        image.data.len() <= MAX_IMAGE.div_ceil(3) * 4,
        "image exceeds budget"
    );
    let bytes = STANDARD
        .decode(&image.data)
        .context("invalid user image base64")?;
    png(&bytes)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}
pub(super) fn source(image: &UserImage) -> Result<Value> {
    let digest = validate_user(image)?;
    Ok(json!({"type":"base64","media_type":image.mime_type,"data":image.data,"sha256":digest}))
}
pub(super) fn registered_resource(key: &str) -> Result<()> {
    resource(key)?;
    ensure!(
        key.split('/').count() == 5
            && key.split('/').nth(3) == Some("image")
            && matches!(key.split('/').nth(1), Some("i18n" | "cn")),
        "invalid registered Trae image reference"
    );
    Ok(())
}

fn resource(key: &str) -> Result<()> {
    ensure!(
        !key.is_empty()
            && key.len() <= 2048
            && key.split('/').all(|p| !p.is_empty()
                && p != "."
                && p != ".."
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))),
        "invalid Trae image resource key"
    );
    Ok(())
}
fn matches(key: &[u8], resource: &str) -> bool {
    let Ok(text) = std::str::from_utf8(key) else {
        return false;
    };
    let Some(url) = text.strip_prefix("1/0/") else {
        return false;
    };
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return false;
    }
    let suffix = match url.host_str() {
        Some("p16-copilot-sign-sg.traecdn.ai") => "~tplv-84wi3idyod-image.image",
        Some(
            "p3-copilot-multimodal-sign.byteimg.com"
            | "p11-copilot-multimodal-sign.byteimg.com"
            | "p26-copilot-multimodal-sign.byteimg.com",
        ) => "~tplv-zaeny81f73-image.image",
        _ => return false,
    };
    url.path()
        .strip_prefix('/')
        .and_then(|p| p.strip_suffix(suffix))
        == Some(resource)
}

fn key_hash(bytes: &[u8]) -> u32 {
    let mut hash = bytes.len() as u32;
    let mut chunks = bytes.chunks_exact(4);
    for chunk in &mut chunks {
        hash = hash.wrapping_add(u16::from_le_bytes(chunk[..2].try_into().unwrap()) as u32);
        let value = ((u16::from_le_bytes(chunk[2..].try_into().unwrap()) as u32) << 11) ^ hash;
        hash = (hash << 16) ^ value;
        hash = hash.wrapping_add(hash >> 11);
    }
    let rest = chunks.remainder();
    match rest.len() {
        3 => {
            hash = hash.wrapping_add(u16::from_le_bytes(rest[..2].try_into().unwrap()) as u32);
            hash ^= hash << 16;
            hash ^= (rest[2] as i8 as i32 as u32) << 18;
            hash = hash.wrapping_add(hash >> 11);
        }
        2 => {
            hash = hash.wrapping_add(u16::from_le_bytes(rest.try_into().unwrap()) as u32);
            hash ^= hash << 11;
            hash = hash.wrapping_add(hash >> 17);
        }
        1 => {
            hash = hash.wrapping_add(rest[0] as i8 as i32 as u32);
            hash ^= hash << 10;
            hash = hash.wrapping_add(hash >> 1);
        }
        _ => {}
    }
    hash ^= hash << 3;
    hash = hash.wrapping_add(hash >> 5);
    hash ^= hash << 4;
    hash = hash.wrapping_add(hash >> 17);
    hash ^= hash << 25;
    hash.wrapping_add(hash >> 6)
}
fn charge(budget: &mut usize, count: usize) -> Result<()> {
    *budget = budget
        .checked_sub(count)
        .context(Unavailable::BudgetExceeded)?;
    Ok(())
}

fn checked_directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
        Ok(meta) => {
            ensure!(
                meta.is_dir() && !meta.file_type().is_symlink() && fs::canonicalize(path)? == path,
                "unsafe Trae image cache directory"
            );
            Ok(true)
        }
    }
}
fn entry(
    path: &Path,
    keys: &std::collections::BTreeSet<String>,
    budget: &mut usize,
) -> Result<Option<(String, Vec<u8>)>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Ok(None);
    }
    let (mut file, meta) = native::open_unchanged(path, |_| Ok(()))?;
    let mut header = [0u8; 24];
    if meta.len() < 24 {
        return Ok(None);
    }
    charge(budget, header.len())?;
    file.read_exact(&mut header)?;
    if u64le(&header[..8]) != FILE_MAGIC || u32le(&header[8..12]) != 5 {
        return Ok(None);
    }
    let key_len = u32le(&header[12..16]) as usize;
    ensure!(
        key_len <= MAX_KEY && 24 + key_len as u64 <= meta.len(),
        "invalid Trae cache key length"
    );
    charge(budget, key_len)?;
    let mut stored_key = vec![0; key_len];
    file.read_exact(&mut stored_key)?;
    let Some(key) = keys.iter().find(|key| matches(&stored_key, key)) else {
        return Ok(None);
    };
    ensure!(
        key_hash(&stored_key) == u32le(&header[16..20]),
        "Trae cache key hash mismatch"
    );
    let len = usize::try_from(meta.len())?;
    ensure!(
        len <= MAX_IMAGE + MAX_KEY + 1024 * 1024 && len <= *budget,
        Unavailable::BudgetExceeded
    );
    charge(budget, len)?;
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::with_capacity(len);
    (&mut file).take(len as u64 + 1).read_to_end(&mut bytes)?;
    native::finish_unchanged(&file, path, &meta, bytes.len())?;
    ensure!(bytes.len() == len && len >= 48, "invalid Trae cache entry");
    let last = &bytes[len - 24..];
    ensure!(
        u64le(&last[..8]) == EOF_MAGIC && u32le(&last[8..12]) & !3 == 0,
        "unsupported Trae cache trailer"
    );
    let extra = if u32le(&last[8..12]) & 2 != 0 { 32 } else { 0 };
    let metadata_len = usize::try_from(u64le(&last[16..24]))?;
    if extra != 0 {
        ensure!(
            len >= 24 + extra
                && bytes[len - 24 - extra..len - 24] == Sha256::digest(&stored_key)[..],
            "Trae cache key digest mismatch"
        );
    }
    let body_end = len
        .checked_sub(24 + extra)
        .and_then(|v| v.checked_sub(metadata_len))
        .and_then(|v| v.checked_sub(24))
        .context("invalid cache stream sizes")?;
    let body_start = 24 + key_len;
    ensure!(body_start <= body_end, "invalid cache body boundary");
    let eof = &bytes[body_end..body_end + 24];
    ensure!(
        u64le(&eof[..8]) == EOF_MAGIC && u32le(&eof[8..12]) == 1 && u64le(&eof[16..24]) == 0,
        "unsupported Trae image stream"
    );
    let body = &bytes[body_start..body_end];
    ensure!(
        crc(body) == u32le(&eof[12..16]),
        "Trae image cache checksum mismatch"
    );
    png(body)?;
    Ok(Some((key.clone(), body.to_vec())))
}
pub(super) fn capture_at(content: &mut Value, data_root: &Path, limits: Limits) -> Result<()> {
    let Some(blocks) = content.as_array_mut() else {
        return Ok(());
    };
    let keys: std::collections::BTreeSet<String> = blocks
        .iter()
        .filter(|b| b["type"] == "image" && b.get("source").is_none())
        .map(|b| {
            b["image_id"]
                .as_str()
                .context("missing Trae image ID")
                .map(str::to_owned)
        })
        .collect::<Result<_>>()?;
    for block in blocks
        .iter()
        .filter(|b| b["type"] == "image" && b.get("source").is_some())
    {
        image(block)?;
    }
    if keys.is_empty() {
        return Ok(());
    }
    for key in &keys {
        resource(key)?;
    }
    let mut found = std::collections::BTreeMap::<String, Vec<u8>>::new();
    let mut budget = limits.bytes.min(limits.working_bytes / 4);
    let mut count = 0usize;
    let cache = data_root.join("Cache");
    let dirs = [cache.clone(), cache.join("Cache_Data")];
    for dir in dirs {
        if !checked_directory(&dir)? {
            continue;
        }
        for item in fs::read_dir(&dir)? {
            count += 1;
            ensure!(count <= limits.lookup_entries, Unavailable::BudgetExceeded);
            let path = item?.path();
            if !path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.ends_with("_0"))
            {
                continue;
            }
            if let Some((key, bytes)) = entry(&path, &keys, &mut budget)? {
                if let Some(prior) = found.get(&key) {
                    ensure!(*prior == bytes, "ambiguous Trae image cache entries");
                } else {
                    found.insert(key, bytes);
                }
            }
        }
    }
    for block in blocks
        .iter_mut()
        .filter(|b| b["type"] == "image" && b.get("source").is_none())
    {
        let key = block["image_id"]
            .as_str()
            .context("missing Trae image ID")?;
        let bytes = found.get(key).context(Unavailable::ImageUnavailable)?;
        block["source"] = carrier(bytes)?;
    }
    Ok(())
}
pub(super) fn capture(content: &mut Value, product: &str, limits: Limits) -> Result<()> {
    if !content
        .as_array()
        .is_some_and(|b| b.iter().any(|v| v["type"] == "image"))
    {
        return Ok(());
    }
    let home = crate::infra::config::user_home().context("home unavailable")?;
    let root: PathBuf = home
        .join("Library/Application Support")
        .join(if product == "trae" { "Trae" } else { "Trae CN" });
    capture_at(content, &root, limits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{Event, EventKind, Session};
    const KEY: &str = "bucket/project/user/image/picture";
    fn png_bytes() -> Vec<u8> {
        STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC").unwrap()
    }
    fn cache(key: &str, body: &[u8]) -> Vec<u8> {
        let key = format!(
            "1/0/https://p16-copilot-sign-sg.traecdn.ai/{key}~tplv-84wi3idyod-image.image?signature=private"
        );
        let mut bytes = Vec::new();
        bytes.extend(FILE_MAGIC.to_le_bytes());
        bytes.extend(5u32.to_le_bytes());
        bytes.extend((key.len() as u32).to_le_bytes());
        bytes.extend(key_hash(key.as_bytes()).to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(key.bytes());
        bytes.extend(body);
        bytes.extend(EOF_MAGIC.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(crc(body).to_le_bytes());
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(EOF_MAGIC.to_le_bytes());
        bytes.extend(1u32.to_le_bytes());
        bytes.extend(0u32.to_le_bytes());
        bytes.extend(0u64.to_le_bytes());
        bytes
    }
    fn root() -> tempfile::TempDir {
        let dir = tempfile::tempdir_in(fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        fs::create_dir(dir.path().join("Cache")).unwrap();
        dir
    }
    #[test]
    fn captured_image_survives_source_removal_publication_and_pi_restore() {
        let root = root();
        let file = root.path().join("Cache/image_0");
        let destination = root.path().join("new");
        fs::write(&file, cache(KEY, &png_bytes())).unwrap();
        for product in ["trae", "trae-cn"] {
            let adapter = crate::adapter::get(product).unwrap();
            let raw = adapter
                .render(
                    &Session {
                        id: "source".into(),
                        runtime: "pi".into(),
                        cwd: None,
                        events: vec![
                            Event::text(EventKind::UserPrompt, "before", None),
                            Event::text(EventKind::AssistantReply, "reply", None),
                        ],
                    },
                    "0123456789abcdef01234567",
                    crate::adapter::test_workspace(),
                )
                .unwrap();
            let mut records: Vec<Value> = raw
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            let record = records
                .iter_mut()
                .find(|r| r["table"] == "chat_message_general")
                .unwrap();
            let mut content = json!([{"type":"text","text_content":"before"},{"type":"image","image_id":KEY},{"type":"text","text_content":"after"}]);
            if !file.exists() {
                fs::write(&file, cache(KEY, &png_bytes())).unwrap();
            }
            capture_at(&mut content, root.path(), Limits::default()).unwrap();
            record["data"]["content"] = json!(content.to_string());
            // Publication strips native references but retains the self-contained image carrier.
            *record = super::super::published(record).unwrap();
            fs::remove_file(&file).unwrap();
            let raw: String = records.iter().map(|r| format!("{r}\n")).collect();
            assert!(!raw.contains("signature=private"));
            let saved = crate::domain::transcript::wrap_lines(
                &raw,
                product,
                &format!("agit-{}", "a".repeat(40)),
            );
            let (pi, lossy) = crate::domain::transcript::display::render_native(
                &saved,
                "pi",
                "restored",
                &destination,
            )
            .unwrap();
            assert!(lossy);
            let mut image_only = records.clone();
            let user_record = image_only
                .iter_mut()
                .find(|r| r["table"] == "chat_message_general")
                .unwrap();
            let body = super::super::decode(&user_record["data"]["content"]).unwrap();
            user_record["data"]["content"] = json!([body[1]]);
            let image_only: String = image_only.iter().map(|r| format!("{r}\n")).collect();
            let source = crate::domain::transcript::wrap_lines(
                &image_only,
                product,
                &format!("agit-{}", "b".repeat(40)),
            );
            let image_only = crate::domain::transcript::display::render_native(
                &source,
                "pi",
                "restored",
                &destination,
            )
            .unwrap()
            .0;
            let image_user: Value = image_only
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .find(|r| r["message"]["role"] == "user")
                .unwrap();
            assert_eq!(
                image_user["message"]["content"].as_array().unwrap().len(),
                1
            );
            assert_eq!(image_user["message"]["content"][0]["type"], "image");
            let user: Value = pi
                .lines()
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .find(|v| v["message"]["role"] == "user")
                .unwrap();
            let blocks = &user["message"]["content"];
            assert_eq!(blocks[0]["text"], "before");
            assert_eq!(blocks[2]["text"], "after");
            assert_eq!(
                STANDARD
                    .decode(blocks[1]["data"].as_str().unwrap())
                    .unwrap(),
                png_bytes()
            );
            assert!(
                crate::domain::transcript::display::render_native(
                    &saved,
                    "codex",
                    "restored",
                    &destination
                )
                .is_err()
            );
        }
    }
    #[test]
    fn missing_corrupt_conflicting_and_oversized_images_fail_closed() {
        let root = root();
        let path = root.path().join("Cache/image_0");
        let original = json!([{"type":"image","image_id":KEY}]);
        assert!(
            capture_at(&mut original.clone(), root.path(), Limits::default())
                .unwrap_err()
                .is::<Unavailable>()
        );
        assert!(!matches(
            format!("1/0/https://unrelated.invalid/{KEY}~tplv-84wi3idyod-image.image").as_bytes(),
            KEY
        ));
        assert!(!matches(
            format!("1/0/https://p16-copilot-sign-sg.traecdn.ai/{KEY}~unexpected").as_bytes(),
            KEY
        ));
        let mut invalid_key = cache(KEY, &png_bytes());
        invalid_key[16] ^= 1;
        fs::write(&path, invalid_key).unwrap();
        assert!(capture_at(&mut original.clone(), root.path(), Limits::default()).is_err());
        let mut with_digest = cache(KEY, &png_bytes());
        let key_len = u32le(&with_digest[12..16]) as usize;
        let digest = Sha256::digest(&with_digest[24..24 + key_len]);
        let end = with_digest.len() - 24;
        with_digest.splice(end..end, digest.iter().copied());
        let flags = with_digest.len() - 16;
        with_digest[flags..flags + 4].copy_from_slice(&3u32.to_le_bytes());
        fs::write(&path, &with_digest).unwrap();
        capture_at(&mut original.clone(), root.path(), Limits::default()).unwrap();
        with_digest[end] ^= 1;
        fs::write(&path, with_digest).unwrap();
        assert!(capture_at(&mut original.clone(), root.path(), Limits::default()).is_err());
        fs::write(&path, cache(&format!("{KEY}-other"), &png_bytes())).unwrap();
        assert!(capture_at(&mut original.clone(), root.path(), Limits::default()).is_err());
        let mut bad = cache(KEY, &png_bytes());
        let index = bad
            .windows(8)
            .position(|b| b == b"\x89PNG\r\n\x1a\n")
            .unwrap();
        bad[index + 20] ^= 1;
        fs::write(&path, bad).unwrap();
        assert!(capture_at(&mut original.clone(), root.path(), Limits::default()).is_err());
        fs::write(&path, cache(KEY, &png_bytes())).unwrap();
        let tiny = Limits {
            bytes: 8,
            ..Limits::default()
        };
        assert!(capture_at(&mut original.clone(), root.path(), tiny).is_err());
        let mut other = png_bytes();
        other[29] ^= 1;
        fs::write(root.path().join("Cache/other_0"), cache(KEY, &other)).unwrap();
        assert!(capture_at(&mut original.clone(), root.path(), Limits::default()).is_err());
        assert!(
            capture_at(
                &mut json!([{"type":"image","image_id":"../file"}]),
                root.path(),
                Limits::default()
            )
            .is_err()
        );
    }
    #[cfg(unix)]
    #[test]
    fn image_cache_symlink_is_not_followed() {
        let root = root();
        let other = root.path().join("outside");
        fs::write(&other, cache(KEY, &png_bytes())).unwrap();
        std::os::unix::fs::symlink(&other, root.path().join("Cache/image_0")).unwrap();
        assert!(
            capture_at(
                &mut json!([{"type":"image","image_id":KEY}]),
                root.path(),
                Limits::default()
            )
            .is_err()
        );
    }
}
