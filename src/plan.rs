//! Compiling a rule into a nested-loop join plan.
//!
//! Because literals are joined in a fixed order, we know statically which
//! variables are already bound when each literal runs. That tells us which
//! columns form the lookup key, so the needed indexes can be built up front
//! instead of discovered lazily, and evaluation never has to inspect a binding
//! to decide what to do.

use crate::ast::CmpOp;
use crate::function::Function;
use crate::ir::{Arg, IAtom, ILiteral, IRule, PredId};
use crate::relation::{Mask, Relation, RowId};
use crate::value::Value;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Src {
    Slot(usize),
    Const(Value),
}

impl Src {
    pub fn get(self, slots: &[Value]) -> Value {
        match self {
            Src::Slot(s) => slots[s],
            Src::Const(v) => v,
        }
    }
}

/// Which rows of a relation a literal reads during a semi-naive round.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Version {
    /// Everything currently in the relation.
    All,
    /// Rows that existed before the previous round.
    Old,
    /// Rows the previous round added.
    Delta,
}

#[derive(Debug)]
pub(crate) enum Step {
    /// For each matching row: bind new variables, check repeated ones, continue.
    Join {
        pred: PredId,
        version: Version,
        mask: Mask,
        key: Vec<Src>,
        /// (column, slot): the first occurrence of a variable in this literal.
        bind: Vec<(usize, usize)>,
        /// (column, slot): a later occurrence of a variable bound by this literal.
        check: Vec<(usize, usize)>,
    },
    /// Continue only if no row matches.
    AntiJoin {
        pred: PredId,
        mask: Mask,
        key: Vec<Src>,
    },
    /// Continue only if the comparison holds.
    Filter { op: CmpOp, left: Src, right: Src },
    /// For each result of an external function: check arguments bound
    /// before the call, bind the others, continue. Negated: continue only if
    /// there is no result.
    Call {
        func: &'static Function,
        mode: usize,
        /// Per argument: its value if bound before the call.
        args: Vec<Option<Src>>,
        bind: Vec<(usize, usize)>,
        check: Vec<(usize, usize)>,
        negated: bool,
    },
}

#[derive(Debug)]
pub(crate) struct Plan {
    pub steps: Vec<Step>,
    pub head_pred: PredId,
    pub head: Vec<Src>,
    pub num_slots: usize,
}

impl Plan {
    /// `head <- p1[mask] p2[mask] ...`, for profiles.
    pub fn describe(&self, names: &[String]) -> String {
        let mut out = format!("{} <-", names[self.head_pred]);
        for step in &self.steps {
            match step {
                Step::Join { pred, mask, .. } => out += &format!(" {}{:?}", names[*pred], mask),
                Step::AntiJoin { pred, mask, .. } => {
                    out += &format!(" !{}{:?}", names[*pred], mask)
                }
                Step::Filter { .. } => out += " (cmp)",
                Step::Call { func, .. } => out += &format!(" @{}", func.name),
            }
        }
        out
    }

    /// False if the outer loop is certainly empty, so running would derive
    /// nothing.
    pub fn may_produce(&self, relations: &[Relation], marks: &[(RowId, RowId)]) -> bool {
        match self.steps.first() {
            Some(Step::Join { pred, version, .. }) => {
                let (stable, recent) = marks[*pred];
                match version {
                    Version::All => relations[*pred].len() > 0,
                    Version::Old => stable > 0,
                    Version::Delta => recent > stable,
                }
            }
            _ => true,
        }
    }

    /// The (predicate, mask) indexes this plan looks up.
    pub fn indexes(&self) -> impl Iterator<Item = (PredId, Mask)> + '_ {
        self.steps.iter().filter_map(|step| match step {
            Step::Join { pred, mask, .. } | Step::AntiJoin { pred, mask, .. } => {
                Some((*pred, *mask))
            }
            Step::Filter { .. } | Step::Call { .. } => None,
        })
    }
}

/// Compile `rule` for evaluation within a stratum.
///
/// `recursive(p)` says whether `p` belongs to the stratum being computed. With
/// `delta = Some(i)`, body literal `i` (positive, recursive) reads only the
/// facts derived in the previous round and goes first in the join. To avoid
/// rederiving the same fact from several variants, recursive literals before
/// `i` read only older facts and those after `i` read everything.
pub(crate) fn compile(
    rule: &IRule,
    recursive: impl Fn(PredId) -> bool,
    delta: Option<usize>,
) -> Plan {
    let body = &rule.body;
    let mut bound = vec![false; rule.num_vars];
    let mut done = vec![false; body.len()];
    let mut steps = Vec::new();
    // The outer loop is the delta literal, or else the first positive literal:
    // the rule's author (or the magic-sets rewrite, which puts the demand
    // first) picks where the join starts.
    let mut forced = delta.or_else(|| {
        body.iter()
            .position(|lit| matches!(lit, ILiteral::Atom { negated: false, .. }))
    });
    // After a delta, the demand: otherwise the greedy order below can take it
    // last, joining each new fact with every row it matches before checking
    // whether anything was asked for (under magic sets, everything is one
    // recursive stratum, so most rules run as delta variants).
    // Only if they share a variable: else that would be a cross product.
    let vars = |i: usize| match &body[i] {
        ILiteral::Atom { atom, .. } => atom
            .args
            .iter()
            .filter_map(|a| match a {
                Arg::Var(v) => Some(*v),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut then = rule
        .demand
        .filter(|&d| delta.is_some_and(|i| i != d && vars(i).iter().any(|v| vars(d).contains(v))));

    loop {
        // Filter as early as possible: negations and comparisons run as soon
        // as all their variables are bound, calls as soon as they can run.
        // Calls bind variables, which may let more literals run.
        let mut progress = true;
        while progress {
            progress = false;
            for (j, lit) in body.iter().enumerate() {
                if done[j] {
                    continue;
                }
                match lit {
                    ILiteral::Call {
                        func,
                        args,
                        negated,
                    } if !negated
                        || args
                            .iter()
                            .all(|a| *a == Arg::Wildcard || is_bound(a, &bound)) =>
                    {
                        let Some(mode) = func.mode(|i| match args[i] {
                            Arg::Var(v) => bound[v],
                            Arg::Const(_) => true,
                            Arg::Wildcard => false,
                        }) else {
                            continue;
                        };
                        steps.push(call(func, mode, args, *negated, &mut bound));
                    }
                    ILiteral::Atom {
                        atom,
                        negated: true,
                    } if atom.args.iter().all(|a| is_bound(a, &bound)) => {
                        steps.push(anti_join(atom));
                    }
                    ILiteral::Cmp { op, left, right }
                        if is_bound(left, &bound) && is_bound(right, &bound) =>
                    {
                        steps.push(Step::Filter {
                            op: *op,
                            left: src(left),
                            right: src(right),
                        });
                    }
                    _ => continue,
                }
                done[j] = true;
                progress = true;
            }
        }

        // Next positive literal: the forced one first, then greedily the one
        // with the most bound variables, then the most constants (ties keep
        // source order). `magic::sips_order` must agree.
        let next = forced.take().or_else(|| then.take()).or_else(|| {
            body.iter()
                .enumerate()
                .filter_map(|(j, lit)| match lit {
                    ILiteral::Atom {
                        atom,
                        negated: false,
                    } if !done[j] => Some((j, atom)),
                    _ => None,
                })
                .max_by_key(|&(j, atom)| {
                    let vars = atom
                        .args
                        .iter()
                        .filter(|a| matches!(a, Arg::Var(v) if bound[*v]))
                        .count();
                    let consts = atom
                        .args
                        .iter()
                        .filter(|a| matches!(a, Arg::Const(_)))
                        .count();
                    (vars, consts, std::cmp::Reverse(j))
                })
                .map(|(j, _)| j)
        });
        let Some(j) = next else { break };
        done[j] = true;
        let ILiteral::Atom { atom, .. } = &body[j] else {
            unreachable!("only atoms are picked")
        };

        let version = match delta {
            _ if !recursive(atom.pred) => Version::All,
            Some(d) if j == d => Version::Delta,
            Some(d) if j < d => Version::Old,
            _ => Version::All,
        };
        let (mut mask, mut key, mut bind, mut check) = (0, Vec::new(), Vec::new(), Vec::new());
        let bound_before = bound.clone();
        for (col, arg) in atom.args.iter().enumerate() {
            match *arg {
                Arg::Const(v) => {
                    mask |= 1 << col;
                    key.push(Src::Const(v));
                }
                Arg::Var(s) if bound_before[s] => {
                    mask |= 1 << col;
                    key.push(Src::Slot(s));
                }
                Arg::Var(s) if bound[s] => check.push((col, s)),
                Arg::Var(s) => {
                    bound[s] = true;
                    bind.push((col, s));
                }
                Arg::Wildcard => {}
            }
        }
        steps.push(Step::Join {
            pred: atom.pred,
            version,
            mask,
            key,
            bind,
            check,
        });
    }
    debug_assert!(
        done.iter().all(|&d| d),
        "safety check should guarantee every literal is placed"
    );

    let head = rule.head.args.iter().map(src).collect();
    Plan {
        steps,
        head_pred: rule.head.pred,
        head,
        num_slots: rule.num_vars,
    }
}

fn is_bound(arg: &Arg, bound: &[bool]) -> bool {
    match arg {
        Arg::Var(v) => bound[*v],
        Arg::Const(_) | Arg::Wildcard => true,
    }
}

fn src(arg: &Arg) -> Src {
    match *arg {
        Arg::Var(s) => Src::Slot(s),
        Arg::Const(v) => Src::Const(v),
        Arg::Wildcard => unreachable!("safety check rejects wildcards in heads and comparisons"),
    }
}

fn call(
    func: &'static Function,
    mode: usize,
    args: &[Arg],
    negated: bool,
    bound: &mut [bool],
) -> Step {
    let bound_before = bound.to_vec();
    let (mut bind, mut check) = (Vec::new(), Vec::new());
    let args = args
        .iter()
        .enumerate()
        .map(|(col, arg)| match *arg {
            Arg::Const(v) => Some(Src::Const(v)),
            Arg::Var(s) if bound_before[s] => Some(Src::Slot(s)),
            Arg::Var(s) => {
                if bound[s] {
                    check.push((col, s));
                } else {
                    bound[s] = true;
                    bind.push((col, s));
                }
                None
            }
            Arg::Wildcard => None,
        })
        .collect();
    if negated {
        // Nothing a negated call computes is visible after it.
        bound.copy_from_slice(&bound_before);
        bind.clear();
        check.clear();
    }
    Step::Call {
        func,
        mode,
        args,
        bind,
        check,
        negated,
    }
}

fn anti_join(atom: &IAtom) -> Step {
    let mut mask = 0;
    let mut key = Vec::new();
    for (col, arg) in atom.args.iter().enumerate() {
        if *arg != Arg::Wildcard {
            mask |= 1 << col;
            key.push(src(arg));
        }
    }
    Step::AntiJoin {
        pred: atom.pred,
        mask,
        key,
    }
}
