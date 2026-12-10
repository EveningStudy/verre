//! Quick chats and voice models can live outside the data folder, in folders the user chooses
//! in Settings → Storage. Everything else stays in the data folder.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use verre_agent_api::Result;
use verre_proto::rpc::{StorageFolder, StorageKind, StorageStatus};

use crate::{bad_request, files, home::Home, internal};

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
/// A chosen folder must be empty or missing and must not sit inside a folder Verre already uses,
/// so Verre never mixes its files with others. Quick chats may also go back to an earlier folder.
pub(crate) fn chosen(
    home: &Home,
    kind: StorageKind,
    path: Option<&str>,
) -> Result<Option<PathBuf>> {
    let Some(path) = path.map(str::trim).filter(|path| !path.is_empty()) else {
        return Ok(None);
    };
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(bad_request(format!(
            "Choose a folder by its full path, not {}",
            path.display()
        )));
    }
    let path = resolve(path);
    if path == home.default_dir(default_name(kind)) {
        return Ok(None);
    }
    let locations = home.locations();
    let current = match kind {
        StorageKind::QuickChats => &locations.quick_chats,
        StorageKind::Voice => &locations.voice,
    };
    let known = |dir: &PathBuf| files::normalize(dir) == path;
    if current.as_ref().is_some_and(known)
        || (kind == StorageKind::QuickChats && locations.earlier_quick_chats.iter().any(known))
    {
        return Ok(Some(path));
    }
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
    if path.exists() && !path.is_dir() {
        return Err(bad_request(format!("{} is not a folder", path.display())));
    }
    if fs::read_dir(&path).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(bad_request(format!(
            "{} is not empty. Choose an empty or new folder.",
            path.display()
        )));
    }
    Ok(Some(path))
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
    Ok(StorageStatus {
        data: StorageFolder {
            path: data.to_string_lossy().into_owned(),
            bytes: size(&data, &shown_elsewhere),
            custom: data != files::normalize(&home.user_home().join(".verre")),
        },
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

/// Moves the folder `from` to `to`, which is empty or missing. On one drive this is a rename.
/// Across drives the files are copied with `progress(copied, total)`, and `from` stays for the
/// caller to remove once the new folder is in use. A failed copy removes what it wrote.
pub(crate) fn move_dir(
    from: &Path,
    to: &Path,
    mut progress: impl FnMut(u64, u64),
) -> io::Result<Moved> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    let existed = to.exists();
    if (!existed || fs::remove_dir(to).is_ok()) && fs::rename(from, to).is_ok() {
        return Ok(Moved::Renamed);
    }
    let total = dir_size(from);
    let mut copied = 0;
    let result = copy_dir(from, to, &mut |bytes| {
        copied += bytes;
        progress(copied, total);
    });
    if let Err(error) = result {
        let _ = fs::remove_dir_all(to);
        if existed {
            let _ = fs::create_dir(to);
        }
        return Err(error);
    }
    Ok(Moved::Copied)
}

fn copy_dir(from: &Path, to: &Path, copied: &mut dyn FnMut(u64)) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_dir(&entry.path(), &target, copied)?;
        } else if kind.is_file() {
            copy_file(&entry.path(), &target, copied)?;
        }
    }
    Ok(())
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

    #[test]
    fn moving_renames_on_one_drive_and_copies_otherwise() {
        let parent = tempfile::tempdir().unwrap();
        let from = parent.path().join("from");
        fs::create_dir_all(from.join("runtime")).unwrap();
        fs::write(from.join("runtime").join("engine"), vec![1; 2_500_000]).unwrap();
        fs::write(from.join("model.onnx"), b"model").unwrap();

        let to = parent.path().join("existing");
        fs::create_dir(&to).unwrap();
        assert_eq!(move_dir(&from, &to, |_, _| ()).unwrap(), Moved::Renamed);
        assert!(!from.exists());
        assert_eq!(fs::read(to.join("model.onnx")).unwrap(), b"model");

        let copy = parent.path().join("copy");
        let mut seen = Vec::new();
        copy_dir(&to, &copy, &mut |bytes| seen.push(bytes)).unwrap();
        assert_eq!(seen.iter().sum::<u64>(), 2_500_005);
        assert!(seen.len() >= 3, "large files report progress as they copy");
        assert_eq!(
            fs::read(copy.join("runtime").join("engine")).unwrap().len(),
            2_500_000
        );
        assert_eq!(dir_size(&copy), dir_size(&to));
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
}
