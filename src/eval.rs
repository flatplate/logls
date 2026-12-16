//! Stratified semi-naive evaluation.

use std::collections::HashMap;

use crate::ast::Program;
use crate::database::Database;
use crate::error::Error;
use crate::ir::{lower_rule, Arg, IRule, PredId};
use crate::plan::{compile, Plan, Step, Version};
use crate::relation::{Relation, RowId};
use crate::strata::stratify;
use crate::value::{Interner, Value};

/// Build, on the relations of `db` that already have rows, every index that
/// evaluating `program` could look up. Evaluation builds indexes when a plan
/// first runs; a long-running process can pay for them up front instead.
///
/// With `plan_only`, the indexes are only noted, for [`Database::save`] to
/// write; nothing is built.
pub(crate) fn prepare(
    program: &Program,
    db: &mut Database,
    levels: Option<&[usize]>,
    plan_only: bool,
) -> Result<(), Error> {
    let mut rules = Vec::new();
    for (i, rule) in program.rules.iter().enumerate() {
        let mut lowered = lower_rule(db, rule)?;
        lowered.level = levels.map_or(0, |l| l[i]);
        if !lowered.body.is_empty() {
            rules.push(lowered);
        }
    }
    let names: Vec<&str> = db.names.iter().map(String::as_str).collect();
    let strata = stratify(&rules, &names)?;
    let mut in_stratum = vec![false; db.relations.len()];
    for stratum in &strata {
        for &p in stratum {
            in_stratum[p] = true;
        }
        let recursive = |p: PredId| in_stratum[p];
        for rule in rules.iter().filter(|r| stratum.contains(&r.head.pred)) {
            let mut plans = vec![compile(rule, recursive, None)];
            for (i, lit) in rule.body.iter().enumerate() {
                if matches!(lit.atom(), Some((atom, false)) if recursive(atom.pred)) {
                    plans.push(compile(rule, recursive, Some(i)));
                }
            }
            for plan in &plans {
                for (pred, mask) in plan.indexes() {
                    let relation = &mut db.relations[pred];
                    if relation.len() > 0 {
                        if plan_only {
                            relation.plan_index(mask);
                        } else {
                            relation.ensure_index(mask);
                        }
                    }
                }
            }
        }
        for &p in stratum {
            in_stratum[p] = false;
        }
    }
    Ok(())
}

/// Evaluate `program` on top of `db`. `levels`, if given, has one entry per
/// rule of the program (see `strata::stratify`).
pub(crate) fn evaluate(
    program: &Program,
    mut db: Database,
    levels: Option<&[usize]>,
) -> Result<Database, Error> {
    let mut facts = Vec::new();
    let mut rules = Vec::new();
    for (i, rule) in program.rules.iter().enumerate() {
        let mut lowered = lower_rule(&mut db, rule)?;
        lowered.level = levels.map_or(0, |l| l[i]);
        if lowered.body.is_empty() {
            facts.push(lowered)
        } else {
            rules.push(lowered)
        }
    }
    // Register query predicates too, so an arity mismatch is reported.
    for query in &program.queries {
        db.pred_id(&query.pred, query.args.len())?;
    }

    for fact in &facts {
        let tuple: Vec<Value> = fact
            .head
            .args
            .iter()
            .map(|arg| match *arg {
                Arg::Const(v) => v,
                _ => unreachable!("safety check guarantees facts are ground"),
            })
            .collect();
        db.relations[fact.head.pred].insert(&tuple);
    }

    let names: Vec<&str> = db.names.iter().map(String::as_str).collect();
    let strata = stratify(&rules, &names)?;
    let mut rules_by_head: Vec<Vec<&IRule>> = vec![Vec::new(); db.relations.len()];
    for rule in &rules {
        rules_by_head[rule.head.pred].push(rule);
    }
    for stratum in strata {
        let stratum_rules: Vec<&IRule> = stratum
            .iter()
            .flat_map(|&p| rules_by_head[p].iter().copied())
            .collect();
        if !stratum_rules.is_empty() {
            let t = std::time::Instant::now();
            eval_stratum(
                &mut db.relations,
                &mut db.interner,
                &stratum,
                &stratum_rules,
                &db.names,
            );
            if std::env::var_os("TSLOG_PROFILE").is_some() && t.elapsed().as_millis() > 20 {
                let names: Vec<&str> = stratum
                    .iter()
                    .take(6)
                    .map(|&p| db.names[p].as_str())
                    .collect();
                eprintln!(
                    "{:>8.2?} {} preds: {}",
                    t.elapsed(),
                    stratum.len(),
                    names.join(" ")
                );
            }
        }
    }
    Ok(db)
}

/// Run one stratum to a fixpoint with semi-naive evaluation.
///
/// A rule with recursive literals `r1..rk` is evaluated as k variants,
/// variant `i` joining the rows of `ri` new since the rule last ran (the delta)
/// with older rows of `r1..r(i-1)` and all rows of `r(i+1)..rk`, so each new
/// derivation is found exactly once.
///
/// The rules are split into groups by level, and by whether they negate a
/// predicate of this stratum (only allowed at a higher level than that
/// predicate's rules: see `strata::stratify`). Each group tracks which rows it
/// has seen, and the lowest group with unseen rows runs next. So a negating
/// group runs only when every lower group, and the non-negating rules of its
/// own level, have nothing left to do: the predicates it negates are complete
/// for every demand made so far. Ordinary programs have a single group.
fn eval_stratum(
    relations: &mut [Relation],
    strings: &mut Interner,
    stratum: &[PredId],
    rules: &[&IRule],
    names: &[String],
) {
    let profile = std::env::var_os("TSLOG_PROFILE").is_some();
    // Per plan (by address): time spent running it, and runs.
    let mut spent: HashMap<*const Plan, (std::time::Duration, usize)> = HashMap::new();
    let mut in_stratum = vec![false; relations.len()];
    for &p in stratum {
        in_stratum[p] = true;
    }
    let recursive = |p: PredId| in_stratum[p];

    struct Group {
        key: (usize, bool),
        base: Vec<Plan>,     // no recursive literal: run once
        variants: Vec<Plan>, // one per recursive literal: run on new rows
        reads: Vec<PredId>,  // recursive predicates read positively
        seen: Vec<RowId>,    // per predicate: rows this group has seen
        started: bool,
    }
    let mut groups: Vec<Group> = Vec::new();
    for rule in rules {
        let negates = rule
            .body
            .iter()
            .any(|lit| matches!(lit.atom(), Some((atom, true)) if recursive(atom.pred)));
        let key = (rule.level, negates);
        let g = match groups.iter().position(|g| g.key == key) {
            Some(g) => g,
            None => {
                groups.push(Group {
                    key,
                    base: Vec::new(),
                    variants: Vec::new(),
                    reads: Vec::new(),
                    seen: vec![0; relations.len()],
                    started: false,
                });
                groups.len() - 1
            }
        };
        let group = &mut groups[g];
        let mut has_recursive = false;
        for (i, lit) in rule.body.iter().enumerate() {
            if let Some((atom, false)) = lit.atom() {
                if recursive(atom.pred) {
                    has_recursive = true;
                    group.variants.push(compile(rule, recursive, Some(i)));
                    group.reads.push(atom.pred);
                }
            }
        }
        if !has_recursive {
            group.base.push(compile(rule, recursive, None));
        }
    }
    groups.sort_by_key(|g| g.key);
    for group in &mut groups {
        group.reads.sort_unstable();
        group.reads.dedup();
    }

    // (stable, recent) per predicate for the group being run.
    let mut marks: Vec<(RowId, RowId)> = vec![(0, 0); relations.len()];
    let mut out: HashMap<PredId, TupleBuf> = stratum
        .iter()
        .map(|&p| (p, TupleBuf::new(relations[p].arity())))
        .collect();
    loop {
        let pending = groups
            .iter()
            .position(|g| !g.started || g.reads.iter().any(|&p| relations[p].len() > g.seen[p]));
        let Some(g) = pending else { break };
        let group = &mut groups[g];
        // Rows already present count as new to a group's first round.
        for &p in stratum {
            marks[p] = (group.seen[p], relations[p].len());
        }
        // Skip plans whose outer loop has no rows (under magic sets, most of
        // them: nothing demanded), and build indexes only for the others.
        let base = if group.started {
            &[][..]
        } else {
            &group.base[..]
        };
        let live: Vec<&Plan> = base
            .iter()
            .chain(&group.variants)
            .filter(|plan| plan.may_produce(relations, &marks))
            .collect();
        for plan in &live {
            for (pred, mask) in plan.indexes() {
                relations[pred].ensure_index(mask);
            }
        }
        let exec = Exec {
            relations,
            marks: &marks,
        };
        for plan in live {
            let t = profile.then(std::time::Instant::now);
            exec.run(plan, strings, out.get_mut(&plan.head_pred).unwrap());
            if let Some(t) = t {
                let e = spent.entry(plan as *const Plan).or_default();
                e.0 += t.elapsed();
                e.1 += 1;
            }
        }
        group.started = true;
        for &p in stratum {
            group.seen[p] = marks[p].1;
            let buf = out.get_mut(&p).unwrap();
            for tuple in buf.iter() {
                relations[p].insert(tuple);
            }
            buf.clear();
        }
    }
    if profile {
        let mut top: Vec<_> = spent.into_iter().collect();
        top.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
        for (plan, (time, runs)) in top.into_iter().take(12) {
            if time.as_micros() < 2000 {
                break;
            }
            // SAFETY: the plans live in `groups`, alive until the end of this function.
            let plan = unsafe { &*plan };
            eprintln!("  {time:>9.2?} {runs:>4}x {}", plan.describe(names));
        }
    }
}

/// Flat buffer of same-arity tuples (works for arity 0, unlike `chunks`).
struct TupleBuf {
    arity: usize,
    len: usize,
    data: Vec<Value>,
}

impl TupleBuf {
    fn new(arity: usize) -> Self {
        TupleBuf {
            arity,
            len: 0,
            data: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.len = 0;
        self.data.clear();
    }

    fn iter(&self) -> impl Iterator<Item = &[Value]> {
        (0..self.len).map(|i| &self.data[i * self.arity..(i + 1) * self.arity])
    }
}

struct Exec<'a> {
    relations: &'a [Relation],
    marks: &'a [(RowId, RowId)],
}

struct Scratch<'s> {
    slots: Vec<Value>,
    key: Vec<Value>,
    tuple: Vec<Value>,
    /// Interned strings, for external functions.
    strings: &'s mut Interner,
}

impl Exec<'_> {
    fn run(&self, plan: &Plan, strings: &mut Interner, out: &mut TupleBuf) {
        let mut scratch = Scratch {
            slots: vec![Value::Int(0); plan.num_slots],
            key: Vec::new(),
            tuple: Vec::with_capacity(plan.head.len()),
            strings,
        };
        self.step(plan, 0, &mut scratch, out);
    }

    fn step(&self, plan: &Plan, i: usize, s: &mut Scratch, out: &mut TupleBuf) {
        let Some(step) = plan.steps.get(i) else {
            s.tuple.clear();
            s.tuple
                .extend(plan.head.iter().map(|src| src.get(&s.slots)));
            if !self.relations[plan.head_pred].contains(&s.tuple) {
                out.data.extend_from_slice(&s.tuple);
                out.len += 1;
            }
            return;
        };
        match step {
            Step::Join {
                pred,
                version,
                mask,
                key,
                bind,
                check,
            } => {
                let relation = &self.relations[*pred];
                let (stable, recent) = self.marks[*pred];
                let range = match version {
                    Version::All => 0..relation.len(),
                    Version::Old => 0..stable,
                    Version::Delta => stable..recent,
                };
                s.key.clear();
                s.key.extend(key.iter().map(|src| src.get(&s.slots)));
                for id in relation.select(*mask, &s.key, range) {
                    let row = relation.row(id);
                    for &(col, slot) in bind {
                        s.slots[slot] = row[col];
                    }
                    if check.iter().all(|&(col, slot)| row[col] == s.slots[slot]) {
                        self.step(plan, i + 1, s, out);
                    }
                }
            }
            Step::AntiJoin { pred, mask, key } => {
                let relation = &self.relations[*pred];
                s.key.clear();
                s.key.extend(key.iter().map(|src| src.get(&s.slots)));
                if relation
                    .select(*mask, &s.key, 0..relation.len())
                    .next()
                    .is_none()
                {
                    self.step(plan, i + 1, s, out);
                }
            }
            Step::Filter { op, left, right } => {
                if op.holds(left.get(&s.slots), right.get(&s.slots)) {
                    self.step(plan, i + 1, s, out);
                }
            }
            Step::Call {
                func,
                mode,
                args,
                bind,
                check,
                negated,
            } => {
                let input: Vec<Option<Value>> = args
                    .iter()
                    .map(|a| a.map(|src| src.get(&s.slots)))
                    .collect();
                let mut results = Vec::new();
                (func.run)(s.strings, *mode, &input, &mut results);
                let mut matched = false;
                for result in results.chunks_exact(args.len()) {
                    // Arguments bound beyond the mode's inputs must agree.
                    if input
                        .iter()
                        .zip(result)
                        .any(|(i, r)| i.is_some_and(|i| i != *r))
                    {
                        continue;
                    }
                    if *negated {
                        matched = true;
                        break;
                    }
                    for &(col, slot) in bind {
                        s.slots[slot] = result[col];
                    }
                    if check
                        .iter()
                        .all(|&(col, slot)| result[col] == s.slots[slot])
                    {
                        self.step(plan, i + 1, s, out);
                    }
                }
                if *negated && !matched {
                    self.step(plan, i + 1, s, out);
                }
            }
        }
    }
}
