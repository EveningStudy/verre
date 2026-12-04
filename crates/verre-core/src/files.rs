use std::{
    fs,
    path::{Path, PathBuf},
};

use ignore::WalkBuilder;
use verre_agent_api::Result;
use verre_proto::rpc::{FsEntry, FsFindParams, FsFindResult, FsListResult};

use crate::{bad_request, internal, page_limit};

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
        entries.push(FsEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry.path().to_string_lossy().into_owned(),
            is_dir: entry.path().is_dir(),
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
