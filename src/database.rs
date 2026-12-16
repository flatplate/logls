//! The fact store: interned symbols plus one relation per predicate. It is both
//! the input to evaluation (load facts with [`Database::insert`]) and its
//! result.

use std::collections::HashMap;
use std::io;
use std::path::Path;

use crate::ast::{Atom, Const, Term};
use crate::error::Error;
use crate::ir::PredId;
use crate::relation::Relation;
use crate::value::{Interner, Value};

/// Handle to a relation in one [`Database`], from [`Database::relation`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RelId(PredId);

/// A database state to return to, from [`Database::checkpoint`].
#[derive(Clone, Debug)]
pub struct Checkpoint {
    lens: Vec<u32>,
}

#[derive(Default)]
pub struct Database {
    pub(crate) interner: Interner,
    pub(crate) pred_ids: HashMap<String, PredId>,
    pub(crate) names: Vec<String>,
    pub(crate) relations: Vec<Relation>,
}

impl Database {
    pub fn new() -> Self {
        Self::default()
    }

    // ---- Loading -------------------------------------------------------------

    /// The relation called `name`, created if needed. Fails if it exists with
    /// a different arity.
    pub fn relation(&mut self, name: &str, arity: usize) -> Result<RelId, Error> {
        self.pred_id(name, arity).map(RelId)
    }

    /// Intern a symbol.
    pub fn sym(&mut self, s: &str) -> Value {
        Value::Sym(self.interner.intern(s))
    }

    /// Add a tuple; `false` if it was already there. Panics if the tuple's
    /// length is not the relation's arity.
    pub fn insert(&mut self, rel: RelId, tuple: &[Value]) -> bool {
        self.relations[rel.0].insert(tuple)
    }

    /// Add a tuple known not to be there (fresh ids, say), skipping the
    /// lookup. Checked only in debug builds.
    pub fn insert_new(&mut self, rel: RelId, tuple: &[Value]) {
        self.relations[rel.0].insert_new(tuple)
    }

    /// Make room for `additional` more tuples of `rel`.
    pub fn reserve(&mut self, rel: RelId, additional: usize) {
        self.relations[rel.0].reserve(additional)
    }

    /// Remember the current facts, to undo everything added since with
    /// [`Database::rollback`]: query facts, derived relations, new predicates.
    /// Indexes on relations that did not change are kept, so a long-running
    /// process pays for them once.
    pub fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            lens: self.relations.iter().map(Relation::len).collect(),
        }
    }

    pub fn rollback(&mut self, checkpoint: &Checkpoint) {
        let kept = checkpoint.lens.len();
        for name in self.names.drain(kept..) {
            self.pred_ids.remove(&name);
        }
        self.relations.truncate(kept);
        for (relation, &len) in self.relations.iter_mut().zip(&checkpoint.lens) {
            relation.truncate(len);
        }
    }

    // ---- Files -----------------------------------------------------------------

    /// Write every relation, its rows and an index for each lookup pattern
    /// it has been asked for so far (run evaluation or `Magic::prepare`
    /// first to get them) to `path`, with `note`: any bytes the caller wants
    /// back from [`Database::open`]. The file is replaced atomically.
    pub fn save(&self, path: &Path, note: &[u8]) -> io::Result<()> {
        crate::store::save(self, path, note)
    }

    /// Open a file written by [`Database::save`], memory-mapped: its rows,
    /// symbols and indexes are read from the file as lookups need them and
    /// never copied to the heap. Facts inserted afterwards are kept in memory
    /// on top; rolling back never goes below what was in the file.
    pub fn open(path: &Path) -> io::Result<(Database, Vec<u8>)> {
        crate::store::open(path)
    }

    pub(crate) fn pred_id(&mut self, name: &str, arity: usize) -> Result<PredId, Error> {
        if let Some(&id) = self.pred_ids.get(name) {
            let expected = self.relations[id].arity();
            if expected != arity {
                return Err(Error::Arity {
                    pred: name.to_owned(),
                    expected,
                    found: arity,
                });
            }
            return Ok(id);
        }
        if arity > 64 {
            return Err(Error::TooManyColumns {
                pred: name.to_owned(),
                arity,
            });
        }
        let id = self.relations.len();
        self.relations.push(Relation::new(arity));
        self.names.push(name.to_owned());
        self.pred_ids.insert(name.to_owned(), id);
        Ok(id)
    }

    // ---- Reading -------------------------------------------------------------

    /// Predicate names, sorted.
    pub fn predicates(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.names.iter().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    fn rel_by_name(&self, pred: &str) -> Option<&Relation> {
        self.pred_ids.get(pred).map(|&id| &self.relations[id])
    }

    /// Number of tuples in `pred` (0 if unknown).
    pub fn len(&self, pred: &str) -> usize {
        self.rel_by_name(pred).map_or(0, |r| r.len() as usize)
    }

    /// Total number of tuples in all relations.
    pub fn total_len(&self) -> usize {
        self.relations.iter().map(|r| r.len() as usize).sum()
    }

    /// All tuples of `pred`, sorted.
    pub fn tuples(&self, pred: &str) -> Vec<Vec<Const>> {
        let Some(relation) = self.rel_by_name(pred) else {
            return Vec::new();
        };
        let mut out: Vec<Vec<Const>> = relation.iter().map(|t| self.decode_tuple(t)).collect();
        out.sort();
        out
    }

    pub fn contains(&self, pred: &str, tuple: &[Const]) -> bool {
        let Some(relation) = self.rel_by_name(pred) else {
            return false;
        };
        let encoded: Option<Vec<Value>> = tuple.iter().map(|c| self.interner.lookup(c)).collect();
        relation.arity() == tuple.len() && encoded.is_some_and(|t| relation.contains(&t))
    }

    /// Tuples of `atom.pred` that match `atom` (constants must be equal,
    /// repeated variables must agree), sorted.
    pub fn query(&self, atom: &Atom) -> Vec<Vec<Const>> {
        let Some(relation) = self.rel_by_name(&atom.pred) else {
            return Vec::new();
        };
        if relation.arity() != atom.args.len() {
            return Vec::new();
        }
        enum Pattern {
            Any,
            Eq(Value),
            SameAs(usize),
        }
        let mut first_col: HashMap<&str, usize> = HashMap::new();
        let mut patterns = Vec::new();
        for (col, term) in atom.args.iter().enumerate() {
            patterns.push(match term {
                Term::Wildcard => Pattern::Any,
                Term::Const(c) => match self.interner.lookup(c) {
                    Some(v) => Pattern::Eq(v),
                    None => return Vec::new(),
                },
                Term::Var(v) => match first_col.get(v.as_str()) {
                    Some(&first) => Pattern::SameAs(first),
                    None => {
                        first_col.insert(v, col);
                        Pattern::Any
                    }
                },
            });
        }
        let mut out: Vec<Vec<Const>> = relation
            .iter()
            .filter(|t| {
                patterns.iter().enumerate().all(|(col, p)| match *p {
                    Pattern::Any => true,
                    Pattern::Eq(v) => t[col] == v,
                    Pattern::SameAs(first) => t[col] == t[first],
                })
            })
            .map(|t| self.decode_tuple(t))
            .collect();
        out.sort();
        out
    }

    pub fn decode(&self, v: Value) -> Const {
        self.interner.decode(v)
    }

    fn decode_tuple(&self, tuple: &[Value]) -> Vec<Const> {
        tuple.iter().map(|&v| self.decode(v)).collect()
    }
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.predicates().into_iter().map(|p| (p, self.len(p))))
            .finish()
    }
}
