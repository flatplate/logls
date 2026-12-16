//! Magic sets: rewrite a program so that evaluation only derives the facts its
//! queries can use.
//!
//! Bottom-up evaluation computes every relation in full, even when the query
//! asks about one node. The rewrite makes the query's bindings flow into the
//! rules, the way a top-down (Prolog-style) evaluator would, while keeping
//! bottom-up evaluation:
//!
//! - Each derived predicate `p` is split by *adornment*: which arguments are
//!   bound when it is called (`b`) and which are free (`f`). `path(a, Y)` calls
//!   `path$bf`.
//! - `m$path$bf(X)` holds the bound arguments of every call of `path$bf`: the
//!   *demand*. The query seeds it, `m$path$bf(a)`.
//! - Every rule for `path$bf` starts with `m$path$bf(X)`, so it only derives
//!   facts for demanded `X`.
//! - Calls in rule bodies spread the demand: for each derived literal `q` in a
//!   body, a *magic rule* derives `m$q$...` from the rule's own demand and the
//!   literals placed before `q`.
//!
//! Which literals come before `q`, and so which of its arguments are bound, is
//! the *sideways information passing* order. It is the order the planner will
//! join in: greedily the literal with the most bound variables (then the most
//! constants), ties going to source order. So write the selective literal
//! first when it would otherwise tie: `text(N, Name), node(N, K, _)` looks
//! identifiers up by name when `Name` is bound.
//!
//! Negation needs care. The demand for a negated literal comes from the
//! literals before it, and if those depend on the negating rule (a walk up the
//! tree with `!is_scope(P)` in it, say), the rewritten program has negation
//! inside a cycle even though the original did not. So every rewritten rule
//! keeps the stratum of the original rule it came from as its *level*, and the
//! evaluator runs a rule that negates a predicate of its own component only
//! once every lower level has stopped changing. By then the negated predicate
//! has been computed for every demand the rule can make, since that demand was
//! derived (by a magic rule of the same level) before.
//!
//! Answers to `?- p(...)` are copied back into `p`, so the rewritten program is
//! queried just like the original. Facts already in the database for a derived
//! predicate are read as well.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::ast::{Atom, Literal, Program, Rule, Term};
use crate::database::Database;
use crate::error::Error;
use crate::eval;
use crate::ir::check_safety;
use crate::strata::sccs;

/// The result of [`Program::magic`].
#[derive(Clone, Debug)]
pub struct Magic {
    /// The rewritten program, with the original queries. Printable, but it
    /// must be evaluated with [`Magic::evaluate_on`], which knows the levels.
    pub program: Program,
    /// Per rule of `program`: the stratum of the original rule it came from.
    levels: Vec<usize>,
}

impl Magic {
    pub fn evaluate(&self) -> Result<Database, Error> {
        self.evaluate_on(Database::new())
    }

    /// Build the indexes evaluation will need on the facts already in `db`,
    /// so that the first evaluation does not pay for them. Useful before
    /// [`Database::checkpoint`] in a process that answers many queries.
    pub fn prepare(&self, db: &mut Database) -> Result<(), Error> {
        eval::prepare(&self.program, db, Some(&self.levels), false)
    }

    /// Like [`Magic::prepare`], but only note the indexes, for
    /// [`Database::save`] to write sorted to the file without building them
    /// in memory first.
    pub fn plan_indexes(&self, db: &mut Database) -> Result<(), Error> {
        eval::prepare(&self.program, db, Some(&self.levels), true)
    }

    /// Evaluate the rewritten program on top of the facts in `db`.
    pub fn evaluate_on(&self, db: Database) -> Result<Database, Error> {
        eval::evaluate(&self.program, db, Some(&self.levels))
    }
}

pub(crate) fn rewrite(program: &Program) -> Result<Magic, Error> {
    for rule in &program.rules {
        check_safety(rule)?;
    }
    let level = strata(&program.rules)?;
    let mut rewriter = Rewriter::new(program, &level);
    rewriter.run();
    let (rules, levels) = rewriter.out.into_iter().unzip();
    Ok(Magic {
        program: Program {
            rules,
            queries: program.queries.clone(),
        },
        levels,
    })
}

/// Predicates computed from the program's own facts alone, without
/// recursion: no stored relation, no external function, only other such
/// predicates (`kind(K) :- decl_kind(K).` over a list of facts). They are no
/// bigger than the program, so they are computed in full rather than on
/// demand: as demand-driven predicates they would sit in the recursive
/// stratum of a large program, and each new fact of theirs would run again
/// every rule that reads them. (A recursive one, a closure, can be far
/// bigger than its facts, and stays demand-driven.)
fn constant_preds(program: &Program) -> HashSet<&str> {
    let mut constant: HashSet<&str> = program.rules.iter().map(|r| r.head.pred.as_str()).collect();
    loop {
        let before = constant.len();
        for rule in &program.rules {
            let ok = rule.body.iter().all(|lit| match lit {
                Literal::Atom { atom, .. } => constant.contains(atom.pred.as_str()),
                Literal::Cmp { .. } => true,
                Literal::Call { .. } => false,
            });
            if !ok {
                constant.remove(rule.head.pred.as_str());
            }
        }
        // Drop those that reach themselves.
        let deps: HashMap<&str, Vec<&str>> = constant
            .iter()
            .map(|&p| {
                let body = program
                    .rules
                    .iter()
                    .filter(|r| r.head.pred == p)
                    .flat_map(|r| r.body.iter())
                    .filter_map(|lit| match lit {
                        Literal::Atom { atom, .. } => Some(atom.pred.as_str()),
                        _ => None,
                    })
                    .filter(|q| constant.contains(q))
                    .collect();
                (p, body)
            })
            .collect();
        let recursive: Vec<&str> = constant
            .iter()
            .copied()
            .filter(|&p| {
                let mut stack = deps[p].clone();
                let mut seen = HashSet::new();
                while let Some(q) = stack.pop() {
                    if q == p {
                        return true;
                    }
                    if seen.insert(q) {
                        stack.extend(&deps[q]);
                    }
                }
                false
            })
            .collect();
        for p in recursive {
            constant.remove(p);
        }
        if constant.len() == before {
            return constant;
        }
    }
}

/// A predicate call pattern: `b` for a bound argument, `f` for a free one.
type Adornment = String;

struct Rewriter<'p> {
    program: &'p Program,
    /// Predicates defined by rules (the ones rewritten).
    derived: HashSet<&'p str>,
    /// Original stratum of each predicate.
    level: &'p HashMap<&'p str, usize>,
    /// Rewritten rules with their levels.
    out: Vec<(Rule, usize)>,
    seen: HashSet<(String, Adornment)>,
    todo: VecDeque<(String, Adornment)>,
}

impl<'p> Rewriter<'p> {
    fn new(program: &'p Program, level: &'p HashMap<&'p str, usize>) -> Self {
        let mut derived: HashSet<&str> = program
            .rules
            .iter()
            .filter(|r| !r.body.is_empty())
            .map(|r| r.head.pred.as_str())
            .collect();
        for pred in constant_preds(program) {
            derived.remove(pred);
        }
        Rewriter {
            program,
            derived,
            level,
            out: Vec::new(),
            seen: HashSet::new(),
            todo: VecDeque::new(),
        }
    }

    /// Emit a rule derived from a rule (or query) about `pred`.
    fn emit(&mut self, rule: Rule, pred: &str) {
        let level = self.level.get(pred).copied().unwrap_or(0);
        self.out.push((rule, level));
    }

    fn run(&mut self) {
        // Facts of predicates that have no rules, and the rules of constant
        // predicates (see `constant_preds`), stay as they are.
        for rule in &self.program.rules {
            let pred = rule.head.pred.as_str();
            if !self.derived.contains(pred) {
                let level = self.level.get(pred).copied().unwrap_or(0);
                self.out.push((rule.clone(), level));
            }
        }

        let mut answered = HashSet::new();
        for query in &self.program.queries {
            if !self.derived.contains(query.pred.as_str()) {
                continue;
            }
            let adornment: Adornment = query
                .args
                .iter()
                .map(|t| {
                    if matches!(t, Term::Const(_)) {
                        'b'
                    } else {
                        'f'
                    }
                })
                .collect();
            let seed = Atom {
                pred: magic_name(&query.pred, &adornment),
                args: bound_args(&query.args, &adornment),
            };
            self.out.push((Rule::fact(seed), 0));
            let adorned = self.call(&query.pred, &adornment);
            if answered.insert(adorned.clone()) {
                let vars = fresh_vars(query.args.len());
                let copy = Rule::new(
                    Atom::new(query.pred.clone(), vars.clone()),
                    [Literal::pos(Atom::new(adorned, vars))],
                );
                self.emit(copy, &query.pred);
            }
        }

        let program = self.program;
        while let Some((pred, adornment)) = self.todo.pop_front() {
            let magic = magic_name(&pred, &adornment);
            for rule in program.rules.iter().filter(|r| r.head.pred == pred) {
                self.rewrite_rule(rule, &adornment);
            }
            // Facts loaded into the database for this predicate.
            let vars = fresh_vars(adornment.len());
            let read = Rule::new(
                Atom::new(adorned_name(&pred, &adornment), vars.clone()),
                [
                    Literal::pos(Atom::new(magic, bound_args(&vars, &adornment))),
                    Literal::pos(Atom::new(pred.clone(), vars)),
                ],
            );
            self.emit(read, &pred);
        }
    }

    /// The adorned name for a call, queueing its rules for rewriting.
    fn call(&mut self, pred: &str, adornment: &str) -> String {
        let name = adorned_name(pred, adornment);
        if self.seen.insert((pred.to_owned(), adornment.to_owned())) {
            self.todo.push_back((pred.to_owned(), adornment.to_owned()));
        }
        name
    }

    fn rewrite_rule(&mut self, rule: &Rule, adornment: &str) {
        let demand = Literal::pos(Atom {
            pred: magic_name(&rule.head.pred, adornment),
            args: bound_args(&rule.head.args, adornment),
        });
        let mut bound: HashSet<&str> = HashSet::new();
        for (term, a) in rule.head.args.iter().zip(adornment.chars()) {
            if let (Term::Var(v), 'b') = (term, a) {
                bound.insert(v);
            }
        }

        let mut body = vec![demand];
        for j in sips_order(&rule.body, &mut bound) {
            let lit = match &rule.body[j] {
                Literal::Atom { atom, negated } if self.derived.contains(atom.pred.as_str()) => {
                    let negated = *negated;
                    let vars_bound = body_bound(&body);
                    let adornment: Adornment = atom
                        .args
                        .iter()
                        .map(|t| match t {
                            Term::Const(_) => 'b',
                            Term::Var(v) if vars_bound.contains(v.as_str()) => 'b',
                            _ => 'f',
                        })
                        .collect();
                    // Demand for this call: the rule's own demand plus
                    // everything placed before it.
                    let magic = Rule::new(
                        Atom {
                            pred: magic_name(&atom.pred, &adornment),
                            args: bound_args(&atom.args, &adornment),
                        },
                        body.iter().cloned(),
                    );
                    self.emit(magic, &rule.head.pred);
                    let name = self.call(&atom.pred, &adornment);
                    Literal::Atom {
                        atom: Atom {
                            pred: name,
                            args: atom.args.clone(),
                        },
                        negated,
                    }
                }
                other => other.clone(),
            };
            body.push(lit);
        }
        let adorned = Rule::new(
            Atom {
                pred: adorned_name(&rule.head.pred, adornment),
                args: rule.head.args.clone(),
            },
            body,
        );
        self.emit(adorned, &rule.head.pred);
    }
}

/// Variables bound by the positive atoms and calls of a partial body (in
/// SIPS order, so every call in it can run).
fn body_bound(body: &[Literal]) -> HashSet<&str> {
    body.iter()
        .flat_map(|lit| match lit {
            Literal::Atom {
                atom,
                negated: false,
            } => atom.args.as_slice(),
            Literal::Call {
                args,
                negated: false,
                ..
            } => args.as_slice(),
            _ => &[],
        })
        .filter_map(|t| match t {
            Term::Var(v) => Some(v.as_str()),
            _ => None,
        })
        .collect()
}

/// The order the planner will join `body` in, given the variables bound by the
/// demand: negations and comparisons as soon as their variables are bound, and
/// otherwise the positive atom with the most bound variables, then the most
/// constants, ties to source order. Must agree with `plan::compile`.
fn sips_order<'r>(body: &'r [Literal], bound: &mut HashSet<&'r str>) -> Vec<usize> {
    let mut done = vec![false; body.len()];
    let mut order = Vec::with_capacity(body.len());
    let is_bound = |t: &Term, bound: &HashSet<&str>| match t {
        Term::Var(v) => bound.contains(v.as_str()),
        Term::Const(_) => true,
        Term::Wildcard => false,
    };
    loop {
        let mut progress = true;
        while progress {
            progress = false;
            for (j, lit) in body.iter().enumerate() {
                let ready = match lit {
                    Literal::Atom {
                        atom,
                        negated: true,
                    } => atom.vars().all(|v| bound.contains(v)),
                    Literal::Cmp { left, right, .. } => {
                        is_bound(left, bound) && is_bound(right, bound)
                    }
                    Literal::Call {
                        func,
                        args,
                        negated,
                    } => {
                        let func = crate::function::lookup(func).expect("checked by safety");
                        (!negated
                            || args
                                .iter()
                                .all(|t| *t == Term::Wildcard || is_bound(t, bound)))
                            && func.mode(|i| is_bound(&args[i], bound)).is_some()
                    }
                    Literal::Atom { .. } => false,
                };
                if !done[j] && ready {
                    done[j] = true;
                    order.push(j);
                    progress = true;
                    if let Literal::Call {
                        args,
                        negated: false,
                        ..
                    } = lit
                    {
                        bound.extend(args.iter().filter_map(|t| match t {
                            Term::Var(v) => Some(v.as_str()),
                            _ => None,
                        }));
                    }
                }
            }
        }
        let next = body
            .iter()
            .enumerate()
            .filter_map(|(j, lit)| match lit {
                Literal::Atom {
                    atom,
                    negated: false,
                } if !done[j] => Some((j, atom)),
                _ => None,
            })
            .max_by_key(|&(j, atom)| {
                let vars = atom
                    .args
                    .iter()
                    .filter(|t| matches!(t, Term::Var(v) if bound.contains(v.as_str())))
                    .count();
                let consts = atom
                    .args
                    .iter()
                    .filter(|t| matches!(t, Term::Const(_)))
                    .count();
                (vars, consts, std::cmp::Reverse(j))
            });
        let Some((j, atom)) = next else { break };
        done[j] = true;
        order.push(j);
        bound.extend(atom.vars());
    }
    // Unsafe rules are rejected before rewriting, so everything was placed.
    debug_assert!(done.iter().all(|&d| d));
    order
}

fn adorned_name(pred: &str, adornment: &str) -> String {
    format!("{pred}${adornment}")
}

fn magic_name(pred: &str, adornment: &str) -> String {
    format!("m${pred}${adornment}")
}

fn bound_args(args: &[Term], adornment: &str) -> Vec<Term> {
    args.iter()
        .zip(adornment.chars())
        .filter(|&(_, a)| a == 'b')
        .map(|(t, _)| t.clone())
        .collect()
}

fn fresh_vars(n: usize) -> Vec<Term> {
    (0..n).map(|i| Term::Var(format!("X{i}"))).collect()
}

/// The stratum of every predicate of `rules`, numbered in evaluation order,
/// or the rule that makes them unstratifiable.
fn strata(rules: &[Rule]) -> Result<HashMap<&str, usize>, Error> {
    let mut ids: HashMap<&str, usize> = HashMap::new();
    let mut names = Vec::new();
    for rule in rules {
        for pred in std::iter::once(&rule.head).chain(rule.body.iter().filter_map(|l| match l {
            Literal::Atom { atom, .. } => Some(atom),
            _ => None,
        })) {
            ids.entry(&pred.pred).or_insert_with(|| {
                names.push(pred.pred.as_str());
                names.len() - 1
            });
        }
    }
    let mut graph = vec![Vec::new(); names.len()];
    for rule in rules {
        for lit in &rule.body {
            if let Literal::Atom { atom, .. } = lit {
                graph[ids[rule.head.pred.as_str()]].push(ids[atom.pred.as_str()]);
            }
        }
    }
    let mut component = vec![0; names.len()];
    for (c, members) in sccs(&graph).into_iter().enumerate() {
        for p in members {
            component[p] = c;
        }
    }
    for rule in rules {
        for lit in &rule.body {
            if let Literal::Atom {
                atom,
                negated: true,
            } = lit
            {
                if component[ids[atom.pred.as_str()]] == component[ids[rule.head.pred.as_str()]] {
                    return Err(Error::Unstratifiable {
                        head: rule.head.pred.clone(),
                        negated: atom.pred.clone(),
                    });
                }
            }
        }
    }
    Ok(names.iter().map(|&n| (n, component[ids[n]])).collect())
}
