//! A language server for go to definition and find references, over stdio.
//!
//! The project is indexed when the client initializes: every source file and
//! config under the workspace root, from the cache when there is one (see
//! [`crate::cache`]). Requests that arrive before indexing is done wait for it.
//!
//! Files changed on disk while the server runs (a save elsewhere, a `git
//! pull`) come in through `workspace/didChangeWatchedFiles`, if the client
//! watches files for servers: they become part of the disk index, with the
//! dependencies their imports now reach. A changed config or lockfile, or
//! very many changed files, indexes again. An import added in an unsaved
//! buffer reaches only dependencies extracted already, until it is saved.
//!
//! Edits come in as the editor's buffer contents (full-text sync). A file
//! edited since indexing is an *overlay*: before the next query, the database
//! is rolled back to the disk index and each overlay is extracted again (its
//! disk version becomes `stale`, which the rules ignore). Module specifiers
//! are resolved by each query, as far as it needs, so nothing else is redone. A closed file keeps its overlay, read back from disk, so
//! saved changes stay visible. Config files are read once, at startup.
//!
//! Positions are UTF-8 if the client supports it (Neovim does), else UTF-16
//! as LSP requires by default.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Instant;

use serde_json::{Value as Json, json};

use tslog::Checkpoint;

use crate::nav::{Location, Navigator, Query};
use crate::{Extractor, Mark};

/// Serve one client on `input`/`output` until it sends `exit`.
pub fn run(mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut server = Server::default();
    while let Some(message) = read_message(&mut input)? {
        let method = message["method"].as_str().unwrap_or_default();
        let id = message.get("id").cloned();
        if method == "exit" {
            break;
        }
        if message.get("method").is_none() {
            continue; // a response to one of our requests
        }
        let Some(id) = id else {
            server.notify(method, &message["params"]);
            for request in server.outbox.drain(..) {
                write_message(&mut output, &request)?;
            }
            continue;
        };
        let reply = match server.handle(method, &message["params"]) {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, msg)) => json!({
                "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg }
            }),
        };
        write_message(&mut output, &reply)?;
    }
    Ok(())
}

const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;

type Reply = Result<Json, (i64, String)>;

#[derive(Default)]
struct Server {
    index: Index,
    utf8: bool,
    /// Text of the documents open in the editor.
    open: HashMap<PathBuf, String>,
    /// Text of every file edited since indexing (open or not).
    overlays: BTreeMap<PathBuf, String>,
    /// `overlays` or `disk_changes` changed since the database last took
    /// them in.
    dirty: bool,
    root: Option<PathBuf>,
    /// The client can watch files for us.
    can_watch: bool,
    /// Sources changed on disk (a save, a `git pull`) since the database
    /// last took them in.
    disk_changes: BTreeSet<PathBuf>,
    /// A config changed on disk: index again.
    reload: bool,
    /// Requests to send to the client.
    outbox: Vec<Json>,
}

/// More sources changed on disk than this at once (a branch switch), and the
/// index is loaded again, from the cache, instead of taking each in.
const MAX_DISK_CHANGES: usize = 1000;

#[derive(Default)]
enum Index {
    #[default]
    None,
    Loading(JoinHandle<Result<Loaded, String>>),
    Ready(Box<Loaded>),
    Failed(String),
}

struct Loaded {
    root: PathBuf,
    navigator: Navigator,
    extractor: Extractor,
    /// The disk index, before overlays.
    disk: Checkpoint,
    disk_mark: Mark,
    /// Canonical path to the path recorded for each extracted file, to match
    /// the client's spelling of a path (symlinks, `/tmp` vs `/private/tmp`).
    files: HashMap<PathBuf, String>,
    /// Overlaid files that are not on disk (or were not when indexing).
    new_files: HashMap<PathBuf, String>,
}

impl Server {
    fn handle(&mut self, method: &str, params: &Json) -> Reply {
        match method {
            "initialize" => Ok(self.initialize(params)),
            "shutdown" => Ok(Json::Null),
            "textDocument/definition" => self.navigate(params, Query::Definitions),
            "textDocument/references" => self.navigate(params, Query::References),
            _ => Err((METHOD_NOT_FOUND, format!("unsupported method {method}"))),
        }
    }

    fn notify(&mut self, method: &str, params: &Json) {
        match method {
            "initialized" if self.can_watch => {
                let glob = |g: &str| json!({ "globPattern": g });
                self.outbox.push(json!({
                    "jsonrpc": "2.0",
                    "id": "tsfacts-watch",
                    "method": "client/registerCapability",
                    "params": { "registrations": [{
                        "id": "tsfacts-watch",
                        "method": "workspace/didChangeWatchedFiles",
                        "registerOptions": { "watchers": [
                            glob("**/*.{ts,tsx,mts,cts,go}"),
                            glob("**/{tsconfig*.json,package.json,go.mod}"),
                            glob(&format!("**/{{{}}}", crate::LOCKFILES.join(","))),
                        ]},
                    }]},
                }));
                return;
            }
            "workspace/didChangeWatchedFiles" => {
                let changes = params["changes"].as_array().into_iter().flatten();
                for path in changes.filter_map(|c| uri_to_path(c["uri"].as_str()?)) {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    let config = name == "package.json"
                        || name == "go.mod"
                        || name.starts_with("tsconfig")
                        || crate::LOCKFILES.contains(&name.as_ref());
                    if config {
                        self.reload = true;
                    } else if crate::Lang::of(&path).is_some()
                        && self.root.as_deref().is_some_and(|r| !is_skipped(r, &path))
                    {
                        self.disk_changes.insert(path);
                        self.dirty = true;
                    }
                }
                return;
            }
            _ => {}
        }
        let doc = &params["textDocument"];
        let Some(path) = doc["uri"].as_str().and_then(uri_to_path) else {
            return;
        };
        match method {
            "textDocument/didOpen" => {
                let text = doc["text"].as_str().unwrap_or_default().to_owned();
                // Reopened with different contents than we last took in.
                if self.overlays.get(&path).is_some_and(|t| *t != text) {
                    self.overlays.insert(path.clone(), text.clone());
                    self.dirty = true;
                }
                self.open.insert(path, text);
            }
            "textDocument/didChange" => {
                // Full sync: the last change holds the whole text.
                let changes = params["contentChanges"].as_array();
                let Some(text) = changes.and_then(|c| c.last()?["text"].as_str()) else {
                    return;
                };
                self.open.insert(path.clone(), text.to_owned());
                self.overlays.insert(path, text.to_owned());
                self.dirty = true;
            }
            "textDocument/didClose" => {
                self.open.remove(&path);
                // Closed without saving: what counts is on disk again.
                if let Some(overlay) = self.overlays.get_mut(&path) {
                    let disk = std::fs::read_to_string(&path).unwrap_or_default();
                    if *overlay != disk {
                        *overlay = disk;
                        self.dirty = true;
                    }
                }
            }
            _ => {}
        }
    }

    /// The text of `path` as the editor sees it.
    fn text_of(&self, path: &Path) -> Option<String> {
        self.open
            .get(path)
            .or_else(|| self.overlays.get(path))
            .cloned()
            .or_else(|| std::fs::read_to_string(path).ok())
    }

    fn initialize(&mut self, params: &Json) -> Json {
        self.can_watch =
            params["capabilities"]["workspace"]["didChangeWatchedFiles"]["dynamicRegistration"]
                .as_bool()
                .unwrap_or(false);
        self.utf8 = params["capabilities"]["general"]["positionEncodings"]
            .as_array()
            .is_some_and(|e| e.iter().any(|e| e == "utf-8"));
        let root = params["rootUri"]
            .as_str()
            .or_else(|| params["workspaceFolders"][0]["uri"].as_str())
            .and_then(uri_to_path)
            .or_else(|| params["rootPath"].as_str().map(PathBuf::from))
            .or_else(|| std::env::current_dir().ok());
        if let Some(root) = root {
            self.root = Some(root.clone());
            self.index = Index::Loading(std::thread::spawn(move || load(&root)));
        }
        json!({
            "capabilities": {
                "positionEncoding": if self.utf8 { "utf-8" } else { "utf-16" },
                "textDocumentSync": { "openClose": true, "change": 1 },
                "definitionProvider": true,
                "referencesProvider": true,
            },
            "serverInfo": { "name": "tsfacts", "version": env!("CARGO_PKG_VERSION") },
        })
    }

    /// The index, waiting for it if it is still being built.
    fn loaded(&mut self) -> Result<&mut Loaded, (i64, String)> {
        if let Index::Loading(_) = self.index {
            let Index::Loading(handle) = std::mem::take(&mut self.index) else {
                unreachable!()
            };
            self.index = match handle.join() {
                Ok(Ok(loaded)) => Index::Ready(Box::new(loaded)),
                Ok(Err(e)) => Index::Failed(e),
                Err(_) => Index::Failed("indexing panicked".into()),
            };
        }
        match &mut self.index {
            Index::Ready(loaded) => Ok(loaded),
            Index::Failed(e) => Err((INTERNAL_ERROR, format!("indexing failed: {e}"))),
            _ => Err((INTERNAL_ERROR, "not initialized".into())),
        }
    }

    fn navigate(&mut self, params: &Json, query: Query) -> Reply {
        let bad = |what: &str| (INVALID_PARAMS, format!("missing or bad {what}"));
        let uri = params["textDocument"]["uri"]
            .as_str()
            .ok_or_else(|| bad("uri"))?;
        let path = uri_to_path(uri).ok_or_else(|| bad("uri"))?;
        let line = params["position"]["line"]
            .as_u64()
            .ok_or_else(|| bad("line"))? as usize;
        let character = params["position"]["character"]
            .as_u64()
            .ok_or_else(|| bad("character"))? as usize;
        let include_declaration = params["context"]["includeDeclaration"]
            .as_bool()
            .unwrap_or(true);
        let utf8 = self.utf8;

        let start = Instant::now();
        let Some(src) = self.text_of(&path) else {
            return Ok(json!([])); // neither open nor on disk
        };
        if self.reload || self.disk_changes.len() > MAX_DISK_CHANGES {
            if let Some(root) = self.root.clone() {
                eprintln!("tsfacts: indexing again (configs or many files changed)");
                self.index = Index::Loading(std::thread::spawn(move || load(&root)));
            }
            self.reload = false;
            self.disk_changes.clear();
            self.dirty = true;
        }
        if self.dirty {
            let overlays = self.overlays.clone();
            let changes = std::mem::take(&mut self.disk_changes);
            let loaded = self.loaded()?;
            if !changes.is_empty() {
                loaded
                    .take_disk_changes(&changes)
                    .map_err(|e| (INTERNAL_ERROR, e.to_string()))?;
                eprintln!("tsfacts: took in {} file(s) changed on disk", changes.len());
            }
            loaded
                .restage(&overlays)
                .map_err(|e| (INTERNAL_ERROR, e.to_string()))?;
            self.dirty = false;
            eprintln!(
                "tsfacts: re-indexed {} edited file(s) in {:.2?}",
                overlays.len(),
                start.elapsed()
            );
        }
        let loaded = self.loaded()?;
        let Some(recorded) = loaded.recorded(&path) else {
            return Ok(json!([])); // not a file of the project
        };
        let Some(offset) = byte_offset(&src, line, character, utf8) else {
            return Ok(json!([]));
        };
        let ask = if query == Query::References && !include_declaration {
            Query::Both
        } else {
            query
        };
        let overlays = self.overlays.clone();
        let loaded = self.loaded()?;
        let internal = |e: tslog::Error| (INTERNAL_ERROR, e.to_string());
        let mut answers = loaded
            .navigator
            .ask(&recorded, offset, ask)
            .map_err(internal)?;
        // Go dependencies are extracted when a query first reaches them;
        // each round extracts the packages the last one reached.
        while loaded.extractor.wants_go_packages(&answers.go_dirs) {
            let n = loaded
                .load_go_packages(&answers.go_dirs, &overlays)
                .map_err(internal)?;
            eprintln!("tsfacts: extracted {n} file(s) of Go packages a query reached");
            answers = loaded
                .navigator
                .ask(&recorded, offset, ask)
                .map_err(internal)?;
        }
        let locations = match query {
            Query::Definitions => answers.definitions,
            _ if include_declaration => answers.references,
            _ => answers
                .references
                .into_iter()
                .filter(|r| !answers.definitions.contains(r))
                .collect(),
        };
        eprintln!(
            "tsfacts: {} {}:{line}:{character}: {} result(s) in {:.2?}",
            if query == Query::Definitions {
                "definition"
            } else {
                "references"
            },
            path.display(),
            locations.len(),
            start.elapsed()
        );
        Ok(lsp_locations(&locations, utf8, |p| self.text_of(p)))
    }
}

impl Loaded {
    fn recorded(&self, path: &Path) -> Option<String> {
        std::fs::canonicalize(path)
            .ok()
            .and_then(|c| self.files.get(&c))
            .or_else(|| self.new_files.get(path))
            .cloned()
    }

    /// Make `changes` (files changed, created or deleted on disk) part of
    /// the disk index.
    fn take_disk_changes(&mut self, changes: &BTreeSet<PathBuf>) -> Result<(), tslog::Error> {
        let Loaded {
            root,
            navigator,
            extractor,
            disk,
            disk_mark,
            files,
            ..
        } = self;
        navigator.rebase(disk, |db| {
            extractor.reset(*disk_mark);
            for path in changes {
                let canonical = std::fs::canonicalize(path).ok();
                let known = canonical
                    .as_ref()
                    .and_then(|c| files.get(c))
                    .or_else(|| files.values().find(|r| Path::new(r.as_str()) == path))
                    .cloned();
                let recorded = match known {
                    Some(recorded) => recorded,
                    None if path.starts_with(&*root) => {
                        crate::normalize(path).to_string_lossy().into_owned()
                    }
                    None => continue,
                };
                match std::fs::read_to_string(path) {
                    Ok(text) => {
                        extractor.replace_source(&recorded, &text, db)?;
                        if let Some(c) = canonical {
                            files.insert(c, recorded);
                        }
                    }
                    Err(_) => {
                        extractor.remove_source(&recorded, db)?;
                        files.retain(|_, r| *r != recorded);
                    }
                }
            }
            // New imports may reach dependencies not extracted yet.
            let first = extractor.files().len();
            extractor.add_dependencies(db)?;
            for path in &extractor.files()[first..] {
                if let Ok(c) = std::fs::canonicalize(path) {
                    files.insert(c, path.to_string_lossy().into_owned());
                }
            }
            Ok(())
        })?;
        *disk = navigator.database().checkpoint();
        *disk_mark = extractor.mark();
        Ok(())
    }

    /// Add the Go dependency packages in `dirs` to the disk index (they stay
    /// for later queries), then put `overlays` back on top.
    fn load_go_packages(
        &mut self,
        dirs: &[String],
        overlays: &BTreeMap<PathBuf, String>,
    ) -> Result<usize, tslog::Error> {
        let Loaded {
            navigator,
            extractor,
            disk,
            disk_mark,
            files,
            ..
        } = self;
        let mut added = 0;
        navigator.rebase(disk, |db| {
            extractor.reset(*disk_mark);
            let first = extractor.files().len();
            added = extractor.load_go_packages(dirs, db)?;
            for path in &extractor.files()[first..] {
                if let Ok(c) = std::fs::canonicalize(path) {
                    files.insert(c, path.to_string_lossy().into_owned());
                }
            }
            Ok(())
        })?;
        *disk = navigator.database().checkpoint();
        *disk_mark = extractor.mark();
        self.restage(overlays)?;
        Ok(added)
    }

    /// Answer from the disk index with `overlays` (path to text) in place of
    /// the files they name.
    fn restage(&mut self, overlays: &BTreeMap<PathBuf, String>) -> Result<(), tslog::Error> {
        let Loaded {
            root,
            navigator,
            extractor,
            disk,
            disk_mark,
            files,
            new_files,
        } = self;
        new_files.clear();
        navigator.rebase(disk, |db| {
            extractor.reset(*disk_mark);
            for (path, text) in overlays {
                let known = std::fs::canonicalize(path)
                    .ok()
                    .and_then(|c| files.get(&c).cloned());
                let recorded = match known {
                    Some(recorded) => recorded,
                    // A new file of the project.
                    None if path.starts_with(&*root) && crate::Lang::of(path).is_some() => {
                        let recorded = path.to_string_lossy().into_owned();
                        new_files.insert(path.clone(), recorded.clone());
                        recorded
                    }
                    None => continue,
                };
                extractor.replace_source(&recorded, text, db)?;
            }
            Ok(())
        })
    }
}

fn load(root: &Path) -> Result<Loaded, String> {
    let start = Instant::now();
    let opened = crate::cache::open(root).map_err(|e| e.to_string())?;
    let crate::cache::Opened {
        extractor,
        mut db,
        fresh,
        summary,
        ..
    } = opened;
    eprintln!(
        "tsfacts: {summary} under {} in {:.2?}",
        root.display(),
        start.elapsed()
    );
    let start = Instant::now();
    if let Some(snapshot) = fresh {
        // Write the facts with sorted indexes and serve from the file, so
        // neither the facts nor hash indexes over them stay on the heap.
        Navigator::plan_indexes(&mut db).map_err(|e| e.to_string())?;
        match snapshot.save(&extractor, &db) {
            Ok(mapped) => {
                eprintln!(
                    "tsfacts: cached in {} in {:.2?}",
                    snapshot.file().display(),
                    start.elapsed()
                );
                db = mapped;
            }
            Err(e) => eprintln!("tsfacts: could not write the cache: {e}"),
        }
    }
    let files = extractor
        .files()
        .iter()
        .filter_map(|p| {
            Some((
                std::fs::canonicalize(p).ok()?,
                p.to_string_lossy().into_owned(),
            ))
        })
        .collect();
    let start = Instant::now();
    let navigator = Navigator::new(db).map_err(|e| e.to_string())?;
    let loaded = Loaded {
        root: root.to_owned(),
        disk: navigator.database().checkpoint(),
        disk_mark: extractor.mark(),
        navigator,
        extractor,
        files,
        new_files: HashMap::new(),
    };
    eprintln!("tsfacts: rules prepared in {:.2?}", start.elapsed());
    Ok(loaded)
}

/// Outside `root`, or under a directory below it that indexing skips (see
/// [`crate::find_sources`]).
fn is_skipped(root: &Path, path: &Path) -> bool {
    let Ok(path) = path.strip_prefix(root) else {
        return true;
    };
    path.components().any(|c| {
        let c = c.as_os_str().to_string_lossy();
        c == "node_modules"
            || c == "vendor"
            || c == "testdata"
            || (c.starts_with('.') && c.len() > 1 && c != "..")
    })
}

/// LSP `Location`s. A range covers the identifier that starts at each
/// location.
fn lsp_locations(
    locations: &[Location],
    utf8: bool,
    text_of: impl Fn(&Path) -> Option<String>,
) -> Json {
    let mut sources: HashMap<&str, Option<String>> = HashMap::new();
    let out: Vec<Json> = locations
        .iter()
        .filter_map(|l| {
            let src = sources
                .entry(&l.path)
                .or_insert_with(|| text_of(Path::new(&l.path)))
                .as_deref()?;
            let text = src.split('\n').nth(l.line)?;
            let name_len = text
                .get(l.col..)?
                .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                .unwrap_or(text.len() - l.col);
            let column = |byte: usize| {
                if utf8 {
                    byte
                } else {
                    text[..byte].encode_utf16().count()
                }
            };
            Some(json!({
                "uri": path_to_uri(&l.path),
                "range": {
                    "start": { "line": l.line, "character": column(l.col) },
                    "end": { "line": l.line, "character": column(l.col + name_len) },
                },
            }))
        })
        .collect();
    Json::Array(out)
}

/// Byte offset of an LSP position: `character` counts UTF-8 bytes or UTF-16
/// code units in the line.
fn byte_offset(src: &str, line: usize, character: usize, utf8: bool) -> Option<usize> {
    let mut start = 0;
    for _ in 0..line {
        start += src[start..].find('\n')? + 1;
    }
    let text = src[start..].split('\n').next().unwrap_or("");
    if utf8 {
        return (character <= text.len()).then_some(start + character);
    }
    let mut units = 0;
    for (i, c) in text.char_indices() {
        if units >= character {
            return Some(start + i);
        }
        units += c.len_utf16();
    }
    Some(start + text.len())
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let path = uri.strip_prefix("file://")?;
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(PathBuf::from(String::from_utf8(out).ok()?))
}

fn path_to_uri(path: &str) -> String {
    let mut uri = String::from("file://");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

fn read_message(input: &mut impl BufRead) -> io::Result<Option<Json>> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(n) = line.strip_prefix("Content-Length:") {
            length = n.trim().parse().ok();
        }
    }
    let length = length.ok_or_else(|| io::Error::other("message without Content-Length"))?;
    let mut body = vec![0; length];
    input.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(io::Error::other)
}

fn write_message(output: &mut impl Write, message: &Json) -> io::Result<()> {
    let body = message.to_string();
    write!(output, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions() {
        let src = "a\nx = \"é😀\"; y\n";
        // `y` is at byte 14 of line 1, UTF-16 unit 11.
        assert_eq!(byte_offset(src, 1, 11, false), Some(2 + 14));
        assert_eq!(byte_offset(src, 1, 14, true), Some(2 + 14));
        assert_eq!(&src[byte_offset(src, 1, 0, false).unwrap()..][..1], "x");
    }

    #[test]
    fn uris() {
        let path = "/a b/ü.ts";
        let uri = path_to_uri(path);
        assert_eq!(uri, "file:///a%20b/%C3%BC.ts");
        assert_eq!(uri_to_path(&uri), Some(PathBuf::from(path)));
    }
}
