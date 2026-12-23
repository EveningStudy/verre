use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

#[cfg(feature = "codex")]
use serde_json::Value;
#[cfg(feature = "codex")]
use std::{
    fs::File,
    io::{BufRead, BufReader},
};
use verre_agent_api::{Result, SessionRecord};
#[cfg(any(feature = "codex", feature = "acp"))]
use verre_proto::ThreadSource;

use super::{file_mark, modified_ms};
use crate::internal;

#[cfg(feature = "acp")]
pub(super) mod deepseek;

#[derive(Clone, Default)]
pub(super) struct Inventory {
    pub authoritative: bool,
    pub antigravity_disk_scanned: bool,
    pub files: HashMap<String, NativeFile>,
    pub errors: Vec<String>,
}

#[derive(Clone)]
pub(super) struct NativeFile {
    pub record: Option<SessionRecord>,
    pub paths: Vec<PathBuf>,
    pub mark: String,
    pub archived: bool,
}

pub(super) fn inventory(agent: &str, roots: &[PathBuf]) -> Result<Inventory> {
    let mut inventory = Inventory::default();
    match agent {
        #[cfg(feature = "claude")]
        "claude" if !roots.is_empty() => {
            for root in roots {
                for project in paths(root)?
                    .into_iter()
                    .filter(|path| path.is_dir() && !path.is_symlink())
                {
                    for path in paths(&project)? {
                        let Some(id) = path.file_stem().and_then(|id| id.to_str()).filter(|id| {
                            uuid(id) && path.extension().is_some_and(|ext| ext == "jsonl")
                        }) else {
                            continue;
                        };
                        let mut extra = String::new();
                        for sidechain in paths(&path.with_extension("").join("subagents"))? {
                            if let Some(mark) = file_mark(&sidechain) {
                                extra.push_str(&format!("{}:{mark}", sidechain.display()));
                            }
                        }
                        insert_file(&mut inventory.files, id.into(), vec![path], extra, false);
                    }
                }
            }
            inventory.authoritative = true;
        }
        "antigravity" => {
            for root in roots {
                for path in paths(&root.join("conversations"))? {
                    if path.extension().is_none_or(|extension| extension != "db") {
                        continue;
                    }
                    let Some(id) = path.file_stem().and_then(|id| id.to_str()) else {
                        continue;
                    };
                    // `agy` creates and removes empty WAL files whenever it starts; only one with
                    // data holds anything new.
                    let wal = path.with_extension("db-wal");
                    let wal = fs::metadata(&wal)
                        .is_ok_and(|metadata| metadata.len() > 0)
                        .then(|| file_mark(&wal))
                        .flatten()
                        .unwrap_or_default();
                    if !insert_file(
                        &mut inventory.files,
                        id.into(),
                        vec![path.clone()],
                        wal,
                        false,
                    ) {
                        inventory
                            .errors
                            .push(format!("Could not stat {}", path.display()));
                    }
                }
            }
            inventory.antigravity_disk_scanned = !roots.is_empty();
        }
        #[cfg(feature = "acp")]
        "deepseek" if !roots.is_empty() => deepseek::inventory(&roots[0], &mut inventory),
        #[cfg(feature = "codex")]
        "codex" if !roots.is_empty() => inventory = codex::inventory(&roots[0])?,
        _ => {}
    }
    Ok(inventory)
}

fn paths(path: &Path) -> Result<Vec<PathBuf>> {
    match fs::read_dir(path) {
        Ok(entries) => {
            let mut entries = entries
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<std::io::Result<Vec<_>>>()
                .map_err(internal)?;
            entries.sort_unstable();
            Ok(entries)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(internal(error)),
    }
}

#[cfg(any(feature = "acp", feature = "claude", feature = "codex"))]
fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn insert_file(
    files: &mut HashMap<String, NativeFile>,
    id: String,
    paths: Vec<PathBuf>,
    extra: String,
    archived: bool,
) -> bool {
    let path = &paths[0];
    let Some(mark) = file_mark(path) else {
        return false;
    };
    if files
        .get(&id)
        .and_then(|file| file.paths.first())
        .is_some_and(|previous| modified_ms(previous) > modified_ms(path))
    {
        return true;
    }
    files.insert(
        id,
        NativeFile {
            record: None,
            mark: format!("{archived}:{}{mark}{extra}", path.display()),
            paths,
            archived,
        },
    );
    true
}

pub(super) fn file_record(
    agent: &str,
    _paths: &[PathBuf],
    _id: String,
) -> Result<Option<SessionRecord>> {
    match agent {
        #[cfg(feature = "claude")]
        "claude" => verre_agent_claude::read_session_record(&_paths[0], &_id),
        #[cfg(feature = "acp")]
        "deepseek" => deepseek::record(&_paths[0], &_id).map(Some),
        #[cfg(feature = "codex")]
        "codex" => codex::rollout_record(_paths, _id),
        _ => Ok(None),
    }
}

#[cfg(any(feature = "acp", feature = "codex"))]
fn blank(id: String, path: &Path, title: &str) -> SessionRecord {
    SessionRecord {
        native_id: id,
        title: title.into(),
        preview: None,
        cwd: None,
        created_at: None,
        updated_at: modified_ms(path),
        source: ThreadSource::Unknown,
        origin: None,
        model: None,
        resumable: false,
        parent_native_id: None,
        internal: false,
    }
}

#[cfg(feature = "codex")]
fn string(value: &Value, key: &str) -> Option<String> {
    value[key]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

#[cfg(feature = "codex")]
fn timestamp(value: &Value) -> Option<i64> {
    timestamp_text(value.as_str()?)
}

#[cfg(feature = "codex")]
fn timestamp_text(value: &str) -> Option<i64> {
    let instant = humantime::parse_rfc3339_weak(value).ok()?;
    Some(instant.duration_since(super::UNIX_EPOCH).ok()?.as_millis() as i64)
}

#[cfg(feature = "codex")]
fn first_text(value: &Value) -> Option<String> {
    value
        .as_str()
        .or_else(|| {
            value
                .as_array()?
                .iter()
                .find_map(|block| block["text"].as_str().filter(|text| !text.is_empty()))
        })
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.chars().take(300).collect())
}

#[cfg(feature = "codex")]
pub(super) use codex::fallback as codex_fallback;

#[cfg(feature = "codex")]
mod codex;
