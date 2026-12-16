//! Lowering from the AST: predicates become dense ids, variables become
//! per-rule slots, constants get interned. Arity and safety are checked here,
//! so everything downstream can assume a well-formed program.

use std::collections::{BTreeSet, HashMap};

use crate::ast::{Atom, CmpOp, Literal, Rule, Term};
use crate::database::Database;
use crate::error::Error;
use crate::function::{self, Function};
use crate::value::Value;

pub(crate) type PredId = usize;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Arg {
    Var(usize),
    Const(Value),
    Wildcard,
}

#[derive(Clone, Debug)]
pub(crate) struct IAtom {
    pub pred: PredId,
    pub args: Vec<Arg>,
}

#[derive(Clone, Debug)]
pub(crate) enum ILiteral {
    Atom {
        atom: IAtom,
        negated: bool,
    },
    Cmp {
        op: CmpOp,
        left: Arg,
        right: Arg,
    },
    Call {
        func: &'static Function,
        args: Vec<Arg>,
        negated: bool,
    },
}

impl ILiteral {
    /// The atom and whether it is negated; `None` for comparisons and calls.
    pub fn atom(&self) -> Option<(&IAtom, bool)> {
        match self {
            ILiteral::Atom { atom, negated } => Some((atom, *negated)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct IRule {
    pub head: IAtom,
    pub body: Vec<ILiteral>,
    /// Number of distinct variables; they are numbered `0..num_vars`.
    pub num_vars: usize,
    /// Evaluation level within a stratum (see `strata::stratify`); 0 unless
    /// the program came from the magic-sets rewrite.
    pub level: usize,
    /// The first positive body literal is the demand the magic-sets rewrite
    /// put there (a `m$` predicate): a small set that every join of the
    /// rule should start from, or follow right after the delta.
    pub demand: Option<usize>,
}

pub(crate) fn lower_rule(db: &mut Database, rule: &Rule) -> Result<IRule, Error> {
    check_safety(rule)?;
    let mut slots = HashMap::new();
    let head = lower_atom(db, &rule.head, &mut slots)?;
    let body = rule
        .body
        .iter()
        .map(|lit| {
            Ok(match lit {
                Literal::Atom { atom, negated } => ILiteral::Atom {
                    atom: lower_atom(db, atom, &mut slots)?,
                    negated: *negated,
                },
                Literal::Cmp { op, left, right } => ILiteral::Cmp {
                    op: *op,
                    left: lower_term(db, left, &mut slots),
                    right: lower_term(db, right, &mut slots),
                },
                Literal::Call {
                    func,
                    args,
                    negated,
                } => ILiteral::Call {
                    func: function(func, args.len())?,
                    args: args.iter().map(|t| lower_term(db, t, &mut slots)).collect(),
                    negated: *negated,
                },
            })
        })
        .collect::<Result<_, Error>>()?;
    let demand = rule
        .body
        .iter()
        .position(|lit| matches!(lit, Literal::Atom { negated: false, .. }))
        .filter(
            |&i| matches!(&rule.body[i], Literal::Atom { atom, .. } if atom.pred.starts_with("m$")),
        );
    Ok(IRule {
        head,
        body,
        num_vars: slots.len(),
        level: 0,
        demand,
    })
}

fn lower_atom(
    db: &mut Database,
    atom: &Atom,
    slots: &mut HashMap<String, usize>,
) -> Result<IAtom, Error> {
    let pred = db.pred_id(&atom.pred, atom.args.len())?;
    let args = atom.args.iter().map(|t| lower_term(db, t, slots)).collect();
    Ok(IAtom { pred, args })
}

fn lower_term(db: &mut Database, term: &Term, slots: &mut HashMap<String, usize>) -> Arg {
    match term {
        Term::Var(v) => {
            let next = slots.len();
            Arg::Var(*slots.entry(v.clone()).or_insert(next))
        }
        Term::Const(c) => Arg::Const(db.interner.encode(c)),
        Term::Wildcard => Arg::Wildcard,
    }
}

/// The function `@name` with `arity` arguments.
pub(crate) fn function(name: &str, arity: usize) -> Result<&'static Function, Error> {
    let func =
        function::lookup(name).ok_or_else(|| Error::UnknownFunction { name: name.into() })?;
    if func.arity() != arity {
        return Err(Error::Arity {
            pred: format!("@{name}"),
            expected: func.arity(),
            found: arity,
        });
    }
    Ok(func)
}

/// Variables are bound by positive atoms, and by positive calls once one of
/// their modes has its inputs bound. Every variable in the head, a negated
/// literal, a comparison or a call must end up bound, and every call must be
/// able to run. Wildcards may appear in negated literals (`!edge(X, _)` means
/// "X has no outgoing edge") and as outputs of calls, but not in the head or
/// in comparisons.
pub(crate) fn check_safety(rule: &Rule) -> Result<(), Error> {
    let mut bound: BTreeSet<&str> = rule
        .body
        .iter()
        .filter_map(Literal::positive_atom)
        .flat_map(Atom::vars)
        .collect();
    let mut calls = Vec::new();
    for lit in &rule.body {
        if let Literal::Call {
            func,
            args,
            negated,
        } = lit
        {
            calls.push((function(func, args.len())?, args, *negated));
        }
    }
    let runs = |func: &Function, args: &[Term], bound: &BTreeSet<&str>| {
        func.mode(|i| match &args[i] {
            Term::Var(v) => bound.contains(v.as_str()),
            Term::Const(_) => true,
            Term::Wildcard => false,
        })
        .is_some()
    };
    // Positive calls bind their arguments; repeat until nothing changes.
    let mut placed = vec![false; calls.len()];
    loop {
        let mut progress = false;
        for (i, &(func, args, negated)) in calls.iter().enumerate() {
            if !negated && !placed[i] && runs(func, args, &bound) {
                placed[i] = true;
                progress = true;
                bound.extend(args.iter().filter_map(|t| match t {
                    Term::Var(v) => Some(v.as_str()),
                    _ => None,
                }));
            }
        }
        if !progress {
            break;
        }
    }

    let mut needed: Vec<&Term> = rule.head.args.iter().collect();
    let mut wildcard = rule.head.args.contains(&Term::Wildcard);
    for lit in &rule.body {
        match lit {
            Literal::Atom {
                atom,
                negated: true,
            } => needed.extend(&atom.args),
            Literal::Atom { .. } => {}
            Literal::Cmp { left, right, .. } => {
                needed.extend([left, right]);
                wildcard |= *left == Term::Wildcard || *right == Term::Wildcard;
            }
            Literal::Call { args, .. } => needed.extend(args),
        }
    }
    let mut unsafe_vars: BTreeSet<String> = needed
        .into_iter()
        .filter_map(|t| match t {
            Term::Var(v) if !bound.contains(v.as_str()) => Some(v.clone()),
            _ => None,
        })
        .collect();
    // A call that can never run, though its variables are bound: a wildcard
    // where it needs an input.
    let stuck = calls
        .iter()
        .enumerate()
        .any(|(i, &(func, args, negated))| (negated || !placed[i]) && !runs(func, args, &bound));
    if wildcard || (stuck && unsafe_vars.is_empty()) {
        unsafe_vars.insert("_".into());
    }
    if unsafe_vars.is_empty() {
        Ok(())
    } else {
        Err(Error::Unsafe {
            rule: rule.to_string(),
            vars: unsafe_vars.into_iter().collect(),
        })
    }
}
