//! The surface syntax of a program: what the parser produces and what users
//! can build by hand. Everything here uses plain strings; the evaluator interns
//! them into compact ids before doing any real work.

use std::fmt;

use crate::database::Database;
use crate::error::Error;
use crate::eval;
use crate::magic::Magic;

/// A constant: a symbol (`alice`, `"New York"`) or an integer.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Const {
    Int(i64),
    Sym(String),
}

/// An argument position in an atom.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Term {
    Var(String),
    Const(Const),
    /// `_`: matches anything; every occurrence is distinct.
    Wildcard,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Atom {
    pub pred: String,
    pub args: Vec<Term>,
}

/// One item of a rule body.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Literal {
    /// `p(X, Y)` or, negated, `!p(X, Y)`.
    Atom { atom: Atom, negated: bool },
    /// `X < Y`, `X != a`, ... Both sides must be bound by positive atoms.
    Cmp { op: CmpOp, left: Term, right: Term },
    /// `@concat(A, B, C)` or, negated, `!@concat(A, B, C)`: an external
    /// function (see the `function` module for the list).
    Call {
        func: String,
        args: Vec<Term>,
        negated: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    pub fn symbol(self) -> &'static str {
        match self {
            CmpOp::Eq => "=",
            CmpOp::Ne => "!=",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
        }
    }

    pub fn holds<T: Ord>(self, left: T, right: T) -> bool {
        match self {
            CmpOp::Eq => left == right,
            CmpOp::Ne => left != right,
            CmpOp::Lt => left < right,
            CmpOp::Le => left <= right,
            CmpOp::Gt => left > right,
            CmpOp::Ge => left >= right,
        }
    }
}

/// `head :- body.` A rule with an empty body is a fact.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Rule {
    pub head: Atom,
    pub body: Vec<Literal>,
}

/// A list of rules and facts, plus any `?- atom.` queries found while parsing.
#[derive(Clone, Debug, Default)]
pub struct Program {
    pub rules: Vec<Rule>,
    pub queries: Vec<Atom>,
}

impl Program {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn parse(src: &str) -> Result<Self, Error> {
        let mut program = Program::new();
        program.extend_from_str(src)?;
        Ok(program)
    }

    /// Parse more source text and append its rules and queries.
    pub fn extend_from_str(&mut self, src: &str) -> Result<(), Error> {
        crate::parser::parse_into(src, self)
    }

    pub fn add(&mut self, rule: Rule) -> &mut Self {
        self.rules.push(rule);
        self
    }

    /// Add a ground fact: `program.fact("edge", ["a".into(), 1.into()])`.
    pub fn fact(&mut self, pred: &str, args: impl IntoIterator<Item = Const>) -> &mut Self {
        self.add(Rule::fact(Atom::new(
            pred,
            args.into_iter().map(Term::Const),
        )))
    }

    /// Compute the minimal model (with stratified negation) of the program.
    pub fn evaluate(&self) -> Result<Database, Error> {
        eval::evaluate(self, Database::new(), None)
    }

    /// Like `evaluate`, but start from facts already loaded into `db` (see
    /// [`Database::insert`]). Rules may read and extend any relation in it.
    pub fn evaluate_on(&self, db: Database) -> Result<Database, Error> {
        eval::evaluate(self, db, None)
    }

    /// Rewrite the program with magic sets, so that evaluating it derives only
    /// what its queries need. Answers end up under the queried predicates, as
    /// with the original program. Evaluate the result with
    /// [`Magic::evaluate_on`].
    pub fn magic(&self) -> Result<Magic, Error> {
        crate::magic::rewrite(self)
    }
}

impl Const {
    pub fn sym(s: impl Into<String>) -> Self {
        Const::Sym(s.into())
    }
}

impl From<i64> for Const {
    fn from(i: i64) -> Self {
        Const::Int(i)
    }
}

impl From<&str> for Const {
    fn from(s: &str) -> Self {
        Const::Sym(s.to_owned())
    }
}

impl From<String> for Const {
    fn from(s: String) -> Self {
        Const::Sym(s)
    }
}

impl Term {
    pub fn var(name: impl Into<String>) -> Self {
        Term::Var(name.into())
    }

    pub fn sym(s: impl Into<String>) -> Self {
        Term::Const(Const::Sym(s.into()))
    }

    pub fn int(i: i64) -> Self {
        Term::Const(Const::Int(i))
    }
}

impl From<Const> for Term {
    fn from(c: Const) -> Self {
        Term::Const(c)
    }
}

impl Atom {
    pub fn new(pred: impl Into<String>, args: impl IntoIterator<Item = Term>) -> Self {
        Atom {
            pred: pred.into(),
            args: args.into_iter().collect(),
        }
    }

    pub fn vars(&self) -> impl Iterator<Item = &str> {
        self.args.iter().filter_map(|t| match t {
            Term::Var(v) => Some(v.as_str()),
            _ => None,
        })
    }
}

impl Literal {
    pub fn pos(atom: Atom) -> Self {
        Literal::Atom {
            atom,
            negated: false,
        }
    }

    pub fn neg(atom: Atom) -> Self {
        Literal::Atom {
            atom,
            negated: true,
        }
    }

    pub fn cmp(left: Term, op: CmpOp, right: Term) -> Self {
        Literal::Cmp { op, left, right }
    }

    pub fn call(func: impl Into<String>, args: impl IntoIterator<Item = Term>) -> Self {
        Literal::Call {
            func: func.into(),
            args: args.into_iter().collect(),
            negated: false,
        }
    }

    /// The atom of a positive literal.
    pub fn positive_atom(&self) -> Option<&Atom> {
        match self {
            Literal::Atom {
                atom,
                negated: false,
            } => Some(atom),
            _ => None,
        }
    }
}

impl Rule {
    pub fn new(head: Atom, body: impl IntoIterator<Item = Literal>) -> Self {
        Rule {
            head,
            body: body.into_iter().collect(),
        }
    }

    pub fn fact(head: Atom) -> Self {
        Rule {
            head,
            body: Vec::new(),
        }
    }

    pub fn is_fact(&self) -> bool {
        self.body.is_empty()
    }
}

/// Symbols that can be written without quotes: a lowercase identifier that
/// isn't the `not` keyword.
pub(crate) fn is_bare_symbol(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_lowercase())
        && chars.all(|c| c.is_alphanumeric() || c == '_')
        && s != "not"
}

impl fmt::Display for Const {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Const::Int(i) => write!(f, "{i}"),
            Const::Sym(s) if is_bare_symbol(s) => f.write_str(s),
            Const::Sym(s) => write!(f, "{s:?}"),
        }
    }
}

impl fmt::Display for Term {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Term::Var(v) => f.write_str(v),
            Term::Const(c) => c.fmt(f),
            Term::Wildcard => f.write_str("_"),
        }
    }
}

impl fmt::Display for Atom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.pred)?;
        if !self.args.is_empty() {
            f.write_str("(")?;
            for (i, arg) in self.args.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                arg.fmt(f)?;
            }
            f.write_str(")")?;
        }
        Ok(())
    }
}

impl fmt::Display for Literal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Literal::Atom { atom, negated } => {
                if *negated {
                    f.write_str("!")?;
                }
                atom.fmt(f)
            }
            Literal::Cmp { op, left, right } => write!(f, "{left} {} {right}", op.symbol()),
            Literal::Call {
                func,
                args,
                negated,
            } => {
                if *negated {
                    f.write_str("!")?;
                }
                Atom::new(format!("@{func}"), args.iter().cloned()).fmt(f)
            }
        }
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.head.fmt(f)?;
        for (i, lit) in self.body.iter().enumerate() {
            f.write_str(if i == 0 { " :- " } else { ", " })?;
            lit.fmt(f)?;
        }
        f.write_str(".")
    }
}

impl fmt::Display for Program {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for rule in &self.rules {
            writeln!(f, "{rule}")?;
        }
        for query in &self.queries {
            writeln!(f, "?- {query}.")?;
        }
        Ok(())
    }
}
