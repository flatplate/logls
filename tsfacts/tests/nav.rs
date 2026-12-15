//! Go to definition / find references on the fixtures in testdata/nav.
//! Positions are given as "the n-th occurrence of `needle`" so the tests read
//! like the code they check.

use tsfacts::Extractor;
use tsfacts::nav::{Answers, Eval, Location, Query, ask as nav_ask};
use tslog::Database;

const LIB: &str = include_str!("../testdata/nav/lib.ts");
const MAIN: &str = include_str!("../testdata/nav/main.ts");
const MODELS: &str = include_str!("../testdata/nav/models.ts");
const MEMBERS: &str = include_str!("../testdata/nav/members.ts");
const STORE: &str = include_str!("../testdata/nav/store.ts");
const SETTINGS: &str = include_str!("../testdata/nav/settings.ts");
const ANON: &str = include_str!("../testdata/nav/anon.ts");

fn source(path: &str) -> &'static str {
    match path {
        "lib.ts" => LIB,
        "main.ts" => MAIN,
        "models.ts" => MODELS,
        "members.ts" => MEMBERS,
        "store.ts" => STORE,
        "settings.ts" => SETTINGS,
        "anon.ts" => ANON,
        _ => panic!("unknown fixture {path}"),
    }
}

/// Byte offset of the `nth` (0-based) occurrence of `needle` in `path`.
fn offset(path: &str, needle: &str, nth: usize) -> usize {
    let src = source(path);
    let found: Vec<usize> = src.match_indices(needle).map(|(i, _)| i).collect();
    *found
        .get(nth)
        .unwrap_or_else(|| panic!("{needle:?} #{nth} not in {path}"))
}

/// Fixtures are extracted under `/nav/`, so that their imports resolve.
fn full(path: &str) -> String {
    format!("/nav/{path}")
}

fn location(path: &str, needle: &str, nth: usize) -> Location {
    let at = offset(path, needle, nth);
    let before = &source(path)[..at];
    let line = before.matches('\n').count();
    let col = at - before.rfind('\n').map_or(0, |i| i + 1);
    Location {
        path: full(path),
        line,
        col,
    }
}

fn fixtures() -> Database {
    let mut db = Database::new();
    let mut extractor = Extractor::new();
    extractor.add_source(&full("lib.ts"), LIB, &mut db).unwrap();
    for (path, src) in [
        ("main.ts", MAIN),
        ("models.ts", MODELS),
        ("members.ts", MEMBERS),
        ("store.ts", STORE),
        ("settings.ts", SETTINGS),
        ("anon.ts", ANON),
    ] {
        extractor.add_source(&full(path), src, &mut db).unwrap();
    }
    extractor.finish(&mut db).unwrap();
    db
}

/// Answers under magic sets, checked against full evaluation.
fn ask(path: &str, needle: &str, nth: usize) -> Answers {
    let at = offset(path, needle, nth);
    let demand = nav_ask(fixtures(), &full(path), at, Query::Both, Eval::Demand)
        .unwrap()
        .0;
    let everything = nav_ask(fixtures(), &full(path), at, Query::Both, Eval::Full)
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

/// The cursor at occurrence `nth` of `needle` goes to occurrence `def_nth` of
/// `def` in `def_path`.
fn assert_def(path: &str, needle: &str, nth: usize, def_path: &str, def: &str, def_nth: usize) {
    let answers = ask(path, needle, nth);
    assert_eq!(
        answers.definitions,
        vec![location(def_path, def, def_nth)],
        "definition of {needle:?} #{nth} in {path}"
    );
}

#[test]
fn imports_follow_to_the_exporting_file() {
    assert_def("main.ts", "helper;", 0, "lib.ts", "helper", 0);
    assert_def("main.ts", "helper(total)", 0, "lib.ts", "helper", 0);
    // the import specifier itself also leads to the export
    assert_def("main.ts", "helper", 0, "lib.ts", "helper", 0);
}

#[test]
fn renamed_export_and_import() {
    // `renamed as r` -> `export { internal as renamed }` -> `const internal`
    assert_def("main.ts", "r;", 1, "lib.ts", "internal", 0); // `+ r;` (#0 is `helper;`)
}

#[test]
fn types_resolve_in_the_type_meaning() {
    assert_def("main.ts", "Shape,", 1, "lib.ts", "Shape", 0);
    assert_def("main.ts", "Shape;", 0, "lib.ts", "Shape", 0);
    assert_def("main.ts", "T;", 0, "main.ts", "T>", 0);
}

#[test]
fn shadowing_picks_the_nearest_scope() {
    // inner `let total` in the if-block
    assert_def("main.ts", "total;", 0, "main.ts", "total = a", 0);
    // the parameter, from the function body
    assert_def("main.ts", "total > 0", 0, "main.ts", "total: number", 0);
    assert_def("main.ts", "total) +", 0, "main.ts", "total: number", 0);
    // module-level `let total`, from the top level
    assert_def("main.ts", "total = compute", 0, "main.ts", "total = 0", 0);
    assert_def("main.ts", "total) + later", 0, "main.ts", "total = 0", 0);
}

#[test]
fn hoisting_and_other_binders() {
    assert_def("main.ts", "hoisted;", 0, "main.ts", "hoisted =", 0); // var
    assert_def("main.ts", "later()", 0, "main.ts", "later()", 1); // function declared below
    assert_def("main.ts", "c;", 0, "main.ts", "c]", 0); // destructuring
    assert_def("main.ts", "a + c", 0, "main.ts", "a, b", 0);
    assert_def("main.ts", "item;", 0, "main.ts", "item of", 0); // for-of
    assert_def("main.ts", "err;", 0, "main.ts", "err)", 0); // catch
    assert_def("main.ts", "y + 1", 0, "main.ts", "y:", 0); // arrow parameter
    assert_def("main.ts", "z;", 0, "main.ts", "z =>", 0); // arrow without parens
}

#[test]
fn find_references_across_files() {
    let mut refs = ask("lib.ts", "helper", 0).references;
    refs.sort();
    let mut expected = vec![
        location("lib.ts", "helper", 0),
        location("main.ts", "helper", 0),
        location("main.ts", "helper;", 0),
        location("main.ts", "helper(total)", 0),
    ];
    expected.sort();
    assert_eq!(refs, expected);

    let refs = ask("main.ts", "total = 0", 0).references;
    assert_eq!(refs.len(), 3, "{refs:?}");
}

#[test]
fn member_declarations_are_their_own_definition() {
    assert_def("lib.ts", "area", 0, "lib.ts", "area", 0);
    assert_def("models.ts", "email", 0, "models.ts", "email", 0);
}

#[test]
fn members_through_declared_types() {
    let m = "members.ts";
    // constructor parameter properties, private or readonly
    assert_def(m, "repo.find", 0, m, "repo:", 0);
    assert_def(m, "backup.items", 0, m, "backup:", 0);
    // annotated parameter -> interface, inherited from the interface it extends
    assert_def(m, "name)", 0, "models.ts", "name:", 0);
    // return type of a method, then a property whose type is a union naming an alias
    assert_def(m, "find(pet", 0, "models.ts", "find(", 0);
    assert_def(m, "owner;", 0, "models.ts", "owner:", 0);
    assert_def(m, "email;", 0, "models.ts", "email:", 0);
    assert_def(m, "repo;", 0, "models.ts", "repo:", 0); // `??`
    assert_def(m, "items;", 0, "models.ts", "items:", 0);
    // `as`, `!`, `await` of a Promise<T>
    assert_def(m, "legs;", 0, "models.ts", "legs:", 0);
    assert_def(m, "speak()", 0, "models.ts", "speak()", 0);
    assert_def(m, "load()", 0, "models.ts", "load()", 0);
    assert_def(m, "id;", 0, "models.ts", "id =", 0);
    // enum member, `new`, a function's return type
    assert_def(m, "High;", 0, "models.ts", "High", 0);
    assert_def(m, "run;", 0, m, "run(", 0);
    assert_def(m, "find;", 0, "models.ts", "find(", 0);
}

#[test]
fn default_exports() {
    let m = "members.ts";
    // `export default class Store`
    assert_def(m, "Store()", 0, "store.ts", "Store", 0);
    assert_def(m, "Store from", 0, "store.ts", "Store", 0);
    // `export default settings` -> the `const settings`
    assert_def(m, "settings from", 0, "settings.ts", "settings =", 0);
    // `{ default as Renamed }`, and a re-export
    assert_def(m, "Renamed;", 0, "store.ts", "Store", 0);
    assert_def(
        m,
        "default as Reexported",
        0,
        "settings.ts",
        "settings =",
        0,
    );
    // `export default <expression>`: the expression is the definition
    assert_def(m, "anon from", 0, "anon.ts", "new (", 0);
    // and members through all of them
    assert_def(m, "save;", 0, "store.ts", "save()", 0);
    assert_def(m, "save;", 1, "store.ts", "save()", 0);
    assert_def(m, "flush;", 0, "anon.ts", "flush()", 0);

    let mut refs = ask("store.ts", "Store", 0).references;
    refs.sort();
    let mut expected = vec![
        location("store.ts", "Store", 0),
        location("settings.ts", "Store", 0), // import
        location("settings.ts", "Store()", 0),
        location(m, "Store from", 0),
        location(m, "Renamed }", 0),
        location(m, "Renamed;", 0),
        location(m, "Store()", 0),
    ];
    expected.sort();
    assert_eq!(refs, expected);
}

#[test]
fn namespace_imports() {
    let m = "members.ts";
    assert_def(m, "makeRepo()", 0, "models.ts", "makeRepo()", 0);
    assert_def(m, "find;", 1, "models.ts", "find(", 0);
    assert_def(m, "owner;", 1, "models.ts", "owner:", 0);
}

#[test]
fn members_follow_extends_and_overrides() {
    let m = "members.ts";
    assert_def(m, "base();", 0, "models.ts", "base()", 0);
    // the override in Service, not Base.shared
    assert_def(m, "shared();", 0, m, "shared() {", 0);
    // `super.shared()` skips it
    assert_def(m, "shared() +", 0, "models.ts", "shared()", 0);
}

#[test]
fn plain_parameters_are_not_members() {
    assert!(ask("members.ts", "plain;", 0).definitions.is_empty());
}

#[test]
fn references_of_a_method() {
    let mut refs = ask("models.ts", "find(", 0).references;
    refs.sort();
    let mut expected = vec![
        location("models.ts", "find(", 0),
        location("models.ts", "find('x')", 0),
        location("members.ts", "find(pet", 0),
        location("members.ts", "find;", 0),
        location("members.ts", "find;", 1),
    ];
    expected.sort();
    assert_eq!(refs, expected);
}

#[test]
fn navigator_answers_many_queries_on_one_database() {
    let mut navigator = tsfacts::nav::Navigator::new(fixtures()).unwrap();
    let positions = [
        ("main.ts", "helper", 1),
        ("lib.ts", "helper", 0),
        ("main.ts", "r;", 1),
        ("main.ts", "a + c", 0),
        ("main.ts", "helper", 1),
    ];
    for round in 0..2 {
        for &(path, needle, nth) in &positions {
            let at = offset(path, needle, nth);
            let fresh = nav_ask(fixtures(), &full(path), at, Query::Both, Eval::Demand)
                .unwrap()
                .0;
            let reused = navigator.ask(&full(path), at, Query::Both).unwrap();
            assert_eq!(
                fresh.definitions, reused.definitions,
                "{needle:?} round {round}"
            );
            assert_eq!(
                fresh.references, reused.references,
                "{needle:?} round {round}"
            );
        }
    }
    // Each query's cursor fact is rolled back.
    assert_eq!(navigator.database().len("cursor"), 0);
}
