//! Workspace file snapshots. Files are not held in a draft (the agent needs to see its own edits),
//! so SidGuard keeps a copy of every watched file and can put them back if you discard.

use crate::config::Files as FilesCfg;
use crate::session::{write_atomic, DIR};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub hash: String,
    pub size: u64,
    pub mtime: i64,
    #[serde(default)]
    pub mode: u32,
}

/// Relative path (always with `/`) to entry.
pub type Manifest = BTreeMap<String, Entry>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    /// "added", "modified" or "deleted"
    pub kind: String,
    pub before: Option<String>,
    pub after: Option<String>,
    /// Nanoseconds since the epoch the file was last written, for the timeline.
    pub mtime: Option<i64>,
}

fn blobs(root: &Path) -> PathBuf {
    root.join(DIR).join("blobs")
}

fn blob_path(root: &Path, hash: &str) -> PathBuf {
    blobs(root).join(&hash[..2]).join(&hash[2..])
}

pub fn read_blob(root: &Path, hash: &str) -> Option<Vec<u8>> {
    fs::read(blob_path(root, hash)).ok()
}

fn mtime_of(md: &fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn mode_of(md: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode()
}
#[cfg(not(unix))]
fn mode_of(_: &fs::Metadata) -> u32 {
    0
}

/// Every watched file under `root`: tracked by .gitignore rules, plus `cfg.always` at the root.
fn walk(
    root: &Path,
    cfg: &FilesCfg,
    extra_skip: &[PathBuf],
) -> Vec<(String, PathBuf, fs::Metadata)> {
    let max = cfg.max_file_mb * 1024 * 1024;
    let mut out = vec![];
    let skip: Vec<PathBuf> = extra_skip
        .iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .require_git(false)
        .filter_entry(|e| {
            let n = e.file_name();
            n != ".git" && n != DIR
        })
        .build();
    for e in walker.flatten() {
        let p = e.path();
        if !e.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        if !skip.is_empty() {
            if let Ok(c) = p.canonicalize() {
                if skip.iter().any(|s| c.starts_with(s)) {
                    continue;
                }
            }
        }
        let Ok(md) = e.metadata() else { continue };
        if md.len() > max {
            continue;
        }
        if let Some(rel) = rel(root, p) {
            out.push((rel, p.to_path_buf(), md));
        }
    }
    for name in &cfg.always {
        let p = root.join(name);
        if let Ok(md) = fs::metadata(&p) {
            if md.is_file() && md.len() <= max && !out.iter().any(|(r, _, _)| r == name) {
                out.push((name.clone(), p, md));
            }
        }
    }
    out
}

fn rel(root: &Path, p: &Path) -> Option<String> {
    let r = p.strip_prefix(root).ok()?;
    Some(
        r.components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

fn hash_file(p: &Path) -> Result<(String, Vec<u8>)> {
    let bytes = fs::read(p)?;
    let h = hex::encode(Sha256::digest(&bytes));
    Ok((h, bytes))
}

/// Cache of the last known hashes, so unchanged files are not re-read every session.
fn load_cache(root: &Path) -> Manifest {
    fs::read_to_string(root.join(DIR).join("index.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// Snapshot the workspace, storing a copy of each file's content.
pub fn snapshot(root: &Path, cfg: &FilesCfg, skip: &[PathBuf]) -> Result<Manifest> {
    let cache = load_cache(root);
    let mut m = Manifest::new();
    for (rel, path, md) in walk(root, cfg, skip) {
        let (size, mtime) = (md.len(), mtime_of(&md));
        if let Some(c) = cache.get(&rel) {
            if c.size == size && c.mtime == mtime && blob_path(root, &c.hash).exists() {
                m.insert(
                    rel,
                    Entry {
                        mode: mode_of(&md),
                        ..c.clone()
                    },
                );
                continue;
            }
        }
        let Ok((hash, bytes)) = hash_file(&path) else {
            continue;
        };
        let bp = blob_path(root, &hash);
        if !bp.exists() {
            fs::create_dir_all(bp.parent().unwrap())?;
            write_atomic(&bp, &bytes)?;
        }
        m.insert(
            rel,
            Entry {
                hash,
                size,
                mtime,
                mode: mode_of(&md),
            },
        );
    }
    write_atomic(
        &root.join(DIR).join("index.json"),
        serde_json::to_string(&m)?.as_bytes(),
    )?;
    Ok(m)
}

/// What changed between the snapshot and now. Changed files are stored too, so the review can show diffs later.
pub fn diff(
    root: &Path,
    cfg: &FilesCfg,
    before: &Manifest,
    skip: &[PathBuf],
) -> Result<Vec<Change>> {
    let after = snapshot(root, cfg, skip)?;
    let mut out = vec![];
    for (p, b) in before {
        match after.get(p) {
            None => out.push(Change {
                path: p.clone(),
                kind: "deleted".into(),
                before: Some(b.hash.clone()),
                after: None,
                mtime: None,
            }),
            Some(a) if a.hash != b.hash => out.push(Change {
                path: p.clone(),
                kind: "modified".into(),
                before: Some(b.hash.clone()),
                after: Some(a.hash.clone()),
                mtime: Some(a.mtime),
            }),
            _ => {}
        }
    }
    for (p, a) in &after {
        if !before.contains_key(p) {
            out.push(Change {
                path: p.clone(),
                kind: "added".into(),
                before: None,
                after: Some(a.hash.clone()),
                mtime: Some(a.mtime),
            });
        }
    }
    out.sort_by(|x, y| x.path.cmp(&y.path));
    Ok(out)
}

/// Put files back the way they were when the session started. Returns problems, if any.
pub fn restore(root: &Path, changes: &[Change]) -> Vec<String> {
    let mut problems = vec![];
    for c in changes {
        let path = root.join(&c.path);
        let res: Result<()> = (|| {
            match &c.before {
                Some(h) => {
                    let bytes = read_blob(root, h)
                        .with_context(|| format!("the saved copy of {} is missing", c.path))?;
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(&path, bytes)?;
                }
                None => {
                    if path.exists() {
                        fs::remove_file(&path)?;
                        remove_empty_parents(root, &path);
                    }
                }
            }
            Ok(())
        })();
        if let Err(e) = res {
            problems.push(format!("{}: {e:#}", c.path));
        }
    }
    problems
}

fn remove_empty_parents(root: &Path, file: &Path) {
    let mut d = file.parent();
    while let Some(dir) = d {
        if dir == root || fs::remove_dir(dir).is_err() {
            break;
        }
        d = dir.parent();
    }
}

/// A unified diff for a changed file, or a short note for binary files.
pub fn text_diff(root: &Path, c: &Change) -> String {
    let get = |h: &Option<String>| {
        h.as_ref()
            .and_then(|h| read_blob(root, h))
            .unwrap_or_default()
    };
    let (a, b) = (get(&c.before), get(&c.after));
    if a.contains(&0) || b.contains(&0) {
        return format!("binary file {} ({} → {} bytes)\n", c.kind, a.len(), b.len());
    }
    let (a, b) = (String::from_utf8_lossy(&a), String::from_utf8_lossy(&b));
    similar::TextDiff::from_lines(a.as_ref(), b.as_ref())
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{}", c.path), &format!("b/{}", c.path))
        .to_string()
}

pub fn load_manifest(p: &Path) -> Result<Manifest> {
    Ok(serde_json::from_str(&fs::read_to_string(p)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_diff_restore_roundtrip() {
        let root = std::env::temp_dir().join(format!("sg-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.txt"), "one\n").unwrap();
        fs::write(root.join("keep.txt"), "same\n").unwrap();
        fs::write(root.join(".gitignore"), ".env\nbuild/\n").unwrap();
        fs::write(root.join(".env"), "KEY=1\n").unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("build/out.bin"), "x").unwrap();
        fs::create_dir_all(root.join(DIR)).unwrap();
        let cfg = FilesCfg::default();

        let before = snapshot(&root, &cfg, &[]).unwrap();
        assert!(before.contains_key(".env"), "root .env is always watched");
        assert!(
            !before.contains_key("build/out.bin"),
            "gitignored files are skipped"
        );

        fs::write(root.join("src/a.txt"), "two\n").unwrap();
        fs::remove_file(root.join(".env")).unwrap();
        fs::create_dir_all(root.join("new/dir")).unwrap();
        fs::write(root.join("new/dir/b.txt"), "b").unwrap();

        let changes = diff(&root, &cfg, &before, &[]).unwrap();
        let kinds: Vec<_> = changes
            .iter()
            .map(|c| (c.path.as_str(), c.kind.as_str()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (".env", "deleted"),
                ("new/dir/b.txt", "added"),
                ("src/a.txt", "modified")
            ]
        );
        assert!(text_diff(&root, &changes[2]).contains("+two"));

        assert!(restore(&root, &changes).is_empty());
        assert_eq!(fs::read_to_string(root.join("src/a.txt")).unwrap(), "one\n");
        assert_eq!(fs::read_to_string(root.join(".env")).unwrap(), "KEY=1\n");
        assert!(
            !root.join("new").exists(),
            "empty folders the agent made are removed"
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
