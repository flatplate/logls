//! External functions: `@name(Args...)` literals computed in Rust rather than
//! looked up in a relation.
//!
//! A function has *modes*, one string per way it can be called: `b` for an
//! argument that must be bound on entry, `f` for one it computes. A call runs
//! once the inputs of one of its modes are bound (in source order of modes),
//! and binds the rest of its arguments. It yields zero or more results, so a
//! call can bind variables, filter (no result), or both. Negated,
//! `!@name(...)`, it succeeds when there is no result; its variables must be
//! bound, while `_` may stand for an output ("no such value exists").
//!
//! | function                 | modes            | meaning                                   |
//! |--------------------------|------------------|-------------------------------------------|
//! | `@concat(A, B, C)`       | bbf, bfb, fbb    | C is A followed by B (also strips a prefix or suffix) |
//! | `@split(S, Sep, B, A)`   | bbff             | S is B, Sep, A, at the first Sep          |
//! | `@rsplit(S, Sep, B, A)`  | bbff             | likewise at the last Sep                  |
//! | `@copy(X, Y)`            | bf               | Y is X; binds Y from X only               |
//!
//! Integers are read as their decimal text; string results are symbols. Adding a
//! function means adding an entry to [`FUNCTIONS`].

use std::borrow::Cow;

use crate::value::{Interner, Kind, Value};

pub(crate) type Run = fn(&mut Interner, usize, &[Option<Value>], &mut Vec<Value>);

#[derive(Debug)]
pub(crate) struct Function {
    pub name: &'static str,
    /// Per mode, `b`/`f` per argument.
    pub modes: &'static [&'static str],
    /// `run(strings, mode, args, out)`: `args[i]` is `Some` at least for the
    /// mode's inputs. Pushes each result as a full tuple of `arity` values;
    /// the caller checks results against arguments bound beyond the mode.
    pub run: Run,
}

impl Function {
    pub fn arity(&self) -> usize {
        self.modes[0].len()
    }

    /// The first mode whose inputs are all bound.
    pub fn mode(&self, bound: impl Fn(usize) -> bool) -> Option<usize> {
        self.modes
            .iter()
            .position(|m| m.bytes().enumerate().all(|(i, b)| b == b'f' || bound(i)))
    }
}

pub(crate) static FUNCTIONS: &[Function] = &[
    Function {
        name: "concat",
        modes: &["bbf", "bfb", "fbb"],
        run: concat,
    },
    Function {
        name: "split",
        modes: &["bbff"],
        run: |s, _, args, out| split(s, args, out, |t, sep| t.split_once(sep)),
    },
    Function {
        name: "rsplit",
        modes: &["bbff"],
        run: |s, _, args, out| split(s, args, out, |t, sep| t.rsplit_once(sep)),
    },
    // @copy(X, Y): Y is X. Unlike `X = Y` it binds Y, and only from X: it
    // never binds X, so under magic sets it does not pass a binding of Y
    // back to whatever binds X.
    Function {
        name: "copy",
        modes: &["bf"],
        run: |_, _, args, out| {
            let x = args[0].expect("bound in mode bf");
            out.extend([x, x]);
        },
    },
];

pub(crate) fn lookup(name: &str) -> Option<&'static Function> {
    FUNCTIONS.iter().find(|f| f.name == name)
}

fn text(strings: &Interner, v: Value) -> Cow<'_, str> {
    match v.kind() {
        Kind::Sym(s) => Cow::Borrowed(strings.name(s)),
        Kind::Int(i) => Cow::Owned(i.to_string()),
    }
}

fn sym(strings: &mut Interner, s: &str) -> Value {
    Value::Sym(strings.intern(s))
}

fn concat(strings: &mut Interner, mode: usize, args: &[Option<Value>], out: &mut Vec<Value>) {
    let arg = |i: usize| args[i].expect("mode input is bound");
    match mode {
        0 => {
            let c = format!("{}{}", text(strings, arg(0)), text(strings, arg(1)));
            let c = sym(strings, &c);
            out.extend([arg(0), arg(1), c]);
        }
        1 => {
            let rest = text(strings, arg(2))
                .strip_prefix(&*text(strings, arg(0)))
                .map(str::to_owned);
            if let Some(rest) = rest {
                let b = sym(strings, &rest);
                out.extend([arg(0), b, arg(2)]);
            }
        }
        _ => {
            let rest = text(strings, arg(2))
                .strip_suffix(&*text(strings, arg(1)))
                .map(str::to_owned);
            if let Some(rest) = rest {
                let a = sym(strings, &rest);
                out.extend([a, arg(1), arg(2)]);
            }
        }
    }
}

fn split(
    strings: &mut Interner,
    args: &[Option<Value>],
    out: &mut Vec<Value>,
    at: for<'a> fn(&'a str, &'a str) -> Option<(&'a str, &'a str)>,
) {
    let (s, sep) = (args[0].unwrap(), args[1].unwrap());
    let parts = {
        let (t, p) = (text(strings, s), text(strings, sep));
        if p.is_empty() {
            None
        } else {
            at(&t, &p).map(|(b, a)| (b.to_owned(), a.to_owned()))
        }
    };
    if let Some((before, after)) = parts {
        let (b, a) = (sym(strings, &before), sym(strings, &after));
        out.extend([s, sep, b, a]);
    }
}
