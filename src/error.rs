use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Parse {
        line: usize,
        col: usize,
        msg: String,
    },
    /// The same predicate is used with two different numbers of arguments.
    Arity {
        pred: String,
        expected: usize,
        found: usize,
    },
    /// More than 64 columns: index masks are a `u64`.
    TooManyColumns { pred: String, arity: usize },
    /// A variable in the head or in a negated literal is not bound by any
    /// positive body literal, so the rule could derive infinitely many facts.
    Unsafe { rule: String, vars: Vec<String> },
    /// `head` depends negatively on `negated`, and both are in the same
    /// recursive cycle, so there is no stratification.
    Unstratifiable { head: String, negated: String },
    /// `@name(...)` names no known function.
    UnknownFunction { name: String },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Parse { line, col, msg } => write!(f, "parse error at {line}:{col}: {msg}"),
            Error::Arity { pred, expected, found } => write!(
                f,
                "predicate `{pred}` is used with {found} argument(s), but it was first used with {expected}"
            ),
            Error::TooManyColumns { pred, arity } => {
                write!(f, "predicate `{pred}` has {arity} arguments; at most 64 are supported")
            }
            Error::Unsafe { rule, vars } => write!(
                f,
                "unsafe rule `{rule}`: {} must appear in a positive body literal",
                vars.join(", ")
            ),
            Error::Unstratifiable { head, negated } => write!(
                f,
                "program is not stratifiable: `{head}` negates `{negated}` inside a recursive cycle"
            ),
            Error::UnknownFunction { name } => write!(f, "unknown function `@{name}`"),
        }
    }
}

impl std::error::Error for Error {}
