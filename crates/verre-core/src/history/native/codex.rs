use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
    io::Read,
    sync::{LazyLock, Mutex},
};

use memchr::memmem::Finder;
use rusqlite::{Connection, OptionalExtension, Row};
use serde_json::json;
use verre_agent_api::{codex_internal_source, codex_web_source, ItemDraft, Transcript};
use verre_proto::{
    ContentBlock, ItemKind, NoticeLevel, StopReason, ThreadUsage, TokenUsage, ToolContent,
    ToolStatus, TurnRun,
};
use verre_store_antigravity::sqlite::open_readonly;

use super::*;
use crate::history::record_mark;

/// The last inventory of each Codex home, with a digest of the rollouts and databases it was read
/// from and the stamps of rollouts the databases named elsewhere. A scan that finds them unchanged
/// reuses it instead of reading several megabytes of databases again.
static LAST: Mutex<Option<HashMap<PathBuf, Remembered>>> = Mutex::new(None);

struct Remembered {
    digest: u64,
    elsewhere: Vec<(PathBuf, Option<String>)>,
    inventory: Inventory,
}

pub(super) fn inventory(root: &Path) -> Result<Inventory> {
    let mut grouped: HashMap<String, (Vec<PathBuf>, bool)> = HashMap::new();
    for (folder, archived) in [("sessions", false), ("archived_sessions", true)] {
        for (id, parts) in rollouts(&root.join(folder))? {
            let entry = grouped.entry(id).or_insert_with(|| (Vec::new(), archived));
            entry.0.extend(parts);
            entry.1 &= archived;
        }
    }
    let mut found = Vec::with_capacity(grouped.len());
    for (id, (mut parts, archived)) in grouped {
        sort_and_dedup_parts(&mut parts);
        if parts.is_empty() {
            continue;
        }
        let mark = rollout_parts_mark(&parts);
        found.push((id, parts, mark, archived));
    }
    found.sort_unstable_by(|left, right| (left.3, &left.0).cmp(&(right.3, &right.0)));
    let state = database(root, "state_");
    let projection = database(root, "thread_history_");
    let catalogs: Vec<_> = ["codex.db", "codex-dev.db"]
        .into_iter()
        .map(|name| root.join("sqlite").join(name))
        .filter(|path| path.is_file())
        .collect();
    let digest = {
        let mut hasher = std::hash::DefaultHasher::new();
        found.hash(&mut hasher);
        for path in state.iter().chain(&projection).chain(&catalogs) {
            let mut wal = path.clone().into_os_string();
            wal.push("-wal");
            (path, file_mark(path), file_mark(Path::new(&wal))).hash(&mut hasher);
        }
        hasher.finish()
    };
    if let Some(last) = LAST
        .lock()
        .unwrap()
        .get_or_insert_default()
        .get(root)
        .filter(|last| {
            last.digest == digest
                && last
                    .elsewhere
                    .iter()
                    .all(|(path, mark)| file_mark(path) == *mark)
        })
    {
        return Ok(last.inventory.clone());
    }
    let scanned: HashSet<String> = found
        .iter()
        .flat_map(|(_, parts, _, _)| parts.iter().map(|path| normalized_path_key(path)))
        .collect();
    let mut inventory = Inventory::default();
    for (id, parts, mark, archived) in found {
        insert_file(&mut inventory.files, id, parts, mark, archived);
    }
    let mut web_ids = HashSet::new();
    let mut stamps = Vec::new();
    if let Some(path) = state {
        match read_state(&path, &mut inventory.files, &mut web_ids, &mut stamps) {
            Ok(()) => inventory.authoritative = true,
            Err(error) => inventory
                .errors
                .push(format!("{}: {error}", path.display())),
        }
    }
    if let Some(path) = projection {
        if let Err(error) = read_projection_inventory(&path, &mut inventory.files) {
            inventory
                .errors
                .push(format!("{}: {error}", path.display()));
        }
    }
    for path in catalogs {
        if let Err(error) = read_catalog(&path, &mut inventory.files) {
            inventory
                .errors
                .push(format!("{}: {error}", path.display()));
        }
    }
    inventory.files.retain(|id, _| !web_ids.contains(id));
    for file in inventory.files.values_mut() {
        if file.record.as_ref().is_none_or(|record| {
            record.resumable || record.origin.as_deref() == Some("history projection")
        }) {
            file.mark.push_str(":spawn-activity");
        }
    }
    if inventory.errors.is_empty() {
        let elsewhere = stamps
            .into_iter()
            .filter(|(path, _)| !scanned.contains(&normalized_path_key(path)))
            .collect();
        LAST.lock().unwrap().get_or_insert_default().insert(
            root.to_owned(),
            Remembered {
                digest,
                elsewhere,
                inventory: inventory.clone(),
            },
        );
    }
    Ok(inventory)
}

fn rollout_parts_mark(parts: &[PathBuf]) -> String {
    let mut mark = parts
        .iter()
        .filter_map(|path| file_mark(path))
        .collect::<String>();
    mark.push_str(":source:rollout-v3");
    if parts.len() > 1 {
        mark.push_str(":split");
    }
    if parts.iter().any(|path| is_compressed_rollout(path)) {
        mark.push_str(":compressed");
    }
    mark
}

fn is_compressed_rollout(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "zst")
}

fn normalized_path_key(path: &Path) -> String {
    let normalized = crate::files::normalize(path).to_string_lossy().into_owned();
    if cfg!(windows) {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

fn sort_and_dedup_parts(parts: &mut Vec<PathBuf>) {
    parts.sort_unstable_by_key(|path| {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        (name, normalized_path_key(path))
    });
    let mut seen = HashSet::new();
    parts.retain(|path| seen.insert(normalized_path_key(path)));
}

/// Reads the state database into `files`. `stamps` collects the rollout stamps the content marks
/// were made from, so a remembered inventory depends on exactly what it was read from.
fn read_state(
    path: &Path,
    files: &mut HashMap<String, NativeFile>,
    web_ids: &mut HashSet<String>,
    stamps: &mut Vec<(PathBuf, Option<String>)>,
) -> Result<()> {
    let conn = open_readonly(path).map_err(internal)?;
    let mut stmt = conn.prepare("SELECT * FROM threads").map_err(internal)?;
    let mut rows = stmt.query([]).map_err(internal)?;
    while let Some(row) = rows.next().map_err(internal)? {
        let id: String = row.get("id").map_err(internal)?;
        let source: String = row.get("source").map_err(internal)?;
        let src = serde_json::from_str(&source).unwrap_or(Value::String(source));
        if codex_web_source(&src) {
            web_ids.insert(id);
            continue;
        }
        let origin = column(row, "originator");
        let title = column(row, "name")
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                column(row, "title").map(|title| {
                    if origin.as_deref() == Some("verre") {
                        verre_agent_api::prompt_title(&title)
                    } else {
                        title
                    }
                })
            });
        let preview = column(row, "preview").or_else(|| column(row, "first_user_message"));
        let archived = row.get::<_, bool>("archived").unwrap_or_default();
        let rollout = column(row, "rollout_path").map(PathBuf::from);
        let parent = column(row, "attached_thread_parent_id").or_else(|| parent(&src));
        let mut record = SessionRecord {
            native_id: id.clone(),
            title: title
                .or_else(|| {
                    preview.as_deref().map(|text| {
                        if origin.as_deref() == Some("verre") {
                            verre_agent_api::prompt_title(text)
                        } else {
                            text.to_owned()
                        }
                    })
                })
                .unwrap_or_else(|| "Codex thread".into()),
            preview,
            cwd: column(row, "cwd").map(PathBuf::from),
            created_at: times(row, "created_at_ms", "created_at"),
            updated_at: times(row, "updated_at_ms", "updated_at").unwrap_or_default(),
            source: source_kind(&src, origin.as_deref()),
            origin: origin.or_else(|| src.as_str().map(str::to_owned)),
            model: column(row, "model"),
            resumable: true,
            parent_native_id: parent,
            internal: codex_internal_source(&src),
        }
        .classify("codex");
        let file = files.remove(&id);
        let mut paths = file.map(|file| file.paths).unwrap_or_default();
        if let Some(rollout) = rollout {
            if rollout_id(&rollout).is_some_and(|found| found == id) {
                if rollout.is_file() {
                    paths.push(rollout);
                } else {
                    stamps.push((rollout, None));
                }
            }
        }
        sort_and_dedup_parts(&mut paths);
        if record.parent_native_id.is_none() && record.internal {
            record.parent_native_id = paths.first().and_then(|path| rollout_parent(path));
        }
        let mut disk_mark = String::new();
        for path in &paths {
            let stamp = file_mark(path);
            if let Some(stamp) = stamp.as_deref() {
                disk_mark.push_str(stamp);
            }
            stamps.push((path.clone(), stamp));
        }
        if !paths.is_empty() {
            disk_mark.push_str(":source:rollout-v3");
            if paths.len() > 1 {
                disk_mark.push_str(":split");
            }
            if paths.iter().any(|path| is_compressed_rollout(path)) {
                disk_mark.push_str(":compressed");
            }
        }
        let primary = paths
            .last()
            .map(|path| crate::files::normalize(path).display().to_string())
            .unwrap_or_default();
        let mark = format!("{archived}{}{primary}{disk_mark}", record_mark(&record));
        files.insert(
            id,
            NativeFile {
                record: Some(record),
                paths,
                mark,
                archived,
            },
        );
    }
    Ok(())
}

fn read_projection_inventory(path: &Path, files: &mut HashMap<String, NativeFile>) -> Result<()> {
    let conn = open_readonly(path).map_err(internal)?;
    let mut stmt = conn
        .prepare("SELECT thread_id, next_rollout_ordinal FROM thread_history_projection_state")
        .map_err(internal)?;
    let mut rows = stmt.query([]).map_err(internal)?;
    while let Some(row) = rows.next().map_err(internal)? {
        let id: String = row.get(0).map_err(internal)?;
        let ordinal: i64 = row.get(1).map_err(internal)?;
        if let Some(file) = files.get_mut(&id) {
            file.mark.push_str(&format!(":{ordinal}"));
            continue;
        }
        let span = conn.query_row(
                "SELECT min(started_at), max(coalesce(completed_at,started_at)), count(*) FROM thread_turns WHERE thread_id=?1",
                [&id], |row| Ok((row.get(0)?, row.get::<_, Option<i64>>(1)?, row.get::<_, i64>(2)?))
            ).map_err(internal)?;
        if span.2 == 0 {
            continue;
        }
        let mut record = blank(id.clone(), path, "Codex thread");
        record.created_at = span.0;
        record.updated_at = span.1.unwrap_or_default();
        record.origin = Some("history projection".into());
        files.insert(
            id,
            NativeFile {
                record: Some(record.classify("codex")),
                mark: format!("projection:{ordinal}"),
                archived: false,
                paths: Vec::new(),
            },
        );
    }
    Ok(())
}

fn read_catalog(path: &Path, files: &mut HashMap<String, NativeFile>) -> Result<()> {
    let conn = open_readonly(path).map_err(internal)?;
    let exists = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='local_thread_catalog')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(internal)?;
    if !exists {
        return Ok(());
    }
    let mut stmt = conn
        .prepare(
            "SELECT thread_id, display_title, source_created_at, source_updated_at, cwd
             FROM local_thread_catalog
             WHERE missing_candidate=0 AND host_id='local' AND source_kind != 'chatgpt'
             ORDER BY source_updated_at DESC",
        )
        .map_err(internal)?;
    let mut rows = stmt.query([]).map_err(internal)?;
    while let Some(row) = rows.next().map_err(internal)? {
        let id: String = row.get(0).map_err(internal)?;
        if files.contains_key(&id) {
            continue;
        }
        let title: String = row.get(1).map_err(internal)?;
        let created: f64 = row.get(2).map_err(internal)?;
        let updated: f64 = row.get(3).map_err(internal)?;
        let raw_cwd: Option<String> = row.get(4).map_err(internal)?;
        let record = SessionRecord {
            native_id: id.clone(),
            title,
            preview: None,
            cwd: raw_cwd.map(PathBuf::from),
            created_at: Some((created * 1000.0) as i64),
            updated_at: (updated * 1000.0) as i64,
            source: ThreadSource::Desktop,
            origin: Some("Codex desktop catalog (local)".into()),
            model: None,
            resumable: false,
            parent_native_id: None,
            internal: false,
        }
        .classify("codex");
        files.insert(
            id,
            NativeFile {
                mark: record_mark(&record),
                record: Some(record),
                paths: Vec::new(),
                archived: false,
            },
        );
    }
    Ok(())
}

fn database(root: &Path, prefix: &str) -> Option<PathBuf> {
    paths(root)
        .ok()?
        .into_iter()
        .filter_map(|path| {
            let version = path
                .file_name()?
                .to_str()?
                .strip_prefix(prefix)?
                .strip_suffix(".sqlite")?
                .parse::<u64>()
                .ok()?;
            Some((version, path))
        })
        .max()
        .map(|(_, path)| path)
}

fn column(row: &Row<'_>, name: &str) -> Option<String> {
    row.get::<_, Option<String>>(name)
        .ok()
        .flatten()
        .filter(|value| !value.trim().is_empty())
}

fn times(row: &Row<'_>, ms: &str, seconds: &str) -> Option<i64> {
    row.get::<_, Option<i64>>(ms).ok().flatten().or_else(|| {
        row.get::<_, i64>(seconds)
            .ok()
            .map(|seconds| seconds.saturating_mul(1000))
    })
}

fn rollouts(dir: &Path) -> Result<HashMap<String, Vec<PathBuf>>> {
    let mut files: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        for path in paths(&dir)? {
            if path.is_symlink() {
                continue;
            }
            if path.is_dir() {
                dirs.push(path);
            } else if let Some(id) = rollout_id(&path) {
                files.entry(id.to_owned()).or_default().push(path);
            }
        }
    }
    Ok(files)
}

fn rollout_id(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?.strip_prefix("rollout-")?;
    let name = name
        .strip_suffix(".jsonl.zst")
        .or_else(|| name.strip_suffix(".jsonl"))?;
    name.get(20..56).filter(|id| uuid(id))
}

/// The ID Codex gives the file itself. It is the thread ID until a revert moves the thread to a new
/// file, named `rollout-<time>-<thread ID>_<file ID>`.
fn rollout_file_id(path: &Path) -> Option<&str> {
    let thread = rollout_id(path)?;
    let name = path.file_name()?.to_str()?;
    let (_, rest) = name.split_once(thread)?;
    match rest.strip_prefix('_') {
        Some(own) => own.split('.').next(),
        None => Some(thread),
    }
}

pub(super) fn rollout_record(parts: &[PathBuf], id: String) -> Result<Option<SessionRecord>> {
    let mut record = blank(id, &parts[0], "Codex thread");
    record.resumable = true;
    for row in json_lines::<Value>(&parts[0])?.take(64) {
        let payload = &row["payload"];
        match row["type"].as_str() {
            Some("session_meta") => {
                if codex_web_source(&payload["source"]) {
                    return Ok(None);
                }
                record.origin = string(payload, "originator");
                record.source = source_kind(&payload["source"], record.origin.as_deref());
                record.internal = codex_internal_source(&payload["source"]);
                record.parent_native_id = parent(&payload["source"])
                    .or_else(|| meta_parent(payload).filter(|_| record.internal));
                record.created_at =
                    timestamp(&payload["timestamp"]).or_else(|| timestamp(&row["timestamp"]));
                record.cwd = string(payload, "cwd").map(PathBuf::from);
            }
            Some("event_msg") if payload["type"] == "user_message" => {
                record.preview = first_text(&payload["message"]);
                if let Some(preview) = &record.preview {
                    record.title = preview
                        .lines()
                        .next()
                        .unwrap_or(preview)
                        .chars()
                        .take(100)
                        .collect();
                }
                break;
            }
            Some("event_msg")
                if payload["type"] == "item_completed"
                    && payload["item"]["type"] == "UserMessage" =>
            {
                record.preview = first_text(&payload["item"]["content"]);
                if let Some(preview) = &record.preview {
                    record.title = preview
                        .lines()
                        .next()
                        .unwrap_or(preview)
                        .chars()
                        .take(100)
                        .collect();
                }
                break;
            }
            _ => {}
        }
    }
    let mut latest = record.created_at;
    let mut modified = record.updated_at;
    for path in parts {
        modified = modified.max(modified_ms(path));
        for row in json_lines::<RolloutTimestamp>(path)? {
            latest = latest.max(row.timestamp.as_deref().and_then(timestamp_text));
        }
    }
    record.updated_at = latest.unwrap_or(modified);
    Ok(Some(record.classify("codex")))
}

#[derive(serde::Deserialize)]
struct RolloutTimestamp {
    timestamp: Option<String>,
}

fn source_kind(source: &Value, origin: Option<&str>) -> ThreadSource {
    match (
        source.as_str(),
        origin.unwrap_or_default().to_ascii_lowercase().as_str(),
    ) {
        // Threads started before the rename keep the old client name in Codex's store.
        (_, "verre" | "vetro") => ThreadSource::Verre,
        (Some("exec"), _) | (_, "codex_exec") => ThreadSource::Exec,
        (
            _,
            "codex desktop" | "codex_desktop" | "codex_app" | "codex app" | "codex_work_desktop",
        ) => ThreadSource::Desktop,
        (Some("cli"), _) | (_, "codex_cli_rs") => ThreadSource::Cli,
        (Some("vscode"), _) | (_, "codex_vscode") => ThreadSource::Ide,
        _ => ThreadSource::Unknown,
    }
}

fn parent(source: &Value) -> Option<String> {
    string(&source["subagent"]["thread_spawn"], "parent_thread_id")
        .or_else(|| string(&source["subAgent"]["threadSpawn"], "parentThreadId"))
}

/// Review and guardian sub-agents name their parent only in the `session_meta` that opens
/// their rollout; the state database and their source leave it out.
fn meta_parent(payload: &Value) -> Option<String> {
    string(payload, "parent_thread_id")
}

fn rollout_parent(path: &Path) -> Option<String> {
    let line = raw_lines(path).ok()?.next()?;
    let row = serde_json::from_slice::<Value>(&line).ok()?;
    (row["type"] == "session_meta")
        .then(|| meta_parent(&row["payload"]))
        .flatten()
}

fn raw_lines(path: &Path) -> Result<impl Iterator<Item = Vec<u8>>> {
    raw_lines_until(path, None)
}

/// `end` counts uncompressed bytes.
fn raw_lines_until(path: &Path, end: Option<u64>) -> Result<impl Iterator<Item = Vec<u8>>> {
    let file = File::open(path).map_err(internal)?;
    let reader: Box<dyn Read> = if is_compressed_rollout(path) {
        Box::new(zstd::Decoder::new(file).map_err(internal)?)
    } else {
        Box::new(file)
    };
    Ok(BufReader::new(reader.take(end.unwrap_or(u64::MAX)))
        .split(b'\n')
        .map_while(std::io::Result::ok))
}

fn json_lines<Record: serde::de::DeserializeOwned>(
    path: &Path,
) -> Result<impl Iterator<Item = Record>> {
    Ok(raw_lines(path)?.filter_map(|line| serde_json::from_slice::<Record>(&line).ok()))
}

/// A rollout file and the byte its part of the history ends at, or `None` for the whole file.
type Segment = (PathBuf, Option<u64>);

struct Lineage {
    segments: Vec<Segment>,
    missing: bool,
}

/// The files that make up a paginated thread, oldest first. Codex never rewrites one: a revert or a
/// fork starts a new file whose `history_base` says how much of an earlier file it continues, and
/// what lies past that point is no longer in the thread. Returns `None` for the older format, which
/// has no such reference.
fn rollout_lineage(
    files: &HashMap<String, Vec<PathBuf>>,
    current: &Path,
) -> Result<Option<Lineage>> {
    let mut segments: Vec<Segment> = vec![(current.to_owned(), None)];
    let mut missing = false;
    loop {
        let (path, _) = &segments[segments.len() - 1];
        let meta = raw_lines(path)?
            .next()
            .and_then(|line| serde_json::from_slice::<Value>(&line).ok())
            .map(|mut row| row["payload"].take())
            .unwrap_or_default();
        if meta["history_mode"] != "paginated" {
            if segments.len() == 1 {
                return Ok(None);
            }
            break;
        }
        let base = &meta["history_base"];
        if base.is_null() || inherits_hidden_history(&meta, path) {
            break;
        }
        let source = base["thread_id"].as_str().and_then(|id| {
            files
                .values()
                .flatten()
                .find(|path| rollout_file_id(path) == Some(id))
        });
        match (source, base["end_byte_offset"].as_u64()) {
            (Some(source), Some(end)) if segments.iter().all(|(path, _)| path != source) => {
                segments.push((source.clone(), Some(end)));
            }
            _ => {
                missing = true;
                break;
            }
        }
    }
    segments.reverse();
    Ok(Some(Lineage { segments, missing }))
}

/// Codex keeps what an attached thread (a subagent) inherits from its parent out of its history.
/// After a revert the base can also be an earlier part of the thread itself, which stays visible.
fn inherits_hidden_history(meta: &Value, path: &Path) -> bool {
    let base = &meta["history_base"];
    if meta["attached_thread"] != true || meta["forked_from_id"].is_null() {
        return false;
    }
    match meta["forked_from_ordinal_exclusive"].as_u64() {
        Some(fork) => base["end_ordinal_exclusive"].as_u64() <= Some(fork),
        None => {
            base["thread_id"] == meta["forked_from_id"]
                || rollout_file_id(path) == meta["id"].as_str()
        }
    }
}

fn missing_history_notice(id: &str) -> ItemDraft {
    ItemDraft {
        id: format!("{id}:missing-history"),
        ts: None,
        turn_id: None,
        kind: ItemKind::Notice {
            level: NoticeLevel::Warning,
            text: "Earlier messages of this thread are missing from Codex's files.".into(),
            detail: None,
        },
    }
}

pub(in crate::history) fn fallback(root: &Path, id: &str) -> Result<Option<Transcript>> {
    let mut files: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for folder in ["sessions", "archived_sessions"] {
        for (id, parts) in rollouts(&root.join(folder))? {
            files.entry(id).or_default().extend(parts);
        }
    }
    let selected = state_rollout(root, id)?;
    let mut parts = files.remove(id).unwrap_or_default();
    parts.extend(selected.clone());
    sort_and_dedup_parts(&mut parts);
    let current = selected.or_else(|| parts.last().cloned());
    files.insert(id.to_owned(), parts.clone());
    let lineage = match &current {
        Some(current) => rollout_lineage(&files, current)?,
        None => None,
    };
    let reverted =
        lineage.is_some() && current.is_some_and(|current| rollout_file_id(&current) != Some(id));
    let Lineage { segments, missing } = lineage.unwrap_or_else(|| Lineage {
        segments: parts.into_iter().map(|path| (path, None)).collect(),
        missing: false,
    });

    let projection_db = database(root, "thread_history_");
    let allow_projection = !missing
        && match segments.as_slice() {
            [] => true,
            [(only, _)] => !is_compressed_rollout(only) && rollout_file_id(only) == Some(id),
            _ => false,
        };
    let mut projection_error = None;
    let mut projection = None;
    let mut projection_read = false;
    if allow_projection {
        if let Some(path) = &projection_db {
            match open_readonly(path).map_err(internal).and_then(|conn| {
                if !projection_covers_rollout(&conn, id, &segments)? {
                    return Ok(None);
                }
                projection_read = true;
                let transcript = read_projection(&conn, id)?;
                Ok((!transcript.items.is_empty()).then_some(transcript))
            }) {
                Ok(found) => projection = found,
                Err(error) => projection_error = Some(error),
            }
        }
    }
    if let Some(mut transcript) = projection {
        if let Ok(rollout) = read_rollouts(&segments, id, false) {
            transcript.usage = rollout.usage;
            add_turn_ends(&mut transcript.items, rollout.items);
        }
        return Ok(Some(transcript));
    }
    if !segments.is_empty() {
        let mut transcript = read_rollouts(&segments, id, true)?;
        if missing {
            transcript.items.insert(0, missing_history_notice(id));
        }
        if reverted
            || transcript
                .items
                .iter()
                .any(|item| !matches!(item.kind, ItemKind::TurnEnd { .. }))
        {
            return Ok(Some(transcript));
        }
        if !projection_read {
            if let Some(path) = &projection_db {
                match open_readonly(path)
                    .map_err(internal)
                    .and_then(|conn| read_projection(&conn, id))
                {
                    Ok(mut projected) if !projected.items.is_empty() => {
                        projected.usage = transcript.usage;
                        add_turn_ends(&mut projected.items, transcript.items);
                        return Ok(Some(projected));
                    }
                    Ok(_) => {}
                    Err(error) => projection_error = Some(error),
                }
            }
        }
        if !transcript.items.is_empty() || transcript.usage != ThreadUsage::default() {
            return Ok(Some(transcript));
        }
    }
    projection_error.map_or(Ok(None), Err)
}

/// Codex's `thread_history_*.sqlite` tracks one byte offset per thread and stalls once a rollout
/// splits across window files or lags behind active writes. Only treat it as complete when its
/// recorded byte offset matches the single uncompressed rollout on disk.
fn projection_covers_rollout(conn: &Connection, id: &str, segments: &[Segment]) -> Result<bool> {
    let [(only, _)] = segments else {
        return Ok(segments.is_empty());
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT next_rollout_byte_offset FROM thread_history_projection_state WHERE thread_id=?1",
    ) else {
        return Ok(true);
    };
    let offset = stmt
        .query_row([id], |row| row.get::<_, i64>(0))
        .optional()
        .map_err(internal)?;
    let Some(offset) = offset.and_then(|value| u64::try_from(value).ok()) else {
        return Ok(false);
    };
    Ok(fs::metadata(only).is_ok_and(|meta| meta.len() == offset))
}

fn state_rollout(root: &Path, id: &str) -> Result<Option<PathBuf>> {
    let Some(path) = database(root, "state_") else {
        return Ok(None);
    };
    let conn = open_readonly(&path).map_err(internal)?;
    let path = conn
        .query_row(
            "SELECT rollout_path FROM threads WHERE id=?1",
            [id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(internal)?
        .map(PathBuf::from);
    Ok(path.filter(|path| path.is_file() && rollout_id(path) == Some(id)))
}

/// The projection keeps no turn ends among its items, so they come from the rollout.
fn add_turn_ends(items: &mut Vec<ItemDraft>, ends: Vec<ItemDraft>) {
    let mut ends: HashMap<_, _> = ends
        .into_iter()
        .filter_map(|end| Some((end.turn_id.clone()?, end)))
        .collect();
    let mut last = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        if let Some(turn) = &item.turn_id {
            last.insert(turn.clone(), index);
        }
    }
    *items = std::mem::take(items)
        .into_iter()
        .enumerate()
        .flat_map(|(index, item)| {
            let end = item
                .turn_id
                .as_ref()
                .filter(|turn| last[*turn] == index)
                .and_then(|turn| ends.remove(turn));
            std::iter::once(item).chain(end)
        })
        .collect();
}

/// Without `include_items` only the usage and the turn ends are read.
fn read_rollouts(segments: &[Segment], id: &str, include_items: bool) -> Result<Transcript> {
    static TOKEN_COUNT: LazyLock<Finder<'static>> =
        LazyLock::new(|| Finder::new(b"\"token_count\""));
    static EVENT_MSG: LazyLock<Finder<'static>> = LazyLock::new(|| Finder::new(b"\"event_msg\""));
    static TURN_CONTEXT: LazyLock<Finder<'static>> =
        LazyLock::new(|| Finder::new(b"\"turn_context\""));
    static TURN_EDGE: LazyLock<[Finder<'static>; 3]> = LazyLock::new(|| {
        ["\"task_started\"", "\"task_complete\"", "\"turn_aborted\""].map(Finder::new)
    });
    static EXEC_CMD: LazyLock<Finder<'static>> = LazyLock::new(|| Finder::new(b"\"exec_command_"));

    let mut items: Vec<ItemDraft> = Vec::new();
    let mut positions = HashMap::new();
    let mut usage = ThreadUsage::default();
    let mut turn_usage = None;
    let mut run = TurnRun::default();
    for (path, end) in segments {
        let part = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        for (index, line) in raw_lines_until(path, *end)?.enumerate() {
            if !include_items {
                if TOKEN_COUNT.find(&line).is_none()
                    && TURN_CONTEXT.find(&line).is_none()
                    && TURN_EDGE.iter().all(|edge| edge.find(&line).is_none())
                {
                    continue;
                }
            } else if EVENT_MSG.find(&line).is_none()
                && EXEC_CMD.find(&line).is_none()
                && TURN_CONTEXT.find(&line).is_none()
            {
                continue;
            }
            let Ok(row) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let payload = &row["payload"];
            if row["type"] == "event_msg" && payload["type"] == "token_count" {
                if let Some(snapshot) = rollout_usage(&payload["info"]) {
                    turn_usage.clone_from(&snapshot.last_turn);
                    usage = snapshot;
                }
                continue;
            }
            if row["type"] == "turn_context" {
                run = TurnRun {
                    model: string(payload, "model"),
                    effort: string(payload, "effort"),
                    thinking_ms: None,
                };
                continue;
            }
            let ts = timestamp(&row["timestamp"]);
            let kind = match payload["type"].as_str() {
                Some("task_started") if row["type"] == "event_msg" => {
                    turn_usage = None;
                    run = TurnRun::default();
                    continue;
                }
                Some("task_complete") if row["type"] == "event_msg" => {
                    if let Some(turn) = payload["turn_id"].as_str() {
                        let item = ItemDraft::turn_end(
                            turn,
                            StopReason::EndTurn,
                            ts,
                            payload["duration_ms"].as_u64(),
                            turn_usage.take(),
                        )
                        .with_run(std::mem::take(&mut run));
                        upsert_rollout_item(&mut items, &mut positions, item);
                    } else {
                        verre_agent_api::drift::report(
                            "codex",
                            "rollout task_complete",
                            Some("missing-turn-id"),
                        );
                    }
                    continue;
                }
                Some("turn_aborted") if row["type"] == "event_msg" => {
                    if let Some(turn) = payload["turn_id"].as_str() {
                        let item = ItemDraft::turn_end(
                            turn,
                            StopReason::Cancelled,
                            ts,
                            payload["duration_ms"].as_u64(),
                            turn_usage.take(),
                        )
                        .with_run(std::mem::take(&mut run));
                        upsert_rollout_item(&mut items, &mut positions, item);
                    }
                    continue;
                }
                _ if !include_items => continue,
                Some("item_started" | "item_completed") if row["type"] == "event_msg" => {
                    if let Some(item) = rollout_item(payload, ts) {
                        upsert_rollout_item(&mut items, &mut positions, item);
                    }
                    continue;
                }
                Some("user_message") if row["type"] == "event_msg" => ItemKind::UserMessage {
                    content: string(payload, "message")
                        .into_iter()
                        .map(|text| ContentBlock::Text { text })
                        .collect(),
                },
                Some("agent_message") if row["type"] == "event_msg" => ItemKind::AgentMessage {
                    text: string(payload, "message").unwrap_or_default(),
                    streaming: false,
                },
                Some("exec_command_begin" | "exec_command_end") => {
                    let Some(id) = string(payload, "call_id") else {
                        continue;
                    };
                    let raw = json!({
                        "id": id,
                        "type": "commandExecution",
                        "command": payload["command"],
                        "cwd": payload["cwd"],
                        "aggregatedOutput": payload["aggregated_output"],
                        "exitCode": payload["exit_code"],
                        "status": if payload["type"] == "exec_command_begin" { "inProgress" } else { "completed" },
                        "completedAtMs": if payload["type"] == "exec_command_end" { ts } else { None },
                    });
                    if let Some(item) = projected_item(&raw, ts, string(payload, "turn_id")) {
                        upsert_rollout_item(&mut items, &mut positions, item);
                    }
                    continue;
                }
                _ => continue,
            };
            items.push(ItemDraft {
                id: format!("{id}:{part}:{index}"),
                ts,
                turn_id: None,
                kind,
            });
        }
    }
    Ok(Transcript {
        items,
        usage,
        ..Transcript::default()
    })
}

fn rollout_usage(info: &Value) -> Option<ThreadUsage> {
    let window = info["model_context_window"]
        .as_u64()
        .filter(|window| *window > 0);
    let tokens = |raw: &Value, active_context: bool| {
        let input = raw["input_tokens"].as_u64();
        let output = raw["output_tokens"].as_u64();
        let mut usage = TokenUsage {
            input,
            cached_input: raw["cached_input_tokens"].as_u64(),
            output,
            reasoning: raw["reasoning_output_tokens"].as_u64(),
            context_used: if active_context {
                raw["total_tokens"]
                    .as_u64()
                    .or_else(|| Some(input?.saturating_add(output?)))
            } else {
                None
            },
            context_window: None,
            context_percent: None,
        };
        (usage != TokenUsage::default()).then(|| {
            usage.context_window = window;
            usage
        })
    };
    let last_turn = tokens(&info["last_token_usage"], true);
    let total = tokens(&info["total_token_usage"], false);
    (last_turn.is_some() || total.is_some()).then_some(ThreadUsage {
        last_turn,
        total,
        ..ThreadUsage::default()
    })
}

fn rollout_item(event: &Value, ts: Option<i64>) -> Option<ItemDraft> {
    let item = &event["item"];
    let item_type = item["type"].as_str();
    let Some(native_id) = string(item, "id") else {
        verre_agent_api::drift::report("codex", "rollout item without id", item_type);
        return None;
    };
    let done = event["type"] == "item_completed";
    let started_ts = event["started_at_ms"].as_i64().or(ts);
    let completed_ts = event["completed_at_ms"]
        .as_i64()
        .or_else(|| done.then_some(ts).flatten());
    let status = if done {
        item["status"].as_str().unwrap_or("completed")
    } else {
        "inProgress"
    };
    let mapped = match item_type? {
        "UserMessage" if done => json!({
            "id": native_id,
            "type": "userMessage",
            "content": item["content"],
        }),
        "AgentMessage" if done => {
            let text = string(item, "text")
                .unwrap_or_else(|| text_blocks(&item["content"]).collect::<Vec<_>>().join("\n"));
            json!({ "id": native_id, "type": "agentMessage", "text": text })
        }
        "Reasoning" if done => json!({
            "id": native_id,
            "type": "reasoning",
            "summary": first_present(item, &["summary_text", "summary"]),
            "content": first_present(item, &["raw_content", "content"]),
        }),
        "Plan" if done => json!({
            "id": native_id,
            "type": "plan",
            "text": item["text"],
        }),
        "ContextCompaction" if done => json!({
            "id": native_id,
            "type": "contextCompaction",
        }),
        "HookPrompt" if done => json!({
            "id": native_id,
            "type": "hookPrompt",
            "fragments": item["fragments"],
        }),
        "EnteredReviewMode" if done => json!({
            "id": native_id,
            "type": "enteredReviewMode",
            "review": item["review"],
        }),
        "ExitedReviewMode" if done => json!({
            "id": native_id,
            "type": "exitedReviewMode",
            "review": item["review"],
        }),
        "UserMessage" | "AgentMessage" | "Reasoning" | "Plan" | "ContextCompaction"
        | "HookPrompt" | "EnteredReviewMode" | "ExitedReviewMode" => return None,
        "CommandExecution" => json!({
            "id": native_id,
            "type": "commandExecution",
            "command": item["command"],
            "cwd": item["cwd"],
            "aggregatedOutput": first_present(item, &["aggregated_output", "aggregatedOutput"]),
            "exitCode": first_present(item, &["exit_code", "exitCode"]),
            "status": status,
            "completedAtMs": completed_ts,
        }),
        "FileChange" => json!({
            "id": native_id,
            "type": "fileChange",
            "changes": normalize_file_changes(&item["changes"]),
            "status": status,
        }),
        "McpToolCall" => json!({
            "id": native_id,
            "type": "mcpToolCall",
            "server": item["server"],
            "tool": item["tool"],
            "arguments": item["arguments"],
            "result": item["result"],
            "error": item["error"],
            "status": status,
        }),
        "DynamicToolCall" => json!({
            "id": native_id,
            "type": "dynamicToolCall",
            "tool": item["tool"],
            "arguments": item["arguments"],
            "contentItems": first_present(item, &["content_items", "contentItems"]),
            "status": status,
        }),
        "FunctionCallOutput" => json!({
            "id": native_id,
            "type": "functionCallOutput",
            "name": item["name"],
            "namespace": item["namespace"],
            "output": item["output"],
        }),
        "WebSearch" => json!({
            "id": native_id,
            "type": "webSearch",
            "query": item["query"],
            "action": item["action"],
            "results": item["results"],
        }),
        "ImageView" => json!({
            "id": native_id,
            "type": "imageView",
            "path": item["path"],
        }),
        "Sleep" => json!({
            "id": native_id,
            "type": "sleep",
            "durationMs": first_present(item, &["durationMs", "duration_ms"]),
        }),
        "ImageGeneration" => json!({
            "id": native_id,
            "type": "imageGeneration",
            "status": status,
            "revisedPrompt": first_present(item, &["revisedPrompt", "revised_prompt"]),
            "savedPath": first_present(item, &["savedPath", "saved_path"]),
            "failure": item["failure"],
        }),
        "SubAgentActivity" => json!({
            "id": native_id,
            "type": "subAgentActivity",
            "kind": item["kind"],
            "agentThreadId": first_present(item, &["agent_thread_id", "agentThreadId"]),
            "agentPath": first_present(item, &["agent_path", "agentPath"]),
            "model": item["model"],
            "reasoningEffort": first_present(item, &["reasoning_effort", "reasoningEffort"]),
        }),
        "CollabAgentToolCall" => json!({
            "id": native_id,
            "type": "collabAgentToolCall",
            "tool": item["tool"].as_str().map(normalize_collab_tool),
            "status": status,
            "senderThreadId": first_present(item, &["sender_thread_id", "senderThreadId"]),
            "receiverThreadIds": first_present(item, &["receiver_thread_ids", "receiverThreadIds"]),
            "prompt": item["prompt"],
            "agentsStates": first_present(item, &["agents_states", "agentsStates"]),
            "completedAtMs": completed_ts,
        }),
        "Extension" => map_rollout_extension(&native_id, item, status),
        other => {
            verre_agent_api::drift::report("codex", "rollout item", Some(other));
            return None;
        }
    };
    projected_item(&mapped, started_ts, string(event, "turn_id"))
}

fn first_present<'a>(value: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter()
        .find_map(|key| value.get(*key).filter(|entry| !entry.is_null()))
        .unwrap_or(&Value::Null)
}

fn normalize_collab_tool(name: &str) -> &str {
    match name {
        "spawn_agent" => "spawnAgent",
        "send_input" => "sendInput",
        "resume_agent" => "resumeAgent",
        "close_agent" => "closeAgent",
        "send_message" => "sendMessage",
        "followup_task" => "followupTask",
        "interrupt_agent" => "interruptAgent",
        "list_agents" => "listAgents",
        other => other,
    }
}

fn normalize_file_changes(raw: &Value) -> Value {
    if raw.is_array() {
        return raw.clone();
    }
    let Some(map) = raw.as_object() else {
        return Value::Array(Vec::new());
    };
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort_unstable_by_key(|(left, _)| *left);
    Value::Array(
        entries
            .into_iter()
            .map(|(path, change)| {
                let kind_type = change["type"].as_str().unwrap_or("update");
                let diff = change["unified_diff"]
                    .as_str()
                    .or_else(|| change["content"].as_str())
                    .unwrap_or_default();
                let kind = match change["move_path"].as_str() {
                    Some(move_path) => json!({ "type": kind_type, "move_path": move_path }),
                    None => json!({ "type": kind_type }),
                };
                json!({ "path": path, "kind": kind, "diff": diff })
            })
            .collect(),
    )
}

fn map_rollout_extension(native_id: &str, item: &Value, status: &str) -> Value {
    match item["kind"].as_str() {
        Some("web.search") => json!({
            "id": native_id,
            "type": "webSearch",
            "query": item["query"],
            "action": item["action"],
            "results": item["results"],
        }),
        Some("clock.sleep") => json!({
            "id": native_id,
            "type": "sleep",
            "durationMs": first_present(item, &["durationMs", "duration_ms"]),
        }),
        Some("image_gen.generation") => json!({
            "id": native_id,
            "type": "imageGeneration",
            "status": status,
            "revisedPrompt": first_present(item, &["revisedPrompt", "revised_prompt"]),
            "savedPath": first_present(item, &["savedPath", "saved_path"]),
            "failure": item["failure"],
        }),
        other => {
            let sanitized = other.map(|kind| kind.replace('.', "_"));
            verre_agent_api::drift::report("codex", "rollout extension", sanitized.as_deref());
            json!({
                "id": native_id,
                "type": "dynamicToolCall",
                "tool": other.unwrap_or("extension"),
                "status": status,
                "arguments": item["arguments"],
            })
        }
    }
}

fn upsert_rollout_item(
    items: &mut Vec<ItemDraft>,
    positions: &mut HashMap<String, usize>,
    mut item: ItemDraft,
) {
    if let Some(previous) = positions.get(&item.id).map(|index| &mut items[*index]) {
        let ts = item.ts;
        item.ts = previous.ts.or(ts);
        if let ItemKind::ToolCall(tool) = &mut item.kind {
            if let ItemKind::ToolCall(old) = &previous.kind {
                if let (
                    Some(ToolContent::Terminal { command, cwd, .. }),
                    Some(ToolContent::Terminal {
                        command: old_command,
                        cwd: old_cwd,
                        ..
                    }),
                ) = (tool.content.first_mut(), old.content.first())
                {
                    if command.is_none() {
                        command.clone_from(old_command);
                        if let Some(recovered) = command.as_deref() {
                            if tool.title == "Run command" {
                                tool.title = recovered.to_owned();
                            }
                            if let Some(map) = tool.input.as_mut().and_then(Value::as_object_mut) {
                                map.insert("command".into(), json!(recovered));
                            }
                        }
                    }
                    if cwd.is_none() {
                        cwd.clone_from(old_cwd);
                        if let Some(recovered) = cwd.as_deref() {
                            if let Some(map) = tool.input.as_mut().and_then(Value::as_object_mut) {
                                map.insert("cwd".into(), json!(recovered));
                            }
                        }
                    }
                }
            }
            if tool.status != ToolStatus::InProgress && ts.is_some() {
                match tool.input.as_mut() {
                    Some(Value::Object(map)) => {
                        map.entry("completedAtMs".to_owned())
                            .or_insert_with(|| json!(ts));
                    }
                    None => tool.input = Some(json!({ "completedAtMs": ts })),
                    Some(_) => {}
                }
            }
        }
        *previous = item;
    } else {
        positions.insert(item.id.clone(), items.len());
        items.push(item);
    }
}

fn text_blocks(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["text"].as_str())
}

fn read_projection(conn: &Connection, id: &str) -> Result<Transcript> {
    let mut stmt = conn
        .prepare(
            "SELECT item_json, turn_id, coalesce(started_at_ms,created_at_ms), completed_at_ms
         FROM thread_items WHERE thread_id=?1 ORDER BY rollout_ordinal",
        )
        .map_err(internal)?;
    let mut rows = stmt.query([id]).map_err(internal)?;
    let mut items = Vec::new();
    while let Some(row) = rows.next().map_err(internal)? {
        let raw = row
            .get_ref(0)
            .and_then(|value| Ok(value.as_str()?))
            .map_err(internal)?;
        let Ok(mut raw) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if let Some(completed) = row.get::<_, Option<i64>>(3).map_err(internal)? {
            raw["completedAtMs"] = json!(completed);
        }
        if let Some(item) = projected_item(
            &raw,
            row.get(2).map_err(internal)?,
            row.get(1).map_err(internal)?,
        ) {
            items.push(item);
        }
    }
    Ok(Transcript {
        items,
        ..Transcript::default()
    })
}

fn projected_item(raw: &Value, ts: Option<i64>, turn_id: Option<String>) -> Option<ItemDraft> {
    verre_agent_codex::map_thread_item(raw, turn_id.as_deref(), ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_started_under_the_former_name_still_count_as_verre() {
        for origin in ["verre", "Vetro"] {
            assert_eq!(
                source_kind(&json!("vscode"), Some(origin)),
                ThreadSource::Verre
            );
        }
    }

    #[test]
    fn imports_only_present_local_coding_catalog_rows() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("catalog.db");
        let catalog = Connection::open(&path).unwrap();
        catalog
            .execute_batch(
                "CREATE TABLE local_thread_catalog(thread_id, display_title, source_created_at,
             source_updated_at, cwd, host_id, source_kind, missing_candidate);
             INSERT INTO local_thread_catalog VALUES
                ('local','Local',1.0,2.0,'/project','local','cli',0),
                ('local-web','Web',1.0,2.0,NULL,'local','chatgpt',0),
                ('web','Web',1.0,2.0,NULL,'chatgpt','chatgpt',0),
                ('remote','Remote',1.0,2.0,'/private/tmp/verre-probe','remote-control:mac','cli',0),
                ('missing','Missing',1.0,2.0,NULL,'local','cli',1)",
            )
            .unwrap();
        let mut files = HashMap::new();
        read_catalog(&path, &mut files).unwrap();
        assert_eq!(files.len(), 1);
        let record = files["local"].record.as_ref().unwrap();
        assert_eq!(record.source, ThreadSource::Desktop);
        assert_eq!(record.cwd.as_deref(), Some(Path::new("/project")));
        assert!(!record.resumable);
    }

    #[test]
    fn web_state_records_cannot_be_reintroduced_by_projections() {
        let root = tempfile::tempdir().unwrap();
        let state = Connection::open(root.path().join("state_1.sqlite")).unwrap();
        state
            .execute_batch(
                "CREATE TABLE threads(id, source);
             INSERT INTO threads VALUES ('local','cli'), ('web','chatgpt'), ('cloud','\"cloud\"');",
            )
            .unwrap();
        let history = Connection::open(root.path().join("thread_history_1.sqlite")).unwrap();
        history
            .execute_batch(
                "CREATE TABLE thread_history_projection_state(thread_id, next_rollout_ordinal);
             INSERT INTO thread_history_projection_state VALUES ('web',1), ('projected',1);
             CREATE TABLE thread_turns(thread_id, started_at, completed_at);
             INSERT INTO thread_turns VALUES ('web',1,2), ('projected',1,2);",
            )
            .unwrap();
        let result = inventory(root.path()).unwrap();
        assert!(result.authoritative);
        assert!(result.errors.is_empty());
        assert_eq!(result.files.len(), 2);
        assert!(result.files.contains_key("local"));
        assert!(result.files.contains_key("projected"));
    }

    #[test]
    fn review_sub_agents_link_to_the_parent_their_rollout_names() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let id = "01a276e0-a577-7b50-b67b-74d00b0a99de";
        let rollout = sessions.join(format!("rollout-2026-12-14T23-26-03-{id}.jsonl"));
        fs::write(
            &rollout,
            concat!(
                r#"{"type":"session_meta","payload":{"id":"01a276e0-a577-7b50-b67b-74d00b0a99de","parent_thread_id":"parent","source":{"subagent":"review"}}}"#,
                "\n",
            ),
        )
        .unwrap();
        let state = Connection::open(root.path().join("state_1.sqlite")).unwrap();
        state
            .execute_batch(&format!(
                "CREATE TABLE threads(id, source, rollout_path);
                 INSERT INTO threads VALUES ('{id}', '{{\"subagent\":\"review\"}}', '{}');",
                rollout.display()
            ))
            .unwrap();
        let result = inventory(root.path()).unwrap();
        let record = result.files[id].record.as_ref().unwrap();
        assert!(record.internal);
        assert_eq!(record.parent_native_id.as_deref(), Some("parent"));
        let record = rollout_record(&[rollout], id.into()).unwrap().unwrap();
        assert_eq!(record.parent_native_id.as_deref(), Some("parent"));
    }

    #[test]
    fn bad_databases_do_not_hide_records_from_healthy_sources() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        fs::create_dir(path.join("sqlite")).unwrap();
        for name in [
            "state_1.sqlite",
            "thread_history_1.sqlite",
            "sqlite/codex.db",
        ] {
            fs::write(path.join(name), "corrupt").unwrap();
        }
        let catalog = Connection::open(path.join("sqlite/codex-dev.db")).unwrap();
        catalog.execute_batch(
            "CREATE TABLE local_thread_catalog(thread_id, display_title, source_created_at,
             source_updated_at, cwd, host_id, source_kind, missing_candidate);
             INSERT INTO local_thread_catalog VALUES ('healthy','Desktop',1.0,2.0,NULL,'local','cli',0)"
        ).unwrap();
        let result = inventory(path).unwrap();
        assert_eq!(result.errors.len(), 3);
        assert!(!result.authoritative);
        assert_eq!(
            result.files["healthy"].record.as_ref().unwrap().title,
            "Desktop"
        );
    }

    #[test]
    fn reads_all_segments_of_a_compressed_rollout() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let id = "01a07c95-7d45-7983-a759-ad414c92947e";
        for (clock, suffix, text) in [
            ("00-00-00", "", "first segment"),
            (
                "00-05-00",
                "_01a07cb2-cb63-7610-b7ff-ea388523104b",
                "second segment",
            ),
        ] {
            let path = sessions.join(format!("rollout-2026-09-07T{clock}-{id}{suffix}.jsonl.zst"));
            let body = if suffix.is_empty() {
                json!({"type": "event_msg", "payload": {"type": "user_message", "message": text}})
            } else {
                json!({"type": "event_msg", "payload": {"type": "item_completed", "item": {
                    "type": "UserMessage", "id": "message", "content": [{"type": "text", "text": text}],
                }}})
            };
            let mut line = serde_json::to_vec(&body).unwrap();
            line.push(b'\n');
            let compressed = zstd::encode_all(line.as_slice(), 1).unwrap();
            fs::write(path, compressed).unwrap();
        }
        assert_eq!(inventory(root.path()).unwrap().files.len(), 1);
        let transcript = fallback(root.path(), id).unwrap().unwrap();
        assert_eq!(transcript.items.len(), 2);
        assert_ne!(transcript.items[0].id, transcript.items[1].id);
        let actual: Vec<_> = transcript
            .items
            .into_iter()
            .filter_map(|item| {
                let ItemKind::UserMessage { content } = item.kind else {
                    return None;
                };
                match content.into_iter().next() {
                    Some(ContentBlock::Text { text }) => Some(text),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(actual, ["first segment", "second segment"]);
    }

    #[test]
    fn rollout_activity_uses_the_latest_native_timestamp_across_segments() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first.jsonl");
        let second = root.path().join("second.jsonl.zst");
        fs::write(
            &first,
            concat!(
                r#"{"type":"session_meta","payload":{"timestamp":"2026-09-07T00:00:00Z","source":"cli"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-09-07T00:01:00Z","payload":{"type":"user_message","message":"First prompt"}}"#,
                "\n",
            ),
        )
        .unwrap();
        let tail = concat!(
            r#"{"type":"event_msg","timestamp":"2026-09-07T00:05:00Z","payload":{"type":"task_complete"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-09-07T00:04:00Z"}"#,
            "\n",
            r#"{"type":"metadata","payload":{"title":"Renamed"}}"#,
            "\n",
        );
        fs::write(&second, zstd::encode_all(tail.as_bytes(), 1).unwrap()).unwrap();
        let id = "01a07c95-7d45-7983-a759-ad414c92947e";
        let record = rollout_record(&[first.clone(), second], id.into())
            .unwrap()
            .unwrap();
        assert_eq!(record.title, "First prompt");
        assert_eq!(
            Some(record.updated_at),
            timestamp_text("2026-09-07T00:05:00Z")
        );

        fs::write(&first, "{\"type\":\"metadata\"}\n").unwrap();
        let record = rollout_record(std::slice::from_ref(&first), id.into())
            .unwrap()
            .unwrap();
        assert_eq!(record.updated_at, modified_ms(&first));
    }

    #[test]
    fn aborted_rollout_turns_end_as_cancelled() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let id = "01a07c95-7d45-7983-a759-ad414c92947e";
        fs::write(
            sessions.join(format!("rollout-2026-09-07T00-00-00-{id}.jsonl")),
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"Stop me"}}
{"type":"event_msg","timestamp":"2026-09-07T00:00:05Z","payload":{"type":"turn_aborted","turn_id":"turn-one","reason":"interrupted"}}
"#,
        )
        .unwrap();
        let transcript = fallback(root.path(), id).unwrap().unwrap();
        let [_, end] = transcript.items.as_slice() else {
            panic!("expected a message and its end");
        };
        assert_eq!(end.turn_id.as_deref(), Some("turn-one"));
        assert!(matches!(
            end.kind,
            ItemKind::TurnEnd {
                stop_reason: StopReason::Cancelled,
                ..
            }
        ));
    }

    #[test]
    fn reads_latest_token_count_with_rollout_or_projection_items() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let id = "01a07c95-7d45-7983-a759-ad414c92947e";
        fs::write(
            sessions.join(format!("rollout-2026-09-07T00-00-00-{id}.jsonl")),
            r#"{"type":"event_msg","payload":{"type":"user_message","message":"rollout"}}
{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":9},"total_token_usage":{"input_tokens":9},"model_context_window":200000}}}
{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":42,"cached_input_tokens":12,"output_tokens":8,"reasoning_output_tokens":3,"total_tokens":50},"total_token_usage":{"input_tokens":100,"cached_input_tokens":24,"output_tokens":20,"reasoning_output_tokens":6,"total_tokens":120},"model_context_window":828400}}}
{"type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{}}}
{"type":"turn_context","payload":{"turn_id":"turn","model":"gpt-fixture","effort":"high"}}
{"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn","duration_ms":1500}}
"#,
        )
        .unwrap();

        let transcript = fallback(root.path(), id).unwrap().unwrap();
        assert_eq!(transcript.items.len(), 2);
        assert_eq!(
            transcript.usage,
            ThreadUsage {
                last_turn: Some(TokenUsage {
                    input: Some(42),
                    cached_input: Some(12),
                    output: Some(8),
                    reasoning: Some(3),
                    context_used: Some(50),
                    context_window: Some(828_400),
                    context_percent: None,
                }),
                total: Some(TokenUsage {
                    input: Some(100),
                    cached_input: Some(24),
                    output: Some(20),
                    reasoning: Some(6),
                    context_used: None,
                    context_window: Some(828_400),
                    context_percent: None,
                }),
                rate_limits: Vec::new(),
            }
        );

        let projection = Connection::open(root.path().join("thread_history_1.sqlite")).unwrap();
        projection
            .execute_batch(
                "CREATE TABLE thread_items(thread_id, rollout_ordinal, item_json, turn_id,
             started_at_ms, created_at_ms, completed_at_ms)",
            )
            .unwrap();
        let item = json!({"id": "projected", "type": "agentMessage", "text": "from projection"});
        projection
            .execute(
                "INSERT INTO thread_items VALUES (?1,1,?2,'turn',NULL,0,NULL)",
                (id, item.to_string()),
            )
            .unwrap();
        projection
            .execute(
                "INSERT INTO thread_items VALUES (?1,2,?2,'next',NULL,0,NULL)",
                (
                    id,
                    json!({"id": "later", "type": "agentMessage", "text": "later"}).to_string(),
                ),
            )
            .unwrap();
        let projected = fallback(root.path(), id).unwrap().unwrap();
        let ids: Vec<_> = projected
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(ids, ["projected", "turn:end", "later"]);
        assert_eq!(projected.items[1].kind, transcript.items[1].kind);
        assert!(matches!(
            &projected.items[1].kind,
            ItemKind::TurnEnd { duration_ms: Some(1500), run, .. }
                if run.model.as_deref() == Some("gpt-fixture")
        ));
        assert_eq!(projected.usage, transcript.usage);
    }

    #[test]
    fn native_exec_state_and_rollout_preserve_explicit_completion_metadata() {
        let root = tempfile::tempdir().unwrap();
        let id = "20000000-0000-4000-8000-000000000002";
        let state = Connection::open(root.path().join("state_5.sqlite")).unwrap();
        state
            .execute_batch(include_str!("../../../tests/fixtures/codex_state.sql"))
            .unwrap();
        drop(state);
        let sessions = root.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        fs::write(
            sessions.join(format!("rollout-2027-01-15T08-00-00-{id}.jsonl")),
            include_str!("../../../tests/fixtures/codex_rollout.jsonl"),
        )
        .unwrap();

        let inventory = inventory(root.path()).unwrap();
        assert!(inventory.authoritative && inventory.errors.is_empty());
        assert_eq!(inventory.files.len(), 1);
        let record = inventory.files[id].record.as_ref().unwrap();
        assert_eq!(record.source, ThreadSource::Exec);
        assert!(record.internal);
        assert_eq!(record.updated_at, 1_800_000_003_456);
        let transcript = fallback(root.path(), id).unwrap().unwrap();
        let [user, answer, first, second] = transcript.items.as_slice() else {
            panic!("expected the two native completion events");
        };
        assert_eq!(first.turn_id, user.turn_id);
        assert_eq!(first.turn_id, answer.turn_id);
        assert!(matches!(&answer.kind, ItemKind::AgentMessage { text, .. } if text == "Plum."));
        assert!(matches!(
            &first.kind,
            ItemKind::TurnEnd {
                stop_reason: StopReason::EndTurn,
                duration_ms: Some(3222),
                usage: Some(TokenUsage {
                    input: Some(12),
                    output: Some(3),
                    ..
                }),
                run: TurnRun {
                    model: Some(model),
                    effort: Some(effort),
                    thinking_ms: None,
                },
            } if model == "gpt-fixture" && effort == "high"
        ));
        assert!(matches!(
            &second.kind,
            ItemKind::TurnEnd {
                duration_ms: None,
                usage: None,
                run,
                ..
            } if *run == TurnRun::default()
        ));
    }

    #[test]
    fn reads_all_segments_of_uncompressed_split_rollout_despite_stale_projection() {
        let root = tempfile::tempdir().unwrap();
        let day1 = root
            .path()
            .join("sessions")
            .join("2026")
            .join("12")
            .join("12");
        let day2 = root
            .path()
            .join("sessions")
            .join("2026")
            .join("12")
            .join("13");
        fs::create_dir_all(&day1).unwrap();
        fs::create_dir_all(&day2).unwrap();
        let id = "01a26c00-1111-7000-8000-000000000001";
        let file1 = day1.join(format!("rollout-2026-12-12T23-00-00-{id}.jsonl"));
        let file2 = day2.join(format!(
            "rollout-2026-12-13T00-05-00-{id}_01a26c05-2222-7000-8000-000000000002.jsonl"
        ));
        let body1 = concat!(
            r#"{"timestamp":"2026-12-12T23:00:00Z","type":"session_meta","payload":{"id":"01a26c00-1111-7000-8000-000000000001","source":"vscode","originator":"Codex Desktop","cwd":"/repo"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-12T23:00:01Z","type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-1","item":{"type":"UserMessage","id":"u1","content":[{"type":"text","text":"Before compaction"}]}}}"#,
            "\n",
            r#"{"timestamp":"2026-12-12T23:00:02Z","type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-1","item":{"type":"AgentMessage","id":"a1","content":[{"type":"text","text":"Reply one"}]}}}"#,
            "\n",
            r#"{"timestamp":"2026-12-12T23:00:03Z","type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-1","item":{"type":"ContextCompaction","id":"cc1"}}}"#,
            "\n",
        );
        let body2 = concat!(
            r#"{"timestamp":"2026-12-13T00:05:00Z","type":"session_meta","payload":{"id":"01a26c00-1111-7000-8000-000000000001","source":"vscode","originator":"Codex Desktop","cwd":"/repo"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-13T00:05:01Z","type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"UserMessage","id":"u2","content":[{"type":"text","text":"After compaction"}]}}}"#,
            "\n",
            r#"{"timestamp":"2026-12-13T00:05:02Z","type":"event_msg","payload":{"type":"item_completed","turn_id":"turn-2","item":{"type":"AgentMessage","id":"a2","content":[{"type":"text","text":"Reply two"}]}}}"#,
            "\n",
        );
        fs::write(&file1, body1).unwrap();
        fs::write(&file2, body2).unwrap();

        let state = Connection::open(root.path().join("state_5.sqlite")).unwrap();
        state
            .execute_batch(
                "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, source TEXT,
                 originator TEXT, title TEXT, cwd TEXT, created_at_ms INTEGER, updated_at_ms INTEGER, archived INTEGER);",
            )
            .unwrap();
        state
            .execute(
                "INSERT INTO threads VALUES (?1,?2,'vscode','Codex Desktop','Split chat','/repo',1000,2000,0)",
                (id, file2.to_string_lossy().as_ref()),
            )
            .unwrap();
        drop(state);

        // Codex's thread_history projection stays frozen at File 1 after rollout split.
        let projection = Connection::open(root.path().join("thread_history_1.sqlite")).unwrap();
        projection
            .execute_batch(
                "CREATE TABLE thread_history_projection_state(thread_id TEXT PRIMARY KEY, next_rollout_byte_offset INTEGER, next_rollout_ordinal INTEGER);
                 CREATE TABLE thread_items(thread_id, rollout_ordinal, item_json, turn_id, started_at_ms, created_at_ms, completed_at_ms);",
            )
            .unwrap();
        projection
            .execute(
                "INSERT INTO thread_history_projection_state VALUES (?1,?2,1827)",
                (id, body1.len() as i64),
            )
            .unwrap();
        projection
            .execute(
                "INSERT INTO thread_items VALUES (?1,1,?2,'turn-1',1000,1000,1000)",
                (
                    id,
                    json!({"id": "u1", "type": "userMessage", "content": [{"type": "text", "text": "Before compaction"}]}).to_string(),
                ),
            )
            .unwrap();
        drop(projection);

        let inv = inventory(root.path()).unwrap();
        let entry = &inv.files[id];
        assert_eq!(entry.paths, vec![file1.clone(), file2.clone()]);
        assert!(entry
            .mark
            .contains(&crate::files::normalize(&file2).display().to_string()));
        assert!(entry.mark.contains(":split"));

        let transcript = fallback(root.path(), id).unwrap().unwrap();
        let ids: Vec<_> = transcript
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(ids, ["u1", "a1", "cc1", "u2", "a2"]);
    }

    #[test]
    fn bypasses_lagging_single_file_projection_and_uses_caught_up_projection() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let id = "01a26c00-1111-7000-8000-000000000003";
        let path = sessions.join(format!("rollout-2026-12-12T10-00-00-{id}.jsonl"));
        let line1 = "{\"timestamp\":\"2026-12-12T10:00:01Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"turn_id\":\"t1\",\"item\":{\"type\":\"UserMessage\",\"id\":\"u1\",\"content\":[{\"type\":\"text\",\"text\":\"Turn 1\"}]}}}\n";
        let line2 = "{\"timestamp\":\"2026-12-12T10:00:02Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"turn_id\":\"t2\",\"item\":{\"type\":\"UserMessage\",\"id\":\"u2\",\"content\":[{\"type\":\"text\",\"text\":\"Turn 2\"}]}}}\n";
        fs::write(&path, format!("{line1}{line2}")).unwrap();

        let projection = Connection::open(root.path().join("thread_history_1.sqlite")).unwrap();
        projection
            .execute_batch(
                "CREATE TABLE thread_history_projection_state(thread_id TEXT PRIMARY KEY, next_rollout_byte_offset INTEGER, next_rollout_ordinal INTEGER);
                 CREATE TABLE thread_items(thread_id, rollout_ordinal, item_json, turn_id, started_at_ms, created_at_ms, completed_at_ms);",
            )
            .unwrap();
        // Behind by line2 bytes: must read rollout directly.
        projection
            .execute(
                "INSERT INTO thread_history_projection_state VALUES (?1,?2,1)",
                (id, line1.len() as i64),
            )
            .unwrap();
        projection
            .execute(
                "INSERT INTO thread_items VALUES (?1,1,?2,'t1',1000,1000,1000)",
                (
                    id,
                    json!({"id": "proj-only", "type": "agentMessage", "text": "stale"}).to_string(),
                ),
            )
            .unwrap();
        let lagging = fallback(root.path(), id).unwrap().unwrap();
        assert_eq!(
            lagging
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["u1", "u2"]
        );

        // Once projection catches up to the exact file size, projection is used and maps rich items.
        let total_len = (line1.len() + line2.len()) as i64;
        projection
            .execute(
                "UPDATE thread_history_projection_state SET next_rollout_byte_offset=?2 WHERE thread_id=?1",
                (id, total_len),
            )
            .unwrap();
        projection
            .execute(
                "INSERT INTO thread_items VALUES (?1,2,?2,'t1',1001,1001,1002)",
                (
                    id,
                    json!({
                        "id": "fc-proj",
                        "type": "fileChange",
                        "status": "completed",
                        "changes": [{"path": "/repo/a.rs", "kind": {"type": "add"}, "diff": "fn a() {}"}]
                    })
                    .to_string(),
                ),
            )
            .unwrap();
        let caught_up = fallback(root.path(), id).unwrap().unwrap();
        assert_eq!(
            caught_up
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["proj-only", "fc-proj"]
        );
    }

    fn paginated_rollout(path: &Path, id: &str, meta: Value, turns: &[&str]) -> Vec<u64> {
        let mut payload = json!({"id": id, "source": "cli", "history_mode": "paginated"});
        payload
            .as_object_mut()
            .unwrap()
            .extend(meta.as_object().unwrap().clone());
        let mut body = json!({"type": "session_meta", "payload": payload}).to_string() + "\n";
        let mut starts = Vec::new();
        for turn in turns {
            starts.push(body.len() as u64);
            for payload in [
                json!({"type": "task_started", "turn_id": turn}),
                json!({"type": "item_completed", "turn_id": turn, "item": {
                    "type": "UserMessage", "id": turn, "content": [{"type": "text", "text": turn}]
                }}),
            ] {
                body += &(json!({"type": "event_msg", "payload": payload}).to_string() + "\n");
            }
        }
        starts.push(body.len() as u64);
        if is_compressed_rollout(path) {
            fs::write(path, zstd::encode_all(body.as_bytes(), 0).unwrap()).unwrap();
        } else {
            fs::write(path, body).unwrap();
        }
        starts
    }

    fn read_ids(root: &Path, id: &str) -> Vec<String> {
        let transcript = fallback(root, id).unwrap().unwrap();
        transcript.items.into_iter().map(|item| item.id).collect()
    }

    #[test]
    fn reverted_threads_leave_out_the_turns_codex_dropped() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let id = "01a26c00-1111-7000-8000-000000000001";
        let second = "01a26c05-2222-7000-8000-000000000002";
        let third = "01a26c06-3333-7000-8000-000000000003";
        let base = |rollout: &str, end: u64| {
            json!({"history_base": {
                "thread_id": rollout, "end_ordinal_exclusive": 3, "end_byte_offset": end
            }})
        };
        let starts = paginated_rollout(
            &sessions.join(format!("rollout-2026-12-12T10-00-00-{id}.jsonl.zst")),
            id,
            json!({}),
            &["kept", "undone"],
        );
        let reverted = sessions.join(format!("rollout-2026-12-12T11-00-00-{id}_{second}.jsonl"));
        let next = paginated_rollout(&reverted, id, base(id, starts[1]), &["again", "undone too"]);
        assert_eq!(read_ids(root.path(), id), ["kept", "again", "undone too"]);

        let twice = sessions.join(format!("rollout-2026-12-12T12-00-00-{id}_{third}.jsonl"));
        paginated_rollout(&twice, id, base(second, next[1]), &["last"]);
        assert_eq!(read_ids(root.path(), id), ["kept", "again", "last"]);

        let state = Connection::open(root.path().join("state_5.sqlite")).unwrap();
        state
            .execute_batch("CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT);")
            .unwrap();
        state
            .execute(
                "INSERT INTO threads VALUES (?1,?2)",
                (id, reverted.to_string_lossy().as_ref()),
            )
            .unwrap();
        assert_eq!(read_ids(root.path(), id), ["kept", "again", "undone too"]);
    }

    #[test]
    fn threads_reverted_to_their_start_do_not_show_the_old_projection() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let id = "01a26c00-1111-7000-8000-000000000001";
        paginated_rollout(
            &sessions.join(format!("rollout-2026-12-12T10-00-00-{id}.jsonl")),
            id,
            json!({}),
            &["undone"],
        );
        let reverted = sessions.join(format!(
            "rollout-2026-12-12T11-00-00-{id}_01a26c05-2222-7000-8000-000000000002.jsonl"
        ));
        paginated_rollout(&reverted, id, json!({}), &[]);
        assert!(read_ids(root.path(), id).is_empty());
        paginated_rollout(&reverted, id, json!({}), &["fresh"]);
        assert_eq!(read_ids(root.path(), id), ["fresh"]);
    }

    #[test]
    fn forks_show_the_turns_they_inherit_and_attached_threads_do_not() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let parent = "01a26c00-1111-7000-8000-000000000001";
        let fork = "01a26c05-2222-7000-8000-000000000002";
        let source = sessions.join(format!("rollout-2026-12-12T10-00-00-{parent}.jsonl"));
        let starts = paginated_rollout(&source, parent, json!({}), &["shared", "later"]);
        let path = sessions.join(format!("rollout-2026-12-12T11-00-00-{fork}.jsonl"));
        let mut meta = json!({
            "forked_from_id": parent,
            "forked_from_ordinal_exclusive": 3,
            "history_base": {
                "thread_id": parent, "end_ordinal_exclusive": 3, "end_byte_offset": starts[1]
            },
        });
        paginated_rollout(&path, fork, meta.clone(), &["own"]);
        assert_eq!(read_ids(root.path(), fork), ["shared", "own"]);

        meta["attached_thread"] = json!(true);
        paginated_rollout(&path, fork, meta.clone(), &["own"]);
        assert_eq!(read_ids(root.path(), fork), ["own"]);

        meta["attached_thread"] = json!(false);
        paginated_rollout(&path, fork, meta, &["own"]);
        fs::remove_file(source).unwrap();
        let transcript = fallback(root.path(), fork).unwrap().unwrap();
        assert!(matches!(transcript.items[0].kind, ItemKind::Notice { .. }));
        assert_eq!(transcript.items[1].id, "own");
    }

    #[test]
    fn merges_rollout_segments_across_archived_sessions_and_state_path_chronologically() {
        let root = tempfile::tempdir().unwrap();
        let archived = root.path().join("archived_sessions");
        let active = root
            .path()
            .join("sessions")
            .join("2026")
            .join("12")
            .join("13");
        let external = root.path().join("custom");
        fs::create_dir_all(&archived).unwrap();
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&external).unwrap();
        let id = "01a26c00-1111-7000-8000-000000000004";
        let seg1 = archived.join(format!("rollout-2026-12-12T22-00-00-{id}.jsonl.zst"));
        let seg2 = active.join(format!(
            "rollout-2026-12-13T00-01-00-{id}_01a26c05-0000-7000-8000-000000000010.jsonl"
        ));
        let seg3 = external.join(format!(
            "rollout-2026-12-13T01-00-00-{id}_01a26c05-0000-7000-8000-000000000011.jsonl"
        ));
        let make_line = |item_id: &str, text: &str| {
            format!(
                "{}\n",
                json!({"type": "event_msg", "payload": {"type": "item_completed", "turn_id": item_id, "item": {
                    "type": "UserMessage", "id": item_id, "content": [{"type": "text", "text": text}]
                }}})
            )
        };
        fs::write(
            &seg1,
            zstd::encode_all(make_line("m1", "first").as_bytes(), 1).unwrap(),
        )
        .unwrap();
        fs::write(&seg2, make_line("m2", "second")).unwrap();
        fs::write(&seg3, make_line("m3", "third")).unwrap();

        let state = Connection::open(root.path().join("state_5.sqlite")).unwrap();
        state
            .execute_batch(
                "CREATE TABLE threads(id TEXT PRIMARY KEY, rollout_path TEXT, source TEXT, archived INTEGER);",
            )
            .unwrap();
        state
            .execute(
                "INSERT INTO threads VALUES (?1,?2,'cli',0)",
                (id, seg3.to_string_lossy().as_ref()),
            )
            .unwrap();
        drop(state);

        let inv = inventory(root.path()).unwrap();
        assert_eq!(inv.files[id].paths, vec![seg1, seg2, seg3]);
        assert!(!inv.files[id].archived);

        let transcript = fallback(root.path(), id).unwrap().unwrap();
        assert_eq!(
            transcript
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            ["m1", "m2", "m3"]
        );
    }

    #[test]
    fn maps_modern_rollout_items_without_native_format_drift() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let id = "01a26c00-1111-7000-8000-000000000005";
        let child_a = "01a26c00-1111-7000-8000-0000000000aa";
        let child_b = "01a26c00-1111-7000-8000-0000000000bb";
        let lines = [
            json!({"type": "response_item", "payload": {"type": "reasoning", "encrypted": "ignored"}}),
            json!({"timestamp": "2026-12-12T10:00:01Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1", "started_at_ms": 1000, "completed_at_ms": 1010,
                "item": {"type": "Reasoning", "id": "r1", "summary_text": ["Plan step"], "raw_content": ["Details"]}
            }}),
            json!({"timestamp": "2026-12-12T10:00:02Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1", "started_at_ms": 1020, "completed_at_ms": 1050,
                "item": {"type": "CommandExecution", "id": "c1", "command": ["C:\\Program Files\\PowerShell\\7\\pwsh.exe", "-Command", "echo ok"], "cwd": "file:///D:/repo", "status": "completed", "aggregated_output": "ok\n", "exit_code": 0}
            }}),
            json!({"timestamp": "2026-12-12T10:00:03Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1",
                "item": {"type": "FileChange", "id": "f1", "status": "completed", "changes": {
                    "a.rs": {"type": "add", "content": "fn a() {}\n"},
                    "b.rs": {"type": "update", "unified_diff": "@@ -1 +1 @@\n-old\n+new\n", "move_path": null},
                    "c.rs": {"type": "delete", "content": "gone\n"}
                }}
            }}),
            json!({"timestamp": "2026-12-12T10:00:04Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1",
                "item": {"type": "McpToolCall", "id": "m1", "server": "docs", "tool": "search", "arguments": {"q": "verre"}, "status": "completed", "result": {"content": [{"type": "text", "text": "found"}]}}
            }}),
            json!({"timestamp": "2026-12-12T10:00:05Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1",
                "item": {"type": "ImageView", "id": "iv1", "path": "file:///D:/repo/shot.png"}
            }}),
            json!({"timestamp": "2026-12-12T10:00:06Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1",
                "item": {"type": "WebSearch", "id": "ws1", "query": "verre", "action": {"type": "search"}}
            }}),
            json!({"timestamp": "2026-12-12T10:00:07Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1",
                "item": {"type": "ContextCompaction", "id": "cc1"}
            }}),
            json!({"timestamp": "2026-12-12T10:00:08Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1",
                "item": {"type": "SubAgentActivity", "id": "sa1", "kind": "started", "agent_thread_id": child_a, "agent_path": "/root/worker"}
            }}),
            json!({"timestamp": "2026-12-12T10:00:09Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1", "completed_at_ms": 1090,
                "item": {"type": "CollabAgentToolCall", "id": "ca1", "tool": "spawn_agent", "status": "completed", "receiver_thread_ids": [child_b], "prompt": "Check tests"}
            }}),
            json!({"timestamp": "2026-12-12T10:00:10Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1",
                "item": {"type": "Extension", "kind": "web.search", "id": "ex1", "query": "", "action": {"type": "open_page", "url": "https://example.test"}}
            }}),
            json!({"timestamp": "2026-12-12T10:00:11Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1",
                "item": {"type": "Extension", "kind": "clock.sleep", "id": "ex2", "durationMs": 59000}
            }}),
            json!({"timestamp": "2026-12-12T10:00:12Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1",
                "item": {"type": "Extension", "kind": "image_gen.generation", "id": "ex3", "status": "completed", "revisedPrompt": "Icon", "result": "BASE64", "savedPath": "file:///D:/repo/icon.png"}
            }}),
            json!({"timestamp": "2026-12-12T10:00:13Z", "type": "event_msg", "payload": {
                "type": "item_completed", "turn_id": "t1",
                "item": {"type": "Plan", "id": "p1", "text": "Step 1"}
            }}),
        ];
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(
            sessions.join(format!("rollout-2026-12-12T10-00-00-{id}.jsonl")),
            body,
        )
        .unwrap();

        let _ = verre_agent_api::drift::drain();
        let transcript = fallback(root.path(), id).unwrap().unwrap();
        let drift: Vec<_> = verre_agent_api::drift::drain()
            .into_iter()
            .filter(|line| line.contains("codex rollout"))
            .collect();
        assert!(drift.is_empty(), "unexpected rollout drift: {drift:?}");

        let ids: Vec<_> = transcript
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                "r1", "c1", "f1", "m1", "iv1", "ws1", "cc1", "sa1", "ca1", "ex1", "ex2", "ex3",
                "p1"
            ]
        );
        assert!(matches!(
            &transcript.items[0].kind,
            ItemKind::Reasoning { text, .. } if text == "Plan step\n\nDetails"
        ));
        assert!(matches!(
            &transcript.items[2].kind,
            ItemKind::ToolCall(tool) if tool.kind == verre_proto::ToolKind::Edit && tool.content.len() == 3 && tool.locations.len() == 3
        ));
        assert!(matches!(
            &transcript.items[6].kind,
            ItemKind::Notice { text, .. } if text == "Codex compacted the context"
        ));
        assert!(matches!(
            &transcript.items[7].kind,
            ItemKind::ToolCall(tool) if tool.title == "started" && tool.child_thread_ids == [format!("codex:{child_a}")]
        ));
        assert!(matches!(
            &transcript.items[8].kind,
            ItemKind::ToolCall(tool) if tool.name.as_deref() == Some("spawnAgent") && tool.child_thread_ids == [format!("codex:{child_b}")]
        ));
        assert!(matches!(
            &transcript.items[10].kind,
            ItemKind::ToolCall(tool) if tool.title == "Wait 59s"
        ));
        assert!(matches!(
            &transcript.items[11].kind,
            ItemKind::ToolCall(tool) if tool.title == "Generate image" && tool.output.is_none()
        ));

        // Verify subagent calls from rollouts feed directly into link projection.
        let summary = crate::service::summary(
            "codex",
            SessionRecord {
                native_id: id.into(),
                title: "Parent".into(),
                preview: None,
                cwd: Some(PathBuf::from("/repo")),
                created_at: Some(1000),
                updated_at: 2000,
                source: ThreadSource::Desktop,
                origin: None,
                model: None,
                resumable: true,
                parent_native_id: None,
                internal: false,
            },
        );
        let projection = crate::links::Projection::from_history(&summary, &transcript.items);
        let call_ids: HashSet<_> = projection
            .calls
            .iter()
            .map(|call| call.id.as_str())
            .collect();
        assert!(call_ids.contains("sa1"));
        assert!(call_ids.contains("ca1"));
        let linked: HashSet<_> = projection
            .calls
            .iter()
            .flat_map(|call| call.ids.iter().map(String::as_str))
            .collect();
        assert!(linked.contains(child_a));
        assert!(linked.contains(child_b));
    }
}
