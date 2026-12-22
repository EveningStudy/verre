//! Images attached to drafts. A client hands each one over once and refers to it by id when it
//! sends, so messages stay small and a draft keeps its images across restarts.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use verre_agent_api::Result;
use verre_proto::{rpc::Attachment, ContentBlock};

use crate::{
    bad_request,
    home::{atomic, secret, Home},
    internal, not_found,
};

pub(crate) const IMAGE_LIMIT: usize = 20 * 1024 * 1024;
/// Base64 of this much is 32 MiB, the most the agents' own services take in one request.
const MESSAGE_LIMIT: u64 = 24 * 1024 * 1024;
const TOTAL_LIMIT: u64 = 256 * 1024 * 1024;
const KEEP: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const SCHEME: &str = "verre-attachment:";
const LOCAL: &str = "local";

pub(crate) enum Rejected {
    TooLarge,
    NotAnImage,
}

fn image_type(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

fn root(home: &Home) -> PathBuf {
    home.root().join("attachments")
}

fn folder_name(device: &str) -> String {
    format!("{:x}", Sha256::digest(device.as_bytes()))
}

fn path(home: &Home, device: &str, id: &str) -> Result<PathBuf> {
    if id.len() != 32
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(bad_request("Invalid attachment ID"));
    }
    Ok(root(home).join(folder_name(device)).join(id))
}

fn gone() -> verre_agent_api::AgentError {
    not_found("An attached image is no longer available. Remove it and add it again.")
}

pub(crate) fn store(
    home: &Home,
    device: &str,
    data: &[u8],
) -> Result<std::result::Result<Attachment, Rejected>> {
    if data.len() > IMAGE_LIMIT {
        return Ok(Err(Rejected::TooLarge));
    }
    let Some(mime_type) = image_type(data) else {
        return Ok(Err(Rejected::NotAnImage));
    };
    let id = secret(16)?;
    let target = path(home, device, &id)?;
    fs::create_dir_all(target.parent().unwrap()).map_err(internal)?;
    atomic(&target, |file| file.write_all(data))?;
    trim(home);
    Ok(Ok(Attachment {
        id,
        mime_type: mime_type.into(),
        size_bytes: data.len() as u64,
    }))
}

pub(crate) fn store_file(
    home: &Home,
    device: &str,
    source: &Path,
) -> Result<std::result::Result<Attachment, Rejected>> {
    if !source.is_absolute() {
        return Err(bad_request("Expected an absolute path"));
    }
    let metadata = fs::metadata(source).map_err(|error| not_found(error.to_string()))?;
    if !metadata.is_file() {
        return Ok(Err(Rejected::NotAnImage));
    }
    let mut data = Vec::new();
    File::open(source)
        .map_err(internal)?
        .take(IMAGE_LIMIT as u64 + 1)
        .read_to_end(&mut data)
        .map_err(internal)?;
    store(home, device, &data)
}

pub(crate) fn read(home: &Home, device: &str, id: &str) -> Result<(&'static str, Vec<u8>)> {
    let data = fs::read(path(home, device, id)?).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => gone(),
        _ => internal(error),
    })?;
    let mime_type = image_type(&data).ok_or_else(gone)?;
    Ok((mime_type, data))
}

pub(crate) fn remove(home: &Home, device: &str, id: &str) -> Result<()> {
    match fs::remove_file(path(home, device, id)?) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(internal(error)),
        _ => Ok(()),
    }
}

/// Replaces the references in a message with the images themselves, which is what agents take.
pub(crate) fn resolve(home: &Home, device: &str, content: &mut [ContentBlock]) -> Result<()> {
    let mut total = 0;
    for block in content {
        let ContentBlock::Image {
            mime_type,
            data,
            uri,
        } = block
        else {
            continue;
        };
        let Some(id) = uri.as_deref().and_then(|uri| uri.strip_prefix(SCHEME)) else {
            continue;
        };
        let (kind, bytes) = read(home, device, id)?;
        total += bytes.len() as u64;
        if total > MESSAGE_LIMIT {
            return Err(bad_request(
                "The images in one message can be up to 24 MB together",
            ));
        }
        *mime_type = kind.into();
        *data = Some(STANDARD.encode(bytes));
        *uri = None;
    }
    Ok(())
}

pub(crate) fn forget_device(home: &Home, device: &str) {
    match fs::remove_dir_all(root(home).join(folder_name(device))) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            home.log(&format!("Could not remove a device's attachments: {error}"));
        }
        _ => {}
    }
}

/// Drops what no draft can still need: old files and those of devices no longer paired.
pub(crate) fn prune(home: &Home) {
    let known: Vec<_> = home.read_state(|state| {
        state
            .devices
            .keys()
            .map(String::as_str)
            .chain([LOCAL])
            .map(folder_name)
            .collect()
    });
    for entry in fs::read_dir(root(home)).into_iter().flatten().flatten() {
        if !known.iter().any(|name| entry.file_name() == name.as_str()) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    trim(home);
}

fn trim(home: &Home) {
    let mut files: Vec<_> = fs::read_dir(root(home))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| fs::read_dir(entry.path()).ok())
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            Some((metadata.modified().ok(), metadata.len(), entry.path()))
        })
        .collect();
    files.sort_by_key(|(modified, ..)| std::cmp::Reverse(*modified));
    let cutoff = SystemTime::now().checked_sub(KEEP);
    let mut total = 0;
    for (modified, len, path) in files {
        total += len;
        if total > TOTAL_LIMIT || modified.zip(cutoff).is_none_or(|(at, cutoff)| at < cutoff) {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

    fn home() -> (tempfile::TempDir, Home) {
        let parent = tempfile::tempdir().unwrap();
        let home = Home::open(parent.path().join(".verre"), parent.path().into()).unwrap();
        (parent, home)
    }

    fn add(home: &Home, device: &str, data: &[u8]) -> Attachment {
        store(home, device, data).unwrap().ok().unwrap()
    }

    fn image(uri: String) -> ContentBlock {
        ContentBlock::Image {
            mime_type: "image/anything".into(),
            data: None,
            uri: Some(uri),
        }
    }

    fn age(home: &Home, device: &str, id: &str, seconds: u64) {
        File::options()
            .write(true)
            .open(path(home, device, id).unwrap())
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(seconds))
            .unwrap();
    }

    #[test]
    fn references_become_the_image_only_for_the_device_that_added_it() {
        let (_parent, home) = home();
        let added = add(&home, LOCAL, PNG);
        assert_eq!(
            (added.mime_type.as_str(), added.size_bytes),
            ("image/png", 12)
        );
        let reference = format!("{SCHEME}{}", added.id);
        let mut content = vec![
            ContentBlock::Text {
                text: reference.clone(),
            },
            image(reference.clone()),
            image("https://example.com/a.png".into()),
        ];
        let untouched = [content[0].clone(), content[2].clone()];
        resolve(&home, LOCAL, &mut content).unwrap();
        assert_eq!([content[0].clone(), content[2].clone()], untouched);
        assert_eq!(
            content[1],
            ContentBlock::Image {
                mime_type: "image/png".into(),
                data: Some(STANDARD.encode(PNG)),
                uri: None,
            }
        );
        let missing = |device: &str| {
            resolve(&home, device, &mut [image(reference.clone())])
                .unwrap_err()
                .code
        };
        assert_eq!(missing("phone"), verre_proto::rpc::ErrorCode::NotFound);
        remove(&home, "phone", &added.id).unwrap();
        assert!(read(&home, LOCAL, &added.id).is_ok());
        remove(&home, LOCAL, &added.id).unwrap();
        remove(&home, LOCAL, &added.id).unwrap();
        assert_eq!(missing(LOCAL), verre_proto::rpc::ErrorCode::NotFound);
        for id in ["", "../../state.json", &"A".repeat(32)] {
            assert!(read(&home, LOCAL, id).is_err());
        }
    }

    #[test]
    fn only_supported_images_within_the_limits_are_taken() {
        let (parent, home) = home();
        assert!(matches!(
            store(&home, LOCAL, b"BM bitmap").unwrap(),
            Err(Rejected::NotAnImage)
        ));
        let mut large = PNG.to_vec();
        large.resize(IMAGE_LIMIT + 1, 0);
        assert!(matches!(
            store(&home, LOCAL, &large).unwrap(),
            Err(Rejected::TooLarge)
        ));
        let file = parent.path().join("large.png");
        fs::write(&file, &large).unwrap();
        assert!(matches!(
            store_file(&home, LOCAL, &file).unwrap(),
            Err(Rejected::TooLarge)
        ));
        assert!(matches!(
            store_file(&home, LOCAL, parent.path()).unwrap(),
            Err(Rejected::NotAnImage)
        ));
        assert!(store_file(&home, LOCAL, Path::new("relative.png")).is_err());

        large.truncate(IMAGE_LIMIT);
        fs::write(&file, &large).unwrap();
        let first = store_file(&home, LOCAL, &file).unwrap().ok().unwrap();
        let reference = || image(format!("{SCHEME}{}", first.id));
        resolve(&home, LOCAL, &mut [reference()]).unwrap();
        assert_eq!(
            resolve(&home, LOCAL, &mut [reference(), reference()])
                .unwrap_err()
                .code,
            verre_proto::rpc::ErrorCode::BadRequest
        );
    }

    #[test]
    fn unused_images_go_with_age_size_and_their_device() {
        let (_parent, home) = home();
        let stale = add(&home, LOCAL, PNG);
        age(&home, LOCAL, &stale.id, KEEP.as_secs() + 60);
        let kept = add(&home, LOCAL, PNG);
        let orphan = add(&home, "unpaired", PNG);
        prune(&home);
        assert!(read(&home, LOCAL, &stale.id).is_err());
        assert!(read(&home, LOCAL, &kept.id).is_ok());
        assert!(read(&home, "unpaired", &orphan.id).is_err());

        age(&home, LOCAL, &kept.id, 60);
        let large = root(&home).join(folder_name(LOCAL)).join("f".repeat(32));
        File::create(&large).unwrap().set_len(TOTAL_LIMIT).unwrap();
        trim(&home);
        assert!(large.exists());
        assert!(read(&home, LOCAL, &kept.id).is_err());

        forget_device(&home, LOCAL);
        assert_eq!(fs::read_dir(root(&home)).unwrap().count(), 0);
        forget_device(&home, LOCAL);
    }
}
