use std::collections::{BTreeSet, VecDeque};

use tslog::{Atom, Const, Error, Program, Term};

fn eval(src: &str) -> tslog::Database {
    Program::parse(src).unwrap().evaluate().unwrap()
}

fn syms(rows: &[&[&str]]) -> Vec<Vec<Const>> {
    rows.iter()
        .map(|r| r.iter().map(|&s| Const::from(s)).collect())
        .collect()
}

#[test]
fn transitive_closure() {
    let db = eval(
        "edge(a, b). edge(b, c). edge(c, d).
         path(X, Y) :- edge(X, Y).
         path(X, Z) :- path(X, Y), edge(Y, Z).",
    );
    assert_eq!(
        db.tuples("path"),
        syms(&[
            &["a", "b"],
            &["a", "c"],
            &["a", "d"],
            &["b", "c"],
            &["b", "d"],
            &["c", "d"]
        ])
    );
}

/// Tiny deterministic PRNG so the test needs no dependencies.
struct Lcg(u64);
impl Lcg {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

fn reachability(n: usize, edges: &[(usize, usize)]) -> BTreeSet<(i64, i64)> {
    let mut adj = vec![Vec::new(); n];
    for &(a, b) in edges {
        adj[a].push(b);
    }
    let mut out = BTreeSet::new();
    for start in 0..n {
        let mut seen = vec![false; n];
        let mut queue: VecDeque<usize> = adj[start].iter().copied().collect();
        while let Some(v) = queue.pop_front() {
            if !std::mem::replace(&mut seen[v], true) {
                out.insert((start as i64, v as i64));
                queue.extend(&adj[v]);
            }
        }
    }
    out
}

#[test]
fn closure_matches_bfs_on_random_graphs() {
    let mut rng = Lcg(7);
    let rule_sets = [
        // left-linear, right-linear, and non-linear recursion
        "path(X, Y) :- edge(X, Y). path(X, Z) :- path(X, Y), edge(Y, Z).",
        "path(X, Y) :- edge(X, Y). path(X, Z) :- edge(X, Y), path(Y, Z).",
        "path(X, Y) :- edge(X, Y). path(X, Z) :- path(X, Y), path(Y, Z).",
    ];
    for trial in 0..20 {
        let n = 2 + rng.below(30) as usize;
        let m = rng.below(3 * n as u64) as usize;
        let edges: Vec<(usize, usize)> = (0..m)
            .map(|_| (rng.below(n as u64) as usize, rng.below(n as u64) as usize))
            .collect();
        let expected = reachability(n, &edges);
        for rules in rule_sets {
            let mut src: String = edges
                .iter()
                .map(|(a, b)| format!("edge({a}, {b}).\n"))
                .collect();
            src.push_str(rules);
            let got: BTreeSet<(i64, i64)> = eval(&src)
                .tuples("path")
                .into_iter()
                .map(|t| match t[..] {
                    [Const::Int(a), Const::Int(b)] => (a, b),
                    _ => panic!("bad tuple {t:?}"),
                })
                .collect();
            assert_eq!(got, expected, "trial {trial}, rules {rules}");
        }
    }
}

#[test]
fn stratified_negation_over_recursive_predicate() {
    let db = eval(
        "edge(a, b). edge(b, c). edge(c, a). edge(c, d).
         node(X) :- edge(X, _). node(Y) :- edge(_, Y).
         path(X, Y) :- edge(X, Y).
         path(X, Z) :- path(X, Y), edge(Y, Z).
         unreachable(X, Y) :- node(X), node(Y), !path(X, Y).
         sink(X) :- node(X), !edge(X, _).",
    );
    assert_eq!(db.len("path"), 12);
    assert_eq!(
        db.tuples("unreachable"),
        syms(&[&["d", "a"], &["d", "b"], &["d", "c"], &["d", "d"]])
    );
    assert_eq!(db.tuples("sink"), syms(&[&["d"]]));
}

#[test]
fn mutual_recursion() {
    let db = eval(
        "succ(0, 1). succ(1, 2). succ(2, 3). succ(3, 4). succ(4, 5).
         even(0).
         odd(Y) :- even(X), succ(X, Y).
         even(Y) :- odd(X), succ(X, Y).",
    );
    let ints = |v: &[i64]| v.iter().map(|&i| vec![Const::Int(i)]).collect::<Vec<_>>();
    assert_eq!(db.tuples("even"), ints(&[0, 2, 4]));
    assert_eq!(db.tuples("odd"), ints(&[1, 3, 5]));
}

#[test]
fn same_generation() {
    let db = eval(
        "parent(a, b). parent(a, c). parent(b, d). parent(c, e).
         person(X) :- parent(X, _). person(X) :- parent(_, X).
         sg(X, X) :- person(X).
         sg(X, Y) :- parent(XP, X), sg(XP, YP), parent(YP, Y).",
    );
    assert!(db.contains("sg", &["d".into(), "e".into()]));
    assert!(db.contains("sg", &["b".into(), "c".into()]));
    assert!(!db.contains("sg", &["b".into(), "e".into()]));
    assert_eq!(db.len("sg"), 5 + 4);
}

#[test]
fn constants_repeated_vars_and_nullary() {
    let db = eval(
        r#"edge(a, a). edge(a, b). edge(b, "New York"). edge(b, b).
           loop(X) :- edge(X, X).
           from_b(Y) :- edge(b, Y).
           tagged(X, yes, 1) :- loop(X).
           rain. wet :- rain. dry :- !rain."#,
    );
    assert_eq!(db.tuples("loop"), syms(&[&["a"], &["b"]]));
    assert_eq!(db.tuples("from_b"), syms(&[&["New York"], &["b"]]));
    assert!(db.contains("tagged", &["a".into(), "yes".into(), 1.into()]));
    assert_eq!(db.len("wet"), 1);
    assert_eq!(db.len("dry"), 0);
}

#[test]
fn query_api() {
    let program = Program::parse(
        "edge(a, b). edge(b, c). edge(c, c).
         path(X, Y) :- edge(X, Y).
         path(X, Z) :- path(X, Y), edge(Y, Z).
         ?- path(a, X).",
    )
    .unwrap();
    let db = program.evaluate().unwrap();
    assert_eq!(
        db.query(&program.queries[0]),
        syms(&[&["a", "b"], &["a", "c"]])
    );
    assert_eq!(
        db.query(&Atom::new("path", [Term::var("X"), Term::var("X")])),
        syms(&[&["c", "c"]])
    );
    assert!(db
        .query(&Atom::new("path", [Term::sym("zzz"), Term::Wildcard]))
        .is_empty());
    assert!(db.query(&Atom::new("nope", [])).is_empty());
}

#[test]
fn rejects_negation_in_a_cycle() {
    let err = Program::parse("q(a). p(X) :- q(X), !r(X). r(X) :- q(X), !p(X).")
        .unwrap()
        .evaluate()
        .unwrap_err();
    assert!(matches!(err, Error::Unstratifiable { .. }), "{err}");
}

#[test]
fn rejects_unsafe_rules() {
    let unsafe_vars = |src: &str| match Program::parse(src).unwrap().evaluate() {
        Err(Error::Unsafe { vars, .. }) => vars,
        other => panic!("expected unsafe error, got {:?}", other.map(|_| ())),
    };
    assert_eq!(unsafe_vars("p(X) :- q(Y)."), vec!["X"]);
    assert_eq!(unsafe_vars("p(X) :- q(X), !r(X, Y)."), vec!["Y"]);
    assert_eq!(unsafe_vars("p(X)."), vec!["X"]);
    assert_eq!(unsafe_vars("p(_) :- q(_)."), vec!["_"]);
}

#[test]
fn rejects_arity_mismatch() {
    let err = Program::parse("p(a). p(a, b).")
        .unwrap()
        .evaluate()
        .unwrap_err();
    assert_eq!(
        err,
        Error::Arity {
            pred: "p".into(),
            expected: 1,
            found: 2
        }
    );
}

#[test]
fn comparisons() {
    let db = eval(
        "n(1). n(2). n(3). n(4).
         lt(X, Y) :- n(X), n(Y), X < Y.
         window(X) :- n(X), X >= 2, X <= 3.
         other(X, Y) :- n(X), n(Y), X != Y, Y > 3.
         same(X) :- n(X), X = 2.",
    );
    assert_eq!(db.len("lt"), 6);
    assert_eq!(
        db.tuples("window"),
        vec![vec![Const::Int(2)], vec![Const::Int(3)]]
    );
    assert_eq!(db.len("other"), 3);
    assert_eq!(db.tuples("same"), vec![vec![Const::Int(2)]]);
}

#[test]
fn comparison_variables_must_be_bound() {
    let err = Program::parse("p(X) :- q(X), X < Y.")
        .unwrap()
        .evaluate()
        .unwrap_err();
    assert!(
        matches!(err, Error::Unsafe { ref vars, .. } if vars == &["Y"]),
        "{err}"
    );
    let err = Program::parse("p(X) :- q(X), X < _.")
        .unwrap()
        .evaluate()
        .unwrap_err();
    assert!(
        matches!(err, Error::Unsafe { ref vars, .. } if vars == &["_"]),
        "{err}"
    );
}

#[test]
fn load_facts_directly() {
    let mut db = tslog::Database::new();
    let edge = db.relation("edge", 2).unwrap();
    let names: Vec<tslog::Value> = ["a", "b", "c"].iter().map(|s| db.sym(s)).collect();
    db.insert(edge, &[names[0], names[1]]);
    db.insert(edge, &[names[1], names[2]]);
    assert!(db.relation("edge", 3).is_err());

    let program = Program::parse(
        "path(X, Y) :- edge(X, Y). path(X, Z) :- path(X, Y), edge(Y, Z).
         edge(c, d).",
    )
    .unwrap();
    let db = program.evaluate_on(db).unwrap();
    assert_eq!(db.len("path"), 6);
    assert!(db.contains("path", &["a".into(), "d".into()]));
}

#[test]
fn rollback_undoes_a_query() {
    use tslog::Database;
    let program = Program::parse(
        "path(X, Y) :- edge(X, Y). path(X, Z) :- path(X, Y), edge(Y, Z). ?- path(a, Y).",
    )
    .unwrap()
    .magic()
    .unwrap();
    let mut db = Database::new();
    let edge = db.relation("edge", 2).unwrap();
    for (x, y) in [("a", "b"), ("b", "c"), ("c", "d")] {
        let (x, y) = (db.sym(x), db.sym(y));
        db.insert(edge, &[x, y]);
    }
    let checkpoint = db.checkpoint();
    for _ in 0..3 {
        db = program.evaluate_on(db).unwrap();
        assert_eq!(db.len("path"), 3);
        db.rollback(&checkpoint);
        assert_eq!(db.predicates(), vec!["edge"]);
        assert_eq!(db.len("edge"), 3);
    }
    // Facts added after a rollback are found again, indexes included.
    let (d, e) = (db.sym("d"), db.sym("e"));
    db.insert(edge, &[d, e]);
    db = program.evaluate_on(db).unwrap();
    assert_eq!(db.len("path"), 4);
}
