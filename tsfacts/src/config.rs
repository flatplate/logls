//! Project configuration as facts: `tsconfig.json` and `package.json` are
//! read here and recorded as they are written. What they mean for module
//! resolution is up to the rules in `rules/modules.dl`.
//!
//! ```text
//! tsconfig(C, Dir).                    a tsconfig file C (its path) and its directory
//! tsconfig_extends(C, Parent).         C extends the config file Parent
//! tsconfig_base_url(C, Url).           compilerOptions.baseUrl, as written
//! tsconfig_paths(C, Pattern, I, T).    compilerOptions.paths: Pattern's I-th target is T
//! package(Name, Dir).                  a package.json in Dir names a package
//! package_entry(Dir, Field, Path).     the package's entry point per `main`, `module`,
//!                                      `types`, `typings` or `exports` (for ".")
//! package_export(Dir, Subpath, Path).  `exports` maps "./Subpath" to Path
//! go_module(Dir, Path).                a go.mod in Dir declares module Path
//! ```
//!
//! Only `extends` is resolved here, because it may name a file in
//! `node_modules` (which is not extracted): every config reached that way
//! is read too.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value as Json;
use tslog::{Database, Error, RelId, Value};

use crate::normalize;

struct Rels {
    tsconfig: RelId,
    extends: RelId,
    base_url: RelId,
    paths: RelId,
    package: RelId,
    entry: RelId,
    export: RelId,
    go_module: RelId,
}

impl Rels {
    fn new(db: &mut Database) -> Result<Self, Error> {
        Ok(Rels {
            tsconfig: db.relation("tsconfig", 2)?,
            extends: db.relation("tsconfig_extends", 2)?,
            base_url: db.relation("tsconfig_base_url", 2)?,
            paths: db.relation("tsconfig_paths", 4)?,
            package: db.relation("package", 2)?,
            entry: db.relation("package_entry", 3)?,
            export: db.relation("package_export", 3)?,
            go_module: db.relation("go_module", 2)?,
        })
    }
}

/// Reads configuration files, each at most once.
#[derive(Default)]
pub(crate) struct Configs {
    loaded: HashSet<PathBuf>,
}

impl Configs {
    pub fn with(paths: Vec<PathBuf>) -> Self {
        Configs {
            loaded: paths.into_iter().collect(),
        }
    }

    /// Record `path`, a `package.json`, `go.mod` or a tsconfig file. `path`
    /// must be absolute and normalized. Unreadable or malformed files are
    /// skipped: a broken config should not stop extraction.
    pub fn add(&mut self, path: &Path, db: &mut Database) -> Result<(), Error> {
        if !self.loaded.insert(path.to_owned()) {
            return Ok(());
        }
        if path
            .file_name()
            .is_some_and(|n| crate::LOCKFILES.iter().any(|l| n == *l))
        {
            return Ok(());
        }
        if path.file_name().is_some_and(|n| n == "go.mod") {
            let rels = Rels::new(db)?;
            let module = std::fs::read_to_string(path)
                .ok()
                .and_then(|s| go_module_path(&s));
            if let (Some(module), Some(dir)) = (module, path.parent()) {
                let dir = db.sym(&dir.to_string_lossy());
                let module = db.sym(&module);
                db.insert(rels.go_module, &[dir, module]);
            }
            return Ok(());
        }
        let Some(json) = read_jsonc(path) else {
            return Ok(());
        };
        let rels = Rels::new(db)?;
        let dir = path.parent().unwrap_or(Path::new("/"));
        let dir_sym = db.sym(&dir.to_string_lossy());
        if path.file_name().is_some_and(|n| n == "package.json") {
            package(&json, dir_sym, &rels, db);
            return Ok(());
        }

        let config = db.sym(&path.to_string_lossy());
        db.insert(rels.tsconfig, &[config, dir_sym]);
        let extends = match json.get("extends") {
            Some(Json::String(s)) => vec![s.as_str()],
            Some(Json::Array(a)) => a.iter().filter_map(Json::as_str).collect(),
            _ => Vec::new(),
        };
        for parent in extends.into_iter().filter_map(|s| resolve_extends(dir, s)) {
            let parent_sym = db.sym(&parent.to_string_lossy());
            db.insert(rels.extends, &[config, parent_sym]);
            self.add(&parent, db)?;
        }
        let options = json.get("compilerOptions");
        if let Some(url) = options
            .and_then(|o| o.get("baseUrl"))
            .and_then(Json::as_str)
        {
            let url = db.sym(url);
            db.insert(rels.base_url, &[config, url]);
        }
        if let Some(Json::Object(paths)) = options.and_then(|o| o.get("paths")) {
            for (pattern, targets) in paths {
                let pattern = db.sym(pattern);
                let targets = targets.as_array().map(Vec::as_slice).unwrap_or_default();
                for (i, target) in targets.iter().filter_map(Json::as_str).enumerate() {
                    let target = db.sym(target);
                    db.insert(rels.paths, &[config, pattern, Value::Int(i as i64), target]);
                }
            }
        }
        Ok(())
    }
}

fn package(json: &Json, dir: Value, rels: &Rels, db: &mut Database) {
    let Some(name) = json.get("name").and_then(Json::as_str) else {
        return;
    };
    let name = db.sym(name);
    db.insert(rels.package, &[name, dir]);
    let entry = |db: &mut Database, field: &str, path: &str| {
        let (field, path) = (db.sym(field), db.sym(path));
        db.insert(rels.entry, &[dir, field, path]);
    };
    for field in ["main", "module", "types", "typings"] {
        if let Some(path) = json.get(field).and_then(Json::as_str) {
            entry(db, field, path);
        }
    }
    // `exports` is a path, or maps subpaths ("." and "./x") and/or
    // conditions ("import", "types", ...) to paths or nested conditions.
    let mut root = Vec::new();
    match json.get("exports") {
        Some(Json::Object(map)) => {
            for (key, value) in map {
                match key.strip_prefix('.') {
                    Some("") => leaves(value, &mut root),
                    Some(sub) => {
                        let Some(sub) = sub.strip_prefix('/') else {
                            continue;
                        };
                        let mut targets = Vec::new();
                        leaves(value, &mut targets);
                        let sub = db.sym(sub);
                        for target in targets {
                            let target = db.sym(target);
                            db.insert(rels.export, &[dir, sub, target]);
                        }
                    }
                    None => leaves(value, &mut root),
                }
            }
        }
        Some(other) => leaves(other, &mut root),
        None => {}
    }
    for path in root {
        entry(db, "exports", path);
    }
}

/// Every string in a conditions object.
fn leaves<'j>(json: &'j Json, out: &mut Vec<&'j str>) {
    match json {
        Json::String(s) => out.push(s),
        Json::Object(map) => map.values().for_each(|v| leaves(v, out)),
        Json::Array(items) => items.iter().for_each(|v| leaves(v, out)),
        _ => {}
    }
}

/// The file an `extends` entry names: a path relative to the config, or a
/// package (looked up in `node_modules` directories above it).
fn resolve_extends(dir: &Path, spec: &str) -> Option<PathBuf> {
    let with_json = |p: PathBuf| {
        let json = PathBuf::from(format!("{}.json", p.display()));
        [p.join("tsconfig.json"), p, json]
    };
    let candidates: Vec<PathBuf> = if spec.starts_with('.') || spec.starts_with('/') {
        with_json(normalize(&dir.join(spec))).into()
    } else {
        dir.ancestors()
            .flat_map(|a| with_json(a.join("node_modules").join(spec)))
            .collect()
    };
    candidates.into_iter().find(|p| p.is_file())
}

fn read_jsonc(path: &Path) -> Option<Json> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&strip_jsonc(&text)).ok()
}

/// JSON with comments and trailing commas (as tsconfig allows) to JSON.
fn strip_jsonc(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push(c);
                while let Some(c) = chars.next() {
                    out.push(c);
                    match c {
                        '\\' => out.extend(chars.next()),
                        '"' => break,
                        _ => {}
                    }
                }
            }
            '/' if chars.peek() == Some(&'/') => while chars.next_if(|&c| c != '\n').is_some() {},
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = ' ';
                for c in chars.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    prev = c;
                }
            }
            _ => out.push(c),
        }
    }
    // Trailing commas: a comma followed only by whitespace before } or ].
    let mut cleaned = String::with_capacity(out.len());
    let mut in_string = false;
    let bytes: Vec<char> = out.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_string {
            cleaned.push(c);
            if c == '\\' {
                if let Some(&n) = bytes.get(i + 1) {
                    cleaned.push(n);
                    i += 1;
                }
            } else if c == '"' {
                in_string = false;
            }
        } else if c == '"' {
            in_string = true;
            cleaned.push(c);
        } else if c == ',' {
            let next = bytes[i + 1..].iter().find(|c| !c.is_whitespace());
            if !matches!(next, Some('}' | ']')) {
                cleaned.push(c);
            }
        } else {
            cleaned.push(c);
        }
        i += 1;
    }
    cleaned
}

/// The module path in a go.mod's `module` directive.
fn go_module_path(src: &str) -> Option<String> {
    src.lines().find_map(|line| {
        let line = line.split("//").next()?.trim();
        let path = line.strip_prefix("module")?.trim();
        let path = path.trim_matches('"');
        (!path.is_empty()).then(|| path.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_module_directive() {
        let src = "// comment\nmodule example.com/m // trailing\n\ngo 1.22\n";
        assert_eq!(go_module_path(src).as_deref(), Some("example.com/m"));
        assert_eq!(go_module_path("module \"x/y\"\n").as_deref(), Some("x/y"));
        assert_eq!(go_module_path("go 1.22\n"), None);
    }

    #[test]
    fn jsonc() {
        let src = r#"{
            // comment
            "a": "x // not a comment", /* block */
            "b": [1, 2,],
            "c": "q\"/*",
        }"#;
        let json: Json = serde_json::from_str(&strip_jsonc(src)).unwrap();
        assert_eq!(json["a"], "x // not a comment");
        assert_eq!(json["b"], serde_json::json!([1, 2]));
        assert_eq!(json["c"], "q\"/*");
    }
}
