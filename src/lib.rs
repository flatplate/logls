//! A small Datalog engine.
//!
//! ```
//! use tslog::{Atom, Program, Term};
//!
//! let program = Program::parse(r#"
//!     edge(a, b). edge(b, c). edge(c, a). edge(c, d).
//!     path(X, Y) :- edge(X, Y).
//!     path(X, Z) :- path(X, Y), edge(Y, Z).
//!     node(X) :- edge(X, _).
//!     node(Y) :- edge(_, Y).
//!     unreachable(X, Y) :- node(X), node(Y), !path(X, Y).
//! "#).unwrap();
//!
//! let db = program.evaluate().unwrap();
//! assert_eq!(db.len("path"), 12);
//! let from_d = db.query(&Atom::new("unreachable", [Term::sym("d"), Term::var("Y")]));
//! assert_eq!(from_d.len(), 4);
//! ```
//!
//! How it works:
//!
//! 1. **Lowering** (`ir`): predicates and variables become dense integer ids,
//!    symbols are interned, and arity and rule safety are checked.
//! 2. **Stratification** (`strata`): Tarjan's algorithm splits the predicate
//!    dependency graph into strongly connected components, emitted in the order
//!    they must be evaluated. Negation inside a component is rejected.
//! 3. **Planning** (`plan`): each rule becomes a fixed join order. Since the
//!    bound variables at each step are known statically, so are the index
//!    columns each lookup needs; those indexes are built before evaluation.
//! 4. **Evaluation** (`eval`): each component runs semi-naively to a fixpoint.
//!    Relations are append-only, so "the delta" is just a range of row ids.
//!
//! [`Program::magic`] rewrites a program with magic sets so that evaluation
//! only derives what its `?-` queries need.
//!
//! Set `TSLOG_PROFILE=1` to print the strata and index builds that take long.

mod ast;
mod database;
mod error;
mod eval;
mod function;
mod ir;
mod magic;
mod parser;
mod plan;
mod relation;
mod store;
mod strata;
mod value;

pub use ast::{Atom, CmpOp, Const, Literal, Program, Rule, Term};
pub use database::{Checkpoint, Database, RelId};
pub use error::Error;
pub use magic::Magic;
pub use value::{Kind, Sym, Value};
