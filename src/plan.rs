//! Turns a selection of files and folders into the list of single-file
//! transfers to queue, walking folders on both sides and noting which
//! destinations already exist.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use aws_sdk_s3::Client;

use crate::pane::{Entry, EntryKind};
use crate::s3;

/// One file to transfer.
pub struct Item {
    /// Path relative to the folder the selection is in ("photos/a.jpg").
    pub name: String,
    pub local: PathBuf,
    pub key: String,
    /// Size of the file being copied.
    pub size: u64,
    /// Size of what is already at the destination, if anything.
    pub existing: Option<u64>,
}

/// Every file under `root`, with its path relative to it ("a/b.txt") and
/// size. Symbolic links to folders are not followed, to avoid loops.
fn walk(root: &Path) -> std::io::Result<Vec<(PathBuf, String, u64)>> {
    let mut files = Vec::new();
    let mut pending = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, relative)) = pending.pop() {
        for item in std::fs::read_dir(&dir)? {
            let item = item?;
            let name = item.file_name().to_string_lossy().to_string();
            let path = item.path();
            let child = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            let link = item.file_type()?.is_symlink();
            let Ok(metadata) = std::fs::metadata(&path) else {
                continue; // A broken link.
            };
            if metadata.is_dir() {
                if !link {
                    pending.push((path, child));
                }
            } else if metadata.is_file() {
                files.push((path, child, metadata.len()));
            }
        }
    }
    Ok(files)
}

pub async fn upload(
    client: Client,
    bucket: String,
    prefix: String,
    dir: PathBuf,
    entries: Vec<Entry>,
) -> Result<Vec<Item>, String> {
    // What is already in the destination folder, for single files.
    let existing: HashMap<String, u64> = s3::list(&client, &bucket, &prefix)
        .await?
        .into_iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| (e.name, e.size.unwrap_or(0)))
        .collect();

    let mut items = Vec::new();
    for entry in entries {
        let local = dir.join(&entry.name);
        match entry.kind {
            EntryKind::File => {
                let size = tokio::fs::metadata(&local)
                    .await
                    .map_err(|e| format!("{}: {e}", entry.name))?
                    .len();
                items.push(Item {
                    key: format!("{prefix}{}", entry.name),
                    existing: existing.get(&entry.name).copied(),
                    name: entry.name,
                    local,
                    size,
                });
            }
            EntryKind::Dir => {
                let root = local.clone();
                let files = tokio::task::spawn_blocking(move || walk(&root))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| format!("{}: {e}", entry.name))?;
                let folder = format!("{prefix}{}/", entry.name);
                let remote: HashMap<String, u64> = s3::list_objects(&client, &bucket, &folder)
                    .await?
                    .into_iter()
                    .map(|o| (o.key, o.size))
                    .collect();
                for (path, relative, size) in files {
                    let key = format!("{folder}{relative}");
                    items.push(Item {
                        name: format!("{}/{relative}", entry.name),
                        existing: remote.get(&key).copied(),
                        local: path,
                        key,
                        size,
                    });
                }
            }
            EntryKind::Bucket | EntryKind::Parent => {}
        }
    }
    Ok(items)
}

/// Whether a relative path from a key is safe to create under the local
/// folder: no "..", no absolute paths, no empty segments.
fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

async fn local_size(path: &Path) -> Option<u64> {
    tokio::fs::metadata(path)
        .await
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

pub async fn download(
    client: Client,
    bucket: String,
    prefix: String,
    dir: PathBuf,
    entries: Vec<Entry>,
) -> Result<(Vec<Item>, usize), String> {
    let mut items = Vec::new();
    // Keys that cannot become local paths, such as "a/../../b".
    let mut unsafe_keys = 0;
    for entry in entries {
        match entry.kind {
            EntryKind::File => {
                if !safe_relative(&entry.name) {
                    unsafe_keys += 1;
                    continue;
                }
                let local = dir.join(&entry.name);
                items.push(Item {
                    key: format!("{prefix}{}", entry.name),
                    existing: local_size(&local).await,
                    size: entry.size.unwrap_or(0),
                    name: entry.name,
                    local,
                });
            }
            EntryKind::Dir => {
                let folder = format!("{prefix}{}/", entry.name);
                for object in s3::list_objects(&client, &bucket, &folder).await? {
                    // Folder placeholders ("a/") have no content to save.
                    if object.key.ends_with('/') {
                        continue;
                    }
                    let Some(relative) = object.key.strip_prefix(&prefix) else {
                        continue;
                    };
                    if !safe_relative(relative) {
                        unsafe_keys += 1;
                        continue;
                    }
                    let local = dir.join(relative);
                    items.push(Item {
                        name: relative.to_string(),
                        existing: local_size(&local).await,
                        size: object.size,
                        local,
                        key: object.key,
                    });
                }
            }
            EntryKind::Bucket | EntryKind::Parent => {}
        }
    }
    Ok((items, unsafe_keys))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths() {
        assert!(safe_relative("a.txt"));
        assert!(safe_relative("photos/2024/a.jpg"));
        assert!(!safe_relative("../a"));
        assert!(!safe_relative("a/../../b"));
        assert!(!safe_relative("/etc/passwd"));
        assert!(!safe_relative("a//b"));
        assert!(!safe_relative("./a"));
    }

    #[test]
    fn walks_nested_folders() {
        let root = std::env::temp_dir().join(format!("cubeta-walk-{}", std::process::id()));
        std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
        std::fs::write(root.join("a.txt"), b"a").unwrap();
        std::fs::write(root.join("sub/deeper/b.txt"), b"bb").unwrap();
        let mut files: Vec<(String, u64)> = walk(&root)
            .unwrap()
            .into_iter()
            .map(|(_, relative, size)| (relative, size))
            .collect();
        files.sort();
        assert_eq!(files, [("a.txt".into(), 1), ("sub/deeper/b.txt".into(), 2)]);
        std::fs::remove_dir_all(root).unwrap();
    }
}
