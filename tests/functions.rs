//! External functions: `@concat`, `@split`, `@rsplit`.

use tslog::{Const, Error, Program};

/// Answers to the program's queries, checked to agree under magic sets.
fn answers(src: &str) -> Vec<Vec<Vec<Const>>> {
    let program = Program::parse(src).unwrap();
    let full = program.evaluate().unwrap();
    let magic = program.magic().unwrap().evaluate().unwrap();
    let full: Vec<_> = program.queries.iter().map(|q| full.query(q)).collect();
    let magic: Vec<_> = program.queries.iter().map(|q| magic.query(q)).collect();
    assert_eq!(full, magic, "magic sets changed the answers of:\n{src}");
    full
}

fn sym(s: &str) -> Const {
    Const::sym(s)
}

#[test]
fn concat_in_every_mode() {
    let a = answers(
        r#"
        w("foo"). w("bar"). w("foobar"). w(12).
        joined(X, Y, Z) :- w(X), w(Y), @concat(X, Y, Z).
        rest(Z, R) :- w(Z), @concat("foo", R, Z).
        stem(Z, S) :- w(Z), @concat(S, "bar", Z).
        whole(Z) :- w(Z), w(X), w(Y), @concat(X, Y, Z).
        ?- joined(foo, bar, Z).
        ?- joined(12, foo, Z).
        ?- rest(Z, R).
        ?- stem(Z, S).
        ?- whole(Z).
        "#,
    );
    assert_eq!(a[0], [vec![sym("foo"), sym("bar"), sym("foobar")]]);
    assert_eq!(a[1], [vec![Const::Int(12), sym("foo"), sym("12foo")]]);
    assert_eq!(
        a[2],
        [vec![sym("foo"), sym("")], vec![sym("foobar"), sym("bar")]]
    );
    assert_eq!(
        a[3],
        [vec![sym("bar"), sym("")], vec![sym("foobar"), sym("foo")]]
    );
    // Checking mode: all three bound.
    assert_eq!(a[4], [vec![sym("foobar")]]);
}

#[test]
fn split_and_rsplit() {
    let a = answers(
        r#"
        p("a/b/c"). p("plain").
        first(P, B, A) :- p(P), @split(P, "/", B, A).
        last(P, B, A) :- p(P), @rsplit(P, "/", B, A).
        flat(P) :- p(P), !@split(P, "/", _, _).
        ?- first(P, B, A).
        ?- last(P, B, A).
        ?- flat(P).
        "#,
    );
    assert_eq!(a[0], [vec![sym("a/b/c"), sym("a"), sym("b/c")]]);
    assert_eq!(a[1], [vec![sym("a/b/c"), sym("a/b"), sym("c")]]);
    assert_eq!(a[2], [vec![sym("plain")]]);
}

#[test]
fn recursion_through_calls_walks_paths() {
    // Resolve a relative path against a directory one segment at a time, as
    // module resolution does.
    let a = answers(
        r#"
        req("/r/src/a", "../lib/./x").
        req("/r/src/a", "./y").
        req("/r", "../../z").
        walk(D0, R0, D0, R0) :- req(D0, R0).
        walk(D0, R0, D, R) :- walk(D0, R0, D, S), @split(S, "/", ".", R).
        walk(D0, R0, P, R) :- walk(D0, R0, D, S), @split(S, "/", "..", R), @rsplit(D, "/", P, _).
        walk(D0, R0, P, R) :- walk(D0, R0, D, S), @split(S, "/", Seg, R),
            Seg != ".", Seg != "..", @concat(D, "/", D1), @concat(D1, Seg, P).
        join(D0, R0, P) :- walk(D0, R0, D, R), !@split(R, "/", _, _),
            R != ".", R != "..", @concat(D, "/", D1), @concat(D1, R, P).
        ?- join("/r/src/a", R, P).
        ?- join("/r", "../../z", P).
        "#,
    );
    assert_eq!(
        a[0],
        [
            vec![sym("/r/src/a"), sym("../lib/./x"), sym("/r/src/lib/x")],
            vec![sym("/r/src/a"), sym("./y"), sym("/r/src/a/y")],
        ]
    );
    // Climbing past the root fails rather than inventing a path.
    assert_eq!(a[1], Vec::<Vec<Const>>::new());
}

#[test]
fn calls_bind_variables_for_later_atoms() {
    // `@concat` binds Q, which is then looked up.
    let a = answers(
        r#"
        file("src/x.ts"). spec("src/x").
        hit(S, F) :- spec(S), @concat(S, ".ts", F), file(F).
        ?- hit(S, F).
        "#,
    );
    assert_eq!(a[0], [vec![sym("src/x"), sym("src/x.ts")]]);
}

#[test]
fn rejects_bad_calls() {
    let err = |src: &str| Program::parse(src).unwrap().evaluate().unwrap_err();
    assert_eq!(
        err("p(X) :- q(X), @nope(X)."),
        Error::UnknownFunction {
            name: "nope".into()
        }
    );
    assert!(matches!(
        err("p(X) :- q(X), @concat(X, X)."),
        Error::Arity { .. }
    ));
    // No mode of concat runs with only one argument bound.
    assert!(matches!(
        err("p(Z) :- q(X), @concat(X, Y, Z)."),
        Error::Unsafe { vars, .. } if vars == ["Y", "Z"]
    ));
    // A negated call's variables must be bound by something else.
    assert!(matches!(
        err("p(X) :- q(X), !@concat(X, Y, \"ab\")."),
        Error::Unsafe { vars, .. } if vars == ["Y"]
    ));
    // `_` cannot be an input.
    assert!(matches!(
        err("p(X) :- q(X), !@concat(_, _, X)."),
        Error::Unsafe { vars, .. } if vars == ["_"]
    ));
}

#[test]
fn copy_binds_one_way() {
    // Integers stay integers. Asked for link targets (G bound), `link` is
    // still asked with nothing bound: the binding of G does not flow back.
    let a = answers(
        r#"
        link(1, 2). link(2, 3). name(3, "x").
        via(F, N) :- link(F, G0), @copy(G0, G), name(G, N).
        ?- via(F, "x").
        ?- via(2, N).
        "#,
    );
    assert_eq!(a[0], [vec![Const::Int(2), sym("x")]]);
    assert_eq!(a[1], [vec![Const::Int(2), sym("x")]]);
}
