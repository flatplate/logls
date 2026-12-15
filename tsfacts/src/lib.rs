//! Turn TypeScript syntax trees (from tree-sitter) into Datalog facts.
//!
//! The extractor is deliberately dumb: it records the tree as it is and leaves
//! all language knowledge (scopes, declarations, what a reference resolves to)
//! to Datalog rules, see `rules/nav.dl`. Schema:
//!
//! ```text
//! file(F, Path).                  one per source file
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
//! [`Extractor::finish`] then runs `rules/modules.dl`, which resolves module
//! specifiers the way TypeScript does (relative paths, tsconfig `baseUrl` and
//! `paths`, workspace packages) and adds:
//!
//! ```text
//! resolves_module(S, F).          the module specifier S refers to file F
//! ```

use std::path::{Component, Path, PathBuf};

use tree_sitter::{Language, Parser};
use tslog::{Atom, Database, Error, Program, RelId, Term, Value};

mod config;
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
    pub resolved_specifiers: usize,
}

struct Rels {
    file: RelId,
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
}

impl Rels {
    fn new(db: &mut Database) -> Result<Self, Error> {
        Ok(Rels {
            file: db.relation("file", 2)?,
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
        })
    }
}

pub struct Extractor {
    parser: Parser,
    typescript: Language,
    tsx: Language,
    go: Language,
    next_node: i64,
    /// Paths of extracted files, indexed by file id.
    files: Vec<PathBuf>,
    configs: config::Configs,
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
            typescript: tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            tsx: tree_sitter_typescript::LANGUAGE_TSX.into(),
            go: tree_sitter_go::LANGUAGE.into(),
            next_node: 0,
            files: Vec::new(),
            configs: config::Configs::default(),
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
        let rels = Rels::new(db)?;
        let (language, name) = match Lang::of(Path::new(path)) {
            Some(Lang::Go) => (&self.go, "go"),
            _ if path.ends_with(".tsx") => (&self.tsx, "typescript"),
            _ => (&self.typescript, "typescript"),
        };
        self.parser
            .set_language(language)
            .expect("grammar version is compatible");
        let tree = self
            .parser
            .parse(src, None)
            .expect("parsing has no timeout set");

        let file_index = self.files.len();
        self.files.push(PathBuf::from(path));
        let file = Value::Int(file_index as i64);
        let name = db.sym(name);
        db.insert(rels.language, &[file, name]);
        let path_sym = db.sym(path);
        db.insert(rels.file, &[file, path_sym]);

        let bytes = src.as_bytes();
        let mut cursor = tree.walk();
        // For each ancestor we descended into: its id and the next child index.
        let mut stack: Vec<(i64, i64)> = Vec::new();
        'walk: loop {
            let node = cursor.node();
            let field = cursor.field_name();
            if node.is_named() || field.is_some() || KEPT_TOKENS.contains(&node.kind()) {
                let id = self.next_node;
                self.next_node += 1;
                self.stats.nodes += 1;
                let n = Value::Int(id);

                let kind = db.sym(node.kind());
                db.insert(rels.node, &[n, kind, file]);
                let int = |x: usize| Value::Int(x as i64);
                db.insert(
                    rels.span,
                    &[n, int(node.start_byte()), int(node.end_byte())],
                );
                let start = node.start_position();
                db.insert(rels.loc, &[n, int(start.row), int(start.column)]);
                if let Some((parent, index)) = stack.last_mut() {
                    db.insert(rels.child, &[Value::Int(*parent), Value::Int(*index), n]);
                    *index += 1;
                    if let Some(field) = field {
                        let f = db.sym(field);
                        db.insert(rels.field, &[Value::Int(*parent), f, n]);
                    }
                }
                if node.child_count() == 0 {
                    let text = db.sym(node.utf8_text(bytes).unwrap_or_default());
                    db.insert(rels.text, &[n, text]);
                    if node.kind().contains("identifier") {
                        db.insert(rels.ident, &[file, text, n]);
                    }
                }
                if node.is_missing() {
                    db.insert(rels.missing, &[n]);
                }
                let specifier = (field == Some("source") && node.kind() == "string")
                    || (field == Some("path") && node.kind() == "interpreted_string_literal");
                if specifier {
                    let text = node.utf8_text(bytes).unwrap_or_default();
                    let text = db.sym(text.trim_matches(|c| c == '"' || c == '\'' || c == '`'));
                    db.insert(rels.module_specifier, &[n, file, text]);
                    self.stats.module_specifiers += 1;
                }
                // Anonymous tokens have no children worth visiting.
                if cursor.goto_first_child() {
                    stack.push((id, 0));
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

        self.stats.files += 1;
        if tree.root_node().has_error() {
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
        let rels = Rels::new(db)?;
        for (f, _) in self
            .files
            .iter()
            .enumerate()
            .filter(|(_, p)| p.as_os_str() == path)
        {
            db.insert(rels.stale, &[Value::Int(f as i64)]);
        }
        self.add_source(path, src, db)
    }

    /// Where extraction is now, to go back to with [`Extractor::reset`]
    /// after rolling the database back to the same point.
    pub fn mark(&self) -> Mark {
        Mark {
            files: self.files.len(),
            next_node: self.next_node,
        }
    }

    pub fn reset(&mut self, mark: Mark) {
        self.files.truncate(mark.files);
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
    for root in roots {
        for file in find_sources(root)? {
            extractor.add_file(&file, &mut db)?;
        }
        for config in find_configs(root)? {
            extractor.add_config(&config, &mut db)?;
        }
    }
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

/// TypeScript and Go sources under `root` (or `root` itself if it is a
/// file), sorted. Skips `node_modules`, `vendor`, `testdata` (which the go
/// tool ignores too) and hidden directories below `root`.
pub fn find_sources(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !root.is_dir() {
        return Ok(vec![root.to_owned()]);
    }
    find(root, &|p| Lang::of(p).is_some())
}

/// `tsconfig.json`, `package.json` and `go.mod` files under `root`, sorted.
/// Skips `node_modules` and hidden directories.
pub fn find_configs(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    find(root, &|p| {
        p.file_name()
            .is_some_and(|n| n == "tsconfig.json" || n == "package.json" || n == "go.mod")
    })
}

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
