//! A per-workspace cache of the extracted facts: a restart does not parse
//! the project again, and the server answers from memory-mapped facts
//! instead of holding them on the heap.
//!
//! The cache is one database file (see [`Database::save`]) under
//! `$LOGLS_CACHE_DIR`, else `$XDG_CACHE_HOME/logls`, else `~/.cache/logls`,
//! named after the workspace root; `LOGLS_CACHE=off` turns it off. Its note
//! is a manifest: every source, dependency file (see the `deps` module) and
//! config file with its size, modification time and content hash (xxh3, 128
//! bits), and the extractor's state. Lockfiles count as configs: installing
//! or upgrading dependencies changes one.
//!
//! At startup every file is checked against the manifest the way git checks
//! its index: the same size and modification time means unchanged, and only
//! the other files are read and hashed, so one that `git checkout` rewrote
//! with the same contents still counts as unchanged. A file modified within
//! a second before the snapshot was taken is always hashed: a later write in
//! the same clock tick could keep its size and time. Then, if
//!
//! - nothing changed, the file is served as it is;
//! - a few sources or dependency files changed, appeared or disappeared (a
//!   `git pull`), those are extracted again on top of the file and their old
//!   facts are marked `stale`, as for an edited buffer, and the dependencies
//!   their imports reach now are added;
//! - a config changed (module resolution depends on all of them), or many
//!   sources did, or this is another build of the program, everything is
//!   extracted again and the file replaced.
//!
//! The file and its manifest are one file, replaced atomically, so they
//! cannot disagree.

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use tslog::Database;
use xxhash_rust::xxh3::{xxh3_64, xxh3_128};

use crate::{Extractor, absolute, find_configs, find_sources};

/// Bump when the facts extracted from the same source change.
const FORMAT: u64 = 3;

/// Changed sources served from a cache on top of it, at most; more and the
/// cache is rebuilt.
fn max_changes(files: usize) -> usize {
    (files / 10).max(200)
}

/// One file as extracted.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    path: String,
    size: u64,
    /// Modification time, nanoseconds since the epoch.
    mtime: u64,
    hash: u128,
}

/// The workspace's files, as they were when it was extracted.
pub struct Snapshot {
    file: PathBuf,
    /// When the files were looked at, nanoseconds since the epoch.
    taken: u64,
    sources: Vec<Entry>,
    configs: Vec<Entry>,
    deps: Vec<Entry>,
}

/// A workspace's facts, from the cache or extracted.
pub struct Opened {
    pub extractor: Extractor,
    pub db: Database,
    /// Extracted afresh: save it with [`Snapshot::save`] to cache it.
    pub fresh: Option<Snapshot>,
    /// Served from the cache: the sources extracted again on top of it
    /// (changed, added or removed since it was written).
    pub changed: Vec<String>,
    /// What happened, for the log.
    pub summary: String,
}

struct Manifest {
    stamp: u64,
    taken: u64,
    sources: Vec<Entry>,
    configs: Vec<Entry>,
    deps: Vec<Entry>,
    /// The extractor's file ids: the path of each.
    files: Vec<PathBuf>,
    next_node: i64,
}

/// The facts of every source and config under `root`: from the cache with
/// the files changed since on top, or extracted.
pub fn open(root: &Path) -> Result<Opened, Box<dyn Error>> {
    open_in(root, default_dir().as_deref())
}

/// Like [`open`], with the cache in `dir` (`None`: no cache).
pub fn open_in(root: &Path, dir: Option<&Path>) -> Result<Opened, Box<dyn Error>> {
    let root = absolute(root)?;
    let file = dir.map(|dir| cache_file(dir, &root));
    let cached = file
        .as_deref()
        .and_then(|f| Database::open(f).ok())
        .and_then(|(db, note)| Some((db, Manifest::decode(&note)?)))
        .filter(|(_, m)| m.stamp == stamp());
    let none = Vec::new();
    let (old_sources, old_configs, old_deps, old_taken) = match &cached {
        Some((_, m)) => (&m.sources, &m.configs, &m.deps, m.taken),
        None => (&none, &none, &none, 0),
    };
    let taken = now();
    let sources = scan(find_sources(&root)?, old_sources, old_taken)?;
    let configs = scan(find_configs(&root)?, old_configs, old_taken)?;
    let deps = scan(paths(old_deps), old_deps, old_taken)?;

    let reason = match cached {
        None if file.is_none() => "cache off".to_owned(),
        None => "no cache".to_owned(),
        Some((mut db, m)) => {
            let mut changes = diff(&m.sources, &sources);
            changes.extend(diff(&m.deps, &deps));
            if !same_files(&m.configs, &configs) {
                "a config changed".to_owned()
            } else if changes.len() > max_changes(sources.len()) {
                format!("{} files changed", changes.len())
            } else {
                let mut extractor = Extractor::restore(
                    &root,
                    m.files,
                    paths(&m.deps),
                    m.next_node,
                    paths(&m.configs),
                );
                for path in &changes {
                    match std::fs::read_to_string(path) {
                        Ok(text) => extractor.replace_source(path, &text, &mut db)?,
                        Err(_) => extractor.remove_source(path, &mut db)?,
                    }
                }
                extractor.add_dependencies(&mut db)?;
                let summary = format!(
                    "cache {} with {} changed files on top: {}",
                    file.unwrap_or_default().display(),
                    changes.len(),
                    changes
                        .iter()
                        .take(5)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", "),
                );
                return Ok(Opened {
                    extractor,
                    db,
                    fresh: None,
                    changed: changes,
                    summary,
                });
            }
        }
    };
    let (extractor, db) = crate::extract(&[&root])?;
    let fresh = match file {
        Some(file) => Some(Snapshot {
            file,
            taken,
            sources,
            configs,
            deps: scan(extractor.dependencies().to_vec(), &[], 0)?,
        }),
        None => None,
    };
    Ok(Opened {
        extractor,
        db,
        fresh,
        changed: Vec::new(),
        summary: format!("extracted ({reason})"),
    })
}

impl Snapshot {
    /// Write `db`, the facts `extractor` extracted from these files, as the
    /// cache, and open it again: the result serves from the file.
    pub fn save(&self, extractor: &Extractor, db: &Database) -> io::Result<Database> {
        let (files, next_node) = extractor.state();
        let manifest = Manifest {
            stamp: stamp(),
            taken: self.taken,
            sources: self.sources.clone(),
            configs: self.configs.clone(),
            deps: self.deps.clone(),
            files: files.to_vec(),
            next_node,
        };
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        db.save(&self.file, &manifest.encode())?;
        Ok(Database::open(&self.file)?.0)
    }

    pub fn file(&self) -> &Path {
        &self.file
    }
}

/// Sources that differ between two snapshots: changed, added or removed.
fn diff(old: &[Entry], new: &[Entry]) -> Vec<String> {
    let old_by_path: HashMap<&str, u128> = old.iter().map(|e| (e.path.as_str(), e.hash)).collect();
    let new_by_path: HashMap<&str, u128> = new.iter().map(|e| (e.path.as_str(), e.hash)).collect();
    let mut changed: Vec<String> = new
        .iter()
        .filter(|e| old_by_path.get(e.path.as_str()) != Some(&e.hash))
        .chain(
            old.iter()
                .filter(|e| !new_by_path.contains_key(e.path.as_str())),
        )
        .map(|e| e.path.clone())
        .collect();
    changed.sort();
    changed
}

fn same_files(a: &[Entry], b: &[Entry]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.path == y.path && x.hash == y.hash)
}

fn paths(entries: &[Entry]) -> Vec<PathBuf> {
    entries.iter().map(|e| PathBuf::from(&e.path)).collect()
}

/// Stat `files`, and hash those not known unchanged from `old` (taken at
/// `old_taken`). Unreadable files are left out, as extraction leaves them.
fn scan(files: Vec<PathBuf>, old: &[Entry], old_taken: u64) -> io::Result<Vec<Entry>> {
    let old: HashMap<&str, &Entry> = old.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut out = Vec::with_capacity(files.len());
    for file in files {
        let path = absolute(&file)?.to_string_lossy().into_owned();
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        let size = meta.len();
        let mtime = meta.modified().map_or(0, nanos);
        let known = old.get(path.as_str()).filter(|e| {
            e.size == size && e.mtime == mtime && mtime < old_taken.saturating_sub(1_000_000_000)
        });
        let hash = match known {
            Some(e) => e.hash,
            None => match std::fs::read(&file) {
                Ok(bytes) => xxh3_128(&bytes),
                Err(_) => continue,
            },
        };
        out.push(Entry {
            path,
            size,
            mtime,
            hash,
        });
    }
    Ok(out)
}

fn nanos(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

fn now() -> u64 {
    nanos(SystemTime::now())
}

/// Identifies this build: a cache written by another build is not trusted,
/// as its extractor may have produced other facts.
fn stamp() -> u64 {
    let mut bytes = format!("{FORMAT} {}", env!("CARGO_PKG_VERSION")).into_bytes();
    if let Some(meta) = std::env::current_exe()
        .ok()
        .and_then(|e| std::fs::metadata(e).ok())
    {
        bytes.extend_from_slice(&meta.len().to_ne_bytes());
        bytes.extend_from_slice(&meta.modified().map_or(0, nanos).to_ne_bytes());
    }
    xxh3_64(&bytes)
}

/// The cache directory the environment asks for (see the module docs).
pub fn default_dir() -> Option<PathBuf> {
    if std::env::var_os("LOGLS_CACHE").is_some_and(|v| v == "off") {
        return None;
    }
    std::env::var_os("LOGLS_CACHE_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CACHE_HOME").map(|d| PathBuf::from(d).join("logls")))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/logls")))
}

fn cache_file(dir: &Path, root: &Path) -> PathBuf {
    let name = root
        .file_name()
        .map_or("root".into(), |n| n.to_string_lossy());
    let hash = xxh3_64(root.as_os_str().as_encoded_bytes());
    dir.join(format!("{name}-{hash:016x}.db"))
}

// ---- Encoding ----------------------------------------------------------------

#[derive(Default)]
struct Out(Vec<u8>);

impl Out {
    fn u64(&mut self, x: u64) {
        self.0.extend_from_slice(&x.to_le_bytes());
    }

    fn str(&mut self, s: &str) {
        self.u64(s.len() as u64);
        self.0.extend_from_slice(s.as_bytes());
    }

    fn entries(&mut self, entries: &[Entry]) {
        self.u64(entries.len() as u64);
        for e in entries {
            self.str(&e.path);
            self.u64(e.size);
            self.u64(e.mtime);
            self.u64(e.hash as u64);
            self.u64((e.hash >> 64) as u64);
        }
    }
}

struct In<'a>(&'a [u8]);

impl In<'_> {
    fn u64(&mut self) -> Option<u64> {
        let (word, rest) = self.0.split_first_chunk::<8>()?;
        self.0 = rest;
        Some(u64::from_le_bytes(*word))
    }

    fn str(&mut self) -> Option<String> {
        let len = usize::try_from(self.u64()?).ok()?;
        if len > self.0.len() {
            return None;
        }
        let (s, rest) = self.0.split_at(len);
        self.0 = rest;
        String::from_utf8(s.to_vec()).ok()
    }

    fn entries(&mut self) -> Option<Vec<Entry>> {
        let n = self.u64()?;
        let mut out = Vec::new();
        for _ in 0..n {
            out.push(Entry {
                path: self.str()?,
                size: self.u64()?,
                mtime: self.u64()?,
                hash: self.u64()? as u128 | (self.u64()? as u128) << 64,
            });
        }
        Some(out)
    }
}

impl Manifest {
    fn encode(&self) -> Vec<u8> {
        let mut out = Out::default();
        out.u64(self.stamp);
        out.u64(self.taken);
        out.entries(&self.sources);
        out.entries(&self.configs);
        out.entries(&self.deps);
        out.u64(self.files.len() as u64);
        for f in &self.files {
            out.str(&f.to_string_lossy());
        }
        out.u64(self.next_node as u64);
        out.0
    }

    fn decode(bytes: &[u8]) -> Option<Manifest> {
        let mut r = In(bytes);
        let stamp = r.u64()?;
        let taken = r.u64()?;
        let sources = r.entries()?;
        let configs = r.entries()?;
        let deps = r.entries()?;
        let n = r.u64()?;
        let mut files = Vec::new();
        for _ in 0..n {
            files.push(PathBuf::from(r.str()?));
        }
        let next_node = r.u64()? as i64;
        r.0.is_empty().then_some(Manifest {
            stamp,
            taken,
            sources,
            configs,
            deps,
            files,
            next_node,
        })
    }
}
