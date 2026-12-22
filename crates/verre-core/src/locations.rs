//! Quick chats and voice models can live outside the data folder, in folders the user chooses
//! in Settings → Storage. Everything else stays in the data folder.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use verre_agent_api::Result;
use verre_proto::rpc::{StorageFolder, StorageKind, StoragePart, StoragePartKind, StorageStatus};

use crate::{
    bad_request, files,
    home::{secret, Home},
    internal,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Moved {
    Renamed,
    Copied,
}

fn default_name(kind: StorageKind) -> &'static str {
    match kind {
        StorageKind::QuickChats => "scratch",
        StorageKind::Voice => "voice",
    }
}

/// Checks `path` as the new folder for `kind`. `None` means the default inside the data folder.
/// A new folder, the default included, must be empty or missing and must not sit inside a
/// folder Verre already uses, so Verre never mixes its files with others. Quick chats are never
/// moved, so they may also go back to the default or an earlier folder.
pub(crate) fn chosen(
    home: &Home,
    kind: StorageKind,
    path: Option<&str>,
) -> Result<Option<PathBuf>> {
    let default = home.default_dir(default_name(kind));
    let path = match path.map(str::trim).filter(|path| !path.is_empty()) {
        None => default.clone(),
        Some(path) => {
            let path = Path::new(path);
            if !path.is_absolute() {
                return Err(bad_request(format!(
                    "Choose a folder by its full path, not {}",
                    path.display()
                )));
            }
            resolve(path)
        }
    };
    if path.parent().is_none() {
        return Err(bad_request(format!(
            "Choose a folder inside {}, not the whole drive",
            path.display()
        )));
    }
    let dir = (path != default).then(|| path.clone());
    let locations = home.locations();
    let current = match kind {
        StorageKind::QuickChats => &locations.quick_chats,
        StorageKind::Voice => &locations.voice,
    };
    let known = |dir: &PathBuf| files::normalize(dir) == path;
    let in_use = current.as_ref().map_or(dir.is_none(), known);
    if in_use
        || (kind == StorageKind::QuickChats
            && (dir.is_none() || locations.earlier_quick_chats.iter().any(known)))
    {
        return Ok(dir);
    }
    if dir.is_some() {
        let used = [files::normalize(home.root())].into_iter().chain(
            locations
                .quick_chats
                .iter()
                .chain(&locations.voice)
                .chain(&locations.earlier_quick_chats)
                .map(|dir| files::normalize(dir)),
        );
        for dir in used {
            if path == dir {
                return Err(bad_request(format!(
                    "Verre already uses {}",
                    path.display()
                )));
            }
            if path.starts_with(&dir) {
                return Err(bad_request(format!(
                    "{} is inside {}, which Verre already uses",
                    path.display(),
                    dir.display()
                )));
            }
        }
    }
    unused(&path)?;
    Ok(dir)
}

/// Accepts a folder only while it is missing or empty. A link is refused, as files written
/// through it would land somewhere else.
fn unused(path: &Path) -> Result<()> {
    let cannot = |error: io::Error| bad_request(format!("Cannot use {}: {error}", path.display()));
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(cannot(error)),
    };
    if !metadata.is_dir() {
        return Err(bad_request(format!("{} is not a folder", path.display())));
    }
    if entries(path).map_err(cannot)? == Some(true) {
        return Err(bad_request(format!(
            "{} is not empty. Choose an empty or new folder.",
            path.display()
        )));
    }
    Ok(())
}

/// The resolved form of `path`, which may not exist yet: links in the part that exists are
/// followed, the same way the folders Verre creates are recorded.
fn resolve(path: &Path) -> PathBuf {
    let mut existing = path;
    let mut missing = Vec::new();
    while fs::symlink_metadata(existing).is_err() {
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            break;
        };
        missing.push(name);
        existing = parent;
    }
    let mut resolved = files::normalize(existing);
    resolved.extend(missing.into_iter().rev());
    resolved
}

pub(crate) fn status(home: &Home) -> Result<StorageStatus> {
    let locations = home.locations();
    let data = files::normalize(home.root());
    let default_scratch = home.default_dir("scratch");
    let voice = home.voice_root()?;
    let folder = |path: &Path, custom: bool| StorageFolder {
        path: path.to_string_lossy().into_owned(),
        bytes: dir_size(path),
        custom,
    };
    let mut shown_elsewhere = vec![default_scratch.clone()];
    if locations.voice.is_none() {
        shown_elsewhere.push(voice.clone());
    }
    let quick_chat_dirs = home.quick_chat_dirs();
    let (current, earlier) = quick_chat_dirs
        .split_first()
        .ok_or_else(|| internal("No quick chat folder"))?;
    let bytes = size(&data, &shown_elsewhere);
    let part = |names: &[&str]| -> u64 {
        names
            .iter()
            .map(|name| {
                let path = data.join(name);
                match fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.is_dir() => size(&path, &shown_elsewhere),
                    Ok(metadata) if metadata.is_file() => metadata.len(),
                    _ => 0,
                }
            })
            .sum()
    };
    let mut data_parts: Vec<_> = [
        (
            StoragePartKind::Index,
            part(&[
                "index.db",
                "index.db-wal",
                "index.db-shm",
                "index.db-journal",
            ]),
        ),
        (StoragePartKind::Diagnostics, part(&["raw", "logs"])),
        (StoragePartKind::Attachments, part(&["attachments"])),
        (
            StoragePartKind::Browser,
            part(&["webview", "webview-instances"]),
        ),
    ]
    .into_iter()
    .map(|(kind, bytes)| StoragePart { kind, bytes })
    .collect();
    let named: u64 = data_parts.iter().map(|part| part.bytes).sum();
    data_parts.push(StoragePart {
        kind: StoragePartKind::Other,
        bytes: bytes.saturating_sub(named),
    });
    data_parts.retain(|part| part.bytes > 0);
    data_parts.sort_by_key(|part| std::cmp::Reverse(part.bytes));
    Ok(StorageStatus {
        data: StorageFolder {
            path: data.to_string_lossy().into_owned(),
            bytes,
            custom: data != files::normalize(&home.user_home().join(".verre")),
        },
        data_parts,
        quick_chats: folder(current, locations.quick_chats.is_some()),
        earlier_quick_chats: earlier
            .iter()
            .map(|dir| folder(dir, *dir != default_scratch))
            .collect(),
        voice: folder(&voice, locations.voice.is_some()),
    })
}

/// Total size of the files under `dir`. Links, including Windows junctions, are not followed.
pub(crate) fn dir_size(dir: &Path) -> u64 {
    size(dir, &[])
}

fn size(dir: &Path, skip: &[PathBuf]) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let path = entry.path();
                if !skip.contains(&path) {
                    stack.push(path);
                }
            } else if kind.is_file() {
                total += entry.metadata().map_or(0, |metadata| metadata.len());
            }
        }
    }
    total
}

/// A voice folder move that has not finished, kept in the state file so the next start can
/// settle a move Verre stopped in the middle. Folders are told apart by when they were created,
/// so a folder put at one of these paths later is never taken for the move's own.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FolderMove {
    pub from: PathBuf,
    pub to: PathBuf,
    /// Where a copy across drives is put together before it becomes `to`.
    pub staging: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_born: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staging_born: Option<u64>,
    /// `to` is in use and `from` only waits to be removed.
    #[serde(default)]
    pub committed: bool,
}

/// Moves the voice files from `from` to `to`, which must be missing or empty. On one drive the
/// folder is renamed. Across drives the files are copied, with `progress(copied, total)`, into a
/// new folder beside `to` that takes its place once complete, and `from` is removed after the
/// new place is recorded. The move is recorded before it starts, so `settle_voice_move` can
/// finish or undo it.
pub(crate) fn move_voice(
    home: &Home,
    from: &Path,
    to: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<Option<Moved>> {
    unused(to)?;
    let dir = (to != home.default_dir("voice")).then(|| to.to_path_buf());
    if entries(from).map_err(internal)? != Some(true) {
        home.set_voice_dir(dir)?;
        let _ = fs::remove_dir(from);
        return Ok(None);
    }
    let (Some(parent), Some(name)) = (to.parent(), to.file_name()) else {
        return Err(bad_request(format!("{} is not a folder", to.display())));
    };
    fs::create_dir_all(parent).map_err(internal)?;
    let mut record = FolderMove {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        staging: parent.join(format!("{}.partial-{}", name.to_string_lossy(), secret(4)?)),
        from_born: born(from).map_err(internal)?,
        staging_born: None,
        committed: false,
    };
    home.set_voice_moving(Some(record.clone()))?;
    let moved = match place(home, &mut record, &mut progress) {
        Ok(moved) => moved,
        Err(error) => {
            if record.staging_born.is_none() || !record.staging.exists() {
                let _ = home.set_voice_moving(None);
            }
            return Err(internal(format!(
                "Could not move the voice models to {}: {}",
                to.display(),
                error.message
            )));
        }
    };
    let committed = match moved {
        Moved::Renamed => home.set_voice_dir(dir),
        Moved::Copied => {
            record.committed = true;
            home.commit_voice_move(dir, record)
        }
    };
    if let Err(error) = committed {
        let undone = match moved {
            Moved::Renamed => fs::rename(to, from),
            Moved::Copied => fs::remove_dir_all(to),
        };
        if undone.is_ok() {
            let _ = home.set_voice_moving(None);
        }
        return Err(error);
    }
    if moved == Moved::Copied {
        match remove_all(from) {
            Ok(()) => {
                let _ = home.set_voice_moving(None);
            }
            Err(error) => home.log(&format!(
                "Could not remove the old voice folder {}: {error}",
                from.display()
            )),
        }
    }
    Ok(Some(moved))
}

/// Renames `from` to `to`, or copies it into a staging folder created for this move alone and
/// recorded before anything is copied. A failed copy removes the staging folder.
fn place(
    home: &Home,
    record: &mut FolderMove,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<Moved> {
    let (from, to) = (&record.from, &record.to);
    if (fs::remove_dir(to).is_ok() || !to.exists()) && fs::rename(from, to).is_ok() {
        return Ok(Moved::Renamed);
    }
    fs::create_dir(&record.staging).map_err(internal)?;
    let copied = born(&record.staging)
        .map_err(internal)
        .and_then(|staging_born| {
            record.staging_born = staging_born;
            home.set_voice_moving(Some(record.clone()))
        })
        .and_then(|()| copy_in(record, progress).map_err(internal));
    if let Err(error) = copied {
        let _ = fs::remove_dir_all(&record.staging);
        return Err(error);
    }
    Ok(Moved::Copied)
}

/// Copies `from` into the staging folder, which then becomes `to` if `to` is still missing or
/// empty.
fn copy_in(record: &FolderMove, progress: &mut dyn FnMut(u64, u64)) -> io::Result<()> {
    let total = dir_size(&record.from);
    let mut copied = 0;
    copy_dir(&record.from, &record.staging, &mut |bytes| {
        copied += bytes;
        progress(copied, total);
    })?;
    match fs::remove_dir(&record.to) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    fs::rename(&record.staging, &record.to)
}

/// Settles a voice folder move that Verre stopped in the middle: a complete copy already in
/// place is used, as is the folder renamed whole; otherwise the move is undone. Only folders
/// whose creation time shows they are the move's own are removed, and a folder that cannot be
/// read leaves the record for the next start.
pub(crate) fn settle_voice_move(home: &Home) -> Result<()> {
    let Some(mut record) = home.locations().voice_moving else {
        return Ok(());
    };
    let dir = (record.to != home.default_dir("voice")).then(|| record.to.clone());
    if !record.committed {
        if !record.staging.exists() && same(&record.to, record.staging_born).map_err(internal)? {
            record.committed = true;
            home.commit_voice_move(dir, record.clone())?;
        } else if !record.from.exists() && same(&record.to, record.from_born).map_err(internal)?
            || (record.from_born.is_none()
                && entries(&record.from).map_err(internal)?.is_none()
                && entries(&record.to).map_err(internal)? == Some(true))
        {
            return home.set_voice_dir(dir);
        } else {
            if same(&record.staging, record.staging_born).map_err(internal)? {
                remove_all(&record.staging).map_err(internal)?;
            }
            return home.set_voice_moving(None);
        }
    }
    if same(&record.from, record.from_born).map_err(internal)? {
        remove_all(&record.from).map_err(internal)?;
    }
    home.set_voice_moving(None)
}

/// When the folder at `path` was created, in nanoseconds since 1970, where the file system
/// keeps it. A rename keeps it.
fn born(path: &Path) -> io::Result<Option<u64>> {
    let created = fs::symlink_metadata(path)?.created();
    Ok(created
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|since| u64::try_from(since.as_nanos()).ok()))
}

/// Whether the folder at `path` is the one created at `expected`; an unknown time proves nothing.
fn same(path: &Path, expected: Option<u64>) -> io::Result<bool> {
    let Some(expected) = expected else {
        return Ok(false);
    };
    match born(path) {
        Ok(found) => Ok(found == Some(expected)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether the folder holds anything; `None` when it does not exist.
fn entries(dir: &Path) -> io::Result<Option<bool>> {
    match fs::read_dir(dir) {
        Ok(mut entries) => Ok(Some(entries.next().is_some())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn remove_all(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn copy_dir(from: &Path, to: &Path, copied: &mut dyn FnMut(u64)) -> io::Result<()> {
    copy_dir_within(from, from, to, copied)
}

fn copy_dir_within(
    root: &Path,
    from: &Path,
    to: &Path,
    copied: &mut dyn FnMut(u64),
) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let source = entry.path();
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_dir_within(root, &source, &target, copied)?;
        } else if kind.is_file() {
            copy_file(&source, &target, copied)?;
        } else if kind.is_symlink() {
            #[cfg(unix)]
            {
                let link_target = fs::read_link(&source)?;
                if !safe_relative_symlink(root, &source, &link_target) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "refusing to copy symlink outside folder: {}",
                            source.display()
                        ),
                    ));
                }
                std::os::unix::fs::symlink(&link_target, &target)?;
            }
            #[cfg(not(unix))]
            let _ = root;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn safe_relative_symlink(root: &Path, link_path: &Path, link_target: &Path) -> bool {
    use std::path::Component;
    if link_target.is_absolute() {
        return false;
    }
    let Ok(rel_link) = link_path.strip_prefix(root) else {
        return false;
    };
    let mut parts: Vec<std::ffi::OsString> = rel_link
        .parent()
        .map(|p| {
            p.components()
                .filter_map(|c| match c {
                    Component::Normal(seg) => Some(seg.to_os_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    for component in link_target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_os_string()),
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    !parts.is_empty()
}

fn copy_file(from: &Path, to: &Path, copied: &mut dyn FnMut(u64)) -> io::Result<()> {
    let mut source = File::open(from)?;
    let mut target = File::create(to)?;
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        target.write_all(&buffer[..read])?;
        copied(read as u64);
    }
    target.sync_all()?;
    fs::set_permissions(to, source.metadata()?.permissions())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_home(parent: &Path) -> Home {
        Home::open(parent.join(".verre"), parent.into()).unwrap()
    }

    fn text(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn a_new_folder_must_be_empty_and_apart_from_verre_folders() {
        let parent = tempfile::tempdir().unwrap();
        let home = open_home(parent.path());
        let data = files::normalize(home.root());
        let pick = |kind, path: &Path| chosen(&home, kind, Some(&text(path)));
        use StorageKind::*;

        assert_eq!(chosen(&home, QuickChats, None).unwrap(), None);
        assert_eq!(chosen(&home, Voice, Some("  ")).unwrap(), None);
        assert_eq!(pick(QuickChats, &data.join("scratch")).unwrap(), None);
        assert_eq!(pick(Voice, &data.join("voice")).unwrap(), None);
        assert!(chosen(&home, QuickChats, Some("relative/chats")).is_err());

        let missing = parent.path().join("new").join("chats");
        assert_eq!(
            pick(QuickChats, &missing).unwrap(),
            Some(files::normalize(parent.path()).join("new").join("chats"))
        );
        let empty = parent.path().join("empty");
        fs::create_dir(&empty).unwrap();
        assert_eq!(pick(Voice, &empty).unwrap(), Some(files::normalize(&empty)));

        let full = parent.path().join("full");
        fs::create_dir(&full).unwrap();
        fs::write(full.join("notes.txt"), "mine").unwrap();
        assert!(pick(QuickChats, &full).is_err());
        assert!(pick(QuickChats, &full.join("notes.txt")).is_err());
        assert!(pick(Voice, &data.join("models")).is_err());
        assert!(pick(QuickChats, parent.path()).is_err());

        home.set_voice_dir(Some(files::normalize(&empty))).unwrap();
        assert!(pick(QuickChats, &empty).is_err());
        assert!(pick(QuickChats, &empty.join("chats")).is_err());
        assert!(pick(Voice, &empty.join("inner")).is_err());
        assert_eq!(pick(Voice, &empty).unwrap(), Some(files::normalize(&empty)));

        assert_eq!(chosen(&home, Voice, None).unwrap(), None);
        fs::create_dir_all(data.join("voice")).unwrap();
        fs::write(data.join("voice").join("left.bin"), "old").unwrap();
        assert!(
            chosen(&home, Voice, None).is_err(),
            "files left in the default folder are not mixed with moved ones"
        );
        assert!(pick(Voice, &data.join("voice")).is_err());
        assert_eq!(chosen(&home, QuickChats, None).unwrap(), None);

        let drive = parent.path().ancestors().last().unwrap();
        assert!(pick(QuickChats, drive).is_err());
    }

    #[test]
    fn quick_chats_move_on_while_earlier_folders_stay_known() {
        let parent = tempfile::tempdir().unwrap();
        let home = open_home(parent.path());
        let default = home.default_dir("scratch");
        let before = home.create_scratch_dir("Before").unwrap();
        assert_eq!(before.parent(), Some(default.as_path()));

        let first = parent.path().join("Quick chats");
        let first_dir = pick(&home, &first);
        home.set_quick_chat_dir(first_dir.clone()).unwrap();
        let in_first = home.create_scratch_dir("First").unwrap();
        assert_eq!(in_first.parent(), first_dir.as_deref());
        assert_eq!(
            home.quick_chat_dirs(),
            [first_dir.clone().unwrap(), default.clone()]
        );

        let unused = parent.path().join("unused");
        home.set_quick_chat_dir(pick(&home, &unused)).unwrap();
        let second = parent.path().join("second");
        let second_dir = pick(&home, &second);
        home.set_quick_chat_dir(second_dir.clone()).unwrap();
        assert_eq!(
            home.quick_chat_dirs(),
            [
                second_dir.unwrap(),
                first_dir.clone().unwrap(),
                default.clone()
            ],
            "a chosen folder that never held a chat is forgotten"
        );

        assert!(fs::read_dir(&first).unwrap().next().is_some());
        let back = pick(&home, &first);
        assert_eq!(back, first_dir);
        home.set_quick_chat_dir(back).unwrap();
        assert_eq!(
            home.quick_chat_dirs(),
            [first_dir.clone().unwrap(), default.clone()]
        );

        home.set_quick_chat_dir(None).unwrap();
        assert_eq!(home.scratch_root().unwrap(), default);
        assert_eq!(
            home.quick_chat_dirs(),
            [default.clone(), first_dir.clone().unwrap()]
        );
        assert!(in_first.is_dir() && before.is_dir());

        let voice = files::normalize(parent.path()).join("voice models");
        home.set_voice_dir(Some(voice.clone())).unwrap();
        drop(home);
        let reopened = open_home(parent.path());
        assert_eq!(reopened.quick_chat_dirs(), [default, first_dir.unwrap()]);
        assert_eq!(reopened.voice_root().unwrap(), voice);
    }

    fn pick(home: &Home, path: &Path) -> Option<PathBuf> {
        chosen(home, StorageKind::QuickChats, Some(&text(path))).unwrap()
    }

    #[test]
    fn status_counts_each_folder_once() {
        let parent = tempfile::tempdir().unwrap();
        let home = open_home(parent.path());
        let chat = home.create_scratch_dir("Sizes").unwrap();
        fs::write(chat.join("out.bin"), vec![0; 3000]).unwrap();
        let voice = home.voice_root().unwrap();
        fs::create_dir_all(voice.join("models")).unwrap();
        fs::write(voice.join("models").join("model.onnx"), vec![0; 5000]).unwrap();
        fs::write(home.root().join("notes.bin"), vec![0; 700]).unwrap();

        let status = status(&home).unwrap();
        assert_eq!(status.quick_chats.bytes, 3000);
        assert!(!status.quick_chats.custom);
        assert_eq!(status.voice.bytes, 5000);
        assert!(status.earlier_quick_chats.is_empty());
        assert!(
            (700..3000).contains(&status.data.bytes),
            "{}",
            status.data.bytes
        );
        assert!(!status.data.custom);

        let chats = parent.path().join("chats");
        home.set_quick_chat_dir(pick(&home, &chats)).unwrap();
        let status = super::status(&home).unwrap();
        assert_eq!(status.quick_chats.path, text(&files::normalize(&chats)));
        assert!(status.quick_chats.custom);
        assert_eq!(status.quick_chats.bytes, 0);
        assert_eq!(status.earlier_quick_chats.len(), 1);
        assert_eq!(status.earlier_quick_chats[0].bytes, 3000);
        assert!(!status.earlier_quick_chats[0].custom);
        assert!(
            (700..3000).contains(&status.data.bytes),
            "{}",
            status.data.bytes
        );
    }

    fn fill(dir: &Path, bytes: &[u8]) {
        fs::create_dir_all(dir.join("models")).unwrap();
        fs::write(dir.join("models").join("model.onnx"), bytes).unwrap();
    }

    fn record(home: &Home, from: &Path, to: &Path) -> FolderMove {
        let record = FolderMove {
            from: from.into(),
            to: to.into(),
            staging: to.with_file_name("voice.partial-test"),
            from_born: born(from).ok().flatten(),
            staging_born: None,
            committed: false,
        };
        home.set_voice_moving(Some(record.clone())).unwrap();
        record
    }

    #[test]
    fn voice_models_move_to_an_empty_folder_and_back() {
        let parent = tempfile::tempdir().unwrap();
        let home = open_home(parent.path());
        let default = home.voice_root().unwrap();
        fill(&default, b"model");
        let to = files::normalize(parent.path()).join("voice elsewhere");
        fs::create_dir(&to).unwrap();

        let moved = move_voice(&home, &default, &to, |_, _| ()).unwrap();
        assert_eq!(moved, Some(Moved::Renamed));
        assert_eq!(home.voice_root().unwrap(), to);
        assert!(!default.exists());
        assert!(home.locations().voice_moving.is_none());

        let back = move_voice(&home, &to, &default, |_, _| ()).unwrap();
        assert_eq!(back, Some(Moved::Renamed));
        assert_eq!(home.locations().voice, None);
        assert_eq!(
            fs::read(default.join("models").join("model.onnx")).unwrap(),
            b"model"
        );

        let empty = files::normalize(parent.path()).join("nothing yet");
        fs::remove_dir_all(&default).unwrap();
        assert_eq!(
            move_voice(&home, &default, &empty, |_, _| ()).unwrap(),
            None
        );
        assert_eq!(home.voice_root().unwrap(), empty);
    }

    #[test]
    fn a_voice_move_never_writes_into_a_folder_with_files() {
        let parent = tempfile::tempdir().unwrap();
        let home = open_home(parent.path());
        let from = home.voice_root().unwrap();
        fill(&from, b"model");
        let to = files::normalize(parent.path()).join("taken");
        fs::create_dir(&to).unwrap();
        fs::write(to.join("mine.txt"), b"mine").unwrap();

        assert!(move_voice(&home, &from, &to, |_, _| ()).is_err());
        assert_eq!(fs::read(to.join("mine.txt")).unwrap(), b"mine");
        assert_eq!(dir_size(&to), 4);
        assert_eq!(home.voice_root().unwrap(), from);
        assert!(home.locations().voice_moving.is_none());

        let copy = record(&home, &from, &to);
        fs::create_dir(&copy.staging).unwrap();
        assert!(copy_in(&copy, &mut |_, _| ()).is_err());
        assert_eq!(fs::read(to.join("mine.txt")).unwrap(), b"mine");
        assert!(fill_of(&from));
    }

    fn fill_of(dir: &Path) -> bool {
        fs::read(dir.join("models").join("model.onnx")).is_ok_and(|bytes| bytes == b"model")
    }

    #[test]
    fn a_copy_is_put_together_beside_the_new_folder() {
        let parent = tempfile::tempdir().unwrap();
        let from = parent.path().join("from");
        fs::create_dir_all(from.join("runtime")).unwrap();
        fs::write(from.join("runtime").join("engine"), vec![1; 2_500_000]).unwrap();
        fill(&from, b"model");
        let to = parent.path().join("to");
        fs::create_dir(&to).unwrap();
        let copy = FolderMove {
            from: from.clone(),
            to: to.clone(),
            staging: parent.path().join("to.partial-test"),
            from_born: None,
            staging_born: None,
            committed: false,
        };
        fs::create_dir(&copy.staging).unwrap();
        let mut seen = Vec::new();
        copy_in(&copy, &mut |copied, _| seen.push(copied)).unwrap();
        assert_eq!(seen.last(), Some(&2_500_005));
        assert!(seen.len() >= 3, "large files report progress as they copy");
        assert!(!copy.staging.exists());
        assert_eq!(dir_size(&to), dir_size(&from));
        assert!(fill_of(&to) && fill_of(&from));
    }

    #[test]
    fn a_voice_move_stopped_halfway_is_settled_at_the_next_start() {
        let parent = tempfile::tempdir().unwrap();
        let home = open_home(parent.path());
        let from = home.voice_root().unwrap();
        fill(&from, b"model");
        let to = files::normalize(parent.path()).join("voice elsewhere");
        let born_now = |path: &Path| born(path).unwrap();
        if born_now(&from).is_none() {
            return;
        }

        let mut copying = record(&home, &from, &to);
        fill(&copying.staging, b"mo");
        copying.staging_born = born_now(&copying.staging);
        home.set_voice_moving(Some(copying.clone())).unwrap();
        fs::create_dir(&to).unwrap();
        fs::write(to.join("dropped in.txt"), b"theirs").unwrap();
        settle_voice_move(&home).unwrap();
        assert!(!copying.staging.exists(), "a partial copy is removed");
        assert_eq!(
            fs::read(to.join("dropped in.txt")).unwrap(),
            b"theirs",
            "a folder the move did not create is left alone"
        );
        assert_eq!(home.voice_root().unwrap(), from);
        assert!(home.locations().voice_moving.is_none());
        fs::remove_dir_all(&to).unwrap();

        let mut placed = record(&home, &from, &to);
        fill(&placed.staging, b"model");
        placed.staging_born = born_now(&placed.staging);
        home.set_voice_moving(Some(placed.clone())).unwrap();
        fs::rename(&placed.staging, &to).unwrap();
        settle_voice_move(&home).unwrap();
        assert_eq!(home.voice_root().unwrap(), to, "a complete copy is used");
        assert!(fill_of(&to) && !from.exists());
        assert!(home.locations().voice_moving.is_none());

        let elsewhere = files::normalize(parent.path()).join("third");
        record(&home, &to, &elsewhere);
        fs::rename(&to, &elsewhere).unwrap();
        settle_voice_move(&home).unwrap();
        assert_eq!(
            home.voice_root().unwrap(),
            elsewhere,
            "renamed files are used"
        );
        assert!(home.locations().voice_moving.is_none());

        let mut gone = record(&home, &to, &elsewhere);
        gone.committed = true;
        gone.from_born = Some(1);
        fs::create_dir(&to).unwrap();
        fs::write(to.join("new.txt"), b"later").unwrap();
        home.commit_voice_move(Some(elsewhere.clone()), gone)
            .unwrap();
        settle_voice_move(&home).unwrap();
        assert_eq!(
            fs::read(to.join("new.txt")).unwrap(),
            b"later",
            "a folder made at the old path later is kept"
        );
        assert!(home.locations().voice_moving.is_none());

        let mut committed = record(&home, &to, &elsewhere);
        committed.committed = true;
        home.commit_voice_move(Some(elsewhere.clone()), committed)
            .unwrap();
        settle_voice_move(&home).unwrap();
        assert!(
            !to.exists(),
            "the old folder goes once the new one is in use"
        );
        assert_eq!(home.voice_root().unwrap(), elsewhere);
        assert!(home.locations().voice_moving.is_none());
    }

    #[test]
    fn sizes_do_not_follow_links() {
        let parent = tempfile::tempdir().unwrap();
        let outside = parent.path().join("project");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("big.bin"), vec![0; 10_000]).unwrap();
        let chat = parent.path().join("chat");
        fs::create_dir(&chat).unwrap();
        fs::write(chat.join("small.txt"), b"abc").unwrap();
        let link = chat.join("project");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .arg("/c")
            .arg("mklink")
            .arg("/J")
            .arg(&link)
            .arg(&outside)
            .output()
            .unwrap()
            .status
            .success());
        assert_eq!(dir_size(&chat), 3);
    }

    #[cfg(unix)]
    #[test]
    fn copy_dir_preserves_safe_relative_symlinks_and_rejects_escapes() {
        let parent = tempfile::tempdir().unwrap();
        let from = parent.path().join("from");
        let lib = from.join("runtime").join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("libcrispasr.0.8.60.dylib"), b"dylib").unwrap();
        std::os::unix::fs::symlink("libcrispasr.0.8.60.dylib", lib.join("libcrispasr.1.dylib"))
            .unwrap();
        std::os::unix::fs::symlink("libcrispasr.1.dylib", lib.join("libcrispasr.dylib")).unwrap();

        let to = parent.path().join("to");
        fs::create_dir(&to).unwrap();
        let copy = FolderMove {
            from: from.clone(),
            to: to.clone(),
            staging: parent.path().join("to.partial-sym"),
            from_born: None,
            staging_born: None,
            committed: false,
        };
        fs::create_dir(&copy.staging).unwrap();
        copy_in(&copy, &mut |_, _| ()).unwrap();

        let copied_link = to.join("runtime").join("lib").join("libcrispasr.dylib");
        assert!(fs::symlink_metadata(&copied_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(&copied_link).unwrap(), b"dylib");

        let outside = parent.path().join("outside.txt");
        fs::write(&outside, b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, lib.join("escape.dylib")).unwrap();
        let bad_to = parent.path().join("bad-to");
        fs::create_dir(&bad_to).unwrap();
        let bad_copy = FolderMove {
            from,
            to: bad_to,
            staging: parent.path().join("bad.partial-sym"),
            from_born: None,
            staging_born: None,
            committed: false,
        };
        fs::create_dir(&bad_copy.staging).unwrap();
        assert!(copy_in(&bad_copy, &mut |_, _| ()).is_err());
    }
}
