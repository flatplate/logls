//! A database saved and opened again (memory-mapped) answers like one built
//! in memory, also with facts added on top, rolled back, and saved again.

use tslog::{Database, Program};

const RULES: &str = "
    path(X, Y) :- edge(X, Y).
    path(X, Z) :- path(X, Y), edge(Y, Z).
    node(X) :- edge(X, _).
    node(Y) :- edge(_, Y).
    label(X, L) :- node(X), name(X, L).
    unreachable(X, Y) :- node(X), node(Y), !path(X, Y).
    same_name(X, Y) :- name(X, L), name(Y, L), X != Y.
";

fn edges() -> Vec<(i64, i64)> {
    let mut seed = 11u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % 40) as i64
    };
    (0..120).map(|_| (next(), next())).collect()
}

fn add(db: &mut Database, edges: &[(i64, i64)]) {
    let edge = db.relation("edge", 2).unwrap();
    let name = db.relation("name", 2).unwrap();
    for &(a, b) in edges {
        db.insert(edge, &[a.into(), b.into()]);
        let label = db.sym(&format!("n{}", a % 9));
        db.insert(name, &[a.into(), label]);
    }
}

fn answers(db: &Database) -> Vec<Vec<Vec<tslog::Const>>> {
    [
        "path",
        "node",
        "label",
        "unreachable",
        "same_name",
        "edge",
        "name",
    ]
    .iter()
    .map(|p| db.tuples(p))
    .collect()
}

#[test]
fn saved_database_answers_like_memory() {
    let rules = Program::parse(RULES).unwrap();
    let all = edges();
    let (old, new) = all.split_at(70);

    let mut expected = Database::new();
    add(&mut expected, &all);
    let expected = answers(&rules.evaluate_on(expected).unwrap());

    let dir = std::env::temp_dir().join(format!("tslog-store-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("facts.db");

    // Save the old base facts, with the indexes an evaluation built (it is
    // rolled back: derived facts are not saved, they would go stale under
    // negation when facts are added).
    let mut db = Database::new();
    add(&mut db, old);
    let edb = db.checkpoint();
    let mut db = rules.evaluate_on(db).unwrap();
    let before = answers(&db);
    db.rollback(&edb);
    db.save(&file, b"hello").unwrap();
    let saved = answers(&db);
    drop(db);

    let (db, note) = Database::open(&file).unwrap();
    assert_eq!(note, b"hello");
    assert_eq!(answers(&db), saved);
    let base = db.checkpoint();
    let mut db = rules.evaluate_on(db).unwrap();
    assert_eq!(answers(&db), before);
    db.rollback(&base);

    // New facts on top, evaluated again; then rolled back to the file.
    add(&mut db, new);
    let mut db = rules.evaluate_on(db).unwrap();
    assert_eq!(answers(&db), expected);
    db.rollback(&base);
    assert_eq!(answers(&db), saved);
    let mut db = rules.evaluate_on(db).unwrap();
    assert_eq!(answers(&db), before, "evaluating again after a rollback");
    db.rollback(&base);

    // Saving an opened database with additions merges both parts.
    add(&mut db, new);
    db.save(&file, b"again").unwrap();
    drop(db);
    let (db, note) = Database::open(&file).unwrap();
    assert_eq!(note, b"again");
    let db = rules.evaluate_on(db).unwrap();
    assert_eq!(answers(&db), expected);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn corrupt_files_are_rejected() {
    let dir = std::env::temp_dir().join(format!("tslog-corrupt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("facts.db");
    std::fs::write(&file, b"not a database at all, just some bytes....").unwrap();
    assert!(Database::open(&file).is_err());

    let mut db = Database::new();
    add(&mut db, &edges());
    db.save(&file, b"").unwrap();
    let bytes = std::fs::read(&file).unwrap();
    std::fs::write(&file, &bytes[..bytes.len() - 20]).unwrap();
    assert!(Database::open(&file).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}
