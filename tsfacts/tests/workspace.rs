//! Cross-package navigation on testdata/workspace: a package `@acme/lib`
//! whose entry point is a barrel of re-exports, and an app that imports it by
//! package name, by subpath, through tsconfig `paths` and `baseUrl` (set in a
//! config that extends another), and relatively with a `.js` extension.

use std::path::{Path, PathBuf};

use tsfacts::nav::{Location, Navigator, Query};
use tsfacts::{Extractor, find_configs, find_sources};
use tslog::Database;

fn root() -> PathBuf {
    std::path::absolute(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/workspace")).unwrap()
}

fn navigator() -> Navigator {
    let mut db = Database::new();
    let mut extractor = Extractor::new();
    for file in find_sources(&root()).unwrap() {
        extractor.add_file(&file, &mut db).unwrap();
    }
    for config in find_configs(&root()).unwrap() {
        extractor.add_config(&config, &mut db).unwrap();
    }
    extractor.finish(&mut db).unwrap();
    // `express` is not in the workspace.
    assert_eq!(
        (
            extractor.stats.resolved_specifiers,
            extractor.stats.module_specifiers
        ),
        (7, 8)
    );
    Navigator::new(db).unwrap()
}

fn path(rel: &str) -> String {
    root().join(rel).to_string_lossy().into_owned()
}

/// Byte offset of 0-based `line` and `col` in workspace file `rel`.
fn offset(rel: &str, line: usize, col: usize) -> usize {
    let src = std::fs::read_to_string(root().join(rel)).unwrap();
    tsfacts::nav::offset_of(&src, line, col).unwrap()
}

fn at(rel: &str, line: usize, col: usize) -> Location {
    Location {
        path: path(rel),
        line,
        col,
    }
}

const MAIN: &str = "packages/app/src/main.ts";
const HELPER: &str = "packages/lib/src/util/helper.ts";
const THING: &str = "packages/app/src/sub/thing.ts";

#[test]
fn definitions_cross_packages_and_barrels() {
    let mut nav = navigator();
    let mut def = |line, col| {
        nav.ask(&path(MAIN), offset(MAIN, line, col), Query::Definitions)
            .unwrap()
            .definitions
    };
    // helper(more): package entry dist/index.js -> src/index.ts -> export { helper } from
    assert_eq!(def(6, 0), [at(HELPER, 0, 16)]);
    // more: through `export * from`
    assert_eq!(def(6, 7), [at("packages/lib/src/util/more.ts", 0, 13)]);
    // h2: a package subpath
    assert_eq!(def(6, 14), [at(HELPER, 0, 16)]);
    // Thing (`@/sub/thing`), T2 (`sub/thing` under baseUrl), T3 (`./sub/thing.js`)
    for col in [25, 38, 48] {
        assert_eq!(def(6, col), [at(THING, 0, 13)], "column {col}");
    }
}

#[test]
fn references_cross_packages_and_barrels() {
    let mut nav = navigator();
    let mut refs = nav
        .ask(&path(HELPER), offset(HELPER, 0, 16), Query::References)
        .unwrap()
        .references;
    refs.sort();
    let mut expected = vec![
        at(HELPER, 0, 16),
        at("packages/lib/src/index.ts", 0, 9), // export { helper } from
        at(MAIN, 0, 9),                        // import { helper, ... }
        at(MAIN, 1, 19),                       // `h2` in `helper as h2`
        at(MAIN, 6, 0),
        at(MAIN, 6, 14),
    ];
    expected.sort();
    assert_eq!(refs, expected);
}
