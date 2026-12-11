use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

use ignore::WalkBuilder;
use verre_agent_api::Result;
use verre_proto::rpc::{FsEntry, FsFindParams, FsFindResult, FsListResult};

use crate::{bad_request, internal, page_limit};

/// Whether `path` itself is a symlink or (on Windows) a reparse point such as a directory junction.
/// Checks the entry without following it, so a link to a network share never triggers network I/O.
pub(crate) fn is_link_or_reparse(path: &Path) -> io::Result<bool> {
    let meta = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        Ok(meta.file_type().is_symlink()
            || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }
    #[cfg(not(windows))]
    {
        Ok(meta.file_type().is_symlink())
    }
}

/// Walks every path segment beneath `root` leading to `target` without following symlinks or
/// Windows directory junctions, rejecting the request before any operation can follow a link to a
/// network share or outside the workspace. Returns the lexically flattened path so later calls
/// never traverse a skipped `link/..` segment either.
pub(crate) fn reject_links_under(root: &Path, target: &Path) -> Result<PathBuf> {
    let root_parts = lexical(root).ok_or_else(|| bad_request("Invalid root path"))?;
    let target_parts = lexical(target).ok_or_else(|| bad_request("Invalid target path"))?;
    if !target_parts.starts_with(&root_parts) {
        return Err(bad_request("Path is outside the workspace"));
    }
    let mut cur = flatten_lexical(root);
    if is_link_or_reparse(&cur).unwrap_or(true) {
        return Err(bad_request(
            "Symbolic links and directory junctions cannot be accessed remotely",
        ));
    }
    let prefix_len = root_parts.len();
    let mut depth = 0usize;
    let mut root_depth = 0usize;
    let mut normalized_rel: Vec<std::ffi::OsString> = Vec::new();
    for component in target.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                depth += 1;
                root_depth = depth;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if depth > root_depth {
                    depth -= 1;
                    if depth >= prefix_len {
                        normalized_rel.pop();
                    }
                }
            }
            Component::Normal(name) => {
                if depth >= prefix_len {
                    normalized_rel.push(name.to_os_string());
                }
                depth += 1;
            }
        }
    }
    for segment in normalized_rel {
        cur.push(segment);
        match is_link_or_reparse(&cur) {
            Ok(true) => {
                // Read the link target without traversing it (no network I/O) and allow only
                // links whose lexical target stays inside `root`.
                let Ok(link_target) = fs::read_link(&cur) else {
                    return Err(bad_request(
                        "Symbolic links and directory junctions cannot be accessed remotely",
                    ));
                };
                let resolved_target = if link_target.is_absolute() {
                    link_target
                } else {
                    cur.parent()
                        .map_or(link_target.clone(), |p| p.join(&link_target))
                };
                let stays_inside =
                    lexical(&resolved_target).is_some_and(|parts| parts.starts_with(&root_parts));
                if !stays_inside {
                    return Err(bad_request(
                        "Symbolic links and directory junctions cannot be accessed remotely",
                    ));
                }
            }
            Ok(false) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(_) => {
                return Err(bad_request("Path cannot be inspected"));
            }
        }
    }
    Ok(cur)
}

fn flatten_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut normal_depth = 0usize;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                out.push(prefix.as_os_str());
                normal_depth = 0;
            }
            Component::RootDir => {
                out.push(component.as_os_str());
                normal_depth = 0;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if normal_depth > 0 {
                    out.pop();
                    normal_depth -= 1;
                }
            }
            Component::Normal(name) => {
                out.push(name);
                normal_depth += 1;
            }
        }
    }
    out
}

pub(crate) fn normalize(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let resolved = fs::canonicalize(&absolute).unwrap_or(absolute);
    display_path(resolved)
}

pub(crate) fn display_path(resolved: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = resolved.to_string_lossy();
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(local) = text.strip_prefix(r"\\?\") {
            if local.as_bytes().get(1) == Some(&b':') {
                return PathBuf::from(local);
            }
        }
    }
    resolved
}

/// The components of an absolute path as written, with `.` and `..` applied and, on Windows,
/// letter case and the `\\?\` form ignored. Reads nothing from the file system. `None` for a
/// relative path.
pub(crate) fn lexical(path: &Path) -> Option<Vec<String>> {
    use std::path::{Component, Prefix};

    if !path.is_absolute() {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    let mut root = 0;
    for component in path.components() {
        let part = match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                    format!("{}:", char::from(letter))
                }
                Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => format!(
                    r"\\{}\{}",
                    server.to_string_lossy(),
                    share.to_string_lossy()
                ),
                _ => prefix.as_os_str().to_string_lossy().into_owned(),
            },
            Component::RootDir => String::from("/"),
            Component::CurDir => continue,
            Component::ParentDir => {
                if parts.len() > root {
                    parts.pop();
                }
                continue;
            }
            Component::Normal(name) => {
                parts.push(name.to_string_lossy().into_owned());
                continue;
            }
        };
        parts.push(part);
        root = parts.len();
    }
    if cfg!(windows) {
        for part in &mut parts {
            *part = part.to_lowercase();
        }
    }
    Some(parts)
}

pub(crate) fn directory(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() || !path.is_dir() {
        return Err(bad_request(format!(
            "Expected an existing absolute directory: {}",
            path.display()
        )));
    }
    Ok(normalize(path))
}

pub fn list(path: &Path) -> Result<FsListResult> {
    list_with_options(path, true)
}

pub fn list_with_options(path: &Path, follow_links: bool) -> Result<FsListResult> {
    #[cfg(windows)]
    if path.as_os_str().is_empty() {
        return Ok(FsListResult {
            path: String::new(),
            parent: None,
            entries: (b'A'..=b'Z')
                .map(|letter| format!("{}:\\", char::from(letter)))
                .filter(|path| Path::new(path).is_dir())
                .map(|path| FsEntry {
                    name: path.clone(),
                    path,
                    is_dir: true,
                })
                .collect(),
        });
    }
    let path = directory(path)?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(&path).map_err(internal)? {
        let entry = entry.map_err(internal)?;
        let entry_path = entry.path();
        let is_dir = if follow_links {
            entry_path.is_dir()
        } else {
            let link = is_link_or_reparse(&entry_path).unwrap_or(true);
            !link && entry.file_type().is_ok_and(|kind| kind.is_dir())
        };
        entries.push(FsEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry_path.to_string_lossy().into_owned(),
            is_dir,
        });
    }
    entries
        .sort_by_cached_key(|entry| (!entry.is_dir, entry.name.to_lowercase(), entry.name.clone()));
    let parent = path
        .parent()
        .map(|path| path.to_string_lossy().into_owned())
        .or_else(|| cfg!(windows).then(String::new));
    Ok(FsListResult {
        path: path.to_string_lossy().into_owned(),
        parent,
        entries,
    })
}

/// Entries a search takes (unreadable ones included) before it answers with what it found, so a
/// huge folder such as a home directory still answers quickly. Ignored and hidden folders are pruned
/// without being walked; ignored files inside walked folders are not counted.
const FIND_VISIT_LIMIT: usize = 100_000;

/// Matches in the file name rank above matches elsewhere in the path, which rank above scattered
/// letters. Inside a Git repository hidden entries are listed and `.gitignore` decides what is
/// noise; elsewhere hidden entries are skipped. `.git` itself is never listed.
pub fn find(params: FsFindParams) -> Result<FsFindResult> {
    let root = directory(Path::new(&params.cwd))?;
    let query = display_separators(params.query.to_lowercase());
    let in_repository = root.ancestors().any(|dir| dir.join(".git").exists());
    let mut matches = Vec::new();
    for entry in WalkBuilder::new(&root)
        .hidden(!in_repository)
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build()
        .take(FIND_VISIT_LIMIT)
        .filter_map(std::result::Result::ok)
    {
        let Ok(path) = entry.path().strip_prefix(&root) else {
            continue;
        };
        if path.as_os_str().is_empty() {
            continue;
        }
        let path = display_separators(path.to_string_lossy().into_owned());
        let lower = path.to_lowercase();
        let name = lower.rfind('/').map_or(0, |index| index + 1);
        let (tier, offset) = if let Some(offset) = lower[name..].find(&query) {
            (0, offset)
        } else if let Some(offset) = lower.find(&query) {
            (1, offset)
        } else if let Some(span) = subsequence(&lower, &query) {
            (2, span)
        } else {
            continue;
        };
        matches.push(((tier, offset, path.len()), path));
    }
    matches.sort_unstable();
    Ok(FsFindResult {
        paths: matches
            .into_iter()
            .take(page_limit(params.limit, 50, 500))
            .map(|(_, path)| path)
            .collect(),
    })
}

fn display_separators(path: String) -> String {
    #[cfg(windows)]
    return path.replace('\\', "/");
    #[cfg(not(windows))]
    path
}

#[cfg(all(test, unix))]
#[test]
fn file_search_keeps_backslashes_inside_posix_file_names() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join(r"a\b.txt"), "").unwrap();
    let result = find(FsFindParams {
        cwd: root.path().to_string_lossy().into_owned(),
        query: r"a\b".into(),
        limit: None,
    })
    .unwrap();
    assert_eq!(result.paths, [r"a\b.txt"]);
}

#[cfg(test)]
#[test]
fn file_search_ranks_names_first_and_lists_hidden_entries_in_repositories() {
    let repo = tempfile::tempdir().unwrap();
    for dir in [".git", ".github", "src", "a/b/c", "composer"] {
        fs::create_dir_all(repo.path().join(dir)).unwrap();
    }
    for file in [
        ".git/config",
        ".github/ci.yml",
        "src/Composer.tsx",
        "a/b/c/composer.rs",
        "composer/index.ts",
    ] {
        fs::write(repo.path().join(file), "").unwrap();
    }
    let search = |root: &Path, query: &str| {
        find(FsFindParams {
            cwd: root.to_string_lossy().into_owned(),
            query: query.into(),
            limit: None,
        })
        .unwrap()
        .paths
    };
    assert_eq!(
        search(repo.path(), "composer"),
        [
            "composer",
            "src/Composer.tsx",
            "a/b/c/composer.rs",
            "composer/index.ts"
        ]
    );
    assert_eq!(search(repo.path(), "ci.yml"), [".github/ci.yml"]);
    assert!(search(repo.path(), "config").is_empty());

    let plain = tempfile::tempdir().unwrap();
    fs::create_dir_all(plain.path().join(".cache")).unwrap();
    fs::write(plain.path().join(".cache/ci.yml"), "").unwrap();
    assert!(search(plain.path(), "ci.yml").is_empty());
}
fn subsequence(candidate: &str, query: &str) -> Option<usize> {
    let mut chars = candidate.char_indices();
    let mut first = None;
    let mut last = 0;
    for target in query.chars() {
        let (index, _) = chars.find(|&(_, character)| character == target)?;
        first.get_or_insert(index);
        last = index;
    }
    Some(last - first.unwrap_or(last))
}

#[test]
fn lexical_paths_compare_as_written() {
    let inside = |path: &str, root: &str| {
        lexical(Path::new(path))
            .unwrap()
            .starts_with(&lexical(Path::new(root)).unwrap())
    };
    #[cfg(windows)]
    {
        assert!(inside(r"d:\work\proj\src\..\docs", r"D:\Work\Proj"));
        assert!(inside(r"\\?\D:\Work\Proj\x", r"D:\Work\Proj"));
        assert!(!inside(r"D:\Work\Proj\..\Other", r"D:\Work\Proj"));
        assert!(!inside(r"D:\Work\Projects", r"D:\Work\Proj"));
        assert!(!inside(r"\\server\share\Work\Proj", r"D:\Work\Proj"));
        assert!(inside(r"\\Server\Share\a", r"\\server\share"));
        assert_eq!(lexical(Path::new(r"D:\..\..")), lexical(Path::new(r"D:\")));
    }
    #[cfg(unix)]
    {
        assert!(inside("/home/u/proj/src/../docs", "/home/u/proj"));
        assert!(!inside("/home/u/proj/../other", "/home/u/proj"));
        assert!(!inside("/home/u/projects", "/home/u/proj"));
        assert!(!inside("/home/U/proj", "/home/u/proj"));
        assert_eq!(lexical(Path::new("/../..")), lexical(Path::new("/")));
    }
    assert!(lexical(Path::new("relative/path")).is_none());
}

#[test]
fn reject_links_under_blocks_directory_links_and_flattens_parent_segments() {
    let temp = tempfile::tempdir().unwrap();
    let root = normalize(temp.path()).join("proj");
    let sub = root.join("sub");
    let outside = normalize(temp.path()).join("outside");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&outside).unwrap();

    assert_eq!(
        reject_links_under(&root, &root.join("sub")).unwrap(),
        root.join("sub")
    );
    assert_eq!(
        reject_links_under(&root, &root.join("sub").join("..").join("sub")).unwrap(),
        root.join("sub")
    );
    assert!(reject_links_under(&root, &outside).is_err());

    let link = root.join("linked");
    #[cfg(windows)]
    let created = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&outside)
        .output()
        .is_ok_and(|out| out.status.success());
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&outside, &link).is_ok();
    if created {
        assert!(reject_links_under(&root, &link).is_err());
        assert!(reject_links_under(&root, &link.join("nested.txt")).is_err());
        let listed = list_with_options(&root, false).unwrap();
        let entry = listed
            .entries
            .iter()
            .find(|entry| entry.name == "linked")
            .unwrap();
        assert!(!entry.is_dir);
    }
}
