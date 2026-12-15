use tsfacts::Extractor;
use tslog::{Atom, Const, Database, Program, Term};

fn extract(files: &[(&str, &str)]) -> (Database, Extractor) {
    let mut db = Database::new();
    let mut extractor = Extractor::new();
    for (path, src) in files {
        extractor.add_source(path, src, &mut db).unwrap();
    }
    extractor.finish(&mut db).unwrap();
    (db, extractor)
}

#[test]
fn tree_shape_and_fields() {
    let (db, _) = extract(&[("a.ts", "const x = 1;")]);
    let program = Program::parse(
        "decl(Kind, Name, Value) :-
            node(L, lexical_declaration, _), field(L, kind, K), text(K, Kind),
            child(L, _, D), field(D, name, N), text(N, Name),
            field(D, value, V), text(V, Value).",
    )
    .unwrap();
    let db = program.evaluate_on(db).unwrap();
    assert_eq!(
        db.tuples("decl"),
        vec![vec![Const::from("const"), "x".into(), "1".into()]]
    );
    // program, lexical_declaration, const, variable_declarator, identifier, number
    assert_eq!(db.len("node"), 6);
    // the identifier `x`: bytes 6..7, line 0, column 6
    assert!(db.contains("span", &[4.into(), 6.into(), 7.into()]));
    assert!(db.contains("loc", &[4.into(), 0.into(), 6.into()]));
}

#[test]
fn tsx_and_ids_unique_across_files() {
    let (db, extractor) = extract(&[
        ("a.ts", "let a = 1;"),
        ("b.tsx", "const el = <div>{a}</div>;"),
    ]);
    assert_eq!(extractor.stats.files_with_errors, 0);
    assert_eq!(db.len("node"), extractor.stats.nodes);
    let jsx = db.query(&Atom::new(
        "node",
        [Term::Wildcard, Term::sym("jsx_element"), Term::int(1)],
    ));
    assert_eq!(jsx.len(), 1);
}

#[test]
fn resolves_relative_modules() {
    let (db, extractor) = extract(&[
        (
            "/p/src/a.ts",
            r#"import { b } from "./lib/b.js"; import x from "react"; export * from "../c";"#,
        ),
        ("/p/src/lib/b.ts", "export const b = 1;"),
        ("/p/c/index.ts", ""),
    ]);
    assert_eq!(extractor.stats.module_specifiers, 3);
    assert_eq!(extractor.stats.resolved_specifiers, 2);
    let targets: Vec<Const> = db
        .tuples("resolves_module")
        .into_iter()
        .map(|t| t[1].clone())
        .collect();
    assert_eq!(targets, vec![Const::Int(1), Const::Int(2)]);
}

#[test]
fn starter_rules_run() {
    let (db, _) = extract(&[("sample.ts", include_str!("../testdata/sample.ts"))]);
    let program = Program::parse(include_str!("../rules/basics.dl")).unwrap();
    let db = program.evaluate_on(db).unwrap();
    let names: Vec<Const> = db
        .tuples("declaration")
        .into_iter()
        .map(|t| t[2].clone())
        .collect();
    for expected in [
        "greet",
        "greeting",
        "name",
        "Counter",
        "increment",
        "readFile",
    ] {
        assert!(
            names.contains(&expected.into()),
            "missing declaration {expected}"
        );
    }
    assert!(db.contains("calls", &["greet".into(), "sample.ts".into(), 13.into()]));
}
