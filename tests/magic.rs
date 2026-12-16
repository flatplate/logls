//! Magic sets must give the same answers to every query as full evaluation,
//! while deriving less.

use tslog::{Atom, Const, Database, Program, Value};

/// Answers to each query, under full evaluation and after the rewrite.
/// Per query, its answers.
type Answers = Vec<Vec<Vec<Const>>>;

fn both(src: &str) -> (Answers, Answers, Database) {
    let program = Program::parse(src).unwrap();
    let answers =
        |db: &Database| -> Answers { program.queries.iter().map(|q| db.query(q)).collect() };
    let full = program.evaluate().unwrap();
    let magic = program.magic().unwrap().evaluate().unwrap();
    (answers(&full), answers(&magic), magic)
}

fn assert_same(src: &str) -> Database {
    let (full, magic, db) = both(src);
    assert_eq!(full, magic, "magic sets changed the answers of:\n{src}");
    db
}

fn chain(n: usize) -> String {
    (0..n).map(|i| format!("edge({i}, {}).\n", i + 1)).collect()
}

#[test]
fn bound_query_only_explores_what_it_reaches() {
    let mut src = chain(200);
    src += "path(X, Y) :- edge(X, Y).\npath(X, Z) :- path(X, Y), edge(Y, Z).\n?- path(150, Y).\n";
    let db = assert_same(&src);
    // Only paths from 150 are derived: 50 of them, not 20,100.
    assert_eq!(db.len("path$bf"), 50);
    assert_eq!(db.len("path"), 50);
}

#[test]
fn transitive_closure_variants() {
    // Random graphs, each recursion shape, each binding pattern.
    let mut seed = 0x2545F4914F6CDD1Du64;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let shapes = [
        "path(X, Z) :- path(X, Y), edge(Y, Z).",
        "path(X, Z) :- edge(X, Y), path(Y, Z).",
        "path(X, Z) :- path(X, Y), path(Y, Z).",
    ];
    for shape in shapes {
        for _ in 0..5 {
            let mut src = String::new();
            for _ in 0..40 {
                src += &format!("edge({}, {}).\n", next(25), next(25));
            }
            src += "path(X, Y) :- edge(X, Y).\n";
            src += shape;
            let (a, b) = (next(25), next(25));
            src += &format!(
                "\n?- path({a}, Y).\n?- path(X, {b}).\n?- path({a}, {b}).\n?- path(X, Y).\n"
            );
            assert_same(&src);
        }
    }
}

#[test]
fn same_generation() {
    assert_same(
        r#"
        parent(b, a). parent(c, a). parent(d, b). parent(e, b). parent(f, c). parent(g, f).
        person(X) :- parent(X, _).
        person(X) :- parent(_, X).
        sg(X, X) :- person(X).
        sg(X, Y) :- parent(X, P), sg(P, Q), parent(Y, Q).
        ?- sg(d, Y).
        ?- sg(X, g).
        "#,
    );
}

#[test]
fn stratified_negation_is_demanded_too() {
    let db = assert_same(
        r#"
        edge(a, b). edge(b, c). edge(c, a). edge(c, d). edge(x, y).
        path(X, Y) :- edge(X, Y).
        path(X, Z) :- path(X, Y), edge(Y, Z).
        node(X) :- edge(X, _).
        node(Y) :- edge(_, Y).
        unreachable(X, Y) :- node(X), node(Y), !path(X, Y).
        ?- unreachable(d, Y).
        ?- unreachable(a, Y).
        "#,
    );
    // `path` is asked only about the pairs `unreachable` checks.
    assert!(db.len("path$bb") > 0);
}

#[test]
fn negation_inside_the_demand() {
    // Walking up until a scope: the demand for `is_scope(P)` comes from `up`
    // itself, which negates it, so the rewritten program has negation inside
    // a cycle. Levels keep it sound. The tree is stored data, as extracted
    // facts are (over facts in the program, `is_scope` would be computed in
    // full: it is no bigger than the program).
    let rules = r#"
        is_scope(N) :- kind(N, scope).
        up(N, P) :- parent(N, P).
        up(N, A) :- up(N, P), !is_scope(P), parent(P, A).
        scope_of(N, S) :- up(N, S), is_scope(S).
        ?- scope_of(4, S).
        ?- scope_of(5, S).
    "#;
    let tree = || {
        let mut db = Database::new();
        let parent = db.relation("parent", 2).unwrap();
        for (c, p) in [(1, 0), (2, 1), (3, 2), (4, 3), (5, 0)] {
            db.insert(parent, &[Value::Int(c), Value::Int(p)]);
        }
        let kind = db.relation("kind", 2).unwrap();
        for (n, k) in [
            (0, "scope"),
            (1, "other"),
            (2, "scope"),
            (3, "other"),
            (4, "other"),
            (5, "other"),
        ] {
            let k = db.sym(k);
            db.insert(kind, &[Value::Int(n), k]);
        }
        db
    };
    let program = Program::parse(rules).unwrap();
    let full = program.evaluate_on(tree()).unwrap();
    let magic = program.magic().unwrap().evaluate_on(tree()).unwrap();
    for q in &program.queries {
        assert_eq!(full.query(q), magic.query(q));
    }
    // Only the nodes walked through are checked.
    assert_eq!(magic.len("is_scope$b"), 2);
    assert!(program
        .magic()
        .unwrap()
        .program
        .evaluate_on(tree())
        .is_err());
}

#[test]
fn negation_of_a_predicate_that_needs_the_negating_rule() {
    // `reach` negates `blocked`, and the demand for `blocked` depends on
    // `reach`; `blocked` itself walks a chain whose results arrive over several
    // rounds, so a negation checked too early would let `reach` through.
    let mut src = chain(30);
    src += r#"
        wall(20).
        down(X, Y) :- edge(Y, X).
        below(X, Y) :- down(X, Y).
        below(X, Z) :- below(X, Y), down(Y, Z).
        blocked(X) :- below(X, W), wall(W).
        reach(0).
        reach(Y) :- reach(X), edge(X, Y), !blocked(Y).
        ?- reach(X).
        ?- reach(25).
    "#;
    let db = assert_same(&src);
    assert_eq!(db.len("reach"), 21);
}

#[test]
fn facts_of_derived_predicates() {
    // Program facts and database facts for a predicate that also has rules.
    let mut program = Program::parse(
        r#"
        reach(a).
        reach(Y) :- reach(X), edge(X, Y).
        ?- reach(X).
        ?- reach(e).
        "#,
    )
    .unwrap();
    let mut db = Database::new();
    let edge = db.relation("edge", 2).unwrap();
    let reach = db.relation("reach", 1).unwrap();
    for (x, y) in [("a", "b"), ("b", "c"), ("d", "e"), ("x", "y")] {
        let (x, y) = (db.sym(x), db.sym(y));
        db.insert(edge, &[x, y]);
    }
    let d = db.sym("d");
    db.insert(reach, &[d]);

    let magic = program.magic().unwrap();
    let answers =
        |db: &Database, p: &Program| -> Answers { p.queries.iter().map(|q| db.query(q)).collect() };
    let full = program.evaluate_on(clone_facts(&db)).unwrap();
    let demanded = magic.evaluate_on(db).unwrap();
    assert!(demanded.len("reach") > 0);
    assert_eq!(answers(&full, &program), answers(&demanded, &program));
    assert_eq!(
        demanded
            .query(&Atom::new("reach", [tslog::Term::sym("e")]))
            .len(),
        1
    );
    program.queries.clear();
}

/// Databases are not `Clone`: rebuild one with the same facts.
fn clone_facts(db: &Database) -> Database {
    let mut copy = Database::new();
    for pred in db.predicates() {
        let tuples = db.tuples(pred);
        let arity = tuples.first().map_or(0, Vec::len);
        let rel = copy.relation(pred, arity).unwrap();
        for t in tuples {
            let row: Vec<_> = t
                .iter()
                .map(|c| match c {
                    Const::Int(i) => tslog::Value::Int(*i),
                    Const::Sym(s) => copy.sym(s),
                })
                .collect();
            copy.insert(rel, &row);
        }
    }
    copy
}

#[test]
fn rejects_what_full_evaluation_rejects() {
    let unstrat = Program::parse("p(X) :- q(X), !p(X). q(1). ?- p(X).").unwrap();
    assert!(matches!(
        unstrat.magic(),
        Err(tslog::Error::Unstratifiable { .. })
    ));
    let unsafe_rule = Program::parse("p(X, Y) :- q(X). q(1). ?- p(X, Y).").unwrap();
    assert!(matches!(
        unsafe_rule.magic(),
        Err(tslog::Error::Unsafe { .. })
    ));
}

#[test]
fn comparisons_and_constants() {
    assert_same(
        r#"
        n(1). n(2). n(3). n(4). n(5).
        lt(X, Y) :- n(X), n(Y), X < Y.
        between(X, Lo, Hi) :- lt(Lo, X), lt(X, Hi).
        tag(X, small) :- n(X), X <= 2.
        tag(X, big) :- n(X), X > 2.
        ?- between(X, 1, 5).
        ?- tag(3, T).
        ?- tag(X, small).
        "#,
    );
}
