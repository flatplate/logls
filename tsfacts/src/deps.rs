//! Dependencies: the files outside the workspace that its imports reach,
//! found the way TypeScript and the go tool find them, and extracted like
//! sources. Only what is imported is read, transitively: the entry file of
//! each package a source imports, the files that one imports, and so on,
//! not all of `node_modules`.
//!
//! This is the filesystem half of module resolution: which packages are
//! installed where is a question for the disk, not for rules. It records
//!
//! ```text
//! dep_resolves(Dir, Spec, Path).  a bare specifier Spec in a TypeScript file
//!                                 in directory Dir names the file Path
//!                                 (`rules/modules.dl` resolves it last)
//! go_module(Dir, ImportPath).     the package ImportPath is in Dir (the
//!                                 standard library, the module cache)
//! ```
//!
//! Imports between files of a dependency (`./x` in a `.d.ts`) are left to
//! the rules, as in the workspace: the target is only extracted here.
//!
//! TypeScript: a bare specifier `pkg` or `pkg/sub` is looked up in the
//! `node_modules` directories above the importing file: the package's own
//! declarations (`types`, `typings`, an `exports` entry, the `.d.ts` next
//! to `main`, `index.d.ts`) and else `@types/pkg`, nearest directory first.
//! Node's built-in modules (`fs`, `node:fs`) are the files of `@types/node`.
//! Symlinks are followed (pnpm's store): dependency files are recorded by
//! their real path. Not handled: `typesVersions`, `exports` patterns,
//! global declarations (`lib.d.ts`).
//!
//! Go: the standard library is `$GOROOT/src`; other modules are in the
//! module cache, at the version the `go.mod` files require, or where a
//! `replace` points. A package is every `.go` file of its directory that
//! builds on this machine (by file name and `//go:build` line), tests left
//! out.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value as Json;
use tslog::{Database, Error};

use crate::Lang;

#[derive(Default)]
pub(crate) struct Deps {
    /// (directory, specifier) pairs looked up already.
    looked_up: HashSet<(String, String)>,
    /// Go package directories recorded.
    go_dirs: HashSet<PathBuf>,
    /// Module paths of the workspace's own go.mod files.
    go_workspace: Vec<String>,
    /// Required module path to where its source is.
    go_requires: HashMap<String, PathBuf>,
    go_env: Option<GoEnv>,
    node_modules: HashMap<PathBuf, bool>,
}

struct GoEnv {
    root: Option<PathBuf>,
    mod_cache: Option<PathBuf>,
}

/// What [`Deps::step`] wants done: files to extract.
pub(crate) struct Found {
    pub files: Vec<PathBuf>,
}

impl Deps {
    /// Record a `go.mod`. `workspace`: one of the workspace's own.
    pub fn add_go_mod(&mut self, path: &Path, workspace: bool) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let dir = path.parent().unwrap_or(Path::new("/"));
        let gomod = parse_go_mod(&text);
        if workspace && let Some(module) = &gomod.module {
            self.go_workspace.push(module.clone());
        }
        let cache = self.go_env().mod_cache.clone();
        for (module, target) in gomod.replace {
            let dir = match target {
                Target::Dir(d) => crate::normalize(&dir.join(d)),
                Target::Version(m, v) => match &cache {
                    Some(c) => c.join(format!("{}@{}", escape_module(&m), v)),
                    None => continue,
                },
            };
            self.go_requires.insert(module, dir);
        }
        if let Some(cache) = cache {
            for (module, version) in gomod.require {
                let dir = cache.join(format!("{}@{}", escape_module(&module), version));
                self.go_requires.entry(module).or_insert(dir);
            }
        }
    }

    fn go_env(&mut self) -> &GoEnv {
        self.go_env.get_or_insert_with(GoEnv::new)
    }

    /// Look up the imports `specs` (file path, specifier) of newly extracted
    /// files, `known` the files extracted so far, recording what they
    /// resolve to; returns the files to extract next.
    pub fn step(
        &mut self,
        specs: &[(PathBuf, String)],
        known: &HashSet<PathBuf>,
        roots: &[PathBuf],
        db: &mut Database,
    ) -> Result<Found, Error> {
        let dep_resolves = db.relation("dep_resolves", 3)?;
        let go_module = db.relation("go_module", 2)?;
        let mut files = Vec::new();
        let mut wanted = HashSet::new();
        let mut want = |p: PathBuf, files: &mut Vec<PathBuf>| {
            if !known.contains(&p) && !in_workspace(&p, roots) && wanted.insert(p.clone()) {
                files.push(p);
            }
        };
        for (file, spec) in specs {
            let dir = file.parent().unwrap_or(Path::new("/"));
            let in_dep = !in_workspace(file, roots);
            match Lang::of(file) {
                Some(Lang::Go) => {
                    let Some(pkg) = self.go_package(spec, file) else {
                        continue;
                    };
                    if self.go_dirs.insert(pkg.clone()) {
                        let (d, s) = (db.sym(&pkg.to_string_lossy()), db.sym(spec));
                        db.insert(go_module, &[d, s]);
                        if !in_workspace(&pkg, roots) {
                            for f in go_files(&pkg) {
                                want(f, &mut files);
                            }
                        }
                    }
                }
                Some(Lang::TypeScript) => {
                    if spec.starts_with('.') || spec.starts_with('/') {
                        if in_dep && let Some(f) = relative_target(&dir.join(spec)) {
                            want(f, &mut files);
                        }
                        continue;
                    }
                    let dir_str = dir.to_string_lossy().into_owned();
                    if !self.looked_up.insert((dir_str.clone(), spec.clone())) {
                        continue;
                    }
                    let Some(target) = self.resolve_bare(dir, spec) else {
                        continue;
                    };
                    let (d, s) = (db.sym(&dir_str), db.sym(spec));
                    let p = db.sym(&target.to_string_lossy());
                    db.insert(dep_resolves, &[d, s, p]);
                    want(target, &mut files);
                }
                None => {}
            }
        }
        Ok(Found { files })
    }

    // ---- TypeScript ----------------------------------------------------------

    fn resolve_bare(&mut self, dir: &Path, spec: &str) -> Option<PathBuf> {
        if let Some(builtin) = spec.strip_prefix("node:") {
            return self.node_builtin(dir, builtin);
        }
        let (name, sub) = split_package(spec)?;
        for anc in dir.ancestors() {
            if anc.file_name().is_some_and(|n| n == "node_modules") {
                continue;
            }
            let nm = anc.join("node_modules");
            let exists = *self
                .node_modules
                .entry(nm.clone())
                .or_insert_with(|| nm.is_dir());
            if !exists {
                continue;
            }
            let own = nm.join(name);
            let types = nm.join("@types").join(types_name(name));
            let (own_dir, types_dir) = (own.is_dir(), types.is_dir());
            if let Some(f) = own_dir.then(|| package_target(&own, sub)).flatten() {
                return Some(f);
            }
            if let Some(f) = types_dir.then(|| package_target(&types, sub)).flatten() {
                return Some(f);
            }
            if own_dir || types_dir {
                break;
            }
        }
        self.node_builtin(dir, spec)
    }

    /// `fs`, `fs/promises`: the file of `@types/node` that declares it.
    fn node_builtin(&mut self, dir: &Path, name: &str) -> Option<PathBuf> {
        if name.is_empty() || name.starts_with('.') || name.contains("..") {
            return None;
        }
        for anc in dir.ancestors() {
            let types = anc.join("node_modules/@types/node");
            if types.is_dir() {
                return [format!("{name}.d.ts"), format!("{name}/index.d.ts")]
                    .iter()
                    .map(|f| types.join(f))
                    .find(|f| f.is_file())
                    .and_then(|f| std::fs::canonicalize(f).ok());
            }
        }
        None
    }

    // ---- Go ------------------------------------------------------------------

    /// The directory of the Go package `import_path`, imported by `from`,
    /// unless it is in the workspace (the rules find those).
    fn go_package(&mut self, import_path: &str, from: &Path) -> Option<PathBuf> {
        let in_module = |m: &str| import_path == m || import_path.starts_with(&format!("{m}/"));
        if self.go_workspace.iter().any(|m| in_module(m)) {
            return None;
        }
        let env = self.go_env();
        let goroot_src = env.root.as_ref().map(|r| r.join("src"));
        let first = import_path.split('/').next().unwrap_or_default();
        if !first.contains('.') {
            let dir = goroot_src?.join(import_path);
            return dir.is_dir().then_some(dir);
        }
        // The standard library vendors some golang.org/x packages.
        if let Some(src) = &goroot_src
            && from.starts_with(src)
        {
            let dir = src.join("vendor").join(import_path);
            if dir.is_dir() {
                return Some(dir);
            }
        }
        if !self.go_requires.keys().any(|m| in_module(m)) {
            // A module the workspace does not require directly: its
            // dependents' go.mod may.
            self.read_enclosing_go_mod(from);
        }
        let (module, dir) = self
            .go_requires
            .iter()
            .filter(|(m, _)| in_module(m))
            .max_by_key(|(m, _)| m.len())?;
        let rest = &import_path[module.len()..];
        let dir = PathBuf::from(format!("{}{rest}", dir.display()));
        dir.is_dir().then_some(dir)
    }

    fn read_enclosing_go_mod(&mut self, from: &Path) {
        for anc in from.ancestors().skip(1) {
            let gomod = anc.join("go.mod");
            if gomod.is_file() {
                self.add_go_mod(&gomod, false);
                return;
            }
        }
    }
}

/// Inside a workspace root and not under a `node_modules` or `vendor`
/// directory: extracted as a source already.
fn in_workspace(path: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|r| {
        path.strip_prefix(r).is_ok_and(|rest| {
            !rest
                .components()
                .any(|c| c.as_os_str() == "node_modules" || c.as_os_str() == "vendor")
        })
    })
}

/// `pkg/sub` to ("pkg", "sub"), `@scope/pkg/sub` to ("@scope/pkg", "sub").
fn split_package(spec: &str) -> Option<(&str, &str)> {
    let mut cut = spec.match_indices('/').map(|(i, _)| i);
    let end = if spec.starts_with('@') {
        cut.nth(1)
    } else {
        cut.next()
    };
    let (name, sub) = match end {
        Some(i) => (&spec[..i], &spec[i + 1..]),
        None => (spec, ""),
    };
    (!name.is_empty() && !name.ends_with('/')).then_some((name, sub))
}

/// `@scope/pkg` is `@types/scope__pkg`.
fn types_name(name: &str) -> String {
    match name.strip_prefix('@') {
        Some(scoped) => scoped.replacen('/', "__", 1),
        None => name.to_owned(),
    }
}

/// The declaration file for `sub` ("" for the package itself) of the
/// package in `dir`.
fn package_target(dir: &Path, sub: &str) -> Option<PathBuf> {
    let json: Json = std::fs::read(dir.join("package.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Json::Null);
    let mut candidates: Vec<String> = Vec::new();
    let exports = json.get("exports");
    if sub.is_empty() {
        for field in ["types", "typings"] {
            if let Some(p) = json.get(field).and_then(Json::as_str) {
                candidates.push(p.to_owned());
            }
        }
        if let Some(e) = exports {
            let root = match e {
                Json::Object(map) if map.keys().any(|k| k.starts_with('.')) => map.get("."),
                other => Some(other),
            };
            candidates.extend(declarations_first(root));
        }
        if let Some(p) = json.get("main").and_then(Json::as_str) {
            candidates.push(p.to_owned());
        }
        candidates.push("index".to_owned());
    } else {
        if let Some(Json::Object(map)) = exports {
            candidates.extend(declarations_first(map.get(&format!("./{sub}"))));
        }
        candidates.push(sub.to_owned());
    }
    candidates
        .iter()
        .find_map(|c| declaration_file(&crate::normalize(&dir.join(c))))
        .and_then(|f| std::fs::canonicalize(f).ok())
}

/// The paths in an `exports` value, declaration files first.
fn declarations_first(exports: Option<&Json>) -> Vec<String> {
    fn leaves(json: &Json, out: &mut Vec<String>) {
        match json {
            Json::String(s) => out.push(s.clone()),
            Json::Object(map) => map.values().for_each(|v| leaves(v, out)),
            Json::Array(items) => items.iter().for_each(|v| leaves(v, out)),
            _ => {}
        }
    }
    let mut all = Vec::new();
    if let Some(e) = exports {
        leaves(e, &mut all);
    }
    let (mut decls, rest): (Vec<_>, Vec<_>) = all.into_iter().partition(|p| is_declaration(p));
    decls.extend(rest);
    decls
}

fn is_declaration(p: &str) -> bool {
    p.ends_with(".d.ts") || p.ends_with(".d.mts") || p.ends_with(".d.cts")
}

/// The TypeScript file `p` stands for in a package: itself, the
/// declarations next to the JavaScript it names, or an index in it.
fn declaration_file(p: &Path) -> Option<PathBuf> {
    let s = p.to_string_lossy();
    if Lang::of(p) == Some(Lang::TypeScript) && p.is_file() {
        return Some(p.to_owned());
    }
    let (base, exts): (&str, &[&str]) = if let Some(b) = s.strip_suffix(".mjs") {
        (b, &[".d.mts", ".d.ts", ".mts"])
    } else if let Some(b) = s.strip_suffix(".cjs") {
        (b, &[".d.cts", ".d.ts", ".cts"])
    } else if let Some(b) = s.strip_suffix(".js").or_else(|| s.strip_suffix(".jsx")) {
        (b, &[".d.ts", ".ts", ".tsx"])
    } else {
        (
            &s,
            &[
                ".d.ts",
                ".ts",
                ".tsx",
                "/index.d.ts",
                "/index.ts",
                "/index.tsx",
            ],
        )
    };
    exts.iter()
        .map(|e| PathBuf::from(format!("{base}{e}")))
        .find(|f| f.is_file())
}

/// What a relative import names, in the order `rules/modules.dl` tries.
fn relative_target(p: &Path) -> Option<PathBuf> {
    let p = crate::normalize(p);
    let s = p.to_string_lossy();
    let base = s
        .strip_suffix(".js")
        .or_else(|| s.strip_suffix(".d.ts"))
        .unwrap_or(&s);
    let exact = (Lang::of(&p).is_some() && p.is_file()).then(|| p.clone());
    exact.or_else(|| {
        [
            ".ts",
            ".tsx",
            ".d.ts",
            "/index.ts",
            "/index.tsx",
            "/index.d.ts",
        ]
        .iter()
        .map(|e| PathBuf::from(format!("{base}{e}")))
        .find(|f| f.is_file())
    })
}

// ---- Go ------------------------------------------------------------------------

impl GoEnv {
    fn new() -> GoEnv {
        let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
        let mut root = var("GOROOT").map(PathBuf::from);
        let mut mod_cache = var("GOMODCACHE").map(PathBuf::from);
        if (root.is_none() || mod_cache.is_none())
            && let Ok(out) = std::process::Command::new("go")
                .args(["env", "GOROOT", "GOMODCACHE"])
                .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
            let (r, m) = (lines.next(), lines.next());
            root = root.or(r.map(PathBuf::from));
            mod_cache = mod_cache.or(m.map(PathBuf::from));
        }
        if mod_cache.is_none() {
            let gopath = var("GOPATH")
                .map(PathBuf::from)
                .or_else(|| var("HOME").map(|h| PathBuf::from(h).join("go")));
            mod_cache = gopath.map(|g| g.join("pkg/mod"));
        }
        GoEnv { root, mod_cache }
    }
}

#[derive(Default)]
struct GoMod {
    module: Option<String>,
    require: Vec<(String, String)>,
    replace: Vec<(String, Target)>,
}

enum Target {
    Dir(String),
    Version(String, String),
}

fn parse_go_mod(text: &str) -> GoMod {
    let mut out = GoMod::default();
    let mut block: Option<&str> = None;
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        if line == ")" {
            block = None;
            continue;
        }
        let (verb, rest) = match block {
            Some(verb) => (verb, line),
            None => {
                let (verb, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
                let rest = rest.trim();
                if rest == "(" {
                    block = Some(verb);
                    continue;
                }
                (verb, rest)
            }
        };
        let words: Vec<&str> = rest
            .split_whitespace()
            .map(|w| w.trim_matches('"'))
            .collect();
        match (verb, words.as_slice()) {
            ("module", [m, ..]) => out.module = Some((*m).to_owned()),
            ("require", [m, v, ..]) => out.require.push(((*m).to_owned(), (*v).to_owned())),
            ("replace", _) => {
                let Some(arrow) = words.iter().position(|w| *w == "=>") else {
                    continue;
                };
                let (Some(from), Some(to)) = (words.first(), words.get(arrow + 1)) else {
                    continue;
                };
                let target = match words.get(arrow + 2) {
                    Some(v) => Target::Version((*to).to_owned(), (*v).to_owned()),
                    None => Target::Dir((*to).to_owned()),
                };
                out.replace.push(((*from).to_owned(), target));
            }
            _ => {}
        }
    }
    out
}

/// The module cache spells capitals as `!` and the lowercase letter.
fn escape_module(module: &str) -> String {
    let mut out = String::with_capacity(module.len());
    for c in module.chars() {
        if c.is_ascii_uppercase() {
            out.push('!');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The `.go` files of a package directory that build here.
fn go_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.is_file() && builds_here(p))
        .collect();
    out.sort();
    out
}

fn builds_here(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(stem) = name.strip_suffix(".go") else {
        return false;
    };
    if stem.ends_with("_test") || name.starts_with('_') || name.starts_with('.') {
        return false;
    }
    // name_GOOS.go, name_GOARCH.go, name_GOOS_GOARCH.go
    let parts: Vec<&str> = stem.split('_').collect();
    let n = parts.len();
    let (os, arch) = (host_os(), host_arch());
    if n >= 3 && GOOS.contains(&parts[n - 2]) && GOARCH.contains(&parts[n - 1]) {
        if parts[n - 2] != os || parts[n - 1] != arch {
            return false;
        }
    } else if n >= 2 {
        let last = parts[n - 1];
        if (GOOS.contains(&last) && last != os) || (GOARCH.contains(&last) && last != arch) {
            return false;
        }
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    match build_line(&text) {
        Some(expr) => eval_build(&expr).unwrap_or(true),
        None => true,
    }
}

/// The `//go:build` expression, which must come before the package clause.
fn build_line(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(expr) = line.strip_prefix("//go:build ") {
            return Some(expr.to_owned());
        }
        if line.starts_with("package ") {
            return None;
        }
    }
    None
}

const GOOS: &[&str] = &[
    "aix",
    "android",
    "darwin",
    "dragonfly",
    "freebsd",
    "hurd",
    "illumos",
    "ios",
    "js",
    "linux",
    "nacl",
    "netbsd",
    "openbsd",
    "plan9",
    "solaris",
    "wasip1",
    "windows",
    "zos",
];
const UNIX: &[&str] = &[
    "aix",
    "android",
    "darwin",
    "dragonfly",
    "freebsd",
    "hurd",
    "illumos",
    "ios",
    "linux",
    "netbsd",
    "openbsd",
    "solaris",
];
const GOARCH: &[&str] = &[
    "386", "amd64", "arm", "arm64", "loong64", "mips", "mipsle", "mips64", "mips64le", "ppc64",
    "ppc64le", "riscv64", "s390x", "wasm",
];

fn host_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    }
}

fn tag_holds(tag: &str) -> bool {
    let os = host_os();
    tag == os
        || tag == host_arch()
        || (tag == "unix" && UNIX.contains(&os))
        || tag == "gc"
        || tag == "cgo"
        || tag.starts_with("go1.")
}

/// Evaluate a build expression (`linux && !cgo || (darwin)`); None if it
/// does not parse.
fn eval_build(expr: &str) -> Option<bool> {
    let mut tokens = Vec::new();
    let mut chars = expr.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            ' ' | '\t' => {
                chars.next();
            }
            '(' | ')' | '!' => {
                tokens.push(c.to_string());
                chars.next();
            }
            '&' | '|' => {
                chars.next();
                if chars.next() != Some(c) {
                    return None;
                }
                tokens.push(format!("{c}{c}"));
            }
            _ => {
                let mut word = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_alphanumeric() || c == '_' || c == '.' {
                        word.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if word.is_empty() {
                    return None;
                }
                tokens.push(word);
            }
        }
    }
    let mut pos = 0;
    let value = or_expr(&tokens, &mut pos)?;
    (pos == tokens.len()).then_some(value)
}

fn or_expr(t: &[String], pos: &mut usize) -> Option<bool> {
    let mut v = and_expr(t, pos)?;
    while t.get(*pos).is_some_and(|x| x == "||") {
        *pos += 1;
        v |= and_expr(t, pos)?;
    }
    Some(v)
}

fn and_expr(t: &[String], pos: &mut usize) -> Option<bool> {
    let mut v = not_expr(t, pos)?;
    while t.get(*pos).is_some_and(|x| x == "&&") {
        *pos += 1;
        v &= not_expr(t, pos)?;
    }
    Some(v)
}

fn not_expr(t: &[String], pos: &mut usize) -> Option<bool> {
    let tok = t.get(*pos)?;
    *pos += 1;
    match tok.as_str() {
        "!" => not_expr(t, pos).map(|v| !v),
        "(" => {
            let v = or_expr(t, pos)?;
            (t.get(*pos)? == ")").then(|| *pos += 1)?;
            Some(v)
        }
        ")" | "&&" | "||" => None,
        tag => Some(tag_holds(tag)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_names() {
        assert_eq!(split_package("lodash"), Some(("lodash", "")));
        assert_eq!(split_package("lodash/fp"), Some(("lodash", "fp")));
        assert_eq!(split_package("@n8n/di"), Some(("@n8n/di", "")));
        assert_eq!(split_package("@n8n/di/x/y"), Some(("@n8n/di", "x/y")));
        assert_eq!(types_name("@n8n/di"), "n8n__di");
    }

    #[test]
    fn go_mod_files() {
        let m = parse_go_mod(
            "module example.com/m\n\ngo 1.22\n\nrequire (\n\tgithub.com/A/b v1.2.3 // indirect\n\tx.org/y v0.1.0\n)\nrequire z.io/w v2.0.0\nreplace x.org/y => ../y\nreplace z.io/w v2.0.0 => z.io/w2 v2.1.0\n",
        );
        assert_eq!(m.module.as_deref(), Some("example.com/m"));
        assert_eq!(m.require.len(), 3);
        assert_eq!(m.require[0], ("github.com/A/b".into(), "v1.2.3".into()));
        assert_eq!(m.replace.len(), 2);
        assert_eq!(escape_module("github.com/A/b"), "github.com/!a/b");
    }

    #[test]
    fn build_expressions() {
        let os = host_os();
        assert_eq!(eval_build(os), Some(true));
        assert_eq!(eval_build(&format!("!{os}")), Some(false));
        assert_eq!(
            eval_build("plan9 || (unix && !wasm)"),
            Some(UNIX.contains(&os))
        );
        assert_eq!(eval_build("ignore"), Some(false));
        assert_eq!(eval_build("a &"), None);
    }
}
