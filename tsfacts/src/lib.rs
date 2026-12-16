//! Turn TypeScript syntax trees (from tree-sitter) into Datalog facts.
//!
//! The extractor is deliberately dumb: it records the tree as it is and leaves
//! all language knowledge (scopes, declarations, what a reference resolves to)
//! to Datalog rules, see `rules/nav.dl`. Schema:
//!
//! ```text
//! file(F, Path).                  one per source file
//! directory(F, Dir).              the directory of F's path: for Go, its package
//! language(F, L).                 `typescript` or `go`, from the extension
//! node(N, Kind, F).               every named node, plus anonymous tokens that sit in a
//!                                 field (e.g. the `const` in `lexical_declaration.kind`)
//!                                 and tokens rules look for (`readonly`, `default`, `:=`)
//! child(Parent, Index, N).        Index counts only the children that are emitted
//! field(Parent, FieldName, N).    tree-sitter field names: name, body, value, ...
//! text(N, Text).                  source text of leaf nodes (identifiers, literals, ...)
//! ident(F, Name, N).              leaf N of an `*identifier*` kind, by file and name:
//!                                 lets rules find a name within one file
//! span(N, Start, End).            byte offsets, end exclusive
//! loc(N, Line, Col).              start position, 0-based, column in UTF-8 bytes
//! missing(N).                     a node tree-sitter inserted to recover from an error
//! module_specifier(S, F, Text).   S is the `source` string of an import/export in file F,
//!                                 or the path of a Go import spec; Text without quotes
//! stale(F).                       F was extracted again under the same path (see
//!                                 [`Extractor::replace_source`]); rules ignore it
//! ```
//!
//! plus the configuration facts of the `config` module. Node ids are
//! integers, unique across all files of one `Extractor`. Files read from disk
//! are recorded by absolute path.
//!
//! Dependencies are found from the sources' imports (see the `deps` module,
//! which adds `dep_resolves` and `go_module` facts). TypeScript packages in
//! `node_modules` are extracted as far as imports reach them. Go packages
//! (the standard library, the module cache) are only located: a package is
//! extracted when a query first reaches it ([`Extractor::load_go_packages`]),
//! since a Go workspace imports far more code than any one query reads.
//! Extracted dependency files are recorded as
//!
//! ```text
//! dependency(F).                  F is a dependency's file, not a source
//! ```
//!
//! [`Extractor::finish`] then runs `rules/modules.dl`, which resolves module
//! specifiers the way TypeScript does (relative paths, tsconfig `baseUrl` and
//! `paths`, workspace packages) and adds:
//!
//! ```text
//! resolves_module(S, F).          the module specifier S refers to file F
//! ```

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use tree_sitter::{Language, Parser};
use tslog::{Atom, Database, Error, Program, RelId, Term, Value};

pub mod cache;
mod config;
mod deps;
pub mod lsp;
pub mod nav;

/// Module resolution rules, run by [`Extractor::finish`].
pub const MODULE_RULES: &str = include_str!("../rules/modules.dl");

#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub files: usize,
    pub nodes: usize,
    /// Files whose tree contains a syntax error (they are still extracted).
    pub files_with_errors: usize,
    pub module_specifiers: usize,
    /// Files of dependencies extracted (included in `files`).
    pub dependency_files: usize,
    pub resolved_specifiers: usize,
}

struct Rels {
    file: RelId,
    directory: RelId,
    language: RelId,
    node: RelId,
    child: RelId,
    field: RelId,
    text: RelId,
    ident: RelId,
    span: RelId,
    loc: RelId,
    missing: RelId,
    module_specifier: RelId,
    stale: RelId,
    dependency: RelId,
    #[allow(dead_code)]
    dep_resolves: RelId,
}

impl Rels {
    fn new(db: &mut Database) -> Result<Self, Error> {
        Ok(Rels {
            file: db.relation("file", 2)?,
            directory: db.relation("directory", 2)?,
            language: db.relation("language", 2)?,
            node: db.relation("node", 3)?,
            child: db.relation("child", 3)?,
            field: db.relation("field", 3)?,
            text: db.relation("text", 2)?,
            ident: db.relation("ident", 3)?,
            span: db.relation("span", 3)?,
            loc: db.relation("loc", 3)?,
            missing: db.relation("missing", 1)?,
            module_specifier: db.relation("module_specifier", 3)?,
            stale: db.relation("stale", 1)?,
            dependency: db.relation("dependency", 1)?,
            dep_resolves: db.relation("dep_resolves", 3)?,
        })
    }
}

pub struct Extractor {
    parser: Parser,
    grammars: Grammars,
    next_node: i64,
    /// Paths of extracted files, indexed by file id.
    files: Vec<PathBuf>,
    configs: config::Configs,
    /// Workspace roots: what is outside them is a dependency.
    roots: Vec<PathBuf>,
    deps: deps::Deps,
    /// Each module specifier extracted: its file's path and text; those
    /// from `specs_done` on are not looked up as dependencies yet.
    specs: Vec<(PathBuf, String)>,
    specs_done: usize,
    dependencies: Vec<PathBuf>,
    /// Directories of Go dependency packages extracted.
    go_loaded: std::collections::HashSet<PathBuf>,
    pub stats: Stats,
}

impl Default for Extractor {
    fn default() -> Self {
        Self::new()
    }
}

impl Extractor {
    pub fn new() -> Self {
        Extractor {
            parser: Parser::new(),
            grammars: Grammars::new(),
            next_node: 0,
            files: Vec::new(),
            configs: config::Configs::default(),
            roots: Vec::new(),
            deps: deps::Deps::default(),
            specs: Vec::new(),
            specs_done: 0,
            dependencies: Vec::new(),
            go_loaded: Default::default(),
            stats: Stats::default(),
        }
    }

    /// Paths of the files extracted so far; the index is the file id.
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    /// Parse `src` and add its facts to `db`. `path` decides the grammar
    /// (`.go` gets Go's, `.tsx` TSX's, the rest TypeScript's) and is recorded
    /// in `file/2`.
    pub fn add_source(&mut self, path: &str, src: &str, db: &mut Database) -> Result<(), Error> {
        let parsed = parse(&mut self.parser, &self.grammars, path, src);
        self.merge(parsed, db)
    }

    /// Read, parse and extract `files` (read from the first path, recorded
    /// as the second) on every core, adding them in order. Calls `added`
    /// with each one's file id, or with `None` if it could not be read and
    /// `skip_unreadable`; else that is an error.
    fn add_many(
        &mut self,
        files: &[(PathBuf, String)],
        skip_unreadable: bool,
        db: &mut Database,
        mut added: impl FnMut(&mut Self, &mut Database, usize, Option<i64>),
    ) -> Result<(), Box<dyn std::error::Error>> {
        let grammars = self.grammars.clone();
        // Size the tables once, from the facts per byte of the first 5%:
        // growing them file by file rehashes millions of rows at each step.
        let total: u64 = files
            .iter()
            .map(|(p, _)| std::fs::metadata(p).map_or(0, |m| m.len()))
            .sum();
        let (mut bytes, mut counts, mut sized) = (0u64, [0usize; 4], total < 1 << 20);
        parse_many(files, &grammars, |i, parsed| {
            let file = match parsed {
                Ok(parsed) => {
                    let file = self.files.len() as i64;
                    bytes += parsed.bytes as u64;
                    for (count, n) in counts.iter_mut().zip([
                        parsed.nodes.len(),
                        parsed.children.len(),
                        parsed.texts.len(),
                        parsed.fields.len(),
                    ]) {
                        *count += n;
                    }
                    self.merge(parsed, db)?;
                    if !sized && bytes * 20 >= total {
                        sized = true;
                        let rels = Rels::new(db)?;
                        let scale = |n: usize| {
                            (n as f64 * (total - bytes.min(total)) as f64 / bytes as f64 * 1.05)
                                as usize
                        };
                        let [nodes, children, texts, fields] = counts.map(scale);
                        for (rel, n) in [
                            (rels.node, nodes),
                            (rels.span, nodes),
                            (rels.loc, nodes),
                            (rels.child, children),
                            (rels.text, texts),
                            (rels.ident, texts),
                            (rels.field, fields),
                        ] {
                            db.reserve(rel, n);
                        }
                    }
                    Some(file)
                }
                Err(_) if skip_unreadable => None,
                Err(e) => return Err(format!("{}: {e}", files[i].0.display()).into()),
            };
            added(self, db, i, file);
            Ok(())
        })
    }

    /// Add one parsed file's facts. Its ids are fresh, so its facts are new
    /// and go in without a lookup.
    fn merge(&mut self, p: Parsed, db: &mut Database) -> Result<(), Error> {
        let rels = Rels::new(db)?;
        let file_index = self.files.len();
        self.files.push(PathBuf::from(&p.path));
        let file = Value::Int(file_index as i64);
        let name = db.sym(p.lang);
        db.insert_new(rels.language, &[file, name]);
        let path_sym = db.sym(&p.path);
        db.insert_new(rels.file, &[file, path_sym]);
        let dir = db.sym(p.path.rsplit_once('/').map_or("", |(d, _)| d));
        db.insert_new(rels.directory, &[file, dir]);

        let syms: Vec<Value> = p.strings.iter().map(|s| db.sym(s)).collect();
        let base = self.next_node;
        self.next_node += p.nodes.len() as i64;
        self.stats.nodes += p.nodes.len();
        let id = |n: u32| Value::Int(base + n as i64);
        let int = |x: u32| Value::Int(x as i64);

        for (rel, n) in [
            (rels.node, p.nodes.len()),
            (rels.span, p.nodes.len()),
            (rels.loc, p.nodes.len()),
            (rels.child, p.children.len()),
            (rels.field, p.fields.len()),
            (rels.text, p.texts.len()),
            (rels.ident, p.idents.len()),
        ] {
            db.reserve(rel, n);
        }
        for (n, node) in p.nodes.iter().enumerate() {
            let n = id(n as u32);
            db.insert_new(rels.node, &[n, syms[node.kind as usize], file]);
            db.insert_new(rels.span, &[n, int(node.start), int(node.end)]);
            db.insert_new(rels.loc, &[n, int(node.row), int(node.col)]);
        }
        for &[parent, index, n] in &p.children {
            db.insert_new(rels.child, &[id(parent), int(index), id(n)]);
        }
        for &[parent, name, n] in &p.fields {
            db.insert_new(rels.field, &[id(parent), syms[name as usize], id(n)]);
        }
        for &[n, text] in &p.texts {
            db.insert_new(rels.text, &[id(n), syms[text as usize]]);
        }
        for &[n, text] in &p.idents {
            db.insert_new(rels.ident, &[file, syms[text as usize], id(n)]);
        }
        for &n in &p.missing {
            db.insert_new(rels.missing, &[id(n)]);
        }
        for &[n, text] in &p.specifiers {
            db.insert_new(rels.module_specifier, &[id(n), file, syms[text as usize]]);
            let text = p.strings[text as usize].to_string();
            self.specs.push((PathBuf::from(&p.path), text));
            self.stats.module_specifiers += 1;
        }

        self.stats.files += 1;
        if p.has_error {
            self.stats.files_with_errors += 1;
        }
        Ok(())
    }

    /// Extract `src` as the new contents of `path` (an absolute path, as
    /// recorded): earlier extractions of it become `stale`. Queries resolve
    /// modules as they go; [`resolve_modules`] resolves them all.
    pub fn replace_source(
        &mut self,
        path: &str,
        src: &str,
        db: &mut Database,
    ) -> Result<(), Error> {
        self.remove_source(path, db)?;
        self.add_source(path, src, db)
    }

    /// Mark every extraction of `path` `stale`: the file is gone.
    pub fn remove_source(&mut self, path: &str, db: &mut Database) -> Result<(), Error> {
        let rels = Rels::new(db)?;
        for (f, _) in self
            .files
            .iter()
            .enumerate()
            .filter(|(_, p)| p.as_os_str() == path)
        {
            db.insert(rels.stale, &[Value::Int(f as i64)]);
        }
        Ok(())
    }

    /// Where extraction is now, to go back to with [`Extractor::reset`]
    /// after rolling the database back to the same point.
    pub fn mark(&self) -> Mark {
        Mark {
            files: self.files.len(),
            next_node: self.next_node,
            specs: self.specs.len(),
            dependencies: self.dependencies.len(),
        }
    }

    /// What [`Extractor::restore`] needs to go on from here with a saved
    /// database: the path of each file id and the next node id. `restore`
    /// also takes the configs read.
    pub(crate) fn state(&self) -> (&[PathBuf], i64) {
        (&self.files, self.next_node)
    }

    pub(crate) fn restore(
        root: &Path,
        files: Vec<PathBuf>,
        dependencies: Vec<PathBuf>,
        next_node: i64,
        configs: Vec<PathBuf>,
    ) -> Self {
        let mut extractor = Extractor::new();
        extractor.roots = vec![root.to_owned()];
        extractor.stats.files = files.len();
        extractor.stats.dependency_files = dependencies.len();
        extractor.files = files;
        extractor.go_loaded = dependencies
            .iter()
            .filter(|p| Lang::of(p) == Some(Lang::Go))
            .filter_map(|p| p.parent().map(Path::to_owned))
            .collect();
        extractor.dependencies = dependencies;
        extractor.next_node = next_node;
        for go_mod in configs.iter().filter(|c| c.ends_with("go.mod")) {
            extractor.deps.add_go_mod(go_mod, true);
        }
        extractor.configs = config::Configs::with(configs);
        extractor
    }

    /// The dependency files extracted (see the `deps` module).
    pub fn dependencies(&self) -> &[PathBuf] {
        &self.dependencies
    }

    /// Extract what the imports extracted since the last call reach outside
    /// the workspace, and what that reaches in turn. Returns the number of
    /// files extracted.
    pub fn add_dependencies(&mut self, db: &mut Database) -> Result<usize, Error> {
        let rels = Rels::new(db)?;
        let mut known: std::collections::HashSet<PathBuf> = self.files.iter().cloned().collect();
        let mut added = 0;
        while self.specs_done < self.specs.len() {
            let specs = self.specs[self.specs_done..].to_vec();
            self.specs_done = self.specs.len();
            let found = self.deps.step(&specs, &known, &self.roots, db)?;
            let files: Vec<(PathBuf, String)> = found
                .files
                .into_iter()
                .map(|p| {
                    let recorded = p.to_string_lossy().into_owned();
                    (p, recorded)
                })
                .collect();
            self.add_many(&files, true, db, |this, db, i, file| {
                if let Some(file) = file {
                    db.insert(rels.dependency, &[Value::Int(file)]);
                    this.dependencies.push(files[i].0.clone());
                    added += 1;
                }
            })
            // Unreadable files are skipped, so only merging can fail.
            .map_err(|e| *e.downcast::<Error>().expect("merge errors only"))?;
            known.extend(files.into_iter().map(|(p, _)| p));
        }
        self.stats.dependency_files = self.dependencies.len();
        Ok(added)
    }

    /// Whether [`Extractor::load_go_packages`] would extract anything.
    pub fn wants_go_packages(&self, dirs: &[String]) -> bool {
        dirs.iter()
            .map(PathBuf::from)
            .any(|d| !deps::in_workspace(&d, &self.roots) && !self.go_loaded.contains(&d))
    }

    /// Extract the Go packages in `dirs` that are dependencies not
    /// extracted yet (a query reached them: see `nav::Answers::go_dirs`),
    /// and record where their imports are. Returns the number of files
    /// extracted.
    pub fn load_go_packages(&mut self, dirs: &[String], db: &mut Database) -> Result<usize, Error> {
        let rels = Rels::new(db)?;
        let mut files = Vec::new();
        for dir in dirs {
            let dir = PathBuf::from(dir);
            if deps::in_workspace(&dir, &self.roots) || !self.go_loaded.insert(dir.clone()) {
                continue;
            }
            for f in deps::go_files(&dir) {
                let recorded = f.to_string_lossy().into_owned();
                files.push((f, recorded));
            }
        }
        let mut added = 0;
        self.add_many(&files, true, db, |this, db, i, file| {
            if let Some(file) = file {
                db.insert(rels.dependency, &[Value::Int(file)]);
                this.dependencies.push(files[i].0.clone());
                added += 1;
            }
        })
        .map_err(|e| *e.downcast::<Error>().expect("merge errors only"))?;
        self.stats.dependency_files = self.dependencies.len();
        self.add_dependencies(db)?;
        Ok(added)
    }

    pub fn reset(&mut self, mark: Mark) {
        self.files.truncate(mark.files);
        self.specs.truncate(mark.specs);
        self.specs_done = self.specs_done.min(mark.specs);
        self.dependencies.truncate(mark.dependencies);
        self.next_node = mark.next_node;
    }

    /// Read and extract one file. It is recorded by absolute path.
    pub fn add_file(
        &mut self,
        path: &Path,
        db: &mut Database,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let src = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        self.add_source(&absolute(path)?.to_string_lossy(), &src, db)?;
        Ok(())
    }

    /// Record a `tsconfig.json`, `package.json` or `go.mod` (see the
    /// `config` module).
    pub fn add_config(&mut self, path: &Path, db: &mut Database) -> std::io::Result<()> {
        let path = absolute(path)?;
        if path.file_name().is_some_and(|n| n == "go.mod") {
            self.deps.add_go_mod(&path, true);
        }
        self.configs.add(&path, db).map_err(std::io::Error::other)
    }

    /// Resolve module specifiers (see [`MODULE_RULES`]). Call after adding
    /// every file and config.
    pub fn finish(&mut self, db: &mut Database) -> Result<(), Error> {
        resolve_modules(db)?;
        let resolved = db.query(&Atom::new(
            "resolves_module",
            [Term::var("S"), Term::Wildcard],
        ));
        let mut resolved: Vec<_> = resolved.into_iter().map(|row| row[0].clone()).collect();
        resolved.dedup();
        self.stats.resolved_specifiers = resolved.len();
        Ok(())
    }
}

/// Extract every TypeScript and Go file and config under `roots`, and
/// resolve modules.
pub fn load(roots: &[&Path]) -> Result<(Extractor, Database), Box<dyn std::error::Error>> {
    let (mut extractor, mut db) = extract(roots)?;
    extractor.finish(&mut db)?;
    Ok((extractor, db))
}

/// Like [`load`], without resolving modules.
pub fn extract(roots: &[&Path]) -> Result<(Extractor, Database), Box<dyn std::error::Error>> {
    let mut db = Database::new();
    let mut extractor = Extractor::new();
    let mut sources = Vec::new();
    for root in roots {
        extractor.roots.push(absolute(root)?);
        for file in find_sources(root)? {
            let recorded = absolute(&file)?.to_string_lossy().into_owned();
            sources.push((file, recorded));
        }
    }
    extractor.add_many(&sources, false, &mut db, |_, _, _, _| {})?;
    for root in roots {
        for config in find_configs(root)? {
            extractor.add_config(&config, &mut db)?;
        }
    }
    extractor.add_dependencies(&mut db)?;
    Ok((extractor, db))
}

/// Derive `resolves_module` with [`MODULE_RULES`].
pub fn resolve_modules(db: &mut Database) -> Result<(), Error> {
    db.relation("resolves_module", 2)?;
    Rels::new(db)?;
    let rules = Program::parse(MODULE_RULES)?;
    *db = rules.evaluate_on(std::mem::take(db))?;
    Ok(())
}

/// Extraction state, from [`Extractor::mark`].
#[derive(Clone, Copy, Debug)]
pub struct Mark {
    files: usize,
    next_node: i64,
    specs: usize,
    dependencies: usize,
}

/// Anonymous tokens emitted although they are in no field: tokens that
/// change what a declaration means (`constructor(readonly x: X)` declares a
/// property; `export default class C` exports C as `default`; Go's
/// `for k, v := range` declares k and v where `=` would assign them).
const KEPT_TOKENS: &[&str] = &["readonly", "default", ":="];

fn absolute(path: &Path) -> std::io::Result<PathBuf> {
    Ok(normalize(&std::path::absolute(path)?))
}

/// Lexically resolve `.` and `..` (no filesystem access).
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// The grammars, by language.
#[derive(Clone)]
struct Grammars {
    typescript: Language,
    tsx: Language,
    go: Language,
}

impl Grammars {
    fn new() -> Self {
        Grammars {
            typescript: tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            tsx: tree_sitter_typescript::LANGUAGE_TSX.into(),
            go: tree_sitter_go::LANGUAGE.into(),
        }
    }
}

/// A file's tree, walked into facts but not yet in a database (that needs
/// the one interner), so files can be parsed on several threads. Node ids
/// count from 0 within the file (`nodes[n]` is node n); strings are indexes
/// into `strings`.
struct Parsed {
    path: String,
    /// Size of the source.
    bytes: usize,
    lang: &'static str,
    strings: Vec<Box<str>>,
    nodes: Vec<ParsedNode>,
    /// (parent, index, node)
    children: Vec<[u32; 3]>,
    /// (parent, field name, node)
    fields: Vec<[u32; 3]>,
    /// (leaf, text)
    texts: Vec<[u32; 2]>,
    /// (identifier leaf, text)
    idents: Vec<[u32; 2]>,
    missing: Vec<u32>,
    /// (string node, import path without quotes)
    specifiers: Vec<[u32; 2]>,
    has_error: bool,
}

struct ParsedNode {
    kind: u32,
    start: u32,
    end: u32,
    row: u32,
    col: u32,
}

/// Parse and walk one file (see [`Parsed`]).
fn parse<'s>(parser: &mut Parser, grammars: &Grammars, path: &str, src: &'s str) -> Parsed {
    let (language, lang) = match Lang::of(Path::new(path)) {
        Some(Lang::Go) => (&grammars.go, "go"),
        _ if path.ends_with(".tsx") => (&grammars.tsx, "typescript"),
        _ => (&grammars.typescript, "typescript"),
    };
    parser
        .set_language(language)
        .expect("grammar version is compatible");
    let tree = parser.parse(src, None).expect("parsing has no timeout set");

    // Each distinct string once: kinds and field names by grammar id,
    // texts (slices of `src`) by value.
    let mut strings: Vec<Box<str>> = Vec::new();
    let mut texts: HashMap<&'s str, u32> = HashMap::new();
    let mut kinds: HashMap<u16, u32> = HashMap::new();
    let mut fields: HashMap<u16, u32> = HashMap::new();
    let add = |strings: &mut Vec<Box<str>>, s: &str| {
        strings.push(Box::from(s));
        strings.len() as u32 - 1
    };
    let mut p = Parsed {
        path: path.to_owned(),
        bytes: src.len(),
        lang,
        strings: Vec::new(),
        nodes: Vec::new(),
        children: Vec::new(),
        fields: Vec::new(),
        texts: Vec::new(),
        idents: Vec::new(),
        missing: Vec::new(),
        specifiers: Vec::new(),
        has_error: tree.root_node().has_error(),
    };

    let bytes = src.as_bytes();
    let mut cursor = tree.walk();
    // For each ancestor we descended into: its id and the next child index.
    let mut stack: Vec<(u32, u32)> = Vec::new();
    'walk: loop {
        let node = cursor.node();
        let field = cursor.field_name();
        if node.is_named() || field.is_some() || KEPT_TOKENS.contains(&node.kind()) {
            let n = p.nodes.len() as u32;
            let start = node.start_position();
            p.nodes.push(ParsedNode {
                kind: *kinds
                    .entry(node.kind_id())
                    .or_insert_with(|| add(&mut strings, node.kind())),
                start: node.start_byte() as u32,
                end: node.end_byte() as u32,
                row: start.row as u32,
                col: start.column as u32,
            });
            if let Some((parent, index)) = stack.last_mut() {
                p.children.push([*parent, *index, n]);
                *index += 1;
                if let (Some(field), Some(id)) = (field, cursor.field_id()) {
                    let name = *fields
                        .entry(id.get())
                        .or_insert_with(|| add(&mut strings, field));
                    p.fields.push([*parent, name, n]);
                }
            }
            if node.child_count() == 0 {
                let text = node.utf8_text(bytes).unwrap_or_default();
                let text = *texts.entry(text).or_insert_with(|| add(&mut strings, text));
                p.texts.push([n, text]);
                if node.kind().contains("identifier") {
                    p.idents.push([n, text]);
                }
            }
            if node.is_missing() {
                p.missing.push(n);
            }
            let specifier = (field == Some("source") && node.kind() == "string")
                || (field == Some("path") && node.kind() == "interpreted_string_literal");
            if specifier {
                let text = node.utf8_text(bytes).unwrap_or_default();
                let text = text.trim_matches(|c| c == '"' || c == '\'' || c == '`');
                let text = *texts.entry(text).or_insert_with(|| add(&mut strings, text));
                p.specifiers.push([n, text]);
            }
            // Anonymous tokens have no children worth visiting.
            if cursor.goto_first_child() {
                stack.push((n, 0));
                continue 'walk;
            }
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                break 'walk;
            }
            stack.pop();
        }
    }
    p.strings = strings;
    p
}

/// Read and [`parse`] `files` (read from the first path, recorded as the
/// second) on every core, handing each result to `each` in order, on this
/// thread. A few files at most wait parsed, so memory stays flat.
fn parse_many(
    files: &[(PathBuf, String)],
    grammars: &Grammars,
    mut each: impl FnMut(usize, std::io::Result<Parsed>) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let read = |parser: &mut Parser, i: usize| {
        let (path, recorded) = &files[i];
        std::fs::read_to_string(path).map(|src| parse(parser, grammars, recorded, &src))
    };
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    if files.len() < 2 || threads < 2 {
        let mut parser = Parser::new();
        for i in 0..files.len() {
            each(i, read(&mut parser, i))?;
        }
        return Ok(());
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex, mpsc};
    let window = threads * 4;
    let next = AtomicUsize::new(0);
    // Files handed to `each` so far; usize::MAX once it failed.
    let done = (Mutex::new(0usize), Condvar::new());
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        for _ in 0..threads {
            let (tx, next, done) = (tx.clone(), &next, &done);
            scope.spawn(move || {
                let mut parser = Parser::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= files.len() {
                        return;
                    }
                    // Stay within `window` of the first file not handed over.
                    let (lock, cv) = done;
                    let mut d = lock.lock().unwrap();
                    while *d != usize::MAX && i >= *d + window {
                        d = cv.wait(d).unwrap();
                    }
                    if *d == usize::MAX {
                        return;
                    }
                    drop(d);
                    if tx.send((i, read(&mut parser, i))).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx);
        let mut waiting = std::collections::BTreeMap::new();
        let mut result = Ok(());
        for i in 0..files.len() {
            let parsed = loop {
                if let Some(p) = waiting.remove(&i) {
                    break p;
                }
                let (j, p) = rx.recv().expect("a worker parses every file");
                waiting.insert(j, p);
            };
            result = each(i, parsed);
            let (lock, cv) = &done;
            *lock.lock().unwrap() = if result.is_ok() { i + 1 } else { usize::MAX };
            cv.notify_all();
            if result.is_err() {
                break;
            }
        }
        result
    })
}

/// TypeScript and Go sources under `root` (or `root` itself if it is a
/// file), sorted. Skips `node_modules`, `vendor`, `testdata` (which the go
/// tool ignores too) and hidden directories below `root`.
pub fn find_sources(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !root.is_dir() {
        return Ok(vec![root.to_owned()]);
    }
    find(root, &|p| Lang::of(p).is_some())
}

/// `tsconfig.json`, `package.json` and `go.mod` files under `root`, and
/// the lockfiles that say which dependencies are installed ([`LOCKFILES`]),
/// sorted. Skips `node_modules` and hidden directories.
pub fn find_configs(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    find(root, &|p| {
        p.file_name().is_some_and(|n| {
            n == "tsconfig.json"
                || n == "package.json"
                || n == "go.mod"
                || LOCKFILES.iter().any(|l| n == *l)
        })
    })
}

/// Files that change when dependencies are installed or upgraded. They hold
/// no facts; the cache watches them like configs.
pub const LOCKFILES: &[&str] = &[
    "pnpm-lock.yaml",
    "package-lock.json",
    "yarn.lock",
    "bun.lock",
    "go.sum",
];

fn find(root: &Path, keep: &dyn Fn(&Path) -> bool) -> std::io::Result<Vec<PathBuf>> {
    fn walk(
        dir: &Path,
        keep: &dyn Fn(&Path) -> bool,
        out: &mut Vec<PathBuf>,
    ) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if path.is_dir() {
                let skipped = ["node_modules", "vendor", "testdata"];
                if !skipped.contains(&name.as_ref()) && !name.starts_with('.') {
                    walk(&path, keep, out)?;
                }
            } else if keep(&path) {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(root, keep, &mut out)?;
    out.sort();
    Ok(out)
}

/// The languages extracted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    TypeScript,
    Go,
}

impl Lang {
    /// The language of a source file, by extension.
    pub fn of(path: &Path) -> Option<Lang> {
        match path.extension().and_then(|e| e.to_str())? {
            "ts" | "tsx" | "mts" | "cts" => Some(Lang::TypeScript),
            "go" => Some(Lang::Go),
            _ => None,
        }
    }
}
