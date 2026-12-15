//! Rule ordering: split the predicate dependency graph into strongly connected
//! components and order them so that every component comes after the ones it
//! reads from. Each component is then evaluated to a fixpoint on its own.

use crate::error::Error;
use crate::ir::{IRule, PredId};

/// Tarjan's algorithm. Components come out in reverse topological order of the
/// edges: a component is emitted only after every component it can reach.
/// With edges pointing from a rule's head to its body predicates, that is
/// exactly evaluation order.
pub(crate) fn sccs(graph: &[Vec<usize>]) -> Vec<Vec<usize>> {
    struct Tarjan<'g> {
        graph: &'g [Vec<usize>],
        index: Vec<Option<usize>>,
        low: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        next_index: usize,
        out: Vec<Vec<usize>>,
    }

    impl Tarjan<'_> {
        fn visit(&mut self, v: usize) {
            self.index[v] = Some(self.next_index);
            self.low[v] = self.next_index;
            self.next_index += 1;
            self.stack.push(v);
            self.on_stack[v] = true;

            let graph = self.graph;
            for &w in &graph[v] {
                match self.index[w] {
                    None => {
                        self.visit(w);
                        self.low[v] = self.low[v].min(self.low[w]);
                    }
                    Some(w_index) if self.on_stack[w] => self.low[v] = self.low[v].min(w_index),
                    Some(_) => {}
                }
            }

            if Some(self.low[v]) == self.index[v] {
                let mut component = Vec::new();
                loop {
                    let w = self.stack.pop().unwrap();
                    self.on_stack[w] = false;
                    component.push(w);
                    if w == v {
                        break;
                    }
                }
                self.out.push(component);
            }
        }
    }

    let n = graph.len();
    let mut t = Tarjan {
        graph,
        index: vec![None; n],
        low: vec![0; n],
        on_stack: vec![false; n],
        stack: Vec::new(),
        next_index: 0,
        out: Vec::new(),
    };
    for v in 0..n {
        if t.index[v].is_none() {
            t.visit(v);
        }
    }
    t.out
}

/// Group predicates into strata in evaluation order, rejecting programs where
/// a predicate negatively depends on something in its own component.
///
/// The one exception is rule levels: a rule may negate a predicate of its own
/// component if every rule for that predicate has a lower level. The
/// magic-sets rewrite produces such programs (the demand for a negated
/// literal comes from the negating rule), and the evaluator then runs the
/// negating rules only once all lower levels are done.
pub(crate) fn stratify(rules: &[IRule], pred_names: &[&str]) -> Result<Vec<Vec<PredId>>, Error> {
    let mut graph = vec![Vec::new(); pred_names.len()];
    for rule in rules {
        graph[rule.head.pred].extend(
            rule.body
                .iter()
                .filter_map(|l| l.atom())
                .map(|(a, _)| a.pred),
        );
    }
    for edges in &mut graph {
        edges.sort_unstable();
        edges.dedup();
    }

    let components = sccs(&graph);
    let mut component_of = vec![0; pred_names.len()];
    for (c, preds) in components.iter().enumerate() {
        for &p in preds {
            component_of[p] = c;
        }
    }

    let mut head_level = vec![0; pred_names.len()];
    for rule in rules {
        head_level[rule.head.pred] = head_level[rule.head.pred].max(rule.level);
    }
    for rule in rules {
        for (atom, negated) in rule.body.iter().filter_map(|l| l.atom()) {
            if negated
                && component_of[atom.pred] == component_of[rule.head.pred]
                && head_level[atom.pred] >= rule.level
            {
                return Err(Error::Unstratifiable {
                    head: pred_names[rule.head.pred].to_owned(),
                    negated: pred_names[atom.pred].to_owned(),
                });
            }
        }
    }
    Ok(components)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn components_in_dependency_order() {
        // 0 -> 1 <-> 2 -> 3, and 4 alone.
        let graph = vec![vec![1], vec![2], vec![1, 3], vec![], vec![]];
        let mut out = sccs(&graph);
        for c in &mut out {
            c.sort();
        }
        assert_eq!(out, vec![vec![3], vec![1, 2], vec![0], vec![4]]);
    }

    #[test]
    fn self_loop_is_one_component() {
        assert_eq!(sccs(&[vec![0]]), vec![vec![0]]);
    }
}
