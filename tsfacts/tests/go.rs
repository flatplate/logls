//! Go to definition / find references on the Go module in testdata/go.
//! Positions are "the n-th occurrence of `needle` in a file", as in nav.rs.

use std::path::{Path, PathBuf};

use tsfacts::nav::{Answers, Eval, Location, Query, ask as nav_ask};
use tslog::Database;

fn root() -> PathBuf {
    std::path::absolute(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/go")).unwrap()
}

fn path(file: &str) -> String {
    root().join(file).to_string_lossy().into_owned()
}

fn source(file: &str) -> String {
    std::fs::read_to_string(root().join(file)).unwrap()
}

fn facts() -> Database {
    tsfacts::load(&[&root()]).unwrap().1
}

fn offset(file: &str, needle: &str, nth: usize) -> usize {
    let src = source(file);
    let found: Vec<usize> = src.match_indices(needle).map(|(i, _)| i).collect();
    *found
        .get(nth)
        .unwrap_or_else(|| panic!("{needle:?} #{nth} not in {file}"))
}

fn location(file: &str, needle: &str, nth: usize) -> Location {
    let at = offset(file, needle, nth);
    let src = source(file);
    let before = &src[..at];
    Location {
        path: path(file),
        line: before.matches('\n').count(),
        col: at - before.rfind('\n').map_or(0, |i| i + 1),
    }
}

/// Answers under magic sets, checked against full evaluation.
fn ask(file: &str, needle: &str, nth: usize) -> Answers {
    let at = offset(file, needle, nth);
    let demand = nav_ask(facts(), &path(file), at, Query::Both, Eval::Demand)
        .unwrap()
        .0;
    let everything = nav_ask(facts(), &path(file), at, Query::Both, Eval::Full)
        .unwrap()
        .0;
    assert_eq!(
        demand.definitions, everything.definitions,
        "definitions of {needle:?} #{nth}"
    );
    assert_eq!(
        demand.references, everything.references,
        "references of {needle:?} #{nth}"
    );
    demand
}

/// Occurrence `nth` of `needle` in `file` goes to occurrence `def_nth` of
/// `def` in `def_file`.
fn assert_def(file: &str, needle: &str, nth: usize, def_file: &str, def: &str, def_nth: usize) {
    assert_eq!(
        ask(file, needle, nth).definitions,
        vec![location(def_file, def, def_nth)],
        "definition of {needle:?} #{nth} in {file}"
    );
}

/// The references of occurrence `nth` of `needle`, as (file, line) pairs.
fn refs(file: &str, needle: &str, nth: usize) -> Vec<(String, usize)> {
    let prefix = format!("{}/", root().display());
    ask(file, needle, nth)
        .references
        .into_iter()
        .map(|l| (l.path.strip_prefix(&prefix).unwrap().to_owned(), l.line + 1))
        .collect()
}

fn lines(expected: &[(&str, usize)]) -> Vec<(String, usize)> {
    expected.iter().map(|(f, l)| (f.to_string(), *l)).collect()
}

#[test]
fn package_names_across_files_and_packages() {
    // same package, other file
    assert_def(
        "store/count.go",
        "helper()",
        0,
        "store/count.go",
        "helper",
        1,
    );
    assert_def("store/count.go", "Max", 0, "store/store.go", "Max", 1);
    // through an import, plain and aliased
    assert_def(
        "main.go",
        "store.New",
        0,
        "main.go",
        "\"example.com/shop/store\"",
        0,
    );
    assert_def("main.go", "New()", 0, "store/store.go", "New() *Store", 0);
    assert_def("main.go", "shop.New", 0, "main.go", "shop \"", 0);
    assert_def("main.go", "New()", 1, "store/store.go", "New() *Store", 0);
    assert_def("main.go", "Max)", 0, "store/store.go", "Max", 1);
    // qualified types
    assert_def("main.go", "Store\n", 0, "store/store.go", "Store struct", 0);
    assert_def("main.go", "Repo =", 0, "store/store.go", "Repo", 0);
    // the package name goes to its import; its members, to the standard
    // library's source when Go is installed (extracted as a dependency)
    assert_def("main.go", "fmt.", 0, "main.go", "\"fmt\"", 0);
    let println = ask("main.go", "Println", 0).definitions;
    assert!(
        println.is_empty() || println.iter().all(|l| l.path.ends_with("/fmt/print.go")),
        "{println:?}"
    );
}

#[test]
fn locals_respect_scopes_and_declaration_order() {
    // `x := 2` in a block shadows `x := 1` there and nowhere else
    assert_def("main.go", "x)", 0, "main.go", "x := 2", 0);
    assert_def("main.go", "x)", 1, "main.go", "x := 1", 0);
    assert_eq!(
        refs("main.go", "x := 1", 0),
        lines(&[("main.go", 25), ("main.go", 30)])
    );
    // `item, err = ...` assigns the variables `item, err := ...` declared
    assert_def("main.go", "err =", 0, "main.go", "err :=", 0);
    assert_eq!(
        refs("main.go", "err :=", 0),
        lines(&[
            ("main.go", 18),
            ("main.go", 19),
            ("main.go", 20),
            ("main.go", 23)
        ])
    );
    // range variables, a type switch alias, type parameters
    assert_def("store/store.go", "it.ID", 0, "store/store.go", "it :=", 0);
    assert_def("edge/edge.go", "t\n\t}", 0, "edge/edge.go", "t :=", 0);
    assert_def("edge/edge.go", "V\n", 0, "edge/edge.go", "V any", 0);
    assert_def("edge/edge.go", "xs[0]", 0, "edge/edge.go", "xs []T", 0);
    // an interface method's parameter is its own declaration
    assert_def(
        "store/store.go",
        "id string) (*Item, error)\n}",
        0,
        "store/store.go",
        "id string) (*Item, error)\n}",
        0,
    );
}

#[test]
fn members_through_declared_types() {
    // receiver, field of a field, results of calls, slices and maps
    assert_def(
        "store/count.go",
        "items)",
        0,
        "store/store.go",
        "items []Item",
        0,
    );
    assert_def(
        "main.go",
        "Find(\"x\")",
        0,
        "store/store.go",
        "Find(id string) (*Item",
        1,
    );
    assert_def("main.go", "Owner.", 0, "store/store.go", "Owner *Owner", 0);
    assert_def("main.go", "Email,", 0, "store/store.go", "Email", 0);
    assert_def("main.go", "ID,", 0, "store/store.go", "ID ", 0);
    assert_def("main.go", "inner.Count", 0, "main.go", "inner", 0);
    assert_def("main.go", "Count()", 0, "store/count.go", "Count", 0);
    assert_def("edge/edge.go", "ID] ", 0, "store/store.go", "ID ", 0);
    assert_def("edge/edge.go", "Email = ", 0, "store/store.go", "Email", 0);
    assert_def("edge/edge.go", "Count()", 0, "store/count.go", "Count", 0);
    // a declared interface type wins over the value assigned
    assert_def(
        "main.go",
        "Find(\"z\")",
        0,
        "store/store.go",
        "Find(id string) (*Item",
        0,
    );
    // methods promoted from an embedded field
    assert_def("main.go", "Hello()", 0, "store/store.go", "Hello", 0);
    // generic types
    assert_def("edge/edge.go", "Key\n", 0, "edge/edge.go", "Key K", 0);
}

#[test]
fn struct_literal_keys() {
    assert_def(
        "store/store.go",
        "limit: Max",
        0,
        "store/store.go",
        "limit",
        0,
    );
    assert_def("main.go", "inner: shop", 0, "main.go", "inner", 0);
    // nested literals take their element type
    assert_def("edge/edge.go", "ID: \"a\"", 0, "store/store.go", "ID ", 0);
    assert_def(
        "edge/edge.go",
        "Owner: &",
        0,
        "store/store.go",
        "Owner *Owner",
        0,
    );
    assert_def(
        "edge/edge.go",
        "Email: \"e\"",
        0,
        "store/store.go",
        "Email",
        0,
    );
    // the value next to a key is an ordinary expression
    assert_def("store/store.go", "Max}", 0, "store/store.go", "Max", 1);
}

#[test]
fn references_across_packages() {
    assert_eq!(
        refs("store/store.go", "Find(id string) (*Item", 1),
        lines(&[("main.go", 18), ("main.go", 23), ("store/store.go", 37)])
    );
    assert_eq!(
        refs("store/store.go", "ID ", 0),
        lines(&[
            ("edge/edge.go", 23),
            ("edge/edge.go", 26),
            ("main.go", 34),
            ("main.go", 36),
            ("store/store.go", 15),
            ("store/store.go", 39),
        ])
    );
    assert_eq!(
        refs("store/store.go", "New() *Store", 0),
        lines(&[("main.go", 17), ("main.go", 33), ("store/store.go", 33)])
    );
    // an import path: the uses of the package it binds, in its own file
    assert_eq!(
        refs("edge/edge.go", "\"example.com", 0),
        lines(&[
            ("edge/edge.go", 3),
            ("edge/edge.go", 22),
            ("edge/edge.go", 23),
            ("edge/edge.go", 23),
            ("edge/edge.go", 24),
            ("edge/edge.go", 31),
        ])
    );
}
